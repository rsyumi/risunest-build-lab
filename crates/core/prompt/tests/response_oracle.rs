//! Replays the response oracle (`benchmarks/rust-core-oracles/response.oracle.test.ts`): what `applyGenerationResponse`
//! received and left in the conversation, with the plugin hook tapes it called, through the Rust stage over the real
//! regex runner. Each pass policy runs with the owner draining effects at every host request and without.

mod response_support;

use response_support::*;
use risunest_ir::stage::{HostReply, HostRequest, StageError};
use risunest_ir::{Budget, Text, Value};
use risunest_prompt::response::{risu_escape, stream_snapshot_run, stream_snapshot_text, OutputTarget, PassPolicy, Reply, ResponseOutcome, ResponseStage};
use sha2::{Digest, Sha256};

const APPLICATION_CASES: &[u8] = include_bytes!("../../../../tests/fixtures/rust-core/response/application.cases.json");
const APPLICATION: &[u8] = include_bytes!("../../../../tests/fixtures/rust-core/response/application.expected.json");
const OLLAMA_CASES: &[u8] = include_bytes!("../../../../tests/fixtures/native-generation/ollama-owner-response.json");
const OLLAMA: &[u8] = include_bytes!("../../../../tests/fixtures/rust-core/response/ollama.expected.json");

/// Ollama replies the stage never receives as text: the provider decode hands TS a non-string result, which `trim`
/// rejects, or the adapter throws before the response is applied.
const NOT_STAGE_INPUT: &[&str] = &["array-coercion", "array-shadowed-tostring", "continue-array", "array-marker", "number-without-thinking"];
/// Failures TS throws that the stage returns as its own error, with the TS message.
const STAGE_FAILURES: &[(&str, &str)] = &[("continue-empty-conversation", "Cannot continue an empty conversation")];

fn digest(bytes: &[u8]) -> String { Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect() }
fn lf(bytes: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(bytes.len());
    for (at, byte) in bytes.iter().enumerate() { if !(*byte == b'\r' && bytes.get(at + 1) == Some(&b'\n')) { output.push(*byte); } }
    output
}

#[derive(Default)]
struct Tally { compared: usize, failed: usize, stale: usize, excluded: Vec<String>, hooks: usize, published: usize,
    mismatches: Vec<String> }

fn tape_reply(hook: &Value, budget: &Budget) -> HostReply {
    let reply = field(hook, "reply", budget).unwrap();
    if let Some(Value::Text(value)) = field(reply, "value", budget) { return HostReply::Value(Value::Text(value.copy(budget).unwrap())); }
    if field(reply, "null", budget).is_some() { return HostReply::Value(Value::Null); }
    if field(reply, "undefined", budget).is_some() { return HostReply::Value(Value::Undefined); }
    if let Some(Value::Text(message)) = field(reply, "throw", budget) { return HostReply::Failed { message: message.copy(budget).unwrap() }; }
    panic!("unknown hook reply")
}

