//! One streamed attempt owns the create, every poll and the optional best-effort cancellation.

use super::{
    anthropic_transport::{build_failure, AnthropicConfig},
    ollama_decode::Cancellation,
    ollama_transport::{self as transport, Delivery, Failure, Stage, TransportContext, TransportLimits},
    provider_http::{self as http, DiagnosticSecrets},
    request_history::SentRequest,
};
use risunest_formats::ids::{Ids, RandomIds};
use risunest_ir::{clock::{Clock, System}, provider::HttpRequestSpec, rng::OsEntropy, stage::StageError, OwnedVec, Text, Value};
use risunest_providers::anthropic::{
    batch::{BatchReply, BatchRequest, BatchSession, Step}, request::BuiltRequest, BuildError,
};
use std::{sync::Arc, time::Duration};

const SOURCE: &str = "native-generation-anthropic";

async fn exchange(spec: HttpRequestSpec, limits: TransportLimits, context: &TransportContext)
    -> Result<(u16, OwnedVec<u8>, Option<Arc<SentRequest>>), Failure> {
    #[cfg(not(test))]
    let local_idle = None;
    #[cfg(test)]
    let local_idle = tests::LOCAL_IDLE.try_with(|idle| *idle).ok();
    let opened = http::exchange_streamed(spec, limits, context, SOURCE, local_idle).await?;
    let (status, request) = (opened.status, opened.request.clone());
    let mut body = opened.into_body(limits, context)?;
    let at = |error| transport::at(Stage::Body, error);
    let mut bytes = OwnedVec::new(&context.budget).map_err(at)?;
    while let Some(chunk) = body.pull(&context.cancel).await.map_err(|error| http::read_failure(error.into(), status))? {
        if chunk.bytes().len() > limits.max_buffered_bytes - bytes.as_slice().len() {
            return Err(Failure::Limit("buffered-body-bytes"));
        }
        bytes.extend(chunk.bytes()).map_err(at)?;
    }
    Ok((status, bytes, request))
}

async fn cancel(session: &mut BatchSession, _config: &AnthropicConfig, limits: TransportLimits, context: &TransportContext) {
    let Ok(mut detached) = context.detached(Cancellation::new()) else { return };
    let Ok(Step::Send(BatchRequest { mut spec, abortable: false })) = session.cancel(&detached.budget) else { return };
    let bound = Duration::from_secs(3);
    #[cfg(test)]
    let bound = _config.batch_cancel_timeout_ms.map(Duration::from_millis).unwrap_or(bound);
    // The WebView may have already stopped serving callbacks. Reserve time for the POST in that case.
    let send = async {
        detached.interceptors = context.interceptors.clone();
        let intercept = http::intercept(&mut spec, "anthropic_batching_cancel", http::BodyForm::Text, &detached);
        if tokio::time::timeout(bound / 2, intercept).await.is_err() {
            detached.cancel.cancel();
            detached = context.detached(Cancellation::new())?;
        }
        http::exchange(spec, limits, &detached, SOURCE).await
    };
    let _ = tokio::time::timeout(bound, send).await;
}

fn invalid_step() -> Failure {
    http::diagnostic("decode", Stage::StreamJson, Some("batch-step-order"), None,
        Some("Anthropic batch request was out of sequence".encode_utf16().collect()))
}

fn invalid_reply(error: BuildError) -> Failure {
    match error {
        BuildError::Budget(error) => transport::at(Stage::StreamJson, error),
        _ => http::diagnostic("decode", Stage::StreamJson, Some("unsupported-reply"), None,
            Some("Anthropic returned an invalid batch reply".encode_utf16().collect())),
    }
}

