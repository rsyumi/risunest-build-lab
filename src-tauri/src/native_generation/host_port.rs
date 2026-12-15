use super::{ollama_decode::Cancellation, owner::MAX_REQUEST_BYTES};
use risunest_ir::{json, stage::PageCall, Budget, Charge, Error, OwnedVec, Text, Value};
use risunest_sync_wire::stamp::DecimalU64;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{fmt, sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, MutexGuard, PoisonError}, time::Duration};
use tokio::{sync::{oneshot, Notify}, time::{timeout_at, Instant}};
use uuid::Uuid;

const MAX_PART_UNITS: usize = 262_144;
const MAX_ANSWER_BYTES: usize = 16 * 1024 * 1024;
// Keep retired document identities until settlement so none can take a later call on this ticket.
const MAX_CONSUMERS: usize = 64;

pub(crate) enum HostCall {
    InlayImage(Text),
    InlayPublished { bound: bool },
    InlayCaption(Text),
    AssetImage(Text),
    ReplacerBefore { mode: Text, messages: Value },
    ReplacerAfter { mode: Text, text: Text },
    IgpPrimary { message_id: Text, output_hash: Text },
    /// `finish_on_stop` asks the page to finish this call after a user Stop that stops its other embedding calls.
    Embed { model: Text, texts: Vec<Text>, finish_on_stop: bool },
    /// One call site's chain of script handlers, `pluginV2[mode]`, on one text.
    Script { mode: Text, text: Text },
    BodyIntercepter { label: Text, body: Value },
    ToolRoundIntercepter { label: Text, body: Value },
    Provider { name: Text, argument: Value },
    /// One `alert*` call of the page, answered with what that function returned.
    Dialog(PageCall),
    Image { prompt: Text, negative: Text, orientation: Option<Text>, v2: bool, character: Value },
}

impl HostCall {
    fn bound(&self) -> bool {
        matches!(self, Self::Dialog(_) | Self::Image { .. } | Self::InlayImage(_) | Self::InlayCaption(_) |
            Self::AssetImage(_) | Self::IgpPrimary { .. } | Self::InlayPublished { bound: true })
    }

    // Trigger clones and Lua's operationCharacter share these two immutable fields of the captured character.
    pub(super) fn page(call: PageCall, character: Option<&serde_json::Value>, budget: &Budget) -> Result<Self, Error> {
        let PageCall::Image { prompt, negative, orientation, v2 } = call else { return Ok(Self::Dialog(call)); };
        let mut owner = Value::Object(OwnedVec::new(budget)?);
        for key in ["chaId", "image"] {
            if let Some(value) = character.and_then(|record| record.get(key)) {
                if let Some(text) = super::prepare::stored_scalar(value, budget)?.stored_text(budget)? {
                    owner.define(Text::from_str(key, budget)?, Value::Text(text), budget)?;
                }
            }
        }
        Ok(Self::Image { prompt, negative, orientation, v2, character: owner })
    }
}

fn dialog_type(call: &PageCall) -> Option<&'static str> {
    match call {
        PageCall::Normal(_) => Some("normal"),
        PageCall::Error(_) => Some("error"),
        PageCall::Input(_) => Some("input"),
        PageCall::Select { .. } => Some("select"),
        PageCall::Confirm(_) => Some("confirm"),
        _ => None,
    }
}

impl fmt::Debug for HostCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReplacerBefore { mode, messages } => f.debug_struct("ReplacerBefore")
                .field("mode_units", &mode.len_units()).field("messages", &messages.array().map(<[_]>::len)).finish(),
            Self::ReplacerAfter { mode, text } => f.debug_struct("ReplacerAfter")
                .field("mode_units", &mode.len_units()).field("text_units", &text.len_units()).finish(),
            Self::Embed { texts, .. } => f.debug_struct("Embed").field("texts", &texts.len()).finish(),
            Self::Script { mode, text } => f.debug_struct("Script")
                .field("mode_units", &mode.len_units()).field("text_units", &text.len_units()).finish(),
            Self::Provider { name, .. } => f.debug_struct("Provider").field("name_units", &name.len_units()).finish(),
            Self::BodyIntercepter { label, .. } => f.debug_struct("BodyIntercepter").field("label_units", &label.len_units()).finish(),
            Self::ToolRoundIntercepter { label, .. } => f.debug_struct("ToolRoundIntercepter").field("label_units", &label.len_units()).finish(),
            Self::InlayImage(_) => f.write_str("InlayImage"),
            Self::InlayPublished { .. } => f.write_str("InlayPublished"),
            Self::InlayCaption(_) => f.write_str("InlayCaption"),
            Self::AssetImage(_) => f.write_str("AssetImage"),
            Self::IgpPrimary { .. } => f.write_str("IgpPrimary"),
            Self::Image { .. } => f.write_str("Image"),
            Self::Dialog(call) => f.debug_struct("Dialog").field("type", &dialog_type(call)).finish(),
        }
    }
}

