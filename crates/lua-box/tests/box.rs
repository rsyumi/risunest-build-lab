//! The packed guest as the build compiles it.
use risunest_lua_box::{Fault, LuaBox};
use risunest_lua_wire::Outcome;
use risunest_native_lua_experimental::{Cancellation, InteractionReply, Limits, Scalar, ValueLimits};
use std::time::Duration;

const LIMITS: Limits = Limits { memory_bytes: 256 << 20, source_bytes: 8 << 20,
    values: ValueLimits { depth: 128, nodes: 1 << 20, utf8_bytes: 64 << 20 } };

fn run(script: &str) -> Result<Outcome, Fault> {
    std::thread::scope(|scope| std::thread::Builder::new().stack_size(8 << 20).spawn_scoped(scope, || {
        let mut engine = LuaBox::new(LIMITS)?;
        engine.install(&[], |_| None, |_| true, |_| InteractionReply::Timer)?;
        engine.load(script, Duration::from_secs(60), None, Cancellation::default())?;
        engine.handler("answer", &[], Duration::from_secs(60), None, Cancellation::default())
    }).unwrap().join().unwrap())
}

fn answer(script: &str) -> f64 {
    match run(script) { Ok(Outcome::Value(Scalar::Number(value))) => value, other => panic!("{other:?}") }
}

#[test]
fn a_script_runs_in_the_packed_guest() {
    assert_eq!(answer("function answer() local sum = 0 for i = 1, 1000 do sum = sum + i % 7 end return sum / 4 end"), 750.75);
}

#[test]
fn errors_are_caught_many_times() {
    assert_eq!(answer("function answer() local count = 0 for i = 1, 20000 do if not pcall(error, i) then count = count + 1 end end return count end"), 20000.0);
}

/// The memory leaves its first reservation twice, and the compiled code has to follow it.
#[test]
fn memory_moves_while_a_script_runs() {
    assert_eq!(answer("function answer() local keep = {} for i = 1, 20 do keep[i] = string.rep(string.char(64 + i), 8 * 1024 * 1024) end
        local sum = 0 for i = 1, 20 do sum = sum + keep[i]:byte(-1) end return sum end"), 1490.0);
}
