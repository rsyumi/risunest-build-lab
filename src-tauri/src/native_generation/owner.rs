use super::{
    anthropic_transport::{self, AnthropicConfig},
    aux_request::{BannedScripts, BufferedAttempts},
    cohere_transport::{self, CohereConfig},
    plugin_transport::{self, PluginConfig},
    gemini_transport::{self, GeminiConfig},
    host_port::{HostAnswer, HostCall, HostPort, REQUEST_LIMIT},
    live_output::{LiveOutput, StreamEmotions},
    mistral_transport::{self, MistralConfig},
    ollama_decode::{CancelOrigin, Cancellation, Coding, DecodeError, DecodeLimits},
    ollama_transport::{self as transport, BodyFailure, CapturedOllamaConfig, CloudRequest, ConsumerStop, Failure, OfferResult, OutputSink, Settlement, Snapshot, Stage, StreamDue, Think, TransportContext, TransportLimits},
    openai_transport::{self, OpenAiConfig},
    text_template_transport::{self, TextTemplateConfig},
    echo_transport::{self, EchoConfig},
    legacy_instruct_transport::{self, LegacyInstructConfig},
    novelai_transport::{self, NovelAiConfig},
    novellist_transport::{self, NovelListConfig},
    operation::{Checkpoint, FollowUp, Owner, Phase, Status, Ticket},
    owner_response::{self, descriptor, Previewed, Refusal, ReplyProgress, StreamPreview},
    paid_memory::PaidMemory,
    preparation_effects::PreparedVariablePlan,
    prepare::{unescape_messages, PreparedOllamaTurn, RequestSchema},
    tool_driver::{FollowUps, ToolCallRecords, ToolLoopSettings, ToolSession},
    tools::{self, Tools},
};
use crate::native_mcp::McpOwner;
use crate::persistent_store::{
    commands::hypa::native_cache::NativeCache,
    generation::{CancelReason, CheckpointRows, ClosingOutput, DispatchClaim, FailureDescriptor, ListenerCommit, MemoryTime, OutputInfo, OutputReceipt, OutputResolution, StoreHolder, StreamClosing, TerminalDecision, WaitedMessages},
    PersistentStore, StoreError, StoreResult,
};
use crate::native_script::lua_thread::RequestListenerNoticeSink;
use async_trait::async_trait;
use risunest_ir::{self as ir, chat::PromptMessage, Budget, Error as CompatError, Text};
use risunest_providers::common::attempts::Next;
use risunest_regex::runner::OutputLimits;
use std::{cell::Cell, sync::{atomic::AtomicBool, Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak}, time::{Duration, Instant}};
use tokio::task::JoinHandle;
use super::{aux_request, cbs, commands, emotion, gemini_images, igp, inputs, output_count, preparation_effects, preparation_owner, prepare, provider_http, request_triggers, rng, tool_driver, tool_entries, triggers};
#[cfg(test)]
use super::horde_transport;

mod config;
#[cfg(test)]
mod test_origins;
mod diagnostics;
mod sink;
mod igp_run;
mod execute;

pub(crate) use config::*;
pub(crate) use diagnostics::*;
pub(super) use sink::*;
pub(crate) use execute::*;

// Production bounds for the local route. There is no timeout, as in the local TS route.
pub(crate) const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
// The largest request that a provider takes from the text and the files of a chat.
pub(crate) const MAX_REQUEST_BYTES: usize = 128 * 1024 * 1024;
// A reply can carry images beside its text. Those that are stored leave the body while it arrives.
pub(crate) const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const OLLAMA_MODEL_LABEL_PREFIX: &str = "Ollama Local ";
pub(crate) const MAX_DECODED_BYTES: u64 = MAX_BODY_BYTES as u64;
// An image is one line of a stream.
pub(crate) const MAX_LINE_BYTES: usize = MAX_BODY_BYTES;
// A stream wraps every few characters in an event of some hundred bytes. The images of a buffered reply count here too:
// ten of 20 MB take 270 MB in the body, and the owned bytes bound what is held of them.
pub(crate) const MAX_STREAM_BYTES: u64 = 1024 * 1024 * 1024;
pub(crate) const MAX_OUTPUT_VALUE_UNITS: usize = 4 * 1024 * 1024;
pub(crate) const MAX_URL_BYTES: usize = 8 * 1024;
pub(crate) const MAX_USER_AGENT_BYTES: usize = 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_WINDOW_SUM: u64 = 64 * 1024 * 1024;
const ZSTD_WINDOW_LOG_MAX: u32 = 23;
// A request holds its files once in the messages and once in the body. An interceptor adds a value and its JSON, both
// within the smaller limit of a page call.
const MAX_OWNED_BYTES: usize = 512 * 1024 * 1024;
// A script can read the whole chat and write it back.
const MAX_SCRIPT_TEXT: usize = 64 * 1024 * 1024;
const MAX_VALUES: usize = 4 * 1024 * 1024;
// For one read of a reply or one request, both of which start the count anew.
const MAX_WORK: usize = 1 << 30;
// One pass of the output scripts covers every rule and trigger. Each regex search has a limit of its own, and Stop ends a
// pass, as it ends the preparation of a request.
const MAX_SCRIPT_WORK: usize = usize::MAX / 4;

// Per device store: one per active-or-unresolved record (16 per journal) with room for records of a replaced journal.
const MAX_LIFECYCLES: usize = 64;
const MAX_RECONCILED: usize = 16;
const MAX_DIAGNOSTIC_UNITS: usize = 4096;
// How old the newest text of a reply that no display reads can be for a restart. Stop has the rest processed first.
const STREAM_IDLE_INTERVAL: Duration = Duration::from_secs(1);
pub(super) const STREAM_STOP_LIMIT: Duration = Duration::from_secs(2);
const STREAM_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(2);
const STREAM_DISPLAY_INTERVAL: Duration = Duration::from_millis(125);
// A receive usually ends within seconds. One that lost its connection lasts until the next one.
pub(super) const RECEIVE_WAIT: Duration = Duration::from_secs(30);
const RECEIVE_PAUSE: Duration = Duration::from_millis(100);
// Any other writer usually ends within milliseconds, so a step waits this long for it and keeps its turn. A step that
// gives its turn up meanwhile lets the next receive start, and waits for the whole of it.
pub(super) const WRITER_LOOK: Duration = Duration::from_millis(100);
// Between two looks, Stop and renderer maintenance get in.
pub(super) const WRITER_PAUSE: Duration = Duration::from_millis(10);

