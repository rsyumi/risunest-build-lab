//! A request ready for transport and the way its URL, headers and body reach `fetch`.

use super::js::{self, J};
use super::BuildError;
use risunest_ir::provider::{HttpMethod, HttpRequestSpec, ResponseKind};
use risunest_ir::{Budget, Text};
use risunest_url::{FetchTarget, Url};

/// Why the app's `fetch` refuses a request URL before any network access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchError {
    /// `new URL` throws, a relative URL included.
    InvalidUrl,
    /// `new Request` throws for a URL with credentials.
    Credentials,
    /// The HTTP plugin refuses a scheme that is neither HTTP nor `data:`.
    Scheme,
}

impl FetchError {
    /// The message of the `TypeError` `fetch` throws. Engines word it differently, so the text is not compared.
    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidUrl => "Invalid URL",
            Self::Credentials => "URL includes credentials",
            Self::Scheme => "Unsupported URL scheme",
        }
    }

    /// `String(error)`, which a failed `globalFetch` result carries as its data.
    pub fn error_text(self) -> &'static str {
        match self {
            Self::InvalidUrl => "TypeError: Invalid URL",
            Self::Credentials => "TypeError: URL includes credentials",
            Self::Scheme => "TypeError: Unsupported URL scheme",
        }
    }
}

/// A request ready for transport, with the state a tool-call follow-up request continues from.
///
/// `spec.url` is the URL `fetch` sends, `new Request(url).url`. `raw_url` is the URL as built, which the preview shows.
/// When `fetch_error` is set, `fetch` throws before any network access and `spec.url` is the URL as built.
/// `Debug` exposes request metadata and the fixed JSON media type. It hides URLs, bodies and other header values.
pub struct BuiltRequest {
    pub spec: HttpRequestSpec,
    pub raw_url: String,
    pub fetch_error: Option<FetchError>,
    pub(crate) body: J,
    pub(crate) headers: J,
}

impl std::fmt::Debug for BuiltRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = formatter.debug_struct("BuiltRequest");
        debug.field("spec", &self.spec);
        if let Some(error) = self.fetch_error { debug.field("fetch_error", &error); }
        if self.spec.headers.iter().any(|(name, value)| name.eq_ignore_ascii_case("content-type") && value == "application/json") {
            debug.field("content_type", &"application/json");
        }
        debug.finish_non_exhaustive()
    }
}

impl BuiltRequest {
    /// The request alone, for a send that no other follows. The parsed body, which holds the files again, ends here.
    pub fn into_spec(self) -> HttpRequestSpec { self.spec }

    /// The `previewBody` result: `JSON.stringify({ url, body, headers })` with the headers in the order TS built them.
    pub fn preview(&self, budget: &Budget) -> Result<Text, BuildError> {
        let mut object = js::new_object();
        js::set_str(&mut object, "url", J::Str(Text::from_str(&self.raw_url, budget)?), budget)?;
        js::set_str(&mut object, "body", js::clone_j(&self.body, budget)?, budget)?;
        js::set_str(&mut object, "headers", js::clone_j(&self.headers, budget)?, budget)?;
        let bytes = super::wire::stringify(&object, budget)?.ok_or(BuildError::Unsupported("undefined-body"))?;
        Ok(js::text(std::str::from_utf8(&bytes).map_err(|_| BuildError::Unsupported("preview-utf8"))?, budget)?)
    }
}

pub(crate) fn utf8(value: &Text) -> Result<String, BuildError> {
    value.as_unicode().map(str::to_owned).ok_or(BuildError::Unsupported("isolated-surrogate-in-header-or-url"))
}

/// The USV string the URL API reads a text as: each isolated surrogate becomes U+FFFD.
pub(crate) fn url_text(value: &Text) -> String {
    match value.as_unicode() {
        Some(plain) => plain.to_owned(),
        None => char::decode_utf16(value.units()).map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER)).collect(),
    }
}

