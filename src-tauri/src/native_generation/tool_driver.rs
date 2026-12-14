//! The host side of a send's tool loop. A family's [`ToolLoop`] machine owns the request body and yields steps; this
//! driver performs them for any family: a follow-up request after the journal claim of [`FollowUps`] (each through the
//! family's [`FollowUpSend`], which runs the interceptors, the exchange and the network log), a tool call through
//! [`Tools`], a record of the call for the chat's `toolCalls`, and an alert. Streamed rounds are not driven here yet.
//!
//! What a family supplies: its machine, the first response it already read, how a follow-up is sent, and how a tool's
//! result becomes the parts its machine reads ([`chat_parts`] for Chat Completions).
#![cfg_attr(not(test), allow(dead_code))]

use super::ollama_transport::{self as transport, Failure, Stage, TransportContext};
use super::provider_http as http;
use super::tools::{Pending, Settled, Tools, ToolsError};
use risunest_ir::chat::copy_value;
use risunest_ir::{json, Budget, Error, Text, Value};
use risunest_providers::common::tool_loop::{KeptParts, Outcome, Reply, Step, ToolCallRecord, ToolLoop};
use risunest_providers::common::tools::ToolResponsePart;
use risunest_providers::common::BuildError;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};

/// The journal side of follow-up requests.
pub(super) trait FollowUps: Send {
    /// Claims the next follow-up request inside the send's attempt. `Ok(false)`: a stop or terminal decision was
    /// admitted first, so the request is not sent.
    fn claim(&mut self) -> Pending<'_, Result<bool, Failure>>;
}

/// How a family sends the body its machine holds after a tool round.
pub(super) trait FollowUpSend<M: ToolLoop>: Send {
    /// Interceptors can mutate the machine's body before it is sent, including on a failed request.
    fn send<'a>(&'a mut self, machine: &'a mut M, context: &'a TransportContext) -> Pending<'a, Result<(u16, Text), Failure>>;
}

/// The `toolCalls` records of one send, in the order `encodeToolCall` stored them: each key with its record.
#[derive(Debug, Default)]
pub(crate) struct ToolCallRecords(Mutex<Vec<(String, serde_json::Value)>>);

impl ToolCallRecords {
    fn push(&self, key: String, record: serde_json::Value) { self.0.lock().unwrap_or_else(PoisonError::into_inner).push((key, record)); }
    /// Every record so far.
    pub(crate) fn snapshot(&self) -> Vec<(String, serde_json::Value)> { self.0.lock().unwrap_or_else(PoisonError::into_inner).clone() }
}

/// What one send's tool loop keeps between its steps.
pub(super) struct ToolSession {
    tools: Tools,
    follow_ups: Box<dyn FollowUps>,
    records: Arc<ToolCallRecords>,
    /// The texts of `alertError` calls, in order.
    alerts: Vec<Text>,
    alert_sink: Option<Arc<dyn Fn(String) + Send + Sync>>,
    /// Whether a tool ran, after which a decline can no longer fall back to TypeScript.
    tools_ran: bool,
    /// What the last tool call resolved with, for the record that follows it.
    last_result: Option<Value>,
}

impl ToolSession {
    pub(super) fn new(tools: Tools, follow_ups: Box<dyn FollowUps>, records: Arc<ToolCallRecords>) -> Self {
        Self { tools, follow_ups, records, alerts: Vec::new(), alert_sink: None, tools_ran: false, last_result: None }
    }

    pub(super) fn with_alerts(mut self, sink: Arc<dyn Fn(String) + Send + Sync>) -> Self {
        self.alert_sink = Some(sink);
        self
    }

    pub(super) fn tools_ran(&self) -> bool { self.tools_ran }

    pub(super) fn has_entries(&self) -> bool { self.tools.has_entries() }

    pub(super) fn tools_mut(&mut self) -> &mut Tools { &mut self.tools }

    /// The alerts the loop raised, in order.
    pub(super) fn take_alerts(&mut self) -> Vec<String> { std::mem::take(&mut self.alerts).iter().map(lossy).collect() }

