//! The same scripts on the engine as the app runs it and on the engine behind the wall, in turns.
use crate::wall::{self, Fault, Wall};
use lua_wall_wire::Outcome;
use risunest_native_lua_experimental::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::Write;
use std::rc::Rc;
use std::time::{Duration, Instant};

const MODULES: [(&str, &str); 1] = [("json", include_str!("../../../../public/lua/json.lua"))];
const SCRIPT: &str = include_str!("../scripts/work.lua");
const LIMITS: Limits = Limits { memory_bytes: 256 << 20, source_bytes: 8 << 20, instructions_per_slice: 1000,
    values: ValueLimits { depth: 128, nodes: 1 << 20, utf8_bytes: 64 << 20 } };
/// An engine hands control back after this many instructions, as in the app.
static SLICE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1000);
fn limits() -> Limits { Limits { instructions_per_slice: SLICE.load(std::sync::atomic::Ordering::Relaxed), ..LIMITS } }
const LONG: Duration = Duration::from_secs(60);
/// Names that only answer that they are not allowed, so an engine has as many host functions as in the app.
const FILLERS: usize = 44;
const STACK: usize = 8 << 20;

/// What stands behind the host functions.
struct Service { variables: RefCell<HashMap<String, String>>, rows: Vec<(bool, String)>, next: Cell<u32>, waiting: RefCell<Vec<u32>> }

impl Service {
    fn new() -> Rc<Self> {
        let rows = (0..249).map(|index| {
            let mut text = format!("row {index} ");
            while text.len() < 2100 { text.push_str("<b>some \"quoted\" text</b>\n\u{ac00}\u{b098}\u{b2e4} "); }
            (index % 2 == 0, text)
        }).collect();
        Rc::new(Self { variables: RefCell::new(HashMap::new()), rows, next: Cell::new(1), waiting: RefCell::new(Vec::new()) })
    }
    fn get(&self, arguments: Vec<Scalar>) -> Result<ScalarReturn, String> {
        let Some(Scalar::String(key)) = arguments.get(1) else { return Ok(ScalarReturn::NoValues) };
        Ok(ScalarReturn::One(Scalar::String(self.variables.borrow().get(key).cloned().unwrap_or_else(|| "null".into()))))
    }
    fn set(&self, mut arguments: Vec<Scalar>) -> Result<ScalarReturn, String> {
        let (Some(Scalar::String(value)), Some(Scalar::String(key))) = (arguments.pop(), arguments.pop()) else { return Ok(ScalarReturn::NoValues) };
        self.variables.borrow_mut().insert(key, value);
        Ok(ScalarReturn::NoValues)
    }
    fn state(&self, arguments: Vec<VariableValue>) -> Result<VariableReturn, String> {
        Ok(arguments.into_iter().next_back().map_or(VariableReturn::NoValues, VariableReturn::One))
    }
    fn history(&self, prepared: PreparedHistory, sink: &mut dyn HistorySink) -> Result<Option<String>, String> {
        let row = |sink: &mut dyn HistorySink, (user, text): &(bool, String)| {
            sink.emit(HistoryEvent::Object);
            sink.emit(HistoryEvent::Key("role"));
            sink.emit(HistoryEvent::Text(if *user { "user" } else { "char" }));
            sink.emit(HistoryEvent::Key("data"));
            sink.emit(HistoryEvent::Text(text));
            sink.emit(HistoryEvent::End)
        };
        if !sink.direct() { return Ok(Some("null".into())); }
        match prepared {
            PreparedHistory::Full => {
                sink.emit(HistoryEvent::Array(self.rows.len()));
                for one in &self.rows { if !row(sink, one) { return Ok(None); } }
                sink.emit(HistoryEvent::End);
            }
            PreparedHistory::One(NumberArgument::Value(index)) if index >= 0.0 && (index as usize) < self.rows.len() => { row(sink, &self.rows[index as usize]); }
            _ => { sink.emit(HistoryEvent::Null); }
        }
        Ok(None)
    }
    fn ask(&self) -> Interaction { let id = self.next.get(); self.next.set(id + 1); self.waiting.borrow_mut().push(id); Interaction::Pending(id) }
    fn answer(&self) -> InteractionReply {
        match self.waiting.borrow_mut().pop() { Some(id) => InteractionReply::Text(id, units("an answer")), None => InteractionReply::Timer }
    }
}

