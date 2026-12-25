//! Drives a tool-loop machine through a committed TypeScript loop (`tests/fixtures/rust-core/providers/tools`): the host
//! side answers every step from the case's scripted replies and tool replies, stores remembered calls the way
//! `encodeToolCall` does, and records the same events the oracle recorded.

use super::js::{self, J};
use super::replay_kit::{lossy, t, to_value, Jv};
use super::tool_loop::{KeptParts, Outcome, Reply, Step, ToolLoop};
use super::tools::ToolResponsePart;
use super::BuildError;
use risunest_ir::provider::HttpMethod;
use risunest_ir::{json, Budget, Text, Value};

/// `language.errors.httpError` of the language the oracle runs with.
pub(crate) const HTTP_ERROR: &str = "Error: error in request:";

/// `String(signal.reason)`, which a send rejects with once the signal has fired.
const ABORTED: &str = "AbortError: signal is aborted without reason";

/// `String(error)` for a failed read of a whole body: `textifyReadableStream` reads it with `new Response(body).text()`,
/// which the oracle's environment rejects this way.
fn body_read_failed(message: &str) -> String { format!("EncodingError: Failed to read response body. Error: {message}.") }

/// A difference from the recorded loop that the native path keeps on purpose, pinned to both texts.
pub(crate) enum Pin {
    /// Chat and Gemini keep the first receipt when the next stream delivers no snapshot.
    EmptyFollowUp,
    /// TS throws `ts`; the machine ends with [`BuildError::Thrown`] carrying `rust`, the message without its class.
    Thrown { id: &'static str, ts: &'static str, rust: &'static str },
    /// The engine's `JSON.parse` message `ts` that the machine feeds back as `rust`.
    Message { id: &'static str, ts: &'static str, rust: &'static str },
}

impl Pin {
    fn id(&self) -> &'static str { match self { Self::EmptyFollowUp => "stream-empty-follow-up", Self::Thrown { id, .. } | Self::Message { id, .. } => id } }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Event {
    Send { url: String, method: String, headers: Vec<(String, String)>, body: String },
    Tool { name: String, args: String },
    Show(String),
    Alert(String),
}

#[derive(Debug, PartialEq)]
pub(crate) struct Loop {
    pub trace: Vec<Event>,
    pub outcome: String,
    pub stored: String,
}

pub(crate) fn s(text: &Text) -> String { lossy(&text.units().collect::<Vec<_>>()) }

fn stringified(value: &Value, b: &Budget) -> String {
    match json::stringify(value, b).unwrap() { Some(text) => s(&text), None => "{\"undefined\":true}".to_owned() }
}

fn units(text: &str) -> Jv { Jv::Str(text.encode_utf16().collect()) }

/// The loop the oracle recorded.
pub(crate) fn expected(record: &Jv, b: &Budget) -> Loop {
    let trace = record.need("trace").list().iter().map(|event| {
        if let Some(send) = event.get("send") {
            Event::Send {
                url: send.need("url").string(), method: send.need("method").string(),
                headers: send.need("headers").list().iter().map(|pair| (pair.list()[0].string(), pair.list()[1].string())).collect(),
                body: send.need("body").string(),
            }
        } else if let Some(tool) = event.get("tool") {
            Event::Tool { name: tool.need("name").string(), args: stringified(&to_value(tool.need("args"), b), b) }
        } else if let Some(shown) = event.get("show") {
            Event::Show(shown.string())
        } else {
            Event::Alert(event.need("alert").string())
        }
    }).collect();
    let stored = match record.need("stored") { Jv::Null => "null".to_owned(), value => stringified(&to_value(value, b), b) };
    Loop { trace, outcome: stringified(&to_value(record.need("outcome"), b), b), stored }
}

fn reply_body(reply: &Jv) -> Vec<u8> {
    if let Some(chunks) = reply.get("chunks") { return chunks.list().iter().flat_map(chunk_bytes).collect(); }
    if let Some(text) = reply.get("text") { return text.string().into_bytes(); }
    json_text(reply.need("json")).into_bytes()
}

pub(crate) fn chunk_bytes(chunk: &Jv) -> Vec<u8> {
    if let Some(text) = chunk.get("utf8") { return text.string().into_bytes(); }
    let hex = chunk.need("hex").string();
    (0..hex.len() / 2).map(|index| u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).unwrap()).collect()
}

/// `JSON.stringify` of a fixture value.
pub(crate) fn json_text(value: &Jv) -> String {
    let b = super::js::tests::budget();
    stringified(&to_value(value, &b), &b)
}

fn part(item: &Jv, b: &Budget) -> ToolResponsePart {
    match item.need("type").string().as_str() {
        "text" => ToolResponsePart::Text(item.need("text").text(b)),
        "image" => ToolResponsePart::Image { mime_type: item.need("mimeType").text(b), data: item.need("data").text(b) },
        other => ToolResponsePart::Other(t(other, b)),
    }
}

fn object(pairs: Vec<(&str, Jv)>) -> Jv { Jv::Obj(pairs.into_iter().map(|(key, value)| (key.to_owned(), value)).collect()) }

fn outcome_text(outcome: Result<Outcome, BuildError>, finish: &[Option<&Text>], b: &Budget) -> String {
    let reported = matches!(&outcome, Ok(Outcome::Success(_) | Outcome::Multiline(_) | Outcome::Closed));
    let list = matches!(&outcome, Ok(Outcome::Multiline(_)));
    let mut value = match outcome {
        Ok(Outcome::Success(text)) => object(vec![("type", units("success")), ("result", units(&s(&text)))]),
        Ok(Outcome::Multiline(items)) => object(vec![("type", units("multiline")), ("result", Jv::Arr(items.iter().map(|item| Jv::Arr(vec![units("char"), units(&s(item))])).collect()))]),
        Ok(Outcome::Fail { text, server_error, .. }) => {
            let mut pairs = vec![("type", units("fail")), ("result", units(&s(&text)))];
            if let Some(flag) = server_error { pairs.push(("failByServerError", Jv::Bool(flag))); }
            object(pairs)
        }
        Ok(Outcome::Closed) => object(vec![("type", units("streaming"))]),
        Ok(Outcome::Errored(error)) => object(vec![("type", units("streaming")), ("error", units(&s(&error)))]),
        Ok(Outcome::Raised(error)) => object(vec![("type", units("thrown")), ("error", units(&s(&error)))]),
        Err(BuildError::Thrown(message)) => object(vec![("type", units("thrown")), ("message", units(&s(&message)))]),
        Err(other) => panic!("the loop stopped with {other:?}"),
    };
    if let Jv::Obj(pairs) = &mut value {
        let shown = |reason: &Option<&Text>| reason.map_or(Jv::Null, |reason| units(&s(reason)));
        match finish.first() {
            Some(_) if reported && list => pairs.push(("finishReasons".to_owned(), Jv::Arr(finish.iter().map(shown).collect()))),
            Some(reason @ Some(_)) if reported => pairs.push(("finishReason".to_owned(), shown(reason))),
            _ => {}
        }
    }
    stringified(&to_value(&value, b), b)
}

/// Compares a replayed loop with the recorded one, after applying the case's pins, and describes the first difference.
pub(crate) fn compare_loop(id: &str, mut observed: Loop, mut expected: Loop, pins: &[Pin], b: &Budget) -> Result<(), String> {
    for pin in pins.iter().filter(|pin| pin.id() == id) {
        match pin {
            Pin::EmptyFollowUp => {
                let (_, repeat) = recorded_calls(&expected);
                expected.trace.truncate(repeat);
                let call = expected.stored.strip_suffix(r#""response":[{"type":"text","text":"Again."}]}}"#).expect("TS overwrites the first receipt");
                expected.stored = [call, r#""response":[{"type":"text","text":"Fact one."}]}}"#].concat();
            }
            Pin::Thrown { ts, rust, .. } => {
                assert_eq!(expected.outcome, stringified(&to_value(&object(vec![("type", units("thrown")), ("error", units(ts))]), b), b), "{id}");
                assert_eq!(observed.outcome, stringified(&to_value(&object(vec![("type", units("thrown")), ("message", units(rust))]), b), b), "{id}");
                assert!(ts.ends_with(&format!(": {rust}")), "{id}");
                observed.outcome = std::mem::take(&mut expected.outcome);
                expected.outcome = observed.outcome.clone();
            }
            Pin::Message { ts, rust, .. } => {
                let escaped = |text: &str| { let quoted = json_text(&units(text)); quoted[1..quoted.len() - 1].to_owned() };
                let (from, to) = (escaped(ts), escaped(rust));
                let mut found = false;
                for event in &mut expected.trace {
                    if let Event::Send { body, .. } = event {
                        if body.contains(&from) { *body = body.replace(&from, &to); found = true; }
                    }
                }
                assert!(found, "{id}: the recorded loop does not feed back `{ts}`");
            }
        }
    }
    if observed == expected { return Ok(()); }
    let index = observed.trace.iter().zip(&expected.trace).take_while(|(left, right)| left == right).count();
    let (left, right) = (observed.trace.get(index), expected.trace.get(index));
    Err(if left != right {
        format!("{id}: event {index} is {left:?}, recorded {right:?}")
    } else if observed.outcome != expected.outcome {
        format!("{id}: outcome {}, recorded {}", observed.outcome, expected.outcome)
    } else {
        format!("{id}: stored {}, recorded {}", observed.stored, expected.stored)
    })
}

/// TS reuses the first call after publishing the prefix for the empty follow-up.
fn recorded_calls(recorded: &Loop) -> (usize, usize) {
    use Event::*;
    let mut calls = recorded.trace.iter().enumerate().filter(|(_, event)| matches!(event, Tool { .. }));
    let (initial, first) = calls.next().expect("initial tool");
    let (repeat, second) = calls.next().expect("repeated tool");
    assert_eq!(first, second);
    assert!(calls.next().is_none());
    assert_eq!(recorded.trace.iter().filter(|event| matches!(event, Send { .. })).count(), 3);
    assert!(matches!(&recorded.trace[initial..], [Tool { .. }, Send { .. }, Show(_), Tool { .. }, Send { .. }, Show(_), ..]));
    (initial, repeat)
}

pub(crate) fn with_follow_up(entry: &Jv, reply: Jv) -> Jv {
    let mut fields = entry.entries().to_vec();
    let (_, Jv::Arr(replies)) = fields.iter_mut().find(|(name, _)| name == "replies").unwrap() else { panic!("expected replies") };
    replies[1] = reply;
    Jv::Obj(fields)
}

/// When the second response actually issues the same call, all recorded effects are required,
/// plus the snapshots from the newly delivered chunks.
pub(crate) fn assert_fresh_call(machine: &mut dyn ToolLoop, entry: &Jv, result: &Jv, b: &Budget) {
    let fresh = with_follow_up(entry, entry.need("replies").list()[0].clone());
    let mut recorded = expected(result, b);
    let (initial, repeat) = recorded_calls(&recorded);
    let Event::Show(prefix) = &recorded.trace[repeat - 1] else { unreachable!() };
    let shows: Vec<_> = recorded.trace[1..initial].iter().map(|event| {
        let Event::Show(text) = event else { panic!("expected initial snapshot") };
        Event::Show(format!("{prefix}\n\n{text}"))
    }).collect();
    recorded.trace.splice(repeat..repeat, shows);
    assert_eq!(drive(machine, &fresh, b), recorded, "fresh identical call");
}

/// Fails with every loop that differs from its record.
pub(crate) fn assert_loops(failures: &[String]) {
    assert!(failures.is_empty(), "{} loops differ from their records:\n{}", failures.len(), failures.join("\n"));
}

/// Runs the machine against the case's scripted replies.
pub(crate) fn drive(machine: &mut dyn ToolLoop, entry: &Jv, b: &Budget) -> Loop {
    let stream = entry.get("stream").is_some_and(Jv::flag);
    let mut aborted = false;
    let mut replies: std::collections::VecDeque<Jv> = entry.need("replies").list().to_vec().into();
    let mut tools: std::collections::VecDeque<Jv> = entry.get("toolReplies").map(|list| list.list().to_vec()).unwrap_or_default().into();
    let mut stored: Option<J> = entry.get("history").map(|history| js::from_value(&to_value(history, b), b).unwrap());
    let mut trace = Vec::new();
    let (mut current, mut chunks): (Option<Jv>, std::collections::VecDeque<Jv>) = (None, Default::default());
    let mut last_parts: Option<Jv> = None;
    let mut uuid = 0;
    let registered: Vec<String> = entry.need("tools").list().iter().map(|tool| tool.need("name").string()).collect();
    let mut step = machine.start();
    let outcome = loop {
        let next = match step {
            Err(error) => break Err(error),
            Ok(Step::Done(outcome)) => break Ok(outcome),
            Ok(Step::Send) => {
                let spec = machine.spec();
                let method = match spec.method { HttpMethod::Post => "POST", HttpMethod::Get => "GET", _ => "OTHER" };
                trace.push(Event::Send { url: spec.url.clone(), method: method.to_owned(), headers: spec.headers.clone(), body: String::from_utf8(spec.body.clone()).expect("utf-8") });
                if aborted && machine.sends_with_signal() {
                    // `fetch` rejects once the signal has fired, before a scripted reply is taken.
                    machine.resume(Reply::Rejected(&t(ABORTED, b)), b)
                } else {
                    let reply = replies.pop_front().expect("a scripted reply");
                    let status = reply.get("status").map(Jv::num).unwrap_or(200.0) as u16;
                    if reply.get("abortAfterSend").is_some_and(Jv::flag) { aborted = true; machine.abort(); }
                    let result = if let Some(message) = reply.get("throws") {
                        machine.resume(Reply::Rejected(&t(&format!("TypeError: {}", message.string()), b)), b)
                    } else if stream {
                        let content_type = match reply.get("contentType") {
                            Some(Jv::Null) => None,
                            Some(value) => Some(value.string()),
                            None => Some(if reply.has("chunks") { "text/event-stream".into() } else { "application/json".into() }),
                        };
                        chunks = reply.get("chunks").map(|list| list.list().to_vec()).unwrap_or_default().into();
                        let content_type = content_type.map(|value| t(&value, b));
                        machine.resume(Reply::Opened { status, content_type: content_type.as_ref() }, b)
                    } else {
                        machine.resume(Reply::Response { status, body: &reply_body(&reply) }, b)
                    };
                    current = Some(reply);
                    result
                }
            }
            Ok(Step::ReadBody) => {
                let reply = current.as_ref().expect("an open response");
                match reply.get("chunks").and_then(|chunks| chunks.list().iter().find_map(|chunk| chunk.get("error"))) {
                    Some(message) => machine.resume(Reply::ReadFailed(&t(&body_read_failed(&message.string()), b)), b),
                    None => machine.resume(Reply::Body(&reply_body(reply)), b),
                }
            }
            Ok(Step::Read) => match chunks.pop_front() {
                Some(chunk) => match chunk.get("error") {
                    Some(message) => machine.resume(Reply::ReadFailed(&t(&format!("TypeError: {}", message.string()), b)), b),
                    None => machine.resume(Reply::Chunk(&chunk_bytes(&chunk)), b),
                },
                None => machine.resume(Reply::Ended, b),
            },
            Ok(Step::CallTool(call)) if !registered.contains(&s(&call.name)) => {
                // `callTool` finds no MCP that lists the tool.
                let text = format!("Tool {} not found on any MCP", s(&call.name));
                last_parts = Some(Jv::Arr(vec![Jv::Obj(vec![("type".into(), units("text")), ("text".into(), units(&text))])]));
                machine.resume(Reply::Tool(Ok(vec![ToolResponsePart::Text(t(&text, b))])), b)
            }
            Ok(Step::CallTool(call)) => {
                trace.push(Event::Tool { name: s(&call.name), args: stringified(&call.arguments, b) });
                let scripted = tools.pop_front().expect("a scripted tool reply");
                if let Some(message) = scripted.get("throws") {
                    last_parts = None;
                    machine.resume(Reply::Tool(Err(t(&format!("Error: {}", message.string()), b))), b)
                } else {
                    let parts = scripted.list().iter().map(|item| part(item, b)).collect();
                    last_parts = Some(scripted);
                    machine.resume(Reply::Tool(Ok(parts)), b)
                }
            }
            Ok(Step::Remember(record)) => {
                let key = match record.key(b).unwrap() {
                    Some(key) => key,
                    None => { uuid += 1; t(&format!("00000000-0000-4000-8000-{uuid:012}"), b) }
                };
                let raw = last_parts.as_ref().expect("a tool response to remember");
                let kept: Vec<Jv> = raw.list().iter().filter(|item| record.response == KeptParts::All || item.need("type").string() == "text").cloned().collect();
                let id = if record.id.truthy() { js::from_value(&record.id, b).unwrap() } else { J::Str(key.copy(b).unwrap()) };
                let mut call = js::new_object();
                js::set_str(&mut call, "id", id, b).unwrap();
                js::set_str(&mut call, "name", J::Str(record.name.copy(b).unwrap()), b).unwrap();
                js::set_str(&mut call, "arg", js::from_value(&record.arg, b).unwrap(), b).unwrap();
                let mut entry = js::new_object();
                js::set_str(&mut entry, "call", call, b).unwrap();
                js::set_str(&mut entry, "response", js::from_value(&to_value(&Jv::Arr(kept), b), b).unwrap(), b).unwrap();
                js::set(stored.get_or_insert_with(js::new_object), key.copy(b).unwrap(), entry, b).unwrap();
                machine.resume(Reply::Remembered(Ok(key)), b)
            }
            Ok(Step::Show(text)) => { trace.push(Event::Show(s(&text))); machine.resume(Reply::Ack, b) }
            Ok(Step::Alert(text)) => { trace.push(Event::Alert(s(&text))); machine.resume(Reply::Ack, b) }
        };
        step = next;
    };
    let outcome = outcome_text(outcome, &machine.finish_reasons(), b);
    let stored = match stored {
        None => "null".to_owned(),
        Some(value) => String::from_utf8(super::wire::stringify(&value, b).unwrap().expect("an object")).unwrap(),
    };
    Loop { trace, outcome, stored }
}

/// The case named `id` and the result recorded for it.
pub(crate) fn record_of<'a>(fixture: &'a Jv, recorded: &'a Jv, id: &str) -> (&'a Jv, &'a Jv) {
    let find = |file: &'a Jv| file.need("cases").list().iter().find(|row| row.need("id").string() == id).unwrap_or_else(|| panic!("no case {id}"));
    (find(fixture), find(recorded).need("result"))
}

/// Starts a buffered machine, checks that starting it again is refused without disturbing it, and answers its send
/// with the case's first reply, which the machine declines as `decline` before any tool runs.
pub(crate) fn assert_declines_before_tools(machine: &mut dyn ToolLoop, entry: &Jv, decline: &str, b: &Budget) {
    assert!(matches!(machine.start(), Ok(Step::Send)));
    assert!(matches!(machine.start(), Err(BuildError::Unsupported("tool-loop-reply-out-of-order"))));
    let reply = &entry.need("replies").list()[0];
    let status = reply.get("status").map(Jv::num).unwrap_or(200.0) as u16;
    match machine.resume(Reply::Response { status, body: &reply_body(reply) }, b) {
        Err(BuildError::Unsupported(name)) => assert_eq!(name, decline),
        other => panic!("expected the {decline} decline, got {other:?}"),
    }
}

/// The tool-call history a case starts with, keyed the way `decodeToolCall` looks it up.
pub(crate) fn history_entry<'a>(entry: &'a Jv, marker: &Text, b: &Budget) -> Option<&'a Jv> {
    let key = super::tools::tool_call_key(marker, b).unwrap()?;
    entry.get("history")?.get(&s(&key))
}
