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
const LIMITS: Limits = Limits { memory_bytes: 256 << 20, source_bytes: 8 << 20,
    values: ValueLimits { depth: 128, nodes: 1 << 20, utf8_bytes: 64 << 20 } };
/// Where an engine runs.
#[derive(Clone, Copy)]
struct Form { walled: bool }
const FORMS: [(&str, Form); 2] = [("native", Form { walled: false }), ("wall", Form { walled: true })];
const NATIVE: Form = FORMS[0].1;
const WALLED: Form = FORMS[1].1;
impl Form { fn limits(self) -> Limits { LIMITS } }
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
    fn open(service: &Rc<Service>, limits: Limits) -> mlua_result::Result<Self> {
        let mut runtime = Runtime::new(limits).map_err(text)?;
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

fn open_wall(service: &Rc<Service>, limits: Limits) -> Result<Wall, Fault> {
    let mut wall = Wall::new(limits)?;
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

fn opened(service: &Rc<Service>, form: Form) -> Box<dyn Engine> {
    if form.walled { Box::new(open_wall(service, form.limits()).expect("wall")) } else { Box::new(Native::open(service, form.limits()).expect("native")) }
}
fn loaded(service: &Rc<Service>, form: Form) -> Box<dyn Engine> {
    let mut engine = opened(service, form);
    let outcome = engine.load(SCRIPT, LONG, free());
    assert_eq!(outcome, Ok(Outcome::Ignored), "the script loads");
    engine
}

extern "C" { fn wall_footprint() -> u64; }
fn footprint() -> f64 { unsafe { wall_footprint() as f64 } }

/// Memory of 1 and 20 engines that loaded the script and ran once. Each kind is measured before anything else of it has run.
fn memory(report: &mut Report, service: &Rc<Service>, form: Form) {
    let walled = form.walled;
    let before = footprint();
    let mut engines = vec![loaded(service, form)];
    let _ = engines[0].call("html", LONG, free());
    let one = footprint() - before;
    while engines.len() < 20 { let mut next = loaded(service, form); let _ = next.call("html", LONG, free()); engines.push(next); }
    let many = footprint() - before;
    let (used, held) = (engines[19].used(), engines[19].held());
    drop(engines);
    let after = footprint() - before;
    report.line("memory", &format!("\"wall\":{walled},\"one\":{one},\"twenty\":{many},\"closed\":{after},\"lua\":{used},\"held\":{held}"));
}

const NAMES: [(&str, usize); 12] = [("nothing", 400), ("arithmetic", 15), ("html", 25), ("json_case", 15), ("calls", 25), ("states", 15), ("full_chat", 25),
    ("one_chat", 25), ("big_value", 25), ("objects", 15), ("promises", 15), ("matches", 15)];

/// Every form in turns, each round beginning with the next one.
fn timed(report: &mut Report, service: &Rc<Service>, forms: &[(&str, Form)], most_time: Duration) {
    for (name, most) in NAMES {
        let mut engines = forms.iter().map(|(_, form)| loaded(service, *form)).collect::<Vec<_>>();
        let (mut times, mut results) = (vec![Vec::new(); forms.len()], forms.iter().map(|_| None).collect::<Vec<_>>());
        let begun = Instant::now();
        for round in 0..most {
            for turn in 0..forms.len() {
                let which = (round + turn) % forms.len();
                let start = Instant::now();
                let outcome = engines[which].call(name, LONG, free());
                times[which].push(milliseconds(start));
                results[which] = Some(outcome);
            }
            if round > 4 && begun.elapsed() > most_time { break; }
        }
        let same = results.iter().all(|one| *one == results[0]) && matches!(results[0], Some(Ok(Outcome::Value(_))));
        let rounds = times[0].len();
        report.failed |= !same;
        let figures = forms.iter().zip(&mut times).map(|((form, _), times)| { let (middle, least) = middle(times); format!(",\"{form}_ms\":{middle:.4},\"{form}_least_ms\":{least:.4}") }).collect::<String>();
        report.line(name, &format!("\"same\":{same},\"rounds\":{rounds}{figures}"));
        if !same { report.check(name, false, &format!("{results:?}")); }
    }
}

fn start(report: &mut Report, service: &Rc<Service>, rounds: usize) {
    let mut times = vec![[Vec::new(), Vec::new()]; FORMS.len()];
    for round in 0..rounds {
        for turn in 0..FORMS.len() {
            let which = (round + turn) % FORMS.len();
            let start = Instant::now();
            let mut engine = opened(service, FORMS[which].1);
            times[which][0].push(milliseconds(start));
            let _ = engine.load(SCRIPT, LONG, free());
            drop(engine);
            times[which][1].push(milliseconds(start));
        }
    }
    let figures = FORMS.iter().zip(&mut times).map(|((form, _), [open, whole])| format!("\"{form}_ms\":{:.4},\"{form}_load_close_ms\":{:.4}", middle(open).0, middle(whole).0)).collect::<Vec<_>>();
    report.line("start", &figures.join(","));
}

/// How late an endless script ends, for each place it can stay in.
fn late(report: &mut Report, service: &Rc<Service>) {
    const TIME: Duration = Duration::from_millis(30);
    for name in ["top level", "endless", "endless_match", "endless_calls", "endless_memory", "endless_child", "endless_nested", "endless_protected", "endless_gsub", "endless_sort",
        "endless_index", "endless_finalizer", "endless_yield"] {
        for cancelled in [false, true] {
            for (label, form) in FORMS {
                let (mut times, mut before, mut wrong) = (Vec::new(), 0, None);
                for _ in 0..7 {
                    let mut engine = loaded(service, form);
                    let cancellation = free();
                    let (own, (send, receive)) = (cancellation.clone(), std::sync::mpsc::channel());
                    let begun = Instant::now();
                    let other = cancelled.then(|| std::thread::spawn(move || { std::thread::sleep(TIME); let at = Instant::now(); own.cancel(); let _ = send.send(at); }));
                    let duration = if cancelled { LONG } else { TIME };
                    let outcome = if name == "top level" { engine.load("while true do end", duration, cancellation) } else { engine.call(name, duration, cancellation) };
                    let ended = Instant::now();
                    let due = if cancelled { receive.recv().unwrap_or(begun) } else { begun + TIME };
                    if let Some(other) = other { let _ = other.join(); }
                    times.push(ended.saturating_duration_since(due).as_secs_f64() * 1000.0);
                    let reason = if cancelled { Terminal::Cancelled } else { Terminal::Deadline };
                    // A thread that did not run for all of its time ends before the script begins.
                    if matches!(&outcome, Ok(Outcome::Failed(text)) if text.ends_with("invocation already terminated")) { before += 1; continue; }
                    if outcome != Ok(Outcome::Terminal(reason)) && !(form.walled && cancelled && matches!(outcome, Err(Fault::Trap(_)))) { wrong = Some(outcome); }
                }
                let (middle, _) = middle(&mut times);
                let good = wrong.is_none();
                report.failed |= !good;
                report.line("late", &format!("\"ok\":{good},\"form\":\"{label}\",\"place\":\"{name}\",\"cancelled\":{cancelled},\"before\":{before},\"ms\":{middle:.4},\"most_ms\":{:.4}", times[times.len() - 1]));
                if !good { report.check("late", false, &format!("{label} {name} {wrong:?}")); }
            }
        }
    }
}

/// What a script sees of its coroutines over long computations.
fn seen(report: &mut Report, service: &Rc<Service>) {
    let outcomes = FORMS.map(|(_, form)| loaded(service, form).call("seen", LONG, free()));
    let same = outcomes.iter().all(|one| *one == outcomes[0]) && matches!(outcomes[0], Ok(Outcome::Value(_)));
    report.check("seen", same, &format!("{:?}", outcomes[1]));
}

/// How deep a script can nest itself in each form.
fn depths(report: &mut Report, service: &Rc<Service>) {
    for (name, top) in [("deep_protected", false), ("deep_index", false), ("deep_coroutines", false), ("deep_replace", false), ("deep_calls", false),
        ("deep_protected", true), ("deep_index", true)] {
        let figures = FORMS.map(|(label, form)| match {
            let mut engine = loaded(service, form);
            if top { let _ = engine.load(&format!("top = {name}()"), LONG, free()); }
            engine.call(if top { "top_level" } else { name }, LONG, free())
        } {
            Ok(Outcome::Value(Scalar::Number(depth))) => format!("\"{label}\":{depth}"),
            other => format!("\"{label}\":\"{}\"", format!("{other:?}").replace(['"', '\\'], "'").chars().take(80).collect::<String>()),
        });
        report.line(name, &format!("\"top_level\":{top},{}", figures.join(",")));
    }
}

fn limits(report: &mut Report, service: &Rc<Service>) {
    for (side, form) in FORMS {
        for name in ["use_up_memory", "recurse", "recurse_protected", "recurse_replace", "recurse_coroutines", "recurse_source", "recurse_sort"] {
            let mut engine = loaded(service, form);
            let start = Instant::now();
            let outcome = engine.call(name, LONG, free());
            let time = milliseconds(start);
            let next = engine.call("nothing", LONG, free());
            report.check(name, matches!(outcome, Ok(Outcome::Failed(_) | Outcome::Value(_))) || name == "use_up_memory" && outcome == Ok(Outcome::Terminal(Terminal::Cancelled)), &format!("{side} {time:.1} ms held {} {outcome:?} then {next:?}", engine.held()));
        }
    }
}

fn faults(report: &mut Report, service: &Rc<Service>) {
    for (which, name) in ["abort", "write outside", "read outside", "deep recursion of the guest", "call of a wrong function", "panic"].iter().enumerate() {
        let mut wall = open_wall(service, WALLED.limits()).expect("wall");
        let _ = Engine::load(&mut wall, SCRIPT, LONG, free());
        let start = Instant::now();
        let fault = wall.fault(which as u32);
        let time = milliseconds(start);
        drop(wall);
        let mut next = loaded(service, WALLED);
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
    memory(report, &service, WALLED);
    memory(report, &service, NATIVE);
    timed(report, &service, &FORMS, Duration::from_secs(6));
    start(report, &service, 30);
    seen(report, &service);
    late(report, &service);
    depths(report, &service);
    limits(report, &service);
    faults(report, &service);
    hang(report, &service);
}

/// As many engines as the app may keep. Reserved addresses do not suffice for them on every system, and the runtime aborts then.
fn many(report: &mut Report, service: &Rc<Service>) {
    if !cfg!(feature = "moving") { return; }
    let mut engines: Vec<_> = (0..40).map(|_| loaded(service, WALLED)).collect();
    let works = engines.iter_mut().filter_map(|engine| engine.call("html", LONG, free()).ok()).filter(|outcome| matches!(outcome, Outcome::Value(_))).count();
    report.check("many", works == 40, &format!("{works} of 40 engines open at once work"));
}

/// A guest that never looks at the clock.
fn hang(report: &mut Report, service: &Rc<Service>) {
    if !cfg!(feature = "loops") { return; }
    let mut wall = open_wall(service, WALLED.limits()).expect("wall");
    let stop = unsafe { wall.stopper() };
    let (send, receive) = std::sync::mpsc::channel();
    let other = std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(100)); let at = Instant::now(); stop(); let _ = send.send(at); });
    let fault = wall.fault(6);
    let late = receive.recv().map_or(-1.0, milliseconds);
    let _ = other.join();
    report.check("hang", matches!(fault, Err(Fault::Trap(_))), &format!("{fault:?} {late:.3} ms after the stop"));
}

