//! What a guest asks of the app. Everything it sends may be wrong: a position, a length, a number or an order that cannot be
//! ends the guest. Memory for what it sends is admitted before it is taken.
use super::{raw::{Entered, Trap}, watch::Watched};
use risunest_lua_engine::{AsyncText, Cancellation, Function, GateArgument, Gated, HistoryEvent, HistoryReturn, HistorySink, Interaction,
    InteractionReply, Lease, MemoryBudget, ScalarReturn, Services, TimerCall, ValueLimits, VariableReturn, Wait, MEMORY_LABEL};
use risunest_lua_wire::{self as wire, ask, operation, Malformed, Read, Reader, Writer};
use std::{cell::{Cell, RefCell}, hash::{BuildHasher, RandomState}, panic::{catch_unwind, AssertUnwindSafe}, sync::{Arc, OnceLock}, time::Instant};

/// What one message may become without asking the app for memory.
const FREE: usize = 64 << 10;
/// The rows of a chat cross in pieces of this size.
const PIECE: u32 = 256 << 10;

/// So many areas may be away from a guest.
const AREAS: usize = 64;

/// An area that the guest does not use, and how much of it the system has back.
struct Area { start: u32, end: u32, bytes: usize }

/// Why the host ended the guest, or how the guest ended itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum End {
    Cancelled, Deadline,
    /// The guest has no memory for a message of the app.
    Memory,
    /// The guest sent what no guest sends.
    Malformed,
    /// A function of the app panicked.
    Panic,
    Trap(Trap),
}

/// The run that the guest is in.
pub(super) struct Run {
    pub(super) cancellation: Cancellation,
    pub(super) watched: Watched,
}

/// Where the clock of all engines begins.
pub(super) fn start() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

pub(super) struct Host {
    pub(super) guest: Cell<Option<Entered>>,
    /// Whether someone has a view of the memory of the guest.
    pub(super) lent: Cell<bool>,
    pub(super) run: RefCell<Option<Run>>,
    pub(super) end: RefCell<Option<End>>,
    functions: Vec<Function>,
    services: Services,
    limits: ValueLimits,
    memory: Option<Arc<dyn MemoryBudget>>,
    /// The app or the system refused the guest memory.
    pub(super) refused: Cell<bool>,
    /// The latest time a timer that the app started is due.
    timers: Cell<Option<Instant>>,
    /// An answer that did not fit, until the guest has space for it.
    waiting: RefCell<Option<Waiting>>,
    /// How many promises of the app are not settled.
    open: Cell<usize>,
    /// The guest works where the app may have its state in use, and no engine asks anything.
    quiet: Cell<bool>,
    /// The guest puts aside what it has free. It gets no more memory and asks nothing meanwhile.
    pub(super) resting: Cell<bool>,
    away: RefCell<Vec<Area>>,
    /// The stop flag was set for a run that had come to its end by then. It would end the next one.
    pub(super) late: Cell<bool>,
    /// The clock stands still, as for a guest that never looks at it.
    #[cfg(test)]
    pub(super) still: Cell<bool>,
}

