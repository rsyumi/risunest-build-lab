//! Where a reply is offered, stored and settled.

use super::*;
use std::future::Future;
use tokio::sync::SetOnce;

pub(super) enum Offered { Committed(OutputReceipt), Uncommitted { closed: bool }, Unresolved }

// Everything an offered output needs to be written again once its first write is known not to have landed.
pub(super) struct OfferWrite { pub(super) checkpoint: Checkpoint, pub(super) output_hash: String, pub(super) inlays: Vec<String>, pub(super) streaming: bool, pub(super) reply: Option<OfferReply> }

// An IGP append only extends the stored message, so it carries none.
pub(super) struct OfferReply { effects: PreparedVariablePlan, info: OutputInfo, rows: CheckpointRows }

impl OfferWrite {
    // Finished choices rewrite the first one where it is already stored. A reply without text has no choices.
    #[allow(clippy::too_many_arguments)]
    fn reply(sequence: u64, first: Option<OutputReceipt>, role: ir::chat::MessageRole, text: Option<String>, variants: Vec<String>,
        effects: PreparedVariablePlan, info: OutputInfo, inlays: Vec<String>, streaming: bool) -> Self {
        let (sequence, rows) = match first {
            Some(first) => (2, CheckpointRows::FinalChoices { first, role, variants }),
            None if text.is_some() => (sequence, CheckpointRows::Reply { role, variants }),
            None => (sequence, CheckpointRows::EmptyChoices),
        };
        let checkpoint = Checkpoint { sequence, text: text.unwrap_or_default() };
        let output_hash = rows.hash(&checkpoint.text);
        Self { checkpoint, output_hash, inlays, streaming, reply: Some(OfferReply { effects, info, rows }) }
    }

    pub(super) fn run(&self, store: &mut PersistentStore, owner: &Owner, late: bool) -> StoreResult<Offered> {
        let Some(reply) = &self.reply else {
            // Update the same message, retaining its metadata, without repeating output effects or tool records.
            let written = store.generation_append_igp(owner, &self.checkpoint, &self.inlays);
            return offered(store, owner, self.checkpoint.sequence, &self.output_hash, &written);
        };
        offer_segment(store, owner, &self.checkpoint, &self.output_hash, &reply.effects, &reply.info, self.streaming,
            reply.rows.clone(), &self.inlays, late)
    }

    // The exact receipt decides first, so an output that landed without its acknowledgement is never written twice.
    pub(super) fn resolve(&self, store: &mut PersistentStore, owner: &Owner) -> StoreResult<Offered> {
        match self.landed(store, owner)? {
            Offered::Uncommitted { closed: false } => {}
            resolved => return Ok(resolved),
        }
        // A write the store refuses for good, as for a deleted image, ends the offer.
        match self.run(store, owner, true) {
            Err(StoreError::Validation { .. }) => self.landed(store, owner),
            written => written,
        }
    }

    fn landed(&self, store: &mut PersistentStore, owner: &Owner) -> StoreResult<Offered> {
        let (sequence, hash) = (self.checkpoint.sequence, &self.output_hash);
        let resolution = if self.streaming { store.generation_resolve_stream_output(owner, sequence, hash, false)? }
            else { Some(store.generation_resolve_output(owner, sequence, hash)?) };
        Ok(match resolution {
            Some(OutputResolution::Committed(receipt)) => Offered::Committed(receipt),
            Some(OutputResolution::Uncommitted) => Offered::Uncommitted { closed: false },
            Some(OutputResolution::Unresolved) => Offered::Unresolved,
            // Stop closed the stream, and its closing text settles it.
            None => Offered::Uncommitted { closed: true },
        })
    }

    // `graph` is the pending graph write of the send's tools.
    fn save_held(&self, store: &mut PersistentStore, owner: &Owner, lifecycle_id: &str, graph: Option<&PreparedVariablePlan>) -> bool {
        self.unsaved_reply().is_none_or(|(output, (role, variants))| save_held_reply(store, owner, lifecycle_id, &output, graph,
            (!self.streaming).then_some((role, variants.as_slice()))))
    }

    pub(super) fn unsaved_reply(&self) -> Option<(ClosingOutput, Choices)> {
        let reply = self.reply.as_ref()?;
        let (CheckpointRows::Reply { role, variants } | CheckpointRows::FinalChoices { role, variants, .. }) = &reply.rows else { return None };
        Some((ClosingOutput { text: self.checkpoint.text.as_str().into(), info: reply.info.clone(),
            prepared_inlays: Some(self.inlays.as_slice().into()) }, (*role, variants.clone())))
    }
}

type Choices = (ir::chat::MessageRole, Vec<String>);

// A busy journal takes the reply at a later look. One it refuses is left to the commit.
fn save_held_reply(store: &mut PersistentStore, owner: &Owner, lifecycle_id: &str, output: &ClosingOutput, graph: Option<&PreparedVariablePlan>,
    choices: Option<(ir::chat::MessageRole, &[String])>) -> bool {
    matches!(store.generation_save_reply(owner, lifecycle_id, output, graph, choices), Ok(_) | Err(StoreError::Validation { .. }))
}

// A reply left over from scripts whose write a receive refused, with the failure that ended them unless Stop did. The
// response worker fills it, because Stop drops the offer that waits for the worker.
type RefusedReply = Mutex<Option<(OfferWrite, Option<FailureDescriptor>)>>;

pub(super) struct PendingOffer { pub(super) offer: Arc<OfferWrite>, pub(super) failure: Option<FailureDescriptor>, pub(super) handle: JoinHandle<StoreResult<Offered>> }

pub(super) enum OfferState {
    Idle,
    Pending(PendingOffer),
    Committed { sequence: u64, output_hash: String, receipt: OutputReceipt, failure: Option<FailureDescriptor> },
    Uncommitted,
    Unresolved { offer: Arc<OfferWrite>, failure: Option<FailureDescriptor> },
}

pub(super) fn offered(store: &mut PersistentStore, owner: &Owner, sequence: u64, output_hash: &str, written: &StoreResult<Status>) -> StoreResult<Offered> {
    // Nothing refused the output itself, so its owner keeps it for another write.
    if written.as_ref().is_err_and(StoreError::is_busy) { return Ok(Offered::Unresolved); }
    let closed = matches!(written, Err(error) if is_code(error, "execution-closed"));
    Ok(match store.generation_resolve_output(owner, sequence, output_hash)? {
        OutputResolution::Committed(receipt) => Offered::Committed(receipt),
        OutputResolution::Uncommitted => Offered::Uncommitted { closed },
        OutputResolution::Unresolved => Offered::Unresolved,
    })
}

// One segment admits the checkpoint and resolves its exact receipt; the store gate is its linearization point.
// A `late` buffered reply had arrived before a Stop that came while its write was held up, so Stop does not drop it.
#[allow(clippy::too_many_arguments)]
fn offer_segment(store: &mut PersistentStore, owner: &Owner, checkpoint: &Checkpoint, output_hash: &str,
    effects: &PreparedVariablePlan, info: &OutputInfo, streaming: bool, rows: CheckpointRows, inlays: &[String], late: bool) -> StoreResult<Offered> {
    if !streaming {
        let written = store.generation_output_commit_with_inlays(owner, checkpoint, effects, info, rows, inlays, late);
        return offered(store, owner, checkpoint.sequence, output_hash, &written);
    }
    Ok(match store.generation_offer_stream_output(owner, checkpoint, output_hash, effects, info, rows, inlays)? {
        Some(OutputResolution::Committed(receipt)) => Offered::Committed(receipt),
        Some(OutputResolution::Uncommitted) => Offered::Uncommitted { closed: false },
        Some(OutputResolution::Unresolved) => Offered::Unresolved,
        None => Offered::Uncommitted { closed: true },
    })
}

