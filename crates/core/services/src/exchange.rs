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
use risunest_ir::Value;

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
    pub read_body: ReadBody,
    /// The silence TypeScript allows before it aborts the request, from sending it to the response head and between
    /// body chunks: [`FETCH_NATIVE_IDLE_TIMEOUT_MS`] where TS sends it with `fetchNative`, `None` where TS sets no time
    /// rule (`globalFetch`, the WebView's `fetch`).
    pub idle_timeout_ms: Option<u64>,
}

/// The inactivity window `fetchNative` gives a request on Tauri.
pub const FETCH_NATIVE_IDLE_TIMEOUT_MS: u64 = 600_000;

/// The responses whose body a machine reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReadBody {
    Always,
    /// Only a response with a status from 200 to 299. The host answers any other response with an empty body and
    /// leaves its body unread, as TypeScript cancels it.
    WhenOk,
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
    /// The first image of a zip archive, as `processZip` takes it from `fflate.unzip(archive)`. The end of central
    /// directory record is the first signature found scanning back from 22 bytes before the end, at most 65,558 bytes
    /// from the end, with its zip64 record when the zip64 locator precedes it; an archive without entries has no image. Every entry the central directory lists is
    /// read in central directory order, stored (method 0) as its bytes and deflated (method 8) inflated; any other
    /// method, a missing record or an inflate error in any entry fails the whole archive. A name is Latin-1, or UTF-8
    /// when bit 11 of the entry's flags is set, decoded as `TextDecoder` decodes (a leading byte order mark dropped,
    /// invalid sequences replaced). The answer is the first entry in that order whose name ends in `.jpg`, `.jpeg` or
    /// `.png` in any ASCII case; a name that decodes the same as an earlier one keeps the earlier position and takes
    /// the bytes of the later entry, as the object `fflate` fills does. `fflate` checks no CRC and cuts an inflated
    /// entry at its declared uncompressed size. It inflates an entry declared at 512 KiB or more that compresses to at
    /// most 80 % of that in a worker and adds it when the worker ends, after the other entries. Answer with [`Reply::ArchiveImage`], `None` when no name matches (TypeScript then throws `No
    /// image found in ZIP file`), or with [`Reply::Failed`] holding what the reader threw; that text is the host's
    /// own. An entry that inflates beyond `max_entry_bytes` fails the need.
    ArchiveImage { archive: Vec<u8>, max_entry_bytes: u64 },
    /// The reference image `generateAIImage` draws on a canvas: decode `image` whatever its format (the WebView
    /// sniffs the bytes of the `data:image/png` URL TypeScript builds), oriented as the WebView orients it, fill a
    /// square of `side` pixels with black, draw the image at the [`letterbox`] placement for its width and height, and
    /// answer with [`Reply::Png`] holding the square as PNG, or with [`Reply::Failed`] when the image does not decode.
    /// Pixels and encoder bytes may differ from the WebView's canvas.
    Letterbox { image: Vec<u8>, side: u32 },
    /// `alertInput(message)`: show the page's text prompt and answer with [`Reply::Answer`] holding the text it resolves
    /// with.
    Prompt { message: &'static str },
    /// The root setting of the database (`getDatabase()[setting.key()]`) as it stands: answer with [`Reply::Setting`],
    /// [`Value::Undefined`] where the root has none.
    ReadSetting(Setting),
    /// Assign `value` to the root setting, as TypeScript assigns it on `getDatabase()`, and answer with
    /// [`Reply::Written`].
    WriteSetting { setting: Setting, value: Text },
    /// `getChatVar(key)` for the selected chat: the chat's script state value `$key` as its string, else the
    /// character's default variable `key`, else the template's, else `null`; `null` too when no character is selected.
    /// Answer with [`Reply::ChatVariable`].
    ReadChatVariable { key: &'static str },
    /// `setSelectedChatVariable(key, value)`: set the selected chat's variable `key`, through the active conversation
    /// session when it owns the chat, and answer with [`Reply::Written`].
    WriteChatVariable { key: &'static str, value: Text },
    /// `new HypaProcesser().getEmbeds(input, purpose)`: embed `input` with the model and settings the database root
    /// selects (`hypaModel`, `hypaCustomSettings`, the OpenAI key), a request body carrying [`EmbedInput::One`] as a
    /// string and [`EmbedInput::Batch`] as an array of strings. Answer with [`Reply::Embedded`], or with
    /// [`Reply::EmbedFailed`] for what `getEmbeds` threw.
    Embed { purpose: EmbedPurpose, input: EmbedInput },
}

/// Where a [`Need::Letterbox`] image goes on its square, in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// The placement TypeScript computes for an image of `width` by `height` pixels (each at least one) on a square of
/// `side` pixels: scaled by `min(side / width, side / height)`, each scaled dimension floored, and centered, so an
/// offset may be a half pixel.
pub fn letterbox(width: u32, height: u32, side: u32) -> Placement {
    let (width, height, side) = (f64::from(width), f64::from(height), f64::from(side));
    let scale = (side / width).min(side / height);
    let (width, height) = ((width * scale).floor(), (height * scale).floor());
    Placement { x: (side - width) / 2.0, y: (side - height) / 2.0, width, height }
}

/// A completed response, whatever its status.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    /// Names and values in response order. Native HTTP decodes UTF-8, preserving opaque MCP session IDs
    /// and values that are not UTF-8 as one character per byte.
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
    /// On a [`Transport::Native`] request it is a transport failure of the native plugin, which TypeScript receives as a
    /// thrown string rather than an `Error`: `error` is that string, and where TypeScript alerts it, it is alerted whole.
    /// For the other needs that can fail, `String(error)` of what the TypeScript operation threw, or the host's own
    /// diagnostic where the need says so.
    Failed { error: Text },
    Waited,
    SelectedText(Option<Text>),
    Asset(Vec<u8>),
    Stored(AssetRef),
    Host(HostReply),
    /// The bytes of the archive's first image entry, `None` when it has none.
    ArchiveImage(Option<Vec<u8>>),
    /// A PNG image.
    Png(Vec<u8>),
    /// The host abandoned the need.
    Cancelled,
    /// The text a [`Need::Prompt`] resolved with.
    Answer(Text),
    /// The value of a [`Need::ReadSetting`].
    Setting(Value),
    /// A [`Need::WriteSetting`] or [`Need::WriteChatVariable`] is done.
    Written,
    /// What `getChatVar` gave for a [`Need::ReadChatVariable`].
    ChatVariable(Text),
    /// The vectors of a [`Need::Embed`], one per input string.
    Embedded(Vec<Vec<f64>>),
    /// `getEmbeds` threw: `Some` with the `message` of an `Error`, `None` for anything that is no `Error`, such as the
    /// JSON text of a failed response.
    EmbedFailed(Option<Text>),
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
    ///
    /// One budget spans a call. A host starts a new interval ([`Budget::restart_interval`]) before every resume that
    /// delivers an external event (a reply, a timer), so the work and JSON value counters bound one event. Whatever a
    /// machine keeps from one event to the next is charged as owned bytes, because the value count no longer covers it.
    fn resume(&mut self, context: &mut Self::Context, reply: Reply, budget: &Budget) -> Result<Step<Self::Output>, ServiceError>;
}

/// A root setting of the database that a machine reads or writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Setting {
    GoogleSearchApiKey,
    GoogleSearchEngineId,
}

impl Setting {
    /// Its key on the database root.
    pub fn key(self) -> &'static str {
        match self {
            Self::GoogleSearchApiKey => "risunestGoogleSearchApiKey",
            Self::GoogleSearchEngineId => "risunestGoogleSearchEngineId",
        }
    }
}

/// The `inputType` of `getEmbeds`: `document` for the texts searched through, `query` for the text searched with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EmbedPurpose {
    Document,
    Query,
}

/// The input of a [`Need::Embed`].
#[derive(Debug)]
pub enum EmbedInput {
    /// One string, which gives one vector.
    One(Text),
    /// An array of strings, which gives one vector per string in order.
    Batch(Vec<Text>),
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
