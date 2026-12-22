//! Replays the committed TypeScript tool loops (`tests/fixtures/rust-core/providers/tools/responses.*.json`) through
//! [`ResponsesToolLoop`].

use super::*;
use crate::common::js::{self, J};
use crate::common::owner::MALFORMED_ARGUMENTS;
use crate::common::tool_loop::{Step, ToolLoop};
use crate::common::tool_loop_kit::{assert_declines_before_tools, assert_loops, compare_loop, drive, expected, history_entry, record_of, Pin, HTTP_ERROR};
use crate::openai_compatible::responses_tool_loop::{ResponsesLoopOptions, ResponsesToolLoop};

const TOOL_CASES: &[u8] = include_bytes!("../../../../../../tests/fixtures/rust-core/providers/tools/responses.cases.json");
const TOOL_EXPECTED: &[u8] = include_bytes!("../../../../../../tests/fixtures/rust-core/providers/tools/responses.expected.json");

/// TS cannot `structuredClone` the stored call's object argument (a reactive proxy), so the request throws before it is
/// sent; the native builder sends it.
const CLONE_FAILURE: &str = "history-from-other-family";
/// The same request recorded with `structuredClone` unavailable, where TS copies the body through JSON and sends it.
const JSON_CLONE: &str = "history-from-other-family-json-clone";

/// V8 words this `JSON.parse` failure in its own way; the machine feeds back the fixed message.
const PINS: &[Pin] = &[Pin::Message {
    id: "arguments-second-call-single-quoted",
    ts: "SyntaxError: Expected property name or '}' in JSON at position 1 (line 1 column 2)",
    rust: MALFORMED_ARGUMENTS,
}];

