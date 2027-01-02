//! Lua 5.4 in the process of the app. [`NATIVE`] is the engine behind the contract of `risunest_lua_engine`; [`Runtime`] also
//! has the entry points of its own tests and of the containment probes.
mod conversion;
mod engine;
mod functions;
mod history;
mod scalar;
mod syntax;
mod value_input;
mod wasmoon;
#[cfg(test)]
mod engine_tests;
#[cfg(test)]
mod scalar_tests;
pub use engine::NATIVE;
#[cfg(any(test, feature = "packed"))]
pub use engine::open_packed;
pub use wasmoon::start_clock;
pub use risunest_lua_engine::{diagnostic, Cancellation, Limits, MemoryBudget, Scalar, ScalarReturn, Services, Terminal, ValueLimits};
use conversion::Conversion;
use scalar::ScalarConversion;
use mlua::{Lua, LuaOptions, MultiValue, StdLib, Thread, TerminalReason, UserData, Value};
use mlua::thread::ThreadStatus;
use risunest_lua_engine::{js_string_bytes, js_string_units, DateRead, Held, InteractionReply, Wait, MEMORY_LABEL};
use serde_json::Value as Json;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The allowance of the app as the allocator of Lua calls it.
struct SharedBudget(Arc<dyn MemoryBudget>);

impl mlua::MemoryBudget for SharedBudget {
    fn try_reserve(&self, bytes: usize) -> bool { self.0.try_reserve(bytes) }
    fn release(&self, bytes: usize) { self.0.release(bytes); }
}

struct Budget {
    deadline: Instant,
    cancellation: Cancellation,
    terminal: Option<Terminal>,
    /// What may still be converted before the next look at the clock: a value, or 4 KiB, for each.
    unwatched: usize,
}

impl Budget {
    /// Takes a value of `bytes` from what may be converted without a look at the clock. Tells whether that was enough.
    fn spend(&mut self, bytes: usize) -> bool {
        let cost = 1 + (bytes >> 12);
        let enough = cost <= self.unwatched && self.terminal.is_none() && !self.cancellation.is_cancelled();
        self.unwatched = self.unwatched.saturating_sub(cost);
        enough
    }

    fn check(&mut self) -> Option<Terminal> {
        self.unwatched = 64;
        if self.terminal.is_none() {
            self.terminal = if self.cancellation.is_cancelled() {
                Some(Terminal::Cancelled)
            } else if Instant::now() >= self.deadline {
                Some(Terminal::Deadline)
            } else {
                None
            };
        }
        self.terminal
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct HostRequest {
    pub id: u64,
    pub service: String,
    pub arguments: Vec<Json>,
}

impl UserData for HostRequest {}

#[derive(Debug, PartialEq)]
pub enum Step {
    /// The script yielded a plain value from its entry coroutine. The next `step` resumes it.
    Suspended,
    Awaiting(HostRequest),
    Complete(Json),
    ScalarComplete(Scalar),
    /// The listener's string result as Wasmoon reads it into JS, or `None` when it keeps the data.
    ListenerComplete(Option<Vec<u16>>),
    IgnoredComplete,
    Failed(String),
    Terminal(Terminal),
}

#[derive(Clone, Copy)]
enum ResultMode { Json, Scalar, Values, Listener, Ignore }

struct Invocation {
    thread: Thread,
    arguments: MultiValue,
    waiting: Option<HostRequest>,
    result_mode: ResultMode,
}

/// A single owner retains globals across completed invocations. A terminal
/// invocation retires the entire VM. Only external Cancellation handles are Send.
pub struct Runtime {
    lua: Lua,
    limits: Limits,
    budget: Rc<RefCell<Option<Budget>>>,
    active: Option<Invocation>,
    retired: bool,
    entry: Rc<Cell<usize>>,
    fresh: bool,
    declined: Rc<RefCell<Option<String>>>,
    profile: Option<wasmoon::Profile>,
    panicked: Rc<Cell<bool>>,
    /// The instant timer due times count from.
    origin: Instant,
    services: Rc<Services>,
}

/// The invocation deadline after a host wait of `waited`: the wait does not count against it.
fn resumed_deadline(deadline: Instant, waited: Duration) -> Instant { deadline.checked_add(waited).unwrap_or(deadline) }

/// Runs host code a Lua callback calls. A panic retires the VM before it resumes into mlua, so card code that catches
/// the resumed error (`coroutine.resume`) cannot continue, and `Runtime::panicked` reports it.
fn guarded<T>(lua: &Lua, panicked: &Cell<bool>, run: impl FnOnce() -> T) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
        Ok(value) => value,
        Err(payload) => {
            panicked.set(true);
            lua.retire_terminal(TerminalReason::Cancelled);
            std::panic::resume_unwind(payload)
        }
    }
}

