//! Each Lua engine stays on its own pinned worker. Other engines can run while it waits for its owner.
use super::lua_edit::{answer_with_notice, edit_reply, Batch, Context, EditFailure, EditMode, EngineKey, Listeners, LuaHost, OwnerCalls, Records, PANICKED};
use super::lua_view::{Conversation, Overlay, OwnedOverlay};
pub(crate) use super::lua_edit::{CALL_QUEUE, Deadlines, HostAnswer, HostCall, HostCalls, LIMITS, NestedCall, RequestListenerNotice, RequestListenerNoticeSink, ScriptNotice, handler_error};
pub(crate) use super::lua_model_call::{ModelCall, ModelMessage, ModelReplyForm, AUXILIARY_MODES};
#[cfg(test)]
use super::lua_edit::answer;
// The served names, for a route that screens Lua sources before it sends them here.
pub(crate) use super::lua_edit::{Gate, HOST_API, OWNER_API, RECORD_WRITE_API, REDRAW_API, WRAPPER};
#[cfg(test)]
pub(crate) use super::lua_edit::{test_hold, TEST_HOLD};
pub(crate) use super::lua_view::ConversationSnapshot;
use risunest_ir::stage::{Effect, HostReply, HostRequest, LuaDeadline, LuaTrigger};
use risunest_ir::{Budget, Value};
use risunest_lua_engine::{Cancellation, Limits};
use std::{cell::RefCell, collections::VecDeque, ops::ControlFlow, panic::{catch_unwind, AssertUnwindSafe}, rc::Rc,
    sync::{mpsc, Arc, Mutex}, thread::{self, JoinHandle}};

#[path = "lua_display.rs"]
pub(crate) mod display;
#[path = "lua_memory.rs"]
pub(crate) mod memory;

// Restrict just the marked listener. Other sends in the same test process share the normal pool.
#[cfg(test)]
pub(crate) const TEST_NO_OUTPUT_MEMORY: &str = "-- risunestTestNoOutputMemory\n";
#[cfg(test)]
pub(super) fn exhausted_budget() -> Arc<dyn risunest_lua_engine::MemoryBudget> {
    memory::Memory::new(0).account()
}

/// The Lua thread's stack. A Lua call nests C frames up to `LUAI_MAXCCALLS`, which the default 2 MiB of a spawned thread
/// does not cover on every target.
pub(crate) const STACK_BYTES: usize = 8 << 20;

#[derive(Clone, Copy)]
pub(crate) struct LuaThreadConfig {
    /// The limits of each engine; `memory_bytes` is its Lua heap.
    pub limits: Limits,
    pub deadlines: Deadlines,
    /// `scriptingEngineCacheEntries`: at most this many idle engines stay cached. What they hold counts against the
    /// allowance of all engines, which drops the oldest when another one needs the room.
    pub capacity: usize,
}

/// One request with what the host reads besides it.
pub(crate) struct LuaJob {
    pub request: HostRequest,
    /// `ownerChaId` of the engine cache key.
    pub owner: String,
    /// For an edit request: the code of each trigger whose first effect is `triggerlua`, character triggers first.
    pub triggers: Vec<String>,
    /// The records the request reads, before its `LuaView` is replayed over them.
    pub snapshot: Arc<ConversationSnapshot>,
    /// Expands persona text. Build this processor from the effective records after applying the request's `LuaView`
    /// (character, chat and message effects); `snapshot` remains the records before that view. The host applies only
    /// this call's message edits to the processor and supplies its live scoped variables, never replaying `LuaView`.
    pub processor: Option<Box<dyn risunest_ir::stage::ScopedTextProcessor + Send>>,
    pub budget: Budget,
    pub request_listener_notice: Option<RequestListenerNoticeSink>,
    /// A send's preparation, which stores the Lua character and local lorebook writes; elsewhere they decline.
    pub record_writes: bool,
    /// The owner can serve page calls, similarity requests and token counts in addition to timers.
    pub interactions: bool,
    /// Buffered output listeners publish character writes at a wait. Output triggers also publish chat writes.
    pub output_waits: bool,
    /// The owner answers [`HostCall::Reread`] after each of those waits.
    pub reread: bool,
    /// Drops when the request ends, before the thread sends its response.
    pub calls: Option<HostCalls>,
    /// Whether the listeners after the one that has just ended no longer run.
    pub stopped: Option<StopSignal>,
}

pub(crate) type StopSignal = Arc<dyn Fn() -> bool + Send + Sync>;

/// A native failure: the request ended without a reply. `effects` are the writes the request made before it, which TS
/// keeps; the owner applies them once and never retries the request.
#[derive(Debug)]
pub(crate) struct LuaFailure {
    pub reason: String,
    pub effects: Vec<Effect>,
}

impl LuaFailure {
    fn plain(reason: impl Into<String>) -> Self { Self { reason: reason.into(), effects: Vec::new() } }

    fn from_edit(failure: EditFailure) -> Self {
        Self { reason: failure.reason, effects: failure.saved.effects }
    }
}

pub(crate) type LuaResponse = Result<HostReply, LuaFailure>;

// Up to four engines (including those waiting for an owner) may run at once. An idle VM keeps its
// pinned thread until global LRU eviction. Thus there are at most capacity + MAX_ACTIVE stacks and VMs.
const MAX_ACTIVE: usize = 4;

struct Turn {
    job: LuaJob,
    index: usize,
    listeners: Listeners,
    overlay: Option<OwnedOverlay>,
    display: Option<display::DisplayTurn>,
}

impl Turn {
    fn key(&self) -> Option<EngineKey> {
        let HostRequest::Lua { trigger, mode, .. } = &self.job.request else { return None };
        let owner = &self.job.owner;
        match trigger {
            LuaTrigger::Effect { call, .. } => Some((owner.clone(), call.entry.as_unicode()?.into(),
                call.code.as_unicode()?.into(), call.deadline)),
            LuaTrigger::Edit { .. } => Some((owner.clone(), EditMode::from_mode(*mode)?.listener().into(),
                self.job.triggers.get(self.index)?.clone(), LuaDeadline::Listener)),
        }
    }
}

struct Envelope {
    turn: Box<Turn>,
    reply: mpsc::Sender<LuaResponse>,
}

struct Worker {
    key: Option<EngineKey>,
    running: bool,
    sender: mpsc::Sender<Command>,
    handle: JoinHandle<()>,
}

enum Command { Run(Envelope, u64), Evict }

struct Queue {
    config: LuaThreadConfig,
    memory: Arc<memory::Memory>,
    pin: fn() -> Result<(), String>,
    shutdown: Cancellation,
    // The shared idle list holds the keys of cached VMs between turns.
    workers: Vec<Worker>,
    pending: VecDeque<(Option<EngineKey>, Envelope)>,
}

type Shared = Arc<Mutex<Queue>>;

