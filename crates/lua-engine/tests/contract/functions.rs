//! The functions of the app that end, raise, wait or answer later.
use super::*;
use risunest_lua_engine::{AsyncText, GateArgument, Gated, HostValue, Interaction, InteractionReply, Terminal, TimerCall, ValueLimits, VariableReturn, Wait, LIMIT_LABEL};
use std::{cell::{Cell, RefCell}, rc::Rc, time::Instant};

pub fn a_protected_decline_ends_the_script_at_once(engine: &dyn Engine) {
    for (name, function) in [
        ("hash", Function::gated(true, |_| Gated::Declined)),
        ("sleep", Function::timer(|_| TimerCall::Declined)),
        ("ask", Function::interaction(true, 1, false, |_| true, |_, _| Interaction::Declined)),
        ("answer", Function::async_text(1, |_, _| AsyncText::Declined)),
    ] {
        let mut script = Script::open(engine, vec![(name, function)]);
        let started = Instant::now();
        assert_eq!(script.run(&format!("function run() pcall({name}, 'x') while true do end end")), Outcome::Stopped(format!("lua-host:{name}")));
        assert!(started.elapsed() < TIME / 2);
    }
}

pub fn a_raised_message_can_be_caught(engine: &dyn Engine) {
    let parse = Function::gated(false, |arguments| match arguments.first() {
        Some(GateArgument::String(text)) if text.as_slice() == b"{" => Gated::Raised("Unexpected end of JSON input".into()),
        _ => Gated::Refused,
    });
    assert_eq!(Script::open(engine, vec![("parse", parse)]).run("function run() local ok, message = pcall(parse, '{') \
        assert(not ok and tostring(message):find('end of JSON', 1, true)) assert(select('#', parse('1')) == 0) return true end"), done());
}