/// The URL `fetch` sends for `url`, `new Request(url).url`, or why it throws first. A `data:` URL is sent: the
/// transport answers it with its decoded body.
pub(crate) fn wire_url(url: &str, budget: &Budget) -> Result<Result<String, FetchError>, BuildError> {
    let Ok(parsed) = Url::parse_in(url, None, budget)? else { return Ok(Err(FetchError::InvalidUrl)) };
    if parsed.has_credentials() { return Ok(Err(FetchError::Credentials)); }
    if parsed.fetch_target() == FetchTarget::Refused { return Ok(Err(FetchError::Scheme)); }
    Ok(Ok(parsed.href().to_owned()))
}

/// The request spec and fetch error for a request built for `url`.
pub(crate) fn wire_spec(url: &str, headers: Vec<(String, String)>, body: Vec<u8>, response: ResponseKind, budget: &Budget)
    -> Result<(HttpRequestSpec, Option<FetchError>), BuildError> {
    let (wire, fetch_error) = match wire_url(url, budget)? { Ok(href) => (href, None), Err(error) => (url.to_owned(), Some(error)) };
    Ok((HttpRequestSpec { method: HttpMethod::Post, url: wire, headers, body, response }, fetch_error))
}

/// The headers `fetch` receives: `globalFetch` merges `{ 'Content-Type': 'application/json', ...headers }` for a
/// buffered response, so `Content-Type` comes first; the streaming path sends the headers as built.
pub(crate) fn wire_headers(headers: &J, kind: ResponseKind) -> Result<Vec<(String, String)>, BuildError> {
    let J::Obj(entries) = headers else { return Ok(Vec::new()) };
    let mut output: Vec<(String, String)> = Vec::new();
    for (key, value) in entries {
        let J::Str(value) = value else { continue };
        output.push((utf8(key)?, utf8(value)?));
    }
    if kind == ResponseKind::Buffered {
        match output.iter().position(|(name, _)| name == "Content-Type") {
            Some(at) => { let entry = output.remove(at); output.insert(0, entry); }
            None => output.insert(0, ("Content-Type".to_owned(), "application/json".to_owned())),
        }
    }
    Ok(output)
}

pub(crate) fn finish(url: String, body: J, headers_object: &J, stream: bool, budget: &Budget) -> Result<BuiltRequest, BuildError> {
    let kind = if stream { ResponseKind::Sse } else { ResponseKind::Buffered };
    let bytes = super::wire::stringify(&body, budget)?.ok_or(BuildError::Unsupported("undefined-body"))?;
    let headers = wire_headers(headers_object, kind)?;
    let (spec, fetch_error) = wire_spec(&url, headers, bytes, kind, budget)?;
    Ok(BuiltRequest { spec, raw_url: url, fetch_error, body, headers: js::clone_j(headers_object, budget)? })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::js::tests::budget;

    #[test]
    fn fetch_sends_the_parsed_url_and_rejects_what_new_request_rejects() {
        let b = budget();
        let wire = |url: &str| wire_url(url, &b).unwrap();
        // `new URL` reads a lone surrogate as U+FFFD.
        let lone = Text::from_units(&"https://proxy.example.test/a".encode_utf16().chain([0xD800]).collect::<Vec<_>>(), &b).unwrap();
        assert_eq!(wire(&url_text(&lone)), Ok("https://proxy.example.test/a%EF%BF%BD".to_owned()));
        assert_eq!(wire("DATA:text/plain,ab"), Ok("data:text/plain,ab".to_owned()));
        assert_eq!(wire("https://@proxy.example.test"), Ok("https://proxy.example.test/".to_owned()));
        assert_eq!(wire("https://user@proxy.example.test/"), Err(FetchError::Credentials));
        assert_eq!(wire("ftp://proxy.example.test/"), Err(FetchError::Scheme));
        assert_eq!(wire("/v1/chat/completions"), Err(FetchError::InvalidUrl));
    }
}
