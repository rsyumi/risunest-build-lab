use super::{
    ollama_decode::Cancellation,
    ollama_transport::{self as transport, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http as http,
};
use risunest_ir::{provider::LlmFormat, Budget, Text, Value as Ir};
use risunest_providers::{catalog::{self, Source}, common::BuildError, echo, openai_compatible::project::generation_label};
use std::time::Duration;

/// The request formatter, model label and `requestEcho` settings.
pub(super) const FIELDS: &[&str] = &["aiModel", "enableCustomFlags", "customFlags", "echoMessage", "echoDelay", "reverseProxyOobaMode",
    "customProxyRequestModel"];

// The page shows `language.errors.unknownModel` for this field.
const UNKNOWN_MODEL: &str = "unknown-model";

/// A model that is answered without a request. `requestEcho` waits `db.echoDelay` seconds, then answers
/// `db.echoMessage`; the wait ends early when the send is stopped. A model of a format no provider takes fails.
pub(super) struct EchoConfig {
    message: Text,
    delay: Option<Duration>,
    label: String,
    unknown: bool,
    retry_count: u32,
}

impl EchoConfig {
    pub(super) fn capture(source: &dyn Source, retry_count: u32, budget: &Budget) -> Result<Self, BuildError> {
        let read = |name| source.get(name).unwrap_or(&Ir::Undefined);
        let model = read("aiModel").stored_text(budget)?.map_or_else(|| Text::from_str("", budget), Ok)?;
        let unknown = match catalog::describe(&model, source, budget) {
            Ok(model) => model.format != LlmFormat::Echo,
            Err(BuildError::Unsupported(name)) if name == "format" => true,
            Err(error) => return Err(error),
        };
        let message = read("echoMessage").stored_text(budget)?;
        let delay = read("echoDelay").stored_number(budget)?;
        let label = String::from_utf16_lossy(&generation_label(&model, source, budget)?.units().collect::<Vec<_>>());
        let plan = echo::plan(message, delay, budget)?;
        let message = plan.output.texts.into_iter().next().expect("Echo answers one text");
        Ok(Self { message, delay: plan.requested_delay_ms.map(timer_delay), label, unknown, retry_count })
    }

    pub(super) fn retained_name_bytes(&self) -> usize { self.label.len() }

    pub(super) fn model_label(&self) -> String { self.label.clone() }

    pub(super) fn is_unknown(&self) -> bool { self.unknown }

    /// `requestEcho` always succeeds, and a stopped wait is not retried.
    pub(super) fn retry_count(&self) -> u32 { if self.unknown { self.retry_count } else { 0 } }

    // The `previewBody` result: TS ignores the preview, so it waits and shows the message.
    pub(super) async fn preview(&self, budget: &Budget) -> Result<Text, Failure> {
        if self.unknown { return Err(unknown_model()); }
        if let Some(delay) = self.delay { tokio::time::sleep(delay).await; }
        self.message.copy(budget).map_err(|error| transport::at(Stage::Request, error))
    }
}

fn unknown_model() -> Failure {
    http::diagnostic("decode", Stage::Request, Some(UNKNOWN_MODEL), None, Some("Error: Unknown model selected".encode_utf16().collect()))
}

// `setTimeout(resolve, ms)` reads its delay as a WebIDL `long`: a value that is not finite is 0, the rest is truncated and
// wrapped to 32 bits, and a negative result is 0.
fn timer_delay(ms: f64) -> Duration {
    if !ms.is_finite() { return Duration::ZERO; }
    let wrapped = ms.trunc().rem_euclid(4_294_967_296.0);
    let long = if wrapped >= 2_147_483_648.0 { wrapped - 4_294_967_296.0 } else { wrapped };
    Duration::from_millis(if long > 0.0 { long as u64 } else { 0 })
}

async fn wait(delay: Option<Duration>, cancel: &Cancellation) -> Result<(), Failure> {
    let Some(delay) = delay else { return Ok(()) };
    tokio::select! { biased;
        _ = cancel.cancelled() => Err(Failure::Cancelled),
        _ = tokio::time::sleep(delay) => Ok(()),
    }
}

pub(super) async fn generate(config: &EchoConfig, limits: TransportLimits, context: &TransportContext, sink: &mut dyn OutputSink) -> Outcome {
    if config.unknown { return http::deliver(Err(unknown_model()), limits, context, sink).await; }
    let result = match wait(config.delay, &context.cancel).await {
        Ok(()) => config.message.copy(&context.budget).map_err(|error| transport::at(Stage::BufferedJson, error)),
        Err(failure) => Err(failure),
    };
    http::deliver(result, limits, context, sink).await
}

#[cfg(test)]
#[test]
fn the_delay_is_read_as_a_timer_long() {
    for (ms, expected) in [(200.0, 200), (1.9, 1), (2_147_483_647.0, 2_147_483_647), (2_147_483_648.0, 0), (4_294_967_496.0, 200),
        (-1.0, 0), (f64::INFINITY, 0), (f64::NAN, 0)] {
        assert_eq!(timer_delay(ms), Duration::from_millis(expected), "{ms}");
    }
}
