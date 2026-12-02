use super::{
    memory_http::{plugin_client, PLUGIN_USER_AGENT},
    ollama_decode::{DecodeError, Pipeline},
    ollama_transport::{self as transport, Delivery, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
};
use reqwest::{header::{self, HeaderMap, HeaderName, HeaderValue}, Method, Url};
use risunest_ir::{json, Budget, Charge, Error, Text, TextBuilder, Value};
use risunest_ir::provider::{HttpMethod, HttpRequestSpec, ResponseKind};

pub(super) const HTTP_ERROR_PREFIX: &str = "httpError";
const MAX_DIAGNOSTIC_UNITS: usize = 4096;
const MAX_BODY_SAMPLE_UNITS: usize = 200;

pub(super) struct OpenResponse {
    status: u16,
    body: Pipeline,
}

pub(super) enum BufferedResponse {
    Json { status: u16, data: Value },
    NotJson { status: u16, body: Text },
}

pub(super) fn header_value(value: &str) -> &str { value.trim_matches([' ', '\t', '\r', '\n']) }

fn headers_for(values: Vec<(String, String)>, maximum: usize, budget: &Budget) -> Result<HeaderMap, Failure> {
    let at = |error| transport::at(Stage::Request, error);
    let invalid = || Failure::Type { stage: Stage::Request, operation: "header-value" };
    let mut headers = HeaderMap::<HeaderValue>::new();
    let mut bytes = 0usize;
    for (name, value) in values {
        bytes = bytes.checked_add(name.len()).and_then(|n| n.checked_add(value.len()))
            .filter(|n| *n <= maximum).ok_or(Failure::Limit("request-header-bytes"))?;
        budget.work(name.len() + value.len()).map_err(at)?;
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| Failure::Type { stage: Stage::Request, operation: "header-name" })?;
        if value.chars().any(|ch| ch as u32 > 255) { return Err(invalid()); }
        let mut value = HeaderValue::from_str(header_value(&value)).map_err(|_| invalid())?;
        // The plugin receives Fetch's normalized Headers entries. Ordinary fields combine in value order;
        // Set-Cookie is emitted as separate entries, and the plugin chooses which content coding it requests.
        if name == header::ACCEPT_ENCODING { continue; }
        if name != header::SET_COOKIE {
            if let Some(previous) = headers.get_mut(&name) {
                bytes = bytes.checked_add(2).filter(|n| *n <= maximum).ok_or(Failure::Limit("request-header-bytes"))?;
                let length = previous.as_bytes().len() + 2 + value.as_bytes().len();
                budget.work(length).map_err(at)?;
                let mut joined = Vec::with_capacity(length);
                joined.extend_from_slice(previous.as_bytes());
                joined.extend_from_slice(b", ");
                joined.extend_from_slice(value.as_bytes());
                *previous = HeaderValue::from_bytes(&joined).map_err(|_| invalid())?;
                previous.set_sensitive(true);
                continue;
            }
        }
        value.set_sensitive(true);
        headers.try_append(name, value).map_err(|_| Failure::Limit("request-header-count"))?;
    }
    if !headers.contains_key(header::USER_AGENT) { headers.insert(header::USER_AGENT, HeaderValue::from_static(PLUGIN_USER_AGENT)); }
    if !headers.contains_key(header::ACCEPT) { headers.insert(header::ACCEPT, HeaderValue::from_static("*/*")); }
    let coding = if headers.contains_key(header::RANGE) { "identity" } else { "gzip" };
    headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(coding));
    if headers.get(header::ORIGIN).is_some_and(HeaderValue::is_empty) { headers.remove(header::ORIGIN); }
    Ok(headers)
}

pub(super) fn prepare_request(request: HttpRequestSpec, limits: TransportLimits, budget: &Budget) -> Result<(reqwest::Request, Charge), Failure> {
    limits.validate()?;
    budget.check().map_err(|error| transport::at(Stage::Request, error))?;
    if request.response != ResponseKind::Buffered { return Err(Failure::Type { stage: Stage::Request, operation: "response-kind" }); }
    if request.url.len() > limits.max_url_bytes { return Err(Failure::Limit("url-bytes")); }
    let url = Url::parse(&request.url).map_err(|_| Failure::InvalidHost)?;
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() { return Err(Failure::InvalidHost); }
    if !url.username().is_empty() || url.password().is_some() { return Err(Failure::Userinfo); }
    if request.body.len() > limits.max_request_bytes { return Err(Failure::Limit("request-body-bytes")); }
    let body_charge = budget.reserve_owned(request.body.capacity()).map_err(|error| transport::at(Stage::Request, error))?;
    let headers = headers_for(request.headers, limits.decode.max_header_bytes, budget)?;
    let method = match request.method {
        HttpMethod::Get => Method::GET, HttpMethod::Post => Method::POST, HttpMethod::Put => Method::PUT,
        HttpMethod::Patch => Method::PATCH, HttpMethod::Delete => Method::DELETE,
    };
    let mut wire = reqwest::Request::new(method, url);
    *wire.headers_mut() = headers;
    *wire.body_mut() = Some(request.body.into());
    Ok((wire, body_charge))
}

