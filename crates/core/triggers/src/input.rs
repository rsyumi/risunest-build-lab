//! What a trigger run reads, copied from the stored records, and the message ids it draws.

use crate::js::{copy_value, unsupported};
use risunest_ir::budget::{Budget, OwnedVec};
use risunest_ir::history::{HistoryRef, Projection};
use risunest_ir::rng::Rng;
use risunest_ir::stage::{Effect, StageError};
use risunest_ir::text::Text;
use risunest_ir::value::Value;
use risunest_records::edits::edit_window_messages;
use risunest_records::history::{self, History};
use risunest_records::modules::{bound_persona, select_conversation_modules, ModuleSources, SelectedModules};
use risunest_records::persona;
use risunest_records::root::{nullish, Root};

/// One `triggerscript` list and the `lowLevelAccess` `runTrigger` gives each of its triggers.
#[derive(Debug)]
pub struct TriggerList {
    pub triggers: Value,
    pub low_level: bool,
}

/// The records `runTrigger` reads for the selected conversation (`src/ts/process/triggers.ts:1142-1260`), as stored.
/// A field TS reads but the record leaves out is `Value::Undefined`; the runner checks shapes when it runs.
#[derive(Debug)]
pub struct TriggerInput {
    /// `char.triggerscript` with `char.lowLevelAccess ?? false`, then the `trigger` list of each module
    /// `getModuleTriggers()` reads (`src/ts/process/modules.ts:545-561`), with that module's `lowLevelAccess`.
    pub lists: Vec<TriggerList>,
    /// The loaded suffix for a caller without a separate history reader.
    pub messages: Value,
    /// Absolute index of the first visible row, zero for complete history.
    pub history_start: usize,
    history: Option<History>,
    pub scriptstate: Value,
    pub note: Value,
    pub author_note_binding: Option<risunest_records::author_note::Binding>,
    pub first_message_index: Value,
    /// The character's `firstMessage`, `alternateGreetings` and `defaultVariables`.
    pub first_message: Value,
    pub alternate_greetings: Value,
    pub default_variables: Value,
    /// The root `templateDefaultVariables`.
    pub template_default_variables: Value,
    /// `CurrentTriggerIdStore` before the run; None is null.
    pub previous_trigger_id: Option<Text>,
    /// The run is the display trigger of the live streaming row ([`TriggerInput::detach_display`]).
    pub transient_display: bool,
    /// The character's `globalLore`, `desc` and `replaceGlobalNote`, which the record effects read and write.
    pub global_lore: Value,
    pub desc: Value,
    pub replace_global_note: Value,
    /// `db.personaPrompt`, which `v2GetPersonaDesc` reads before the selected persona's.
    pub persona_prompt: Value,
    /// `db.personas[db.selectedPersona]?.personaPrompt` of the loaded root; `None` when no persona is selected, where
    /// `v2SetPersonaDesc` writes nothing. A root without a persona list selects the one its load creates.
    pub selected_persona: Option<Value>,
    /// The conversation binds a persona other than the selected one, which `{{persona}}` reads instead
    /// (`getPersonaPrompt`, `src/ts/util.ts:203-210`), so a persona write leaves what it reads.
    pub persona_bound_elsewhere: bool,
}

impl TriggerInput {
    /// The input for `conversation` of `character` under `root`, with no previous trigger ID. It reads the stored root mirrors (`moduleIntergration`,
    /// `templateDefaultVariables`), which the effective preset can override, so an owner builds its input with
    /// [`TriggerInput::from_records_with_modules`].
    pub fn from_records(root: &Value, character: &Value, conversation: &Value, budget: &Budget) -> Result<Self, StageError> {
        let sources = ModuleSources::for_conversation(root, character, conversation, budget)?;
        let modules = select_conversation_modules(&sources, budget)?;
        Self::from_selected(root, character, conversation, &modules, None, budget)
    }

    /// The selected card's triggers without module triggers.
    pub fn from_card_records(root: &Value, character: &Value, conversation: &Value, budget: &Budget) -> Result<Self, StageError> {
        Self::from_selected(root, character, conversation, &[], None, budget)
    }

    /// [`TriggerInput::from_records`] over the module records the owner's other preparation stages use, selected with
    /// the effective `moduleIntergration`, which the stored root mirror can differ from. Of `root`,
    /// `templateDefaultVariables` and `authorNotePresets` are read, so the owner supplies the effective template
    /// variables and the stored author-note presets.
    pub fn from_records_with_modules(root: &Value, character: &Value, conversation: &Value, modules: &SelectedModules, budget: &Budget)
        -> Result<Self, StageError> {
        let modules: Vec<&Value> = modules.records().iter().collect();
        Self::from_selected(root, character, conversation, &modules, None, budget)
    }

