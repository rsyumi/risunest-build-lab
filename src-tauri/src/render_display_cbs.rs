//! The CBS pass of the native display render: `risuChatParser` as the chat screen runs it for one message through
//! `processScriptFull(…, 'editdisplay', …)` with the bounded parser context (`createCaptureParserContext` in
//! `src/lib/ChatScreens/DefaultChatScreen.svelte`), and again on the CSS of each `<risu-style>` (`decodeStyleContent`).
//! The context is read from the stored records and from the WebView state the request carries. A display parse writes
//! nothing: the context's `chatVariables` make `setChatVar` a no-op, and without `runVar` the writing tags keep their
//! text, so the effects a call returns are data for the caller.

use crate::cbs_records;
use crate::native_generation::cbs::{OLLAMA_CLOUD, OLLAMA_HOSTED};
use crate::persistent_store::{PersistentStore, StoreError};
use risunest_cbs_experimental::cbs::processor::{text_units, CallArgs, HistoryAccess, LocalTime, Module, Platform, Processor, Snapshot,
    Source};
use risunest_cbs_experimental::cbs::{units, Units};
use risunest_ir::clock::Fixed;
use risunest_ir::rng::Rng;
use risunest_ir::stage::{CbsConditions, Effect, ScopedTextProcessor, StageError, TextContext, TextOutput, TextProcessor, TextScope};
use risunest_ir::{json::parse_json, Budget, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_records::modules::{module_lorebooks, ModuleSources, SelectedModules};
use risunest_records::root::{copy, Root};
use risunest_records::{conversation::Conversation, preset::Preset, settings::Settings};
use risunest_render::{scope_style, StyleEntry};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

/// The WebView state the display parse reads outside the stored records, sampled by the request.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DisplayHost {
    /// `window.innerWidth` and `window.innerHeight`.
    pub(crate) viewport_width: u32,
    pub(crate) viewport_height: u32,
    /// `navigator.language`.
    pub(crate) browser_language: String,
    /// `appVer` and `isTauri`.
    pub(crate) app_version: String,
    pub(crate) tauri: bool,
    /// `Date.now()` when the chat screen captured the context: the context's `currentTime`, and every `Date` the
    /// parse reads.
    pub(crate) current_time: f64,
    /// The offsets `Date`'s local getters add around `current_time`.
    pub(crate) time_zone: DisplayZone,
}

/// Each `[start, offset]` holds from its start until the next one, in milliseconds, up to `end`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DisplayZone {
    pub(crate) transitions: Vec<(i64, i64)>,
    pub(crate) end: i64,
}

/// The conversation a display renders and the preset whose settings the app has active.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DisplayTarget<'a> {
    pub(crate) character_id: &'a str,
    pub(crate) conversation_id: &'a str,
    pub(crate) preset_id: Option<&'a str>,
}

/// The stored records of a display: the conversation without its `message` array, and the messages apart.
pub(crate) struct DisplayRecords {
    pub(crate) input: PromptInput,
    pub(crate) messages: Vec<Value>,
}