fn replay(id: &str, recorded: &Value, raw_escape_input: Option<&Text>, pass: PassPolicy, drain: bool, tally: &mut Tally) {
    let budget = budget();
    let mode = if drain { "drained" } else { "undrained" };
    let mut mismatches = Vec::new();
    let mut differ = |what: &str, detail: String| mismatches.push(format!("{id} ({pass:?}, {mode}): {what}: {detail}"));
    let Some(entry) = field(recorded, "entry", &budget).filter(|entry| !matches!(entry, Value::Null)) else {
        differ("entry", "TS never applied a response".into());
        tally.mismatches.extend(mismatches);
        return;
    };
    let mut inputs = inputs(entry, &budget);
    if let Some(raw) = raw_escape_input {
        let Reply::Success(recorded) = &inputs.input.reply else { panic!("{id}: escape witness needs a buffered success") };
        let escaped = risu_escape(raw, &budget).unwrap();
        if !escaped.equals(recorded) { differ("escaped provider text", format!("{:?} != {:?}", string(&escaped), string(recorded))); }
        inputs.input.reply = Reply::Success(escaped);
    }
    if let Some(stream) = field(recorded, "stream", &budget) {
        // Each recorded snapshot through a preview runner of the same scripts must publish what TS published. The stage
        // then gets the last snapshot, with the text published before it in the output row.
        let raw = values(field(stream, "raw", &budget).unwrap());
        let published = values(field(stream, "published", &budget).unwrap());
        if raw.len() != published.len() { differ("published", format!("{} snapshots, {} published", raw.len(), published.len())); }
        let mut preview = stages(&mut response_support::inputs(entry, &budget), None, &budget).scripts;
        // A Continue streams into the last message, after its text.
        let rows = values(field(&inputs.input.conversation, "message", &budget).unwrap());
        let base = rows.last().filter(|_| inputs.input.continue_generation).map(|tail| match field(tail, "data", &budget) {
            Some(Value::Text(data)) => data.copy(&budget).unwrap(),
            _ => panic!("{id}: continued text"),
        });
        let index = inputs.input.history_start + rows.len() - usize::from(base.is_some());
        let remove = inputs.input.settings.remove_incomplete_response;
        let mut shown = Vec::new();
        for (snapshot, recorded) in raw.iter().zip(published) {
            let Value::Text(snapshot) = snapshot else { panic!("{id}: snapshot") };
            let Some(Value::Number(at)) = field(recorded, "index", &budget) else { panic!("{id}: published index") };
            if *at != index as f64 { differ("published index", format!("{index} != {at}")); }
            let Some(Value::Text(output)) = field(recorded, "output", &budget) else { panic!("{id}: published output") };
            let text = stream_snapshot_text(stream_snapshot_run(preview.as_mut(), snapshot, index, remove, base.as_ref(), &budget).unwrap()).unwrap();
            if !text.equals(output) { differ("published", format!("{:?} != {:?}", string(&text), string(output))); }
            shown.push(text);
            tally.published += 1;
        }
        let Some(Value::Text(last)) = raw.last() else { panic!("{id}: no snapshot") };
        let previous = if shown.len() >= 2 { shown.swap_remove(shown.len() - 2) } else { base.unwrap_or_else(|| text("", &budget)) };
        inputs.input.reply = Reply::Streamed { cumulative: last.copy(&budget).unwrap(), previous };
        if let Some(Value::Text(reason)) = field(stream, "finishReason", &budget) { inputs.input.finish_reasons = vec![Some(reason.copy(&budget).unwrap())]; }
    }
    let conversation = copy(&inputs.input.conversation, &budget);
    let mut stages = stages(&mut inputs, Some(Box::new(CardTriggers::default())), &budget);
    stages.pass = pass;
    let mut stage = ResponseStage::new(inputs.input, stages);
    let hooks = values(field(recorded, "hooks", &budget).unwrap());
    let mut unexpected = Vec::new();
    let (owner, result) = drive(&mut stage, conversation, drain, &budget, |index, request, budget| match (request, hooks.get(index)) {
        (HostRequest::PluginHook { .. }, Some(hook)) => tape_reply(hook, budget),
        (request, _) => { unexpected.push(format!("{request:?}")); HostReply::Unsupported("unexpected".into()) }
    });
    for request in unexpected { differ("request", request); }

    tally.hooks += hooks.len();
    let tape: Vec<String> = hooks.iter().map(|hook| match field(hook, "data", &budget) { Some(Value::Text(data)) => string(data), _ => panic!("hook data") }).collect();
    let served: Vec<String> = owner.served.iter().map(|served| served.data.clone()).collect();
    if served != tape { differ("hooks", format!("{served:?} != {tape:?}")); }

    let exit = field(recorded, "exit", &budget).unwrap();
    let stored = json(field(exit, "conversation", &budget).unwrap(), &budget);
    let replayed = json(&owner.conversation, &budget);
    if replayed != stored { differ("conversation", format!("\n  rust {replayed}\n  ts   {stored}")); }
    if json(stage.conversation(), &budget) != replayed { differ("stage conversation", "differs from the delivered effects".into()); }

    match (field(exit, "error", &budget), field(exit, "application", &budget), &result) {
        (Some(Value::Text(message)), _, Err(error)) => {
            tally.failed += 1;
            let message = string(message);
            let matches = match error {
                StageError::Host(units) => String::from_utf16_lossy(units) == message,
                StageError::Invalid(name) => STAGE_FAILURES.iter().any(|(failure, text)| failure == name && *text == message),
                _ => false,
            };
            if !matches { differ("error", format!("{error:?} for {message:?}")); }
        }
        (None, Some(Value::Null), Ok(ResponseOutcome::Stale { .. })) => tally.stale += 1,
        (None, Some(application), Ok(ResponseOutcome::Applied(applied))) if !matches!(application, Value::Null) => {
            if !applied.deferred.as_slice().is_empty() { differ("deferred", format!("{:?}", applied.deferred.as_slice())); }
            let result = match field(application, "result", &budget) { Some(Value::Text(result)) => string(result), _ => panic!("result") };
            if string(&applied.result) != result { differ("result", format!("{:?} != {result:?}", string(&applied.result))); }
            let flag = |key: &str| matches!(field(application, key, &budget), Some(Value::Bool(true)));
            if applied.emotion_changed != flag("emoChanged") { differ("emoChanged", format!("{}", applied.emotion_changed)); }
            if applied.resend_chat != flag("resendChat") { differ("resendChat", format!("{}", applied.resend_chat)); }
            // A multiline reply with no results keeps the last message, or nothing, as its output target.
            let rows = values(field(&owner.conversation, "message", &budget).unwrap());
            let empty = field(entry, "response", &budget).and_then(|response| field(response, "result", &budget))
                .is_some_and(|result| matches!(result, Value::Array(results) if results.as_slice().is_empty()));
            let tail = values(field(field(entry, "conversation", &budget).unwrap(), "message", &budget).unwrap()).last();
            // A streamed Continue keeps the message's own ID.
            let extended = field(recorded, "stream", &budget).is_some() && matches!(field(entry, "continue", &budget), Some(Value::Bool(true)));
            let owner_id = match (empty, tail) {
                (false, Some(tail)) if extended => field(tail, "chatId", &budget),
                (false, _) => field(entry, "generationId", &budget),
                (true, Some(tail)) => field(tail, "chatId", &budget),
                (true, None) => None,
            };
            let target = match (empty, tail) { (false, _) => OutputTarget::Committed, (true, Some(_)) => OutputTarget::Tail, (true, None) => OutputTarget::Empty };
            if applied.target != target { differ("target", format!("{:?} != {target:?}", applied.target)); }
            match (rows.get(applied.output), owner_id) {
                (Some(output), Some(id)) if json(field(output, "chatId", &budget).unwrap(), &budget) == json(id, &budget) => {}
                (None, None) if applied.output == rows.len() => {}
                _ => differ("output", format!("index {} is not the output message", applied.output)),
            }
        }
        (error, application, result) => differ("outcome", format!("{result:?} for error {error:?} application {application:?}")),
    }

    let expected: Option<Vec<(String, String)>> = field(recorded, "emotions", &budget).filter(|value| !matches!(value, Value::Null)).map(|list| {
        values(list).iter().map(|entry| {
            let entry = values(entry);
            assert!(matches!(entry[2], Value::Number(time) if time == NOW));
            match (&entry[0], &entry[1]) { (Value::Text(name), Value::Text(image)) => (string(name), string(image)), _ => panic!("emotion") }
        }).collect()
    });
    if owner.emotions() != expected { differ("emotions", format!("{:?} != {expected:?}", owner.emotions())); }
    tally.compared += 1;
    tally.mismatches.extend(mismatches);
}