/// An answer that can be written more than once. It gives its whole length, also when the space is too small.
trait Answer { fn put(&self, space: &mut [u8]) -> usize; }
struct Value<T> { value: T, put: Put<T> }
/// What the app holds for `lease` stays admitted until the guest has the answer.
struct Waiting { length: u32, answer: Box<dyn Answer>, lease: Option<Lease> }
type Put<T> = for<'t, 's> fn(&mut Writer<'t, 's>, &'t T);
impl<T> Answer for Value<T> {
    fn put(&self, space: &mut [u8]) -> usize {
        let mut out = Writer::whole(space);
        (self.put)(&mut out, &self.value);
        out.length()
    }
}

impl Host {
    pub(super) fn new(functions: Vec<Function>, services: Services, limits: ValueLimits, memory: Option<Arc<dyn MemoryBudget>>) -> Self {
        Self { guest: Cell::new(None), lent: Cell::new(false), run: RefCell::new(None), end: RefCell::new(None), functions, services, limits, memory,
            refused: Cell::new(false), timers: Cell::new(None), waiting: RefCell::new(None), open: Cell::new(0),
            quiet: Cell::new(false), resting: Cell::new(false), away: RefCell::new(Vec::new()), late: Cell::new(false),
            #[cfg(test)]
            still: Cell::new(false) }
    }

    /// Notes why the guest ends. The first reason stays.
    pub(super) fn end(&self, reason: End) { self.end.borrow_mut().get_or_insert(reason); }
    pub(super) fn ended<T>(&self, result: Result<T, Trap>) -> Option<T> { result.map_err(|trap| self.end(End::Trap(trap))).ok() }
    fn malformed<T>(&self) -> Option<T> { self.end(End::Malformed); None }

    /// Whether the memory may grow, and perhaps move. A guest takes back what is away first.
    pub(super) fn admit(&self, bytes: usize) -> bool { !self.resting.get() && self.away.borrow().is_empty() && self.charge(bytes) }

    fn charge(&self, bytes: usize) -> bool {
        let admitted = bytes == 0 || self.memory.as_ref().is_none_or(|memory| memory.try_reserve(bytes));
        if !admitted { self.refused.set(true); }
        admitted
    }

    pub(super) fn refund(&self, bytes: usize, unused: bool) {
        if unused { self.refused.set(true); }
        // Only the whole memory comes back without a reason, and the account has the areas that are away.
        let away = if unused { 0 } else { self.away.take().iter().map(|area| area.bytes).sum() };
        self.release(bytes - away);
    }

    fn release(&self, bytes: usize) { if let Some(memory) = self.memory.as_ref().filter(|_| bytes > 0) { memory.release(bytes); } }

    /// Gives an area that the guest does not use back to the system and its bytes back to the account, or the other way
    /// around. `Some(false)` when nothing happened, and `None` to end the guest. A guest gives areas only while it rests, and
    /// one that writes to them again without asking for them has more than the account knows.
    pub(super) fn aside(&self, start: u32, count: u32, back: bool) -> Option<bool> {
        let mut away = self.away.borrow_mut();
        if back {
            let Some(at) = away.iter().position(|area| area.start == start) else { return self.malformed() };
            if !self.charge(away[at].bytes) { return Some(false); }
            away.swap_remove(at);
            return Some(true);
        }
        let end = start.checked_add(count).filter(|end| self.resting.get() && *end > start && away.len() < AREAS && away.iter().all(|area| *end <= area.start || area.end <= start));
        let (Some(end), Some(guest)) = (end, self.guest.get()) else { return self.malformed() };
        let Some(bytes) = guest.discard(self, start, count) else { return self.malformed() };
        if bytes == 0 { return Some(false); }
        self.release(bytes);
        away.push(Area { start, end, bytes });
        Some(true)
    }

    /// The bytes that the system does not have back.
    pub(super) fn held(&self) -> usize {
        let whole = self.guest.get().map_or(0, |guest| guest.read(self, |memory| memory.len()));
        whole - self.away.borrow().iter().map(|area| area.bytes).sum::<usize>()
    }

    /// The clock that the guest reads, in nanoseconds, or `None` to end it. It looks at it often, and so ends soon.
    pub(super) fn clock(&self, id: u32) -> Option<u64> {
        #[cfg(test)]
        if self.still.get() { return Some(0); }
        let now = Instant::now();
        if let Some(run) = &*self.run.borrow() {
            if run.cancellation.is_cancelled() { self.end(End::Cancelled); return None; }
            if run.watched.limit() <= now { self.end(End::Deadline); return None; }
        }
        // Only the seeds of Lua read the time of day. An equal one would give every engine the same `math.random`.
        if id == 0 { return Some(RandomState::new().hash_one(0) >> 2); }
        u64::try_from(now.duration_since(start()).as_nanos()).ok()
    }

    /// Reads a message of the guest. The leases on what it becomes go to `leases`. An error holds a label when the app
    /// refused the memory for it.
    pub(super) fn read<T>(&self, (start, count): (u32, u32), leases: &mut Vec<Lease>, read: impl FnOnce(&mut Reader<'_>) -> Read<T>) -> Result<T, Option<String>> {
        let guest = self.guest.get().ok_or(None)?;
        let (taken, refusal, leases) = (Cell::new(0_usize), RefCell::new(None), RefCell::new(leases));
        let more = |missing: usize| {
            if taken.get() == 0 && missing <= FREE { taken.set(FREE); return Some(FREE); }
            let bytes = missing.max(FREE);
            let all = taken.get().checked_add(bytes).filter(|all| *all <= self.limits.utf8_bytes.saturating_add(2 * FREE))?;
            match (self.services.reserve)(bytes) {
                Ok(lease) => { leases.borrow_mut().push(lease); taken.set(all); Some(bytes) }
                Err(label) => { *refusal.borrow_mut() = Some(label); None }
            }
        };
        guest.read(self, |memory| {
            let start = start as usize;
            let bytes = start.checked_add(count as usize).and_then(|end| memory.get(start..end)).ok_or(Malformed)?;
            Reader::pointing(bytes, memory, &more).finish(read)
        }).map_err(|Malformed| refusal.take())
    }

    /// Sends a message of the app to the guest and lets it work on it. Gives where its answer lies.
    pub(super) fn send<'t>(&self, operation: u32, write: impl Fn(&mut Writer<'t, '_>)) -> Option<(u32, u32)> {
        let mut count = Writer::whole(&mut []);
        write(&mut count);
        let Ok(count) = u32::try_from(count.length()) else { self.end(End::Memory); return None };
        let guest = self.guest.get()?;
        let start = self.ended(guest.alloc(self, count))?;
        if start == 0 { self.end(End::Memory); return None; }
        if guest.write(self, start, count, |space| write(&mut Writer::whole(space))).is_none() { return self.malformed(); }
        self.ended(guest.call(self, operation, count))
    }

    fn reply<T: 'static>(&self, (start, room): (u32, u32), value: T, put: Put<T>, lease: Option<Lease>) -> Option<u32> {
        let answer = Value { value, put };
        let written = self.guest.get()?.write(self, start, room, |space| answer.put(space));
        let Some(length) = written.and_then(|length| u32::try_from(length).ok()) else { return self.malformed() };
        *self.waiting.borrow_mut() = if length > room { Some(Waiting { length, answer: Box::new(answer), lease }) } else { None };
        Some(length)
    }

    /// Writes the answer that did not fit into the space the guest has made for it.
    pub(super) fn take(&self, start: u32, count: u32) -> bool {
        let taken = self.waiting.take().filter(|waiting| waiting.length == count)
            .and_then(|waiting| self.guest.get()?.write(self, start, count, |space| waiting.answer.put(space)));
        taken.or_else(|| self.malformed()).is_some()
    }

    /// Serves one question of the guest. `None` ends it.
    pub(super) fn serve(&self, id: u32, message: (u32, u32), out: (u32, u32)) -> Option<u32> {
        match catch_unwind(AssertUnwindSafe(|| self.answer(id, message, out))) {
            Ok(answer) => answer.filter(|_| self.end.borrow().is_none()),
            Err(_) => { self.end(End::Panic); None }
        }
    }

    /// Lets the guest work on what comes from a function of the app that is not done.
    fn quietly<T>(&self, work: impl FnOnce() -> T) -> T {
        self.quiet.set(true);
        let value = work();
        self.quiet.set(false);
        value
    }

    fn answer(&self, id: u32, message: (u32, u32), out: (u32, u32)) -> Option<u32> {
        if self.quiet.get() || self.resting.get() { return self.malformed(); }
        let mut leases = Vec::new();
        // A refusal of memory is an answer of its own. What is wrong ends the guest.
        macro_rules! read {
            ($read:expr, $label:ident => $refused:expr, $put:expr) => {
                match self.read(message, &mut leases, $read) {
                    Ok(value) => value,
                    Err(Some($label)) => return self.reply(out, $refused, $put, None),
                    Err(None) => return self.malformed(),
                }
            };
        }
        match id {
            ask::DATE => {
                let read = self.read(message, &mut leases, wire::date).ok().or_else(|| self.malformed())?;
                return self.reply(out, (self.services.date)(read), |out, value| wire::put_date_answer(out, *value), None);
            }
            ask::WAIT => return self.wait(message, out),
            _ => {}
        }
        let Some(function) = self.functions.get(id as usize) else { return self.malformed() };
        match function {
            Function::Scalars(call) => {
                let arguments = read!(wire::scalars, label => Ok(ScalarReturn::Unsupported(label)), wire::put_scalar_return);
                match call(arguments) {
                    Ok(held) => self.reply(out, Ok(held.value), wire::put_scalar_return, held.lease),
                    Err(error) => self.reply(out, Err(error), wire::put_scalar_return, None),
                }
            }
            Function::Values(call) => {
                let arguments = read!(|input| wire::values(input, self.limits), label => Ok(VariableReturn::Unsupported(label)), wire::put_variable_return);
                let length = self.reply(out, call(arguments), wire::put_variable_return, None)?;
                if length <= out.1 { return Some(length); }
                // The engine copies the value once more before the script has it.
                match (self.services.reserve)(length as usize) {
                    Ok(lease) => { if let Some(waiting) = &mut *self.waiting.borrow_mut() { waiting.lease = Some(lease); } Some(length) }
                    Err(label) => self.reply(out, Ok(VariableReturn::Unsupported(label)), wire::put_variable_return, None),
                }
            }
            Function::History { call, .. } => {
                let (direct, prepared) = read!(|input| Ok((input.flag()?, wire::prepared(input)?)), label => Ok(HistoryReturn::Unsupported(label)), wire::put_history_return);
                let mut rows = Rows { host: self, direct, start: 0, room: 0, used: 0, steps: 0, stopped: false, full: false };
                let written = call(prepared, &mut rows);
                rows.flush();
                let written = if rows.full { Ok(HistoryReturn::Unsupported(MEMORY_LABEL.into())) } else { written };
                self.reply(out, written, wire::put_history_return, None)
            }
            Function::Gated { call, .. } => {
                let arguments = read!(wire::gate_arguments, _label => Gated::Declined, wire::put_gated);
                self.reply(out, call(&arguments), wire::put_gated, None)
            }
            Function::Timer(call) => {
                let put = |out: &mut Writer<'_, '_>, value: &TimerCall| wire::put_timer(out, *value);
                let arguments = read!(wire::gate_arguments, _label => TimerCall::Declined, put);
                let timer = call(&arguments);
                if let TimerCall::Start(delay) = timer {
                    let due = Instant::now().checked_add(delay);
                    self.timers.set(self.timers.get().max(due));
                }
                self.reply(out, timer, put, None)
            }
            Function::Interaction { admits, call, .. } => {
                type Question = (Vec<GateArgument>, Option<Vec<GateArgument>>);
                // The key alone is a question too: the guest reads the rest only for a call that is admitted.
                let question = |input: &mut Reader<'_>| -> Read<(bool, Question)> {
                    let whole = input.flag()?;
                    let arguments = wire::gate_arguments(input)?;
                    let items = if whole && input.flag()? { Some(wire::gate_arguments(input)?) } else { None };
                    Ok((whole, (arguments, items)))
                };
                let (whole, (arguments, items)) = read!(question, _label => Interaction::Limit, wire::put_interaction);
                let answer = match arguments.first() {
                    Some(key) if admits(key) => if whole { call(&arguments, items.as_deref()) } else { Interaction::Done },
                    _ => Interaction::Refused,
                };
                if matches!(answer, Interaction::Pending(_)) { self.open.set(self.open.get() + 1); }
                self.reply(out, answer, wire::put_interaction, None)
            }
            Function::AsyncText { call, .. } => {
                let question = |input: &mut Reader<'_>| {
                    let arguments = wire::gate_arguments(input)?;
                    let options = wire::values(input, self.limits)?.pop().ok_or(Malformed)?;
                    Ok((arguments, options))
                };
                let (arguments, options) = read!(question, _label => AsyncText::Declined, wire::put_async_text);
                let answer = self.paused(|| call(&arguments, &options));
                self.reply(out, answer, wire::put_async_text, None)
            }
        }
    }

    /// The time the app takes here does not count for the script.
    fn paused<T>(&self, wait: impl FnOnce() -> T) -> T {
        // Nothing reads the clock meanwhile, since the guest stands still.
        let Some(mut run) = self.run.take() else { return wait() };
        let value = run.watched.pause(wait);
        *self.run.borrow_mut() = Some(run);
        value
    }

    fn wait(&self, message: (u32, u32), out: (u32, u32)) -> Option<u32> {
        let Ok((interaction, left)) = self.read(message, &mut Vec::new(), wire::wait) else { return self.malformed() };
        // No wait is longer than the timers that the app started, or waits for an answer that is not to come.
        let due = left.map(|left| {
            // A script that gives way while a call is open has a timer of its own, which is due now.
            let timers = self.timers.get().or_else(|| interaction.then(Instant::now))?;
            Some(Instant::now().checked_add(left).map_or(timers, |due| due.min(timers)))
        });
        let wait = match (interaction, due) {
            (_, Some(None)) => return self.malformed(),
            (true, _) if self.open.get() == 0 => return self.malformed(),
            (true, due) => Wait::Interaction(due.flatten()),
            (false, Some(Some(due))) => Wait::Timer(due),
            (false, None) => return self.malformed(),
        };
        let reply = self.paused(|| (self.services.wait)(wait));
        if !matches!(reply, InteractionReply::Timer | InteractionReply::Cancelled) { self.open.set(self.open.get().saturating_sub(1)); }
        self.reply(out, reply, wire::put_reply, None)
    }
}

