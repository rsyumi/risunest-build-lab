//! The functions of the app as Lua globals.
use super::{guarded, history, value_input::{self, Input}, wait_for_owner, wasmoon, Budget, Runtime, ScalarConversion};
use mlua::{Function as LuaFunction, Lua, MultiValue, TerminalReason, Value};
use risunest_lua_engine::{declined_label, js_string_bytes, AsyncText, Function, GateArgument, Gated, Held, HistoryReader, HistoryReturn,
    HistorySink, Interaction, PreparedHistory, Scalar, ScalarReturn, Services, TimerCall, ValueLimits, VariableReturn, VariableValue,
    LIMIT_LABEL, MEMORY_LABEL};
use std::{cell::{Cell, RefCell}, rc::Rc};

/// What every function needs beside its own closure.
#[derive(Clone)]
struct Host {
    budget: Rc<RefCell<Option<Budget>>>,
    limits: ValueLimits,
    slot: Rc<RefCell<Option<String>>>,
    panicked: Rc<Cell<bool>>,
    services: Rc<Services>,
    /// The label of a call that the app declines.
    declined: String,
}

impl Host {
    /// Runs a closure of the app.
    fn call<T>(&self, lua: &Lua, run: impl FnOnce() -> T) -> T { guarded(lua, &self.panicked, run) }

    fn end(&self, lua: &Lua, label: &str) -> mlua::Error { wasmoon::decline_error(lua, &self.slot, label) }

    /// Raises what the app answered an argument with.
    fn raise<T>(&self, lua: &Lua, message: String) -> mlua::Result<T> {
        ScalarConversion::new(lua, &self.budget, self.limits).rejection(&message)?;
        Err(mlua::Error::runtime(message))
    }

    fn cancelled(&self, lua: &Lua) -> mlua::Error {
        lua.retire_terminal(TerminalReason::Cancelled);
        mlua::Error::runtime("invocation cancelled")
    }

    /// An argument that does not fit ends the script. Any other failure to read it is an error the script can catch.
    fn unread(&self, lua: &Lua, error: mlua::Error) -> mlua::Error {
        if lua.terminal_reason().is_some() { return error; }
        if wasmoon::is_memory_error(&error) { return self.end(lua, MEMORY_LABEL); }
        if let Some(label) = value_input::quota_label(&error) { return self.end(lua, label); }
        if value_input::is_limit(&error) { return self.end(lua, LIMIT_LABEL); }
        error
    }

    /// A conversion whose memory the app admits. Reading a table may call Lua key metamethods.
    fn input<'a>(&'a self, lua: &'a Lua, key_string: &LuaFunction, null: &Option<mlua::AnyUserData>) -> Input<'a> {
        Input::new(lua, &self.budget, self.limits, Some(key_string.clone())).with_null(null.clone()).with_reserver(&*self.services.reserve)
    }

    /// Copies an argument. The texts of one call share the allowance `room`.
    fn gate_argument(&self, lua: &Lua, value: &Value, room: &mut usize) -> mlua::Result<GateArgument> {
        if let Value::String(text) = value {
            *room = room.checked_sub(text.as_bytes().len()).ok_or_else(|| self.end(lua, LIMIT_LABEL))?;
        }
        Ok(wasmoon::gate_argument(value))
    }

    fn settled(&self, lua: &Lua, promise: &LuaFunction, units: &[u16], rejected: Option<&str>) -> mlua::Result<MultiValue> {
        let bytes = js_string_bytes(units);
        if bytes.len() > self.limits.utf8_bytes { return Err(self.end(lua, LIMIT_LABEL)); }
        promise.call((lua.create_string(bytes)?, rejected))
    }
}

