//! `risuChatParser` over a text the page holds, against stored records.

use super::records::{TextRecords, TextTarget};
use super::{optional, wire_units, MessageTime, TextHost};
use crate::cbs_records;
use crate::render_display::WireText;
use crate::render_display_cbs::history::{CbsHistory, History, StoreAccess};
use crate::render_display_cbs::{model_info, DisplayReadError};
use risunest_cbs_experimental::cbs::processor::{text_units, Calculator, CallArgs, LocalTime, Platform, Processor, Snapshot, Source};
use risunest_cbs_experimental::cbs::{units, Units};
use risunest_ir::clock::Fixed;
use risunest_ir::rng::Rng;
use risunest_ir::stage::{CbsConditions, Chara, Effect, MessageEdit, ScopedTextProcessor, StageError, TextContext, TextOutput, TextProcessor, TextScope};
use risunest_ir::{Budget, Text, Value};
use risunest_records::edits::window_at_index;
use risunest_records::{conversation::Conversation, persona, preset::Preset, root::Root, settings::Settings};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};

/// One `risuChatParser` call.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CbsText {
    text: WireText,
    /// The absolute index of the message the text belongs to.
    index: Option<i64>,
    role: Option<WireText>,
    /// `chara: name`, read when no character is selected.
    chara_name: Option<WireText>,
    #[serde(default)]
    run_var: bool,
    #[serde(default)]
    rm_var: bool,
    #[serde(default)]
    visualize: bool,
    first_message: Option<bool>,
    chat_role: Option<WireText>,
    /// The locale strings of the message's `time`, which only the page can format.
    message_time: Option<MessageTime>,
}

impl CbsText {
    pub(super) fn index(&self) -> i64 { self.index.unwrap_or(-1) }