    /// The supplied view includes the resident rows and any edits earlier stages have made.
    pub fn from_records_on_history(root: &Value, character: &Value, conversation: &Value, modules: Option<&SelectedModules>,
        source: HistoryRef, budget: &Budget) -> Result<Self, StageError> { let _span = risunest_ir::span!("triggers.from_records");
        let modules: Vec<&Value> = modules.into_iter().flat_map(|modules| modules.records()).collect();
        Self::from_selected(root, character, conversation, &modules, Some(source), budget)
    }

    fn from_selected(root: &Value, character: &Value, conversation: &Value, modules: &[&Value], source: Option<HistoryRef>,
        budget: &Budget) -> Result<Self, StageError> {
        let field = |value: &Value, key: &str| -> Result<Value, StageError> {
            Ok(match value.get(key.as_bytes(), budget)? { Some(value) => copy_value(value, budget)?, None => Value::Undefined })
        };
        // Opening a character shows these without storing them, so a stored record can lack them.
        let text = |key: &str| -> Result<Value, StageError> {
            Ok(match field(character, key)? { Value::Undefined | Value::Null => Value::Text(Text::from_str("", budget)?), value => value })
        };
        let first_message_index = match field(conversation, "fmIndex")? {
            Value::Undefined | Value::Null => match field(character, "firstMsgIndex")? { Value::Undefined | Value::Null => Value::Number(-1.0), index => index },
            index => index,
        };
        let truthy = |value: &Value, key: &str| -> Result<bool, StageError> {
            Ok(value.get(key.as_bytes(), budget)?.is_some_and(Value::truthy))
        };
        let mut lists = vec![TriggerList { triggers: field(character, "triggerscript")?, low_level: truthy(character, "lowLevelAccess")? }];
        for &module in modules {
            if !module.truthy() { continue; }
            let Some(triggers) = module.get(b"trigger", budget)? else { continue };
            if !triggers.truthy() { continue; }
            lists.push(TriggerList { triggers: copy_value(triggers, budget)?, low_level: truthy(module, "lowLevelAccess")? });
        }
        Ok(Self {
            lists,
            messages: if source.is_some() { Value::Undefined } else { field(conversation, "message")? },
            history_start: source.as_ref().map_or(0, |source| source.floor()),
            history: source.map(History::new),
            scriptstate: field(conversation, "scriptstate")?,
            note: field(conversation, "note")?,
            author_note_binding: risunest_records::author_note::Binding::from_records(root, conversation, budget)?,
            first_message_index,
            first_message: text("firstMessage")?,
            alternate_greetings: field(character, "alternateGreetings")?,
            default_variables: field(character, "defaultVariables")?,
            template_default_variables: field(root, "templateDefaultVariables")?,
            previous_trigger_id: None,
            transient_display: false,
            global_lore: field(character, "globalLore")?,
            desc: text("desc")?,
            replace_global_note: field(character, "replaceGlobalNote")?,
            persona_prompt: field(root, "personaPrompt")?,
            selected_persona: selected_persona(root, budget)?,
            persona_bound_elsewhere: bound_elsewhere(root, conversation, budget)?,
        })
    }

    /// Reads the persona fields from `root`, the loaded root with its personas, and `persona_prompt`, the
    /// `personaPrompt` TS reads from the database, for an owner whose input root holds neither.
    pub fn read_personas(&mut self, root: &Value, conversation: &Value, persona_prompt: &Value, budget: &Budget) -> Result<(), StageError> {
        self.persona_prompt = copy_value(persona_prompt, budget)?;
        self.selected_persona = selected_persona(root, budget)?;
        self.persona_bound_elsewhere = bound_elsewhere(root, conversation, budget)?;
        Ok(())
    }

    /// Makes this the input of the live streaming row's display trigger, whose reply is not stored yet
    /// (`transientDisplay`, `src/ts/process/scripts.ts:671-682`). The trigger reads a detached conversation without a
    /// history window: the stored messages followed by `reply` when the projection loads the full history, else `reply`
    /// alone (`src/ts/selectedConversationLiveParserProjection.ts:200-204`). Its CBS reads the parser context's chat
    /// variable snapshot and no trigger ID (`src/ts/cbs.ts:266-272`). The full history needs every stored message loaded.
    pub fn detach_display(&mut self, reply: Value, full_history: bool, budget: &Budget) -> Result<(), StageError> {
        if full_history && self.history_start != 0 { return Err(unsupported("trigger-detached-history")); }
        let mut messages = OwnedVec::new(budget)?;
        if full_history {
            if let Some(history) = &self.history {
                for index in 0..history.len() { messages.push(history.row(index, Projection::Full, budget)?)?; }
            } else {
                for row in self.messages.stored_list() { messages.push(copy_value(row, budget)?)?; }
            }
        }
        messages.push(reply)?;
        self.history = None;
        self.messages = Value::Array(messages);
        self.history_start = 0;
        self.transient_display = true;
        Ok(())
    }

