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
    metadata_only: bool,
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
    pub(super) fn for_lua(mut self) -> Self {
        self.metadata_only = true;
        self
    }

    /// A client that sends each request to the URL `resolve` gives for it.
    #[cfg(test)]
    pub(crate) fn resolving(resolve: impl Fn(&str) -> String + Send + Sync + 'static) -> Self {
        Self { metadata_only: false, seams: Some(std::sync::Arc::new(Seams { resolve: Some(Box::new(resolve)), idle_timeout: None })) }
    }

    /// A client that fails a request after `timeout` of silence.
    #[cfg(test)]
    pub(crate) fn idle_after(timeout: Duration) -> Self {
        Self { metadata_only: false, seams: Some(std::sync::Arc::new(Seams { resolve: None, idle_timeout: Some(timeout) })) }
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
            exchanged = self.exchange(need, idle, budget, false) => exchanged,
        };
        Self::answer(exchanged, budget)
    }

    /// The Send tool loop finishes each call even on Stop. Its GET carries credentials in the query, so keep
    /// only the endpoint and status in the network log, including when a server echoes the request in an error.
    pub(crate) async fn send_private(&self, need: HttpNeed, budget: &Budget) -> Result<(Reply, Option<Charge>), risunest_ir::Error> {
        let idle = super::Policy::FIXED_IDLE.idle(&need);
        Self::answer(self.exchange(need, idle, budget, true).await, budget)
    }

    fn answer(exchanged: Result<(HttpResponse, Option<Charge>), Unanswered>, budget: &Budget) -> Result<(Reply, Option<Charge>), risunest_ir::Error> {
        match exchanged {
            Ok((response, held)) => Ok((Reply::Http(response), held)),
            Err(Unanswered::Failed(error)) => Ok((Reply::Failed { error: Text::from_str(&error, budget)? }, None)),
            Err(Unanswered::Budget(error)) => Err(error),
        }
    }

    async fn exchange(&self, need: HttpNeed, idle: Option<Duration>, budget: &Budget, private: bool) -> Result<(HttpResponse, Option<Charge>), Unanswered> {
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
        if private { client = client.referer(false); }
        if let Some(idle) = self.idle_timeout(idle) {
            client = client.read_timeout(idle);
        }
        let client = client.build().map_err(|error| error.to_string())?;
        let endpoint = private.then(|| request.url.split('?').next().unwrap_or_default().to_owned());
        let url = self.url(request.url);
        let mut builder = client.request(method, url.as_str()).headers(headers);
        if has_body {
            builder = builder.body(request.body);
        }
        let diagnostic = |error: reqwest::Error| if private || self.metadata_only { error.without_url().to_string() } else { error.to_string() };
        let mut response = if self.metadata_only {
            // A script can put secrets anywhere in its URL and the server can echo them in the response.
            let wire = builder.build().map_err(diagnostic)?;
            risunest_network_log::reqwest::execute_metadata(&client, wire, "native-lua", "https://lua.redacted/").await
        } else if let Some(endpoint) = endpoint {
            let request = builder.build().map_err(diagnostic)?;
            risunest_network_log::reqwest::execute_metadata(&client, request, "native-services", &endpoint).await
        } else {
            builder.send_logged("native-services").await
        }.map_err(diagnostic)?;
        let status = response.status().as_u16();
        let headers = response_headers(response.headers());
        if read_body == ReadBody::WhenOk && !(200..=299).contains(&status) {
            // Dropping the response unread closes its connection, as TS cancels the body.
            return Ok((HttpResponse { status, headers, body: Vec::new() }, None));
        }
        let mut body: Vec<u8> = Vec::new();
        let mut held = None;
        while let Some(chunk) = response.chunk().await.map_err(diagnostic)? {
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

/// Decode UTF-8 like the HTTP plugin. An opaque MCP session ID must round-trip through the
/// one-byte request writer. Keep those bytes and any non-UTF-8 values one-to-one.
pub(crate) fn response_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    headers.iter().map(|(name, value)| {
        let bytes = value.as_bytes();
        let decoded = match std::str::from_utf8(bytes) {
            // A page `Headers` holds characters up to U+00FF. The plugin passes any other value one character per byte.
            Ok(text) if name != "mcp-session-id" && text.chars().all(|character| character <= '\u{ff}') => text.to_owned(),
            _ => bytes.iter().copied().map(char::from).collect(),
        };
        (name.as_str().to_owned(), decoded)
    }).collect()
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

/// The `data:` rows of the services oracles. Their fixtures hold JavaScript strings, a lone surrogate among them, so they
/// are read with the core's JSON parser.
#[cfg(test)]
pub(crate) mod recorded {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use risunest_ir::{json, Budget, Value};

    /// A `data:` request the MCP oracle records, with the head and body TypeScript received for it: the HTTP plugin's
    /// answer, which the oracle checks against a data URL processor.
    pub(crate) struct McpData {
        pub(crate) case: String,
        pub(crate) url: String,
        pub(crate) status: u16,
        pub(crate) status_text: String,
        /// Header names in lower case.
        pub(crate) headers: Vec<(String, String)>,
        pub(crate) body: Vec<u8>,
    }

    /// A native `data:` request the image or speech oracle records, with the reply its case gave, which the oracle checks
    /// against a data URL processor. The content type is there when the reply names one.
    pub(crate) struct Replied {
        pub(crate) case: String,
        pub(crate) url: String,
        pub(crate) status: u16,
        pub(crate) content_type: Option<String>,
        pub(crate) body: Vec<u8>,
    }

    fn budget() -> Budget {
        let limits = risunest_ir::Limits { max_owned_bytes: 1 << 30, max_json_bytes: 1 << 28, max_text_units: 1 << 28, max_values: 1 << 26, max_depth: 100, max_work: 1 << 40 };
        Budget::new(limits, std::sync::Arc::default()).unwrap()
    }

    fn get<'a>(value: &'a Value, key: &str, b: &Budget) -> Option<&'a Value> { value.get(key.as_bytes(), b).unwrap() }
    fn list(value: Option<&Value>) -> &[Value] { value.and_then(Value::array).unwrap_or_default() }
    fn string(value: Option<&Value>) -> Option<String> {
        match value {
            Some(Value::Text(text)) => Some(String::from_utf16_lossy(&text.units().collect::<Vec<u16>>())),
            _ => None,
        }
    }
    fn number(value: Option<&Value>) -> Option<f64> { match value { Some(Value::Number(number)) => Some(*number), _ => None } }
    fn status(value: Option<&Value>) -> u16 { number(value).map_or(200, |status| status as u16) }
    fn is_data(value: &Value, b: &Budget) -> bool { string(get(value, "url", b)).is_some_and(|url| url.starts_with("data:")) }

    /// Each recorded result with its id and the case it records.
    fn results<'a>(cases: &'a Value, expected: &'a Value, b: &Budget) -> Vec<(String, &'a Value, Option<&'a Value>)> {
        list(get(expected, "cases", b)).iter().map(|result| {
            let id = string(get(result, "id", b)).unwrap();
            let case = list(get(cases, "cases", b)).iter().find(|case| string(get(case, "id", b)).as_ref() == Some(&id)).unwrap();
            (id, case, get(result, "result", b))
        }).collect()
    }

    /// The `kind` steps (`head`, `chunk` or `end`) a case gives for request `request`.
    fn steps_for<'a>(steps: &'a [Value], kind: &str, request: Option<f64>, b: &Budget) -> Vec<&'a Value> {
        steps.iter().filter_map(|step| get(step, kind, b)).filter(|entry| number(get(entry, "request", b)) == request).collect()
    }

    /// The bytes of a reply or a chunk: its `text`, its `base64` or `bytes`, or `JSON.stringify` of its `json`.
    fn bytes(entry: &Value, b: &Budget) -> Vec<u8> {
        match (string(get(entry, "text", b)), string(get(entry, "base64", b)).or_else(|| string(get(entry, "bytes", b)))) {
            (Some(text), _) => text.into_bytes(),
            (None, Some(encoded)) => STANDARD.decode(encoded).unwrap(),
            (None, None) => {
                let text = json::stringify(get(entry, "json", b).unwrap_or(&Value::Null), b).unwrap().unwrap();
                String::from_utf16_lossy(&text.units().collect::<Vec<u16>>()).into_bytes()
            }
        }
    }

    pub(crate) fn mcp_data() -> Vec<McpData> {
        let b = budget();
        let families = [
            (include_str!("../../../tests/fixtures/rust-core/services/mcp/legacy.cases.json"), include_str!("../../../tests/fixtures/rust-core/services/mcp/legacy.expected.json")),
            (include_str!("../../../tests/fixtures/rust-core/services/mcp/oauth.cases.json"), include_str!("../../../tests/fixtures/rust-core/services/mcp/oauth.expected.json")),
            (include_str!("../../../tests/fixtures/rust-core/services/mcp/streamable.cases.json"), include_str!("../../../tests/fixtures/rust-core/services/mcp/streamable.expected.json")),
        ];
        let mut rows = Vec::new();
        for (cases, expected) in families {
            let (cases, expected) = (json::parse_json(cases, &b).unwrap(), json::parse_json(expected, &b).unwrap());
            for (id, case, result) in results(&cases, &expected, &b) {
                let steps = list(get(case, "steps", &b));
                let sent = list(result.and_then(|result| get(result, "steps", &b))).iter().flat_map(|step| list(get(step, "sent", &b)));
                for request in sent.filter(|request| is_data(request, &b)) {
                    let number = number(get(request, "request", &b));
                    let head = *steps_for(steps, "head", number, &b).first().unwrap_or_else(|| panic!("{id}: no head for a data: request"));
                    let headers = list(get(head, "headers", &b)).iter().map(|pair| {
                        let pair = pair.array().unwrap();
                        (string(pair.first()).unwrap().to_ascii_lowercase(), string(pair.get(1)).unwrap())
                    }).collect();
                    let body = steps_for(steps, "chunk", number, &b).into_iter().flat_map(|chunk| bytes(chunk, &b)).collect();
                    assert_eq!(steps_for(steps, "end", number, &b).len(), 1, "{id}: the body of a data: request ends once");
                    rows.push(McpData {
                        case: id.clone(),
                        url: string(get(request, "url", &b)).unwrap(),
                        status: status(get(head, "status", &b)),
                        status_text: string(get(head, "statusText", &b)).unwrap_or_default(),
                        headers,
                        body,
                    });
                }
            }
        }
        rows
    }

    pub(crate) fn native_replies() -> Vec<Replied> {
        let b = budget();
        let families = [
            (include_str!("../../../tests/fixtures/rust-core/services/image/webui.cases.json"), include_str!("../../../tests/fixtures/rust-core/services/image/webui.expected.json")),
            (include_str!("../../../tests/fixtures/rust-core/services/image/comfy.cases.json"), include_str!("../../../tests/fixtures/rust-core/services/image/comfy.expected.json")),
            (include_str!("../../../tests/fixtures/rust-core/services/speech/say.cases.json"), include_str!("../../../tests/fixtures/rust-core/services/speech/say.expected.json")),
        ];
        let mut rows = Vec::new();
        for (cases, expected) in families {
            let (cases, expected) = (json::parse_json(cases, &b).unwrap(), json::parse_json(expected, &b).unwrap());
            for (id, case, result) in results(&cases, &expected, &b) {
                let requests = list(result.and_then(|result| get(result, "requests", &b)));
                // Only cases whose every request is a `data:` URL; those give one reply per request, in order.
                if requests.is_empty() || !requests.iter().all(|request| is_data(request, &b)) {
                    continue;
                }
                let replies = list(get(case, "replies", &b));
                assert_eq!(requests.len(), replies.len(), "{id}");
                for (request, reply) in requests.iter().zip(replies) {
                    assert_eq!(string(get(request, "transport", &b)).as_deref(), Some("native"), "{id}");
                    let is_type = |name: &str| name.eq_ignore_ascii_case("content-type");
                    let headers = get(reply, "headers", &b);
                    let content_type = if let Some(pairs) = headers.and_then(Value::array) {
                        pairs.iter().map(|pair| pair.array().unwrap()).find(|pair| string(pair.first()).is_some_and(|name| is_type(&name))).map(|pair| string(pair.get(1)).unwrap())
                    } else {
                        headers.and_then(Value::object).unwrap_or_default().iter()
                            .find(|(name, _)| is_type(&String::from_utf16_lossy(&name.units().collect::<Vec<u16>>())))
                            .map(|(_, value)| string(Some(value)).unwrap())
                    };
                    rows.push(Replied {
                        case: id.clone(),
                        url: string(get(request, "url", &b)).unwrap(),
                        status: status(get(reply, "status", &b)),
                        content_type,
                        body: bytes(reply, &b),
                    });
                }
            }
        }
        rows
    }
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

    // The plugin's answers to `data:` URLs as the oracles recorded them (the image and speech requests this client sends,
    // and the MCP ones), then the forms the data URL processor treats apart, its two errors, and a body over the need's
    // bound.
    #[test]
    fn a_data_url_is_answered_as_the_plugin_answers_it() {
        let replies = recorded::native_replies();
        assert!(!replies.is_empty());
        for row in replies {
            let case = row.case;
            let (status, headers, body) = answered(&row.url, u64::MAX).unwrap_or_else(|error| panic!("{case}: {error}"));
            assert_eq!((status, body), (row.status, row.body), "{case}");
            assert_eq!(headers.len(), 1, "{case}");
            assert_eq!(headers[0].0, "content-type", "{case}");
            if let Some(content_type) = row.content_type {
                assert_eq!(headers[0].1, content_type, "{case}");
            }
        }
        let recorded = recorded::mcp_data();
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

    #[test]
    fn response_headers_hold_what_a_page_reads() {
        use crate::native_services::tests::{Answer, Server};
        let server = Server::start(|_| Answer::Raw([
            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg; name=\"café\"\r\nX-Tag: 한\r\n".as_bytes(),
            b"X-Tag: first\r\nX-Tag: opaque-\xff\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
        ].concat()));
        let (status, headers, body) = answered(&format!("http://127.0.0.1:{}/", server.port), 64).unwrap();
        assert_eq!((status, body), (200, b"ok".to_vec()));
        assert!(headers.contains(&("content-type".to_owned(), "audio/mpeg; name=\"café\"".to_owned())), "{headers:?}");
        let tags: Vec<_> = headers.iter().filter(|(name, _)| name == "x-tag").map(|(_, value)| value.as_str()).collect();
        assert_eq!(tags, ["\u{ed}\u{95}\u{9c}", "first", "opaque-\u{ff}"]);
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
