//! The engine behind the wall: the host side of the byte interface.
use lua_wall_wire::{self as wire, kind, op, Input, Outcome, Put};
use risunest_native_lua_experimental::{
    AsyncText, Cancellation, DateRead, GateArgument, Gated, HistoryReader, Interaction, InteractionReply, Limits, PreparedHistory, Scalar,
    ScalarReturn, TimerCall, ValueLimits, VariableReturn, VariableValue, HistorySink,
};
use std::ffi::c_void;
use std::time::{Duration, Instant};

#[repr(C)]
struct Raw { _private: [u8; 0] }
extern "C" {
    fn wall_open(host: *mut c_void, error: *mut u32) -> *mut Raw;
    fn wall_invoke(raw: *mut Raw, operation: u32, input: *const u8, count: usize, output: *mut *const u8, room: *mut usize) -> u32;
    fn wall_release(raw: *mut Raw) -> u32;
    fn wall_bytes(raw: *const Raw) -> usize;
    fn wall_close(raw: *mut Raw);
    fn wall_stop(raw: *mut Raw);
    pub fn wall_reserve_probe(bytes: usize, most: u32) -> u32;
}

/// Why an engine behind the wall ended for good.
#[derive(Clone, Debug, PartialEq)]
pub enum Fault { Trap(u32), Malformed, Refused(String) }

type Serve = Box<dyn Fn(&mut Input, &mut Vec<u8>) -> wire::Read<()>>;

struct Host {
    serve: Vec<Option<Serve>>,
    reply: Vec<u8>,
    calls: u64,
    /// Looked at by the guest's reads of the clock. Past it the host ends the guest.
    hard: Option<Instant>,
    cancellation: Cancellation,
    origin: Instant,
}

/// 0 when the guest may go on.
#[no_mangle]
unsafe extern "C" fn wall_host_clock(host: *mut c_void, nanoseconds: *mut u64) -> u32 {
    let host = &*(host as *const Host);
    let now = Instant::now();
    *nanoseconds = now.duration_since(host.origin).as_nanos() as u64 + 1_000_000_000;
    u32::from(host.cancellation.is_cancelled() || host.hard.is_some_and(|hard| now >= hard))
}

/// The length of the reply, or `usize::MAX` when the guest must end.
#[no_mangle]
unsafe extern "C" fn wall_host_serve(host: *mut c_void, id: u32, arguments: *const u8, count: usize, out: *mut u8, room: usize) -> usize {
    let host = &mut *(host as *mut Host);
    host.calls += 1;
    // A copy is not needed: the guest stands still while its host works.
    let mut input = Input(std::slice::from_raw_parts(arguments, count));
    let mut reply = std::mem::take(&mut host.reply);
    reply.clear();
    let served = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match host.serve.get(id as usize) {
        Some(Some(serve)) => serve(&mut input, &mut reply).is_ok(),
        _ => false,
    }));
    if !matches!(served, Ok(true)) { return usize::MAX; }
    let count = reply.len();
    if count <= room { std::ptr::copy_nonoverlapping(reply.as_ptr(), out, count); }
    host.reply = reply;
    count
}

#[no_mangle]
unsafe extern "C" fn wall_host_reply(host: *mut c_void, count: *mut usize) -> *const u8 {
    let host = &*(host as *const Host);
    *count = host.reply.len();
    host.reply.as_ptr()
}

pub struct Wall { raw: *mut Raw, host: *mut Host, names: Vec<u8>, count: u32, limits: ValueLimits }

impl Wall {
    pub fn new(limits: Limits) -> Result<Self, Fault> {
        let host = Box::into_raw(Box::new(Host {
            serve: (0..wire::FIRST_NAMED).map(|_| None).collect(), reply: Vec::new(), calls: 0, hard: None,
            cancellation: Cancellation::default(), origin: Instant::now(),
        }));
        let mut error = 0;
        let raw = unsafe { wall_open(host.cast(), &mut error) };
        if raw.is_null() { unsafe { drop(Box::from_raw(host)); } return Err(Fault::Trap(error)); }
        let mut wall = Self { raw, host, names: Vec::new(), count: 0, limits: limits.values };
        let mut input = Vec::new();
        for value in [limits.memory_bytes, limits.source_bytes, limits.instructions_per_slice as usize, limits.values.depth, limits.values.nodes, limits.values.utf8_bytes] {
            input.u32(value as u32);
        }
        wall.status(op::NEW, &input)?;
        Ok(wall)
    }