pub(crate) enum HostAnswer {
    Unchanged,
    Value(Value),
    Failed { message: Text },
    Fallback { text: Text },
    Invalid,
    Limit,
    Lost,
    Cancelled,
}

impl fmt::Debug for HostAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unchanged => f.write_str("Unchanged"),
            Self::Value(_) => f.write_str("Value"),
            Self::Failed { message } => f.debug_struct("Failed").field("message_units", &message.len_units()).finish(),
            Self::Fallback { text } => f.debug_struct("Fallback").field("text_units", &text.len_units()).finish(),
            Self::Invalid => f.write_str("Invalid"),
            Self::Limit => f.write_str("Limit"),
            Self::Lost => f.write_str("Lost"),
            Self::Cancelled => f.write_str("Cancelled"),
        }
    }
}

impl From<Error> for HostAnswer {
    fn from(error: Error) -> Self {
        match error {
            Error::Cancelled => Self::Cancelled,
            Error::Limit(_) | Error::Allocation => Self::Limit,
            _ => Self::Invalid,
        }
    }
}

pub(crate) struct WireCall(Text);

impl fmt::Debug for WireCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireCall").field("json_units", &self.0.len_units()).finish()
    }
}

impl Serialize for WireCall {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let json = self.0.as_unicode().ok_or_else(|| serde::ser::Error::custom("host call JSON"))?;
        let raw: &RawValue = serde_json::from_str(json).map_err(|_| serde::ser::Error::custom("host call JSON"))?;
        raw.serialize(serializer)
    }
}