// The first choice must be durable before the next host call. Resolve a lost acknowledgement by
// its exact receipt without replaying the write. Neither outcome decides terminal delivery. `refused` tells that a
// receive kept the write out, so nothing landed.
#[allow(clippy::too_many_arguments)]
fn offer_first_choice(access: &dyn OwnerStore, receive: &ReceiveWait, owner: &Owner, cancel: &Cancellation, text: &str, effects: &PreparedVariablePlan,
    info: &OutputInfo, streaming: bool, rows: CheckpointRows, inlays: &[String], refused: &Cell<bool>,
    save: impl FnMut(&mut PersistentStore) -> bool) -> Result<OutputReceipt, Refusal> {
    let checkpoint = Checkpoint { sequence: 1, text: text.to_owned() };
    let hash = rows.hash(text);
    let offered = receive.run_held(access, save, |store, late| {
        if cancel.is_cancelled() && !late { return Ok(Offered::Uncommitted { closed: true }); }
        offer_segment(store, owner, &checkpoint, &hash, effects, info, streaming, rows, inlays, late)
    });
    match offered {
        Ok(Offered::Committed(receipt)) => Ok(receipt),
        Ok(Offered::Uncommitted { closed: true }) => Err(Refusal::Cancelled),
        Ok(Offered::Uncommitted { closed: false }) => Err(Refusal::Failed(descriptor("consumer", None, Some("offer")))),
        Ok(Offered::Unresolved) | Err(_) => match run_segment(access, |store| {
            if streaming { store.generation_resolve_stream_output(owner, checkpoint.sequence, &hash, true) }
            else { store.generation_resolve_output(owner, checkpoint.sequence, &hash).map(Some) }
        }) {
            Ok(Some(OutputResolution::Committed(receipt))) => Ok(receipt),
            Ok(None) => Err(Refusal::Cancelled),
            resolved => {
                refused.set(matches!((&offered, resolved), (Ok(Offered::Unresolved), Ok(Some(OutputResolution::Uncommitted)))));
                if refused.get() && cancel.is_cancelled() { return Err(Refusal::Cancelled); }
                Err(Refusal::Failed(descriptor("consumer", Some("delivery-unknown"), Some("offer"))))
            }
        },
    }
}

// The response worker is the only writer. A dropped offer still needs its latest durable choice.
pub(super) type FirstChoice = Mutex<Option<OutputReceipt>>;

pub(super) fn first_receipt(first: &FirstChoice) -> Option<OutputReceipt> {
    first.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

// A refresh can commit effects or variants without changing the text or the sequence.
// The previous receipt cannot prove this write, even after a lost acknowledgement.
fn record_first(first: &FirstChoice, receipt: OutputReceipt) -> Result<(), Refusal> {
    let mut saved = first.lock().unwrap_or_else(PoisonError::into_inner);
    if receipt.source_sequence != 1 || saved.as_ref().is_some_and(|prior| prior.request_id == receipt.request_id) {
        return Err(Refusal::Failed(descriptor("store", Some("output-evidence-unavailable"), Some("output"))));
    }
    *saved = Some(receipt);
    Ok(())
}

// Answers whether it stored anything. Only a write that is not `awaited` can answer that a held store kept it out.
#[allow(clippy::too_many_arguments)]
fn commit_listener(access: &dyn OwnerStore, receive: &ReceiveWait, owner: &Owner, cancel: &Cancellation, first: &FirstChoice,
    effects: &PreparedVariablePlan, text: Option<&str>, awaited: bool, records: &[(String, serde_json::Value)], inlays: &[String],
    refused: &Cell<bool>, save: impl FnMut(&mut PersistentStore) -> bool) -> Result<bool, Refusal> {
    let previous = first_receipt(first);
    let evidence = || Refusal::Failed(descriptor("store", Some("output-evidence-unavailable"), Some("output")));
    if previous.is_some() != text.is_some() { return Err(evidence()); }
    let choice = previous.as_ref().zip(text);
    let write = |store: &mut PersistentStore, late: bool| {
        let written = if late || cancel.is_cancelled() { Ok(ListenerCommit::Closed) }
            else { store.generation_commit_listener(owner, effects, choice, records, inlays) };
        // Stop drops the script's write that a receive held up, not the reply.
        refused.set(late && matches!(written, Ok(ListenerCommit::Closed)) || awaited && written.as_ref().is_err_and(StoreError::is_busy));
        written
    };
    let result = if awaited { receive.run_held(access, save, write) } else {
        match receive.run_now(access, |store| write(store, false)).transpose() {
            Some(result) => result,
            None => return Ok(false),
        }
    };
    match (result, choice) {
        (Ok(ListenerCommit::Closed), _) => Err(Refusal::Cancelled),
        (Ok(ListenerCommit::Applied(None)), None) => Ok(true),
        (Ok(ListenerCommit::Applied(Some(receipt))), Some((_, text)))
            if receipt.output_hash == risunest_sync_wire::hash(text.as_bytes()) => record_first(first, receipt).map(|()| true),
        (Ok(_), _) => Err(evidence()),
        (Err(_), _) => {
            // A variable-only refresh can advance the receipt without changing the text.
            // Recover it for terminal reporting only. Never replay the batch or run another hook.
            if let Some((_, text)) = choice {
                let hash = risunest_sync_wire::hash(text.as_bytes());
                if let Ok(OutputResolution::Committed(receipt)) = run_segment(access, |store| store.generation_resolve_output(owner, 1, &hash)) {
                    let _ = record_first(first, receipt);
                }
            }
            Err(Refusal::Failed(descriptor("store", Some("listener-commit"), Some("output"))))
        }
    }
}

pub(super) enum RejectedReply {
    /// The first set of the list that the reply has a character of.
    Banned(String),
    Blank,
}

// The store segment handle lives here, not in the offer future, so a dropped offer is still joined.
pub(super) struct CheckpointSink {
    pub(super) access: Arc<dyn OwnerStore>,
    pub(super) receive: Arc<ReceiveWait>,
    pub(super) owner: Owner,
    pub(super) lifecycle_id: String,
    pub(super) budget: Budget,
    pub(super) cancel: Cancellation,
    pub(super) response: Option<Arc<owner_response::Response>>,
    pub(super) igp: Option<(Arc<owner_response::Response>, Vec<String>)>,
    pub(super) stream: Option<StreamingOutput>,
    pub(super) continued_message_id: Option<String>,
    pub(super) max_output_bytes: usize,
    pub(super) state: OfferState,
    // The first choice can survive cancellation of the response worker. It cannot complete the send.
    pub(super) first_choice: Arc<FirstChoice>,
    pub(super) refused_reply: Arc<RefusedReply>,
    pub(super) live: Arc<()>,
    pub(super) worker_done: Option<tokio::sync::oneshot::Receiver<()>>,
    pub(super) pending_count: Option<Box<super::output_count::OutputCount>>,
    pub(super) follow_up: Option<FollowUp>,
    pub(super) resend_chat: bool,
    pub(super) refusal: Option<Diagnostic>,
    pub(super) after_request: bool,
    pub(super) bans: Bans,
    /// Whether the reply of the current model is held against `bans`.
    pub(super) checks_bans: bool,
    pub(super) rejected: Option<RejectedReply>,
    pub(super) fallback_blank: bool,
    pub(super) base_label: Option<String>,
    pub(super) accepted: bool,
    pub(super) host_port: Option<Arc<HostPort>>,
    pub(super) transport: TransportLimits,
    // The row's generation metadata; stage 3 runs from the dispatch claim to each offer.
    pub(super) info: OutputInfo,
    pub(super) dispatched: Instant,
    pub(super) emotions: Vec<String>,
    pub(super) emotion_view: Option<Box<super::emotion::Pending>>,
    // The plugin message of a committed fallback row's failure.
    pub(super) failure_message: Option<Vec<u16>>,
    // Tool records travel with the first durable listener edits or the output row.
    pub(super) tool_calls: Option<Arc<ToolCallRecords>>,
    pub(super) images: Option<Arc<super::gemini_images::Writer>>,
    pub(super) prepared_inlays: Option<Arc<[String]>>,
}

pub(super) struct StreamingOutput {
    pub(super) latest: Arc<LiveOutput>,
    pub(super) preview: Option<StreamPreview>,
    pub(super) preview_graph: Weak<PreparedVariablePlan>,
    pub(super) terminal_repeat: bool,
    pub(super) lua_edit_output: bool,
    // When the next snapshot is processed while a display read waits for it.
    pub(super) ready_at: tokio::time::Instant,
    // When it is due without one. A send with `editoutput` handlers then keeps the text as it came: they run on demand.
    pub(super) idle_at: tokio::time::Instant,
    // Whether the due snapshot is one that no read waits for.
    pub(super) unread: bool,
    // Whether the last snapshot was only kept, so that a read still has it processed.
    pub(super) kept: bool,
    pub(super) pass: Option<RunningPass>,
    // The text a continued row starts with, once the first pass has read it. No other reply has one.
    pub(super) prefix: Arc<SetOnce<Option<Arc<Text>>>>,
}

/// A run of the output scripts beside the reading of the stream. There is one at a time.
pub(super) struct RunningPass {
    answer: PassAnswer,
    start: tokio::time::Instant,
    // Whether the text is only kept for a pass that a read or Stop asks for.
    kept: bool,
    // Whether newer text is kept already.
    overtaken: bool,
}

type PassAnswer = tokio::sync::oneshot::Receiver<Result<(Option<StreamPreview>, Result<StreamPass, Refusal>), Refusal>>;

enum StreamPass {
    Processed(String, Vec<String>),
    /// The received text of a send whose scripts cannot run.
    Withheld(String),
    /// The received text, for handlers that run once a read or Stop asks for it.
    Kept(String),
}

/// Waits for `answer` of the scripts that started at `start`. An app that ends meanwhile stores the text kept for it, once
/// that has waited for longer than the text of a stream does otherwise.
async fn attend<T>(live: &LiveOutput, start: tokio::time::Instant, answer: impl Future<Output = T>) -> T {
    tokio::pin!(answer);
    let mut idle = start + STREAM_IDLE_INTERVAL;
    loop {
        tokio::select! { biased;
            answer = &mut answer => return answer,
            () = live.wait_overdue(idle, idle.max(start + STREAM_CHECKPOINT_INTERVAL)) => live.overdue(),
        }
        idle = tokio::time::Instant::now() + STREAM_IDLE_INTERVAL;
    }
}

impl StreamingOutput {
    // Each published write has its own plan. Reapplying it on every delta would undo later plugin edits.
    fn graph_update(&mut self, records: Option<&ToolCallRecords>) -> Option<Arc<PreparedVariablePlan>> {
        let graph = records?.graph()?;
        let current = Arc::downgrade(&graph);
        if self.preview.is_some() && self.preview_graph.ptr_eq(&current) { return None; }
        self.preview_graph = current;
        Some(graph)
    }
}

pub(super) async fn checkpoint_stream(access: Arc<dyn OwnerStore>, owner: Owner, lifecycle_id: String,
    latest: Arc<LiveOutput>, interval: Duration) {
    let mut handled = 0;
    let mut due = None;
    while latest.wait_for_publication(handled).await {
        let deadline = due.unwrap_or_else(|| tokio::time::Instant::now() + interval);
        tokio::select! { biased;
            _ = latest.wait_closed() => return,
            _ = tokio::time::sleep_until(deadline) => {}
        }
        let (owner, lifecycle_id, latest) = (owner.clone(), lifecycle_id.clone(), latest.clone());
        let result = joined(segment(&access, move |store| {
            // Coalesce through store admission, which may lag behind the checkpoint deadline.
            let Some((sequence, output, variables)) = latest.checkpoint_snapshot() else { return Ok(None); };
            store.generation_save_stream_partial(&owner, &lifecycle_id, sequence, &output, variables.as_deref())?;
            Ok(Some(sequence))
        })).await;
        due = Some(tokio::time::Instant::now() + interval);
        match result {
            Ok(Some(sequence)) => handled = sequence,
            Ok(None) => return,
            // Keep the dirty sequence eligible after a busy store or a lost acknowledgement.
            Err(_) => {}
        }
    }
}

pub(in crate::native_generation) fn delivered_text(scope: &str, ticket: &Ticket, stream: &Arc<LiveOutput>, sequence: u64) -> Option<Arc<str>> {
    let registry = registry();
    let entry = registry.entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket)?;
    if !Arc::ptr_eq(entry.stream.as_ref()?, stream) { return None; }
    let text = stream.delivered(sequence)?;
    // A user Stop keeps the final frame visible, but can remain the first reason after authority is lost.
    if entry.live.strong_count() == 0 || entry.hard_cancel.is_cancelled() || entry.reason.is_some_and(|reason| reason != CancelReason::User) { return None; }
    Some(text)
}

