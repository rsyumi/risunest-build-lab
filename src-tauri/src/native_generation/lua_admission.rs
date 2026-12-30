//! Card and selected-module Lua triggers and edit listeners for input and Send:
//! the static screen that runs before reservation and the owned run's answers through the process's Lua workers.

use super::{host_port::{self, DialogReply, HostPort}, inputs::{array, conversation_modules, truth, PreparationError, PreparationSnapshot},
    ollama_decode::Cancellation, ollama_transport::TransportLimits, owner::OutputLua,
    lua_models::{self, ModelHost, Models}, redraw::RedrawSink};
use crate::persistent_store::commands::hypa::native_cache::NativeCache;
use futures::{executor::block_on, future::LocalBoxFuture, FutureExt};
use crate::native_script::lua_thread::{ConversationSnapshot, Deadlines, Gate, HostAnswer, HostCall, LuaFailure, LuaJob,
    LuaResponse, LuaThread, LuaThreadConfig, ModelReplyForm, NestedCall, RequestListenerNotice, RequestListenerNoticeSink, StopSignal, CALL_QUEUE, HOST_API, LIMITS, OWNER_API, RECORD_WRITE_API, REDRAW_API,
    WRAPPER};
use crate::persistent_store::script_access::owned_value_bytes;
use risunest_ir::history::HistoryRef;
use risunest_ir::stage::{Effect, HostReply, HostRequest, LuaMode, LuaTrigger, LuaView, PageCall, ScriptMode, StageError, TriggerMode, TriggerRequest};
use risunest_ir::{Budget, Charge, Error as IrError, Text, Value as Ir};
use risunest_native_lua_experimental::Limits;
use risunest_triggers::{input::TriggerInput, runner::{self, LuaSource}};
use serde_json::Value;
use std::{borrow::Cow, collections::{HashMap, VecDeque}, mem::size_of, sync::{atomic::{AtomicBool, Ordering}, mpsc::{self, RecvTimeoutError}, Arc, Mutex, OnceLock, PoisonError},
    ops::Range, time::{Duration, Instant}};

/// `scriptingEngineCacheEntries` of the default runtime profile (`src/ts/runtimePerformanceProfile.ts:35`).
const ENGINE_CACHE: usize = 16;
/// Names through which a source can reach a global without spelling it, so what it calls cannot be read from it.
const DYNAMIC: [&str; 4] = ["_G", "_ENV", "load", "package"];
/// How often the owned run's wait for the Lua thread looks for a hard stop of its send.
const POLL: Duration = Duration::from_millis(20);
/// The searches, requests and counts one Lua job runs at once. Later ones wait in the order the script made them.
const MAX_RUNNING: usize = 32;

fn lua_host(name: &str) -> PreparationError { PreparationError::Unsupported(format!("lua-host:{name}")) }

/// Whether the input stage answers a call of a host name under `gate`.
fn route_serves(gate: Gate, low_level: bool) -> bool {
    match gate {
        // `Stop` sets the stop of a call with the trigger's key; `Log` raises where `JSON.parse` throws.
        Gate::Served | Gate::Stop | Gate::Log | Gate::Record => true,
        // Without a low-level key the host refuses each call as TS does.
        Gate::LowLevel => !low_level,
        Gate::Always | Gate::Safe | Gate::ParsedPrompt => false,
    }
}

// Lua identifiers, with their byte offsets; words inside strings and comments count too.
fn identifiers(source: &str) -> impl Iterator<Item = (usize, &str)> {
    let word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let bytes = source.as_bytes();
    let mut index = 0;
    std::iter::from_fn(move || {
        while index < bytes.len() && !word(bytes[index]) { index += 1; }
        if index == bytes.len() { return None; }
        let start = index;
        while index < bytes.len() && word(bytes[index]) { index += 1; }
        Some((start, &source[start..index]))
    })
}

fn long_literal_len(source: &[u8]) -> Option<usize> {
    let after_bracket = source.strip_prefix(b"[")?;
    let equals = after_bracket.iter().take_while(|&&byte| byte == b'=').count();
    if after_bracket.get(equals) != Some(&b'[') { return None; }
    for (index, &byte) in source.iter().enumerate().skip(equals + 2) {
        if byte != b']' { continue; }
        let closing = &source[index + 1..];
        if closing.get(equals) == Some(&b']') && closing[..equals].iter().all(|&byte| byte == b'=') {
            return Some(index + equals + 2);
        }
    }
    Some(source.len())
}

fn short_literal_len(source: &[u8], quote: u8) -> usize {
    let mut index = 1;
    while let Some(&byte) = source.get(index) {
        index += 1;
        if byte == quote { return index; }
        if byte == b'\\' { index += 1; }
    }
    source.len()
}

// Literal and comment words can be retained by mode and member checks, but they are not direct host references.
fn non_code_ranges(source: &[u8]) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut index = 0;
    std::iter::from_fn(move || {
        while let Some(&byte) = source.get(index) {
            let rest = &source[index..];
            let length = match byte {
                b'\'' | b'"' => Some(short_literal_len(rest, byte)),
                b'[' => long_literal_len(rest),
                b'-' => rest.strip_prefix(b"--").map(|comment| 2 + long_literal_len(comment)
                    .unwrap_or_else(|| comment.iter().position(|&byte| matches!(byte, b'\r' | b'\n')).unwrap_or(comment.len()))),
                _ => None,
            };
            if let Some(length) = length {
                let start = index;
                index += length;
                return Some(start..index);
            }
            index += 1;
        }
        None
    })
}

/// The identifiers outside strings and comments.
fn code_identifiers(source: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut non_code = non_code_ranges(source.as_bytes()).peekable();
    identifiers(source).filter(move |(at, _)| {
        while non_code.peek().is_some_and(|range| range.end <= *at) { non_code.next(); }
        !non_code.peek().is_some_and(|range| range.contains(at))
    })
}

fn is_dynamic(source: &str) -> bool { code_identifiers(source).any(|(_, word)| DYNAMIC.contains(&word)) }

// Each function the prelude defines by name (`function NAME(`), with the words of its text up to the next definition.
fn helpers(prelude: &'static str) -> Vec<(&'static str, Vec<&'static str>)> {
    let mut helpers: Vec<(&'static str, Vec<&'static str>)> = Vec::new();
    let mut words = identifiers(prelude).peekable();
    while let Some((at, word)) = words.next() {
        let defined = (word == "function").then(|| {
            let rest = prelude[at + word.len()..].trim_start();
            let name = rest.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).next().filter(|name| !name.is_empty())?;
            rest[name.len()..].trim_start().starts_with('(').then_some(name)
        }).flatten();
        match (defined, helpers.last_mut()) {
            (Some(name), _) => { words.next(); helpers.push((name, Vec::new())); }
            (None, Some((_, body))) => body.push(word),
            (None, None) => {}
        }
    }
    helpers
}

/// The names an input script may not use, each with the host name its decline carries: every host name the input stage
/// does not answer, and every prelude helper that reaches one.
struct Profile { declined: HashMap<&'static str, &'static str> }

fn profile(low_level: bool) -> &'static Profile {
    static PROFILES: OnceLock<[Profile; 2]> = OnceLock::new();
    let build = |low_level: bool| {
        let mut declined: HashMap<&'static str, &'static str> = HOST_API.iter()
            .filter(|(name, _, gate)| !(route_serves(*gate, low_level) || REDRAW_API.contains(name)))
            .map(|(name, ..)| (*name, *name)).collect();
        let helpers = helpers(WRAPPER);
        loop {
            let reached: Vec<_> = helpers.iter().filter(|(helper, _)| !declined.contains_key(helper))
                .filter_map(|(helper, body)| body.iter().find_map(|word| declined.get(word)).map(|host| (*helper, *host))).collect();
            if reached.is_empty() { break; }
            declined.extend(reached);
        }
        Profile { declined }
    };
    &PROFILES.get_or_init(|| [build(false), build(true)])[usize::from(low_level)]
}

// The plain string argument of a direct `listenEdit` call.
fn listener(call: &str) -> Option<&str> {
    let rest = call.trim_start().strip_prefix('(')?.trim_start();
    let quote = rest.chars().next().filter(|quote| matches!(quote, '"' | '\''))?;
    let (name, rest) = rest[1..].split_once(quote)?;
    rest.trim_start().starts_with(',').then_some(name)
}

/// Whether the input stage can answer what `code` calls. The rest runs as an interaction.
fn screen_source(code: &str, low_level: bool) -> Result<(), PreparationError> {
    let profile = profile(low_level);
    for (_, word) in code_identifiers(code) {
        let host = if DYNAMIC.contains(&word) { Some(word) } else { profile.declined.get(word).copied() };
        if let Some(host) = host { return Err(lua_host(host)); }
    }
    Ok(())
}

// The names that reach one of `hosts`: the host names and each prelude helper whose text reaches one.
fn reaching(hosts: &[&'static str]) -> Vec<&'static str> {
    let mut names = hosts.to_vec();
    let helpers = helpers(WRAPPER);
    loop {
        let reached: Vec<_> = helpers.iter().filter(|(helper, body)| !names.contains(helper) && body.iter().any(|word| names.contains(word)))
            .map(|(helper, _)| *helper).collect();
        if reached.is_empty() { return names; }
        names.extend(reached);
    }
}

/// The Lua of the selected modules, each with its module's low-level access.
#[derive(Clone, Copy, Default)]
pub(super) struct ModuleLua<'a> {
    /// The scripts that lead a trigger, which the edit batches run too.
    pub listeners: &'a [(Text, bool)],
    /// The scripts beside other effects, which only their own trigger runs.
    pub embedded: &'a [(Text, bool)],
}

impl<'a> ModuleLua<'a> {
    pub(super) fn is_empty(self) -> bool { self.listeners.is_empty() && self.embedded.is_empty() }

    fn iter(self) -> impl Iterator<Item = &'a (Text, bool)> { self.listeners.iter().chain(self.embedded) }

    fn sources(self) -> impl Iterator<Item = Cow<'a, str>> { self.iter().map(|(code, _)| source_text(code)) }
}

/// A manual entry can invoke a host global in any selected script. Only triggers with the low-level
/// key can load active lore, generate an image, ask a model, request a URL or search. Edit listeners can open dialogs and fetch avatar images.
#[derive(Default)]
pub(super) struct Interactions {
    pub page: Option<&'static str>,
    pub similarity: bool,
    pub request: bool,
    pub models: Models,
    /// A source can call any host its key allows by a name built at run time. The send then provides what it can, and a
    /// call of what it lacks fails by name.
    pub dynamic: bool,
    /// The same with low-level access.
    pub dynamic_low_level: bool,
}

impl Interactions {
    fn scan(&mut self, source: &str, low_level: bool) {
        for (_, word) in code_identifiers(source) {
            match word {
                word if DYNAMIC.contains(&word) => {
                    self.dynamic = true;
                    self.dynamic_low_level |= low_level;
                }
                "similarity" if low_level => self.similarity = true,
                "request" if low_level => self.request = true,
                "LLM" | "LLMMain" | "simpleLLM" if low_level => self.models.chat(source),
                "axLLM" | "axLLMMain" if low_level => self.models.auxiliary(source),
                "generateImage" if low_level => { self.page.get_or_insert("generateImage"); }
                "getCharacterImage" | "getCharacterImageMain" => { self.page.get_or_insert("getCharacterImageMain"); }
                "getPersonaImage" | "getPersonaImageMain" => { self.page.get_or_insert("getPersonaImageMain"); }
                "alertNormal" | "alertError" | "alertInput" | "alertSelect" | "alertConfirm" =>
                    if self.page.is_none() { self.page = OWNER_API.iter().copied().find(|name| *name == word); },
                _ => {}
            }
        }
    }
}

pub(super) fn interactions(character: &Value, modules: ModuleLua<'_>, targets: &[Text]) -> Interactions {
    let mut needs = Interactions::default();
    let card = has_lua(character);
    if !card && modules.is_empty() { return needs; }
    let low_level = card && truth(&character["lowLevelAccess"]);
    for code in lua_sources(character) { needs.scan(&code, low_level); }
    for (code, low) in modules.iter() { needs.scan(&source_text(code), *low); }
    let manual_low = low_level || modules.iter().any(|(_, low)| *low);
    for name in targets { needs.scan(&source_text(name), manual_low); }
    for effect in array(&character["triggerscript"]).iter().flat_map(|trigger| array(&trigger["effect"])) {
        let name = match effect["type"].as_str() {
            Some("runtrigger") => effect["value"].as_str(),
            Some("v2RunTrigger") => effect["target"].as_str(),
            _ => None,
        };
        if let Some(name) = name { needs.scan(name, manual_low); }
    }
    needs
}

/// Edit batches visit the card's first-effect scripts and selected modules with the safe key.
pub(super) fn edit_interactions(character: &Value, modules: &[(Text, bool)]) -> Interactions {
    let mut needs = Interactions::default();
    for code in edit_effects(character).map(code_text) { needs.scan(&code, false); }
    for (code, _) in modules { needs.scan(&source_text(code), false); }
    needs
}

/// Recheck only the batches that run after a reply.
pub(super) fn output_interactions(character: &Value, modules: ModuleLua<'_>) -> Interactions {
    let mut needs = Interactions::default();
    if !modules.is_empty() || has_output_trigger(character) {
        let low_level = truth(&character["lowLevelAccess"]);
        for code in output_effects(character).map(code_text) { needs.scan(&code, low_level); }
        for (code, low) in modules.iter() { needs.scan(&source_text(code), *low); }
    } else if has_output_listener(character) {
        return edit_interactions(character, &[]);
    }
    needs
}

/// The record fields the Lua of the card and the selected modules can write: each of the five writers a source or a
/// `runtrigger` name beside one names, directly or through a prelude helper. A name inside a string or comment counts too.
pub(super) fn record_writes<'a>(character: &'a Value, modules: ModuleLua<'a>, targets: &'a [Text]) -> Vec<&'static str> {
    if !has_lua(character) && modules.is_empty() { return Vec::new(); }
    named_record_writes(called_sources(character, modules, targets))
}

