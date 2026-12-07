//! Text translation through Google (`translate_a/single` and the experimental page), DeepL and DeepLX: `translate`,
//! `runTranslator` and the non-LLM branches of `translateMain` (`src/ts/translator/translator.ts`), as one
//! [`Translation`] machine per call over a [`Session`] that holds what the TS module keeps between calls.
//!
//! A text is split into lines; lines that start an image, raw, video or closed audio tag, and empty lines, pass through
//! unchanged, and the lines between them are joined without a separator and translated as one chunk. A chunk whose
//! service answers with an `ERR::` text ends the call: with [`ErrorMode::Throw`] it throws that text, otherwise it
//! returns the original text with the message to alert. Translations of the live chat are kept in the session cache in
//! both directions. The experimental page is parsed by the WebView ([`Need::SelectText`]).
//!
//! The LLM translator is declined (`translation-llm`) where TS would call it. Bergamot stays in the WebView: a call with
//! that translator type is a protocol error (`translation-bergamot`). DeepLX never waits: the throttle TS has for it only
//! waits after a wait was set, and nothing sets one.

mod cache;
#[cfg(test)]
mod replay;

pub use cache::{ByteBudgetCache, TranslationCache};

use crate::exchange::{HttpNeed, HttpResponse, Machine, Need, ReadBody, Reply, ServiceError, Step, Transport, FETCH_NATIVE_IDLE_TIMEOUT_MS};
use crate::js::{self, encode_uri_component, json_string, lossy, read, response_json, starts_with, thrown, to_string, to_upper_case, trim, utf16, Fault, Held, Js, Units};
use risunest_ir::provider::{HttpMethod, HttpRequestSpec, ResponseKind};
use risunest_ir::{Budget, Error, Text, Value};
use risunest_url::{FetchTarget, Url};

/// The largest reply body a translation request accepts.
const MAX_RESPONSE_BYTES: u64 = 16 << 20;

