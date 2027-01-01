//! One Lua engine of the product behind a byte interface. An instance of the module holds one engine.
use lua_wall_wire::{self as wire, kind, op, Input, Malformed, Outcome, Put};
use risunest_native_lua_experimental::{
    Cancellation, DateRead, HistoryReader, Limits, Runtime, Step, ValueLimits, Waited,
};
use std::cell::RefCell;
use std::time::{Duration, Instant};

const SCRATCH: usize = 4096;

extern "C" {
    /// Serves a host function. A reply that fits goes to `out`, a longer one stays with the host for `wall_take`.
    fn wall_host(id: u32, arguments: *const u8, count: usize, out: *mut u8, room: usize) -> usize;
    fn wall_take(out: *mut u8);
}

struct State { runtime: Runtime, limits: Limits }

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    static ARGUMENTS: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Calls the host and reads its reply. The argument buffer is reused, and is free again while the host works.
fn host<T>(id: u32, write: impl FnOnce(&mut Vec<u8>), read: impl FnOnce(&mut Input) -> Result<T, Malformed>) -> T {
    let mut arguments = ARGUMENTS.with(|own| own.take());
    arguments.clear();
    write(&mut arguments);
    let mut scratch = [std::mem::MaybeUninit::<u8>::uninit(); SCRATCH];
    let count = unsafe { wall_host(id, arguments.as_ptr(), arguments.len(), scratch.as_mut_ptr().cast(), SCRATCH) };
    if arguments.capacity() <= 64 * 1024 { ARGUMENTS.with(|own| own.replace(arguments)); }
    let value = if count <= SCRATCH {
        read(&mut Input(unsafe { std::slice::from_raw_parts(scratch.as_ptr().cast(), count) }))
    } else {
        let mut long = Vec::with_capacity(count);
        unsafe { wall_take(long.as_mut_ptr()); long.set_len(count); }
        read(&mut Input(&long))
    };
    value.unwrap_or_else(|_| panic!("malformed host reply"))
}

fn lease(_: usize) -> Result<Box<dyn std::any::Any>, String> { Ok(Box::new(())) }
fn fence() -> Result<String, String> { Ok(String::new()) }
fn remaining(due: Option<Instant>) -> f64 { due.map_or(-1.0, |due| due.saturating_duration_since(Instant::now()).as_secs_f64()) }

fn register(runtime: &mut Runtime, limits: ValueLimits, input: &mut Input) -> Result<Result<(), String>, Malformed> {
    let (id, shape, name) = (input.u32()?, input.u8()?, input.text()?);
    let done = match shape {
        kind::SCALAR => runtime.register_values_scalar(&name, move |_, arguments| host(id, |out| {
            out.u32(arguments.len() as u32);
            for value in &arguments { wire::put_scalar(out, value); }
        }, wire::scalar_return)),
        kind::VARIABLE => runtime.register_variable_api(&name, fence, move |_, arguments| {
            let mut failed = None;
            let value = host(id, |out| {
                out.u32(arguments.len() as u32);
                for value in &arguments { if let Err(error) = wire::put_variable(out, value) { failed = Some(error); } }
            }, |input| wire::variable_return(input, limits));
            match failed { Some(error) => Err(error), None => value }
        }, lease),
        kind::HISTORY => {
            let (direct, reader) = (input.text()?, match input.u8()? { 0 => HistoryReader::One, 1 => HistoryReader::Recent, _ => HistoryReader::Full });
            runtime.register_history_views::<String>((&name, &direct), reader, fence, move |prepared, sink| {
                let direct = sink.direct();
                host(id, |out| { out.u8(u8::from(direct)); wire::put_prepared(out, prepared); }, |input| Ok(match input.u8()? {
                    0 => Err(input.text()?),
                    1 => { wire::play_history(input, sink)?; Ok(None) }
                    _ => Ok(Some(input.text()?)),
                }))
            }, lease)
        }
        kind::GATED => {
            let asynchronous = input.u8()? != 0;
            runtime.register_gated(&name, asynchronous, move |arguments| host(id, |out| wire::put_gate_arguments(out, arguments), wire::gated))
        }
        kind::INTERACTION => {
            let (asynchronous, positional, list) = (input.u8()? != 0, input.u32()? as usize, input.u8()? != 0);
            runtime.register_interaction(&name, asynchronous, positional, list,
                move |arguments| host(id, |out| { out.u8(0); wire::put_gate_arguments(out, arguments); }, |input| Ok(input.u8()? != 0)),
                move |arguments, items| host(id, |out| {
                    out.u8(1 + u8::from(items.is_some()));
                    wire::put_gate_arguments(out, arguments);
                    if let Some(items) = items { wire::put_gate_arguments(out, items); }
                }, wire::interaction))
        }
        kind::TIMER => runtime.register_timer(&name,
            move |arguments| host(id, |out| wire::put_gate_arguments(out, arguments), wire::timer),
            |due| host(wire::WAIT_TIMER, |out| out.f64(remaining(Some(due))), |input| Ok(if input.u8()? == 0 { Waited::Elapsed } else { Waited::Cancelled }))),
        kind::ASYNC_TEXT => {
            let positional = input.u32()? as usize;
            runtime.register_async_text(&name, positional, move |arguments, options| host(id, |out| {
                wire::put_gate_arguments(out, arguments);
                let _ = wire::put_variable(out, options);
            }, wire::async_text), lease)
        }
        _ => return Err(Malformed),
    };
    Ok(done.map_err(|error| error.to_string()))
}