pub(super) async fn exchange(request: HttpRequestSpec, limits: TransportLimits, context: &TransportContext, source: &str) -> Result<OpenResponse, Failure> {
    let budget = &context.budget;
    let cancel = &context.cancel;
    let (wire, body_charge) = prepare_request(request, limits, budget)?;
    let client = plugin_client().map_err(|_| network_failure(Stage::Request))?;
    let response = tokio::select! { biased;
        _ = cancel.cancelled() => return Err(Failure::Cancelled),
        result = risunest_network_log::reqwest::execute(&client, wire, source) => result.map_err(|_| network_failure(Stage::Headers))?,
    };
    drop(body_charge);
    let status = response.status().as_u16();
    if !(200..=599).contains(&status) { return Err(network_failure(Stage::Headers)); }
    let gzip = response.headers().get(header::CONTENT_ENCODING).is_some_and(|value| value.as_bytes() == b"gzip");
    let mut bytes = 0usize;
    for (name, value) in response.headers() {
        bytes = bytes.checked_add(name.as_str().len()).and_then(|n| n.checked_add(value.as_bytes().len()))
            .filter(|n| *n <= limits.decode.max_header_bytes).ok_or(Failure::Limit("response-header-bytes"))?;
    }
    let body = Pipeline::native_plugin(transport::http_source(response, limits.decode.max_encoded_bytes, budget)?,
        gzip, limits.decode, budget.clone())?;
    Ok(OpenResponse { status, body })
}

pub(super) async fn read_buffered(opened: OpenResponse, limits: TransportLimits, context: &TransportContext) -> Result<BufferedResponse, Failure> {
    let status = opened.status;
    let body = transport::read_text(opened.body, limits.max_buffered_bytes, &context.cancel, &context.budget).await
        .map_err(|failure| match failure {
            Failure::Decode(DecodeError::Reader(_)) => network_failure(Stage::Body),
            Failure::Decode(DecodeError::Codec { .. } | DecodeError::NoProgress(_)) =>
                diagnostic("decode", Stage::Body, Some("content-encoding"), Some(status), Some(quoted("HTTP response body could not be decoded"))),
            other => other,
        })?;
    match json::parse_json(body.as_unicode().expect("the network UTF-8 decoder produces Unicode"), &context.budget) {
        Ok(data) => Ok(BufferedResponse::Json { status, data }),
        Err(Error::Syntax { .. }) => Ok(BufferedResponse::NotJson { status, body }),
        Err(error) => Err(transport::at(Stage::BufferedJson, error)),
    }
}

pub(super) async fn deliver(result: Result<Text, Failure>, limits: TransportLimits, context: &TransportContext,
    sink: &mut dyn OutputSink) -> Outcome {
    let mut delivery = Delivery::new(context, sink);
    let result = match result {
        Ok(text) => delivery.publish_buffered(Value::Text(text), limits).await,
        Err(failure) => Err(failure),
    };
    delivery.settle(result)
}

pub(super) fn diagnostic(category: &'static str, stage: Stage, detail: Option<&'static str>, status: Option<u16>,
    message: Option<Vec<u16>>) -> Failure {
    Failure::Provider { category, stage, detail, status, message, prefix: None }
}

fn quoted(value: &str) -> Vec<u16> {
    serde_json::to_string(value).expect("a string serializes as JSON").encode_utf16().collect()
}

fn network_failure(stage: Stage) -> Failure {
    diagnostic("network", stage, None, None, Some(quoted("HTTP request failed")))
}

pub(super) struct DiagnosticSecrets {
    needles: Vec<Vec<u16>>,
    _storage: Vec<Charge>,
}

