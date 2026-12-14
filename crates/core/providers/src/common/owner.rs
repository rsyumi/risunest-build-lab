//! Owner glue every family shares: target resolution (`requestChatDataMain`), the `JSON.parse` messages, the bound on
//! `ProviderFailure::sdk_message`, stream-start failures, and the rule for what a declined input becomes once a
//! request is under way.

use super::js;
use super::BuildError;
use risunest_ir::provider::{FailureCategory, FailureStage, ModelDescriptor, ProviderFailure};
use risunest_ir::{Budget, Error, Text, Value};

/// The most UTF-16 units `ProviderFailure::sdk_message` keeps.
pub const SDK_MESSAGE_LIMIT_UNITS: usize = 2048;

// ---------------------------------------------------------------------------------------------------------------
// Target resolution (`requestChatDataMain`, `request.ts:479-492`).

/// A `db.customModels` entry, reduced to what target resolution reads.
pub struct CustomModelRef<'a> {
    pub id: &'a Text,
    pub url: Option<&'a Text>,
    pub key: Option<&'a Text>,
}

pub struct TargetSource<'a> {
    /// `targ.aiModel`.
    pub ai_model: &'a Text,
    pub proxy_key: &'a Text,
    pub force_replace_url: &'a Text,
    pub custom_proxy_request_model: &'a Text,
    pub custom_models: &'a [CustomModelRef<'a>],
}

/// `targ.key`, `targ.customURL` and the `modelInfo.internalID` override. `Debug` shows whether the key and the URL are
/// set, never their text: the key is a credential and a URL can carry one.
#[derive(Default)]
pub struct Target {
    pub key: Option<Text>,
    pub custom_url: Option<Text>,
    /// Set for `reverse_proxy`: `db.customProxyRequestModel`.
    pub internal_id: Option<Text>,
}

impl std::fmt::Debug for Target {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let shown = |value: &Option<Text>| if value.is_some() { "Some(<redacted>)" } else { "None" };
        formatter.debug_struct("Target")
            .field("key", &format_args!("{}", shown(&self.key)))
            .field("custom_url", &format_args!("{}", shown(&self.custom_url)))
            .field("internal_id", &self.internal_id)
            .finish()
    }
}

impl Target {
    /// Applies the `internalID` override to the descriptor the builder reads.
    pub fn apply(&self, model: &mut ModelDescriptor, budget: &Budget) -> Result<(), Error> {
        if let Some(internal) = &self.internal_id { model.internal_id = Some(internal.copy(budget)?); }
        Ok(())
    }
}

pub fn resolve_target(source: &TargetSource<'_>, budget: &Budget) -> Result<Target, Error> {
    let mut target = Target::default();
    if source.ai_model.equals_ascii(b"reverse_proxy") {
        target.internal_id = Some(source.custom_proxy_request_model.copy(budget)?);
        target.custom_url = Some(source.force_replace_url.copy(budget)?);
        target.key = Some(source.proxy_key.copy(budget)?);
    }
    if js::starts_with(source.ai_model, "xcustom:::") {
        let found = source.custom_models.iter().find(|model| model.id.equals(source.ai_model));
        target.custom_url = found.and_then(|model| model.url).map(|url| url.copy(budget)).transpose()?;
        target.key = found.and_then(|model| model.key).map(|key| key.copy(budget)).transpose()?;
    }
    Ok(target)
}


// ---------------------------------------------------------------------------------------------------------------
// JSON.parse messages.

const FULL_JSON_CONTEXT: usize = 20;

