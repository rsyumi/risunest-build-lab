//! The engine inside the box. An instance of this module holds one runtime of it, and has one thread.
mod space;
use risunest_lua_engine::{AsyncText, Call, Cancellation, Error, Function, GateArgument, Gated, HistoryReturn, HistorySink, Interaction, Runtime, ScalarReturn,
    Services, Setup, TimerCall, VariableReturn, Wait, MEMORY_LABEL};
use risunest_lua_wire::{self as wire, ask as question, operation, Opening, Read, Reader, Running, Shape, Work, Writer};
use risunest_native_lua_experimental::{open_packed, start_clock, Runtime as Engine, NATIVE};
use std::{any::Any, cell::{Cell, RefCell}, time::{Duration, Instant}};

/// Texts of an engine longer than this stay where they are when the app reads them.
const NEAR: usize = 64;
const SCRATCH: usize = 4096;
/// Buffers above this size are not kept for the next message.
const KEPT: usize = 64 << 10;

extern "C" {
    /// Asks the app. The message is read before anything else happens. An answer that fits goes to `out`. A longer one waits
    /// for `box_take`.
    fn box_host(id: u32, message: *const u8, count: usize, out: *mut u8, room: usize) -> usize;
    fn box_take(out: *mut u8, count: usize);
}

thread_local! {
    static RUNTIME: RefCell<Option<Engine>> = const { RefCell::new(None) };
    /// The space for the next message of the app.
    static MESSAGE: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// The last answer with the value its message points into. The app reads both after the call has ended.
    static ANSWER: RefCell<(Vec<u8>, Option<Box<dyn Any>>)> = const { RefCell::new((Vec::new(), None)) };
    /// Holds a question until the app has read it, and then the answer.
    static QUESTION: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// Takes the rows of a chat while the app reads them.
    static SINK: Cell<Option<*mut (dyn HistorySink + 'static)>> = const { Cell::new(None) };
}

fn empty(count: usize) -> Option<Vec<u8>> {
    let mut space = Vec::new();
    space.try_reserve_exact(count).ok()?;
    Some(space)
}

/// Writes a message into `space`, which grows when it is too short.
fn message<'t>(space: &mut Vec<u8>, write: impl Fn(&mut Writer<'t, '_>)) -> usize {
    loop {
        let mut out = Writer::pointing(space, NEAR);
        write(&mut out);
        let length = out.length();
        if length <= space.len() { return length; }
        space.resize(length, 0);
    }
}

/// Reads what the app sent. The app is the one that this guest need not be careful with.
fn sent(message: &[u8]) -> Reader<'_> { unsafe { Reader::trusted(message) } }

/// Asks the app and reads its answer, or gives `None` when there is no memory for that.
fn ask<'t, T>(id: u32, write: impl Fn(&mut Writer<'t, '_>), read: impl FnOnce(&mut Reader<'_>) -> Read<T>) -> Option<T> {
    // A question inside another has its own space, since the app may still have to answer the first one.
    let mut space = QUESTION.take();
    if space.len() < SCRATCH { space.resize(SCRATCH, 0); }
    let asked = message(&mut space, write);
    let count = unsafe { box_host(id, space.as_ptr(), asked, space.as_mut_ptr(), space.len()) };
    let answer = if count <= space.len() {
        sent(&space[..count]).finish(read)
    } else {
        let mut long = empty(count)?;
        unsafe { box_take(long.as_mut_ptr(), count); long.set_len(count); }
        sent(&long).finish(read)
    };
    if space.capacity() <= KEPT { QUESTION.set(space); }
    Some(answer.expect("an answer of the app"))
}

/// Makes `sink` take what the app sends while `run` asks for it.
fn with_sink<T>(sink: &mut dyn HistorySink, run: impl FnOnce() -> T) -> T {
    // The pointer is only used while `run` runs, and nobody else uses the sink then.
    let own = unsafe { std::mem::transmute::<*mut (dyn HistorySink + '_), *mut (dyn HistorySink + 'static)>(sink) };
    let before = SINK.replace(Some(own));
    let value = run();
    SINK.set(before);
    value
}