    fn context(&self, budget: &Budget) -> Result<TextContext, StageError> {
        Ok(TextContext {
            chat_index: self.index(), role: optional(&self.role, budget)?, run_var: self.run_var, rm_var: self.rm_var,
            visualize: self.visualize,
            conditions: CbsConditions { first_message: self.first_message, chat_role: optional(&self.chat_role, budget)? },
            chara: optional(&self.chara_name, budget)?.filter(|name| name.len_units() != 0).map_or(Chara::Selected, Chara::Name),
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TextCbsRequest {
    #[serde(default)]
    pub(super) target: TextTarget,
    host: TextHost,
    /// Evaluated in order. A later text reads what an earlier one wrote with `runVar`.
    texts: Vec<CbsText>,
    #[serde(default)]
    consistent_char: bool,
    #[serde(default)]
    tokenize_accurate: bool,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EvaluatedText {
    pub(super) text: WireText,
    /// `setChatVar(name, value)` calls in order; the store has none of them.
    pub(super) writes: Vec<(WireText, Option<WireText>)>,
    /// The chat variables the text read, for a caller that evaluates again when one changes.
    pub(super) reads: Vec<WireText>,
    /// It also read variables that `reads` does not name.
    pub(super) untracked: bool,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase", untagged)]
pub enum TextCbsReply {
    Texts { revision: i64, texts: Vec<EvaluatedText> },
    /// The texts at these positions show the locale time of these timestamps. Send them again with `messageTime`.
    MessageTimes { message_times: Vec<(usize, f64)> },
}

/// `Math.random` draws kept so that a repeated evaluation draws the same values.
pub(super) struct Draws<R>(Arc<Mutex<DrawState<R>>>);
struct DrawState<R> { source: R, values: Vec<f64>, position: usize }

impl<R> Clone for Draws<R> {
    fn clone(&self) -> Self { Self(self.0.clone()) }
}

impl<R: Rng> Draws<R> {
    pub(super) fn new(source: R, values: Vec<f64>) -> Self { Self(Arc::new(Mutex::new(DrawState { source, values, position: 0 }))) }
    fn state(&self) -> std::sync::MutexGuard<'_, DrawState<R>> { self.0.lock().unwrap_or_else(PoisonError::into_inner) }
    pub(super) fn position(&self) -> usize { self.state().position }
    pub(super) fn values(&self) -> Vec<f64> { self.state().values.clone() }
    fn rewind(&self, position: usize) { self.state().position = position; }
}

impl<R: Rng> Rng for Draws<R> {
    fn random(&mut self) -> Result<f64, risunest_ir::Error> {
        let mut state = self.state();
        if state.position == state.values.len() {
            let value = state.source.random()?;
            state.values.push(value);
        }
        let value = state.values[state.position];
        state.position += 1;
        Ok(value)
    }
}

#[derive(Default)]
struct VariableReads { keys: BTreeSet<Units>, units: usize, untracked: bool }

impl VariableReads {
    fn note(&mut self, key: Option<&[u16]>) {
        let Some(key) = key else { self.untracked = true; return };
        if self.keys.contains(key) { return; }
        self.units = self.units.saturating_add(key.len() + 1);
        if self.units > 65536 { self.untracked = true; return; }
        self.keys.insert(key.to_vec());
    }
}

pub(super) struct CbsOptions {
    pub(super) consistent_char: bool,
    pub(super) tokenize_accurate: bool,
}

/// The CBS engine over one set of records.
pub(super) struct TextCbs<R> {
    processor: Processor<Draws<R>>,
    history: CbsHistory,
    draws: Draws<R>,
    reads: Arc<Mutex<VariableReads>>,
    pub(super) needs_locale_time: bool,
}

impl<R: Rng + Send> TextCbs<R> {
    pub(super) fn new(records: &TextRecords, host: &TextHost, options: CbsOptions, draws: Draws<R>, budget: &Budget) -> Result<Self, StageError> {
        let input = &records.input;
        let cbs_records::Records { mut user, mut database } = cbs_records::read(input, Some(&records.lists), true, budget,
            |settings, model| model_info(model, Some(settings), host.plugin_model.as_ref(), budget))?;
        let settings = Settings::derive(Root::new(&input.root)?, input.preset.as_ref().map(Preset::new).transpose()?, budget)?;
        let bound = persona::bound(Root::new(&input.root)?, Conversation::new(&input.conversation)?, budget)?.is_some();
        let given = |chosen: &Option<Value>, unbound: &Option<Value>| -> Result<Option<Units>, StageError> {
            cbs_records::optional(chosen.as_ref().or(unbound.as_ref().filter(|_| !bound)), budget)
        };
        if let Some(name) = given(&records.persona.chosen_name, &records.persona.name)? { user = name; }
        if let Some(prompt) = given(&records.persona.chosen_prompt, &records.persona.prompt)? { database.persona_prompt = prompt; }
        database.trigger_id = host.trigger_id.as_ref().map(|id| id.text(budget)).transpose()?.as_ref().map(text_units);
        database.viewport = (host.viewport_width, host.viewport_height);
        database.language = cbs_records::optional(settings.get("language", budget)?, budget)?;
        database.platform = Platform { tauri: true, app_version: units(&host.app_version), browser_language: units(&host.browser_language) };
        database.local_time = cbs_records::local_time_zone(&host.time_zone.transitions, host.time_zone.end)
            .map(|zone| LocalTime { zone, ..LocalTime::default() });
        if records.character_id.is_some() {
            if let Some(card) = &mut database.character {
                card.global_lore = cbs_records::values(input.character.get(b"globalLore", budget)?, budget)?.unwrap_or_default();
                card.chat.local_lore = cbs_records::values(input.conversation.get(b"localLore", budget)?, budget)?.unwrap_or_default();
            }
        } else {
            database.character = None;
        }
        let snapshot = Snapshot { user, source: Source::Database(Box::new(database)), consistant_char: options.consistent_char,
            tokenize_accurate: options.tokenize_accurate, ..Snapshot::default() };
        let mut processor = Processor::with_clock(snapshot, draws.clone(), Arc::new(Fixed(host.current_time)));
        let reads = Arc::new(Mutex::new(VariableReads::default()));
        let noted = reads.clone();
        processor.observe_variables(move |key| noted.lock().unwrap_or_else(PoisonError::into_inner).note(key));
        Ok(Self { processor, history: CbsHistory::new(records.history.clone(), None), draws, reads, needs_locale_time: false })
    }

    // A parse that names a message not loaded yet keeps nothing, and runs again with more of them and the same draws.
    fn parse<T>(&mut self, chat_index: i64, budget: &Budget, mut call: impl FnMut(&mut Processor<Draws<R>>) -> Result<T, StageError>)
        -> Result<T, StageError> {
        self.history.select(usize::try_from(chat_index).ok());
        let position = self.draws.position();
        loop {
            if let Some(access) = self.history.access(budget)? {
                self.processor.set_call(CallArgs { history_access: Some(access), ..CallArgs::default() });
            }
            match call(&mut self.processor) {
                Err(StageError::Unsupported(name)) if name == "history-unprepared" && self.history.widen() => self.draws.rewind(position),
                result => return result,
            }
        }
    }

    /// The conversation as the texts so far left it.
    pub(super) fn history(&self) -> &History { &self.history.rows }

    pub(super) fn draws(&self) -> Draws<R> { self.draws.clone() }

    pub(super) fn set_message_time(&mut self, time: &MessageTime) {
        self.processor.set_message_locale(time.timestamp, units(&time.date), units(&time.time));
    }

    pub(super) fn take_reads(&mut self) -> (Vec<WireText>, bool) {
        let reads = std::mem::take(&mut *self.reads.lock().unwrap_or_else(PoisonError::into_inner));
        (reads.keys.into_iter().map(wire_units).collect(), reads.untracked)
    }
}

impl<R: Rng + Send> TextProcessor for TextCbs<R> {
    fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        let result = self.parse(context.chat_index, budget, |processor| processor.process(input, context, budget));
        self.needs_locale_time |= matches!(&result, Err(StageError::Unsupported(name)) if name == "locale-format");
        result
    }

    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        let Effect::Message(edit) = effect else { return self.processor.apply(effect, budget) };
        // The scripts of a text replace the data of its message and make no other edit.
        let MessageEdit::SetData { index, data } = edit else { return Err(StageError::Unsupported("text-message".into())) };
        match window_at_index(*index, 0, self.history.rows.len()) {
            Some(index) => self.history.rows.set_data(index, data, budget),
            None => Ok(()),
        }
    }
}

/// The CBS of a trigger, which runs before another engine over the same records.
pub(super) struct TriggerText<'a, R>(pub(super) &'a mut TextCbs<R>);

impl<R: Rng + Send> TextProcessor for TriggerText<'_, R> {
    fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        self.0.process(input, context, budget)
    }

    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> { self.0.apply(effect, budget) }
}

impl<R: Rng + Send> ScopedTextProcessor for TriggerText<'_, R> {
    fn process_scoped(&mut self, input: &Text, context: &TextContext, scope: TextScope<'_>, budget: &Budget) -> Result<Text, StageError> {
        let TextScope { variables, trigger_id } = scope;
        self.0.parse(context.chat_index, budget, |processor| {
            processor.process_scoped(input, context, TextScope { variables: &mut *variables, trigger_id }, budget)
        })
    }
}

