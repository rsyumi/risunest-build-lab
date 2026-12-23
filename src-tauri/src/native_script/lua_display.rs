//! The `editDisplay` listeners of one chat row. They run on their own Lua thread, which no send waits for, and read the
//! conversation row by row. A listener that cannot run here is left out: the text and the writes made before it stay,
//! and the listeners after it run.
use super::super::access::{HistorySelection, NumberArgument};
use super::super::lua_edit::{edit_reply, ir_limits, note, property_key, Batch, EditMode, LuaHost, OwnerCalls, Status};
use super::super::lua_values::{project_rows, HistoryText, Rows};
use super::super::lua_variables::{RawOperation, ScopeKind, VariableFinish};
use super::super::lua_view::{ir_value, Assigned, Conversation, Overlay, PersonaProcessor, RecordValues};
use super::super::access::FullMessage;
use super::{ConversationSnapshot, Deadlines, HostAnswer, HostCall, LuaFailure, LuaJob, LuaResponse, LuaThread, LuaThreadConfig, NestedCall,
    RequestListenerNotice, RequestListenerNoticeSink, Turn, CALL_QUEUE, LIMITS};
use crate::native_generation::lua_lore::LoreRng;
use crate::persistent_store::script_access::owned_value_bytes;
use crate::render_display_cbs::history::History;
use risunest_ir::stage::{Effect, HostReply, HostRequest, LuaReply, LuaTrigger, PageCall, ScopedTextProcessor};
use risunest_ir::{Budget, Charge, Text, Value};
use risunest_lorebook::selector::LoreInput;
use risunest_native_lua_experimental::{Cancellation, DateRead, Scalar, ValueLimits, VariableValue};
use risunest_records::edits::window_at_index;
use serde_json::Value as Json;
use std::{cell::RefCell, collections::VecDeque, hash::{DefaultHasher, Hash, Hasher}, ops::ControlFlow, ops::Range, rc::Rc,
    sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc, Mutex, PoisonError}, time::{Duration, SystemTime, UNIX_EPOCH}};

/// `ENGINE_LIMIT` and `ROW_FAILURE_LIMIT` of `luaDisplayTimeouts.ts`.
const ENGINE_LIMIT: usize = 64;
const ROW_FAILURE_LIMIT: usize = 256;
/// As many listener engines stay ready as the send keeps.
const ENGINE_CACHE: usize = 16;
/// How often a display that waits for its listeners looks for its own cancellation.
const POLL: Duration = Duration::from_millis(20);

/// A budget for one row's Lua data, so a listener past it leaves room for the rest of the display.
pub(crate) fn budget(cancel: Arc<AtomicBool>) -> Result<Budget, risunest_ir::Error> { Budget::new(ir_limits(), cancel) }

/// Gets each variable a listener reads, `None` for a read that names none.
pub(crate) type VariableObserver = Arc<dyn Fn(Option<&[u16]>) + Send + Sync>;

/// The chat row a display listener renders.
#[derive(Clone, Hash)]
pub(crate) struct ListenerRow {
    pub conversation_id: String,
    pub index: i64,
    pub message_id: String,
    /// The send that streams the row, while no record holds it.
    pub reply: Option<(String, u64)>,
}

/// The listeners that timed out: the displays asked for before the timeout skip them, and so do later ones of the same
/// row with the same text. Each partial text of a streamed reply is another one, so there the whole reply counts as one text.
#[derive(Default)]
struct Timeouts {
    engines: VecDeque<(u64, f64)>,
    rows: VecDeque<u64>,
}

fn hash(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// `Date.now()`.
pub(crate) fn now() -> f64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |time| time.as_millis() as f64) }

impl Timeouts {
    fn skips(&mut self, engine: u64, requested: f64, row: u64) -> bool {
        if self.engines.iter().any(|(id, through)| *id == engine && requested <= *through) { return true; }
        let Some(at) = self.rows.iter().position(|known| *known == row) else { return false };
        self.rows.remove(at);
        self.rows.push_back(row);
        true
    }

    fn note(&mut self, engine: u64, row: u64) {
        self.engines.retain(|(id, _)| *id != engine);
        self.engines.push_back((engine, now()));
        if self.engines.len() > ENGINE_LIMIT { self.engines.pop_front(); }
        self.rows.retain(|known| *known != row);
        self.rows.push_back(row);
        if self.rows.len() > ROW_FAILURE_LIMIT { self.rows.pop_front(); }
    }
}

