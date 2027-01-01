use super::ollama_decode::Cancellation;
use crate::persistent_store::generation::GenerationScriptVariables;
use risunest_ir::{json, stage::PageCall, Budget, Charge, Error, OwnedVec, Text, Value};
use risunest_sync_wire::stamp::DecimalU64;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{fmt, sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, MutexGuard, PoisonError}, time::Duration};
use tokio::{sync::{oneshot, Notify, OwnedMutexGuard}, time::{timeout_at, Instant}};
use uuid::Uuid;
use super::prepare;

mod calls;

pub(crate) use calls::*;

const MAX_PART_UNITS: usize = 262_144;
const MAX_ANSWER_BYTES: usize = 16 * 1024 * 1024;
/// The largest request, preview or image that passes between the core and the page, which holds it as JSON text.
pub(super) const MAX_PAGE_BYTES: usize = 64 * 1024 * 1024;
// Keep retired document identities until settlement so none can take a later call on this ticket.
const MAX_CONSUMERS: usize = 64;
// The longest wait of one exchange or status read. A longer gap between two of them was a frozen or busy page.
const PAGE_WAIT: Duration = Duration::from_millis(super::commands::MAX_STATUS_WAIT_MS);
// How long a page may run without an exchange while a step waits for it. A live page polls at least every `PAGE_WAIT`.
const PAGE_SILENCE: Duration = PAGE_WAIT.saturating_mul(3);
// Questions the page keeps open at once. It shows only the latest.
const MAX_DIALOGS: usize = 32;

struct Call {
    id: DecimalU64,
    payload: Arc<WireCall>,
    budget: Budget,
    cancel: Cancellation,
    reply: oneshot::Sender<Result<AnswerParts, HostAnswer>>,
    opened: Option<oneshot::Sender<()>>,
    // Only a delivered call can have an answer in progress.
    parts: Option<AnswerParts>,
    answer_limit: usize,
    // Another document cannot take a page call pending on the original document.
    bound: bool,
    inlay_ack: bool,
    // An image that a reply brought. It waits for the open call, and the next call waits for it.
    image: bool,
    provider: bool,
    main_request: bool,
    variables: Option<ScriptVariables>,
}

impl Call {
    fn held_for_patch(&self, holding: u64) -> bool {
        self.id.0 == holding && !self.cancel.is_cancelled() && !self.reply.is_closed()
            && self.parts.as_ref().is_some_and(|parts| parts.next == 0)
    }
}

// A provider waits for credit between complete JSON units.
struct Paused {
    call: Call,
    next: oneshot::Receiver<Result<AnswerParts, HostAnswer>>,
}

#[derive(Default)]
struct State {
    paused: Option<Paused>,
    // A preview can ask one Lua question or invoke a plugin while the provider's stream is open.
    stream: Option<DecimalU64>,
    // That stream has ended. The page's observer of the provider still serves the preview that runs.
    stream_ended: bool,
    script: Option<Call>,
    consumer: Option<Uuid>,
    retired: Vec<Uuid>,
    call: Option<Call>,
    // Lua can launch a question and keep running. Only the original document can finish its answer.
    dialogs: Vec<Call>,
    last_id: u64,
    answered: Option<(DecimalU64, u64)>,
    detached_embedding: Option<DecimalU64>,
    cancelled: Option<DecimalU64>,
    pending_inlay: Option<i64>,
    prepared_inlays: Vec<String>,
    closed: bool,
    // The page was last heard at `seen`. It has run for `quiet` since its last exchange or the last offer.
    seen: Option<Instant>,
    quiet: Duration,
}

impl State {
    /// The provider stream whose observer serves the scripts.
    fn stream(&self) -> Option<DecimalU64> { self.stream.filter(|_| !self.stream_ended || self.script.is_some()) }

    fn heard(&mut self) {
        self.seen = Some(Instant::now());
        self.quiet = Duration::ZERO;
    }

    fn accepts(&mut self, consumer: Uuid, changed: &Notify) -> Result<bool, ConsumerLimit> {
        if self.consumer == Some(consumer) { return Ok(true); }
        if self.closed || self.retired.contains(&consumer) { return Ok(false); }
        if let Some(previous) = self.consumer {
            if self.retired.len() == MAX_CONSUMERS - 1 { return Err(ConsumerLimit); }
            self.retired.push(previous);
            // Reading a proof and adopting its revision can safely restart on the new page.
            if let Some(call) = self.call.as_mut().filter(|call| call.inlay_ack) { call.parts = None; }
            if self.paused.take().is_some() || self.call.as_ref().is_some_and(|call| call.parts.is_some() || call.bound) {
                self.call = None; // The old document received or owns the call. Dropping the sender reports Lost.
            }
            self.stream = None;
            self.script = None;
            self.dialogs.clear();
            self.answered = None;
            self.detached_embedding = None;
            self.cancelled = None;
            changed.notify_waiters();
        }
        self.consumer = Some(consumer);
        Ok(true)
    }

    fn cancel(&mut self, id: DecimalU64, changed: &Notify) {
        if (self.stream == Some(id) && !self.stream_ended) || self.script.as_ref().is_some_and(|call| call.id == id) {
            self.script = None;
            self.stream = None;
            self.paused = None;
        } else if self.call.as_ref().is_none_or(|call| call.id != id) {
            return;
        }
        self.call = None;
        self.cancelled = Some(id);
        changed.notify_waiters();
    }

    fn observe_cancellation(&mut self, changed: &Notify) {
        if let Some(id) = self.paused.as_ref().map(|paused| &paused.call).or(self.call.as_ref()).or(self.script.as_ref())
            .filter(|call| call.cancel.is_cancelled()).map(|call| call.id) {
            self.cancel(id, changed);
        }
    }

    fn apply(&mut self, part: HostAnswerPart, holding: &mut Option<DecimalU64>) -> Option<HostExchange> {
        let nested = self.script.as_ref().is_some_and(|call| call.id == part.id);
        let slot = if nested { &mut self.script } else { &mut self.call };
        if part.abandoned {
            if slot.as_ref().is_some_and(|call| call.id == part.id && call.opened.is_some()) {
                *slot = None;
            }
            self.dialogs.retain(|call| call.id != part.id);
            return Some(HostExchange::Idle);
        }
        if part.opened {
            if part.last && part.index == 0 && !part.chunk && slot.as_ref().is_some_and(|call|
                call.id == part.id && call.opened.is_some() && call.parts.is_some()) {
                let mut call = slot.take().unwrap();
                if call.opened.take().unwrap().send(()).is_ok() { self.dialogs.push(call); }
            }
            return Some(HostExchange::Idle);
        }
        if let Some(index) = self.dialogs.iter().position(|call| call.id == part.id) {
            let call = &mut self.dialogs[index];
            let parts = call.parts.as_mut().unwrap();
            if part.index < parts.next { return Some(HostExchange::More); }
            let result = if part.chunk { Err(HostAnswer::Invalid) } else { parts.push(&part, &call.budget, call.answer_limit) };
            if result.is_ok() && !part.last { return Some(HostExchange::More); }
            let mut call = self.dialogs.swap_remove(index);
            let _ = call.reply.send(result.map(|()| call.parts.take().unwrap()));
            return Some(HostExchange::Idle);
        }
        // Accept either the discarded inference's late reply or the observer's empty acknowledgement.
        if self.detached_embedding == Some(part.id) && *holding == Some(part.id) {
            if !part.last { return Some(HostExchange::More); }
            self.detached_embedding = None;
            self.answered = Some((part.id, part.index));
        }
        if let Some(call) = slot.as_mut().filter(|call| call.id == part.id) {
            if let Some(parts) = call.parts.as_mut() {
                if part.index < parts.next { return Some(HostExchange::More); }
                let received = if part.chunk && !call.provider { Err(HostAnswer::Invalid) }
                    else { parts.push(&part, &call.budget, call.answer_limit) };
                if received.is_ok() && part.last && part.chunk {
                    let next_index = parts.next;
                    parts.chunk = true;
                    (self.stream, self.stream_ended) = (Some(part.id), false);
                    let mut provider = slot.take().expect("delivered provider");
                    let (reply, next) = oneshot::channel();
                    let sender = std::mem::replace(&mut provider.reply, reply);
                    let unit = provider.parts.replace(AnswerParts { next: next_index, ..Default::default() }).unwrap();
                    self.paused = Some(Paused { call: provider, next });
                    let _ = sender.send(Ok(unit));
                    return None;
                }
                if received.is_ok() && !part.last { return Some(HostExchange::More); }
                if let Some(mut call) = slot.take() {
                    let _ = call.reply.send(received.map(|()| call.parts.take().unwrap_or_default()));
                }
                if part.last && !nested { self.answered = Some((part.id, part.index)); }
            }
        }
        // If a reply to the previous final part was lost, it could have carried the next call.
        if part.last && self.answered == Some((part.id, part.index)) && *holding == Some(part.id) { *holding = None; }
        None
    }

    fn deliver(&mut self, holding: Option<DecimalU64>) -> Option<HostExchange> {
        let call = match holding {
            None if self.stream().is_none() => self.call.as_mut()?,
            Some(id) if self.stream() == Some(id) => self.script.as_mut()?,
            _ => return None,
        };
        call.parts.get_or_insert_with(AnswerParts::default);
        Some(HostExchange::Call { id: call.id, call: call.payload.clone() })
    }
}

#[derive(Debug)]
pub(crate) struct ConsumerLimit;

#[derive(Clone, Default)]
pub(crate) struct HostPort {
    mcp: bool,
    state: Arc<Mutex<State>>,
    changed: Arc<Notify>,
    preparing: bool,
    follow_up: bool,
    main_request: bool,
    renderer_reset: Option<Arc<AtomicBool>>,
    /// The page serves one call at a time, so the calls of requests that are open together take turns.
    turns: Option<Arc<tokio::sync::Mutex<()>>>,
    #[cfg(test)]
    page_bytes: Option<usize>,
}

pub(super) struct DialogReply<'a> {
    port: &'a HostPort,
    budget: &'a Budget,
    id: DecimalU64,
    answer: oneshot::Receiver<Result<AnswerParts, HostAnswer>>,
}

impl DialogReply<'_> {
    pub(super) fn try_answer(&mut self) -> Option<HostAnswer> {
        Some(match self.answer.try_recv() {
            Ok(Ok(parts)) => match parts.decode(self.budget) { Ok(answer) | Err(answer) => answer },
            Ok(Err(error)) => error,
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(oneshot::error::TryRecvError::Closed) => HostAnswer::Lost,
        })
    }
}