fn invalid(code: &str) -> StoreError {
    StoreError::Validation { message: format!("native-generation:{code}") }
}

fn is_code(error: &StoreError, code: &str) -> bool {
    matches!(error, StoreError::Validation { message } if message.strip_prefix("native-generation:") == Some(code))
}

#[derive(Clone, Copy)]
pub(crate) struct OwnerLimits {
    pub(crate) transport: TransportLimits,
    pub(super) compat: ir::Limits,
    // Response application work and the storage copy, separate from the transport's operation budget.
    pub(super) response: ir::Limits,
    pub(super) stream_checkpoint_interval: Duration,
    pub(super) receive_wait: Duration,
}

impl OwnerLimits {
    pub(crate) fn production() -> Self {
        Self {
            transport: TransportLimits {
                decode: DecodeLimits { input_quantum: 64 * 1024, output_quantum: 64 * 1024, max_encoded_bytes: MAX_BODY_BYTES as u64,
                    max_layer_decoded_bytes: MAX_DECODED_BYTES, max_total_decoded_bytes: MAX_DECODED_BYTES, max_layers: 4,
                    max_header_bytes: MAX_HEADER_BYTES, max_window_sum: MAX_WINDOW_SUM, zstd_window_log_max: ZSTD_WINDOW_LOG_MAX },
                max_request_bytes: MAX_REQUEST_BYTES, max_url_bytes: MAX_URL_BYTES, max_user_agent_bytes: MAX_USER_AGENT_BYTES,
                max_buffered_bytes: MAX_BODY_BYTES, max_line_bytes: MAX_LINE_BYTES, max_stream_bytes: MAX_STREAM_BYTES, max_output_bytes: MAX_OUTPUT_BYTES,
                max_output_value_units: MAX_OUTPUT_VALUE_UNITS,
            },
            compat: ir::Limits { max_owned_bytes: MAX_OWNED_BYTES, max_json_bytes: MAX_REQUEST_BYTES, max_text_units: MAX_REQUEST_BYTES,
                max_values: MAX_VALUES, max_depth: 128, max_work: MAX_WORK },
            response: ir::Limits { max_owned_bytes: MAX_OWNED_BYTES, max_json_bytes: MAX_SCRIPT_TEXT, max_text_units: MAX_SCRIPT_TEXT,
                max_values: MAX_VALUES, max_depth: 128, max_work: MAX_SCRIPT_WORK },
            stream_checkpoint_interval: STREAM_CHECKPOINT_INTERVAL,
            receive_wait: RECEIVE_WAIT,
        }
    }
}

/// What the page learns during a preparation: queued memory work, or the revision that a waiting start trigger stored.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum HypaProgress { Summary(usize), Similarity(usize), Stored(i64) }

pub(super) type HypaProgressSink = Arc<dyn Fn(Option<HypaProgress>) + Send + Sync>;

#[cfg(test)]
pub(super) type StageSummaries = fn(Vec<risunest_ir::stage::SubRequest>) -> Box<dyn risunest_ir::history::PreparedBatch>;

// Raw navigator metadata captured once at native host initialization.
#[derive(Clone)]
pub(crate) struct OwnerHost {
    pub(super) lua_request: Option<super::lua_admission::LuaRequest>,
    pub(super) inlays: Option<super::inlay_read::Reader>,
    pub(super) inlay_encoder: Option<super::gemini_images::Encoder>,
    pub(super) ban_updates: Option<(super::aux_request::BanUpdates, Arc<AtomicBool>)>,
    user_agent: Arc<str>,
    request_listener_notice: Option<RequestListenerNoticeSink>,
    output_listener_notice: Option<RequestListenerNoticeSink>,
    output_trigger_notice: Option<RequestListenerNoticeSink>,
    speech: Option<owner_response::SpeechSink>,
    regex_limits: Option<Arc<OutputLimits>>,
    pub(super) redraw: Option<super::redraw::RedrawSink>,
    process_emotions: Option<Arc<dyn Fn(Vec<String>) + Send + Sync>>,
    hypa_progress: Option<HypaProgressSink>,
    #[cfg(test)]
    pub(super) openai_test_url: Option<String>,
    #[cfg(test)]
    pub(super) receive_wait: Option<Duration>,
    #[cfg(test)]
    pub(super) stage_summaries: Option<StageSummaries>,
}

impl OwnerHost {
    pub(super) fn user_agent(&self) -> &str { &self.user_agent }
    pub(super) fn hypa_progress_sink(&self) -> Option<HypaProgressSink> { self.hypa_progress.clone() }
    pub(super) fn with_hypa_progress(mut self, sink: HypaProgressSink) -> Self {
        self.hypa_progress = Some(sink);
        self
    }
    pub(super) fn request_listener_notice(&self) -> Option<RequestListenerNoticeSink> { self.request_listener_notice.clone() }
    pub(super) fn with_listener_notices(mut self, request: RequestListenerNoticeSink, output: RequestListenerNoticeSink,
        output_trigger: RequestListenerNoticeSink) -> Self {
        self.request_listener_notice = Some(request);
        self.output_listener_notice = Some(output);
        self.output_trigger_notice = Some(output_trigger);
        self
    }

    pub(super) fn with_lua_request<R: tauri::Runtime>(mut self, app: tauri::AppHandle<R>) -> Self {
        self.lua_request = Some(Arc::new(move |url| Box::pin(crate::native_services::lua_request::request(&app, url))));
        self
    }

    pub(super) fn with_inlays<R: tauri::Runtime>(mut self, app: tauri::AppHandle<R>) -> Self {
        self.inlays = Some(super::inlay_read::reader(app, MAX_REQUEST_BYTES));
        self
    }

    pub(super) fn with_regex_notice(mut self, notice: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.regex_limits = Some(crate::render_display_regex::run_limits(Some(notice)));
        self
    }

    pub(super) fn with_redraw(mut self, sink: super::redraw::RedrawSink) -> Self {
        self.redraw = Some(sink);
        self
    }

    /// The rules that a limit stopped in this send, which its later stages leave out as well.
    pub(super) fn regex_limits(&self) -> Option<Arc<OutputLimits>> { self.regex_limits.clone() }

    pub(super) fn with_process_emotions(mut self, sink: Arc<dyn Fn(Vec<String>) + Send + Sync>) -> Self {
        self.process_emotions = Some(sink);
        self
    }

    pub(super) fn take_process_emotions_sink(&mut self) -> Option<Arc<dyn Fn(Vec<String>) + Send + Sync>> {
        self.process_emotions.take()
    }