fn shared_call<S: serde::Serializer>(call: &Arc<WireCall>, serializer: S) -> Result<S::Ok, S::Error> {
    call.serialize(serializer)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HostAnswerPart {
    id: DecimalU64,
    index: u64,
    last: bool,
    #[serde(default)]
    chunk: bool,
    #[serde(default)]
    opened: bool,
    #[serde(default)]
    abandoned: bool,
    // Preserve malformed UTF-16 escapes until after matching the call so a bad part can finish it.
    text: Box<RawValue>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub(crate) enum HostExchange {
    Call { id: DecimalU64, #[serde(serialize_with = "shared_call")] call: Arc<WireCall> },
    More,
    Idle,
    Cancelled { id: DecimalU64 },
    Closed,
}

#[derive(Default)]
struct AnswerParts {
    next: u64,
    text: String,
    charge: Option<Charge>,
    chunk: bool,
}

impl AnswerParts {
    fn push(&mut self, part: &HostAnswerPart, budget: &Budget, limit: usize) -> Result<(), HostAnswer> {
        if part.index != self.next { return Err(HostAnswer::Invalid); }
        // Even a maximally escaped JSON string occupies at most six bytes per UTF-16 unit.
        if part.text.get().len() > MAX_PART_UNITS * 6 + 2 { return Err(HostAnswer::Limit); }
        let text: String = serde_json::from_str(part.text.get()).map_err(|_| HostAnswer::Invalid)?;
        if text.encode_utf16().count() > MAX_PART_UNITS { return Err(HostAnswer::Limit); }
        let needed = self.text.len().checked_add(text.len()).filter(|bytes| *bytes <= limit)
            .ok_or(HostAnswer::Limit)?;
        if needed > self.text.capacity() {
            let capacity = needed.max(self.text.capacity().saturating_mul(2)).min(limit);
            let charge = budget.reserve_owned(capacity)?;
            self.text.try_reserve_exact(capacity - self.text.len()).map_err(|_| HostAnswer::Limit)?;
            self.charge = Some(charge);
        }
        self.text.push_str(&text);
        self.next = self.next.checked_add(1).ok_or(HostAnswer::Limit)?;
        Ok(())
    }

    fn decode(self, budget: &Budget) -> Result<HostAnswer, HostAnswer> {
        let mut value = json::parse_json(&self.text, budget)?;
        match value.get(b"ok", budget)? {
            Some(Value::Bool(true)) => Ok(value.take(b"value", budget)?.map_or(HostAnswer::Unchanged, HostAnswer::Value)),
            Some(Value::Bool(false)) => match (value.take(b"message", budget)?, value.take(b"fallbackText", budget)?) {
                (Some(Value::Text(message)), _) => Ok(HostAnswer::Failed { message }),
                (None, Some(Value::Text(text))) => Ok(HostAnswer::Fallback { text }),
                _ => Err(HostAnswer::Invalid),
            },
            _ => Err(HostAnswer::Invalid),
        }
    }
}

struct Call {
    id: DecimalU64,
    payload: Arc<WireCall>,
    budget: Budget,
    cancel: Cancellation,
    reply: oneshot::Sender<Result<AnswerParts, HostAnswer>>,
    opened: Option<oneshot::Sender<()>>,
    // Only a delivered call can have an answer in progress.
    parts: Option<AnswerParts>,
    // The page polls while a callback is held, including during slow caption model initialization.
    last_poll: Instant,
    answer_limit: usize,
    // Another document cannot take a page call pending on the original document.
    bound: bool,
    inlay_ack: bool,
    provider: bool,
}

// A provider waits for credit between complete JSON units.
struct Paused {
    call: Call,
    next: oneshot::Receiver<Result<AnswerParts, HostAnswer>>,
}

#[derive(Default)]
struct State {
    paused: Option<Paused>,
    // A streamed snapshot can invoke editoutput even while the page waits on its next read.
    stream: Option<DecimalU64>,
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
    closed: bool,
}

impl State {
    fn accepts(&mut self, consumer: Uuid, changed: &Notify) -> Result<bool, ConsumerLimit> {
        if self.consumer == Some(consumer) { return Ok(true); }
        if self.closed || self.retired.contains(&consumer) { return Ok(false); }
        if let Some(previous) = self.consumer {
            if self.retired.len() == MAX_CONSUMERS - 1 { return Err(ConsumerLimit); }
            self.retired.push(previous);
            // Reading a proof and adopting its revision can safely restart on the new page.
            if let Some(call) = self.call.as_mut().filter(|call| call.inlay_ack) { call.parts = None; }
            if self.paused.take().is_some() || self.call.as_ref().is_some_and(|call| call.parts.is_some() || call.bound) {
                self.call = None; // The old document received the call or owns the dialog. Dropping the sender reports Lost.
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
        if self.stream == Some(id) || self.script.as_ref().is_some_and(|call| call.id == id) {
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
        if part.abandoned {
            if self.call.as_ref().is_some_and(|call| call.id == part.id && call.opened.is_some()) {
                self.call = None;
            }
            self.dialogs.retain(|call| call.id != part.id);
            return Some(HostExchange::Idle);
        }
        if part.opened {
            if part.last && part.index == 0 && !part.chunk && self.call.as_ref().is_some_and(|call|
                call.id == part.id && call.opened.is_some() && call.parts.is_some()) {
                let mut call = self.call.take().unwrap();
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
        // The page still posts every part of an inference it had taken before the Lua
        // handler returned. Acknowledge the discarded answer and release its held ID.
        if self.detached_embedding == Some(part.id) && *holding == Some(part.id) {
            if !part.last { return Some(HostExchange::More); }
            self.detached_embedding = None;
            self.answered = Some((part.id, part.index));
        }
        let nested = self.script.as_ref().is_some_and(|call| call.id == part.id);
        let slot = if nested { &mut self.script } else { &mut self.call };
        if let Some(call) = slot.as_mut().filter(|call| call.id == part.id) {
            if let Some(parts) = call.parts.as_mut() {
                if part.index < parts.next { return Some(HostExchange::More); }
                let received = if part.chunk && !call.provider { Err(HostAnswer::Invalid) }
                    else { parts.push(&part, &call.budget, call.answer_limit) };
                if received.is_ok() && part.last && part.chunk {
                    let next_index = parts.next;
                    parts.chunk = true;
                    self.stream = Some(part.id);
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
            None if self.stream.is_none() => self.call.as_mut()?,
            Some(id) if self.stream == Some(id) => self.script.as_mut()?,
            _ => return None,
        };
        call.parts.get_or_insert_with(AnswerParts::default);
        Some(HostExchange::Call { id: call.id, call: call.payload.clone() })
    }
}

#[derive(Debug)]
pub(crate) struct ConsumerLimit;

#[derive(Default)]
pub(crate) struct HostPort {
    state: Arc<Mutex<State>>,
    changed: Arc<Notify>,
    preparing: bool,
    renderer_reset: Option<Arc<AtomicBool>>,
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
    /// Share the ticket's queue and cancellation, but let summary callbacks run before adoption.
    pub(super) fn preparing(&self) -> Arc<Self> {
        Arc::new(Self { state: self.state.clone(), changed: self.changed.clone(), preparing: true, renderer_reset: self.renderer_reset.clone() })
    }

    pub(super) fn for_page(renderer_reset: Arc<AtomicBool>) -> Self {
        Self { renderer_reset: Some(renderer_reset), ..Self::default() }
    }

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
        if state.call.as_ref().is_some_and(|call| call.bound) { state.call = None; }
        state.dialogs.clear();
    }

    fn state(&self) -> MutexGuard<'_, State> { self.state.lock().unwrap_or_else(PoisonError::into_inner) }

    pub(super) fn inlay_published(&self, revision: i64) { self.state().pending_inlay = Some(revision); }

    // The owner serializes image writes and callbacks. A plain reply needs no page until terminal adoption.
    async fn acknowledge_inlays(&self, bound: bool, cancel: &Cancellation, budget: &Budget) -> Result<(), HostAnswer> {
        loop {
            let pending = self.state().pending_inlay;
            let Some(revision) = pending else { return Ok(()) };
            let call = HostCall::InlayPublished { bound };
            match self.call_limited(call, cancel, budget, MAX_REQUEST_BYTES, None).await {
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
        self.call_limited(call, cancel, budget, MAX_REQUEST_BYTES, None).await
    }

    pub(super) async fn call_script(&self, call: HostCall, cancel: &Cancellation, budget: &Budget,
        processed_choice: Option<&str>) -> HostAnswer {
        if let Err(error) = self.acknowledge_inlays(call.bound(), cancel, budget).await { return error; }
        self.call_limited(call, cancel, budget, MAX_REQUEST_BYTES, processed_choice).await
    }

    async fn call_limited(&self, call: HostCall, cancel: &Cancellation, budget: &Budget, limit: usize,
        processed_choice: Option<&str>) -> HostAnswer {
        if cancel.is_cancelled() { return HostAnswer::Cancelled; }
        let media = matches!(call, HostCall::InlayImage(_) | HostCall::InlayCaption(_) | HostCall::AssetImage(_));
        let embedding = matches!(call, HostCall::Embed { .. });
        let (id, mut answer) = match self.offer(call, cancel, budget, limit, None, processed_choice) {
            Ok(offer) => offer,
            Err(error) => return error,
        };
        // A Lua promise can be dropped during inference. The page may finish later, but
        // its reply cannot claim a following search's slot or stop the embedding host.
        struct PendingEmbedding<'a>(&'a HostPort, DecimalU64);
        impl Drop for PendingEmbedding<'_> {
            fn drop(&mut self) {
                let mut state = self.0.state();
                if state.call.as_ref().is_some_and(|call| call.id == self.1) {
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
            _ = self.watch_page(id, Duration::from_millis(super::commands::MAX_STATUS_WAIT_MS * 3)), if media => HostAnswer::Lost,
        }
    }

    /// Wait only for enqueue. The Lua handler can await this answer later or leave it with the page.
    pub(super) async fn open_dialog<'a>(&'a self, call: PageCall, cancel: &Cancellation, budget: &'a Budget)
        -> Result<DialogReply<'a>, HostAnswer> {
        if cancel.is_cancelled() { return Err(HostAnswer::Cancelled); }
        self.acknowledge_inlays(true, cancel, budget).await?;
        let (opened, ready) = oneshot::channel();
        let (id, answer) = self.offer(HostCall::Dialog(call), cancel, budget, MAX_REQUEST_BYTES, Some(opened), None)?;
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

    pub(super) fn provider<'a>(&'a self, name: Text, argument: Value, cancel: &'a Cancellation, budget: &'a Budget)
        -> Result<ProviderReply<'a>, HostAnswer> {
        if cancel.is_cancelled() { return Err(HostAnswer::Cancelled); }
        let (id, first) = self.offer(HostCall::Provider { name, argument }, cancel, budget, MAX_REQUEST_BYTES, None, None)?;
        Ok(ProviderReply { port: self, id, first: Some(first), cancel, budget })
    }

    async fn watch_page(&self, id: DecimalU64, silence: Duration) {
        let mut deadline = Instant::now() + silence;
        loop {
            tokio::time::sleep_until(deadline).await;
            let mut state = self.state();
            let Some(call) = state.call.as_ref().filter(|call| call.id == id) else { return };
            deadline = call.last_poll + silence;
            if Instant::now() >= deadline {
                state.cancel(id, &self.changed);
                return;
            }
        }
    }

    fn offer(&self, call: HostCall, cancel: &Cancellation, budget: &Budget, limit: usize, opened: Option<oneshot::Sender<()>>,
        processed_choice: Option<&str>)
        -> Result<(DecimalU64, oneshot::Receiver<Result<AnswerParts, HostAnswer>>), HostAnswer> {
        let answer_limit = if matches!(call, HostCall::ReplacerBefore { .. } | HostCall::BodyIntercepter { .. } |
            HostCall::ToolRoundIntercepter { .. } | HostCall::InlayImage(_) | HostCall::AssetImage(_)) { limit } else { MAX_ANSWER_BYTES };
        let mut finish_on_stop = false;
        let mut display = None;
        let bound = call.bound();
        let mut payload = Value::Object(OwnedVec::new(budget)?);
        let provider = matches!(call, HostCall::Provider { .. });
        let inlay_ack = matches!(call, HostCall::InlayPublished { .. });
        let script = matches!(call, HostCall::Script { .. });
        let (kind, label, selection, name, value) = match call {
            HostCall::IgpPrimary { message_id, output_hash } => ("igpPrimary", "messageId", message_id, "outputHash", Value::Text(output_hash)),
            HostCall::ReplacerBefore { mode, messages } => ("replacerBeforeRequest", "mode", mode, "messages", messages),
            HostCall::ReplacerAfter { mode, text } => ("replacerAfterRequest", "mode", mode, "text", Value::Text(text)),
            HostCall::Embed { model, texts, finish_on_stop: finish } => {
                let mut inputs = OwnedVec::new(budget)?;
                for text in texts { inputs.push(Value::Text(text))?; }
                finish_on_stop = finish;
                ("embed", "model", model, "texts", Value::Array(inputs))
            }
            HostCall::Script { mode, text } => {
                if let Some(choice) = processed_choice {
                    payload.define(Text::from_str("processedChoice", budget)?, Value::Text(Text::from_str(choice, budget)?), budget)?;
                }
                ("script", "mode", mode, "text", Value::Text(text))
            }
            HostCall::Provider { name, argument } => ("provider", "name", name, "argument", argument),
            HostCall::BodyIntercepter { label, body } => ("bodyIntercepter", "label", label, "body", body),
            HostCall::ToolRoundIntercepter { label, body } => ("toolRoundIntercepter", "label", label, "body", body),
            HostCall::InlayPublished { .. } => ("inlayPublished", "", Text::from_str("", budget)?, "", Value::Undefined),
            HostCall::InlayImage(key) => ("inlayImage", "key", key, "", Value::Undefined),
            HostCall::InlayCaption(key) => ("inlayCaption", "key", key, "", Value::Undefined),
            HostCall::AssetImage(path) => ("assetImage", "path", path, "", Value::Undefined),
            HostCall::Image { prompt, negative, orientation, v2, character } => {
                payload.define(Text::from_str("character", budget)?, character, budget)?;
                payload.define(Text::from_str("v2", budget)?, Value::Bool(v2), budget)?;
                if let Some(value) = orientation { payload.define(Text::from_str("orientation", budget)?, Value::Text(value), budget)?; }
                ("image", "prompt", prompt, "negative", Value::Text(negative))
            }
            HostCall::Dialog(call) => {
                let alert = Text::from_str(dialog_type(&call).ok_or(HostAnswer::Invalid)?, budget)?;
                let message = match call {
                    PageCall::Normal(message) | PageCall::Error(message) | PageCall::Input(message) | PageCall::Confirm(message) => message,
                    PageCall::Select { options, display: shown } => {
                        let mut items = OwnedVec::new(budget)?;
                        for option in options { items.push(option)?; }
                        display = Some(shown); // An undefined display is left out, as `JSON.stringify` leaves it.
                        Value::Array(items)
                    }
                    _ => return Err(HostAnswer::Invalid),
                };
                ("dialog", "type", alert, "msg", message)
            }
        };
        payload.define(Text::from_str("kind", budget)?, Value::Text(Text::from_str(kind, budget)?), budget)?;
        if !label.is_empty() { payload.define(Text::from_str(label, budget)?, Value::Text(selection), budget)?; }
        if !name.is_empty() { payload.define(Text::from_str(name, budget)?, value, budget)?; }
        if let Some(display) = display { payload.define(Text::from_str("display", budget)?, display, budget)?; }
        if self.preparing { payload.define(Text::from_str("preparing", budget)?, Value::Bool(true), budget)?; }
        if opened.is_some() { payload.define(Text::from_str("deferred", budget)?, Value::Bool(true), budget)?; }
        if finish_on_stop { payload.define(Text::from_str("finishOnStop", budget)?, Value::Bool(true), budget)?; }
        let payload = json::stringify(&payload, budget)?.ok_or(HostAnswer::Invalid)?;
        if payload.as_unicode().is_none_or(|json| json.len() > limit) { return Err(HostAnswer::Limit); }
        let mut state = self.state();
        if state.closed || (bound && self.document_lost()) { return Err(HostAnswer::Lost); }
        let nested = state.stream.is_some() && script;
        let busy = if nested { state.script.is_some() } else { state.call.is_some() || state.stream.is_some() };
        if busy { return Err(HostAnswer::Invalid); }
        if opened.is_some() && state.dialogs.len() >= crate::native_script::lua_thread::MAX_PENDING {
            return Err(HostAnswer::Limit);
        }
        state.last_id = state.last_id.checked_add(1).ok_or(HostAnswer::Limit)?;
        let id = DecimalU64(state.last_id);
        let (reply, receive) = oneshot::channel();
        let slot = if nested { &mut state.script } else { &mut state.call };
        *slot = Some(Call { id, payload: Arc::new(WireCall(payload)), budget: budget.clone(), cancel: cancel.clone(),
            reply, opened, parts: None, last_poll: Instant::now(), answer_limit, bound, inlay_ack, provider });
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
                if let Some(call) = &mut state.call { call.last_poll = Instant::now(); }
                state.observe_cancellation(&self.changed);
                if let Some(id) = state.cancelled.take() { return Ok(HostExchange::Cancelled { id }); }
                if state.closed { return Ok(HostExchange::Closed); }
                if let Some(part) = answer.take() {
                    let last = part.last;
                    let reply = state.apply(part, &mut holding);
                    if last { self.changed.notify_waiters(); }
                    if let Some(reply) = reply { return Ok(reply); }
                }
                // The foreground can advance from a replacer or preview before its observation returns.
                // Release the old wait when a new preview needs the observer, not during an idle request.
                if observing && state.script.is_some() && state.stream != holding && state.script.as_ref().map(|call| call.id) != holding {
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

    pub(super) async fn closed(&self) {
        loop {
            let ready = self.changed.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            if self.state().closed { return; }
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
                state.stream = None;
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
        let mut reply = port.provider(Text::from_str("fixture", &budget).unwrap(), Value::Null, &cancel, &budget).unwrap();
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
        for index in 1..=2 {
            let next = reply.next_chunk();
            tokio::pin!(next);
            started(next.as_mut());
            assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(unit(index - 1))).await, HostExchange::More));
            let script = port.call(HostCall::Script { mode: Text::from_str("editoutput", &budget).unwrap(),
                text: Text::from_str("partial", &budget).unwrap() }, &cancel, &budget);
            tokio::pin!(script);
            started(script.as_mut());
            assert!(matches!(timeout(TEST_DEADLINE, observer).await.unwrap().unwrap(), HostExchange::Idle));
            let HostExchange::Call { id: nested, .. } = step(&port, DOCUMENT, false, Some(id), None).await else { panic!("nested editoutput"); };
            observer = Box::pin(port.exchange(DOCUMENT, false, Some(nested), None, PARK));
            started(observer.as_mut());
            let response = part(nested, 0, true, r#"{"ok":true}"#);
            assert!(matches!(step(&port, DOCUMENT, false, Some(id), Some(response)).await, HostExchange::Idle));
            assert!(matches!(script.await, HostAnswer::Unchanged));
            assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(unit(index))).await, HostExchange::Idle));
            assert!(matches!(next.await, Ok((Value::Text(_), true))));
        }
        assert!(matches!(step(&port, RELOAD, true, None, None).await, HostExchange::Idle));
        assert!(matches!(reply.next_chunk().await, Err(HostAnswer::Lost)));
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
        let owner = port.call(call(&budget), &cancel, &budget);
        tokio::pin!(owner);
        started(owner.as_mut());
        let (id, _) = take(&port, DOCUMENT).await;
        for text in [r#"{"ok":true,"value":"#, "duplicate text is ignored"] {
            let answer = part(id, 0, false, text);
            assert!(matches!(step(&port, DOCUMENT, true, Some(id), Some(answer)).await, HostExchange::More));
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
    }

    #[tokio::test]
    async fn replacing_a_document_loses_its_delivered_call_instead_of_replaying_it() {
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let owner = port.call(call(&budget), &cancel, &budget);
        tokio::pin!(owner);
        started(owner.as_mut());
        let (id, _) = take(&port, DOCUMENT).await;
        let old = port.exchange(DOCUMENT, false, Some(id), None, PARK);
        tokio::pin!(old);
        started(old.as_mut());

        let answer = part(id, 0, true, r#"{"ok":true,"value":"different document"}"#);
        assert!(matches!(step(&port, RELOAD, true, None, Some(answer)).await, HostExchange::Idle));
        assert!(matches!(timeout(TEST_DEADLINE, old).await.unwrap().unwrap(), HostExchange::Closed));
        assert!(matches!(owner.await, HostAnswer::Lost));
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
            texts: vec![Text::from_str(text, &budget).unwrap()], finish_on_stop: true }, &cancel, &budget);
        for last in [0, 1] {
            let detached = {
                let first = embed("detached");
                tokio::pin!(first);
                started(first.as_mut());
                take(&port, DOCUMENT).await.0
            };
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
            assert!(matches!(exchange(stale()), HostExchange::Call { id, .. } if id == current));
            let reply = part(current, 0, true, r#"{"ok":true,"value":"current"}"#);
            assert!(matches!(step(&port, DOCUMENT, true, Some(current), Some(reply)).await, HostExchange::Idle));
            assert!(matches!(later.await, HostAnswer::Value(Value::Text(value)) if value.as_unicode() == Some("current")));
        }
    }

    #[tokio::test]
    async fn cancellation_wakes_an_observer_and_late_answers_cannot_revive_the_call() {
        let port = HostPort::default();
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


    #[tokio::test(start_paused = true)]
    async fn send_inlay_waits_through_active_polls_but_loses_a_silent_page() {
        let port = HostPort::default();
        let cancel = Cancellation::new();
        let budget = budget(&cancel);
        let call = HostCall::InlayCaption(Text::from_str("photo", &budget).unwrap());
        let owner = port.call(call, &cancel, &budget);
        tokio::pin!(owner);
        started(owner.as_mut());
        let (id, _) = take(&port, DOCUMENT).await;
        for _ in 0..5 {
            tokio::time::advance(PARK).await;
            started(owner.as_mut());
            assert!(matches!(step(&port, DOCUMENT, false, Some(id), None).await, HostExchange::Idle));
        }
        tokio::time::advance(PARK * 4).await;
        assert!(matches!(timeout(TEST_DEADLINE, owner).await.unwrap(), HostAnswer::Lost));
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
        assert!(matches!(port.call_limited(HostCall::ReplacerBefore { mode: mode(), messages }, &cancel, &budget, 1024, None).await, HostAnswer::Limit));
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
            (PageCall::Input(text("name?")), json!({ "kind": "dialog", "type": "input", "msg": "name?" })),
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
            let question = port.open_dialog(PageCall::Input(Value::Null), &cancel, &budget);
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
        let owner = port.call(HostCall::Dialog(PageCall::Input(message)), &cancel, &budget);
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