/// Writes the rows of a chat straight into the guest, and lets it read them piece by piece.
struct Rows<'a> {
    host: &'a Host, direct: bool, start: u32, room: u32, used: u32, steps: u32,
    stopped: bool,
    /// The guest had no memory for the next piece.
    full: bool,
}

impl Rows<'_> {
    fn stop(&mut self) -> bool { self.stopped = true; false }

    /// Gets space for a piece.
    fn space(&mut self, room: u32) -> bool {
        let start = self.host.guest.get().and_then(|guest| self.host.ended(self.host.quietly(|| guest.alloc(self.host, room))));
        self.full = start == Some(0);
        match start.filter(|start| *start != 0) { Some(start) => { (self.start, self.room, self.used) = (start, room, 0); true } None => self.stop() }
    }

    fn flush(&mut self) -> bool {
        if self.stopped || self.used == 0 { return !self.stopped; }
        let answer = self.host.quietly(|| self.play(operation::ROWS, self.used));
        (self.room, self.used) = (0, 0);
        answer || self.stop()
    }

    fn play(&self, operation: u32, count: u32) -> bool {
        let host = self.host;
        let Some(answer) = host.guest.get().and_then(|guest| host.ended(guest.call(host, operation, count))) else { return false };
        host.read(answer, &mut Vec::new(), |input| input.flag()).ok().or_else(|| host.malformed()).unwrap_or(false)
    }

    /// Writes an event behind the last one. Gives its length, also when it did not fit.
    fn write(&self, event: HistoryEvent<'_>) -> Option<u32> {
        let length = self.host.guest.get()?.write(self.host, self.start + self.used, self.room - self.used, |space| {
            let mut out = Writer::whole(space);
            wire::put_event(&mut out, event);
            out.length()
        }).or_else(|| self.host.malformed())?;
        u32::try_from(length).ok()
    }
}