pub(in crate::native_generation) fn stream_output(scope: &str, ticket: &Ticket) -> Option<Arc<LiveOutput>> {
    let registry = registry();
    let entry = registry.entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket)?;
    // Keep rejected targets off the page. An accepted batch also needs its initial row and timestamp.
    if entry.stream_pending { None } else { entry.stream.clone() }
}

pub(super) fn response_context(result: StoreResult<Option<(super::inputs::PreparationSnapshot, u64)>>)
    -> Result<(super::inputs::PreparationSnapshot, u64), Refusal> {
    match result {
        Ok(Some(context)) => Ok(context),
        // The store read uses the same owner and target fences as the terminal segment.
        Ok(None) => Err(Refusal::Cancelled),
        Err(_) => Err(Refusal::Failed(descriptor("store", Some("response-context"), Some("output")))),
    }
}

fn worker_fault() -> Refusal { Refusal::Failed(descriptor("stage", Some("response-worker"), Some("output"))) }

impl CheckpointSink {
    fn accept_reply(&self, publish_stream: bool) {
        let mut registry = registry();
        let Some(entry) = registry.entries.iter_mut().find(|entry| entry.lifecycle_id == self.lifecycle_id
            && entry.owner.ticket == self.owner.ticket) else { return };
        if publish_stream && entry.stream_pending && self.stream.as_ref().is_some_and(|stream|
            entry.stream.as_ref().is_some_and(|output| Arc::ptr_eq(output, &stream.latest))) {
            entry.stream_pending = false;
            drop(registry);
            super::commands::changed();
        }
    }

    pub(super) fn offered(&self, outcome: &transport::Outcome) -> bool {
        self.accepted || self.response.is_none() || self.refusal.is_some() || !matches!(self.state, OfferState::Idle)
            || outcome.last_accepted.is_some() || outcome.in_flight.is_some()
            || matches!(outcome.settlement, Settlement::Failed(Failure::DeliveryUnknown))
    }

    fn reject_reply(&mut self, value: &ir::Value, replacement: &AfterRequest) -> Result<Option<RejectedReply>, Refusal> {
        let coerced;
        let banned = if self.checks_bans { self.bans.current() } else { Arc::default() };
        // The ban regexp coerces non-string values. Only a successful text reply can be blank.
        let (text, valid) = match replacement {
            AfterRequest::Replace(text) => (text, true),
            AfterRequest::Fallback(text) => (text, false),
            AfterRequest::Unchanged => match value {
                ir::Value::Text(text) => (text, true),
                _ if banned.is_empty() => return Ok(None),
                _ => {
                    coerced = value.to_text(&self.budget).map_err(|error| owner_response::stage_error(error.into()))?;
                    (&coerced, false)
                }
            },
        };
        if let Some(set) = banned.find(text, &self.budget).map_err(owner_response::stage_error)? {
            return Ok(Some(RejectedReply::Banned(set.to_owned())));
        }
        if valid && (self.fallback_blank || self.base_label.is_some()) {
            self.budget.work(text.len_units()).map_err(|error| owner_response::stage_error(error.into()))?;
            if text.units().all(ir::text::is_whitespace) {
                if self.fallback_blank {
                    if !self.published_image() && !self.tool_calls.as_ref().is_some_and(|calls| calls.tools_ran()) {
                        return Ok(Some(RejectedReply::Blank));
                    }
                } else if let Some(label) = self.base_label.take() {
                    // A trailing blank returns the original response without the explicit target's label.
                    self.info.model = label;
                }
            }
        }
        Ok(None)
    }

