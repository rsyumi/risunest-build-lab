//! The exchange between a service machine and its host.
//!
//! A machine performs no I/O. [`Machine::start`] and every [`Machine::resume`] return a [`Step`]: either one [`Need`]
//! the host must answer before the machine can go on, or the result. The host answers each need with exactly one
//! [`Reply`] through `resume`, so a machine has at most one need outstanding. A need carries everything the host needs
//! to serve it, and a reply carries everything the machine reads back; nothing else passes between them. Where
//! TypeScript runs requests concurrently, the owner runs several machines over one family context.
//!
//! Cancellation is the host's: it sets the cancel flag of the [`Budget`] it passes, or answers an outstanding need with
//! [`Reply::Cancelled`]. A machine checks the budget on every call and ends with [`ServiceError::Cancelled`].
//!
//! State a family keeps between calls, as the TypeScript module keeps it in module variables (a session cache, the
//! last client that answered), lives in the machine's [`Machine::Context`], which the owner keeps and passes to every
//! call of every machine of that family. A family that reads the time or draws random numbers takes the `ir`
//! [`Clock`](risunest_ir::clock::Clock) and [`Rng`](risunest_ir::rng::Rng) traits in that context, with the tape for
//! oracles; there is no need for either, and [`Need::Wait`] stands only for `setTimeout`. A family that uses another
//! family embeds that family's machine and context and forwards its needs and replies unchanged.
//!
//! HTTP travels only as [`Need::Http`], never inside [`Need::Host`].

use risunest_ir::chat::AssetRef;
use risunest_ir::provider::HttpRequestSpec;
use risunest_ir::stage::{HostReply, HostRequest};
use risunest_ir::{Budget, Error, Text};

/// The client that sends a request. TypeScript sends some requests with the WebView's `fetch` and others with the
/// native HTTP client, and a server can answer the two differently, so the machine names the one TS uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Transport {
    /// The WebView's own `fetch` performs the request, as it does today; the host hands the need to the WebView and
    /// never sends it natively.
    WebView,
    /// The native HTTP client (the Tauri HTTP plugin).
    Native,
}

/// One HTTP request. The URL is the string TS passes to `fetch`: where TS passes `new URL(url)`, it is that URL's
/// `href`. The host follows redirects as `fetch` does, applies its own default timeout, and sends each character of a
/// header value as one byte, as `fetch` does; a machine never puts a character above U+00FF in a header value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpNeed {
    pub request: HttpRequestSpec,
    pub transport: Transport,
    /// The largest response body the machine accepts. The host answers a longer body with [`Reply::Failed`].
    pub max_response_bytes: u64,
}

/// What a machine asks of its host.
#[derive(Debug)]
#[non_exhaustive]
pub enum Need {
    /// Send a request and answer with [`Reply::Http`] for any completed response, or [`Reply::Failed`].
    Http(HttpNeed),
    /// Wait `ms` milliseconds, as `setTimeout` would, and answer with [`Reply::Waited`].
    Wait { ms: f64 },
    /// `new DOMParser().parseFromString(html, 'text/html').querySelector(selector)?.textContent?.trim()` in the
    /// WebView: answer with [`Reply::SelectedText`], `None` where the expression is `undefined`.
    SelectText { html: Text, selector: &'static str },
    /// The bytes of a stored asset: answer with [`Reply::Asset`]. A stored asset that cannot be read is answered with
    /// [`Reply::Failed`], `error` being `String(error)` of what the read threw.
    ReadAsset(AssetRef),
    /// Store `bytes` as a new asset of type `mime`: answer with [`Reply::Stored`].
    StoreAsset { bytes: Vec<u8>, mime: Text },
    /// A callback of the shared host protocol, such as a plugin hook or a model request: answer with [`Reply::Host`].
    Host(HostRequest),
}

/// A completed response, whatever its status.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    /// Names and values in the order the response carried them, each byte of a value as one character, as `fetch`
    /// gives them.
    pub headers: Vec<(String, String)>,
    /// The body after content decoding.
    pub body: Vec<u8>,
}

fn is_http_whitespace(character: char) -> bool { matches!(character, '\t' | '\n' | '\r' | ' ') }

