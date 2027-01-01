use super::*;

fn finish(runtime: &mut Runtime) -> Step {
    for _ in 0..100_000 {
        let step = runtime.step();
        if step != Step::Suspended { return step; }
    }
    panic!("scalar test did not finish within scheduler bound");
}

fn source(runtime: &mut Runtime, source: &str) {
    runtime.start(source, Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(runtime), Step::Complete(Json::Null));
}

fn invoke(runtime: &mut Runtime, name: &str) -> Step {
    assert!(runtime.start_scalar_call(name, &[], Duration::from_secs(5), Cancellation::default()).unwrap());
    finish(runtime)
}

#[test]
fn shared_allowance_tracks_live_heaps_through_collection_and_close() {
    use std::sync::atomic::AtomicUsize;
    #[derive(Default)]
    struct Usage(AtomicUsize);
    impl MemoryBudget for Usage {
        fn try_reserve(&self, bytes: usize) -> bool { self.0.fetch_add(bytes, Ordering::Relaxed); true }
        fn release(&self, bytes: usize) { self.0.fetch_sub(bytes, Ordering::Relaxed); }
    }

    let usage = Arc::new(Usage::default());
    let total = || usage.0.load(Ordering::Relaxed);
    let create = || Runtime::with_memory_budget(Limits::default(), Some(usage.clone())).unwrap();
    let (mut a, b) = (create(), create());
    assert_eq!(total(), a.used_memory() + b.used_memory());
    source(&mut a, "t = {} for i = 1,4096 do t[i] = tostring(i) end");
    let full = total();
    assert_eq!(full, a.used_memory() + b.used_memory());
    source(&mut a, "t = nil collectgarbage()");
    assert!(total() < full);
    assert_eq!(total(), a.used_memory() + b.used_memory());
    drop(b);
    assert_eq!(total(), a.used_memory());
    drop(a);
    assert_eq!(total(), 0);
}

#[test]
fn host_return_arity_is_distinct_from_first_only_handler_completion() {
    let mut runtime = Runtime::new(Limits::default()).unwrap();
    runtime.register_scalar("nothing", |_, _| Ok(ScalarReturn::NoValues)).unwrap();
    runtime.register_scalar("nilvalue", |_, _| Ok(ScalarReturn::One(Scalar::Nil))).unwrap();
    source(&mut runtime, "function run() assert(select('#',nothing())==0); assert(select('#',nilvalue())==1); return false,nil,99 end; function empty() end; function explicit() return nil end");
    assert_eq!(invoke(&mut runtime, "run"), Step::ScalarComplete(Scalar::Boolean(false)));
    assert_eq!(invoke(&mut runtime, "empty"), Step::ScalarComplete(Scalar::Nil));
    assert_eq!(invoke(&mut runtime, "explicit"), Step::ScalarComplete(Scalar::Nil));
}

#[test]
fn owned_scalar_results_live_through_lua_encoding_on_both_profiles() {
    struct Held {
        value: ScalarReturn,
        lua: Lua,
        before: usize,
        restart_gc: bool,
        growth: Rc<Cell<usize>>,
    }
    impl AsRef<ScalarReturn> for Held { fn as_ref(&self) -> &ScalarReturn { &self.value } }
    impl Drop for Held {
        fn drop(&mut self) {
            self.growth.set(self.lua.used_memory().saturating_sub(self.before));
            if self.restart_gc { self.lua.gc_restart(); }
        }
    }
    for values in [false, true] {
        let mut runtime = Runtime::new(Limits::default()).unwrap();
        let lua = runtime.lua.weak();
        let growth = Rc::new(Cell::new(0));
        let observed = growth.clone();
        let callback = move |_: &str, _: Vec<Scalar>| -> Result<Held, String> {
            let lua = lua.upgrade();
            let value = ScalarReturn::One(Scalar::String("retained output".repeat(1024)));
            let restart_gc = lua.gc_is_running();
            lua.gc_stop();
            Ok(Held { value, before:lua.used_memory(), lua:lua.clone(), restart_gc, growth:observed.clone() })
        };
        if values { runtime.register_values_scalar_owned("owned", callback).unwrap(); }
        else { runtime.register_scalar_owned("owned", callback).unwrap(); }
        source(&mut runtime, "function run() return owned() end");
        assert_eq!(invoke(&mut runtime, "run"), Step::ScalarComplete(Scalar::String("retained output".repeat(1024))));
        assert!(growth.get() >= "retained output".len() * 1024, "the result owner must live through Lua's string allocation");
    }
}