impl Runtime {
    /// Installs a function of the app before a script runs. It completes synchronously, also inside gsub and sort callbacks.
    pub fn register(&mut self, name: &str, function: Function) -> mlua::Result<()> {
        match function {
            Function::Scalars(call) => self.install(name, |host, null, _| move |lua: &Lua, arguments: MultiValue| {
                let conversion = Input::new(lua, &host.budget, host.limits, None).with_null(null.clone());
                let arguments = arguments.into_iter().map(|value| conversion.scalar_argument(value)).collect::<mlua::Result<_>>()?;
                conversion.check()?;
                match host.call(lua, || call(arguments)) {
                    Ok(result) => match &result.value {
                        ScalarReturn::NoValues => { conversion.check()?; Ok(MultiValue::new()) }
                        ScalarReturn::One(value) => Ok(MultiValue::from_vec(vec![conversion.encode_scalar(value, &host.budget)?])),
                        ScalarReturn::Unsupported(label) => Err(host.end(lua, label)),
                    },
                    Err(message) => host.raise(lua, message),
                }
            }),
            Function::Values(call) => self.install(name, |host, null, key_string| move |lua: &Lua, arguments: MultiValue| {
                let mut conversion = host.input(lua, &key_string, &null);
                let arguments = conversion.variables(arguments).map_err(|error| host.unread(lua, error))?;
                match host.call(lua, || call(arguments)) {
                    Ok(VariableReturn::NoValues) => { conversion.check()?; Ok(MultiValue::new()) }
                    Ok(VariableReturn::One(value)) => {
                        let too_large = |error| if lua.terminal_reason().is_some() { error } else { host.end(lua, LIMIT_LABEL) };
                        let bytes = conversion.variable_scratch(&value).map_err(too_large)?;
                        let _lease = host.call(lua, || (host.services.reserve)(bytes)).map_err(|label| host.end(lua, &label))?;
                        conversion.precharged_output();
                        let value = conversion.encode_variable(&value, &host.budget).map_err(|error|
                            if wasmoon::is_memory_error(&error) { host.unread(lua, error) } else { too_large(error) })?;
                        Ok(MultiValue::from_vec(vec![value]))
                    }
                    Ok(VariableReturn::Unsupported(label)) => Err(host.end(lua, &label)),
                    Err(message) => host.raise(lua, message),
                }
            }),
            Function::History { reader, call } => {
                let call: Rc<dyn Fn(PreparedHistory, &mut dyn HistorySink) -> Result<HistoryReturn, String>> = call.into();
                self.register_history(name, reader, call.clone(), false)?;
                // The wrapper captures the private reader before the script runs.
                let direct = match reader {
                    HistoryReader::One => "__chatValue", HistoryReader::Recent => "__recentValues", HistoryReader::Full => "__fullValues",
                };
                self.register_history(direct, reader, call, true)
            }
            Function::Gated { asynchronous, call } => {
                let promise = self.profile()?.host_promise.clone();
                self.install(name, |host, _, _| move |lua: &Lua, arguments: MultiValue| {
                    let arguments = wasmoon::gate_arguments(&arguments);
                    match host.call(lua, || call(&arguments)) {
                        Gated::Declined => Err(host.end(lua, &host.declined)),
                        Gated::Raised(message) => Err(mlua::Error::runtime(message)),
                        Gated::Refused if asynchronous => promise.call(()),
                        Gated::Refused => Ok(MultiValue::new()),
                    }
                })
            }
            Function::Timer(call) => {
                let (timer, origin) = (self.profile()?.timer.clone(), self.origin);
                self.install(name, |host, _, _| move |lua: &Lua, arguments: MultiValue| {
                    let arguments = wasmoon::gate_arguments(&arguments);
                    match host.call(lua, || call(&arguments)) {
                        TimerCall::Refused => Ok(MultiValue::new()),
                        TimerCall::Declined => Err(host.end(lua, &host.declined)),
                        TimerCall::Start(delay) => timer.call(origin.elapsed().saturating_add(delay).as_secs_f64() * 1000.0),
                    }
                })
            }
            Function::Interaction { asynchronous, positional, list, admits, call } => {
                if positional == 0 || positional > self.limits.values.nodes { return Err(mlua::Error::runtime("invalid host registration")); }
                let profile = self.profile()?;
                let (promise, pending) = (profile.host_promise.clone(), profile.interaction.clone());
                self.install(name, |host, _, _| move |lua: &Lua, arguments: MultiValue| {
                    let refused = || if asynchronous { promise.call(()) } else { Ok(MultiValue::new()) };
                    let mut room = host.limits.utf8_bytes;
                    let mut args = vec![host.gate_argument(lua, arguments.front().unwrap_or(&Value::Nil), &mut room)?];
                    if !host.call(lua, || admits(&args[0])) { return refused(); }
                    for index in 1..positional { args.push(host.gate_argument(lua, arguments.get(index).unwrap_or(&Value::Nil), &mut room)?); }
                    let items = match arguments.get(positional) {
                        Some(Value::Table(table)) if list => {
                            if table.raw_len() >= host.limits.nodes - positional { return Err(host.end(lua, LIMIT_LABEL)); }
                            wasmoon::interaction_list(table, |value| host.gate_argument(lua, value, &mut room))?
                        }
                        _ => None,
                    };
                    match host.call(lua, || call(&args, items.as_deref())) {
                        Interaction::Done => Ok(MultiValue::new()),
                        Interaction::Pending(id) => pending.call(id),
                        Interaction::Refused => refused(),
                        Interaction::Resolved(units) => host.settled(lua, &promise, &units, None),
                        Interaction::Rejected(units) => host.settled(lua, &promise, &units, Some("value")),
                        Interaction::Thrown(units) => host.settled(lua, &promise, &units, Some("error")),
                        Interaction::Limit => Err(host.end(lua, LIMIT_LABEL)),
                        Interaction::Declined => Err(host.end(lua, &host.declined)),
                        Interaction::Cancelled => Err(host.cancelled(lua)),
                    }
                })
            }
            Function::AsyncText { positional, call } => {
                let promise = self.profile()?.host_promise.clone();
                self.install(name, |host, null, key_string| move |lua: &Lua, arguments: MultiValue| {
                    let mut room = host.limits.utf8_bytes;
                    let args = (0..positional).map(|index| host.gate_argument(lua, arguments.get(index).unwrap_or(&Value::Nil), &mut room))
                        .collect::<mlua::Result<Vec<_>>>()?;
                    let mut conversion = host.input(lua, &key_string, &null);
                    let options = arguments.get(positional).cloned().into_iter().collect();
                    let options = conversion.variables(options).map_err(|error| host.unread(lua, error))?.pop()
                        .unwrap_or_else(|| VariableValue::undefined(host.limits));
                    let answer = wait_for_owner(lua, &host.budget, || match host.call(lua, || call(&args, &options)) {
                        AsyncText::Cancelled => None,
                        answer => Some(answer),
                    })?;
                    match answer {
                        AsyncText::Refused => promise.call(()),
                        AsyncText::Resolved(units) => host.settled(lua, &promise, &units, None),
                        AsyncText::Rejected(units) => host.settled(lua, &promise, &units, Some("value")),
                        AsyncText::Declined | AsyncText::Cancelled => Err(host.end(lua, &host.declined)),
                    }
                })
            }
        }
    }

