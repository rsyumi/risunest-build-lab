//! What a value looks like after a promise, as the page and its worker recorded it.
use super::*;
use risunest_lua_engine::{GateArgument, Interaction, InteractionReply, ScalarReturn, ValueLimits};
use serde_json::{json, Value as Json};
use std::{cell::{Cell, RefCell}, collections::VecDeque, rc::Rc};

/// Runs `code` after `prefix` as a script with one `onStart`, whose `seen` and `answer` are the host functions of the
/// recorder in `benchmarks/rust-core-oracles/lua-promises.oracle.test.ts`.
fn recorded_script(engine: &dyn Engine, prefix: &str, code: &str) -> Json {
    let line_ends = |text: &str| text.replace("\r\n", "\n");
    let limits = Limits { memory_bytes: 64 << 20, source_bytes: 1 << 20, values: ValueLimits { depth: 128, nodes: 1 << 20, utf8_bytes: 16 << 20 } };
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = seen.clone();
    let waiting = Rc::new(RefCell::new(VecDeque::new()));
    let (asked, count) = (waiting.clone(), Cell::new(0));
    let functions = vec![
        ("seen", Function::scalars(move |values| {
            if let Some(Scalar::String(text)) = values.first() { sink.borrow_mut().push(text.clone()); }
            Ok(ScalarReturn::NoValues.into())
        })),
        ("answer", Function::interaction(true, 1, false, |_| true, move |arguments, _| {
            let GateArgument::String(word) = &arguments[0] else { return Interaction::Refused };
            count.set(count.get() + 1);
            asked.borrow_mut().push_back((count.get(), units(&String::from_utf8_lossy(word))));
            Interaction::Pending(count.get())
        })),
    ];
    let services = Services { wait: Box::new(move |_| waiting.borrow_mut().pop_front()
        .map_or(InteractionReply::Cancelled, |(id, word)| InteractionReply::Text(id, word))), ..Services::default() };
    let json = line_ends(include_str!("../../../../public/lua/json.lua"));
    let mut runtime = engine.open(Setup { limits, memory: None, modules: &[("json", &json)], functions, packed: false, services }).unwrap();
    let wrapper = line_ends(include_str!("../../../../src/ts/process/luaCodeWrapper.ts"));
    let template = wrapper.split('`').nth(1).unwrap().replace("${code}", &format!("{prefix}{code}"));
    let mut outcome = runtime.run(Call::Source(&template), TIME, &Cancellation::default());
    if outcome == Ok(Outcome::Loaded) {
        outcome = runtime.run(Call::Handler { name: &units("onStart"), arguments: &[&units("key")] }, TIME, &Cancellation::default());
    }
    let named = |text: &str| text.replace("[string \"invocation\"]:", "[string \"...\"]:");
    let seen = seen.borrow().iter().map(|line| named(line)).collect::<Vec<_>>();
    match outcome {
        Ok(Outcome::Handler(Scalar::Boolean(value))) => json!({ "seen": seen, "value": value }),
        Ok(Outcome::Handler(_)) => json!({ "seen": seen, "value": null }),
        Ok(Outcome::Failed(text)) => {
            let text = text.split("\nstack traceback").next().unwrap();
            let text = text.strip_prefix("runtime error: ").or_else(|| text.strip_prefix("syntax error: ")).unwrap_or(text);
            json!({ "seen": seen, "failed": named(text) })
        }
        other => panic!("{other:?}"),
    }
}

// Where the page and its worker differ the worker decides, which is what runs a chat's scripts, but for what only the page
// completes.
pub fn values_and_promises_act_as_the_recorded_scripts_did(engine: &dyn Engine) {
    const PAGE: [&str; 4] = ["copy-is-taken-at-once", "create-fails", "resolver-is-kept", "helper-forgotten-while-loading"];
    let cases: Json = serde_json::from_str(include_str!("../../../../tests/fixtures/rust-core/lua/promises.cases.json")).unwrap();
    let recorded: Json = serde_json::from_str(include_str!("../../../../tests/fixtures/rust-core/lua/promises.expected.json")).unwrap();
    let (cases, recorded) = (cases["cases"].as_array().unwrap(), recorded["cases"].as_array().unwrap());
    assert_eq!(cases.len(), recorded.len());
    let prefix = cases[0]["code"].as_str().unwrap();
    let mut different = Vec::new();
    for (case, recorded) in cases.iter().zip(recorded).skip(1) {
        let id = case["id"].as_str().unwrap();
        assert_eq!(recorded["id"], id);
        let actual = recorded_script(engine, prefix, case["code"].as_str().unwrap());
        let source = if PAGE.contains(&id) { "page" } else { "worker" };
        let mut expected = recorded["result"].get("both").unwrap_or(&recorded["result"][source]).clone();
        if id == "never-settles" {
            expected = json!({ "seen": expected["seen"], "failed": "the script waits for a promise that nothing settles" });
        }
        // Only a boolean leaves the invocation as itself.
        if expected.get("value").is_some_and(|value| !value.is_boolean()) { expected["value"] = Json::Null; }
        if actual != expected { different.push(format!("{id}\n  engine   {actual}\n  recorded {expected}")); }
    }
    assert!(different.is_empty(), "{} of {}:\n{}", different.len(), cases.len() - 1, different.join("\n"));
}