/// The database fields a translation reads.
pub struct Settings {
    /// `translatorType`: `deepl`, `deeplX`, `llm` and `bergamot` name their services, and every other value is Google.
    pub translator_type: Text,
    /// `translator`, the language the user reads.
    pub translator: Text,
    /// `translatorInputLanguage`, the source language Google is told.
    pub input_language: Text,
    /// `aiModel`: a `novellist` model writes Japanese, which becomes the other language.
    pub ai_model: Text,
    /// `usePlainFetch`: DeepL and the experimental page go through the WebView's `fetch`.
    pub use_plain_fetch: bool,
    /// `deeplOptions.key` and `deeplOptions.freeApi`.
    pub deepl_key: Text,
    pub deepl_free_api: bool,
    /// `deeplXOptions.url`, `None` when it is missing, and `deeplXOptions.token`.
    pub deeplx_url: Option<Text>,
    pub deeplx_token: Text,
    /// `useExperimentalGoogleTranslator`.
    pub experimental_google: bool,
    /// `navigator.userAgent`, which the experimental page request sends.
    pub user_agent: Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorMode { Alert, Throw }

pub enum Entry {
    /// `translate(text, reverse)`: between the user's language and English, or Japanese for a `novellist` model.
    Translate,
    /// `runTranslator(text, reverse, from, target)`.
    RunTranslator { from: Text, target: Text },
}

pub struct Call {
    pub entry: Entry,
    pub text: Text,
    /// Toward the model's language when `true`.
    pub reverse: bool,
    /// Whether the text is the live chat's (no capture context, or a live row): only then is the session cache read and
    /// written.
    pub live: bool,
    pub error_mode: ErrorMode,
}

#[derive(Debug)]
pub enum Outcome {
    /// The call returned `text`. `alert` is the message `alertError` received, in which case `text` is the original text.
    Returned { text: Text, alert: Option<Text> },
    /// The call threw: `String(error)`.
    Threw(Text),
}

/// What the TS module keeps between calls: the session cache and the Google client that answered last.
pub struct Session {
    cache: Box<dyn TranslationCache + Send>,
    google_client: usize,
}

impl Session {
    pub fn new(cache: Box<dyn TranslationCache + Send>) -> Self { Self { cache, google_client: 0 } }
}

struct Db {
    translator_type: Units,
    input_language: Units,
    use_plain_fetch: bool,
    deepl_key: Units,
    deepl_free_api: bool,
    deeplx_url: Option<Units>,
    deeplx_token: Units,
    experimental_google: bool,
    user_agent: Units,
}

/// Google refuses some client names in some regions while it answers others.
const GOOGLE_CLIENTS: [&str; 3] = ["dict-chrome-ex", "at", "gtx"];

struct Google {
    text: Units,
    body: Vec<u8>,
    /// The remembered client when this chunk began.
    first: usize,
    attempt: usize,
    leg: Transport,
    /// The last response, kept when a later request fails.
    held: Option<HttpResponse>,
    /// `String(error)` of the last failed request.
    error: Option<Units>,
}

impl Google {
    fn client(&self) -> usize { (self.first + self.attempt) % GOOGLE_CLIENTS.len() }
}

enum Waiting {
    Nothing,
    Page { text: Units },
    Select { text: Units },
    Google(Google),
    Deepl,
    DeeplX,
    Finished,
}

/// What `translateMain` reached.
enum Main {
    Need(Need),
    Done(Units),
}

enum Flow {
    Need(Need),
    Returned(Units, Option<Units>),
}

/// A request `globalFetch` sends, or the failure it returns before sending anything.
enum Fetch {
    Need(Need),
    Failed(Units),
}

/// One `translate` or `runTranslator` call.
pub struct Translation {
    db: Db,
    text: Units,
    reverse: bool,
    live: bool,
    reads_cache: bool,
    mode: ErrorMode,
    from: Units,
    target: Units,
    /// `arg.from` and `arg.to`, the languages a service is asked to translate between.
    source: Units,
    destination: Units,
    chunks: Vec<(Units, bool)>,
    next: usize,
    results: Vec<Units>,
    waiting: Waiting,
    held: Held,
}

/// `text.split('\n')` gathered into chunks: translatable runs of lines joined without a separator, and the lines kept as
/// they are.
fn chunks(text: &[u16]) -> Vec<(Units, bool)> {
    let mut chunks: Vec<(Units, bool)> = vec![(Vec::new(), true)];
    for line in text.split(|&unit| unit == 0x0a) {
        let kept = starts_with(line, "{{img") || starts_with(line, "{{raw") || starts_with(line, "{{video")
            || (starts_with(line, "{{audio") && line.ends_with(&utf16("}}"))) || line.is_empty();
        if kept {
            chunks.push((line.to_vec(), false));
            chunks.push((Vec::new(), true));
        } else if let Some(last) = chunks.last_mut() {
            last.0.extend_from_slice(line);
        }
    }
    chunks
}

/// `String.prototype.replace` with `/\* ([^*]+)\*/g` and then `/\*([^*]+) \*/g`, both to `'*$1*'`.
fn tidy_emphasis(value: &[u16]) -> Units {
    const STAR: u16 = 0x2a;
    const SPACE: u16 = 0x20;
    let run_end = |value: &[u16], start: usize| value[start.min(value.len())..].iter().position(|&unit| unit == STAR).map(|offset| start + offset);
    let mut first = Vec::with_capacity(value.len());
    let mut index = 0;
    while index < value.len() {
        if value[index] == STAR && value.get(index + 1) == Some(&SPACE) {
            if let Some(end) = run_end(value, index + 2).filter(|&end| end > index + 2) {
                first.push(STAR);
                first.extend_from_slice(&value[index + 2..end]);
                first.push(STAR);
                index = end + 1;
                continue;
            }
        }
        first.push(value[index]);
        index += 1;
    }
    let mut second = Vec::with_capacity(first.len());
    index = 0;
    while index < first.len() {
        if first[index] == STAR {
            if let Some(end) = run_end(&first, index + 1).filter(|&end| end >= index + 3 && first[end - 1] == SPACE) {
                second.push(STAR);
                second.extend_from_slice(&first[index + 1..end - 1]);
                second.push(STAR);
                index = end + 1;
                continue;
            }
        }
        second.push(first[index]);
        index += 1;
    }
    second
}

/// The value `translateMain` returned, read by `result.startsWith('ERR::')`.
fn returned_text(value: Js<'_>) -> Result<Units, Fault> {
    if let Some(text) = value.string() { return Ok(text); }
    match value {
        Js::Undefined | Js::Value(Value::Undefined) => Err(thrown("TypeError: Cannot read properties of undefined (reading 'startsWith')")),
        Js::Value(Value::Null) => Err(thrown("TypeError: Cannot read properties of null (reading 'startsWith')")),
        _ => Err(thrown("TypeError: result.startsWith is not a function")),
    }
}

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

fn json_text(units: &[u16]) -> Vec<u8> { lossy(units).into_bytes() }

impl Translation {
    pub fn new(settings: &Settings, call: Call, budget: &Budget) -> Result<Self, ServiceError> {
        let mut held = Held::default();
        let db = Db {
            translator_type: held.text(&settings.translator_type, budget)?,
            input_language: held.text(&settings.input_language, budget)?,
            use_plain_fetch: settings.use_plain_fetch,
            deepl_key: held.text(&settings.deepl_key, budget)?,
            deepl_free_api: settings.deepl_free_api,
            deeplx_url: settings.deeplx_url.as_ref().map(|url| held.text(url, budget)).transpose()?,
            deeplx_token: held.text(&settings.deeplx_token, budget)?,
            experimental_google: settings.experimental_google,
            user_agent: held.text(&settings.user_agent, budget)?,
        };
        let (from, target, reads_cache) = match call.entry {
            Entry::Translate => {
                let novellist = starts_with(&js::units(&settings.ai_model), "novellist");
                (held.text(&settings.translator, budget)?, utf16(if novellist { "ja" } else { "en" }), call.live)
            }
            Entry::RunTranslator { from, target } => (held.text(&from, budget)?, held.text(&target, budget)?, false),
        };
        let (source, destination) = if call.reverse { (from.clone(), target.clone()) } else { (target.clone(), from.clone()) };
        held.charge(source.len() + destination.len(), budget)?;
        Ok(Self {
            db, text: held.text(&call.text, budget)?, reverse: call.reverse, live: call.live, reads_cache, mode: call.error_mode, from, target,
            source, destination, chunks: Vec::new(), next: 0, results: Vec::new(), waiting: Waiting::Nothing, held,
        })
    }