#[derive(Default)]
struct Report { timed_out: AtomicBool, skipped: AtomicBool }

/// What a display listener's turn carries beside its job.
pub(super) struct DisplayTurn {
    rows: History,
    observe: VariableObserver,
    timeouts: Arc<Mutex<Timeouts>>,
    requested: f64,
    row: ListenerRow,
    report: Arc<Report>,
    cancellation: Cancellation,
}

/// One row's listeners.
pub(crate) struct Listen {
    pub request: HostRequest,
    pub owner: String,
    pub triggers: Vec<String>,
    pub snapshot: Arc<ConversationSnapshot>,
    pub processor: Box<dyn ScopedTextProcessor + Send>,
    pub budget: Budget,
    pub rows: History,
    pub observe: VariableObserver,
    /// When the view asked for the display, as `Date.now()`.
    pub requested: f64,
    pub row: ListenerRow,
}

/// The Lua thread of the display and the listeners that timed out on it.
pub(crate) struct DisplayLua {
    deadlines: Deadlines,
    thread: Mutex<Option<LuaThread>>,
    timeouts: Arc<Mutex<Timeouts>>,
}

impl DisplayLua {
    pub(crate) fn new(deadlines: Deadlines) -> Self {
        Self { deadlines, thread: Mutex::default(), timeouts: Arc::default() }
    }

    /// Starts the listeners; `None` when the thread cannot start.
    pub(crate) fn listen(&self, listen: Listen) -> Option<Listening> {
        let Listen { request, owner, triggers, snapshot, processor, budget, rows, observe, requested, row } = listen;
        let mut thread = self.thread.lock().unwrap_or_else(PoisonError::into_inner);
        if thread.is_none() {
            let config = LuaThreadConfig { limits: LIMITS, deadlines: self.deadlines, capacity: ENGINE_CACHE };
            *thread = LuaThread::spawn(config).ok();
        }
        let (sender, calls) = mpsc::sync_channel(CALL_QUEUE);
        let report = Arc::new(Report::default());
        let job = LuaJob { request, owner, triggers, snapshot, processor: Some(processor), budget: budget.clone(),
            request_listener_notice: None, record_writes: false, interactions: true, output_waits: false, reread: false, calls: Some(sender),
            stopped: None };
        let cancellation = Cancellation::default();
        let display = DisplayTurn { rows, observe, timeouts: self.timeouts.clone(), requested, row, report: report.clone(),
            cancellation: cancellation.clone() };
        let response = thread.as_ref()?.queue(job, Some(display)).ok()?;
        Some(Listening { response, calls, budget, report, avatar: None, cancellation })
    }

    /// Ends the engines, as a page load ends the ones the page holds.
    pub(crate) fn reset(&self) {
        let thread = self.thread.lock().unwrap_or_else(PoisonError::into_inner).take();
        *self.timeouts.lock().unwrap_or_else(PoisonError::into_inner) = Timeouts::default();
        // A running listener ends with its display, which a page load cancels.
        if let Some(thread) = thread { let _ = std::thread::Builder::new().name("render-display-lua".into()).spawn(move || drop(thread)); }
    }
}

/// What the listeners came to.
pub(crate) struct Heard {
    /// None when the host failed, which leaves the text as it was.
    pub value: Option<Value>,
    pub effects: Vec<Effect>,
    pub timed_out: bool,
    pub skipped: bool,
}

pub(crate) enum Progress {
    /// A listener asks for the avatar's inlay text and waits for [`Listening::answer`].
    Avatar { persona: bool },
    Done(Heard),
    Cancelled,
}

/// The running listeners of one row.
pub(crate) struct Listening {
    response: mpsc::Receiver<LuaResponse>,
    calls: mpsc::Receiver<NestedCall>,
    budget: Budget,
    report: Arc<Report>,
    avatar: Option<mpsc::Sender<HostAnswer>>,
    cancellation: Cancellation,
}

/// A listener does not outlive the display that waits for it, so the next row of its card gets the engine.
impl Drop for Listening {
    fn drop(&mut self) { self.cancellation.cancel(); }
}