fn header(file: &Value, cases: &[u8], budget: &Budget) -> usize {
    let recorded = match field(file, "fixtureSha256", budget) { Some(Value::Text(sha)) => string(sha), _ => panic!("fixtureSha256") };
    assert_eq!(recorded, digest(cases), "the expected file was recorded from other cases");
    assert!(matches!(field(file, "schema", budget), Some(Value::Number(schema)) if *schema == 1.0));
    values(field(file, "cases", budget).unwrap()).len()
}

#[test]
fn replays_the_typescript_application_oracle() {
    let budget = budget();
    assert!(!APPLICATION_CASES.contains(&b'\r'));
    let file = parse(std::str::from_utf8(APPLICATION).unwrap(), &budget);
    let cases = parse(std::str::from_utf8(APPLICATION_CASES).unwrap(), &budget);
    let count = header(&file, APPLICATION_CASES, &budget);
    let definitions = values(field(&cases, "cases", &budget).unwrap());
    assert_eq!(count, definitions.len());
    let mut tally = Tally::default();
    for (recorded, definition) in values(field(&file, "cases", &budget).unwrap()).iter().zip(definitions) {
        let id = match field(recorded, "id", &budget) { Some(Value::Text(id)) => string(id), _ => panic!("id") };
        assert_eq!(Some(id.clone()), field(definition, "id", &budget).map(|id| match id { Value::Text(id) => string(id), _ => panic!() }));
        let result = field(recorded, "result", &budget).unwrap();
        let escape = field(definition, "character", &budget).and_then(|character| field(character, "escapeOutput", &budget))
            .is_some_and(Value::truthy);
        let raw_escape_input = if escape {
            // Plain Ollama content arrives unchanged at the request escape seam.
            let reply = field(definition, "reply", &budget).unwrap();
            assert!(field(reply, "thinking", &budget).is_none(), "{id}: escape witness needs plain content");
            let Some(Value::Text(raw)) = field(reply, "content", &budget) else { panic!("{id}: escape witness needs text content") };
            Some(raw)
        } else {
            None
        };
        for pass in [PassPolicy::Strict, PassPolicy::Defer] {
            for drain in [false, true] { replay(&id, result, raw_escape_input, pass, drain, &mut tally); }
        }
    }
    println!("application: {} cases, {} replays compared ({} failed, {} stale), {} hook calls, {} stream snapshots",
        count, tally.compared, tally.failed, tally.stale, tally.hooks, tally.published);
    assert!(tally.mismatches.is_empty(), "{} mismatches:\n{}", tally.mismatches.len(), tally.mismatches.join("\n"));
    assert_eq!(tally.compared, 4 * count);
    assert!(tally.failed >= 4 * 3 && tally.compared >= 4 * 41 && tally.published >= 4 * 4);
}