/// The scripts of the card and the selected modules, and the names their triggers run.
fn called_sources<'a>(character: &'a Value, modules: ModuleLua<'a>, targets: &'a [Text]) -> impl Iterator<Item = Cow<'a, str>> {
    let named = array(&character["triggerscript"]).iter().flat_map(|trigger| array(&trigger["effect"]))
        .filter_map(|effect| match effect["type"].as_str() {
            Some("runtrigger") => effect["value"].as_str(),
            Some("v2RunTrigger") => effect["target"].as_str(),
            _ => None,
        }).map(Cow::Borrowed);
    lua_sources(character).chain(named).chain(modules.sources()).chain(targets.iter().map(source_text))
}

/// Only the read APIs can address rows outside the prompt window. Keep scripts that can mutate
/// indexes or evaluate arbitrary code on the complete history path.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HistoryAccess { None, Read, Indirect, Complete }

pub(super) fn history_access<'a>(character: &'a Value, modules: ModuleLua<'a>, targets: &'a [Text], interaction: bool) -> HistoryAccess {
    static READ: OnceLock<Vec<&'static str>> = OnceLock::new();
    static COMPLETE: OnceLock<Vec<&'static str>> = OnceLock::new();
    if !has_lua(character) && modules.is_empty() { return HistoryAccess::None; }
    let reads = READ.get_or_init(|| reaching(&["getChatMain", "getChatData", "getChatRole", "getRecentChatsMain", "getFullChatMain",
        "getCharacterLastMessage", "getUserLastMessage"]));
    let complete = COMPLETE.get_or_init(|| reaching(&["setChat", "setChatRole", "setFullChatMain", "cutChat", "removeChat", "insertChat"]));
    // These calls do not request the prefix on their own, but can use the full conversation
    // indirectly when combined with a reader.
    static INDIRECT: OnceLock<Vec<&'static str>> = OnceLock::new();
    let indirect = INDIRECT.get_or_init(|| reaching(&["addChat", "cbs", "loadLoreBooksMain", "getPersonaDescription",
        "LLMMain", "axLLMMain", "simpleLLM"]));
    // getLoreBooks expands the matched entries' CBS. Only sends already scan records for message references.
    static LORE: OnceLock<Vec<&'static str>> = OnceLock::new();
    let lore = LORE.get_or_init(|| reaching(&["getLoreBooksMain"]));
    let (mut reader, mut other) = (false, false);
    for code in called_sources(character, modules, targets) {
        if is_dynamic(&code) { return HistoryAccess::Complete; }
        for (_, name) in code_identifiers(&code) {
            if complete.contains(&name) { return HistoryAccess::Complete; }
            reader |= reads.contains(&name);
            other |= indirect.contains(&name) || interaction && lore.contains(&name);
        }
    }
    match (reader, other) {
        (true, true) => HistoryAccess::Complete,
        (true, false) => HistoryAccess::Read,
        (false, true) => HistoryAccess::Indirect,
        _ => HistoryAccess::None,
    }
}

/// The record fields the scripts that run after the reply can write.
pub(super) fn output_record_writes<'a>(character: &'a Value, modules: ModuleLua<'a>) -> Vec<&'static str> {
    named_record_writes(reply_sources(character, modules))
}

fn named_record_writes<'a>(sources: impl Iterator<Item = Cow<'a, str>>) -> Vec<&'static str> {
    static NAMES: OnceLock<Vec<(Vec<&'static str>, &'static str)>> = OnceLock::new();
    let names = NAMES.get_or_init(|| RECORD_WRITE_API.iter().map(|(name, field)| (reaching(&[*name]), *field)).collect());
    let mut fields = Vec::new();
    for code in sources {
        for (_, word) in identifiers(&code) {
            for (reaching, field) in names {
                if reaching.iter().any(|name| *name == word) && !fields.contains(field) { fields.push(*field); }
            }
        }
        if is_dynamic(&code) {
            for (_, field) in names { if !fields.contains(field) { fields.push(*field); } }
        }
    }
    fields
}

/// Whether a word of `source` can leave an `editOutput` listener: a `listenEdit` that does not name another mode, or
/// what changes the list the batch calls.
fn registers_output_listener(source: &str, at: usize, word: &str) -> bool {
    match word {
        "listenEdit" => !matches!(listener(&source[at + word.len()..]), Some("editRequest" | "editDisplay" | "editInput")),
        "editOutputFuncs" | "callListenMain" => true,
        word => DYNAMIC.contains(&word),
    }
}

fn listens_to_output(source: &str) -> bool {
    code_identifiers(source).any(|(at, word)| registers_output_listener(source, at, word))
}

fn handles_output(source: &str) -> bool { identifiers(source).any(|(_, word)| word == "onOutput") || is_dynamic(source) }

pub(super) fn has_output_listener(character: &Value) -> bool {
    edit_effects(character).map(code_text).any(|code| listens_to_output(&code))
}

pub(super) fn has_output_trigger(character: &Value) -> bool {
    output_effects(character).map(code_text).any(|code| handles_output(&code))
}

/// The scripts of the card and the selected modules that can act after the reply, as an output handler or a listener.
fn reply_sources<'a>(character: &'a Value, modules: ModuleLua<'a>) -> impl Iterator<Item = Cow<'a, str>> {
    let handlers = output_effects(character).map(code_text).chain(modules.sources()).filter(|code| handles_output(code));
    let listeners = edit_effects(character).map(code_text).chain(modules.listeners.iter().map(|(code, _)| source_text(code)))
        .filter(|code| listens_to_output(code));
    handlers.chain(listeners)
}

/// Whether an output run executes a script: a handler, or one beside other effects the run executes.
pub(super) fn output_runs_lua(character: &Value) -> bool {
    has_output_trigger(character) || output_triggers(character).any(|effects| effects.iter().any(|effect| effect["type"] == "triggerlua")
        && !effects.iter().all(super::triggers::is_script))
}

fn source_text(code: &Text) -> Cow<'_, str> {
    code.as_unicode().map_or_else(|| Cow::Owned(String::from_utf16_lossy(&code.units().collect::<Vec<_>>())), Cow::Borrowed)
}

/// Screen the selected input program before running any effects. Only first-effect scripts join the edit batch.
pub(crate) fn screen_input(triggers: &TriggerInput, request: &TriggerRequest, budget: &Budget)
    -> Result<Option<Vec<(Text, bool)>>, StageError> {
    let sources = runner::lua_sources(triggers, request, budget)?;
    if !sources.iter().any(|source| matches!(source, LuaSource::Script { .. })) { return Ok(None); }
    let privileged = sources.iter().any(|source| matches!(source, LuaSource::Script { low_level: true, .. }));
    let failure = |error| match error {
        PreparationError::Unsupported(name) => StageError::Unsupported(name.into()),
        _ => StageError::Invalid("lua-admission".into()),
    };
    for source in &sources {
        let (text, low_level) = match source {
            LuaSource::Script { code, low_level, .. } => (source_text(code), *low_level),
            LuaSource::Manual(entry) => (source_text(entry), privileged),
        };
        screen_source(&text, low_level).map_err(failure)?;
    }
    Ok(Some(sources.into_iter().filter_map(|source| match source {
        LuaSource::Script { code, low_level, first: true } => Some((code, low_level)),
        _ => None,
    }).collect()))
}

/// What the scripts a press can run need of their owner. `name` is the global a manual trigger's scripts call.
pub(super) fn press_interactions(sources: &[LuaSource], name: Option<&Text>) -> Interactions {
    let mut needs = Interactions::default();
    if !sources.iter().any(|source| matches!(source, LuaSource::Script { .. })) { return needs; }
    let privileged = sources.iter().any(|source| matches!(source, LuaSource::Script { low_level: true, .. }));
    let codes = sources.iter().map(|source| match source {
        LuaSource::Script { code, low_level, .. } => (source_text(code), *low_level),
        LuaSource::Manual(entry) => (source_text(entry), privileged),
    }).chain(name.map(|name| (source_text(name), privileged)));
    for (code, low_level) in codes { needs.scan(&code, low_level); }
    needs
}

fn lua_sources(character: &Value) -> impl Iterator<Item = Cow<'_, str>> {
    array(&character["triggerscript"]).iter().flat_map(|trigger| array(&trigger["effect"]))
        .filter(|effect| effect["type"] == "triggerlua").map(code_text)
}

fn output_triggers(character: &Value) -> impl Iterator<Item = &[Value]> {
    array(&character["triggerscript"]).iter().filter(|trigger| super::triggers::runs_in(trigger, "output"))
        .map(|trigger| array(&trigger["effect"]))
}

fn output_effects(character: &Value) -> impl Iterator<Item = &Value> {
    output_triggers(character).flatten().filter(|effect| effect["type"] == "triggerlua")
}

/// A `triggerlua` code as the route runs it, by the rule for a malformed stored value: a primitive in its string form,
/// an object or array as empty text. The stored value is left as it is.
fn code_text(effect: &Value) -> Cow<'_, str> {
    match effect.get("code") {
        Some(Value::String(code)) => Cow::Borrowed(code),
        None => Cow::Borrowed("undefined"),
        Some(Value::Null) => Cow::Borrowed("null"),
        Some(Value::Bool(value)) => Cow::Borrowed(if *value { "true" } else { "false" }),
        Some(Value::Number(number)) => Cow::Owned(number.as_f64().map_or_else(String::new, |number| ryu_js::Buffer::new().format(number).to_owned())),
        Some(Value::Array(_) | Value::Object(_)) => Cow::Borrowed(""),
    }
}

/// Whether a source with low-level access can search by similarity.
pub(super) fn may_search(source: &str) -> bool { identifiers(source).any(|(_, word)| word == "similarity") || is_dynamic(source) }

/// Whether a trigger effect is `triggerlua`, whatever its code holds.
pub(crate) fn has_lua(character: &Value) -> bool {
    array(&character["triggerscript"]).iter().flat_map(|trigger| array(&trigger["effect"])).any(|effect| effect["type"] == "triggerlua")
}

/// Lua effects the edit batch runs before the selected modules.
fn edit_effects(character: &Value) -> impl Iterator<Item = &Value> {
    array(&character["triggerscript"]).iter().filter_map(|trigger| array(&trigger["effect"]).first())
        .filter(|effect| effect["type"] == "triggerlua")
}

pub(super) fn edit_triggers(character: &Value) -> Vec<String> {
    edit_effects(character).map(|effect| code_text(effect).into_owned()).collect()
}

/// The records shared by a stage's Lua jobs.
#[derive(Default)]
pub(crate) struct LuaRecords {
    cached: Option<(Arc<ConversationSnapshot>, Charge)>,
    record_writes: bool,
    /// The listeners of a stream, whose writes are stored with the final text and never at a wait.
    stream: bool,
    /// The user started the calls, so what they wrote is handed over before each wait.
    press: bool,
    /// The scripts of the start trigger do so too.
    start_waits: bool,
    failed_records: Option<Vec<Effect>>,
    seed: Option<super::cbs::LuaSeed>,
    /// Ends a batch of listeners after the one that runs.
    pub(super) stopped: Option<StopSignal>,
}