impl Drop for DialogReply<'_> {
    fn drop(&mut self) {
        self.port.state().dialogs.retain(|call| call.id != self.id);
    }
}

impl HostPort {
    #[cfg(test)]
    pub(super) fn with_page_bytes(bytes: usize) -> Self { Self { page_bytes: Some(bytes), ..Self::default() } }

    /// The size of the largest call, and of the answer to one that can change a request.
    pub(super) fn page_bytes(&self) -> usize {
        #[cfg(test)]
        if let Some(bytes) = self.page_bytes { return bytes; }
        MAX_PAGE_BYTES
    }

    /// Start images, trigger requests and summary callbacks run before the page can adopt a dispatch. The requests of
    /// output scripts keep their own mark.
    pub(super) fn preparing(&self) -> Self {
        Self { preparing: !self.follow_up, ..self.clone() }
    }

    /// The emotion, image and IGP requests follow a stored reply. They stay with the document that sent it.
    pub(super) fn follow_up(&self) -> Self {
        Self { follow_up: true, preparing: false, main_request: false, ..self.clone() }
    }

    /// For requests that are open at the same time: a call waits until the page has answered the others.
    pub(super) fn taking_turns(&self) -> Self { Self { turns: Some(Arc::default()), ..self.clone() } }

    async fn turn(&self, cancel: &Cancellation) -> Result<Option<OwnedMutexGuard<()>>, HostAnswer> {
        let Some(turns) = &self.turns else { return Ok(None) };
        tokio::select! { biased;
            _ = cancel.cancelled() => Err(HostAnswer::Cancelled),
            turn = turns.clone().lock_owned() => Ok(Some(turn)),
        }
    }

    /// Several requests of a script can be open at once, and an image comes with the reply of any of them.
    async fn image_turn(&self, image: bool, cancel: &Cancellation) -> Result<(), HostAnswer> {
        loop {
            let ready = self.changed.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            {
                let state = self.state();
                let waits = state.call.as_ref().is_some_and(|open| image || open.image) || image && state.stream().is_some();
                if state.closed || !waits { return Ok(()); }
            }
            tokio::select! { biased;
                _ = cancel.cancelled() => return Err(HostAnswer::Cancelled),
                _ = ready => (),
            }
        }
    }

    // Preview and nested requests can use the same replacers and mode as the issued request.
    pub(super) fn main_request(&self) -> Self {
        Self { main_request: true, ..self.clone() }
    }

    pub(super) fn authorizes_request_patch(&self, consumer: Uuid, holding: u64) -> bool {
        let state = self.state();
        !state.closed && !self.document_lost() && state.consumer == Some(consumer)
            && state.call.as_ref().is_some_and(|call| call.main_request && call.held_for_patch(holding))
    }

    pub(super) fn script_variables(&self, consumer: Uuid, holding: u64) -> Option<ScriptVariables> {
        let state = self.state();
        if state.closed || self.document_lost() || state.consumer != Some(consumer) { return None; }
        // A provider can still hold its own ID while the preview callback runs.
        let call = state.script.as_ref().or(state.call.as_ref())?;
        if !call.held_for_patch(holding) { return None; }
        call.variables.clone()
    }

    pub(super) fn for_page(renderer_reset: Arc<AtomicBool>) -> Self {
        Self { renderer_reset: Some(renderer_reset), ..Self::default() }
    }

    pub(super) fn with_mcp(self) -> Self { Self { mcp: true, ..self } }

    fn document_lost(&self) -> bool {
        self.renderer_reset.as_ref().is_some_and(|reset| reset.load(Ordering::Acquire))
    }

    pub(super) fn page_available(&self) -> bool {
        !self.document_lost() && !self.state().closed
    }

    /// The old page cannot finish its dialogs or images. Native and plugin provider
    /// work continues through the usual document handoff, even without an immediate reader.
    pub(super) fn observe_document(&self) {
        if !self.document_lost() { return; }
        let mut state = self.state();
        if state.call.take_if(|call| call.bound).is_some() { self.changed.notify_waiters(); }
        if state.script.as_ref().is_some_and(|call| call.bound) { state.script = None; }
        state.dialogs.clear();
    }

    fn state(&self) -> MutexGuard<'_, State> { self.state.lock().unwrap_or_else(PoisonError::into_inner) }

    pub(super) fn prepared_inlays(&self) -> Vec<String> {
        self.state().prepared_inlays.clone()
    }

    pub(super) fn take_prepared_inlays(&self) -> Vec<String> {
        std::mem::take(&mut self.state().prepared_inlays)
    }

    pub(super) fn inlay_published(&self, revision: i64) { self.state().pending_inlay = Some(revision); }

    // The owner serializes image writes and callbacks. A plain reply needs no page until terminal adoption.
    async fn acknowledge_inlays(&self, bound: bool, cancel: &Cancellation, budget: &Budget) -> Result<(), HostAnswer> {
        loop {
            let pending = self.state().pending_inlay;
            let Some(revision) = pending else { return Ok(()) };
            let call = HostCall::InlayPublished { bound };
            match self.call_limited(call, cancel, budget, self.page_bytes(), None).await {
                HostAnswer::Unchanged => {
                    let mut state = self.state();
                    if state.pending_inlay == Some(revision) { state.pending_inlay = None; return Ok(()); }
                }
                HostAnswer::Cancelled => return Err(HostAnswer::Cancelled),
                _ => return Err(HostAnswer::Lost),
            }
        }
    }

    pub(crate) async fn call(&self, call: HostCall, cancel: &Cancellation, budget: &Budget) -> HostAnswer {
        if let Err(error) = self.acknowledge_inlays(call.bound(), cancel, budget).await { return error; }
        // Start and edit listeners can pass markers to later handlers through variables.
        let preparing_image = self.preparing && matches!(call, HostCall::Image { .. });
        let avatar = matches!(call, HostCall::LuaAvatar { .. });
        let answer = self.call_limited(call, cancel, budget, self.page_bytes(), None).await;
        if let HostAnswer::Value(Value::Text(text)) = &answer {
            if preparing_image {
                if let Some(key) = image_key(text) { self.state().prepared_inlays.push(key.to_owned()); }
            } else if avatar && text.len_units() != 0 {
                let Some(key) = text.as_unicode().and_then(|s| s.strip_prefix("{{inlayed::")?.strip_suffix("}}"))
                    .filter(|key| !key.is_empty()) else { return HostAnswer::Invalid; };
                let mut state = self.state();
                if !state.prepared_inlays.iter().any(|id| id == key) { state.prepared_inlays.push(key.to_owned()); }
            }
        }
        answer
    }

    pub(super) async fn call_script(&self, call: HostCall, cancel: &Cancellation, budget: &Budget,
        progress: ScriptProgress<'_>) -> HostAnswer {
        if let Err(error) = self.acknowledge_inlays(call.bound(), cancel, budget).await { return error; }
        self.call_limited(call, cancel, budget, self.page_bytes(), Some(progress)).await
    }

