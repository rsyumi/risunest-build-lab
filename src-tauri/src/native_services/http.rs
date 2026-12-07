//! The client for `Transport::Native` needs. TypeScript sends those requests through the Tauri HTTP plugin's `fetch`
//! (`crates/tauri-plugin-http`), so this client changes a request as that path does: the headers pass through
//! `Headers` (names in lower case and sorted, a repeated name joined with `, `), a caller's `Accept-Encoding` is
//! dropped, a POST or PUT without a body gets `Content-Length: 0`, a `Range` asks for `identity`, a missing
//! `User-Agent` becomes the plugin's own, and an empty `Origin` is removed. The client verifies servers with the app's
//! TLS, follows at most ten redirects, uses the system proxy and decodes gzip, as the plugin's does. Header values leave
//! with one byte per character. A `data:` URL is answered as the plugin answers it, without a request.
//!
//! The body is charged to the session as it grows, and a body the need does not read is left unread. A request fails
//! after the silence its family's policy allows, from sending it to its response head and between body chunks.

use super::{too_large, Stop};
use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use reqwest::{redirect::Policy, Method};
use risunest_ir::budget::Charge;
use risunest_ir::provider::HttpMethod;
use risunest_ir::{Budget, Text};
use risunest_network_log::reqwest::RequestBuilderExt;
use risunest_services::exchange::{HttpNeed, HttpResponse, ReadBody, Reply};
use std::collections::BTreeMap;
use std::time::Duration;

/// The `User-Agent` the HTTP plugin sends when the caller gives none: its crate name and version.
pub(crate) const PLUGIN_USER_AGENT: &str = "tauri-plugin-http/2.8.0";
const MAX_REDIRECTIONS: usize = 10;

#[derive(Clone, Default)]
pub(crate) struct NativeHttp {
    #[cfg(test)]
    seams: Option<std::sync::Arc<Seams>>,
}

/// Where a test sends a request, and how long it lets a server stay silent.
#[cfg(test)]
#[derive(Default)]
struct Seams {
    resolve: Option<Box<dyn Fn(&str) -> String + Send + Sync>>,
    idle_timeout: Option<Duration>,
}

/// A request that did not give a response, or a body the session cannot hold.
enum Unanswered {
    Failed(String),
    Budget(risunest_ir::Error),
}

impl From<String> for Unanswered {
    fn from(error: String) -> Self {
        Unanswered::Failed(error)
    }
}

impl NativeHttp {
    /// A client that sends each request to the URL `resolve` gives for it.
    #[cfg(test)]
    pub(crate) fn resolving(resolve: impl Fn(&str) -> String + Send + Sync + 'static) -> Self {
        Self { seams: Some(std::sync::Arc::new(Seams { resolve: Some(Box::new(resolve)), idle_timeout: None })) }
    }

    /// A client that fails a request after `timeout` of silence.
    #[cfg(test)]
    pub(crate) fn idle_after(timeout: Duration) -> Self {
        Self { seams: Some(std::sync::Arc::new(Seams { resolve: None, idle_timeout: Some(timeout) })) }
    }

    fn url(&self, url: String) -> String {
        #[cfg(test)]
        if let Some(resolve) = self.seams.as_ref().and_then(|seams| seams.resolve.as_ref()) {
            return resolve(&url);
        }
        url
    }

    fn idle_timeout(&self, idle: Option<Duration>) -> Option<Duration> {
        #[cfg(test)]
        if let Some(timeout) = self.seams.as_ref().and_then(|seams| seams.idle_timeout) {
            return Some(timeout);
        }
        idle
    }

    /// Sends the request, answering with the response and the charge for its body, `Reply::Failed` with the error text
    /// the plugin gives, or `Reply::Cancelled` once the session is stopped. `idle` is the silence the request may keep;
    /// `None` waits as long as the server takes.
    pub(crate) async fn send(&self, need: HttpNeed, idle: Option<Duration>, stop: &Stop, budget: &Budget) -> Result<(Reply, Option<Charge>), risunest_ir::Error> {
        let exchanged = tokio::select! {
            biased;
            () = stop.stopped() => return Ok((Reply::Cancelled, None)),
            exchanged = self.exchange(need, idle, budget) => exchanged,
        };
        match exchanged {
            Ok((response, held)) => Ok((Reply::Http(response), held)),
            Err(Unanswered::Failed(error)) => Ok((Reply::Failed { error: Text::from_str(&error, budget)? }, None)),
            Err(Unanswered::Budget(error)) => Err(error),
        }
    }