fn units(text: &str) -> Vec<u16> { text.encode_utf16().collect() }
fn date(read: DateRead) -> Option<f64> { Some(match read { DateRead::Now => 1.767e12, DateRead::Offset(_) => 3.24e7, DateRead::Instant(value) => value - 3.24e7 }) }
fn delay(arguments: &[GateArgument]) -> TimerCall { match arguments.last() { Some(GateArgument::Number(value)) => TimerCall::Start(Duration::from_secs_f64(value.max(0.0) / 1000.0)), _ => TimerCall::Refused } }

trait Engine {
    fn load(&mut self, source: &str, duration: Duration, cancellation: Cancellation) -> Result<Outcome, Fault>;
    fn call(&mut self, name: &str, duration: Duration, cancellation: Cancellation) -> Result<Outcome, Fault>;
    fn used(&mut self) -> f64;
    fn held(&self) -> usize { 0 }
}

struct Native(Runtime);

impl Native {
    fn open(service: &Rc<Service>) -> mlua_result::Result<Self> {
        let mut runtime = Runtime::new(limits()).map_err(text)?;
        runtime.install_wasmoon_profile(&MODULES).map_err(text)?;
        runtime.register_dates(date);
        fn fence() -> Result<String, String> { Ok(String::new()) }
        fn lease(_: usize) -> Result<Box<dyn std::any::Any>, String> { Ok(Box::new(())) }
        let own = service.clone();
        runtime.register_values_scalar("getChatVar", move |_, arguments| own.get(arguments)).map_err(text)?;
        let own = service.clone();
        runtime.register_values_scalar("setChatVar", move |_, arguments| own.set(arguments)).map_err(text)?;
        let own = service.clone();
        runtime.register_variable_api("echoState", fence, move |_, arguments| own.state(arguments), lease).map_err(text)?;
        let own = service.clone();
        runtime.register_history_views::<String>(("getFullChatMain", "getFullChat"), HistoryReader::Full, fence, move |prepared, sink| own.history(prepared, sink), lease).map_err(text)?;
        let own = service.clone();
        runtime.register_history_views::<String>(("getChatMain", "getChat"), HistoryReader::One, fence, move |prepared, sink| own.history(prepared, sink), lease).map_err(text)?;
        let own = service.clone();
        runtime.register_interaction("alertInput", true, 2, false, |_| true, move |_, _| own.ask()).map_err(text)?;
        runtime.register_timer("sleep", delay, |due| { std::thread::sleep(due.saturating_duration_since(Instant::now())); Waited::Elapsed }).map_err(text)?;
        runtime.register_async_text("request", 2, |_, _| AsyncText::Resolved(units("{\"status\":200}")), lease).map_err(text)?;
        let own = service.clone();
        runtime.register_interaction_wait(move |_| own.answer()).map_err(text)?;
        for index in 0..FILLERS { runtime.register_gated(&format!("filler{index}"), index % 2 == 0, |_| Gated::Refused).map_err(text)?; }
        runtime.install_history_views().map_err(text)?;
        Ok(Self(runtime))
    }
    fn finish(&mut self) -> Outcome {
        loop {
            return match self.0.step() {
                Step::Suspended => continue,
                Step::ScalarComplete(value) => Outcome::Value(value),
                Step::IgnoredComplete => Outcome::Ignored,
                Step::Failed(error) => Outcome::Failed(error),
                Step::Terminal(reason) => Outcome::Terminal(reason),
                other => Outcome::Failed(format!("unexpected step {other:?}")),
            };
        }
    }
}
mod mlua_result { pub type Result<T> = std::result::Result<T, String>; }
fn text(error: impl std::fmt::Display) -> String { error.to_string() }

