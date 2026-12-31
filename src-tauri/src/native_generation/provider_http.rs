use super::{
    gemini_images::ImageBody,
    host_port::{HostAnswer, HostCall, REQUEST_LIMIT},
    memory_http::{plugin_client_with_redirects, PLUGIN_USER_AGENT},
    ollama_decode::{DecodeError, Pipeline},
    ollama_transport::{self as transport, Delivery, Failure, Outcome, OutputSink, Stage, TransportContext, TransportLimits},
    request_history::SentRequest,
};
use reqwest::{header::{self, HeaderMap, HeaderName, HeaderValue}, Method, Url};
use risunest_ir::{json, Budget, Charge, Error, Text, TextBuilder, Value};
use risunest_ir::provider::{HttpMethod, HttpRequestSpec, ResponseKind};
use risunest_providers::common::{built::{BuiltRequest, FetchError}, tool_loop::ReplyFilter};
use std::{sync::Arc, time::Duration};

pub(super) const HTTP_ERROR_PREFIX: &str = "httpError";
const MAX_DIAGNOSTIC_UNITS: usize = 4096;
const MAX_BODY_SAMPLE_UNITS: usize = 200;
pub(super) const DEFAULT_STREAM_IDLE: Duration = Duration::from_secs(600);

pub(super) struct OpenResponse {
    pub(super) status: u16,
    response: reqwest::Response,
    pub(super) request: Option<Arc<SentRequest>>,
}

impl OpenResponse {
    pub(super) fn content_type(&self, budget: &Budget) -> Result<Option<Text>, Failure> {
        let mut values = self.response.headers().get_all(header::CONTENT_TYPE).into_iter();
        let Some(first) = values.next() else { return Ok(None); };
        let at = |error| transport::at(Stage::Headers, error);
        let mut text = TextBuilder::new(budget).map_err(at)?;
        for &byte in first.as_bytes() { text.unit(u16::from(byte)).map_err(at)?; }
        for value in values {
            text.unit(u16::from(b',')).map_err(at)?;
            text.unit(u16::from(b' ')).map_err(at)?;
            for &byte in value.as_bytes() { text.unit(u16::from(byte)).map_err(at)?; }
        }
        text.finish().map(Some).map_err(at)
    }

    pub(super) fn into_body(self, limits: TransportLimits, context: &TransportContext) -> Result<Pipeline, Failure> {
        let budget = &context.budget;
        let gzip = self.response.headers().get(header::CONTENT_ENCODING).is_some_and(|value| value.as_bytes() == b"gzip");
        let source = transport::http_source(self.response, limits.decode.max_encoded_bytes, budget)?;
        if let Some(request) = &self.request { request.opened(self.status); }
        Ok(Pipeline::native_plugin(source, gzip, limits.decode, budget.clone())?.shown_with(self.request))
    }
}

pub(super) enum BufferedResponse {
    Json { status: u16, data: Value },
    NotJson { status: u16, body: Text },
}

pub(super) fn header_value(value: &str) -> &str { value.trim_matches([' ', '\t', '\r', '\n']) }

pub(super) fn auth_header(name: &str) -> bool {
    ["authorization", "proxy-authorization", "x-api-key", "api-key", "apikey", "x-goog-api-key", "cookie", "set-cookie", "x-amz-security-token"]
        .iter().any(|header| name.eq_ignore_ascii_case(header))
}

pub(super) fn header_secrets<'a>(name: &str, value: &'a str) -> impl Iterator<Item = &'a str> {
    let token = if name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("proxy-authorization") {
        header_value(value).split_once([' ', '\t']).map(|(_, token)| header_value(token))
    } else { None };
    raw_and_trimmed(value).chain(token)
}

pub(super) fn raw_and_trimmed(value: &str) -> impl Iterator<Item = &str> {
    let trimmed = header_value(value);
    std::iter::once(value).chain((trimmed != value).then_some(trimmed))
}

