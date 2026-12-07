//! The native HTTP client of MCP requests: the client the Tauri HTTP plugin builds for a page `fetch`, and the
//! headers that `fetch` and the plugin send.

use super::actor::Msg;
use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, Url};
use risunest_ir::provider::HttpMethod;
use risunest_services::exchange::{HttpNeed, ReadBody};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// The page's inactivity window for a native request: no head or body chunk for this long releases it.
pub(crate) const IDLE: Duration = Duration::from_secs(600);
const USER_AGENT: &str = "tauri-plugin-http/2.8.0";
const SOURCE: &str = "native-mcp";
/// The statuses whose response has no body.
const NULL_BODY: [u16; 5] = [101, 103, 204, 205, 304];
/// What `fetch` rejects with when the inactivity window aborts it before the head.
const CANCELED_BEFORE_HEAD: &str = "Request canceled";
/// What the body stream errors with when the window aborts it after the head.
const CANCELLED_AFTER_HEAD: &str = "Request cancelled";
const TOO_LARGE: &str = "Response body too large";
const INVALID_NAME: &str = "TypeError: Failed to construct 'Headers': Invalid name";
const INVALID_VALUE: &str = "TypeError: Failed to construct 'Headers': Invalid value";

pub(crate) struct Http {
    client: reqwest::Client,
    idle: Duration,
    #[cfg(test)]
    route: Box<dyn Fn(&str) -> Result<String, String> + Send + Sync>,
}