#[test]
fn extra_handler_results_do_not_enter_scalar_conversion() {
    let mut runtime = Runtime::new(Limits { values: ValueLimits { nodes: 4, ..ValueLimits::default() }, ..Limits::default() }).unwrap();
    source(&mut runtime, "function run() local t={} for i=1,1000 do t[i]={} end; return 7, table.unpack(t) end");
    assert_eq!(invoke(&mut runtime, "run"), Step::ScalarComplete(Scalar::Number(7.0)));
}

#[test]
fn number_bridge_rounds_lua_integers_to_js_and_wraps_outbound_wasm_i64() {
    let mut runtime = Runtime::new(Limits::default()).unwrap();
    runtime.register_scalar("echo", |_, args| Ok(ScalarReturn::One(args[0].clone()))).unwrap();
    runtime.register_scalar("wide", |_, args| Ok(ScalarReturn::One(Scalar::Number(match &args[0] {
        Scalar::String(key) if key == "edge" => 9_223_372_036_854_775_808.0,
        Scalar::String(key) if key == "mod" => 18_446_744_073_709_551_616.0,
        Scalar::String(key) if key == "tail" => 18_446_744_073_709_555_712.0,
        _ => -18_446_744_073_709_555_712.0,
    })))).unwrap();
    source(&mut runtime, r#"function run()
        assert(echo(9007199254740993)==9007199254740992)
        assert(math.type(echo(3))=='integer' and math.type(echo(1.5))=='float')
        assert(echo(0/0)~=echo(0/0) and echo(math.huge)==math.huge)
        assert(math.type(echo(-0.0))=='integer' and echo(-0.0)==0)
        assert(wide('edge')==math.mininteger and wide('mod')==0)
        assert(wide('tail')==4096 and wide('negative')==-4096)
        return 9007199254740993
    end"#);
    assert_eq!(invoke(&mut runtime, "run"), Step::ScalarComplete(Scalar::Number(9_007_199_254_740_992.0)));
}

#[test]
fn scalar_strings_reject_binary_and_nul_without_lossy_conversion() {
    let mut runtime = Runtime::new(Limits::default()).unwrap();
    runtime.register_scalar("echo", |_, args| Ok(ScalarReturn::One(args[0].clone()))).unwrap();
    source(&mut runtime, r#"function run()
        assert(echo('한글 🦊')=='한글 🦊')
        assert(not pcall(echo,string.char(255)))
        assert(not pcall(echo,'a'..string.char(0)..'b'))
        assert(not pcall(echo,{}))
        return true
    end"#);
    assert_eq!(invoke(&mut runtime, "run"), Step::ScalarComplete(Scalar::Boolean(true)));
}

#[test]
fn argument_and_result_limits_guard_actual_callback_effects() {
    let state = Rc::new(RefCell::new(String::new()));
    let mut runtime = Runtime::new(Limits { values: ValueLimits { nodes: 2, utf8_bytes: 24, ..ValueLimits::default() }, ..Limits::default() }).unwrap();
    let target = state.clone();
    runtime.register_scalar("put", move |_, args| { *target.borrow_mut() = format!("{:?}", args[0]); Ok(ScalarReturn::NoValues) }).unwrap();
    runtime.register_scalar("large", |_, _| Ok(ScalarReturn::One(Scalar::String("x".repeat(25))))).unwrap();
    source(&mut runtime, "function run() put('kept'); assert(not pcall(put,string.rep('x',25))); assert(not pcall(put,1,2,3)); assert(not pcall(large)); return true end");
    assert_eq!(invoke(&mut runtime, "run"), Step::ScalarComplete(Scalar::Boolean(true)));
    assert_eq!(&*state.borrow(), "String(\"kept\")");
}

#[test]
fn named_lookup_missing_errors_and_globals_are_retained() {
    let mut runtime = Runtime::new(Limits::default()).unwrap();
    source(&mut runtime, "n=0; disabled=false; bad=3; function fail() n=n+1; error('ordinary') end; function read() return n end");
    for name in ["missing", "disabled"] {
        assert!(!runtime.start_scalar_call(name, &[], Duration::from_secs(5), Cancellation::default()).unwrap());
    }
    assert!(runtime.start_scalar_call("bad", &[], Duration::from_secs(5), Cancellation::default()).is_err());
    assert!(matches!(invoke(&mut runtime, "fail"), Step::Failed(error) if error.contains("ordinary")));
    assert_eq!(invoke(&mut runtime, "read"), Step::ScalarComplete(Scalar::Number(1.0)));
}

#[test]
fn disabled_intrinsic_and_scheduler_yield_do_not_create_a_host_request() {
    let mut runtime = Runtime::new(Limits::default()).unwrap();
    runtime.disable_host_await().unwrap();
    source(&mut runtime, "function forbidden() hostAwait('sleep',1) end; function run() coroutine.yield(); return true end");
    assert!(matches!(invoke(&mut runtime, "forbidden"), Step::Failed(_)));
    assert!(runtime.start_scalar_call("run", &[], Duration::from_secs(5), Cancellation::default()).unwrap());
    assert_eq!(runtime.step(), Step::Suspended);
    assert_eq!(finish(&mut runtime), Step::ScalarComplete(Scalar::Boolean(true)));
}

/// A script that never ends by itself, for each place it can stay in. `running` says that it is there.
const ENDLESS: [(&str, &str); 14] = [
    ("top level", "running() while true do end"),
    ("protected call", "while true do pcall(function() running() while true do end end) end"),
    ("message handler", "xpcall(error, function() running() while true do end end)"),
    ("coroutine", "local c = coroutine.create(function() running() while true do end end) while true do coroutine.resume(c) end"),
    ("wrapped coroutine", "coroutine.wrap(function() pcall(function() running() while true do end end) end)()"),
    ("coroutine in a coroutine", "coroutine.wrap(function() coroutine.wrap(function() running() while true do end end)() end)()"),
    ("gsub callback", "string.gsub('a', '.', function() running() while true do end end)"),
    ("sort callback", "table.sort({3, 2, 1}, function() running() while true do end end)"),
    ("metamethod", "return setmetatable({}, {__index = function() running() while true do end end}).x"),
    ("close handler", "local value <close> = setmetatable({}, {__close = function() running() while true do end end})"),
    ("finalizer", "setmetatable({}, {__gc = function() running() while true do end end}) collectgarbage()"),
    ("pattern", "running() return string.match(string.rep('a', 200), string.rep('a*', 20) .. 'z')"),
    ("recursion", "local function again(n) if n > 0 then return again(n - 1) end end running() while true do again(100) end"),
    ("yields", "running() while true do coroutine.yield() end"),
];

// Each script has its own thread, so one that nothing stops fails the test and does not hold it.
#[test]
fn a_script_is_stopped_wherever_it_stays() {
    for (cancelled, reason) in [(false, Terminal::Deadline), (true, Terminal::Cancelled)] {
        let scripts = ENDLESS.map(|(place, source)| {
            let cancellation = Cancellation::default();
            let ((reach, reached), (end, ended)) = (std::sync::mpsc::channel(), std::sync::mpsc::channel());
            let own = cancellation.clone();
            std::thread::spawn(move || {
                let mut runtime = Runtime::new(Limits::default()).unwrap();
                runtime.register_sync("running", move |_, _| { let _ = reach.send(()); Ok(Json::Null) }).unwrap();
                runtime.start(source, if cancelled { Duration::from_secs(600) } else { Duration::from_millis(500) }, own).unwrap();
                let step = loop { let step = runtime.step(); if step != Step::Suspended { break step; } };
                let next = runtime.start("return 1", Duration::from_secs(5), Cancellation::default()).is_ok();
                let _ = end.send((step, next));
            });
            (place, cancellation, reached, ended)
        });
        for (place, cancellation, reached, ended) in scripts {
            if cancelled {
                reached.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| panic!("{place}: the script did not get there"));
                cancellation.cancel();
            }
            let outcome = ended.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| panic!("{place}: nothing stopped the script"));
            assert_eq!(outcome, (Step::Terminal(reason), false), "{place}");
        }
    }
}

