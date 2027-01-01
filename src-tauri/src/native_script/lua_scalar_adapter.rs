use super::access::{HistorySelection, NumberArgument};
use super::lua_view::{Assigned, Conversation};
use super::lua_values::HistoryOutput;
use risunest_ir::{Budget, Charge, Value};
use risunest_lua_engine::{Function, Held, HistoryReader, HistoryReturn, Limits, NumberArgument as InputNumber, PreparedHistory, Scalar, ScalarReturn};
use std::{borrow::Cow, cell::RefCell, rc::Rc};
#[cfg(test)]
use super::{access::{Error as AccessError, ScriptStoreAccess}, lua_view::StoreSource};
#[cfg(test)]
use crate::persistent_store::PersistentStore;
#[cfg(test)]
use risunest_lua_engine::{diagnostic, Cancellation, Terminal};
#[cfg(test)]
use risunest_native_lua_experimental::{Runtime, Step};
#[cfg(test)]
use std::{sync::atomic::{AtomicU64, Ordering}, time::Duration};

#[cfg(test)]
static ADAPTER_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// The `runScripted` access key sets an invocation's key belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Permissions {
    /// `ScriptingSafeIds`.
    Safe,
    /// `ScriptingSafeIds` and `ScriptingLowLevelIds`: a trigger with `lowLevelAccess`.
    LowLevel,
    /// `ScriptingEditDisplayIds`.
    EditDisplay,
}

impl Permissions {
    pub(super) fn safe(self) -> bool { !matches!(self, Self::EditDisplay) }
}

#[derive(Clone)]
pub(super) struct Binding {
    pub source: Rc<dyn Conversation>,
    /// None while the top-level code runs, which may do nothing that needs a key.
    pub key: Option<String>,
    pub permissions: Permissions,
    pub budget: Budget,
}

impl Binding {
    /// Whether a call gives the access key of this run.
    pub(super) fn is_key(&self, given: &[u8]) -> bool { self.key.as_ref().is_some_and(|key| key.as_bytes() == given) }

    pub(super) fn is_key_argument(&self, given: Option<&Scalar>) -> bool {
        matches!(given, Some(Scalar::String(given)) if self.is_key(given.as_bytes()))
    }
}

fn text(args: &[Scalar], index: usize) -> Result<&str, String> {
    match args.get(index) {
        Some(Scalar::String(value)) => Ok(value),
        _ => Err("scalar host argument must be a string".into()),
    }
}

fn index(args: &[Scalar]) -> Result<f64, String> {
    match args.get(1) {
        Some(Scalar::Number(value)) => Ok(*value),
        _ => Err("history index must be a number".into()),
    }
}

fn copy_text(value: &str, max_bytes: usize, values_profile: bool) -> Result<String, String> {
    if value.len() > max_bytes { return Err("scalar UTF-8 byte limit exceeded".into()); }
    if !values_profile && value.contains('\0') { return Err("scalar strings cannot contain NUL".into()); }
    Ok(value.to_owned())
}

pub(super) struct ScalarOutput {
    pub value: ScalarReturn,
    pub ir: Option<Value>,
    pub utf8: Option<Charge>,
}

impl From<ScalarOutput> for Held<ScalarReturn> {
    fn from(output: ScalarOutput) -> Self {
        let ScalarOutput { value, ir, utf8 } = output;
        Self { value, lease: (ir.is_some() || utf8.is_some()).then(|| Box::new((ir, utf8)) as _) }
    }
}

