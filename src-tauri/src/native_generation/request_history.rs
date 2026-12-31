//! The last requests of chat replies, for the request view of a message. They live only in this process.

use super::provider_http::{BEDROCK_SOURCE, VERTEX_SOURCE};
use reqwest::Url;
use std::{collections::VecDeque, sync::{Arc, Mutex, PoisonError}};

const MAX_REQUESTS: usize = 20;
// UTF-16 units of all bodies together, and what is kept of a body that alone is longer.
const MAX_UNITS: usize = 8_000_000;
const PREVIEW_UNITS: usize = 256 * 1024;
const RESPONSE_BYTES: usize = 256 * 1024;
const CUT: &str = "\n[Body preview truncated]";

enum Body { Whole(reqwest::Body), Preview(String) }

#[derive(Default)]
struct Response { bytes: Vec<u8>, cut: bool }

impl Response {
    fn append(&mut self, bytes: &[u8]) {
        let kept = bytes.len().min(RESPONSE_BYTES - self.bytes.len());
        self.bytes.extend_from_slice(&bytes[..kept]);
        self.cut |= kept < bytes.len();
    }

    fn text(&self) -> String {
        if !self.cut { return String::from_utf8_lossy(&self.bytes).into_owned(); }
        // The cut can divide a character.
        let whole = match std::str::from_utf8(&self.bytes) {
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            _ => self.bytes.len(),
        };
        String::from_utf8_lossy(&self.bytes[..whole]).into_owned() + CUT
    }
}

/// One request as it was sent, and as much of its response as came so far.
pub(super) struct SentRequest {
    reply_id: Arc<str>,
    body: Body,
    units: usize,
    private_errors: bool,
    answer: Mutex<(String, Response)>,
}

impl SentRequest {
    fn new(reply_id: Arc<str>, source: &str, url: &Url, body: reqwest::Body) -> Self {
        let text = body.as_bytes().unwrap_or_default();
        let (body, units) = if let Some(units) = units_within(text, MAX_UNITS) { (Body::Whole(body), units) } else {
            let text = preview(text);
            let units = text.encode_utf16().count();
            (Body::Preview(text), units)
        };
        Self { reply_id, body, units, private_errors: matches!(source, VERTEX_SOURCE | BEDROCK_SOURCE),
            answer: Mutex::new((shown_url(source, url), Response::default())) }
    }

    /// Whether the body of a response with this status is shown. An error of these providers can repeat the signed headers.
    pub(super) fn shows(&self, status: u16) -> bool { !self.private_errors || (200..300).contains(&status) }

    pub(super) fn received(&self, bytes: &[u8]) {
        self.answer.lock().unwrap_or_else(PoisonError::into_inner).1.append(bytes);
    }

    /// The result of a request that another request fetched.
    pub(super) fn answered(&self, url: &str, bytes: &[u8]) {
        let mut answer = self.answer.lock().unwrap_or_else(PoisonError::into_inner);
        if let Ok(url) = Url::parse(url) { answer.0 = shown_url("", &url); }
        answer.1 = Response::default();
        answer.1.append(bytes);
    }

    fn shown(&self) -> ShownRequest {
        let (url, response) = { let answer = self.answer.lock().unwrap_or_else(PoisonError::into_inner); (answer.0.clone(), answer.1.text()) };
        let (body, truncated) = match &self.body {
            Body::Whole(body) => (String::from_utf8_lossy(body.as_bytes().unwrap_or_default()).into_owned(), false),
            Body::Preview(text) => (text.clone(), true),
        };
        ShownRequest { body, truncated, url, response }
    }
}

/// The UTF-16 length of a UTF-8 text, unless it is longer than `maximum`.
fn units_within(text: &[u8], maximum: usize) -> Option<usize> {
    if text.len() / 3 > maximum { return None; }
    // Every character starts one unit, and one of four bytes takes two.
    let units = text.iter().map(|&byte| usize::from(byte & 0xc0 != 0x80) + usize::from(byte >= 0xf0)).sum();
    (units <= maximum).then_some(units)
}

fn preview(body: &[u8]) -> String {
    let head = String::from_utf8_lossy(&body[..body.len().min(PREVIEW_UNITS * 3)]);
    let mut units = 0;
    let end = head.char_indices().find(|(_, character)| { units += character.len_utf16(); units > PREVIEW_UNITS }).map_or(head.len(), |(at, _)| at);
    head[..end].to_owned() + CUT
}

/// Neither a query, which can hold a key, nor the project of Vertex or the region of Bedrock.
fn shown_url(source: &str, url: &Url) -> String {
    match source {
        VERTEX_SOURCE => url.origin().ascii_serialization(),
        BEDROCK_SOURCE => format!("https://bedrock-runtime.redacted.amazonaws.com{}", url.path()),
        _ => format!("{}{}{}", url.origin().ascii_serialization(), url.path(), if url.query().is_some() { "?…" } else { "" }),
    }
}

#[derive(Debug, PartialEq, serde::Serialize)]
pub(crate) struct ShownRequest {
    pub(super) body: String,
    pub(super) truncated: bool,
    pub(super) url: String,
    pub(super) response: String,
}

struct History { requests: VecDeque<Arc<SentRequest>>, units: usize, max_requests: usize, max_units: usize }

impl History {
    const fn new(max_requests: usize, max_units: usize) -> Self { Self { requests: VecDeque::new(), units: 0, max_requests, max_units } }