    fn remember(&mut self, record: &ToolCallRecord, key: &Text, budget: &Budget) -> Result<(), Error> {
        let to_json = |value: &Value| -> Result<serde_json::Value, Error> {
            Ok(match json::stringify(value, budget)? {
                Some(text) => serde_json::from_str(&lossy(&text)).map_err(|_| Error::Invariant("tool-record-json"))?,
                None => serde_json::Value::Null,
            })
        };
        // `call.call.id = call.call.id || v4()`.
        let id = if record.id.truthy() { to_json(&record.id)? } else { serde_json::Value::String(lossy(key)) };
        let mut call = serde_json::Map::new();
        call.insert("id".into(), id);
        call.insert("name".into(), serde_json::Value::String(lossy(&record.name)));
        if !matches!(record.arg, Value::Undefined) { call.insert("arg".into(), to_json(&record.arg)?); }
        let mut response = Vec::new();
        if let Some(Value::Array(parts)) = &self.last_result {
            for part in parts.as_slice() {
                budget.work(1)?;
                let keep = match record.response {
                    KeptParts::All => true,
                    KeptParts::Text => matches!(part.get(b"type", budget)?, Some(Value::Text(kind)) if kind.equals_ascii(b"text")),
                };
                // `undefined` and functions are `null` inside an array.
                if keep { response.push(to_json(part)?); }
            }
        }
        let mut stored = serde_json::Map::new();
        stored.insert("call".into(), serde_json::Value::Object(call));
        stored.insert("response".into(), serde_json::Value::Array(response));
        self.records.push(lossy(key), serde_json::Value::Object(stored));
        Ok(())
    }
}

fn lossy(text: &Text) -> String { text.as_unicode().map_or_else(|| String::from_utf16_lossy(&text.units().collect::<Vec<_>>()), str::to_owned) }

/// The parts the Chat Completions loop reads from what `callTool` resolved with:
/// `(await callTool(...)).filter(m => m.type === 'text')`, whose `TypeError` the call's `catch` reports.
pub(super) fn chat_parts(value: &Value, budget: &Budget) -> Result<Result<Vec<ToolResponsePart>, Text>, Error> {
    let thrown = |message: String| Text::from_str(&format!("TypeError: {message}"), budget);
    let Value::Array(items) = value else {
        return Ok(Err(match value {
            Value::Undefined => thrown("Cannot read properties of undefined (reading 'filter')".into())?,
            Value::Null => thrown("Cannot read properties of null (reading 'filter')".into())?,
            _ => thrown("(intermediate value).filter is not a function".into())?,
        }));
    };
    let mut parts = Vec::new();
    for item in items.as_slice() {
        budget.work(1)?;
        let kind = match item {
            Value::Undefined => return Ok(Err(thrown("Cannot read properties of undefined (reading 'type')".into())?)),
            Value::Null => return Ok(Err(thrown("Cannot read properties of null (reading 'type')".into())?)),
            Value::Object(_) => item.get(b"type", budget)?,
            _ => None,
        };
        parts.push(match kind {
            Some(Value::Text(kind)) if kind.equals_ascii(b"text") => match item.get(b"text", budget)? {
                Some(Value::Text(text)) => ToolResponsePart::Text(text.copy(budget)?),
                Some(other) => ToolResponsePart::Text(other.to_text(budget)?),
                None => ToolResponsePart::Text(Value::Undefined.to_text(budget)?),
            },
            Some(Value::Text(kind)) if kind.equals_ascii(b"image") => match (item.get(b"mimeType", budget)?, item.get(b"data", budget)?) {
                (Some(Value::Text(mime_type)), Some(Value::Text(data))) =>
                    ToolResponsePart::Image { mime_type: mime_type.copy(budget)?, data: data.copy(budget)? },
                _ => ToolResponsePart::Other(kind.copy(budget)?),
            },
            Some(kind) => ToolResponsePart::Other(kind.to_text(budget)?),
            None => ToolResponsePart::Other(Value::Undefined.to_text(budget)?),
        });
    }
    Ok(Ok(parts))
}