impl Engine for Native {
    fn load(&mut self, source: &str, duration: Duration, cancellation: Cancellation) -> Result<Outcome, Fault> {
        Ok(match self.0.start_ignoring_result(source, duration, cancellation) { Ok(()) => self.finish(), Err(error) => Outcome::Failed(error.to_string()) })
    }
    fn call(&mut self, name: &str, duration: Duration, cancellation: Cancellation) -> Result<Outcome, Fault> {
        Ok(match self.0.start_handler(&units(name), &[], duration, cancellation) { Ok(()) => self.finish(), Err(error) => Outcome::Failed(error.to_string()) })
    }
    fn used(&mut self) -> f64 { self.0.used_memory() as f64 }
}

fn open_wall(service: &Rc<Service>) -> Result<Wall, Fault> {
    let mut wall = Wall::new(limits())?;
    let own = service.clone();
    wall.install(&MODULES, date, |due| { std::thread::sleep(due); true }, move |_| own.answer())?;
    let own = service.clone();
    wall.scalar("getChatVar", move |arguments| own.get(arguments));
    let own = service.clone();
    wall.scalar("setChatVar", move |arguments| own.set(arguments));
    let own = service.clone();
    wall.variable("echoState", move |arguments| own.state(arguments));
    let own = service.clone();
    wall.history(("getFullChatMain", "getFullChat"), HistoryReader::Full, move |prepared, sink| own.history(prepared, sink));
    let own = service.clone();
    wall.history(("getChatMain", "getChat"), HistoryReader::One, move |prepared, sink| own.history(prepared, sink));
    let own = service.clone();
    wall.interaction("alertInput", true, 2, false, move |_, _| own.ask());
    wall.timer("sleep", delay);
    wall.async_text("request", 2, |_, _| AsyncText::Resolved(units("{\"status\":200}")));
    for index in 0..FILLERS { wall.gated(&format!("filler{index}"), index % 2 == 0, |_| Gated::Refused); }
    wall.register()?;
    Ok(wall)
}

impl Engine for Wall {
    fn load(&mut self, source: &str, duration: Duration, cancellation: Cancellation) -> Result<Outcome, Fault> {
        Wall::load(self, source, duration, Some(duration + Duration::from_millis(250)), cancellation)
    }
    fn call(&mut self, name: &str, duration: Duration, cancellation: Cancellation) -> Result<Outcome, Fault> {
        self.handler(name, &[], duration, Some(duration + Duration::from_millis(250)), cancellation)
    }
    fn used(&mut self) -> f64 { Wall::used(self).unwrap_or(-1.0) }
    fn held(&self) -> usize { self.bytes() }
}

struct Report { out: Box<dyn Write + Send>, label: String, failed: bool }
impl Report {
    fn line(&mut self, name: &str, fields: &str) { let _ = writeln!(self.out, "{{\"run\":\"{}\",\"name\":\"{name}\",{fields}}}", self.label); let _ = self.out.flush(); }
    fn check(&mut self, name: &str, good: bool, detail: &str) {
        self.failed |= !good;
        self.line(name, &format!("\"ok\":{good},\"detail\":\"{}\"", detail.replace(['"', '\\'], "'").replace('\n', " ").chars().take(160).collect::<String>()));
    }
}

fn milliseconds(since: Instant) -> f64 { since.elapsed().as_secs_f64() * 1000.0 }
fn middle(values: &mut [f64]) -> (f64, f64) { values.sort_by(f64::total_cmp); (values[values.len() / 2], values[0]) }
fn free() -> Cancellation { Cancellation::default() }

fn opened(service: &Rc<Service>, walled: bool) -> Box<dyn Engine> {
    if walled { Box::new(open_wall(service).expect("wall")) } else { Box::new(Native::open(service).expect("native")) }
}
fn loaded(service: &Rc<Service>, walled: bool) -> Box<dyn Engine> {
    let mut engine = opened(service, walled);
    let outcome = engine.load(SCRIPT, LONG, free());
    assert_eq!(outcome, Ok(Outcome::Ignored), "the script loads");
    engine
}

extern "C" { fn wall_footprint() -> u64; }
fn footprint() -> f64 { unsafe { wall_footprint() as f64 } }