impl<R: Rng + Send> Calculator for TriggerText<'_, R> {
    fn calc_string(&self, expression: &[u16], budget: &Budget) -> Result<Option<Text>, StageError> {
        self.0.processor.calc_string(expression, budget)
    }
}

pub(super) fn writes(effects: &[Effect], budget: &Budget) -> Result<Vec<(WireText, Option<WireText>)>, StageError> {
    effects.iter().map(|effect| match effect {
        Effect::ChatVariable { name, value } => Ok((WireText::of(name), value.stored_text(budget)?.as_ref().map(WireText::of))),
        _ => Err(StageError::Invalid("text-effect".into())),
    }).collect()
}

/// The `time` of the message a text belongs to, as `new Date(message.time)` reads it.
pub(super) fn message_time(history: &History, index: i64, budget: &Budget) -> Result<Option<f64>, StageError> {
    let Some(index) = usize::try_from(index).ok().filter(|index| *index < history.len()) else { return Ok(None) };
    Ok(history.value(index, budget)?.get(b"time", budget)?.unwrap_or(&Value::Undefined).stored_number(budget)?)
}

pub(super) fn evaluate<R: Rng + Send>(store: &StoreAccess, request: &TextCbsRequest, rng: R, budget: &Budget)
    -> Result<TextCbsReply, DisplayReadError> {
    let records = TextRecords::read(store, &request.target, budget)?;
    records.settled(evaluate_texts(&records, request, rng, budget).map_err(Into::into))
}

fn evaluate_texts<R: Rng + Send>(records: &TextRecords, request: &TextCbsRequest, rng: R, budget: &Budget)
    -> Result<TextCbsReply, StageError> {
    let options = CbsOptions { consistent_char: request.consistent_char, tokenize_accurate: request.tokenize_accurate };
    let mut cbs = TextCbs::new(records, &request.host, options, Draws::new(rng, Vec::new()), budget)?;
    let mut texts = Vec::with_capacity(request.texts.len());
    let mut message_times = Vec::new();
    for (position, text) in request.texts.iter().enumerate() {
        if let Some(time) = &text.message_time { cbs.set_message_time(time); }
        match cbs.process(&text.text.text(budget)?, &text.context(budget)?, budget) {
            Ok(output) => {
                let (reads, untracked) = cbs.take_reads();
                texts.push(EvaluatedText { text: WireText::of(&output.text), writes: writes(&output.effects, budget)?, reads, untracked });
            }
            Err(StageError::Unsupported(name)) if name == "locale-format" && text.message_time.is_none() => {
                let Some(time) = message_time(cbs.history(), text.index(), budget)? else { return Err(StageError::Unsupported(name)) };
                message_times.push((position, time));
            }
            Err(error) => return Err(error),
        }
    }
    budget.check()?;
    Ok(if message_times.is_empty() { TextCbsReply::Texts { revision: records.revision(), texts } }
        else { TextCbsReply::MessageTimes { message_times } })
}