    fn begin(&mut self, session: &mut Session, budget: &Budget) -> Result<Flow, Fault> {
        if self.reads_cache {
            if self.text.is_empty() { return Ok(Flow::Returned(Vec::new(), None)); }
            let key = cache::key(&self.db, &self.from, &self.target, self.reverse, &self.text, budget)?;
            if let Some(hit) = session.cache.get(&key) {
                budget.work(hit.len() + 1)?;
                return Ok(Flow::Returned(hit, None));
            }
        }
        self.held.charge(self.text.len(), budget)?;
        self.chunks = chunks(&self.text);
        self.advance(session, budget)
    }

    fn advance(&mut self, session: &mut Session, budget: &Budget) -> Result<Flow, Fault> {
        while self.next < self.chunks.len() {
            let (chunk, translatable) = &self.chunks[self.next];
            budget.work(chunk.len() + 1)?;
            let trimmed = trim(chunk);
            if !translatable || trimmed.is_empty() {
                let kept = self.held.copy(chunk, budget)?;
                self.results.push(kept);
                self.next += 1;
                continue;
            }
            let trimmed = self.held.copy(trimmed, budget)?;
            match self.main(session, trimmed, budget)? {
                Main::Need(need) => return Ok(Flow::Need(need)),
                Main::Done(result) => if let Some(flow) = self.chunk_done(result, budget)? { return Ok(flow); },
            }
        }
        self.finish(session, budget)
    }