fn finish(runtime: &mut Runtime) -> Outcome {
    loop {
        return match runtime.step() {
            Step::Suspended => continue,
            Step::ScalarComplete(value) => Outcome::Value(value),
            Step::IgnoredComplete => Outcome::Ignored,
            Step::Failed(error) => Outcome::Failed(error),
            Step::Terminal(reason) => Outcome::Terminal(reason),
            other => Outcome::Failed(format!("unexpected step {other:?}")),
        };
    }
}

fn seconds(input: &mut Input) -> Result<Duration, Malformed> { Duration::try_from_secs_f64(input.f64()?).map_err(|_| Malformed) }

fn run(operation: u32, input: &mut Input) -> Result<Vec<u8>, Malformed> {
    let mut out = Vec::new();
    let status = |out: &mut Vec<u8>, result: Result<(), String>| match result { Ok(()) => out.u8(0), Err(error) => { out.u8(1); out.bytes(error.as_bytes()); } };
    if operation == op::NEW {
        let limits = Limits {
            memory_bytes: input.u32()? as usize, source_bytes: input.u32()? as usize, instructions_per_slice: input.u32()?,
            values: ValueLimits { depth: input.u32()? as usize, nodes: input.u32()? as usize, utf8_bytes: input.u32()? as usize },
        };
        let made = Runtime::new(limits).map_err(|error| error.to_string());
        status(&mut out, made.map(|runtime| STATE.with(|state| *state.borrow_mut() = Some(State { runtime, limits }))));
        return Ok(out);
    }
    // Taken out while it runs, since a host function may ask for nothing of it.
    let mut state = STATE.with(|state| state.borrow_mut().take()).ok_or(Malformed)?;
    let runtime = &mut state.runtime;
    match operation {
        op::PROFILE => {
            let count = input.u32()?;
            let mut modules = Vec::new();
            for _ in 0..count { modules.push((input.text()?, input.text()?)); }
            let modules = modules.iter().map(|(name, source)| (name.as_str(), source.as_str())).collect::<Vec<_>>();
            let installed = runtime.install_wasmoon_profile(&modules).and_then(|()| {
                runtime.register_dates(|read| host(wire::READ_DATE, |out| match read {
                    DateRead::Now => out.u8(0),
                    DateRead::Offset(value) => { out.u8(1); out.f64(value); }
                    DateRead::Instant(value) => { out.u8(2); out.f64(value); }
                }, |input| Ok(if input.u8()? == 1 { Some(input.f64()?) } else { None })));
                runtime.register_interaction_wait(|due| host(wire::WAIT_INTERACTION, |out| out.f64(remaining(due)), wire::reply))?;
                runtime.install_history_views()
            });
            status(&mut out, installed.map_err(|error| error.to_string()));
        }
        op::REGISTER => {
            let count = input.u32()?;
            let mut result = Ok(());
            for _ in 0..count { if let Err(error) = register(runtime, state.limits.values, input)? { result = Err(error); break; } }
            status(&mut out, result);
        }
        op::LOAD => {
            let duration = seconds(input)?;
            let source = input.text()?;
            let outcome = match runtime.start_ignoring_result(&source, duration, Cancellation::default()) { Ok(()) => finish(runtime), Err(error) => Outcome::Failed(error.to_string()) };
            wire::put_outcome(&mut out, &outcome);
        }
        op::HANDLER => {
            let duration = seconds(input)?;
            let name = input.units()?;
            let count = input.u32()?;
            let mut arguments = Vec::new();
            for _ in 0..count { arguments.push(input.units()?); }
            let arguments = arguments.iter().map(Vec::as_slice).collect::<Vec<_>>();
            let outcome = match runtime.start_handler(&name, &arguments, duration, Cancellation::default()) { Ok(()) => finish(runtime), Err(error) => Outcome::Failed(error.to_string()) };
            wire::put_outcome(&mut out, &outcome);
        }
        op::USED => out.f64(runtime.used_memory() as f64),
        op::FAULT => fault(input.u32()?),
        _ => return Err(Malformed),
    }
    STATE.with(|own| *own.borrow_mut() = Some(state));
    Ok(out)
}

