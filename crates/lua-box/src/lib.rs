//! Lua in a box: the engine of the app as WebAssembly, translated to C and compiled into the app. A runtime is one instance
//! with a memory of its own, and the only way out of it is a question to the app.
mod host;
mod raw;
mod watch;
#[cfg(test)]
mod tests;
use host::{End, Host, Run};
use raw::Guest;
use risunest_lua_engine::{diagnostic, About, Call, Cancellation, Engine, Error, Language, MemoryBudget, MemoryCount, Outcome, Runtime, Services, Setup, Terminal, ValueLimits};
use risunest_lua_wire::{self as wire, operation, Read, Reader, Writer};
use std::{panic::{catch_unwind, AssertUnwindSafe}, sync::{atomic::{AtomicUsize, Ordering::Relaxed}, Arc}, time::{Duration, Instant}};
use watch::Watched;

/// Lua 5.4, where a fault of the engine ends only the runtime.
pub static BOX: &dyn Engine = &Boxed;

/// How long after its time a guest may still find that out by itself.
const MARGIN: Duration = Duration::from_secs(1);
/// The time for the work that has no limit of its own: opening and a look at the syntax.
const SETUP: Duration = Duration::from_secs(60);
/// The memory for a look at the syntax, as much as the app gives a script.
const CHECK: usize = 256 << 20;
/// An engine rests after it took more memory than this, and than it held before. The second keeps the work for it in
/// proportion, as the collector of Lua does.
const REST: usize = 4 << 20;
/// The time for a rest, before the app gets the answer of the run. A script can have code for the end of its objects, which
/// runs then.
const RESTING: Duration = Duration::from_secs(1);

struct Boxed;

impl Engine for Boxed {
    fn about(&self) -> About {
        About { name: "box", language: Language::Lua54, isolated: true, bytecode: true, memory: MemoryCount::Whole }
    }

