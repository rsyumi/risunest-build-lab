//! What only a box has: the wall around the engine. What a script sees is tested for every engine at once.
use super::{host::End, *};
#[macro_use]
#[path = "../../lua-engine/tests/contract/mod.rs"]
mod contract;
contract_tests!(BOX);
use risunest_lua_engine::*;
use risunest_lua_wire::ask as question;
use std::{cell::{Cell, RefCell}, rc::Rc, sync::{atomic::{AtomicUsize, Ordering::SeqCst}, Arc, Barrier}, time::{Duration, Instant}};

const LONG: Duration = Duration::from_secs(60);
const MIB: usize = 1 << 20;
const LIMITS: Limits = Limits { memory_bytes: 64 * MIB, source_bytes: MIB, values: ValueLimits { depth: 128, nodes: 1 << 22, utf8_bytes: 512 * MIB } };

fn setup(functions: Vec<(&'static str, Function)>) -> Setup<'static> {
    Setup { limits: LIMITS, memory: None, modules: &[], functions, packed: false, services: Services::default() }
}
fn boxed(functions: Vec<(&'static str, Function)>) -> Opened { Opened::new(setup(functions)).unwrap() }
fn boxed_with(source: &str) -> Opened {
    let mut engine = boxed(Vec::new());
    assert_eq!(run(&mut engine, source), Ok(Outcome::Loaded));
    engine
}
fn run(engine: &mut Opened, source: &str) -> Result<Outcome, Error> { engine.run(Call::Source(source), LONG, &Cancellation::default()) }
fn units(text: &str) -> Vec<u16> { text.encode_utf16().collect() }

/// A function that keeps what the script gives it.
fn noting() -> (Function, Rc<RefCell<Vec<Scalar>>>) {
    let seen = Rc::new(RefCell::new(Vec::new()));
    let own = seen.clone();
    (Function::scalars(move |arguments| { own.borrow_mut().extend(arguments); Ok(ScalarReturn::NoValues.into()) }), seen)
}

/// An account with a limit, as the engines of the app share one.
#[derive(Default)]
struct Account { used: AtomicUsize, most: AtomicUsize, limit: AtomicUsize }
impl Account {
    fn new(limit: usize) -> Arc<Self> { Arc::new(Self { limit: limit.into(), ..Self::default() }) }
    fn used(&self) -> usize { self.used.load(SeqCst) }
}
impl MemoryBudget for Account {
    fn try_reserve(&self, bytes: usize) -> bool {
        let used = self.used.fetch_add(bytes, SeqCst) + bytes;
        if used > self.limit.load(SeqCst) { self.used.fetch_sub(bytes, SeqCst); return false; }
        self.most.fetch_max(used, SeqCst);
        true
    }
    fn release(&self, bytes: usize) { self.used.fetch_sub(bytes, SeqCst); }
}

#[test]
fn a_script_runs_and_its_globals_stay() {
    let (note, seen) = noting();
    let mut engine = boxed(vec![("note", note)]);
    assert_eq!(run(&mut engine, "count = 41; note(count, '가', nil, true)"), Ok(Outcome::Loaded));
    assert_eq!(run(&mut engine, "count = count + 1; note(count)"), Ok(Outcome::Loaded));
    assert_eq!(*seen.borrow(), [Scalar::Number(41.0), Scalar::String("가".into()), Scalar::Nil, Scalar::Boolean(true), Scalar::Number(42.0)]);
}

/// A failure inside the box ends the box, and nothing else in the process notices.
fn breaks(how: impl FnOnce(&Guest)) -> Result<Outcome, Error> {
    let account = Account::new(usize::MAX);
    let mut engine = Opened::new(Setup { memory: Some(account.clone()), ..setup(Vec::new()) }).unwrap();
    how(engine.guest.as_ref().unwrap());
    let outcome = run(&mut engine, "local list = {} for i = 1, 100 do list[i] = tostring(i) end table.sort(list)");
    assert_eq!(account.used(), 0, "memory of a broken engine");
    assert_eq!(run(&mut engine, ""), Err(Error::Fault("it has ended".into())));
    assert_eq!(run(&mut boxed(Vec::new()), "x = 1"), Ok(Outcome::Loaded));
    outcome
}

#[test]
fn a_wrong_function_pointer_ends_only_the_engine() {
    let outcome = breaks(Guest::empty_table);
    assert!(matches!(&outcome, Err(Error::Fault(text)) if text.contains("call_indirect")), "{outcome:?}");
}

#[test]
fn a_write_over_its_own_memory_ends_only_the_engine() {
    let outcome = breaks(|guest| guest.entered().write(guest.host(), 1024, 2 << 20, |memory| memory.fill(0xa5)).unwrap());
    assert!(matches!(&outcome, Err(Error::Fault(_) | Error::Memory | Error::Stack)), "{outcome:?}");
}

#[test]
fn a_panic_inside_the_engine_ends_only_the_engine() {
    let guest = start(Host::new(Vec::new(), Services::default(), LIMITS.values, None)).unwrap();
    assert!(guest.entered().call(guest.host(), 99, 0).is_err());
    // It said how much it wants to write, and then had less space.
    let guest = start(Host::new(Vec::new(), Services::default(), LIMITS.values, None)).unwrap();
    let start = guest.entered().alloc(guest.host(), 16).unwrap();
    assert!(guest.entered().write(guest.host(), start, 16, |space| space.fill(0xff)).is_some());
    assert!(guest.entered().call(guest.host(), operation::OPEN, 16).is_err());
}

#[test]
fn nobody_reads_or_writes_outside_the_memory_of_an_engine() {
    let engine = boxed(Vec::new());
    let guest = engine.guest.as_ref().unwrap();
    let bytes = guest.entered().read(guest.host(), |memory| memory.len()) as u32;
    assert!(guest.entered().write(guest.host(), bytes - 1, 1, |_| ()).is_some());
    for (start, count) in [(bytes, 1), (bytes - 1, 2), (1, bytes), (u32::MAX, u32::MAX), (u32::MAX, 1), (0, u32::MAX)] {
        assert!(guest.entered().write(guest.host(), start, count, |_| ()).is_none(), "{count} bytes at {start}");
    }
    assert!(guest.time_at(bytes - 8));
    for start in [bytes - 7, bytes, u32::MAX] { assert!(!guest.time_at(start), "the time at {start}"); }
}

/// Asks the app as a guest does that has lost its mind: with any bytes, any addresses and any function.
fn asked(functions: Vec<(&'static str, Function)>, id: u32, message: &[u8], place: Option<(u32, u32)>, out: Option<(u32, u32)>) -> (Option<u32>, Option<End>) {
    let engine = boxed(functions);
    let guest = engine.guest.as_ref().unwrap();
    let host = guest.host();
    let start = guest.entered().alloc(host, 8192).unwrap();
    guest.entered().write(host, start, message.len() as u32, |space| space.copy_from_slice(message)).unwrap();
    let answer = host.serve(id, place.unwrap_or((start, message.len() as u32)), out.unwrap_or((start + 4096, 4096)));
    let end = host.end.borrow().clone();
    (answer, end)
}

#[test]
fn a_question_that_no_engine_asks_ends_the_guest() {
    let called = Rc::new(Cell::new(0));
    let functions = || {
        let count = |answer: Interaction| { let called = called.clone(); move || { called.set(called.get() + 1); answer.clone() } };
        let (a, b) = (count(Interaction::Done), count(Interaction::Done));
        vec![("scalars", { Function::scalars(move |_| { a(); Ok(ScalarReturn::NoValues.into()) }) }),
            ("dialog", Function::interaction(false, 2, true, |key| *key == GateArgument::Number(1.0), move |_, _| b()))]
    };
    let none = [0; 4];
    let wrong = (None, Some(End::Malformed));
    assert_eq!(asked(functions(), 0, &none, None, None).1, None);
    // Numbers of no function, and messages that are none.
    for id in [2, 1000, question::WAIT - 1] { assert_eq!(asked(functions(), id, &none, None, None), wrong, "{id}"); }
    for message in [&[][..], &[1, 0, 0], &[1, 0, 0, 0], &[255; 64], &[1, 0, 0, 0, 9], &[0, 0, 0, 0, 0]] { assert_eq!(asked(functions(), 0, message, None, None), wrong, "{message:?}"); }
    for message in [&[][..], &[0], &[1, 0], &[1, 1, 0, 0, 0, 0, 0, 0, 0, 0], &[2, 1]] { assert_eq!(asked(functions(), question::WAIT, message, None, None), wrong, "{message:?}"); }
    assert_eq!(asked(functions(), question::DATE, &[7], None, None), wrong);
    // Positions outside the memory.
    for place in [(u32::MAX, 1), (0, u32::MAX), (1 << 31, 4)] {
        assert_eq!(asked(functions(), 0, &none, Some(place), None), wrong, "{place:?}");
        assert_eq!(asked(functions(), 0, &none, None, Some(place)), wrong, "{place:?}");
    }
    assert_eq!(called.replace(0), 4, "the first one, and the answers that had no place");
    // A wait for a timer that the app never started.
    assert_eq!(asked(functions(), question::WAIT, &[0, 1, 0, 0, 0, 0, 0, 0, 0, 0], None, None), wrong);
    let key = [3, 0, 0, 0, 0, 0, 0, 0xf0, 0x3f];
    let message = |whole: u8, count: u8, rest: &[u8]| [&[whole, count, 0, 0, 0][..], &key, rest].concat();
    // The key is asked for again with the whole call, whatever the guest asked before.
    let (answer, end) = asked(functions(), 1, &message(1, 2, &[0, 0]), None, None);
    assert_eq!((answer, end, called.replace(0)), (Some(1), None, 1));
    let (answer, end) = asked(functions(), 1, &[1, 2, 0, 0, 0, 0, 0, 0], None, None);
    assert_eq!((answer, end, called.get()), (Some(1), None, 0));
}

#[test]
fn what_a_guest_sends_is_admitted_before_it_is_copied() {
    // 1,000 times the same long text of the guest: a small message, and much memory of the app.
    let mut message = 1000_u32.to_le_bytes().to_vec();
    for _ in 0..1000 { message.push(4); message.extend((MIB as u32 | 1 << 31).to_le_bytes()); message.extend(0_u32.to_le_bytes()); }
    let asked_for = Rc::new(Cell::new(0));
    let own = asked_for.clone();
    let services = Services { reserve: Box::new(move |bytes| { own.set(own.get() + bytes); if own.get() > 8 * MIB { Err("quota".into()) } else { Ok(Box::new(())) } }), ..Services::default() };
    let count = message.len() as u32;
    let engine = |setup: Setup<'_>| {
        let engine = Opened::new(Setup { functions: vec![("take", Function::scalars(|_| panic!("the call came through")))], ..setup }).unwrap();
        let guest = engine.guest.as_ref().unwrap();
        // The first bytes of its memory are no text, so the guest gets one.
        guest.entered().write(guest.host(), 0, MIB as u32, |memory| memory.fill(b'a')).unwrap();
        let start = guest.entered().read(guest.host(), |memory| memory.len()) as u32 - count - 64;
        guest.entered().write(guest.host(), start, count, |space| space.copy_from_slice(&message)).unwrap();
        let length = guest.host().serve(0, (start, count), (start + count, 64));
        (engine, start, length)
    };
    let (refused, start, length) = engine(Setup { services, ..setup(Vec::new()) });
    assert!(asked_for.get() < 10 * MIB, "{}", asked_for.get());
    let guest = refused.guest.as_ref().unwrap();
    let refusal = guest.entered().read(guest.host(), |memory| Reader::whole(&memory[(start + count) as usize..][..length.unwrap() as usize]).finish(wire::scalar_return));
    assert_eq!(refusal, Ok(Ok(ScalarReturn::Unsupported("quota".into()))));
    // No engine takes more from a script than its limit, even where the app would admit it.
    let limits = Limits { values: ValueLimits { utf8_bytes: 8 * MIB, ..LIMITS.values }, ..LIMITS };
    let (ended, _, length) = engine(Setup { limits, ..setup(Vec::new()) });
    assert_eq!((length, ended.guest.as_ref().unwrap().host().end.borrow().clone()), (None, Some(End::Malformed)));
}

#[test]
fn a_long_answer_waits_for_a_space_of_its_length() {
    let functions = || vec![("long", Function::scalars(|_| Ok(ScalarReturn::One(Scalar::String("x".repeat(100))).into())))];
    for (ask, wrong) in [(true, 0), (true, -1), (true, 1), (false, 0)] {
        let engine = boxed(functions());
        let guest = engine.guest.as_ref().unwrap();
        let host = guest.host();
        let start = guest.entered().alloc(host, 4096).unwrap();
        guest.entered().write(host, start, 4, |space| space.fill(0)).unwrap();
        let length = if ask { host.serve(0, (start, 4), (start, 8)).unwrap() } else { 8 };
        let right = ask && wrong == 0;
        assert_eq!(host.take(start, length.saturating_add_signed(wrong)), right);
        assert_eq!(host.end.borrow().clone(), if right { None } else { Some(End::Malformed) });
        // The app has given the answer away.
        assert!(!host.take(start, length));
    }
}

#[test]
fn a_panic_of_the_app_is_told_apart_from_a_fault_of_the_engine() {
    let scalars = run(&mut boxed(vec![("f", Function::scalars(|_| panic!()))]), "pcall(f)");
    // The chat is read while the guest stands in the question and in the work on its rows.
    let rows = run(&mut boxed(vec![("f", Function::history(HistoryReader::Full, |_, sink| {
        sink.emit(HistoryEvent::Array(1));
        sink.text("[]");
        panic!()
    }))]), "pcall(f)");
    let wait = Opened::new(Setup { services: Services { wait: Box::new(|_| panic!()), ..Services::default() },
        ..setup(vec![("sleep", Function::timer(|_| TimerCall::Start(Duration::ZERO)))]) }).unwrap().run(Call::Source("sleep():await()"), LONG, &Cancellation::default());
    assert_eq!([scalars, rows, wait], [Err(Error::Panic), Err(Error::Panic), Err(Error::Panic)]);
}

#[test]
fn an_engine_works_inside_a_function_of_another() {
    let inner = RefCell::new(boxed(Vec::new()));
    let mut outer = boxed(vec![("other", Function::scalars(move |arguments| {
        let Some(Scalar::String(source)) = arguments.first() else { return Ok(ScalarReturn::NoValues.into()) };
        Ok(ScalarReturn::One(Scalar::String(format!("{:?}", run(&mut inner.borrow_mut(), source)))).into())
    })), ("fail", Function::scalars(|_| Err("an error".into())))]);
    // The inner engine throws, breaks and is gone. The outer one still catches its own errors and runs on.
    let source = r#"
        assert(other("x = 1") == "Ok(Loaded)")
        assert(other("error('no')"):find("^Ok%(Failed"))
        local depth = 0
        local function deep() depth = depth + 1 return deep() + 1 end
        assert(not pcall(deep))
        assert(other("local function f() return pcall(f) end f() x = 2") == "Ok(Loaded)")
        local ok, message = pcall(fail)
        assert(not ok and tostring(message):find("an error"))
    "#;
    assert_eq!(run(&mut outer, source), Ok(Outcome::Loaded));
}

#[test]
fn a_full_account_is_an_error_of_the_script() {
    let account = Account::new(24 * MIB);
    let mut engine = Opened::new(Setup { memory: Some(account.clone()), ..setup(Vec::new()) }).unwrap();
    let whole = engine.guest.as_ref().unwrap().entered().read(engine.guest.as_ref().unwrap().host(), |memory| memory.len());
    assert_eq!(account.used(), whole, "the box counts as a whole");
    let outcome = run(&mut engine, "list = {} for i = 1, 1e9 do list[i] = ('x'):rep(1000) .. i end");
    assert_eq!(outcome, Ok(Outcome::Stopped(MEMORY_LABEL.into())));
    assert!(account.most.load(SeqCst) > 20 * MIB);
    assert_eq!(account.used(), 0);
    // Not even the first page.
    account.limit.store(MIB, SeqCst);
    assert_eq!(Opened::new(Setup { memory: Some(account.clone()), ..setup(Vec::new()) }).err(), Some(Error::Memory));
    assert_eq!(account.used(), 0);
}

#[test]
fn a_script_that_catches_its_memory_error_goes_on() {
    let account = Account::new(48 * MIB);
    let mut engine = Opened::new(Setup { memory: Some(account.clone()), ..setup(Vec::new()) }).unwrap();
    let source = "local ok = pcall(function() return ('x'):rep(60 * 1024 * 1024) end) assert(not ok) after = #(('y'):rep(1024 * 1024))";
    let outcome = run(&mut engine, source);
    assert!(matches!(outcome, Ok(Outcome::Loaded)) || outcome == Ok(Outcome::Stopped(MEMORY_LABEL.into())), "{outcome:?}");
}

/// The memory leaves its reservation twice, and the compiled code has to follow it.
#[test]
fn memory_moves_while_a_script_runs() {
    let limits = Limits { memory_bytes: 256 * MIB, ..LIMITS };
    // It grows in the calls of a script, in a function of the app, and in a call that ends by an error.
    for source in ["local keep, sum = {}, 0 for i = 1, 20 do keep[i] = ('x'):rep(8 << 20) .. i end for i = 1, 20 do sum = sum + tonumber(keep[i]:sub((8 << 20) + 1)) end note(sum)",
        "note(long() == ('x'):rep(40 << 20) and 210)",
        "local keep = {} pcall(function() for i = 1, 6 do keep[i] = ('x'):rep(8 << 20) end error('x') end) note(#keep * 35)"] {
        let (note, seen) = noting();
        let long = Function::scalars(|_| Ok(ScalarReturn::One(Scalar::String("x".repeat(40 * MIB))).into()));
        let mut engine = Opened::new(Setup { limits, ..setup(vec![("note", note), ("long", long)]) }).unwrap();
        assert_eq!(run(&mut engine, source), Ok(Outcome::Loaded), "{source}");
        assert_eq!(*seen.borrow(), [Scalar::Number(210.0)], "{source}");
    }
}

/// Keeps a part of a large text, and garbage of several sizes that only a collection finds.
const LARGE: &str = "function large(count)
    local parts = {}
    for i = 1, tonumber(count) do parts[i] = ('a row of the chat. '):rep(50) .. i end
    local text = table.concat(parts, ',')
    kept = { first = parts[1], last = parts[#parts], sum = 0 }
    for part in text:gmatch('(%d+),') do kept.sum = kept.sum + part end
    return #text .. ' ' .. kept.sum
end
function look() return kept.first:sub(-3) .. ' ' .. kept.last:sub(-5) .. ' ' .. kept.sum end";

fn called(engine: &mut Opened, name: &str, arguments: &[&str]) -> Result<Outcome, Error> {
    let arguments: Vec<_> = arguments.iter().map(|text| units(text)).collect();
    engine.run(Call::Handler { name: &units(name), arguments: &arguments.iter().map(|units| &units[..]).collect::<Vec<_>>() }, LONG, &Cancellation::default())
}
fn said(text: &str) -> Result<Outcome, Error> { Ok(Outcome::Handler(Scalar::String(text.into()))) }

#[test]
fn an_idle_engine_gives_back_what_it_does_not_use() {
    let account = Account::new(usize::MAX);
    let mut engine = Opened::new(Setup { memory: Some(account.clone()), ..setup(Vec::new()) }).unwrap();
    assert_eq!(run(&mut engine, LARGE), Ok(Outcome::Loaded));
    let fresh = account.used();
    let mut idle = Vec::new();
    // What a run needs depends on where the collector stands. The first run needs 19 to 27 MiB, so it shows that naming what
    // is free takes no memory of its own, which would be about 50 more.
    for (count, needed) in [("6000", 10..50), ("20000", 36..200), ("15000", 36..200), ("20000", 36..200)] {
        account.most.store(0, SeqCst);
        let first = called(&mut engine, "large", &[count]);
        assert_eq!(first, called(&mut boxed_with(LARGE), "large", &[count]));
        let most = account.most.load(SeqCst) / MIB;
        assert!(needed.contains(&most), "{most} MiB for {count}");
        idle.push(account.used());
        // A small run finds its space without what is away.
        let last = format!(" {count}");
        assert_eq!(called(&mut engine, "look", &[]), said(&format!(". 1 {} {}", &last[last.len() - 5..], (1..count.parse::<u64>().unwrap()).sum::<u64>())));
        assert_eq!(account.used(), *idle.last().unwrap());
    }
    assert!(idle.iter().all(|used| *used < fresh + 2 * MIB), "{fresh} bytes, and then {idle:?}");

    // The app has no memory for the areas any more: an error of the script, and the engine stays.
    account.limit.store(account.used() + 8 * MIB, SeqCst);
    assert_eq!(called(&mut engine, "large", &["20000"]), Ok(Outcome::Stopped(MEMORY_LABEL.into())));
    drop(engine);
    assert_eq!(account.used(), 0);
}

#[test]
fn the_end_of_the_objects_of_a_script_does_not_change_its_run() {
    for (end, spent) in [("error('no')", false), ("ended = true", false), ("while true do end", true), ("cancel() while true do end", true)] {
        let account = Account::new(usize::MAX);
        let (cancellation, cancelled) = (Cancellation::default(), Rc::new(Cell::new(None)));
        let (own, at) = (cancellation.clone(), cancelled.clone());
        let cancel = Function::scalars(move |_| { own.cancel(); at.set(Some(Instant::now())); Ok(ScalarReturn::NoValues.into()) });
        let mut engine = Opened::new(Setup { memory: Some(account.clone()), ..setup(vec![("cancel", cancel)]) }).unwrap();
        assert_eq!(run(&mut engine, LARGE), Ok(Outcome::Loaded));
        let fresh = account.used();
        let source = format!("local object = setmetatable({{('x'):rep(12 << 20)}}, {{__gc = function() {end} end}}) large('9000') assert(object)");
        assert_eq!(engine.run(Call::Source(&source), LONG, &cancellation), Ok(Outcome::Loaded), "{end}");
        // The app waits for the answer meanwhile.
        if let Some(at) = cancelled.get() { assert!(at.elapsed() < RESTING / 2, "{:?}", at.elapsed()); }
        // What such an object holds is free too, which takes a second collection.
        assert!(account.used() < fresh + 2 * MIB, "{} bytes, and {fresh} before", account.used());
        assert_eq!(engine.spent(), spent, "{end}");
        if !spent { assert_eq!(run(&mut engine, "assert(kept)"), Ok(Outcome::Loaded), "{end}"); }
        drop(engine);
        assert_eq!(account.used(), 0);
    }
}

#[test]
fn only_an_area_of_its_own_can_be_put_aside() {
    let account = Account::new(usize::MAX);
    let asked = Function::scalars(|_| panic!("a guest that rests asks nothing"));
    let engine = Opened::new(Setup { memory: Some(account.clone()), ..setup(vec![("ask", asked)]) }).unwrap();
    let guest = engine.guest.as_ref().unwrap();
    let (host, whole) = (guest.host(), account.used());
    let bytes = whole as u32;
    let area = guest.entered().alloc(host, 1 << 20).unwrap();
    let refused = |host: &Host| host.end.take() == Some(End::Malformed);
    assert!(host.aside(area, 1 << 20, false).is_none() && refused(host), "outside a rest");
    host.resting.set(true);
    guest.entered().write(host, area, 4, |space| space.fill(0)).unwrap();
    assert!(host.serve(0, (area, 4), (area + 64, 64)).is_none() && refused(host), "a question in a rest");
    assert!(guest.entered().write(host, area, 1 << 20, |space| space.fill(0xa5)).is_some());
    let before = account.used();
    assert_eq!(host.aside(area, 1 << 20, false), Some(true));
    let away = before - account.used();
    assert!(away <= 1 << 20 && away >= (1 << 20) - (32 << 10), "{away} bytes");
    assert_eq!(host.held(), account.used());
    // Windows may leave them as they were.
    #[cfg(unix)]
    assert!(guest.entered().write(host, area + (16 << 10), (1 << 20) - (32 << 10), |space| space.iter().all(|byte| *byte == 0)).unwrap());
    host.resting.set(false);
    assert!(!host.admit(1), "the memory grows while a part of it is away");
    host.resting.set(true);
    for (start, count, back) in [(area, 1, false), (area + (1 << 19), 1 << 20, false), (area - 1, 2, false), (area + 1, 0, true), (0, 0, false),
        (u32::MAX, 2, false), (bytes, 2 << 20, false), (area + (1 << 20), u32::MAX - area - (1 << 20), false)] {
        assert!(host.aside(start, count, back).is_none() && refused(host), "{count} bytes at {start}");
    }
    host.resting.set(false);
    account.limit.store(account.used(), SeqCst);
    assert_eq!(host.aside(area, 0, true), Some(false));
    account.limit.store(usize::MAX, SeqCst);
    assert_eq!(host.aside(area, 0, true), Some(true));
    assert_eq!(account.used(), before);
    assert!(host.admit(1));
    host.refund(1, true);
}

#[test]
fn many_engines_work_at_once() {
    const ENGINES: usize = 40;
    let (account, all) = (Account::new(usize::MAX), Arc::new(Barrier::new(ENGINES)));
    let threads: Vec<_> = (0..ENGINES).map(|index| {
        let (account, all) = (account.clone(), all.clone());
        std::thread::spawn(move || {
            let (note, seen) = noting();
            let mut engine = Opened::new(Setup { memory: Some(account), ..setup(vec![("note", note)]) }).unwrap();
            all.wait();
            // Each throws, collects and grows while the others do.
            let source = format!("local sum = 0 for i = 1, 2000 do local ok, v = pcall(error, i) sum = sum + v + #tostring({{}}) * 0 end note(sum + {index})");
            assert_eq!(run(&mut engine, &source), Ok(Outcome::Loaded));
            all.wait();
            let value = seen.borrow().clone();
            value
        })
    }).collect();
    for (index, thread) in threads.into_iter().enumerate() { assert_eq!(thread.join().unwrap(), [Scalar::Number(2_001_000.0 + index as f64)]); }
    assert_eq!(account.used(), 0);
}

#[test]
fn recursion_ends_at_the_limit_of_lua_or_of_the_stack() {
    // A Lua thread of the app, and the smaller one that checks a syntax.
    for stack in [8 * MIB, 2 * MIB] {
        std::thread::Builder::new().stack_size(stack).spawn(|| {
            let mut engine = boxed(Vec::new());
            let sources = ["local function f() return f() + 1 end assert(not pcall(f))",
                "local function f() return (('x'):gsub('x', f)) end assert(not pcall(f))",
                "local t = setmetatable({}, {}) getmetatable(t).__index = function(t, k) return t[k .. 'x'] end assert(not pcall(function() return t.x end))",
                "local function f() return coroutine.wrap(f)() end assert(not pcall(f))",
                "assert(not load('return ' .. ('('):rep(1e5)))"];
            for source in sources { assert_eq!(run(&mut engine, source), Ok(Outcome::Loaded), "{source}"); }
        }).unwrap().join().unwrap();
    }
    // Without space for that the engine ends, and not the app. How much it needs depends on the compiler, so this begins a
    // little above the part that is for the app.
    std::thread::Builder::new().stack_size(8 * MIB).spawn(|| {
        let mut engine = boxed(Vec::new());
        deep(raw::end_of_stack() + 2 * MIB + (96 << 10), &mut || {
            assert_eq!(run(&mut engine, "x = 1"), Ok(Outcome::Loaded));
            assert_eq!(run(&mut engine, "local function f() return (('x'):gsub('x', f)) end f()"), Err(Error::Stack));
        });
    }).unwrap().join().unwrap();
}

/// Works where the stack of this thread has come down to an address.
#[inline(never)]
fn deep(low: usize, work: &mut dyn FnMut()) {
    let frame = std::hint::black_box([0_u8; 1024]);
    if frame.as_ptr() as usize > low { deep(low, work) } else { work() }
    std::hint::black_box(&frame);
}

/// A guest may go as deep as it can and then call the app, which needs stack for itself there.
#[test]
fn a_function_of_the_app_has_its_stack_wherever_it_is_called() {
    // Each engine nests calls, and lets a function of the app open the next one, until a stack is full.
    fn nest(least: &Rc<Cell<usize>>, full: &Rc<Cell<bool>>) -> Result<Outcome, Error> {
        let here = 0_u8;
        least.set(least.get().min(std::ptr::from_ref(&here).addr()));
        let (own, seen) = (least.clone(), full.clone());
        let deeper = Function::scalars(move |_| {
            let end = nest(&own, &seen);
            assert!(matches!(end, Ok(Outcome::Loaded) | Err(Error::Stack)), "{end:?}");
            seen.set(seen.get() || end.is_err());
            Ok(ScalarReturn::NoValues.into())
        });
        run(&mut Opened::new(setup(vec![("deeper", deeper)]))?,
            "local function nest(level) if level == 0 then deeper() else ('x'):gsub('x', function() nest(level - 1) end) end end nest(60)")
    }
    for (stack, kept) in [(8 * MIB, 2 * MIB), (2 * MIB, MIB / 2)] {
        std::thread::Builder::new().stack_size(stack).spawn(move || {
            let top = 0_u8;
            let (least, full) = (Rc::new(Cell::new(usize::MAX)), Rc::new(Cell::new(false)));
            assert_eq!(nest(&least, &full), Ok(Outcome::Loaded));
            assert!(full.get());
            let (top, end) = (std::ptr::from_ref(&top).addr(), raw::end_of_stack());
            assert!(top - end > stack - (64 << 10));
            let left = least.get() - end;
            println!("{} KiB left of {} KiB", left >> 10, (top - end) >> 10);
            assert!(left > kept - (64 << 10), "{left} bytes of {stack}");
        }).unwrap().join().unwrap();
    }
}

#[test]
fn the_time_and_the_app_end_a_script() {
    for source in ["while true do end", "while true do pcall(error) end", "local function f() return f() end f()", "('a'):rep(3e4):find(('.-'):rep(20) .. 'b')",
        "while true do pcall(string.rep, 'x', 1e6) end"] {
        let started = Instant::now();
        let outcome = boxed(Vec::new()).run(Call::Source(source), Duration::from_millis(50), &Cancellation::default());
        assert_eq!(outcome, Ok(Outcome::Terminal(Terminal::Deadline)), "{source}");
        assert!(started.elapsed() < Duration::from_secs(20), "{source}");
    }
    let (entered, cancellation) = (Arc::new(Barrier::new(2)), Cancellation::default());
    let other = std::thread::spawn({ let (entered, cancellation) = (entered.clone(), cancellation.clone()); move || { entered.wait(); cancellation.cancel(); } });
    let mut engine = boxed(vec![("enter", Function::scalars(move |_| { entered.wait(); Ok(ScalarReturn::NoValues.into()) }))]);
    assert_eq!(engine.run(Call::Source("enter() while true do pcall(error) end"), LONG, &cancellation), Ok(Outcome::Terminal(Terminal::Cancelled)));
    other.join().unwrap();
}

#[test]
fn a_guest_that_never_sees_its_time_pass_is_stopped_from_outside() {
    let mut engine = boxed(Vec::new());
    engine.guest.as_ref().unwrap().host().still.set(true);
    let started = Instant::now();
    assert_eq!(engine.run(Call::Source("while true do end"), Duration::from_millis(10), &Cancellation::default()), Ok(Outcome::Terminal(Terminal::Deadline)));
    assert!(started.elapsed() >= MARGIN);
    assert!(engine.guest.is_none());
}

/// The flag would end the next run, so there is none in this engine.
#[test]
fn a_run_that_ends_well_after_its_time_is_the_last_one() {
    struct Nobody;
    impl watch::Stop for Nobody { fn stop(&self) {} }
    const TIME: Duration = Duration::from_millis(300);
    for late in [false, true] {
        // The app takes its time for the memory of a long answer, when the guest has already given it.
        let (answered, patience) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(false)));
        let (own, patient) = (answered.clone(), patience.clone());
        let reserve = move |_| {
            own.set(true);
            if patient.get() {
                let last = Watched::new(Box::new(Nobody), Instant::now() + TIME + MARGIN).unwrap();
                while !last.late() { std::thread::yield_now(); }
            }
            Ok(Box::new(()) as Lease)
        };
        let mut engine = Opened::new(Setup { services: Services { reserve: Box::new(reserve), ..Services::default() }, ..setup(Vec::new()) }).unwrap();
        assert_eq!(run(&mut engine, "function long() return ('x'):rep(200000) end"), Ok(Outcome::Loaded));
        answered.set(false);
        patience.set(late);
        let outcome = engine.run(Call::Handler { name: &units("long"), arguments: &[] }, TIME, &Cancellation::default());
        assert!(outcome == said(&"x".repeat(200000)) && answered.get());
        assert_eq!(engine.spent(), late);
        if !late { assert_eq!(run(&mut engine, "assert(long)"), Ok(Outcome::Loaded)); }
    }
}

thread_local! { static GROWS: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) }; }
/// The account of a guest that does something else when it should only take memory.
struct Distracted;
impl MemoryBudget for Distracted {
    fn try_reserve(&self, _: usize) -> bool {
        GROWS.with_borrow(|act| if let Some(act) = act { act() });
        true
    }
    fn release(&self, _: usize) {}
}

/// The app has its state in use while it gives out rows, and no engine may ask for it then.
#[test]
fn a_guest_that_asks_while_it_gets_the_rows_ends() {
    let mut moments = 0;
    for moment in 0.. {
        let (state, reading, seen) = (Rc::new(RefCell::new(0)), Rc::new(Cell::new(false)), Rc::new(Cell::new(0)));
        // Longer than what the guest has free, so its memory grows for the space as well as for the rows.
        let (used, gives, text) = (state.clone(), reading.clone(), "x".repeat(4 * MIB));
        let rows = Function::history(HistoryReader::Full, move |_, sink| {
            let _used = used.borrow();
            gives.set(true);
            let mut go = sink.emit(HistoryEvent::Array(3));
            for _ in 0..3 { go = go && sink.emit(HistoryEvent::Text(&text)); }
            go = go && sink.emit(HistoryEvent::End);
            gives.set(false);
            if go { Ok(HistoryReturn::Written) } else { Err("stopped".into()) }
        });
        let other = Function::scalars(move |_| { *state.borrow_mut() += 1; Ok(ScalarReturn::NoValues.into()) });
        let mut engine = Opened::new(Setup { memory: Some(Arc::new(Distracted)), ..setup(vec![("other", other), ("getFullChatMain", rows)]) }).unwrap();
        let host = std::ptr::from_ref(engine.guest.as_ref().unwrap().host());
        let count = seen.clone();
        GROWS.set(Some(Box::new(move || {
            if !reading.get() { return; }
            if count.replace(count.get() + 1) != moment { return; }
            // The engine is in a run, and the host lives as long as it.
            let host = unsafe { &*host };
            host.guest.get().unwrap().write(host, 1024, 4, |space| space.fill(0)).unwrap();
            assert_eq!(host.serve(0, (1024, 4), (1032, 64)), None);
        })));
        let outcome = run(&mut engine, "__fullValues()");
        GROWS.set(None);
        if seen.get() <= moment { assert_eq!(outcome, Ok(Outcome::Loaded)); break; }
        assert_eq!(outcome, Err(Error::Fault("it sent what cannot be read".into())), "{moment}");
        moments += 1;
    }
    assert!(moments > 1, "{moments}");
}

#[test]
fn a_wait_ends_with_the_last_timer_or_answer_of_the_app() {
    let (asked_for, reply) = (Rc::new(Cell::new(None)), Rc::new(RefCell::new(InteractionReply::Timer)));
    let (own, answer) = (asked_for.clone(), reply.clone());
    let services = Services { wait: Box::new(move |wait| { own.set(Some(wait)); answer.borrow().clone() }), ..Services::default() };
    let engine = Opened::new(Setup { services, ..setup(vec![("sleep", Function::timer(|_| TimerCall::Start(Duration::from_secs(5)))),
        ("dialog", Function::interaction(false, 1, false, |_| true, |_, _| Interaction::Pending(7)))]) }).unwrap();
    let guest = engine.guest.as_ref().unwrap();
    let (host, start) = (guest.host(), guest.entered().alloc(guest.host(), 64).unwrap());
    let ask = |id: u32, message: &[u8]| {
        guest.entered().write(host, start, message.len() as u32, |space| space.copy_from_slice(message)).unwrap();
        host.serve(id, (start, message.len() as u32), (start + 32, 32))
    };
    let before = Instant::now();
    assert!(ask(0, &[0; 4]).is_some());
    assert!(ask(1, &[1, 1, 0, 0, 0, 0, 0]).is_some());
    // For ever, as far as the guest is asked.
    for interaction in [0, 1] {
        assert!(ask(question::WAIT, &[&[interaction, 1][..], &i64::MAX.to_le_bytes()].concat()).is_some());
        let (Some(Wait::Timer(due)) | Some(Wait::Interaction(Some(due)))) = asked_for.take() else { panic!("no time") };
        assert!(due >= before + Duration::from_secs(5) && due <= Instant::now() + Duration::from_secs(5));
    }
    // Once the app has answered, nothing is left to wait for.
    *reply.borrow_mut() = InteractionReply::Boolean(7, true);
    assert!(ask(question::WAIT, &[1, 0]).is_some());
    assert_eq!(asked_for.take(), Some(Wait::Interaction(None)));
    assert!(ask(question::WAIT, &[1, 0]).is_none());
    assert_eq!((asked_for.take(), host.end.borrow().clone()), (None, Some(End::Malformed)));
}

#[test]
fn a_long_chat_crosses_in_pieces() {
    const ROWS: usize = 3000;
    let reader = Function::history(HistoryReader::Full, |_, sink| {
        if !sink.direct() { return if sink.text(&format!("[{}]", "1,".repeat(MIB) + "2")) { Ok(HistoryReturn::Written) } else { Err("stopped".into()) }; }
        let mut go = sink.emit(HistoryEvent::Array(ROWS));
        for row in 0..ROWS {
            // One row is larger than a piece.
            let text = format!("{row}").repeat(if row == 7 { MIB } else { 100 });
            for event in [HistoryEvent::Object, HistoryEvent::Key("data"), HistoryEvent::Text(&text), HistoryEvent::End] { go = go && sink.emit(event); }
        }
        if go && sink.emit(HistoryEvent::End) { Ok(HistoryReturn::Written) } else { Err("stopped".into()) }
    });
    let (note, seen) = noting();
    let mut engine = boxed(vec![("getFullChatMain", reader), ("note", note)]);
    let source = "local text = getFullChatMain() note(#text, text:sub(-3)) local rows = __fullValues() note(#rows, #rows[8].data, rows[3000].data:sub(1, 4))";
    assert_eq!(run(&mut engine, source), Ok(Outcome::Loaded));
    assert_eq!(*seen.borrow(), [Scalar::Number((2 * MIB + 3) as f64), Scalar::String(",2]".into()), Scalar::Number(ROWS as f64), Scalar::Number(MIB as f64),
        Scalar::String("2999".into())]);
}

#[test]
fn a_chat_that_is_read_stops_with_its_script() {
    for (direct, end) in [(false, Terminal::Cancelled), (true, Terminal::Cancelled), (false, Terminal::Deadline), (true, Terminal::Deadline)] {
        let cancellation = Cancellation::default();
        let (own, rows) = (cancellation.clone(), Rc::new(Cell::new(0)));
        let (count, begun) = (rows.clone(), Instant::now());
        let most = Duration::from_secs(10);
        let reader = Function::history(HistoryReader::Full, move |_, sink| {
            sink.emit(HistoryEvent::Array(0));
            if end == Terminal::Cancelled { own.cancel(); }
            let event = if end == Terminal::Cancelled { HistoryEvent::Text("a row of the chat") } else { HistoryEvent::Checkpoint };
            while sink.emit(event) && begun.elapsed() < most { count.set(count.get() + 1); }
            Ok(HistoryReturn::Written)
        });
        let mut engine = boxed(vec![("getFullChatMain", reader)]);
        let source = if direct { "__fullValues()" } else { "getFullChatMain()" };
        let time = if end == Terminal::Deadline { Duration::from_millis(50) } else { LONG };
        assert_eq!(engine.run(Call::Source(source), time, &cancellation), Ok(Outcome::Terminal(end)));
        assert!(begun.elapsed() < most && (end == Terminal::Deadline || rows.get() < 100_000), "{} rows, {:?}", rows.get(), begun.elapsed());
    }
}

#[test]
fn the_clock_of_lua_began_with_the_first_engine() {
    let first = host::start();
    std::thread::sleep(Duration::from_millis(20));
    let (note, seen) = noting();
    run(&mut boxed(vec![("note", note)]), "note(os.clock())").unwrap();
    let [Scalar::Number(seconds)] = seen.borrow()[..] else { panic!("no number") };
    assert!(seconds >= 0.02 && seconds <= first.elapsed().as_secs_f64(), "{seconds}");
}

#[test]
fn each_engine_has_random_numbers_of_its_own() {
    let first = || {
        let (note, seen) = noting();
        run(&mut boxed(vec![("note", note)]), "note(math.random(1 << 50))").unwrap();
        let value = seen.borrow().clone();
        value
    };
    assert_ne!(first(), first());
}

#[test]
fn the_compiler_answers_without_an_engine() {
    assert_eq!(BOX.check_syntax(b"while true do end"), Ok(None));
    assert_eq!(BOX.check_syntax(b"\nx = = 1"), Ok(Some(br#"[string "..."]:2: unexpected symbol near '='"#.to_vec())));
}

#[test]
fn a_look_at_the_syntax_has_an_end() {
    // Each label is compared with all before it.
    let labels = (0..32_000).map(|label| format!("::l{label}:: do end ")).collect::<String>();
    let slow = format!("function f() {labels} end ").repeat(40);
    assert_eq!(check(slow.as_bytes(), CHECK, Duration::ZERO), Err(Error::Fault("it did not come to an end".into())));
    let large = "x = 1 ".repeat(MIB);
    assert_eq!(check(large.as_bytes(), 64 * MIB, SETUP), Ok(None));
    for memory in [8 * MIB, 16 * MIB] { assert_eq!(check(large.as_bytes(), memory, SETUP), Err(Error::Memory)); }
}

#[test]
fn calls_and_answers_of_every_size_keep_their_text() {
    let (note, seen) = noting();
    let mut engine = boxed(vec![("note", note), ("same", Function::scalars(|mut arguments| Ok(ScalarReturn::One(arguments.remove(0)).into()))),
        ("values", Function::values(|mut arguments| Ok(VariableReturn::One(arguments.remove(0)))))]);
    assert_eq!(run(&mut engine, "function f(text) local back = values(same(text)) note(back == text, #back) return text end"), Ok(Outcome::Loaded));
    for count in [0, 1, 64, 65, 4095, 4096, 4097, 100_000, 3 * MIB] {
        let text = units(&"가".repeat(count / 3)).into_iter().chain(units(&"b".repeat(count % 3))).collect::<Vec<_>>();
        let expected = String::from_utf16(&text).unwrap();
        let outcome = engine.run(Call::Handler { name: &units("f"), arguments: &[&text] }, LONG, &Cancellation::default());
        assert_eq!(outcome, Ok(Outcome::Handler(Scalar::String(expected))), "{count}");
        assert_eq!(seen.take(), [Scalar::Boolean(true), Scalar::Number(count as f64)]);
    }
}