    /// Whether a reply of the current model can still be rejected for its characters.
    pub(super) fn can_reject(&self) -> bool { self.checks_bans && self.bans.can_reject() }

    pub(super) fn published_image(&self) -> bool {
        self.images.as_ref().is_some_and(|writer| !writer.ids.lock().unwrap_or_else(PoisonError::into_inner).is_empty())
    }

    // The regex and CBS passes can recurse independently of the async transport stack.
    pub(super) async fn response_worker<T: Send + 'static>(&mut self, work: impl FnOnce() -> Result<T, Refusal> + Send + 'static)
        -> Result<T, Refusal> {
        let start = tokio::time::Instant::now();
        let answer = self.spawn_response_worker(work)?;
        match &self.stream {
            Some(stream) => attend(&stream.latest, start, answer).await,
            None => answer.await,
        }.map_err(|_| worker_fault())?
    }

    fn spawn_response_worker<T: Send + 'static>(&mut self, work: impl FnOnce() -> Result<T, Refusal> + Send + 'static)
        -> Result<tokio::sync::oneshot::Receiver<Result<T, Refusal>>, Refusal> {
        let (sender, answer) = tokio::sync::oneshot::channel();
        // Even a single buffered reply can checkpoint Lua edits before another listener.
        let (done, wait) = tokio::sync::oneshot::channel::<()>();
        self.worker_done = Some(wait);
        let worker_guard = (self.live.clone(), done);
        let runtime = tokio::runtime::Handle::current();
        std::thread::Builder::new().name("risunest-response".into()).stack_size(8 * 1024 * 1024)
            .spawn(move || {
                let _entered = runtime.enter();
                let _ = sender.send(work());
                drop(worker_guard);
            }).map_err(|_| worker_fault())?;
        Ok(answer)
    }

    fn refuse(&mut self, error: Refusal) -> OfferResult {
        match error {
            Refusal::Cancelled => OfferResult::Rejected(ConsumerStop::Cancelled),
            Refusal::Failed(failure) => {
                // A failed plugin call leaves what the route shows for it.
                let message = self.failure_message.take().or_else(|| owner_response::lost_message(&failure));
                self.refusal = Some(Diagnostic { failure, message, prefix: None });
                OfferResult::Rejected(ConsumerStop::Failed)
            }
        }
    }

    fn plugin_handlers(&self) -> bool { self.response.as_ref().is_some_and(|response| response.has_edit_output()) }

    fn handlers(&self) -> bool { self.stream.as_ref().is_some_and(|stream| stream.lua_edit_output) || self.plugin_handlers() }

    fn stopping(&self) -> bool { self.stream.as_ref().is_some_and(|stream| stream.latest.stopping()) }

    /// Keeps `value` beside a pass that still runs on earlier text.
    fn keep_newest(&mut self, value: &ir::Value, idle: bool) {
        let plugins = self.plugin_handlers();
        let Some(stream) = &mut self.stream else { return };
        stream.kept = true;
        let Some(prefix) = stream.prefix.get() else { return };
        // Text that cannot be stored as it came is left to the pass that follows, which says why.
        if let Ok(text) = owner_response::withheld_text(prefix.as_deref(), value, *self.budget.limits(), &self.cancel, self.max_output_bytes) {
            stream.latest.keep_newest(text, idle);
            if let Some(pass) = &mut stream.pass { pass.overtaken = true; }
            if plugins { stream.latest.leave_pass(!idle); }
        }
    }

    /// Starts the output scripts on `snapshot`, whose answer [`Self::take_pass`] publishes. While they still run on earlier
    /// text, this one is only kept.
    fn begin_pass(&mut self, snapshot: Arc<Snapshot>) -> Result<(), Refusal> {
        let start = tokio::time::Instant::now();
        let (handlers, plugins) = (self.handlers(), self.plugin_handlers());
        let stream = self.stream.as_mut().expect("stream pacing requires live output");
        if stream.pass.is_some() {
            stream.idle_at = start + STREAM_IDLE_INTERVAL;
            self.keep_newest(&snapshot.value, true);
            return Ok(());
        }
        let lua_edit_output = stream.lua_edit_output;
        let unread = std::mem::take(&mut stream.unread);
        // Stop has a Lua listener answer for the whole text. The page stops serving its plugins before Stop arrives here.
        let kept = handlers && if stream.latest.stopping() { plugins } else { unread };
        // A kept snapshot leaves a published write to the pass that follows it.
        let mut graph = if kept && stream.preview.is_some() { None } else { stream.graph_update(self.tool_calls.as_deref()) };
        let preview = stream.preview.take();
        let previous = if handlers { stream.latest.newest() } else { None };
        let (cancel, limits, maximum) = (self.cancel.clone(), *self.budget.limits(), self.max_output_bytes);
        let setup = preview.is_none().then(|| {
            let response = self.response.as_ref().expect("stream owner retains its response context").clone();
            (response, self.access.clone(), self.owner.clone(), self.host_port.clone(), self.tool_calls.clone())
        });
        let latest = stream.latest.clone();
        if let Some((response, ..)) = &setup {
            stream.prefix = Arc::default();
            if !response.continues() { let _ = stream.prefix.set(None); }
        }
        let known = stream.prefix.clone();
        if !kept { latest.begin_pass(); }
        let answer = self.spawn_response_worker(move || {
            let mut preview = match setup {
                Some((response, access, owner, port, records)) => {
                    let followed = response.followed_preset();
                    let (mut current, time) = response_context(run_segment(&*access, move |store|
                        store.generation_live_response_snapshot(&owner, followed.as_deref())))?;
                    if let Some((graph, records)) = graph.take().zip(records) {
                        if !records.retired_graph(&graph) { tools::GraphMem::overlay(&graph, &mut current); }
                    }
                    match response.preview(current, time, limits, &cancel, port, lua_edit_output)? {
                        Previewed::Ready(preview) => {
                            let _ = known.set(preview.shared_prefix());
                            preview
                        }
                        Previewed::Withheld(prefix) => {
                            let _ = known.set(prefix.clone());
                            return owner_response::withheld_text(prefix.as_deref(), &snapshot.value, limits, &cancel, maximum)
                                .map(|text| (None, Ok(StreamPass::Withheld(text))));
                        }
                    }
                }
                None => preview.expect("a stream observes through a ready preview"),
            };
            let received = |preview: &StreamPreview| owner_response::withheld_text(preview.prefix(), &snapshot.value, limits, &cancel, maximum);
            if kept {
                let text = received(&preview)?;
                return Ok((Some(preview), Ok(StreamPass::Kept(text))));
            }
            // What scripts that do not end in time leave to Stop. It does not wait for plugins, which the page stopped serving.
            match received(&preview) {
                Ok(text) => latest.keep(text),
                Err(error) if handlers => return Err(error),
                Err(_) => {}
            }
            if plugins { latest.leave_pass(false); }
            let result = preview.process(&snapshot.value, maximum, previous.as_deref(), graph.as_deref());
            // A page that is gone costs the scripts, not the rest of the paid stream. The last pass reports it.
            if matches!(&result, Err(Refusal::Failed(failure)) if owner_response::lost_page(failure)) {
                return received(&preview).map(|text| (None, Ok(StreamPass::Withheld(text))));
            }
            Ok((Some(preview), result.map(|(text, names)| StreamPass::Processed(text, names))))
        })?;
        let stream = self.stream.as_mut().expect("stream remained live as its pass started");
        stream.kept = kept;
        stream.idle_at = start + STREAM_IDLE_INTERVAL;
        stream.pass = Some(RunningPass { answer, start, kept, overtaken: false });
        Ok(())
    }

    /// Publishes what the running pass answered.
    fn take_pass(&mut self, answer: <PassAnswer as Future>::Output) -> Result<(), Refusal> {
        let handlers = self.handlers();
        let pass = self.stream.as_mut().and_then(|stream| stream.pass.take()).expect("an answer belongs to the running pass");
        let (preview, answer) = answer.map_err(|_| worker_fault())??;
        let answer = match answer {
            Ok(answer) => answer,
            Err(error) => {
                self.failure_message = preview.and_then(|mut preview| preview.take_message());
                return Err(error);
            }
        };
        if self.cancel.is_cancelled() { return Err(Refusal::Cancelled); }
        let stream = self.stream.as_mut().expect("stream remained live during its preview");
        let open = match answer {
            StreamPass::Processed(text, names) => {
                let inlays = self.host_port.as_deref().map(HostPort::take_prepared_inlays).unwrap_or_default();
                stream.latest.publish_pass(text, names, &inlays)
            }
            StreamPass::Withheld(text) => stream.latest.withhold(text),
            StreamPass::Kept(_) if pass.overtaken => true,
            StreamPass::Kept(text) => stream.latest.keep_newest(text, true),
        };
        if !open { return Err(Refusal::Cancelled); }
        stream.preview = preview;
        let now = tokio::time::Instant::now();
        let cost = now - pass.start;
        if !pass.kept {
            stream.latest.processed();
            stream.ready_at = pass.start + STREAM_DISPLAY_INTERVAL.max(cost.saturating_mul(2));
        }
        stream.idle_at = now + if handlers { STREAM_IDLE_INTERVAL } else { STREAM_IDLE_INTERVAL.max(cost) };
        Ok(())
    }

    async fn finish_pass(&mut self) -> Result<(), Refusal> {
        let Some(stream) = &mut self.stream else { return Ok(()) };
        let Some(pass) = &mut stream.pass else { return Ok(()) };
        let answer = attend(&stream.latest, pass.start, &mut pass.answer).await;
        self.take_pass(answer)
    }

    /// Waits for the running pass, after which the scripts can start on `newest`. That is kept meanwhile.
    async fn finish_before(&mut self, newest: &ir::Value) -> Result<(), Refusal> {
        while let Some(stream) = &mut self.stream {
            let Some(pass) = &mut stream.pass else { return Ok(()) };
            if stream.prefix.initialized() {
                self.keep_newest(newest, false);
                // Its plugins do not end any more.
                if self.stopping() && self.plugin_handlers() { return self.hold_stopped(true).await; }
                return self.finish_pass().await;
            }
            // The first pass has yet to read what the continued row starts with.
            tokio::select! { biased;
                answer = &mut pass.answer => self.take_pass(answer)?,
                _ = stream.prefix.wait() => {}
            }
        }
        Ok(())
    }

    /// After the last pass of a stream or a round. `stopping` tells that the stream ended for a Stop, whose cancel follows.
    async fn hold_stopped(&mut self, stopping: bool) -> Result<(), Refusal> {
        let Some(stream) = &self.stream else { return Ok(()) };
        if stopping {
            // Stop ends the reply with this text. The request is gone, so the reply also ends without it.
            stream.latest.leave_pass(true);
            let _ = tokio::time::timeout(STREAM_STOP_LIMIT, self.cancel.cancelled()).await;
            return Err(Refusal::Cancelled);
        }
        // Stop can have waited for this pass, and the tools of a finished round follow it.
        stream.latest.hold_for_cancel(&self.cancel).await;
        if self.cancel.is_cancelled() { Err(Refusal::Cancelled) } else { Ok(()) }
    }

    /// Runs the output scripts on `snapshot` once those on earlier text have ended, and waits for them.
    async fn observe(&mut self, snapshot: Arc<Snapshot>) -> Result<(), Refusal> {
        let stopping = self.stopping();
        self.finish_before(&snapshot.value).await?;
        self.begin_pass(snapshot)?;
        self.finish_pass().await?;
        self.hold_stopped(stopping).await
    }

    async fn end_running(&mut self, newest: Option<Arc<Snapshot>>) -> Result<(), Refusal> {
        let Some(snapshot) = newest else {
            let stopping = self.stopping();
            self.finish_pass().await?;
            return self.hold_stopped(stopping).await;
        };
        let Some(stream) = &mut self.stream else { return Ok(()) };
        if stream.pass.is_some() { return self.finish_before(&snapshot.value).await; }
        stream.unread = true;
        self.begin_pass(snapshot)?;
        self.finish_pass().await
    }

    fn observed(&mut self, result: Result<(), Refusal>) -> OfferResult {
        match result {
            Ok(()) => OfferResult::Observed,
            Err(error) => self.refuse(error),
        }
    }

    async fn resolve_pending(&mut self) -> OfferResult {
        let OfferState::Pending(pending) = &mut self.state else { return OfferResult::Unknown };
        let joined = joined_ref(&mut pending.handle).await;
        let OfferState::Pending(PendingOffer { offer, failure, .. }) = std::mem::replace(&mut self.state, OfferState::Idle) else {
            return OfferResult::Unknown;
        };
        match joined {
            Ok(Offered::Committed(receipt)) => {
                self.state = OfferState::Committed { sequence: offer.checkpoint.sequence, output_hash: offer.output_hash.clone(), receipt, failure };
                OfferResult::Accepted
            }
            Ok(Offered::Uncommitted { closed }) => {
                self.uncommitted(failure);
                OfferResult::Rejected(if closed { ConsumerStop::Cancelled } else { ConsumerStop::Failed })
            }
            Ok(Offered::Unresolved) | Err(_) => {
                self.state = OfferState::Unresolved { offer, failure };
                OfferResult::Unknown
            }
        }
    }

    // Stop can drop a transport offer. Count the reply only after the store has proved its commit.
    pub(super) async fn run_output_count(&mut self) {
        let OfferState::Committed { failure, .. } = &mut self.state else { return };
        if failure.is_some() { return; }
        let Some(count) = self.pending_count.take() else { return };
        let result = tokio::select! { biased;
            _ = self.cancel.cancelled() => return,
            result = super::output_count::send(*count, self.transport, &self.cancel) => result,
        };
        if self.cancel.is_cancelled() { return; }
        match result {
            Ok(follow_up) => self.follow_up = follow_up,
            Err(error) => *failure = Some(error),
        }
    }

    // Joins a segment left by a dropped offer, then settles an unknown outcome once by exact resolution. An output
    // that did not land is written again.
    pub(super) async fn join(&mut self) {
        // The transport can fail while the scripts still run on its text.
        let cancel = self.cancel.clone();
        let ended = tokio::select! { biased;
            _ = cancel.cancelled() => Ok(()),
            ended = self.finish_pass() => ended,
        };
        if let Err(error) = ended { self.refuse(error); }
        if let Some(done) = self.worker_done.take() {
            let _ = done.await;
        }
        if matches!(self.state, OfferState::Pending(_)) { self.resolve_pending().await; }
        let refused = self.refused_reply.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let (OfferState::Idle, Some((offer, failure))) = (&self.state, refused) {
            self.state = OfferState::Unresolved { offer: Arc::new(offer), failure };
        }
        let OfferState::Unresolved { offer, .. } = &self.state else { return };
        let (owner, saved, offer) = (self.owner.clone(), self.save_held(offer), offer.clone());
        let resolved = joined(self.receive.segment_held(&self.access, saved, move |store, _| offer.resolve(store, &owner))).await;
        let OfferState::Unresolved { offer, failure } = std::mem::replace(&mut self.state, OfferState::Idle) else { return };
        self.state = match resolved {
            Ok(Offered::Committed(receipt)) => OfferState::Committed {
                sequence: offer.checkpoint.sequence, output_hash: offer.output_hash.clone(), receipt, failure },
            Ok(Offered::Uncommitted { .. }) => return self.uncommitted(failure),
            Ok(Offered::Unresolved) | Err(_) => OfferState::Unresolved { offer, failure },
        };
    }

    pub(super) fn tool_graph(&self) -> Option<Arc<PreparedVariablePlan>> { self.tool_calls.as_ref().and_then(|records| records.graph()) }

    fn save_held(&self, offer: &Arc<OfferWrite>) -> impl FnMut(&mut PersistentStore) -> bool + Send + 'static {
        let (offer, owner, id, graph) = (offer.clone(), self.owner.clone(), self.lifecycle_id.clone(), self.tool_graph());
        move |store| offer.save_held(store, &owner, &id, graph.as_deref())
    }

    // A reply that failed its scripts and could not be stored either ends with the first reason.
    fn uncommitted(&mut self, failure: Option<FailureDescriptor>) {
        self.state = OfferState::Uncommitted;
        if let Some(failure) = failure {
            let message = self.failure_message.take();
            self.refusal.get_or_insert(Diagnostic { failure, message, prefix: None });
        }
    }
}