pub(super) fn custom_headers(values: Vec<(String, String)>, maximum: usize, budget: &Budget) -> Result<HeaderMap, Failure> {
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
    Ok(headers)
}

fn headers_for(values: Vec<(String, String)>, maximum: usize, budget: &Budget) -> Result<HeaderMap, Failure> {
    let mut headers = custom_headers(values, maximum, budget)?;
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
    if !matches!(request.response, ResponseKind::Buffered | ResponseKind::Sse) {
        return Err(Failure::Type { stage: Stage::Request, operation: "response-kind" });
    }
    if request.url.len() > limits.max_url_bytes { return Err(Failure::Limit("url-bytes")); }
    let url = Url::parse(&request.url).map_err(|_| Failure::InvalidHost)?;
    let fetched = url.scheme() == "data" || (matches!(url.scheme(), "http" | "https") && url.host().is_some());
    if !fetched { return Err(Failure::InvalidHost); }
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

pub(super) const OPENROUTER_CATALOG: &str = "native-generation-openrouter-catalog";
pub(super) const BEDROCK_SOURCE: &str = "native-generation-anthropic-bedrock";
pub(super) const VERTEX_SOURCE: &str = "native-generation-vertex";
pub(super) const VERTEX_TOKEN_SOURCE: &str = "native-generation-vertex-token";
pub(super) const GEMINI_IMAGE_SOURCE: &str = "native-generation-gemini-image";

pub(super) async fn exchange(request: HttpRequestSpec, limits: TransportLimits, context: &TransportContext, source: &str) -> Result<OpenResponse, Failure> {
    exchange_with_idle(request, limits, context, source, None).await
}

pub(super) async fn exchange_streamed(request: HttpRequestSpec, limits: TransportLimits, context: &TransportContext, source: &str,
    local_idle: Option<Duration>) -> Result<OpenResponse, Failure> {
    exchange_with_idle(request, limits, context, source, Some(local_idle.unwrap_or(DEFAULT_STREAM_IDLE))).await
}

fn local_stream_url(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => host.ends_with(".local") || (!host.is_empty()
            && host.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))),
        Some(url::Host::Ipv4(address)) => matches!(address.octets(), [127, 0, 0, 1] | [0, 0, 0, 0] | [10, ..]
            | [172, 16..=31, ..] | [192, 168, ..] | [169, 254, ..]),
        Some(url::Host::Ipv6(address)) => address.is_loopback() || matches!(address.segments()[0], 0xfc00..=0xfdff | 0xfe80..=0xfebf),
        None => false,
    }
}

async fn exchange_with_idle(request: HttpRequestSpec, limits: TransportLimits, context: &TransportContext, source: &str,
    stream_idle: Option<Duration>) -> Result<OpenResponse, Failure> {
    let (wire, _body_charge) = prepare_request(request, limits, &context.budget)?;
    exchange_prepared(wire, limits, context, source, stream_idle).await
}