fn function(id: u32, shape: Shape, limits: risunest_lua_engine::ValueLimits) -> Function {
    fn full() -> String { MEMORY_LABEL.into() }
    match shape {
        Shape::Scalars => Function::scalars(move |arguments| ask(id, |out| wire::put_scalars(out, &arguments), wire::scalar_return)
            .unwrap_or_else(|| Ok(ScalarReturn::Unsupported(full()))).map(Into::into)),
        Shape::Values => Function::values(move |arguments| ask(id, |out| wire::put_values(out, &arguments), |input| wire::variable_return(input, limits))
            .unwrap_or_else(|| Ok(VariableReturn::Unsupported(full())))),
        Shape::History(reader) => Function::history(reader, move |prepared, sink| {
            let direct = sink.direct();
            let written = with_sink(sink, || ask(id, |out| { out.flag(direct); wire::put_prepared(out, prepared); }, wire::history_return));
            MESSAGE.take();
            written.unwrap_or_else(|| Ok(HistoryReturn::Unsupported(full())))
        }),
        Shape::Gated { asynchronous } => Function::gated(asynchronous, move |arguments| gate(id, arguments, wire::gated).unwrap_or(Gated::Declined)),
        Shape::Timer => Function::timer(move |arguments| gate(id, arguments, wire::timer).unwrap_or(TimerCall::Declined)),
        Shape::Interaction { asynchronous, positional, list } => Function::interaction(asynchronous, positional, list,
            move |key| ask(id, |out| { out.flag(false); wire::put_gate_arguments(out, std::slice::from_ref(key)); }, wire::interaction) == Some(Interaction::Done),
            move |arguments, items| ask(id, |out| {
                out.flag(true);
                wire::put_gate_arguments(out, arguments);
                out.flag(items.is_some());
                if let Some(items) = items { wire::put_gate_arguments(out, items); }
            }, wire::interaction).unwrap_or(Interaction::Limit)),
        Shape::AsyncText { positional } => Function::async_text(positional, move |arguments, options| ask(id, |out| {
            wire::put_gate_arguments(out, arguments);
            wire::put_values(out, std::slice::from_ref(options));
        }, wire::async_text).unwrap_or(AsyncText::Declined)),
    }
}