impl LuaRecords {
    pub(crate) fn preparation() -> Self { Self { record_writes: true, ..Self::default() } }

    pub(super) fn press() -> Self { Self { press: true, ..Self::preparation() } }

    pub(super) fn with_start_waits(self) -> Self { Self { start_waits: true, ..self } }

    pub(super) fn buffered_output() -> Self { Self { failed_records: Some(Vec::new()), ..Self::preparation() } }

    pub(super) fn failed_records(self) -> Vec<Effect> { self.failed_records.unwrap_or_default() }

    /// The next job reads the snapshot again, which others changed by `stored`. The view of each job holds a changed persona.
    pub(super) fn observe(&mut self, stored: &[&Effect], budget: &Budget) -> Result<(), StageError> {
        self.cached = None;
        let read: Vec<_> = stored.iter().copied().filter(|effect| !matches!(effect, Effect::PersonaPrompt { .. })).collect();
        match &mut self.seed { Some(seed) => seed.apply(&read, budget), None => Ok(()) }
    }

    /// The next job reads the records again once others changed one, also when no macro reads it. The variables come with
    /// each call.
    pub(super) fn outdate(&mut self, stored: &[Effect]) {
        if stored.iter().any(|effect| !matches!(effect, Effect::ChatVariable { .. })) { self.cached = None; }
    }

    pub(crate) fn set_seed(&mut self, seed: super::cbs::LuaSeed) {
        debug_assert!(self.cached.is_none());
        self.seed = Some(seed);
    }

    fn base(&self, snapshot: &PreparationSnapshot, record_bytes: usize, budget: &Budget) -> Result<(ConversationSnapshot, Charge), StageError> {
        let history = &snapshot.history;
        let mut bytes = record_bytes.saturating_add(owned_value_bytes(&snapshot.root)).saturating_add(size_of::<ConversationSnapshot>());
        if let Some(seed) = &self.seed {
            bytes = bytes.saturating_add(seed.template_default_variables.len())
                .saturating_add(seed.username.len()).saturating_add(seed.persona_prompt.len());
        }
        let charge = budget.reserve_owned(bytes)?;
        let mut records = ConversationSnapshot { history_start: history.offset(),
            root: snapshot.root.clone(), ..ConversationSnapshot::default() };
        if let Some(seed) = &self.seed {
            // Only the Lua copy gets the effective mirrors. Commit guards still use the stored root.
            records.root["templateDefaultVariables"] = Value::String(seed.template_default_variables.to_string());
            records.root["username"] = Value::String(seed.username.to_string());
            records.root["personaPrompt"] = Value::String(seed.persona_prompt.to_string());
            records.root["maxContext"] = Value::from(seed.max_context);
            records.model_texts = super::aux_request::dynamic_texts(snapshot, budget).map_err(|_| StageError::Limit("lua-model-texts".into()))?;
            records.module_lore = seed.module_lore.clone();
            records.lore_rng = seed.lore_rng.clone();
        }
        Ok((records, charge))
    }

    /// Later choices read the first answer with its actual ID and time, including a continued tail.
    pub(super) fn rebase_listener(&mut self, conversation: &Ir, fields: &[&Effect], history: Option<&HistoryRef>,
        budget: &Budget) -> Result<(), StageError> {
        let invalid = || StageError::Invalid(Cow::Borrowed("lua-output-records"));
        self.cached = None;
        let seed = self.seed.as_mut().ok_or_else(invalid)?;
        if let Some(source) = history {
            let observed = Effect::ObservedHistory { source: source.clone() };
            return seed.apply(&[&[&observed][..], fields].concat(), budget);
        }
        let messages = conversation.get(b"message", budget)?.ok_or_else(invalid)?;
        seed.set_history(risunest_ir::chat::copy_value(messages, 0, budget)?, fields, budget)
    }

    /// A fixed history with the latest raw variables followed by the listener or trigger's draft.
    pub(super) fn prepare_output(&mut self, snapshot: &PreparationSnapshot, character: &Ir, conversation: &Ir, view: &mut LuaView,
        history: Option<&HistoryRef>, budget: &Budget) -> Result<(), StageError> {
        if let Some(state) = conversation.get(b"scriptstate", budget)? {
            let state = risunest_ir::chat::copy_value(state, 0, budget)?;
            let key = Text::from_str("scriptstate", budget)?;
            view.effects.insert(0, Effect::ChatField { field: key, value: state });
        }
        if self.cached.is_some() { return Ok(()); }
        let bytes = ConversationSnapshot::record_bytes(conversation, budget)?.saturating_add(ConversationSnapshot::record_bytes(character, budget)?);
        let (mut records, charge) = self.base(snapshot, bytes, budget)?;
        let invalid = || StageError::Invalid(Cow::Borrowed("lua-output-records"));
        let Some(Value::Object(mut conversation)) = super::preparation_effects::stored(conversation) else { return Err(invalid()) };
        let Some(Value::Array(messages)) = conversation.shift_remove("message") else { return Err(invalid()) };
        conversation.shift_remove("scriptstate");
        records.character = super::preparation_effects::stored(character).ok_or_else(invalid)?;
        records.conversation = Value::Object(conversation);
        records.messages = messages;
        records.lua_history = history.cloned();
        self.cached = Some((Arc::new(records), charge));
        Ok(())
    }

    pub(super) fn stream(snapshot: &PreparationSnapshot, seed: super::cbs::LuaSeed, slot: Option<Value>, budget: &Budget)
        -> Result<Self, StageError> {
        let mut records = Self { seed: Some(seed), stream: true, ..Self::buffered_output() };
        records.capture(snapshot, slot, budget)?;
        Ok(records)
    }

    fn get(&mut self, snapshot: &PreparationSnapshot, budget: &Budget) -> Result<Arc<ConversationSnapshot>, StageError> {
        if let Some((records, _)) = &self.cached { return Ok(records.clone()); }
        self.capture(snapshot, None, budget)
    }

    fn capture(&mut self, snapshot: &PreparationSnapshot, slot: Option<Value>, budget: &Budget)
        -> Result<Arc<ConversationSnapshot>, StageError> {
        let history = &snapshot.history;
        let mut bytes = history.messages.iter().chain(&slot).map(owned_value_bytes)
            .fold(owned_value_bytes(&history.conversation), usize::saturating_add);
        let default_greeting = history.conversation.is_object() && history.conversation["fmIndex"].is_null();
        if default_greeting {
            bytes = bytes.saturating_add(owned_value_bytes(&history.character["firstMsgIndex"]))
                .saturating_add(size_of::<String>() + "fmIndex".len() + 8 * size_of::<usize>());
        }
        let (mut records, charge) = self.base(snapshot, bytes.saturating_add(owned_value_bytes(&history.character)), budget)?;
        records.character = history.character.clone();
        records.conversation = history.conversation.clone();
        if default_greeting {
            records.conversation["fmIndex"] = super::prepare::greeting_index(snapshot);
        }
        records.messages = history.messages.iter().cloned().chain(slot).collect();
        records.lua_history = match &self.seed {
            Some(seed) if self.stream => seed.history_source(budget)?,
            _ => history.source(budget)?,
        };
        let records = Arc::new(records);
        self.cached = Some((records.clone(), charge));
        Ok(records)
    }
}

fn registry() -> &'static Mutex<Option<LuaThread>> {
    static THREAD: OnceLock<Mutex<Option<LuaThread>>> = OnceLock::new();
    THREAD.get_or_init(|| Mutex::new(None))
}

/// A Lua host with TS's deadlines and TS's default engine cache size.
fn spawn(limits: Limits) -> std::io::Result<LuaThread> {
    LuaThread::spawn(LuaThreadConfig { limits, deadlines: Deadlines::default(), capacity: ENGINE_CACHE })
}

static STOPPED: AtomicBool = AtomicBool::new(false);

/// Starts the process's Lua host once; a later call keeps the running one.
pub(super) fn start() {
    STOPPED.store(false, Ordering::Release);
    running();
}

/// The process's Lua host. A call tries again to start one that could not start before.
fn running() -> &'static Mutex<Option<LuaThread>> {
    let registry = registry();
    let mut thread = registry.lock().unwrap_or_else(PoisonError::into_inner);
    if thread.is_none() && !STOPPED.load(Ordering::Acquire) { *thread = spawn(LIMITS).ok(); }
    registry
}

/// Stops the process's Lua workers on exit, cancelling active and queued calls.
pub(crate) fn shutdown() {
    STOPPED.store(true, Ordering::Release);
    let thread = registry().lock().unwrap_or_else(PoisonError::into_inner).take();
    // The owner may still be waiting for a page to acknowledge its first delivery.
    super::commands::shutdown_host_ports();
    super::interaction::reset();
    if let Some(mut thread) = thread { thread.shutdown(); }
}

// A failure of the host is the send's, under the host's own label (`lua-host-<gate>:<name>`, `lua-memory`,
// `lua-edit-cancelled`, `lua-host-panic`, ...); a reason that is not a label is `lua-host`.
fn host_failure(reason: String) -> HostReply {
    let label = reason.starts_with("lua-") && reason.len() <= 128 && reason.bytes().all(|byte| byte.is_ascii_graphic());
    HostReply::Unsupported(if label { Cow::Owned(reason) } else { Cow::Borrowed("lua-host") })
}

fn reply(response: LuaResponse, records: &mut LuaRecords) -> HostReply {
    match response {
        Ok(HostReply::Unsupported(name)) => host_failure(name.into_owned()),
        Ok(reply) => reply,
        Err(LuaFailure { reason, mut effects }) => {
            if let Some(failed) = &mut records.failed_records {
                if reason != "lua-edit-cancelled" {
                    effects.retain(|effect| match effect {
                        Effect::CharacterField { .. } => true,
                        Effect::ChatField { field, .. } => field.equals_ascii(b"localLore"),
                        _ => false,
                    });
                    *failed = effects;
                }
            }
            host_failure(reason)
        }
    }
}

type Pending<'a> = LocalBoxFuture<'a, Result<HostAnswer, StageError>>;
pub(super) type LuaRequest = Arc<dyn Fn(Option<String>) -> futures::future::BoxFuture<'static, String> + Send + Sync>;

struct PendingCall<'a> {
    operation: Pending<'a>,
    answer: mpsc::Sender<HostAnswer>,
    handler: std::sync::Weak<()>,
    /// Whether the page answers it, which it does for one call at a time.
    page: bool,
    started: bool,
}

pub(super) enum Served<'a> {
    Now(HostAnswer),
    At(Instant, HostAnswer),
    Dialog(DialogReply<'a>, Option<&'a OutputLua<'a>>),
    Pending(Pending<'a>),
    /// A pending answer that uses the page's port.
    PagePending(Pending<'a>),
    Failed(StageError),
}

pub(super) struct Services<'a> {
    pub snapshot: &'a PreparationSnapshot,
    pub budget: &'a Budget,
    pub cancel: &'a Cancellation,
    pub request: Option<&'a LuaRequest>,
    pub page: Option<&'a HostPort>,
    /// The run had a page that is gone.
    pub page_gone: bool,
    pub embedding: Option<&'a HostPort>,
    pub cache: Option<&'a NativeCache>,
    pub transport: TransportLimits,
    /// None where nothing the script changes is stored, so there is nothing to draw again.
    pub redraw: Option<&'a RedrawSink>,
    pub models: Option<ModelHost<'a>>,
}

// The host name of a call the page answers.
fn page_host(call: &PageCall) -> &'static str {
    match call {
        PageCall::Normal(_) => "alertNormal",
        PageCall::Error(_) => "alertError",
        PageCall::Input { .. } => "alertInput",
        PageCall::Select { .. } => "alertSelect",
        PageCall::Confirm(_) => "alertConfirm",
        PageCall::GetMainImage { persona: false } => "getCharacterImageMain",
        PageCall::GetMainImage { persona: true } => "getPersonaImageMain",
        PageCall::Image { .. } => "generateImage",
        _ => "page",
    }
}

/// Which answer a call of a script that cannot be made or read gets. A script may go on without it, and what it was paid
/// for or wrote before is not lost with it.
#[derive(Clone, Copy)]
enum Unanswered { Page, Request, Tokens, Similarity, Model(ModelReplyForm) }