pub(super) async fn exchange_prepared(wire: reqwest::Request, limits: TransportLimits, context: &TransportContext, source: &str,
    stream_idle: Option<Duration>) -> Result<OpenResponse, Failure> {
    if wire.url().scheme() == "data" { return data_response(wire.url()); }
    #[cfg(test)]
    crate::platform_tls::loopback::assert_local(wire.url());
    let cancel = &context.cancel;
    let idle = stream_idle.map(|local| if local_stream_url(wire.url()) { local } else { DEFAULT_STREAM_IDLE });
    let redirects = match source {
        // Keep catalog credentials and the signed token request on their fixed endpoints.
        VERTEX_TOKEN_SOURCE | OPENROUTER_CATALOG => reqwest::redirect::Policy::none(),
        VERTEX_SOURCE => reqwest::redirect::Policy::custom(|attempt| {
            if transport::exposes_cloud_credential(attempt.previous(), attempt.url()) {
                return attempt.error("Refusing to forward authorization over plaintext");
            }
            reqwest::redirect::Policy::limited(10).redirect(attempt)
        }),
        _ => reqwest::redirect::Policy::limited(10),
    };
    let client = plugin_client_with_redirects(idle, redirects).map_err(|_| network_failure(Stage::Request))?;
    // The token request of Vertex carries a signed credential.
    let request = if source == VERTEX_TOKEN_SOURCE { None } else {
        // The copy shares the bytes of the body.
        context.remember(source, wire.url(), || wire.try_clone()?.body_mut().take())
    };
    let logged = context.log_source(source);
    let execute = async {
        let response = async {
            if source == VERTEX_TOKEN_SOURCE {
                // Both bodies carry credentials, regardless of the capture's header masking setting.
                risunest_network_log::reqwest::execute_metadata(&client, wire, logged, "https://oauth2.googleapis.com/token").await
            } else if source == VERTEX_SOURCE {
                // A minted bearer stays in memory even when the recorder allows raw headers and response bodies.
                let origin = wire.url().origin().ascii_serialization();
                risunest_network_log::reqwest::execute_metadata(&client, wire, logged, &origin).await
            } else if source == OPENROUTER_CATALOG {
                let url = wire.url().to_string();
                risunest_network_log::reqwest::execute_metadata(&client, wire, logged, &url).await
            } else if source == BEDROCK_SOURCE {
                // Region is part of the packed key, and a provider error can echo the signed headers.
                let url = format!("https://bedrock-runtime.redacted.amazonaws.com{}", wire.url().path());
                risunest_network_log::reqwest::execute_metadata(&client, wire, logged, &url).await
            } else {
                risunest_network_log::reqwest::execute(&client, wire, logged).await
            }
        };
        if let Some(idle) = idle {
            tokio::time::timeout(idle, response).await.map_err(|_| header_timeout())?
                .map_err(|error| if error.is_timeout() { header_timeout() } else { network_failure(Stage::Headers) })
        } else { response.await.map_err(|_| network_failure(Stage::Headers)) }
    };
    let response = tokio::select! { biased;
        _ = cancel.cancelled() => return Err(Failure::Cancelled),
        result = execute => result?,
    };
    let status = response.status().as_u16();
    if !(200..=599).contains(&status) { return Err(network_failure(Stage::Headers)); }
    let mut bytes = 0usize;
    for (name, value) in response.headers() {
        bytes = bytes.checked_add(name.as_str().len()).and_then(|n| n.checked_add(value.as_bytes().len()))
            .filter(|n| *n <= limits.decode.max_header_bytes).ok_or(Failure::Limit("response-header-bytes"))?;
    }
    Ok(OpenResponse { status, response, request })
}

/// The HTTP plugin answers a `data:` URL itself: status 200, the URL's media type and its decoded body.
fn data_response(url: &Url) -> Result<OpenResponse, Failure> {
    let refused = |text: &str| diagnostic("network", Stage::Request, None, None, Some(quoted(text)));
    let data = data_url::DataUrl::process(url.as_str()).map_err(|_| refused("failed to process data url"))?;
    let (body, _) = data.decode_to_vec().map_err(|_| refused("failed to decode data url into bytes"))?;
    let mut response = tauri::http::Response::new(reqwest::Body::from(body));
    let media = HeaderValue::from_str(&data.mime_type().to_string()).map_err(|_| refused("failed to process data url"))?;
    response.headers_mut().insert(header::CONTENT_TYPE, media);
    Ok(OpenResponse { status: 200, response: response.into(), request: None })
}

/// A request whose URL `fetch` refuses fails before any network access, as a `fetch` that threw. Both `globalFetch` and
/// `fetchNative` run the body interceptors first, so a route calls this after `intercept`.
pub(super) fn fetch_refusal(error: Option<FetchError>) -> Result<(), Failure> {
    match error {
        Some(error) => Err(fetch_failure(error)),
        None => Ok(()),
    }
}