impl HttpResponse {
    /// `response.headers.get(name)`: the values of every header named `name` in any ASCII case, without leading and
    /// trailing HTTP whitespace, joined with `, ` in order; `None` when there is none.
    pub fn header(&self, name: &str) -> Option<String> {
        let mut joined: Option<String> = None;
        for (_, value) in self.headers.iter().filter(|(candidate, _)| candidate.eq_ignore_ascii_case(name)) {
            let value = value.trim_matches(is_http_whitespace);
            match joined.as_mut() {
                Some(joined) => { joined.push_str(", "); joined.push_str(value); }
                None => joined = Some(value.to_owned()),
            }
        }
        joined
    }
}

impl std::fmt::Debug for HttpResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const HIDDEN: &str = "<redacted>";
        let headers: Vec<(&str, &str)> = self.headers.iter().map(|(name, _)| (name.as_str(), HIDDEN)).collect();
        formatter.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("headers", &headers)
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

/// The host's answer to the outstanding [`Need`].
#[derive(Debug)]
#[non_exhaustive]
pub enum Reply {
    Http(HttpResponse),
    /// The request did not complete. `error` is `String(error)` of what `fetch` threw, such as `TypeError: fetch failed`.
    Failed { error: Text },
    Waited,
    SelectedText(Option<Text>),
    Asset(Vec<u8>),
    Stored(AssetRef),
    Host(HostReply),
    /// The host abandoned the need.
    Cancelled,
}

/// What the owner does next.
#[derive(Debug)]
#[must_use]
pub enum Step<T> {
    Need(Need),
    Done(T),
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServiceError {
    /// An input or setting the machine does not run yet, named `<family>-<form>`. The host runs the TypeScript path
    /// instead, which sends every request again, so a machine declines only before its first need.
    Unsupported(&'static str),
    Cancelled,
    /// A budget limit.
    Limit(Error),
    /// A call the machine is not for, a reply that does not answer the outstanding need, or a call out of order.
    Protocol(&'static str),
}

impl From<Error> for ServiceError {
    fn from(value: Error) -> Self {
        match value { Error::Cancelled => Self::Cancelled, other => Self::Limit(other) }
    }
}

/// A unit of service work from its first need to its result.
pub trait Machine {
    /// The family state kept between calls.
    type Context;
    type Output;
    /// The first step. Called once.
    fn start(&mut self, context: &mut Self::Context, budget: &Budget) -> Result<Step<Self::Output>, ServiceError>;
    /// The reply to the need the last step returned.
    fn resume(&mut self, context: &mut Self::Context, reply: Reply, budget: &Budget) -> Result<Step<Self::Output>, ServiceError>;
}

#[cfg(test)]
mod tests {
    use super::HttpResponse;

    // What `new Headers(pairs).get(name)` returns in Node 24.12.0.
    #[test]
    fn header_follows_headers_get() {
        let cases: &[(&[(&str, &str)], &str, Option<&str>)] = &[
            (&[("Content-Type", "text/html")], "content-type", Some("text/html")),
            (&[("Content-Type", "text/html")], "CONTENT-TYPE", Some("text/html")),
            (&[("X-A", "1"), ("x-a", "2"), ("X-B", "3"), ("X-A", "4")], "x-a", Some("1, 2, 4")),
            (&[("X-A", "1")], "x-b", None),
            (&[("X-Pad", " \t v \r\n")], "x-pad", Some("v")),
            (&[("X-E", ""), ("x-e", "b")], "x-e", Some(", b")),
            (&[("X-E", "")], "x-e", Some("")),
            (&[("Set-Cookie", "a=1"), ("set-cookie", "b=2")], "set-cookie", Some("a=1, b=2")),
            (&[("X-L", "caf\u{e9}")], "x-l", Some("caf\u{e9}")),
            (&[("X-C", "a, b"), ("x-c", "c")], "x-c", Some("a, b, c")),
        ];
        for (pairs, name, expected) in cases {
            let response = HttpResponse {
                status: 200,
                headers: pairs.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect(),
                body: Vec::new(),
            };
            assert_eq!(response.header(name).as_deref(), *expected, "{pairs:?} {name}");
        }
    }

    #[test]
    fn debug_hides_values_and_body() {
        let response = HttpResponse { status: 200, headers: vec![("Set-Cookie".to_owned(), "secret".to_owned())], body: b"secret".to_vec() };
        let shown = format!("{response:?}");
        assert!(shown.contains("Set-Cookie") && shown.contains("body_bytes: 6") && !shown.contains("secret"), "{shown}");
    }
}