/// Pause both copies of the Lua deadline while the owner answers a host call.
fn wait_for_owner<T>(lua: &Lua, budget: &RefCell<Option<Budget>>, wait: impl FnOnce() -> Option<T>) -> mlua::Result<T> {
    if let Some(reason) = budget.borrow_mut().as_mut().and_then(Budget::check) {
        lua.retire_terminal(match reason { Terminal::Cancelled => TerminalReason::Cancelled, Terminal::Deadline => TerminalReason::Deadline });
        return Err(mlua::Error::runtime("invocation already terminated"));
    }
    let started = Instant::now();
    let Some(answer) = wait() else {
        lua.retire_terminal(TerminalReason::Cancelled);
        return Err(mlua::Error::runtime("invocation cancelled"));
    };
    let mut current = budget.borrow_mut();
    let current = current.as_mut().ok_or_else(|| mlua::Error::runtime("no active invocation"))?;
    current.deadline = resumed_deadline(current.deadline, started.elapsed());
    lua.disarm_terminal_budget();
    lua.arm_terminal_budget(current.deadline, current.cancellation.flag().clone())?;
    Ok(answer)
}

impl Runtime {
    /// A VM of the JSON profile, whose scripts have `hostAwait`.
    pub fn new(limits: Limits) -> mlua::Result<Self> {
        let runtime = Self::with_services(limits, None, Services::default())?;
        runtime.install_host_await()?;
        Ok(runtime)
    }

    /// A VM without `hostAwait`, whose allocations the allowance admits from the start.
    pub fn with_services(limits: Limits, budget: Option<Arc<dyn MemoryBudget>>, services: Services) -> mlua::Result<Self> {
        Self::bare(limits, budget, services, false)
    }