    pub(super) fn register_strict(&mut self, name: &str, call: Box<dyn Fn(Vec<Scalar>) -> Result<Held<ScalarReturn>, String>>) -> mlua::Result<()> {
        self.install(name, |host, _, _| move |lua: &Lua, arguments: MultiValue| {
            let conversion = ScalarConversion::new(lua, &host.budget, host.limits);
            let arguments = arguments.into_iter().map(|value| conversion.decode(value)).collect::<mlua::Result<_>>()?;
            conversion.check()?;
            let result = host.call(lua, || call(arguments));
            let conversion = ScalarConversion::new(lua, &host.budget, host.limits);
            match result {
                Ok(result) => match &result.value {
                    ScalarReturn::NoValues => { conversion.check()?; Ok(MultiValue::new()) }
                    ScalarReturn::One(value) => Ok(MultiValue::from_vec(vec![conversion.encode(value)?])),
                    ScalarReturn::Unsupported(label) => Err(host.end(lua, label)),
                },
                Err(message) => host.raise(lua, message),
            }
        })
    }

    fn register_history(&mut self, name: &str, reader: HistoryReader,
        call: Rc<dyn Fn(PreparedHistory, &mut dyn HistorySink) -> Result<HistoryReturn, String>>, direct: bool) -> mlua::Result<()> {
        self.install(name, |host, null, key_string| move |lua: &Lua, arguments: MultiValue| {
            let mut conversion = host.input(lua, &key_string, &null);
            let prepared = conversion.history(arguments, reader).map_err(|error| host.unread(lua, error))?;
            let mut tables = history::Tables::new(lua, &conversion, direct);
            // The projection borrows live rows. A Lua allocation must not run a script finalizer under that borrow.
            let resume_gc = direct && lua.gc_is_running();
            if resume_gc { lua.gc_stop(); }
            let written = host.call(lua, || call(prepared, &mut tables));
            if resume_gc { lua.gc_restart(); }
            conversion.check()?;
            match (tables.error.take(), written) {
                (Some(error), _) => Err(host.unread(lua, error)),
                (None, Ok(HistoryReturn::Written)) => tables.finish(),
                (None, Ok(HistoryReturn::Unsupported(label))) => Err(host.end(lua, &label)),
                (None, Err(message)) => Err(mlua::Error::runtime(message)),
            }
        })
    }

    fn profile(&self) -> mlua::Result<&wasmoon::Profile> {
        self.profile.as_ref().ok_or_else(|| mlua::Error::runtime("Wasmoon profile is not installed"))
    }

    fn install<F, R>(&mut self, name: &str, build: impl FnOnce(Host, Option<mlua::AnyUserData>, LuaFunction) -> F) -> mlua::Result<()>
    where F: Fn(&Lua, MultiValue) -> mlua::Result<R> + 'static, R: mlua::IntoLuaMulti {
        if self.active.is_some() || self.retired { return Err(mlua::Error::runtime("runtime is not idle")); }
        if name.len() > self.limits.values.utf8_bytes || name.contains('\0') { return Err(mlua::Error::runtime("invalid host name")); }
        let host = Host { budget: self.budget.clone(), limits: self.limits.values, slot: self.declined.clone(), panicked: self.panicked.clone(),
            services: self.services.clone(), declined: declined_label(name) };
        let null = self.profile.as_ref().map(|profile| profile.null.clone());
        let panicked = self.panicked.clone();
        let call = build(host, null, self.lua.globals().raw_get("tostring")?);
        // Registration cannot execute retained script finalizers or _G metamethods.
        let gc_running = self.lua.gc_is_running();
        self.lua.gc_stop();
        let result = self.lua.create_function_with_argument_limit(self.limits.values.nodes,
            move |lua, arguments: MultiValue| guarded(lua, &panicked, || call(lua, arguments)))
            .and_then(|function| self.lua.globals().raw_set(name, function));
        if gc_running { self.lua.gc_restart(); }
        result
    }
}