impl Unanswered {
    fn of(call: &HostCall) -> Option<Self> {
        Some(match call {
            HostCall::Page(_) => Self::Page,
            HostCall::Request(_) => Self::Request,
            HostCall::Tokens(_) => Self::Tokens,
            HostCall::Similarity { .. } => Self::Similarity,
            HostCall::Model(call) => Self::Model(call.form),
            HostCall::Sleep { .. } | HostCall::Redraw(_) | HostCall::OutputWait(..) | HostCall::Reread { .. } => return None,
        })
    }

    /// Only a stop still ends the run, and a message of the chat that cannot be read ends the script.
    fn answer(self, error: StageError, budget: &Budget) -> Result<HostAnswer, StageError> {
        let reason = match error {
            StageError::Cancelled => return Err(error),
            StageError::History(_) => return Ok(HostAnswer::Unread),
            StageError::Invalid(name) if name.starts_with("history-") => return Ok(HostAnswer::Unread),
            StageError::Host(message) => String::from_utf16_lossy(&message),
            StageError::Unsupported(name) => match name.strip_prefix("lua-host:") {
                Some(host) => format!("{host} is not available here"),
                None => format!("not available here ({name})"),
            },
            StageError::Invalid(name) => format!("cannot be read ({name})"),
            StageError::Limit(name) => format!("too large ({name})"),
            _ => "it failed".to_owned(),
        };
        let text = |text: &str| Text::from_str(text, budget);
        Ok(match self {
            Self::Page => HostAnswer::Page(HostReply::Failed { message: text(&reason)? }),
            Self::Request => HostAnswer::Request(text(r#"{"status":400,"data":"internal error"}"#)?),
            Self::Tokens => HostAnswer::TokensError(text(&reason)?),
            Self::Similarity => HostAnswer::SimilarityError(text(&reason)?),
            Self::Model(form) => lua_models::failed(form, text(&format!("Error: {reason}"))?, budget)?,
        })
    }
}

fn page_reply(answer: host_port::HostAnswer, budget: &Budget) -> Result<HostAnswer, StageError> {
    use host_port::HostAnswer as Reply;
    Ok(HostAnswer::Page(match answer {
        Reply::Unchanged => HostReply::Value(Ir::Undefined),
        Reply::Value(value) => HostReply::Value(value),
        Reply::Failed { message } => HostReply::Failed { message },
        Reply::Cancelled | Reply::Lost => return Err(StageError::Cancelled),
        Reply::Limit => return Unanswered::Page.answer(StageError::Limit("page-call".into()), budget),
        _ => return Unanswered::Page.answer(StageError::Invalid("page-call-result".into()), budget),
    }))
}

impl<'a> Services<'a> {
    pub(super) fn serve(&self, call: HostCall) -> Served<'a> {
        self.serve_until(call, None)
    }

    pub(super) fn serve_until(&self, call: HostCall, output_trigger: Option<&'a OutputLua<'a>>) -> Served<'a> {
        let Some(unanswered) = Unanswered::of(&call) else { return self.start(call, output_trigger); };
        let budget = self.budget;
        let answered = move |operation: Pending<'a>| -> Pending<'a> { Box::pin(async move {
            match operation.await { Ok(answer) => Ok(answer), Err(error) => unanswered.answer(error, budget) }
        }) };
        match self.start(call, output_trigger) {
            // Going on without the page could store the error of its call in place of a reply.
            Served::Failed(StageError::Unsupported(name)) if self.page_gone && name.starts_with("lua-host:") => Served::Failed(StageError::Unsupported(name)),
            Served::Failed(error) => match unanswered.answer(error, budget) { Ok(answer) => Served::Now(answer), Err(error) => Served::Failed(error) },
            Served::Pending(operation) => Served::Pending(answered(operation)),
            Served::PagePending(operation) => Served::PagePending(answered(operation)),
            served => served,
        }
    }

    fn start(&self, call: HostCall, output_trigger: Option<&'a OutputLua<'a>>) -> Served<'a> {
        let page = match call {
            HostCall::Page(page) => page,
            HostCall::Sleep { .. } => return serve_timers(call),
            HostCall::OutputWait(..) => return Served::Failed(StageError::Invalid("lua-output-wait".into())),
            HostCall::Reread { .. } => return Served::Now(HostAnswer::Stored { effects: Vec::new(), cloned: false }),
            HostCall::Redraw(row) => {
                if let Some(redraw) = self.redraw { redraw(row); }
                return Served::Now(HostAnswer::Elapsed);
            }
            HostCall::Tokens(text) => return Served::Pending(Box::pin(super::lua_tokens::count(
                self.snapshot, text, self.budget, self.cancel, self.transport))),
            HostCall::Request(url) => {
                let Some(request) = self.request else { return Served::Failed(StageError::Unsupported("lua-host:request".into())); };
                let (budget, cancel) = (self.budget, self.cancel);
                // Count even an unawaited call. The exchange starts only while the handler is live.
                let mut response = request(url.map(|text| source_text(&text).into_owned()));
                return Served::Pending(Box::pin(std::future::poll_fn(move |cx| {
                    if cancel.is_cancelled() || output_trigger.is_some_and(OutputLua::stop_requested) {
                        return std::task::Poll::Ready(Err(StageError::Cancelled));
                    }
                    response.as_mut().poll(cx).map(|body| Ok(HostAnswer::Request(Text::from_str(&body, budget)?)))
                })));
            }
            HostCall::Model(call) => {
                let Some(host) = self.models else { return Served::Failed(StageError::Unsupported("lua-host:LLMMain".into())); };
                return lua_models::serve(*call, self.snapshot, host, self.budget, self.transport, self.cancel, output_trigger);
            }
            HostCall::Similarity { source, values } => {
                let (snapshot, cache, transport, port) = (self.snapshot, self.cache.cloned(), self.transport, self.embedding);
                return Served::Pending(Box::pin(async move {
                    // Dropping an unfinished HTTP exchange cancels its operation. Keep that cancellation
                    // local to the search when its Lua handler exits without awaiting the promise.
                    let operation = super::preparation_owner::admit(Arc::new(()))
                        .map_err(|_| StageError::Limit("lua-similarity".into()))?;
                    super::trigger_similarity::lua(snapshot, source, values, &operation, cache, transport, port).await
                }));
            }
        };
        if output_trigger.is_some_and(OutputLua::stop_requested) { return Served::Failed(StageError::Cancelled); }
        let Some(port) = self.page else { return Served::Failed(StageError::Unsupported(format!("lua-host:{}", page_host(&page)).into())); };
        let reply = if matches!(page, PageCall::Input { .. } | PageCall::Select { .. } | PageCall::Confirm(_)) {
            match block_on(port.open_dialog(page, self.cancel, self.budget)) {
                Ok(dialog) => return Served::Dialog(dialog, output_trigger),
                Err(error) => error,
            }
        } else {
            let call = host_port::HostCall::page(page, Some(&self.snapshot.history.character), self.budget);
            match call {
                Ok(call) => block_on(port.call(call, self.cancel, self.budget)),
                Err(error) => return Served::Failed(error.into()),
            }
        };
        match page_reply(reply, self.budget) {
            Ok(reply) => Served::Now(reply),
            Err(error) => Served::Failed(error),
        }
    }
}

/// The owner's answer to a call the running Lua makes when nothing else serves it: a `sleep` timer, due when its
/// `setTimeout` would run.
pub(super) fn serve_timers(call: HostCall) -> Served<'static> {
    match call {
        HostCall::Page(_) | HostCall::Similarity { .. } | HostCall::Tokens(_) | HostCall::Request(_) | HostCall::Model(_) | HostCall::OutputWait(..) =>
            Served::Failed(StageError::Cancelled),
        HostCall::Redraw(_) => Served::Now(HostAnswer::Elapsed),
        HostCall::Reread { .. } => Served::Now(HostAnswer::Stored { effects: Vec::new(), cloned: false }),
        HostCall::Sleep { due } if due <= Instant::now() => Served::Now(HostAnswer::Elapsed),
        HostCall::Sleep { due } => Served::At(due, HostAnswer::Elapsed),
    }
}

/// One Lua request of the owned run, and whether Lua ran for it. A trigger call and the `editRequest` batch go to the
/// process's Lua host, and the calling thread blocks until they return: a user stop is checked then, as TS lets a
/// running call finish, while a hard stop of the send ends the wait. The call runs under the send's `budget`, so after a
/// hard stop it ends at its next charge or check of that budget, a call still queued then ends without running, and
/// process shutdown cancels it through the host. While the call runs, the calling thread answers the calls it makes
/// of the owner through `serve`. Only a promise the script awaits can hold the handler open.
pub(super) fn answer<'a>(request: HostRequest, snapshot: &PreparationSnapshot, records: &mut LuaRecords, modules: &[(Text, bool)], budget: &Budget,
    request_listener_notice: Option<RequestListenerNoticeSink>, serve: &mut dyn FnMut(HostCall) -> Served<'a>)
    -> Result<(HostReply, bool), StageError> {
    answer_on(running(), request, snapshot, records, modules, budget, request_listener_notice, true, serve)
}

pub(crate) fn answer_input(request: HostRequest, snapshot: &PreparationSnapshot, records: &mut LuaRecords,
    listeners: &[(Text, bool)], budget: &Budget, notice: RequestListenerNoticeSink, redraw: &RedrawSink) -> Result<HostReply, StageError> {
    answer_on(running(), request, snapshot, records, listeners, budget, Some(notice), false, &mut |call| {
        if let HostCall::Redraw(row) = call { redraw(row); return Served::Now(HostAnswer::Elapsed); }
        serve_timers(call)
    }).map(|(reply, _)| reply)
}

/// The call of a trigger, button or form the user started, or of the input `listeners` of a composer send. `notice`
/// reports its timeout.
pub(super) fn answer_press<'a>(request: HostRequest, snapshot: &PreparationSnapshot, records: &mut LuaRecords, listeners: &[(Text, bool)],
    budget: &Budget, notice: RequestListenerNoticeSink, serve: &mut dyn FnMut(HostCall) -> Served<'a>) -> Result<HostReply, StageError> {
    answer_on(running(), request, snapshot, records, listeners, budget, Some(notice), true, serve).map(|(reply, _)| reply)
}

/// The name of the card or module that holds the script `code`. A copy that is off does not count, and when two that are
/// on hold it, the run does not tell which one it was.
fn script_name(snapshot: &PreparationSnapshot, code: &str) -> Option<String> {
    let holds = |triggers: &Value| array(triggers).iter().flat_map(|trigger| array(&trigger["effect"]))
        .any(|effect| effect["type"] == "triggerlua" && code_text(effect) == code);
    let character = &snapshot.history.character;
    let mut holders: Vec<_> = conversation_modules(snapshot).ok()?.into_iter().filter(|module| holds(&module["trigger"])).collect();
    if holds(&character["triggerscript"]) { holders.push(character); }
    let [holder] = holders.as_slice() else { return None };
    holder["name"].as_str().filter(|name| !name.is_empty()).map(str::to_owned)
}

/// What a job raises on its thread. The calling thread, which has the snapshot, passes it on with the script's name.
struct Raised<'a> { notices: Arc<Mutex<Vec<RequestListenerNotice>>>, snapshot: &'a PreparationSnapshot, sink: RequestListenerNoticeSink }

impl<'a> Raised<'a> {
    fn new(snapshot: &'a PreparationSnapshot, sink: RequestListenerNoticeSink) -> Self { Self { notices: Arc::default(), snapshot, sink } }

    fn receiver(&self) -> RequestListenerNoticeSink {
        let notices = self.notices.clone();
        Arc::new(move |raised| notices.lock().unwrap_or_else(PoisonError::into_inner).push(raised))
    }

    fn pass_on(&self) {
        let notices = std::mem::take(&mut *self.notices.lock().unwrap_or_else(PoisonError::into_inner));
        for mut raised in notices {
            if let RequestListenerNotice::Error { script, .. } | RequestListenerNotice::Trigger { script, .. } = &mut raised {
                *script = script.take().and_then(|code| script_name(self.snapshot, &code));
            }
            (self.sink)(raised);
        }
    }
}

impl Drop for Raised<'_> {
    fn drop(&mut self) { self.pass_on(); }
}