    /// `packed` lets its scripts dump functions and load what they dumped.
    fn bare(limits: Limits, budget: Option<Arc<dyn MemoryBudget>>, services: Services, packed: bool) -> mlua::Result<Self> {
        if limits.memory_bytes == 0 || limits.source_bytes == 0
            || limits.values.nodes == 0 || limits.values.utf8_bytes == 0 || limits.values.depth == 0 {
            return Err(mlua::Error::runtime("limits must be positive"));
        }
        if limits.values.depth > 128 {
            return Err(mlua::Error::runtime("JSON depth cannot exceed 128"));
        }
        // Every Rust callback runs under `guarded`, which retires the VM before a panic resumes, so `pcall`, `xpcall`
        // and `coroutine.resume` re-raise it as terminal and card code never continues. The standard `pcall` stays
        // yieldable, which a listener awaiting inside `pcall` needs.
        let lua = Lua::new_with(
            StdLib::COROUTINE | StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8,
            LuaOptions::default(),
        )?;
        lua.enable_terminal_control();
        if !packed { lua.restrict_to_text_chunks(); }
        lua.remove_warning_function();
        lua.set_memory_limit(limits.memory_bytes)?;
        if let Some(budget) = budget { lua.attach_memory_budget(Arc::new(SharedBudget(budget)))?; }
        // No file, process, package searcher, native module or debug access.
        for name in ["dofile", "loadfile", "print"] {
            lua.globals().set(name, Value::Nil)?;
        }
        // No bytecode dump, and no collector control beyond a full collection, whatever profile is installed later.
        if !packed { lua.globals().get::<mlua::Table>("string")?.raw_set("dump", Value::Nil)?; }
        let collect: mlua::Function = lua.load(r#"
            local collect, raise = collectgarbage, error
            return function(option)
                if option ~= nil and option ~= 'collect' then raise('collectgarbage option is not available', 2) end
                return collect('collect')
            end
        "#).set_name("collectgarbage").call(())?;
        lua.globals().set("collectgarbage", collect)?;
        Ok(Self { lua, limits, budget: Rc::new(RefCell::new(None)), active: None, retired: false, entry: Rc::new(Cell::new(0)), fresh: true,
            declined: Rc::new(RefCell::new(None)), profile: None, panicked: Rc::new(Cell::new(false)), origin: Instant::now(),
            services: Rc::new(services) })
    }

    fn install_host_await(&self) -> mlua::Result<()> {
        let (limits, entry, panicked, budget) = (self.limits.values, self.entry.clone(), self.panicked.clone(), self.budget.clone());
        let sequence = Cell::new(0_u64);
        let new_request = self.lua.create_function_with_argument_limit(limits.nodes, move |lua, (service, arguments): (mlua::LuaString, MultiValue)| guarded(lua, &panicked, || {
            if lua.current_thread().to_pointer() as usize != entry.get() {
                return Err(mlua::Error::runtime("hostAwait requires the entry coroutine"));
            }
            let next = sequence.get().checked_add(1).ok_or_else(|| mlua::Error::runtime("request id exhausted"))?;
            sequence.set(next);
            let conversion = Conversion::new(lua, &budget, limits);
            let service = conversion.service(service)?;
            let arguments = arguments.into_iter().map(|value| conversion.decode(value)).collect::<mlua::Result<_>>()?;
            conversion.check()?;
            lua.create_userdata(HostRequest { id: next, service, arguments })
        }))?;
        let host_await: mlua::Function = self.lua.load(r#"
            local new_request = ...
            local yield, isyieldable, raise = coroutine.yield, coroutine.isyieldable, error
            return function(service, ...)
                if not isyieldable() then raise("hostAwait requires a yieldable entry coroutine", 2) end
                local ok, value = yield(new_request(service, ...))
                if not ok then raise(value, 2) end
                return value
            end
        "#).call(new_request)?;
        self.lua.globals().set("hostAwait", host_await)
    }

    /// The callback completes synchronously, including inside gsub/sort callbacks.
    /// It must not block or retain a store lock across a later hostAwait.
    pub fn register_sync(
        &mut self,
        name: &str,
        callback: impl Fn(&str, Vec<Json>) -> Result<Json, String> + 'static,
    ) -> mlua::Result<()> {
        if self.active.is_some() || self.retired {
            return Err(mlua::Error::runtime("runtime is not idle"));
        }
        if name.len() > self.limits.values.utf8_bytes {
            return Err(mlua::Error::runtime("host name byte limit exceeded"));
        }
        let name_owned = name.to_string();
        let callback_budget = self.budget.clone();
        let value_limits = self.limits.values;
        let panicked = self.panicked.clone();
        // Registration cannot execute retained script finalizers or _G metamethods.
        let gc_running = self.lua.gc_is_running();
        self.lua.gc_stop();
        let result = (|| {
            let function = self.lua.create_function_with_argument_limit(value_limits.nodes, move |lua, arguments: MultiValue| guarded(lua, &panicked, || {
                let conversion = Conversion::new(lua, &callback_budget, value_limits);
                let arguments = arguments.into_iter().map(|value| conversion.decode(value)).collect::<mlua::Result<_>>()?;
                conversion.check()?;
                let result = guarded(lua, &panicked, || callback(&name_owned, arguments));
                let conversion = Conversion::new(lua, &callback_budget, value_limits);
                match result {
                    Ok(value) => conversion.encode(&value),
                    Err(error) => {
                        conversion.rejection(&error)?;
                        Err(mlua::Error::runtime(error))
                    }
                }
            }))?;
            self.lua.globals().raw_set(name, function)
        })();
        if gc_running { self.lua.gc_restart(); }
        result
    }

    /// Compilation shares the VM deadline, source limit and Lua memory limit.
    pub fn start(&mut self, source: &str, duration: Duration, cancellation: Cancellation) -> mlua::Result<()> {
        if self.active.is_some() || self.retired {
            return Err(mlua::Error::runtime("runtime is not idle"));
        }
        if source.len() > self.limits.source_bytes {
            return Err(mlua::Error::runtime("source limit exceeded"));
        }
        let deadline = Instant::now().checked_add(duration).ok_or_else(|| mlua::Error::runtime("invalid deadline"))?;
        self.lua.arm_terminal_budget(deadline, cancellation.flag().clone())?;
        *self.budget.borrow_mut() = Some(Budget { deadline, cancellation, terminal: None, unwatched: 0 });
        if let Some(reason) = self.terminal() {
            self.retire(reason);
            return Err(mlua::Error::runtime("invocation already terminated"));
        }
        let prepared = self.lua.load(source).set_name("invocation").into_function()
            .and_then(|function| self.lua.create_thread(function));
        let thread = match prepared {
            Ok(thread) => thread,
            Err(error) => {
                if let Some(reason) = self.terminal() {
                    self.retire(reason);
                } else {
                    self.lua.disarm_terminal_budget();
                    *self.budget.borrow_mut() = None;
                }
                return Err(error);
            }
        };
        self.activate(thread, MultiValue::new(), ResultMode::Json);
        Ok(())
    }

    fn activate(&mut self, thread: Thread, arguments: MultiValue, result_mode: ResultMode) {
        self.fresh = false;
        self.entry.set(thread.to_pointer() as usize);
        self.active = Some(Invocation { thread, arguments, waiting: None, result_mode });
    }

    /// Initializer return values are discarded without traversing or serializing them.
    pub fn start_ignoring_result(&mut self, source: &str, duration: Duration, cancellation: Cancellation) -> mlua::Result<()> {
        self.start(source, duration, cancellation)?;
        self.active.as_mut().ok_or_else(|| mlua::Error::runtime("no active invocation"))?.result_mode = ResultMode::Ignore;
        Ok(())
    }

    /// Primitive callbacks preserve zero returns and never serialize through JSON. This profile takes text that is UTF-8
    /// without a NUL, and nothing but scalars.
    pub fn register_scalar(&mut self, name: &str, callback: impl Fn(Vec<Scalar>) -> Result<Held<ScalarReturn>, String> + 'static)
        -> mlua::Result<()> {
        self.register_strict(name, Box::new(callback))
    }

    /// Call before scalar-profile source initialization. General runtimes keep hostAwait.
    pub fn disable_host_await(&mut self) -> mlua::Result<()> {
        if self.active.is_some() || self.retired { return Err(mlua::Error::runtime("runtime is not idle")); }
        let gc_running = self.lua.gc_is_running();
        self.lua.gc_stop();
        let result = self.lua.globals().raw_set("hostAwait", Value::Nil);
        if gc_running { self.lua.gc_restart(); }
        result
    }

    pub fn start_values_call(&mut self, name: &str, args: &[Scalar], duration: Duration,
        cancellation: Cancellation) -> mlua::Result<bool> {
        let started = self.start_scalar_call(name, args, duration, cancellation)?;
        if started {
            self.active.as_mut().ok_or_else(|| mlua::Error::runtime("no active invocation"))?.result_mode = ResultMode::Values;
        }
        Ok(started)
    }

    /// A missing/false handler returns false. Only its first result crosses the boundary.
    pub fn start_scalar_call(&mut self, name: &str, args: &[Scalar], duration: Duration,
        cancellation: Cancellation) -> mlua::Result<bool> {
        if self.active.is_some() || self.retired { return Err(mlua::Error::runtime("runtime is not idle")); }
        if args.len() > self.limits.values.nodes { return Err(mlua::Error::runtime("scalar argument limit exceeded")); }
        let deadline = Instant::now().checked_add(duration).ok_or_else(|| mlua::Error::runtime("invalid deadline"))?;
        self.lua.arm_terminal_budget(deadline, cancellation.flag().clone())?;
        *self.budget.borrow_mut() = Some(Budget { deadline, cancellation, terminal: None, unwatched: 0 });
        let result = (|| {
            let conversion = ScalarConversion::new(&self.lua, &self.budget, self.limits.values);
            conversion.rejection(name)?;
            // get is protected by mlua and the armed budget, including an __index handler.
            let function = match self.lua.globals().get::<Value>(name)? {
                Value::Nil | Value::Boolean(false) => return Ok(false),
                Value::Function(function) => function,
                _ => return Err(mlua::Error::runtime("Lua handler is not a function")),
            };
            let conversion = ScalarConversion::new(&self.lua, &self.budget, self.limits.values);
            let arguments = args.iter().map(|value| conversion.encode(value)).collect::<mlua::Result<Vec<_>>>()?;
            let thread = self.lua.create_thread(function)?;
            conversion.check()?;
            self.activate(thread, MultiValue::from_vec(arguments), ResultMode::Scalar);
            Ok(true)
        })();
        if let Some(reason) = self.terminal() {
            self.retire(reason);
            return Err(mlua::Error::runtime("invocation already terminated"));
        }
        if !matches!(&result, Ok(true)) {
            self.lua.disarm_terminal_budget();
            *self.budget.borrow_mut() = None;
        }
        result
    }

    fn terminal(&self) -> Option<Terminal> {
        match self.lua.terminal_reason() {
            Some(TerminalReason::Cancelled) => Some(Terminal::Cancelled),
            Some(_) => Some(Terminal::Deadline),
            None => self.budget.borrow_mut().as_mut().and_then(Budget::check),
        }
    }

    fn retire(&mut self, reason: Terminal) -> Step {
        self.lua.retire_terminal(match reason {
            Terminal::Cancelled => TerminalReason::Cancelled,
            Terminal::Deadline => TerminalReason::Deadline,
        });
        self.active = None;
        self.retired = true;
        Step::Terminal(reason)
    }

    /// Runs until the script yields, asks the host, ends, or its deadline or
    /// cancellation stops it. Poll while a host request is pending. Never
    /// resume an expired/cancelled VM, including when its host reply arrives late.
    pub fn step(&mut self) -> Step {
        if let Some(reason) = self.terminal() { return self.retire(reason); }
        let Some(active) = self.active.as_mut() else {
            return Step::Failed("no active invocation".into());
        };
        if let Some(request) = &active.waiting { return Step::Awaiting(request.clone()); }
        let arguments = std::mem::take(&mut active.arguments);
        let mut result = active.thread.resume_first(arguments);
        if let (Ok(_), ResultMode::Ignore, ThreadStatus::Finished, Some(profile)) =
            (&result, &active.result_mode, active.thread.status(), &self.profile) {
            result = profile.end_source.call(());
        }
        if let Some(reason) = self.terminal() { return self.retire(reason); }
        match result {
            Err(error) => {
                // Wasmoon's heap grows where this VM meets its memory limit.
                if self.profile.is_some() && wasmoon::is_memory_error(&error) {
                    let _ = wasmoon::decline_error(&self.lua, &self.declined, MEMORY_LABEL);
                }
                self.active = None;
                self.lua.disarm_terminal_budget();
                *self.budget.borrow_mut() = None;
                Step::Failed(diagnostic(&error))
            }
            Ok(value) => {
                let Some(active) = self.active.as_mut() else { return Step::Failed("no active invocation".into()) };
                if active.thread.status() == ThreadStatus::Finished {
                    let result = match active.result_mode {
                        ResultMode::Scalar => ScalarConversion::new(&self.lua, &self.budget, self.limits.values).decode(value).map(Step::ScalarComplete),
                        ResultMode::Values => value_input::Input::new(&self.lua, &self.budget, self.limits.values, None).scalar(value).map(Step::ScalarComplete),
                        ResultMode::Json => Conversion::new(&self.lua, &self.budget, self.limits.values).decode(value).map(Step::Complete),
                        ResultMode::Listener => match value {
                            Value::Nil => Ok(Step::ListenerComplete(None)),
                            Value::String(text) => Ok(Step::ListenerComplete(Some(js_string_units(&text.as_bytes())))),
                            _ => Err(mlua::Error::runtime("unsupported listener result")),
                        },
                        ResultMode::Ignore => Ok(Step::IgnoredComplete),
                    };
                    if let Some(reason) = self.terminal() { return self.retire(reason); }
                    self.active = None;
                    self.lua.disarm_terminal_budget();
                    *self.budget.borrow_mut() = None;
                    match result {
                        Ok(result) => result,
                        Err(error) => Step::Failed(diagnostic(&error)),
                    }
                } else if let Value::UserData(value) = value {
                    match value.borrow::<HostRequest>() {
                        Ok(request) => {
                            active.waiting = Some(request.clone());
                            Step::Awaiting(request.clone())
                        }
                        Err(_) => Step::Suspended,
                    }
                } else {
                    Step::Suspended
                }
            }
        }
    }

    /// No service is dispatched by the VM. The caller owns the request and must
    /// cancel/drop it when this returns Terminal or the runtime is disposed.
    pub fn reply(&mut self, id: u64, reply: Result<Json, String>) -> mlua::Result<()> {
        if let Some(reason) = self.terminal() {
            self.retire(reason);
            return Err(mlua::Error::runtime("late host reply"));
        }
        let active = self.active.as_ref().ok_or_else(|| mlua::Error::runtime("no active invocation"))?;
        if active.waiting.as_ref().map(|request| request.id) != Some(id) {
            return Err(mlua::Error::runtime("host reply id mismatch"));
        }
        let conversion = Conversion::new(&self.lua, &self.budget, self.limits.values);
        let (ok, value) = match reply {
            Ok(value) => (true, value),
            Err(error) => (false, Json::String(error)),
        };
        let converted = conversion.encode(&value);
        if let Some(reason) = self.terminal() {
            self.retire(reason);
            return Err(mlua::Error::runtime("late host reply"));
        }
        let values = vec![Value::Boolean(ok), converted?];
        let active = self.active.as_mut().ok_or_else(|| mlua::Error::runtime("no active invocation"))?;
        active.arguments = MultiValue::from_vec(values);
        active.waiting = None;
        Ok(())
    }

    /// Adds the main-thread Wasmoon engine globals, with `modules` (name, source) as the files `require` finds. Call once
    /// on a fresh runtime, before any source runs or host function is registered.
    pub fn install_wasmoon_profile(&mut self, modules: &[(&str, &str)]) -> mlua::Result<()> {
        if !self.fresh || self.retired || self.profile.is_some() { return Err(mlua::Error::runtime("runtime is not fresh")); }
        let (budget, origin, services, panicked) = (self.budget.clone(), self.origin, self.services.clone(), self.panicked.clone());
        let (limits, slot) = (self.limits.values, self.declined.clone());
        // The prelude supplies the earliest timer in milliseconds after `origin`, if any, and waits only when no job can
        // advance the awaited promise. It runs equal timers in start order. One still pending when the call ends never runs.
        let wait_until = self.lua.create_function(move |lua, (due, pending): (Option<f64>, bool)| guarded(lua, &panicked, || {
            let due = due.map(|ms| origin.checked_add(Duration::try_from_secs_f64(ms / 1000.0).unwrap_or(Duration::MAX)).unwrap_or(origin));
            let reply = wait_for_owner(lua, &budget, || {
                match (services.wait)(if pending { Wait::Interaction(due) } else { Wait::Timer(due?) }) {
                    InteractionReply::Cancelled => None,
                    InteractionReply::Timer => due.map(|_| InteractionReply::Timer),
                    reply => pending.then_some(reply),
                }
            })?;
            wasmoon::interaction_reply(lua, &slot, limits, reply)
        }))?;
        let engine_ms = self.lua.create_function(move |_, ()| Ok(origin.elapsed().as_secs_f64() * 1000.0))?;
        let (services, panicked) = (self.services.clone(), self.panicked.clone());
        let read_date = self.lua.create_function(move |lua, (read, value): (mlua::LuaString, Option<f64>)| guarded(lua, &panicked, || {
            let value = value.unwrap_or(f64::NAN);
            let read = match &*read.as_bytes() { b"now" => DateRead::Now, b"offset" => DateRead::Offset(value), _ => DateRead::Instant(value) };
            Ok((services.date)(read))
        }))?;
        self.profile = Some(wasmoon::install(&self.lua, &self.declined, &self.entry, &self.panicked, modules, wait_until, engine_ms, read_date)?);
        Ok(())
    }

    /// The private entry for `callListenMain(mode, key, value, meta)`, each argument a JS string.
    pub fn start_listener(&mut self, arguments: [&[u16]; 4], duration: Duration, cancellation: Cancellation) -> mlua::Result<()> {
        if self.active.is_some() || self.retired { return Err(mlua::Error::runtime("runtime is not idle")); }
        let listen = self.profile.as_ref().ok_or_else(|| mlua::Error::runtime("Wasmoon profile is not installed"))?.listen.clone();
        let encoded = arguments.map(js_string_bytes);
        if encoded.iter().try_fold(0_usize, |total, bytes| total.checked_add(bytes.len()))
            .is_none_or(|total| total > self.limits.values.utf8_bytes) {
            return Err(mlua::Error::runtime("listener argument byte limit exceeded"));
        }
        let deadline = Instant::now().checked_add(duration).ok_or_else(|| mlua::Error::runtime("invalid deadline"))?;
        self.lua.arm_terminal_budget(deadline, cancellation.flag().clone())?;
        *self.budget.borrow_mut() = Some(Budget { deadline, cancellation, terminal: None, unwatched: 0 });
        let result = (|| {
            let arguments = encoded.iter().map(|bytes| self.lua.create_string(bytes).map(Value::String)).collect::<mlua::Result<Vec<_>>>()?;
            let thread = self.lua.create_thread(listen)?;
            self.activate(thread, MultiValue::from_vec(arguments), ResultMode::Listener);
            Ok(())
        })();
        if let Some(reason) = self.terminal() {
            self.retire(reason);
            return Err(mlua::Error::runtime("invocation already terminated"));
        }
        if result.is_err() {
            self.lua.disarm_terminal_budget();
            *self.budget.borrow_mut() = None;
        }
        result
    }

    /// The private entry for `res = await getFunction(name)(...arguments)` (`runScripted`), the name and each argument a
    /// JS string. The handler's first result once settled completes as `Step::ScalarComplete`; a nil, null or
    /// non-scalar result completes as `Scalar::Nil`, and a falsy global as `Scalar::Nil` without a call.
    pub fn start_handler(&mut self, name: &[u16], arguments: &[&[u16]], duration: Duration, cancellation: Cancellation) -> mlua::Result<()> {
        if self.active.is_some() || self.retired { return Err(mlua::Error::runtime("runtime is not idle")); }
        let handle = self.profile.as_ref().ok_or_else(|| mlua::Error::runtime("Wasmoon profile is not installed"))?.handle.clone();
        let name = js_string_bytes(name);
        let encoded = arguments.iter().map(|units| js_string_bytes(units)).collect::<Vec<_>>();
        if encoded.iter().chain([&name]).try_fold(0_usize, |total, bytes| total.checked_add(bytes.len()))
            .is_none_or(|total| total > self.limits.values.utf8_bytes) {
            return Err(mlua::Error::runtime("handler argument byte limit exceeded"));
        }
        let deadline = Instant::now().checked_add(duration).ok_or_else(|| mlua::Error::runtime("invalid deadline"))?;
        self.lua.arm_terminal_budget(deadline, cancellation.flag().clone())?;
        *self.budget.borrow_mut() = Some(Budget { deadline, cancellation, terminal: None, unwatched: 0 });
        let result = (|| {
            let arguments = [&name].into_iter().chain(&encoded).map(|bytes| self.lua.create_string(bytes).map(Value::String))
                .collect::<mlua::Result<Vec<_>>>()?;
            let thread = self.lua.create_thread(handle)?;
            self.activate(thread, MultiValue::from_vec(arguments), ResultMode::Values);
            Ok(())
        })();
        if let Some(reason) = self.terminal() {
            self.retire(reason);
            return Err(mlua::Error::runtime("invocation already terminated"));
        }
        if result.is_err() {
            self.lua.disarm_terminal_budget();
            *self.budget.borrow_mut() = None;
        }
        result
    }

    /// The first unsupported operation this VM met. A decline retires the VM.
    pub fn declined(&self) -> Option<String> { self.declined.borrow().clone() }

    /// Whether host code a callback ran panicked. The panic retired the VM.
    pub fn panicked(&self) -> bool { self.panicked.get() }

    pub fn used_memory(&self) -> usize { self.lua.used_memory() }

    fn collect_within(&mut self, duration: Duration) -> mlua::Result<()> {
        if self.active.is_some() || self.retired { return Err(mlua::Error::runtime("runtime is not idle")); }
        let deadline = Instant::now().checked_add(duration).ok_or_else(|| mlua::Error::runtime("invalid deadline"))?;
        let cancellation = Cancellation::default();
        self.lua.arm_terminal_budget(deadline, cancellation.flag().clone())?;
        *self.budget.borrow_mut() = Some(Budget { deadline, cancellation, terminal: None, unwatched: 0 });
        // What an object with a finalizer holds is free only after the second time.
        let collected = self.lua.gc_collect().and_then(|()| self.lua.gc_collect());
        if let Some(reason) = self.terminal() {
            self.retire(reason);
            return Err(mlua::Error::runtime("the collection did not come to an end"));
        }
        self.lua.disarm_terminal_budget();
        *self.budget.borrow_mut() = None;
        collected
    }

    pub fn terminal_reason(&self) -> Option<Terminal> { if self.retired { self.terminal() } else { None } }

    /// Retires the VM and releases trusted native resources during close.
    pub fn dispose(self) { drop(self); }
}
