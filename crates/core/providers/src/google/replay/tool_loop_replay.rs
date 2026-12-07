//! Replays the committed TypeScript tool loops (`tests/fixtures/rust-core/providers/tools/google.*.json`) through
//! [`GoogleToolLoop`].

use super::*;
use crate::common::js::{self, J};
use crate::common::tool_loop_kit::{assert_declines_before_tools, assert_loops, compare_loop, drive, expected, history_entry, record_of, Pin};
use crate::google::tool_loop::{GoogleLoopOptions, GoogleToolLoop};

const TOOL_CASES: &[u8] = include_bytes!("../../../../../../tests/fixtures/rust-core/providers/tools/google.cases.json");
const TOOL_EXPECTED: &[u8] = include_bytes!("../../../../../../tests/fixtures/rust-core/providers/tools/google.expected.json");

/// Errors nothing catches: `res.json()` of a follow-up throws a `SyntaxError`, and `Tool ${name} not found.` throws a
/// `TypeError` for a name that cannot be converted. The machine ends with the message.
const PINS: &[Pin] = &[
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
        context: context(&prepared),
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
    assert_eq!(cases.len(), 50);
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