#[allow(clippy::too_many_arguments)]
async fn watch(session: &mut BatchSession, mut step: Step, config: &AnthropicConfig, limits: TransportLimits,
    context: &TransportContext, delivery: &mut Delivery<'_>, keys: &DiagnosticSecrets, created: Option<&SentRequest>) -> Result<(), Failure> {
    delivery.batch_created().await?;
    // Work and JSON value counts accumulate. A status read and its optional results read share one interval.
    let mut poll = context.detached(context.cancel.clone())?;
    let mut status = None;
    loop {
        step = match step {
            Step::Wait { ms } => {
                let delay = Duration::from_millis(u64::from(ms));
                #[cfg(test)]
                let delay = config.batch_timing.map(|(wait, _)| Duration::from_millis(wait)).unwrap_or(delay);
                tokio::select! { biased;
                    _ = context.cancel.cancelled() => return Err(Failure::Cancelled),
                    _ = tokio::time::sleep(delay) => {}
                }
                poll.budget.restart_interval().map_err(|error| transport::at(Stage::Request, error))?;
                status = None;
                let now = System.now_ms() as i64;
                #[cfg(test)]
                let now = now + config.batch_timing.map_or(0, |(_, elapsed)| elapsed);
                session.waited(false, now, &poll.budget).map_err(invalid_reply)?
            }
            Step::Send(BatchRequest { spec, abortable: true }) => {
                // fetchNative only invokes body interceptors on requests with a body, never these GETs.
                let bytes;
                let error;
                let url = spec.url.clone();
                let reply = match exchange(spec, limits, &poll).await {
                    Ok((code, body, _)) => {
                        status = Some(code);
                        bytes = body;
                        // The batch is one request to the reader, answered by its result.
                        if let Some(created) = created.filter(|_| code != 200 || url.ends_with("/results")) {
                            created.answered(&url, bytes.as_slice());
                        }
                        BatchReply::Http { status: code, body: bytes.as_slice() }
                    }
                    Err(Failure::Provider { category: "network" | "decode", .. }) => {
                        error = Text::from_str("HTTP request failed", &poll.budget).map_err(|error| transport::at(Stage::Body, error))?;
                        BatchReply::Transport { error: &error }
                    }
                    Err(failure) => return Err(failure),
                };
                session.replied(reply, System.now_ms() as i64, &poll.budget).map_err(invalid_reply)?
            }
            Step::Error(text) => {
                let category = if status.is_some_and(|code| code != 200) { "http" } else { "decode" };
                let prefix = if text.len_units() == 0 { "Error" } else { "Error: " };
                let at = |error| transport::at(Stage::StreamJson, error);
                let mut rendered = Text::from_str(prefix, &poll.budget).map_err(at)?;
                rendered.append(&text).map_err(at)?;
                let message = config.secrets(&poll.budget)?.shown(&rendered, &poll.budget)?;
                return Err(http::diagnostic(category, Stage::StreamJson, None, status, Some(message)));
            }
            Step::Done(text) => {
                // A canceled item closes the stream without a snapshot. An empty success still runs output scripts.
                let value = match text {
                    Some(text) => Value::Text(keys.output(text, &poll.budget)?),
                    None => Value::Undefined,
                };
                return delivery.publish_snapshot(value, limits, false, true).await;
            }
            _ => return Err(invalid_step()),
        };
    }
}

