use super::*;

fn finish(runtime: &mut Runtime) -> Step {
    for _ in 0..1_000_000 {
        let step = runtime.step();
        if step != Step::Suspended { return step; }
    }
    panic!("Wasmoon profile test did not finish within scheduler bound");
}

#[test]
fn a_protected_decline_ends_the_invocation_at_once() {
    let mut runtime = Runtime::new(Limits::default()).unwrap();
    runtime.install_wasmoon_profile(&[]).unwrap();
    runtime.register_unsupported("hash", true, |_| true).unwrap();
    runtime.start_ignoring_result("function callListenMain() pcall(hash, 'x') while true do end end",
        Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(&mut runtime), Step::IgnoredComplete);
    let empty: [u16; 0] = [];
    let started = Instant::now();
    runtime.start_listener([&empty; 4], Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(&mut runtime), Step::Terminal(Terminal::Cancelled));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(runtime.declined().as_deref(), Some("lua-host:hash"));
}

// A gate that raises gives the Lua error to the caller, which may catch it, and declines nothing.
#[test]
fn a_raising_gate_gives_its_error_to_lua() {
    let mut runtime = Runtime::new(Limits::default()).unwrap();
    runtime.install_wasmoon_profile(&[]).unwrap();
    runtime.register_gated("parse", false, |arguments| match arguments.first() {
        Some(GateArgument::String(text)) if text.as_slice() == b"{" => Gated::Raised("Unexpected end of JSON input"),
        _ => Gated::Refused,
    }).unwrap();
    runtime.start_ignoring_result("function callListenMain() local ok, message = pcall(parse, '{') \
        assert(not ok and tostring(message):find('end of JSON', 1, true)) assert(parse('1') == nil) end",
        Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(&mut runtime), Step::IgnoredComplete);
    let empty: [u16; 0] = [];
    runtime.start_listener([&empty; 4], Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(&mut runtime), Step::ListenerComplete(None));
    assert_eq!(runtime.declined().as_deref(), None);
}

#[test]
fn an_allocation_failure_is_declined_wherever_lua_could_catch_it() {
    let empty: [u16; 0] = [];
    let runtime = || {
        let mut runtime = Runtime::new(Limits { memory_bytes: 4 << 20, ..Limits::default() }).unwrap();
        runtime.install_wasmoon_profile(&[]).unwrap();
        runtime
    };
    let listeners = [
        "pcall(string.rep, 'x', 1 << 26)",
        "xpcall(string.rep, function(reason) return reason end, 'x', 1 << 26)",
        "coroutine.resume(coroutine.create(function() return string.rep('x', 1 << 26) end))",
        "load(function() return string.rep('x', 1 << 26) end)",
        // Each invalid byte becomes three bytes of U+FFFD in `js_text`, a Rust callback that reports the failure as an
        // error value.
        "local text = string.rep(string.char(255), 1 << 20) pcall(Error.create, text)",
    ];
    let mut outcomes = listeners.iter().map(|listener| {
        let mut runtime = runtime();
        runtime.start_ignoring_result(&format!("function callListenMain() {listener} return 'continued' end"),
            Duration::from_secs(5), Cancellation::default()).unwrap();
        assert_eq!(finish(&mut runtime), Step::IgnoredComplete);
        runtime.start_listener([&empty; 4], Duration::from_secs(5), Cancellation::default()).unwrap();
        let ended = matches!(finish(&mut runtime), Step::Terminal(Terminal::Cancelled));
        (*listener, runtime.declined(), ended)
    }).collect::<Vec<_>>();
    // Uncaught at the top level.
    let top = "string.rep('x', 1 << 26)";
    let mut runtime = runtime();
    runtime.start_ignoring_result(top, Duration::from_secs(5), Cancellation::default()).unwrap();
    let failed = matches!(finish(&mut runtime), Step::Failed(_));
    outcomes.push((top, runtime.declined(), failed));
    let expected = listeners.iter().chain([&top]).map(|source| (*source, Some("lua-memory".to_owned()), true)).collect::<Vec<_>>();
    assert_eq!(outcomes, expected);
}