    async fn exchange(&self, need: HttpNeed, idle: Option<Duration>, budget: &Budget) -> Result<(HttpResponse, Option<Charge>), Unanswered> {
        let HttpNeed { request, max_response_bytes, read_body, .. } = need;
        let method = match request.method {
            HttpMethod::Get => Method::GET,
            HttpMethod::Post => Method::POST,
            HttpMethod::Put => Method::PUT,
            HttpMethod::Patch => Method::PATCH,
            HttpMethod::Delete => Method::DELETE,
        };
        let has_body = method != Method::GET && !request.body.is_empty();
        let headers = request_headers(&request.headers, &method, has_body)?;
        if let Some(answer) = data_answer(&request.url) {
            let DataAnswer { content_type, body } = answer?;
            if body.len() as u64 > max_response_bytes {
                return Err(too_large(max_response_bytes).into());
            }
            // The decoded body is never longer than the URL it comes from.
            let held = budget.reserve_owned(body.len()).map_err(Unanswered::Budget)?;
            return Ok((HttpResponse { status: 200, headers: vec![("content-type".to_owned(), content_type)], body }, Some(held)));
        }
        let mut client = crate::platform_tls::client_builder().redirect(Policy::limited(MAX_REDIRECTIONS));
        if let Some(idle) = self.idle_timeout(idle) {
            client = client.read_timeout(idle);
        }
        let client = client.build().map_err(|error| error.to_string())?;
        let url = self.url(request.url);
        let mut builder = client.request(method, url.as_str()).headers(headers);
        if has_body {
            builder = builder.body(request.body);
        }
        let mut response = builder.send_logged("native-services").await.map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        let headers = response.headers().iter()
            .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().iter().map(|&byte| char::from(byte)).collect()))
            .collect();
        if read_body == ReadBody::WhenOk && !(200..=299).contains(&status) {
            // Dropping the response unread closes its connection, as TS cancels the body.
            return Ok((HttpResponse { status, headers, body: Vec::new() }, None));
        }
        let mut body: Vec<u8> = Vec::new();
        let mut held = None;
        while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
            let length = (body.len() as u64).saturating_add(chunk.len() as u64);
            if length > max_response_bytes {
                return Err(too_large(max_response_bytes).into());
            }
            let length = usize::try_from(length).map_err(|_| too_large(max_response_bytes))?;
            if length > body.capacity() {
                // A larger buffer is charged before it is made, beside the one it is copied from.
                let capacity = length.max(body.capacity().saturating_mul(2)).min(usize::try_from(max_response_bytes).unwrap_or(usize::MAX));
                let grown = budget.reserve_owned(capacity).map_err(Unanswered::Budget)?;
                body.reserve_exact(capacity - body.len());
                held = Some(grown);
            }
            body.extend_from_slice(&chunk);
        }
        Ok((HttpResponse { status, headers, body }, held))
    }
}

/// What the HTTP plugin answers for a `data:` URL, which it reads without a request: a `200` whose only header is the
/// `Content-Type`.
pub(crate) struct DataAnswer {
    /// The URL's MIME type as the data URL processor serializes it.
    pub(crate) content_type: String,
    pub(crate) body: Vec<u8>,
}

/// The plugin's answer for `url` when its scheme is `data`, or the plugin's error when the data URL processor rejects
/// it or its body does not decode. `None` for any other URL. The plugin takes the URL as `url::Url` serializes it.
pub(crate) fn data_answer(url: &str) -> Option<Result<DataAnswer, String>> {
    let url = url::Url::parse(url).ok().filter(|url| url.scheme() == "data")?;
    let Ok(processed) = data_url::DataUrl::process(url.as_str()) else { return Some(Err("failed to process data url".to_owned())) };
    let Ok((body, _)) = processed.decode_to_vec() else { return Some(Err("failed to decode data url into bytes".to_owned())) };
    Some(Ok(DataAnswer { content_type: processed.mime_type().to_string(), body }))
}

/// The value as `fetch` sends it, one byte per character, or the error the plugin gives for a value it rejects.
fn latin1(value: &str) -> Result<HeaderValue, String> {
    const REJECTED: &str = "failed to parse header value";
    let bytes = value.chars().map(|character| u8::try_from(u32::from(character)).ok()).collect::<Option<Vec<u8>>>().ok_or(REJECTED)?;
    HeaderValue::from_bytes(&bytes).map_err(|_| REJECTED.to_owned())
}