    fn chunk_done(&mut self, result: Units, budget: &Budget) -> Result<Option<Flow>, Fault> {
        if starts_with(&result, "ERR::") {
            if self.mode == ErrorMode::Throw {
                let mut message = utf16("Error: ");
                message.extend(result);
                return Err(Fault::Thrown(message));
            }
            return Ok(Some(Flow::Returned(self.text.clone(), Some(result))));
        }
        let kept = self.held.copy(trim(&result), budget)?;
        self.results.push(kept);
        self.next += 1;
        Ok(None)
    }

    fn finish(&mut self, session: &mut Session, budget: &Budget) -> Result<Flow, Fault> {
        let joined = self.results.join(&0x0a);
        budget.work(joined.len() + 1)?;
        let result = trim(&joined).to_vec();
        if self.live {
            let (origin, translated) = if self.reverse { (&result, &self.text) } else { (&self.text, &result) };
            let forward = cache::key(&self.db, &self.from, &self.target, false, origin, budget)?;
            cache::remember(session.cache.as_mut(), forward, translated.clone());
            let backward = cache::key(&self.db, &self.from, &self.target, true, translated, budget)?;
            cache::remember(session.cache.as_mut(), backward, origin.clone());
        }
        Ok(Flow::Returned(result, None))
    }

    fn main(&mut self, session: &mut Session, text: Units, budget: &Budget) -> Result<Main, Fault> {
        match lossy(&self.db.translator_type).as_str() {
            "llm" => Err(ServiceError::Unsupported("translation-llm").into()),
            "deepl" => self.deepl(text, budget),
            "deeplX" => self.deeplx(text, budget),
            _ if self.db.experimental_google => self.page(session, text, budget),
            _ => self.google(session, text, budget),
        }
    }