impl Listening {
    pub(crate) fn next(&mut self) -> Progress {
        loop {
            match self.calls.recv_timeout(POLL) {
                Ok(NestedCall { call: HostCall::Page(PageCall::GetMainImage { persona }), answer, .. }) => {
                    self.avatar = Some(answer);
                    return Progress::Avatar { persona };
                }
                // The other owner calls need a permission no display listener holds. Dropping the answer ends the listener.
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => if self.budget.check().is_err() { return Progress::Cancelled; },
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let (value, effects, failed) = match self.response.recv() {
            Ok(Ok(HostReply::Lua(LuaReply { value, effects, .. }))) => (Some(value), effects, false),
            Ok(Ok(HostReply::Cancelled)) => return Progress::Cancelled,
            Ok(Err(LuaFailure { effects, .. })) if self.budget.check().is_ok() => (None, effects, true),
            Ok(Err(_)) => return Progress::Cancelled,
            Ok(Ok(_)) | Err(_) => (None, Vec::new(), true),
        };
        Progress::Done(Heard { value, effects, timed_out: self.report.timed_out.load(Ordering::Relaxed),
            skipped: failed || self.report.skipped.load(Ordering::Relaxed) })
    }

    /// The avatar's inlay text, or the message its lookup failed with.
    pub(crate) fn answer(&mut self, text: Result<&Text, &Text>) -> Result<(), risunest_ir::Error> {
        let reply = match text {
            Ok(text) => HostReply::Value(Value::Text(text.copy(&self.budget)?)),
            Err(message) => HostReply::Failed { message: message.copy(&self.budget)? },
        };
        if let Some(answer) = self.avatar.take() { let _ = answer.send(HostAnswer::Page(reply)); }
        Ok(())
    }
}

/// Runs the turn's next listener, handing the batch over between engines as the send's listeners do.
pub(super) fn listener(host: &mut LuaHost, mut turn: Box<Turn>) -> ControlFlow<LuaResponse, Box<Turn>> {
    let Turn { job, index: at, listeners, overlay, display } = &mut *turn;
    let (Some(display), HostRequest::Lua { trigger: LuaTrigger::Edit { index }, payload, view, .. }) = (display.as_ref(), &mut job.request)
        else { return ControlFlow::Break(Err(LuaFailure::plain("lua-display-request"))) };
    let bound = match overlay.take() {
        Some(overlay) => overlay.bind(),
        None => match Overlay::new(job.snapshot.clone(), view, false, &job.budget) {
            Ok(overlay) => match job.processor.take() {
                Some(processor) => overlay.with_processor(Rc::new(RefCell::new(processor))),
                None => overlay,
            }.with_lists(display.rows.lists()),
            Err(label) => return ControlFlow::Break(Err(LuaFailure::plain(label))),
        }
    };
    let bound = Rc::new(bound);
    let source: Rc<dyn Conversation> = Rc::new(DisplaySource { overlay: bound.clone(), budget: RefCell::new(job.budget.clone()),
        rows: display.rows.clone(), observe: display.observe.clone() });
    let batch = Batch { owner: &job.owner, mode: EditMode::Display, content: std::mem::replace(payload, Value::Undefined), index: *index,
        triggers: &job.triggers[*at..=*at], source: &source, cancellation: &display.cancellation, budget: &job.budget };
    let engine = hash((&job.owner, &job.triggers[*at]));
    let row = match listeners.data(&batch.content) {
        Value::Text(text) if display.row.reply.is_none() => hash((engine, &display.row, text.units().collect::<Vec<_>>())),
        _ => hash((engine, &display.row)),
    };
    let timeouts = || display.timeouts.lock().unwrap_or_else(PoisonError::into_inner);
    let skips = timeouts().skips(engine, display.requested, row);
    let mut status = Ok(None);
    if !skips {
        let late = Arc::new(AtomicBool::new(false));
        let seen = late.clone();
        let notice: RequestListenerNoticeSink = Arc::new(move |kind| {
            if matches!(kind, RequestListenerNotice::Timeout) { seen.store(true, Ordering::Relaxed); }
        });
        host.calls = job.calls.take().map(|calls| OwnerCalls { calls, interactions: job.interactions, reread: false });
        status = host.run_listeners(&batch, Some(&notice), false, listeners);
        job.calls = host.calls.take().map(|owner| owner.calls);
        if late.load(Ordering::Relaxed) {
            timeouts().note(engine, row);
            // Only a handler that ran out of time is announced.
            if !matches!(status, Ok(Some(Status::Completed))) { display.report.timed_out.store(true, Ordering::Relaxed); }
        }
        if status.is_err() {
            note("lua-listener-skipped", EditMode::Display.listener());
            display.report.skipped.store(true, Ordering::Relaxed);
            status = Ok(None);
        }
    }
    *at += 1;
    let last = *at == job.triggers.len();
    let content = batch.content;
    if !matches!(status, Ok(None)) || last {
        let result = std::mem::take(listeners).finish(content, status);
        return ControlFlow::Break(edit_reply(result, &*source, None, true, false).map_err(LuaFailure::from_edit));
    }
    *payload = content;
    drop(source);
    match Rc::try_unwrap(bound).map_err(|_| "lua-overlay-busy".to_owned()).and_then(Overlay::into_owned) {
        Ok(owned) => *overlay = Some(owned),
        Err(reason) => return ControlFlow::Break(Err(LuaFailure::plain(reason))),
    }
    ControlFlow::Continue(turn)
}

/// The overlay of the stored records with the conversation's rows read as the listener asks for them. A display listener
/// writes chat variables only, so the row writes reach the overlay's empty list and nothing calls them.
struct DisplaySource {
    overlay: Rc<Overlay>,
    budget: RefCell<Budget>,
    rows: History,
    observe: VariableObserver,
}

struct ObservedRecords<'a> { records: &'a dyn RecordValues, observe: &'a VariableObserver }

impl RecordValues for ObservedRecords<'_> {
    fn field(&self, record: &str, field: &str) -> Result<Option<Value>, String> {
        if record == "root" && field == "globalChatVariables" { (self.observe)(None); }
        self.records.field(record, field)
    }
}

impl DisplaySource {
    fn budget(&self) -> Budget { self.budget.borrow().clone() }