    async fn call_limited(&self, call: HostCall, cancel: &Cancellation, budget: &Budget, limit: usize,
        progress: Option<ScriptProgress<'_>>) -> HostAnswer {
        if cancel.is_cancelled() { return HostAnswer::Cancelled; }
        let _turn = match self.turn(cancel).await { Ok(turn) => turn, Err(error) => return error };
        if let Err(error) = self.image_turn(matches!(call, HostCall::StoreInlay { .. }), cancel).await { return error; }
        let embedding = matches!(call, HostCall::Embed { .. });
        let (id, mut answer) = match self.offer(call, cancel, budget, limit, None, progress) {
            Ok(offer) => offer,
            Err(error) => return error,
        };
        // A Lua promise can be dropped during inference. The page may finish later, but
        // its reply cannot claim a following search's slot or stop the embedding host.
        struct PendingEmbedding<'a>(&'a HostPort, DecimalU64);
        impl Drop for PendingEmbedding<'_> {
            fn drop(&mut self) {
                let mut state = self.0.state();
                if let Some(call) = state.call.as_ref().filter(|call| call.id == self.1) {
                    if call.cancel.is_cancelled() || matches!(call.budget.check(), Err(Error::Cancelled)) {
                        state.cancel(self.1, &self.0.changed);
                        return;
                    }
                    if state.call.take().is_some_and(|call| call.parts.is_some()) {
                        state.detached_embedding = Some(self.1);
                    }
                    self.0.changed.notify_waiters();
                }
            }
        }
        let _pending = embedding.then(|| PendingEmbedding(self, id));
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                self.state().cancel(id, &self.changed);
                HostAnswer::Cancelled
            }
            received = &mut answer => {
                match received {
                    Ok(Ok(parts)) => match parts.decode(budget) { Ok(answer) | Err(answer) => answer },
                    Ok(Err(error)) => error,
                    Err(_) => HostAnswer::Lost,
                }
            }
        }
    }

    /// Wait only for enqueue. The Lua handler can await this answer later or leave it with the page.
    pub(super) async fn open_dialog<'a>(&'a self, call: PageCall, cancel: &Cancellation, budget: &'a Budget)
        -> Result<DialogReply<'a>, HostAnswer> {
        if cancel.is_cancelled() { return Err(HostAnswer::Cancelled); }
        self.acknowledge_inlays(true, cancel, budget).await?;
        self.image_turn(false, cancel).await?;
        let (opened, ready) = oneshot::channel();
        let (id, answer) = self.offer(HostCall::Dialog(call), cancel, budget, self.page_bytes(), Some(opened), None)?;
        tokio::select! { biased;
            _ = cancel.cancelled() => {
                let mut state = self.state();
                state.cancel(id, &self.changed);
                state.dialogs.retain(|call| call.id != id);
                Err(HostAnswer::Cancelled)
            }
            result = ready => result.map(|()| DialogReply { port: self, budget, id, answer }).map_err(|_| HostAnswer::Lost),
        }
    }

    pub(super) fn provider<'a>(&'a self, name: Text, argument: Value, read_stream: bool, generation_id: Option<Text>, cancel: &'a Cancellation,
        budget: &'a Budget) -> Result<ProviderReply<'a>, HostAnswer> {
        if cancel.is_cancelled() { return Err(HostAnswer::Cancelled); }
        let call = HostCall::Provider { name, argument, collect_stream: (self.preparing || self.follow_up) && read_stream, generation_id };
        let (id, first) = self.offer(call, cancel, budget, self.page_bytes(), None, None)?;
        Ok(ProviderReply { port: self, id, first: Some(first), cancel, budget, _turn: None })
    }

    /// [`Self::provider`] once the page has answered the calls of the other open requests, which then wait for this reply.
    pub(super) async fn provider_in_turn<'a>(&'a self, name: Text, argument: Value, read_stream: bool, generation_id: Option<Text>,
        cancel: &'a Cancellation, budget: &'a Budget) -> Result<ProviderReply<'a>, HostAnswer> {
        let turn = self.turn(cancel).await?;
        self.image_turn(false, cancel).await?;
        let mut reply = self.provider(name, argument, read_stream, generation_id, cancel, budget)?;
        reply._turn = turn;
        Ok(reply)
    }

    /// The page has just asked for the reply's status, so it runs. A step of the page can take any time, also while a
    /// phone freezes the page or a model keeps its thread. A page that runs without serving its port has lost it.
    pub(super) fn page_runs(&self) {
        let mut state = self.state();
        let now = Instant::now();
        let gap = state.seen.replace(now).map_or(Duration::ZERO, |seen| (now - seen).min(PAGE_WAIT));
        if state.call.is_none() && state.script.is_none() && state.dialogs.is_empty() { return; }
        state.quiet += gap;
        if state.quiet < PAGE_SILENCE { return; }
        drop(state);
        self.close();
    }

    fn wire_call(&self, call: HostCall, budget: &Budget, limit: usize, main_request: bool, deferred: bool,
        progress: Option<ScriptProgress<'_>>) -> Result<(WireCall, Option<ScriptVariables>), HostAnswer> {
        let mut variables = None;
        let mut finish_on_stop = false;
        let mut display = None;
        let mut default = None;
        let mut payload = Value::Object(OwnedVec::new(budget)?);
        let request = matches!(call, HostCall::ReplacerBefore { .. } | HostCall::Provider { .. } | HostCall::BodyIntercepter { .. }
            | HostCall::ToolRoundIntercepter { .. });
        let too_large = || if request { HostAnswer::RequestLimit } else { HostAnswer::Limit };
        let (kind, label, selection, name, value) = match call {
            HostCall::PreviewBody { body, process_emotions } => {
                // Bound the original preview string, before the exchange escapes it for the page.
                if body.len() > limit { return Err(HostAnswer::Limit); }
                return Ok((WireCall::PreviewBody { kind: "previewBody", body, process_emotions }, None));
            }
            HostCall::Mcp { entry, action, in_round } => {
                if !self.mcp { return Err(HostAnswer::Invalid); }
                finish_on_stop = in_round && !matches!(action, McpAction::Call { .. });
                let action = match action {
                    McpAction::Initialize => "initialize",
                    McpAction::List => "list",
                    McpAction::Call { name, arguments } => {
                        payload.define(Text::from_str("name", budget)?, Value::Text(name), budget)?;
                        payload.define(Text::from_str("arguments", budget)?, arguments, budget)?;
                        "call"
                    }
                };
                ("mcp", "entry", entry, "action", Value::Text(Text::from_str(action, budget)?))
            }
            HostCall::IgpPrimary { message_id, output_hash } => ("igpPrimary", "messageId", message_id, "outputHash", Value::Text(output_hash)),
            HostCall::ReplacerBefore { mode, messages } => ("replacerBeforeRequest", "mode", mode, "messages", messages),
            HostCall::ReplacerAfter { mode, text } => ("replacerAfterRequest", "mode", mode, "text", Value::Text(text)),
            HostCall::Embed { model, texts, phase } => {
                let mut inputs = OwnedVec::new(budget)?;
                for text in texts { inputs.push(Value::Text(text))?; }
                finish_on_stop = match phase { EmbeddingPhase::Preparation { finish_on_stop } => finish_on_stop, EmbeddingPhase::Tool => true };
                ("embed", "model", model, "texts", Value::Array(inputs))
            }
            HostCall::Script { mode, text } => {
                let progress = progress.unwrap_or_default();
                if let Some((row, previous)) = progress.transient {
                    if !self.preparing && mode.equals_ascii(b"editoutput") { variables = progress.variables; }
                    let mut transient = Value::Object(OwnedVec::new(budget)?);
                    transient.define(Text::from_str("index", budget)?, Value::Number(row.index as f64), budget)?;
                    transient.define(Text::from_str("chatId", budget)?, Value::Text(row.chat_id.copy(budget)?), budget)?;
                    transient.define(Text::from_str("saying", budget)?, Value::Text(row.saying.copy(budget)?), budget)?;
                    transient.define(Text::from_str("time", budget)?, Value::Number(row.time as f64), budget)?;
                    transient.define(Text::from_str("data", budget)?, Value::Text(Text::from_str(previous, budget)?), budget)?;
                    if row.replace_tail {
                        transient.define(Text::from_str("replaceTail", budget)?, Value::Bool(true), budget)?;
                    }
                    payload.define(Text::from_str("transient", budget)?, transient, budget)?;
                }
                if progress.listener_committed {
                    payload.define(Text::from_str("listenerCommitted", budget)?, Value::Bool(true), budget)?;
                }
                if let Some(choice) = progress.processed_choice {
                    payload.define(Text::from_str("processedChoice", budget)?, Value::Text(Text::from_str(choice, budget)?), budget)?;
                }
                ("script", "mode", mode, "text", Value::Text(text))
            }
            HostCall::LocalSummary(text) => {
                finish_on_stop = true;
                ("localSummary", "text", text, "", Value::Undefined)
            }
            HostCall::LocalChat { model, messages } => ("localSummary", "model", model, "messages", messages),
            HostCall::Provider { name, argument, collect_stream, generation_id } => {
                if collect_stream { payload.define(Text::from_str("collectStream", budget)?, Value::Bool(true), budget)?; }
                if let Some(id) = generation_id { payload.define(Text::from_str("generationId", budget)?, Value::Text(id), budget)?; }
                ("provider", "name", name, "argument", argument)
            }
            HostCall::BodyIntercepter { label, body } => ("bodyIntercepter", "label", label, "body", body),
            HostCall::ToolRoundIntercepter { label, body } => ("toolRoundIntercepter", "label", label, "body", body),
            HostCall::InlayPublished { .. } => ("inlayPublished", "", Text::from_str("", budget)?, "", Value::Undefined),
            HostCall::InlayImage(key) => ("inlayImage", "key", key, "", Value::Undefined),
            HostCall::InlayCaption(key) => ("inlayCaption", "key", key, "", Value::Undefined),
            HostCall::AssetImage(path) => ("assetImage", "path", path, "", Value::Undefined),
            HostCall::StoreInlay { key, data } => ("storeInlay", "key", key, "data", Value::Text(data)),
            HostCall::LuaAvatar { persona, character_id } => {
                let avatar = Text::from_str(if persona { "persona" } else { "character" }, budget)?;
                ("luaAvatar", "avatar", avatar, "characterId", Value::Text(character_id))
            }
            HostCall::Image { prompt, negative, orientation, options, v2, character } => {
                payload.define(Text::from_str("character", budget)?, character, budget)?;
                payload.define(Text::from_str("v2", budget)?, Value::Bool(v2), budget)?;
                if let Some(value) = orientation { payload.define(Text::from_str("orientation", budget)?, Value::Text(value), budget)?; }
                if let Some(value) = options { payload.define(Text::from_str("options", budget)?, value, budget)?; }
                ("image", "prompt", prompt, "negative", Value::Text(negative))
            }
            HostCall::Dialog(call) => {
                let alert = Text::from_str(dialog_type(&call).ok_or(HostAnswer::Invalid)?, budget)?;
                let message = match call {
                    PageCall::Normal(message) | PageCall::Error(message) | PageCall::Confirm(message) => message,
                    PageCall::Input { message, default: shown } => { default = shown; message }
                    PageCall::Select { options, display: shown } => {
                        let mut items = OwnedVec::new(budget)?;
                        for option in options { items.push(option)?; }
                        display = Some(shown); // An undefined display is left out, as `JSON.stringify` leaves it.
                        Value::Array(items)
                    }
                    PageCall::Speak(text) => Value::Text(text),
                    _ => return Err(HostAnswer::Invalid),
                };
                ("dialog", "type", alert, "msg", message)
            }
        };
        payload.define(Text::from_str("kind", budget)?, Value::Text(Text::from_str(kind, budget)?), budget)?;
        if !label.is_empty() { payload.define(Text::from_str(label, budget)?, Value::Text(selection), budget)?; }
        if !name.is_empty() { payload.define(Text::from_str(name, budget)?, value, budget)?; }
        if let Some(display) = display { payload.define(Text::from_str("display", budget)?, display, budget)?; }
        if let Some(default) = default { payload.define(Text::from_str("default", budget)?, default, budget)?; }
        if self.preparing && kind != "dialog" { payload.define(Text::from_str("preparing", budget)?, Value::Bool(true), budget)?; }
        if self.follow_up { payload.define(Text::from_str("followUp", budget)?, Value::Bool(true), budget)?; }
        if main_request { payload.define(Text::from_str("mainRequest", budget)?, Value::Bool(true), budget)?; }
        if deferred { payload.define(Text::from_str("deferred", budget)?, Value::Bool(true), budget)?; }
        if finish_on_stop { payload.define(Text::from_str("finishOnStop", budget)?, Value::Bool(true), budget)?; }
        let payload = match json::stringify(&payload, budget) {
            Err(Error::Limit(_)) => return Err(too_large()),
            payload => payload?.ok_or(HostAnswer::Invalid)?,
        };
        if payload.as_unicode().is_none_or(|json| json.len() > limit) { return Err(too_large()); }
        Ok((WireCall::Json(payload), variables))
    }

    fn offer(&self, call: HostCall, cancel: &Cancellation, budget: &Budget, limit: usize, opened: Option<oneshot::Sender<()>>,
        progress: Option<ScriptProgress<'_>>)
        -> Result<(DecimalU64, oneshot::Receiver<Result<AnswerParts, HostAnswer>>), HostAnswer> {
        let answer_limit = if matches!(call, HostCall::ReplacerBefore { .. } | HostCall::BodyIntercepter { .. } |
            HostCall::ToolRoundIntercepter { .. } | HostCall::InlayImage(_) | HostCall::AssetImage(_)) { limit } else { MAX_ANSWER_BYTES };
        let mcp = matches!(call, HostCall::Mcp { .. });
        let nested = self.preparing || self.follow_up;
        let bound = nested || call.bound();
        let provider = matches!(call, HostCall::Provider { .. });
        let inlay_ack = matches!(call, HostCall::InlayPublished { .. });
        let image = matches!(call, HostCall::StoreInlay { .. });
        let script = matches!(call, HostCall::Script { .. } | HostCall::Dialog(_) | HostCall::LuaAvatar { .. });
        let main_request = self.main_request && !self.preparing && matches!(&call,
            HostCall::ReplacerBefore { mode, .. } | HostCall::ReplacerAfter { mode, .. } if mode.equals_ascii(b"model"));
        let (payload, variables) = self.wire_call(call, budget, limit, main_request, opened.is_some(), progress)?;
        let mut state = self.state();
        // Callbacks outside the reply's own request and MCP clients belong to the original document, even between calls.
        if state.closed || (bound && self.document_lost()) || ((mcp || nested) && !state.retired.is_empty()) { return Err(HostAnswer::Lost); }
        let nested = state.stream().is_some() && script;
        let busy = if nested { state.script.is_some() } else { state.call.is_some() || state.stream().is_some() };
        if busy { return Err(HostAnswer::Invalid); }
        if opened.is_some() && state.dialogs.len() >= MAX_DIALOGS {
            return Err(HostAnswer::Limit);
        }
        state.last_id = state.last_id.checked_add(1).ok_or(HostAnswer::Limit)?;
        let id = DecimalU64(state.last_id);
        let (reply, receive) = oneshot::channel();
        let slot = if nested { &mut state.script } else { &mut state.call };
        *slot = Some(Call { id, payload: Arc::new(payload), budget: budget.clone(), cancel: cancel.clone(),
            reply, opened, parts: None, answer_limit, bound, inlay_ack, image, provider, main_request, variables });
        state.heard();
        self.changed.notify_waiters();
        Ok((id, receive))
    }

    pub(crate) async fn exchange(&self, consumer: Uuid, serve: bool, mut holding: Option<DecimalU64>,
        mut answer: Option<HostAnswerPart>, wait: Duration) -> Result<HostExchange, ConsumerLimit> {
        let deadline = Instant::now() + wait;
        let observing = !serve && answer.is_none() && holding.is_some();
        let chunk = answer.as_ref().filter(|part| part.last && part.chunk).map(|part| part.id);
        loop {
            let ready = self.changed.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            {
                self.observe_document();
                let mut state = self.state();
                if !state.accepts(consumer, &self.changed)? { return Ok(HostExchange::Closed); }
                state.heard();
                state.observe_cancellation(&self.changed);
                if let Some(id) = state.cancelled.take() { return Ok(HostExchange::Cancelled { id }); }
                // Release a previous call's observer so it can poll the dropped search even after the owner finishes.
                if let Some(id) = state.detached_embedding.filter(|_| observing) {
                    return Ok(if holding == Some(id) { HostExchange::Detached { id } } else { HostExchange::Idle });
                }
                if state.closed { return Ok(HostExchange::Closed); }
                if let Some(part) = answer.take() {
                    let last = part.last;
                    let reply = state.apply(part, &mut holding);
                    if last || state.call.is_none() { self.changed.notify_waiters(); }
                    if let Some(reply) = reply { return Ok(reply); }
                }
                // The foreground can advance from a replacer or preview before its observation returns.
                // Release the old wait when a new preview needs the observer, not during an idle request.
                if observing && state.script.is_some() && state.stream() != holding && state.script.as_ref().map(|call| call.id) != holding {
                    return Ok(HostExchange::Idle);
                }
                if let Some(id) = chunk {
                    if state.paused.as_ref().is_none_or(|paused| paused.call.id != id) {
                        return Ok(if state.call.as_ref().is_some_and(|call| call.id == id) { HostExchange::More }
                            else { HostExchange::Cancelled { id } });
                    }
                }
                if (serve && holding.is_none()) || observing {
                    if let Some(reply) = state.deliver(holding) { return Ok(reply); }
                }
            }
            if wait.is_zero() || timeout_at(deadline, ready).await.is_err() { return Ok(HostExchange::Idle); }
        }
    }

    pub(super) fn is_closed(&self) -> bool { self.state().closed }

    pub(super) async fn closed(&self) {
        loop {
            let ready = self.changed.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            if self.is_closed() { return; }
            ready.await;
        }
    }

    pub(crate) fn close(&self) {
        let mut state = self.state();
        state.observe_cancellation(&self.changed);
        state.closed = true;
        state.dialogs.clear();
        state.script = None;
        state.stream = None;
        state.paused = None;
        state.call = None;
        self.changed.notify_waiters();
    }

    /// Cancels `cancel`, the cancellation of the call this port serves next, unless a document has already received
    /// that call. Returns whether it cancelled; a received call runs to its answer.
    pub(crate) fn withdraw(&self, cancel: &Cancellation) -> bool {
        let mut state = self.state();
        if state.call.as_ref().is_some_and(|call| call.parts.is_some()) { return false; }
        cancel.cancel();
        state.observe_cancellation(&self.changed);
        true
    }
}