#[test]
fn the_catching_functions_name_their_argument_errors_as_the_standard_ones_do() {
    let source = "local messages = {}
        for _, call in ipairs({ function() return pcall() end, function() return xpcall() end,
            function() return coroutine.resume() end, function() return load() end }) do
            local ok, message = pcall(call)
            -- The position names the prelude here.
            messages[#messages + 1] = tostring(ok) .. ' ' .. message:gsub('^.-:%d+: ', '')
        end
        return table.concat(messages, '|')";
    let run = |wasmoon: bool| {
        let mut runtime = Runtime::new(Limits::default()).unwrap();
        if wasmoon { runtime.install_wasmoon_profile(&[]).unwrap(); }
        runtime.start(source, Duration::from_secs(5), Cancellation::default()).unwrap();
        finish(&mut runtime)
    };
    let standard = run(false);
    assert!(matches!(&standard, Step::Complete(Json::String(text)) if text.matches("false bad argument").count() == 4), "{standard:?}");
    assert_eq!(run(true), standard);
}

fn units(text: &str) -> Vec<u16> { text.encode_utf16().collect() }

#[test]
fn interaction_replies_share_the_timer_queue_and_settle_by_id() {
    let mut runtime = Runtime::new(Limits::default()).unwrap();
    runtime.install_wasmoon_profile(&[]).unwrap();
    runtime.register_timer("sleep", |_| TimerCall::Start(Duration::ZERO), |_| Waited::Cancelled).unwrap();
    for (name, id) in [("input", 1), ("confirm", 2), ("search", 3), ("failed", 4), ("invalid", 5), ("ask", 6)] {
        runtime.register_interaction(name, false, 1, false, |_| true, move |_, _| Interaction::Pending(id)).unwrap();
    }
    let replies = RefCell::new([
        InteractionReply::Boolean(2, false),
        InteractionReply::List(3, vec![units("two"), units("one")]),
        InteractionReply::Rejected(4, units("offline")),
        InteractionReply::Error(5, units("missing URL")),
        InteractionReply::Value(6, HostValue::Fields(vec![("success", HostValue::Boolean(false)), ("result", HostValue::List(vec![
            HostValue::List(vec![HostValue::Text(units("char")), HostValue::Text(units("하나"))]), HostValue::List(Vec::new())]))])),
        InteractionReply::Text(1, units("답")),
    ].into_iter());
    runtime.register_interaction_wait(move |due| {
        if due.is_some() { return InteractionReply::Timer; }
        replies.borrow_mut().next().unwrap_or(InteractionReply::Cancelled)
    }).unwrap();
    runtime.start_ignoring_result(r#"
        function discard()
            stale = input('key'):next(function() error('late callback') end)
            return 'done'
        end
        function run()
            local trace = ''
            local function mark(label)
                return function(value) trace = trace .. label return value end
            end
            local a = input('key'):next(mark('I'))
            local b = confirm('key'):next(mark('C'))
            local c = search('key')
            local d = failed('key'):catch(mark('F'))
            local e = invalid('key'):catch(function(reason) return reason.message end)
            local t = sleep('key'):next(mark('T'))
            return Promise.all({a, b, c, d, e, t, ask('key')}):next(function(values)
                local answer = values[7]
                assert(answer.success == false and #answer.result == 2 and #answer.result[2] == 0)
                assert(table.concat(answer.result[1], ',') == 'char,하나')
                return trace .. ':' .. values[1] .. ':' .. type(values[2]) .. ':' .. tostring(values[2])
                    .. ':' .. table.concat(values[3], ',') .. ':' .. values[4] .. ':' .. values[5]
            end)
        end
    "#, Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(&mut runtime), Step::IgnoredComplete);
    for (name, result) in [("discard", "done"), ("run", "TCFI:답:boolean:false:two,one:offline:missing URL")] {
        runtime.start_handler(&units(name), &[], Duration::from_secs(5), Cancellation::default()).unwrap();
        assert_eq!(finish(&mut runtime), Step::ScalarComplete(Scalar::String(result.into())));
    }
}

// The host reads the arguments before the key, as an async function that parses its input first does.
#[test]
fn an_interaction_can_throw_or_refuse_after_it_read_its_arguments() {
    let mut runtime = Runtime::new(Limits::default()).unwrap();
    runtime.install_wasmoon_profile(&[]).unwrap();
    runtime.register_interaction("ask", true, 2, false, |_| true, |args, _| match &args[1] {
        GateArgument::Nil => Interaction::Thrown(units("no prompt")),
        _ => Interaction::Refused,
    }).unwrap();
    runtime.start_ignoring_result(r#"
        function run()
            local thrown = ask('key'):catch(function(reason) return type(reason) .. ':' .. reason.message end)
            return Promise.all({thrown, ask('key', 'x'):next(type)}):next(function(values) return table.concat(values, ',') end)
        end
    "#, Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(&mut runtime), Step::IgnoredComplete);
    runtime.start_handler(&units("run"), &[], Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(&mut runtime), Step::ScalarComplete(Scalar::String("userdata:no prompt,nil".into())));
}

#[test]
fn interaction_cancellation_retires_the_vm() {
    let mut runtime = Runtime::new(Limits::default()).unwrap();
    runtime.install_wasmoon_profile(&[]).unwrap();
    runtime.register_interaction("input", false, 1, false, |_| true, |_, _| Interaction::Pending(1)).unwrap();
    runtime.register_interaction_wait(|_| InteractionReply::Cancelled).unwrap();
    runtime.start_ignoring_result("function run() return input('key'):catch(function() return 'continued' end) end",
        Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(&mut runtime), Step::IgnoredComplete);
    runtime.start_handler(&units("run"), &[], Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(&mut runtime), Step::Terminal(Terminal::Cancelled));
    assert!(runtime.declined().is_none());
    assert!(runtime.start_handler(&units("run"), &[], Duration::from_secs(5), Cancellation::default()).is_err());
}

#[test]
fn interaction_lists_obey_one_byte_budget_after_the_key_check() {
    // The key and two 63-byte choices fit exactly, with enough room for a separate boolean result.
    let values = ValueLimits { utf8_bytes: 128, ..ValueLimits::default() };
    let mut runtime = Runtime::new(Limits { values, ..Limits::default() }).unwrap();
    runtime.install_wasmoon_profile(&[]).unwrap();
    let offered = Rc::new(Cell::new(None));
    let choices = offered.clone();
    runtime.register_interaction("pick", false, 1, true,
        |args| matches!(args.first(), Some(GateArgument::String(key)) if key.as_slice() == b"ok"),
        move |_, items| {
            choices.set(Some(items.map_or(0, |items| items.len())));
            Interaction::Done
        }).unwrap();
    runtime.start_ignoring_result("function run(key, suffix) local t = string.rep('한', 21) pick(key, {t, t .. suffix}) return true end",
        Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(&mut runtime), Step::IgnoredComplete);
    runtime.start_handler(&units("run"), &[&units("no"), &units("x")], Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(&mut runtime), Step::ScalarComplete(Scalar::Boolean(true)));
    assert_eq!(offered.get(), None);
    runtime.start_handler(&units("run"), &[&units("ok"), &units("")], Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(&mut runtime), Step::ScalarComplete(Scalar::Boolean(true)));
    assert_eq!(offered.take(), Some(2));
    runtime.start_handler(&units("run"), &[&units("ok"), &units("x")], Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(&mut runtime), Step::Terminal(Terminal::Cancelled));
    assert_eq!(offered.get(), None);
    assert_eq!(runtime.declined().as_deref(), Some("lua-host-limit"));
}

// `res = await getFunction(name)(...)`: the first result, nil for a missing global or a table, and an error for a value
// that is not a function.
#[test]
fn a_handler_receives_its_arguments_and_completes_with_its_first_result() {
    let mut runtime = Runtime::new(Limits::default()).unwrap();
    runtime.install_wasmoon_profile(&[]).unwrap();
    runtime.start_ignoring_result("function run(id, data) return id .. ':' .. data, 'ignored' end function table_result() return {} end value = 1",
        Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(&mut runtime), Step::IgnoredComplete);
    let mut handler = |name: &str, arguments: &[&str]| {
        let arguments = arguments.iter().map(|argument| units(argument)).collect::<Vec<_>>();
        let arguments = arguments.iter().map(Vec::as_slice).collect::<Vec<_>>();
        runtime.start_handler(&units(name), &arguments, Duration::from_secs(5), Cancellation::default()).unwrap();
        finish(&mut runtime)
    };
    assert_eq!(handler("run", &["key", "data"]), Step::ScalarComplete(Scalar::String("key:data".into())));
    assert_eq!(handler("missing", &["key"]), Step::ScalarComplete(Scalar::Nil));
    assert_eq!(handler("table_result", &["key"]), Step::ScalarComplete(Scalar::Nil));
    assert!(matches!(handler("value", &["key"]), Step::Failed(_)));
    assert_eq!(handler("run", &["again", ""]), Step::ScalarComplete(Scalar::String("again:".into())));
}

#[test]
fn card_code_has_no_bytecode_dump_and_a_collect_only_collector() {
    let mut runtime = Runtime::new(Limits::default()).unwrap();
    runtime.start("assert(string.dump == nil)
        for _, option in ipairs({ 'stop', 'restart', 'count', 'step', 'isrunning', 'incremental', 'generational', 'setpause' }) do
            assert(not pcall(collectgarbage, option), option)
        end
        assert(collectgarbage() == 0 and collectgarbage('collect') == 0)", Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(&mut runtime), Step::Complete(Json::Null));
}

// The panic retires the VM before it resumes into Lua, so no catching function lets card code continue.
#[test]
fn a_host_panic_retires_the_vm_even_when_card_code_catches_it() {
    for catch in ["pcall(boom)", "xpcall(boom, function() end)", "coroutine.resume(coroutine.create(boom))",
        "coroutine.wrap(function() pcall(boom) end)()"] {
        let mut runtime = Runtime::new(Limits::default()).unwrap();
        runtime.register_scalar("boom", |_, _| -> Result<ScalarReturn, String> { panic!("injected Lua host panic") }).unwrap();
        runtime.start(&format!("{catch} return 'continued'"), Duration::from_secs(5), Cancellation::default()).unwrap();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| finish(&mut runtime)));
        assert!(runtime.panicked(), "{catch}");
        assert!(!matches!(outcome, Ok(Step::Complete(_))), "{catch}: card code continued");
        assert!(runtime.start("return 1", Duration::from_secs(5), Cancellation::default()).is_err(), "{catch}");
    }
}