async fn joined_ref<T>(handle: &mut JoinHandle<StoreResult<T>>) -> StoreResult<T> {
    handle.await.unwrap_or_else(|_| Err(invalid("segment-failed")))
}

#[async_trait]
impl OutputSink for CheckpointSink {
    fn stream_opened(&mut self) {
        self.accepted = true;
        self.accept_reply(true);
    }

    fn plugin_provider(&mut self, provider: serde_json::Value) { self.info.plugin_provider = Some(provider); }

    async fn batch_created(&mut self) -> Result<(), ConsumerStop> {
        self.accepted = true;
        self.accept_reply(false);
        let stream = self.stream.as_ref().ok_or(ConsumerStop::Failed)?;
        // Continue already has a row. A Stop before the batch result must leave it untouched.
        if self.continued_message_id.is_some() { return Ok(()); }
        let (latest, id) = (stream.latest.clone(), self.lifecycle_id.clone());
        let (owner, info) = (self.owner.clone(), self.info.clone());
        // The empty row exists before the first poll. Do not run output scripts until the stream supplies a snapshot.
        match joined(segment(&self.access, move |store| {
            let saved = store.generation_begin_batch_stream(&owner, &id, &info)?;
            Ok(saved && latest.publish(String::new()))
        })).await {
            Ok(true) => { self.stream_opened(); Ok(()) }
            Ok(false) => Err(ConsumerStop::Cancelled),
            Err(_) => Err(ConsumerStop::Failed),
        }
    }

