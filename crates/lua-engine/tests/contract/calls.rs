//! The calls of the app, and the limits that end them.
use super::*;
use risunest_lua_engine::{DateRead, Error, Gated, Interaction, InteractionReply, ScalarReturn, Terminal, TimerCall, Wait, MEMORY_LABEL};
use std::{sync::{atomic::{AtomicUsize, Ordering}, mpsc}, time::Instant};

pub fn globals_stay_and_an_error_leaves_the_runtime_open(engine: &dyn Engine) {
    let mut script = Script::open(engine, Vec::new());
    script.load("n = 0 function fail() n = n + 1 error('ordinary') end function read() return n end");
    assert!(matches!(script.call("fail", &[]), Outcome::Failed(error) if error.contains("ordinary")));
    assert!(matches!(script.0.run(Call::Source("n = n + 1 error('at load')"), TIME, &Cancellation::default()),
        Ok(Outcome::Failed(error)) if error.contains("at load")));
    assert_eq!(script.call("read", &[]), Outcome::Handler(Scalar::Number(2.0)));
}

// `res = await getFunction(name)(...)`: the first result, nil for a missing global or a table, and an error for a value
// that is not a function.
pub fn a_handler_gives_its_first_result(engine: &dyn Engine) {
    let mut script = Script::open(engine, Vec::new());
    script.load("function run(id, data) return id .. ':' .. data, 'ignored' end function table_result() return {} end value = 1 off = false
        function wide() return 9007199254740993 end function settled() return Promise.create(function(resolve) resolve('later') end) end");
    for (name, arguments, value) in [("run", &["key", "data"][..], text("key:data")), ("missing", &["key"], Scalar::Nil),
        ("off", &["key"], Scalar::Nil), ("table_result", &["key"], Scalar::Nil), ("wide", &[], Scalar::Number(9_007_199_254_740_992.0)),
        ("settled", &[], text("later"))] {
        assert_eq!(script.call(name, arguments), Outcome::Handler(value), "{name}");
    }
    assert!(matches!(script.call("value", &["key"]), Outcome::Failed(_)));
    assert_eq!(script.call("run", &["again", ""]), Outcome::Handler(text("again:")));
}

pub fn a_listener_gives_its_text(engine: &dyn Engine) {
    let mut script = Script::open(engine, Vec::new());
    script.load("function callListenMain(mode, key, value, meta)
        if mode == 'keep' then return nil end
        return key .. value .. meta .. string.char(237, 160, 128)
    end");
    let mut listen = |mode: &str| {
        let arguments = [units(mode), units("키"), units("v"), units("{}")];
        script.0.run(Call::Listener(std::array::from_fn(|index| arguments[index].as_slice())), TIME, &Cancellation::default()).unwrap()
    };
    assert_eq!(listen("keep"), Outcome::Listener(None));
    let mut expected = units("키v{}");
    // Half of a surrogate pair stays what it is in a JS string.
    expected.push(0xd800);
    assert_eq!(listen("edit"), Outcome::Listener(Some(expected)));
}

/// A script that never ends by itself, for each place it can stay in. `running` says that it is there.
const ENDLESS: [(&str, &str); 16] = [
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
    // A million times the same table, whose many places are empty.
    ("encoding", "local json, list = require('json'), {} for i = 1, 1 << 18 do list[i] = i end for i = 1, 1 << 18 do list[i] = nil end
        for i = 1, 6 do list = {list, list, list, list, list, list, list, list, list, list} end running() json.encode(list)"),
    ("decoding", "local json, text = require('json'), '[' .. string.rep('[1,\"\\\\n\",{\"a\":2.5}],', 1 << 15) .. '1]' running() while true do json.decode(text) end"),
];

// Each script has its own thread, so one that nothing stops fails the test and does not hold it.
pub fn a_script_is_stopped_wherever_it_stays(engine: &'static dyn Engine) {
    for (cancelled, reason) in [(false, Terminal::Deadline), (true, Terminal::Cancelled)] {
        let scripts = ENDLESS.map(|(place, source)| {
            let cancellation = Cancellation::default();
            let ((reach, reached), (end, ended)) = (mpsc::channel(), mpsc::channel());
            let own = cancellation.clone();
            std::thread::spawn(move || {
                let running = Function::gated(false, move |_| { let _ = reach.send(()); Gated::Refused });
                let mut script = Script::with(engine, vec![("running", running)], With { modules: json::MODULES, ..With::default() });
                let time = if cancelled { Duration::from_secs(600) } else { Duration::from_millis(500) };
                let _ = end.send(script.0.run(Call::Source(source), time, &own));
            });
            (place, cancellation, reached, ended)
        });
        for (place, cancellation, reached, ended) in scripts {
            if cancelled {
                reached.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| panic!("{place}: the script did not get there"));
                cancellation.cancel();
            }
            let outcome = ended.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| panic!("{place}: nothing stopped the script"));
            assert_eq!(outcome, Ok(Outcome::Terminal(reason)), "{place}");
        }
    }
}

pub fn a_wait_of_the_app_takes_no_time_from_the_script(engine: &dyn Engine) {
    let wait = Duration::from_millis(2200);
    let services = Services { wait: Box::new(move |wanted| {
        std::thread::sleep(wait);
        if matches!(wanted, Wait::Timer(_)) { InteractionReply::Timer } else { InteractionReply::Boolean(1, true) }
    }), ..Services::default() };
    let sleep = Function::timer(|_| TimerCall::Start(Duration::ZERO));
    let confirm = Function::interaction(false, 1, false, |_| true, |_, _| Interaction::Pending(1));
    let mut script = Script::with(engine, vec![("sleep", sleep), ("confirm", confirm)], With { services, ..With::default() });
    let name = units("run");
    let mut run = |call| script.0.run(call, Duration::from_secs(1), &Cancellation::default());
    // A source waits for the answers that it left open, and its time holds for what it does with them.
    assert_eq!(run(Call::Source("confirm():next(function(yes) confirmed = yes end) function run() return confirmed and sleep():await() end")), Ok(Outcome::Loaded));
    assert_eq!(run(Call::Handler { name: &name, arguments: &[] }), Ok(done()));
    assert_eq!(run(Call::Source("confirm():next(function() while true do end end)")), Ok(Outcome::Terminal(Terminal::Deadline)));
}

pub fn a_source_is_refused_before_it_runs(engine: &dyn Engine) {
    let ran = Arc::new(AtomicUsize::new(0));
    // An error closes the runtime, so each source has its own.
    let load = |source: &str| {
        let count = ran.clone();
        let note = Function::gated(false, move |_| { count.fetch_add(1, Ordering::Relaxed); Gated::Refused });
        let limits = Limits { source_bytes: 128, ..Limits::default() };
        Script::with(engine, vec![("note", note)], With { limits, ..With::default() }).0.run(Call::Source(source), TIME, &Cancellation::default())
    };
    assert_eq!(load(&format!("note() {}", " ".repeat(121))), Ok(Outcome::Loaded));
    assert!(matches!(load(&format!("note() {}", " ".repeat(122))), Err(Error::Message(_))));
    assert!(matches!(load("note() x = = 1"), Err(Error::Syntax(error)) if error.contains("unexpected symbol near '='")));
    assert_eq!(ran.load(Ordering::Relaxed), 1);
}

pub fn the_compiler_says_what_it_refuses(engine: &dyn Engine) {
    assert_eq!(engine.check_syntax(b"\nerror('ran')"), Ok(None));
    assert_eq!(engine.check_syntax(b"\nx = = 1"), Ok(Some(br#"[string "..."]:2: unexpected symbol near '='"#.to_vec())));
    assert_eq!(engine.check_syntax(b"\x1bLuaT\0\x19\x93\r\n\x1a\n"), Ok(Some(b"attempt to load a binary chunk (mode is 't')".to_vec())));
}

pub fn a_panic_of_the_app_is_told_whatever_the_script_does(engine: &dyn Engine) {
    let functions = || vec![
        ("boom", Function::scalars(|_| -> Result<_, String> { panic!("injected panic of an app function") })),
        ("sleep", Function::timer(|_| TimerCall::Start(Duration::ZERO))),
    ];
    for source in ["boom()", "pcall(boom)", "xpcall(boom, function() end)", "coroutine.resume(coroutine.create(boom))",
        "coroutine.wrap(function() pcall(boom) end)()", "pcall(function() sleep():await() end)"] {
        let services = Services { wait: Box::new(|_| panic!("injected panic of an app wait")), ..Services::default() };
        let mut script = Script::with(engine, functions(), With { services, ..With::default() });
        script.load(&format!("function run() {source} return 'continued' end"));
        let outcome = script.0.run(Call::Handler { name: &units("run"), arguments: &[] }, TIME, &Cancellation::default());
        assert_eq!(outcome, Err(Error::Panic), "{source}");
    }
}

pub fn memory_ends_a_script_wherever_it_could_catch_the_error(engine: &dyn Engine) {
    let full = Outcome::Stopped(MEMORY_LABEL.into());
    let open = || Script::with(engine, Vec::new(), With { limits: Limits { memory_bytes: 4 << 20, ..Limits::default() }, ..With::default() });
    for body in [
        "string.rep('x', 1 << 26)",
        "pcall(string.rep, 'x', 1 << 26)",
        "xpcall(string.rep, function(reason) return reason end, 'x', 1 << 26)",
        "coroutine.resume(coroutine.create(function() return string.rep('x', 1 << 26) end))",
        "load(function() return string.rep('x', 1 << 26) end)",
        "local t = {} pcall(function() for i = 1, 1 << 24 do t[i] = {i} end end)",
        // Each invalid byte becomes the three bytes of U+FFFD on its way through a JS string.
        "local text = string.rep(string.char(255), 1 << 20) pcall(Error.create, text)",
    ] {
        assert_eq!(open().run(&format!("function run() {body} return 'continued' end")), full, "{body}");
    }
    assert_eq!(open().0.run(Call::Source("string.rep('x', 1 << 26)"), TIME, &Cancellation::default()), Ok(full));
}

pub fn garbage_makes_room_for_a_long_text(engine: &dyn Engine) {
    let limits = Limits { memory_bytes: 40 << 20, ..Limits::default() };
    let mut script = Script::with(engine, Vec::new(), With { limits, ..With::default() });
    // With 20 MiB in use no collection is due below the limit, so at some length of the garbage the long text finds no room.
    // The collection that makes it leaves the finalizer for later, which would fill it again.
    assert_eq!(script.run("function run()
        local kept, ended = {}, false
        for i = 1, 20 do kept[i] = string.rep('k', 1 << 20) end
        setmetatable({}, {__gc = function() for i = 1, 16 do string.rep('z', 1 << 20) end ended = true end})
        for garbage = 1, 20 do
            for i = 1, garbage do string.rep('x', 1 << 20) end
            assert(#string.rep('y', 6 << 20) == 6 << 20)
        end
        collectgarbage()
        return #kept == 20 and ended
    end"), done());
}

pub fn shared_memory_is_bounded_and_comes_back(engine: &dyn Engine) {
    let room = Arc::new(Room { limit: (20 << 20).into(), ..Room::default() });
    let used = || room.used();
    let open = || Script::with(engine, Vec::new(), With { limits: Limits { memory_bytes: 16 << 20, ..Limits::default() }, memory: Some(room.clone()), ..With::default() });
    let (mut first, mut second) = (open(), open());
    assert!(used() > 0);
    // Lua holds the text twice while it makes it.
    let keep = "function run() kept = string.rep('x', 7 << 20) return true end";
    assert_eq!(first.run(keep), done());
    assert!(used() > 7 << 20);
    // The second has room for it in its own limit, and not in the shared one.
    assert_eq!(second.run(keep), Outcome::Stopped(MEMORY_LABEL.into()));
    drop(second);
    drop(first);
    assert_eq!(used(), 0);
    assert_eq!(open().run(keep), done());
    assert_eq!(used(), 0);
}

pub fn what_packs_a_script_follows_the_setup(engine: &dyn Engine) {
    let source = "function run()
        local made, packed = pcall(string.dump, function() return 'unpacked' end)
        local chunk, message = load(made and packed or string.char(27) .. 'LuaT')
        return chunk and chunk() or tostring(made) .. ' ' .. tostring(message)
    end";
    for packed in [false, true] {
        let mut script = Script(engine.open(Setup { limits: Limits::default(), memory: None, modules: &[], functions: Vec::new(), packed,
            services: Services::default() }).unwrap());
        let expected = if packed && engine.about().bytecode { "unpacked" } else { "false attempt to load a binary chunk (mode is 't')" };
        assert_eq!(script.run(source), Outcome::Handler(text(expected)), "packed: {packed}");
    }
}

pub fn modules_and_the_clock_come_from_the_app(engine: &dyn Engine) {
    let asked = Arc::new(AtomicUsize::new(0));
    let seen = asked.clone();
    let services = Services { date: Box::new(move |read| { seen.fetch_add(1, Ordering::Relaxed); (read == DateRead::Now).then_some(12_345_678.0) }),
        ..Services::default() };
    let count = Function::scalars(|values| Ok(ScalarReturn::One(Scalar::Number(values.len() as f64)).into()));
    let mut script = Script(engine.open(Setup { limits: Limits::default(), memory: None, modules: &[("greeting", "return { text = 'hello' }")],
        functions: vec![("count", count)], packed: false, services }).unwrap());
    let started = Instant::now();
    assert_eq!(script.run("function run()
        local greeting = require('greeting')
        assert(greeting.text == 'hello' and require('greeting') == greeting)
        assert(not pcall(require, 'another') and count(1, nil, 3) == 3)
        local first = os.clock()
        assert(first >= 0 and os.clock() >= first)
        return os.time() == 12345
    end"), done());
    assert!(started.elapsed() < TIME);
    assert!(asked.load(Ordering::Relaxed) > 0);
}