    pub(super) fn with_inlay_writer<R: tauri::Runtime>(mut self, app: tauri::AppHandle<R>) -> Self {
        self.inlay_encoder = super::gemini_images::encoder(app);
        self
    }

    pub(super) fn with_speech(mut self, speech: owner_response::SpeechSink) -> Self {
        self.speech = Some(speech);
        self
    }

    pub(crate) fn new(user_agent: &str) -> StoreResult<Self> {
        if user_agent.len() > MAX_USER_AGENT_BYTES || reqwest::header::HeaderValue::from_str(user_agent).is_err() {
            return Err(invalid("user-agent"));
        }
        Ok(Self { user_agent: user_agent.into(), request_listener_notice: None, output_listener_notice: None, output_trigger_notice: None,
            speech: None, regex_limits: None, redraw: None, process_emotions: None, hypa_progress: None, inlays: None, inlay_encoder: None,
            lua_request: None, ban_updates: None, #[cfg(test)] openai_test_url: None, #[cfg(test)] receive_wait: None,
            #[cfg(test)] stage_summaries: None })
    }
}

pub(crate) struct ReadyOllamaConfig {
    host: String,
    cloud: Option<CloudRequest>,
    model: String,
    streaming: bool,
    think: Option<Think>,
    model_label: String,
    additional: Option<ir::Value>,
    user_agent: Arc<str>,
}

impl ReadyOllamaConfig {
    pub(super) fn new(host: String, cloud: Option<CloudRequest>, model: String, streaming: bool, think: Option<Think>, model_label: String,
        additional: Option<ir::Value>, owner: &OwnerHost) -> Self {
        Self { host, cloud, model, streaming, think, model_label, additional, user_agent: owner.user_agent.clone() }
    }
    pub(crate) fn model_label(&self) -> &str { &self.model_label }
    pub(crate) fn captured(&self) -> CapturedOllamaConfig<'_> {
        CapturedOllamaConfig {
            host: &self.host, model: &self.model, streaming: self.streaming, think: self.think, browser_user_agent: &self.user_agent,
            additional: self.additional.as_ref(),
        }
    }
    pub(super) fn cloud(&self) -> Option<&CloudRequest> { self.cloud.as_ref() }
}

// The admitted store access. Each call runs on a blocking thread and holds nothing across HTTP.
pub(crate) trait OwnerStore: Send + Sync + 'static {
    fn segment(&self, work: &mut dyn FnMut(&mut PersistentStore)) -> StoreResult<()>;
    fn memory_cache(&self) -> StoreResult<NativeCache>;
}

pub(super) fn segment<T: Send + 'static>(access: &Arc<dyn OwnerStore>, work: impl FnOnce(&mut PersistentStore) -> StoreResult<T> + Send + 'static) -> JoinHandle<StoreResult<T>> {
    let access = Arc::clone(access);
    tokio::task::spawn_blocking(move || run_segment(&*access, work))
}

pub(super) fn run_segment<T>(access: &dyn OwnerStore, work: impl FnOnce(&mut PersistentStore) -> StoreResult<T>) -> StoreResult<T> {
    let mut work = Some(work);
    let mut output = None;
    access.segment(&mut |store| if let Some(work) = work.take() { output = Some(work(store)); })?;
    output.unwrap_or_else(|| Err(invalid("segment-skipped")))
}

pub(super) async fn joined<T>(handle: JoinHandle<StoreResult<T>>) -> StoreResult<T> {
    handle.await.unwrap_or_else(|_| Err(invalid("segment-failed")))
}

/// Another device's changes arrive in steps, and the store refuses every other commit until the last one. Any other
/// writer holds the store as well while it writes. A commit waits for both outside its segment, because renderer
/// maintenance waits for admitted segments to end, and Stop for the segment of its send. Once the wait is over, no
/// receive starts before the segment has ended, and a writer that begins later is waited for within the segment.
pub(super) struct ReceiveWait { stops: Vec<Cancellation>, limit: Duration, pub(super) look: Duration, state: Mutex<ReceiveState> }

#[derive(Default)]
struct ReceiveState { outlived: Option<String>, held_out: bool }

#[derive(Clone, PartialEq)]
enum Blocker {
    /// None for a receive that is about to start.
    Receive(Option<String>),
    Writer(StoreHolder),
}

impl ReceiveWait {
    pub(super) fn new(stops: Vec<Cancellation>, limit: Duration) -> Arc<Self> {
        Arc::new(Self { stops, limit, look: WRITER_LOOK, state: Mutex::default() })
    }

    // The commit answers for itself once a Stop, the limit or a failed read ends the wait.
    fn blocker(&self, store: &PersistentStore, started: Instant, starting: bool) -> Option<Blocker> {
        let blocker = match store.generation_blocking_receive() {
            Ok(Some(receive)) => Some(Blocker::Receive(Some(receive))),
            Ok(None) if starting => Some(Blocker::Receive(None)),
            // A step of a receive takes the admission of commits without waiting, so it is only tried while none runs.
            Ok(None) => store.generation_store_holder(self.look).ok().flatten().map(Blocker::Writer),
            Err(_) => None,
        };
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !matches!(blocker, Some(Blocker::Writer(_))) { state.held_out = false; }
        let blocker = blocker?;
        if self.stops.iter().any(Cancellation::is_cancelled) { return None; }
        let given_up = match &blocker {
            Blocker::Receive(receive) => receive.is_some() && state.outlived == *receive,
            Blocker::Writer(_) => state.held_out,
        };
        if given_up { return None; }
        if started.elapsed() >= self.limit {
            match blocker {
                Blocker::Receive(Some(receive)) => state.outlived = Some(receive),
                Blocker::Receive(None) => {}
                Blocker::Writer(_) => state.held_out = true,
            }
            return None;
        }
        Some(blocker)
    }

    /// A Stop that a running script defers counts as well.
    fn stopped(&self) -> bool { self.stops.iter().any(|stop| stop.is_cancelled() || stop_requested(&stop.flag())) }

    /// `work` runs once, and hears whether a Stop came while it was held up.
    pub(super) fn run<T>(&self, access: &dyn OwnerStore, work: impl FnOnce(&mut PersistentStore, bool) -> StoreResult<T>) -> StoreResult<T> {
        self.run_held(access, |_| true, work)
    }