/// Memory of 1 and 20 engines that loaded the script and ran once. Each kind is measured before anything else of it has run.
fn memory(report: &mut Report, service: &Rc<Service>, walled: bool) {
    let before = footprint();
    let mut engines = vec![loaded(service, walled)];
    let _ = engines[0].call("html", LONG, free());
    let one = footprint() - before;
    while engines.len() < 20 { let mut next = loaded(service, walled); let _ = next.call("html", LONG, free()); engines.push(next); }
    let many = footprint() - before;
    let (used, held) = (engines[19].used(), engines[19].held());
    drop(engines);
    let after = footprint() - before;
    report.line("memory", &format!("\"wall\":{walled},\"one\":{one},\"twenty\":{many},\"closed\":{after},\"lua\":{used},\"held\":{held}"));
}

fn timed(report: &mut Report, service: &Rc<Service>) {
    for (name, most) in [("nothing", 400), ("arithmetic", 15), ("arithmetic*", 15), ("calls*", 15), ("json_case*", 15), ("html", 25), ("json_case", 15), ("calls", 25), ("states", 15), ("full_chat", 25), ("one_chat", 25),
        ("big_value", 25), ("objects", 15), ("promises", 15)] {
        // With a star: in slices so long that they do not count.
        let slice = if name.ends_with('*') { 100_000_000 } else { 1000 };
        SLICE.store(slice, std::sync::atomic::Ordering::Relaxed);
        let (shown, name) = (name, name.trim_end_matches('*'));
        let mut engines = [loaded(service, false), loaded(service, true)];
        let (mut times, mut results) = ([Vec::new(), Vec::new()], [None, None]);
        let begun = Instant::now();
        for round in 0..most {
            for turn in 0..2 {
                let which = (round + turn) % 2;
                let start = Instant::now();
                let outcome = engines[which].call(name, LONG, free());
                times[which].push(milliseconds(start));
                results[which] = Some(outcome);
            }
            if round > 4 && begun.elapsed() > Duration::from_secs(4) { break; }
        }
        let same = results[0] == results[1] && matches!(results[0], Some(Ok(Outcome::Value(_))));
        let rounds = times[0].len();
        let ((native, native_least), (walled, walled_least)) = (middle(&mut times[0]), middle(&mut times[1]));
        report.failed |= !same;
        report.line(shown, &format!("\"same\":{same},\"rounds\":{rounds},\"native_ms\":{native:.4},\"wall_ms\":{walled:.4},\"native_least_ms\":{native_least:.4},\"wall_least_ms\":{walled_least:.4}"));
        if !same { report.check(name, false, &format!("{:?} / {:?}", results[0], results[1])); }
    }
    SLICE.store(1000, std::sync::atomic::Ordering::Relaxed);
    let mut times = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for round in 0..40 {
        for turn in 0..2 {
            let which = (round + turn) % 2;
            let start = Instant::now();
            let mut engine = opened(service, which == 1);
            times[which * 2].push(milliseconds(start));
            let _ = engine.load(SCRIPT, LONG, free());
            drop(engine);
            times[which * 2 + 1].push(milliseconds(start));
        }
    }
    let [a, b, c, d] = times.each_mut().map(|values| middle(values).0);
    report.line("start", &format!("\"native_ms\":{a:.4},\"native_load_close_ms\":{b:.4},\"wall_ms\":{c:.4},\"wall_load_close_ms\":{d:.4}"));
}