    fn stream_ready_at(&self) -> Option<tokio::time::Instant> { self.stream.as_ref().map(|stream| stream.ready_at) }

    async fn stream_due(&mut self, pending: bool) -> StreamDue {
        loop {
            let Some(stream) = &mut self.stream else { return std::future::pending().await };
            let latest = &stream.latest;
            if pending { latest.arrived(); }
            let Some(pass) = &mut stream.pass else {
                if !pending { return std::future::pending().await; }
                stream.unread = !latest.ready(stream.ready_at, stream.idle_at).await;
                return if latest.stopping() { StreamDue::Stopping } else { StreamDue::Snapshot };
            };
            let answer = tokio::select! { biased;
                () = latest.wait_stopping() => return StreamDue::Stopping,
                answer = &mut pass.answer => answer,
                () = latest.wait_overdue(stream.idle_at, stream.idle_at.max(pass.start + STREAM_CHECKPOINT_INTERVAL)) => {
                    if pending { return StreamDue::Snapshot; }
                    latest.overdue();
                    stream.idle_at = tokio::time::Instant::now() + STREAM_IDLE_INTERVAL;
                    continue;
                }
            };
            if let Err(error) = self.take_pass(answer) {
                let OfferResult::Rejected(stop) = self.refuse(error) else { unreachable!("a refusal rejects") };
                return StreamDue::Refused(stop);
            }
        }
    }

    async fn start_pass(&mut self, snapshot: Arc<Snapshot>) -> OfferResult {
        if matches!(self.state, OfferState::Pending(_) | OfferState::Unresolved { .. }) { return OfferResult::Unknown; }
        if !self.accepted { self.stream_opened(); }
        let started = self.begin_pass(snapshot);
        self.observed(started)
    }

    fn stream_kept(&self) -> bool { self.stream.as_ref().is_some_and(|stream| stream.kept) }

    async fn end_pass(&mut self, newest: Option<Arc<Snapshot>>) -> OfferResult {
        let ended = self.end_running(newest).await;
        self.observed(ended)
    }

    async fn credit(&mut self) -> Result<(), ConsumerStop> {
        if self.refusal.is_some() || matches!(self.state, OfferState::Pending(_) | OfferState::Unresolved { .. }) { return Err(ConsumerStop::Failed); }
        Ok(())
    }