/// What ends a listing or a loop outside the client's and the machine's own results.
pub(super) fn tools_failure(error: ToolsError) -> Failure {
    match error {
        ToolsError::Budget(error) => transport::at(Stage::Request, error),
        ToolsError::Thrown(message) => Failure::Sdk { stage: Stage::Request, message },
        ToolsError::Declined(_) => http::diagnostic("unsupported", Stage::Request, Some("tools-remote-url"), None, None),
        ToolsError::Protocol(name) => http::diagnostic("compat", Stage::Request, Some(name), None, None),
    }
}

/// A machine error: before any tool ran, the reply is one the send cannot run; afterwards the request ends.
fn machine_failure(error: BuildError, tools_ran: bool) -> Failure {
    match error {
        BuildError::Budget(error) => transport::at(Stage::BufferedJson, error),
        BuildError::Unsupported(_) if !tools_ran => http::diagnostic("decode", Stage::BufferedJson, Some("unsupported-reply"), None, None),
        BuildError::Unsupported(name) => http::diagnostic("compat", Stage::BufferedJson, Some(name), None, None),
        BuildError::Fail(_) | BuildError::Thrown(_) => Failure::Type { stage: Stage::BufferedJson, operation: "tool-loop" },
    }
}

/// `String(error)` of what `fetch` rejects with once the caller's signal fired.
const ABORTED: &str = "AbortError: signal is aborted without reason";

/// Runs a buffered tool loop from the first response the family read (`status` and its body text) to the machine's
/// outcome. A stop after a tool call or during a follow-up aborts the machine, which sends nothing more; the calls of
/// the round finish first, since `callTool` ignores the stop, and the send then ends as stopped.
pub(super) async fn run_buffered<M: ToolLoop + Send>(machine: &mut M, status: u16, body: &Text, session: &mut ToolSession,
    sender: &mut dyn FollowUpSend<M>, context: &TransportContext) -> Result<Outcome, Failure> {
    // The loop answers every step it is given once a stop is heard, so its own work does not observe the stop.
    let mut budget = Budget::new(*context.budget.limits(), Arc::new(AtomicBool::new(false))).map_err(|error| transport::at(Stage::Request, error))?;
    let failed = |tools_ran: bool| move |error: BuildError| machine_failure(error, tools_ran);
    if !matches!(machine.start().map_err(failed(false))?, Step::Send) { return Err(Failure::Type { stage: Stage::BufferedJson, operation: "tool-loop-start" }); }
    let first = body.as_unicode().ok_or(Failure::Type { stage: Stage::BufferedJson, operation: "response-text" })?;
    let mut step = machine.resume(Reply::Response { status, body: first.as_bytes() }, &budget).map_err(failed(false))?;
    let mut stopped = false;
    loop {
        budget.restart_interval().map_err(|error| transport::at(Stage::Request, error))?;
        let tools_ran = session.tools_ran;
        step = match step {
            Step::Done(_) if stopped => return Err(Failure::Cancelled),
            Step::Done(outcome) => return Ok(outcome),
            Step::Send => {
                let sent = if context.cancel.is_cancelled() { Err(Failure::Cancelled) }
                    else if !session.follow_ups.claim().await? { Err(Failure::Cancelled) }
                    else { sender.send(machine, context).await };
                match sent {
                    Ok((status, body)) => {
                        let body = body.as_unicode().ok_or(Failure::Type { stage: Stage::BufferedJson, operation: "response-text" })?;
                        machine.resume(Reply::Response { status, body: body.as_bytes() }, &budget)
                    }
                    Err(Failure::Cancelled | Failure::ConsumerCancelled) => {
                        stopped = true;
                        machine.abort();
                        let aborted = Text::from_str(ABORTED, &budget).map_err(|error| transport::at(Stage::Request, error))?;
                        machine.resume(Reply::Rejected(&aborted), &budget)
                    }
                    // The page catches interceptor throws. A lost or invalid host reply still ends the send.
                    Err(failure @ (Failure::Limit(_) | Failure::Allocation | Failure::Provider { category: "plugin", .. })) => return Err(failure),
                    // `globalFetch` answers a request that failed as a failed response, which the round retries.
                    Err(failure) => {
                        let text = Text::from_str(&rejected_text(&failure), &budget).map_err(|error| transport::at(Stage::Request, error))?;
                        machine.resume(Reply::Rejected(&text), &budget)
                    }
                }
            }
            Step::CallTool(invocation) => {
                session.tools_ran = true;
                let settled: Settled = session.tools.call(&invocation.name, &invocation.arguments, &budget).await.map_err(tools_failure)?;
                if context.cancel.is_cancelled() {
                    stopped = true;
                    machine.abort();
                }
                let reply = match settled {
                    Ok(value) => {
                        let parts = chat_parts(&value, &budget).map_err(|error| transport::at(Stage::Request, error))?;
                        session.last_result = Some(copy_value(&value, 0, &budget).map_err(|error| transport::at(Stage::Request, error))?);
                        parts
                    }
                    Err(thrown) => { session.last_result = None; Err(thrown) }
                };
                machine.resume(Reply::Tool(reply), &budget)
            }
            Step::Remember(record) => {
                let key = match record.key(&budget).map_err(|error| transport::at(Stage::Request, error))? {
                    Some(key) => key,
                    None => Text::from_str(&uuid::Uuid::new_v4().to_string(), &budget).map_err(|error| transport::at(Stage::Request, error))?,
                };
                session.remember(&record, &key, &budget).map_err(|error| transport::at(Stage::Request, error))?;
                machine.resume(Reply::Remembered(Ok(key)), &budget)
            }
            Step::Alert(text) => {
                if let Some(sink) = &session.alert_sink { sink(lossy(&text)); }
                else { session.alerts.push(text); }
                machine.resume(Reply::Ack, &budget)
            }
            // A buffered machine never reads a stream.
            Step::Show(_) | Step::Read | Step::ReadBody => return Err(Failure::Type { stage: Stage::BufferedJson, operation: "tool-loop-stream" }),
        }.map_err(failed(tools_ran || session.tools_ran))?;
    }
}