#[test]
fn replays_the_typescript_ollama_oracle() {
    let budget = budget();
    let source = lf(OLLAMA_CASES);
    let file = parse(std::str::from_utf8(OLLAMA).unwrap(), &budget);
    let count = header(&file, &source, &budget);
    let mut tally = Tally::default();
    for recorded in values(field(&file, "cases", &budget).unwrap()) {
        let id = match field(recorded, "id", &budget) { Some(Value::Text(id)) => string(id), _ => panic!("id") };
        let result = field(recorded, "result", &budget).unwrap();
        if NOT_STAGE_INPUT.contains(&id.as_str()) {
            // What reaches the stage there is not text, or nothing at all.
            let entry = field(result, "entry", &budget).filter(|entry| !matches!(entry, Value::Null));
            let text = entry.and_then(|entry| field(entry, "response", &budget)).and_then(|response| field(response, "result", &budget));
            assert!(!matches!(text, Some(Value::Text(_))), "{id} reaches the stage as text");
            tally.excluded.push(id);
            continue;
        }
        for pass in [PassPolicy::Strict, PassPolicy::Defer] {
            for drain in [false, true] { replay(&id, result, None, pass, drain, &mut tally); }
        }
    }
    println!("ollama: {} cases, {} replays compared, {} excluded ({})", count, tally.compared, tally.excluded.len(), tally.excluded.join(", "));
    assert!(tally.mismatches.is_empty(), "{} mismatches:\n{}", tally.mismatches.len(), tally.mismatches.join("\n"));
    assert_eq!(tally.excluded.len(), NOT_STAGE_INPUT.len());
    assert_eq!(tally.compared, 4 * (count - NOT_STAGE_INPUT.len()));
}