impl Queue {
    fn add_worker(&mut self, shared: &Shared) -> std::io::Result<()> {
        let (sender, jobs) = mpsc::channel();
        let (pinned, ready) = mpsc::sync_channel(1);
        let (config, pin, cancellation, shared) = (self.config, self.pin, self.shutdown.clone(), shared.clone());
        let account = self.memory.account();
        let handle = thread::Builder::new().name("risunest-lua".into()).stack_size(STACK_BYTES).spawn(move || {
            let result = pin();
            let running = result.is_ok();
            let _ = pinned.send(result);
            if running { serve(config, jobs, cancellation, shared, account); }
        })?;
        match ready.recv() {
            Ok(Ok(())) => {
                self.workers.push(Worker { key: None, running: false, sender, handle });
                Ok(())
            }
            result => {
                let _ = handle.join();
                Err(std::io::Error::other(result.ok().and_then(Result::err).unwrap_or_else(|| "lua-thread".into())))
            }
        }
    }

    // The first runnable request keeps arrival order on each engine. A busy key cannot block a
    // different one. No worker runs Lua or waits on the owner with this lock held.
    fn dispatch(&mut self, shared: &Shared) {
        while self.workers.iter().filter(|worker| worker.running).count() < MAX_ACTIVE {
            let Some(next) = self.pending.iter().position(|(key, _)| key.is_none()
                || !self.workers.iter().any(|worker| worker.running && worker.key == *key)) else { break };
            let (key, envelope) = self.pending.remove(next).unwrap();
            let slot = self.memory.engines().checkout(&self.workers, key.as_ref());
            let index = match slot {
                Some(index) => index,
                None => {
                    if self.add_worker(shared).is_err() {
                        let _ = envelope.reply.send(Err(LuaFailure::plain("lua-thread")));
                        continue;
                    }
                    self.workers.len() - 1
                }
            };
            let worker = &mut self.workers[index];
            worker.key = key;
            worker.running = true;
            let mut engines = self.memory.engines();
            if let Err(mpsc::SendError(Command::Run(envelope, _))) = worker.sender.send(Command::Run(envelope, self.memory.limit())) {
                drop(engines);
                let _ = envelope.reply.send(Err(LuaFailure::plain(PANICKED)));
                let _ = self.workers.remove(index).handle.join();
            } else {
                engines.start();
            }
        }
    }

    fn release(&mut self, cached: bool) {
        let index = self.workers.iter().position(|worker| worker.handle.thread().id() == thread::current().id()).unwrap();
        let mut engines = self.memory.engines();
        engines.finish(&mut self.workers[index], cached);
        engines.trim_pool(&self.workers, self.config.capacity);
        self.memory.trim(&mut engines);
    }
}

pub(crate) struct LuaThread {
    shared: Shared,
}

impl LuaThread {
    /// Pin the first worker before admitting a send. Additional workers use the same pin on demand.
    pub(crate) fn spawn(config: LuaThreadConfig) -> std::io::Result<Self> { Self::spawn_pinned(config, locale::pin) }

    fn spawn_pinned(config: LuaThreadConfig, pin: fn() -> Result<(), String>) -> std::io::Result<Self> {
        Self::spawn_in(config, pin, memory::shared().clone())
    }

    fn spawn_in(config: LuaThreadConfig, pin: fn() -> Result<(), String>, memory: Arc<memory::Memory>) -> std::io::Result<Self> {
        let shared = Arc::new(Mutex::new(Queue { config, memory, pin, shutdown: Cancellation::default(),
            workers: Vec::new(), pending: VecDeque::new() }));
        shared.lock().unwrap().add_worker(&shared)?;
        Ok(Self { shared })
    }

    /// Queues a request; the receiver gets its one response. Returns the job when the host has stopped.
    pub(crate) fn submit(&self, job: LuaJob) -> Result<mpsc::Receiver<LuaResponse>, Box<LuaJob>> { self.queue(job, None) }

    fn queue(&self, job: LuaJob, display: Option<display::DisplayTurn>) -> Result<mpsc::Receiver<LuaResponse>, Box<LuaJob>> {
        let mut queue = self.shared.lock().unwrap();
        if queue.shutdown.is_cancelled() { return Err(Box::new(job)); }
        let (reply, response) = mpsc::channel();
        let turn = Box::new(Turn { job, index: 0, listeners: Listeners::default(), overlay: None, display });
        queue.pending.push_back((turn.key(), Envelope { turn, reply }));
        queue.dispatch(&self.shared);
        Ok(response)
    }

    /// Cancel every active request and close all worker channels before joining outside the queue lock.
    pub(crate) fn shutdown(&mut self) {
        let mut queue = self.shared.lock().unwrap();
        queue.shutdown.cancel();
        let pending = std::mem::take(&mut queue.pending);
        {
            let mut engines = queue.memory.engines();
            for worker in &queue.workers { engines.remove(worker); }
        }
        let handles = queue.workers.drain(..).map(|worker| worker.handle).collect::<Vec<_>>();
        drop(queue);
        for (_, envelope) in pending { let _ = envelope.reply.send(Ok(HostReply::Cancelled)); }
        for handle in handles { let _ = handle.join(); }
    }
}

impl Drop for LuaThread {
    fn drop(&mut self) { self.shutdown(); }
}

fn close_host(host: &mut Option<LuaHost>) {
    let closing = host.take();
    let _ = catch_unwind(AssertUnwindSafe(|| drop(closing)));
}

fn serve(config: LuaThreadConfig, jobs: mpsc::Receiver<Command>, shutdown: Cancellation, shared: Shared, account: Arc<memory::Account>) {
    let mut host = None;
    while let Ok(command) = jobs.recv() {
        let (Envelope { turn, reply }, limit) = match command {
            Command::Run(envelope, limit) => (envelope, limit),
            Command::Evict => {
                account.memory.retire(|| close_host(&mut host));
                continue;
            }
        };
        account.admitted.store(limit, std::sync::atomic::Ordering::Relaxed);
        let result = if shutdown.is_cancelled() || turn.job.budget.check().is_err() {
            drop(turn);
            ControlFlow::Break(Ok(HostReply::Cancelled))
        } else {
            catch_unwind(AssertUnwindSafe(|| handle(&config, &mut host, turn, &shutdown, &account))).unwrap_or_else(|_| {
                close_host(&mut host);
                ControlFlow::Break(Err(LuaFailure::plain(PANICKED)))
            })
        };
        let mut queue = shared.lock().unwrap();
        if shutdown.is_cancelled() {
            let _ = reply.send(Ok(HostReply::Cancelled));
            break;
        }
        queue.release(host.as_ref().is_some_and(LuaHost::cached));
        match result {
            ControlFlow::Break(response) => { let _ = reply.send(response); }
            ControlFlow::Continue(turn) => queue.pending.push_back((turn.key(), Envelope { turn, reply })),
        }
        queue.dispatch(&shared);
    }
    close_host(&mut host);
}

