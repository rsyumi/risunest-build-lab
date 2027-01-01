//! One dispatch covers the create request and every poll for the job it created.

use super::{
    ollama_decode::Cancellation,
    ollama_transport::{self as transport, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http::{self as http, DiagnosticSecrets},
};
use risunest_ir::{chat::PromptMessage, provider::HttpRequestSpec, Text};
use risunest_providers::{
    common::{built::BuiltRequest, BuildError},
    horde::{HordeOutcome, HordeReply, HordeSession, ReplyContext, Step},
};
use std::time::Duration;

const SOURCE: &str = "native-generation-horde";

#[cfg(test)]
pub(super) struct Loopback {
    origin: String,
    waiting: std::sync::Arc<tokio::sync::Notify>,
}

#[cfg(test)]
impl Loopback {
    pub(super) fn new(origin: &str, waiting: std::sync::Arc<tokio::sync::Notify>) -> Self {
        let url = reqwest::Url::parse(origin).unwrap();
        assert_eq!((url.scheme(), url.host_str()), ("http", Some("127.0.0.1")));
        Self { origin: url.origin().ascii_serialization(), waiting }
    }

    fn redirect(&self, mut spec: HttpRequestSpec) -> HttpRequestSpec {
        let path = spec.url.strip_prefix("https://stablehorde.net/").expect("Horde endpoint");
        spec.url = format!("{}/{path}", self.origin);
        spec
    }
}

fn detached_delete(spec: HttpRequestSpec, limits: TransportLimits, context: &TransportContext) {
    // The owner may finish before this best-effort request gets a response.
    let Ok(detached) = context.detached(Cancellation::new()) else { return };
    tokio::spawn(async move { let _ = http::exchange(spec, limits, &detached, SOURCE).await; });
}

async fn execute(request: BuiltRequest, formated: Vec<PromptMessage>, names: (&str, &str), limits: TransportLimits,
    context: &TransportContext, #[cfg(test)] loopback: &Loopback) -> Result<Text, Failure> {
    let budget = &context.budget;
    let at = |error| transport::at(Stage::Request, error);
    let char_name = Text::from_str(names.0, budget).map_err(at)?;
    let user_name = Text::from_str(names.1, budget).map_err(at)?;
    let reply = ReplyContext { formated: &formated, char_name: &char_name, user_name: &user_name };
    let key = request.spec.headers.iter().find(|(key, _)| key.eq_ignore_ascii_case("apikey"))
        .map(|(_, value)| value.as_str()).filter(|value| *value != "0000000000");
    let secrets = DiagnosticSecrets::for_credential(key, budget)?;
    let output = DiagnosticSecrets::for_output_credential(key.unwrap_or(""), budget)?;
    let (mut status, mut created) = (None, None);
    let (mut session, mut step) = HordeSession::start(request, budget).map_err(|error| failure(error, None))?;
    loop {
        step = match step {
            Step::Send(request) => {
                let spec = request.spec;
                #[cfg(test)]
                let spec = loopback.redirect(spec);
                let url = spec.url.clone();
                let opened = http::exchange(spec, limits, context, SOURCE).await?;
                let code = opened.status;
                status = Some(code);
                let request = opened.request.clone();
                let body = http::read_body_text(opened, limits, context).await?;
                let bytes = body.as_unicode().expect("network decoder emits Unicode").as_bytes();
                // The job is one request to the reader, answered by its last status.
                if request.is_some() { created = request; }
                else if let Some(created) = &created { created.answered(&url, bytes); }
                session.replied(HordeReply::Http { status: code, body: bytes }, &reply, budget)
                    .map_err(|error| failure(error, status))?
            }
            Step::Wait { ms } => {
                #[cfg(test)]
                loopback.waiting.notify_one();
                tokio::select! { biased;
                    _ = context.cancel.cancelled() => return Err(Failure::Cancelled),
                    _ = tokio::time::sleep(Duration::from_millis(u64::from(ms))) => {}
                }
                session.waited().map_err(|error| failure(error, status))?
            }
            Step::Done { outcome, detached } => {
                if let Some(spec) = detached {
                    #[cfg(test)]
                    let spec = loopback.redirect(spec);
                    detached_delete(spec, limits, context);
                }
                return match outcome {
                    HordeOutcome::Success(text) => output.output(text, budget),
                    HordeOutcome::Fail { result, no_retry } => {
                        let category = if no_retry { "decode" } else { "http" };
                        Err(http::diagnostic(category, Stage::BufferedJson, None, status, Some(secrets.shown(&result, budget)?)))
                    }
                };
            }
        };
    }
}

fn failure(error: BuildError, status: Option<u16>) -> Failure {
    match error {
        BuildError::Budget(error) => transport::at(Stage::BufferedJson, error),
        _ => http::diagnostic("decode", Stage::BufferedJson, Some("unsupported-reply"), status, None),
    }
}

pub(super) async fn generate(request: BuiltRequest, formated: Vec<PromptMessage>, names: (&str, &str), limits: TransportLimits,
    context: &TransportContext, sink: &mut dyn OutputSink, #[cfg(test)] loopback: &Loopback) -> (Outcome, bool, bool) {
    let result = execute(request, formated, names, limits, context, #[cfg(test)] loopback).await;
    // Only a non-202 create returns a retryable failure. A poll failure must never create another job.
    let retry = matches!(result, Err(Failure::Provider { category: "http", .. }));
    (http::deliver(result, limits, context, sink).await, false, retry)
}