    /// A process can end while its commit is held up. `save` keeps what the commit would lose, and runs at each look
    /// that finds the commit held up until it answers that it is done.
    pub(super) fn run_held<T>(&self, access: &dyn OwnerStore, mut save: impl FnMut(&mut PersistentStore) -> bool,
        work: impl FnOnce(&mut PersistentStore, bool) -> StoreResult<T>) -> StoreResult<T> {
        let started = Instant::now();
        let mut work = Some(work);
        let (mut saved, mut place, mut before_stop) = (false, None, false);
        loop {
            let (mut output, mut blocked) = (None, None);
            access.segment(&mut |store| {
                if work.is_none() { return; }
                let start = store.receive_start();
                let turn = start.commit_turn(place.as_ref(), false);
                blocked = self.blocker(store, started, turn.is_none());
                if let Some(blocker) = &blocked {
                    if place.is_none() { (place, before_stop) = (Some(start.wait()), !self.stopped()); }
                    // The save itself writes to the device store.
                    saved = saved || *blocker != Blocker::Writer(StoreHolder::Device) && save(store);
                    return;
                }
                let _turn = turn.or_else(|| start.commit_turn(None, true));
                place = None;
                let late = before_stop && self.stopped();
                output = work.take().map(|work| store.waiting_for_admission(|store| work(store, late)));
            })?;
            let pause = match blocked {
                None => return output.unwrap_or_else(|| Err(invalid("segment-skipped"))).map_err(StoreError::or_busy),
                Some(Blocker::Receive(_)) => RECEIVE_PAUSE,
                Some(Blocker::Writer(_)) => WRITER_PAUSE,
            };
            std::thread::sleep(pause.min(self.limit));
        }
    }

    /// `work` runs only when nothing holds it up now. Answers nothing when it did not run or found the store busy.
    pub(super) fn run_now<T>(&self, access: &dyn OwnerStore, work: impl FnOnce(&mut PersistentStore) -> StoreResult<T>) -> StoreResult<Option<T>> {
        let (mut work, mut output) = (Some(work), None);
        access.segment(&mut |store| {
            let start = store.receive_start();
            let Some(_turn) = start.commit_turn(None, false) else { return };
            if self.blocker(store, Instant::now(), false).is_some() { return; }
            output = work.take().map(|work| store.waiting_for_admission(work));
        })?;
        match output.transpose() {
            Err(error) if error.is_busy() => Ok(None),
            output => output,
        }
    }

    pub(super) fn segment<T: Send + 'static>(self: &Arc<Self>, access: &Arc<dyn OwnerStore>,
        work: impl FnOnce(&mut PersistentStore, bool) -> StoreResult<T> + Send + 'static) -> JoinHandle<StoreResult<T>> {
        self.segment_held(access, |_| true, work)
    }

    pub(super) fn segment_held<T: Send + 'static>(self: &Arc<Self>, access: &Arc<dyn OwnerStore>,
        save: impl FnMut(&mut PersistentStore) -> bool + Send + 'static,
        work: impl FnOnce(&mut PersistentStore, bool) -> StoreResult<T> + Send + 'static) -> JoinHandle<StoreResult<T>> {
        let (receive, access) = (Arc::clone(self), Arc::clone(access));
        tokio::task::spawn_blocking(move || receive.run_held(&*access, save, work))
    }
}

#[derive(Clone)]
enum Pending {
    PreparingHard,
    Decision(TerminalDecision),
    StreamDecision { decision: TerminalDecision, closing: StreamClosing },
    // An offered output whose commit is unknown or was refused as busy. Recovery resolves it, writing it again when
    // nothing landed, before choosing the decision.
    Offer { offer: Arc<OfferWrite>, committed: TerminalDecision, uncommitted: TerminalDecision, stream: Option<StreamClosing> },
}

impl Pending {
    fn stream_closing(&self) -> Option<&StreamClosing> {
        match self {
            Self::StreamDecision { closing, .. } | Self::Offer { stream: Some(closing), .. } => Some(closing),
            _ => None,
        }
    }
}

#[derive(Clone)]
enum LifecyclePhase {
    Preparing { hard: Cancellation, user_stop: Cancellation },
    Ready,
}

struct Entry {
    scope: String,
    owner: Owner,
    lifecycle_id: String,
    // A liveness witness, not a strong reference that would keep an abandoned capability alive.
    live: Weak<()>,
    cancel: Cancellation,
    hard_cancel: Cancellation,
    reason: Option<CancelReason>,
    phase: LifecyclePhase,
    output_lua: bool,
    watch_bans: bool,
    stream: Option<Arc<LiveOutput>>,
    stream_pending: bool,
    // Kept until the output is proved or a rowless settlement succeeds, including a deferred settlement.
    tool_calls: Option<Arc<ToolCallRecords>>,
    // Kept for a preparation that is settled after its driver is gone.
    paid_memory: Option<Arc<PaidMemory>>,
    requested_hard: Option<CancelReason>,
    pending: Option<Pending>,
}

// Entries rotate: a failed resolution moves to the back. A slot is capacity reserved before preparation starts.
#[derive(Default)]
struct Registry { entries: Vec<Entry>, slots: Vec<String> }

fn registry() -> MutexGuard<'static, Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Registry::default())).lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, Copy)]
pub(super) struct RegistryLimits { pub(super) capacity: usize, pub(super) pass: usize }

impl RegistryLimits {
    pub(super) const PRODUCTION: Self = Self { capacity: MAX_LIFECYCLES, pass: MAX_RECONCILED };
}

#[cfg(test)]
pub(super) fn preparation_control(scope: &str, ticket: &Ticket) -> Option<(Weak<()>, Cancellation)> {
    registry().entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket).map(|entry| {
        let control = match &entry.phase { LifecyclePhase::Preparing { hard, .. } => hard.clone(), LifecyclePhase::Ready => entry.cancel.clone() };
        (entry.live.clone(), control)
    })
}

pub(super) fn registered(scope: &str, ticket: &Ticket) -> bool {
    registry().entries.iter().any(|entry| entry.scope == scope && &entry.owner.ticket == ticket)
}

pub(super) fn is_live(scope: &str, ticket: &Ticket) -> bool {
    registry().entries.iter().any(|entry| entry.scope == scope && &entry.owner.ticket == ticket && entry.live.strong_count() != 0)
}

pub(super) fn request_patch_owner(scope: &str, ticket: &Ticket, lifecycle_id: &str) -> StoreResult<Owner> {
    registry().entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket
        && entry.lifecycle_id == lifecycle_id && matches!(entry.phase, LifecyclePhase::Ready)
        && entry.live.strong_count() != 0 && entry.pending.is_none() && entry.reason.is_none() && !entry.cancel.is_cancelled())
        .map(|entry| entry.owner.clone()).ok_or_else(|| invalid("stale-lifecycle"))
}