/// `globalFetch` reads the URL with `new URL` before its body interceptors run, so on a buffered route a URL that does
/// not parse fails before `intercept`; credentials and a refused scheme fail after it, in `fetch`.
pub(super) fn global_fetch_url_refusal(built: &BuiltRequest) -> Result<(), Failure> {
    match built.fetch_error {
        Some(error @ FetchError::InvalidUrl) => Err(fetch_failure(error)),
        _ => Ok(()),
    }
}

fn fetch_failure(error: FetchError) -> Failure {
    diagnostic("network", Stage::Request, None, None, Some(quoted(error.error_text())))
}

pub(super) async fn read_buffered(opened: OpenResponse, limits: TransportLimits, context: &TransportContext) -> Result<BufferedResponse, Failure> {
    let status = opened.status;
    let body = read_body_text(opened, limits, context).await?;
    match json::parse_json(body.as_unicode().expect("the network UTF-8 decoder produces Unicode"), &context.budget) {
        Ok(data) => Ok(BufferedResponse::Json { status, data }),
        Err(Error::Syntax { .. }) => Ok(BufferedResponse::NotJson { status, body }),
        Err(error) => Err(transport::at(Stage::BufferedJson, error)),
    }
}

pub(super) async fn read_body_text(opened: OpenResponse, limits: TransportLimits, context: &TransportContext) -> Result<Text, Failure> {
    let status = opened.status;
    let body = opened.into_body(limits, context)?;
    transport::read_text(body, limits.max_buffered_bytes, &context.cancel, &context.budget).await
        .map_err(|failure| read_failure(failure, status))
}

/// Reads a reply whose images do not count against the size of its text.
pub(super) async fn read_image_body(opened: OpenResponse, images: &mut ImageBody, limits: TransportLimits, context: &TransportContext)
    -> Result<Text, Failure> {
    let (status, budget) = (opened.status, &context.budget);
    let body = opened.into_body(limits.streamed(), context)?;
    let read = transport::read_text_with(body, limits.max_buffered_bytes, &context.cancel, budget, |part, output| images.read(part, output, budget)).await;
    let finished = read.and_then(|mut text| images.finish(&mut text, budget).map(|()| text));
    finished.map_err(|failure| read_failure(failure, status))
}

