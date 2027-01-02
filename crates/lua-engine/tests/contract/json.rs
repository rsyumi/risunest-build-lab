//! `json.encode` and `json.decode` of the library that the app hands over. An engine may answer calls itself, and a script
//! must not be able to tell. `json.lua` beside this file compares it with the library alone.
use super::*;
use risunest_lua_engine::{Terminal, MEMORY_LABEL};
use std::time::Instant;

pub const MODULES: &[(&str, &str)] = &[("json", include_str!("../../../../public/lua/json.lua"))];

fn compared(engine: &dyn Engine, part: &str) {
    let limits = Limits { memory_bytes: 64 << 20, ..Limits::default() };
    let mut script = Script::with(engine, Vec::new(), With { limits, modules: MODULES, ..With::default() });
    script.load(include_str!("json.lua"));
    assert_eq!(script.call(part, &[]), done(), "{part}");
}

pub fn the_engine_answers_ordinary_json_as_the_library_does(engine: &dyn Engine) { compared(engine, "plain"); }

pub fn the_library_gets_all_other_json(engine: &dyn Engine) { compared(engine, "odd"); }

pub fn json_by_chance_is_the_same(engine: &dyn Engine) { compared(engine, "by_chance"); }

pub fn what_a_script_replaced_reaches_the_library(engine: &dyn Engine) { compared(engine, "replaced"); }

pub fn a_finalizer_can_change_what_is_encoded(engine: &dyn Engine) { compared(engine, "finalizers_in_encode"); }

pub fn a_finalizer_can_decode_in_a_decode(engine: &dyn Engine) { compared(engine, "finalizers_in_decode"); }

pub fn a_long_json_call_stops_in_its_middle(engine: &dyn Engine) {
    for (what, source) in [
        ("encode", "local list = {} for i = 1, 1 << 20 do list[i] = i end function run() return #json.encode(list) > 0 end"),
        // A table that had a million places, two hundred times.
        ("encode empty places", "local list, places = {}, {} for i = 1, 1 << 20 do places[i] = i end for i = 1, 1 << 20 do places[i] = nil end
            for i = 1, 200 do list[i] = places end function run() return #json.encode(list) == 601 end"),
        ("encode one text", "local text = string.rep('\"', 1 << 22) function run() return #json.encode(text) == 2 * #text + 2 end"),
        ("decode", "local text = '[' .. string.rep('123456,', 1 << 20) .. '1]' function run() return #json.decode(text) > 0 end"),
        ("decode spaces", "local text = '[' .. string.rep(' ', 1 << 25) .. '1]' function run() return json.decode(text)[1] == 1 end"),
    ] {
        let run = |time: Duration| {
            let limits = Limits { memory_bytes: 256 << 20, ..Limits::default() };
            let mut script = Script::with(engine, Vec::new(), With { limits, modules: MODULES, ..With::default() });
            script.load(&format!("json = require('json') {source}"));
            let started = Instant::now();
            let outcome = script.0.run(Call::Handler { name: &units("run"), arguments: &[] }, time, &Cancellation::default());
            (outcome, started.elapsed())
        };
        // Something else can hold up any of the runs, so the fastest counts.
        let mut whole = (0..3).map(|_| { let (outcome, taken) = run(TIME); assert_eq!(outcome, Ok(done()), "{what}"); taken }).min().unwrap();
        let stopped = (0..10).any(|_| {
            let (outcome, taken) = run(whole / 4);
            if outcome == Ok(done()) { whole = taken; }
            outcome == Ok(Outcome::Terminal(Terminal::Deadline)) && taken < whole * 3 / 4
        });
        assert!(stopped, "{what}: a call of {whole:?} did not stop after a quarter of that");
    }
}

// For growing limits, so some of the calls are refused memory in their middle.
pub fn json_takes_no_more_memory_than_the_library(engine: &dyn Engine) {
    let run = |library: &str, call: &str, limit: usize| {
        let room = Arc::new(Room { limit: usize::MAX.into(), ..Room::default() });
        let limits = Limits { memory_bytes: limit, ..Limits::default() };
        let mut script = Script::with(engine, Vec::new(), With { limits, memory: Some(room.clone()), modules: MODULES, ..With::default() });
        let prepared = script.0.run(Call::Source(&format!("local json, list = {library}, {{}}
            local item = '{{\"text\":\"' .. string.rep('a \\\\\"line\\\\\"\\\\n', 20) .. '\"}}'
            local long, text = string.rep('x', 1 << 20), '[' .. string.rep(item, 2000, ',') .. ']'
            for i = 1, 2000 do list[i] = {{ text = string.rep('a \"line\"\\n', 20) }} end
            -- The circle is not with the first table and not with the last.
            local circle = {{ long }}
            circle[2] = {{ circle }}
            collectgarbage()
            function encode() return json.encode(list) == text end
            function encode_text() return #json.encode(long) == #long + 2 end
            function encode_circle() return not pcall(json.encode, {{ circle }}) end
            function decode() return #json.decode(text) == 2000 end")), TIME, &Cancellation::default());
        let outcome = prepared.map(|prepared| if prepared == Outcome::Loaded { script.call(call, &[]) } else { Outcome::Loaded }).unwrap();
        drop(script);
        assert_eq!(room.used(), 0, "{call} within {limit} bytes");
        outcome
    };
    for call in ["encode", "encode_text", "encode_circle", "decode"] {
        // The first limit that is enough, and how many calls before it ran out of memory.
        let needed = |library: &str| {
            let mut refused = 0;
            let limit = (2 << 20..32 << 20).step_by(128 << 10).find(|limit| {
                let outcome = run(library, call, *limit);
                refused += usize::from(outcome == Outcome::Stopped(MEMORY_LABEL.into()));
                outcome == done()
            });
            (limit.unwrap_or(usize::MAX), refused)
        };
        let ((own, refused), (library, _)) = (needed("require('json')"), needed("loadfile('json.lua')()"));
        // The library works behind the engine when there is a circle, and may not find a place for its texts where the engine
        // had the one long text.
        let more = if call == "encode_circle" { 1 << 20 } else { 0 };
        assert!(refused > 2 && own <= library + more, "{call}: {own} bytes after {refused}, and {library} in the library");
    }
}

pub fn a_circle_behind_a_long_text_can_be_caught(engine: &dyn Engine) {
    let limits = Limits { memory_bytes: 256 << 20, ..Limits::default() };
    let mut script = Script::with(engine, Vec::new(), With { limits, modules: MODULES, ..With::default() });
    script.load("local json, list = require('json'), { string.rep('x', 3 << 20) } list[2] = list
        function encode() local ok, told = pcall(json.encode, list) return told == 'json.lua:64: circular reference' and not ok end");
    assert_eq!(script.call("encode", &[]), done());
}