// Receipt resolution can race Stop or finish after the driver dropped its capability.
fn request_tool_calls(scope: &str, ticket: &Ticket, lifecycle_id: &str) -> Option<Arc<ToolCallRecords>> {
    registry().entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket
        && entry.lifecycle_id == lifecycle_id && matches!(entry.phase, LifecyclePhase::Ready))
        .and_then(|entry| entry.tool_calls.clone())
}

pub(crate) fn retire_request_graph(scope: &str, ticket: &Ticket, lifecycle_id: &str) {
    if let Some(records) = request_tool_calls(scope, ticket, lifecycle_id) { records.retire_graph(); }
}

pub(crate) fn retired_graph(scope: &str, ticket: &Ticket, lifecycle_id: &str, graph: &PreparedVariablePlan) -> bool {
    request_tool_calls(scope, ticket, lifecycle_id).is_some_and(|records| records.retired_graph(graph))
}

// The command saw this dropped preparing lifecycle's driver join after a hard stop the lifecycle heard while live, so
// recovery settles that stop instead of a loss. A live or already settled entry keeps its own state.
pub(super) fn retain_joined_preparing_hard(scope: &str, ticket: &Ticket) {
    if let Some(entry) = registry().entries.iter_mut().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket) {
        if entry.live.strong_count() == 0 && entry.requested_hard.is_some() && matches!(entry.phase, LifecyclePhase::Preparing { .. }) {
            entry.pending.get_or_insert(Pending::PreparingHard);
        }
    }
}

// Capacity for one lifecycle; dropping it unused returns the capacity.
pub(super) struct Slot { scope: Option<String> }

impl Drop for Slot {
    fn drop(&mut self) {
        let Some(scope) = self.scope.take() else { return };
        let mut registry = registry();
        if let Some(index) = registry.slots.iter().position(|value| *value == scope) { registry.slots.remove(index); }
    }
}

// A full registry first settles every abandoned entry of this store; still full, it refuses before any record changes.
pub(super) fn admit(store: &mut PersistentStore, capacity: usize) -> StoreResult<Slot> {
    let scope = scope(store)?;
    for full_pass in [false, true] {
        if full_pass { reconcile_limited(store, usize::MAX, &mut resolve_owner)?; }
        let mut registry = registry();
        let used = registry.entries.iter().filter(|entry| entry.scope == scope).count()
            + registry.slots.iter().filter(|value| **value == scope).count();
        if used < capacity {
            registry.slots.push(scope.clone());
            return Ok(Slot { scope: Some(scope) });
        }
    }
    Err(invalid("lifecycle-limit"))
}

// Tickets are unique per journal, and a journal belongs to one device store.
pub(crate) fn scope(store: &PersistentStore) -> StoreResult<String> {
    Ok(store.device_store()?.connection().path().unwrap_or_default().to_owned())
}

pub(crate) struct Lifecycle {
    scope: String, ticket: Ticket, id: String, live: Option<Arc<()>>,
    cancel: Cancellation, hard_cancel: Cancellation,
}

impl Lifecycle {
    // Registered before ReadyOwned is persisted, so a lost acknowledgement still leaves a recovery entry.
    #[cfg(test)]
    pub(super) fn register(slot: Slot, owner: &Owner) -> StoreResult<Self> {
        Self::register_with(slot, owner, Arc::new(()), LifecyclePhase::Ready)
    }
    pub(super) fn register_preparing(slot: Slot, owner: &Owner, live: Arc<()>, hard: Cancellation) -> StoreResult<Self> {
        Self::register_with(slot, owner, live, LifecyclePhase::Preparing { hard, user_stop: Cancellation::new() })
    }
    fn register_with(mut slot: Slot, owner: &Owner, live: Arc<()>, phase: LifecyclePhase) -> StoreResult<Self> {
        let scope = slot.scope.take().ok_or_else(|| invalid("lifecycle-slot"))?;
        let mut registry = registry();
        if let Some(index) = registry.slots.iter().position(|value| *value == scope) { registry.slots.remove(index); }
        if registry.entries.iter().any(|entry| entry.scope == scope && entry.owner.ticket == owner.ticket) { return Err(invalid("lifecycle-registered")); }
        let cancel = Cancellation::new();
        let hard_cancel = Cancellation::new();
        let id = uuid::Uuid::new_v4().to_string();
        registry.entries.push(Entry { scope: scope.clone(), owner: owner.clone(), lifecycle_id: id.clone(), live: Arc::downgrade(&live),
            cancel: cancel.clone(), hard_cancel: hard_cancel.clone(), reason: None, phase, output_lua: false, watch_bans: true,
            stream: None, stream_pending: false, tool_calls: None, paid_memory: None, requested_hard: None, pending: None });
        Ok(Self { scope, ticket: owner.ticket.clone(), id, live: Some(live), cancel, hard_cancel })
    }
    pub(super) fn observe_execution(&self, store: &PersistentStore) -> StoreResult<bool> {
        let owned = store.generation_execution(&self.ticket)?.is_some_and(|execution| execution.lifecycle_id == self.id);
        if owned {
            if let Some(entry) = registry().entries.iter_mut().find(|entry| self.owns(entry)) {
                entry.phase = LifecyclePhase::Ready;
                entry.paid_memory = None;
            }
        }
        Ok(owned)
    }
    pub(super) fn retain_paid_memory(&self, paid: Arc<PaidMemory>) {
        if let Some(entry) = registry().entries.iter_mut().find(|entry| self.owns(entry)) { entry.paid_memory = Some(paid); }
    }
    pub(super) fn flush_preparing(&self, store: &mut PersistentStore) -> StoreResult<Option<crate::persistent_store::generation::PreparingOwnership>> {
        flush_preparing(store, &self.scope, &self.ticket, &self.id)
    }
    pub(super) fn preparing_guard(&self) -> Arc<AtomicBool> { self.cancel.flag() }
    pub(super) fn preparing_cancel(&self) -> Cancellation { self.cancel.clone() }
    pub(super) fn preparing_user_stop(&self) -> Option<Cancellation> {
        let registry = registry();
        match &registry.entries.iter().find(|entry| self.owns(entry))?.phase {
            LifecyclePhase::Preparing { user_stop, .. } => Some(user_stop.clone()),
            LifecyclePhase::Ready => None,
        }
    }
    pub(super) fn id(&self) -> &str { &self.id }
    fn owns(&self, entry: &Entry) -> bool { entry.scope == self.scope && entry.owner.ticket == self.ticket && entry.lifecycle_id == self.id }
    fn retain_tool_calls(&self, records: Option<Arc<ToolCallRecords>>) {
        if let Some(entry) = registry().entries.iter_mut().find(|entry| self.owns(entry)) { entry.tool_calls = records; }
    }
    fn retained_tool_calls(&self) -> Option<Arc<ToolCallRecords>> {
        registry().entries.iter().find(|entry| self.owns(entry)).and_then(|entry| entry.tool_calls.clone())
    }
    fn stop_watching_bans(&self) {
        if let Some(entry) = registry().entries.iter_mut().find(|entry| self.owns(entry)) { entry.watch_bans = false; }
    }
    fn start_stream(&self, info: OutputInfo, pending: bool, prepared_inlays: Option<Arc<[String]>>) -> Arc<LiveOutput> {
        let mut registry = registry();
        let entry = registry.entries.iter_mut().find(|entry| self.owns(entry)).expect("live owner registered");
        entry.stream_pending = pending;
        let tool_calls = entry.tool_calls.clone();
        let output = entry.stream.get_or_insert_with(|| Arc::new(LiveOutput::new(info, tool_calls, prepared_inlays)));
        if entry.cancel.is_cancelled() { output.close(); }
        output.clone()
    }
    fn discard_stream(&self) {
        if let Some(entry) = registry().entries.iter_mut().find(|entry| self.owns(entry)) {
            if let Some(stream) = entry.stream.take() { stream.close(); }
        }
    }
    fn reason(&self) -> CancelReason {
        registry().entries.iter().find(|entry| self.owns(entry)).and_then(|entry| entry.reason)
            .unwrap_or(match self.cancel.origin() { CancelOrigin::Owner => CancelReason::Lifecycle, CancelOrigin::Caller => CancelReason::User })
    }
    pub(super) fn release(mut self) {
        self.live = None;
        let mut registry = registry();
        if let Some(index) = registry.entries.iter().position(|entry| self.owns(entry)) {
            if let Some(stream) = registry.entries.remove(index).stream { stream.close(); }
        }
    }
    pub(super) fn retain_joined_preparing_hard(&self) {
        if let Some(entry) = registry().entries.iter_mut().find(|entry| self.owns(entry)) {
            if let Some(reason) = entry.requested_hard {
                let pending = match entry.phase {
                    LifecyclePhase::Preparing { .. } => Pending::PreparingHard,
                    LifecyclePhase::Ready => Pending::Decision(TerminalDecision::Cancelled { reason }),
                };
                entry.pending.get_or_insert(pending);
            }
        }
    }
    pub(super) fn defer_preparing_hard(self) { self.defer(Pending::PreparingHard); }
    pub(super) fn defer_decision(self, decision: TerminalDecision) { self.defer(Pending::Decision(decision)); }
    /// Stops this lifecycle hard for `reason` while its driver holds it, as a caller's cancellation does.
    pub(super) fn hard_stopper(&self, reason: CancelReason) -> impl Fn() + Send + Sync + 'static {
        let (scope, ticket) = (self.scope.clone(), self.ticket.clone());
        move || { signal_live(&scope, &ticket, reason); }
    }
    fn defer(mut self, pending: Pending) {
        if let Some(entry) = registry().entries.iter_mut().find(|entry| self.owns(entry)) {
            entry.pending = Some(pending);
            if let Some(stream) = entry.stream.take() { stream.close(); }
        }
        self.live = None;
    }
}