#[test]
fn a_long_computation_keeps_what_a_script_sees_of_its_coroutines() {
    let mut runtime = Runtime::new(Limits::default()).unwrap();
    source(&mut runtime, r#"function run()
        local function long() local sum = 0 for i = 1, 20000 do sum = sum + i end return sum end
        local entry, main = coroutine.running()
        local function state(co) return coroutine.status(co) .. (coroutine.isyieldable() and '+' or '-') end
        local seen = {tostring(main), state(entry)}
        local child
        child = coroutine.create(function(...)
            long()
            seen[#seen + 1] = state(entry) .. state(child) .. tostring(coroutine.running() == child) .. select('#', ...)
            local got = table.pack(coroutine.yield(long(), nil, 'two'))
            long()
            seen[#seen + 1] = state(child) .. got.n .. tostring(got[1])
            coroutine.wrap(function() long() seen[#seen + 1] = state(child) .. state(entry) end)()
            string.gsub('a', '.', function() long() seen[#seen + 1] = state(child) end)
            return long()
        end)
        local first = table.pack(coroutine.resume(child, 1, nil))
        long()
        seen[#seen + 1] = first.n .. tostring(first[1]) .. first[2] .. tostring(first[3]) .. first[4] .. state(child)
        local last = table.pack(coroutine.resume(child, 'back', nil, nil))
        seen[#seen + 1] = last.n .. tostring(last[1]) .. last[2] .. state(child)
        long()
        seen[#seen + 1] = state(entry) .. tostring(coroutine.running() == entry)
        return table.concat(seen, ' ')
    end"#);
    assert_eq!(invoke(&mut runtime, "run"), Step::ScalarComplete(Scalar::String(
        "false running+ normal+running+true2 4true200010000niltwosuspended+ running+3back normal+normal+ running- 2true200010000dead+ running+true".into())));
}

#[test]
fn emergency_cancel_retires_scalar_entry_and_source_limits_still_apply() {
    let mut runtime = Runtime::new(Limits { source_bytes: 128, ..Limits::default() }).unwrap();
    assert!(runtime.start(&"x".repeat(129), Duration::from_secs(5), Cancellation::default()).is_err());
    source(&mut runtime, "function run() coroutine.yield(); while true do end end");
    let emergency = Cancellation::default();
    runtime.start_scalar_call("run", &[], Duration::from_secs(5), emergency.clone()).unwrap();
    assert_eq!(runtime.step(), Step::Suspended);
    emergency.cancel();
    assert_eq!(runtime.step(), Step::Terminal(Terminal::Cancelled));
    assert_eq!(runtime.terminal_reason(), Some(Terminal::Cancelled));
    assert!(runtime.start_scalar_call("run", &[], Duration::from_secs(5), Cancellation::default()).is_err());
}