#[allow(clippy::too_many_arguments)]
fn answer_on<'a>(thread: &Mutex<Option<LuaThread>>, request: HostRequest, snapshot: &PreparationSnapshot, records: &mut LuaRecords,
    modules: &[(Text, bool)], budget: &Budget, request_listener_notice: Option<RequestListenerNoticeSink>,
    interactions: bool, serve: &mut dyn FnMut(HostCall) -> Served<'a>) -> Result<(HostReply, bool), StageError> {
    let character = &snapshot.history.character;
    let triggers = match &request {
        // `runLuaEditTrigger(char, 'editRequest', formated)` runs the code of each trigger led by `triggerlua`, and calls
        // the engines whose code registered a listener for the mode.
        HostRequest::Lua { mode: LuaMode::EditRequest | LuaMode::Script(ScriptMode::EditOutput), .. } => {
            let mut codes = edit_triggers(character);
            codes.extend(modules.iter().map(|(code, _)| source_text(code).into_owned()));
            codes
        }
        // Input admission already gathered both the card and module listeners in order.
        HostRequest::Lua { mode: LuaMode::Script(ScriptMode::EditInput), .. } =>
            modules.iter().map(|(code, _)| source_text(code).into_owned()).collect(),
        HostRequest::Lua { trigger: LuaTrigger::Effect { .. }, mode: LuaMode::Trigger(_), .. } => Vec::new(),
        request => return Ok((HostReply::Unsupported(super::prepare::unanswered_name(request)), false)),
    };
    let owner = character["chaId"].as_str().unwrap_or_default().to_owned();
    let (calls, nested) = mpsc::sync_channel(CALL_QUEUE);
    let conversation = records.get(snapshot, budget)?;
    let processor = if let (Some(seed), HostRequest::Lua { view, .. }) = (&records.seed, &request) {
        let mut processor = seed.processor();
        crate::native_script::apply_cbs_view(processor.as_mut(), view, budget, &conversation)?;
        Some(processor)
    } else { None };
    let listener_waits = records.record_writes && !records.stream && matches!(&request, HostRequest::Lua { mode: LuaMode::Script(ScriptMode::EditOutput), .. });
    let output_waits = listener_waits || records.press || match &request {
        HostRequest::Lua { mode: LuaMode::Trigger(TriggerMode::Output), .. } => true,
        HostRequest::Lua { mode: LuaMode::Trigger(TriggerMode::Start), .. } => records.start_waits,
        HostRequest::Lua { mode: LuaMode::EditRequest, .. } => records.start_waits,
        // Called by an output trigger or a start trigger.
        HostRequest::Lua { mode: LuaMode::Trigger(TriggerMode::Manual), .. } => records.failed_records.is_some() || records.start_waits,
        _ => false,
    };
    let raised = request_listener_notice.map(|sink| Raised::new(snapshot, sink));
    // A script reads on in the conversation as it is after each wait.
    let job = LuaJob { request, owner, triggers, snapshot: conversation, processor, budget: budget.clone(),
        request_listener_notice: raised.as_ref().map(Raised::receiver), output_waits,
        record_writes: records.record_writes, interactions, reread: output_waits, calls: Some(calls), stopped: records.stopped.clone() };
    let submitted = thread.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map(|thread| thread.submit(job));
    let Some(Ok(response)) = submitted else { return Ok((host_failure("lua-host:thread".into()), false)) };
    // Drain deliveries before taking the result. The closed job channel drops any unawaited
    // replies, even when the page still has the question open.
    let mut due: Option<(Instant, HostAnswer, mpsc::Sender<HostAnswer>)> = None;
    let mut dialogs: Vec<(DialogReply<'_>, Option<&OutputLua<'_>>, mpsc::Sender<HostAnswer>)> = Vec::new();
    let local_search = super::memory::local_model(&snapshot.root).is_some();
    let mut pending = Vec::<PendingCall<'_>>::new();
    // Calls for the page that came while it still had to answer one in `pending`.
    let mut held = VecDeque::<NestedCall>::new();
    loop {
        if let Some(raised) = &raised { raised.pass_on(); }
        if matches!(budget.check(), Err(IrError::Cancelled)) { return Ok((HostReply::Cancelled, false)); }
        for index in (0..dialogs.len()).rev() {
            if let Some(reply) = dialogs[index].0.try_answer() {
                let (_, output_trigger, answer) = dialogs.swap_remove(index);
                // Let the page finish an open question on Stop, but do not resume the output trigger.
                if output_trigger.is_some_and(OutputLua::stop_requested) { return Err(StageError::Cancelled); }
                let _ = answer.send(page_reply(reply, budget)?);
            }
        }
        // Poll counts and remote requests independently, even when an earlier promise has not been awaited.
        pending.retain(|call| call.handler.strong_count() != 0);
        let mut page_busy = pending.iter().any(|call| call.page && call.started);
        let mut running = 0;
        let mut index = 0;
        while index < pending.len() && running < MAX_RUNNING {
            let call = &mut pending[index];
            if !call.page || call.started || (!page_busy && held.is_empty()) {
                call.started = true;
                page_busy |= call.page;
                if let Some(reply) = call.operation.as_mut().now_or_never() {
                    let call = pending.remove(index);
                    if call.page { page_busy = false; }
                    if call.handler.strong_count() != 0 { let _ = call.answer.send(reply?); }
                    continue;
                }
                running += 1;
            }
            index += 1;
        }
        if due.as_ref().is_some_and(|(at, ..)| Instant::now() >= *at) {
            let (_, value, answer) = due.take().unwrap();
            let _ = answer.send(value);
        }
        let wait = due.as_ref().map_or(POLL, |(at, ..)| at.saturating_duration_since(Instant::now()).min(POLL));
        let next = if page_busy { None } else { held.pop_front() };
        match next.map_or_else(|| nested.recv_timeout(wait), Ok) {
            Ok(NestedCall { call, answer, handler }) => {
                // A new listener may have started while the owner was waiting on this batch's channel.
                pending.retain(|call| call.handler.strong_count() != 0);
                let operation = match &call { HostCall::OutputWait(Some(inner), _) => inner.as_ref(), _ => &call };
                let search = matches!(operation, HostCall::Similarity { .. });
                let request = matches!(operation, HostCall::Request(_));
                if page_busy && matches!(operation, HostCall::Page(_)) {
                    // What the script wrote before the call does not wait for the page.
                    let call = match call {
                        HostCall::OutputWait(Some(inner), effects) => {
                            if let Served::Failed(error) = serve(HostCall::OutputWait(None, effects)) { return Err(error); }
                            *inner
                        }
                        call => call,
                    };
                    held.push_back(NestedCall { call, answer, handler });
                    continue;
                }
                let skip = (search || matches!(operation, HostCall::Tokens(_) | HostCall::Model(_))) && handler.strong_count() == 0;
                let call = match call {
                    // A detached operation can expire before the next listener waits. Preserve its preceding character writes.
                    HostCall::OutputWait(_, effects) if listener_waits && skip => HostCall::OutputWait(None, effects),
                    _ if skip => continue,
                    HostCall::OutputWait(Some(inner), _) if !listener_waits && request && handler.strong_count() == 0 => *inner,
                    call => call,
                };
                match serve(call) {
                    Served::Now(value) => { let _ = answer.send(value); }
                    Served::Failed(error) => return Err(error),
                    Served::At(at, value) => due = Some((at, value, answer)),
                    Served::Dialog(dialog, output_trigger) => dialogs.push((dialog, output_trigger, answer)),
                    Served::Pending(operation) =>
                        pending.push(PendingCall { operation, answer, handler, page: search && local_search, started: false }),
                    Served::PagePending(operation) => pending.push(PendingCall { operation, answer, handler, page: true, started: false }),
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) if held.is_empty() => break,
            // The script has ended with a notice still to show.
            Err(RecvTimeoutError::Disconnected) => pending.clear(),
        }
    }
    loop {
        match response.recv_timeout(POLL) {
            Ok(response) => return Ok((reply(response, records), true)),
            Err(RecvTimeoutError::Timeout) if matches!(budget.check(), Err(IrError::Cancelled)) => return Ok((HostReply::Cancelled, false)),
            Err(RecvTimeoutError::Timeout) => {}
            // A closed channel is a thread that stopped without answering: the process is exiting.
            Err(RecvTimeoutError::Disconnected) => return Ok((HostReply::Cancelled, true)),
        }
    }
}