impl Drop for Lifecycle {
    // Losing the capability only marks it abandoned; recovery settles it later without HTTP.
    fn drop(&mut self) {
        if self.live.take().is_some() {
            if let Some(entry) = registry().entries.iter_mut().find(|entry| self.owns(entry)) {
                if let Some(stream) = &entry.stream { stream.close(); }
                if let LifecyclePhase::Preparing { hard, .. } = &entry.phase { hard.cancel_as(CancelOrigin::Owner); }
            }
            self.hard_cancel.cancel_as(CancelOrigin::Owner);
            self.cancel.cancel_as(CancelOrigin::Owner);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Presence { Live, Abandoned, Absent }

// Signals the live transport first; the store decision and settlement follow.
pub(crate) fn signal(scope: &str, ticket: &Ticket, reason: CancelReason) -> Presence {
    signal_with_output(scope, ticket, reason).0
}

pub(super) fn signal_with_output(scope: &str, ticket: &Ticket, reason: CancelReason) -> (Presence, Option<(Owner, StreamClosing)>) {
    signal_from(registry().entry(scope, ticket), reason, SignalTarget::Any)
}

// An edit can arrive after a reply is accepted or the last eligible model is exhausted.
// Decide under the same lock as acceptance so a late watcher also skips the durable Stop.
pub(super) fn signal_before_reply(scope: &str, ticket: &Ticket) -> Option<(Presence, Option<(Owner, StreamClosing)>)> {
    let mut registry = registry();
    let entry = registry.entry(scope, ticket);
    if entry.as_ref().is_some_and(|entry| !entry.watch_bans) { return None; }
    Some(signal_from(entry, CancelReason::User, SignalTarget::Any))
}

// Signals only a lifecycle its driver still holds. A dropped one is left to its recovery, which a stop it never heard
// does not decide.
pub(crate) fn signal_live(scope: &str, ticket: &Ticket, reason: CancelReason) -> Presence {
    signal_from(registry().entry(scope, ticket), reason, SignalTarget::Live).0
}

// A delayed page release must never cancel a primary that has already taken ownership.
pub(super) fn signal_preparing_page_loss(scope: &str, ticket: &Ticket) {
    signal_from(registry().entry(scope, ticket), CancelReason::Authority, SignalTarget::Preparing);
}

impl Registry {
    fn entry(&mut self, scope: &str, ticket: &Ticket) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket)
    }
}

enum SignalTarget { Any, Live, Preparing }

fn signal_from(entry: Option<&mut Entry>, reason: CancelReason, target: SignalTarget) -> (Presence, Option<(Owner, StreamClosing)>) {
    let Some(entry) = entry else { return (Presence::Absent, None) };
    let live = entry.live.strong_count() != 0;
    if !matches!(target, SignalTarget::Any) && !live { return (Presence::Abandoned, None); }
    if matches!(target, SignalTarget::Preparing) && matches!(entry.phase, LifecyclePhase::Ready) { return (Presence::Absent, None); }
    // Freeze publication and signal Stop before copying potentially large tool results.
    if let Some(stream) = &entry.stream { stream.close(); }
    entry.reason.get_or_insert(reason);
    let origin = if reason == CancelReason::Lifecycle { CancelOrigin::Owner } else { CancelOrigin::Caller };
    // A page tool can still be running after User won the durable cancellation decision.
    if reason != CancelReason::User { entry.hard_cancel.cancel_as(origin); }
    match &mut entry.phase {
        LifecyclePhase::Preparing { hard, .. } if reason != CancelReason::User => {
            entry.requested_hard.get_or_insert(reason);
            hard.cancel_as(origin);
            entry.cancel.cancel_as(origin);
        }
        LifecyclePhase::Preparing { .. } => {}
        LifecyclePhase::Ready if reason == CancelReason::User && entry.output_lua => {}
        LifecyclePhase::Ready => entry.cancel.cancel_as(origin),
    }
    let closing = entry.stream.as_ref().map(|stream| stream.freeze())
        .or_else(|| entry.pending.as_ref().and_then(Pending::stream_closing).cloned())
        .map(|stream| (entry.owner.clone(), stream));
    (if live { Presence::Live } else { Presence::Abandoned }, closing)
}

// Delivery races every output offer against cancellation. Let a running output Lua handler
// finish on a user Stop, including its open questions. A hard stop still wins immediately.
pub(super) struct OutputLua<'a>(&'a Cancellation);

