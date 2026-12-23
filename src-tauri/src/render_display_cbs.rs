//! The CBS pass of the native display render: `risuChatParser` as the chat screen runs it for one message through
//! `processScriptFull(…, 'editdisplay', …)` with the bounded parser context (`createCaptureParserContext` in
//! `src/lib/ChatScreens/DefaultChatScreen.svelte`), and again on the CSS of each `<risu-style>` (`decodeStyleContent`).
//! The context is read from the stored records and from the WebView state the request carries. A display parse writes
//! nothing: the context's `chatVariables` make `setChatVar` a no-op, and without `runVar` the writing tags keep their
//! text, so the effects a call returns are data for the caller.

use crate::asset_lists::AssetLists;
use crate::cbs_records;
use crate::native_generation::cbs::{OLLAMA_CLOUD, OLLAMA_HOSTED};
use crate::persistent_store::{PersistentStore, StoreError};
use risunest_cbs_experimental::cbs::processor::{text_units, AssetEntries, Calculator, CallArgs, HistoryAccess, HistoryRead, LocalTime, Platform, Processor,
    Snapshot, Source};
use risunest_cbs_experimental::cbs::{units, Units};
use risunest_ir::clock::Fixed;
use risunest_ir::rng::Rng;
use risunest_ir::stage::{CbsConditions, Effect, MessageEdit, ScopedTextProcessor, StageError, TextContext, TextOutput, TextProcessor, TextScope};
use risunest_ir::{json::parse_json, Budget, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_records::edits::window_at_index;
use risunest_records::root::{copy, Root};
use risunest_records::{preset::Preset, settings::Settings};
use risunest_render::{decode_style_hex, has_cbs_syntax, scope_style, StyleOutcome};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

#[path = "render_display_history.rs"]
pub(crate) mod history;
use history::{CbsHistory, History};
#[path = "render_display_records.rs"]
pub(crate) mod records;
use records::StoredFields;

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
    message_time: Option<DisplayMessageTime>,
    /// The selected plugin provider is registered in the page, outside stored settings.
    plugin_model: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct DisplayMessageTime {
    timestamp: f64,
    date: String,
    time: String,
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
    pub(crate) prepared: Option<DisplayPrepared>,
    /// Reads the messages when a script asks for them, in place of `messages`.
    pub(crate) history: Option<History>,
}

/// Sparse rows correspond to the projection's absolute indices, in ascending order.
#[derive(Clone)]
pub(crate) struct DisplayPrepared {
    pub(crate) indices: Vec<usize>,
    pub(crate) total: usize,
    pub(crate) searches: Vec<DisplaySearch>,
}

#[derive(Clone)]
pub(crate) struct DisplaySearch {
    pub(crate) role: String,
    pub(crate) before: i64,
    pub(crate) count: i64,
}

impl DisplayPrepared {
    pub(crate) fn history(&self, messages: &[Value], budget: &Budget) -> Result<HistoryAccess, StageError> {
        use risunest_cbs_experimental::cbs::processor::HistorySearch;
        if messages.len() == self.total { return complete_history(messages, budget); }
        let rows = self.indices.iter().zip(messages).map(|(&index, message)| Ok((index, copy(message, budget)?)))
            .collect::<Result<Vec<_>, StageError>>()?;
        let mut searches = Vec::new();
        // prepareCbsHistory includes every match of a requested role search among the prepared rows.
        for search in &self.searches {
            let mut found = Vec::new();
            for (&index, message) in self.indices.iter().zip(messages).rev() {
                if index as i64 >= search.before { continue; }
                if risunest_records::root::is_text(message.get(b"role", budget)?, &search.role) {
                    found.push(copy(message, budget)?);
                    if found.len() as i64 == search.count { break; }
                }
            }
            searches.push(HistorySearch { role: units(&search.role), before: search.before, count: search.count, rows: found });
        }
        Ok(HistoryAccess { length: self.total, rows, complete: None, searches })
    }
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
pub(crate) fn record(value: &serde_json::Value, budget: &Budget) -> Result<Value, DisplayReadError> {
    let text = serde_json::to_string(value).map_err(|_| StageError::Invalid(Cow::Borrowed("record")))?;
    Ok(parse_json(&text, budget)?)
}

/// The stored records of `target` at `lease`.
#[cfg(test)]
pub(crate) fn read_display_records(store: &PersistentStore, target: &DisplayTarget<'_>, lease: Option<&str>, budget: &Budget)
    -> Result<DisplayRecords, DisplayReadError> {
    read_display_window(store, target, lease, None, None, budget)
}

pub(crate) fn read_display_window(store: &PersistentStore, target: &DisplayTarget<'_>, lease: Option<&str>,
    expected_total: Option<usize>, prepared: Option<Vec<usize>>, budget: &Budget) -> Result<DisplayRecords, DisplayReadError> {
    let fields = StoredFields::read(store, &target.into(), false, lease)?;
    let total = fields.total;
    if expected_total.is_some_and(|expected| expected != total) { return Err(DisplayReadError::Missing("length")); }
    let input = PromptInput {
        root: record(&fields.root, budget)?,
        preset: fields.preset.as_ref().map(|preset| record(preset, budget)).transpose()?,
        character: record(&fields.character, budget)?,
        conversation: record(&fields.conversation, budget)?,
        history_start: None, history_ended_at_all_before: false, continue_instruction: false,
    };
    let messages = read_display_messages(store, target, lease, total, prepared.as_deref(), budget)?;
    Ok(DisplayRecords { input, messages, prepared: prepared.map(|indices| DisplayPrepared { indices, total, searches: Vec::new() }), history: None })
}

pub(crate) fn read_display_messages(store: &PersistentStore, target: &DisplayTarget<'_>, lease: Option<&str>,
    total: usize, prepared: Option<&[usize]>, budget: &Budget) -> Result<Vec<Value>, DisplayReadError> {
    use crate::persistent_store::{ConversationWindowQuery, CONVERSATION_RANGE_MAX_LIMIT};

    let mut messages = Vec::new();
    let count = prepared.map_or(total, <[usize]>::len);
    while messages.len() < count {
        budget.check()?;
        let offset = messages.len();
        let limit = (count - offset).min(CONVERSATION_RANGE_MAX_LIMIT as usize);
        let (start, len) = if let Some(indices) = prepared {
            let start = indices[offset];
            if start >= total { return Err(DisplayReadError::Missing("index")); }
            let len = (1..limit).find(|i| indices[offset + i] != start + i).unwrap_or(limit);
            (start, len)
        } else { (offset, limit) };
        let query = ConversationWindowQuery {
            character_id: target.character_id.to_owned(), conversation_id: target.conversation_id.to_owned(),
            start_index: Some(start as i64), limit: Some(len as i64), anchor_message_id: None, anchor_occurrence: None,
            before: None, after: None, skip_parser_work: None,
        };
        let window = store.read_stored_conversation_window(&query, lease)?.ok_or(DisplayReadError::Missing("conversation"))?.value;
        if window.start_index != start as i64 || window.messages.len() != len || window.total_messages != total as i64 {
            return Err(DisplayReadError::Missing("window"));
        }
        for row in window.messages { messages.push(parse_json(row.get(), budget)?); }
    }
    Ok(messages)
}

/// A history access over every stored message, a superset of the rows `prepareCbsHistory` prepares.
pub(crate) fn complete_history(messages: &[Value], budget: &Budget) -> Result<HistoryAccess, StageError> {
    budget.work(messages.len())?;
    Ok(HistoryAccess { length: messages.len(), rows: Vec::new(), complete: Some(messages.iter().collect()), searches: Vec::new() })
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

/// The live database supplies custom flags and models to getModelInfo. A bounded capture omits both.
pub(crate) fn model_info(model: Option<&Value>, live: Option<&Settings<'_>>, plugin: Option<&serde_json::Value>, budget: &Budget)
    -> Result<Option<Value>, StageError> {
    struct Flags<'a> {
        settings: Option<&'a risunest_records::settings::EffectiveSettings>,
        custom_models: Option<&'a Value>,
    }
    impl risunest_providers::catalog::Source for Flags<'_> {
        fn get(&self, name: &str) -> Option<&Value> {
            match name {
                "enableCustomFlags" | "customFlags" => self.settings?.get(name),
                "customModels" => self.custom_models,
                _ => None,
            }
        }
        fn default(&self, _: &str) -> Option<&Value> { None }
    }
    use risunest_providers::openai_compatible::BuildError;
    let id = match model {
        Some(Value::Text(id)) if id.equals_ascii(b"ollama-hosted") => return Ok(Some(parse_json(OLLAMA_HOSTED, budget)?)),
        Some(Value::Text(id)) if id.equals_ascii(b"ollama-cloud") => return Ok(Some(parse_json(OLLAMA_CLOUD, budget)?)),
        Some(Value::Text(id)) if id.len_units() != 0 => id,
        _ => return Ok(Some(parse_json(r#"{"id":"","name":"Unknown","provider":4,"format":0,"tokenizer":0}"#, budget)?)),
    };
    if let Some(plugin) = plugin.filter(|info| info["id"].as_str().is_some_and(|key|
        key.starts_with("pluginmodel:::") && id.units().eq(key.encode_utf16()))) {
        let json = serde_json::to_string(plugin).map_err(|_| StageError::Invalid("model-info".into()))?;
        return Ok(Some(parse_json(&json, budget)?));
    }
    let source = Flags {
        settings: live.map(Settings::effective),
        custom_models: live.map(|settings| settings.get("customModels", budget)).transpose()?.flatten(),
    };
    match risunest_providers::catalog::model_record(id, &source, budget) {
        Ok(record) => return Ok(Some(record)),
        Err(BuildError::Budget(error)) => return Err(error.into()),
        Err(_) => {}
    }
    // getModelInfo uses the bare name for WebLLM and the id itself for an unregistered model.
    let mut info = if id.units().take(5).eq("hf:::".encode_utf16()) {
        let mut info = parse_json(r#"{"provider":9,"format":10,"tokenizer":12}"#, budget)?;
        let name = id.slice(5, id.len_units(), budget)?;
        info.define(Text::from_str("name", budget)?, Value::Text(name.copy(budget)?), budget)?;
        info.define(Text::from_str("internalID", budget)?, Value::Text(name), budget)?;
        info
    } else {
        parse_json(r#"{"provider":4,"format":0,"tokenizer":0}"#, budget)?
    };
    info.define(Text::from_str("id", budget)?, Value::Text(id.copy(budget)?), budget)?;
    Ok(Some(info))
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
#[derive(Clone)]
pub(crate) struct DisplayCbs<R> {
    processor: Processor<R>,
    captured_time: Option<f64>,
    history: Option<CbsHistory>,
}

enum DisplayCall {
    Message,
    Script,
    Style,
}

impl<R: Rng + Send> DisplayCbs<R> {
    pub(crate) fn new(records: &DisplayRecords, host: &DisplayHost, rng: R, budget: &Budget) -> Result<Self, StageError> {
        let lists = records.history.as_ref().map(History::lists);
        Self::build(&records.input, lists.as_ref(), host, rng, true, None, budget)
    }

    /// The live parser reads the selected conversation directly, including edits and the current trigger ID.
    pub(crate) fn live(input: &PromptInput, lists: Option<&AssetLists>, host: &DisplayHost, rng: R, previous_id: Option<&Text>, budget: &Budget)
        -> Result<Self, StageError> {
        Self::build(input, lists, host, rng, false, previous_id, budget)
    }

    fn build(input: &PromptInput, lists: Option<&AssetLists>, host: &DisplayHost, rng: R, capture: bool, previous_id: Option<&Text>, budget: &Budget)
        -> Result<Self, StageError> {
        let cbs_records::Records { user, mut database } = cbs_records::read(input, lists, true, budget,
            |settings, model| model_info(model, (!capture).then_some(settings), host.plugin_model.as_ref(), budget))?;
        let settings = Settings::derive(Root::new(&input.root)?, input.preset.as_ref().map(Preset::new).transpose()?, budget)?;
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
            card.emotion_images.get_or_insert_with(|| AssetEntries::Loaded(Vec::new()));
            card.additional_assets.get_or_insert_with(|| AssetEntries::Loaded(Vec::new()));
            card.prebuilt_asset_exclude.get_or_insert_with(Vec::new);
            card.chat.variables = capture_variables(settings.get("templateDefaultVariables", budget)?, character.get(b"defaultVariables", budget)?,
                conversation.get(b"scriptstate", budget)?, budget)?;
            card.chat.author_note_binding = None;
            card.chat.messages = Vec::new();
            card.chat.window_start = None;
        }
        let snapshot = Snapshot { user, source: Source::Database(Box::new(database)), ..Snapshot::default() };
        let mut processor = Processor::with_clock(snapshot, rng, Arc::new(Fixed(host.current_time)));
        if let Some(locale) = &host.message_time {
            budget.work(locale.date.len().saturating_add(locale.time.len()))?;
            processor.set_message_locale(locale.timestamp, units(&locale.date), units(&locale.time));
        }
        Ok(Self { processor, captured_time: capture.then_some(host.current_time), history: None })
    }

    /// Reads `history` as its parses ask for it, for the display of the message at `row`.
    pub(crate) fn set_history(&mut self, history: History, row: Option<usize>) { self.history = Some(CbsHistory::new(history, row)); }

    pub(crate) fn history(&self) -> Option<&History> { self.history.as_ref().map(|history| &history.rows) }

    // Runs a parse. One that reads a message not loaded yet runs again with more of them: a parse writes nothing.
    fn parse<T>(&mut self, budget: &Budget, mut run: impl FnMut(&mut Processor<R>) -> Result<T, StageError>) -> Result<T, StageError> {
        loop {
            if let Some(history) = &mut self.history {
                if let Some(access) = history.access(budget)? {
                    let mut call = CallArgs { history_access: Some(access), ..CallArgs::default() };
                    if let Some(time) = self.captured_time {
                        call.projected_chat_id = Some(if history.row().is_some() { 0 } else { -1 });
                        call.history_offset = history.row().map(|row| row as i64);
                        call.current_time = Some(time);
                    }
                    self.processor.set_call(call);
                }
            }
            match run(&mut self.processor) {
                Err(StageError::Unsupported(name)) if name == "history-unprepared" && self.history.as_mut().is_some_and(CbsHistory::widen) => {}
                result => return result,
            }
        }
    }

    pub(crate) fn rng(&self) -> &R { self.processor.rng() }

    pub(crate) fn observe_variables(&mut self, observe: impl Fn(Option<&[u16]>) + Send + Sync + 'static) {
        self.processor.observe_variables(observe);
    }

    pub(crate) fn observe_history(&mut self, observe: impl Fn(HistoryRead) + Send + Sync + 'static) { self.processor.observe_history(observe); }

    // One `risuChatParser` call with the row's arguments; the style pass passes no `role`.
    fn call(&mut self, text: &Text, row: &DisplayRow<'_>, history: Option<HistoryAccess>, pass: DisplayCall, budget: &Budget)
        -> Result<TextOutput, StageError> {
        let (chat_index, projected_chat_id, history_offset) = match row.index {
            Some(index) => {
                let index = i64::try_from(index).map_err(|_| StageError::Invalid(Cow::Borrowed("chat-index")))?;
                (index, 0, Some(index))
            }
            None => (-1, -1, None),
        };
        if let Some(current_time) = self.captured_time.filter(|_| self.history.is_none()) {
            self.processor.set_call(CallArgs { projected_chat_id: Some(projected_chat_id), history_offset, history_access: history,
                current_time: Some(current_time), trigger_id: None });
        }
        let chat_role = row.role.map(|role| Text::from_str(role, budget)).transpose()?;
        let role = if !matches!(pass, DisplayCall::Style) && self.captured_time.is_some() {
            row.role.map(|role| Text::from_str(role, budget)).transpose()?
        } else { None };
        let options = match pass {
            DisplayCall::Message => TextContext { rm_var: true, visualize: true, ..TextContext::default() },
            _ => TextContext::default(),
        };
        let context = TextContext { chat_index, role, conditions: CbsConditions { first_message: Some(row.first_message), chat_role },
            ..options };
        self.parse(budget, |processor| processor.process(text, &context, budget))
    }

    /// Chat.displaya runs before translation and editdisplay. It never applies variable writes.
    pub(crate) fn message(&mut self, text: &Text, row: &DisplayRow<'_>, history: Option<HistoryAccess>, budget: &Budget)
        -> Result<Text, StageError> {
        let output = self.call(text, row, history, DisplayCall::Message, budget)?;
        if !output.effects.is_empty() { return Err(StageError::Invalid("display-effect".into())); }
        Ok(output.text)
    }

    /// The main pass over the text of `row`, reading `history`; None when the context reads its own.
    pub(crate) fn run(&mut self, text: &Text, row: &DisplayRow<'_>, history: Option<HistoryAccess>, budget: &Budget) -> Result<TextOutput, StageError> {
        self.call(text, row, history, DisplayCall::Script, budget)
    }

    /// The page passes surviving elements in DOM order. Identical payloads can draw different CBS values.
    pub(crate) fn styles(&mut self, payloads: &[Text], row: &DisplayRow<'_>, return_css_error: bool,
        mut history: impl FnMut() -> Result<Option<HistoryAccess>, StageError>, budget: &Budget) -> Result<Vec<StyleOutcome>, StageError> {
        let mut outcomes = Vec::new();
        for payload in payloads {
            let decoded = decode_style_hex(payload, budget)?;
            let css = if has_cbs_syntax(&decoded) {
                let output = self.call(&decoded, row, history()?, DisplayCall::Style, budget)?;
                if !output.effects.is_empty() { return Err(StageError::Invalid("display-style-effect".into())); }
                output.text
            } else { decoded };
            outcomes.push(scope_style(&css, return_css_error, budget)?);
        }
        Ok(outcomes)
    }
}

// A display trigger borrows the live processor so its CBS and the following rules see the same host writes and RNG.
impl<R: Rng + Send> TextProcessor for &mut DisplayCbs<R> {
    fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        self.parse(budget, |processor| processor.process(input, context, budget))
    }

    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        let (Some(history), Effect::Message(edit)) = (&mut self.history, effect) else { return self.processor.apply(effect, budget) };
        // A display script replaces the text of the row it renders. Its message edits make no other change.
        let MessageEdit::SetData { index, data } = edit else { return Err(StageError::Unsupported("display-message".into())) };
        match window_at_index(*index, 0, history.rows.len()) {
            Some(index) => history.rows.set_data(index, data, budget),
            None => Ok(()),
        }
    }
}

impl<R: Rng + Send> Calculator for &mut DisplayCbs<R> {
    fn calc_string(&self, expression: &[u16], budget: &Budget) -> Result<Option<Text>, StageError> {
        self.processor.calc_string(expression, budget)
    }
}

impl<R: Rng + Send> ScopedTextProcessor for &mut DisplayCbs<R> {
    fn process_scoped(&mut self, input: &Text, context: &TextContext, scope: TextScope<'_>, budget: &Budget) -> Result<Text, StageError> {
        let TextScope { variables, trigger_id } = scope;
        self.parse(budget, |processor| processor.process_scoped(input, context, TextScope { variables: &mut *variables, trigger_id }, budget))
    }
}

#[cfg(test)]
#[path = "render_display_cbs_tests.rs"]
mod tests;