pub(super) fn host(binding: &Rc<RefCell<Option<Binding>>>, name: &str, args: Vec<Scalar>, max_bytes: usize, values_profile: bool) -> Result<ScalarOutput, String> {
    let mut ir = None;
    let mut utf8 = None;
    let value = (|| -> Result<ScalarReturn, String> {
    let current = binding.try_borrow().map_err(|_| "Lua host binding is busy")?
        .as_ref().cloned().ok_or("Lua invocation ended")?;
    let writes_message = matches!(name, "setChat" | "setChatRole");
    let writes = writes_message || matches!(name, "setChatVar" | "setChatVarChanged");
    if writes && (!current.is_key_argument(args.first()) || (writes_message && !current.permissions.safe())) {
        return Ok(ScalarReturn::NoValues);
    }
    let source = &current.source;
    let value = match name {
        "getChatVar" => match source.variable(text(&args, 1)?)? {
            Some(Scalar::String(value)) => Scalar::String(copy_text(&value, max_bytes, values_profile)?),
            Some(value) => value,
            None => return Err("unsupported variable value".into()),
        },
        "setChatVar" | "setChatVarChanged" => {
            if !values_profile&&!matches!(args.get(2),Some(Scalar::String(_))){return Err("scalar host argument must be a string".into());}
            let changed = source.set_variable(text(&args, 1)?, &Assigned::argument(args.get(2)))?;
            return Ok(if name == "setChatVarChanged" && changed { ScalarReturn::One(Scalar::Boolean(true)) }
                else { ScalarReturn::NoValues });
        }
        "getChatLength" => {
            let count = source.length()?;
            if !(0..=9_007_199_254_740_991).contains(&count) { return Err("history length exceeds JavaScript safe range".into()); }
            Scalar::Number(count as f64)
        }
        "getChatData" | "getChatRole" => {
            let value = source.message_value(index(&args)?, if name == "getChatData" { "data" } else { "role" }, &current.budget)?;
            let text = match value.as_ref() {
                None | Some(Value::Null | Value::Undefined) => String::new(),
                // Text cut inside a character, and a stored number, still read as text.
                Some(value) => {
                    let ir = |error| format!("ir: {error:?}");
                    let value = value.to_text(&current.budget).map_err(ir)?;
                    let value = match value.as_unicode() {
                        Some(value) => Cow::Borrowed(value),
                        None => Cow::Owned(String::from_utf16_lossy(&value.units().collect::<Vec<_>>())),
                    };
                    utf8 = Some(current.budget.reserve_owned(value.len()).map_err(ir)?);
                    copy_text(&value, max_bytes, values_profile)?
                }
            };
            ir = value;
            Scalar::String(text)
        }
        "setChat" => {
            let data = match args.get(2) { None | Some(Scalar::Nil) => "", _ => text(&args, 2)? };
            source.set_message(index(&args)?, "data", data.to_owned())?;
            return Ok(ScalarReturn::NoValues);
        }
        "setChatRole" => {
            let role = if matches!(args.get(2), Some(Scalar::String(value)) if value == "user") { "user" } else { "char" };
            source.set_message(index(&args)?, "role", role.to_owned())?;
            return Ok(ScalarReturn::NoValues);
        }
        _ => return Err("unsupported scalar host API".into()),
    };
    Ok(ScalarReturn::One(value))
    })()?;
    Ok(ScalarOutput { value, ir, utf8 })
}

/// The host functions `host` serves.
pub(super) const SCALAR_API: [&str; 8] = ["getChatVar", "setChatVar", "setChatVarChanged", "getChatLength", "getChatData", "getChatRole", "setChat", "setChatRole"];

/// The functions `host` serves, with `scalar` behind them, and the three history readers on `binding`.
pub(super) fn values_api<R: Into<Held<ScalarReturn>>>(binding: &Rc<RefCell<Option<Binding>>>, limits: Limits,
    scalar: impl Fn(&str, Vec<Scalar>) -> Result<R, String> + Clone + 'static) -> Vec<(&'static str, Function)> {
    let scalars = SCALAR_API.into_iter().map(|name| {
        let scalar = scalar.clone();
        (name, Function::scalars(move |args| scalar(name, args).map(Into::into)))
    });
    let readers = [("getChatMain", HistoryReader::One), ("getRecentChatsMain", HistoryReader::Recent), ("getFullChatMain", HistoryReader::Full)];
    scalars.chain(readers.into_iter().map(|(name, reader)| {
        let binding = binding.clone();
        (name, Function::history(reader, move |prepared, sink| {
            let current = binding.try_borrow().map_err(|_| "Lua host binding is busy")?
                .as_ref().cloned().ok_or("Lua invocation ended")?;
            let number = |value| match value { InputNumber::Value(value) => NumberArgument::Value(value), InputNumber::Invalid => NumberArgument::Invalid };
            let selection = match prepared {
                PreparedHistory::One(value) => HistorySelection::One(number(value)),
                PreparedHistory::Recent(value) => HistorySelection::Recent(number(value)),
                PreparedHistory::Full => HistorySelection::FullExposed,
            };
            let output = HistoryOutput { full: reader == HistoryReader::Full, limits: limits.values, sink: Some(&mut *sink) };
            match current.source.history(selection, output) {
                Ok(Some(text)) => { sink.text(text.as_ref()); }
                Ok(None) => {}
                // These labels come from the host alone, after the arguments were read.
                Err(error) if matches!(error.as_str(), "lua-host-limit" | "lua-history-read") => return Ok(HistoryReturn::Unsupported(error)),
                Err(error) => return Err(error),
            }
            Ok(HistoryReturn::Written)
        }))
    })).collect()
}