impl<'a> OutputLua<'a> {
    pub(super) fn begin(cancel: &'a Cancellation) -> Self {
        let active = Self(cancel);
        active.set_deferred(true);
        active
    }

    fn set_deferred(&self, deferred: bool) {
        if let Some(entry) = registry().entries.iter_mut().find(|entry| Arc::ptr_eq(&entry.cancel.flag(), &self.0.flag())) {
            entry.output_lua = deferred;
            if !deferred && entry.reason == Some(CancelReason::User) { entry.cancel.cancel(); }
        }
    }

    // Apply a pending Stop before dispatch and keep the image interruptible until the page replies.
    pub(super) fn image<T>(&self, run: impl FnOnce() -> T) -> Option<T> {
        self.set_deferred(false);
        let reply = (!self.0.is_cancelled()).then(run);
        self.set_deferred(true);
        reply.filter(|_| !self.0.is_cancelled())
    }

    // An outstanding question may finish on Stop, but its answer must not start another paid request.
    pub(super) fn stop_requested(&self) -> bool { stop_requested(&self.0.flag()) }

    /// [`Self::stop_requested`] for the thread that runs the scripts.
    pub(super) fn stop_signal(&self) -> crate::native_script::lua_thread::StopSignal {
        let flag = self.0.flag();
        Arc::new(move || stop_requested(&flag))
    }
}

fn stop_requested(flag: &Arc<AtomicBool>) -> bool {
    registry().entries.iter().any(|entry| entry.reason.is_some() && Arc::ptr_eq(&entry.cancel.flag(), flag))
}

impl Drop for OutputLua<'_> {
    fn drop(&mut self) {
        self.set_deferred(false);
    }
}

// A soft signal follows the durable User decision, so the driver can commit partial preparation.
pub(super) fn signal_preparing_user_stop(scope: &str, ticket: &Ticket) {
    let registry = registry();
    if let Some(Entry { phase: LifecyclePhase::Preparing { user_stop, .. }, .. }) =
        registry.entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket) {
        user_stop.cancel();
    }
}

fn flush_preparing(store: &mut PersistentStore, scope: &str, ticket: &Ticket, id: &str)
    -> StoreResult<Option<crate::persistent_store::generation::PreparingOwnership>> {
    let pending_hard = registry().entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket && entry.lifecycle_id == id)
        .and_then(|entry| entry.requested_hard);
    let mut preparing = store.generation_preparing(ticket)?;
    if let (Some(reason), Some(current)) = (pending_hard, &preparing) {
        if current.lifecycle_id == id && !current.hard_cancel {
            store.generation_cancel_for(ticket, reason)?;
            preparing = store.generation_preparing(ticket)?;
        }
    }
    if preparing.is_none() {
        if let Some(execution) = store.generation_execution(ticket)? {
            if execution.lifecycle_id == id {
                if let Some(reason) = pending_hard { store.generation_cancel_for(ticket, reason)?; }
                let durable = store.generation_execution(ticket)?.and_then(|execution| execution.cancel);
                if let Some(entry) = registry().entries.iter_mut().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket && entry.lifecycle_id == id) {
                    if let Some(reason) = durable { entry.reason = Some(reason); }
                }
            }
        }
    }
    if let Some(current) = &preparing {
        if current.lifecycle_id == id {
            if let Some(entry) = registry().entries.iter_mut().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket && entry.lifecycle_id == id) {
                entry.reason = current.cancel;
                if current.hard_cancel {
                    if let LifecyclePhase::Preparing { hard, .. } = &entry.phase { hard.cancel_as(CancelOrigin::Caller); }
                    entry.hard_cancel.cancel_as(CancelOrigin::Caller);
                    entry.cancel.cancel_as(CancelOrigin::Caller);
                }
            }
        }
    }
    Ok(preparing)
}

fn settle_abandoned(store: &mut PersistentStore, owner: &Owner, reason: Option<CancelReason>, pending: Option<Pending>,
    live_output: Option<Arc<LiveOutput>>, mut records: Option<Arc<ToolCallRecords>>) -> StoreResult<Status> {
    // A closing receipt could have the same text as an unacknowledged terminal offer. Once Stop
    // was heard, settle that request with the durable record instead of guessing from its text hash.
    if let (Some(reason), Some(closing)) = (reason, pending.as_ref().and_then(Pending::stream_closing)) {
        return closing.settle(store, owner, TerminalDecision::Cancelled { reason }, records.as_deref());
    }
    let decision = match pending {
        // A hard stop the preparing lifecycle heard before its promotion was observed settles as that cancellation.
        Some(Pending::PreparingHard) => TerminalDecision::Cancelled { reason: reason.unwrap_or(CancelReason::Lifecycle) },
        Some(Pending::Decision(decision)) => decision,
        Some(Pending::StreamDecision { decision, closing }) => return closing.settle(store, owner, decision, records.as_deref()),
        Some(Pending::Offer { offer, committed, uncommitted, stream }) => {
            // Each step of a receive takes admission without waiting, so leave it free until the last one.
            let resolved = if store.generation_blocking_receive()?.is_some() { Offered::Unresolved } else { offer.resolve(store, owner)? };
            let decision = match resolved {
                Offered::Committed(_) => { records = None; committed }
                Offered::Uncommitted { .. } => uncommitted,
                Offered::Unresolved => {
                    let status = store.generation_status(&owner.ticket)?;
                    if status.phase.terminal() { return Ok(status); }
                    return Err(StoreError::CommitBusy);
                },
            };
            if let Some(closing) = stream { return closing.settle(store, owner, decision, records.as_deref()); }
            decision
        },
        None => match (reason, store.generation_execution(&owner.ticket)?) {
            (Some(reason), _) => {
                let decision = TerminalDecision::Cancelled { reason };
                if let Some(output) = live_output {
                    return output.freeze().settle(store, owner, decision, records.as_deref());
                }
                decision
            },
            // Without a caller's signal an issued request is uncertain, as it is for a foreign owner.
            (None, Some(execution)) if execution.dispatch_id.is_some() && execution.cancel.is_none() => return match records {
                Some(records) => {
                    let (calls, graph) = records.effects();
                    match graph {
                        Some(graph) => store.generation_settle_lost_tool_effects(owner, &calls, Some(&graph)),
                        None => store.generation_settle_lost_with_tools(owner, &calls),
                    }
                }
                None => store.generation_settle_lost(owner),
            },
            (None, _) => TerminalDecision::Cancelled { reason: CancelReason::Lifecycle },
        },
    };
    settle(store, owner, decision, records.as_deref())
}