    fn invoke<T>(&mut self, operation: u32, input: &[u8], read: impl FnOnce(&mut Input) -> wire::Read<T>) -> Result<T, Fault> {
        let (mut output, mut room) = (std::ptr::null(), 0);
        let trap = unsafe { wall_invoke(self.raw, operation, input.as_ptr(), input.len(), &mut output, &mut room) };
        if trap != 0 { return Err(Fault::Trap(trap)); }
        if room == 0 { return Err(Fault::Malformed); }
        let value = read(&mut Input(unsafe { std::slice::from_raw_parts(output, room) }));
        match unsafe { wall_release(self.raw) } { 0 => value.map_err(|_| Fault::Malformed), trap => Err(Fault::Trap(trap)) }
    }

    fn status(&mut self, operation: u32, input: &[u8]) -> Result<(), Fault> {
        self.invoke(operation, input, |input| Ok(if input.u8()? == 0 { Ok(()) } else { Err(Fault::Refused(input.text()?)) }))?
    }

    pub fn install(&mut self, modules: &[(&str, &str)], date: impl Fn(DateRead) -> Option<f64> + 'static,
        timer: impl Fn(Duration) -> bool + 'static, wait: impl Fn(Option<Duration>) -> InteractionReply + 'static) -> Result<(), Fault> {
        let after = |value: f64| (value >= 0.0).then(|| Duration::try_from_secs_f64(value).unwrap_or(Duration::MAX));
        let serve = unsafe { &mut (*self.host).serve };
        serve[wire::WAIT_TIMER as usize] = Some(Box::new(move |input, out| { let due = after(input.f64()?).unwrap_or_default(); out.u8(u8::from(!timer(due))); Ok(()) }));
        serve[wire::WAIT_INTERACTION as usize] = Some(Box::new(move |input, out| { let due = after(input.f64()?); wire::put_reply(out, &wait(due)); Ok(()) }));
        serve[wire::READ_DATE as usize] = Some(Box::new(move |input, out| {
            let read = match input.u8()? { 0 => DateRead::Now, 1 => DateRead::Offset(input.f64()?), _ => DateRead::Instant(input.f64()?) };
            match date(read) { Some(value) => { out.u8(1); out.f64(value); } None => out.u8(0) }
            Ok(())
        }));
        let mut input = Vec::new();
        input.u32(modules.len() as u32);
        for (name, source) in modules { input.bytes(name.as_bytes()); input.bytes(source.as_bytes()); }
        self.status(op::PROFILE, &input)
    }

    fn name(&mut self, shape: u8, name: &str, serve: Serve) -> &mut Vec<u8> {
        let host = unsafe { &mut *self.host };
        let id = host.serve.len() as u32;
        host.serve.push(Some(serve));
        self.count += 1;
        self.names.u32(id);
        self.names.u8(shape);
        self.names.bytes(name.as_bytes());
        &mut self.names
    }

    pub fn scalar(&mut self, name: &str, call: impl Fn(Vec<Scalar>) -> Result<ScalarReturn, String> + 'static) {
        self.name(kind::SCALAR, name, Box::new(move |input, out| {
            let count = input.u32()?;
            let mut values = Vec::new();
            for _ in 0..count { values.push(wire::scalar(input)?); }
            wire::put_scalar_return(out, &call(values));
            Ok(())
        }));
    }

    pub fn variable(&mut self, name: &str, call: impl Fn(Vec<VariableValue>) -> Result<VariableReturn, String> + 'static) {
        let limits = self.limits;
        self.name(kind::VARIABLE, name, Box::new(move |input, out| {
            let count = input.u32()?;
            let mut values = Vec::new();
            for _ in 0..count { values.push(wire::variable(input, limits)?); }
            wire::put_variable_return(out, &call(values));
            Ok(())
        }));
    }

    pub fn history(&mut self, names: (&str, &str), reader: HistoryReader,
        call: impl Fn(PreparedHistory, &mut dyn HistorySink) -> Result<Option<String>, String> + 'static) {
        let extra = self.name(kind::HISTORY, names.0, Box::new(move |input, out| {
            let direct = input.u8()? != 0;
            let prepared = wire::prepared(input)?;
            let mut sink = wire::HistoryBytes { out: std::mem::take(out), direct };
            sink.out.u8(1);
            let result = call(prepared, &mut sink);
            *out = sink.out;
            match result {
                Ok(None) => {}
                Ok(Some(text)) => { out.clear(); out.u8(2); out.bytes(text.as_bytes()); }
                Err(error) => { out.clear(); out.u8(0); out.bytes(error.as_bytes()); }
            }
            Ok(())
        }));
        extra.bytes(names.1.as_bytes());
        extra.u8(match reader { HistoryReader::One => 0, HistoryReader::Recent => 1, HistoryReader::Full => 2 });
    }