fn handle(config: &LuaThreadConfig, host: &mut Option<LuaHost>, turn: Box<Turn>, shutdown: &Cancellation, account: &Arc<memory::Account>)
    -> ControlFlow<LuaResponse, Box<Turn>> {
    let host = match host {
        Some(host) => host,
        None => match LuaHost::new(config.limits, config.deadlines, 1) {
            Ok(mut new) => {
                new.memory_budget = Some(account.clone());
                host.insert(new)
            }
            Err(reason) => return ControlFlow::Break(Err(LuaFailure::plain(reason))),
        }
    };
    if turn.display.is_some() { return display::listener(host, turn); }
    if turn.job.triggers.len() > 1 {
        if let HostRequest::Lua { trigger: LuaTrigger::Edit { index }, mode, .. } = &turn.job.request {
            if let Some(mode) = EditMode::from_mode(*mode) {
                return listener(host, mode, *index, turn, shutdown);
            }
        }
    }
    let LuaJob { request, owner, triggers, snapshot, processor, budget, request_listener_notice, record_writes, interactions, output_waits,
        reread, calls, stopped: _ } = turn.job;
    let processor = processor.map(|processor| Rc::new(RefCell::new(processor)));
    let records = match &processor {
        _ if record_writes => Records::Preparation(&snapshot, processor.as_ref()),
        Some(processor) => Records::ProcessedSnapshot(&snapshot, processor),
        None => Records::Snapshot(&snapshot),
    };
    let context = Context { owner: &owner, triggers: &triggers, records, cancellation: shutdown, budget: &budget };
    host.calls = calls.map(|calls| OwnerCalls { calls, interactions, reread });
    let response = answer_with_notice(host, request, context, request_listener_notice.as_ref(), output_waits).map_err(LuaFailure::from_edit);
    host.calls = None;
    ControlFlow::Break(response)
}

// Two batches can overlap on just one listener. Hand off the owned conversation and journal between
// listeners, never reserving an engine that the batch has not yet reached.
fn listener(host: &mut LuaHost, mode: EditMode, index: Option<i64>, mut turn: Box<Turn>, shutdown: &Cancellation)
    -> ControlFlow<LuaResponse, Box<Turn>> {
    let job = &mut turn.job;
    let HostRequest::Lua { payload, view, .. } = &mut job.request else { unreachable!() };
    let overlay = match turn.overlay.take() {
        Some(overlay) => overlay.bind(),
        None => {
            let mut overlay = match Overlay::new(job.snapshot.clone(), view, false, &job.budget) {
                Ok(overlay) => overlay,
                Err(label) => return ControlFlow::Break(Ok(HostReply::Unsupported(label.into()))),
            };
            if job.record_writes { overlay = overlay.with_record_writes(); }
            if let Some(processor) = job.processor.take() { overlay = overlay.with_processor(Rc::new(RefCell::new(processor))); }
            overlay
        }
    };
    let overlay = Rc::new(overlay);
    let source: Rc<dyn Conversation> = overlay.clone();
    let batch = Batch { owner: &job.owner, mode, content: std::mem::replace(payload, Value::Undefined), index,
        triggers: &job.triggers[turn.index..=turn.index], source: &source, cancellation: shutdown, budget: &job.budget };
    host.calls = job.calls.take().map(|calls| OwnerCalls { calls, interactions: job.interactions, reread: job.reread });
    let status = host.run_listeners(&batch, job.request_listener_notice.as_ref(), job.output_waits, &mut turn.listeners);
    job.calls = host.calls.take().map(|owner| owner.calls);
    turn.index += 1;
    if !matches!(status, Ok(None)) || turn.index == job.triggers.len() || job.stopped.as_ref().is_some_and(|stopped| stopped()) {
        let result = turn.listeners.finish(batch.content, status);
        return ControlFlow::Break(edit_reply(result, &*source, None, true, false).map_err(LuaFailure::from_edit));
    }
    *payload = batch.content;
    drop(source);
    match Rc::try_unwrap(overlay).map_err(|_| "lua-overlay-busy".to_owned()).and_then(Overlay::into_owned) {
        Ok(overlay) => turn.overlay = Some(overlay),
        Err(reason) => return ControlFlow::Break(Err(LuaFailure::plain(reason))),
    }
    ControlFlow::Continue(turn)
}