pub(super) fn read_failure(failure: Failure, status: u16) -> Failure {
    match failure {
        // The reply has begun, so what its body reached is a limit of the reply.
        Failure::Limit("work" | "owned-bytes" | "text-units") => Failure::Limit("buffered-body-bytes"),
        Failure::Decode(DecodeError::Reader(_)) => network_failure(Stage::Body),
        Failure::Decode(DecodeError::Codec { .. } | DecodeError::NoProgress(_)) =>
            diagnostic("decode", Stage::Body, Some("content-encoding"), Some(status), Some(quoted("HTTP response body could not be decoded"))),
        other => other,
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

/// How TS hands a request body to the interceptors: `globalFetch` passes the body object, `fetchNative` its JSON text.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BodyForm { Object, Text }

/// Passes the built body through the WebView's plugin body interceptors under TS's label and sends what they return:
/// an object as its JSON, a text as it is. The build checks are not run again on the result.
pub(super) async fn intercept(request: &mut HttpRequestSpec, label: &str, form: BodyForm, context: &TransportContext) -> Result<(), Failure> {
    intercept_body(&mut request.body, label, form, context).await
}

pub(super) async fn intercept_body(request_body: &mut Vec<u8>, label: &str, form: BodyForm, context: &TransportContext) -> Result<(), Failure> {
    intercept_request(request_body, label, form, false, context).await.map(|_| ())
}

/// A recursive request keeps the original object, including in-place edits, even when this exchange sends a replacement.
pub(super) async fn intercept_tool_round(request: &mut HttpRequestSpec, label: &str, context: &TransportContext) -> Result<Option<Value>, Failure> {
    intercept_request(&mut request.body, label, BodyForm::Object, true, context).await
}

async fn intercept_request(request_body: &mut Vec<u8>, label: &str, form: BodyForm, retain_body: bool,
    context: &TransportContext) -> Result<Option<Value>, Failure> {
    let Some(port) = &context.interceptors else { return Ok(None) };
    let budget = &context.budget;
    let at = |error| transport::at(Stage::Request, error);
    let plugin = |detail, message| diagnostic("plugin", Stage::Request, Some(detail), None, message);
    if request_body.len() > port.page_bytes() { return Err(plugin(REQUEST_LIMIT, None)); }
    let source = std::str::from_utf8(request_body).map_err(|_| Failure::Type { stage: Stage::Request, operation: "request-body" })?;
    let body = match form {
        BodyForm::Object => json::parse_json(source, budget).map_err(at)?,
        BodyForm::Text => Value::Text(Text::from_str(source, budget).map_err(at)?),
    };
    let label = Text::from_str(label, budget).map_err(at)?;
    let call = if retain_body { HostCall::ToolRoundIntercepter { label, body } } else { HostCall::BodyIntercepter { label, body } };
    let answer = port.call(call, &context.cancel, budget).await;
    budget.check().map_err(at)?;
    let result = || plugin("result", None);
    let mut retained = None;
    let replaced = match (answer, form) {
        (HostAnswer::Unchanged, _) => return Ok(None),
        // `globalFetch` sends `JSON.stringify(body)`; a body JSON cannot carry arrives as null.
        (HostAnswer::Value(mut value), BodyForm::Object) => {
            let wire = if retain_body {
                // A replacement need not echo a second copy of an unchanged original.
                retained = value.take(b"body", budget).map_err(at)?;
                if !matches!(retained, None | Some(Value::Object(_))) { return Err(result()); }
                value.get(b"replacement", budget).map_err(at)?.or(retained.as_ref()).ok_or_else(result)?
            } else { &value };
            if matches!(wire, Value::Null) { return Err(result()); }
            json::stringify(wire, budget).map_err(at)?.ok_or_else(result)?
        }
        // The Tauri route hands the text to `invoke`, which rejects anything else.
        (HostAnswer::Value(Value::Text(text)), BodyForm::Text) => text,
        (HostAnswer::Value(_), BodyForm::Text) => return Err(result()),
        (HostAnswer::Failed { message }, _) => return Err(plugin("thrown", Some(message.units().take(MAX_DIAGNOSTIC_UNITS).collect()))),
        (HostAnswer::Lost, _) => return Err(plugin("lost", Some("Plugin sandbox terminated".encode_utf16().collect()))),
        (HostAnswer::Limit, _) => return Err(plugin("limit", None)),
        (HostAnswer::RequestLimit, _) => return Err(plugin(REQUEST_LIMIT, None)),
        (HostAnswer::Cancelled, _) => return Err(Failure::Cancelled),
        (HostAnswer::Invalid | HostAnswer::Fallback { .. }, _) => return Err(result()),
    };
    *request_body = replaced.as_unicode().ok_or_else(result)?.as_bytes().to_vec();
    Ok(retained)
}

/// Sends an observation to the interceptors under `label`, as TS does after a Gemini reply, and ignores the answer.
pub(super) async fn observe(label: &str, body: Value, stage: Stage, context: &TransportContext) -> Result<(), Failure> {
    let Some(port) = &context.interceptors else { return Ok(()) };
    let budget = &context.budget;
    let call = HostCall::BodyIntercepter { label: Text::from_str(label, budget).map_err(|error| transport::at(stage, error))?, body };
    let answer = port.call(call, &context.cancel, budget).await;
    budget.check().map_err(|error| transport::at(stage, error))?;
    match answer { HostAnswer::Cancelled => Err(Failure::Cancelled), _ => Ok(()) }
}

pub(super) fn quoted(value: &str) -> Vec<u16> {
    serde_json::to_string(value).expect("a string serializes as JSON").encode_utf16().collect()
}

fn network_failure(stage: Stage) -> Failure {
    diagnostic("network", stage, None, None, Some(quoted("HTTP request failed")))
}

fn header_timeout() -> Failure {
    diagnostic("network", Stage::Headers, Some("idle-timeout"), None, Some(quoted("HTTP request timed out")))
}

pub(super) struct DiagnosticSecrets {
    needles: Vec<Vec<u16>>,
    _storage: Vec<Charge>,
}

pub(super) fn tool_reply_filter(secrets: &Arc<DiagnosticSecrets>) -> ReplyFilter {
    if secrets.needles.is_empty() { return ReplyFilter::default(); }
    let secrets = Arc::clone(secrets);
    ReplyFilter::new(move |value, budget| secrets.filtered_output(value, budget))
}

impl DiagnosticSecrets {
    pub(super) fn new<'a>(values: impl Iterator<Item = &'a str>, budget: &Budget) -> Result<Self, Failure> {
        Self::collect(values, 8, budget)
    }

    pub(super) fn credentials<'a>(values: impl Iterator<Item = &'a str>, budget: &Budget) -> Result<Self, Failure> {
        Self::collect(values, 1, budget)
    }

    pub(super) fn for_credential(value: Option<&str>, budget: &Budget) -> Result<Self, Failure> {
        Self::collect(Self::credential_versions(value), 1, budget)
    }

    pub(super) fn for_output_credential(value: &str, budget: &Budget) -> Result<Self, Failure> {
        Self::new(Self::credential_versions(Some(value)), budget)
    }

    pub(super) fn credential_versions(value: Option<&str>) -> impl Iterator<Item = &str> {
        value.into_iter().filter(|value| !header_value(value).is_empty()).flat_map(raw_and_trimmed)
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
            let (next, skip) = if let Some(length) = self.match_at(rest[0], rest[1..].iter().copied(), budget).map_err(at)? { (redacted.as_slice(), length) }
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

    fn match_at(&self, first: u16, rest: impl ExactSizeIterator<Item = u16> + Clone, budget: &Budget) -> Result<Option<usize>, Error> {
        budget.work(1 + self.needles.len())?;
        for needle in &self.needles {
            if first != needle[0] || rest.len() < needle.len() - 1 { continue; }
            budget.work(needle.len())?;
            if rest.clone().take(needle.len() - 1).eq(needle[1..].iter().copied()) { return Ok(Some(needle.len())); }
        }
        Ok(None)
    }

    fn filtered_output(&self, value: &Text, budget: &Budget) -> Result<Option<Text>, Error> {
        if self.needles.is_empty() { return Ok(None); }
        let mut input = value.units();
        let mut output: Option<TextBuilder> = None;
        while let Some(unit) = input.next() {
            if let Some(length) = self.match_at(unit, input.clone(), budget)? {
                if output.is_none() {
                    let mut builder = TextBuilder::new(budget)?;
                    for prefix in value.units().take(value.len_units() - input.len() - 1) { builder.unit(prefix)?; }
                    output = Some(builder);
                }
                let builder = output.as_mut().expect("redacted output started");
                for unit in "[redacted]".encode_utf16() { builder.unit(unit)?; }
                for _ in 1..length { let _ = input.next(); }
            } else if let Some(builder) = &mut output {
                builder.unit(unit)?;
            }
        }
        output.map(TextBuilder::finish).transpose()
    }

    pub(super) fn output(&self, value: Text, budget: &Budget) -> Result<Text, Failure> {
        let filtered = self.filtered_output(&value, budget).map_err(|error| transport::at(Stage::BufferedJson, error))?;
        Ok(filtered.unwrap_or(value))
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