impl HistorySink for Rows<'_> {
    fn direct(&self) -> bool { self.direct }

    fn emit(&mut self, event: HistoryEvent<'_>) -> bool {
        if self.stopped { return false; }
        if !self.direct {
            // The events only mark the progress. The guest would do no more with them than look at the clock.
            self.steps = self.steps.wrapping_add(1);
            return !self.steps.is_multiple_of(256) || self.host.clock(1).is_some() || self.stop();
        }
        if self.room == 0 && !self.space(PIECE) { return false; }
        for _ in 0..2 {
            let Some(length) = self.write(event) else { return self.stop() };
            if length <= self.room - self.used { self.used += length; return true; }
            if !self.flush() || !self.space(length.max(PIECE)) { return false; }
        }
        self.stop()
    }

    fn text(&mut self, text: &str) -> bool {
        if self.stopped { return false; }
        let Ok(count) = u32::try_from(text.len()) else { return self.stop() };
        if !self.space(count) { return false; }
        if self.host.guest.get().and_then(|guest| guest.write(self.host, self.start, count, |space| space.copy_from_slice(text.as_bytes()))).is_none() {
            let _: Option<()> = self.host.malformed();
            return self.stop();
        }
        self.room = 0;
        self.play(operation::TEXT, count) || self.stop()
    }
}