pub(super) struct ProviderReply<'a> {
    port: &'a HostPort,
    id: DecimalU64,
    first: Option<oneshot::Receiver<Result<AnswerParts, HostAnswer>>>,
    cancel: &'a Cancellation,
    budget: &'a Budget,
    _turn: Option<OwnedMutexGuard<()>>,
}

impl ProviderReply<'_> {
    /// Acknowledging the previous unit grants one read. No callback may be replayed across a document handoff.
    pub(super) async fn next_chunk(&mut self) -> Result<(Value, bool), HostAnswer> {
        let answer = if let Some(first) = self.first.take() { first } else {
            let mut state = self.port.state();
            state.observe_cancellation(&self.port.changed);
            if self.cancel.is_cancelled() { return Err(HostAnswer::Cancelled); }
            let paused = state.paused.take().ok_or(HostAnswer::Lost)?;
            state.call = Some(paused.call);
            self.port.changed.notify_waiters();
            paused.next
        };
        let parts = tokio::select! { biased;
            _ = self.cancel.cancelled() => return Err(HostAnswer::Cancelled),
            received = answer => received.map_err(|_| HostAnswer::Lost)??,
        };
        let chunk = parts.chunk;
        if !chunk {
            let mut state = self.port.state();
            if state.stream == Some(self.id) {
                state.stream_ended = true;
                self.port.changed.notify_waiters();
            }
        }
        match parts.decode(self.budget)? {
            HostAnswer::Value(value) => Ok((value, chunk)),
            error => Err(error),
        }
    }
}