/// Faults on purpose, for the host to survive.
fn fault(which: u32) {
    #[inline(never)]
    fn deeper(level: u64) -> u64 { if std::hint::black_box(level) == u64::MAX { 0 } else { 1 + std::hint::black_box(deeper(level + 1)) } }
    unsafe {
        match which {
            0 => std::process::abort(),
            1 => { std::ptr::write_volatile(std::hint::black_box(0xffff_0000_usize) as *mut u32, 1); }
            2 => { std::ptr::read_volatile(std::hint::black_box(0xffff_0000_usize) as *const u32); }
            3 => { std::hint::black_box(deeper(0)); }
            4 => { let function: extern "C" fn(u64, u64, u64) -> f32 = std::mem::transmute(std::hint::black_box(1_usize)); std::hint::black_box(function(1, 2, 3)); }
            5 => panic!("panic in the guest"),
            _ => loop { std::hint::spin_loop(); },
        }
    }
}

#[no_mangle]
pub extern "C" fn wall_alloc(count: usize) -> *mut u8 { let mut bytes = Vec::<u8>::with_capacity(count.max(1)); let start = bytes.as_mut_ptr(); std::mem::forget(bytes); start }

/// # Safety
/// `start` and `count` are those of a `wall_alloc` or of a reply.
#[no_mangle]
pub unsafe extern "C" fn wall_free(start: *mut u8, count: usize) { drop(Vec::from_raw_parts(start, 0, count.max(1))); }

/// Takes ownership of the input. Returns the reply as its length and address, or 0 for a malformed input.
///
/// # Safety
/// `start` holds `count` bytes from `wall_alloc(count)`.
#[no_mangle]
pub unsafe extern "C" fn wall_call(operation: u32, start: *mut u8, count: usize) -> u64 {
    let input = Vec::from_raw_parts(start, count, count.max(1));
    let Ok(mut out) = run(operation, &mut Input(&input)) else { return 0 };
    if out.is_empty() { out.push(0); }
    let out = out.into_boxed_slice();
    let (start, count) = (out.as_ptr() as usize as u64, out.len() as u64);
    std::mem::forget(out);
    count << 32 | start
}