impl DiagnosticSecrets {
    pub(super) fn new<'a>(values: impl Iterator<Item = &'a str>, budget: &Budget) -> Result<Self, Failure> {
        Self::collect(values, 8, budget)
    }

    pub(super) fn for_credential(value: Option<&str>, budget: &Budget) -> Result<Self, Failure> {
        Self::collect(Self::credential_versions(value), 1, budget)
    }

    pub(super) fn for_output_credential(value: &str, budget: &Budget) -> Result<Self, Failure> {
        Self::new(Self::credential_versions(Some(value)), budget)
    }

    fn credential_versions(value: Option<&str>) -> impl Iterator<Item = &str> {
        value.into_iter().filter(|value| !header_value(value).is_empty()).flat_map(|value| {
            let trimmed = header_value(value);
            std::iter::once(value).chain((value != trimmed).then_some(trimmed))
        })
    }

    fn collect<'a>(values: impl Iterator<Item = &'a str>, minimum_units: usize, budget: &Budget) -> Result<Self, Failure> {
        let at = |error| transport::at(Stage::Request, error);
        let mut needles = Vec::new();
        let mut storage = Vec::new();
        for value in values {
            budget.work(value.len()).map_err(at)?;
            if value.encode_utf16().take(minimum_units).count() < minimum_units { continue; }
            // A failure can show either a provider string or a string escaped inside a JSON body dump.
            let _quote_storage = budget.reserve_owned(value.len() * 8 + 16).map_err(at)?;
            let quoted = serde_json::to_string(value).expect("a string serializes as JSON");
            let escaped = &quoted[1..quoted.len() - 1];
            for value in std::iter::once(value).chain((escaped != value).then_some(escaped)) {
                storage.push(budget.reserve_owned(value.len() * 2 + std::mem::size_of::<Vec<u16>>() + std::mem::size_of::<Charge>()).map_err(at)?);
                needles.push(value.encode_utf16().collect::<Vec<_>>());
            }
        }
        needles.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        needles.dedup();
        Ok(Self { needles, _storage: storage })
    }

    fn redact(&self, units: impl Iterator<Item = u16>, length: usize, maximum: usize, budget: &Budget) -> Result<Vec<u16>, Failure> {
        let at = |error| transport::at(Stage::BufferedJson, error);
        // Keep enough lookahead to redact a credential that crosses the display boundary.
        let lookahead = self.needles.first().map_or(1, |needle| needle.len());
        let prefix = maximum.saturating_add(lookahead).min(length);
        let _storage = budget.reserve_owned((prefix + maximum) * 2).map_err(at)?;
        let input: Vec<u16> = units.take(prefix).collect();
        let mut output = Vec::with_capacity(maximum.min(input.len()));
        let redacted: Vec<u16> = "[redacted]".encode_utf16().collect();
        let mut index = 0;
        while index < input.len() && output.len() < maximum {
            let rest = &input[index..];
            let (next, skip) = if let Some(length) = self.match_at(rest, budget).map_err(at)? { (redacted.as_slice(), length) }
                else if rest.len() >= 2 && (0xd800..=0xdbff).contains(&rest[0]) && (0xdc00..=0xdfff).contains(&rest[1]) { (&rest[..2], 2) }
                else { (&rest[..1], 1) };
            if output.len() + next.len() > maximum { break; }
            output.extend_from_slice(next);
            index += skip;
            // The input prefix is only a lookahead beyond the source-text display bound.
            if index >= maximum && !self.needles.is_empty() { break; }
        }
        Ok(output)
    }

    fn match_at(&self, rest: &[u16], budget: &Budget) -> Result<Option<usize>, Error> {
        budget.work(1 + self.needles.len())?;
        for needle in &self.needles {
            if rest.first() != needle.first() || rest.len() < needle.len() { continue; }
            budget.work(needle.len())?;
            if rest.starts_with(needle) { return Ok(Some(needle.len())); }
        }
        Ok(None)
    }

    pub(super) fn output(&self, value: Text, budget: &Budget) -> Result<Text, Failure> {
        if self.needles.is_empty() { return Ok(value); }
        let at = |error| transport::at(Stage::BufferedJson, error);
        let _storage = budget.reserve_owned(value.len_units() * 2).map_err(at)?;
        let input: Vec<u16> = value.units().collect();
        let mut output = None;
        let mut start = 0;
        let mut index = 0;
        while index < input.len() {
            if let Some(length) = self.match_at(&input[index..], budget).map_err(at)? {
                if output.is_none() { output = Some(TextBuilder::new(budget).map_err(at)?); }
                let builder = output.as_mut().expect("redacted output started");
                for unit in input[start..index].iter().copied().chain("[redacted]".encode_utf16()) {
                    builder.unit(unit).map_err(at)?;
                }
                index += length;
                start = index;
            } else {
                index += 1;
            }
        }
        let Some(mut output) = output else { return Ok(value); };
        drop(value);
        for &unit in &input[start..] { output.unit(unit).map_err(at)?; }
        output.finish().map_err(at)
    }

    pub(super) fn shown(&self, value: &Text, budget: &Budget) -> Result<Vec<u16>, Failure> {
        self.redact(value.units(), value.len_units(), MAX_DIAGNOSTIC_UNITS, budget)
    }

    pub(super) fn shown_units(&self, units: &[u16], budget: &Budget) -> Result<Vec<u16>, Failure> {
        self.redact(units.iter().copied(), units.len(), MAX_DIAGNOSTIC_UNITS, budget)
    }

    pub(super) fn invalid_json(&self, status: u16, body: &Text, budget: &Budget) -> Result<Failure, Failure> {
        let sample = self.redact(body.units(), body.len_units(), MAX_BODY_SAMPLE_UNITS, budget)?;
        let sample = String::from_utf16_lossy(&sample);
        let message = quoted(&format!("HTTP {status} returned invalid JSON: {sample}"));
        Ok(diagnostic("decode", Stage::BufferedJson, Some("invalid-json"), Some(status), Some(message)))
    }
}