    /// A change another stage made before the run, stored as TS stores it before the trigger reads the chat: a chat
    /// variable goes to `scriptstate['$' + name]` (`updateChatVariables`,
    /// `src/ts/storage/activeConversationSession.ts:1910-1937`), the note replaces the conversation's, and a message edit
    /// changes `message` by its [`MessageEdit`] rule (`risunest_records::edits::edit_window_messages`). A field or character
    /// property the run does not read changes nothing. No stage writes `scriptstate`, `message` or `fmIndex` as a chat
    /// field, so those decline as `trigger-applied-effect`. A `scriptstate` that is not an object reads as empty, so a
    /// chat variable written into it stores a fresh object holding the write, and a `message` that is not an array reads
    /// as an empty list, which the edit then changes.
    pub fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> { let _span = risunest_ir::hot!("triggers.apply");
        match effect {
            Effect::ChatVariable { name, value } => {
                if !matches!(self.scriptstate, Value::Object(_)) { self.scriptstate = Value::Object(OwnedVec::new(budget)?); }
                let mut key = Text::from_str("$", budget)?;
                key.append(name)?;
                self.scriptstate.define(key, copy_value(value, budget)?, budget)?;
            }
            Effect::ChatField { field, value } => {
                if field.equals_ascii(b"note") {
                    self.note = copy_value(value, budget)?;
                    self.author_note_binding = None;
                }
                if [b"scriptstate".as_slice(), b"message", b"fmIndex"].iter().any(|read| field.equals_ascii(read)) {
                    return Err(unsupported("trigger-applied-effect"));
                }
            }
            Effect::Message(edit) => {
                if let Some(history) = &mut self.history { return history.apply(edit, budget); }
                if !matches!(self.messages, Value::Array(_)) { self.messages = Value::Array(OwnedVec::new(budget)?); }
                edit_window_messages(&mut self.messages, self.history_start, edit, budget)?;
            }
            Effect::ObservedHistory { source } => self.set_history(source.clone()),
            Effect::CharacterField { field, value } => {
                if field.equals_ascii(b"firstMessage") { self.first_message = Value::Text(value.copy(budget)?); }
                if field.equals_ascii(b"desc") { self.desc = Value::Text(value.copy(budget)?); }
            }
            Effect::CharacterValue { field, value } => {
                let target = if field.equals_ascii(b"globalLore") {
                    &mut self.global_lore
                } else if field.equals_ascii(b"desc") {
                    &mut self.desc
                } else if field.equals_ascii(b"replaceGlobalNote") {
                    &mut self.replace_global_note
                } else {
                    return Ok(());
                };
                *target = copy_value(value, budget)?;
            }
            Effect::PersonaPrompt { value } => {
                self.persona_prompt = copy_value(value, budget)?;
                if let Some(selected) = self.selected_persona.as_mut() { *selected = copy_value(value, budget)?; }
            }
            _ => return Err(unsupported("trigger-applied-effect")),
        }
        Ok(())
    }

    pub fn set_history(&mut self, source: HistoryRef) {
        self.history_start = source.floor();
        self.messages = Value::Undefined;
        self.history = Some(History::new(source));
    }

    pub(crate) fn take_history(&mut self) -> History {
        self.history.take().unwrap_or_else(|| {
            History::new(history::stored(std::mem::replace(&mut self.messages, Value::Undefined), self.history_start))
        })
    }
}

/// The selected persona's `personaPrompt` as the loaded root holds it (`risunest_records::persona::selected`), and the
/// empty prompt of the persona `personas ??= [...]` creates for a root without a list.
fn selected_persona(root: &Value, budget: &Budget) -> Result<Option<Value>, StageError> {
    if root.object().is_none() { return Ok(None); }
    let root = Root::new(root)?;
    if let Some(selected) = persona::selected(root, budget)? {
        return Ok(Some(match selected.get("personaPrompt", budget)? { Some(prompt) => copy_value(prompt, budget)?, None => Value::Undefined }));
    }
    let defaulted = nullish(root.fields().get("personas", budget)?) && persona::selects_first(root, budget)?;
    Ok(defaulted.then(|| Text::from_str("", budget).map(Value::Text)).transpose()?)
}

fn bound_elsewhere(root: &Value, conversation: &Value, budget: &Budget) -> Result<bool, StageError> {
    let Some(bound) = bound_persona(root, conversation, budget)? else { return Ok(false) };
    if root.object().is_none() { return Ok(true); }
    Ok(!persona::selected(Root::new(root)?, budget)?.is_some_and(|selected| std::ptr::eq(selected.fields().value(), bound)))
}

/// The `chatId` of each message a trigger appends. TS draws it with `v4()` (`crypto.randomUUID`), not `Math.random`.
pub trait MessageIds {
    fn next_id(&mut self, budget: &Budget) -> Result<Text, StageError>;
}

/// Version 4 UUIDs from an entropy source such as `risunest_ir::rng::OsEntropy`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RandomIds<R>(pub R);

impl<R: Rng> MessageIds for RandomIds<R> {
    fn next_id(&mut self, budget: &Budget) -> Result<Text, StageError> {
        Ok(risunest_ir::rng::uuid_v4(&mut self.0, budget)?)
    }
}
