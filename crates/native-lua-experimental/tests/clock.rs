//! Has a process of its own, as every engine of a process shares the start of `os.clock()`.
use risunest_lua_engine::{Call, Cancellation, Limits, Outcome, Scalar, Services, Setup};
use risunest_native_lua_experimental::{start_clock, NATIVE};
use std::time::{Duration, Instant};

#[test]
fn the_clock_counts_from_the_first_start() {
    let now = Instant::now();
    start_clock(now - Duration::from_secs(100));
    start_clock(now);
    let mut runtime = NATIVE.open(Setup { limits: Limits::default(), memory: None, modules: &[], functions: Vec::new(), packed: false,
        services: Services::default() }).unwrap();
    let time = Duration::from_secs(5);
    runtime.run(Call::Source("function run() return os.clock() end"), time, &Cancellation::default()).unwrap();
    let name = "run".encode_utf16().collect::<Vec<_>>();
    let outcome = runtime.run(Call::Handler { name: &name, arguments: &[] }, time, &Cancellation::default());
    assert!(matches!(outcome, Ok(Outcome::Handler(Scalar::Number(seconds))) if (100.0..110.0).contains(&seconds)), "{outcome:?}");
}