    fn open(&self, setup: Setup<'_>) -> Result<Box<dyn Runtime>, Error> { Opened::new(setup).map(|opened| Box::new(opened) as _) }

    fn check_syntax(&self, chunk: &[u8]) -> Result<Option<Vec<u8>>, Error> { check(chunk, CHECK, SETUP) }
}

/// What a look at the syntax has left of its memory.
struct Left(AtomicUsize);
impl MemoryBudget for Left {
    fn try_reserve(&self, bytes: usize) -> bool { self.0.fetch_update(Relaxed, Relaxed, |left| left.checked_sub(bytes)).is_ok() }
    fn release(&self, bytes: usize) { self.0.fetch_add(bytes, Relaxed); }
}

fn check(chunk: &[u8], memory: usize, time: Duration) -> Result<Option<Vec<u8>>, Error> {
    let limits = ValueLimits { utf8_bytes: 1 << 20, ..ValueLimits::default() };
    let guest = start(Host::new(Vec::new(), Services::default(), limits, Some(Arc::new(Left(memory.into())))))?;
    let said = ask(&guest, time, &Cancellation::default(), operation::SYNTAX, |out| out.bytes(chunk),
        |input| if input.flag()? { input.owned_bytes().map(Some) } else { Ok(None) }).map_err(stuck)?;
    // The compiler says so itself when it gets no more memory, which is no verdict on the text.
    if said.is_some() && guest.host().refused.get() { Err(Error::Memory) } else { Ok(said) }
}

/// How the work of a guest ended other than with its answer.
enum Stopped { Terminal(Terminal), Label(String), Error(Error) }
impl From<Error> for Stopped { fn from(error: Error) -> Self { Self::Error(error) } }

/// What ends the opening of an engine is never a call of a script.
fn stuck(stopped: Stopped) -> Error {
    match stopped {
        Stopped::Error(error) => error,
        Stopped::Terminal(_) => Error::Fault("it did not come to an end".into()),
        Stopped::Label(label) => Error::Message(label),
    }
}

fn fault(text: &str) -> Error { Error::Fault(text.into()) }

fn start(host: Host) -> Result<Guest, Error> {
    let guest = Guest::new(host).ok_or(Error::Memory)?;
    match guest.start() {
        Ok(()) => Ok(guest),
        Err(trap) => { guest.host().end(End::Trap(trap)); Err(stuck(reason(&guest))) }
    }
}

/// Why a guest gave no answer.
fn reason(guest: &Guest) -> Stopped {
    let host = guest.host();
    let (late, cancelled) = host.run.borrow().as_ref().map_or((false, false), |run| (run.watched.late(), run.cancellation.is_cancelled()));
    let end = host.end.borrow().clone();
    Stopped::Error(match end {
        Some(End::Cancelled) => return Stopped::Terminal(Terminal::Cancelled),
        Some(End::Deadline) => return Stopped::Terminal(Terminal::Deadline),
        Some(End::Trap(_)) if late && cancelled => return Stopped::Terminal(Terminal::Cancelled),
        Some(End::Trap(_)) if late => return Stopped::Terminal(Terminal::Deadline),
        Some(End::Memory) => Error::Memory,
        Some(End::Trap(trap)) if trap.is_full_stack() => Error::Stack,
        Some(End::Trap(_)) if host.refused.get() => Error::Memory,
        Some(End::Trap(trap)) => Error::Fault(trap.reason()),
        Some(End::Panic) => Error::Panic,
        Some(End::Malformed) | None => fault("it sent what cannot be read"),
    })
}

/// Gives the guest work, and reads what it answers.
fn ask<'t, T>(guest: &Guest, time: Duration, cancellation: &Cancellation, operation: u32, write: impl Fn(&mut Writer<'t, '_>),
    read: impl FnOnce(&mut Reader<'_>) -> Read<T>) -> Result<T, Stopped> {
    let done = answer(guest, time, cancellation, operation, write, read);
    if guest.host().run.take().is_some_and(|run| run.watched.end()) { guest.host().late.set(true); }
    done
}

fn answer<'t, T>(guest: &Guest, time: Duration, cancellation: &Cancellation, operation: u32, write: impl Fn(&mut Writer<'t, '_>),
    read: impl FnOnce(&mut Reader<'_>) -> Read<T>) -> Result<T, Stopped> {
    let host = guest.host();
    let limit = Instant::now().checked_add(time).and_then(|deadline| deadline.checked_add(MARGIN)).ok_or_else(|| Error::Message("invalid deadline".into()))?;
    let watched = Watched::new(guest.flag(), limit).map_err(|_| Error::Memory)?;
    *host.run.borrow_mut() = Some(Run { cancellation: cancellation.clone(), watched });
    host.refused.set(false);
    let Some(answer) = host.send(operation, write) else { return Err(reason(guest)) };
    // The answer is copied before the lease on it ends, and the app counts it from there.
    match host.read(answer, &mut Vec::new(), |input| wire::answer(input, read)) {
        Ok(answer) => answer.map_err(|error| cut(error).into()),
        Err(Some(label)) => Err(Stopped::Label(label)),
        Err(None) => Err(fault("it sent what cannot be read").into()),
    }
}

/// The texts of an error are no longer than those of any other engine.
fn cut(error: Error) -> Error {
    match error {
        Error::Syntax(text) => Error::Syntax(diagnostic(&text)),
        Error::Message(text) => Error::Message(diagnostic(&text)),
        // Its own code panicked, which is no panic of the app.
        Error::Fault(_) | Error::Panic => fault("a panic inside it"),
        error => error,
    }
}

/// An open engine. The guest is gone as soon as it cannot run again, and its memory with it.
struct Opened {
    guest: Option<Guest>,
    /// The bytes it held when it was open, and then after each rest.
    held: usize,
}

impl Opened {
    fn new(setup: Setup<'_>) -> Result<Self, Error> {
        let clock = host::start().elapsed();
        let mut message = vec![0; { let mut count = Writer::whole(&mut []); wire::put_setup(&mut count, &setup, clock); count.length() }];
        wire::put_setup(&mut Writer::whole(&mut message), &setup, clock);
        let Setup { limits, memory, functions, services, .. } = setup;
        let guest = start(Host::new(functions.into_iter().map(|(_, function)| function).collect(), services, limits.values, memory))?;
        ask(&guest, SETUP, &Cancellation::default(), operation::OPEN, |out| out.raw(&message), |_| Ok(())).map_err(stuck)?;
        Ok(Self { held: guest.host().held(), guest: Some(guest) })
    }
}

impl Opened {
    /// Gives back what the last run has left free, if that may be much. What goes wrong here ends the engine, and does not
    /// change what came of the run.
    fn rested(&mut self, guest: Guest, cancellation: &Cancellation) -> Option<Guest> {
        let host = guest.host();
        if host.held() > self.held + REST.max(self.held) {
            let begun = Instant::now();
            ask(&guest, RESTING, cancellation, operation::COLLECT, |out| wire::put_duration(out, RESTING), |_| Ok(())).ok()?;
            host.resting.set(true);
            ask(&guest, RESTING.saturating_sub(begun.elapsed()), cancellation, operation::REST, |_| (), |_| Ok(())).ok()?;
            host.resting.set(false);
            self.held = host.held();
        }
        Some(guest).filter(|guest| !guest.host().late.get())
    }
}

impl Runtime for Opened {
    fn run(&mut self, call: Call<'_>, duration: Duration, cancellation: &Cancellation) -> Result<Outcome, Error> {
        let Some(guest) = self.guest.take() else { return Err(fault("it has ended")) };
        let done = catch_unwind(AssertUnwindSafe(|| ask(&guest, duration, cancellation, operation::RUN, |out| wire::put_call(out, call, duration), wire::outcome)));
        let Ok(done) = done else { return Err(Error::Panic) };
        let outcome = match done {
            Ok(Outcome::Failed(text)) => Ok(Outcome::Failed(diagnostic(&text))),
            Ok(Outcome::Stopped(label)) => Ok(Outcome::Stopped(diagnostic(&label))),
            Ok(outcome) => Ok(outcome),
            Err(Stopped::Terminal(reason)) => Ok(Outcome::Terminal(reason)),
            Err(Stopped::Label(label)) => Ok(Outcome::Stopped(label)),
            Err(Stopped::Error(error)) => Err(error),
        };
        if outcome.as_ref().is_ok_and(Outcome::reusable) { self.guest = self.rested(guest, cancellation); }
        outcome
    }

    fn spent(&self) -> bool { self.guest.is_none() }
}