    async fn offer(&mut self, snapshot: Arc<Snapshot>) -> OfferResult {
        if matches!(self.state, OfferState::Pending(_) | OfferState::Unresolved { .. }) { return OfferResult::Unknown; }
        if !snapshot.buffered && !self.accepted { self.stream_opened(); }
        if !snapshot.terminal {
            let observed = self.observe(snapshot).await;
            return self.observed(observed);
        }
        if let Some(stream) = &self.stream {
            let ended = if snapshot.terminal_repeat && !stream.kept { self.finish_pass().await } else {
                // The last text can arrive together with the end of its stream.
                stream.latest.arrived();
                self.finish_before(&snapshot.value).await
            };
            if let Err(error) = ended { return self.refuse(error); }
        }
        let Some(response) = self.response.take() else { return OfferResult::Rejected(ConsumerStop::Failed) };
        let multiline_role = snapshot.multiline_role;
        let escaped = if snapshot.buffered && multiline_role.is_none() {
            match response.escape_reply(&snapshot.value, &self.budget) {
                Ok(escaped) => escaped,
                Err(error) => return self.refuse(error),
            }
        } else { None };
        let mut fallback = ("result", None);
        let replacement = if snapshot.buffered && multiline_role.is_none() && self.after_request {
            let port = self.host_port.as_deref().map(HostPort::main_request);
            let value = escaped.as_ref().unwrap_or(&snapshot.value);
            match replace_after_request(value, port.as_ref(), &self.cancel, &self.budget).await {
                Ok(replacement) => replacement,
                // The handlers went away with their page. The reply is paid for, so it is stored as it came.
                Err(ReplacerFailure::Failed { detail: detail @ "lost", message }) => {
                    fallback = (detail, message);
                    match value.to_text(&self.budget) {
                        Ok(text) => AfterRequest::Fallback(text),
                        Err(error) => return self.refuse(owner_response::stage_error(error.into())),
                    }
                }
                Err(ReplacerFailure::Cancelled) => return OfferResult::Rejected(ConsumerStop::Cancelled),
                Err(ReplacerFailure::Failed { detail, message }) => {
                    self.refusal = Some(replacer_diagnostic("replacer-after", detail, message));
                    return OfferResult::Rejected(ConsumerStop::Failed);
                }
            }
        } else { AfterRequest::Unchanged };
        if snapshot.buffered && multiline_role.is_none() {
            match self.reject_reply(escaped.as_ref().unwrap_or(&snapshot.value), &replacement) {
                Ok(Some(reason)) => {
                    // Reject before output scripts, page calls or a durable offer consume this response.
                    self.response = Some(response);
                    self.rejected = Some(reason);
                    return OfferResult::Rejected(ConsumerStop::Failed);
                }
                Ok(None) => {}
                Err(error) => return self.refuse(error),
            }
        }
        if snapshot.buffered { self.accept_reply(false); }
        let igp = response.clone();
        let sequence = snapshot.sequence;
        let (budget, cancel, maximum) = (self.budget.clone(), self.cancel.clone(), self.max_output_bytes);
        let stream_context = self.stream.as_mut().map(|stream| {
            // The transport also observes snapshots withheld for an unavailable listener tokenizer.
            stream.terminal_repeat = snapshot.terminal_repeat && !stream.kept && stream.preview.is_some();
            let graph = stream.graph_update(self.tool_calls.as_deref());
            let replay = stream.preview.take().filter(|_| stream.terminal_repeat).and_then(|preview| preview.into_replay(graph.as_deref()));
            stream.latest.begin_pass();
            (stream.latest.clone(), stream.latest.newest(), replay, stream.terminal_repeat)
        });
        let (access, receive, owner, port) = (self.access.clone(), self.receive.clone(), self.owner.clone(), self.host_port.clone());
        let lifecycle_id = self.lifecycle_id.clone();
        let (streaming, plugins, limits) = (stream_context.is_some(), response.has_edit_output(), *self.budget.limits());
        let role = multiline_role.unwrap_or(ir::chat::MessageRole::Char);
        let (first, mut info) = (self.first_choice.clone(), self.info.clone());
        info.finish = snapshot.finish.to_vec();
        info.empty = matches!(snapshot.value, ir::Value::Undefined);
        let (refused_reply, dispatched) = (self.refused_reply.clone(), self.dispatched);
        let tool_calls = self.tool_calls.clone();
        // Gallery deletion can race listener edits, the first visible choice or the final write after a wait.
        let mut inlays = self.images.take().map(|writer| writer.take_ids()).unwrap_or_default();
        let prepared = self.stream.as_ref().and_then(|stream| stream.latest.prepared_inlays()).or(self.prepared_inlays.take());
        if let Some(ids) = prepared { inlays.extend_from_slice(&ids); }
        let storage = self.response_worker(move || {
            // Inline image replies add IDs between checkpoints on this worker.
            let inlays = std::cell::RefCell::new(inlays);
            let followed = response.followed_preset();
            let (mut current, time) = response_context(run_segment(&*access, |store|
                store.generation_live_response_snapshot(&owner, followed.as_deref())))?;
            let (records, graph) = tool_calls.as_ref().map(|records| records.effects()).unwrap_or_default();
            info.tool_calls = records;
            if let Some(graph) = &graph { tools::GraphMem::overlay(graph, &mut current); }
            // The last handlers can take long as well.
            let live = stream_context.as_ref().map(|(latest, ..)| latest.clone());
            if let Some((latest, _, _, terminal_repeat)) = &stream_context {
                if !terminal_repeat {
                    if let Ok(text) = owner_response::received_text(&current, &snapshot.value, limits, &cancel, maximum) { latest.keep(text); }
                }
                if *terminal_repeat { latest.processed(); } else if plugins { latest.leave_pass(false); }
            }
            // A held listener may replace the graph between the snapshot and the first write.
            let pending = std::cell::Cell::new(graph);
            let take_graph = || pending.take().filter(|graph| tool_calls.as_ref().is_some_and(|calls| !calls.retired_graph(graph)));
            let (refused, progress) = (Cell::new(false), std::cell::RefCell::new(None::<ReplyProgress>));
            let timed = || OutputInfo { stage3: u64::try_from(dispatched.elapsed().as_millis()).unwrap_or(u64::MAX), ..info.clone() };
            // The reply as far as its scripts got. A stream stores its first row with `text`.
            let save = |store: &mut PersistentStore, text: Option<&str>| {
                let progress = progress.borrow();
                // Until a stream has its first row, its last scripts still run and Stop keeps a partial reply.
                let ended = !streaming || text.is_some();
                let Some(text) = text.filter(|_| streaming).or(progress.as_ref().map(|reply| reply.text.as_str())) else { return true };
                let mut output = ClosingOutput { text: text.into(), info: timed(), prepared_inlays: Some(inlays.borrow().as_slice().into()) };
                if !ended { output.info.finish.clear(); }
                let variants = progress.as_ref().map(|reply| reply.variants.as_slice()).unwrap_or_default();
                let graph = tool_calls.as_ref().and_then(|records| records.graph());
                save_held_reply(store, &owner, &lifecycle_id, &output, graph.as_deref(), (!streaming).then_some((role, variants)))
            };
            // A write that a receive refused leaves the graph to the reply.
            let with_graph = |effects: &PreparedVariablePlan, write: &dyn Fn(&PreparedVariablePlan) -> Result<bool, Refusal>| {
                let Some(graph) = take_graph() else { return write(effects) };
                let mut plan = effects.clone();
                tools::GraphMem::prepend(&graph, &mut plan);
                let written = write(&plan);
                if refused.get() || matches!(written, Ok(false)) { pending.set(Some(graph)); }
                written
            };
            let listener = |effects: &PreparedVariablePlan, text: Option<&str>, awaited: bool| with_graph(effects, &|plan|
                commit_listener(&*access, &receive, &owner, &cancel, &first, plan, text, awaited, &info.tool_calls, &inlays.borrow(), &refused,
                    |store| save(store, None)));
            let checkpoint = |text: &str, effects: &PreparedVariablePlan, variants: Vec<String>| with_graph(effects, &|plan| {
                let rows = CheckpointRows::FirstChoice { first: first_receipt(&first), role, variants: variants.clone() };
                let receipt = offer_first_choice(&*access, &receive, &owner, &cancel, text, plan, &info, streaming, rows, &inlays.borrow(), &refused,
                    |store| save(store, Some(text)))?;
                record_first(&first, receipt)?;
                if let Some(live) = &live {
                    live.processed();
                    // An image in the reply is requested next, and a Stop that waited for this text cancels only now.
                    live.hold_worker(&cancel);
                }
                Ok(true)
            }).map(|_| ());
            let mut shown = None;
            let mut storage = if let Some((latest, previous, replay, terminal_repeat)) = stream_context {
                response.apply_stream(current, time, &snapshot.value, previous.as_deref(), &budget, maximum,
                    &cancel, port.as_deref(), &inlays, &mut shown, &progress, replay, listener, checkpoint, &latest, terminal_repeat)
            } else if let Some(role) = multiline_role {
                response.apply_multiline(current, time, role, &snapshot.value, &budget, &cancel, maximum,
                    port.as_deref(), &inlays, &progress, listener, checkpoint)
            } else {
                match replacement {
                    AfterRequest::Unchanged => response.apply(current, time, escaped.as_ref().unwrap_or(&snapshot.value), &budget, &cancel,
                        maximum, port.as_deref(), &inlays, &progress, listener, checkpoint),
                    AfterRequest::Replace(text) => response.apply(current, time, &ir::Value::Text(text), &budget, &cancel,
                        maximum, port.as_deref(), &inlays, &progress, listener, checkpoint),
                    AfterRequest::Fallback(text) => response.apply_after_request_fallback(current, text, fallback, &budget, &cancel, maximum),
                }
            };
            if let Some(ReplyProgress { text, variants }) = progress.take().filter(|_| refused.get() && !streaming) {
                match &mut storage {
                    // The receive outlived the wait. The reply is offered as far as its scripts got.
                    Ok(storage) => (storage.text, storage.variants) = (Some(text), variants),
                    // Otherwise a stored first choice may already be all of it.
                    Err(error) => {
                        let first = first_receipt(&first);
                        if !variants.is_empty() || first.as_ref().is_none_or(|first| first.output_hash != risunest_sync_wire::hash(text.as_bytes())) {
                            let mut effects = PreparedVariablePlan::default();
                            if let Some(graph) = take_graph() { tools::GraphMem::prepend(&graph, &mut effects); }
                            let offer = OfferWrite::reply(sequence, first, role, Some(text), variants, effects, timed(), inlays.borrow().clone(), false);
                            let failure = if let Refusal::Failed(failure) = error { Some(failure.clone()) } else { None };
                            *refused_reply.lock().unwrap_or_else(PoisonError::into_inner) = Some((offer, failure));
                        }
                    }
                }
            }
            if let (Ok(storage), Some(graph)) = (&mut storage, take_graph()) {
                tools::GraphMem::prepend(&graph, &mut storage.effects);
            }
            if let Some(live) = &live {
                if let Some(text) = storage.as_ref().ok().and_then(|storage| storage.text.as_ref()) { live.keep(text.clone()); }
                live.processed();
            }
            Ok((storage, shown, info, inlays.into_inner()))
        }).await;
        let (storage, mut info, inlays) = match storage {
            Ok((Ok(storage), _, info, inlays)) => (storage, info, inlays),
            Ok((Err(error), shown, _, _)) => {
                self.failure_message = shown;
                return self.refuse(error);
            }
            Err(error) => return self.refuse(error),
        };
        if storage.igp { self.igp = Some((igp, inlays.clone())); }
        self.resend_chat = storage.resend_chat;
        self.emotions = storage.emotions;
        self.emotion_view = storage.emotion_view;
        self.failure_message = storage.message;
        if let Some(stream) = &self.stream { stream.latest.hold_for_cancel(&self.cancel).await; }
        if streaming && self.cancel.is_cancelled() {
            return OfferResult::Rejected(ConsumerStop::Cancelled);
        }
        self.pending_count = storage.count.map(Box::new);
        #[cfg(all(test, target_os = "windows"))]
        crate::ollama_ui_verification::adapters::observe(crate::ollama_ui_verification::controller::Kind::StoragePolicyApplied);
        // A stream says why it ended only when its scripts went through the whole reply.
        if streaming && storage.raw { info.finish.clear(); }
        // A fallback-error row never reaches TS completion timing updates.
        let info = OutputInfo { stage3: if storage.failure.is_none() { u64::try_from(self.dispatched.elapsed().as_millis()).unwrap_or(u64::MAX) } else { 0 },
            stage4_started: storage.failure.is_none().then(Instant::now), ..info };
        let offer = Arc::new(OfferWrite::reply(sequence, first_receipt(&self.first_choice), role, storage.text, storage.variants,
            storage.effects, info, inlays, streaming));
        let (owner, write, saved) = (self.owner.clone(), offer.clone(), self.save_held(&offer));
        #[cfg(not(all(test, target_os = "windows")))]
        let handle = self.receive.segment_held(&self.access, saved, move |store, late| write.run(store, &owner, late));
        #[cfg(all(test, target_os = "windows"))]
        let handle = {
            use crate::ollama_ui_verification::{adapters, controller::{Kind, ResultKind}};
            let observation = adapters::current();
            let access = adapters::output_store(Arc::clone(&self.access), observation.as_ref());
            self.receive.segment_held(&access, saved, move |store, late| {
                let result = write.run(store, &owner, late);
                if let Some(session) = observation {
                    session.record(Kind::OutputResolved, Some(match &result {
                        Ok(Offered::Committed(_)) => ResultKind::Committed,
                        Ok(Offered::Uncommitted { .. }) => ResultKind::Uncommitted,
                        Ok(Offered::Unresolved) => ResultKind::Unresolved,
                        Err(_) => ResultKind::Error,
                    }));
                }
                result
            })
        };
        self.state = OfferState::Pending(PendingOffer { offer, failure: storage.failure, handle });
        self.resolve_pending().await
    }
}