fn stops(report: &mut Report, service: &Rc<Service>) {
    for walled in [false, true] {
        let side = if walled { "wall" } else { "native" };
        for name in ["endless", "endless_match", "endless_calls", "endless_memory"] {
            let mut engine = loaded(service, walled);
            let start = Instant::now();
            let outcome = engine.call(name, Duration::from_millis(300), free());
            let over = milliseconds(start) - 300.0;
            report.check("stop", matches!(outcome, Ok(Outcome::Terminal(Terminal::Deadline)) | Err(Fault::Trap(_))), &format!("{side} {name} {over:.2} ms late {outcome:?}"));
        }
        let mut engine = loaded(service, walled);
        let cancellation = free();
        let (own, (send, receive)) = (cancellation.clone(), std::sync::mpsc::channel());
        let other = std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(100)); let at = Instant::now(); own.cancel(); let _ = send.send(at); });
        let outcome = engine.call("endless", LONG, cancellation);
        let late = receive.recv().map_or(-1.0, milliseconds);
        let _ = other.join();
        report.check("cancel", matches!(outcome, Ok(Outcome::Terminal(Terminal::Cancelled)) | Err(Fault::Trap(_))), &format!("{side} {late:.3} ms {outcome:?}"));
        for name in ["use_up_memory", "recurse", "recurse_protected", "recurse_replace", "recurse_coroutines", "recurse_source", "recurse_sort"] {
            let mut engine = loaded(service, walled);
            let start = Instant::now();
            let outcome = engine.call(name, LONG, free());
            let time = milliseconds(start);
            let next = engine.call("nothing", LONG, free());
            report.check(name, matches!(outcome, Ok(Outcome::Failed(_) | Outcome::Value(_))), &format!("{side} {time:.1} ms held {} {outcome:?} then {next:?}", engine.held()));
        }
    }
}

fn faults(report: &mut Report, service: &Rc<Service>) {
    for (which, name) in ["abort", "write outside", "read outside", "deep recursion of the guest", "call of a wrong function", "panic"].iter().enumerate() {
        let mut wall = open_wall(service).expect("wall");
        let _ = Engine::load(&mut wall, SCRIPT, LONG, free());
        let start = Instant::now();
        let fault = wall.fault(which as u32);
        let time = milliseconds(start);
        drop(wall);
        let mut next = loaded(service, true);
        let works = next.call("html", LONG, free());
        report.check("fault", matches!(fault, Err(Fault::Trap(_))) && matches!(works, Ok(Outcome::Value(_))), &format!("{name}: {fault:?} in {time:.3} ms, the next engine works"));
    }
}

fn whole(report: &mut Report) {
    let service = Service::new();
    for (bytes, most) in [(256_usize << 20, 200), (320 << 20, 200), (8 << 30, 64)] {
        report.line("reserve", &format!("\"bytes\":{bytes},\"most\":{most},\"got\":{}", wall::reservations(bytes, most)));
    }
    many(report, &service);
    memory(report, &service, true);
    memory(report, &service, false);
    timed(report, &service);
    stops(report, &service);
    faults(report, &service);
    hang(report, &service);
}

/// As many engines as the app may keep. Reserved addresses do not suffice for them on every system, and the runtime aborts then.
fn many(report: &mut Report, service: &Rc<Service>) {
    if !cfg!(feature = "moving") { return; }
    let mut engines: Vec<_> = (0..40).map(|_| loaded(service, true)).collect();
    let works = engines.iter_mut().filter_map(|engine| engine.call("html", LONG, free()).ok()).filter(|outcome| matches!(outcome, Outcome::Value(_))).count();
    report.check("many", works == 40, &format!("{works} of 40 engines open at once work"));
}

/// A guest that never looks at the clock.
fn hang(report: &mut Report, service: &Rc<Service>) {
    if !cfg!(feature = "loops") { return; }
    let mut wall = open_wall(service).expect("wall");
    let stop = unsafe { wall.stopper() };
    let (send, receive) = std::sync::mpsc::channel();
    let other = std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(100)); let at = Instant::now(); stop(); let _ = send.send(at); });
    let fault = wall.fault(6);
    let late = receive.recv().map_or(-1.0, milliseconds);
    let _ = other.join();
    report.check("hang", matches!(fault, Err(Fault::Trap(_))), &format!("{fault:?} {late:.3} ms after the stop"));
}

/// 0 when every check held.
pub fn run(out: Box<dyn Write + Send>, label: &str) -> i32 {
    let mut report = Report { out, label: label.into(), failed: false };
    let done = std::thread::Builder::new().stack_size(STACK).spawn(move || { whole(&mut report); report.line("end", &format!("\"ok\":{}", !report.failed)); i32::from(report.failed) });
    done.ok().and_then(|thread| thread.join().ok()).unwrap_or(3)
}