    /// `globalFetch(url, { method, headers, body })`: the request, or the failure `globalFetch` returns for a URL
    /// `new URL` rejects, a request `new Request` rejects (credentials, a header value) or a scheme `fetch` refuses.
    /// `fetch` itself adds `Content-Type: application/json` first.
    fn global_fetch(&self, url: &[u16], method: HttpMethod, headers: &[(&str, Units)], body: Vec<u8>, transport: Transport, budget: &Budget) -> Result<Fetch, Fault> {
        let url = match fetch_url(&lossy(url), budget)? {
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
        let request = HttpRequestSpec { method, url, headers: wire, body, response: ResponseKind::Buffered };
        Ok(Fetch::Need(Need::Http(HttpNeed { request, transport, max_response_bytes: MAX_RESPONSE_BYTES, read_body: ReadBody::Always, idle_timeout_ms: None })))
    }

    fn page(&mut self, session: &mut Session, text: Units, budget: &Budget) -> Result<Main, Fault> {
        // TS asks inside a `try` that ignores every failure and goes on to `translate_a/single`.
        let Ok(query) = encode_uri_component(&text) else { return self.google(session, text, budget) };
        let url = utf16(&format!("https://translate.google.com/m?tl={}&sl={}&q={query}", lossy(&self.destination), lossy(&self.source)));
        budget.work(url.len() + 1)?;
        let headers = [("User-Agent", self.db.user_agent.clone()), ("Accept", utf16("*/*"))];
        let transport = if self.db.use_plain_fetch { Transport::WebView } else { Transport::Native };
        match self.global_fetch(&url, HttpMethod::Get, &headers, Vec::new(), transport, budget)? {
            Fetch::Need(need) => {
                self.waiting = Waiting::Page { text };
                Ok(Main::Need(need))
            }
            Fetch::Failed(_) => self.google(session, text, budget),
        }
    }

    fn page_replied(&mut self, session: &mut Session, text: Units, reply: Reply, budget: &Budget) -> Result<Main, Fault> {
        match reply {
            Reply::Http(response) if (200..=299).contains(&response.status) => {
                let html = Text::from_str(&js::response_text(&response.body, budget)?, budget)?;
                self.waiting = Waiting::Select { text };
                Ok(Main::Need(Need::SelectText { html, selector: ".result-container" }))
            }
            Reply::Http(_) | Reply::Failed { .. } => self.google(session, text, budget),
            _ => Err(ServiceError::Protocol("translation-reply").into()),
        }
    }

    /// `if(result) return result`: an empty or missing result goes on to `translate_a/single`.
    fn select_replied(&mut self, session: &mut Session, text: Units, reply: Reply, budget: &Budget) -> Result<Main, Fault> {
        match reply {
            Reply::SelectedText(Some(found)) if found.len_units() != 0 => Ok(Main::Done(self.held.text(&found, budget)?)),
            Reply::SelectedText(_) => self.google(session, text, budget),
            _ => Err(ServiceError::Protocol("translation-reply").into()),
        }
    }

    fn google(&mut self, session: &mut Session, text: Units, budget: &Budget) -> Result<Main, Fault> {
        let body = format!("q={}", encode_uri_component(&text)?).into_bytes();
        self.held.charge(body.len(), budget)?;
        let google = Google { text, body, first: session.google_client, attempt: 0, leg: Transport::WebView, held: None, error: None };
        Ok(Main::Need(self.google_send(google)))
    }

    fn google_send(&mut self, google: Google) -> Need {
        let url = format!(
            "https://translate.googleapis.com/translate_a/single?client={}&dt=t&sl={}&tl={}",
            GOOGLE_CLIENTS[google.client()], lossy(&self.db.input_language), lossy(&self.destination),
        );
        let headers = vec![("Content-Type".to_owned(), "application/x-www-form-urlencoded;charset=UTF-8".to_owned())];
        let request = HttpRequestSpec { method: HttpMethod::Post, url, headers, body: google.body.clone(), response: ResponseKind::Buffered };
        let transport = google.leg;
        self.waiting = Waiting::Google(google);
        // TS reads the body only of a response that answered (`f.ok`), and cancels the others.
        let idle_timeout_ms = (transport == Transport::Native).then_some(FETCH_NATIVE_IDLE_TIMEOUT_MS);
        Need::Http(HttpNeed { request, transport, max_response_bytes: MAX_RESPONSE_BYTES, read_body: ReadBody::WhenOk, idle_timeout_ms })
    }

    /// Each client is asked through the WebView, then natively when the WebView request failed or was refused with 429.
    fn google_replied(&mut self, session: &mut Session, mut google: Google, reply: Reply, budget: &Budget) -> Result<Main, Fault> {
        match reply {
            Reply::Http(response) => google.held = Some(response),
            Reply::Failed { error } => google.error = Some(self.held.text(&error, budget)?),
            _ => return Err(ServiceError::Protocol("translation-reply").into()),
        }
        let refused = google.held.as_ref().is_none_or(|response| response.status == 429);
        if google.leg == Transport::WebView && refused {
            google.leg = Transport::Native;
            return Ok(Main::Need(self.google_send(google)));
        }
        if !refused {
            session.google_client = google.client();
            return self.google_result(google, budget);
        }
        google.attempt += 1;
        if google.attempt < GOOGLE_CLIENTS.len() {
            google.held = None;
            google.leg = Transport::WebView;
            return Ok(Main::Need(self.google_send(google)));
        }
        self.google_result(google, budget)
    }

    fn google_result(&mut self, google: Google, budget: &Budget) -> Result<Main, Fault> {
        let Some(response) = google.held else { return Err(Fault::Thrown(google.error.unwrap_or_else(|| utf16("undefined")))) };
        if !(200..=299).contains(&response.status) {
            return Ok(Main::Done(utf16(&format!("ERR::Google Translate Error {}", response.status))));
        }
        let root = response_json(&response.body, budget)?;
        let root = Js::Value(&root);
        if let Some(text) = root.string() {
            self.held.charge(text.len(), budget)?;
            return Ok(Main::Done(text));
        }
        let first = read(root, "0", budget)?;
        if !first.truthy() { return Ok(Main::Done(google.text)); }
        if matches!(read(first, "length", budget)?, Js::Number(length) | Js::Value(&Value::Number(length)) if length == 0.0) {
            return Ok(Main::Done(google.text));
        }
        let Js::Value(Value::Array(segments)) = first else { return Err(thrown("TypeError: res[0].map is not a function")) };
        let mut parts = Vec::new();
        for segment in segments.as_slice() {
            let part = read(Js::Value(segment), "0", budget)?;
            if part.truthy() { parts.push(part); }
        }
        let mut joined = Vec::new();
        for part in parts {
            let part = to_string(part, budget)?;
            budget.work(part.len() + 1)?;
            joined.extend(part);
        }
        self.held.charge(joined.len(), budget)?;
        Ok(Main::Done(tidy_emphasis(&joined)))
    }

    fn deepl(&mut self, text: Units, budget: &Budget) -> Result<Main, Fault> {
        let mut body = utf16("{\"text\":[");
        json_string(&text, &mut body, budget)?;
        body.extend(utf16("],\"target_lang\":"));
        json_string(&to_upper_case(&self.destination), &mut body, budget)?;
        body.push(u16::from(b'}'));
        let url = utf16(if self.db.deepl_free_api { "https://api-free.deepl.com/v2/translate" } else { "https://api.deepl.com/v2/translate" });
        let mut authorization = utf16("DeepL-Auth-Key ");
        authorization.extend_from_slice(&self.db.deepl_key);
        let headers = [("Authorization", authorization), ("Content-Type", utf16("application/json"))];
        let transport = if self.db.use_plain_fetch { Transport::WebView } else { Transport::Native };
        match self.global_fetch(&url, HttpMethod::Post, &headers, json_text(&body), transport, budget)? {
            Fetch::Need(need) => {
                self.waiting = Waiting::Deepl;
                Ok(Main::Need(need))
            }
            Fetch::Failed(data) => Ok(Main::Done(failure("ERR::DeepL API Error", data))),
        }
    }

    fn deeplx(&mut self, text: Units, budget: &Budget) -> Result<Main, Fault> {
        let mut url = self.db.deeplx_url.clone().unwrap_or_else(|| utf16("http://localhost:1188"));
        if url.last() == Some(&u16::from(b'/')) { url.pop(); }
        if !url.ends_with(&utf16("/translate")) { url.extend(utf16("/translate")); }
        let mut headers = vec![("Content-Type", utf16("application/json"))];
        if !trim(&self.db.deeplx_token).is_empty() {
            let mut authorization = utf16("Bearer ");
            authorization.extend_from_slice(&self.db.deeplx_token);
            headers.push(("Authorization", authorization));
        }
        let mut body = utf16("{\"text\":");
        json_string(&text, &mut body, budget)?;
        body.extend(utf16(",\"target_lang\":"));
        json_string(&to_upper_case(&self.destination), &mut body, budget)?;
        body.extend(utf16(",\"source_lang\":"));
        json_string(&to_upper_case(&self.source), &mut body, budget)?;
        body.push(u16::from(b'}'));
        match self.global_fetch(&url, HttpMethod::Post, &headers, json_text(&body), Transport::WebView, budget)? {
            Fetch::Need(need) => {
                self.waiting = Waiting::DeeplX;
                Ok(Main::Need(need))
            }
            Fetch::Failed(data) => Ok(Main::Done(failure("ERR::DeepLX API Error", data))),
        }
    }

    /// The `{ ok, data }` of `globalFetch` for DeepL and DeepLX, then `translations[0].text` or `data`.
    fn service_replied(&mut self, reply: Reply, prefix: &str, path: &[&str], budget: &Budget) -> Result<Main, Fault> {
        let (status, body) = match reply {
            Reply::Http(response) => (response.status, response.body),
            Reply::Failed { error } => return Ok(Main::Done(failure(prefix, self.held.text(&error, budget)?))),
            _ => return Err(ServiceError::Protocol("translation-reply").into()),
        };
        let data = match response_json(&body, budget) {
            Ok(data) => data,
            Err(Fault::Thrown(error)) => return Ok(Main::Done(failure(prefix, error))),
            Err(stop) => return Err(stop),
        };
        if !(200..=299).contains(&status) { return Ok(Main::Done(failure(prefix, to_string(Js::Value(&data), budget)?))); }
        let mut value = Js::Value(&data);
        for key in path { value = read(value, key, budget)?; }
        let text = returned_text(value)?;
        self.held.charge(text.len(), budget)?;
        Ok(Main::Done(text))
    }

    fn settle(&mut self, flow: Result<Flow, Fault>, budget: &Budget) -> Result<Step<Outcome>, ServiceError> {
        let outcome = match flow {
            Ok(Flow::Need(need)) => return Ok(Step::Need(need)),
            Ok(Flow::Returned(text, alert)) => Outcome::Returned {
                text: js::text(&text, budget)?, alert: alert.map(|alert| js::text(&alert, budget)).transpose()?,
            },
            Err(Fault::Thrown(message)) => Outcome::Threw(js::text(&message, budget)?),
            Err(Fault::Stop(error)) => {
                self.waiting = Waiting::Finished;
                return Err(error);
            }
        };
        self.waiting = Waiting::Finished;
        Ok(Step::Done(outcome))
    }

    fn main_done(&mut self, session: &mut Session, main: Result<Main, Fault>, budget: &Budget) -> Result<Flow, Fault> {
        match main? {
            Main::Need(need) => Ok(Flow::Need(need)),
            Main::Done(result) => match self.chunk_done(result, budget)? {
                Some(flow) => Ok(flow),
                None => self.advance(session, budget),
            },
        }
    }
}

fn failure(prefix: &str, data: Units) -> Units {
    let mut message = utf16(prefix);
    message.extend(data);
    message
}

impl Machine for Translation {
    type Context = Session;
    type Output = Outcome;