pub(super) async fn execute(built: BuiltRequest, config: &AnthropicConfig, limits: TransportLimits, context: &TransportContext,
    delivery: &mut Delivery<'_>, allow_retry: &mut bool) -> Result<(), Failure> {
    let budget = &context.budget;
    let id = RandomIds(OsEntropy).next_id(budget).map_err(|error| match error {
        StageError::Cancelled => Failure::Cancelled,
        _ => Failure::Limit("batch-custom-id"),
    })?;
    let (mut session, create) = BatchSession::start(&built, &id, budget).map_err(|error| build_failure(error, config, budget))?;
    drop(built);
    let Step::Send(BatchRequest { mut spec, abortable: true }) = create else {
        return Err(invalid_step());
    };
    #[cfg(test)]
    assert_eq!(reqwest::Url::parse(&spec.url).unwrap().host_str(), Some("127.0.0.1"));
    let keys = config.reply_keys(&spec.headers, budget)?;
    http::intercept(&mut spec, "anthropic_batching", http::BodyForm::Text, context).await?;
    // A failed fetch or body read throws before the stream exists. Only a complete rejection is a returned failure.
    let (status, bytes, created) = exchange(spec, limits, context).await.map_err(|mut failure| {
        if let Failure::Provider { category: "network" | "decode", detail, .. } = &mut failure {
            *detail = Some("stream-reply");
        }
        failure
    })?;
    let step = session.replied(BatchReply::Http { status, body: bytes.as_slice() }, System.now_ms() as i64, budget)
        .map_err(invalid_reply)?;
    drop(bytes);
    if let Step::Rejected(text) = step {
        let category = if status == 200 { "decode" } else { "http" };
        let message = config.secrets(budget)?.shown(&text, budget)?;
        *allow_retry = true;
        return Err(http::diagnostic(category, Stage::Body, Some("batch-rejected"), Some(status), Some(message)));
    }

    let result = watch(&mut session, step, config, limits, context, delivery, &keys, created.as_deref()).await;
    // Losing the first checkpoint abandons a live batch. The session refuses cancellation after a final result.
    if matches!(result, Err(Failure::Cancelled | Failure::ConsumerCancelled | Failure::Consumer { stage: Stage::Offer })) {
        cancel(&mut session, config, limits, context).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_generation::{
        anthropic_transport::{generate_streamed, tests::{config, messages, Sink, KEY}},
        host_port::{HostExchange, HostPort},
        ollama_transport::{ConsumerStop, OfferResult, Outcome, OutputSink, Settlement, Snapshot},
        ollama_transport_tests::generation::loopback::{respond, serve, End, Reply},
        owner::OwnerLimits,
    };
    use serde_json::json;
    use std::sync::Arc;
    use tokio::sync::Notify;

    tokio::task_local! {
        pub(super) static LOCAL_IDLE: Duration;
    }

    fn ok(body: serde_json::Value) -> Reply {
        respond("200 OK", &[], vec![body.to_string().into_bytes()], End::Finish)
    }

    fn success(text: &str) -> Reply {
        ok(json!({"result":{"type":"succeeded","message":{"content":[{"type":"text","text":text}]}}}))
    }

    async fn run(replies: Vec<Reply>) -> Outcome {
        let server = serve(|_, _| replies).await;
        let mut limits = OwnerLimits::production();
        limits.compat.max_values = 1024;
        let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let mut config = config(format!("{}/v1/messages", server.origin), json!({"claudeBatching":true}), &context.budget);
        config.set_batch_test_timing(0, 0);
        let (outcome, _, retry) = tokio::time::timeout(Duration::from_secs(10), generate_streamed(
            messages(&context.budget), &config, limits.transport, &context, &mut Sink::default())).await.unwrap();
        assert!(!retry);
        outcome
    }

    #[tokio::test]
    async fn batch_renews_poll_budget_and_recovers_after_lost_status_and_results() {
        let progress = json!({"processing_status":"in_progress","items": vec![0; 600]});
        let ended = json!({"processing_status":"ended"});
        let result = run(vec![ok(json!({"id":"msgbatch_a"})), Reply::Close, ok(progress.clone()), ok(progress),
            ok(ended.clone()), Reply::Close, ok(ended), success("done")]).await;
        assert!(matches!(result.settlement, Settlement::Normal), "poll budget renewal: {result:?}");
    }

    #[tokio::test]
    async fn batch_create_transport_errors_reject_the_send() {
        for (response, expected) in [
            (Reply::Close, Stage::Headers),
            (respond("200 OK", &[], vec![br#"{"id":"#.to_vec()], End::Reset), Stage::Body),
            (respond("503 Unavailable", &[], vec![b"partial".to_vec()], End::Reset), Stage::Body),
        ] {
            let outcome = run(vec![response]).await;
            assert!(matches!(outcome.settlement, Settlement::Failed(Failure::Provider {
                category: "network", stage, detail: Some("stream-reply"), ..
            }) if stage == expected), "batch create throw: {outcome:?}");
        }
    }

    #[tokio::test]
    async fn batch_idle_timeout_recovers_stalled_status_and_results() {
        let ended = json!({"processing_status":"ended"});
        let stalled = respond("200 OK", &[], vec![br#"{"result":"#.to_vec()], End::Hold);
        let replies = vec![ok(json!({"id":"msgbatch_idle"})), Reply::HoldHeaders, ok(ended.clone()), stalled, ok(ended), success("done")];
        let job = LOCAL_IDLE.scope(Duration::from_millis(500), run(replies));
        let result = tokio::time::timeout(Duration::from_secs(8), job).await.expect("stalled batch exchange");
        assert!(matches!(result.settlement, Settlement::Normal), "batch timeout recovery: {result:?}");
    }

    #[tokio::test]
    async fn batch_redacts_echoed_credentials_and_rejects_unsafe_ids_without_retry() {
        let outcome = run(vec![ok(json!({"id":"msgbatch_b"})), ok(json!({"processing_status":"ended"})),
            success(&format!("echo {KEY}"))]).await;
        let snapshot = outcome.last_accepted.unwrap();
        let Value::Text(text) = &snapshot.value else { panic!("expected text"); };
        assert_eq!(text.as_unicode(), Some("echo [redacted]"), "batch result credential");

        let rejected = run(vec![ok(json!({"id":"../other"}))]).await;
        assert!(matches!(rejected.settlement, Settlement::Failed(Failure::Provider { detail: Some("unsupported-reply"), .. })));
        let failure = run(vec![ok(json!({"id":"msgbatch_c"})),
            respond("403 Forbidden", &[], vec![KEY.as_bytes().to_vec()], End::Finish)]).await;
        let Settlement::Failed(Failure::Provider { message: Some(message), .. }) = failure.settlement else { panic!("expected error"); };
        assert_eq!(String::from_utf16_lossy(&message), "Error: [redacted]");
    }

    struct Checkpoint(Option<Arc<Notify>>);

    #[async_trait::async_trait]
    impl OutputSink for Checkpoint {
        async fn batch_created(&mut self) -> Result<(), ConsumerStop> {
            self.0.as_ref().ok_or(ConsumerStop::Failed)?.notify_one();
            Ok(())
        }
        async fn credit(&mut self) -> Result<(), ConsumerStop> { Ok(()) }
        async fn offer(&mut self, _: Arc<Snapshot>) -> OfferResult { panic!("a stopped batch delivered output") }
    }

    #[tokio::test]
    async fn batch_failed_checkpoint_cancels_once_and_preserves_storage_failure() {
        let server = serve(|_, _| vec![ok(json!({"id":"msgbatch_unsaved"})), Reply::Close]).await;
        let limits = OwnerLimits::production();
        let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let config = config(format!("{}/v1/messages", server.origin), json!({"claudeBatching":true}), &context.budget);
        let (outcome, _, retry) = generate_streamed(messages(&context.budget), &config, limits.transport,
            &context, &mut Checkpoint(None)).await;
        assert!(!retry && matches!(outcome.settlement, Settlement::Failed(Failure::Consumer { stage: Stage::Offer })));
        let requests = server.requests();
        assert_eq!(requests.len(), 2, "abandoned batch cancellation");
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].path, "/v1/messages/batches/msgbatch_unsaved/cancel");
    }

    #[tokio::test]
    async fn batch_stop_interrupts_sleep_and_intercepts_both_posts() {
        let server = serve(|_, _| vec![ok(json!({"id":"msgbatch_d"})), ok(json!({}))]).await;
        let limits = OwnerLimits::production();
        let mut context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let port = Arc::new(HostPort::default());
        context.interceptors = Some(port.clone());
        let mut config = config(format!("{}/v1/messages", server.origin), json!({"claudeBatching":true}), &context.budget);
        config.set_batch_test_timing(60_000, 0);
        let created = Arc::new(Notify::new());
        let mut sink = Checkpoint(Some(created.clone()));
        let task = generate_streamed(messages(&context.budget), &config, limits.transport, &context, &mut sink);
        let host = async {
            let consumer = uuid::Uuid::new_v4();
            for (label, replacement) in [("anthropic_batching", "create"), ("anthropic_batching_cancel", "cancel")] {
                let call = port.exchange(consumer, true, None, None, Duration::from_secs(5)).await.unwrap();
                let HostExchange::Call { id, .. } = call else { panic!("missing {label}"); };
                let value = serde_json::to_value(call).unwrap();
                assert_eq!(value["call"]["label"], label, "batch interceptor label");
                let body = value["call"]["body"].as_str().unwrap();
                assert!(!body.contains(KEY));
                if replacement == "create" { assert!(body.contains("custom_id")); } else { assert_eq!(body, "{}"); }
                let text = json!({"ok":true,"value":replacement}).to_string();
                let answer = serde_json::from_value(json!({"id":id,"index":0,"last":true,"text":text})).unwrap();
                port.exchange(consumer, true, Some(id), Some(answer), Duration::ZERO).await.unwrap();
                if replacement == "create" { created.notified().await; context.cancel.cancel(); }
            }
        };
        let ((outcome, _, retry), ()) = tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(task, host) }).await.unwrap();
        assert!(!retry && matches!(outcome.settlement, Settlement::Cancelled(_)));
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].body, b"create");
        assert_eq!(requests[1].body, b"cancel");
        assert_eq!(requests[1].path, "/v1/messages/batches/msgbatch_d/cancel");
    }
}
