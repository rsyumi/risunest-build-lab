//! How long after its deadline or its cancellation a script ends that converts large values all the time.
use risunest_lua_box::BOX;
use risunest_lua_engine::{Call, Cancellation, Engine, Function, Held, Js, Limits, Node, Outcome, Scalar, ScalarReturn, Services,
    Setup, ValueLimits, VariableReturn, VariableValue};
use risunest_native_lua_experimental::NATIVE;
use std::{cell::Cell, rc::Rc, time::{Duration, Instant}};

const CASES: [(&str, &str); 7] = [
    ("16,000 items to the app", "local t={} for i=1,16000 do t[i]=i end while true do values(t) end"),
    ("16,000 short texts to the app", "local t={} for i=1,16000 do t[i]='ab'..i end while true do values(t) end"),
    ("a text of 7 MiB to the app", "local s=string.rep('a',7<<20) while true do values(s) end"),
    ("a scalar of 7 MiB to the app", "local s=string.rep('a',7<<20) while true do scalars(s) end"),
    ("16,000 items from the app", "while true do items() end"),
    ("a text of 7 MiB from the app", "while true do text() end"),
    ("a scalar of 7 MiB from the app", "while true do scalar() end"),
];

fn sample(engine: &dyn Engine, source: &str, duration: Duration, cancel: bool) -> (Duration, u32) {
    let limits = Limits { memory_bytes: 256 << 20, values: ValueLimits { depth: 128, nodes: 1 << 22, utf8_bytes: 512 << 20 }, ..Limits::default() };
    let calls = Rc::new(Cell::new(0));
    let seen = || { let calls = calls.clone(); move || calls.set(calls.get() + 1) };
    let items = VariableValue::from_graph(vec![Js::Reference(0)], vec![Node::Array((0..16_000).map(|n| Js::Number(n.into())).collect())], limits.values)
        .unwrap().remove(0);
    let text = VariableValue::text(vec![97; 7 << 20], limits.values);
    let long = "a".repeat(7 << 20);
    let (one, two, three, four, five) = (seen(), seen(), seen(), seen(), seen());
    let functions = vec![
        ("values", Function::values(move |_| { one(); Ok(VariableReturn::NoValues) })),
        ("scalars", Function::scalars(move |_| { two(); Ok(Held::from(ScalarReturn::NoValues)) })),
        ("items", Function::values(move |_| { three(); Ok(VariableReturn::One(items.clone())) })),
        ("text", Function::values(move |_| { four(); Ok(VariableReturn::One(text.clone())) })),
        ("scalar", Function::scalars(move |_| { five(); Ok(Held::from(ScalarReturn::One(Scalar::String(long.clone())))) })),
    ];
    let mut runtime = engine.open(Setup { limits, memory: None, modules: &[], functions, packed: false, services: Services::default() }).unwrap();
    let cancellation = Cancellation::default();
    let (ended, due) = if cancel {
        let flag = cancellation.clone();
        let other = std::thread::spawn(move || { std::thread::sleep(duration); let now = Instant::now(); flag.cancel(); now });
        let outcome = runtime.run(Call::Source(source), Duration::from_secs(20), &cancellation);
        let ended = Instant::now();
        assert!(matches!(outcome, Ok(Outcome::Terminal(_))), "{outcome:?}");
        (ended, other.join().unwrap())
    } else {
        let start = Instant::now();
        let outcome = runtime.run(Call::Source(source), duration, &cancellation);
        let ended = Instant::now();
        assert!(matches!(outcome, Ok(Outcome::Terminal(_))), "{outcome:?}");
        (ended, start + duration)
    };
    (ended.saturating_duration_since(due), calls.get())
}

fn main() {
    let label = std::env::args().nth(1).unwrap_or_default();
    for (name, engine) in [("process", NATIVE as &dyn Engine), ("box", BOX)] {
        for (case, source) in CASES {
            for cancel in [false, true] {
                let (mut late, mut calls, mut time) = (Vec::new(), 0, 0.0);
                for round in 0..40u32 {
                    let duration = Duration::from_micros(60_000 + u64::from(round) * 1_310);
                    let (after, count) = sample(engine, source, duration, cancel);
                    late.push(after.as_secs_f64() * 1e3); calls += count; time += duration.as_secs_f64() * 1e3;
                }
                late.sort_by(f64::total_cmp);
                println!("{label}\t{name}\t{case}\t{}\tmedian {:.2}\tp90 {:.2}\tmost {:.2}\tone call {:.2} ms", if cancel { "cancelled" } else { "deadline" },
                    late[20], late[36], late[39], time / f64::from(calls.max(1)));
            }
        }
    }
}
