//! Replays the committed TypeScript tool loops (`tests/fixtures/rust-core/providers/tools/google.*.json`) through
//! [`GoogleToolLoop`].

use super::*;
use crate::common::js::{self, J};
use crate::common::tool_loop_kit::{assert_declines_before_tools, assert_fresh_call, assert_loops, compare_loop, drive, expected, history_entry, record_of, with_follow_up, Pin};
use crate::google::tool_loop::{GoogleLoopOptions, GoogleToolLoop};

const TOOL_CASES: &[u8] = include_bytes!("../../../../../../tests/fixtures/rust-core/providers/tools/google.cases.json");
const TOOL_EXPECTED: &[u8] = include_bytes!("../../../../../../tests/fixtures/rust-core/providers/tools/google.expected.json");

const PINS: &[Pin] = &[
    Pin::EmptyFollowUp,
    Pin::Thrown {
        id: "follow-up-not-json",
        ts: r#"SyntaxError: Unexpected token '<', "<html>" is not valid JSON"#,
        rust: r#"Unexpected token '<', "<html>" is not valid JSON"#,
    },
    Pin::Thrown { id: "call-name-not-primitive", ts: "TypeError: Cannot convert object to primitive value", rust: "Cannot convert object to primitive value" },
];

/// The case's machine, built the way the request path builds it after `alter` changes the request body.
fn machine(fixture: &Jv, entry: &Jv, result: &Jv, alter: &dyn Fn(&mut J), b: &Budget) -> GoogleToolLoop {
    let id = entry.need("id").string();
    let prepared = prepare(fixture, entry, result.need("model"), b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
    let bearer = (prepared.call.model.format == LlmFormat::VertexAIGemini).then(|| prepared.cached_token.copy(b).unwrap());
    let mut decode = |marker: &Text| -> Result<Option<DecodedToolCall>, Error> { Ok(history_entry(entry, marker, b).map(|found| decoded(found, b))) };
    let mut built = build_with(&prepared, bearer.as_ref(), &mut decode, b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
    alter(&mut built.body);
    let db = Db::new(fixture, entry);
    let options = GoogleLoopOptions {
        tool_names: prepared.call.tools.iter().filter_map(|tool| match &tool.name { risunest_ir::Value::Text(name) => Some(name.copy(b).unwrap()), _ => None }).collect(),
        remember_tool_usage: entry.get("rememberToolUsage").is_some_and(Jv::flag),
        simplified_tool_use: prepared.settings.simplified_tool_use,
        request_retries: db.num("requestRetrys"),
        context: context(&prepared, entry, b),
        stream_thoughts: prepared.settings.stream_gemini_thoughts,
    };
    GoogleToolLoop::new(built, options, prepared.call.stream, b).unwrap()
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
    assert_eq!(cases.len(), 51);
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
fn buffered_tool_loop_reports_metadata_before_a_later_item_throws() {
    use crate::common::tool_loop::{Reply, Step, ToolLoop};
    let b = budget();
    let fixture = parse(TOOL_CASES, &b);
    let recorded = parse(TOOL_EXPECTED, &b);
    let (entry, result) = record_of(&fixture, &recorded, "two-calls-one-round");
    let mut machine = machine(&fixture, entry, result, &|_| {}, &b);
    assert!(matches!(machine.start(), Ok(Step::Send)));
    let body = br#"[
        {"usageMetadata":{"totalTokenCount":3},"modelStatus":"ok"},
        {"usageMetadata":{"totalTokenCount":4},"promptFeedback":{"blockReason":"test"}},
        {"candidates":[{"content":{"parts":[null]}}],"usageMetadata":{"totalTokenCount":5}}
    ]"#;
    assert!(matches!(machine.resume(Reply::Response { status: 200, body }, &b), Err(BuildError::Thrown(_))));
    let events = machine.take_meta();
    assert_eq!(events.len(), 2);
    assert_eq!(stringified(&events[0].usage_metadata, &b), r#"{"totalTokenCount":3}"#);
    assert_eq!(stringified(&events[0].model_status, &b), r#""ok""#);
    assert_eq!(stringified(&events[1].usage_metadata, &b), r#"{"totalTokenCount":4}"#);
    assert_eq!(stringified(&events[1].prompt_feedback, &b), r#"{"blockReason":"test"}"#);
    assert!(machine.take_meta().is_empty());
}

/// A body whose `contents` is not a list declines the round before its first tool runs.
#[test]
fn a_round_the_machine_does_not_run_declines_before_any_tool() {
    let b = budget();
    let fixture = parse(TOOL_CASES, &b);
    let recorded = parse(TOOL_EXPECTED, &b);
    let (entry, result) = record_of(&fixture, &recorded, "two-calls-one-round");
    let mut machine = machine(&fixture, entry, result, &|body| js::set_str(body, "contents", J::Str(t("not a list", &b)), &b).unwrap(), &b);
    assert_declines_before_tools(&mut machine, entry, "body-contents", &b);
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

#[test]
fn control_chunks_keep_the_published_prefix() {
    use crate::common::tool_loop_kit::Event;
    let b = budget();
    let fixture = parse(TOOL_CASES, &b);
    let recorded = parse(TOOL_EXPECTED, &b);
    let id = "stream-empty-follow-up";
    let (entry, result) = record_of(&fixture, &recorded, id);
    for reply in [
        r#"{"chunks":[{"utf8":""},{"utf8":"\r\n"},{"utf8":": keepalive\n\n"}]}"#,
        r#"{"chunks":[{"utf8":"data: [DONE]\n\n"}]}"#,
        r#"{"chunks":[{"utf8":"da"},{"utf8":"ta: [DO"},{"utf8":"NE]\n\n"}]}"#,
        r#"{"chunks":[{"utf8":"data: {\"candidates\":[{\"content\":{\"parts\":[{},{\"text\":null}]}}]}\n\n"}]}"#,
    ] {
        let input = with_follow_up(entry, parse(reply.as_bytes(), &b));
        let mut machine = machine(&fixture, &input, result, &|_| {}, &b);
        compare_loop(id, drive(&mut machine, &input, &b), expected(result, &b), PINS, &b)
            .unwrap_or_else(|failure| panic!("{reply}: {failure}"));
    }

    // Only the first reader shows the initial keepalive, even when the call publishes no text.
    let (off, off_result) = record_of(&fixture, &recorded, "stream-remember-off");
    let mut reader = machine(&fixture, off, off_result, &|_| {}, &b);
    let follow_up = br#"{"chunks":[
        {"utf8":": keepalive\n\n"},
        {"utf8":"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"\"}]}}]}\n\n"},
        {"utf8":"da"},{"utf8":"ta: [DO"},{"utf8":"NE]\n\n"}
    ]}"#;
    let mut input = with_follow_up(off, parse(follow_up, &b));
    let Jv::Obj(fields) = &mut input else { unreachable!() };
    let (_, Jv::Arr(replies)) = fields.iter_mut().find(|(key, _)| key == "replies").unwrap() else { unreachable!() };
    let call = replies[0].need("chunks").list()[1].clone();
    let keepalive = replies[1].need("chunks").list()[0].clone();
    replies[0] = Jv::Obj(vec![("chunks".into(), Jv::Arr(vec![keepalive, call]))]);
    let observed = drive(&mut reader, &input, &b);
    assert!(matches!(observed.trace.as_slice(), [
        Event::Send { .. }, Event::Show(initial), Event::Show(call), Event::Tool { .. },
        Event::Send { .. }, Event::Show(prefix), Event::Show(explicit)
    ] if initial.is_empty() && call.is_empty() && prefix.is_empty() && explicit.is_empty()), "{observed:?}");

    let mut baseline = machine(&fixture, entry, result, &|_| {}, &b);
    let mut empty = drive(&mut baseline, entry, &b);
    let Some(Event::Show(prefix)) = empty.trace.last() else { panic!("expected tool prefix") };
    let shown = format!("{prefix}\n\n");
    empty.trace.push(Event::Show(shown.clone()));
    empty.trace.push(Event::Show(shown.clone()));
    let reply = br#"{"chunks":[
        {"utf8":"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"\"}]}}]}"},
        {"utf8":"\n\n: keepalive\n\n"},
        {"utf8":"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"\"}]}}]}\n\n"},
        {"utf8":": keepalive\n\n"}
    ]}"#;
    let input = with_follow_up(entry, parse(reply, &b));
    let mut machine = machine(&fixture, &input, result, &|_| {}, &b);
    assert_eq!(drive(&mut machine, &input, &b), empty);
    assert_eq!(machine.stream_snapshot(&b).unwrap().as_unicode(), Some(shown.as_str()));
}
