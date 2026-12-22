use crate::exchange::{HttpNeed, Need, ReadBody, Transport};
use crate::js::{lossy, utf16, Units};
use risunest_ir::provider::{HttpMethod, HttpRequestSpec, ResponseKind};
use risunest_ir::{Budget, Error};
use risunest_url::{FetchTarget, Url};

/// A header value as `fetch` takes it: leading and trailing HTTP whitespace removed. `None` is the `TypeError` `fetch`
/// throws for a value that is not a byte string or holds NUL, CR or LF. A character from U+0080 to U+00FF stays, and the
/// host sends it as that byte.
pub(crate) fn header_value(value: &[u16]) -> Option<String> {
    let space = |unit: &u16| matches!(unit, 0x09 | 0x0a | 0x0d | 0x20);
    let start = value.iter().position(|unit| !space(unit)).unwrap_or(value.len());
    let end = value.iter().rposition(|unit| !space(unit)).map_or(start, |index| index + 1);
    let value = &value[start..end];
    if value.iter().any(|&unit| unit > 0xff || matches!(unit, 0x00 | 0x0a | 0x0d)) { return None; }
    Some(lossy(value))
}

/// The URL of a `globalFetch` call as the request goes out.
pub(crate) enum FetchUrl {
    /// The serialized URL: `http:` and `https:` are fetched, and a `data:` URL is answered with its decoded body.
    Send(String),
    /// The `TypeError` `new URL` throws for a URL that does not parse, or `new Request` for one with credentials, which
    /// `globalFetch` returns as its failed result.
    Failed(&'static str),
    /// A scheme the platform `fetch` refuses once the headers are read, which also ends as the failed result.
    Refused,
}

/// `new URL(url)` and the checks `new Request(url)` makes of it, for the services that call `globalFetch`. A relative
/// URL does not parse: nothing resolves it against a page.
pub(crate) fn fetch_url(url: &str, budget: &Budget) -> Result<FetchUrl, Error> {
    let Ok(url) = Url::parse_in(url, None, budget)? else { return Ok(FetchUrl::Failed("TypeError: Invalid URL")) };
    if url.has_credentials() { return Ok(FetchUrl::Failed("TypeError: URL includes credentials")); }
    Ok(match url.fetch_target() {
        FetchTarget::Http | FetchTarget::Data => FetchUrl::Send(url.href().to_owned()),
        FetchTarget::Refused => FetchUrl::Refused,
    })
}

/// A request `globalFetch` sends, or the text it returns as `data` for a request it fails before sending.
pub(crate) enum Fetch {
    Need(Need),
    Failed(Units),
}

/// `globalFetch(url, { method, headers, body })` in the app: `new URL` checks the URL, `Content-Type:
/// application/json` comes first and a header of the same name replaces it, and a URL with credentials, a header value
/// `fetch` refuses or a scheme it does not fetch fails before sending.
pub(crate) fn global_fetch(url: &str, method: HttpMethod, headers: &[(&str, Units)], body: impl FnOnce() -> Vec<u8>, transport: Transport, max_response_bytes: u64, budget: &Budget) -> Result<Fetch, Error> {
    let url = match fetch_url(url, budget)? {
        FetchUrl::Failed(error) => return Ok(Fetch::Failed(utf16(error))),
        FetchUrl::Refused => None,
        FetchUrl::Send(url) => Some(url),
    };
    let mut wire: Vec<(String, String)> = vec![("Content-Type".to_owned(), "application/json".to_owned())];
    for (name, value) in headers {
        let Some(value) = header_value(value) else { return Ok(Fetch::Failed(utf16("TypeError: Invalid header value"))) };
        match wire.iter_mut().find(|(existing, _)| existing == name) {
            Some(entry) => entry.1 = value,
            None => wire.push(((*name).to_owned(), value)),
        }
    }
    let Some(url) = url else { return Ok(Fetch::Failed(utf16("TypeError: Unsupported URL scheme"))) };
    let request = HttpRequestSpec { method, url, headers: wire, body: body(), response: ResponseKind::Buffered };
    Ok(Fetch::Need(Need::Http(HttpNeed { request, transport, max_response_bytes, read_body: ReadBody::Always, idle_timeout_ms: None })))
}
