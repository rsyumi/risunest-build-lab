//! The Lua host behind `HostRequest::Lua`: the edit listeners `runLuaEditTriggerBatch` runs and the `triggerlua` calls
//! `runScripted` makes (`src/ts/process/scriptings.ts`), on the main-thread Wasmoon engine profile.
use super::access::FullMessage;
use super::lua_engines;
use super::lua_model_call::{self, Arguments, ModelCall};
use super::lua_scalar_adapter::{host, values_api, Binding, Permissions, ScalarOutput};
use super::lua_variables::{RawOperation, ScopeKind, VariableFinish};
use super::lua_view::{Assigned, Conversation, ConversationSnapshot, Overlay, PersonaProcessor, persona_field, author_note, record_value, with_records, property, ir_value, variable_input};
use risunest_ir::chat::MessageRole;
use risunest_ir::stage::{Effect, HostReply, HostRequest, LuaCall, LuaDeadline, LuaMode, LuaReply, LuaTrigger, LuaView, MessageEdit, PageCall, ScriptMode, TriggerMode};
use risunest_ir::writes::Places;
use risunest_ir::{json, Budget, Charge, Error as IrError, Limits as IrLimits, OwnedVec, Text, TextBuilder, Value};
use risunest_lua_engine::{self as lua, diagnostic, js_string_units, AsyncText, Cancellation, Function, GateArgument, Gated, HostValue, Interaction, InteractionReply, Limits, MemoryBudget, Outcome, Runtime,
    Scalar, ScalarReturn, Services, Setup, Terminal, TimerCall, VariableValue, VariableReturn, ValueLimits, ValueVisitor, ValueEvent, PropertyKeyVisitor, Wait};
use sha2::{Digest, Sha256};
use std::{borrow::Cow, cell::{Cell, RefCell}, collections::HashMap, rc::Rc,
    sync::{mpsc, Arc}, time::{Duration, Instant}};
#[cfg(test)]
use super::{access::ScriptStoreAccess, lua_view::StoreSource};
#[cfg(test)]
use crate::persistent_store::PersistentStore;

pub(crate) const WRAPPER: &str = include_str!("../../../src/ts/process/luaCodeWrapper.ts");
const JSON_MODULE: &str = include_str!("../../../public/lua/json.lua");
/// The files Wasmoon mounts, which `require` loads by name.
pub(crate) const MODULES: [(&str, &str); 1] = [("json", JSON_MODULE)];

/// The messages of a request, with their files, are too large to be given to an `editRequest` listener.
pub(crate) const REQUEST_LIMIT: &str = "lua-request-limit";
/// A host panic during a request: the engine is dropped and the request fails.
pub(super) const PANICKED: &str = "lua-host-panic";
/// A Lua listener or trigger handler can fail and still leave the send and its earlier writes valid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RequestListenerNotice {
    /// `message` is the script's error as it is shown. `script` is the code that raised it, for which the owner of the run
    /// puts the name of its card or module.
    Error { message: String, script: Option<String> },
    Timeout,
    /// The error of a script that has no notice of its own, such as a start trigger's. `name` is the entry it ran.
    Trigger { name: String, message: String, script: Option<String> },
}
pub(crate) type RequestListenerNoticeSink = Arc<dyn Fn(RequestListenerNotice) + Send + Sync>;

/// How many different errors one step shows.
const MAX_SHOWN_ERRORS: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ScriptError {
    /// The card or module that holds the script.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    pub message: String,
}

/// What the scripts of one step raised, which the page shows together.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScriptNotice {
    /// The different errors, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<ScriptError>,
    /// There were more than `errors` lists.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
}

impl ScriptNotice {
    pub(crate) fn is_empty(&self) -> bool { *self == Self::default() }

    /// Whether `raised` adds something to show.
    pub(crate) fn raise(&mut self, raised: RequestListenerNotice) -> bool {
        match raised {
            RequestListenerNotice::Timeout => !std::mem::replace(&mut self.timed_out, true),
            RequestListenerNotice::Error { message, script } | RequestListenerNotice::Trigger { message, script, .. } => {
                let error = ScriptError { script, message };
                if self.errors.contains(&error) { return false; }
                if self.errors.len() == MAX_SHOWN_ERRORS { return !std::mem::replace(&mut self.more, true); }
                self.errors.push(error);
                true
            }
        }
    }
}
const TOO_MANY_NOTICES: &str = "lua-too-many-notices";
const TOO_MANY_CALLS: &str = "lua-too-many-calls";
/// The engine broke, or said what it could not know. Only its script ends.
const FAULT: &str = "lua-engine-fault";
/// A test-only host function whose call panics, to exercise panic containment.
#[cfg(test)]
pub(super) const TEST_PANIC: &str = "risunestTestPanic";
/// A test-only host function after which the next wait for the owner panics.
#[cfg(test)]
pub(super) const TEST_UNWIND: &str = "risunestTestUnwind";
/// A test-only host function that returns the access key of the run.
#[cfg(test)]
pub(super) const TEST_KEY: &str = "risunestTestKey";
#[cfg(test)]
pub(super) const TEST_BUDGET_REMAINING:&str="risunestTestBudgetRemaining";
/// A test-only host function, `TEST_HOLD(name)`, that holds the running call on the hold `test_hold` registered under
/// that name; with none it returns.
#[cfg(test)]
pub(crate) const TEST_HOLD: &str = "risunestTestHold";
#[cfg(test)]
type Hold = (String, tokio::sync::oneshot::Sender<()>, std::sync::mpsc::Receiver<()>);
#[cfg(test)]
static HOLDS: std::sync::Mutex<Vec<Hold>> = std::sync::Mutex::new(Vec::new());

/// The next `TEST_HOLD(name)` call sends on `entered`, then waits until `release` receives or its sender is dropped.
/// Tests that run at once hold under their own names.
#[cfg(test)]
pub(crate) fn test_hold(name: &str, entered: tokio::sync::oneshot::Sender<()>, release: std::sync::mpsc::Receiver<()>) {
    HOLDS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((name.to_owned(), entered, release));
}

/// `luaCodeWrapper(code)` is `prefix + code + suffix`, read from the template literal of its TS source.
pub(super) fn wrapper() -> Result<(String, String), String> {
    // A template literal reads a CRLF line break as LF.
    let source = WRAPPER.replace("\r\n", "\n");
    let start = source.find("return `").ok_or("luaCodeWrapper template not found")? + "return `".len();
    let template = &source[start..];
    let template = &template[..template.find('`').ok_or("luaCodeWrapper template is not closed")?];
    // Escapes or another substitution would make the template text differ from its value.
    if template.contains('\\') || template.matches("${").count() != 1 { return Err("luaCodeWrapper template is not plain".into()); }
    let (prefix, suffix) = template.split_once("${code}").ok_or("luaCodeWrapper has no code substitution")?;
    Ok((prefix.to_owned(), suffix.to_owned()))
}

/// A Lua error as TS shows it: without this runtime's prefix and traceback, with the chunk named as Lua names a loaded
/// string, and with lines counted from the script's first line (`src/ts/process/luaScriptLines.ts`).
fn script_error(prefix: &str, message: &str) -> String {
    static LINE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(concat!(
        r#"(\[string "\.\.\."\]:|unfinished long (?:string|comment) \(starting at line | expected \(to close '[^'\n]+' at line "#,
        r"|\(limit is \d+\) in function at line |break outside loop at line |for <goto> at line |<goto [^>\n]+> at line ",
        r"|already defined on line )(\d+)")).unwrap());
    let message = message.strip_prefix("runtime error: ").or_else(|| message.strip_prefix("syntax error: ")).unwrap_or(message);
    let message = message.rsplit_once("\nstack traceback:").map_or(message, |(message, _)| message);
    let leading = prefix.matches('\n').count();
    LINE.replace_all(&message.replace("[string \"invocation\"]:", "[string \"...\"]:"), |found: &regex::Captures<'_>| {
        match found[2].parse::<usize>().ok().and_then(|line| line.checked_sub(leading)).filter(|line| *line > 0) {
            Some(line) => format!("{}{line}", &found[1]),
            None => found[0].to_owned(),
        }
    }).into_owned()
}

/// The most characters shown of one script error.
const SHOWN_ERROR: usize = 2000;
/// `JSON.parse` of what a listener returned.
const RESULT_SYNTAX: &str = "SyntaxError: The listener result is not valid JSON";

/// A script's error for the person who reads it: bounded, and without keys.
fn shown_error(prefix: &str, message: &str) -> String {
    fn first(text: &str, count: usize) -> &str { text.char_indices().nth(count).map_or(text, |(end, _)| &text[..end]) }
    let message = script_error(prefix, message);
    // A key that the shown part would cut is still whole here.
    first(&crate::native_log::mask(first(&message, 2 * SHOWN_ERROR)), SHOWN_ERROR).to_owned()
}

/// The text TypeScript shows for a handler's error.
pub(crate) fn handler_error(name: &str, message: &str) -> String { format!("Lua ({name})\n{message}") }

/// The modes `listenEdit` takes.
const LISTENER_MODES: [&str; 4] = ["editRequest", "editDisplay", "editInput", "editOutput"];

/// The listener modes of `callListenMain`; `editprocess` runs no Lua.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum EditMode { Input, Output, Display, Request }

impl EditMode {
    pub(super) fn from_mode(mode: LuaMode) -> Option<Self> {
        match mode {
            LuaMode::Script(ScriptMode::EditInput) => Some(Self::Input),
            LuaMode::Script(ScriptMode::EditOutput) => Some(Self::Output),
            LuaMode::Script(ScriptMode::EditDisplay) => Some(Self::Display),
            LuaMode::EditRequest => Some(Self::Request),
            _ => None,
        }
    }

    pub(super) fn listener(self) -> &'static str {
        match self { Self::Input => "editInput", Self::Output => "editOutput", Self::Display => "editDisplay", Self::Request => "editRequest" }
    }
}