    fn at(&self, index: f64) -> Option<usize> { window_at_index(index, 0, self.rows.len()) }

    fn read(&self, range: Range<usize>) -> Result<(Vec<Json>, Vec<Charge>), String> {
        let budget = self.budget();
        let (mut rows, mut held) = (Vec::with_capacity(range.len()), Vec::with_capacity(range.len()));
        for index in range {
            budget.work(1).map_err(limit)?;
            let row = self.rows.json(index).map_err(|_| "lua-display-history")?;
            held.push(budget.reserve_owned(owned_value_bytes(&row)).map_err(limit)?);
            rows.push(row);
        }
        Ok((rows, held))
    }

    fn observe_name(&self, key: &str) { (self.observe)(Some(&key.encode_utf16().collect::<Vec<_>>())); }
}

fn limit(_: risunest_ir::Error) -> String { "lua-host-limit".into() }

impl Conversation for DisplaySource {
    fn bind_variable_budget(&self, budget: &Budget) -> Result<(), String> {
        *self.budget.borrow_mut() = budget.clone();
        self.overlay.bind_variable_budget(budget)
    }
    fn begin(&self) -> Result<(), String> { self.overlay.begin() }
    fn end(&self) -> Result<(), String> { self.overlay.end() }

    fn variable(&self, key: &str) -> Result<Option<Scalar>, String> {
        self.observe_name(key);
        self.overlay.variable(key)
    }
    fn set_variable(&self, key: &str, value: &Assigned) -> Result<bool, String> { self.overlay.set_variable(key, value) }
    fn variable_input(&self, key: &str, limits: ValueLimits) -> Result<VariableValue, String> {
        self.observe_name(key);
        self.overlay.variable_input(key, limits)
    }
    fn raw_variable_input(&self, key: &VariableValue, limits: ValueLimits) -> Result<VariableValue, String> {
        (self.observe)(Some(&property_key(Some(key), &self.budget())?.units().collect::<Vec<_>>()));
        self.overlay.raw_variable_input(key, limits)
    }
    fn set_raw_variable(&self, key: VariableValue, value: Assigned,
        prepare: &mut dyn FnMut(&RawOperation) -> Result<(), String>) -> Result<bool, String> {
        self.overlay.set_raw_variable(key, value, prepare)
    }
    fn set_raw_variable_forced(&self, key: VariableValue, value: Assigned,
        prepare: &mut dyn FnMut(&RawOperation) -> Result<(), String>) -> Result<bool, String> {
        self.overlay.set_raw_variable_forced(key, value, prepare)
    }
    fn open_variable_scope(&self, kind: ScopeKind) -> Result<(), String> { self.overlay.open_variable_scope(kind) }
    fn finish_variables(&self, finish: VariableFinish) -> Result<Vec<Effect>, String> { self.overlay.finish_variables(finish) }