#[cfg(test)]
#[derive(Debug, PartialEq)]
pub(super) enum HandlerResult {
    Missing,
    Returned(Scalar),
    Failed(String),
    Terminal(Terminal),
    Disposed,
}

#[cfg(test)]
#[derive(Debug, PartialEq)]
pub(super) struct Outcome {
    pub result: HandlerResult,
    pub aborted: bool,
    pub cleanup_error: Option<AccessError>,
}

#[cfg(test)]
#[derive(Debug, PartialEq)]
pub(super) enum Progress { Suspended, Finished(Outcome) }

/// A handler profile over the store path, for the scalar and values contracts.
#[cfg(test)]
pub(super) struct ScalarAdapter {
    runtime: Option<Runtime>,
    binding: Rc<RefCell<Option<Binding>>>,
    source: Option<Rc<StoreSource>>,
    emergency_duration: Duration,
    scalar_bytes: usize,
    identity: u64,
    sequence: u64,
    invocation_limit: u64,
    caller_aborted: bool,
    values_profile: bool,
}

#[cfg(test)]
impl ScalarAdapter {
    pub(super) fn initialize(source: &str, limits: Limits, emergency_duration: Duration) -> Result<Self, String> {
        Self::with_invocation_limit(source, limits, emergency_duration, u64::MAX)
    }

    pub(super) fn with_invocation_limit(source: &str, limits: Limits, emergency_duration: Duration,
        invocation_limit: u64) -> Result<Self, String> {
        Self::profile(source, limits, emergency_duration, invocation_limit, false)
    }

    pub(super) fn initialize_values(source: &str, limits: Limits, emergency_duration: Duration) -> Result<Self, String> {
        Self::profile(source, limits, emergency_duration, u64::MAX, true)
    }