    fn start(&mut self, session: &mut Session, budget: &Budget) -> Result<Step<Outcome>, ServiceError> {
        if !matches!(self.waiting, Waiting::Nothing) || self.next != 0 { return Err(ServiceError::Protocol("translation-step-order")); }
        budget.check()?;
        // Bergamot runs in the WebView, and the caller does not ask for it here.
        if self.db.translator_type == utf16("bergamot") {
            self.waiting = Waiting::Finished;
            return Err(ServiceError::Protocol("translation-bergamot"));
        }
        let flow = self.begin(session, budget);
        self.settle(flow, budget)
    }

    fn resume(&mut self, session: &mut Session, reply: Reply, budget: &Budget) -> Result<Step<Outcome>, ServiceError> {
        let waiting = std::mem::replace(&mut self.waiting, Waiting::Finished);
        if matches!(waiting, Waiting::Nothing | Waiting::Finished) { return Err(ServiceError::Protocol("translation-step-order")); }
        if matches!(reply, Reply::Cancelled) { return Err(ServiceError::Cancelled); }
        budget.check()?;
        let main = match waiting {
            Waiting::Page { text } => self.page_replied(session, text, reply, budget),
            Waiting::Select { text } => self.select_replied(session, text, reply, budget),
            Waiting::Google(google) => self.google_replied(session, google, reply, budget),
            Waiting::Deepl => self.service_replied(reply, "ERR::DeepL API Error", &["translations", "0", "text"], budget),
            Waiting::DeeplX => self.service_replied(reply, "ERR::DeepLX API Error", &["data"], budget),
            Waiting::Nothing | Waiting::Finished => unreachable!(),
        };
        let flow = self.main_done(session, main, budget);
        self.settle(flow, budget)
    }
}