impl Drop for ProviderReply<'_> {
    fn drop(&mut self) {
        self.port.state().cancel(self.id, &self.port.changed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::Limits;
    use serde_json::{json, Value as JsonValue};
    use std::{future::Future, pin::Pin, task::{Context, Waker}};
    use tokio::time::timeout;

    const DOCUMENT: Uuid = Uuid::from_u128(1);
    const RELOAD: Uuid = Uuid::from_u128(2);
    const PARK: Duration = Duration::from_secs(25);
    const TEST_DEADLINE: Duration = Duration::from_secs(3);

    fn budget(cancel: &Cancellation) -> Budget {
        Budget::new(Limits {
            max_owned_bytes: 96 * 1024 * 1024,
            max_json_bytes: 20 * 1024 * 1024,
            max_text_units: 20 * 1024 * 1024,
            max_values: 1_000_000,
            max_depth: 32,
            max_work: 128 * 1024 * 1024,
        }, cancel.flag()).unwrap()
    }

    fn call(budget: &Budget) -> HostCall {
        HostCall::ReplacerBefore {
            mode: Text::from_str("model", budget).unwrap(),
            messages: json::parse_json(r#"[{"role":"user","content":"synthetic"}]"#, budget).unwrap(),
        }
    }

    fn started<T>(future: Pin<&mut impl Future<Output = T>>) {
        assert!(future.poll(&mut Context::from_waker(Waker::noop())).is_pending());
    }

    fn part(id: DecimalU64, index: u64, last: bool, text: &str) -> HostAnswerPart {
        serde_json::from_value(json!({ "id": id, "index": index, "last": last, "text": text })).unwrap()
    }

    fn wire(reply: HostExchange) -> JsonValue { serde_json::to_value(reply).unwrap() }

    async fn step(port: &HostPort, consumer: Uuid, serve: bool, holding: Option<DecimalU64>, answer: Option<HostAnswerPart>) -> HostExchange {
        port.exchange(consumer, serve, holding, answer, Duration::ZERO).await.unwrap()
    }

    async fn take(port: &HostPort, consumer: Uuid) -> (DecimalU64, JsonValue) {
        let reply = step(port, consumer, true, None, None).await;
        let HostExchange::Call { id, .. } = reply else { panic!("expected a host call, got {reply:?}"); };
        (id, wire(reply))
    }

    #[tokio::test]
    async fn plugin_provider_gives_one_read_credit_and_wakes_stale_observers_for_preview_calls() {
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let before = port.call(call(&budget), &cancel, &budget);
        tokio::pin!(before);
        started(before.as_mut());
        let (before_id, _) = take(&port, DOCUMENT).await;
        let mut observer = Box::pin(port.exchange(DOCUMENT, false, Some(before_id), None, PARK));
        started(observer.as_mut());
        step(&port, DOCUMENT, true, Some(before_id), Some(part(before_id, 0, true, r#"{"ok":true}"#))).await;
        assert!(matches!(before.await, HostAnswer::Unchanged));
        let mut reply = port.provider(Text::from_str("fixture", &budget).unwrap(), Value::Null, true, None, &cancel, &budget).unwrap();
        let (id, _) = take(&port, DOCUMENT).await;
        let unit = |index| {
            let mut value = part(id, index, true, r#"{"ok":true,"value":"delta"}"#);
            value.chunk = true;
            value
        };
        assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(unit(0))).await, HostExchange::Idle));
        assert!(matches!(reply.next_chunk().await, Ok((Value::Text(_), true))));
        // A duplicate does not open a read until the owner takes the next unit.
        assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(unit(0))).await, HostExchange::Idle));
        let card = json!({ "chaId": "pinned", "image": "assets/private.png" });
        let call = HostCall::page(PageCall::GetMainImage { persona: false }, Some(&card), &budget).unwrap();
        let avatar = port.call(call, &cancel, &budget);
        tokio::pin!(avatar);
        started(avatar.as_mut());
        let delivery = step(&port, DOCUMENT, false, Some(id), None).await;
        let HostExchange::Call { id: nested, .. } = delivery else { panic!("nested avatar"); };
        assert_eq!(wire(delivery)["call"], json!({ "kind": "luaAvatar", "avatar": "character", "characterId": "pinned" }));
        let response = part(nested, 0, true, r#"{"ok":true,"value":"{{inlayed::face.png}}"}"#);
        assert!(matches!(step(&port, DOCUMENT, false, Some(id), Some(response)).await, HostExchange::Idle));
        assert!(matches!(avatar.await, HostAnswer::Value(Value::Text(value)) if value.equals_ascii(b"{{inlayed::face.png}}")));
        for index in 1..=2 {
            let next = reply.next_chunk();
            tokio::pin!(next);
            started(next.as_mut());
            assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(unit(index - 1))).await, HostExchange::More));
            let text = |s: &str| Text::from_str(s, &budget).unwrap();
            let row = StreamRow { index: 3, chat_id: text("reply"), saying: text("character"), time: 123, replace_tail: false };
            let progress = ScriptProgress {
                transient: Some((&row, "previous")), variables: Some(ScriptVariables::default()), ..ScriptProgress::default()
            };
            let script = port.call_script(HostCall::Script { mode: text("editoutput"), text: text("partial") },
                &cancel, &budget, progress);
            tokio::pin!(script);
            started(script.as_mut());
            assert!(matches!(timeout(TEST_DEADLINE, observer).await.unwrap().unwrap(), HostExchange::Idle));
            let HostExchange::Call { id: nested, .. } = step(&port, DOCUMENT, false, Some(id), None).await else { panic!("nested editoutput"); };
            observer = Box::pin(port.exchange(DOCUMENT, false, Some(nested), None, PARK));
            started(observer.as_mut());
            assert!(port.script_variables(DOCUMENT, id.0).is_none());
            assert!(port.script_variables(DOCUMENT, nested.0).is_some());
            let first = part(nested, 0, false, r#"{"ok":"#);
            assert!(matches!(step(&port, DOCUMENT, false, Some(id), Some(first)).await, HostExchange::More));
            assert!(port.script_variables(DOCUMENT, nested.0).is_none());
            let response = part(nested, 1, true, "true}");
            assert!(matches!(step(&port, DOCUMENT, false, Some(id), Some(response)).await, HostExchange::Idle));
            assert!(matches!(script.await, HostAnswer::Unchanged));
            assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(unit(index))).await, HostExchange::Idle));
            assert!(matches!(next.await, Ok((Value::Text(_), true))));
        }
        assert!(matches!(step(&port, RELOAD, true, None, None).await, HostExchange::Idle));
        assert!(matches!(reply.next_chunk().await, Err(HostAnswer::Lost)));
    }

    #[tokio::test]
    async fn the_observer_of_a_provider_serves_the_script_that_is_left_when_its_stream_ends() {
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let mut reply = port.provider(Text::from_str("fixture", &budget).unwrap(), Value::Null, true, None, &cancel, &budget).unwrap();
        let (id, _) = take(&port, DOCUMENT).await;
        let delta = HostAnswerPart { chunk: true, ..part(id, 0, true, r#"{"ok":true,"value":"delta"}"#) };
        step(&port, DOCUMENT, true, Some(id), Some(delta)).await;
        assert!(matches!(reply.next_chunk().await, Ok((_, true))));
        let text = |s: &str| Text::from_str(s, &budget).unwrap();
        let script = port.call_script(HostCall::Script { mode: text("editoutput"), text: text("delta") }, &cancel, &budget, ScriptProgress::default());
        tokio::pin!(script);
        started(script.as_mut());
        {
            let next = reply.next_chunk();
            tokio::pin!(next);
            started(next.as_mut());
            step(&port, DOCUMENT, true, Some(id), Some(part(id, 1, true, r#"{"ok":true,"value":"end"}"#))).await;
            assert!(matches!(next.await, Ok((_, false))));
        }
        drop(reply);
        let HostExchange::Call { id: nested, .. } = step(&port, DOCUMENT, false, Some(id), None).await else { panic!("the script is not served"); };
        assert!(matches!(step(&port, DOCUMENT, false, Some(id), Some(part(nested, 0, true, r#"{"ok":true}"#))).await, HostExchange::Idle));
        assert!(matches!(script.await, HostAnswer::Unchanged));
        // The next call does not belong to the stream.
        let next = port.call(call(&budget), &cancel, &budget);
        tokio::pin!(next);
        started(next.as_mut());
        take(&port, DOCUMENT).await;
    }

    #[tokio::test]
    async fn provider_preview_loses_a_question_if_the_page_leaves_before_acknowledging_it() {
        for pagehide in [true, false] {
            let reset = Arc::new(AtomicBool::new(false));
            let port = HostPort::for_page(reset.clone());
            let cancel = Cancellation::new();
            let budget = budget(&cancel);
            let mut provider = port.provider(Text::from_str("fixture", &budget).unwrap(), Value::Null, true, None, &cancel, &budget).unwrap();
            let (id, _) = take(&port, DOCUMENT).await;
            let unit = HostAnswerPart { chunk: true, ..part(id, 0, true, r#"{"ok":true,"value":"delta"}"#) };
            step(&port, DOCUMENT, true, Some(id), Some(unit)).await;
            assert!(matches!(provider.next_chunk().await, Ok((_, true))));

            let opening = port.open_dialog(PageCall::Input { message: Value::Null, default: None }, &cancel, &budget);
            tokio::pin!(opening);
            started(opening.as_mut());
            let HostExchange::Call { id: question, .. } = step(&port, DOCUMENT, false, Some(id), None).await else {
                panic!("expected a preview dialog");
            };
            if pagehide {
                let loss = HostAnswerPart { abandoned: true, ..part(question, 0, true, "") };
                step(&port, DOCUMENT, false, Some(question), Some(loss)).await;
            } else {
                reset.store(true, Ordering::Release);
                port.observe_document();
            }
            assert!(matches!(timeout(TEST_DEADLINE, opening).await, Ok(Err(HostAnswer::Lost))), "pagehide={pagehide}");
        }
    }

    #[tokio::test]
    async fn same_document_retries_a_lost_call_but_holding_it_does_not_replay() {
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let owner = port.call(call(&budget), &cancel, &budget);
        tokio::pin!(owner);
        started(owner.as_mut());

        let (id, delivery) = take(&port, DOCUMENT).await;
        assert_eq!(delivery, json!({ "state": "call", "id": "1", "call": { "kind": "replacerBeforeRequest", "mode": "model",
            "messages": [{ "role": "user", "content": "synthetic" }] } }));
        assert!(!port.authorizes_request_patch(DOCUMENT, id.0));
        assert_eq!(take(&port, DOCUMENT).await, (id, delivery));
        assert!(matches!(step(&port, DOCUMENT, true, Some(id), None).await, HostExchange::Idle));
        let answer = part(id, 0, true, r#"{"ok":true}"#);
        assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(answer)).await, HostExchange::Idle));
        assert!(matches!(owner.await, HostAnswer::Unchanged));
    }

    #[tokio::test]
    async fn duplicate_parts_are_ignored_and_a_lost_final_reply_can_carry_the_next_call() {
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let main = port.main_request();
        let after = HostCall::ReplacerAfter { mode: Text::from_str("model", &budget).unwrap(), text: Text::from_str("reply", &budget).unwrap() };
        let owner = main.call(after, &cancel, &budget);
        tokio::pin!(owner);
        started(owner.as_mut());
        let (id, _) = take(&port, DOCUMENT).await;
        assert!(!port.authorizes_request_patch(RELOAD, id.0));
        assert!(port.authorizes_request_patch(DOCUMENT, id.0));
        for text in [r#"{"ok":true,"value":"#, "duplicate text is ignored"] {
            let answer = part(id, 0, false, text);
            assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(answer)).await, HostExchange::More));
            assert!(!port.authorizes_request_patch(DOCUMENT, id.0));
        }
        let retry = || part(id, 1, true, "null}");
        let finish = port.exchange(DOCUMENT, true, Some(id), Some(retry()), PARK);
        tokio::pin!(finish);
        started(finish.as_mut());
        assert!(matches!(owner.await, HostAnswer::Value(Value::Null)));

        let second = port.call(call(&budget), &cancel, &budget);
        tokio::pin!(second);
        started(second.as_mut());
        let reply = timeout(TEST_DEADLINE, finish).await.unwrap().unwrap();
        let HostExchange::Call { id: second_id, .. } = reply else { panic!("expected the next call"); };
        assert_ne!(id, second_id);
        let wrong_index = part(id, 2, true, "null}");
        assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(wrong_index)).await, HostExchange::Idle));
        let repeat = step(&port, DOCUMENT, true, Some(id), Some(retry())).await;
        assert_eq!(wire(repeat), wire(reply));
        let answer = part(second_id, 0, true, r#"{"ok":false,"message":"synthetic failure"}"#);
        assert!(matches!(step(&port, DOCUMENT, true, Some(second_id), Some(answer)).await, HostExchange::Idle));
        assert!(matches!(second.await, HostAnswer::Failed { message } if message.as_unicode() == Some("synthetic failure")));
    }

    #[tokio::test]
    async fn replacement_closes_old_waits_and_keeps_a_pending_call_for_the_new_document() {
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let old = port.exchange(DOCUMENT, true, None, None, PARK);
        tokio::pin!(old);
        started(old.as_mut());

        let pending = port.call(call(&budget), &cancel, &budget);
        tokio::pin!(pending);
        started(pending.as_mut());
        assert!(matches!(step(&port, RELOAD, false, None, None).await, HostExchange::Idle));
        assert!(matches!(timeout(TEST_DEADLINE, old).await.unwrap().unwrap(), HostExchange::Closed));
        assert!(matches!(step(&port, DOCUMENT, true, None, None).await, HostExchange::Closed));
        let (id, _) = take(&port, RELOAD).await;
        let stale = part(id, 0, true, r#"{"ok":true,"value":"old"}"#);
        assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(stale)).await, HostExchange::Closed));
        started(pending.as_mut());
        let reply = part(id, 0, true, r#"{"ok":true,"value":"new"}"#);
        assert!(matches!(step(&port, RELOAD, true, Some(id), Some(reply)).await, HostExchange::Idle));
        assert!(matches!(pending.await, HostAnswer::Value(Value::Text(value)) if value.as_unicode() == Some("new")));

        // Preparing callbacks belong to the original page, even before delivery or between calls.
        let preparing = HostPort::default().preparing();
        assert!(matches!(step(&preparing, DOCUMENT, false, None, None).await, HostExchange::Idle));
        let before = preparing.call(call(&budget), &cancel, &budget);
        tokio::pin!(before);
        started(before.as_mut());
        assert!(matches!(step(&preparing, RELOAD, true, None, None).await, HostExchange::Idle),
            "replacement received a pending preparation call");
        assert!(matches!(before.await, HostAnswer::Lost));
        let provider = preparing.provider(Text::from_str("fixture", &budget).unwrap(), Value::Null, false, None, &cancel, &budget);
        assert!(matches!(provider, Err(HostAnswer::Lost)), "replacement received a later preparation call");
    }

    #[tokio::test]
    async fn a_reloaded_document_can_take_only_an_undelivered_stream_edit() {
        for delivered in [false, true] {
            let reset = Arc::new(AtomicBool::new(false));
            let port = HostPort::for_page(reset.clone());
            let cancel = Cancellation::new();
            let budget = budget(&cancel);
            assert!(matches!(step(&port, DOCUMENT, true, None, None).await, HostExchange::Idle));
            let text = |s: &str| Text::from_str(s, &budget).unwrap();
            let row = StreamRow { index: 3, chat_id: text("reply"), saying: text("character"), time: 123, replace_tail: true };
            let script = HostCall::Script { mode: text("editoutput"), text: text("next") };
            let progress = ScriptProgress {
                transient: Some((&row, "previous")), variables: Some(ScriptVariables::default()), ..ScriptProgress::default()
            };
            let owner = port.call_script(script, &cancel, &budget, progress);
            tokio::pin!(owner);
            started(owner.as_mut());
            if delivered {
                let (id, _) = take(&port, DOCUMENT).await;
                assert!(port.script_variables(DOCUMENT, id.0).is_some());
                assert!(port.script_variables(RELOAD, id.0).is_none());
            }
            reset.store(true, Ordering::Release);
            let next = step(&port, RELOAD, true, None, None).await;
            if delivered {
                assert!(matches!(next, HostExchange::Idle));
                assert!(matches!(owner.await, HostAnswer::Lost));
                continue;
            }
            let HostExchange::Call { id, .. } = next else { panic!("stream edit lost before delivery: {next:?}") };
            assert_eq!(wire(next)["call"]["transient"], json!({
                "index":3, "chatId":"reply", "saying":"character", "time":123, "data":"previous", "replaceTail":true
            }));
            assert!(!port.authorizes_request_patch(RELOAD, id.0));
            assert!(port.script_variables(RELOAD, id.0).is_none());
            let answer = part(id, 0, true, r#"{"ok":true,"value":"edited"}"#);
            assert!(matches!(step(&port, RELOAD, true, Some(id), Some(answer)).await, HostExchange::Idle));
            assert!(matches!(owner.await, HostAnswer::Value(Value::Text(value)) if value.as_unicode() == Some("edited")));
        }
    }

    #[tokio::test]
    async fn replacing_a_document_loses_its_delivered_call_instead_of_replaying_it() {
        let reset = Arc::new(AtomicBool::new(false));
        let port = HostPort::for_page(reset.clone()).main_request();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let owner = port.call(call(&budget), &cancel, &budget);
        tokio::pin!(owner);
        started(owner.as_mut());
        let (id, _) = take(&port, DOCUMENT).await;
        let old = port.exchange(DOCUMENT, false, Some(id), None, PARK);
        tokio::pin!(old);
        started(old.as_mut());

        assert!(port.authorizes_request_patch(DOCUMENT, id.0));
        reset.store(true, Ordering::Release);
        assert!(!port.authorizes_request_patch(DOCUMENT, id.0));
        let answer = part(id, 0, true, r#"{"ok":true,"value":"different document"}"#);
        assert!(matches!(step(&port, RELOAD, true, None, Some(answer)).await, HostExchange::Idle));
        assert!(matches!(timeout(TEST_DEADLINE, old).await.unwrap().unwrap(), HostExchange::Closed));
        assert!(matches!(owner.await, HostAnswer::Lost));
    }

    #[tokio::test(start_paused = true)]
    async fn mcp_requires_send_and_the_original_document() {
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let initialize = || HostCall::Mcp {
            entry: Text::from_str("plugin:synthetic", &budget).unwrap(), action: McpAction::Initialize, in_round: false,
        };
        let limited = HostPort::default();
        assert!(matches!(limited.call(initialize(), &cancel, &budget).await, HostAnswer::Invalid));

        let port = HostPort::default().with_mcp();
        assert!(matches!(step(&port, DOCUMENT, false, None, None).await, HostExchange::Idle));
        let pending = port.call(initialize(), &cancel, &budget);
        tokio::pin!(pending);
        started(pending.as_mut());
        assert!(matches!(step(&port, RELOAD, true, None, None).await, HostExchange::Idle));
        assert!(matches!(pending.await, HostAnswer::Lost));
        assert!(matches!(timeout(TEST_DEADLINE, port.call(initialize(), &cancel, &budget)).await.unwrap(), HostAnswer::Lost));
    }

    #[tokio::test]
    async fn retired_id_limit_leaves_the_current_document_in_charge() {
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        for id in 1..=MAX_CONSUMERS {
            assert!(matches!(step(&port, Uuid::from_u128(id as u128), false, None, None).await, HostExchange::Idle));
        }
        let owner = port.call(call(&budget), &cancel, &budget);
        tokio::pin!(owner);
        started(owner.as_mut());
        let current = Uuid::from_u128(MAX_CONSUMERS as u128);
        let (id, _) = take(&port, current).await;
        assert!(port.exchange(Uuid::from_u128(MAX_CONSUMERS as u128 + 1), true, None, None, Duration::ZERO).await.is_err());
        assert!(matches!(step(&port, DOCUMENT, true, None, None).await, HostExchange::Closed));
        assert!(matches!(step(&port, current, true, Some(id), Some(part(id, 0, true, r#"{"ok":true}"#))).await, HostExchange::Idle));
        assert!(matches!(owner.await, HostAnswer::Unchanged));
    }

    #[tokio::test]
    async fn the_last_part_of_a_dropped_embedding_can_deliver_the_next_search_immediately() {
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let embed = |text| port.call(HostCall::Embed { model: Text::from_str("MiniLM", &budget).unwrap(),
            texts: vec![Text::from_str(text, &budget).unwrap()], phase: EmbeddingPhase::Preparation { finish_on_stop: true } }, &cancel, &budget);
        for last in [0, 1] {
            let detached = {
                let first = embed("detached");
                tokio::pin!(first);
                started(first.as_mut());
                take(&port, DOCUMENT).await.0
            };
            assert_eq!(wire(step(&port, DOCUMENT, false, Some(detached), None).await), json!({"state":"detached","id":detached}));
            let later = embed("awaited");
            tokio::pin!(later);
            started(later.as_mut());
            let exchange = |part| {
                let mut reply = Box::pin(port.exchange(DOCUMENT, true, Some(detached), Some(part), PARK));
                let std::task::Poll::Ready(Ok(receipt)) = reply.as_mut().poll(&mut Context::from_waker(Waker::noop()))
                    else { panic!("the previous embedding held up a ready search"); };
                receipt
            };
            if last == 1 {
                assert!(matches!(exchange(part(detached, 0, false, "ignored")), HostExchange::More));
            }
            let stale = || part(detached, last, true, r#"{"ok":true,"value":"stale"}"#);
            let offered = exchange(stale());
            let HostExchange::Call { id: current, .. } = offered else { panic!("{offered:?}"); };
            assert_eq!(wire(offered)["call"]["texts"], json!(["awaited"]));
            assert!(matches!(step(&port, DOCUMENT, false, Some(detached), None).await, HostExchange::Idle));
            assert!(matches!(exchange(stale()), HostExchange::Call { id, .. } if id == current));
            let reply = part(current, 0, true, r#"{"ok":true,"value":"current"}"#);
            assert!(matches!(step(&port, DOCUMENT, true, Some(current), Some(reply)).await, HostExchange::Idle));
            assert!(matches!(later.await, HostAnswer::Value(Value::Text(value)) if value.as_unicode() == Some("current")));
        }
    }

    #[tokio::test]
    async fn the_previous_observer_can_switch_to_a_dropped_embedding_even_after_close() {
        for close in [true, false] {
            let port = HostPort::default();
            let cancel = Cancellation::new();
            let budget = budget(&cancel);
            let first = port.call(call(&budget), &cancel, &budget);
            tokio::pin!(first);
            started(first.as_mut());
            let (previous, _) = take(&port, DOCUMENT).await;
            let watcher = port.exchange(DOCUMENT, false, Some(previous), None, PARK);
            tokio::pin!(watcher);
            started(watcher.as_mut());
            let answer = part(previous, 0, true, r#"{"ok":true}"#);
            assert!(matches!(step(&port, DOCUMENT, true, Some(previous), Some(answer)).await, HostExchange::Idle));
            assert!(matches!(first.await, HostAnswer::Unchanged));
            let detached = {
                let search = port.call(HostCall::Embed { model: Text::from_str("MiniLM", &budget).unwrap(),
                    texts: vec![Text::from_str("query", &budget).unwrap()], phase: EmbeddingPhase::Preparation { finish_on_stop: true } }, &cancel, &budget);
                tokio::pin!(search);
                started(search.as_mut());
                take(&port, DOCUMENT).await.0
            };
            if close { port.close(); }
            assert!(matches!(timeout(TEST_DEADLINE, watcher).await.unwrap().unwrap(), HostExchange::Idle));
            assert!(matches!(step(&port, DOCUMENT, false, Some(detached), None).await, HostExchange::Detached { id } if id == detached));
        }
    }

    #[tokio::test]
    async fn a_held_embedding_observer_distinguishes_detach_from_cancellation_after_close() {
        for cancelled in [false, true] {
            let port = HostPort::default();
            let owner = Cancellation::new();
            let io = Cancellation::new();
            let budget = budget(&owner);
            let mut pending = Box::pin(port.call(HostCall::Embed { model: Text::from_str("MiniLM", &budget).unwrap(),
                texts: vec![Text::from_str("query", &budget).unwrap()], phase: EmbeddingPhase::Preparation { finish_on_stop: true } }, &io, &budget));
            started(pending.as_mut());
            let (id, _) = take(&port, DOCUMENT).await;
            let watcher = port.exchange(DOCUMENT, false, Some(id), None, PARK);
            tokio::pin!(watcher);
            started(watcher.as_mut());
            if cancelled { owner.cancel(); }
            drop(pending);
            port.close();
            let state = if cancelled { "cancelled" } else { "detached" };
            assert_eq!(wire(timeout(TEST_DEADLINE, watcher).await.unwrap().unwrap()), json!({"state":state,"id":id}));
            assert!(matches!(step(&port, RELOAD, false, Some(id), None).await, HostExchange::Closed));
            assert!(matches!(step(&port, DOCUMENT, true, Some(id), None).await, HostExchange::Closed));
        }
    }

    #[tokio::test]
    async fn cancellation_wakes_an_observer_and_late_answers_cannot_revive_the_call() {
        let port = HostPort::default().main_request();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let owner = port.call(call(&budget), &cancel, &budget);
        tokio::pin!(owner);
        started(owner.as_mut());
        let (id, _) = take(&port, DOCUMENT).await;
        let watcher = port.exchange(DOCUMENT, false, Some(id), None, PARK);
        tokio::pin!(watcher);
        started(watcher.as_mut());

        cancel.cancel();
        assert!(!port.authorizes_request_patch(DOCUMENT, id.0));
        assert!(matches!(owner.await, HostAnswer::Cancelled));
        port.close();
        let received = timeout(TEST_DEADLINE, watcher).await.unwrap().unwrap();
        assert!(matches!(received, HostExchange::Cancelled { id: cancelled } if cancelled == id));
        let late = part(id, 0, true, r#"{"ok":true,"value":"late"}"#);
        assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(late)).await, HostExchange::Closed));
        assert!(matches!(step(&port, RELOAD, false, None, None).await, HostExchange::Closed));
    }

    #[tokio::test]
    async fn part_order_and_utf16_boundary_errors_fail_only_their_call() {
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        for input in [r#"{"id":"1","index":1,"last":true,"text":"x"}"#,
            r#"{"id":"2","index":0,"last":false,"text":"\uD83E"}"#] {
            let owner = port.call(call(&budget), &cancel, &budget);
            tokio::pin!(owner);
            started(owner.as_mut());
            let (id, _) = take(&port, DOCUMENT).await;
            let part = serde_json::from_str(input).unwrap();
            assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(part)).await, HostExchange::Idle));
            assert!(matches!(owner.await, HostAnswer::Invalid));
        }
        let owner = port.call(call(&budget), &cancel, &budget);
        tokio::pin!(owner);
        started(owner.as_mut());
        let (id, _) = take(&port, DOCUMENT).await;
        let text = r#"{"ok":true,"value":"🦊"}"#;
        let answer = part(id, 0, true, text);
        assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(answer)).await, HostExchange::Idle));
        assert!(matches!(owner.await, HostAnswer::Value(Value::Text(value)) if value.as_unicode() == Some("🦊")));
    }

    #[tokio::test]
    async fn part_and_total_answer_bounds_fail_the_call() {
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let owner = port.call(call(&budget), &cancel, &budget);
        tokio::pin!(owner);
        started(owner.as_mut());
        let (id, _) = take(&port, DOCUMENT).await;
        let oversized_part = "🦊".repeat(MAX_PART_UNITS / 2 + 1);
        assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(part(id, 0, true, &oversized_part))).await, HostExchange::Idle));
        assert!(matches!(owner.await, HostAnswer::Limit));

        let after = HostCall::ReplacerAfter { mode: Text::from_str("model", &budget).unwrap(), text: Text::from_str("reply", &budget).unwrap() };
        let owner = port.call(after, &cancel, &budget);
        tokio::pin!(owner);
        started(owner.as_mut());
        let (id, _) = take(&port, DOCUMENT).await;
        let full = "a".repeat(MAX_PART_UNITS);
        let count = (MAX_ANSWER_BYTES / MAX_PART_UNITS) as u64;
        for index in 0..count {
            assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(part(id, index, false, &full))).await, HostExchange::More));
        }
        assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(part(id, count, true, "x"))).await, HostExchange::Idle));
        assert!(matches!(owner.await, HostAnswer::Limit));
    }

    // A tool, a plugin or a model can take any time, and so can a phone that freezes the page. Only a page that runs
    // and leaves its port alone has lost it.
    #[tokio::test(start_paused = true)]
    async fn a_page_step_outlasts_any_silence_and_ends_once_its_running_page_no_longer_serves_it() {
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let text = |value| Text::from_str(value, &budget).unwrap();
        let hook = || HostCall::ReplacerAfter { mode: text("model"), text: text("reply") };
        for (label, call, after_reply) in [
            ("image", Some(HostCall::InlayImage(text("photo"))), false),
            ("tool", Some(HostCall::Mcp { entry: text("plugin:synthetic"), action: McpAction::List, in_round: false }), false),
            ("tool after the reply", Some(HostCall::Mcp { entry: text("plugin:synthetic"), action: McpAction::List, in_round: false }), true),
            ("caption", Some(HostCall::InlayCaption(text("photo"))), false),
            ("search after the reply", Some(HostCall::Embed { model: text("MiniLM"), texts: vec![text("memory")], phase: EmbeddingPhase::Tool }), true),
            ("hook", Some(hook()), false), ("hook after the reply", Some(hook()), true),
            ("provider", None, false), ("provider after the reply", None, true),
        ] {
            let port = HostPort::default().with_mcp();
            let port = if after_reply { port.follow_up() } else { port };
            // A port that no step waits on stays open.
            for _ in 0..8 { tokio::time::advance(PARK).await; port.page_runs(); }
            let owner = async {
                let Some(call) = call else {
                    let mut reply = port.provider(text("plugin"), Value::Null, false, None, &cancel, &budget).ok().unwrap();
                    return reply.next_chunk().await.err().unwrap();
                };
                port.call(call, &cancel, &budget).await
            };
            tokio::pin!(owner);
            started(owner.as_mut());
            let (id, _) = take(&port, DOCUMENT).await;
            tokio::time::advance(PARK * 40).await;
            started(owner.as_mut());
            for _ in 0..8 {
                tokio::time::advance(PARK).await;
                port.page_runs();
                assert!(matches!(step(&port, DOCUMENT, false, Some(id), None).await, HostExchange::Idle), "{label}");
            }
            // The read before and the read after a freeze are one wait apart for the page.
            for _ in 0..2 {
                tokio::time::advance(PARK * 40).await;
                port.page_runs();
                started(owner.as_mut());
            }
            tokio::time::advance(PARK).await;
            port.page_runs();
            assert!(matches!(timeout(TEST_DEADLINE, owner).await, Ok(HostAnswer::Lost)), "{label}: the step kept waiting");
            assert!(port.is_closed(), "{label}");
        }

        let port = HostPort::default().taking_turns();
        let (first, second) = (port.call(hook(), &cancel, &budget), port.call(hook(), &cancel, &budget));
        tokio::pin!(first, second);
        started(first.as_mut());
        started(second.as_mut());
        take(&port, DOCUMENT).await;
        for _ in 0..8 { tokio::time::advance(PARK).await; port.page_runs(); }
        let ended = timeout(TEST_DEADLINE, async { tokio::join!(first, second) }).await;
        assert!(matches!(ended, Ok((HostAnswer::Lost, HostAnswer::Lost))), "a call kept waiting for its turn");
    }

    // A script can have several requests open, and an image comes with the reply of one of them at any time.
    #[tokio::test]
    async fn an_image_waits_for_the_open_call_and_the_next_call_waits_for_the_image() {
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let text = |value| Text::from_str(value, &budget).unwrap();
        let port = HostPort::default();
        let open = port.call(call(&budget), &cancel, &budget);
        let image = port.call(HostCall::StoreInlay { key: text("drawn"), data: text("AAAA") }, &cancel, &budget);
        let next = port.call(call(&budget), &cancel, &budget);
        tokio::pin!(open, image, next);
        started(open.as_mut());
        let (id, _) = take(&port, DOCUMENT).await;
        started(image.as_mut());
        step(&port, DOCUMENT, true, Some(id), Some(part(id, 0, true, r#"{"ok":true}"#))).await;
        assert!(matches!(open.await, HostAnswer::Unchanged));
        started(image.as_mut());
        let (id, offered) = take(&port, DOCUMENT).await;
        assert_eq!(offered["call"]["kind"], "storeInlay");
        started(next.as_mut());
        step(&port, DOCUMENT, true, Some(id), Some(part(id, 0, true, r#"{"ok":true}"#))).await;
        assert!(matches!(image.await, HostAnswer::Unchanged));
        started(next.as_mut());
        let (id, offered) = take(&port, DOCUMENT).await;
        assert_eq!(offered["call"]["kind"], "replacerBeforeRequest");
        step(&port, DOCUMENT, true, Some(id), Some(part(id, 0, true, r#"{"ok":true}"#))).await;
        assert!(matches!(next.await, HostAnswer::Unchanged));
    }

    // The hooks that follow a stored reply belong to the page that sent it. A new document gets none of them.
    #[tokio::test]
    async fn plugin_steps_after_the_reply_stay_with_their_page() {
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let text = || Text::from_str("emotion", &budget).unwrap();
        for provider in [false, true] {
            let port = HostPort::default().main_request().follow_up();
            let next = || async {
                if !provider { return port.call(HostCall::ReplacerAfter { mode: text(), text: text() }, &cancel, &budget).await; }
                match port.provider(text(), Value::Null, false, None, &cancel, &budget) {
                    Ok(mut reply) => reply.next_chunk().await.err().unwrap(),
                    Err(error) => error,
                }
            };
            step(&port, DOCUMENT, false, None, None).await;
            let waiting = next();
            tokio::pin!(waiting);
            started(waiting.as_mut());
            assert!(matches!(step(&port, RELOAD, true, None, None).await, HostExchange::Idle), "provider={provider}: took a waiting call");
            assert!(matches!(waiting.await, HostAnswer::Lost), "provider={provider}: waiting call");
            assert!(matches!(timeout(TEST_DEADLINE, next()).await, Ok(HostAnswer::Lost)), "provider={provider}: later call");
            let port = HostPort::default().main_request().follow_up();
            let held = port.call(HostCall::ReplacerAfter { mode: text(), text: text() }, &cancel, &budget);
            tokio::pin!(held);
            started(held.as_mut());
            let (_, call) = take(&port, DOCUMENT).await;
            assert_eq!(call["call"]["followUp"], json!(true));
            step(&port, RELOAD, true, None, None).await;
            assert!(matches!(held.await, HostAnswer::Lost));
        }
    }

    #[tokio::test]
    async fn send_inlay_media_answers_and_interceptors_share_the_request_limit() {
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let key = || Text::from_str("x", &budget).unwrap();
        for (call, bound) in [
            (HostCall::InlayImage(key()), true), (HostCall::AssetImage(key()), true),
            (HostCall::ReplacerBefore { mode: key(), messages: Value::Null }, true),
            (HostCall::BodyIntercepter { label: key(), body: Value::Null }, true),
            (HostCall::ToolRoundIntercepter { label: key(), body: Value::Null }, true),
            (HostCall::ReplacerAfter { mode: key(), text: key() }, false), (HostCall::InlayCaption(key()), false),
        ] {
            let port = HostPort::default();
            let owner = port.call_limited(call, &cancel, &budget, 128, None);
            tokio::pin!(owner);
            started(owner.as_mut());
            let (id, _) = take(&port, DOCUMENT).await;
            let answer = json!({"ok":true,"value":"x".repeat(128)}).to_string();
            let _ = step(&port, DOCUMENT, true, Some(id), Some(part(id, 0, true, &answer))).await;
            match owner.await {
                HostAnswer::Limit => assert!(bound),
                HostAnswer::Value(Value::Text(text)) => { assert!(!bound); assert_eq!(text.len_units(), 128); }
                _ => panic!("unexpected answer"),
            }
        }
    }

    #[tokio::test]
    async fn calls_use_the_request_byte_bound_and_preserve_escaped_utf16() {
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let mode = || Text::from_str("model", &budget).unwrap();
        let oversized = format!(r#"[{{"role":"user","content":"{}"}}]"#, "x".repeat(1024));
        let messages = json::parse_json(&oversized, &budget).unwrap();
        assert!(matches!(port.call_limited(HostCall::ReplacerBefore { mode: mode(), messages }, &cancel, &budget, 1024, None).await, HostAnswer::RequestLimit));
        assert!(matches!(step(&port, DOCUMENT, true, None, None).await, HostExchange::Idle));

        let messages = json::parse_json(r#"[{"role":"user","content":"\ud800"}]"#, &budget).unwrap();
        let owner = port.call(HostCall::ReplacerBefore { mode: mode(), messages }, &cancel, &budget);
        tokio::pin!(owner);
        started(owner.as_mut());
        let delivery = step(&port, DOCUMENT, true, None, None).await;
        let HostExchange::Call { id, .. } = delivery else { panic!("expected the bounded call"); };
        let text = serde_json::to_string(&delivery).unwrap();
        let decoded = json::parse_json(&text, &budget).unwrap();
        let first = &decoded.get(b"call", &budget).unwrap().unwrap().get(b"messages", &budget).unwrap().unwrap().array().unwrap()[0];
        let content = first.get(b"content", &budget).unwrap().unwrap();
        assert!(matches!(content, Value::Text(text) if text.units().eq([0xD800])));
        assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(part(id, 0, true, r#"{"ok":true}"#))).await, HostExchange::Idle));
        assert!(matches!(owner.await, HostAnswer::Unchanged));
    }

    #[tokio::test]
    async fn preview_body_uses_raw_bytes_and_stays_with_the_original_document() {
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let body = "synthetic-key \"é\"\n";
        let call = || HostCall::PreviewBody { body: body.into(), process_emotions: vec!["ready".into()] };
        assert!(!format!("{:?}", call()).contains("synthetic-key"));
        let oversized = port.call_limited(call(), &cancel, &budget, body.len() - 1, None);
        assert!(matches!(timeout(TEST_DEADLINE, oversized).await.unwrap(), HostAnswer::Limit));
        let owner = port.call_limited(call(), &cancel, &budget, body.len(), None);
        tokio::pin!(owner);
        started(owner.as_mut());
        let delivery = step(&port, DOCUMENT, true, None, None).await;
        assert!(!format!("{delivery:?}").contains("synthetic-key"));
        let HostExchange::Call { id, .. } = delivery else { panic!("expected a body preview") };
        assert_eq!(wire(delivery)["call"], json!({ "kind": "previewBody", "body": body, "processEmotions": ["ready"] }));
        let answer = part(id, 0, true, r#"{"ok":true,"value":false}"#);
        step(&port, DOCUMENT, true, Some(id), Some(answer)).await;
        assert!(matches!(owner.await, HostAnswer::Value(Value::Bool(false))));

        let pending = port.call(call(), &cancel, &budget);
        tokio::pin!(pending);
        started(pending.as_mut());
        assert!(matches!(step(&port, RELOAD, true, None, None).await, HostExchange::Idle));
        assert!(matches!(pending.await, HostAnswer::Lost));
    }

    #[tokio::test]
    async fn closing_an_idle_port_wakes_the_wait_and_closes_future_exchanges() {
        let port = HostPort::default();
        let waiting = port.exchange(DOCUMENT, true, None, None, PARK);
        tokio::pin!(waiting);
        started(waiting.as_mut());
        port.close();
        assert!(matches!(timeout(TEST_DEADLINE, waiting).await.unwrap().unwrap(), HostExchange::Closed));
        assert!(matches!(step(&port, DOCUMENT, true, None, None).await, HostExchange::Closed));
    }

    #[tokio::test]
    async fn dialogs_carry_the_alert_type_the_message_and_only_a_defined_display() {
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let text = |text: &str| Value::Text(Text::from_str(text, &budget).unwrap());
        let calls = [
            (PageCall::Normal(Value::Number(5.0)), json!({ "kind": "dialog", "type": "normal", "msg": 5 })),
            (PageCall::Input { message: text("name?"), default: None }, json!({ "kind": "dialog", "type": "input", "msg": "name?" })),
            (PageCall::Input { message: text("name?"), default: Some(text("Ann")) },
                json!({ "kind": "dialog", "type": "input", "msg": "name?", "default": "Ann" })),
            (PageCall::Select { options: vec![text("a"), text("")], display: Value::Undefined },
                json!({ "kind": "dialog", "type": "select", "msg": ["a", ""] })),
            (PageCall::Select { options: vec![text("a")], display: text("Pick") },
                json!({ "kind": "dialog", "type": "select", "msg": ["a"], "display": "Pick" })),
        ];
        for (call, expected) in calls {
            let owner = port.call(HostCall::Dialog(call), &cancel, &budget);
            tokio::pin!(owner);
            started(owner.as_mut());
            let (id, delivery) = take(&port, DOCUMENT).await;
            assert_eq!(delivery["call"], expected);
            let answer = part(id, 0, true, r#"{"ok":true,"value":"1"}"#);
            assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(answer)).await, HostExchange::Idle));
            assert!(matches!(owner.await, HostAnswer::Value(Value::Text(value)) if value.as_unicode() == Some("1")));
        }
    }

    #[tokio::test]
    async fn open_dialog_releases_the_port_and_keeps_its_own_reply_until_document_loss() {
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let open = || async {
            let question = port.open_dialog(PageCall::Input { message: Value::Null, default: None }, &cancel, &budget);
            tokio::pin!(question);
            started(question.as_mut());
            let (id, payload) = take(&port, DOCUMENT).await;
            assert_eq!(payload["call"]["deferred"], true);
            for _ in 0..2 {
                let opened = HostAnswerPart { opened: true, ..part(id, 0, true, "") };
                assert!(matches!(step(&port, DOCUMENT, false, Some(id), Some(opened)).await, HostExchange::Idle));
            }
            (id, question.await.unwrap())
        };
        let (first, mut earlier) = open().await;
        let (second, mut later) = open().await;
        let answer = |id| Some(part(id, 0, true, r#"{"ok":true,"value":"later"}"#));
        assert!(matches!(step(&port, DOCUMENT, false, Some(second), answer(second)).await, HostExchange::Idle));
        assert!(matches!(later.try_answer(), Some(HostAnswer::Value(Value::Text(text))) if text.as_unicode() == Some("later")));
        assert!(earlier.try_answer().is_none());
        let (third, mut abandoned) = open().await;
        let loss = HostAnswerPart { abandoned: true, ..part(third, 0, true, "") };
        assert!(matches!(step(&port, DOCUMENT, false, Some(third), Some(loss)).await, HostExchange::Idle));
        assert!(matches!(abandoned.try_answer(), Some(HostAnswer::Lost)));
        assert!(matches!(step(&port, RELOAD, false, Some(first), answer(first)).await, HostExchange::Idle));
        assert!(matches!(earlier.try_answer(), Some(HostAnswer::Lost)));

        let opening = port.open_dialog(PageCall::Confirm(Value::Null), &cancel, &budget);
        tokio::pin!(opening);
        started(opening.as_mut());
        port.close();
        assert!(matches!(opening.await, Err(HostAnswer::Lost)));
    }

    #[tokio::test]
    async fn a_new_document_loses_a_dialog_even_before_the_old_one_takes_it() {
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        assert!(matches!(step(&port, DOCUMENT, false, None, None).await, HostExchange::Idle));
        let message = Value::Text(Text::from_str("name?", &budget).unwrap());
        let owner = port.call(HostCall::Dialog(PageCall::Input { message, default: None }), &cancel, &budget);
        tokio::pin!(owner);
        started(owner.as_mut());
        assert!(matches!(step(&port, RELOAD, true, None, None).await, HostExchange::Idle));
        assert!(matches!(owner.await, HostAnswer::Lost));
    }

    #[tokio::test]
    async fn withdrawing_cancels_a_call_no_document_received_and_leaves_a_received_one() {
        // Before the call is offered: the offer itself ends Cancelled and nothing is delivered.
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let charges = budget(&cancel);
        let offered = call(&charges);
        assert!(port.withdraw(&cancel));
        assert!(matches!(port.call(offered, &cancel, &charges).await, HostAnswer::Cancelled));
        assert!(matches!(step(&port, DOCUMENT, true, None, None).await, HostExchange::Idle));

        // Offered but not delivered: the waiting caller and a later exchange see the cancellation.
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let charges = budget(&cancel);
        let owner = port.call(call(&charges), &cancel, &charges);
        tokio::pin!(owner);
        started(owner.as_mut());
        assert!(port.withdraw(&cancel));
        assert!(matches!(owner.await, HostAnswer::Cancelled));
        assert!(matches!(step(&port, DOCUMENT, true, None, None).await, HostExchange::Cancelled { .. }));

        // Delivered: the withdrawal is refused and the answer still settles the call.
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let charges = budget(&cancel);
        let owner = port.call(call(&charges), &cancel, &charges);
        tokio::pin!(owner);
        started(owner.as_mut());
        let (id, _) = take(&port, DOCUMENT).await;
        assert!(!port.withdraw(&cancel));
        assert!(!cancel.is_cancelled());
        let answer = part(id, 0, true, r#"{"ok":true,"value":"received"}"#);
        assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(answer)).await, HostExchange::Idle));
        assert!(matches!(owner.await, HostAnswer::Value(Value::Text(value)) if value.as_unicode() == Some("received")));
    }
}