fn rejected_text(failure: &Failure) -> String {
    match failure {
        Failure::Provider { message: Some(message), .. } => format!("TypeError: {}", String::from_utf16_lossy(message)),
        _ => "TypeError: Failed to fetch".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::provider::HttpRequestSpec;

    fn budget() -> Budget { Budget::new(crate::native_generation::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap() }

    fn shown(parts: Result<Vec<ToolResponsePart>, Text>) -> String {
        match parts {
            Ok(parts) => parts.iter().map(|part| match part {
                ToolResponsePart::Text(text) => format!("text:{}", lossy(text)),
                ToolResponsePart::Image { mime_type, data } => format!("image:{}:{}", lossy(mime_type), lossy(data)),
                ToolResponsePart::Other(kind) => format!("other:{}", lossy(kind)),
            }).collect::<Vec<_>>().join(","),
            Err(thrown) => format!("threw:{}", lossy(&thrown)),
        }
    }

    // What the Chat loop reads from each form `callTool` can resolve with.
    #[test]
    fn chat_parts_follow_the_text_filter_and_the_errors_it_throws() {
        let budget = budget();
        let cases = [
            (r#"[{"type":"text","text":"a"},{"type":"image","mimeType":"image/png","data":"AA=="},{"type":"resource"},"s",{"type":"text","text":"b"}]"#,
                "text:a,image:image/png:AA==,other:resource,other:undefined,text:b"),
            ("[]", ""),
            (r#"[{"type":"text"}]"#, "text:undefined"),
            (r#"[{"type":"text","text":"a"},null]"#, "threw:TypeError: Cannot read properties of null (reading 'type')"),
            ("null", "threw:TypeError: Cannot read properties of null (reading 'filter')"),
            (r#"{"type":"text"}"#, "threw:TypeError: (intermediate value).filter is not a function"),
            (r#""text""#, "threw:TypeError: (intermediate value).filter is not a function"),
        ];
        for (input, expected) in cases {
            let value = json::parse_json(input, &budget).unwrap();
            assert_eq!(shown(chat_parts(&value, &budget).unwrap()), expected, "{input}");
        }
        assert_eq!(shown(chat_parts(&Value::Undefined, &budget).unwrap()), "threw:TypeError: Cannot read properties of undefined (reading 'filter')");
    }

    // The record `encodeToolCall` stores: the call's id or the key it was given, and only the text parts of the result.
    #[test]
    fn a_record_keeps_the_call_and_the_text_parts_of_its_result() {
        let budget = budget();
        let records = Arc::new(ToolCallRecords::default());
        let mut session = ToolSession::new(Tools::empty_for_tests(), Box::new(NoFollowUps), records.clone());
        session.last_result = Some(json::parse_json(r#"[{"type":"text","text":"a","extra":1},{"type":"image","data":"x"},{"type":"text","text":"b"}]"#, &budget).unwrap());
        let record = ToolCallRecord { id: Value::Text(Text::from_str("call_1", &budget).unwrap()), name: Text::from_str("roll", &budget).unwrap(),
            arg: Value::Text(Text::from_str("{\"n\":1}", &budget).unwrap()), response: KeptParts::Text };
        session.remember(&record, &Text::from_str("call_1", &budget).unwrap(), &budget).unwrap();
        let unnamed = ToolCallRecord { id: Value::Text(Text::from_str("", &budget).unwrap()), name: Text::from_str("roll", &budget).unwrap(),
            arg: Value::Text(Text::from_str("", &budget).unwrap()), response: KeptParts::Text };
        session.remember(&unnamed, &Text::from_str("fresh-key", &budget).unwrap(), &budget).unwrap();
        assert_eq!(records.snapshot(), vec![
            ("call_1".to_owned(), serde_json::json!({"call": {"id": "call_1", "name": "roll", "arg": "{\"n\":1}"},
                "response": [{"type": "text", "text": "a", "extra": 1}, {"type": "text", "text": "b"}]})),
            ("fresh-key".to_owned(), serde_json::json!({"call": {"id": "fresh-key", "name": "roll", "arg": ""},
                "response": [{"type": "text", "text": "a", "extra": 1}, {"type": "text", "text": "b"}]})),
        ]);
    }

    struct NoFollowUps;
    impl FollowUps for NoFollowUps {
        fn claim(&mut self) -> Pending<'_, Result<bool, Failure>> { Box::pin(async { Ok(false) }) }
    }

    /// Claims every follow-up and counts the claims.
    struct Claims(Arc<std::sync::atomic::AtomicUsize>);
    impl FollowUps for Claims {
        fn claim(&mut self) -> Pending<'_, Result<bool, Failure>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(true) })
        }
    }

    /// Answers every follow-up with one response and keeps the bodies it was asked to send.
    struct Sender { bodies: Vec<Vec<u8>>, reply: &'static str }
    impl FollowUpSend<Scripted> for Sender {
        fn send<'a>(&'a mut self, machine: &'a mut Scripted, _: &'a TransportContext) -> Pending<'a, Result<(u16, Text), Failure>> {
            self.bodies.push(machine.spec().body.clone());
            let reply = self.reply;
            Box::pin(async move { Text::from_str(reply, &budget()).map(|body| (200, body)).map_err(|error| transport::at(Stage::Request, error)) })
        }
    }

    /// One tool `roll` whose call runs `during` before it resolves with one text part.
    struct Roll { during: Box<dyn Fn() -> Result<(), ToolsError> + Send> }
    impl super::super::tools::Executor for Roll {
        fn initialize<'a>(&'a mut self, _: &'a Budget) -> Pending<'a, Result<bool, ToolsError>> { Box::pin(async { Ok(true) }) }
        fn tools<'a>(&'a mut self, budget: &'a Budget) -> Pending<'a, Result<Settled, ToolsError>> {
            Box::pin(async move { Ok(Ok(json::parse_json(r#"[{"name":"roll"}]"#, budget)?)) })
        }
        fn call<'a>(&'a mut self, _: &'a Text, _: &'a Value, budget: &'a Budget) -> Pending<'a, Result<Settled, ToolsError>> {
            Box::pin(async move {
                (self.during)()?;
                Ok(Ok(json::parse_json(r#"[{"type":"text","text":"done"}]"#, budget)?))
            })
        }
    }

    /// A machine that answers each reply with the next scripted step and keeps what it was given.
    struct Scripted { steps: std::collections::VecDeque<Step>, seen: Vec<String>, aborted: bool, spec: HttpRequestSpec }
    impl ToolLoop for Scripted {
        fn start(&mut self) -> Result<Step, BuildError> { Ok(Step::Send) }
        fn resume(&mut self, reply: Reply<'_>, _: &Budget) -> Result<Step, BuildError> {
            self.seen.push(match reply {
                Reply::Response { status, body } => format!("response {status} {}", String::from_utf8_lossy(body)),
                Reply::Rejected(error) => format!("rejected {}", lossy(error)),
                Reply::Tool(parts) => format!("tool {}", shown(parts)),
                Reply::Remembered(Ok(key)) => format!("remembered {}", lossy(&key)),
                Reply::Ack => "ack".to_owned(),
                _ => "other".to_owned(),
            });
            Ok(self.steps.pop_front().expect("a scripted step"))
        }
        fn spec(&self) -> &HttpRequestSpec { &self.spec }
        fn abort(&mut self) { self.aborted = true; }
    }

    fn scripted(steps: Vec<Step>) -> Scripted {
        let spec = HttpRequestSpec { method: risunest_ir::provider::HttpMethod::Post, url: "http://127.0.0.1:9/v1/chat/completions".into(),
            headers: Vec::new(), body: b"{}".to_vec(), response: risunest_ir::provider::ResponseKind::Buffered };
        Scripted { steps: steps.into(), seen: Vec::new(), aborted: false, spec }
    }

    fn roll_round(budget: &Budget) -> Vec<Step> {
        let text = |value: &str| Text::from_str(value, budget).unwrap();
        vec![
            Step::CallTool(risunest_providers::common::tool_loop::ToolInvocation { name: text("roll"), arguments: json::parse_json("{}", budget).unwrap() }),
            Step::Remember(ToolCallRecord { id: Value::Text(text("call_1")), name: text("roll"), arg: Value::Text(text("{}")), response: KeptParts::Text }),
            Step::Send,
        ]
    }

    fn tool_session(during: Box<dyn Fn() -> Result<(), ToolsError> + Send>, follow_ups: Box<dyn FollowUps>) -> (ToolSession, Arc<ToolCallRecords>) {
        let records = Arc::new(ToolCallRecords::default());
        let tools = Tools::with_executors(crate::native_mcp::McpOwner::default(), vec!["roll".into()], vec![("roll".into(), Box::new(Roll { during }) as Box<dyn super::super::tools::Executor>)]);
        (ToolSession::new(tools, follow_ups, records.clone()), records)
    }

    fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(future)
    }

    // D10: a stop heard while a tool runs lets the call finish and its record stay; nothing more is sent, the alert of the
    // unanswered round is raised and the send ends stopped.
    #[test]
    fn a_stop_during_a_call_finishes_the_call_and_sends_nothing_more() {
        let budget = budget();
        let context = TransportContext::new(crate::native_generation::prepare::PREPARATION_LIMITS, super::super::ollama_decode::Cancellation::new()).unwrap();
        let cancel = context.cancel.clone();
        let claims = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (mut session, records) = tool_session(Box::new(move || { cancel.cancel(); Ok::<(), ToolsError>(()) }), Box::new(Claims(claims.clone())));
        let mut steps = roll_round(&budget);
        steps.push(Step::Alert(Text::from_str("Failed to fetch model response after tool execution", &budget).unwrap()));
        steps.push(Step::Done(Outcome::Success(Text::from_str("composed", &budget).unwrap())));
        let mut machine = scripted(steps);
        let mut sender = Sender { bodies: Vec::new(), reply: "{}" };
        let first = Text::from_str("{\"first\":1}", &budget).unwrap();
        let result = block_on(run_buffered(&mut machine, 200, &first, &mut session, &mut sender, &context));
        assert!(matches!(result, Err(Failure::Cancelled)), "{result:?}");
        assert!(machine.aborted);
        assert_eq!(machine.seen, ["response 200 {\"first\":1}", "tool text:done", "remembered call_1", format!("rejected {ABORTED}").as_str(), "ack"]);
        assert!(sender.bodies.is_empty());
        assert_eq!(claims.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(records.snapshot().iter().map(|(key, _)| key.as_str()).collect::<Vec<_>>(), ["call_1"]);
        assert_eq!(session.take_alerts(), ["Failed to fetch model response after tool execution"]);
    }

    // D7: each follow-up is claimed before it is sent; a refused claim sends nothing and ends the send stopped.
    #[test]
    fn a_follow_up_is_claimed_before_it_is_sent_and_a_refused_claim_sends_nothing() {
        let budget = budget();
        let context = TransportContext::new(crate::native_generation::prepare::PREPARATION_LIMITS, super::super::ollama_decode::Cancellation::new()).unwrap();
        let claims = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (mut session, _) = tool_session(Box::new(|| Ok::<(), ToolsError>(())), Box::new(Claims(claims.clone())));
        let mut steps = roll_round(&budget);
        steps.push(Step::Done(Outcome::Success(Text::from_str("composed", &budget).unwrap())));
        let mut machine = scripted(steps);
        let mut sender = Sender { bodies: Vec::new(), reply: "{\"second\":2}" };
        let first = Text::from_str("{}", &budget).unwrap();
        let result = block_on(run_buffered(&mut machine, 200, &first, &mut session, &mut sender, &context));
        assert!(matches!(&result, Ok(Outcome::Success(text)) if lossy(text) == "composed"), "{result:?}");
        assert_eq!(claims.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(sender.bodies, [b"{}".to_vec()]);
        assert_eq!(machine.seen.last().map(String::as_str), Some("response 200 {\"second\":2}"));

        let (mut refused, _) = tool_session(Box::new(|| Ok::<(), ToolsError>(())), Box::new(NoFollowUps));
        let mut steps = roll_round(&budget);
        steps.push(Step::Done(Outcome::Success(Text::from_str("composed", &budget).unwrap())));
        let mut machine = scripted(steps);
        let mut sender = Sender { bodies: Vec::new(), reply: "{}" };
        let result = block_on(run_buffered(&mut machine, 200, &first, &mut refused, &mut sender, &context));
        assert!(matches!(result, Err(Failure::Cancelled)), "{result:?}");
        assert!(machine.aborted && sender.bodies.is_empty());
    }

    // An engine limit a tool reaches ends the send under the limit's name, with nothing more sent.
    #[test]
    fn a_limit_a_tool_reaches_ends_the_send_under_its_name() {
        let budget = budget();
        let context = TransportContext::new(crate::native_generation::prepare::PREPARATION_LIMITS, super::super::ollama_decode::Cancellation::new()).unwrap();
        let (mut session, records) = tool_session(Box::new(|| Err::<(), ToolsError>(ToolsError::Budget(Error::Limit("work")))), Box::new(Claims(Default::default())));
        let mut machine = scripted(roll_round(&budget));
        let mut sender = Sender { bodies: Vec::new(), reply: "{}" };
        let first = Text::from_str("{}", &budget).unwrap();
        let result = block_on(run_buffered(&mut machine, 200, &first, &mut session, &mut sender, &context));
        assert!(matches!(result, Err(Failure::Limit("work"))), "{result:?}");
        assert!(session.tools_ran(), "a failed invocation must bar replay of the send");
        assert!(sender.bodies.is_empty() && records.snapshot().is_empty());
    }
}