#[derive(Debug)]
pub(crate) enum DisplayReadError {
    Store(StoreError),
    /// The named record is not stored.
    Missing(&'static str),
    Stage(StageError),
}
impl From<StoreError> for DisplayReadError {
    fn from(error: StoreError) -> Self { Self::Store(error) }
}
impl From<StageError> for DisplayReadError {
    fn from(error: StageError) -> Self { Self::Stage(error) }
}
impl From<risunest_ir::Error> for DisplayReadError {
    fn from(error: risunest_ir::Error) -> Self { Self::Stage(error.into()) }
}

// `JSON.parse` of a stored record, in JS property order.
fn record(value: &serde_json::Value, budget: &Budget) -> Result<Value, DisplayReadError> {
    let text = serde_json::to_string(value).map_err(|_| StageError::Invalid(Cow::Borrowed("record")))?;
    Ok(parse_json(&text, budget)?)
}

/// The stored records of `target` at `lease`.
pub(crate) fn read_display_records(store: &PersistentStore, target: &DisplayTarget<'_>, lease: Option<&str>, budget: &Budget)
    -> Result<DisplayRecords, DisplayReadError> {
    let root = record(&store.read_root(lease)?.value, budget)?;
    let preset = match target.preset_id {
        Some(id) => Some(record(&store.read_preset(id, lease)?.ok_or(DisplayReadError::Missing("preset"))?.value, budget)?),
        None => None,
    };
    let character = record(&store.read_character(target.character_id, lease)?.ok_or(DisplayReadError::Missing("character"))?.value, budget)?;
    let mut conversation = store.read_conversation(target.character_id, target.conversation_id, lease)?
        .ok_or(DisplayReadError::Missing("conversation"))?.value;
    let stored = conversation.as_object_mut().and_then(|fields| fields.remove("message"));
    let messages = match stored {
        Some(serde_json::Value::Array(rows)) => rows.iter().map(|row| record(row, budget)).collect::<Result<_, _>>()?,
        _ => Vec::new(),
    };
    let conversation = record(&conversation, budget)?;
    let input = PromptInput { root, preset, character, conversation, history_start: None, history_ended_at_all_before: false,
        continue_instruction: false };
    Ok(DisplayRecords { input, messages })
}

/// A history access over every stored message, a superset of the rows `prepareCbsHistory` prepares.
pub(crate) fn complete_history(messages: &[Value], budget: &Budget) -> Result<HistoryAccess, StageError> {
    let complete = messages.iter().map(|row| copy(row, budget)).collect::<Result<Vec<_>, _>>()?;
    Ok(HistoryAccess { length: messages.len(), rows: Vec::new(), complete: Some(complete), searches: Vec::new() })
}

/// The message a display parse belongs to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DisplayRow<'a> {
    /// The message's absolute index; None for the greeting before the first message.
    pub(crate) index: Option<usize>,
    /// `cbsConditions.chatRole`, which the main pass also passes as `role`.
    pub(crate) role: Option<&'a str>,
    /// `cbsConditions.firstmsg`.
    pub(crate) first_message: bool,
}

/// The live database supplies custom flags to getModelInfo. A captured database has no flag overrides.
fn model_info(model: Option<&Value>, live: Option<&risunest_records::settings::EffectiveSettings>, budget: &Budget)
    -> Result<Option<Value>, StageError> {
    struct Flags<'a>(Option<&'a risunest_records::settings::EffectiveSettings>);
    impl risunest_providers::catalog::Source for Flags<'_> {
        fn get(&self, name: &str) -> Option<&Value> {
            match name {
                "enableCustomFlags" | "customFlags" => self.0?.get(name),
                _ => None,
            }
        }
        fn default(&self, _: &str) -> Option<&Value> { None }
    }
    use risunest_providers::openai_compatible::BuildError;
    Ok(match model {
        Some(Value::Text(id)) if id.equals_ascii(b"ollama-hosted") => Some(parse_json(OLLAMA_HOSTED, budget)?),
        Some(Value::Text(id)) if id.equals_ascii(b"ollama-cloud") => Some(parse_json(OLLAMA_CLOUD, budget)?),
        Some(Value::Text(id)) => match risunest_providers::catalog::model_record(id, &Flags(live), budget) {
            Ok(record) => Some(record),
            Err(BuildError::Budget(error)) => return Err(error.into()),
            Err(_) => None,
        },
        _ => None,
    })
}

// `parseKeyValue(text)`: each line's text before the first '=' and up to the next one, kept when both are non-empty.
fn key_values(text: &[u16]) -> impl Iterator<Item = (Units, Units)> + '_ {
    text.split(|&unit| unit == 10).filter_map(|line| {
        let mut parts = line.split(|&unit| unit == 61);
        let (key, value) = (parts.next()?, parts.next()?);
        (!key.is_empty() && !value.is_empty()).then(|| (key.to_vec(), value.to_vec()))
    })
}

/// `captureVariables`: the template and character defaults, a later line winning, then each `scriptstate` entry under
/// its key without one leading `$`, as `String(value)`.
fn capture_variables(template: Option<&Value>, defaults: Option<&Value>, scriptstate: Option<&Value>, budget: &Budget)
    -> Result<HashMap<Units, Units>, StageError> {
    let mut variables = HashMap::new();
    for source in [template, defaults] {
        let text = cbs_records::optional(source, budget)?.unwrap_or_default();
        budget.work(text.len().saturating_add(1))?;
        variables.extend(key_values(&text));
    }
    for (key, value) in scriptstate.unwrap_or(&Value::Undefined).stored_fields() {
        budget.work(key.len_units().saturating_add(1))?;
        let mut key = text_units(key);
        if key.first() == Some(&0x24) { key.remove(0); }
        let value = match value {
            Value::Null => units("null"),
            Value::Undefined => units("undefined"),
            value => cbs_records::optional(Some(value), budget)?.unwrap_or_default(),
        };
        variables.insert(key, value);
    }
    Ok(variables)
}

