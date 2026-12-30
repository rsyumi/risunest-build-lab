use super::{Budget, Cancellation, Effect, Evaluation, HostPort, HostReply, HostRequest, MessageEdit, PreparationSnapshot,
    PreparedVariablePlan, Response, StageError, Text, Value};
use super::super::{cbs, lua_admission::{edit_triggers, LuaRecords}, prepare, redraw::{RedrawSink, Redraws}, rng::RunEntropy};
use crate::native_script::lua_thread::RequestListenerNotice;
use risunest_cbs_experimental::cbs::processor::Source;
use risunest_ir::{stage::{LuaReply, LuaTrigger}, OwnedVec};
use risunest_prompt::response;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

/// Lua and its CBS processor share the same slot. Continue uses the original row and metadata.
pub(super) fn records(response: &Response, snapshot: &PreparationSnapshot, evaluation: &Evaluation, runtime: &RunEntropy,
    message_time: u64, budget: &Budget) -> Result<LuaRecords, StageError> {
    let mut base = cbs::snapshot(&evaluation.input, budget, snapshot.host.as_ref())?;
    let slot = if snapshot.mode.is_ordinary() {
        let slot = serde_json::json!({
            "role": "char", "data": "", "saying": snapshot.history.character["chaId"].as_str().unwrap_or_default(),
            "time": message_time, "chatId": response.message_id,
        });
        let Source::Database(database) = &mut base.source;
        let card = database.character.as_mut().ok_or_else(|| StageError::Invalid("lua-character".into()))?;
        if let Some(source) = &mut card.chat.history_source {
            let mut history = risunest_records::history::History::new(source.clone());
            history.append_row(prepare::ir_value(&slot, 2, budget)?, budget)?;
            *source = history.as_source(budget)?;
        }
        card.chat.messages.push(prepare::ir_value(&slot, 2, budget)?);
        Some(slot)
    } else { None };
    let seed = cbs::LuaSeed::new(base, &evaluation.modules, runtime.rng.clone(), runtime.clock.clone(), budget)?;
    LuaRecords::stream(snapshot, seed, slot, budget)
}

fn edit_input<'a>(request: &'a HostRequest, snapshot: &PreparationSnapshot) -> Result<(usize, &'a Text), StageError> {
    let invalid = || StageError::Invalid("stream-lua-input".into());
    let position = snapshot.history.total().checked_sub(usize::from(snapshot.mode.is_continue())).ok_or_else(invalid)?;
    match request {
        HostRequest::Lua { trigger: LuaTrigger::Edit { index: Some(index) }, payload: Value::Text(input), .. }
            if *index == position as i64 => Ok((position, input)),
        _ => Err(invalid()),
    }
}

fn show_previous(request: &mut HostRequest, index: usize, previous: &str, budget: &Budget) -> Result<(), StageError> {
    let HostRequest::Lua { view, .. } = request else { return Err(StageError::Invalid("stream-lua-input".into())) };
    view.effects.push(Effect::Message(MessageEdit::SetData {
        index: index as f64, data: Value::Text(Text::from_str(previous, budget)?),
    }));
    Ok(())
}

struct Pass {
    index: usize,
    input: Text,
    reply: LuaReply,
    notices: Vec<RequestListenerNotice>,
    redraws: Redraws,
}

pub(super) struct Preview {
    response: Arc<Response>,
    snapshot: PreparationSnapshot,
    records: LuaRecords,
    modules: OwnedVec<(Text, bool)>,
    port: Option<Arc<HostPort>>,
    cancel: Cancellation,
    committed: BTreeMap<String, Effect>,
    last: Option<Pass>,
}

impl Preview {
    pub(super) fn new(response: Arc<Response>, snapshot: PreparationSnapshot, evaluation: Evaluation, runtime: &RunEntropy,
        message_time: u64, port: Option<Arc<HostPort>>, cancel: Cancellation, budget: &Budget) -> Result<Self, StageError> {
        let records = records(&response, &snapshot, &evaluation, runtime, message_time, budget)?;
        Ok(Self { response, snapshot, records, modules: evaluation.module_lua, port, cancel, committed: BTreeMap::new(), last: None })
    }

    // A repeated EOF must not publish an earlier Lua value over a later plugin or tool write.
    fn supersede<T>(&mut self, changes: &BTreeMap<String, T>) {
        if let Some(pass) = &mut self.last {
            pass.reply.effects.retain(|effect| !matches!(effect, Effect::ChatVariable { name, .. }
                if changes.contains_key(&format!("${}", super::preparation_effects::saved_text(name)))));
        }
    }

