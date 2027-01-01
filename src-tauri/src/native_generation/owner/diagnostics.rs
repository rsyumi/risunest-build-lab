//! What a failed send reports.

use super::*;

#[derive(Debug, Clone)]
pub(crate) struct Diagnostic {
    pub(crate) failure: FailureDescriptor,
    // Bounded diagnostic text as UTF-16 units; response bodies are never retained here.
    pub(crate) message: Option<Vec<u16>>,
    pub(crate) prefix: Option<&'static str>,
}

// Live only. A failed request can append an error row, but never carries the prompt or tool records to the page.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ErrorInfo {
    pub(crate) generation_id: String,
    pub(crate) model: String,
    pub(crate) input_tokens: serde_json::Number,
    pub(crate) output_tokens: serde_json::Number,
    pub(crate) max_context: serde_json::Number,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) token_breakdown: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) plugin_provider: Option<serde_json::Value>,
    pub(crate) stage1: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) stage2: Option<u64>,
    pub(crate) returned_failure: bool,
}

impl ErrorInfo {
    pub(super) fn new(info: &OutputInfo, model: String, generation_id: String) -> Self {
        Self { generation_id, model, input_tokens: info.input_tokens.clone(), output_tokens: info.output_tokens.clone(),
            max_context: info.max_context.clone(), token_breakdown: info.token_breakdown.clone(),
            plugin_provider: info.plugin_provider.clone(), stage1: 0, stage2: None, returned_failure: false }
    }

    pub(super) fn terminal(&mut self, config: &ReadyConfig, sink: &CheckpointSink, outcome: &transport::Outcome, allow_retry: bool) {
        let Settlement::Failed(failure) = &outcome.settlement else { return; };
        self.plugin_provider.clone_from(&sink.info.plugin_provider);
        if sink.accepted { return; }
        if sink.refusal.as_ref().is_some_and(|refusal| refusal.failure.category == BANNED) {
            self.returned_failure = true;
            // Ollama and plugins name their model with every reply, also with one that is rejected.
            if config.is_plugin() || matches!(config, ReadyConfig::Ollama(_)) { self.model.clone_from(&sink.info.model); }
            return;
        }
        // Plugin rejections name their provider. A noRetry response names an explicit attempt. Exhaustion
        // without a response model keeps the original generation label.
        let named = match config {
            ReadyConfig::Compatible { provider: CompatibleProvider::Plugin(_), .. } =>
                plugin_transport::retryable(failure) || plugin_transport::refuses_retry(failure),
            ReadyConfig::Compatible { provider: CompatibleProvider::TextTemplate(template), .. } if !allow_retry =>
                config.allows_fallback(failure) && !(template.is_horde() && matches!(failure, Failure::Provider { category: "network", .. })),
            _ => false,
        };
        self.returned_failure = named || (allow_retry && config.allows_fallback(failure));
        if named { self.model.clone_from(&sink.info.model); }
    }
}

#[derive(Debug)]
pub(crate) struct OwnerExecution {
    // An error leaves the recovery obligation in the lifecycle registry for `resolve_owner`.
    pub(crate) result: StoreResult<Status>,
    pub(crate) dispatch_id: Option<String>,
    pub(crate) output: Option<OutputReceipt>,
    pub(crate) diagnostic: Option<Diagnostic>,
    pub(crate) error_info: Option<ErrorInfo>,
    // Buffered commits and accepted stream passes update the WebView's `CharEmotion`; never journaled.
    pub(crate) emotions: Vec<String>,
    pub(crate) stream_emotions: Option<StreamEmotions>,
    pub(crate) unresolved_stream_emotions: Option<StreamEmotions>,
    pub(in crate::native_generation) emotion_view: Option<Box<super::emotion::Pending>>,
    // The `alertError` texts of the tool rounds, for the WebView to show; never journaled.
    pub(crate) tool_alerts: Vec<String>,
}

const BANNED: &str = "banned";

/// The end of a send whose replies contain an excluded character set. The page words it with the name of the set.
pub(super) fn banned_diagnostic(set: &str) -> Diagnostic {
    Diagnostic { failure: descriptor(BANNED, Some(set), Some("offer")), message: None, prefix: None }
}

fn token(value: &str) -> Option<String> {
    (!value.is_empty() && value.len() <= 64 && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')))
        .then(|| value.to_owned())
}

fn stage_token(stage: Stage) -> &'static str {
    match stage {
        Stage::Request => "request", Stage::Headers => "headers", Stage::Body => "body", Stage::BufferedJson => "buffered-json",
        Stage::StreamJson => "stream-json", Stage::SdkIterator => "sdk-iterator", Stage::Transform => "transform",
        Stage::Credit => "credit", Stage::Offer => "offer",
    }
}

fn compat_detail(error: &CompatError) -> &'static str {
    match error {
        CompatError::Syntax { .. } => "syntax", CompatError::Type { operation } => *operation, CompatError::Limit(kind) => *kind,
        CompatError::Cancelled => "cancelled", CompatError::Allocation => "allocation", CompatError::IsolatedUtf16 => "isolated-utf16",
        CompatError::DecoderFinished => "decoder-finished", CompatError::Invariant(kind) => *kind,
    }
}

fn decode_detail(error: &DecodeError) -> &'static str {
    match error {
        DecodeError::Cancelled => "cancelled", DecodeError::Limit(kind) => *kind, DecodeError::Allocation => "allocation",
        DecodeError::Compat(error) => compat_detail(error), DecodeError::Reader(_) => "reader", DecodeError::InvalidLimits => "invalid-limits",
        DecodeError::Codec { coding, .. } | DecodeError::NoProgress(coding) => match coding {
            Coding::Gzip => "gzip", Coding::Deflate => "deflate", Coding::Brotli => "br", Coding::Zstd => "zstd" },
    }
}