/// The headers a request leaves with: the caller's after `Headers`, with the plugin's changes.
fn request_headers(pairs: &[(String, String)], method: &Method, has_body: bool) -> Result<HeaderMap, String> {
    let space = |character: char| matches!(character, '\t' | '\n' | '\r' | ' ');
    let mut combined: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in pairs {
        let value = value.trim_matches(space);
        combined.entry(name.to_ascii_lowercase())
            .and_modify(|joined| {
                joined.push_str(", ");
                joined.push_str(value);
            })
            .or_insert_with(|| value.to_owned());
    }
    let mut headers = HeaderMap::new();
    for (name, value) in combined {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|error| error.to_string())?;
        if name == header::ACCEPT_ENCODING {
            continue;
        }
        headers.append(name, latin1(&value)?);
    }
    if !has_body && matches!(*method, Method::POST | Method::PUT) {
        headers.append(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
    }
    if headers.contains_key(header::RANGE) {
        headers.append(header::ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    }
    if !headers.contains_key(header::USER_AGENT) {
        headers.append(header::USER_AGENT, HeaderValue::from_static(PLUGIN_USER_AGENT));
    }
    if headers.get(header::ORIGIN) == Some(&HeaderValue::from_static("")) {
        headers.remove(header::ORIGIN);
    }
    Ok(headers)
}

/// A `data:` request the MCP oracle records, with the head and body TypeScript received for it: the HTTP plugin's
/// answer, which the oracle checks against a data URL processor.
#[cfg(test)]
pub(crate) struct RecordedData {
    pub(crate) case: String,
    pub(crate) url: String,
    pub(crate) status: u16,
    pub(crate) status_text: String,
    /// Header names in lower case.
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

#[cfg(test)]
pub(crate) fn recorded_data_answers() -> Vec<RecordedData> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use serde_json::Value;
    let families = [
        (include_str!("../../../tests/fixtures/rust-core/services/mcp/legacy.cases.json"), include_str!("../../../tests/fixtures/rust-core/services/mcp/legacy.expected.json")),
        (include_str!("../../../tests/fixtures/rust-core/services/mcp/oauth.cases.json"), include_str!("../../../tests/fixtures/rust-core/services/mcp/oauth.expected.json")),
        (include_str!("../../../tests/fixtures/rust-core/services/mcp/streamable.cases.json"), include_str!("../../../tests/fixtures/rust-core/services/mcp/streamable.expected.json")),
    ];
    let mut rows = Vec::new();
    for (cases, expected) in families {
        let (cases, expected): (Value, Value) = (serde_json::from_str(cases).unwrap(), serde_json::from_str(expected).unwrap());
        for result in expected["cases"].as_array().unwrap() {
            let id = result["id"].as_str().unwrap();
            let case = cases["cases"].as_array().unwrap().iter().find(|case| case["id"] == id).unwrap();
            let steps = case["steps"].as_array().unwrap();
            let sent = result["result"]["steps"].as_array().into_iter().flatten().filter_map(|step| step["sent"].as_array()).flatten();
            for request in sent.filter(|request| request["url"].as_str().is_some_and(|url| url.starts_with("data:"))) {
                let number = &request["request"];
                let of = move |kind: &'static str| steps.iter().filter_map(move |step| step.get(kind)).filter(move |entry| entry["request"] == *number);
                let head = of("head").next().unwrap_or_else(|| panic!("{id}: no head for a data: request"));
                let headers = head["headers"].as_array().into_iter().flatten()
                    .map(|pair| (pair[0].as_str().unwrap().to_ascii_lowercase(), pair[1].as_str().unwrap().to_owned())).collect();
                let body = of("chunk").flat_map(|chunk| match chunk["text"].as_str() {
                    Some(text) => text.as_bytes().to_vec(),
                    None => STANDARD.decode(chunk["base64"].as_str().unwrap()).unwrap(),
                }).collect();
                assert_eq!(of("end").count(), 1, "{id}: the body of a data: request ends once");
                rows.push(RecordedData {
                    case: id.to_owned(),
                    url: request["url"].as_str().unwrap().to_owned(),
                    status: u16::try_from(head["status"].as_u64().unwrap()).unwrap(),
                    status_text: head["statusText"].as_str().unwrap_or_default().to_owned(),
                    headers,
                    body,
                });
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::provider::{HttpRequestSpec, ResponseKind};
    use risunest_services::exchange::Transport;

    /// What the client answers for a POST to `url` with a body and a header, as the MCP token request sends one.
    fn answered(url: &str, max_response_bytes: u64) -> Result<(u16, Vec<(String, String)>, Vec<u8>), String> {
        let request = HttpRequestSpec {
            method: HttpMethod::Post,
            url: url.to_owned(),
            headers: vec![("Content-Type".to_owned(), "application/x-www-form-urlencoded".to_owned())],
            body: b"grant_type=refresh_token".to_vec(),
            response: ResponseKind::Buffered,
        };
        let need = HttpNeed { request, transport: Transport::Native, max_response_bytes, read_body: ReadBody::Always, idle_timeout_ms: None };
        let stop = Stop::new();
        let budget = Budget::new(super::super::limits(1 << 20), stop.flag.clone()).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        match runtime.block_on(NativeHttp::default().send(need, None, &stop, &budget)).unwrap().0 {
            Reply::Http(response) => Ok((response.status, response.headers, response.body)),
            Reply::Failed { error } => Err(String::from_utf16_lossy(&error.units().collect::<Vec<u16>>())),
            _ => panic!("neither a response nor a failure"),
        }
    }

    /// The native `data:` requests the image and speech oracles record, each with the reply its case gave, which the
    /// oracles check against a data URL processor: case, URL, status, content type when the reply names one, and body.
    /// Only cases whose every request is a `data:` URL; those give one reply per request, in order.
    fn recorded_replies() -> Vec<(String, String, u16, Option<String>, Vec<u8>)> {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        use serde_json::Value;
        let families = [
            (include_str!("../../../tests/fixtures/rust-core/services/image/webui.cases.json"), include_str!("../../../tests/fixtures/rust-core/services/image/webui.expected.json")),
            (include_str!("../../../tests/fixtures/rust-core/services/image/comfy.cases.json"), include_str!("../../../tests/fixtures/rust-core/services/image/comfy.expected.json")),
            (include_str!("../../../tests/fixtures/rust-core/services/speech/say.cases.json"), include_str!("../../../tests/fixtures/rust-core/services/speech/say.expected.json")),
        ];
        let mut rows = Vec::new();
        for (cases, expected) in families {
            let (cases, expected): (Value, Value) = (serde_json::from_str(cases).unwrap(), serde_json::from_str(expected).unwrap());
            for result in expected["cases"].as_array().unwrap() {
                let requests: Vec<&Value> = result["result"]["requests"].as_array().into_iter().flatten().collect();
                if requests.is_empty() || !requests.iter().all(|request| request["url"].as_str().is_some_and(|url| url.starts_with("data:"))) {
                    continue;
                }
                let id = result["id"].as_str().unwrap();
                let replies = cases["cases"].as_array().unwrap().iter().find(|case| case["id"] == id).unwrap()["replies"].as_array().unwrap();
                assert_eq!(requests.len(), replies.len(), "{id}");
                for (request, reply) in requests.into_iter().zip(replies) {
                    assert_eq!(request["transport"], "native", "{id}");
                    let body = match (reply["text"].as_str(), reply["base64"].as_str().or(reply["bytes"].as_str())) {
                        (Some(text), _) => text.as_bytes().to_vec(),
                        (None, Some(encoded)) => STANDARD.decode(encoded).unwrap(),
                        (None, None) => serde_json::to_string(&reply["json"]).unwrap().into_bytes(),
                    };
                    let is_type = |name: &str| name.eq_ignore_ascii_case("content-type");
                    let content_type = match &reply["headers"] {
                        Value::Array(pairs) => pairs.iter().find(|pair| pair[0].as_str().is_some_and(is_type)).map(|pair| pair[1].as_str().unwrap().to_owned()),
                        Value::Object(map) => map.iter().find(|(name, _)| is_type(name)).map(|(_, value)| value.as_str().unwrap().to_owned()),
                        _ => None,
                    };
                    let status = reply["status"].as_u64().map_or(200, |status| u16::try_from(status).unwrap());
                    rows.push((id.to_owned(), request["url"].as_str().unwrap().to_owned(), status, content_type, body));
                }
            }
        }
        rows
    }

    // The plugin's answers to `data:` URLs as the oracles recorded them (the image and speech requests this client sends,
    // and the MCP ones), then the forms the data URL processor treats apart, its two errors, and a body over the need's
    // bound.
    #[test]
    fn a_data_url_is_answered_as_the_plugin_answers_it() {
        let replies = recorded_replies();
        assert!(!replies.is_empty());
        for (case, url, status, content_type, body) in replies {
            let (answered_status, headers, answered_body) = answered(&url, u64::MAX).unwrap_or_else(|error| panic!("{case}: {error}"));
            assert_eq!((answered_status, answered_body), (status, body), "{case}");
            assert_eq!(headers.len(), 1, "{case}");
            assert_eq!(headers[0].0, "content-type", "{case}");
            if let Some(content_type) = content_type {
                assert_eq!(headers[0].1, content_type, "{case}");
            }
        }
        let recorded = recorded_data_answers();
        assert!(!recorded.is_empty());
        for row in &recorded {
            assert_eq!(answered(&row.url, u64::MAX), Ok((row.status, row.headers.clone(), row.body.clone())), "{}", row.case);
        }
        let content = |mime: &str, body: &[u8]| Ok((200, vec![("content-type".to_owned(), mime.to_owned())], body.to_vec()));
        assert_eq!(answered("data:text/plain;base64,SGk=", u64::MAX), content("text/plain", b"Hi"));
        assert_eq!(answered("data:,a%20b", u64::MAX), content("text/plain;charset=US-ASCII", b"a b"));
        assert_eq!(answered("data:application/json,{}#/api", u64::MAX), content("application/json", b"{}"));
        assert_eq!(answered("data:;base64,%", u64::MAX), Err("failed to decode data url into bytes".to_owned()));
        assert_eq!(answered("data:text/plain", u64::MAX), Err("failed to process data url".to_owned()));
        assert_eq!(answered("data:,12345678", 8), content("text/plain;charset=US-ASCII", b"12345678"));
        assert_eq!(answered("data:,123456789", 8), Err(too_large(8)));
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect()
    }

    /// The headers sorted by name; the map keeps the order the plugin's same operations give.
    fn sent(headers: &HeaderMap) -> Vec<(String, Vec<u8>)> {
        let mut sent: Vec<_> = headers.iter().map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec())).collect();
        sent.sort();
        sent
    }

    // What the plugin's guest `Headers` and its `request_headers` leave of a caller's headers.
    #[test]
    fn headers_change_as_the_plugin_changes_them() {
        let headers = request_headers(&pairs(&[
            ("X-B", " 2 "), ("Accept-Encoding", "br"), ("x-a", "1"), ("X-A", "3"), ("Origin", ""), ("Range", "bytes=0-1"),
            ("Authorization", "caf\u{e9}"),
        ]), &Method::POST, false).unwrap();
        assert_eq!(sent(&headers), vec![
            ("accept-encoding".to_owned(), b"identity".to_vec()),
            ("authorization".to_owned(), b"caf\xe9".to_vec()),
            ("content-length".to_owned(), b"0".to_vec()),
            ("range".to_owned(), b"bytes=0-1".to_vec()),
            ("user-agent".to_owned(), PLUGIN_USER_AGENT.as_bytes().to_vec()),
            ("x-a".to_owned(), b"1, 3".to_vec()),
            ("x-b".to_owned(), b"2".to_vec()),
        ]);
        let own = request_headers(&pairs(&[("User-Agent", "Synthetic/1.0"), ("Origin", "app://synthetic")]), &Method::GET, false).unwrap();
        assert_eq!(sent(&own), vec![
            ("origin".to_owned(), b"app://synthetic".to_vec()),
            ("user-agent".to_owned(), b"Synthetic/1.0".to_vec()),
        ]);
        assert_eq!(request_headers(&pairs(&[("X-Wide", "\u{100}")]), &Method::GET, false).unwrap_err(), "failed to parse header value");
    }

    // The plugin sends `CARGO_PKG_NAME/CARGO_PKG_VERSION` of its own crate.
    #[test]
    fn the_user_agent_is_the_plugins_crate_name_and_version() {
        let manifest = include_str!("../../../crates/tauri-plugin-http/Cargo.toml");
        let package = &manifest[manifest.find("[package]").unwrap()..];
        let package = &package[..package[1..].find("\n[").map_or(package.len(), |end| end + 1)];
        let field = |key: &str| package.lines().find_map(|line| line.trim().strip_prefix(key)?.trim_start().strip_prefix('=')?.trim().strip_prefix('"')?.strip_suffix('"')).unwrap();
        assert_eq!(PLUGIN_USER_AGENT, format!("{}/{}", field("name"), field("version")));
    }
}