    pub(super) fn acknowledge(&mut self, changes: BTreeMap<String, Effect>) {
        if changes.is_empty() { return; }
        self.supersede(&changes);
        self.committed.extend(changes);
    }

    pub(super) fn answer(&mut self, mut request: HostRequest, previous: &str, budget: &Budget)
        -> Result<(HostReply, &[Effect]), StageError> {
        self.last = None;
        let (index, input) = edit_input(&request, &self.snapshot)?;
        let input = input.copy(budget)?;
        if let HostRequest::Lua { view, .. } = &mut request {
            for effect in self.committed.values() { view.effects.push(effect.copy(budget)?); }
        }
        show_previous(&mut request, index, previous, budget)?;
        let notices = Arc::new(Mutex::new(Vec::new()));
        let raised = notices.clone();
        let redraws = Arc::new(Mutex::new(Redraws::default()));
        let asked = redraws.clone();
        let redraw: RedrawSink = Arc::new(move |row| asked.lock().unwrap_or_else(PoisonError::into_inner).push(row));
        let (reply, _) = self.response.answer_lua(request, &self.snapshot, &mut self.records, self.modules.as_slice(), budget,
            Some(Arc::new(move |notice| raised.lock().unwrap_or_else(PoisonError::into_inner).push(notice))), Some(&redraw), Some((self.port.as_deref(), &self.cancel)), None)?;
        let HostReply::Lua(mut reply) = reply else { return Ok((reply, &[])) };
        let history = &self.snapshot.history;
        reply.effects = response::normalize_edits(std::mem::take(&mut reply.effects), history.visibility_floor(), index + 1 - history.visibility_floor())?;
        // The preview shares edits with this pass's CBS, without giving the runner durable writes.
        let value = risunest_ir::chat::copy_value(&reply.value, 0, budget)?;
        // Writes of a preview are stored only by the last pass, whose redraws follow them.
        let redraws = std::mem::take(&mut *redraws.lock().unwrap_or_else(PoisonError::into_inner));
        let notices = std::mem::take(&mut *notices.lock().unwrap_or_else(PoisonError::into_inner));
        let pass = self.last.insert(Pass { index, input, reply, notices, redraws });
        Ok((HostReply::Value(value), &pass.reply.effects))
    }

    pub(super) fn into_replay(mut self, graph: Option<&PreparedVariablePlan>) -> Option<Replay> {
        // A rejected follow-up can close before the stream publishes a tool marker.
        if let Some(graph) = graph { self.supersede(&graph.original); }
        let pass = self.last?;
        let continued = continued_id(&self.snapshot).map(str::to_owned);
        let history = self.snapshot.history;
        Some(Replay { pass, floor: history.visibility_floor(), continued,
            card: edit_triggers(&history.character), modules: self.modules })
    }
}

/// Only a transport-confirmed repeat at EOF can consume the last pass. A new update with equal text
/// still runs normally. Keep the script input and sources, never the preview's history or host.
pub(in crate::native_generation) struct Replay {
    pass: Pass,
    floor: usize,
    continued: Option<String>,
    card: Vec<String>,
    modules: OwnedVec<(Text, bool)>,
}

fn continued_id(snapshot: &PreparationSnapshot) -> Option<&str> {
    snapshot.history.messages.last().filter(|_| snapshot.mode.is_continue()).and_then(|row| row["chatId"].as_str())
}

pub(super) fn terminal(response: &Response, mut request: HostRequest, snapshot: &PreparationSnapshot, records: &mut LuaRecords,
    modules: &[(Text, bool)], previous: &str, replay: Option<Replay>, budget: &Budget, plugins: Option<(Option<&HostPort>, &Cancellation)>)
    -> Result<HostReply, StageError> {
    let history = &snapshot.history;
    let (index, input) = edit_input(&request, snapshot)?;
    if let Some(saved) = replay.filter(|saved| saved.floor == history.visibility_floor() && saved.pass.index == index
        && saved.continued.as_deref() == continued_id(snapshot)
        && saved.pass.input == *input && saved.modules.as_slice() == modules && saved.card == edit_triggers(&history.character)) {
        if let Some(send) = &response.output_listener_notice { for notice in saved.pass.notices { send(notice); } }
        if let Some(redraw) = &response.redraw { for row in saved.pass.redraws.rows { redraw(row); } }
        return Ok(HostReply::Lua(saved.pass.reply));
    }
    show_previous(&mut request, index, previous, budget)?;
    response.answer_lua(request, snapshot, records, modules, budget, response.output_listener_notice.clone(), response.redraw.as_ref(), plugins, None)
        .map(|(reply, _)| reply)
}