fn gate<T>(id: u32, arguments: &[GateArgument], read: fn(&mut Reader<'_>) -> Read<T>) -> Option<T> { ask(id, |out| wire::put_gate_arguments(out, arguments), read) }

fn services() -> Services {
    let left = |due: Instant| due.saturating_duration_since(Instant::now());
    Services {
        date: Box::new(|read| ask(question::DATE, |out| wire::put_date(out, read), wire::date_answer).flatten()),
        wait: Box::new(move |wait| {
            let (interaction, due): (bool, Option<Duration>) = match wait { Wait::Timer(due) => (false, Some(left(due))), Wait::Interaction(due) => (true, due.map(left)) };
            ask(question::WAIT, |out| wire::put_wait(out, interaction, due), wire::reply).expect("memory for an answer of the app")
        }),
        // All memory in here is counted as a whole, and the app counts what it makes of a message.
        reserve: Box::new(|_| Ok(Box::new(()))),
    }
}

fn open(opening: Opening<'_>) -> Result<(), Error> {
    let Opening { clock, limits, packed, modules, functions } = opening;
    if let Some(start) = Instant::now().checked_sub(clock) { start_clock(start); }
    let functions = functions.into_iter().zip(0..).map(|((name, shape), id)| (name, function(id, shape, limits.values))).collect();
    let runtime = open_packed(Setup { limits, memory: None, modules: &modules, functions, packed, services: services() })?;
    RUNTIME.set(Some(runtime));
    Ok(())
}

fn run(running: Running<'_>) -> Result<risunest_lua_engine::Outcome, Error> {
    let Running { time, what } = running;
    RUNTIME.with_borrow_mut(|runtime| {
        let runtime = runtime.as_mut().expect("an open engine");
        // The app ends a script that it has cancelled, as soon as that reads the clock.
        let mut run = |call| runtime.run(call, time, &Cancellation::default());
        match &what {
            Work::Source(source) => run(Call::Source(source)),
            Work::Listener(arguments) => run(Call::Listener(arguments.each_ref().map(|units| &units[..]))),
            Work::Handler { name, arguments } => run(Call::Handler { name, arguments: &arguments.iter().map(|units| &units[..]).collect::<Vec<_>>() }),
        }
    })
}

fn collect(time: Duration) -> Result<(), Error> { RUNTIME.with_borrow_mut(|runtime| runtime.as_mut().expect("an open engine").collect(time)) }

fn answer<T: 'static>(value: T, put: for<'t, 's> fn(&mut Writer<'t, 's>, &'t T)) -> u64 {
    let value = Box::new(value);
    let (mut space, _) = ANSWER.take();
    if space.capacity() > KEPT { space = Vec::new(); }
    let length = message(&mut space, |out| put(out, &value));
    let start = space.as_ptr() as usize;
    ANSWER.set((space, Some(value)));
    start as u64 | (length as u64) << 32
}

fn sink(play: impl FnOnce(&mut dyn HistorySink) -> bool) -> u64 {
    let sink = SINK.get().expect("a reader of the chat");
    answer(play(unsafe { &mut *sink }), |out, more| out.flag(*more))
}

/// Space for the next message of the app, or null without memory.
#[no_mangle]
pub extern "C" fn box_alloc(count: usize) -> *mut u8 {
    let mut space = MESSAGE.take();
    if space.capacity() < count {
        drop(space);
        match empty(count.max(1)) { Some(new) => space = new, None => return std::ptr::null_mut() }
    }
    let start = space.as_mut_ptr();
    MESSAGE.set(space);
    start
}

/// Works on the message that the app wrote into the last space. Gives the start of the answer, and its length in the upper half.
#[no_mangle]
pub extern "C" fn box_call(work: u32, count: usize) -> u64 {
    let mut space = MESSAGE.take();
    assert!(count <= space.capacity(), "a message of the app");
    // The app has written all of it.
    unsafe { space.set_len(count) };
    let mut read = sent(&space);
    match work {
        operation::OPEN => { let done = open(read.finish(Opening::read).expect("an opening")); answer(done, |out, done| wire::put_answer(out, done, |_, ()| ())) }
        operation::RUN => { let done = run(read.finish(Running::read).expect("a call")); answer(done, |out, done| wire::put_answer(out, done, wire::put_outcome)) }
        operation::SYNTAX => {
            let done = NATIVE.check_syntax(read.finish(Reader::bytes).expect("a chunk"));
            answer(done, |out, done| wire::put_answer(out, done, |out, said| { out.flag(said.is_some()); if let Some(said) = said { out.bytes(said); } }))
        }
        operation::ROWS => {
            // A reader that had enough leaves the rest unread.
            let more = sink(|sink| wire::play_events(&mut read, sink).expect("rows of a chat"));
            MESSAGE.set(space);
            more
        }
        operation::TEXT => sink(|sink| sink.text(unsafe { std::str::from_utf8_unchecked(&space) })),
        operation::COLLECT => { let done = collect(read.finish(wire::duration).expect("a time")); answer(done, |out, done| wire::put_answer(out, done, |_, ()| ())) }
        operation::REST => { space::put_aside(); answer(Ok(()), |out, done: &Result<(), Error>| wire::put_answer(out, done, |_, ()| ())) }
        _ => panic!("unknown work"),
    }
}