    fn remember(&mut self, request: Arc<SentRequest>) {
        while self.requests.len() >= self.max_requests || self.units + request.units > self.max_units {
            let Some(oldest) = self.requests.pop_front() else { break };
            self.units -= oldest.units;
        }
        self.units += request.units;
        self.requests.push_back(request);
    }

    fn of(&self, reply_id: &str) -> Vec<Arc<SentRequest>> {
        self.requests.iter().filter(|request| &*request.reply_id == reply_id).cloned().collect()
    }
}

// Tests that send beside each other share this one, so it does not forget their requests.
#[cfg(not(test))]
static HISTORY: Mutex<History> = Mutex::new(History::new(MAX_REQUESTS, MAX_UNITS));
#[cfg(test)]
static HISTORY: Mutex<History> = Mutex::new(History::new(MAX_REQUESTS * 5_000, MAX_UNITS * 32));

/// Keeps the body that the request shares with its transport. Nothing is copied unless the body is too long to keep.
pub(super) fn remember(reply_id: &Arc<str>, source: &str, url: &Url, body: reqwest::Body) -> Option<Arc<SentRequest>> {
    if body.as_bytes().is_none_or(<[u8]>::is_empty) { return None; }
    let request = Arc::new(SentRequest::new(reply_id.clone(), source, url, body));
    HISTORY.lock().unwrap_or_else(PoisonError::into_inner).remember(request.clone());
    Some(request)
}

/// The kept requests of the reply with this generation ID, the oldest first.
pub(crate) fn requests(reply_id: &str) -> Vec<ShownRequest> {
    let requests = HISTORY.lock().unwrap_or_else(PoisonError::into_inner).of(reply_id);
    requests.iter().map(|request| request.shown()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(source: &str, url: &str, body: impl Into<reqwest::Body>) -> SentRequest {
        SentRequest::new("reply".into(), source, &Url::parse(url).unwrap(), body.into())
    }

    #[test]
    fn the_oldest_requests_leave_when_their_number_or_their_text_exceeds_the_limit() {
        let kept = |limits: (usize, usize), bodies: &[&str]| {
            let mut history = History::new(limits.0, limits.1);
            for body in bodies { history.remember(Arc::new(sent("", "https://example.invalid/", body.to_string()))); }
            assert!(history.of("another").is_empty());
            history.of("reply").iter().map(|request| request.shown().body).collect::<Vec<_>>()
        };
        assert_eq!(kept((2, 100), &["first", "second", "third"]), ["second", "third"]);
        // Each of these characters is two UTF-16 units and four bytes.
        assert_eq!(kept((20, 6), &["first", "\u{1f600}\u{1f600}", "ab"]), ["\u{1f600}\u{1f600}", "ab"]);
        assert_eq!(kept((20, 6), &["first", "\u{1f600}\u{1f600}", "abc"]), ["abc"]);
        assert_eq!(kept((20, 6), &["first", "too long alone"]), ["too long alone"]);
    }

    #[test]
    fn a_kept_body_is_the_one_that_is_sent_and_a_longer_body_keeps_its_start() {
        let body = bytes::Bytes::from("x".repeat(MAX_UNITS));
        let whole = sent("", "https://example.invalid/", body.clone());
        assert_eq!(whole.units, MAX_UNITS);
        let Body::Whole(shared) = &whole.body else { panic!("a body within the limit") };
        assert_eq!(shared.as_bytes().unwrap().as_ptr(), body.as_ptr());
        assert!(!whole.shown().truncated);
        assert_eq!(serde_json::to_value(sent("", "https://example.invalid/", "{}").shown()).unwrap(),
            serde_json::json!({ "body": "{}", "truncated": false, "url": "https://example.invalid/", "response": "" }));

        let long = "\u{1f600}".repeat(MAX_UNITS / 2 + 1);
        let shown = sent("", "https://example.invalid/", long).shown();
        assert!(shown.truncated);
        assert_eq!(shown.body, "\u{1f600}".repeat(PREVIEW_UNITS / 2) + CUT);
    }

    #[test]
    fn a_long_response_is_cut_between_characters() {
        let request = sent("", "https://example.invalid/", "{}");
        request.received(&vec![b'x'; RESPONSE_BYTES - 1]);
        request.received("\u{e9}".as_bytes());
        request.received(b"later");
        assert_eq!(request.shown().response, "x".repeat(RESPONSE_BYTES - 1) + CUT);
    }

    #[test]
    fn an_address_shows_no_key_and_no_account() {
        let shown = |source, url| sent(source, url, "{}").shown().url;
        assert_eq!(shown("", "https://user:pass@example.invalid:8443/v1/chat?key=private"), "https://example.invalid:8443/v1/chat?…");
        assert_eq!(shown(VERTEX_SOURCE, "https://aiplatform.example.invalid/v1/projects/private/models/a:generateContent"), "https://aiplatform.example.invalid");
        assert_eq!(shown(BEDROCK_SOURCE, "https://bedrock-runtime.private-1.amazonaws.com/model/a/invoke"),
            "https://bedrock-runtime.redacted.amazonaws.com/model/a/invoke");
        assert!(!sent(BEDROCK_SOURCE, "https://example.invalid/", "{}").shows(403));
        assert!(sent("", "https://example.invalid/", "{}").shows(403));
    }
}