/// The display parser context of one conversation, evaluating CBS natively and drawing `Math.random` from its rng.
pub(crate) struct DisplayCbs<R> {
    processor: Processor<R>,
    captured_time: Option<f64>,
    /// `returnCSSError`, which decides a style's fallback text.
    return_css_error: bool,
}

impl<R: Rng + Send> DisplayCbs<R> {
    pub(crate) fn new(records: &DisplayRecords, host: &DisplayHost, rng: R, budget: &Budget) -> Result<Self, StageError> {
        Self::build(&records.input, host, rng, true, None, budget)
    }

    /// The live parser reads the selected conversation directly, including edits and the current trigger ID.
    pub(crate) fn live(input: &PromptInput, host: &DisplayHost, rng: R, previous_id: Option<&Text>, budget: &Budget)
        -> Result<Self, StageError> {
        Self::build(input, host, rng, false, previous_id, budget)
    }

    fn build(input: &PromptInput, host: &DisplayHost, rng: R, capture: bool, previous_id: Option<&Text>, budget: &Budget)
        -> Result<Self, StageError> {
        let cbs_records::Records { user, mut database } =
            cbs_records::read(input, budget, |settings, model| model_info(model, (!capture).then_some(settings.effective()), budget))?;
        let settings = Settings::derive(Root::new(&input.root)?, input.preset.as_ref().map(Preset::new).transpose()?, budget)?;
        let sources = ModuleSources::for_conversation(&input.root, &input.character, &input.conversation, budget)?;
        let selected = SelectedModules::capture(&sources, settings.get("moduleIntergration", budget)?, budget)?;
        let mut modules = Vec::new();
        for module in selected.records() {
            let namespace = module.get(b"namespace", budget)?.map(|value| copy(value, budget)).transpose()?;
            modules.push(Module { namespace: namespace.unwrap_or(Value::Undefined),
                assets: cbs_records::values(module.get(b"assets", budget)?, budget)? });
        }
        let records: Vec<&Value> = selected.records().iter().collect();
        database.module_lorebooks = module_lorebooks(&records, budget)?.into_iter().map(|entry| copy(entry, budget)).collect::<Result<_, _>>()?;
        database.modules = modules;
        database.trigger_id = previous_id.map(text_units);
        database.viewport = (host.viewport_width, host.viewport_height);
        database.language = cbs_records::optional(settings.get("language", budget)?, budget)?;
        database.platform = Platform { tauri: host.tauri, app_version: units(&host.app_version),
            browser_language: units(&host.browser_language) };
        database.local_time = cbs_records::local_time_zone(&host.time_zone.transitions, host.time_zone.end)
            .map(|zone| LocalTime { zone, ..LocalTime::default() });
        let card = database.character.as_mut().ok_or(StageError::Invalid(Cow::Borrowed("character")))?;
        let character = &input.character;
        let conversation = &input.conversation;
        card.global_lore = cbs_records::values(character.get(b"globalLore", budget)?, budget)?.unwrap_or_default();
        card.chat.local_lore = cbs_records::values(conversation.get(b"localLore", budget)?, budget)?.unwrap_or_default();
        if capture {
            // `snapshotChatScreenshotCharacter` and the context's chat variables, which include the defaults.
            database.template_default_variables = Vec::new();
            card.default_variables = Vec::new();
            card.first_message.get_or_insert_with(Vec::new);
            card.emotion_images.get_or_insert_with(Vec::new);
            card.additional_assets.get_or_insert_with(Vec::new);
            card.prebuilt_asset_exclude.get_or_insert_with(Vec::new);
            card.chat.variables = capture_variables(settings.get("templateDefaultVariables", budget)?, character.get(b"defaultVariables", budget)?,
                conversation.get(b"scriptstate", budget)?, budget)?;
            card.chat.first_message_index = Conversation::new(conversation)?.greeting_index(budget)?.unwrap_or(-1.0);
            card.chat.author_note_binding = None;
            card.chat.messages = Vec::new();
            card.chat.window_start = None;
        }
        let snapshot = Snapshot { user, source: Source::Database(Box::new(database)), ..Snapshot::default() };
        Ok(Self {
            processor: Processor::with_clock(snapshot, rng, Arc::new(Fixed(host.current_time))),
            captured_time: capture.then_some(host.current_time),
            return_css_error: settings.truthy("returnCSSError", budget)?,
        })
    }

    pub(crate) fn rng(&self) -> &R { self.processor.rng() }