// Only a complete echo can be redacted by the caller. Never send a truncated credential to a diagnostic.
pub(crate) fn json_response_error(source: &Text, byte: usize, budget: &Budget) -> Result<Text, BuildError> {
    if source.len_units() <= FULL_JSON_CONTEXT {
        match json_parse_error(source, budget) {
            Ok(rendered) => return Ok(error_message(&rendered, budget)?),
            Err(BuildError::Unsupported(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(js::text(&format!("Invalid JSON response at byte {byte}"), budget)?)
}

/// `String(error)` of the `SyntaxError` V8 throws for `JSON.parse(source)`. Only the messages that depend on nothing
/// but the first unexpected character are modelled; anything else is declined.
pub fn json_parse_error(source: &Text, budget: &Budget) -> Result<Text, BuildError> {
    let units = js::units(source);
    let is_space = |unit: u16| matches!(unit, 9 | 10 | 13 | 32);
    let start = units.iter().position(|&unit| !is_space(unit));
    let length = units.len();
    // The index of the first unit V8 cannot continue from, or `None` when the input ends first.
    let culprit = match start {
        None => None,
        Some(at) => {
            let unit = units[at];
            let literal: Option<&str> = match unit { 0x74 => Some("true"), 0x66 => Some("false"), 0x6e => Some("null"), _ => None };
            let value_start = matches!(unit, 0x7b | 0x5b | 0x2d | 0x22) || (0x30..=0x39).contains(&unit);
            if let Some(word) = literal {
                let word = js::utf16(word);
                match (0..word.len()).find(|&offset| units.get(at + offset) != Some(&word[offset])) {
                    Some(offset) if at + offset < length => Some(at + offset),
                    Some(_) => None,
                    None => return Err(BuildError::Unsupported("json-parse-message")),
                }
            } else if value_start || (0xd800..=0xdfff).contains(&unit) {
                if units == js::utf16("[object Object]") {
                    return Ok(js::text("SyntaxError: \"[object Object]\" is not valid JSON", budget)?);
                }
                return Err(BuildError::Unsupported("json-parse-message"));
            } else { Some(at) }
        }
    };
    let message = match culprit {
        None => "Unexpected end of JSON input".to_owned(),
        Some(at) => {
            let unit = units[at];
            if (0xd800..=0xdfff).contains(&unit) { return Err(BuildError::Unsupported("json-parse-message")); }
            let token = String::from_utf16(&[unit]).map_err(|_| BuildError::Unsupported("json-parse-message"))?;
            let slice = |from: usize, to: usize| String::from_utf16_lossy(&units[from..to]);
            let context = if length <= FULL_JSON_CONTEXT { format!("\"{}\"", slice(0, length)) }
                else if at < 10 { format!("\"{}\"...", slice(0, at + 10)) }
                else if at < length - 10 { format!("...\"{}\"...", slice(at - 10, at + 10)) }
                else { format!("...\"{}\"", slice(at - 10, length)) };
            format!("Unexpected token '{token}', {context} is not valid JSON")
        }
    };
    Ok(js::text(&format!("SyntaxError: {message}"), budget)?)
}

/// The text fed back for arguments whose `JSON.parse` message no engine shares: engines word most of them differently.
pub const MALFORMED_ARGUMENTS: &str = "SyntaxError: Unexpected token in JSON";

/// `'' + error` for the `SyntaxError` that `JSON.parse` throws on a tool call's arguments. It is V8's message for the
/// texts [`json_parse_error`] reads and for arguments cut off inside a string or after an object member or array
/// element, and [`MALFORMED_ARGUMENTS`] for any other malformed text. It never declines.
pub fn tool_arguments_error(source: &Text, budget: &Budget) -> Result<Text, Error> {
    match json_parse_error(source, budget) {
        Ok(message) => return Ok(message),
        Err(BuildError::Budget(error)) => return Err(error),
        Err(_) => {}
    }
    let units = js::units(source);
    let message = match cut_off(&units) {
        Some(kind) => {
            let position = units.len();
            let (line, column) = line_column(&units, position);
            format!("SyntaxError: {kind} in JSON at position {position} (line {line} column {column})")
        }
        None => MALFORMED_ARGUMENTS.to_owned(),
    };
    js::text(&message, budget)
}

/// V8's line and column of `position`: `\r\n`, `\r` and `\n` each end a line.
fn line_column(units: &[u16], position: usize) -> (usize, usize) {
    let (mut line, mut start, mut at) = (1, 0, 0);
    while at < position {
        match units[at] {
            0x0d => {
                if at + 1 < position && units[at + 1] == 0x0a { at += 1; }
                line += 1;
                start = at + 1;
            }
            0x0a => { line += 1; start = at + 1; }
            _ => {}
        }
        at += 1;
    }
    (line, position - start + 1)
}

/// What V8 reports when `units` is the start of a JSON text that ends inside a string, after an object member or after
/// an array element; `None` for any other malformed text.
fn cut_off(units: &[u16]) -> Option<&'static str> {
    const STRING: &str = "Unterminated string";
    const MEMBER: &str = "Expected ',' or '}' after property value";
    const ELEMENT: &str = "Expected ',' or ']' after array element";
    let length = units.len();
    let unit = |at: usize| units.get(at).copied();
    let digit = |at: usize| matches!(unit(at), Some(0x30..=0x39));
    let space = |mut at: usize| { while matches!(unit(at), Some(0x20 | 0x09 | 0x0a | 0x0d)) { at += 1; } at };
    // Each scanner returns where its token ends, `Err(Some(kind))` when the input ends inside it as `kind` describes,
    // or `Err(None)` for any other malformed text.
    let string = |start: usize| -> Result<usize, Option<&'static str>> {
        let mut at = start + 1;
        loop {
            match unit(at) {
                None => return Err(Some(STRING)),
                Some(0x22) => return Ok(at + 1),
                Some(0x5c) => match unit(at + 1) {
                    Some(0x22 | 0x5c | 0x2f | 0x62 | 0x66 | 0x6e | 0x72 | 0x74) => at += 2,
                    Some(0x75) if (at + 2..at + 6).all(|index| unit(index).is_some_and(|hex| hex < 0x80 && (hex as u8).is_ascii_hexdigit())) => at += 6,
                    _ => return Err(None),
                },
                Some(code) if code < 0x20 => return Err(None),
                Some(_) => at += 1,
            }
        }
    };
    let number = |start: usize| -> Result<usize, Option<&'static str>> {
        let mut at = start;
        if unit(at) == Some(0x2d) { at += 1; }
        match unit(at) {
            Some(0x30) => at += 1,
            Some(0x31..=0x39) => while digit(at) { at += 1; },
            _ => return Err(None),
        }
        if unit(at) == Some(0x2e) {
            at += 1;
            if !digit(at) { return Err(None); }
            while digit(at) { at += 1; }
        }
        if matches!(unit(at), Some(0x45 | 0x65)) {
            at += 1;
            if matches!(unit(at), Some(0x2b | 0x2d)) { at += 1; }
            if !digit(at) { return Err(None); }
            while digit(at) { at += 1; }
        }
        Ok(at)
    };
    let literal = |start: usize, word: &str| -> Result<usize, Option<&'static str>> {
        if word.bytes().enumerate().all(|(offset, byte)| unit(start + offset) == Some(u16::from(byte))) { Ok(start + word.len()) } else { Err(None) }
    };
    // A member's key and colon; returns where its value starts.
    let member = |start: usize| -> Result<usize, Option<&'static str>> {
        if unit(start) != Some(0x22) { return Err(None); }
        let at = space(string(start)?);
        if unit(at) != Some(0x3a) { return Err(None); }
        Ok(space(at + 1))
    };
    // Open containers, innermost last: `true` for an object.
    let mut open: Vec<bool> = Vec::new();
    let mut at = space(0);
    let ended: Result<(), Option<&'static str>> = 'value: loop {
        let end = match unit(at) {
            Some(0x7b) => {
                at = space(at + 1);
                if unit(at) == Some(0x7d) { Ok(at + 1) } else {
                    open.push(true);
                    match member(at) { Ok(next) => { at = next; continue 'value; } Err(kind) => Err(kind) }
                }
            }
            Some(0x5b) => {
                at = space(at + 1);
                if unit(at) == Some(0x5d) { Ok(at + 1) } else { open.push(false); continue 'value; }
            }
            Some(0x22) => string(at),
            Some(0x74) => literal(at, "true"),
            Some(0x66) => literal(at, "false"),
            Some(0x6e) => literal(at, "null"),
            Some(0x2d | 0x30..=0x39) => number(at),
            _ => Err(None),
        };
        at = match end { Ok(next) => next, Err(kind) => break Err(kind) };
        loop {
            at = space(at);
            let Some(&object) = open.last() else { break 'value if at == length { Ok(()) } else { Err(None) } };
            match unit(at) {
                None => break 'value Err(Some(if object { MEMBER } else { ELEMENT })),
                Some(0x2c) => {
                    at = space(at + 1);
                    if object { match member(at) { Ok(next) => at = next, Err(kind) => break 'value Err(kind) } }
                    continue 'value;
                }
                Some(0x7d) if object => { open.pop(); at += 1; }
                Some(0x5d) if !object => { open.pop(); at += 1; }
                Some(_) => break 'value Err(None),
            }
        }
    };
    ended.err().flatten()
}

/// `error.message` of a `String(error)` text such as `TypeError: fetch failed`.
pub fn error_message(rendered: &Text, budget: &Budget) -> Result<Text, Error> {
    let units = js::units(rendered);
    match js::find_units(&units, &js::utf16(": "), 0) {
        Some(at) => js::from_units(&units[at + 2..], budget),
        None => rendered.copy(budget),
    }
}

/// `text.trim()` cut to [`SDK_MESSAGE_LIMIT_UNITS`] without splitting a surrogate pair.
pub fn bound_message(text: &Text, budget: &Budget) -> Result<Text, Error> {
    let trimmed = text.trim(budget)?;
    let units = js::units(&trimmed);
    if units.len() <= SDK_MESSAGE_LIMIT_UNITS { return Ok(trimmed); }
    let mut end = SDK_MESSAGE_LIMIT_UNITS;
    if (0xd800..0xdc00).contains(&units[end - 1]) { end -= 1; }
    js::from_units(&units[..end], budget)
}

// ---------------------------------------------------------------------------------------------------------------
// Streams.

/// The body of a non-event-stream response as `Response.text()` reads it: UTF-8 with a leading byte order mark removed
/// and invalid sequences replaced.
pub fn response_text(bytes: &[u8], budget: &Budget) -> Result<Text, Error> {
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    js::text(&String::from_utf8_lossy(bytes), budget)
}

/// A stream whose first response was not an event stream fails with the body text.
pub fn stream_start_failure(status: u16, body: &[u8], budget: &Budget) -> Result<(Text, ProviderFailure), Error> {
    let shown = response_text(body, budget)?;
    let failure = stream_start_failure_from_text(status, &shown, budget)?;
    Ok((shown, failure))
}

pub(crate) fn stream_start_failure_from_text(status: u16, shown: &Text, budget: &Budget) -> Result<ProviderFailure, Error> {
    let (category, stage) = if status != 200 { (FailureCategory::Http, FailureStage::Body) } else { (FailureCategory::Decode, FailureStage::Headers) };
    Ok(ProviderFailure { category, stage: Some(stage), http_status: Some(status), sdk_message: Some(bound_message(shown, budget)?), body_failure: None })
}

// ---------------------------------------------------------------------------------------------------------------
// Declines.

/// How far a request has got, which decides what a declined input may become.
#[derive(Debug, Clone, Copy, Default)]
pub struct Progress {
    /// A snapshot reached the caller.
    pub emitted: bool,
    /// A tool ran.
    pub tools_ran: bool,
}

/// A request that cannot continue and cannot be handed to the TS path any more.
#[derive(Debug)]
pub struct Terminal {
    /// The decline name.
    pub reason: &'static str,
    pub failure: ProviderFailure,
}

#[derive(Debug)]
pub enum Settled {
    /// Nothing has been shown or run: the owner sends the request through the TS path.
    FallBack(&'static str),
    /// The request is under way: it ends with this failure.
    Terminal(Terminal),
    /// TS throws; the text is the error message.
    Thrown(Text),
    /// TS returns `{ type: 'fail', result }`.
    Fail(Text),
    Budget(Error),
}

pub fn settle(error: BuildError, progress: Progress, stage: FailureStage) -> Settled {
    match error {
        BuildError::Unsupported(reason) if !progress.emitted && !progress.tools_ran => Settled::FallBack(reason),
        BuildError::Unsupported(reason) => Settled::Terminal(Terminal {
            reason,
            failure: ProviderFailure { category: FailureCategory::Compat, stage: Some(stage), http_status: None, sdk_message: None, body_failure: None },
        }),
        BuildError::Fail(text) => Settled::Fail(text),
        BuildError::Thrown(text) => Settled::Thrown(text),
        BuildError::Budget(error) => Settled::Budget(error),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Buffered replies.

/// What `globalFetch` hands back to a buffered request, before the JSON is read.
pub enum BufferedReply<'a> {
    /// The body was JSON.
    Json { status: u16, data: &'a Value },
    /// `response.json()` threw: `globalFetch` answers `{ ok: false, data: "SyntaxError: ...", status: 400 }` whatever the
    /// HTTP status was.
    NotJson { status: u16, body: &'a Text },
    /// `fetch` threw; `error` is `${error}`.
    Transport { error: &'a Text },
    /// `data: 'aborted'`.
    Aborted,
}

/// A buffered reply read the way `globalFetch` reports it: `res.ok`, `res.data` and the failure category.
pub struct Classified<'a> {
    pub ok: bool,
    pub status: Option<u16>,
    pub category: FailureCategory,
    /// The `sdk_message` when it is not derived from the failure text: the error of a transport failure or of a body that
    /// was not JSON.
    pub message: Option<Text>,
    data: ClassifiedData<'a>,
}

enum ClassifiedData<'a> { Borrowed(&'a Value), Owned(Value) }

impl Classified<'_> {
    /// `res.data`.
    pub fn data(&self) -> &Value {
        match &self.data { ClassifiedData::Borrowed(value) => value, ClassifiedData::Owned(value) => value }
    }
}

pub fn classify<'a>(reply: &'a BufferedReply<'a>, budget: &Budget) -> Result<Classified<'a>, BuildError> {
    Ok(match reply {
        BufferedReply::Json { status, data } => {
            let ok = (200..300).contains(status);
            Classified { ok, status: Some(*status), category: if ok { FailureCategory::Decode } else { FailureCategory::Http }, message: None, data: ClassifiedData::Borrowed(data) }
        }
        BufferedReply::NotJson { status, body } => {
            let rendered = json_parse_error(body, budget)?;
            let message = error_message(&rendered, budget)?;
            Classified { ok: false, status: Some(*status), category: FailureCategory::Decode, message: Some(message), data: ClassifiedData::Owned(Value::Text(rendered)) }
        }
        BufferedReply::Transport { error } => Classified {
            ok: false, status: None, category: FailureCategory::Network, message: Some(error_message(error, budget)?),
            data: ClassifiedData::Owned(Value::Text(error.copy(budget)?)),
        },
        BufferedReply::Aborted => Classified {
            ok: false, status: None, category: FailureCategory::Cancelled, message: None, data: ClassifiedData::Owned(Value::Text(js::text("aborted", budget)?)),
        },
    })
}

/// The failure a buffered request reports.
pub fn buffered_failure(category: FailureCategory, status: Option<u16>, message: Option<Text>) -> ProviderFailure {
    ProviderFailure { category, stage: Some(FailureStage::BufferedJson), http_status: status, sdk_message: message, body_failure: None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::js::tests::budget;

    #[test]
    fn target_debug_never_shows_the_key_or_the_url() {
        let b = budget();
        let text = |value: &str| Text::from_str(value, &b).unwrap();
        let (model, key, url) = (text("reverse_proxy"), text("sk-synthetic-secret"), text("https://user:pw@proxy.example.test/v1"));
        let target = resolve_target(&TargetSource {
            ai_model: &model, proxy_key: &key, force_replace_url: &url, custom_proxy_request_model: &text("proxy-model"), custom_models: &[],
        }, &b).unwrap();
        let shown = format!("{target:?}");
        assert!(!shown.contains("sk-synthetic-secret") && !shown.contains("user:pw"), "{shown}");
        assert!(shown.contains("Some(<redacted>)") && shown.contains("proxy-model"), "{shown}");
        assert!(format!("{:?}", Target::default()).contains("key: None"));
    }
}
