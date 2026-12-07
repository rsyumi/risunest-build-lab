use super::{
    inputs::{unsupported, PreparationError},
    ollama_decode::Cancellation,
    ollama_transport::{self as transport, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    provider_http as http,
};
use risunest_ir::{Budget, Text, Value as Ir};
use risunest_providers::{catalog::Source, echo};
use std::time::Duration;

/// The database fields `requestEcho` reads, and the model the generation records.
pub(super) const FIELDS: &[&str] = &["aiModel", "echoMessage", "echoDelay"];

// `requestEcho` sends nothing: it waits `db.echoDelay` seconds, then answers `db.echoMessage`. The wait ends early when
// the send is stopped.
pub(super) struct EchoConfig {
    message: Text,
    delay: Option<Duration>,
    label: String,
}

impl EchoConfig {
    pub(super) fn capture(source: &dyn Source, budget: &Budget) -> Result<Self, PreparationError> {
        let invalid = |_| unsupported("requestBudget");
        let read = |name| source.get(name).unwrap_or(&Ir::Undefined);
        let message = read("echoMessage").stored_text(budget).map_err(invalid)?;
        let delay = read("echoDelay").stored_number(budget).map_err(invalid)?;
        let label = read("aiModel").stored_text(budget).map_err(invalid)?
            .map(|label| String::from_utf16_lossy(&label.units().collect::<Vec<_>>())).unwrap_or_default();
        let plan = echo::plan(message, delay, budget).map_err(invalid)?;
        let message = plan.output.texts.into_iter().next().expect("Echo answers one text");
        Ok(Self { message, delay: plan.requested_delay_ms.map(timer_delay), label })
    }

    pub(super) fn model_label(&self) -> String { self.label.clone() }

    // The `previewBody` result: TS ignores the preview, so it waits and shows the message.
    pub(super) async fn preview(&self, budget: &Budget) -> Result<Text, Failure> {
        if let Some(delay) = self.delay { tokio::time::sleep(delay).await; }
        self.message.copy(budget).map_err(|error| transport::at(Stage::Request, error))
    }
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