/// The test chain's Lua thread, built with smaller limits than the process's, so that a test reaches them with little data.
#[cfg(test)]
pub(super) fn answer_in_test(request: HostRequest, snapshot: &PreparationSnapshot, records: &mut LuaRecords, modules: &[(Text, bool)], budget: &Budget)
    -> Result<(HostReply, bool), StageError> {
    static THREAD: OnceLock<Mutex<Option<LuaThread>>> = OnceLock::new();
    answer_on(THREAD.get_or_init(|| Mutex::new(spawn(Limits::default()).ok())), request, snapshot, records, modules, budget, None, true,
        &mut |call| match call {
            HostCall::Tokens(text) => Served::Now(super::lua_tokens::count_local(snapshot, &text, budget)),
            call => serve_timers(call),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistent_store::generation::preparation_tests::{database, stored};
    use risunest_ir::stage::{LuaCall, LuaDeadline, LuaReply, LuaView, TriggerMode};
    use risunest_ir::Text;
    use serde_json::json;

    fn declined(name: &str) -> Result<(), PreparationError> { Err(PreparationError::Unsupported(name.into())) }

    // Other failures reach the script as the answer of its call.
    #[test]
    fn a_call_that_cannot_read_a_message_of_the_chat_ends_its_script() {
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::default()).unwrap();
        for call in [Unanswered::Page, Unanswered::Request, Unanswered::Tokens, Unanswered::Similarity, Unanswered::Model(ModelReplyForm::Object)] {
            let unread = |error| matches!(call.answer(error, &budget), Ok(HostAnswer::Unread));
            assert!(unread(StageError::History("history-gap".into())) && unread(StageError::Invalid("history-range".into())));
            assert!(!unread(StageError::Invalid("model".into())) && !unread(StageError::Limit("history".into())));
        }
    }

    // The stored chat is not the one the script reads.
    #[test]
    fn a_request_trigger_of_a_script_call_reads_the_chat_of_the_script() {
        use super::super::{cbs::Draws, request_triggers::{RequestView, Rules, ViewRecords}, rng::RunEntropy};
        let trigger = json!([{"type":"request","comment":"","conditions":[],"effect":[{"type":"v2SetRequestState","index":"0","indexType":"value",
            "value":"{{previouschatlog::0}}|{{lastmessageid}}","valueType":"value","indent":0}]}]);
        let (_directory, mut store, intent) = stored(&database(&json!({"character":{"triggerscript":trigger}})));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::default()).unwrap();
        let ir = |value: serde_json::Value| super::super::prepare::ir_value(&value, 0, &budget).unwrap();
        let rows = json!([{"role":"user","data":"first"},{"role":"char","data":"second"},{"role":"user","data":"third"}]);
        let records = |resident: usize, history| Arc::new(ConversationSnapshot { character: snapshot.history.character.clone(),
            conversation: snapshot.history.conversation.clone(), messages: rows.as_array().unwrap()[3 - resident..].to_vec(),
            lua_history: history, ..Default::default() });
        for records in [records(3, None), records(1, Some(risunest_records::history::stored(ir(rows.clone()), 0)))] {
            let view = RequestView { records: Some(ViewRecords::Script { records, variables: None }), ..Default::default() };
            let mut request = ir(json!([{"role":"system","content":"Guide"}]));
            Rules::capture(&snapshot, view, &budget).unwrap().unwrap().apply(&mut request, RunEntropy::new(&Draws::Fresh), &budget).unwrap();
            assert_eq!(risunest_ir::json::stringify(&request, &budget).unwrap().unwrap().as_unicode(), Some(r#"[{"role":"system","content":"first|2"}]"#));
        }
    }

    // The input stage has no network service. What a script names in a string or comment does not count.
    #[test]
    fn an_input_script_that_calls_what_the_stage_lacks_is_declined() {
        for (code, expected) in [
            (r#"local label = 'request'; local escaped = "label \" request"; local detail = [=[ request ]==] text ]=]"#, Ok(())),
            ("-- request\r\n--[=[ request \n more ]=]\nlocal value = 'text'", Ok(())),
            (r#"local escaped = "label \" request"; local invoke = request"#, declined("lua-host:request")),
            ("-- request\rlocal invoke = request", declined("lua-host:request")),
            ("--[=[ request \n more ]=]\nlocal detail = [[request]]\nlocal invoke = request", declined("lua-host:request")),
            ("local invoke = _G['re' .. 'quest']", declined("lua-host:_G")),
            ("listenEdit('edit' .. 'Input', function(id, value) return value end) editInputFuncs[2] = editInputFuncs[1]", Ok(())),
        ] {
            assert_eq!(screen_source(code, true), expected, "{code}");
        }
    }

    // A code that is not text runs in its string form, or as empty text for an object or array.
    #[test]
    fn a_stored_code_that_is_not_text_runs_in_its_string_form() {
        let codes = [json!("function onStart(id) end"), json!(null), json!(1.5), json!(true), json!({"a": 1}), json!([1])];
        let unwritten = json!({"triggerscript": codes.iter().map(|code| json!({"type": "manual", "effect": [{"type": "triggerlua", "code": code}]}))
            .chain([json!({"type": "manual", "effect": [{"type": "triggerlua"}]})]).collect::<Vec<_>>()});
        assert_eq!(edit_triggers(&unwritten), ["function onStart(id) end", "null", "1.5", "true", "", "", "undefined"]);
    }

    // A source that builds a name can reach every host and writer its key allows.
    #[test]
    fn a_source_that_builds_names_can_reach_every_host() {
        for low_level in [false, true] {
            let card = json!({"lowLevelAccess": low_level, "triggerscript": [{"type": "start", "effect": [
                {"type": "triggerlua", "code": "function onStart(id) _G['set' .. 'Name'](id, 'n') end"}]}]});
            let needs = interactions(&card, ModuleLua::default(), &[]);
            assert_eq!((needs.dynamic, needs.dynamic_low_level), (true, low_level));
            assert_eq!(record_writes(&card, ModuleLua::default(), &[]), ["name", "desc", "firstMessage", "backgroundHTML", "localLore"]);
        }
    }

    // Only the persona that the chat is bound to brings its module.
    #[test]
    fn a_failed_script_has_the_name_of_the_only_holder_that_is_on() {
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let mut snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let script = |code: &str| json!([{"type":"start","effect":[{"type":"triggerlua","code":code}]}]);
        let module = |id: &str, code: &str| json!({"id":id,"name":format!("Synthetic {id}"),"trigger":script(code)});
        snapshot.root["personas"] = json!([{"id":"a","embeddedModule":module("selected", "one")}, {"id":"b","embeddedModule":module("bound", "two")}]);
        snapshot.root["selectedPersona"] = json!(0);
        snapshot.history.conversation["bindedPersona"] = json!("b");
        snapshot.root["modules"] = json!([module("library", "three")]);
        snapshot.root["enabledModules"] = json!(["library"]);
        snapshot.history.character["name"] = json!("Synthetic card");
        snapshot.history.character["triggerscript"] = script("three");
        assert_eq!(["one", "two", "three"].map(|code| script_name(&snapshot, code)), [None, Some("Synthetic bound".into()), None]);
        snapshot.root["enabledModules"] = json!([]);
        assert_eq!(script_name(&snapshot, "three").as_deref(), Some("Synthetic card"));
    }

    fn call(code: &str, low_level: bool, budget: &Budget) -> HostRequest {
        let call = LuaCall { code: Text::from_str(code, budget).unwrap(), entry: Text::from_str("start", budget).unwrap(), low_level,
            deadline: LuaDeadline::Listener };
        HostRequest::Lua { trigger: LuaTrigger::Effect { trigger: 0, effect: 0, call }, mode: LuaMode::Trigger(TriggerMode::Start),
            payload: Ir::Undefined, view: LuaView::default() }
    }

    fn seed(records: &mut LuaRecords, snapshot: &PreparationSnapshot, budget: &Budget) {
        seed_with(records, snapshot, &super::super::cbs::Draws::Fresh, budget);
    }

    fn seed_with(records: &mut LuaRecords, snapshot: &PreparationSnapshot, draws: &super::super::cbs::Draws, budget: &Budget) {
        let input = super::super::prepare::prompt_input(snapshot, budget).unwrap();
        let evaluation = super::super::modules::Evaluation::capture(input, budget).unwrap();
        let entropy = super::super::rng::RunEntropy::new(draws);
        records.set_seed(super::super::cbs::LuaSeed::capture(&evaluation.input, &evaluation.modules,
            entropy.rng, entropy.clock, snapshot.host.as_ref(), budget).unwrap());
    }

    #[test]
    fn the_standard_library_reads_the_clock_and_zone_of_the_send_as_typescript_does() {
        let cases: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/lua/library.cases.json")).unwrap();
        let oracle: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/lua/library.expected.json")).unwrap();
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let mut snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap();
        let mut different = Vec::new();
        for (case, record) in array(&cases["cases"]).iter().zip(array(&oracle["cases"])) {
            let (id, zone) = (case["id"].as_str().unwrap(), &record["result"]["zone"]);
            assert_eq!(record["id"], id);
            let transitions = serde_json::from_value(zone["transitions"].clone()).unwrap();
            snapshot.host = Some(super::super::cbs::HostCapture::new(transitions, zone["end"].as_i64().unwrap()));
            let mut records = LuaRecords::preparation();
            let entropy = super::super::cbs::Entropy { now: case["now"].as_f64(), draws: None };
            seed_with(&mut records, &snapshot, &super::super::cbs::Draws::Pinned(entropy), &budget);
            let code = format!("function onStart(id) setChatVar(id, 'result', (function() {} end)()) end", case["code"].as_str().unwrap());
            let (reply, _) = answer_in_test(call(&code, false, &budget), &snapshot, &mut records, &[], &budget).unwrap();
            let HostReply::Lua(reply) = &reply else { panic!("{id}: {reply:?}") };
            let [Effect::ChatVariable { value: Ir::Text(text), .. }] = reply.effects.as_slice() else { panic!("{id}: {:?}", reply.effects) };
            let (actual, expected) = (text.as_unicode().unwrap(), record["result"]["text"].as_str().unwrap());
            for (index, (actual, expected)) in actual.split('|').zip(expected.split('|')).enumerate() {
                if actual != expected { different.push(format!("{id} {index}: {actual:?}, expected {expected:?}")); }
            }
            assert_eq!(actual.split('|').count(), expected.split('|').count(), "{id}: {actual}");
        }
        assert!(different.is_empty(), "{} differences\n{}", different.len(), different[..different.len().min(60)].join("\n"));
    }

    // The page answers one call at a time.
    #[test]
    fn a_page_call_waits_while_the_page_answers_a_model_call() {
        use risunest_native_lua_experimental::HostValue;
        use std::{cell::RefCell, task::Poll};

        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap();
        let mut records = LuaRecords::preparation();
        seed(&mut records, &snapshot, &budget);
        let order = RefCell::new(Vec::new());
        let code = "onStart = async(function(id)
            local model = simpleLLM(id, 'Hi.')
            local image = getCharacterImageMain(id)
            model:await() image:await()
        end)";
        let (reply, ran) = answer_on(&Mutex::new(spawn(Limits::default()).ok()), call(code, true, &budget), &snapshot, &mut records, &[], &budget, None, true,
            &mut |call| match call {
                HostCall::Model(_) => {
                    order.borrow_mut().push("model");
                    let (order, mut polls) = (&order, 0);
                    Served::PagePending(Box::pin(std::future::poll_fn(move |_| {
                        polls += 1;
                        if polls < 3 { return Poll::Pending; }
                        order.borrow_mut().push("answer");
                        Poll::Ready(Ok(HostAnswer::ModelObject { success: true, result: HostValue::Text(Vec::new()) }))
                    })))
                }
                HostCall::Page(_) => {
                    order.borrow_mut().push("image");
                    Served::Now(HostAnswer::Page(HostReply::Value(Ir::Text(Text::from_str("", &budget).unwrap()))))
                }
                call => serve_timers(call),
            }).unwrap();
        assert!(ran && matches!(reply, HostReply::Lua(_)), "{reply:?}");
        assert_eq!(*order.borrow(), ["model", "answer", "image"]);
    }

    // With either permission key the run answers every host name, and what TS raises stays inside the handler.
    #[test]
    fn a_send_answers_every_host_name() {
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::new(std::sync::atomic::AtomicBool::new(false))).unwrap();
        let mut records = LuaRecords::preparation();
        seed(&mut records, &snapshot, &budget);
        let cancel = Cancellation::new();
        let app = crate::test_app::mock_app();
        let host = super::super::owner::OwnerHost::new("Synthetic").unwrap().with_lua_request(app.handle().clone());
        let services = Services { snapshot: &snapshot, budget: &budget, cancel: &cancel, request: host.lua_request.as_ref(), page_gone: false,
            page: None, embedding: None, cache: None,
            transport: super::super::owner::OwnerLimits::production().transport, redraw: None, models: None };
        for low_level in [false, true] {
            let thread = Mutex::new(spawn(Limits::default()).ok());
            for (name, _, gate) in HOST_API {
                let arguments = match gate {
                    Gate::LowLevel if name == "generateImage" => "id, 'sky', ''",
                    Gate::LowLevel if name == "simpleLLM" => "id, 'Hi.'",
                    Gate::LowLevel if name == "similarity" => "id, 'query', {'text'}",
                    Gate::LowLevel if name == "request" => "id, 'invalid'",
                    Gate::Safe if name == "alertSelect" => "id, {'choice'}",
                    Gate::Safe if name == "getTokens" => "id, 'text'",
                    Gate::Served if name == "hash" => "id, 'text'",
                    Gate::Served if name == "cbs" => "'{{user}}'",
                    Gate::Served if name == "getLoreBooksMain" => "id, 'key'",
                    Gate::Log => "'1'", Gate::ParsedPrompt => "id, '[]'", _ => "id" };
                let code = format!("onStart = async(function(id)
                    local ok, result = pcall(function()
                        local reply = {name}({arguments})
                        if type(reply) == 'userdata' then reply = reply:await() end
                        return type(reply) == 'table' and reply.result or reply
                    end)
                    return tostring(ok) .. '|' .. tostring(result)
                end)");
                let (reply, ran) = answer_on(&thread, call(&code, low_level, &budget), &snapshot, &mut records, &[], &budget, None,
                    true, &mut |call| match call {
                        HostCall::Page(_) => Served::Now(HostAnswer::Page(HostReply::Value(Ir::Text(Text::from_str("", &budget).unwrap())))),
                        HostCall::Similarity { .. } => Served::Now(HostAnswer::Similarity(HostReply::Value(
                            Ir::Array(risunest_ir::OwnedVec::new(&budget).unwrap())))),
                        _ => services.serve(call),
                    }).unwrap();
                let HostReply::Lua(LuaReply { value: Ir::Text(result), .. }) = &reply else { panic!("{name} low_level={low_level}: {reply:?}") };
                let result = source_text(result);
                assert!(ran, "{name}");
                match name {
                    // No model host serves this run, and a script reads that as a failed reply.
                    "simpleLLM" | "LLMMain" | "axLLMMain" if low_level =>
                        assert!(result.starts_with("true|") && result.contains("Error: LLMMain is not available here"), "{name}: {result}"),
                    "request" if low_level => assert!(result.contains("Only https requests are allowed"), "{result}"),
                    _ => assert!(!result.contains("is not available here"), "{name} low_level={low_level}: {result}"),
                }
            }
        }
        // A missing part of the library or an argument that cannot be parsed raises inside the handler, which logs the error.
        for code in ["LLMMain(id, '{')", "string.dump(print)", "os.remove('x')", "require('socket')", "logMain('{')", "logMain(0/0)", "logMain()"] {
            let (reply, _) = answer_in_test(call(&format!("function onStart(id) {code} end"), false, &budget), &snapshot, &mut records,
                &[], &budget).unwrap();
            assert!(matches!(&reply, HostReply::Lua(_)), "{code}: {reply:?}");
        }
    }

    // The record fields the Lua names a writer for, through a prelude helper or a `runtrigger` name too, which the
    // reservation's guard holds.
    #[test]
    fn the_record_writes_are_the_writers_the_sources_name() {
        let none = ModuleLua::default();
        let card = |effects: Value| json!({"triggerscript": [{"type": "start", "effect": effects}]});
        let lua = |code: &str| json!({"type": "triggerlua", "code": code});
        assert_eq!(record_writes(&card(json!([lua("function onStart(id) setChatVar(id, 'a', 'b') end")])), none, &[]), Vec::<&str>::new());
        assert_eq!(record_writes(&card(json!([lua("function onStart(id) upsertLocalLoreBook(id, 'c', 'x', {}) setName(id, 'n') setName(id, 'm') end"),
            lua("-- setCharacterFirstMessage")])), none, &[]), ["localLore", "name", "firstMessage"]);
        assert_eq!(record_writes(&card(json!([lua("function onStart(id) end"), {"type": "runtrigger", "value": "setDescription"},
            {"type": "v2RunTrigger", "target": "setBackgroundEmbedding"}])), none, &[]), ["desc", "backgroundHTML"]);
        let mixed = json!({"triggerscript": [
            {"type": "start", "effect": [lua("function onStart(id) setName(id, 'n') end")]},
            {"type": "manual", "effect": [lua("function onOutput(id) setDescription(id, 'd') end")]},
            {"type": "manual", "effect": [lua("listenEdit('editOutput', function(id, value) upsertLocalLoreBook(id, 'x', value, {}) return value end)")]}
        ]});
        assert_eq!(output_record_writes(&mixed, none), ["desc", "localLore"]);
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap();
        let module = Text::from_str("function onOutput(id) setDescription(id, 'd') end", &budget).unwrap();
        let module = [(module, false)];
        let modules = ModuleLua { listeners: &[], embedded: &module };
        assert_eq!((record_writes(&json!({}), modules, &[]), output_record_writes(&json!({}), modules)), (vec!["desc"], vec!["desc"]));
        // A `runtrigger` name calls a Lua global only beside a Lua source.
        assert_eq!(record_writes(&card(json!([{"type": "runtrigger", "value": "setDescription"}])), none, &[]), Vec::<&str>::new());
    }

    #[test]
    fn rebased_listener_history_fits_by_utf8_bytes() {
        use super::super::prepare::PREPARATION_LIMITS;

        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap();
        let input = super::super::prepare::prompt_input(&snapshot, &budget).unwrap();
        let evaluation = super::super::modules::Evaluation::capture(input, &budget).unwrap();
        let mut records = LuaRecords::default();
        seed(&mut records, &snapshot, &budget);

        // After the CBS history is retained, leave 16 KiB for the chat alongside the root and card.
        let room = 16 * 1024 + owned_value_bytes(&snapshot.root) + owned_value_bytes(&snapshot.history.character);
        let mut read = |data: &str| {
            let chat = json!({"message": [{"role": "char", "data": data, "time": 123}]});
            let conversation = risunest_ir::parse_json(&chat.to_string(), &budget).unwrap();
            records.rebase_listener(&conversation, &[], None, &budget).unwrap();
            let _held = budget.reserve_owned(PREPARATION_LIMITS.max_owned_bytes - budget.owned_bytes() - room).unwrap();
            records.prepare_output(&snapshot, &evaluation.input.character, &conversation, &mut LuaView::default(), None, &budget)?;
            records.get(&snapshot, &budget)
        };
        let ascii = "a".repeat(8192);
        assert_eq!(read(&ascii).unwrap().messages[0]["data"], ascii);
        assert!(matches!(read(&"가".repeat(8192)), Err(StageError::Limit(name)) if name == "owned-bytes"));
    }

    // Static admission does not compile Lua. The owned run compiles empty code for containers and null,
    // and attempts to compile the string forms of numbers and booleans.
    #[test]
    fn start_lua_admits_and_normalizes_stored_non_text_code() {
        use super::super::prepare::{admit_ollama, prepare_ollama_owned, PreparedSend};
        super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
        for (code, sends) in [(Value::Null, true), (json!({"a": 1}), true), (json!([1]), true),
            (json!(1), false), (json!(true), false)] {
            let card = json!({"character": {"triggerscript": [{"comment": "", "type": "start", "conditions": [],
                "effect": [{"type": "triggerlua", "code": code}]}]}});
            let (_directory, mut store, intent) = stored(&database(&card));
            let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
            assert_eq!(admit_ollama(&snapshot).map(|_| ()), Ok(()), "{code}");
            let attempt = prepare_ollama_owned(&snapshot);
            match attempt.result {
                Ok(PreparedSend::Turn(turn)) if sends => {
                    assert!(turn.messages.iter().any(|message| message.role == "user" && message.content == "Second question."),
                        "{code}: {:?}", turn.messages);
                }
                Err(PreparationError::Trigger { cause, .. }) if !sends && cause == "trigger-error" => {}
                other => panic!("{code}: {other:?}"),
            }
            assert!(attempt.variables.assignments.is_empty(), "{code}: {:?}", attempt.variables);
            let character = store.read_character("character", None).unwrap().unwrap().value;
            assert_eq!(character["triggerscript"][0]["effect"][0]["code"], code);
        }
    }

    #[test]
    fn avatar_reads_ask_for_the_page_of_a_send_and_of_a_streamed_reply() {
        use super::super::{cbs::HostCapture, prepare::{admit_ollama, admit_output_hosts, admit_response, admit_stream_preview}};
        super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
        let (_directory, mut store, mut intent) = stored(&database(&json!({})));
        let mut current = store.generation_preparation_snapshot(&intent).unwrap();
        let mut host = HostCapture::new(vec![(0, 0)], 8_640_000_000_000_000);
        host.page_calls = true;
        intent.host = Some(host);
        let issued = store.generation_preparation_snapshot(&intent).unwrap();
        assert!(!admit_ollama(&issued).unwrap().page_calls);

        current.history.character["lowLevelAccess"] = json!(false);
        for call in ["getCharacterImage(id)", "getPersonaImage(id)", "getCharacterImageMain(id):await()", "getPersonaImageMain(id):await()"] {
            let code = format!("listenEdit('editOutput', function(id, text) return text .. {call} end)");
            current.history.character["triggerscript"] = json!([{"type":"manual","comment":"","conditions":[],
                "effect":[{"type":"triggerlua","code":code}]}]);
            current.host = issued.host.clone();
            assert!(admit_ollama(&current).unwrap().page_calls, "{call}");
            let (evaluation, trigger_page) = admit_response(&current).unwrap();
            for page in [false, true] {
                // Without the page the final text runs the listener up to such a call.
                admit_output_hosts(&current, &evaluation, trigger_page, page, false).unwrap();
                assert_eq!(admit_stream_preview(&current, true, page, false).is_ok(), page, "{call}");
            }
        }
    }

    #[test]
    fn input_screens_reachable_lua_with_the_owning_permissions() {
        use risunest_ir::{json::parse_json, stage::TriggerCbsVariables};
        use risunest_triggers::input::TriggerList;

        super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap();
        let request = TriggerRequest { mode: TriggerMode::Input, display: None, manual_name: None, display_mode: false,
            temp_vars: None, trigger_id: None, cbs_variables: TriggerCbsVariables::TriggerScope };
        let empty = parse_json("{}", &budget).unwrap();
        let card = parse_json(&json!({"triggerscript": [
            {"type": "output", "effect": [{"type": "v2Header"}, {"type": "triggerlua", "code": "LLMMain()"}]},
            {"type": "input", "effect": [{"type": "v2RunTrigger", "target": "nested"}]},
            {"type": "manual", "effect": [{"type": "triggerlua", "code":
                "function onInput(id) setName(id, 'seen') end listenEdit('editOutput', function(id, s) return s end)"}]},
        ]}).to_string(), &budget).unwrap();
        let check = |low_level, name: &str, code: &str| {
            let mut triggers = TriggerInput::from_card_records(&empty, &card, &empty, &budget).unwrap();
            triggers.lists.push(TriggerList { low_level, triggers: parse_json(&json!([
                {"type": "manual", "comment": name, "effect": [{"type": "v2Header"}, {"type": "triggerlua", "code": code}]},
                {"type": "manual", "effect": [{"type": "triggerlua", "code": "listenEdit('editInput', function(id,s) return s end)"}]},
            ]).to_string(), &budget).unwrap() });
            screen_input(&triggers, &request, &budget)
        };
        let image = "function nested(id) generateImage(id, 'sample', '') end";
        for host in ["alertNormal", "alertError", "alertInput", "alertSelect", "alertConfirm", "getTokens", "sleep"] {
            let code = format!("function nested(id) {host}(id, 'sample') end");
            assert!(matches!(check(false, "nested", &code), Err(StageError::Unsupported(name)) if name.as_ref() == format!("lua-host:{host}")));
        }
        for helper in ["getCharacterImage", "getPersonaImage"] {
            let code = format!("function nested(id) return {helper}(id) end");
            assert!(matches!(check(true, "nested", &code),
                Err(StageError::Unsupported(name)) if name.as_ref() == format!("lua-host:{helper}Main")));
        }
        let search = "function nested(id) similarity(id, 'sample', {'text'}) end";
        let get = "function nested(id) request(id, 'sample') end";
        assert!(matches!(check(true, "nested", get), Err(StageError::Unsupported(name)) if name == "lua-host:request"));
        assert!(check(false, "nested", get).is_ok());
        assert!(matches!(check(true, "nested", search), Err(StageError::Unsupported(name)) if name == "lua-host:similarity"));
        assert!(check(false, "nested", search).is_ok());
        assert!(matches!(check(true, "nested", image), Err(StageError::Unsupported(name)) if name == "lua-host:generateImage"));
        assert!(check(false, "nested", "function nested(id) return cbs(getPersonaDescription(id)), getLoreBooks(id, 'key') end").is_ok());
        for host in ["loadLoreBooksMain", "loadLoreBooks"] {
            let code = format!("function nested(id) {host}(id) end");
            assert!(matches!(check(true, "nested", &code),
                Err(StageError::Unsupported(name)) if name == "lua-host:loadLoreBooksMain"), "{host}");
            assert!(check(false, "nested", &code).is_ok(), "{host}");
        }
        assert!(check(true, "unused", image).is_ok());
        // A denied low-level call stays inside Lua. A non-leading effect never joins the edit batch.
        assert_eq!(check(false, "nested", image).unwrap().unwrap().len(), 2);
    }

    // A long history passes through a reader and a writer under the limits of the process's engines.
    #[test]
    fn a_script_reads_and_replaces_a_long_history() {
        let messages: Vec<_> = (0..6000).map(|index| json!({"role": if index % 2 == 0 { "user" } else { "char" }, "data": "x".repeat(400),
            "chatId": format!("m{index}")})).collect();
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let mut snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        snapshot.history.messages = messages;
        let thread = Arc::new(Mutex::new(spawn(LIMITS).ok()));
        let code = "function onStart(id) local rows = getFullChat(id) setChatVar(id, 'rows', tostring(#rows)) rows[1].data = 'first' setFullChat(id, rows) \
            setChatVar(id, 'first', getChat(id, 0).data) end";
        let (reply, _) = queued(&thread, &Arc::new(snapshot), code, &Arc::default()).join().unwrap();
        assert_eq!(variables(&reply), written(&[("rows", "6000"), ("first", "first")]));
    }

    // Without a Lua thread the call fails by name, and runs nothing.
    #[test]
    fn a_call_without_the_thread_fails_by_name() {
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let snapshot = Arc::new(store.generation_preparation_snapshot(&intent).unwrap());
        let (reply, ran) = queued(&Arc::new(Mutex::new(None)), &snapshot, "function onStart(id) end", &Arc::default()).join().unwrap();
        assert!(matches!(&reply, HostReply::Unsupported(name) if name == "lua-host:thread") && !ran, "{reply:?}");
    }

    // The call's request and records are taken here, so a stop after this returns finds the call queued.
    fn queued(thread: &Arc<Mutex<Option<LuaThread>>>, snapshot: &Arc<PreparationSnapshot>, code: &str, stop: &Arc<AtomicBool>)
        -> std::thread::JoinHandle<(HostReply, bool)> {
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, stop.clone()).unwrap();
        let request = call(code, false, &budget);
        let mut records = LuaRecords::default();
        records.get(snapshot, &budget).unwrap();
        let (thread, snapshot) = (thread.clone(), snapshot.clone());
        std::thread::spawn(move || answer_on(&thread, request, &snapshot, &mut records, &[], &budget, None, false, &mut serve_timers).unwrap())
    }

    // A hard stop of a send ends its wait for a call queued behind another send's, and the thread ends that call without
    // running its chunk once it reaches it; the running call is not interrupted. A user stop leaves the budget alone, so
    // its wait goes on until the call returns.
    #[test]
    fn a_hard_stop_ends_the_wait_for_a_queued_call() {
        use crate::native_script::lua_thread::{test_hold, TEST_HOLD};
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let mut snapshot = |name: &str| {
            let mut snapshot = store.generation_preparation_snapshot(&intent).unwrap();
            snapshot.history.conversation["scriptstate"] = json!({"$hold": name});
            Arc::new(snapshot)
        };
        let code = format!("function onStart(id) {TEST_HOLD}(getChatVar(id, 'hold')) end");
        let thread = Arc::new(Mutex::new(spawn(Limits::default()).ok()));
        let hold = |name: &str| {
            let (entered, running) = tokio::sync::oneshot::channel();
            let (release, held) = std::sync::mpsc::channel::<()>();
            test_hold(name, entered, held);
            (running, release)
        };
        let (running, first_release) = hold("queued-first");
        let first = queued(&thread, &snapshot("queued-first"), &code, &Arc::default());
        running.blocking_recv().unwrap();
        let (mut second_running, second_release) = hold("queued-second");
        let stop = Arc::new(AtomicBool::new(false));
        let second = queued(&thread, &snapshot("queued-second"), &code, &stop);
        stop.store(true, std::sync::atomic::Ordering::Release);
        let (reply, ran) = second.join().unwrap();
        assert!(matches!(reply, HostReply::Cancelled) && !ran, "{reply:?}");
        assert!(!first.is_finished(), "the running call ended");
        // From here a queued call that ran would pass its hold.
        drop(second_release);
        drop(first_release);
        let (reply, ran) = first.join().unwrap();
        assert!(matches!(reply, HostReply::Lua(_)) && ran, "{reply:?}");
        // The same engine answers in order, so this answer follows the queued call's end.
        let (reply, _) = queued(&thread, &snapshot("queued-third"), &code, &Arc::default()).join().unwrap();
        assert!(matches!(reply, HostReply::Lua(_)), "{reply:?}");
        assert!(second_running.try_recv().is_err(), "the queued call ran after its send's hard stop");
    }

    // A call whose owner answers the calls its Lua makes through `serve`.
    fn served(thread: &Arc<Mutex<Option<LuaThread>>>, snapshot: &Arc<PreparationSnapshot>, code: &str, stop: &Arc<AtomicBool>,
        mut serve: impl FnMut(HostCall) -> Served<'static> + Send + 'static) -> std::thread::JoinHandle<(HostReply, bool)> {
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, stop.clone()).unwrap();
        let request = call(code, false, &budget);
        let mut records = LuaRecords::default();
        records.get(snapshot, &budget).unwrap();
        let (thread, snapshot) = (thread.clone(), snapshot.clone());
        std::thread::spawn(move || answer_on(&thread, request, &snapshot, &mut records, &[], &budget, None, false, &mut serve).unwrap())
    }

    // The chat variables a reply wrote, in order.
    fn variables(reply: &HostReply) -> Vec<(String, String)> {
        let HostReply::Lua(reply) = reply else { panic!("{reply:?}") };
        reply.effects.iter().filter_map(|effect| match effect {
            Effect::ChatVariable { name, value: Ir::Text(value) } => Some((name.as_unicode()?.to_owned(), value.as_unicode()?.to_owned())),
            _ => None,
        }).collect()
    }

    fn written(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect()
    }

    // An awaited `sleep` longer than the listener deadline does not time out the handler: the deadline stops while the
    // owner holds the timer, and still bounds the handler's own work after the wait.
    #[test]
    fn a_wait_for_the_owner_pauses_the_handler_deadline() {
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let snapshot = Arc::new(store.generation_preparation_snapshot(&intent).unwrap());
        let thread = Arc::new(Mutex::new(LuaThread::spawn(LuaThreadConfig { limits: Limits::default(),
            deadlines: Deadlines { listener: Duration::from_millis(250), ..Deadlines::default() }, capacity: ENGINE_CACHE }).ok()));
        let started = Instant::now();
        let code = "onStart = async(function(id) sleep(id, 400):await() setChatVar(id, 'slept', 'yes') end)";
        let (reply, ran) = served(&thread, &snapshot, code, &Arc::default(), serve_timers).join().unwrap();
        assert!(ran && started.elapsed() >= Duration::from_millis(400), "{reply:?}");
        assert_eq!(variables(&reply), written(&[("slept", "yes")]));
        let code = "onStart = async(function(id) sleep(id, 400):await() setChatVar(id, 'woke', 'yes') \
            for index = 1, 1e9 do end setChatVar(id, 'spun', 'yes') end)";
        let (reply, _) = served(&thread, &snapshot, code, &Arc::default(), serve_timers).join().unwrap();
        assert_eq!(variables(&reply), written(&[("woke", "yes")]));
    }

    // A script can start many counts before it awaits one, and show notices faster than the page takes them.
    #[test]
    fn a_script_starts_more_calls_than_the_owner_runs_at_once() {
        use std::{cell::Cell, rc::Rc, task::Poll};
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::default()).unwrap();
        let code = "onStart = async(function(id)
            for index = 1, 600 do alertNormal(id, 'notice') end
            local counts, total = {}, 0
            for index = 1, 100 do counts[index] = getTokens(id, 'text') end
            for index = 1, 100 do total = total + counts[index]:await() end
            setChatVar(id, 'total', tostring(total)) end)";
        let mut notices = 0;
        let (running, most) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let (reply, _) = answer_on(&Mutex::new(spawn(Limits::default()).ok()), call(code, false, &budget), &snapshot, &mut LuaRecords::default(), &[],
            &budget, None, true, &mut |call| match call {
                HostCall::Page(PageCall::Normal(_)) => {
                    // The page takes the first notice late, so the others fill the queue.
                    if notices == 0 { std::thread::sleep(Duration::from_millis(50)); }
                    notices += 1;
                    Served::Now(HostAnswer::Page(HostReply::Value(Ir::Undefined)))
                }
                HostCall::Tokens(_) => {
                    let (running, most) = (running.clone(), most.clone());
                    Served::Pending(Box::pin(async move {
                        running.set(running.get() + 1);
                        most.set(most.get().max(running.get()));
                        let done = Instant::now() + Duration::from_millis(50);
                        std::future::poll_fn(|_| if Instant::now() < done { Poll::Pending } else { Poll::Ready(()) }).await;
                        running.set(running.get() - 1);
                        Ok(HostAnswer::Tokens(1))
                    }))
                }
                call => serve_timers(call),
            }).unwrap();
        assert_eq!(variables(&reply), written(&[("total", "100")]));
        assert_eq!(notices, 600);
        assert!(most.get() <= MAX_RUNNING, "{}", most.get());
    }

    // A hard stop of the send while its Lua waits for the owner ends the owner's wait and the call; the next call runs
    // without waiting for the timer. The thread ends the call itself, also while the owner still holds the timer.
    #[test]
    fn a_hard_stop_during_a_wait_for_the_owner_ends_the_call() {
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let snapshot = Arc::new(store.generation_preparation_snapshot(&intent).unwrap());
        let thread = Arc::new(Mutex::new(spawn(Limits::default()).ok()));
        let (asked, waiting) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let code = "onStart = async(function(id) sleep(id, 20000):await() setChatVar(id, 'slept', 'yes') end)";
        let sleeping = served(&thread, &snapshot, code, &stop, move |call| { let _ = asked.send(()); serve_timers(call) });
        waiting.recv_timeout(Duration::from_secs(30)).unwrap();
        let stopped = Instant::now();
        stop.store(true, std::sync::atomic::Ordering::Release);
        let (reply, _) = sleeping.join().unwrap();
        assert!(matches!(reply, HostReply::Cancelled), "{reply:?}");
        let next = "function onStart(id) setChatVar(id, 'next', 'ran') end";
        let (reply, _) = served(&thread, &snapshot, next, &Arc::default(), serve_timers).join().unwrap();
        assert_eq!(variables(&reply), written(&[("next", "ran")]));
        assert!(stopped.elapsed() < Duration::from_secs(10), "{:?}", stopped.elapsed());
        let stop = Arc::new(AtomicBool::new(false));
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, stop.clone()).unwrap();
        let (calls, nested) = mpsc::sync_channel(CALL_QUEUE);
        let job = LuaJob { request: call(code, false, &budget), owner: "character".into(), triggers: Vec::new(),
            snapshot: LuaRecords::default().get(&snapshot, &budget).unwrap(), processor: None, budget: budget.clone(),
            request_listener_notice: None, record_writes: false, interactions: false, output_waits: false, reread: false, calls: Some(calls), stopped: None };
        let response = thread.lock().unwrap().as_ref().unwrap().submit(job).ok().unwrap();
        let held = nested.recv_timeout(Duration::from_secs(30)).unwrap();
        stop.store(true, std::sync::atomic::Ordering::Release);
        let reply = response.recv_timeout(Duration::from_secs(10)).expect("the thread kept waiting for the owner");
        assert!(matches!(reply, Ok(HostReply::Cancelled)), "{reply:?}");
        drop(held);
    }

    // A second call to the same engine runs once its wait has ended.
    #[test]
    fn a_call_queued_behind_a_wait_runs_after_it() {
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let snapshot = Arc::new(store.generation_preparation_snapshot(&intent).unwrap());
        let thread = Arc::new(Mutex::new(spawn(Limits::default()).ok()));
        let (asked, waiting) = mpsc::channel();
        let code = "onStart = async(function(id)
            if not woke then sleep(id, 300):await() woke = true setChatVar(id, 'first', 'woke')
            else setChatVar(id, 'second', 'ran') end end)";
        let first = served(&thread, &snapshot, code, &Arc::default(), move |call| { let _ = asked.send(Instant::now()); serve_timers(call) });
        let asked_at = waiting.recv_timeout(Duration::from_secs(30)).unwrap();
        let (reply, _) = served(&thread, &snapshot, code, &Arc::default(), serve_timers).join().unwrap();
        assert!(asked_at.elapsed() >= Duration::from_millis(250), "{:?}", asked_at.elapsed());
        assert_eq!(variables(&reply), written(&[("second", "ran")]));
        let (reply, _) = first.join().unwrap();
        assert_eq!(variables(&reply), written(&[("first", "woke")]));
    }

    #[test]
    fn a_second_character_runs_the_same_script_while_the_first_sleeps() {
        super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let mut snapshot = |id: &str| {
            let mut snapshot = store.generation_preparation_snapshot(&intent).unwrap();
            snapshot.history.character["chaId"] = json!(id);
            snapshot.history.conversation["scriptstate"] = json!({"$owner": id});
            snapshot
        };
        let (first, second) = (snapshot("sleeping-character"), snapshot("sending-character"));
        let code = "onStart = async(function(id)
            if getChatVar(id, 'owner') == 'sleeping-character' then sleep(id, 600000):await() end
            setChatVar(id, 'sent', getChatVar(id, 'owner')) end)";
        let stop = Arc::new(AtomicBool::new(false));
        let first_stop = stop.clone();
        let (asked, waiting) = mpsc::channel();
        let sleeping = std::thread::spawn(move || {
            let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, first_stop).unwrap();
            answer(call(code, false, &budget), &first, &mut LuaRecords::default(), &[], &budget, None,
                &mut |call| { let _ = asked.send(()); serve_timers(call) }).unwrap()
        });
        waiting.recv_timeout(Duration::from_secs(30)).unwrap();
        let (done, result) = mpsc::channel();
        let sending = std::thread::spawn(move || {
            let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::default()).unwrap();
            let _ = done.send(answer(call(code, false, &budget), &second, &mut LuaRecords::default(), &[], &budget, None,
                &mut serve_timers).unwrap());
        });
        let sent = result.recv_timeout(Duration::from_secs(10));
        stop.store(true, std::sync::atomic::Ordering::Release);
        assert!(matches!(sleeping.join().unwrap(), (HostReply::Cancelled, _)));
        sending.join().unwrap();
        let (reply, ran) = sent.expect("a sleeping character held another character's send");
        assert!(ran);
        assert_eq!(variables(&reply), written(&[("sent", "sending-character")]));
    }

    // The app's generation setup starts the process's Lua thread, and the owned preparation of a send answers its start
    // trigger's Lua there.
    #[tokio::test]
    async fn the_generation_setup_starts_the_thread_the_owned_run_uses() {
        // The process keeps the first navigator value, so this is the one the command tests send.
        super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
        let card = json!({"character": {"triggerscript": [{"comment": "", "type": "start", "conditions": [], "effect": [
            {"type": "triggerlua", "code": "function onStart(id)\n  setChatVar(id, \"luaRan\", getChatVar(id, \"seed\") .. \">yes\")\nend\n"}]}]},
            "conversation": {"scriptstate": {"$seed": "stored"}}});
        let (_directory, mut store, intent) = stored(&database(&card));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let operation = super::super::preparation_owner::admit(Arc::new(())).unwrap();
        let resources = super::super::preparation_owner::Resources::no_memory(operation,
            super::super::owner::OwnerLimits::production().transport).unwrap();
        let (value, _retention) = super::super::preparation_owner::prepare(snapshot, resources).await.into_parts();
        let super::super::preparation_owner::CompletionValue::Prepared { attempt, .. } = value else { panic!("the owned run failed") };
        assert!(attempt.result.is_ok(), "{:?}", attempt.result);
        assert_eq!(attempt.variables.assignments, vec![("luaRan".to_owned(), json!("stored>yes"))]);
    }
}
