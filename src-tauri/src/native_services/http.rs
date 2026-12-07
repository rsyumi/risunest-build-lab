//! The client for `Transport::Native` needs. TypeScript sends those requests through the Tauri HTTP plugin's `fetch`
//! (`crates/tauri-plugin-http`), so this client changes a request as that path does: the headers pass through
//! `Headers` (names in lower case and sorted, a repeated name joined with `, `), a caller's `Accept-Encoding` is
//! dropped, a POST or PUT without a body gets `Content-Length: 0`, a `Range` asks for `identity`, a missing
//! `User-Agent` becomes the plugin's own, and an empty `Origin` is removed. The client verifies servers with the app's
//! TLS, follows at most ten redirects, uses the system proxy and decodes gzip, as the plugin's does. Header values leave
//! with one byte per character.

use super::{too_large, Stop};
use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use reqwest::{redirect::Policy, Method};
use risunest_ir::provider::HttpMethod;
use risunest_ir::{Budget, Text};
use risunest_network_log::reqwest::RequestBuilderExt;
use risunest_services::exchange::{HttpNeed, HttpResponse, Reply};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// The `User-Agent` the HTTP plugin sends when the caller gives none.
const PLUGIN_USER_AGENT: &str = "tauri-plugin-http/2.8.0";
const MAX_REDIRECTIONS: usize = 10;
/// Silence allowed between response events, as TypeScript allows its streamed native requests.
const IDLE_TIMEOUT: Duration = Duration::from_secs(600);

type Resolve = Arc<dyn Fn(&str) -> String + Send + Sync>;

#[derive(Clone, Default)]
pub(crate) struct NativeHttp {
    resolve: Option<Resolve>,
}

impl NativeHttp {
    /// A client that sends each request to the URL `resolve` gives for it.
    #[cfg(test)]
    pub(crate) fn resolving(resolve: impl Fn(&str) -> String + Send + Sync + 'static) -> Self {
        Self { resolve: Some(Arc::new(resolve)) }
    }

    /// Sends the request, answering with the response, `Reply::Failed` with the error text the plugin gives, or
    /// `Reply::Cancelled` once the session is stopped.
    pub(crate) async fn send(&self, need: HttpNeed, stop: &Stop, budget: &Budget) -> Result<Reply, risunest_ir::Error> {
        let exchanged = tokio::select! {
            biased;
            () = stop.stopped() => return Ok(Reply::Cancelled),
            exchanged = self.exchange(need) => exchanged,
        };
        Ok(match exchanged {
            Ok(response) => Reply::Http(response),
            Err(error) => Reply::Failed { error: Text::from_str(&error, budget)? },
        })
    }

    async fn exchange(&self, need: HttpNeed) -> Result<HttpResponse, String> {
        let HttpNeed { request, max_response_bytes, .. } = need;
        let method = match request.method {
            HttpMethod::Get => Method::GET,
            HttpMethod::Post => Method::POST,
            HttpMethod::Put => Method::PUT,
            HttpMethod::Patch => Method::PATCH,
            HttpMethod::Delete => Method::DELETE,
        };
        let has_body = method != Method::GET && !request.body.is_empty();
        let headers = request_headers(&request.headers, &method, has_body)?;
        let client = crate::platform_tls::client_builder()
            .redirect(Policy::limited(MAX_REDIRECTIONS))
            .read_timeout(IDLE_TIMEOUT)
            .build()
            .map_err(|error| error.to_string())?;
        let url = match &self.resolve {
            Some(resolve) => resolve(&request.url),
            None => request.url,
        };
        let mut builder = client.request(method, url.as_str()).headers(headers);
        if has_body {
            builder = builder.body(request.body);
        }
        let mut response = builder.send_logged("native-services").await.map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        let headers = response.headers().iter()
            .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().iter().map(|&byte| char::from(byte)).collect()))
            .collect();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
            if (body.len() as u64).saturating_add(chunk.len() as u64) > max_response_bytes {
                return Err(too_large(max_response_bytes));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(HttpResponse { status, headers, body })
    }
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