pub(in crate::native_generation) fn units(text: &Text) -> Vec<u16> { text.units().take(MAX_DIAGNOSTIC_UNITS).collect() }

// Limits that only a reply reaches. The size of a request names itself, and every other limit can belong to either.
const REPLY_LIMITS: &[&str] = &["output-value-units", "formatted-output-bytes", "stream-line-bytes", "stream-output-units", "stream-event-units",
    "ndjson-line-bytes", "line-bytes", "buffered-body-bytes", "decoded-text-bytes", "encoded-bytes", "layer-decoded-bytes", "total-decoded-bytes",
    "image-bytes"];
const REQUEST_LIMITS: &[&str] = &["request-body-bytes", "request-bytes", "url-bytes", "user-agent-bytes"];

/// What a failure of the transport reports. After the reply began (`receiving`) a limit has stopped that reply, so it
/// carries the stage `body`.
pub(super) fn reply_failure(failure: &Failure, receiving: bool) -> Diagnostic {
    let mut diagnostic = transport_failure(failure);
    if let Failure::Limit(kind) = failure {
        if receiving && !REQUEST_LIMITS.contains(kind) { diagnostic.failure.stage = Some(stage_token(Stage::Body).into()); }
    }
    diagnostic
}

// The journal keeps the typed class; the live message stays in this result only.
pub(in crate::native_generation) fn transport_failure(failure: &Failure) -> Diagnostic {
    let classified = |category: &str, detail: Option<&str>, stage: Option<Stage>| FailureDescriptor {
        category: category.into(), detail: detail.and_then(token), stage: stage.map(|stage| stage_token(stage).into()), http_status: None };
    // The address stays out of the text, because it can hold a password.
    let invalid_url = || Some("Invalid URL".encode_utf16().collect());
    if let Failure::Provider { category, stage, detail, status, message, prefix } = failure {
        let mut failure = classified(category, *detail, Some(*stage));
        failure.http_status = status.filter(|code| (100..=599).contains(code));
        return Diagnostic { failure, message: message.clone(), prefix: *prefix };
    }
    let (failure, message) = match failure {
        Failure::Limit(kind) | Failure::Decode(DecodeError::Limit(kind)) if REPLY_LIMITS.contains(kind) =>
            (classified("limit", Some(*kind), Some(Stage::Body)), None),
        Failure::Limit(kind) => (classified("limit", Some(*kind), None), None),
        Failure::Allocation => (classified("limit", Some("allocation"), None), None),
        Failure::Compat { stage, error: CompatError::Syntax { byte } } => (
            classified("decode", Some("syntax"), Some(*stage)),
            Some(format!("Invalid JSON at byte {byte}").encode_utf16().take(MAX_DIAGNOSTIC_UNITS).collect()),
        ),
        Failure::Compat { stage, error } => (classified("compat", Some(compat_detail(error)), Some(*stage)), None),
        Failure::Decode(error) => (
            classified("decode", Some(decode_detail(error)), Some(Stage::Body)),
            Some(format!("Response decoding failed ({})", decode_detail(error)).encode_utf16().take(MAX_DIAGNOSTIC_UNITS).collect()),
        ),
        Failure::Provider { .. } => unreachable!(),
        Failure::Network { stage } => (classified("network", None, Some(*stage)), None),
        Failure::Type { stage, operation } => (classified("type", Some(*operation), Some(*stage)), None),
        Failure::Sdk { stage, message } => (classified("sdk", None, Some(*stage)), Some(units(message))),
        Failure::Http { status_code, message, body_failure, .. } => {
            let detail = body_failure.map(|value| match value { BodyFailure::Reader => "reader", BodyFailure::Codec => "codec", BodyFailure::Json => "json", BodyFailure::Property => "property" });
            let mut failure = classified("http", detail, None);
            failure.http_status = (100..=599).contains(status_code).then_some(*status_code);
            (failure, Some(units(message)))
        }
        Failure::Consumer { stage } => (classified("consumer", None, Some(*stage)), None),
        Failure::DeliveryUnknown => (classified("consumer", Some("delivery-unknown"), Some(Stage::Offer)), None),
        Failure::InvalidHost => (classified("type", Some("invalid-host"), Some(Stage::Request)), invalid_url()),
        Failure::Userinfo => (classified("type", Some("userinfo"), Some(Stage::Request)), invalid_url()),
        Failure::Cancelled | Failure::ConsumerCancelled => (classified("consumer", Some("cancelled"), None), None),
    };
    Diagnostic { failure, message, prefix: None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_failed_send_reports_the_counts_of_its_prompt() {
        let mut saved = json!({"model":"Synthetic label","input_tokens":3,"output_tokens":2,"max_context":200,"stage3":0});
        let mut expected = json!({"generationId":"generation","model":"Synthetic model","inputTokens":3,"outputTokens":2,"maxContext":200,
            "stage1":0,"returnedFailure":false});
        let report = |saved: &serde_json::Value| {
            let info: OutputInfo = serde_json::from_value(saved.clone()).unwrap();
            json!(ErrorInfo::new(&info, "Synthetic model".into(), "generation".into()))
        };
        assert_eq!(report(&saved), expected);
        saved["token_breakdown"] = json!({"chat":2,"prompt":1});
        expected["tokenBreakdown"] = saved["token_breakdown"].clone();
        assert_eq!(report(&saved), expected);
    }
}