    /// The style table of a render's `<risu-style>` payloads under this context's `returnCSSError`.
    pub(crate) fn style_table(&self, payloads: &[Text], budget: &Budget) -> Result<Vec<StyleEntry>, StageError> {
        Ok(risunest_render::style_table(payloads, self.return_css_error, budget)?)
    }

    // One `risuChatParser` call with the row's arguments; the style pass passes no `role`.
    fn call(&mut self, text: &Text, row: &DisplayRow<'_>, history: HistoryAccess, with_role: bool, budget: &Budget)
        -> Result<TextOutput, StageError> {
        let (chat_index, projected_chat_id, history_offset) = match row.index {
            Some(index) => {
                let index = i64::try_from(index).map_err(|_| StageError::Invalid(Cow::Borrowed("chat-index")))?;
                (index, 0, Some(index))
            }
            None => (-1, -1, None),
        };
        if let Some(current_time) = self.captured_time {
            self.processor.set_call(CallArgs { projected_chat_id: Some(projected_chat_id), history_offset, history_access: Some(history),
                current_time: Some(current_time), trigger_id: None });
        }
        let chat_role = row.role.map(|role| Text::from_str(role, budget)).transpose()?;
        let role = if with_role && self.captured_time.is_some() { row.role.map(|role| Text::from_str(role, budget)).transpose()? } else { None };
        let context = TextContext { chat_index, role, conditions: CbsConditions { first_message: Some(row.first_message), chat_role },
            ..TextContext::default() };
        self.processor.process(text, &context, budget)
    }

    /// The main pass over the text of `row`, reading `history`.
    pub(crate) fn run(&mut self, text: &Text, row: &DisplayRow<'_>, history: HistoryAccess, budget: &Budget) -> Result<TextOutput, StageError> {
        self.call(text, row, history, true, budget)
    }

    /// The outcome of every entry of `table` that `style_table` left open because its CSS holds CBS: the CSS after the
    /// style pass, scoped. As TS, the pass runs once per `<risu-style>` element of `payloads`, in document order, and
    /// each reads a history from `history`. Two elements of one payload whose passes differ, as draws of `Math.random`
    /// can, decline as `style-duplicate`: the table holds one outcome per payload. Returns the passes' variable writes in
    /// call order.
    pub(crate) fn fill_styles(&mut self, table: &mut [StyleEntry], payloads: &[Text], row: &DisplayRow<'_>,
        mut history: impl FnMut() -> Result<HistoryAccess, StageError>, budget: &Budget) -> Result<Vec<Effect>, StageError> {
        fn key(payload: &Text) -> u64 {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            payload.units().for_each(|unit| unit.hash(&mut hasher));
            hasher.finish()
        }
        let mut open: HashMap<u64, Vec<usize>> = HashMap::new();
        for (index, entry) in table.iter().enumerate().filter(|(_, entry)| entry.outcome.is_none()) {
            budget.work(entry.payload.len_units().saturating_add(1))?;
            open.entry(key(&entry.payload)).or_default().push(index);
        }
        let mut passes: Vec<Option<Text>> = (0..table.len()).map(|_| None).collect();
        let mut effects = Vec::new();
        for payload in payloads {
            budget.work(payload.len_units().saturating_mul(2).saturating_add(1))?;
            let found = open.get(&key(payload)).and_then(|candidates| candidates.iter().find(|&&index| table[index].payload == *payload));
            let Some(&index) = found else { continue };
            let output = self.call(&table[index].decoded, row, history()?, false, budget)?;
            effects.extend(output.effects);
            match &passes[index] {
                None => {
                    table[index].outcome = Some(scope_style(&output.text, self.return_css_error, budget)?);
                    passes[index] = Some(output.text);
                }
                Some(first) if *first == output.text => {}
                Some(_) => return Err(StageError::Unsupported(Cow::Borrowed("style-duplicate"))),
            }
        }
        Ok(effects)
    }
}

// A display trigger borrows the live processor so its CBS and the following rules see the same host writes and RNG.
impl<R: Rng + Send> TextProcessor for &mut DisplayCbs<R> {
    fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        self.processor.process(input, context, budget)
    }

    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        self.processor.apply(effect, budget)
    }
}

impl<R: Rng + Send> ScopedTextProcessor for &mut DisplayCbs<R> {
    fn process_scoped(&mut self, input: &Text, context: &TextContext, scope: TextScope<'_>, budget: &Budget) -> Result<Text, StageError> {
        self.processor.process_scoped(input, context, scope, budget)
    }
}

#[cfg(test)]
#[path = "render_display_cbs_tests.rs"]
mod tests;