    fn record_field(&self, record: &str, field: &str) -> Result<Option<Json>, String> {
        if record == "root" && field == "globalChatVariables" { (self.observe)(None); }
        self.overlay.record_field(record, field)
    }
    fn read_records(&self, budget: &Budget, read: &mut dyn FnMut(&dyn RecordValues) -> Result<(), String>) -> Result<(), String> {
        self.overlay.read_records(budget, &mut |records| read(&ObservedRecords { records, observe: &self.observe }))
    }
    fn refresh_persona_history(&self, processor: &PersonaProcessor, budget: &Budget) -> Result<(), String> {
        self.overlay.refresh_persona_history(processor, budget)
    }
    fn has_processor(&self) -> bool { self.overlay.has_processor() }
    fn visit_lore(&self, budget: &Budget, visit: &mut dyn FnMut(&Value) -> Result<(), String>) -> Result<(), String> {
        self.overlay.visit_lore(budget, visit)
    }
    fn lore_input(&self, budget: &Budget) -> Result<(LoreInput, f64, LoreRng, Charge), String> { self.overlay.lore_input(budget) }
    fn expand_cbs(&self, input: &Text, budget: &Budget) -> Result<Text, String> { self.overlay.expand_cbs(input, budget) }
    fn persona_description(&self, budget: &Budget) -> Result<Option<Value>, String> { self.overlay.persona_description(budget) }
    fn date(&self, read: DateRead) -> Option<f64> { self.overlay.date(read) }

    fn length(&self) -> Result<i64, String> { i64::try_from(self.rows.len()).map_err(|_| "history length exceeds the index range".into()) }

    fn message_field(&self, index: f64, field: &str) -> Result<Option<Json>, String> {
        let Some(at) = self.at(index) else { return Ok(None) };
        if field == "role" { return self.rows.role(at).map_err(|_| "lua-display-history".into()); }
        let (mut rows, _held) = self.read(at..at + 1)?;
        Ok(rows[0].get_mut(field).map(Json::take))
    }

    fn message_value(&self, index: f64, field: &str, budget: &Budget) -> Result<Option<Value>, String> {
        budget.work(1).map_err(limit)?;
        self.message_field(index, field)?.map(|value| ir_value(&value, budget)).transpose()
    }

    fn history(&self, selection: HistorySelection, full: bool, limits: ValueLimits) -> Result<HistoryText, String> {
        let total = self.rows.len();
        let result = match selection {
            HistorySelection::One(NumberArgument::Invalid) | HistorySelection::Recent(NumberArgument::Invalid) =>
                return Err("script access: HistoryCoercion".into()),
            HistorySelection::One(NumberArgument::Value(index)) => {
                let (rows, _held) = self.at(index).map_or(Ok(Default::default()), |at| self.read(at..at + 1))?;
                project_rows(Rows::One(rows.first()), full, limits, &self.budget())
            }
            selection => {
                let start = match selection {
                    // The count already holds JS max(0, floor(count || 0)); NaN reaches slice as zero.
                    HistorySelection::Recent(NumberArgument::Value(count)) if !count.is_nan() && count < total as f64 =>
                        if count <= 0.0 { total } else { total - count as usize },
                    _ => 0,
                };
                let (rows, _held) = self.read(start..total)?;
                project_rows(Rows::Many(&mut rows.iter()), full, limits, &self.budget())
            }
        };
        result.map_err(|error| match error {
            super::super::access::Error::Limit(_) => "lua-host-limit".into(),
            error => format!("script access: {error:?}"),
        })
    }

    fn cut(&self, start: f64, end: Option<f64>) -> Result<(), String> { self.overlay.cut(start, end) }
    fn set_message(&self, index: f64, field: &'static str, value: String) -> Result<(), String> { self.overlay.set_message(index, field, value) }
    fn remove(&self, index: f64) -> Result<(), String> { self.overlay.remove(index) }
    fn insert(&self, index: f64, message: Json) -> Result<(), String> { self.overlay.insert(index, message) }
    fn append(&self, message: Json) -> Result<(), String> { self.overlay.append(message) }
    fn replace_prepared(&self, messages: Vec<FullMessage>, prepare: &mut dyn FnMut(&[Json]) -> Result<(), String>) -> Result<Vec<Json>, String> {
        self.overlay.replace_prepared(messages, prepare)
    }
}