    fn profile(source: &str, limits: Limits, emergency_duration: Duration,
        invocation_limit: u64, values_profile: bool) -> Result<Self, String> {
        let bootstrap = if values_profile { Some(super::lua_values::bootstrap(source, limits)?) } else { None };
        let (source, limits) = bootstrap.as_ref().map_or((source, limits), |(source, limits)| (source.as_str(), *limits));
        if invocation_limit == 0 { return Err("invocation limit must be positive".into()); }
        let identity = ADAPTER_SEQUENCE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| "Lua adapter identity exhausted")? + 1;
        let mut runtime = Runtime::new(limits).map_err(|error| diagnostic(&error))?;
        runtime.disable_host_await().map_err(|error| diagnostic(&error))?;
        let binding = Rc::new(RefCell::new(None));
        if values_profile {
            let host_binding = binding.clone();
            for (name, function) in values_api(&binding, limits, move |name, args| host(&host_binding, name, args, limits.values.utf8_bytes, true)) {
                runtime.register(name, function).map_err(|error| diagnostic(&error))?;
            }
            runtime.install_history_views().map_err(|error| diagnostic(&error))?;
        } else {
            for name in SCALAR_API {
                let binding = binding.clone();
                runtime.register_scalar(name, move |args| host(&binding, name, args, limits.values.utf8_bytes, false).map(Into::into))
                    .map_err(|error| diagnostic(&error))?;
            }
        }
        runtime.start_ignoring_result(source, emergency_duration, Cancellation::default()).map_err(|error| diagnostic(&error))?;
        loop {
            match runtime.step() {
                Step::Suspended => continue,
                Step::IgnoredComplete => break,
                Step::Failed(error) => return Err(error),
                Step::Terminal(reason) => return Err(format!("initialization emergency: {reason:?}")),
                _ => return Err("unsupported initialization suspension/result".into()),
            }
        }
        Ok(Self { runtime: Some(runtime), binding, source: None, emergency_duration, scalar_bytes: limits.values.utf8_bytes,
            identity, sequence: 0, invocation_limit, caller_aborted: false, values_profile })
    }

    pub(super) fn begin(&mut self, handler: &str, access: Rc<ScriptStoreAccess>, store: Rc<RefCell<PersistentStore>>,
        permissions: Permissions, already_aborted: bool, emergency: Cancellation) -> Result<Progress, String> {
        if self.binding.borrow().is_some() { return Err("Lua invocation is active".into()); }
        if self.runtime.is_none() { return Err("Lua adapter is disposed".into()); }
        let sequence = self.sequence.checked_add(1).filter(|next| *next <= self.invocation_limit)
            .ok_or("Lua invocation sequence exhausted")?;
        let key = format!("{}:{sequence}", self.identity);
        if key.len() > self.scalar_bytes { return Err("Lua access key exceeds scalar byte limit".into()); }
        let budget = risunest_ir::Budget::new(super::lua_edit::ir_limits(), Default::default()).map_err(|error| format!("ir: {error:?}"))?;
        let source = Rc::new(StoreSource::new(access, store, budget.clone()));
        source.open(already_aborted).map_err(|error| format!("script access: {error:?}"))?;
        self.sequence = sequence;
        self.caller_aborted = false;
        self.source = Some(source.clone());
        *self.binding.borrow_mut() = Some(Binding { source, key: Some(key.clone()), permissions, budget });
        let Some(runtime) = self.runtime.as_mut() else { return Ok(Progress::Finished(self.finish(HandlerResult::Disposed))) };
        let started = if self.values_profile { runtime.start_values_call(handler, &[Scalar::String(key)], self.emergency_duration, emergency) }
            else { runtime.start_scalar_call(handler, &[Scalar::String(key)], self.emergency_duration, emergency) };
        match started {
            Ok(true) => Ok(Progress::Suspended),
            Ok(false) => Ok(Progress::Finished(self.finish(HandlerResult::Missing))),
            Err(error) => {
                let terminal = self.runtime.as_ref().and_then(Runtime::terminal_reason);
                let result = terminal.map_or_else(|| HandlerResult::Failed(diagnostic(&error)), HandlerResult::Terminal);
                let outcome = self.finish(result);
                if terminal.is_some() { self.runtime.take(); }
                Ok(Progress::Finished(outcome))
            }
        }
    }

    fn finish(&mut self, result: HandlerResult) -> Outcome {
        // Clear before any VM cleanup; the scope owner retains publication/recovery.
        self.binding.borrow_mut().take();
        let caller_aborted = std::mem::take(&mut self.caller_aborted);
        let (aborted, cleanup_error) = match self.source.take() {
            Some(source) => match source.close() {
                Ok(aborted) => (aborted, None),
                Err(error) => (false, Some(error)),
            },
            None => (false, None),
        };
        Outcome { result, aborted: aborted || caller_aborted, cleanup_error }
    }

    pub(super) fn step(&mut self) -> Progress {
        if self.binding.borrow().is_none() {
            return Progress::Finished(self.finish(HandlerResult::Failed("no active Lua invocation".into())));
        }
        let Some(runtime) = self.runtime.as_mut() else { return Progress::Finished(self.finish(HandlerResult::Disposed)) };
        match runtime.step() {
            Step::Suspended => Progress::Suspended,
            Step::ScalarComplete(value) => Progress::Finished(self.finish(HandlerResult::Returned(value))),
            Step::Failed(error) => Progress::Finished(self.finish(HandlerResult::Failed(error))),
            Step::Terminal(reason) => {
                let outcome = self.finish(HandlerResult::Terminal(reason));
                self.runtime.take();
                Progress::Finished(outcome)
            }
            Step::Awaiting(_) | Step::Complete(_) | Step::ListenerComplete(_) | Step::IgnoredComplete => {
                let outcome = self.finish(HandlerResult::Failed("unexpected scalar runtime await/result".into()));
                self.runtime.take();
                Progress::Finished(outcome)
            }
        }
    }

    pub(super) fn abort_caller(&mut self) -> Result<(), AccessError> {
        if let Some(source) = &self.source {
            self.caller_aborted = true;
            source.abort()?;
        }
        Ok(())
    }

    pub(super) fn dispose(&mut self) -> Outcome {
        let outcome = self.finish(HandlerResult::Disposed);
        self.runtime.take();
        outcome
    }
}

#[cfg(test)]
impl Drop for ScalarAdapter {
    fn drop(&mut self) { self.dispose(); }
}