impl Http {
    /// The client the plugin builds for every `fetch`: the app's TLS, at most ten redirects, the system proxy, no
    /// cookie store and gzip decoding.
    pub(crate) fn product() -> Result<Self, String> {
        let client = crate::platform_tls::client_builder().redirect(reqwest::redirect::Policy::limited(10)).build()
            .map_err(|error| error.to_string())?;
        Ok(Self { client, idle: IDLE, #[cfg(test)] route: Box::new(|url: &str| Ok::<_, String>(url.to_owned())) })
    }

    /// `route` maps each request URL to the one sent, or refuses it with the error the request fails with.
    #[cfg(test)]
    pub(crate) fn for_tests(client: reqwest::Client, idle: Duration, route: impl Fn(&str) -> Result<String, String> + Send + Sync + 'static) -> Self {
        Self { client, idle, route: Box::new(route) }
    }

    fn prepare(&self, need: HttpNeed) -> Result<reqwest::Request, String> {
        let spec = need.request;
        #[cfg(test)]
        let url = (self.route)(&spec.url)?;
        #[cfg(not(test))]
        let url = spec.url;
        let url = Url::parse(&url).map_err(|error| format!("TypeError: Failed to construct 'Request': {error}"))?;
        if !matches!(url.scheme(), "http" | "https") { return Err(format!("scheme {} not supported", url.scheme())); }
        let method = match spec.method {
            HttpMethod::Get => Method::GET, HttpMethod::Post => Method::POST, HttpMethod::Put => Method::PUT,
            HttpMethod::Patch => Method::PATCH, HttpMethod::Delete => Method::DELETE,
        };
        let body = (!spec.body.is_empty()).then_some(spec.body);
        let headers = request_headers(spec.headers, &method, body.is_some())?;
        let mut request = reqwest::Request::new(method, url);
        *request.headers_mut() = headers;
        if let Some(body) = body { *request.body_mut() = Some(body.into()); }
        Ok(request)
    }
}

fn is_http_whitespace(character: char) -> bool { matches!(character, '\t' | '\n' | '\r' | ' ') }

/// The headers the plugin receives from `fetch`'s `Headers` (names lowercased, values trimmed, repeated names joined
/// with `, `, sorted by name, each character of a value one byte) and the ones it adds.
fn request_headers(pairs: Vec<(String, String)>, method: &Method, has_body: bool) -> Result<HeaderMap, String> {
    let mut combined: Vec<(String, Vec<u8>)> = Vec::with_capacity(pairs.len());
    for (name, value) in pairs {
        if HeaderName::from_bytes(name.as_bytes()).is_err() { return Err(INVALID_NAME.to_owned()); }
        let value = value.trim_matches(is_http_whitespace);
        if value.chars().any(|character| matches!(character, '\0' | '\r' | '\n') || u32::from(character) > 0xff) {
            return Err(INVALID_VALUE.to_owned());
        }
        let bytes: Vec<u8> = value.chars().map(|character| u32::from(character) as u8).collect();
        let name = name.to_ascii_lowercase();
        match combined.iter_mut().find(|(existing, _)| *existing == name) {
            Some((_, joined)) => {
                joined.extend_from_slice(b", ");
                joined.extend_from_slice(&bytes);
            }
            None => combined.push((name, bytes)),
        }
    }
    combined.sort_by(|left, right| left.0.cmp(&right.0));
    let mut headers = HeaderMap::with_capacity(combined.len() + 2);
    for (name, value) in combined {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| INVALID_NAME.to_owned())?;
        // The plugin offers only the codings it decodes.
        if name == header::ACCEPT_ENCODING { continue; }
        headers.append(name, HeaderValue::from_bytes(&value).map_err(|error| error.to_string())?);
    }
    if !has_body && matches!(*method, Method::POST | Method::PUT) {
        headers.append(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
    }
    if headers.contains_key(header::RANGE) { headers.append(header::ACCEPT_ENCODING, HeaderValue::from_static("identity")); }
    if !headers.contains_key(header::USER_AGENT) { headers.append(header::USER_AGENT, HeaderValue::from_static(USER_AGENT)); }
    if headers.get(header::ORIGIN).is_some_and(HeaderValue::is_empty) { headers.remove(header::ORIGIN); }
    Ok(headers)
}

/// What the client tells the actor about one request.
pub(super) enum Transfer {
    Head { status: u16, status_text: String, headers: Vec<(String, String)> },
    Chunk(Vec<u8>),
    End,
    Failed(String),
}

/// Sends `need` and reports its head, then its body as it arrives. Dropping the task cancels the request.
pub(super) async fn run(http: Arc<Result<Http, String>>, request: u64, need: HttpNeed, out: mpsc::Sender<Msg>) {
    let report = |transfer: Transfer| {
        let out = out.clone();
        async move { out.send(Msg::Http { request, transfer }).await.is_ok() }
    };
    if let Some(answer) = crate::native_services::http::data_answer(&need.request.url) {
        // The plugin reads a `data:` URL itself: a `200` head with its MIME type, then the decoded body.
        let answer = match answer {
            Ok(answer) => answer,
            Err(error) => {
                report(Transfer::Failed(error)).await;
                return;
            }
        };
        let headers = vec![("content-type".to_owned(), answer.content_type)];
        if !report(Transfer::Head { status: 200, status_text: "OK".to_owned(), headers }).await { return; }
        if answer.body.len() as u64 > need.max_response_bytes {
            report(Transfer::Failed(TOO_LARGE.to_owned())).await;
        } else if answer.body.is_empty() || report(Transfer::Chunk(answer.body)).await {
            report(Transfer::End).await;
        }
        return;
    }
    let http = match http.as_ref() {
        Ok(http) => http,
        Err(error) => {
            report(Transfer::Failed(error.clone())).await;
            return;
        }
    };
    let (limit, read_body) = (need.max_response_bytes, need.read_body);
    let wire = match http.prepare(need) {
        Ok(wire) => wire,
        Err(error) => {
            report(Transfer::Failed(error)).await;
            return;
        }
    };
    let mut response = match tokio::time::timeout(http.idle, risunest_network_log::reqwest::execute(&http.client, wire, SOURCE)).await {
        Err(_) => {
            report(Transfer::Failed(CANCELED_BEFORE_HEAD.to_owned())).await;
            return;
        }
        Ok(Err(error)) => {
            report(Transfer::Failed(error.to_string())).await;
            return;
        }
        Ok(Ok(response)) => response,
    };
    let status = response.status().as_u16();
    if !(200..=599).contains(&status) {
        report(Transfer::Failed(format!(
            "RangeError: Failed to construct 'Response': The status provided ({status}) is outside the range [200, 599]."
        ))).await;
        return;
    }
    let headers = response.headers().iter()
        .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().iter().map(|&byte| char::from(byte)).collect()))
        .collect();
    let status_text = response.status().canonical_reason().unwrap_or_default().to_owned();
    if !report(Transfer::Head { status, status_text, headers }).await || NULL_BODY.contains(&status) { return; }
    if read_body == ReadBody::WhenOk && !(200..=299).contains(&status) {
        // The body stays unread: the response is dropped with its connection, as TypeScript cancels the body.
        report(Transfer::End).await;
        return;
    }
    let mut received = 0u64;
    loop {
        let transfer = match tokio::time::timeout(http.idle, response.chunk()).await {
            Err(_) => Transfer::Failed(CANCELLED_AFTER_HEAD.to_owned()),
            Ok(Err(error)) => Transfer::Failed(error.to_string()),
            Ok(Ok(None)) => Transfer::End,
            Ok(Ok(Some(bytes))) => {
                received = received.saturating_add(bytes.len() as u64);
                if received > limit { Transfer::Failed(TOO_LARGE.to_owned()) } else { Transfer::Chunk(bytes.to_vec()) }
            }
        };
        let last = !matches!(transfer, Transfer::Chunk(_));
        if !report(transfer).await || last { return; }
    }
}

#[cfg(test)]
pub(super) fn headers_for_tests(pairs: &[(&str, &str)], method: Method, has_body: bool) -> Result<Vec<(String, Vec<u8>)>, String> {
    let pairs = pairs.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect();
    Ok(request_headers(pairs, &method, has_body)?.iter().map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec())).collect())
}