/// A conversation write a call made, in call order.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Edit {
    /// `setVar(key, value)`, which writes the trigger local of that name when one exists.
    Variable { key: String, value: Assigned },
    RawVariable { key: VariableValue, value: Assigned },
    MessageData { index: f64, data: String },
    MessageRole { index: f64, role: &'static str },
    Cut { start: f64, end: Option<f64> },
    Append { role: &'static str, data: String, chat_id: String },
    Remove { index: f64 },
    /// With the id `insertChat` drew.
    Insert { index: f64, role: &'static str, data: String, chat_id: String },
    /// The rows `setFullChatMain` assigns after its `chatId` merge.
    Replace { messages: Vec<serde_json::Value> },
    /// `setName`, `setDescription`, `setCharacterFirstMessage` or `setBackgroundEmbedding` of the stored character.
    CharacterField { field: &'static str, value: Vec<u16> },
    /// The chat's `localLore` once `upsertLocalLoreBook` assigned it.
    LocalLore { value: serde_json::Value },
}

#[derive(Debug, PartialEq)]
pub(super) enum Status {
    Completed,
    Cancelled,
}

#[derive(Debug)]
pub(super) struct EditOutcome {
    /// The batch result; the original content when an initializer failed.
    pub value: Value,
    /// Made through the source whatever the status; TS keeps them in every case.
    pub edits: Vec<Edit>,
    pub saved: SavedEdits,
    pub status: Status,
}

/// A native execution failure. The source already holds these writes; the owner must settle them once, terminate the
/// operation and never replay the edits or retry through another engine.
#[derive(Debug)]
pub(super) struct EditFailure {
    pub reason: String,
    pub edits: Vec<Edit>,
    pub saved: SavedEdits,
}

impl EditFailure {
    fn new(mut reason: String, edits: Vec<Edit>, saved: SavedEdits) -> Self {
        if reason.len() > 4096 {
            let mut end = 4093;
            while !reason.is_char_boundary(end) { end -= 1; }
            reason.truncate(end);
            reason.push_str("...");
        }
        Self { reason, edits, saved }
    }
}

/// Reply effects are converted and charged before their writes become visible. The parallel edit charge accounts for
/// the compatibility journal's owned payload and vector capacity until the owner consumes the result. A later write of a
/// variable, a field or a message's text takes the place of the one before it.
#[derive(Debug, Default)]
pub(super) struct SavedEdits {
    pub effects: Vec<Effect>,
    pub variables: Vec<RawOperation>,
    charges: Vec<Charge>,
    /// Each edit in call order.
    slots: Vec<Slot>,
    /// The first slot of the running VM, whose edits its engine still holds, and where that VM's writes stand from there.
    first: usize,
    places: Places,
    // The writes the owner stores at the next wait. Follow the journal across listener VMs, including writes before a
    // later listener's first wait.
    due: Vec<Due>,
    /// How many of them the last `sleep()` call found.
    armed: usize,
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    kind: SlotKind,
    /// The write is in [`SavedEdits::due`].
    due: bool,
}

/// The place of an edit among the variables or among the other effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotKind { Variable(usize), Effect(usize) }

#[derive(Debug)]
enum Due {
    Slot(usize),
    /// A write that a later one replaced after the `sleep()` call it precedes.
    Variable(RawOperation),
    Record(Effect),
}

impl SavedEdits {
    /// The engine of the next VM starts without edits.
    fn begin(&mut self) {
        self.first = self.slots.len();
        self.places = Places::default();
    }

    /// Where an earlier write of the running VM stands that `next` replaces.
    fn replaced(&mut self, next: &Prepared) -> Option<usize> {
        let at = self.slots.len();
        match (&next.variable, &next.effect) {
            (Some(variable), _) => {
                let key = variable.key.text_units()?;
                let known = self.places.variable(key, at)?;
                let same = matches!(self.slots[known].kind, SlotKind::Variable(index) if self.variables[index].local == variable.local);
                if same { return Some(known); }
                self.places.forget_variable(key);
                self.places.variable(key, at);
                None
            }
            (None, Some(effect)) => self.places.replaced(effect, at),
            (None, None) => None,
        }
    }

    /// Records the edit and returns the slot whose edit it replaces.
    fn record(&mut self, next: Prepared) -> Result<(Option<usize>, Edit), String> {
        let replaced = self.replaced(&next);
        let Prepared { edit, effect, variable, charge } = next;
        // Message edits and trigger locals are not stored before the script ends.
        let stores = match (&variable, &effect) {
            (Some(variable), _) => !variable.local,
            (None, effect) => matches!(effect, Some(Effect::CharacterField { .. } | Effect::ChatField { .. })),
        };
        let at = match replaced {
            Some(at) => {
                let armed = self.due[..self.armed].iter().position(|due| matches!(due, Due::Slot(slot) if *slot == at));
                match (self.slots[at].kind, variable, effect) {
                    (SlotKind::Variable(index), Some(variable), _) => {
                        let before = std::mem::replace(&mut self.variables[index], variable);
                        if let Some(due) = armed { self.due[due] = Due::Variable(before); }
                    }
                    (SlotKind::Effect(index), None, Some(effect)) => {
                        let before = std::mem::replace(&mut self.effects[index], effect);
                        if let Some(due) = armed { self.due[due] = Due::Record(before); }
                    }
                    _ => return Err("lua-host-journal".into()),
                }
                if armed.is_some() { self.slots[at].due = false; }
                self.charges[at] = charge;
                at
            }
            None => {
                let kind = match (variable, effect) {
                    (Some(variable), _) => { self.variables.push(variable); SlotKind::Variable(self.variables.len() - 1) }
                    (None, Some(effect)) => { self.effects.push(effect); SlotKind::Effect(self.effects.len() - 1) }
                    (None, None) => return Err("lua-host-journal".into()),
                };
                self.charges.push(charge);
                self.slots.push(Slot { kind, due: false });
                self.slots.len() - 1
            }
        };
        if stores && !self.slots[at].due {
            self.slots[at].due = true;
            self.due.push(Due::Slot(at));
        }
        Ok((replaced, edit))
    }

    /// The writes to store now, or with `timer` those that precede the last `sleep()` call. An `editOutput` batch keeps
    /// the lorebook until it ends, and `fields` hands it over.
    fn take_due(&mut self, timer: bool, fields: bool, budget: &Budget) -> Result<Vec<Effect>, IrError> {
        let count = if timer { self.armed } else { self.due.len() };
        self.armed = 0;
        let (mut stored, mut records) = (Vec::new(), Vec::new());
        for due in self.due.drain(..count) {
            let (operation, effect) = match &due {
                Due::Slot(at) => {
                    self.slots[*at].due = false;
                    match self.slots[*at].kind {
                        SlotKind::Variable(index) => (Some(&self.variables[index]), None),
                        SlotKind::Effect(index) => (None, Some(&self.effects[index])),
                    }
                }
                Due::Variable(operation) => (Some(operation), None),
                Due::Record(effect) => (None, Some(effect)),
            };
            if let Some(operation) = operation { stored.push(operation.copy_effect(budget)?); }
            if let Some(effect) = effect.filter(|effect| fields || matches!(effect, Effect::CharacterField { .. })) { records.push(effect.copy(budget)?); }
        }
        stored.append(&mut records);
        Ok(stored)
    }

    fn writes_lore(&self) -> bool { self.effects.iter().any(|effect| matches!(effect, Effect::ChatField { .. })) }

    /// Moves the message edits to where `moved` has them in the list another writer stored.
    fn follow(&mut self, moved: Vec<Effect>) {
        self.places.forget_messages();
        for (own, moved) in self.effects.iter_mut().filter(|effect| matches!(effect, Effect::Message(_))).zip(moved) { *own = moved; }
    }

    /// Whether the variable `name`, which another writer has changed, is now that writer's. A write that is not stored yet
    /// comes after the other one.
    fn yields(&self, name: &Text) -> bool {
        let written = || self.slots.iter().filter_map(|slot| match slot.kind {
            SlotKind::Variable(index) if self.variables[index].writes(name) => Some((slot.due, &self.variables[index])),
            _ => None,
        });
        if written().any(|(due, _)| due) || self.due.iter().any(|due| matches!(due, Due::Variable(operation) if operation.writes(name))) {
            return false;
        }
        // The reply does not repeat what the store no longer holds.
        for (_, operation) in written() { operation.take_effect(); }
        true
    }

    /// Puts the value another writer gave a field of the character over the earlier ones here. A later listener can write
    /// the field again.
    fn yield_field(&mut self, stored: &Effect, budget: &Budget) -> Result<(), IrError> {
        let (Effect::CharacterField { field, .. } | Effect::CharacterValue { field, .. }) = stored else { return Ok(()) };
        let due = self.due.iter_mut().filter_map(|due| match due { Due::Record(effect) => Some(effect), _ => None });
        for own in self.effects.iter_mut().chain(due) {
            if matches!(own, Effect::CharacterField { field: own, .. } | Effect::CharacterValue { field: own, .. } if own == field) { *own = stored.copy(budget)?; }
        }
        Ok(())
    }
}

struct Journal { budget: Budget, saved: SavedEdits }
struct Prepared { edit: Edit, effect: Option<Effect>, variable: Option<RawOperation>, charge: Charge }
type ActiveJournal = Rc<RefCell<Option<Rc<RefCell<Journal>>>>>;

impl Journal {
    fn new(budget: &Budget) -> Rc<RefCell<Self>> { Rc::new(RefCell::new(Self { budget: budget.clone(), saved: SavedEdits::default() })) }
    fn take(&mut self) -> SavedEdits { std::mem::take(&mut self.saved) }
}

fn prepare(journal: &ActiveJournal, edit: Edit) -> Result<Prepared, String> {
    use crate::persistent_store::script_access::owned_value_bytes;
    let current = journal.borrow().as_ref().cloned().ok_or("lua-host-journal")?;
    let current = current.borrow();
    let payload = match &edit {
        Edit::Variable { key, value: Assigned::Text(value) } => key.capacity().saturating_add(value.capacity()),
        Edit::Variable { key, .. } => key.capacity(),
        Edit::RawVariable { key, value } => key.owned_bytes() + match value { Assigned::Text(value) => value.capacity(), _ => 0 },
        Edit::MessageData { data, .. } => data.capacity(),
        Edit::Append { data, chat_id, .. } | Edit::Insert { data, chat_id, .. } => data.capacity().saturating_add(chat_id.capacity()),
        Edit::Replace { messages } => messages.capacity().saturating_mul(std::mem::size_of::<serde_json::Value>())
            .saturating_add(messages.iter().map(owned_value_bytes).sum::<usize>()),
        Edit::CharacterField { value, .. } => value.capacity().saturating_mul(2),
        Edit::LocalLore { value } => owned_value_bytes(value),
        _ => 0,
    };
    let overhead = 4 * (std::mem::size_of::<Edit>() + std::mem::size_of::<Effect>() + std::mem::size_of::<Charge>());
    let charge = current.budget.reserve_owned(payload.saturating_add(overhead)).map_err(|_| "lua-host-limit".to_owned())?;
    let effect = edit_effects(std::slice::from_ref(&edit), &current.budget).map_err(|_| "lua-host-limit".to_owned())?
        .pop().ok_or("lua-host-journal")?;
    Ok(Prepared { edit, effect: Some(effect), variable: None, charge })
}


fn prepare_raw(journal: &ActiveJournal, operation: &RawOperation) -> Result<Prepared, String> {
    let current = journal.borrow().as_ref().cloned().ok_or("lua-host-journal")?;
    let current = current.borrow();
    let key_bytes = operation.key.text_units().map_or(0, |key| key.len().saturating_mul(3));
    let value_bytes = match &operation.value {
        Assigned::Text(value) => value.capacity().saturating_mul(2),
        Assigned::Structured { input, .. } => input.text_units().map_or(0, |units| units.len().saturating_mul(4)),
        _ => 0,
    };
    let overhead = 4 * (std::mem::size_of::<Edit>() + std::mem::size_of::<Effect>()
        + std::mem::size_of::<Charge>() + std::mem::size_of::<RawOperation>());
    let charge = current.budget.reserve_owned(key_bytes.saturating_add(value_bytes).saturating_add(overhead))
        .map_err(|_| "lua-host-limit".to_owned())?;
    current.budget.work(operation.key.text_units().map_or(1, |key| key.len().saturating_add(1)))
        .map_err(|_| "lua-host-limit".to_owned())?;
    let edit = match operation.key.text_units().and_then(|key| String::from_utf16(key).ok()) {
        Some(key) => Edit::Variable { key, value: operation.value.clone() },
        None => Edit::RawVariable { key: operation.key.clone(), value: operation.value.clone() },
    };
    Ok(Prepared { edit, effect: None, variable: Some(operation.clone()), charge })
}

// `raw` keeps a write under a key that is not text, named by its string form as `'$' + key` names it in TypeScript.
fn legacy_variable_effects(saved: &mut SavedEdits, edits: &[Edit], raw: bool) -> Result<(), String> {
    let variable_count = edits.iter().filter(|edit| matches!(edit, Edit::Variable { .. } | Edit::RawVariable { .. })).count();
    if saved.variables.len() != variable_count || saved.effects.len() != edits.len() - variable_count {
        return Err("lua-host-journal".into());
    }
    // The journal admitted these output slots before publication. Merge prepared owners without reconversion.
    let mut chronological = Vec::with_capacity(edits.len());
    let mut effects = std::mem::take(&mut saved.effects).into_iter();
    let mut variables = saved.variables.iter();
    for edit in edits {
        match edit {
            Edit::Variable { .. } | Edit::RawVariable { .. } => {
                if let Some(operation) = variables.next() {
                    if raw || operation.local || operation.key.text_units().is_some() {
                        if let Some(effect) = operation.take_effect() { chronological.push(effect); }
                    }
                }
            },
            _ => if let Some(effect) = effects.next() { chronological.push(effect); },
        }
    }
    saved.effects = chronological;
    Ok(())
}

fn record_edit(journal: &ActiveJournal, edits: &Rc<RefCell<Vec<Edit>>>, prepared: Prepared) -> Result<(), String> {
    let current = journal.borrow().as_ref().cloned().ok_or("lua-host-journal")?;
    let mut current = current.borrow_mut();
    let (replaced, edit) = current.saved.record(prepared)?;
    let mut edits = edits.borrow_mut();
    match replaced {
        Some(at) => edits[at - current.saved.first] = edit,
        None => edits.push(edit),
    }
    Ok(())
}

/// What a host name of `scriptings.ts` does here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gate {
    /// Served locally by the registered host functions.
    Served,
    /// Served by the owner on every call, without a permission key.
    Always,
    /// Served by the owner when the first argument is a `ScriptingSafeIds` key, otherwise refused as TS refuses it.
    Safe,
    /// Served by the owner when the first argument is a `ScriptingLowLevelIds` key, otherwise refused as TS refuses it.
    LowLevel,
    /// `LLMMain` and `axLLMMain` parse their prompt before the low-level check, so a prompt that does not parse throws
    /// without a `ScriptingLowLevelIds` key too.
    ParsedPrompt,
    /// `logMain`: `JSON.parse(value)` is all a call observes. What it throws on raises inside the handler as TS's
    /// SyntaxError does.
    Log,
    /// `stopChat`: sets the stop of a call holding a `ScriptingSafeIds` key. Every edit batch ignores it.
    Stop,
    /// A character or local lorebook write of a call holding a `ScriptingSafeIds` key: served where the records accept
    /// it (a send's preparation), declined elsewhere.
    Record,
}

/// Every host name `scriptings.ts` declares for Lua, with whether it is `async`, in declaration order.
pub(crate) const HOST_API: [(&str, bool, Gate); 54] = [
    ("getChatVar", false, Gate::Served), ("setChatVar", false, Gate::Served), ("setChatVarChanged", false, Gate::Served),
    ("getGlobalVar", false, Gate::Served), ("stopChat", false, Gate::Stop), ("alertError", false, Gate::Safe),
    ("alertNormal", false, Gate::Safe), ("alertInput", false, Gate::Safe), ("alertSelect", false, Gate::Safe),
    ("alertConfirm", false, Gate::Safe), ("getChatMain", false, Gate::Served), ("getChatData", false, Gate::Served),
    ("getChatRole", false, Gate::Served), ("getRecentChatsMain", false, Gate::Served), ("setChat", false, Gate::Served),
    ("setChatRole", false, Gate::Served), ("cutChat", false, Gate::Served), ("removeChat", false, Gate::Served),
    ("addChat", false, Gate::Served), ("insertChat", false, Gate::Served), ("getTokens", true, Gate::Safe),
    ("getChatLength", false, Gate::Served), ("getFullChatMain", false, Gate::Served), ("sleep", false, Gate::Safe),
    ("cbs", false, Gate::Served), ("setFullChatMain", false, Gate::Served), ("logMain", false, Gate::Log),
    ("reloadDisplay", false, Gate::Safe), ("reloadChat", false, Gate::Safe), ("similarity", true, Gate::LowLevel),
    ("request", true, Gate::LowLevel), ("generateImage", true, Gate::LowLevel), ("getCharacterImageMain", true, Gate::Always),
    ("getPersonaImageMain", true, Gate::Always), ("hash", true, Gate::Served), ("LLMMain", true, Gate::ParsedPrompt),
    ("simpleLLM", true, Gate::LowLevel), ("getName", false, Gate::Served), ("setName", false, Gate::Record),
    ("getDescription", false, Gate::Served), ("setDescription", false, Gate::Record), ("getCharacterFirstMessage", false, Gate::Served),
    ("setCharacterFirstMessage", false, Gate::Record), ("getPersonaName", false, Gate::Served),
    ("getPersonaDescription", false, Gate::Served), ("getAuthorsNote", false, Gate::Served),
    ("getBackgroundEmbedding", false, Gate::Served), ("setBackgroundEmbedding", false, Gate::Record),
    ("getLoreBooksMain", false, Gate::Served), ("upsertLocalLoreBook", false, Gate::Record), ("loadLoreBooksMain", true, Gate::LowLevel),
    ("axLLMMain", true, Gate::ParsedPrompt), ("getCharacterLastMessage", false, Gate::Served), ("getUserLastMessage", false, Gate::Served),
];

/// The history writes `restructure` serves beside `SCALAR_API`.
pub(super) const EDIT_API: [&str; 5] = ["cutChat", "addChat", "removeChat", "insertChat", "setFullChatMain"];
pub(super) const RECORD_API: [&str; 12] = ["cbs", "getLoreBooksMain", "getGlobalVar", "getName", "getDescription", "getCharacterFirstMessage", "getPersonaName",
    "getPersonaDescription", "getAuthorsNote", "getCharacterLastMessage", "getUserLastMessage", "getBackgroundEmbedding"];

/// The [`Gate::Record`] writes, each with the character field it writes; `upsertLocalLoreBook` writes the chat's
/// `localLore`.
pub(crate) const RECORD_WRITE_API: [(&str, &str); 5] = [("setName", "name"), ("setDescription", "desc"),
    ("setCharacterFirstMessage", "firstMessage"), ("setBackgroundEmbedding", "backgroundHTML"), ("upsertLocalLoreBook", "localLore")];

/// Calls served by the owner. Without a channel or the required capability an authorized call fails in the script.
pub(crate) const OWNER_API: [&str; 16] = ["sleep", "request", "generateImage", "alertNormal", "alertError", "alertInput", "alertSelect",
    "alertConfirm", "similarity", "getTokens", "loadLoreBooksMain", "getCharacterImageMain", "getPersonaImageMain",
    "LLMMain", "axLLMMain", "simpleLLM"];

/// The [`OWNER_API`] calls that ask a model.
pub(crate) const MODEL_API: [&str; 3] = ["LLMMain", "axLLMMain", "simpleLLM"];

/// Calls that only ask the page to draw again.
pub(crate) const REDRAW_API: [&str; 2] = ["reloadDisplay", "reloadChat"];

/// A call the running Lua makes of the request's owner.
#[derive(Debug)]
pub(crate) enum HostCall {
    /// A `sleep` timer due at this instant.
    Sleep { due: Instant },
    Page(PageCall),
    Similarity { source: Text, values: Vec<Text> },
    /// A missing or non-string URL still consumes a request attempt.
    Request(Option<Text>),
    Tokens(Text),
    Model(Box<ModelCall>),
    /// Draw every message again, or the one `reloadChat` names. Nothing waits for the answer.
    Redraw(Option<serde_json::Value>),
    /// Commit these writes before dispatch. None acknowledges a timer the VM already owns.
    OutputWait(Option<Box<HostCall>>, Vec<Effect>),
    /// What other writers stored since the script's last wait. `edits` are the message edits of the script so far, and
    /// `lore` is unset for one that wrote the chat's lorebook.
    Reread { edits: Vec<Effect>, lore: bool },
}

/// The owner's answer to a [`HostCall`].
#[derive(Debug)]
pub(crate) enum HostAnswer {
    /// The timer is due.
    Elapsed,
    Page(HostReply),
    Similarity(HostReply),
    SimilarityError(Text),
    Request(Text),
    Tokens(u32),
    TokensError(Text),
    /// The JSON text of a model's reply.
    Model(Text),
    /// The reply `simpleLLM` returns as an object.
    ModelObject { success: bool, result: HostValue },
    /// The model request threw an Error of this message.
    ModelError(Text),
    /// The answer of [`HostCall::Reread`]. After a message list come the script's edits where they stand in it, as many as
    /// it has. `cloned` is set for the script of a trigger, whose macros read the trigger's own description and lorebook
    /// of the character.
    Stored { effects: Vec<Effect>, cloned: bool },
    /// The call needed a message of the chat that could not be read, which ends the script.
    Unread,
}

/// A host call with where its one answer goes.
pub(crate) struct NestedCall {
    pub call: HostCall,
    pub answer: mpsc::Sender<HostAnswer>,
    /// The job channel spans multiple listeners. Only the current handler owns its bridge.
    pub handler: std::sync::Weak<()>,
}

/// The job's queue of calls the owner has not taken yet. A full queue holds the script until there is room.
pub(crate) const CALL_QUEUE: usize = 256;
/// A script that keeps starting calls without awaiting them must end. No handler has this many results to use.
const MAX_PROMISES: usize = 1 << 16;
/// Nothing waits for a notice, so only their number keeps a loop of them from filling the owner's memory. No script shows a
/// person this many.
const MAX_NOTICES: usize = 1 << 12;
/// A message index is a whole number. A longer text names no message.
const MAX_INDEX_TEXT: usize = 32;
pub(crate) type HostCalls = mpsc::SyncSender<NestedCall>;

/// How often a wait for the owner looks for a hard stop of the send or a shutdown.
const WAIT_POLL: Duration = Duration::from_millis(20);
/// The owner empties its queue quickly, so a script waits for room in short steps.
const ROOM_POLL: Duration = Duration::from_millis(1);

/// What a run's waits for the owner need: the channel, the shutdown and the send's budget, whose hard stop ends them.
struct Bridge {
    calls: HostCalls,
    handler: Arc<()>,
    interactions: bool,
    shutdown: Cancellation,
    budget: Budget,
    pending: Vec<(u32, mpsc::Receiver<HostAnswer>)>,
    output: Option<OutputWrites>,
    /// The conversation the run reads again after a wait, for an owner that knows what others stored.
    reread: bool,
    source: Option<Rc<dyn Conversation>>,
    /// Why this host ended the script during a call that can only report a cancellation.
    stopped: Cell<Option<&'static str>>,
    /// This host ended the script because nobody waits for it any more.
    cancelled: Cell<bool>,
    notices: usize,
}

struct OutputWrites {
    // None for editOutput, whose chat edits (including local lore) stay in the batch until completion.
    trigger_prior: Option<Vec<Effect>>,
    journal: Rc<RefCell<Journal>>,
}

impl OutputWrites {
    fn new(journal: &Rc<RefCell<Journal>>, trigger_prior: Option<Vec<Effect>>) -> Self {
        Self { trigger_prior, journal: journal.clone() }
    }
}

/// The current request's channel to its owner.
#[derive(Clone)]
pub(super) struct OwnerCalls {
    pub calls: HostCalls,
    /// [`super::lua_thread::LuaJob::interactions`].
    pub interactions: bool,
    /// [`super::lua_thread::LuaJob::reread`].
    pub reread: bool,
}

fn bridge(calls: &Option<OwnerCalls>, shutdown: &Cancellation, budget: &Budget) -> Option<Bridge> {
    calls.clone().map(|OwnerCalls { calls, interactions, reread }| Bridge {
        calls, handler: Arc::new(()), interactions, shutdown: shutdown.clone(), budget: budget.clone(), pending: Vec::new(), output: None,
        reread, source: None, stopped: Cell::new(None), cancelled: Cell::new(false), notices: 0,
    })
}

/// A message inside the chat could not be read, so the current call ends the script.
fn unread(bridge: &Rc<RefCell<Option<Bridge>>>) {
    if let Some(current) = bridge.borrow().as_ref() { current.stopped.set(Some("lua-history-read")); }
}

/// Notes what this host is about to tell the engine, which could say it on its own as well.
fn noted<T: PartialEq>(bridge: &Rc<RefCell<Option<Bridge>>>, answer: T, cancelled: &T) -> T {
    if answer == *cancelled {
        if let Ok(bridge) = bridge.try_borrow() { if let Some(current) = bridge.as_ref() { current.cancelled.set(true); } }
    }
    answer
}

/// The owner's answer to `call`, which the Lua thread waits for; a hard stop of the send, a shutdown or an owner that
/// stopped waiting ends the wait as cancelled.
fn ask_owner(bridge: &Rc<RefCell<Option<Bridge>>>, call: HostCall) -> Option<HostAnswer> {
    let mut current = bridge.try_borrow_mut().ok()?;
    let current = current.as_mut()?;
    let call = current.output_wait(call).ok()?;
    send_and_wait(current, call)
}

/// [`Bridge::reread`] after an answer of [`ask_owner`]. False when the send ended first.
fn reread(bridge: &Rc<RefCell<Option<Bridge>>>) -> bool {
    bridge.try_borrow().is_ok_and(|current| current.as_ref().is_some_and(Bridge::reread))
}

fn send_and_wait(current: &Bridge, call: HostCall) -> Option<HostAnswer> {
    let answered = current.send(call)?;
    let Bridge { shutdown, budget, .. } = current;
    loop {
        match answered.recv_timeout(WAIT_POLL) {
            Ok(answer) => return Some(answer),
            Err(mpsc::RecvTimeoutError::Timeout) if shutdown.is_cancelled() || matches!(budget.check(), Err(IrError::Cancelled)) => return None,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

pub(super) fn host_text(arg: &GateArgument, budget: &Budget) -> Result<Text, IrError> {
    match arg {
        GateArgument::String(bytes) => Text::from_units(&js_string_units(bytes), budget),
        GateArgument::Boolean(value) => Text::from_str(if *value { "true" } else { "false" }, budget),
        GateArgument::Number(value) => risunest_ir::num::number_to_text(*value, budget),
        GateArgument::Nil | GateArgument::Other => Text::from_str("", budget),
    }
}

fn redraw(bridge: &Rc<RefCell<Option<Bridge>>>, name: &str, arguments: &[GateArgument]) -> Gated {
    let row = (name == "reloadChat").then(|| match arguments.get(1) {
        Some(GateArgument::Number(index)) if index.fract() == 0.0 && index.abs() < 9e15 => serde_json::json!(*index as i64),
        Some(GateArgument::String(bytes)) if bytes.len() <= MAX_INDEX_TEXT => String::from_utf8_lossy(bytes).into_owned().into(),
        _ => serde_json::Value::Null,
    });
    // No message is known by another index.
    if row == Some(serde_json::Value::Null) { return Gated::Refused; }
    // Without an owner there is nothing to draw again.
    if let Ok(bridge) = bridge.try_borrow() { if let Some(current) = bridge.as_ref() { let _ = current.send(HostCall::Redraw(row)); } }
    Gated::Refused
}

impl Bridge {
    /// Queues `call` once the owner has room. `None` when the send ended first.
    fn send(&self, call: HostCall) -> Option<mpsc::Receiver<HostAnswer>> {
        let (answer, answered) = mpsc::channel();
        let mut request = NestedCall { call, answer, handler: Arc::downgrade(&self.handler) };
        loop {
            if self.shutdown.is_cancelled() || self.budget.check().is_err() { return None; }
            match self.calls.try_send(request) {
                Ok(()) => return Some(answered),
                Err(mpsc::TrySendError::Disconnected(_)) => return None,
                Err(mpsc::TrySendError::Full(unsent)) => {
                    request = unsent;
                    std::thread::park_timeout(ROOM_POLL);
                }
            }
        }
    }

    fn output_effects(&mut self, timer: bool) -> Result<Vec<Effect>, IrError> {
        let Some(output) = &mut self.output else { return Ok(Vec::new()); };
        // The normal Lua reply still carries these edits for subsequent trigger reads.
        let mut effects = output.trigger_prior.as_mut().map(std::mem::take).unwrap_or_default();
        let due = output.journal.borrow_mut().saved.take_due(timer, output.trigger_prior.is_some(), &self.budget);
        effects.extend(due.inspect_err(|error| {
            if *error != IrError::Cancelled { self.stopped.set(Some("lua-host-limit")); }
        })?);
        Ok(effects)
    }

    /// Reads what other writers stored while the script waited. Without such a change nothing happens.
    fn reread(&self) -> bool {
        let (true, Some(source), Some(output)) = (self.reread, &self.source, &self.output) else { return true };
        let (edits, lore) = {
            let saved = &output.journal.borrow().saved;
            let edits = saved.effects.iter().filter(|effect| matches!(effect, Effect::Message(_)));
            (edits.map(|effect| effect.copy(&self.budget)).collect::<Result<Vec<_>, _>>(), !saved.writes_lore())
        };
        let Ok(edits) = edits else { return false };
        let count = edits.len();
        let Some(HostAnswer::Stored { mut effects, cloned }) = send_and_wait(self, HostCall::Reread { edits, lore }) else { return false };
        let observe = |effect: &Effect| source.observe(effect, cloned)
            .inspect_err(|error| if error == "lua-history-read" { self.stopped.set(Some("lua-history-read")); }).is_ok();
        let observed = effects.iter().position(|effect| matches!(effect, Effect::ObservedHistory { .. } | Effect::Message(MessageEdit::Replace { .. })));
        if let Some(position) = observed {
            let moved = &effects[position + 1..];
            if moved.len() != count || !moved.iter().all(|effect| matches!(effect, Effect::Message(_))) { return false; }
        }
        let read = effects.iter().all(|effect| {
            let reads = match effect { Effect::ChatVariable { name, .. } => output.journal.borrow().saved.yields(name), _ => true };
            // The trigger of a script keeps the script's description in its own copy.
            (cloned || output.journal.borrow_mut().saved.yield_field(effect, &self.budget).is_ok())
                && (!reads || observe(effect))
        });
        if let Some(list) = observed {
            output.journal.borrow_mut().saved.follow(effects.split_off(list + 1));
        }
        read
    }

    fn output_wait(&mut self, call: HostCall) -> Result<HostCall, IrError> {
        let effects = self.output_effects(matches!(call, HostCall::Sleep { .. }))?;
        if effects.is_empty() { return Ok(call); }
        Ok(HostCall::OutputWait(Some(Box::new(call)), effects))
    }

    fn interaction(&mut self, name: &str, args: &[GateArgument], list: Option<&[GateArgument]>, sequence: &Cell<u32>)
        -> Result<Interaction, IrError> {
        if !self.interactions { return Ok(Interaction::Thrown(utf16(&unavailable(name)))); }
        if self.shutdown.is_cancelled() { return Ok(Interaction::Cancelled); }
        self.budget.check()?;
        let notice = matches!(name, "alertNormal" | "alertError");
        self.notices += usize::from(notice);
        if self.notices > MAX_NOTICES { return Ok(self.ends(TOO_MANY_NOTICES)); }
        if self.pending.len() >= MAX_PROMISES { return Ok(self.ends(TOO_MANY_CALLS)); }
        let text = |arg: &GateArgument| host_text(arg, &self.budget);
        let message = || text(&args[1]).map(Value::Text);
        let call = match name {
            "alertNormal" => HostCall::Page(PageCall::Normal(message()?)),
            "alertError" => HostCall::Page(PageCall::Error(message()?)),
            "alertInput" => HostCall::Page(PageCall::Input { message: message()?, default: match &args[2] {
                GateArgument::Nil | GateArgument::Other => None,
                value => Some(Value::Text(text(value)?)),
            } }),
            "alertConfirm" => HostCall::Page(PageCall::Confirm(message()?)),
            "alertSelect" => {
                // An empty table reaches TypeScript as an object, which has no `join`. A dialog without choices could not be answered.
                let Some(list) = list.filter(|list| !list.is_empty()) else { return Ok(Interaction::Rejected(utf16("msg.join is not a function"))); };
                let options = list.iter().map(|arg| text(arg).map(Value::Text)).collect::<Result<_, _>>()?;
                HostCall::Page(PageCall::Select { options, display: Value::Undefined })
            }
            "getCharacterImageMain" | "getPersonaImageMain" =>
                HostCall::Page(PageCall::GetMainImage { persona: name == "getPersonaImageMain" }),
            "request" => HostCall::Request(match &args[1] {
                url @ GateArgument::String(_) => Some(text(url)?),
                _ => None,
            }),
            "getTokens" => HostCall::Tokens(text(&args[1])?),
            "similarity" => {
                let Some(list) = list else { return Ok(Interaction::Rejected(utf16("Expected a list of texts"))); };
                HostCall::Similarity { source: text(&args[1])?, values: list.iter().map(text).collect::<Result<_, _>>()? }
            }
            _ => return Ok(Interaction::Thrown(utf16(&unavailable(name)))),
        };
        let call = match call {
            HostCall::Tokens(_) if self.output.as_ref().is_some_and(|output| output.trigger_prior.is_none()) => self.output_wait(call)?,
            HostCall::Request(_) | HostCall::Similarity { .. } | HostCall::Page(_) => self.output_wait(call)?,
            other => other,
        };
        let Some(answered) = self.send(call) else { return Ok(Interaction::Cancelled); };
        if notice { return Ok(Interaction::Done); }
        Ok(self.awaits(answered, sequence))
    }

    /// Ends the script for the reason `label` names.
    fn ends(&self, label: &'static str) -> Interaction {
        self.stopped.set(Some(label));
        Interaction::Cancelled
    }

    fn awaits(&mut self, answered: mpsc::Receiver<HostAnswer>, sequence: &Cell<u32>) -> Interaction {
        let id = sequence.get().wrapping_add(1);
        sequence.set(id);
        self.pending.push((id, answered));
        Interaction::Pending(id)
    }

    fn model(&mut self, call: ModelCall, sequence: &Cell<u32>) -> Result<Interaction, IrError> {
        if self.shutdown.is_cancelled() { return Ok(Interaction::Cancelled); }
        if self.pending.len() >= MAX_PROMISES { return Ok(self.ends(TOO_MANY_CALLS)); }
        let call = self.output_wait(HostCall::Model(Box::new(call)))?;
        let Some(answered) = self.send(call) else { return Ok(Interaction::Cancelled); };
        Ok(self.awaits(answered, sequence))
    }

    fn wait(&mut self, due: Option<Instant>) -> InteractionReply {
        let reply = self.answered(due);
        if matches!(reply, InteractionReply::Cancelled) || self.reread() { reply } else { InteractionReply::Cancelled }
    }

    // The owner may still be answering an earlier dialog when a timer is due. Wake for either.
    fn answered(&mut self, due: Option<Instant>) -> InteractionReply {
        // With another promise pending, the VM waits here instead of using the owner's timer.
        if due.is_some() {
            let Ok(effects) = self.output_effects(true) else { return InteractionReply::Cancelled; };
            if !effects.is_empty() && !matches!(send_and_wait(self, HostCall::OutputWait(None, effects)), Some(HostAnswer::Elapsed)) {
                return InteractionReply::Cancelled;
            }
        }
        loop {
            if self.shutdown.is_cancelled() || matches!(self.budget.check(), Err(IrError::Cancelled)) {
                return InteractionReply::Cancelled;
            }
            let wait = due.map_or(WAIT_POLL, |at| at.saturating_duration_since(Instant::now()).min(WAIT_POLL));
            let Some((_, first)) = self.pending.first() else { return InteractionReply::Cancelled; };
            let ready = self.pending.iter().enumerate().find_map(|(index, (_, receiver))| match receiver.try_recv() {
                Ok(reply) => Some((index, Some(reply))),
                Err(mpsc::TryRecvError::Disconnected) => Some((index, None)),
                Err(mpsc::TryRecvError::Empty) => None,
            });
            let (index, reply) = match ready {
                Some((index, Some(reply))) => (index, reply),
                Some((_, None)) => return InteractionReply::Cancelled,
                // A loop awaiting sleep(0) must still observe replies queued while another dialog is open.
                None if wait.is_zero() => return InteractionReply::Timer,
                None => match first.recv_timeout(wait) {
                    Ok(reply) => (0, reply),
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return InteractionReply::Cancelled,
                }
            };
            let (id, _) = self.pending.remove(index);
            return match reply {
                HostAnswer::Request(value) | HostAnswer::Model(value) | HostAnswer::Page(HostReply::Value(Value::Text(value))) =>
                    InteractionReply::Text(id, units(&value)),
                HostAnswer::Page(HostReply::Value(Value::Bool(value))) => InteractionReply::Boolean(id, value),
                HostAnswer::Similarity(HostReply::Value(Value::Array(values))) => {
                    let mut texts = Vec::with_capacity(values.as_slice().len());
                    for value in values.as_slice() {
                        let Value::Text(value) = value else { return InteractionReply::Cancelled; };
                        texts.push(units(value));
                    }
                    InteractionReply::List(id, texts)
                }
                HostAnswer::Tokens(count) => InteractionReply::Integer(id, i64::from(count)),
                HostAnswer::ModelObject { success, result } =>
                    InteractionReply::Value(id, HostValue::Fields(vec![("success".into(), HostValue::Boolean(success)), ("result".into(), result)])),
                HostAnswer::SimilarityError(message) | HostAnswer::TokensError(message) | HostAnswer::ModelError(message) =>
                    InteractionReply::Error(id, units(&message)),
                HostAnswer::Page(HostReply::Failed { message }) | HostAnswer::Similarity(HostReply::Failed { message }) =>
                    InteractionReply::Rejected(id, units(&message)),
                HostAnswer::Unread => { self.stopped.set(Some("lua-history-read")); InteractionReply::Cancelled }
                _ => InteractionReply::Cancelled,
            };
        }
    }
}

/// What a call says that the running stage has no service for.
fn unavailable(name: &str) -> String { format!("{name} is not available here") }

/// `LLMMain`, `axLLMMain` or `simpleLLM`. The first two parse their prompt before the key check, so a call without the
/// key can still throw.
fn model_call(name: &str, args: &[GateArgument], binding: &Rc<RefCell<Option<Binding>>>, bridge: &Rc<RefCell<Option<Bridge>>>,
    sequence: &Cell<u32>) -> Result<Interaction, IrError> {
    let (source, budget) = {
        let Some(current) = binding.try_borrow().ok().and_then(|current| current.as_ref().cloned()) else { return Ok(Interaction::Refused); };
        (current.source.clone(), current.budget.clone())
    };
    let prompt = if name == "simpleLLM" { None } else {
        let Some(prompt) = lua_model_call::prompt(&args[1], &budget)? else {
            return Ok(Interaction::Thrown(utf16("The prompt is not valid JSON")));
        };
        Some(prompt)
    };
    if !holds_key(binding, args, true) { return Ok(Interaction::Refused); }
    let failed = |what: &str| Ok(Interaction::Thrown(utf16(&format!("{name}: {what} cannot be read"))));
    if !bridge.borrow().as_ref().is_some_and(|current| current.interactions) { return Ok(Interaction::Thrown(utf16(&unavailable(name)))); }
    let mut rendered = Vec::new();
    for text in source.model_texts() {
        let value = match source.expand_cbs(text, &budget) {
            Ok(value) => value,
            Err(error) if error == "lua-history-read" => { unread(bridge); return Ok(Interaction::Cancelled) }
            Err(_) => return failed("the prompt of the preset"),
        };
        rendered.push((text.copy(&budget)?, value));
    }
    let mut bridge = bridge.borrow_mut();
    let Some(current) = bridge.as_mut() else { return Ok(Interaction::Refused); };
    let arguments = match prompt {
        Some(prompt) => lua_model_call::chat(prompt, &args[2], &args[3], name == "axLLMMain", &budget)?,
        None => lua_model_call::simple(&args[1], &budget)?,
    };
    let mut call = match arguments {
        Arguments::Call(call) => call,
        Arguments::Answer(text) => return Ok(Interaction::Resolved(units(&text))),
        Arguments::Thrown(message) => return Ok(Interaction::Thrown(utf16(message))),
    };
    let named = source.read_records(&budget, &mut |records| {
        if let Some(Value::Text(name)) = records.field("character", "name")? { call.character_name = Some(name); }
        Ok(())
    });
    if named.is_err() { return failed("the character"); }
    let Ok(view) = source.request_view(&budget) else { return failed("the chat"); };
    call.view = view.map(Box::new);
    call.rendered = rendered;
    current.model(call, sequence)
}

// The selector uses the invocation's live CBS overlay. Only token counts cross the owner channel.
fn load_lore(current: &Binding, reserve: &GateArgument, bridge: &Rc<RefCell<Option<Bridge>>>,
    journal: &ActiveJournal, edits: &Rc<RefCell<Vec<Edit>>>) -> Result<Text, String> {
    let budget = &current.budget;
    let source = &current.source;
    let ir = |error: IrError| format!("ir: {error:?}");
    let reserve = match reserve {
        GateArgument::Nil | GateArgument::Other => None,
        GateArgument::Number(value) => Some(*value),
        GateArgument::Boolean(value) => Some(f64::from(u8::from(*value))),
        value => Some(risunest_ir::num::to_number(&host_text(value, budget).map_err(ir)?, budget).map_err(ir)?),
    };
    let (input, max_context, rng, _rows) = source.lore_input(budget)?;
    crate::native_generation::lua_lore::load((input, max_context, rng), reserve, budget,
        |input| source.expand_lore_count(input, budget),
        |input| source.expand_cbs(input, budget),
        |effect| {
            let mut prepared = None;
            source.apply_lore(effect, &mut |operation| {
                prepared = Some(prepare_raw(journal, operation)?);
                Ok(())
            })?;
            record_edit(journal, edits, prepared.ok_or("lua-host-journal")?)
        },
        |text| match ask_owner(bridge, HostCall::Tokens(text.copy(budget).map_err(ir)?)) {
            Some(HostAnswer::Tokens(count)) => Ok(count),
            Some(HostAnswer::TokensError(message)) => Err(format!("lua-script-error:{}", String::from_utf16_lossy(&units(&message)))),
            _ => Err("lua-host-cancelled".into()),
        })
}

type ImageOptions = (Option<Text>, Option<Value>);

/// The orientation and the other options of `generateImage` as the page takes them, or the text the script gets back for
/// options TS refuses.
fn image_options(options: &VariableValue, budget: &Budget) -> Result<Result<ImageOptions, Vec<u16>>, String> {
    let ir = |error: IrError| format!("ir: {error:?}");
    let name = |name: &str| Text::from_str(name, budget).map_err(ir);
    let orientation = match options.property("orientation")? {
        None => None,
        Some(value) => match ["landscape", "portrait"].into_iter().find(|name| value.text_units() == Some(utf16(name).as_slice())) {
            Some(orientation) => Some(name(orientation)?),
            None => {
                let given = storage_key(&value, budget)?;
                return Ok(Err(utf16("Error: Image orientation must be landscape or portrait, received ").into_iter().chain(given.units()).collect()));
            }
        },
    };
    let characters = options.property("characters")?;
    let items = characters.as_ref().and_then(VariableValue::items);
    if characters.is_some_and(|characters| items.is_none() && !characters.is_empty_object()) {
        return Ok(Err(utf16("Error: Image characters must be a list with no gaps or named keys")));
    }
    let tree = |value: VariableValue| -> Result<Value, String> {
        Assigned::variable(Some(value), LIMITS.values, budget)?.0.value(budget).map_err(ir)
    };
    let mut given = Value::Object(OwnedVec::new(budget).map_err(ir)?);
    let mut any = false;
    let mut give = |field: &str, value: Value| -> Result<(), String> {
        any = true;
        given.define(name(field)?, value, budget).map_err(ir)
    };
    if let Some(items) = items.filter(|items| !items.is_empty()) {
        let mut list = OwnedVec::new(budget).map_err(ir)?;
        for item in items {
            let mut character = Value::Object(OwnedVec::new(budget).map_err(ir)?);
            for field in ["prompt", "negative", "x", "y"] {
                if let Some(value) = item.property(field)? { character.define(name(field)?, tree(value)?, budget).map_err(ir)?; }
            }
            list.push(character).map_err(ir)?;
        }
        give("characters", Value::Array(list))?;
    }
    if let Some(Scalar::Boolean(coords)) = options.property("use_coords")?.and_then(|value| value.as_scalar()) {
        give("use_coords", Value::Bool(coords))?;
    }
    if let Some(value) = options.property("name")?.filter(|value| value.text_units().is_some_and(|name| !name.is_empty())) {
        give("name", tree(value)?)?;
    }
    Ok(Ok((orientation, any.then_some(given))))
}

fn image_call(args: &[GateArgument], options: &VariableValue, bridge: &Rc<RefCell<Option<Bridge>>>) -> Result<AsyncText, IrError> {
    let Some(budget) = bridge.borrow().as_ref().filter(|current| current.interactions).map(|current| current.budget.clone())
        else { return Ok(AsyncText::Rejected(utf16(&unavailable("generateImage")))); };
    let text = |arg: &GateArgument| host_text(arg, &budget);
    let (orientation, options) = match image_options(options, &budget) {
        Ok(Ok(options)) => options,
        Ok(Err(message)) => return Ok(AsyncText::Resolved(message)),
        Err(_) => {
            budget.check()?;
            return Ok(AsyncText::Rejected(utf16("generateImage: the options cannot be read")));
        }
    };
    let call = PageCall::Image { prompt: text(&args[1])?, negative: text(&args[2])?, orientation, options, v2: false };
    Ok(match ask_owner(bridge, HostCall::Page(call)).filter(|_| reread(bridge)) {
        Some(HostAnswer::Page(HostReply::Value(Value::Text(value)))) => AsyncText::Resolved(value.units().collect()),
        // The script goes on with the text TS gives it for a failed image.
        Some(HostAnswer::Page(HostReply::Failed { .. })) => {
            crate::native_log::log_global("warn", "lua", "lua-image-error".to_owned());
            AsyncText::Resolved(utf16("Error: Image generation failed"))
        }
        _ => AsyncText::Cancelled,
    })
}

/// `setTimeout(resolve, time)`'s WebIDL `long` timeout: ToNumber, then ToInt32, and 0 for a negative value. A table, a
/// function or a userdata counts as 0.
fn sleep_timeout(time: Option<&GateArgument>, budget: &Budget) -> Duration {
    let number = match time {
        None | Some(GateArgument::Nil | GateArgument::Other) => 0.0,
        Some(GateArgument::Boolean(value)) => f64::from(u8::from(*value)),
        Some(GateArgument::Number(value)) => *value,
        Some(GateArgument::String(bytes)) => Text::from_units(&js_string_units(bytes), budget)
            .and_then(|text| risunest_ir::num::to_number(&text, budget)).unwrap_or(f64::NAN),
    };
    Duration::from_millis(u64::try_from(risunest_ir::num::to_int32(number)).unwrap_or(0))
}

pub(super) fn ir_limits() -> IrLimits {
    IrLimits { max_owned_bytes: 512 << 20, max_json_bytes: 64 << 20, max_text_units: 64 << 20, max_values: 1 << 22, max_depth: 128, max_work: 1 << 36 }
}

/// `logMain`'s `JSON.parse(String(argument))`: served when it returns, and raised when it throws, as it does for a table
/// or a function. Text too long to read is taken as it is.
fn log_gate(arguments: &[GateArgument], budget: &Budget) -> Gated {
    const SYNTAX: &str = "SyntaxError: logMain argument is not valid JSON";
    let units = match arguments.first() {
        // A Lua nil reaches JS as null; no argument is `undefined`, which `JSON.parse` throws on.
        Some(GateArgument::Nil | GateArgument::Boolean(_)) => return Gated::Refused,
        Some(GateArgument::Number(value)) => return if value.is_finite() { Gated::Refused } else { Gated::Raised(SYNTAX.into()) },
        None | Some(GateArgument::Other) => return Gated::Raised(SYNTAX.into()),
        Some(GateArgument::String(bytes)) => js_string_units(bytes),
    };
    match Text::from_units(&units, budget).and_then(|text| json::parse_json_text(&text, budget).map(drop)) {
        Err(IrError::Syntax { .. }) => Gated::Raised(SYNTAX.into()),
        _ => Gated::Refused,
    }
}

/// Whether the first argument is the invocation's key and that key is in `ScriptingSafeIds`, or with `low_level` in
/// `ScriptingLowLevelIds`. A busy binding cannot grant access.
fn holds_key(binding: &Rc<RefCell<Option<Binding>>>, arguments: &[GateArgument], low_level: bool) -> bool {
    let Ok(current) = binding.try_borrow() else { return false };
    current.as_ref().is_some_and(|current| {
        let held = if low_level { current.permissions == Permissions::LowLevel } else { current.permissions.safe() };
        held && matches!(arguments.first(), Some(GateArgument::String(id)) if current.is_key(id))
    })
}

/// The Lua error of a failed host call, which a script can catch. What a limit or an unreadable message stopped ends the
/// script instead.
fn call_error(name: &str, error: &str) -> Result<String, String> {
    if error == "lua-history-read" { return Ok(error.into()); }
    if error.contains("limit") || error.contains("Limit") { return Ok("lua-host-limit".into()); }
    if error.starts_with("lua-script-error:") { return Err(error.to_owned()); }
    Err(format!("lua-script-error:{name}: the value cannot be read or stored"))
}

/// A text a script gives: nothing is empty text, and a number or a boolean is stored as JS writes it.
fn given_text(name: &str, what: &str, value: Option<&Scalar>, budget: &Budget) -> Result<String, String> {
    Ok(match value {
        None | Some(Scalar::Nil) => String::new(),
        Some(Scalar::String(value)) => value.clone(),
        Some(Scalar::Boolean(value)) => value.to_string(),
        Some(Scalar::Number(value)) => number_text(*value, budget)?,
        Some(Scalar::Other) => return Err(format!("lua-script-error:{name}: {what} must be text")),
    })
}

fn number_text(value: f64, budget: &Budget) -> Result<String, String> {
    let text = risunest_ir::num::number_to_text(value, budget).map_err(|error| format!("ir: {error:?}"))?;
    Ok(text.as_unicode().map(str::to_owned).unwrap_or_default())
}

// TS order: the access key check, then the arguments.
fn serve(binding: &Rc<RefCell<Option<Binding>>>, edits: &Rc<RefCell<Vec<Edit>>>, journal: &ActiveJournal, name: &str, mut args: Vec<Scalar>,
    max_bytes: usize) -> Result<ScalarOutput, String> {
    let mut ir = None;
    let mut utf8 = None;
    let result = (|| -> Result<ScalarReturn, String> {
    let unsupported = |kind: &str| Ok(ScalarReturn::Unsupported(format!("lua-host-{kind}:{name}")));
    let failed = |error: String| call_error(name, &error).map(ScalarReturn::Unsupported);
    let (holds_key, safe, budget) = {
        let current = binding.try_borrow().map_err(|_| "Lua host binding is busy")?;
        let current = current.as_ref().ok_or("Lua invocation ended")?;
        (current.is_key_argument(args.first()), current.permissions.safe(), current.budget.clone())
    };
    if matches!(name, "setChat" | "setChatRole") && !(holds_key && safe) {
        return Ok(ScalarReturn::NoValues);
    }
    if matches!(name, "getChatData" | "getChatRole" | "setChat" | "setChatRole") {
        let index = match numeric(args.get(1), &budget) { Ok(index) => Scalar::Number(index), Err(error) => return failed(error) };
        match args.get_mut(1) { Some(given) => *given = index, None => { args.resize(1, Scalar::Nil); args.push(index); } }
    }
    // Read as a number above.
    let message_index = |args: &[Scalar]| match args.get(1) { Some(Scalar::Number(index)) => *index, _ => f64::NAN };
    let argument = |args: &[Scalar], index: usize| match args.get(index) { Some(Scalar::String(value)) => Some(value.clone()), _ => None };
    let text = |index: usize| argument(&args, index);
    let edit = match name {
        "getChatVar" if text(1).is_none() => return unsupported("args"),
        "setChatVar" | "setChatVarChanged" if !holds_key => return Ok(ScalarReturn::NoValues),
        // TS stores the value as given.
        "setChatVar" | "setChatVarChanged" => match text(1) {
            Some(key) => {
                let current = binding.borrow().as_ref().cloned().ok_or("Lua invocation ended")?;
                let value = Assigned::argument(args.get(2));
                let raw_key = match super::lua_variables::string_key(&key, &budget) {
                    Ok(key) => key, Err(_) => return Ok(ScalarReturn::Unsupported("lua-host-limit".into())),
                };
                let mut prepared = None;
                return match current.source.set_raw_variable(raw_key, value, &mut |operation| {
                    prepared = Some(prepare_raw(journal, operation)?); Ok(())
                }) {
                    Ok(changed) => {
                        if changed { record_edit(journal, edits, prepared.ok_or("lua-host-journal")?)?; }
                        Ok(if name == "setChatVarChanged" && changed { ScalarReturn::One(Scalar::Boolean(true)) } else { ScalarReturn::NoValues })
                    }
                    Err(error) => failed(error),
                };
            },
            None => return unsupported("args"),
        },
        "setChat" => {
            let data = match given_text(name, "the message", args.get(2), &budget) { Ok(data) => data, Err(error) => return failed(error) };
            args.truncate(2);
            args.push(Scalar::String(data.clone()));
            Some(Edit::MessageData { index: message_index(&args), data })
        }
        "setChatRole" => Some(Edit::MessageRole { index: message_index(&args), role: if text(2).as_deref() == Some("user") { "user" } else { "char" } }),
        "cutChat" | "addChat" | "removeChat" | "insertChat" | "setFullChatMain" if !(holds_key && safe) => return Ok(ScalarReturn::NoValues),
        "cutChat" | "addChat" | "removeChat" | "insertChat" | "setFullChatMain" => return restructure(binding, edits, journal, name, &args),
        _ => None,
    };
    let prepared = match edit.map(|edit| prepare(journal, edit)).transpose() {
        Ok(prepared) => prepared, Err(label) => return Ok(ScalarReturn::Unsupported(label)),
    };
    match host(binding, name, args, max_bytes, true) {
        Ok(result) => {
            if let Some(prepared) = prepared { record_edit(journal, edits, prepared)?; }
            ir = result.ir;
            utf8 = result.utf8;
            Ok(result.value)
        }
        Err(error) => failed(error),
    }
    })()?;
    Ok(ScalarOutput { value: result, ir, utf8 })
}

struct KeyBuilder<'a> {budget:&'a Budget,text:TextBuilder,scratch:OwnedVec<Charge>}

impl ValueVisitor for KeyBuilder<'_> {
    fn visit(&mut self,event:ValueEvent<'_>)->Result<(),String>{
        let value=match event{
            ValueEvent::Undefined=>Value::Undefined,ValueEvent::Null=>Value::Null,ValueEvent::Boolean(value)=>Value::Bool(value),
            ValueEvent::Number(value)=>Value::Number(value),
            ValueEvent::Text(text)=>Value::Text(Text::from_units(text,self.budget).map_err(|error|format!("ir: {error:?}"))?),
            _=>return Err("unsupported variable key event".into()),
        };
        let text=value.to_text(self.budget).map_err(|error|format!("ir: {error:?}"))?;
        for unit in text.units(){self.text.unit(unit).map_err(|error|format!("ir: {error:?}"))?;}
        Ok(())
    }
}

impl PropertyKeyVisitor for KeyBuilder<'_> {
    fn checkpoint(&mut self)->Result<(),String>{self.budget.work(1).map_err(|error|format!("ir: {error:?}"))}
    fn reserve(&mut self,bytes:usize)->Result<(),String>{
        let charge=self.budget.reserve_owned(bytes).map_err(|error|format!("ir: {error:?}"))?;
        self.scratch.push(charge).map_err(|error|format!("ir: {error:?}"))
    }
    fn number_units(&mut self,value:f64)->Result<Vec<u16>,String>{
        let text=Value::Number(value).to_text(self.budget).map_err(|error|format!("ir: {error:?}"))?;
        self.reserve(text.len_units().saturating_mul(2))?;
        Ok(text.units().collect())
    }
}

pub(super) fn property_key(argument:Option<&VariableValue>,budget:&Budget)->Result<Text,String>{
    let mut builder=KeyBuilder {budget,text:TextBuilder::new(budget).map_err(|error|format!("ir: {error:?}"))?,
        scratch:OwnedVec::new(budget).map_err(|error|format!("ir: {error:?}"))?};
    match argument{Some(value)=>value.visit_property_key(&mut builder)?,None=>builder.visit(ValueEvent::Undefined)?};
    builder.text.finish().map_err(|error|format!("ir: {error:?}"))
}

pub(super) fn storage_key(argument:&VariableValue,budget:&Budget)->Result<Text,String>{
    let mut builder=KeyBuilder {budget,text:TextBuilder::new(budget).map_err(|error|format!("ir: {error:?}"))?,
        scratch:OwnedVec::new(budget).map_err(|error|format!("ir: {error:?}"))?};
    argument.visit_storage_key(&mut builder)?;
    builder.text.finish().map_err(|error|format!("ir: {error:?}"))
}

fn holds_value_key(current: &Binding, args: &[VariableValue]) -> bool {
    current.is_key_argument(args.first().and_then(VariableValue::as_scalar).as_ref())
}

fn variable_error(name: &str, error: String) -> Result<VariableReturn, String> {
    call_error(name, &error).map(VariableReturn::Unsupported)
}

fn serve_variable(binding:&Rc<RefCell<Option<Binding>>>,edits:&Rc<RefCell<Vec<Edit>>>,journal:&ActiveJournal,dropped:&Dropped,
    name:&str,args:Vec<VariableValue>,limits:ValueLimits)->Result<VariableReturn,String> {
    let current=binding.try_borrow().map_err(|_|"Lua host binding is busy")?.as_ref().cloned().ok_or("Lua invocation ended")?;
    if name!="getChatVar"&&!holds_value_key(&current,&args){return Ok(VariableReturn::NoValues);}
    let undefined = VariableValue::undefined(limits);
    let key = args.get(1).unwrap_or(&undefined);
    if name == "getChatVar" {
        return match current.source.raw_variable_input(key, limits) {
            Ok(value) if value.is_undefined() => Ok(VariableReturn::NoValues),
            Ok(value) => Ok(VariableReturn::One(value)),
            Err(error) => variable_error(name, error),
        };
    }
    let budget=journal.borrow().as_ref().cloned().ok_or("lua-host-journal")?.borrow().budget.clone();
    let (value, drop) = match Assigned::variable(args.get(2).cloned(), limits, &budget) {
        Ok(value) => value, Err(error) => return variable_error(name, error),
    };
    let mut prepared = None;
    let mut prepare = |operation: &RawOperation| { prepared = Some(prepare_raw(journal, operation)?); Ok(()) };
    // A dropped value is still a write, as TS's write of a value it cannot save is.
    let changed = if drop.is_some() { current.source.set_raw_variable_forced(key.clone(), value, &mut prepare) }
        else { current.source.set_raw_variable(key.clone(), value, &mut prepare) };
    let changed = match changed { Ok(changed) => changed, Err(error) => return variable_error(name, error) };
    if changed { record_edit(journal, edits, prepared.ok_or("lua-host-journal")?)?; }
    if let Some(code) = drop { dropped.borrow_mut().push(code); }
    Ok(if changed && name == "setChatVarChanged" { VariableReturn::One(VariableValue::scalar(Scalar::Boolean(true), limits)) }
        else { VariableReturn::NoValues })
}

// The getter returns matching records, including inactive entries and duplicates, in source order.
fn lore_books(source: &dyn Conversation, search: Option<&[u16]>, budget: &Budget) -> Result<Value, String> {
    let ir = |error: IrError| format!("ir: {error:?}");
    let mut found = OwnedVec::new(budget).map_err(ir)?;
    if let Some(search) = search {
        source.visit_lore(budget, &mut |row| {
            let Some(Value::Text(comment)) = row.get(b"comment", budget).map_err(ir)? else { return Ok(()) };
            if comment.len_units() != search.len() { return Ok(()); }
            budget.work(search.len()).map_err(ir)?;
            if !comment.units().eq(search.iter().copied()) { return Ok(()); }
            found.push(copy_value(row, budget).map_err(ir)?).map_err(ir)
        })?;
        // The CBS can write to the source, which is free again now.
        for entry in found.as_mut_slice() {
            let content = entry.get(b"content", budget).map_err(ir)?.unwrap_or(&Value::Undefined);
            let expanded = match content.stored_text(budget).map_err(ir)? {
                Some(input) => source.expand_cbs(&input, budget)?,
                None => Text::from_str("", budget).map_err(ir)?,
            };
            entry.define(Text::from_str("content", budget).map_err(ir)?, Value::Text(expanded), budget).map_err(ir)?;
        }
    }
    Ok(Value::Text(json::stringify(&Value::Array(found), budget).map_err(ir)?.ok_or("lore has no JSON text")?))
}

/// A character text, which opening the character shows as empty while the record has none.
fn character_text(source: &dyn Conversation, field: &str, budget: &Budget) -> Result<Value, String> {
    Ok(match record_value(source, "character", field, budget)? {
        None | Some(Value::Null | Value::Undefined) => Value::Text(Text::from_str("", budget).map_err(|error| format!("ir: {error:?}"))?),
        Some(value) => value,
    })
}

/// `char.alternateGreetings?.[index] ?? ''`, with the index as a property key.
fn greeting(source: &dyn Conversation, index: &Text, budget: &Budget) -> Result<Value, String> {
    let ir = |error: IrError| format!("ir: {error:?}");
    let at = index.as_unicode().and_then(|index| index.parse::<usize>().ok().filter(|at| at.to_string() == index));
    let greetings = match at { Some(_) => record_value(source, "character", "alternateGreetings", budget)?, None => None };
    match greetings.as_ref().and_then(Value::array).and_then(|greetings| greetings.get(at?)) {
        None | Some(Value::Null | Value::Undefined) => Ok(Value::Text(Text::from_str("", budget).map_err(ir)?)),
        Some(greeting) => copy_value(greeting, budget).map_err(ir),
    }
}

/// The greeting `fmIndex` selects. Opening a chat without one selects the card's.
fn shown_greeting(source: &dyn Conversation, budget: &Budget) -> Result<Value, String> {
    let index = with_records(source, budget, |records| {
        let selected = |value: &Value| !matches!(value, Value::Null | Value::Undefined);
        Ok(match records.field("conversation", "fmIndex")?.filter(selected) {
            None => records.field("character", "firstMsgIndex")?.filter(selected),
            index => index,
        })
    })?;
    match index {
        None | Some(Value::Number(-1.0)) => character_text(source, "firstMessage", budget),
        Some(index) => greeting(source, &index.to_text(budget).map_err(|error| format!("ir: {error:?}"))?, budget),
    }
}

fn record(binding: &Rc<RefCell<Option<Binding>>>, journal: &ActiveJournal, name: &str, args: &[VariableValue], limits: ValueLimits) -> Result<VariableReturn, String> {
    let current = binding.borrow().as_ref().cloned().ok_or("Lua invocation ended")?;
    if matches!(name, "getDescription" | "getBackgroundEmbedding") && !(current.permissions.safe() && holds_value_key(&current, args)) {
        return Ok(VariableReturn::NoValues);
    }
    let source = &current.source;
    if matches!(name, "cbs" | "getLoreBooksMain") && !source.has_processor() {
        return Err(format!("lua-script-error:{}", unavailable(name)));
    }
    let active=journal.borrow().as_ref().cloned().ok_or("lua-host-journal")?;
    let budget=active.borrow().budget.clone();
    let result = (|| -> Result<Option<VariableValue>, String> {
        let value = match name {
            "getName" => record_value(&**source, "character", "name", &budget)?,
            "getDescription" => Some(character_text(&**source, "desc", &budget)?),
            "getBackgroundEmbedding" => Some(character_text(&**source, "backgroundHTML", &budget)?),
            "getCharacterFirstMessage" => Some(match args.get(1).map(|index| (index, index.as_scalar())) {
                None | Some((_, Some(Scalar::Nil))) => character_text(&**source, "firstMessage", &budget)?,
                Some((_, Some(Scalar::Number(-1.0)))) => character_text(&**source, "firstMessage", &budget)?,
                Some((index, _)) if index.is_undefined() => character_text(&**source, "firstMessage", &budget)?,
                Some((index, _)) => greeting(&**source, &property_key(Some(index), &budget)?, &budget)?,
            }),
            "getPersonaName" => persona_field(&**source, "name", "User", &budget)?,
            "cbs" => {
                let units = args.first().and_then(VariableValue::text_units).ok_or("lua-script-error:cbs expects text")?;
                let input = Text::from_units(units, &budget).map_err(|error| format!("ir: {error:?}"))?;
                Some(Value::Text(source.expand_cbs(&input, &budget)?))
            }
            "getLoreBooksMain" => {
                let search = match args.get(1) {
                    Some(value) => match value.as_scalar() {
                        Some(Scalar::Number(number)) => Some(utf16(&number_text(number, &budget)?)),
                        _ => value.text_units().map(<[u16]>::to_vec),
                    },
                    None => None,
                };
                Some(lore_books(&**source, search.as_deref(), &budget)?)
            }
            "getPersonaDescription" => source.persona_description(&budget)?,
            "getAuthorsNote" => Some(author_note(&**source, &budget)?),
            "getGlobalVar" => {
                let key = property_key(args.get(1), &budget)?;
                let is_text = args.get(1).is_some_and(|key| key.text_units().is_some());
                Some(with_records(&**source, &budget, |records| {
                    let local = records.field("conversation", "GLGlobalVariables")?;
                    if let Some(value) = local.as_ref().map(|values| property(values, &key, &budget)).transpose()?.flatten()
                        .filter(|value| value.truthy() && !matches!(value, Value::Text(text) if text.equals_ascii(b"null"))) {
                        return copy_value(value, &budget).map_err(|error| format!("ir: {error:?}"));
                    }
                    drop(local);
                    let values = records.field("root", "globalChatVariables")?
                        .filter(|value| !matches!(value, Value::Null | Value::Undefined))
                        .ok_or("lua-script-error:global variables are nullish")?;
                    match property(&values, &key, &budget)?.filter(|value| !matches!(value, Value::Null | Value::Undefined)) {
                        Some(value) => copy_value(value, &budget).map_err(|error| format!("ir: {error:?}")),
                        None => {
                            // JavaScript asks the key for `startsWith`.
                            if !is_text { return Err("lua-script-error:the key of a global variable is not text".into()); }
                            let default = if records.zero_toggle(&key) { "0" } else { "null" };
                            Ok(Value::Text(Text::from_str(default, &budget).map_err(|error| format!("ir: {error:?}"))?))
                        }
                    }
                })?)
            }
            "getCharacterLastMessage" | "getUserLastMessage" => {
                let role = if name == "getCharacterLastMessage" { "char" } else { "user" };
                for index in (source.first_loaded_index()..source.length()?).rev() {
                    if matches!(source.message_value(index as f64, "role", &budget)?, Some(Value::Text(text)) if text.equals_ascii(role.as_bytes())) {
                        return source.message_value(index as f64, "data", &budget)?
                            .map(|value| variable_input(&value, limits, &budget)).transpose();
                    }
                }
                if role == "char" { Some(shown_greeting(&**source, &budget)?) }
                else { Some(Value::Text(Text::from_str("", &budget).map_err(|error| format!("ir: {error:?}"))?)) }
            }
            _ => return Err("unsupported record API".into()),
        };
        value.map(|value| variable_input(&value, limits, &budget)).transpose()
    })();
    match result {
        Ok(Some(value)) => Ok(VariableReturn::One(value)),
        Ok(None) => Ok(VariableReturn::NoValues),
        Err(error) => variable_error(name, error),
    }
}

/// `setName`, `setDescription`, `setCharacterFirstMessage`, `setBackgroundEmbedding` and `upsertLocalLoreBook`
/// (`scriptings.ts:1037-1192`). A call without the invocation's `ScriptingSafeIds` key returns nothing, and a source that
/// takes no record write fails one that holds it. `updateCapturedCharacterField` writes only while the stored field is the one
/// the invocation captured or wrote.
fn write_record(binding: &Rc<RefCell<Option<Binding>>>, edits: &Rc<RefCell<Vec<Edit>>>, journal: &ActiveJournal, name: &str,
    args: &[VariableValue], limits: ValueLimits) -> Result<VariableReturn, String> {
    let current = binding.try_borrow().map_err(|_| "Lua host binding is busy")?.as_ref().cloned().ok_or("Lua invocation ended")?;
    if !(current.permissions.safe() && holds_value_key(&current, args)) { return Ok(VariableReturn::NoValues); }
    if !current.source.writes_records() { return Err(format!("lua-script-error:{}", unavailable(name))); }
    let field = RECORD_WRITE_API.iter().find(|(api, _)| *api == name).map(|(_, field)| *field).ok_or("unsupported record write")?;
    (|| -> Result<VariableReturn, String> {
        let budget = journal.borrow().as_ref().cloned().ok_or("lua-host-journal")?.borrow().budget.clone();
        let ir = |error: IrError| format!("ir: {error:?}");
        let (edit, value) = if field == "localLore" {
            let value = upserted_lore(&*current.source, name, args, &budget)?;
            let lore = ir_value(&value, &budget)?;
            (Edit::LocalLore { value }, lore)
        } else {
            match args.get(1).and_then(VariableValue::text_units) {
                // The store keeps text as JSON strings, which hold no lone surrogate.
                Some(units) => {
                    let units = String::from_utf16_lossy(units).encode_utf16().collect::<Vec<_>>();
                    let value = Value::Text(Text::from_units(&units, &budget).map_err(ir)?);
                    (Edit::CharacterField { field, value: units }, value)
                }
                // `throw('Invalid data type')`, or `return false` for the two that return whether they wrote.
                None if matches!(name, "setName" | "setDescription") => return Err("lua-script-error:Invalid data type".into()),
                None => return Ok(VariableReturn::One(VariableValue::scalar(Scalar::Boolean(false), limits))),
            }
        };
        let written = field == "localLore" || !current.source.taken(field);
        if written {
            let prepared = match prepare(journal, edit) { Ok(prepared) => prepared, Err(label) => return Ok(VariableReturn::Unsupported(label)) };
            current.source.set_record_field(if field == "localLore" { "conversation" } else { "character" }, field, value,
                prepared.effect.as_ref().ok_or("lua-host-journal")?)?;
            record_edit(journal, edits, prepared)?;
        }
        Ok(match name {
            "setCharacterFirstMessage" | "setBackgroundEmbedding" => VariableReturn::One(VariableValue::scalar(Scalar::Boolean(written), limits)),
            _ => VariableReturn::NoValues,
        })
    })().or_else(|error| variable_error(name, error))
}

/// An argument's own top-level properties. A list of primitives is its items, and any other table `Scalar::Other`.
#[derive(Default)]
struct Properties { depth: usize, key: Option<Vec<u16>>, found: Vec<(Vec<u16>, Vec<Scalar>)>, listed: bool }

impl ValueVisitor for Properties {
    fn visit(&mut self, event: ValueEvent<'_>) -> Result<(), String> {
        let (value, at) = match event {
            ValueEvent::Key(key) => { if self.depth == 1 { self.key = Some(key.to_vec()); } return Ok(()); }
            ValueEvent::End => { self.depth = self.depth.saturating_sub(1); return Ok(()); }
            ValueEvent::Array(_) if self.depth == 1 => {
                self.depth += 1;
                self.listed = true;
                if let Some(key) = self.key.take() { self.found.push((key, Vec::new())); }
                return Ok(());
            }
            ValueEvent::Array(_) | ValueEvent::Object(_) => { self.depth += 1; (Scalar::Other, self.depth - 1) }
            // An own `undefined` property takes the default, as an absent one does.
            ValueEvent::Undefined => { if self.depth == 1 { self.key = None; } return Ok(()); }
            ValueEvent::Null => (Scalar::Nil, self.depth),
            ValueEvent::Boolean(value) => (Scalar::Boolean(value), self.depth),
            ValueEvent::Number(value) => (Scalar::Number(value), self.depth),
            ValueEvent::Text(units) => (Scalar::String(String::from_utf16_lossy(units)), self.depth),
        };
        if at == 1 { if let Some(key) = self.key.take() { self.listed = false; self.found.push((key, vec![value])); } }
        else if at == 2 && self.listed { if let Some((_, items)) = self.found.last_mut() { items.push(value); } }
        Ok(())
    }
}

/// `upsertLocalLoreBook`'s new `localLore`: the chat's entries whose `comment ?? ''` is not `name ?? ''`, then the entry
/// built from `content` and the `options` its destructuring reads. TypeScript stores a number as it is where the lorebook
/// expects text, which its next send cannot read, so it becomes text here, and a list of keys the text of its items.
fn upserted_lore(source: &dyn Conversation, name: &str, args: &[VariableValue], budget: &Budget) -> Result<serde_json::Value, String> {
    use serde_json::{json, Value as Json};
    let scalar = |value: Option<&VariableValue>| match value {
        None => Scalar::Nil,
        Some(value) if value.is_undefined() => Scalar::Nil,
        Some(value) => match value.text_units() {
            Some(units) => Scalar::String(String::from_utf16_lossy(units)),
            None => value.as_scalar().unwrap_or(Scalar::Other),
        },
    };
    let comment = given_text(name, "the name", Some(&scalar(args.get(1))), budget)?;
    let content = given_text(name, "the content", Some(&scalar(args.get(2))), budget)?;
    let mut properties = Properties::default();
    match args.get(3) {
        Some(value) if value.is_structured() => { value.visit_own_lenient(&mut properties)?; }
        // Destructuring `undefined` or `null` throws, and a primitive or a function has none of the options.
        value if scalar(value) == Scalar::Nil => return Err("lua-script-error:Cannot read properties of undefined (reading 'alwaysActive')".into()),
        _ => {}
    }
    let option = |key: &str| properties.found.iter().find(|(name, _)| String::from_utf16_lossy(name) == key).map(|(_, items)| items.as_slice());
    let string = |key: &str| -> Result<String, String> {
        let items = option(key).unwrap_or_default().iter().map(|item| given_text(name, key, Some(item), budget));
        Ok(items.collect::<Result<Vec<_>, _>>()?.join(","))
    };
    let given = |key: &str, default: Json| match option(key) {
        None => default,
        Some([Scalar::Nil]) => Json::Null,
        Some([Scalar::Boolean(value)]) => Json::Bool(*value),
        Some([Scalar::Number(value)]) => json!(value),
        Some([Scalar::String(value)]) => Json::String(value.clone()),
        Some(_) => Json::Bool(true),
    };
    let (key, second_key) = (string("key")?, string("secondKey")?);
    let mut lore = match source.record_field("conversation", "localLore")? {
        None | Some(Json::Null) => Vec::new(),
        Some(Json::Array(entries)) => entries,
        // `.filter` of a value that is no array throws.
        Some(_) => return Err(format!("lua-script-error:{name}: the stored lorebook is not a list")),
    };
    let selective = !second_key.is_empty();
    super::put_lore(&mut lore, json!({ "alwaysActive": given("alwaysActive", json!(false)), "comment": comment, "content": content,
        "insertorder": given("insertOrder", json!(100.0)), "mode": "normal", "key": key, "secondkey": second_key, "selective": selective,
        "useRegex": given("regex", json!(false)) }));
    Ok(Json::Array(lore))
}

/// `ToNumber` of an argument, or not a number for one that is no scalar.
fn numeric(value: Option<&Scalar>, budget: &Budget) -> Result<f64, String> {
    Ok(match value {
        None | Some(Scalar::Other) => f64::NAN,
        Some(Scalar::Nil) => 0.0,
        Some(Scalar::Boolean(value)) => f64::from(u8::from(*value)),
        Some(Scalar::Number(value)) => *value,
        Some(Scalar::String(value)) => Text::from_str(value, budget).and_then(|text| risunest_ir::num::to_number(&text, budget))
            .map_err(|error| format!("ir: {error:?}"))?,
    })
}

/// `JSON.parse(value)` as `setFullChatMain` maps it: any role but `user` is `char`, and a row without data holds ''.
struct FullChat { messages: Vec<FullMessage>, _held: Charge }

/// None when the value is no list, or a row is null or has a table for its text. Storing that would lose what the chat
/// holds now.
fn full_chat(value: Option<&Scalar>, budget: &Budget) -> Result<Option<FullChat>, IrError> {
    let Some(Scalar::String(text)) = value else { return Ok(None); };
    let value = json::parse_json(text, budget)?;
    let Value::Array(rows) = &value else { return Ok(None); };
    let text = |value: Option<&Value>| -> Result<Option<String>, IrError> {
        Ok(match value {
            Some(value @ (Value::Text(_) | Value::Number(_) | Value::Bool(_))) => {
                let text = value.to_text(budget)?;
                let text = text.as_unicode().map_or_else(|| String::from_utf16_lossy(&units(&text)), str::to_owned);
                budget.work(text.len())?;
                Some(text)
            }
            None | Some(Value::Null | Value::Undefined) => Some(String::new()),
            _ => None,
        })
    };
    let mut bytes = rows.as_slice().len().saturating_mul(4 * std::mem::size_of::<FullMessage>());
    let mut messages = Vec::with_capacity(rows.as_slice().len());
    for row in rows.as_slice() {
        if matches!(row, Value::Null) { return Ok(None); }
        let Some(data) = text(row.get(b"data", budget)?)? else { return Ok(None); };
        let user = matches!(row.get(b"role", budget)?, Some(Value::Text(role)) if role.equals_ascii(b"user"));
        let role = if user { "user" } else { "char" }.to_owned();
        let chat_id = match row.get(b"chatId", budget)? { Some(Value::Text(text)) => text.as_unicode().map(str::to_owned), _ => None };
        bytes = bytes.saturating_add(role.len() + data.len() + chat_id.as_ref().map_or(0, String::len));
        messages.push(FullMessage { role, data, chat_id });
    }
    let held = budget.reserve_owned(bytes)?;
    Ok(Some(FullChat { messages, _held: held }))
}

// `removeChat`, `insertChat` and `setFullChatMain` after the key check: the rows change in the source.
fn restructure(binding: &Rc<RefCell<Option<Binding>>>, edits: &Rc<RefCell<Vec<Edit>>>, journal: &ActiveJournal,
    name: &str, args: &[Scalar]) -> Result<ScalarReturn, String> {
    let current = binding.try_borrow().map_err(|_| "Lua host binding is busy")?.as_ref().cloned().ok_or("Lua invocation ended")?;
    let source = &current.source;
    // `addChat` goes through `appendMessage`, which opens the message edits rather than the operation.
    source.open_variable_scope(if name == "addChat" { ScopeKind::Edits } else { ScopeKind::Operation })?;
    let failed = |error: String| call_error(name, &error).map(ScalarReturn::Unsupported);
    let prepared = if name == "setFullChatMain" {
        let budget = journal.borrow().as_ref().cloned().ok_or("lua-host-journal")?.borrow().budget.clone();
        let full = match full_chat(args.get(1), &budget) {
            Ok(Some(full)) => full,
            Ok(None) => return Err(format!("lua-script-error:{name}: the text of a message cannot be a table")),
            Err(IrError::Syntax { .. }) => return Err("lua-script-error:invalid full-chat JSON".into()),
            Err(IrError::Limit(_) | IrError::Cancelled) => return Ok(ScalarReturn::Unsupported("lua-host-limit".into())),
            Err(_) => return failed("ir: full chat".into()),
        };
        let FullChat { messages, _held } = full;
        let mut prepared = None;
        let mut reserve = |rows: &[serde_json::Value]| {
            prepared = Some(prepare(journal, Edit::Replace { messages: rows.to_vec() })?);
            Ok(())
        };
        match source.replace_prepared(messages, &mut reserve) {
            Ok(_) => prepared.ok_or("lua-host-journal")?,
            Err(error) => return failed(error),
        }
    } else {
        let role = |at: usize| if matches!(args.get(at), Some(Scalar::String(role)) if role == "user") { "user" } else { "char" };
        let data = |at: usize| given_text(name, "the message", args.get(at), &current.budget);
        let index = |at: usize| numeric(args.get(at), &current.budget);
        // `toHistorySpliceIndex` gives the null back, which edits nothing.
        if matches!(name, "removeChat" | "insertChat") && matches!(args.get(1), Some(Scalar::Nil)) { return Ok(ScalarReturn::NoValues); }
        let edit = (|| Ok(match name {
            "cutChat" => Edit::Cut { start: index(1)?, end: if args.len() > 2 { Some(index(2)?) } else { None } },
            "addChat" => Edit::Append { role: role(1), data: data(2)?, chat_id: uuid::Uuid::new_v4().to_string() },
            "removeChat" => Edit::Remove { index: index(1)? },
            _ => Edit::Insert { index: index(1)?, role: role(2), data: data(3)?, chat_id: uuid::Uuid::new_v4().to_string() },
        }))();
        let edit = match edit { Ok(edit) => edit, Err(error) => return failed(error) };
        let prepared = match prepare(journal, edit) { Ok(prepared) => prepared, Err(label) => return Ok(ScalarReturn::Unsupported(label)) };
        let applied = match &prepared.edit {
            Edit::Cut { start, end } => source.cut(*start, *end),
            Edit::Remove { index } => source.remove(*index),
            Edit::Insert { index, role, data, chat_id } => source.insert(*index, serde_json::json!({"role": role, "data": data, "chatId": chat_id})),
            Edit::Append { role, data, chat_id } => source.append(serde_json::json!({"role": role, "data": data, "chatId": chat_id})),
            _ => return failed("unsupported edit".into()),
        };
        if let Err(error) = applied { return failed(error); }
        prepared
    };
    record_edit(journal, edits, prepared)?;
    Ok(ScalarReturn::NoValues)
}

enum Run {
    Listener(Option<Vec<u16>>),
    Handler(Scalar),
    Initialized,
    Failed(String),
    /// This host ended the script, for the reason the label names.
    Stopped(String),
    Terminal(Terminal),
    Panicked,
}

/// What the error of a script this host ended says.
fn stopped_message(label: &str) -> String {
    if label == "lua-memory" { return "not enough memory".into(); }
    if label.ends_with("-limit") { return "a value of the script is too large".into(); }
    if label == "lua-history-read" { return "a message of the chat cannot be read".into(); }
    if label == TOO_MANY_NOTICES { return "the script shows too many notices".into(); }
    if label == TOO_MANY_CALLS { return "the script starts too many calls without waiting for them".into(); }
    if label == FAULT { return "the Lua engine crashed while it ran the script".into(); }
    match label.strip_prefix("lua-host:") {
        Some(name) => unavailable(name),
        None => format!("the script cannot go on ({label})"),
    }
}

/// The log codes of the chat-variable values an invocation dropped, one per write.
type Dropped = Rc<RefCell<Vec<&'static str>>>;

/// What the functions of one engine share with its current run, which alone fills it.
#[derive(Clone, Default)]
struct Shared {
    binding: Rc<RefCell<Option<Binding>>>,
    edits: Rc<RefCell<Vec<Edit>>>,
    journal: ActiveJournal,
    /// `ScriptingEngineState.stopSending`, reset for each call.
    stop: Rc<Cell<bool>>,
    /// The [`LISTENER_MODES`] the script in this engine has a listener for.
    listened: Rc<Cell<[bool; LISTENER_MODES.len()]>>,
    dropped: Dropped,
    /// The current run's channel to its owner.
    bridge: Rc<RefCell<Option<Bridge>>>,
    #[cfg(test)]
    unwind: Rc<Cell<bool>>,
    #[cfg(test)]
    held_budget: Rc<RefCell<Option<Charge>>>,
}

impl Shared {
    /// The budget of the run, whose stop ends what it pays for.
    fn budget(&self) -> Option<Budget> { self.binding.try_borrow().ok()?.as_ref().map(|current| current.budget.clone()) }

    /// The whole host surface. An engine may pass any arguments at any time, so a function that needs the access key checks it
    /// here, whatever the engine asked before.
    fn functions(&self, limits: Limits) -> Vec<(&'static str, Function)> {
        let api = {
            let shared = self.clone();
            move |name: &str, args: Vec<Scalar>| serve(&shared.binding, &shared.edits, &shared.journal, name, args, limits.values.utf8_bytes)
        };
        const VARIABLE_API: [&str; 3] = ["getChatVar", "setChatVar", "setChatVarChanged"];
        let mut functions = values_api(&self.binding, limits, api.clone());
        functions.retain(|(name, _)| !VARIABLE_API.contains(name));
        for name in VARIABLE_API {
            let shared = self.clone();
            functions.push((name, Function::values(move |args|
                serve_variable(&shared.binding, &shared.edits, &shared.journal, &shared.dropped, name, args, limits.values))));
        }
        for name in RECORD_API {
            let shared = self.clone();
            functions.push((name, Function::values(move |args| record(&shared.binding, &shared.journal, name, &args, limits.values))));
        }
        for name in EDIT_API {
            let api = api.clone();
            functions.push((name, Function::scalars(move |args| api(name, args).map(Into::into))));
        }
        for (name, _) in RECORD_WRITE_API {
            let shared = self.clone();
            functions.push((name, Function::values(move |args|
                write_record(&shared.binding, &shared.edits, &shared.journal, name, &args, limits.values))));
        }
        for name in REDRAW_API {
            let shared = self.clone();
            functions.push((name, Function::gated(false, move |arguments| {
                if holds_key(&shared.binding, arguments, false) { redraw(&shared.bridge, name, arguments) } else { Gated::Refused }
            })));
        }
        let shared = self.clone();
        functions.push(("logMain", Function::gated(false, move |arguments| match shared.budget() {
            // Nothing keeps the values of a log, however many a script writes.
            Some(budget) => budget.uncounted(|| log_gate(arguments, &budget)),
            None => Gated::Refused,
        })));
        let listened = self.listened.clone();
        functions.push(("__registerEditListener", Function::gated(false, move |arguments| {
            let Some(GateArgument::String(mode)) = arguments.first() else { return Gated::Refused };
            if let Some(at) = LISTENER_MODES.iter().position(|name| name.as_bytes() == mode.as_slice()) {
                let mut modes = listened.get();
                modes[at] = true;
                listened.set(modes);
            }
            Gated::Refused
        })));
        let shared = self.clone();
        functions.push(("stopChat", Function::gated(false, move |arguments| {
            if holds_key(&shared.binding, arguments, false) { shared.stop.set(true); }
            Gated::Refused
        })));
        // `sleep(id, time)`: with a `ScriptingSafeIds` key, a promise of `true` once the owner's timer is due.
        let shared = self.clone();
        functions.push(("sleep", Function::timer(move |arguments| {
            if !holds_key(&shared.binding, arguments, false) { return TimerCall::Refused; }
            let (Some(budget), Ok(bridge)) = (shared.budget(), shared.bridge.try_borrow()) else { return TimerCall::Declined; };
            let Some(current) = bridge.as_ref() else { return TimerCall::Declined; };
            // Only publish when the VM waits, and only through the writes preceding sleep().
            if let Some(output) = &current.output {
                let saved = &mut output.journal.borrow_mut().saved;
                saved.armed = saved.due.len();
            }
            TimerCall::Start(sleep_timeout(arguments.get(1), &budget))
        })));
        let sequence = Rc::new(Cell::new(0u32));
        for (name, asynchronous, gate) in HOST_API {
            if !OWNER_API.contains(&name) || matches!(name, "sleep" | "generateImage" | "loadLoreBooksMain") { continue; }
            let (shared, sequence) = (self.clone(), sequence.clone());
            let limited = |error: IrError| match error {
                IrError::Cancelled => Interaction::Cancelled,
                _ => Interaction::Limit,
            };
            if MODEL_API.contains(&name) {
                functions.push((name, Function::interaction(asynchronous, 4, false, |_| true, move |args, _| {
                    let answer = model_call(name, args, &shared.binding, &shared.bridge, &sequence).unwrap_or_else(limited);
                    noted(&shared.bridge, answer, &Interaction::Cancelled)
                })));
                continue;
            }
            let list = matches!(name, "alertSelect" | "similarity");
            let positional = match name { "alertSelect" => 1, "alertInput" => 3, _ if gate == Gate::Always => 1, _ => 2 };
            let binding = self.binding.clone();
            let admitted = move |args: &[GateArgument]| gate == Gate::Always || holds_key(&binding, args, gate == Gate::LowLevel);
            let admits = admitted.clone();
            functions.push((name, Function::interaction(asynchronous, positional, list, move |key| admits(std::slice::from_ref(key)),
                move |args, values| {
                    if !admitted(args) { return Interaction::Refused; }
                    let answer = match shared.bridge.borrow_mut().as_mut() {
                        Some(current) => current.interaction(name, args, values, &sequence).unwrap_or_else(limited),
                        None => Interaction::Thrown(utf16(&unavailable(name))),
                    };
                    noted(&shared.bridge, answer, &Interaction::Cancelled)
                })));
        }
        let shared = self.clone();
        functions.push(("hash", Function::interaction(true, 2, false, |_| true, move |args, _| {
            let active = shared.journal.borrow();
            let Some(current) = active.as_ref() else { return Interaction::Thrown(utf16(&unavailable("hash"))); };
            let text = match host_text(&args[1], &current.borrow().budget) {
                Ok(text) => text,
                Err(IrError::Cancelled) => return Interaction::Cancelled,
                Err(_) => return Interaction::Limit,
            };
            let value = match text.as_unicode() {
                Some(value) => Cow::Borrowed(value),
                None => Cow::Owned(String::from_utf16_lossy(&text.units().collect::<Vec<_>>())),
            };
            Interaction::Resolved(utf16(&hex::encode(Sha256::digest(value.as_bytes()))))
        })));
        let shared = self.clone();
        functions.push(("loadLoreBooksMain", Function::async_text(2, move |arguments, _| {
            if !holds_key(&shared.binding, arguments, true) { return AsyncText::Refused; }
            noted(&shared.bridge, shared.lore(&arguments[1]), &AsyncText::Cancelled)
        })));
        let shared = self.clone();
        functions.push(("generateImage", Function::async_text(3, move |arguments, options| {
            if !holds_key(&shared.binding, arguments, true) { return AsyncText::Refused; }
            let answer = image_call(arguments, options, &shared.bridge).unwrap_or_else(|error| match error {
                IrError::Cancelled => AsyncText::Cancelled,
                _ => AsyncText::Rejected(utf16("generateImage: the text is too large")),
            });
            noted(&shared.bridge, answer, &AsyncText::Cancelled)
        })));
        #[cfg(test)]
        functions.extend(self.test_functions());
        functions
    }

    /// `loadLoreBooks` of a call that holds its key.
    fn lore(&self, reserve: &GateArgument) -> AsyncText {
        let binding = self.binding.borrow();
        let Some(current) = binding.as_ref() else { return AsyncText::Refused; };
        let missing = || AsyncText::Rejected(utf16(&unavailable("loadLoreBooks")));
        if !current.source.has_processor() { return missing(); }
        {
            let bridge = self.bridge.borrow();
            let Some(owner) = bridge.as_ref().filter(|owner| owner.interactions) else { return missing(); };
            if owner.shutdown.is_cancelled() { return AsyncText::Cancelled; }
        }
        match load_lore(current, reserve, &self.bridge, &self.journal, &self.edits) {
            Ok(text) => AsyncText::Resolved(units(&text)),
            Err(error) if error == "lua-host-cancelled" => AsyncText::Cancelled,
            Err(error) if error == "lua-history-read" => { unread(&self.bridge); AsyncText::Cancelled }
            Err(error) => match error.strip_prefix("lua-script-error:") {
                Some(message) => AsyncText::Rejected(utf16(message)),
                None => AsyncText::Rejected(utf16(&format!("loadLoreBooks: the lorebook cannot be read ({error})"))),
            },
        }
    }

    fn services(&self) -> Services {
        let (clock, waiting, quota) = (self.clone(), self.clone(), self.clone());
        Services {
            date: Box::new(move |read| clock.binding.try_borrow().ok()?.as_ref()?.source.date(read)),
            wait: Box::new(move |wait| {
                #[cfg(test)]
                if waiting.unwind.replace(false) { panic!("injected Lua runtime boundary panic"); }
                let reply = match wait {
                    Wait::Timer(due) => match ask_owner(&waiting.bridge, HostCall::Sleep { due }) {
                        Some(HostAnswer::Elapsed) if reread(&waiting.bridge) => InteractionReply::Timer,
                        _ => InteractionReply::Cancelled,
                    },
                    Wait::Interaction(due) => {
                        let mut bridge = waiting.bridge.borrow_mut();
                        let Some(current) = bridge.as_mut().filter(|current| !current.pending.is_empty()) else {
                            // No run is left with the calls of another, so only an engine that broke waits for nothing.
                            return InteractionReply::Cancelled;
                        };
                        current.wait(due)
                    }
                };
                noted(&waiting.bridge, reply, &InteractionReply::Cancelled)
            }),
            reserve: Box::new(move |bytes| {
                let current = quota.journal.borrow().as_ref().cloned().ok_or("lua-host-journal")?;
                let bytes = bytes.saturating_add(std::mem::size_of::<Charge>());
                let charge = current.borrow().budget.reserve_owned(bytes).map_err(|_| lua::LIMIT_LABEL.to_owned())?;
                Ok(Box::new(charge))
            }),
        }
    }

    #[cfg(test)]
    fn test_functions(&self) -> Vec<(&'static str, Function)> {
        let (armed, keyed, held, active) = (self.unwind.clone(), self.binding.clone(), self.held_budget.clone(), self.journal.clone());
        vec![
            (TEST_PANIC, Function::scalars(|_| panic!("injected Lua host panic"))),
            (TEST_UNWIND, Function::scalars(move |_| {
                armed.set(true);
                Ok(ScalarReturn::NoValues.into())
            })),
            (TEST_KEY, Function::scalars(move |_| {
                let key = keyed.borrow().as_ref().and_then(|current| current.key.clone());
                Ok(key.map_or(ScalarReturn::NoValues, |key| ScalarReturn::One(Scalar::String(key))).into())
            })),
            (TEST_BUDGET_REMAINING, Function::scalars(move |arguments| {
                let Some(Scalar::Number(remaining)) = arguments.first() else { return Err("expected remaining byte count".into()) };
                if !remaining.is_finite() || *remaining < 0.0 { return Err("invalid remaining byte count".into()); }
                held.borrow_mut().take();
                let budget = active.borrow().as_ref().cloned().ok_or("lua-host-journal")?.borrow().budget.clone();
                let available = budget.limits().max_owned_bytes.saturating_sub(budget.owned_bytes());
                *held.borrow_mut() = Some(budget.reserve_owned(available.saturating_sub(*remaining as usize)).map_err(|error| format!("ir: {error:?}"))?);
                Ok(ScalarReturn::NoValues.into())
            })),
            (TEST_HOLD, Function::scalars(|arguments| {
                let Some(Scalar::String(name)) = arguments.first() else { return Err("expected a hold name".into()) };
                let mut holds = HOLDS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let hold = holds.iter().position(|(held, ..)| held == name).map(|index| holds.remove(index));
                drop(holds);
                if let Some((_, entered, release)) = hold {
                    let _ = entered.send(());
                    // Bounded, so a lost release cannot keep the Lua thread.
                    let _ = release.recv_timeout(Duration::from_secs(120));
                }
                Ok(ScalarReturn::NoValues.into())
            })),
        ]
    }
}

/// What a run calls. The access key of the run stands before the arguments of a handler and after the mode of a listener.
enum Start<'a> {
    Load(&'a str),
    Listener { mode: &'a str, value: &'a [u16], meta: &'a [u16] },
    Handler { name: &'a str, arguments: &'a [Vec<u16>] },
}

/// What one run may do and for how long.
struct Terms {
    permissions: Permissions,
    duration: Duration,
    cancellation: Cancellation,
    bridge: Option<Bridge>,
}

/// One engine of the cache: a VM with the whole host surface registered before any card code runs.
struct Engine {
    runtime: Box<dyn Runtime>,
    /// Its script can break it, so what it says of the app's time and stop holds only if the app knows the same.
    isolated: bool,
    /// Its last run ended it for good.
    spent: bool,
    shared: Shared,
}

impl Engine {
    fn new(engine: &dyn lua::Engine, limits: Limits, budget: Option<Arc<dyn MemoryBudget>>) -> Result<Self, lua::Error> {
        let shared = Shared::default();
        let runtime = engine.open(Setup { limits, memory: budget, modules: &MODULES, functions: shared.functions(limits),
            packed: lua_engines::packed(engine), services: shared.services() })?;
        Ok(Self { runtime, isolated: engine.about().isolated, spent: false, shared })
    }

    fn listens(&self, mode: &str) -> bool {
        LISTENER_MODES.iter().zip(self.shared.listened.get()).any(|(name, listened)| listened && *name == mode)
    }

    /// One invocation under its own access key. Afterwards the caller drops an engine that is [`Engine::spent`].
    fn run(&mut self, start: Start<'_>, source: &Rc<dyn Conversation>, journal: &Rc<RefCell<Journal>>, terms: Terms) -> Result<Run, String> {
        let Terms { permissions, duration, cancellation, mut bridge } = terms;
        let budget = journal.borrow().budget.clone();
        source.bind_variable_budget(&budget)?;
        source.begin()?;
        journal.borrow_mut().saved.begin();
        *self.shared.journal.borrow_mut() = Some(journal.clone());
        if let Some(current) = &mut bridge { current.source = Some(source.clone()); }
        *self.shared.bridge.borrow_mut() = bridge;
        let key = (!matches!(start, Start::Load(_))).then(|| uuid::Uuid::new_v4().to_string());
        let given = utf16(key.as_deref().unwrap_or_default());
        self.shared.stop.set(false);
        self.shared.dropped.borrow_mut().clear();
        *self.shared.binding.borrow_mut() = Some(Binding { source: source.clone(), key, permissions, budget: budget.clone() });
        let started = Instant::now();
        let outcome = match start {
            Start::Load(text) => self.runtime.run(lua::Call::Source(text), duration, &cancellation),
            Start::Listener { mode, value, meta } =>
                self.runtime.run(lua::Call::Listener([&utf16(mode), &given, value, meta]), duration, &cancellation),
            Start::Handler { name, arguments } => {
                let arguments = [given.as_slice()].into_iter().chain(arguments.iter().map(Vec::as_slice)).collect::<Vec<_>>();
                self.runtime.run(lua::Call::Handler { name: &utf16(name), arguments: &arguments }, duration, &cancellation)
            }
        };
        self.spent = self.runtime.spent() || !matches!(&outcome, Ok(outcome) if outcome.reusable());
        self.shared.binding.borrow_mut().take();
        self.shared.journal.borrow_mut().take();
        let (stopped, cancelled) = self.shared.bridge.borrow_mut().take().map_or((None, false), |current| (current.stopped.get(), current.cancelled.get()));
        #[cfg(test)]
        self.shared.held_budget.borrow_mut().take();
        source.end()?;
        let cancelled = cancelled || cancellation.is_cancelled();
        let run = match (outcome, start) {
            (Err(lua::Error::Panic), _) => return Ok(Run::Panicked),
            _ if matches!(budget.check(), Err(IrError::Cancelled)) => { self.spent = true; Run::Terminal(Terminal::Cancelled) }
            (Ok(Outcome::Loaded), Start::Load(_)) => Run::Initialized,
            (Ok(Outcome::Listener(value)), Start::Listener { .. }) => Run::Listener(value),
            (Ok(Outcome::Handler(value)), Start::Handler { .. }) => Run::Handler(value),
            (Ok(Outcome::Failed(message)), _) => Run::Failed(diagnostic(&message)),
            (Ok(Outcome::Stopped(label)), _) => Run::Stopped(diagnostic(&label)),
            (Ok(Outcome::Terminal(Terminal::Cancelled)), _) if !self.isolated || cancelled =>
                stopped.map_or(Run::Terminal(Terminal::Cancelled), |label| Run::Stopped(label.into())),
            (Ok(Outcome::Terminal(Terminal::Deadline)), _) if !self.isolated || started.elapsed() >= duration => Run::Terminal(Terminal::Deadline),
            // TS reports a syntax error of top-level code as an initialization error; it has no other limit here.
            (Err(lua::Error::Syntax(message)), Start::Load(_)) => Run::Failed(diagnostic(&message)),
            (Ok(_), _) => self.fault("an answer to another question"),
            (Err(lua::Error::Fault(what)), _) => self.fault(&what),
            (Err(lua::Error::Memory), _) => Run::Stopped(lua::MEMORY_LABEL.into()),
            (Err(_), _) => Run::Stopped("lua-edit-limit".into()),
        };
        Ok(run)
    }

    fn fault(&mut self, what: &str) -> Run {
        self.spent = true;
        log_fault(what);
        Run::Stopped(FAULT.into())
    }
}

fn log_fault(what: &str) {
    crate::native_log::log_global("warn", "lua", format!("{FAULT} {}", crate::native_log::mask(&diagnostic(&what))));
}

/// One `runLuaEditTriggerBatch` call.
pub(super) struct Batch<'a> {
    /// `ownerChaId` of the engine cache key.
    pub owner: &'a str,
    pub mode: EditMode,
    /// The string, or for `editRequest` the prompt array, the batch starts from.
    pub content: Value,
    /// `meta.index`; `None` when TS passes no meta.
    pub index: Option<i64>,
    /// The code of each trigger whose first effect is `triggerlua`: character triggers, then module triggers.
    pub triggers: &'a [String],
    pub source: &'a Rc<dyn Conversation>,
    pub cancellation: &'a Cancellation,
    pub budget: &'a Budget,
}

/// One `triggerlua` effect: `runScripted(effect.code, { mode, lowLevelAccess, userStarted })` with no data or meta.
pub(super) struct Call<'a> {
    pub owner: &'a str,
    pub code: &'a str,
    /// The `runScripted` mode string.
    pub entry: &'a str,
    pub low_level: bool,
    pub deadline: LuaDeadline,
    pub source: &'a Rc<dyn Conversation>,
    pub cancellation: &'a Cancellation,
    pub budget: &'a Budget,
}

#[derive(Debug, PartialEq)]
pub(super) enum CallStatus {
    /// The call ran; an error or a timeout inside it was logged, as TS catches them.
    Returned,
    /// The top-level code failed, which `runScripted` throws.
    InitFailed(String),
    /// This host ended the script and reported that as its error.
    Stopped(String),
    Cancelled,
}

#[derive(Debug)]
pub(super) struct CallOutcome {
    /// `res`: the handler's first result, `Value::Undefined` when there is none.
    pub value: Value,
    pub edits: Vec<Edit>,
    pub saved: SavedEdits,
    /// `stopChat()` ran or `res === false`.
    pub stop: bool,
    pub status: CallStatus,
}

/// Deep copy, keeping the property order.
pub(super) fn copy_value(value: &Value, budget: &Budget) -> Result<Value, IrError> {
    Ok(match value {
        Value::Undefined => Value::Undefined,
        Value::Null => Value::Null,
        Value::Bool(value) => Value::Bool(*value),
        Value::Number(value) => Value::Number(*value),
        Value::Text(text) => Value::Text(text.copy(budget)?),
        Value::Array(items) => {
            let mut copy = OwnedVec::new(budget)?;
            for item in items.as_slice() { copy.push(copy_value(item, budget)?)?; }
            Value::Array(copy)
        }
        Value::Object(entries) => {
            let mut copy = OwnedVec::new(budget)?;
            for (key, item) in entries.as_slice() { copy.push((key.copy(budget)?, copy_value(item, budget)?))?; }
            Value::Object(copy)
        }
    })
}

fn units(text: &Text) -> Vec<u16> { text.units().collect() }

fn utf16(text: &str) -> Vec<u16> { text.encode_utf16().collect() }

/// `console.error({ code, mode })` as `runScripted` logs a caught failure, without the card's message.
pub(super) fn note(code: &str, mode: &str) {
    const MODES: [&str; 10] = ["input", "output", "start", "onButtonClick", "onFormSubmit", "editRequest", "editDisplay", "editInput",
        "editOutput", "manual"];
    let mode = if MODES.contains(&mode) { mode } else { "custom" };
    crate::native_log::log_global("warn", "lua", format!("{code} mode={mode}"));
}

/// `JSON.parse` of what a listener returned. Where it threw, `res` already held the string.
fn listener_result(result: &[u16], budget: &Budget, invalid: impl FnOnce(String)) -> Result<Value, IrError> {
    let text = Text::from_units(result, budget)?;
    match json::parse_json_text(&text, budget) {
        Err(IrError::Syntax { .. }) => { invalid(RESULT_SYNTAX.into()); Ok(Value::Text(text)) }
        parsed => parsed,
    }
}

/// The function the `runScripted` switch calls for a mode string (`scriptings.ts:1475-1534`).
enum Entry<'a> {
    /// The global named `name`, with the access key and then `extra`.
    Handler { name: &'a str, extra: &'static [&'static str] },
    /// `callListenMain(mode, key, value, meta)`.
    Listener { mode: &'a str, display: bool },
}

fn entry(mode: &str) -> Entry<'_> {
    match mode {
        "input" => Entry::Handler { name: "onInput", extra: &[] },
        "output" => Entry::Handler { name: "onOutput", extra: &[] },
        "start" => Entry::Handler { name: "onStart", extra: &[] },
        // A trigger passes no data (`''`) and no meta (`{}`).
        "onButtonClick" => Entry::Handler { name: "onButtonClick", extra: &[""] },
        "onFormSubmit" => Entry::Handler { name: "onFormSubmit", extra: &["", "{}"] },
        "editRequest" | "editInput" | "editOutput" => Entry::Listener { mode, display: false },
        "editDisplay" => Entry::Listener { mode, display: true },
        name => Entry::Handler { name, extra: &[] },
    }
}

/// What one engine may hold. `getFullChat` passes the longest history a send loads, which the script decodes, through it.
/// A host argument counts eight bytes for each of its own, so `setFullChat` can write as much JSON back as a budget admits.
/// TypeScript has no such bound but the page's memory.
pub(crate) const LIMITS: Limits = Limits { memory_bytes: 256 << 20, source_bytes: 8 << 20,
    values: ValueLimits { depth: 128, nodes: 1 << 22, utf8_bytes: 512 << 20 } };

/// `functionTimeout` of each deadline class.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Deadlines {
    /// `LUA_LISTENER_TIMEOUT_MS`.
    pub listener: Duration,
    /// `LUA_USER_HANDLER_TIMEOUT_MS`.
    pub user_started: Duration,
}

impl Default for Deadlines {
    fn default() -> Self { Self { listener: Duration::from_secs(5), user_started: Duration::from_secs(60) } }
}

impl Deadlines {
    fn of(self, class: LuaDeadline) -> Duration {
        match class { LuaDeadline::Listener => self.listener, LuaDeadline::UserStarted => self.user_started }
    }
}

/// The engine cache key of `scriptings.ts:1649`: owner, mode string, code and deadline class.
pub(super) type EngineKey = (String, String, String, LuaDeadline);

/// The intermediate value and writes travel with the batch, while globals stay in each listener's VM.
#[derive(Default)]
pub(super) struct Listeners {
    /// The result so far, kept past a listener that declined or failed. None is the batch's original content.
    data: Option<Value>,
    edits: Vec<Edit>,
    saved: SavedEdits,
}

impl Listeners {
    pub(super) fn data<'a>(&'a self, original: &'a Value) -> &'a Value { self.data.as_ref().unwrap_or(original) }

    pub(super) fn finish(self, original: Value, status: Result<Option<Status>, String>) -> Result<EditOutcome, EditFailure> {
        match status {
            Ok(status) => Ok(EditOutcome { value: self.data.unwrap_or(original), edits: self.edits,
                saved: self.saved, status: status.unwrap_or(Status::Completed) }),
            Err(reason) => Err(EditFailure::new(reason, self.edits, self.saved)),
        }
    }
}

const INIT_TIMEOUT: &str = "Lua initialization timed out";

enum Init { Ready, Failed(String), Cancelled, Panicked }

/// Owns the engines across requests, keyed as TS keys them.
pub(super) struct LuaHost {
    pub(super) engine: &'static dyn lua::Engine,
    /// Each engine with the use count of its last use.
    engines: HashMap<EngineKey, (Engine, u64)>,
    pub(super) memory_budget: Option<Arc<dyn MemoryBudget>>,
    uses: u64,
    capacity: usize,
    limits: Limits,
    deadlines: Deadlines,
    wrapper: (String, String),
    /// The current request's channel to its owner, which serves the [`OWNER_API`] calls.
    pub(super) calls: Option<OwnerCalls>,
}

impl LuaHost {
    pub(super) fn cached(&self) -> bool { !self.engines.is_empty() }

    /// `deadlines` bound the top-level code and each call; `capacity` is the `scriptingEngineCacheEntries` budget.
    pub(super) fn new(limits: Limits, deadlines: Deadlines, capacity: usize) -> Result<Self, String> {
        Ok(Self { engine: lua_engines::engine(), engines: HashMap::new(), memory_budget: None, uses: 0, capacity, limits, deadlines, wrapper: wrapper()?, calls: None })
    }

    // `evictIdleScriptingEngines` after each use: the least recently used engines go first.
    fn evict_idle(&mut self) {
        while self.engines.len() > self.capacity {
            let Some(oldest) = self.engines.iter().min_by_key(|(_, (_, used))| *used).map(|(key, _)| key.clone()) else { return };
            self.engines.remove(&oldest);
        }
    }

    /// Runs the wrapper and the code once for an engine the cache does not hold.
    fn initialize(&mut self, key: &EngineKey, source: &Rc<dyn Conversation>, cancellation: &Cancellation,
        edits: &mut Vec<Edit>, journal: &Rc<RefCell<Journal>>) -> Result<Init, String> {
        if self.engines.contains_key(key) { return Ok(Init::Ready); }
        let code = &key.2;
        let text = format!("{}{code}{}", self.wrapper.0, self.wrapper.1);
        let limits = Limits { source_bytes: self.limits.source_bytes.saturating_add(text.len() - code.len()), ..self.limits };
        let budget = self.memory_budget.clone();
        #[cfg(test)]
        let budget = if key.1 == EditMode::Output.listener() && code.starts_with(super::lua_thread::TEST_NO_OUTPUT_MEMORY) {
            Some(super::lua_thread::exhausted_budget())
        } else { budget };
        let mut loads = 0;
        let (engine, run) = loop {
            let mut engine = match Engine::new(self.engine, limits, budget.clone()) {
                Ok(engine) => engine,
                // Lua can report a refused stack expansion as a stack error during API registration.
                Err(lua::Error::Memory | lua::Error::Stack) => return Ok(Init::Failed(stopped_message(lua::MEMORY_LABEL))),
                Err(lua::Error::Panic) => return Ok(Init::Panicked),
                Err(lua::Error::Fault(what)) => {
                    log_fault(&what);
                    return Ok(Init::Failed(stopped_message(FAULT)));
                }
                Err(error) => return Err(error.to_string()),
            };
            let bridge = bridge(&self.calls, cancellation, &journal.borrow().budget);
            // Top-level code has no key, so its writes are refused.
            let terms = Terms { permissions: Permissions::Safe, duration: self.deadlines.of(key.3), cancellation: cancellation.clone(), bridge };
            let run = engine.run(Start::Load(&text), source, journal, terms);
            edits.extend(std::mem::take(&mut *engine.shared.edits.borrow_mut()));
            loads += 1;
            // The engine can have ended although the code ran well. A new one runs it once more.
            if loads > 1 || !engine.spent || !matches!(run, Ok(Run::Initialized)) { break (engine, run); }
        };
        Ok(match run? {
            Run::Initialized if engine.spent => {
                log_fault("it ended with the code it had loaded");
                Init::Failed(stopped_message(FAULT))
            }
            Run::Initialized => {
                self.engines.insert(key.clone(), (engine, 0));
                Init::Ready
            }
            // TS discards the engine and throws.
            Run::Failed(message) => Init::Failed(message),
            Run::Terminal(Terminal::Deadline) => Init::Failed(INIT_TIMEOUT.into()),
            Run::Stopped(label) => Init::Failed(stopped_message(&label)),
            Run::Terminal(Terminal::Cancelled) => Init::Cancelled,
            Run::Panicked => Init::Panicked,
            Run::Listener(_) | Run::Handler(_) => unreachable!("a run answers only what it was asked"),
        })
    }

    /// One run of a cached engine, whose writes it hands over, and whether `stopChat` ran. An engine that ended for good leaves
    /// the cache here, whatever else goes wrong.
    fn run_cached(&mut self, key: &EngineKey, start: Start<'_>, source: &Rc<dyn Conversation>, journal: &Rc<RefCell<Journal>>,
        terms: Terms, edits: &mut Vec<Edit>) -> Result<(Run, bool), String> {
        let engine = self.engine(key)?;
        let run = engine.run(start, source, journal, terms);
        edits.extend(std::mem::take(&mut *engine.shared.edits.borrow_mut()));
        for code in engine.shared.dropped.take() { note(code, &key.1); }
        let stop = engine.shared.stop.get();
        if engine.spent { self.engines.remove(key); }
        run.map(|run| (run, stop))
    }

    fn engine(&mut self, key: &EngineKey) -> Result<&mut Engine, String> {
        let (engine, used) = self.engines.get_mut(key).ok_or("initialized engine is missing")?;
        self.uses += 1;
        *used = self.uses;
        Ok(engine)
    }

    #[cfg(test)]
    pub(super) fn run(&mut self, batch: Batch<'_>) -> Result<EditOutcome, EditFailure> {
        self.run_with_notice(batch, None, false)
    }

    fn run_with_notice(&mut self, batch: Batch<'_>, notice: Option<&RequestListenerNoticeSink>, output_waits: bool)
        -> Result<EditOutcome, EditFailure> {
        let mut listeners = Listeners::default();
        let status = self.run_listeners(&batch, notice, output_waits, &mut listeners);
        listeners.finish(batch.content, status)
    }

    /// None means that all supplied listeners ran and the batch can continue on another engine.
    pub(super) fn run_listeners(&mut self, batch: &Batch<'_>, notice: Option<&RequestListenerNoticeSink>,
        output_waits: bool, listeners: &mut Listeners) -> Result<Option<Status>, String> {
        let edits = &mut listeners.edits;
        let journal = Journal::new(batch.budget);
        journal.borrow_mut().saved = std::mem::take(&mut listeners.saved);
        let report = |kind| { if let Some(notice) = notice { notice(kind); } };
        let mut data = listeners.data.take();
        let result = (|| {
            let ir = |error: IrError| format!("ir: {error:?}");
            let budget = batch.budget;
            let data = match &mut data {
                Some(data) => data,
                None => data.insert(copy_value(&batch.content, budget).map_err(ir)?),
            };
            let display = batch.mode == EditMode::Display;
            let mut meta = OwnedVec::new(budget).map_err(ir)?;
            if let Some(index) = batch.index { meta.push((Text::from_str("index", budget).map_err(ir)?, Value::Number(index as f64))).map_err(ir)?; }
            let meta = units(&json::stringify(&Value::Object(meta), budget).map_err(ir)?.ok_or("meta has no JSON text")?);
            let name = batch.mode.listener();
            for code in batch.triggers {
                let failed = |message| report(RequestListenerNotice::Error { message, script: Some(code.clone()) });
                self.evict_idle();
                if batch.cancellation.is_cancelled() { return Ok(Some(Status::Cancelled)); }
                let key = (batch.owner.to_owned(), name.to_owned(), code.clone(), LuaDeadline::Listener);
                match self.initialize(&key, batch.source, batch.cancellation, edits, &journal)? {
                    Init::Ready => {}
                    // TS discards the engine and the batch returns its original content.
                    Init::Failed(message) => {
                        if display && message == INIT_TIMEOUT { report(RequestListenerNotice::Timeout); }
                        return Ok(Some(Status::Completed));
                    }
                    Init::Cancelled => return Ok(Some(Status::Cancelled)),
                    Init::Panicked => return Err(PANICKED.into()),
                }
                // A script without a listener for this mode is not called, and the value goes on as it is.
                if !self.engine(&key)?.listens(name) { continue; }
                let value = match (&*data, display) {
                    (Value::Text(text), true) => units(text),
                    (_, true) => return Err("lua-edit-display-data".into()),
                    (_, false) => units(&json::stringify(data, budget).map_err(|error| match (batch.mode, error) {
                        (EditMode::Request, IrError::Limit(_)) => REQUEST_LIMIT.into(),
                        (_, error) => ir(error),
                    })?.ok_or("lua-edit-undefined-data")?),
                };
                let permissions = if display { Permissions::EditDisplay } else { Permissions::Safe };
                let mut bridge = bridge(&self.calls, batch.cancellation, budget);
                // An input or request listener hands its writes over before a wait as a trigger's script does.
                let prior = match batch.mode { EditMode::Output => Some(None), EditMode::Input | EditMode::Request => Some(Some(Vec::new())), _ => None };
                if let (Some(current), Some(prior), true) = (bridge.as_mut(), prior, output_waits) {
                    current.output = Some(OutputWrites::new(&journal, prior));
                }
                let terms = Terms { permissions, duration: self.deadlines.listener, cancellation: batch.cancellation.clone(), bridge };
                let start = Start::Listener { mode: name, value: &value, meta: &meta };
                let (run, _) = self.run_cached(&key, start, batch.source, &journal, terms, edits)?;
                return Ok(Some(match run {
                    Run::Listener(None) => continue,
                    Run::Failed(message) => {
                        note("lua-listener-error", name);
                        failed(shown_error(&self.wrapper.0, &message));
                        continue
                    }
                    Run::Listener(Some(result)) if display => { *data = Value::Text(Text::from_units(&result, budget).map_err(ir)?); continue }
                    Run::Listener(Some(result)) => match listener_result(&result, budget, failed) {
                        Ok(Value::Null | Value::Undefined) => continue,
                        Ok(value) => { *data = value; continue }
                        Err(IrError::Cancelled) => {
                            // The send is over, and the script with it.
                            self.engines.remove(&key);
                            Status::Cancelled
                        }
                        Err(_) => {
                            failed(stopped_message("lua-edit-limit"));
                            continue
                        }
                    }
                    // TS logs the timeout and goes on with the next listener.
                    Run::Terminal(Terminal::Deadline) => {
                        note("lua-listener-timeout", name);
                        report(RequestListenerNotice::Timeout);
                        continue
                    }
                    // The view names a listener that could not run.
                    Run::Stopped(label) if display => return Err(label),
                    Run::Stopped(label) => {
                        note("lua-listener-error", name);
                        failed(stopped_message(&label));
                        continue
                    }
                    Run::Terminal(Terminal::Cancelled) => Status::Cancelled,
                    Run::Panicked => return Err(PANICKED.into()),
                    Run::Initialized | Run::Handler(_) => unreachable!("a run answers only what it was asked"),
                }));
            }
            self.evict_idle();
            Ok(None)
        })();
        // A failed initializer returns the original content whatever ran before it.
        listeners.data = data.filter(|_| !matches!(result, Ok(Some(Status::Completed))));
        listeners.saved = journal.borrow_mut().take();
        result
    }

    #[cfg(test)]
    pub(super) fn call(&mut self, call: Call<'_>) -> Result<CallOutcome, EditFailure> {
        self.call_with_notice(call, None, None, None)
    }

    /// The `runScripted` call of one `triggerlua` effect. `press` holds the data and meta of a call the user started,
    /// whose handler error is shown.
    fn call_with_notice(&mut self, call: Call<'_>, notice: Option<&RequestListenerNoticeSink>, prior: Option<Vec<Effect>>,
        press: Option<&[Vec<u16>]>) -> Result<CallOutcome, EditFailure> {
        let mut edits = Vec::new();
        let journal = Journal::new(call.budget);
        let mut stop = false;
        let result = (|| -> Result<(Value, CallStatus), String> {
            let ir = |error: IrError| format!("ir: {error:?}");
            let budget = call.budget;
            self.evict_idle();
            if call.cancellation.is_cancelled() { return Ok((Value::Undefined, CallStatus::Cancelled)); }
            let key = (call.owner.to_owned(), call.entry.to_owned(), call.code.to_owned(), call.deadline);
            match self.initialize(&key, call.source, call.cancellation, &mut edits, &journal)? {
                Init::Ready => {}
                Init::Failed(message) => return Ok((Value::Undefined, CallStatus::InitFailed(shown_error(&self.wrapper.0, &message)))),
                Init::Cancelled => return Ok((Value::Undefined, CallStatus::Cancelled)),
                Init::Panicked => return Err(PANICKED.into()),
            }
            let entry = entry(call.entry);
            if let Entry::Listener { mode, .. } = &entry {
                if !self.engine(&key)?.listens(mode) {
                    self.evict_idle();
                    // The data a trigger passes.
                    return Ok((Value::Text(Text::from_str("", budget).map_err(ir)?), CallStatus::Returned));
                }
            }
            let display = matches!(entry, Entry::Listener { display: true, .. });
            let permissions = if display { Permissions::EditDisplay } else if call.low_level { Permissions::LowLevel } else { Permissions::Safe };
            let mut bridge = bridge(&self.calls, call.cancellation, budget);
            if let (Some(current), Some(prior)) = (&mut bridge, prior) {
                current.output = Some(OutputWrites::new(&journal, Some(prior)));
            }
            let terms = Terms { permissions, duration: self.deadlines.of(call.deadline), cancellation: call.cancellation.clone(), bridge };
            let extra = |values: &[&str]| values.iter().map(|value| utf16(value)).collect::<Vec<_>>();
            let (value, arguments);
            let start = match entry {
                Entry::Handler { name, extra: defaults } => {
                    arguments = press.filter(|data| !data.is_empty()).map_or_else(|| extra(defaults), <[_]>::to_vec);
                    Start::Handler { name, arguments: &arguments }
                }
                // The data is `''`: JSON text, or as is for `editDisplay`.
                Entry::Listener { mode, display } => {
                    value = extra(&[if display { "" } else { "\"\"" }, "{}"]);
                    Start::Listener { mode, value: &value[0], meta: &value[1] }
                }
            };
            let (run, stopped) = self.run_cached(&key, start, call.source, &journal, terms, &mut edits)?;
            // A stop `stopChat` set stays after an error, as `ScriptingEngineState.stopSending` does.
            stop = stopped;
            let calls = &self.calls;
            let report = |message: String| -> Result<(), String> {
                if press.is_none() {
                    if let Some(notice) = notice { notice(RequestListenerNotice::Error { message, script: Some(call.code.to_owned()) }); }
                    return Ok(());
                }
                // The owner shows the message before the next script runs. Nothing waits for the answer.
                let shown = Text::from_str(&handler_error(call.entry, &message), budget).map_err(ir)?;
                if let Some(owner) = self::bridge(calls, call.cancellation, budget) {
                    drop(owner.send(HostCall::Page(PageCall::Error(Value::Text(shown)))));
                }
                Ok(())
            };
            let value = match run {
                Run::Handler(value) => {
                    if value == Scalar::Boolean(false) { stop = true; }
                    match value {
                        Scalar::Nil => Value::Undefined,
                        Scalar::Boolean(value) => Value::Bool(value),
                        Scalar::Number(value) => Value::Number(value),
                        // Only `false` means something to the caller.
                        Scalar::String(value) => Text::from_str(&value, budget).map_or(Value::Undefined, Value::Text),
                        Scalar::Other => Value::Undefined,
                    }
                }
                Run::Listener(Some(result)) if display => Value::Text(Text::from_units(&result, budget).map_err(ir)?),
                Run::Listener(Some(result)) => {
                    let mut invalid = None;
                    let value = listener_result(&result, budget, |message| invalid = Some(message)).unwrap_or_else(|_| {
                        invalid = Some(stopped_message("lua-edit-limit"));
                        Value::Undefined
                    });
                    if matches!(value, Value::Bool(false)) { stop = true; }
                    if let Some(message) = invalid { report(message)?; }
                    value
                }
                // `callListenMain` returns the data it was given, `''` as JSON text or as is.
                Run::Listener(None) => Value::Text(Text::from_str("", budget).map_err(ir)?),
                Run::Failed(message) => {
                    note("lua-handler-error", call.entry);
                    report(shown_error(&self.wrapper.0, &message))?;
                    Value::Undefined
                }
                Run::Terminal(Terminal::Deadline) => {
                    note("lua-listener-timeout", call.entry);
                    if let Some(notice) = notice { notice(RequestListenerNotice::Timeout); }
                    Value::Undefined
                }
                Run::Terminal(Terminal::Cancelled) => return Ok((Value::Undefined, CallStatus::Cancelled)),
                Run::Stopped(label) => {
                    note("lua-handler-error", call.entry);
                    report(stopped_message(&label))?;
                    return Ok((Value::Undefined, CallStatus::Stopped(label)));
                }
                Run::Panicked => return Err(PANICKED.into()),
                Run::Initialized => unreachable!("a run answers only what it was asked"),
            };
            self.evict_idle();
            Ok((value, CallStatus::Returned))
        })();
        let saved = journal.borrow_mut().take();
        match result {
            Ok((value, status)) => Ok(CallOutcome { value, edits, saved, stop, status }),
            Err(reason) => Err(EditFailure::new(reason, edits, saved)),
        }
    }
}

/// The records a request reads.
pub(super) enum Records<'a> {
    /// The preparation snapshot, with the request's view replayed over it.
    Snapshot(&'a Arc<ConversationSnapshot>),
    ProcessedSnapshot(&'a Arc<ConversationSnapshot>, &'a PersonaProcessor),
    /// The snapshot of a send's preparation, whose Lua character and local lorebook writes the send stores.
    Preparation(&'a Arc<ConversationSnapshot>, Option<&'a PersonaProcessor>),
    /// An owner retains this source and selects its actual flush/seal boundary separately.
    #[cfg_attr(not(test), allow(dead_code))]
    Live(&'a Rc<dyn Conversation>),
    /// The store path, which reads the store through an access scope and ignores the view.
    #[cfg(test)]
    Store { access: &'a Rc<ScriptStoreAccess>, store: &'a Rc<RefCell<PersistentStore>> },
}

impl Records<'_> {
    fn source(&self, view: &LuaView, trigger: bool, budget: &Budget) -> Result<Rc<dyn Conversation>, String> {
        match self {
            Self::Snapshot(snapshot) => Ok(Rc::new(Overlay::new(Arc::clone(snapshot), view, trigger, budget)?)),
            Self::ProcessedSnapshot(snapshot, processor) => Ok(Rc::new(Overlay::new(Arc::clone(snapshot), view, trigger, budget)?
                .with_processor(Rc::clone(processor)))),
            Self::Preparation(snapshot, processor) => {
                let overlay = Overlay::new(Arc::clone(snapshot), view, trigger, budget)?.with_record_writes();
                Ok(Rc::new(match processor { Some(processor) => overlay.with_processor(Rc::clone(processor)), None => overlay }))
            }
            Self::Live(source) => {
                if !view.effects.is_empty() || !view.locals.is_empty() { return Err("lua-live-view-owner-boundary".into()); }
                Ok(Rc::clone(source))
            },
            #[cfg(test)]
            Self::Store { access, store } => Ok(Rc::new(StoreSource::new(Rc::clone(access), Rc::clone(store), budget.clone())
                .with_locals(if trigger { &view.locals } else { &[] })?)),
        }
    }
}

/// What the owner supplies beside the request. Triggers are the selected character's first-effect Lua scripts followed by
/// module scripts, for an edit batch. The owner constructs `LuaHost` with `scriptingEngineCacheEntries`.
pub(super) struct Context<'a> {
    pub owner: &'a str,
    pub triggers: &'a [String],
    pub records: Records<'a>,
    pub cancellation: &'a Cancellation,
    pub budget: &'a Budget,
}

fn unsupported(label: Cow<'static, str>) -> HostReply { HostReply::Unsupported(label) }

/// The one seam from this host's types to the IR host protocol.
#[cfg(test)]
pub(super) fn answer(host: &mut LuaHost, request: HostRequest, context: Context<'_>) -> Result<HostReply, EditFailure> {
    answer_with_notice(host, request, context, None, false)
}

pub(super) fn answer_with_notice(host: &mut LuaHost, request: HostRequest, context: Context<'_>,
    notice: Option<&RequestListenerNoticeSink>, output_waits: bool) -> Result<HostReply, EditFailure> {
    answer_boundary(host, request, context, None, notice, output_waits)
}

#[cfg(test)]
pub(super) fn answer_owned(host: &mut LuaHost, request: HostRequest, context: Context<'_>, finish: VariableFinish)
    -> Result<HostReply, EditFailure> {
    answer_boundary(host, request, context, Some(finish), None, false)
}

fn answer_boundary(host: &mut LuaHost, request: HostRequest, context: Context<'_>, finish: Option<VariableFinish>,
    notice: Option<&RequestListenerNoticeSink>, output_waits: bool)
    -> Result<HostReply, EditFailure> {
    let HostRequest::Lua { trigger, mode, payload, view } = request else { return Ok(unsupported(Cow::Borrowed("lua-request"))) };
    let index = match trigger {
        LuaTrigger::Edit { index } => index,
        LuaTrigger::Effect { call, .. } => {
            let notice = match mode {
                LuaMode::Trigger(TriggerMode::Display) => None,
                LuaMode::Trigger(TriggerMode::Output | TriggerMode::Input) => notice.cloned(),
                _ => notice.cloned().map(|notice| -> RequestListenerNoticeSink {
                    let name = String::from_utf16_lossy(&units(&call.entry));
                    Arc::new(move |raised| notice(match raised {
                        RequestListenerNotice::Error { message, script } => RequestListenerNotice::Trigger { name: name.clone(), message, script },
                        raised => raised,
                    }))
                }),
            };
            let press = payload.array().map(|data| data.iter().filter_map(|value| match value {
                Value::Text(text) => Some(units(text)),
                _ => None,
            }).collect::<Vec<_>>());
            return trigger_reply(host, call, view, &context, finish, notice.as_ref(), output_waits, press.as_deref());
        }
    };
    // `runLuaEditTrigger` returns the content for `editprocess` without running Lua.
    if matches!(mode, LuaMode::Script(ScriptMode::EditProcess)) {
        return Ok(HostReply::Lua(LuaReply { value: payload, effects: Vec::new(), stop_sending: false }));
    }
    let Some(mode) = EditMode::from_mode(mode) else { return Ok(unsupported(Cow::Borrowed("lua-trigger"))) };
    let source = match context.records.source(&view, false, context.budget) {
        Ok(source) => source,
        Err(label) => return Ok(unsupported(Cow::Owned(label))),
    };
    let raw = matches!(context.records, Records::Snapshot(_) | Records::ProcessedSnapshot(_, _) | Records::Preparation(_, _));
    let batch = Batch { owner: context.owner, mode, content: payload, index, triggers: context.triggers, source: &source,
        cancellation: context.cancellation, budget: context.budget };
    let result = host.run_with_notice(batch, notice, output_waits);
    edit_reply(result, &*source, finish, raw, matches!(context.records, Records::Live(_)))
}

pub(super) fn edit_reply(result: Result<EditOutcome, EditFailure>, source: &dyn Conversation, finish: Option<VariableFinish>,
    raw: bool, live: bool) -> Result<HostReply, EditFailure> {
    let mut outcome = match result {
        Ok(outcome) => outcome,
        Err(mut failure) => {
            if let Some(finish) = finish {
                match source.finish_variables(finish) {
                    Ok(effects) => failure.saved.effects.extend(effects),
                    Err(reason) => return Err(EditFailure::new(format!("{}; variable settlement: {reason}", failure.reason), failure.edits, failure.saved)),
                }
            }
            else if !live {
                if let Err(reason) = legacy_variable_effects(&mut failure.saved, &failure.edits, raw) {
                    return Err(EditFailure::new(format!("{}; legacy effects: {reason}", failure.reason), failure.edits, failure.saved));
                }
            }
            return Err(failure);
        }
    };
    if let Some(finish) = finish {
        match source.finish_variables(finish) {
            Ok(effects) => outcome.saved.effects.extend(effects),
            Err(reason) => return Err(EditFailure::new(reason, outcome.edits, outcome.saved)),
        }
    }
    else if !live {
        if let Err(reason) = legacy_variable_effects(&mut outcome.saved, &outcome.edits, raw) {
            return Err(EditFailure::new(reason, outcome.edits, outcome.saved));
        }
    }
    let reason = match outcome.status {
        Status::Cancelled if outcome.edits.is_empty() && outcome.saved.effects.is_empty() => return Ok(HostReply::Cancelled),
        Status::Cancelled => Some("lua-edit-cancelled".into()),
        Status::Completed => None,
    };
    if let Some(reason) = reason { return Err(EditFailure::new(reason, outcome.edits, outcome.saved)); }
    Ok(HostReply::Lua(LuaReply { value: outcome.value, effects: outcome.saved.effects, stop_sending: false }))
}

#[allow(clippy::too_many_arguments)]
fn trigger_reply(host: &mut LuaHost, call: LuaCall, mut view: LuaView, context: &Context<'_>, finish: Option<VariableFinish>,
    notice: Option<&RequestListenerNoticeSink>, output_waits: bool, press: Option<&[Vec<u16>]>) -> Result<HostReply, EditFailure> {
    let (Some(code), Some(entry)) = (call.code.as_unicode(), call.entry.as_unicode()) else {
        return Ok(unsupported(Cow::Borrowed("lua-call-text")));
    };
    let source = match context.records.source(&view, true, context.budget) {
        Ok(source) => source,
        Err(label) => return Ok(unsupported(Cow::Owned(label))),
    };
    let raw = matches!(context.records, Records::Snapshot(_) | Records::ProcessedSnapshot(_, _) | Records::Preparation(_, _));
    let prior = output_waits.then(|| {
        view.effects.retain(|effect| matches!(effect, Effect::ChatVariable { .. }));
        view.effects
    });
    let result = host.call_with_notice(Call { owner: context.owner, code, entry, low_level: call.low_level, deadline: call.deadline, source: &source,
        cancellation: context.cancellation, budget: context.budget }, notice, prior, press);
    let mut outcome = match result {
        Ok(outcome) => outcome,
        Err(mut failure) => {
            if let Some(finish) = finish {
                match source.finish_variables(finish) {
                    Ok(effects) => failure.saved.effects.extend(effects),
                    Err(reason) => return Err(EditFailure::new(format!("{}; variable settlement: {reason}", failure.reason), failure.edits, failure.saved)),
                }
            }
            else if !matches!(context.records, Records::Live(_)) {
                if let Err(reason) = legacy_variable_effects(&mut failure.saved, &failure.edits, raw) {
                    return Err(EditFailure::new(format!("{}; legacy effects: {reason}", failure.reason), failure.edits, failure.saved));
                }
            }
            return Err(failure);
        }
    };
    if let Some(finish) = finish {
        match source.finish_variables(finish) {
            Ok(effects) => outcome.saved.effects.extend(effects),
            Err(reason) => return Err(EditFailure::new(reason, outcome.edits, outcome.saved)),
        }
    }
    else if !matches!(context.records, Records::Live(_)) {
        if let Err(reason) = legacy_variable_effects(&mut outcome.saved, &outcome.edits, raw) {
            return Err(EditFailure::new(reason, outcome.edits, outcome.saved));
        }
    }
    match outcome.status {
        CallStatus::Returned | CallStatus::Stopped(_) => Ok(HostReply::Lua(LuaReply { value: outcome.value, effects: outcome.saved.effects, stop_sending: outcome.stop })),
        // Top-level code holds no key, so a failed initialization wrote nothing.
        CallStatus::InitFailed(message) if outcome.edits.is_empty() => match Text::from_str(&message, context.budget) {
            Ok(message) => Ok(HostReply::Failed { message }),
            Err(error) => Err(EditFailure::new(format!("ir: {error:?}"), outcome.edits, outcome.saved)),
        },
        CallStatus::InitFailed(_) => Err(EditFailure::new("lua-init-effects".into(), outcome.edits, outcome.saved)),
        CallStatus::Cancelled if outcome.edits.is_empty() && outcome.saved.effects.is_empty() => Ok(HostReply::Cancelled),
        CallStatus::Cancelled => Err(EditFailure::new("lua-edit-cancelled".into(), outcome.edits, outcome.saved)),
    }
}

/// The effects of a call's edits, in call order.
pub(super) fn edit_effects(edits: &[Edit], budget: &Budget) -> Result<Vec<Effect>, IrError> {
    let text = |value: &str| Text::from_str(value, budget);
    let role = |role: &str| if role == "user" { MessageRole::User } else { MessageRole::Char };
    edits.iter().map(|edit| -> Result<Effect, IrError> { Ok(match edit {
        Edit::Variable { key, value } => Effect::ChatVariable { name: text(key)?, value: value.value(budget)? },
        Edit::RawVariable { .. } => return Err(IrError::Invariant("raw-variable-owner-boundary")),
        Edit::MessageData { index, data } => Effect::Message(MessageEdit::SetData { index: *index, data: Value::Text(text(data)?) }),
        Edit::MessageRole { index, role: name } => Effect::Message(MessageEdit::SetRole { index: *index, role: role(name) }),
        Edit::Cut { start, end } => Effect::Message(MessageEdit::Cut { start: *start, end: *end }),
        Edit::Append { role: name, data, chat_id } => Effect::Message(MessageEdit::Append {
            role: role(name), data: Value::Text(text(data)?), chat_id: text(chat_id)?,
        }),
        Edit::Remove { index } => Effect::Message(MessageEdit::Remove { index: *index }),
        Edit::Insert { index, role: name, data, chat_id } => Effect::Message(MessageEdit::Insert {
            index: *index, role: role(name), data: Value::Text(text(data)?), chat_id: text(chat_id)?,
        }),
        Edit::Replace { messages } => {
            let messages = serde_json::to_string(messages).map_err(|_| IrError::Invariant("message-replace"))?;
            Effect::Message(MessageEdit::Replace { messages: json::parse_json(&messages, budget)? })
        }
        Edit::CharacterField { field, value } => Effect::CharacterField { field: text(field)?, value: Text::from_units(value, budget)? },
        Edit::LocalLore { value } => {
            let value = serde_json::to_string(value).map_err(|_| IrError::Invariant("local-lore"))?;
            Effect::ChatField { field: text("localLore")?, value: json::parse_json(&value, budget)? }
        }
    }) }).collect()
}
