//! Replays the committed TypeScript tool loops (`tests/fixtures/rust-core/providers/tools/anthropic.*.json`) through
//! [`ClaudeToolLoop`]. A streamed request runs no tools, so its case is replayed through the stream reader.

use super::*;
use crate::anthropic::tool_loop::{ClaudeLoopOptions, ClaudeToolLoop};
use crate::common::js::{self, J};
use crate::common::tool_loop_kit::{self as kit, assert_declines_before_tools, assert_loops, compare_loop, drive, expected, history_entry, record_of, Event, Pin};

const TOOL_CASES: &[u8] = include_bytes!("../../../../../../tests/fixtures/rust-core/providers/tools/anthropic.cases.json");
const TOOL_EXPECTED: &[u8] = include_bytes!("../../../../../../tests/fixtures/rust-core/providers/tools/anthropic.expected.json");

const PINS: &[Pin] = &[];

/// The stream `requestClaudeHTTP` returns: every chunk is shown, and `tool_use` blocks are not run.
fn streamed(built: &BuiltRequest, entry: &Jv, b: &Budget) -> kit::Loop {
    let spec = &built.spec;
    let mut trace = vec![Event::Send { url: spec.url.clone(), method: "POST".into(), headers: spec.headers.clone(), body: String::from_utf8(spec.body.clone()).unwrap() }];
    let replies = entry.need("replies").list();
    let mut session = StreamSession::new();
    for chunk in replies[0].need("chunks").list() { trace.push(Event::Show(kit::s(&session.feed(&kit::chunk_bytes(chunk), b).unwrap()))); }
    if let Some(text) = session.finish(b).unwrap() { trace.push(Event::Show(kit::s(&text))); }
    kit::Loop { trace, outcome: r#"{"type":"streaming"}"#.into(), stored: entry.get("history").map_or_else(|| "null".into(), kit::json_text) }
}

/// The machine for a buffered case's built request.
fn machine(fixture: &Jv, entry: &Jv, prepared: &Prepared, built: BuiltRequest, b: &Budget) -> ClaudeToolLoop {
    let db = Db::new(fixture, entry);
    let options = ClaudeLoopOptions {
        remember_tool_usage: entry.get("rememberToolUsage").is_some_and(Jv::flag),
        extract_json: (entry.has("extractJson") && db.flag("jsonSchemaEnabled")).then(|| entry.need("extractJson").text(b)),
        bedrock: prepared.bedrock,
    };
    ClaudeToolLoop::new(built, options, b).unwrap()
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
    assert_eq!(cases.len(), 30);
    let mut failures = Vec::new();
    for (entry, record) in cases.iter().zip(records) {
        let id = entry.need("id").string();
        assert_eq!(record.need("id").string(), id);
        let result = record.need("result");
        let prepared = prepare(&fixture, entry, result.need("model"), &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        let mut decode = |marker: &Text| -> Result<Option<DecodedToolCall>, Error> { Ok(history_entry(entry, marker, &b).map(|found| decoded(found, &b))) };
        let built = build_with(&prepared, &mut decode, &b).unwrap_or_else(|error| panic!("{id}: {error:?}"));
        if prepared.call.stream {
            assert_eq!(streamed(&built, entry, &b), expected(result, &b), "{id}");
            continue;
        }
        let mut machine = machine(&fixture, entry, &prepared, built, &b);
        let observed = drive(&mut machine, entry, &b);
        if let Err(failure) = compare_loop(&id, observed, expected(result, &b), PINS, &b) { failures.push(failure); }
    }
    assert_loops(&failures);
}

#[test]
fn listed_round_keeps_parameter_overrides_and_interceptor_edits_with_mixed_results() {
    let b = budget();
    let fixture = parse(TOOL_CASES, &b);
    let recorded = parse(TOOL_EXPECTED, &b);
    let (entry, result) = record_of(&fixture, &recorded, "result-mixed-parts");
    let mut prepared = prepare(&fixture, entry, result.need("model"), &b).unwrap();
    let tools = r#"[{"name":"synthetic_lookup","description":"Override"}]"#;
    prepared.settings.additional_params.push((t("tools", &b), t(&format!("json::{tools}"), &b)));
    let built = build(&prepared, &b).unwrap();
    let mut edited = json::parse_json(std::str::from_utf8(&built.spec.body).unwrap(), &b).unwrap();
    edited.define(t("top_k", &b), Value::Number(17.0), &b).unwrap();
    let mut machine = machine(&fixture, entry, &prepared, built, &b);
    machine.restrict_to_listed(&prepared.call.tools, &b).unwrap();
    machine.retain_body(&edited, &b).unwrap();
    let observed = drive(&mut machine, entry, &b);
    let recorded = expected(result, &b);
    let Event::Send { body, .. } = observed.trace.last().unwrap() else { panic!("missing follow-up") };
    let Event::Send { body: original, .. } = recorded.trace.last().unwrap() else { panic!("missing recorded follow-up") };
    let sent = parse(body.as_bytes(), &b);
    assert_eq!(kit::json_text(sent.need("tools")), tools);
    assert_eq!(sent.need("top_k").num(), 17.0);
    assert_eq!(kit::json_text(sent.need("messages")), kit::json_text(parse(original.as_bytes(), &b).need("messages")));
    assert_eq!(observed.stored, recorded.stored);
    assert_eq!(observed.outcome, recorded.outcome);
}

#[test]
fn listed_round_remembers_the_first_call_before_declining_an_unlisted_second_call() {
    use crate::common::tool_loop::{Reply, Step, ToolLoop};

    let b = budget();
    let fixture = parse(TOOL_CASES, &b);
    let recorded = parse(TOOL_EXPECTED, &b);
    let (entry, result) = record_of(&fixture, &recorded, "two-calls-one-round");
    let mut prepared = prepare(&fixture, entry, result.need("model"), &b).unwrap();
    prepared.call.tools.truncate(1);
    let built = build(&prepared, &b).unwrap();
    let mut machine = machine(&fixture, entry, &prepared, built, &b);
    machine.restrict_to_listed(&prepared.call.tools, &b).unwrap();
    assert!(matches!(machine.start(), Ok(Step::Send)));
    let body = kit::json_text(entry.need("replies").list()[0].need("json"));
    let step = machine.resume(Reply::Response { status: 200, body: body.as_bytes() }, &b).unwrap();
    assert!(matches!(step, Step::CallTool(call) if call.name.equals_ascii(b"synthetic_lookup")));
    let parts = vec![ToolResponsePart::Text(t("Fact one.", &b))];
    let record = machine.resume(Reply::Tool(Ok(parts)), &b).unwrap();
    assert!(matches!(record, Step::Remember(call) if call.name.equals_ascii(b"synthetic_lookup")));
    let next = machine.resume(Reply::Remembered(Ok(t("call_1", &b))), &b);
    assert!(matches!(next, Err(BuildError::Unsupported("tool-use-unrequested"))));
}

/// A prompt whose last entry is not a message declines the round before its first tool runs.
#[test]
fn a_round_the_machine_does_not_run_declines_before_any_tool() {
    let b = budget();
    let fixture = parse(TOOL_CASES, &b);
    let recorded = parse(TOOL_EXPECTED, &b);
    let (entry, result) = record_of(&fixture, &recorded, "two-calls-one-round");
    let prepared = prepare(&fixture, entry, result.need("model"), &b).unwrap();
    let mut built = build_with(&prepared, &mut |_: &Text| -> Result<Option<DecodedToolCall>, Error> { Ok(None) }, &b).unwrap();
    js::set_str(&mut built.body, "messages", J::Arr(vec![J::Str(t("not a message", &b))]), &b).unwrap();
    let mut machine = machine(&fixture, entry, &prepared, built, &b);
    assert_declines_before_tools(&mut machine, entry, "tool-round-message", &b);
}