    pub fn gated(&mut self, name: &str, asynchronous: bool, call: impl Fn(&[GateArgument]) -> Gated + 'static) {
        self.name(kind::GATED, name, Box::new(move |input, out| { wire::put_gated(out, call(&wire::gate_arguments(input)?)); Ok(()) })).u8(u8::from(asynchronous));
    }

    pub fn interaction(&mut self, name: &str, asynchronous: bool, positional: u32, list: bool,
        call: impl Fn(&[GateArgument], Option<&[GateArgument]>) -> Interaction + 'static) {
        let extra = self.name(kind::INTERACTION, name, Box::new(move |input, out| {
            let what = input.u8()?;
            let arguments = wire::gate_arguments(input)?;
            if what == 0 { out.u8(1); return Ok(()); }
            let items = if what == 2 { Some(wire::gate_arguments(input)?) } else { None };
            wire::put_interaction(out, &call(&arguments, items.as_deref()));
            Ok(())
        }));
        extra.u8(u8::from(asynchronous));
        extra.u32(positional);
        extra.u8(u8::from(list));
    }

    pub fn timer(&mut self, name: &str, call: impl Fn(&[GateArgument]) -> TimerCall + 'static) {
        self.name(kind::TIMER, name, Box::new(move |input, out| { wire::put_timer(out, call(&wire::gate_arguments(input)?)); Ok(()) }));
    }

    pub fn async_text(&mut self, name: &str, positional: u32, call: impl Fn(&[GateArgument], &VariableValue) -> AsyncText + 'static) {
        let limits = self.limits;
        self.name(kind::ASYNC_TEXT, name, Box::new(move |input, out| {
            let arguments = wire::gate_arguments(input)?;
            let options = wire::variable(input, limits)?;
            wire::put_async_text(out, &call(&arguments, &options));
            Ok(())
        })).u32(positional);
    }

    /// Hands every name over in one call.
    pub fn register(&mut self) -> Result<(), Fault> {
        let mut input = Vec::new();
        input.u32(std::mem::take(&mut self.count));
        input.extend_from_slice(&std::mem::take(&mut self.names));
        self.status(op::REGISTER, &input)
    }

    /// The guest ends the script itself at `duration`. The host ends the guest at `hard`.
    pub fn load(&mut self, source: &str, duration: Duration, hard: Option<Duration>, cancellation: Cancellation) -> Result<Outcome, Fault> {
        let mut input = Vec::with_capacity(source.len() + 16);
        input.f64(duration.as_secs_f64());
        input.bytes(source.as_bytes());
        self.run(op::LOAD, &input, hard, cancellation)
    }

    pub fn handler(&mut self, name: &str, arguments: &[&[u16]], duration: Duration, hard: Option<Duration>, cancellation: Cancellation) -> Result<Outcome, Fault> {
        let mut input = Vec::new();
        input.f64(duration.as_secs_f64());
        input.units(&name.encode_utf16().collect::<Vec<_>>());
        input.u32(arguments.len() as u32);
        for argument in arguments { input.units(argument); }
        self.run(op::HANDLER, &input, hard, cancellation)
    }

    fn run(&mut self, operation: u32, input: &[u8], hard: Option<Duration>, cancellation: Cancellation) -> Result<Outcome, Fault> {
        unsafe { (*self.host).hard = hard.map(|hard| Instant::now() + hard); (*self.host).cancellation = cancellation; }
        let outcome = self.invoke(operation, input, wire::outcome);
        unsafe { (*self.host).hard = None; }
        outcome
    }

    /// Ends the guest at its next loop, from another thread. Only with the feature `loops`.
    ///
    /// # Safety
    /// The engine stays open until the last call.
    pub unsafe fn stopper(&self) -> impl Fn() + Send + use<> { let raw = self.raw as usize; move || unsafe { wall_stop(raw as *mut Raw) } }
    pub fn fault(&mut self, which: u32) -> Result<(), Fault> { let mut input = Vec::new(); input.u32(which); self.invoke(op::FAULT, &input, |_| Ok(())) }
    pub fn used(&mut self) -> Result<f64, Fault> { self.invoke(op::USED, &[], |input| input.f64()) }
    /// The size of the guest's memory.
    pub fn bytes(&self) -> usize { unsafe { wall_bytes(self.raw) } }
    pub fn calls(&self) -> u64 { unsafe { (*self.host).calls } }
}

impl Drop for Wall { fn drop(&mut self) { unsafe { wall_close(self.raw); drop(Box::from_raw(self.host)); } } }

/// How many blocks of `bytes` of address space the process can reserve at once, at most `most`.
pub fn reservations(bytes: usize, most: u32) -> u32 { unsafe { wall_reserve_probe(bytes, most) } }