/// Pins the calling thread's C locale to "C". Lua formats and parses numbers through the C library (`tostring`,
/// `string.format("%.14g")`, `tonumber`), which follows the locale. GTK sets the Linux process locale from the
/// environment, so a decimal comma there would turn 1.5 into "1,5".
pub(super) mod locale {
    #[cfg(unix)]
    pub(crate) fn pin() -> Result<(), String> {
        // SAFETY: `newlocale` reads a NUL-terminated name and allocates a locale object this thread then uses; the
        // object stays allocated for the rest of the process, so `uselocale` never refers to freed memory.
        unsafe {
            let locale = libc::newlocale(libc::LC_ALL_MASK, c"C".as_ptr(), std::ptr::null_mut());
            if locale.is_null() { return Err("lua-locale".into()); }
            if libc::uselocale(locale).is_null() {
                let _ = libc::freelocale(locale);
                return Err("lua-locale".into());
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    pub(crate) fn pin() -> Result<(), String> {
        use std::ffi::{c_char, c_int};
        unsafe extern "C" {
            fn _configthreadlocale(kind: c_int) -> c_int;
            fn setlocale(category: c_int, locale: *const c_char) -> *mut c_char;
        }
        const ENABLE_PER_THREAD_LOCALE: c_int = 1;
        const LC_ALL: c_int = 0;
        // SAFETY: both are UCRT functions; `setlocale` reads a NUL-terminated name and, after
        // `_configthreadlocale`, changes only this thread's locale.
        unsafe {
            if _configthreadlocale(ENABLE_PER_THREAD_LOCALE) == -1 || setlocale(LC_ALL, c"C".as_ptr()).is_null() {
                return Err("lua-locale".into());
            }
        }
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    pub(crate) fn pin() -> Result<(), String> { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::super::lua_edit::ir_limits;
    use super::*;
    use risunest_ir::stage::{LuaCall, LuaDeadline, LuaMode, LuaReply, LuaTrigger, LuaView, ScriptMode, TriggerMode};
    use risunest_ir::{Text, Value};
    use std::{sync::atomic::AtomicBool, time::{Duration, Instant}};

    fn budget() -> Budget { Budget::new(ir_limits(), Arc::new(AtomicBool::new(false))).unwrap() }

    fn request(code: &str, deadline: LuaDeadline, budget: &Budget) -> HostRequest {
        let call = LuaCall { code: Text::from_str(code, budget).unwrap(), entry: Text::from_str("start", budget).unwrap(), low_level: false, deadline };
        HostRequest::Lua { trigger: LuaTrigger::Effect { trigger: 0, effect: 0, call }, mode: LuaMode::Trigger(TriggerMode::Start),
            payload: Value::Undefined, view: LuaView::default() }
    }

    fn job(code: &str, deadline: LuaDeadline, budget: &Budget) -> LuaJob {
        LuaJob { request: request(code, deadline, budget), owner: "char-b".into(), triggers: Vec::new(),
            snapshot: Arc::new(ConversationSnapshot::default()), processor: None, budget: budget.clone(), request_listener_notice: None,
            record_writes: false, interactions: false, output_waits: false, reread: false, calls: None, stopped: None }
    }

    fn config() -> LuaThreadConfig { LuaThreadConfig { limits: Limits::default(), deadlines: Deadlines::default(), capacity: 4 } }

    fn text(response: &LuaResponse) -> Option<&str> {
        match response { Ok(HostReply::Lua(LuaReply { value: Value::Text(text), .. })) => text.as_unicode(), _ => None }
    }

    #[test]
    fn requests_cross_to_the_lua_thread_and_shutdown_cancels_the_running_one() {
        fn sendable<T: Send>() {}
        sendable::<LuaJob>();
        sendable::<LuaResponse>();
        sendable::<LuaThread>();
        let budget = budget();
        let mut thread = LuaThread::spawn(config()).unwrap();
        let code = "function onStart(id) setChatVar(id, 'k', 'v') return 'done' end";
        let reply = thread.submit(job(code, LuaDeadline::Listener, &budget)).ok().unwrap().recv().unwrap();
        assert_eq!(text(&reply), Some("done"), "{reply:?}");
        assert!(matches!(&reply, Ok(HostReply::Lua(LuaReply { effects, .. })) if effects.len() == 1), "{reply:?}");
        let running = thread.submit(job("function onStart(id) while true do end end", LuaDeadline::UserStarted, &budget)).ok().unwrap();
        assert!(running.recv_timeout(Duration::from_millis(300)).is_err(), "the request ended before shutdown");
        let started = Instant::now();
        thread.shutdown();
        assert!(matches!(running.recv().unwrap(), Ok(HostReply::Cancelled)));
        assert!(started.elapsed() < Duration::from_secs(30));
        assert!(thread.submit(job(code, LuaDeadline::Listener, &budget)).is_err());
    }

    fn response_once(response: mpsc::Receiver<LuaResponse>) -> LuaResponse {
        let reply = response.recv_timeout(Duration::from_secs(30)).expect("Lua thread did not answer the request");
        assert!(matches!(response.recv_timeout(Duration::from_secs(30)), Err(mpsc::RecvTimeoutError::Disconnected)),
            "the request must have exactly one response");
        reply
    }

    fn without_script(mut notice: RequestListenerNotice) -> RequestListenerNotice {
        if let RequestListenerNotice::Error { script, .. } | RequestListenerNotice::Trigger { script, .. } = &mut notice { *script = None; }
        notice
    }

    #[test]
    fn listener_notices_preserve_the_batch_and_its_prior_writes() {
        let mut config = config();
        config.deadlines.listener = Duration::from_millis(250);
        let thread = LuaThread::spawn(config).unwrap();
        let budget = budget();
        let error = |message: &str| Some(RequestListenerNotice::Error { message: format!("[string \"...\"]:2: {message}"), script: None });
        for (registration, mode) in [
            ("editRequest", LuaMode::EditRequest), ("editOutput", LuaMode::Script(ScriptMode::EditOutput)),
            ("editInput", LuaMode::Script(ScriptMode::EditInput)),
        ] {
            let continuation = format!("listenEdit('{registration}', function(id, value) return value .. '+' end)");
            for (ending, notice, expected) in [
                (Some("error('Synthetic handler error')"), error("Synthetic handler error"), "original+"),
                (Some("error('lua-host:alertInput')"), error("lua-host:alertInput"), "original+"),
                (Some("while true do end"), Some(RequestListenerNotice::Timeout), "original+"),
                (Some("return nil"), None, "original+"),
                (None, None, "original"),
            ] {
                let code = match ending {
                    Some(ending) => format!("listenEdit('{registration}', function(id) setChatVar(id, 'before', 'kept')\n{ending} end)"),
                    None => "error('Synthetic initialization error')".to_owned(),
                };
                let notices = Arc::new(std::sync::Mutex::new(Vec::new()));
                let observed = notices.clone();
                let job = LuaJob {
                    request: HostRequest::Lua { trigger: LuaTrigger::Edit { index: None }, mode,
                        payload: Value::Text(Text::from_str("original", &budget).unwrap()), view: LuaView::default() },
                    owner: "listener-notice".into(), triggers: vec![code, continuation.clone()],
                    snapshot: Arc::new(ConversationSnapshot::default()), processor: None, budget: budget.clone(),
                    request_listener_notice: Some(Arc::new(move |notice| observed.lock().unwrap().push(without_script(notice)))),
                    record_writes: false, interactions: false, output_waits: false, reread: false, calls: None, stopped: None,
                };
                let reply = response_once(thread.submit(job).ok().unwrap());
                assert_eq!(text(&reply), Some(expected), "{registration}: {reply:?}");
                let Ok(HostReply::Lua(LuaReply { effects, .. })) = reply else { unreachable!() };
                if ending.is_some() {
                    assert!(matches!(effects.as_slice(), [Effect::ChatVariable { name, value: Value::Text(value) }]
                        if name.as_unicode() == Some("before") && value.as_unicode() == Some("kept")), "{effects:?}");
                } else { assert!(effects.is_empty(), "{effects:?}"); }
                assert_eq!(*notices.lock().unwrap(), notice.into_iter().collect::<Vec<_>>(), "{registration}");
            }
        }
    }

    #[test]
    fn a_listener_result_that_is_not_json_raises_an_error_and_stays_for_the_next_card() {
        let thread = LuaThread::spawn(config()).unwrap();
        let budget = budget();
        let code = "listenEdit('editRequest', function(id, value) return value end) callListenMain = function() return 'not json' end";
        let (sender, notices) = mpsc::channel();
        let mut job = job(code, LuaDeadline::Listener, &budget);
        job.request = HostRequest::Lua { trigger: LuaTrigger::Edit { index: None }, mode: LuaMode::EditRequest,
            payload: Value::Text(Text::from_str("original", &budget).unwrap()), view: LuaView::default() };
        job.triggers = vec![code.into(), "listenEdit('editRequest', function(id, value) return value .. '+' end)".into()];
        job.request_listener_notice = Some(Arc::new(move |notice| sender.send(notice).unwrap()));
        assert_eq!(text(&response_once(thread.submit(job).ok().unwrap())), Some("not json+"));
        assert_eq!(notices.try_iter().collect::<Vec<_>>(),
            [RequestListenerNotice::Error { message: "SyntaxError: The listener result is not valid JSON".into(), script: Some(code.into()) }]);
    }

    #[test]
    fn a_notice_bounds_the_error_and_leaves_out_a_key() {
        let thread = LuaThread::spawn(config()).unwrap();
        let budget = budget();
        let key = "sk-synthetic0123456789";
        // The key crosses the end of the shown text.
        let code = format!("listenEdit('editRequest', function() error(string.rep('. ', 985) .. '{key}' .. string.rep(' .', 5000)) end)");
        let (sender, notices) = mpsc::channel();
        let mut job = job(&code, LuaDeadline::Listener, &budget);
        job.request = HostRequest::Lua { trigger: LuaTrigger::Edit { index: None }, mode: LuaMode::EditRequest,
            payload: Value::Text(Text::from_str("original", &budget).unwrap()), view: LuaView::default() };
        job.triggers = vec![code];
        job.request_listener_notice = Some(Arc::new(move |notice| sender.send(notice).unwrap()));
        assert_eq!(text(&response_once(thread.submit(job).ok().unwrap())), Some("original"));
        let Ok(RequestListenerNotice::Error { message, .. }) = notices.try_recv() else { panic!("no error notice") };
        assert!(!message.contains("synthetic0") && message.contains(". *** . ."), "{message}");
        assert!(message.starts_with("[string \"...\"]:1: . . "), "{message}");
        assert_eq!(message.chars().count(), 2000);
    }

    #[test]
    fn trigger_handler_notices_keep_reached_writes_and_distinguish_initialization_errors() {
        let mut config = config();
        config.deadlines.listener = Duration::from_millis(250);
        let thread = LuaThread::spawn(config).unwrap();
        let budget = budget();
        let line = |message: &str| format!("[string \"...\"]:2: {message}");
        let error = |message: &str| Some(RequestListenerNotice::Error { message: line(message), script: None });
        // A trigger without a notice of its own is named by what it ran.
        let named = |name: &str, message: &str| Some(RequestListenerNotice::Trigger { name: name.into(), message: line(message), script: None });
        for (entry, trigger_mode, ending, expected_notice) in [
            ("output", TriggerMode::Output, Some("error('Synthetic handler error')"), error("Synthetic handler error")),
            ("output", TriggerMode::Output, Some("while true do end"), Some(RequestListenerNotice::Timeout)),
            ("output", TriggerMode::Output, Some("return nil"), None),
            ("output", TriggerMode::Output, None, None),
            ("input", TriggerMode::Input, Some("error('Synthetic input error')"), error("Synthetic input error")),
            ("input", TriggerMode::Input, Some("while true do end"), Some(RequestListenerNotice::Timeout)),
            ("input", TriggerMode::Input, None, None),
            ("nested", TriggerMode::Manual, Some("error('Synthetic nested error')"), named("nested", "Synthetic nested error")),
            ("start", TriggerMode::Start, Some("error('Synthetic start error')"), named("start", "Synthetic start error")),
            ("start", TriggerMode::Start, Some("while true do end"), Some(RequestListenerNotice::Timeout)),
        ] {
            let function = match entry { "output" => "onOutput", "input" => "onInput", "start" => "onStart", _ => entry };
            let code = match ending {
                Some(ending) => format!("function {function}(id) setChatVar(id, 'first', 'one') setChatVar(id, 'second', 'two')\n{ending} end"),
                None => "error('Synthetic initialization error')".to_owned(),
            };
            let mut job = job(&code, LuaDeadline::Listener, &budget);
            let HostRequest::Lua { mode, trigger: LuaTrigger::Effect { call, .. }, .. } = &mut job.request else { unreachable!() };
            *mode = LuaMode::Trigger(trigger_mode);
            call.entry = Text::from_str(entry, &budget).unwrap();
            let notices = Arc::new(std::sync::Mutex::new(Vec::new()));
            let observed = notices.clone();
            job.request_listener_notice = Some(Arc::new(move |notice| observed.lock().unwrap().push(without_script(notice))));

            let reply = response_once(thread.submit(job).ok().unwrap());
            if ending.is_some() {
                let Ok(HostReply::Lua(LuaReply { value: Value::Undefined, effects, stop_sending: false })) = reply else { panic!("{entry}: {reply:?}") };
                assert!(matches!(effects.as_slice(), [
                    Effect::ChatVariable { name: first, value: Value::Text(one) },
                    Effect::ChatVariable { name: second, value: Value::Text(two) },
                ] if first.as_unicode() == Some("first") && one.as_unicode() == Some("one")
                    && second.as_unicode() == Some("second") && two.as_unicode() == Some("two")), "{effects:?}");
            } else {
                assert!(matches!(&reply, Ok(HostReply::Failed { message })
                    if message.as_unicode().is_some_and(|message| message.contains("Synthetic initialization error"))), "{reply:?}");
            }
            assert_eq!(*notices.lock().unwrap(), expected_notice.into_iter().collect::<Vec<_>>(), "{entry}: {ending:?}");
        }
    }

    fn panic_job(code: &str, panic: bool, budget: &Budget) -> LuaJob {
        let mut job = job(code, LuaDeadline::Listener, budget);
        if panic {
            let HostRequest::Lua { view, .. } = &mut job.request else { unreachable!() };
            view.effects.push(Effect::ChatVariable { name: Text::from_str("boom", budget).unwrap(),
                value: Value::Text(Text::from_str("yes", budget).unwrap()) });
        }
        job
    }

    fn count(response: LuaResponse) -> f64 {
        match response {
            Ok(HostReply::Lua(LuaReply { value: Value::Number(count), effects, stop_sending: false })) if effects.is_empty() => count,
            reply => panic!("expected an unchanged successful count: {reply:?}"),
        }
    }

    fn waiting(thread: &LuaThread, mut job: LuaJob) -> (NestedCall, mpsc::Receiver<LuaResponse>) {
        let (calls, nested) = mpsc::sync_channel(CALL_QUEUE);
        job.calls = Some(calls);
        let response = thread.submit(job).ok().unwrap();
        let call = nested.recv_timeout(Duration::from_secs(10)).expect("the engine did not reach its owner");
        (call, response)
    }

    #[test]
    fn shared_lua_memory_evicts_the_oldest_idle_engine_across_pools() {
        use risunest_lua_engine::MemoryBudget;
        let memory = memory::Memory::new(32 << 20);
        let pool = || LuaThread::spawn_in(config(), locale::pin, memory.clone()).unwrap();
        let (send, display) = (pool(), pool());
        let run = |thread: &LuaThread| {
            let code = "n = 0 function onStart(id) n = n + 1
                keep = keep or string.rep('x', 1000000) collectgarbage() return n end";
            count(response_once(thread.submit(job(code, LuaDeadline::Listener, &budget())).ok().unwrap()))
        };
        assert_eq!([run(&send), run(&display), run(&send)], [1.0, 1.0, 2.0]);
        let both = memory.usage();
        assert_eq!((both.active, both.idle), (0, 2));
        assert!(both.used_bytes >= 2_000_000);
        memory.resize(both.used_bytes);
        assert_eq!(memory.usage().idle, 2);
        memory.resize(both.used_bytes - 1);
        assert_eq!(memory.usage().idle, 1);
        assert!(memory.usage().used_bytes < both.used_bytes);
        memory.resize(32 << 20);
        assert_eq!([run(&send), run(&display)], [3.0, 1.0]);

        memory.clear_idle();
        assert_eq!((memory.usage().used_bytes, memory.usage().idle), (0, 0));
        assert_eq!(run(&display), 1.0);
        // Enough room for the next call only after reclaiming the other pool's idle heap.
        memory.resize(memory.usage().used_bytes + (1 << 20));
        assert_eq!(run(&send), 1.0);
        assert_eq!(memory.usage().idle, 1);
        drop((display, send));
        assert_eq!(memory.usage().used_bytes, 0);
        let next = memory.account();
        let limit = memory.limit() as usize;
        assert!(next.try_reserve(limit));
        next.release(limit);
    }

    #[test]
    fn invalid_engine_configuration_is_still_a_host_failure() {
        let mut config = config();
        config.limits.values.depth = 0;
        let thread = LuaThread::spawn(config).unwrap();
        let job = job("function onStart(id) end", LuaDeadline::Listener, &budget());
        let error = response_once(thread.submit(job).ok().unwrap()).expect_err("invalid host limits");
        assert!(error.reason.contains("limits must be positive"), "{error:?}");
    }

    #[test]
    fn shared_lua_memory_limits_new_work_without_interrupting_a_waiting_owner() {
        let memory = memory::Memory::new(64 << 20);
        let pool = || LuaThread::spawn_in(config(), locale::pin, memory.clone()).unwrap();
        let (send, display) = (pool(), pool());
        let submit = |code: &str| response_once(display.submit(job(code, LuaDeadline::Listener, &budget())).ok().unwrap());
        // What an engine needs before its script runs.
        assert_eq!(count(submit("function onStart(id) return 1 end")), 1.0);
        let engine = memory.usage().used_bytes;
        memory.clear_idle();
        let owner = "onStart = async(function(id) sleep(id, 600000):await()
            local text = string.rep('y', 8000000) return #text end)";
        let (held, response) = waiting(&send, job(owner, LuaDeadline::UserStarted, &budget()));
        let pinned = memory.usage();
        assert_eq!((pinned.active, pinned.idle), (1, 0));
        memory.resize(pinned.used_bytes + engine + (1 << 20));
        let run = || submit("function onStart(id) local text = string.rep('x', 8000000) return #text end");
        let refused = run();
        assert!(matches!(&refused, Ok(HostReply::Lua(LuaReply { value: Value::Undefined, .. }))), "{refused:?}");
        assert!(memory.usage().used_bytes <= memory.limit());
        memory.clear_idle();
        assert_eq!(memory.usage().used_bytes, pinned.used_bytes);
        memory.resize(1);
        let denied = run();
        assert!(matches!(&denied, Ok(HostReply::Failed { message })
            if message.as_unicode() == Some("not enough memory")), "{denied:?}");
        held.answer.send(HostAnswer::Elapsed).unwrap();
        assert_eq!(count(response_once(response)), 8_000_000.0);
        assert_eq!(memory.usage().idle, 0);
        memory.resize(1);
        assert_eq!(memory.usage().used_bytes, 0);
        memory.resize(64 << 20);
        assert_eq!(count(run()), 8_000_000.0);
    }

    const WAIT: &str = "onStart = async(function(id) sleep(id, 600000):await() end)";

    #[test]
    fn output_questions_release_prior_trigger_and_lua_writes_once() {
        let thread = LuaThread::spawn(config()).unwrap();
        let budget = budget();
        let text = |value: &str| Text::from_str(value, &budget).unwrap();
        let mut job = job("onOutput = async(function(id)
            setChatVar(id, 'first', getChatVar(id, 'seed'))
            local answer = alertInput(id, 'first?'):await()
            setChatVar(id, 'answer', answer)
            return alertInput(id, 'second?'):await()
        end)", LuaDeadline::Listener, &budget);
        let HostRequest::Lua { mode, trigger: LuaTrigger::Effect { call, .. }, view, .. } = &mut job.request else { unreachable!() };
        *mode = LuaMode::Trigger(TriggerMode::Output);
        call.entry = text("output");
        view.effects.push(Effect::ChatVariable { name: text("seed"), value: Value::Text(text("one")) });
        job.interactions = true;
        job.output_waits = true;
        let (calls, nested) = mpsc::sync_channel(CALL_QUEUE);
        job.calls = Some(calls);
        let response = thread.submit(job).ok().unwrap();
        for expected in [&["seed", "first"][..], &["answer"][..]] {
            let question = nested.recv_timeout(Duration::from_secs(10)).unwrap();
            let HostCall::OutputWait(_, effects) = question.call else { panic!("missing output question variables") };
            let names: Vec<_> = effects.iter().map(|effect| match effect {
                Effect::ChatVariable { name, .. } => name.as_unicode().unwrap(),
                other => panic!("unexpected output effect {other:?}"),
            }).collect();
            assert_eq!(names, expected, "output question variables");
            question.answer.send(HostAnswer::Page(HostReply::Value(Value::Text(text("two"))))).unwrap();
        }
        assert!(matches!(response_once(response), Ok(HostReply::Lua(_))));
    }

    #[test]
    fn ready_similarity_resumes_before_zero_timer_while_dialog_waits() {
        let thread = LuaThread::spawn(config()).unwrap();
        let budget = budget();
        let code = format!("onStart = async(function(id)
            alertInput(id, 'question')
            local answer = 'still waiting'
            similarity(id, 'query', {{'result'}}):next(function(values) answer = values[1] end)
            {TEST_HOLD}('before-zero-timer')
            sleep(id, 0):await()
            return answer
        end)");
        let mut job = job(&code, LuaDeadline::Listener, &budget);
        let HostRequest::Lua { trigger: LuaTrigger::Effect { call, .. }, .. } = &mut job.request else { unreachable!() };
        call.low_level = true;
        job.interactions = true;
        let (calls, nested) = mpsc::sync_channel(CALL_QUEUE);
        job.calls = Some(calls);
        let (entered, _running) = tokio::sync::oneshot::channel();
        let (release, held) = mpsc::channel();
        test_hold("before-zero-timer", entered, held);
        let response = thread.submit(job).ok().unwrap();
        let _dialog = nested.recv_timeout(Duration::from_secs(10)).unwrap();
        let search = nested.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut values = risunest_ir::OwnedVec::new(&budget).unwrap();
        values.push(Value::Text(Text::from_str("result", &budget).unwrap())).unwrap();
        search.answer.send(HostAnswer::Similarity(HostReply::Value(Value::Array(values)))).unwrap();
        release.send(()).unwrap();
        let reply = response_once(response);
        assert_eq!(text(&reply), Some("result"), "{reply:?}");
    }

    #[test]
    fn waiting_serializes_only_its_engine_and_keeps_globals_through_another_engines_panic() {
        use super::super::lua_edit::TEST_PANIC;
        let thread = LuaThread::spawn(config()).unwrap();
        let counter = || job("n = 0 onStart = async(function(id)
            n = n + 1
            if n == 1 then sleep(id, 600000):await() end
            setChatVar(id, 'count', tostring(n)) end)", LuaDeadline::Listener, &budget());
        let (held, first) = waiting(&thread, counter());
        let second = thread.submit(counter()).ok().unwrap();
        let third = thread.submit(counter()).ok().unwrap();
        let sibling = job(&format!("function onStart(id) {TEST_PANIC}() end"), LuaDeadline::Listener, &budget());
        let failure = thread.submit(sibling).ok().unwrap().recv_timeout(Duration::from_secs(10))
            .expect("a different script of the same character must run").unwrap_err();
        assert_eq!(failure.reason, PANICKED);
        assert!(matches!(second.try_recv(), Err(mpsc::TryRecvError::Empty)));
        held.answer.send(HostAnswer::Elapsed).unwrap();
        for (response, expected) in [(first, "1"), (second, "2"), (third, "3")] {
            let reply = response_once(response);
            assert!(matches!(&reply, Ok(HostReply::Lua(LuaReply { effects, .. }))
                if matches!(effects.as_slice(), [Effect::ChatVariable { value: Value::Text(value), .. }]
                    if value.as_unicode() == Some(expected))), "expected count {expected}, got {reply:?}");
        }
    }

    #[test]
    fn an_edit_batch_acquires_each_listener_when_reached_with_the_preceding_writes() {
        use risunest_cbs_experimental::cbs::processor::{Processor, Snapshot};
        use risunest_ir::rng::Tape;
        let thread = LuaThread::spawn(config()).unwrap();
        let shared = "n = 0 listenEdit('editRequest', function(id, value)
            n = n + 1
            return value .. (getChatVar(id, 'prefix') == 'yes' and getPersonaDescription(id) or '-') .. tostring(n) end)";
        let edit = |triggers| {
            let mut job = job("", LuaDeadline::Listener, &budget());
            job.request = HostRequest::Lua { trigger: LuaTrigger::Edit { index: None }, mode: LuaMode::EditRequest,
                payload: Value::Text(Text::from_str("input", &job.budget).unwrap()), view: LuaView::default() };
            job.triggers = triggers;
            job
        };
        let first = "listenEdit('editRequest', function(id, value)
            setChatVar(id, 'prefix', 'yes') sleep(id, 600000):await() return value .. '!' end)";
        let mut batch = edit(vec![first.into(), shared.into()]);
        batch.snapshot = Arc::new(ConversationSnapshot { root: serde_json::json!({ "personaPrompt": "+{{getvar::prefix}}" }),
            ..ConversationSnapshot::default() });
        batch.processor = Some(Box::new(Processor::new(Snapshot::default(), Tape::new(Vec::new()))));
        let (held, batch) = waiting(&thread, batch);
        let other = thread.submit(edit(vec![shared.into()])).ok().unwrap().recv_timeout(Duration::from_secs(10))
            .expect("a later listener must remain available until the batch reaches it");
        assert_eq!(text(&other), Some("input-1"), "{other:?}");
        held.answer.send(HostAnswer::Elapsed).unwrap();
        let reply = response_once(batch);
        assert_eq!(text(&reply), Some("input!+yes2"), "{reply:?}");
        assert!(matches!(reply, Ok(HostReply::Lua(LuaReply { effects, .. })) if effects.len() == 1));
    }

    #[test]
    fn idle_lru_is_global_while_an_engine_waits() {
        let thread = LuaThread::spawn(LuaThreadConfig { capacity: 2, ..config() }).unwrap();
        let (held, running) = waiting(&thread, job(WAIT, LuaDeadline::Listener, &budget()));
        let use_engine = |owner: &str| {
            let mut job = job("n = 0 function onStart(id) n = n + 1 return n end", LuaDeadline::Listener, &budget());
            job.owner = owner.into();
            count(response_once(thread.submit(job).ok().unwrap()))
        };
        assert_eq!([use_engine("a"), use_engine("b"), use_engine("a")], [1., 1., 2.]);
        assert_eq!([use_engine("c"), use_engine("a"), use_engine("b")], [1., 3., 1.]);
        held.answer.send(HostAnswer::Elapsed).unwrap();
        assert!(matches!(response_once(running), Ok(HostReply::Lua(_))));
    }

    fn sleeper(owner: usize) -> LuaJob {
        let mut job = job(WAIT, LuaDeadline::Listener, &budget());
        job.owner = owner.to_string();
        job
    }

    #[test]
    fn saturation_queues_the_next_engine_until_one_finishes() {
        let thread = LuaThread::spawn(config()).unwrap();
        let mut waits = (0..MAX_ACTIVE).map(|i| waiting(&thread, sleeper(i))).collect::<Vec<_>>();
        let next = thread.submit(job("function onStart(id) return 'next' end", LuaDeadline::Listener, &budget())).ok().unwrap();
        assert!(matches!(next.recv_timeout(Duration::from_millis(200)), Err(mpsc::RecvTimeoutError::Timeout)));
        let (held, response) = waits.pop().unwrap();
        held.answer.send(HostAnswer::Elapsed).unwrap();
        assert!(matches!(response_once(response), Ok(HostReply::Lua(_))));
        assert_eq!(text(&response_once(next)), Some("next"));
    }

    #[test]
    fn shutdown_ends_both_owner_waits_and_cancels_queued_jobs() {
        let mut thread = LuaThread::spawn(config()).unwrap();
        let waits = [waiting(&thread, sleeper(0)), waiting(&thread, sleeper(1))];
        let queued = thread.submit(sleeper(0)).ok().unwrap();
        thread.shutdown();
        assert!(matches!(response_once(queued), Ok(HostReply::Cancelled)));
        for (held, response) in waits {
            assert!(matches!(response_once(response), Ok(HostReply::Cancelled)));
            assert!(held.answer.send(HostAnswer::Elapsed).is_err());
        }
    }

    fn panic_prefix(response: LuaResponse) {
        let failure = response.expect_err("a host panic must fail the request");
        assert_eq!(failure.reason, PANICKED);
        assert!(matches!(failure.effects.as_slice(),
            [Effect::ChatVariable { name, value: Value::Text(value) }]
                if name.as_unicode() == Some("before") && value.as_unicode() == Some("1")),
            "only writes before the panic may survive: {:?}", failure.effects);
    }

    #[test]
    fn callback_panics_through_submit_fail_once_and_replace_only_the_faulty_engine() {
        use super::super::lua_edit::TEST_PANIC;
        let budget = budget();
        let thread = LuaThread::spawn(config()).unwrap();
        let unaffected = "count = 0 function onStart(id) count = count + 1 return count end";
        let submit = |code: &str, panic| response_once(thread.submit(panic_job(code, panic, &budget)).ok().unwrap());
        for caught in [
            format!("{TEST_PANIC}()"),
            format!("pcall({TEST_PANIC})"),
            format!("xpcall({TEST_PANIC}, function() setChatVar(id, 'handler', 'forbidden') end)"),
            format!("coroutine.resume(coroutine.create({TEST_PANIC}))"),
            format!("coroutine.wrap(function() pcall({TEST_PANIC}) end)()"),
        ] {
            let code = format!("count = 0 function onStart(id)
                count = count + 1
                if getChatVar(id, 'boom') == 'yes' then
                    setChatVar(id, 'before', '1')
                    {caught}
                    setChatVar(id, 'after', 'forbidden')
                end
                return count
            end");
            assert_eq!([count(submit(&code, false)), count(submit(&code, false))], [1.0, 2.0], "{caught}");
            // A healthy key must survive the faulty engine's removal.
            let healthy_before = count(submit(unaffected, false));
            panic_prefix(submit(&code, true));
            assert_eq!([count(submit(&code, false)), count(submit(&code, false))], [1.0, 2.0], "{caught}");
            assert_eq!(count(submit(unaffected, false)), healthy_before + 1.0, "{caught}");
        }
    }

    #[test]
    fn runtime_unwind_through_submit_preserves_prefix_and_restarts_the_faulty_engine() {
        use super::super::lua_edit::TEST_UNWIND;
        let budget = budget();
        let thread = LuaThread::spawn(config()).unwrap();
        let code = format!("count = 0 onStart = async(function(id)
            count = count + 1
            if getChatVar(id, 'boom') == 'yes' then
                setChatVar(id, 'before', '1')
                {TEST_UNWIND}()
                sleep(id, 0):await()
                setChatVar(id, 'after', 'forbidden')
            end
            return count
        end)");
        // Waits only with an owner, which the panic never reaches.
        let (calls, _owner) = mpsc::sync_channel(CALL_QUEUE);
        let submit = |panic| {
            let job = LuaJob { calls: Some(calls.clone()), ..panic_job(&code, panic, &budget) };
            response_once(thread.submit(job).ok().unwrap())
        };
        assert_eq!([count(submit(false)), count(submit(false))], [1.0, 2.0]);
        panic_prefix(submit(true));
        assert_eq!([count(submit(false)), count(submit(false))], [1.0, 2.0]);
    }

    #[test]
    fn an_owned_persona_processor_crosses_to_the_lua_thread() {
        use risunest_cbs_experimental::cbs::processor::{Processor, Snapshot};
        use risunest_ir::rng::Tape;
        let budget = budget();
        let thread = LuaThread::spawn(config()).unwrap();
        let mut job = job("function onStart(id) setChatVar(id, 'scope', 'thread-value') return getPersonaDescription(id) end",
            LuaDeadline::Listener, &budget);
        job.snapshot = Arc::new(ConversationSnapshot { root: serde_json::json!({ "personaPrompt": "persona {{getvar::scope}}" }),
            ..ConversationSnapshot::default() });
        job.processor = Some(Box::new(Processor::new(Snapshot::default(), Tape::new(Vec::new()))));
        let reply = response_once(thread.submit(job).ok().unwrap());
        assert_eq!(text(&reply), Some("persona thread-value"), "{reply:?}");
        assert!(matches!(&reply, Ok(HostReply::Lua(LuaReply { effects, .. }))
            if matches!(effects.as_slice(), [Effect::ChatVariable { name, value: Value::Text(value) }]
                if name.as_unicode() == Some("scope") && value.as_unicode() == Some("thread-value"))), "{reply:?}");
    }

    // Sets this thread's C locale to one with a decimal comma; false when the system has none.
    #[cfg(windows)]
    fn decimal_comma() -> bool {
        use std::ffi::{c_char, c_int};
        unsafe extern "C" {
            fn _configthreadlocale(kind: c_int) -> c_int;
            fn setlocale(category: c_int, locale: *const c_char) -> *mut c_char;
        }
        // SAFETY: per-thread locale as `locale::pin` sets it, with a NUL-terminated name.
        unsafe { _configthreadlocale(1) != -1 && !setlocale(0, c"de-DE".as_ptr()).is_null() }
    }

    #[cfg(unix)]
    fn decimal_comma() -> bool {
        // SAFETY: as in `locale::pin`; the locale object stays allocated for the process.
        unsafe {
            [c"de_DE.UTF-8", c"de_DE.utf8", c"de_DE"].iter().any(|name| {
                let locale = libc::newlocale(libc::LC_ALL_MASK, name.as_ptr(), std::ptr::null_mut());
                !locale.is_null() && !libc::uselocale(locale).is_null()
            })
        }
    }

    // A thread that cannot pin its locale does not start, so its owner holds no thread that would fail every request.
    #[test]
    fn a_thread_that_cannot_pin_its_locale_does_not_start() {
        let error = LuaThread::spawn_pinned(config(), || Err("lua-locale".into())).err().expect("a thread without its locale");
        assert_eq!(error.to_string(), "lua-locale");
        assert!(LuaThread::spawn_pinned(config(), || Ok(())).is_ok());
    }

    // Lua formats and parses numbers through the C locale; the pin keeps a decimal point whatever the process locale is. An
    // engine with a C library of its own never sees that locale.
    #[test]
    fn the_pinned_locale_keeps_a_decimal_point() {
        std::thread::spawn(|| {
            let budget = budget();
            let mut host = LuaHost::new(Limits::default(), Deadlines::default(), 4).unwrap();
            let snapshot = Arc::new(ConversationSnapshot::default());
            let code = "function onStart(id)
                return table.concat({ tostring(1.5), string.format('%.14g', 2.25), tostring(tonumber('3,5')), json.encode({ 0.5 }) }, '|')
            end";
            let mut run = || {
                let context = Context { owner: "char-b", triggers: &[], records: Records::Snapshot(&snapshot),
                    cancellation: &Cancellation::default(), budget: &budget };
                let response = answer(&mut host, request(code, LuaDeadline::Listener, &budget), context).map_err(|failure| LuaFailure::plain(failure.reason));
                text(&response).map(str::to_owned)
            };
            if decimal_comma() {
                let shared = !super::super::lua_engines::engine().about().isolated;
                assert_eq!(run().as_deref(), Some(if shared { "1,5|2,25|3,5|[0,5]" } else { "1.5|2.25|nil|[0.5]" }));
            }
            locale::pin().unwrap();
            assert_eq!(run().as_deref(), Some("1.5|2.25|nil|[0.5]"));
        }).join().unwrap();
    }
}