// Live owners keep running; an abandoned or deferred lifecycle settles here without HTTP or preparation.
pub(crate) fn resolve_owner(store: &mut PersistentStore, ticket: &Ticket) -> StoreResult<Status> {
    let scope = scope(store)?;
    let entry = registry().entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket)
        .map(|entry| (entry.owner.clone(), entry.lifecycle_id.clone(), entry.live.strong_count() > 0,
            entry.reason, entry.pending.clone(), entry.stream.clone(), entry.tool_calls.clone()));
    let Some((owner, id, live, reason, pending, stream, records)) = entry else { return store.generation_recover(ticket) };
    let remove = || registry().entries.retain(|entry| !(entry.scope == scope && &entry.owner.ticket == ticket && entry.lifecycle_id == id));
    let preparing_entry = registry().entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket && entry.lifecycle_id == id)
        .is_some_and(|entry| matches!(entry.phase, LifecyclePhase::Preparing { .. }));
    if preparing_entry {
        if store.generation_execution(ticket)?.is_some_and(|execution| execution.lifecycle_id == id) {
            if let Some(entry) = registry().entries.iter_mut().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket && entry.lifecycle_id == id) { entry.phase = LifecyclePhase::Ready; }
        } else {
            if live { return store.generation_status(ticket); }
            flush_preparing(store, &scope, ticket, &id)?;
            let paid = registry().entries.iter().find(|entry| entry.scope == scope && &entry.owner.ticket == ticket && entry.lifecycle_id == id)
                .and_then(|entry| entry.paid_memory.clone());
            if let Some(paid) = paid { super::paid_memory::store_paid(store, &owner, &id, &paid, true)?; }
            let settled = if matches!(&pending, Some(Pending::PreparingHard)) {
                store.generation_settle_preparing_hard(&owner, &id)
            } else { store.generation_settle_preparing_lost(&owner, &id) };
            return match settled {
                Ok(status) => { if status.phase.terminal() && !status.pending_commit { remove(); } Ok(status) }
                Err(error) if ["preparing-evidence-lost", "stale-target", "stale-owner", "stale-lifecycle"].iter().any(|code| is_code(&error, code)) => {
                    remove(); store.generation_recover(ticket)
                }
                Err(error) if is_code(&error, "expired-ticket") || is_code(&error, "unknown-ticket") => { remove(); Err(error) }
                Err(error) => Err(error),
            };
        }
    }
    if live { return store.generation_status(ticket); }
    match settle_abandoned(store, &owner, reason, pending, stream, records) {
        Ok(status) => { remove(); Ok(status) }
        // Without execution evidence, or with a record this owner no longer holds, the lifecycle has nothing
        // left to settle; recovery answers for the record.
        Err(error) if ["execution-evidence-lost", "stale-target", "stale-owner", "stale-lifecycle"].iter().any(|code| is_code(&error, code)) => {
            remove();
            store.generation_recover(ticket)
        }
        Err(error) if is_code(&error, "expired-ticket") || is_code(&error, "unknown-ticket") => { remove(); Err(error) }
        // An unresolved offer or a store failure stays a recovery obligation.
        Err(error) => Err(error),
    }
}

/// Ends the sends to a character that no job goes on with, so that only a running one keeps it from the archive. What
/// they received is stored first, also by one that otherwise waits for the next process. Returns the revision that a
/// caller who expected `revision` now finds.
pub(crate) fn settle_ownerless(store: &mut PersistentStore, character_id: &str, revision: i64) -> StoreResult<i64> {
    let expected = store.revision()? == revision;
    let scope = scope(store)?;
    for ticket in store.generation_tickets_protecting(character_id)? {
        if is_live(&scope, &ticket) { continue; }
        match resolve_owner(store, &ticket) {
            Ok(status) if status.phase.terminal() && !status.pending_commit => continue,
            Err(error) if !store.generation_given_up(&ticket)? => return Err(error),
            _ => {}
        }
        store.generation_recover_ownerless(&ticket)?;
    }
    if expected { store.revision() } else { Ok(revision) }
}

// The bounded pass before reservation and capacity admission; a failed resolution stays pending.
pub(crate) fn reconcile(store: &mut PersistentStore) -> StoreResult<()> {
    reconcile_limited(store, MAX_RECONCILED, &mut resolve_owner)
}

// A failed entry moves behind the others, so entries that keep failing cannot hold the front of every pass.
pub(super) fn reconcile_limited(store: &mut PersistentStore, pass: usize,
    resolve: &mut dyn FnMut(&mut PersistentStore, &Ticket) -> StoreResult<Status>) -> StoreResult<()> {
    let scope = scope(store)?;
    let entries: Vec<(Ticket, String)> = registry().entries.iter().filter(|entry| entry.scope == scope && entry.live.strong_count() == 0)
        .take(pass).map(|entry| (entry.owner.ticket.clone(), entry.lifecycle_id.clone())).collect();
    for (ticket, id) in entries {
        if resolve(store, &ticket).is_ok() { continue; }
        let mut registry = registry();
        if let Some(index) = registry.entries.iter().position(|entry| entry.scope == scope && entry.owner.ticket == ticket && entry.lifecycle_id == id) {
            let entry = registry.entries.remove(index);
            registry.entries.push(entry);
        }
    }
    Ok(())
}