/// One task on one form for some seconds, for a profiler.
fn only(service: &Rc<Service>, name: &str, form: &str, seconds: u64) {
    let form = FORMS.iter().find(|one| one.0 == form).expect("a form").1;
    if name == "start" { let begun = Instant::now(); while begun.elapsed() < Duration::from_secs(seconds) { drop(loaded(service, form)); } return; }
    let mut engine = loaded(service, form);
    let begun = Instant::now();
    while begun.elapsed() < Duration::from_secs(seconds) { let _ = engine.call(name, LONG, free()); }
}

/// 0 when every check held. The mode `brief` only times, `only:<task>:<form>:<seconds>` repeats one task.
pub fn run(out: Box<dyn Write + Send>, label: &str, mode: Option<&str>) -> i32 {
    let (brief, one) = (mode == Some("brief"), mode.and_then(|mode| mode.strip_prefix("only:")).map(str::to_owned));
    let mut report = Report { out, label: label.into(), failed: false };
    let done = std::thread::Builder::new().stack_size(STACK).spawn(move || { if let Some(one) = one { let parts = one.split(':').collect::<Vec<_>>(); only(&Service::new(), parts[0], parts[1], parts[2].parse().unwrap()); } else if brief { let service = Service::new(); timed(&mut report, &service, &FORMS, Duration::from_millis(250)); start(&mut report, &service, 15); } else { whole(&mut report); } report.line("end", &format!("\"ok\":{}", !report.failed)); i32::from(report.failed) });
    done.ok().and_then(|thread| thread.join().ok()).unwrap_or(3)
}