// The persisted caller reason names a cancellation over the provisional one.
pub(super) fn settle(store: &mut PersistentStore, owner: &Owner, decision: TerminalDecision, records: Option<&ToolCallRecords>) -> StoreResult<Status> {
    let decision = match decision {
        TerminalDecision::Cancelled { reason } => TerminalDecision::Cancelled {
            reason: store.generation_execution(&owner.ticket)?.and_then(|execution| execution.cancel).unwrap_or(reason) },
        decision => decision,
    };
    match records {
        Some(records) => {
            let (calls, graph) = records.effects();
            store.generation_settle_tool_effects(owner, decision, &calls, graph.as_deref())
        }
        None => store.generation_settle_owned(owner, decision),
    }
}

pub(super) async fn settle_now(access: &Arc<dyn OwnerStore>, owner: &Owner, lifecycle: Lifecycle, decision: TerminalDecision) -> StoreResult<Status> {
    let (owner, retained) = (owner.clone(), decision.clone());
    let records = lifecycle.retained_tool_calls();
    let result = joined(segment(access, move |store| settle(store, &owner, decision, records.as_deref()))).await;
    match &result {
        Ok(_) => lifecycle.release(),
        Err(_) => lifecycle.defer(Pending::Decision(retained)),
    }
    result
}

impl StreamClosing {
    pub(super) fn settle(&self, store: &mut PersistentStore, owner: &Owner, decision: TerminalDecision, records: Option<&ToolCallRecords>)
        -> StoreResult<Status> {
        // A proved output already includes the graph and any later script edits.
        if let Some(graph) = records.and(self.variables.as_deref()) {
            store.generation_settle_stream_tool_effects(owner, decision, self.output.as_ref(), self.records(), Some(graph))
        } else if self.records().is_empty() {
            store.generation_settle_stream_owned(owner, decision, self.output.as_ref())
        } else {
            store.generation_settle_stream_owned_with_tools(owner, decision, self.output.as_ref(), self.records())
        }
    }
}

// The registry holds an unwritten reply for this process only. One that quits first recovers the saved text.
pub(super) async fn save_reply(access: &Arc<dyn OwnerStore>, owner: &Owner, lifecycle_id: &str, output: ClosingOutput,
    variables: Option<Arc<PreparedVariablePlan>>, choices: Option<Choices>) {
    let (owner, id) = (owner.clone(), lifecycle_id.to_owned());
    let _ = joined(segment(access, move |store| store.generation_save_reply(&owner, &id, &output, variables.as_deref(),
        choices.as_ref().map(|(role, variants)| (*role, variants.as_slice()))))).await;
}

// The periodic save can be behind the last received text.
pub(super) async fn save_closing(access: &Arc<dyn OwnerStore>, owner: &Owner, lifecycle_id: &str, closing: &StreamClosing) {
    if let Some(output) = &closing.output { save_reply(access, owner, lifecycle_id, output.clone(), closing.variables.clone(), None).await; }
}

pub(super) async fn settle_stream_now(access: &Arc<dyn OwnerStore>, owner: &Owner, lifecycle: Lifecycle, decision: TerminalDecision,
    closing: StreamClosing) -> StoreResult<(Status, Option<OutputReceipt>)> {
    let (saved, owner, proposed, candidate) = (owner.clone(), owner.clone(), decision.clone(), closing.clone());
    let records = lifecycle.retained_tool_calls();
    let result = joined(segment(access, move |store| {
        let status = candidate.settle(store, &owner, proposed, records.as_deref())?;
        let output = if status.pending_commit { None }
            else { store.generation_execution(&owner.ticket)?.and_then(|execution| execution.output_receipt) };
        Ok((status, output))
    })).await;
    match &result {
        Ok(_) => lifecycle.release(),
        Err(_) => {
            save_closing(access, &saved, &lifecycle.id, &closing).await;
            lifecycle.defer(Pending::StreamDecision { decision, closing });
        }
    }
    result
}
