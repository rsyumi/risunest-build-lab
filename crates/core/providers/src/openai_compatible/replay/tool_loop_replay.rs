//! Replays the committed TypeScript tool loops (`tests/fixtures/rust-core/providers/tools/openai.*.json`) through
//! [`ChatToolLoop`].

use super::*;
use crate::common::js::{self, J};
use crate::common::owner::MALFORMED_ARGUMENTS;
use crate::common::tool_loop_kit::{assert_declines_before_tools, assert_fresh_call, assert_loops, compare_loop, drive, expected, history_entry, record_of, with_follow_up, Event, Pin, HTTP_ERROR};
use crate::openai_compatible::tool_loop::{ChatLoopOptions, ChatToolLoop};

const TOOL_CASES: &[u8] = include_bytes!("../../../../../../tests/fixtures/rust-core/providers/tools/openai.cases.json");
const TOOL_EXPECTED: &[u8] = include_bytes!("../../../../../../tests/fixtures/rust-core/providers/tools/openai.expected.json");

const PINS: &[Pin] = &[
    // V8 words this `JSON.parse` failure in its own way; the machine feeds back the fixed message.
    Pin::Message {
        id: "arguments-second-call-single-quoted",
        ts: "SyntaxError: Expected property name or '}' in JSON at position 1 (line 1 column 2)",
        rust: MALFORMED_ARGUMENTS,
    },
    Pin::EmptyFollowUp,
];

/// The case's machine, built the way the request path builds it after `alter` changes the request body.
fn machine(fixture: &Jv, entry: &Jv, result: &Jv, alter: &dyn Fn(&mut J), b: &Budget) -> ChatToolLoop {
    let id = entry.need("id").string();
    let prepared = prepare(fixture, entry, result.need("model"), b);
    let mut decode = |marker: &Text| -> Result<Option<DecodedToolCall>, Error> {
        let Some(found) = history_entry(entry, marker, b) else { return Ok(None) };
        let call = found.need("call");
        Ok(Some(DecodedToolCall {
            id: call.need("id").text(b),
            name: call.need("name").text(b),
            arguments: call.get("arg").map_or(risunest_ir::Value::Undefined, |arg| to_value(arg, b)),
            response_texts: found.need("response").list().iter().filter(|item| item.need("type").string() == "text").map(|item| item.need("text").text(b)).collect(),
        }))
    };
    let mut built = build_with(&prepared, &mut decode, b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
    alter(&mut built.body);
    let options = ChatLoopOptions {
        tool_names: prepared.call.tools.iter().map(|tool| match &tool.name { risunest_ir::Value::Text(name) => Some(name.copy(b).unwrap()), _ => None }).collect(),
        remember_tool_usage: prepared.remember_tool_usage,
        simplified_tool_use: prepared.simplified_tool_use,
        request_retries: Db::new(fixture, entry).num("requestRetrys"),
        flags: prepared.flags.clone(),
        multi_gen: prepared.multi_gen,
        extract_json: prepared.extract_json.as_ref().map(|text| text.copy(b).unwrap()),
        http_error_prefix: t(HTTP_ERROR, b),
        deepseek_thinking_enabled: prepared.settings.deepseek_thinking_enabled,
    };
    if prepared.call.stream { ChatToolLoop::streaming(built, options, b).unwrap() } else { ChatToolLoop::buffered(built, options) }
}

#[test]
fn tool_loops_match_the_typescript_loops() {
    let b = budget();
    let fixture = parse(TOOL_CASES, &b);
    let recorded = parse(TOOL_EXPECTED, &b);
    same_hash(TOOL_CASES, &recorded);
    let cases = fixture.need("cases").list();
    let records = recorded.need("cases").list();
    assert_eq!(cases.len(), records.len());
    assert_eq!(cases.len(), 53);
    let mut failures = Vec::new();
    for (entry, record) in cases.iter().zip(records) {
        let id = entry.need("id").string();
        assert_eq!(record.need("id").string(), id);
        let result = record.need("result");
        let mut machine = machine(&fixture, entry, result, &|_| {}, &b);
        let observed = drive(&mut machine, entry, &b);
        if let Err(failure) = compare_loop(&id, observed, expected(result, &b), PINS, &b) { failures.push(failure); }
    }
    assert_loops(&failures);
}

#[test]
fn empty_follow_up_controls_keep_the_published_prefix() {
    let b = budget();
    let fixture = parse(TOOL_CASES, &b);
    let recorded = parse(TOOL_EXPECTED, &b);
    let id = "stream-empty-follow-up";
    let (entry, result) = record_of(&fixture, &recorded, id);
    let run = |reply| drive(&mut machine(&fixture, entry, result, &|_| {}, &b), &with_follow_up(entry, reply), &b);
    let controls = parse(br#"{"chunks":[{"utf8":"\n\n"},{"utf8":": keepalive\n\ndata: [DO"},{"utf8":"NE]\n\n"}]}"#, &b);
    let empty = parse(br#"{"chunks":[
        {"utf8":"data: {\"choices\":[{\"delta\":{\"content\":\"\"}}]}"},
        {"utf8":"\n\ndata: [DONE]\n\n"}
    ]}"#, &b);
    let observed = run(controls.clone());
    let Some(Event::Show(prefix)) = observed.trace.last() else { panic!("expected a tool prefix") };
    let mut blank = run(empty.clone());
    assert_eq!(blank.trace.pop(), Some(Event::Show(format!("{prefix}\n\n"))));
    assert_eq!(blank, observed);
    compare_loop(id, observed, expected(result, &b), PINS, &b).unwrap();

    // No assistant text and no remembered call, so the published prefix itself is empty.
    let (entry, result) = record_of(&fixture, &recorded, "stream-call-split-across-deltas");
    let mut fields = entry.entries().to_vec();
    fields.retain(|(key, _)| key != "rememberToolUsage");
    let entry = Jv::Obj(fields);
    let run = |reply| drive(&mut machine(&fixture, &entry, result, &|_| {}, &b), &with_follow_up(&entry, reply), &b);
    let silent = run(parse(br#"{"chunks":[]}"#, &b));
    assert_eq!(silent.trace.last(), Some(&Event::Show(String::new())));
    assert_eq!(run(controls), silent);
    assert_eq!(run(parse(br#"{"chunks":[{"utf8":"data: [DONE]\n\n"}]}"#, &b)), silent);
    let mut blank = run(empty);
    assert_eq!(blank.trace.pop(), Some(Event::Show(String::new())));
    assert_eq!(blank, silent);
}

#[test]
fn fresh_identical_call_runs_again() {
    let b = budget();
    let fixture = parse(TOOL_CASES, &b);
    let recorded = parse(TOOL_EXPECTED, &b);
    let (entry, result) = record_of(&fixture, &recorded, "stream-empty-follow-up");
    let mut machine = machine(&fixture, entry, result, &|_| {}, &b);
    assert_fresh_call(&mut machine, entry, result, &b);
}

/// A body whose `messages` is not a list declines the round before its first tool runs.
#[test]
fn a_round_the_machine_does_not_run_declines_before_any_tool() {
    let b = budget();
    let fixture = parse(TOOL_CASES, &b);
    let recorded = parse(TOOL_EXPECTED, &b);
    let (entry, result) = record_of(&fixture, &recorded, "two-calls-one-round");
    let mut machine = machine(&fixture, entry, result, &|body| js::set_str(body, "messages", J::Str(t("not a list", &b)), &b).unwrap(), &b);
    assert_declines_before_tools(&mut machine, entry, "body-messages", &b);
}