/// The case's machine, built the way the request path builds it after `alter` changes the request body.
fn machine(fixture: &Jv, entry: &Jv, result: &Jv, alter: &dyn Fn(&mut J), b: &Budget) -> ResponsesToolLoop {
    let id = entry.need("id").string();
    let prepared = prepare(fixture, entry, result.need("model"), b);
    let mut decode = |marker: &Text| -> Result<Option<DecodedToolCall>, Error> { Ok(history_entry(entry, marker, b).map(|found| decoded(found, b))) };
    let mut built = build_with(&prepared, &mut decode, b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
    alter(&mut built.body);
    let db = Db::new(fixture, entry);
    let options = ResponsesLoopOptions {
        tool_names: prepared.call.tools.iter().filter_map(|tool| match &tool.name { risunest_ir::Value::Text(name) => Some(name.copy(b).unwrap()), _ => None }).collect(),
        remember_tool_usage: entry.get("rememberToolUsage").is_some_and(Jv::flag),
        simplified_tool_use: db.flag("simplifiedToolUse"),
        request_retries: db.num("requestRetrys"),
        extract_json: prepared.extract_json.as_ref().map(|text| text.copy(b).unwrap()),
        http_error_prefix: t(HTTP_ERROR, b),
    };
    ResponsesToolLoop::new(built, options, prepared.call.stream, b).unwrap()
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
    assert_eq!(cases.len(), 57);
    let mut failures = Vec::new();
    for (entry, record) in cases.iter().zip(records) {
        let id = entry.need("id").string();
        assert_eq!(record.need("id").string(), id);
        let result = record.need("result");
        let mut machine = machine(&fixture, entry, result, &|_| {}, &b);
        if id == CLONE_FAILURE {
            let outcome = result.need("outcome");
            assert_eq!((outcome.need("type").string(), outcome.need("error").string()), ("thrown".into(), "DataCloneError: #<Object> could not be cloned.".into()));
            assert!(result.need("trace").list().is_empty(), "{id}");
            let (_, copied) = record_of(&fixture, &recorded, JSON_CLONE);
            let sent = copied.need("trace").list()[0].need("send").need("body").string();
            assert!(matches!(machine.start(), Ok(Step::Send)), "{id}");
            assert_eq!(text_of(&machine.request().spec.body), sent, "{id}");
            continue;
        }
        let observed = drive(&mut machine, entry, &b);
        if let Err(failure) = compare_loop(&id, observed, expected(result, &b), PINS, &b) { failures.push(failure); }
    }
    assert_loops(&failures);
}

#[test]
fn paced_stream_shows_data_events_and_the_tool_prefix_without_replaying_eof() {
    use crate::common::tool_loop_kit::{with_follow_up, Event};

    let b = budget();
    let fixture = parse(TOOL_CASES, &b);
    let recorded = parse(TOOL_EXPECTED, &b);
    let (entry, result) = record_of(&fixture, &recorded, "stream-empty-follow-up");
    let shown = |input: &Jv| {
        let mut live = machine(&fixture, input, result, &|_| {}, &b);
        live.pace_stream();
        drive(&mut live, input, &b).trace.into_iter().filter_map(|event| match event {
            Event::Show(text) => Some(text),
            _ => None,
        }).collect::<Vec<_>>()
    };
    let prefix = "Look. \n\n<tool_call>call_1\u{f100}synthetic_lookup</tool_call>\n\n";
    assert_eq!(shown(entry), ["Look. ", "Look. ", "Look. ", prefix]);

    // The unterminated final event is a fresh update even when it repeats the previous text.
    let reply = parse(br#"{"chunks":[{"utf8":"data: {\"type\":\"response.output_text.delta\",\"delta\":\"Answer\"}\n\ndata: [DONE]"}]}"#, &b);
    let answer = format!("{prefix}\n\nAnswer");
    assert_eq!(shown(&with_follow_up(entry, reply)), ["Look. ", "Look. ", "Look. ", prefix, &answer, &answer]);
}

#[test]
fn truncated_follow_up_retries_the_completed_round_and_reports_the_last_failure() {
    use crate::common::tool_loop::{Outcome, Reply};
    use risunest_ir::provider::BodyFailure;

    let b = budget();
    let fixture = parse(TOOL_CASES, &b);
    let recorded = parse(TOOL_EXPECTED, &b);
    let (entry, result) = record_of(&fixture, &recorded, "follow-up-retried");
    let mut machine = machine(&fixture, entry, result, &|_| {}, &b);
    let first = json_text(entry.need("replies").list()[0].need("json"));
    assert!(matches!(machine.start(), Ok(Step::Send)));
    assert!(matches!(machine.resume(Reply::Response { status: 200, body: first.as_bytes() }, &b), Ok(Step::CallTool(_))));
    let answer = ToolResponsePart::Text(t("Fact one.", &b));
    assert!(matches!(machine.resume(Reply::Tool(Ok(vec![answer])), &b), Ok(Step::Remember(_))));
    assert!(matches!(machine.resume(Reply::Remembered(Ok(t("call_1", &b))), &b), Ok(Step::Send)));
    let continuation = machine.spec().body.clone();
    let truncated = |status| Reply::Response { status, body: b"{\"output\":[" };
    assert!(matches!(machine.resume(truncated(200), &b), Ok(Step::Send)), "retry the truncated response");
    assert_eq!(machine.spec().body, continuation);
    let Ok(Step::Done(Outcome::Fail { text, failure: Some(failure), .. })) = machine.resume(truncated(502), &b)
        else { panic!("return the last failure without alerting or repeating the tool") };
    assert_eq!(failure.http_status, Some(502));
    assert_eq!(failure.body_failure, Some(BodyFailure::Json));
    assert_eq!(s(&text), format!("{HTTP_ERROR}\"SyntaxError: the response is not valid JSON\""));
}

/// A body whose `input` is not a list declines the round before its first tool runs.
#[test]
fn a_round_the_machine_does_not_run_declines_before_any_tool() {
    let b = budget();
    let fixture = parse(TOOL_CASES, &b);
    let recorded = parse(TOOL_EXPECTED, &b);
    let (entry, result) = record_of(&fixture, &recorded, "two-calls-one-round");
    let mut machine = machine(&fixture, entry, result, &|body| js::set_str(body, "input", J::Str(t("not a list", &b)), &b).unwrap(), &b);
    assert_declines_before_tools(&mut machine, entry, "body-input", &b);
}