pub fn replies_share_the_timer_queue_and_settle_by_number(engine: &dyn Engine) {
    let mut functions = vec![("sleep", Function::timer(|_| TimerCall::Start(Duration::ZERO)))];
    for (name, id) in [("input", 1), ("confirm", 2), ("search", 3), ("failed", 4), ("invalid", 5), ("ask", 6), ("pick", 7)] {
        functions.push((name, Function::interaction(false, 1, false, |_| true, move |_, _| Interaction::Pending(id))));
    }
    let replies = RefCell::new([
        InteractionReply::Boolean(2, false),
        InteractionReply::List(3, vec![units("two"), units("one")]),
        InteractionReply::Rejected(4, units("offline")),
        InteractionReply::Error(5, units("missing URL")),
        InteractionReply::Integer(7, 3),
        InteractionReply::Value(6, HostValue::Fields(vec![("success".into(), HostValue::Boolean(false)), ("result".into(), HostValue::List(vec![
            HostValue::List(vec![HostValue::Text(units("char")), HostValue::Text(units("하나"))]), HostValue::List(Vec::new())]))])),
        InteractionReply::Text(1, units("답")),
    ].into_iter());
    let services = Services { wait: Box::new(move |wait| match wait {
        Wait::Timer(_) | Wait::Interaction(Some(_)) => InteractionReply::Timer,
        Wait::Interaction(None) => replies.borrow_mut().next().unwrap_or(InteractionReply::Cancelled),
    }), ..Services::default() };
    let mut script = Script::with(engine, functions, With { services, ..With::default() });
    script.load(r#"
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
            return Promise.all({a, b, c, d, e, t, ask('key'), pick('key')}):next(function(values)
                local answer = values[7]
                assert(answer.success == false and #answer.result == 2 and #answer.result[2] == 0 and values[8] == 3)
                assert(table.concat(answer.result[1], ',') == 'char,하나')
                return trace .. ':' .. values[1] .. ':' .. type(values[2]) .. ':' .. tostring(values[2])
                    .. ':' .. table.concat(values[3], ',') .. ':' .. values[4] .. ':' .. values[5]
            end)
        end
    "#);
    for (name, result) in [("discard", "done"), ("run", "TCFI:답:boolean:false:two,one:offline:missing URL")] {
        assert_eq!(script.call(name, &[]), Outcome::Handler(text(result)));
    }
}

// The app reads the arguments before the key, as an async function that parses its input first does.
pub fn an_interaction_can_throw_or_refuse_after_it_read_its_arguments(engine: &dyn Engine) {
    let ask = Function::interaction(true, 2, false, |_| true, |arguments, _| match &arguments[1] {
        GateArgument::Nil => Interaction::Thrown(units("no prompt")),
        GateArgument::Number(_) => Interaction::Rejected(units("offline")),
        GateArgument::Boolean(_) => Interaction::Resolved(units("답")),
        _ => Interaction::Refused,
    });
    let tell = Function::interaction(false, 1, false, |_| false, |_, _| Interaction::Done);
    assert_eq!(Script::open(engine, vec![("ask", ask), ("tell", tell)]).run(r#"
        function run()
            assert(select('#', tell('key')) == 0)
            local thrown = ask('key'):catch(function(reason) return type(reason) .. ':' .. reason.message end)
            local rejected = ask('key', 1):catch(function(reason) return reason end)
            return Promise.all({thrown, rejected, ask('key', true), ask('key', 'x'):next(type)}):next(function(values)
                return table.concat(values, ',')
            end)
        end
    "#), Outcome::Handler(text("userdata:no prompt,offline,답,nil")));
}

// Without an open call it goes on at once. With one the app may look for the answer first, though it has started no timer.
pub fn a_script_gives_way_while_a_call_is_open(engine: &dyn Engine) {
    let asked = Rc::new(Cell::new(0));
    let count = asked.clone();
    let services = Services { wait: Box::new(move |wanted| {
        assert!(matches!(wanted, Wait::Interaction(Some(_))), "{wanted:?}");
        if count.replace(count.get() + 1) < 2 { InteractionReply::Timer } else { InteractionReply::Boolean(1, true) }
    }), ..Services::default() };
    let confirm = Function::interaction(false, 1, false, |_| true, |_, _| Interaction::Pending(1));
    let answer = Script::with(engine, vec![("confirm", confirm)], With { services, ..With::default() }).run("
        function run()
            coroutine.yield()
            local answer
            confirm('key'):next(function(value) answer = value end)
            while answer == nil do coroutine.yield() end
            return answer
        end
    ");
    assert_eq!((answer, asked.get()), (done(), 3));
}

// The app forgets what a run asked when that run is over.
pub fn a_source_ends_with_the_answers_to_the_calls_it_left_open(engine: &dyn Engine) {
    let run = |source: &str| {
        let open = Rc::new(RefCell::new(Vec::new()));
        let (asked, waiting) = (open.clone(), open.clone());
        let sequence = Cell::new(0);
        let picture = Function::interaction(true, 1, false, |_| true, move |arguments, _| {
            let GateArgument::String(name) = &arguments[0] else { return Interaction::Refused };
            sequence.set(sequence.get() + 1);
            asked.borrow_mut().push((sequence.get(), units(&String::from_utf8_lossy(name))));
            Interaction::Pending(sequence.get())
        });
        // The last call is answered first.
        let services = Services { wait: Box::new(move |wait| match wait {
            Wait::Timer(_) => InteractionReply::Timer,
            Wait::Interaction(_) => waiting.borrow_mut().pop().map_or(InteractionReply::Cancelled, |(id, name)| InteractionReply::Text(id, name)),
        }), ..Services::default() };
        let functions = vec![("picture", picture), ("sleep", Function::timer(|_| TimerCall::Start(Duration::ZERO)))];
        let mut script = Script::with(engine, functions, With { services, ..With::default() });
        script.load(source);
        let left = open.take().len();
        (left, script.call("run", &["key"]))
    };
    assert_eq!(run("
        trace = ''
        local function note(found) trace = trace .. found .. ' ' end
        for _, name in ipairs({ 'a', 'b' }) do picture(name):next(note) end
        picture('first'):next(function() return picture('later') end):next(note)
        Promise.resolve():next(function() return picture('job') end):next(note)
        function run(id) sleep(id):await() return trace end
    "), (0, Outcome::Handler(text("job later b a "))));
    // One call is open when the source ends, and the app drops it with the run.
    assert_eq!(run("
        count = 0
        local function again() picture('next'):next(function() count = count + 1 again() end) end
        again()
        function run(id) sleep(id):await() return count end
    "), (1, Outcome::Handler(Scalar::Number(256.0))));
}

pub fn a_cancelled_wait_ends_the_script(engine: &dyn Engine) {
    let pending = || Function::interaction(false, 1, false, |_| true, |_, _| Interaction::Pending(1));
    let cancelled = || Function::interaction(false, 1, false, |_| true, |_, _| Interaction::Cancelled);
    let answer = || Function::async_text(1, |_, _| AsyncText::Cancelled);
    for function in [pending(), cancelled(), answer()] {
        let mut script = Script::open(engine, vec![("input", function)]);
        assert_eq!(script.run("function run() pcall(function() input('key'):catch(function() end):await() end) return 'continued' end"),
            Outcome::Terminal(Terminal::Cancelled));
    }
}

pub fn lists_obey_one_byte_budget_after_the_key_check(engine: &dyn Engine) {
    // The key and two 63-byte choices fit exactly, with enough room for a separate boolean result.
    let values = ValueLimits { utf8_bytes: 128, ..ValueLimits::default() };
    let offered = Rc::new(Cell::new(None));
    let choices = offered.clone();
    let pick = Function::interaction(false, 1, true, |key| matches!(key, GateArgument::String(key) if key.as_slice() == b"ok"),
        move |_, items| {
            choices.set(Some(items.map_or(0, |items| items.len())));
            Interaction::Done
        });
    let mut script = Script::with(engine, vec![("pick", pick)], With { limits: Limits { values, ..Limits::default() }, ..With::default() });
    script.load("function run(key, suffix) local t = string.rep('한', 21) pick(key, {t, t .. suffix}) return true end");
    assert_eq!(script.call("run", &["no", "x"]), done());
    assert_eq!(offered.get(), None);
    assert_eq!(script.call("run", &["ok", ""]), done());
    assert_eq!(offered.take(), Some(2));
    assert_eq!(script.call("run", &["ok", "x"]), Outcome::Stopped(LIMIT_LABEL.into()));
    assert_eq!(offered.get(), None);
}

pub fn an_async_text_stops_the_clock(engine: &dyn Engine) {
    let answer = Function::async_text(2, |arguments, options| {
        if arguments[0] != GateArgument::String(b"key".to_vec()) { return AsyncText::Refused; }
        std::thread::sleep(Duration::from_millis(1200));
        let streaming = options.property("streaming").unwrap().and_then(|value| value.as_scalar());
        match (&arguments[1], streaming) {
            (GateArgument::String(prompt), Some(Scalar::Boolean(true))) => AsyncText::Resolved(units(&format!("{}!", String::from_utf8_lossy(prompt)))),
            (_, None) if options.is_undefined() => AsyncText::Rejected(units("no options")),
            _ => AsyncText::Refused,
        }
    });
    let mut script = Script::open(engine, vec![("answer", answer)]);
    script.load("function run()
        assert(answer('another', 'x', {}):await() == nil)
        return answer('key', '답', { streaming = true }):await() .. ':' .. answer('key', 'x'):catch(function(reason) return reason end):await()
    end");
    let outcome = script.0.run(Call::Handler { name: &units("run"), arguments: &[] }, Duration::from_secs(1), &Cancellation::default());
    assert_eq!(outcome, Ok(Outcome::Handler(text("답!:no options"))));
}

pub fn an_error_arrives_through_all_that_stands_between(engine: &dyn Engine) {
    let functions = vec![("refuse", Function::scalars(|_| Err("the app says no".into()))), ("take", Function::values(|_| Ok(VariableReturn::NoValues)))];
    assert_eq!(Script::open(engine, functions).run(r#"
        local object = {}
        local errors = {
            [function() refuse() end] = 'the app says no',
            [function() error('the script says no') end] = 'the script says no',
            [function() return nil + 1 end] = 'attempt to perform arithmetic',
            [function() error(object) end] = object,
        }
        -- The engine calls the script while it reads the argument, and makes an error of its own of a table.
        local function reading(f) take({[setmetatable({}, {__tostring = f})] = 1}) end
        local ways = {
            function(f) return f() end,
            function(f) return coroutine.wrap(f)() end,
            function(f) local ok, why = coroutine.resume(coroutine.create(f)) assert(not ok) error(why, 0) end,
            function(f) return (('x'):gsub('x', f)) end,
            function(f) table.sort({3, 2, 1}, f) end,
            function(f) return setmetatable({}, {__index = f}).x end,
            function(f) local closed <close> = setmetatable({}, {__close = f}) end,
            reading,
            function(f) for _ in f do end end,
        }
        function run()
            for raise, expected in pairs(errors) do for a, outer in ipairs(ways) do for b, inner in ipairs(ways) do
                local ok, why = pcall(outer, function() return inner(raise) end)
                local arrived
                if expected == object then arrived = why == object or outer == reading or inner == reading else arrived = tostring(why):find(expected, 1, true) end
                if ok or not arrived then error(a .. ' ' .. b .. ' ' .. tostring(why)) end
            end end end
            return true
        end"#), done());
}
