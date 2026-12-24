//! The responses of `requestGoogle` (`google.ts:584-962`): the buffered reply, the failure of a stream that did not start,
//! and the retry of an overloaded model. A reply that asks for tools is a round for the tool loop
//! ([`read_buffered_round`]) and is declined by [`read_buffered`]. Inline images require an event sink.

use super::BuildError;
use crate::common::js::{self, J};
use crate::common::jsprop::read;
use crate::common::owner::{bound_message, buffered_failure, json_response_error, response_text, stream_start_failure_from_text};
use crate::common::schema::extract_json_text;
use crate::common::wire;
use risunest_ir::provider::{FailureCategory, ProviderFailure};
use risunest_ir::{json, Budget, Error, Text, Value};

/// What the reply handling reads besides the body.
#[derive(Debug)]
pub struct ReplyContext {
    /// The request is a `VertexAIGemini` one, which is never retried.
    pub vertex: bool,
    /// `arg.abortSignal.aborted` when the reply arrived.
    pub aborted: bool,
    /// `db.antiServerOverloads`.
    pub anti_server_overloads: bool,
    /// `arg.saveSignatures`.
    pub save_signatures: bool,
    /// The resolved `arg.extractJson` key for a schema-enabled request.
    pub extract: Option<Text>,
}

/// One `bodyIntercepterStore` event `meta_gemini`: the owner passes it to the registered interceptors.
#[derive(Debug)]
pub struct Meta {
    pub usage_metadata: Value,
    pub model_status: Value,
    pub prompt_feedback: Value,
}

#[derive(Debug)]
pub enum Buffered {
    /// `{ type: 'success', result }`; reasoning is inline as `<Thoughts>` text, as TS returns it.
    Success { text: Text, meta: Vec<Meta> },
    /// `{ type: 'fail', result }`. `server_error` is `failByServerError`.
    Fail { text: Text, server_error: bool, failure: ProviderFailure },
    /// `RESOURCE_EXHAUSTED` with `antiServerOverloads` on: TS sends the identical request again, whatever the number of
    /// earlier attempts.
    Retry,
}

fn thrown(message: &str, budget: &Budget) -> BuildError {
    match js::text(message, budget) { Ok(text) => BuildError::Thrown(text), Err(error) => BuildError::Budget(error) }
}

pub(crate) fn contains(text: &Text, needle: &str) -> bool {
    if let Some(value) = text.as_unicode() { return value.contains(needle); }
    js::find_units(&js::units(text), &js::utf16(needle), 0).is_some()
}

/// `fallBackGemini`.
fn fall_back(original: Text, ctx: &ReplyContext, status: u16, budget: &Budget) -> Result<Buffered, BuildError> {
    if ctx.anti_server_overloads && !ctx.aborted && !ctx.vertex { return Ok(Buffered::Retry); }
    let failure = buffered_failure(FailureCategory::Http, Some(status), Some(bound_message(&original, budget)?));
    Ok(Buffered::Fail { text: original, server_error: true, failure })
}

/// A stream whose first response was not a 200.
pub fn read_stream_start(status: u16, body: &[u8], ctx: &ReplyContext, budget: &Budget) -> Result<Buffered, BuildError> {
    read_stream_start_text(status, response_text(body, budget)?, ctx, budget)
}

pub fn read_stream_start_text(status: u16, text: Text, ctx: &ReplyContext, budget: &Budget) -> Result<Buffered, BuildError> {
    if contains(&text, "RESOURCE_EXHAUSTED") { return fall_back(text, ctx, status, budget); }
    let failure = stream_start_failure_from_text(status, &text, budget)?;
    Ok(Buffered::Fail { text, server_error: false, failure })
}

fn string_of(value: &J, budget: &Budget) -> Result<Text, BuildError> {
    let bytes = wire::stringify(value, budget)?.ok_or(BuildError::Unsupported("data-undefined"))?;
    Ok(js::text(std::str::from_utf8(&bytes).map_err(|_| BuildError::Unsupported("json-utf8"))?, budget)?)
}

/// The reply to a request sent without streaming.
pub fn read_buffered(status: u16, body: &[u8], ctx: &ReplyContext, budget: &Budget) -> Result<Buffered, BuildError> {
    read_buffered_text(status, response_text(body, budget)?, ctx, budget)
}

pub fn read_buffered_text(status: u16, text: Text, ctx: &ReplyContext, budget: &Budget) -> Result<Buffered, BuildError> {
    read_buffered_reporting(status, text, ctx, budget, &mut Vec::new())
}

/// [`read_buffered_text`] that leaves in `meta` the `meta_gemini` events TS sends for a reply it does not return as a
/// success: every item of an empty or tool reply, and the items read before the one that throws.
pub fn read_buffered_reporting(status: u16, text: Text, ctx: &ReplyContext, budget: &Budget, meta: &mut Vec<Meta>) -> Result<Buffered, BuildError> {
    read_direct(status, text, ctx, Mode::Buffered, budget, meta)
}

/// In reply order. Image bytes stay in the provider and native owner, never in the interceptor payload.
pub enum BufferedEvent {
    Image { id: String, data: Text },
    Meta(Meta),
}

enum Mode<'a> {
    Buffered,
    Rounds,
    Events { events: &'a mut Vec<BufferedEvent>, next_id: &'a mut dyn FnMut() -> String, rounds: bool },
}

/// Reserve a fresh ID per image. Publish each event before handling the result, including on error.
/// Stop on the first failed publication and discard the result. All metadata is in `events`.
pub fn read_buffered_events(status: u16, text: Text, ctx: &ReplyContext, budget: &Budget,
    events: &mut Vec<BufferedEvent>, next_id: &mut dyn FnMut() -> String) -> Result<Buffered, BuildError> {
    read_direct(status, text, ctx, Mode::Events { events, next_id, rounds: false }, budget, &mut Vec::new())
}

fn read_direct(status: u16, text: Text, ctx: &ReplyContext, mode: Mode<'_>, budget: &Budget, meta: &mut Vec<Meta>) -> Result<Buffered, BuildError> {
    match read_text(status, text, ctx, mode, budget, meta)? {
        GoogleRead::Done(buffered) => Ok(buffered),
        GoogleRead::Round(round) => {
            meta.extend(round.meta);
            Err(BuildError::Unsupported("tool-round"))
        }
    }
}

/// A reply that asks for tools (`google.ts:797-937`).
#[derive(Debug)]
pub struct GoogleRound {
    /// `parts.filter((p) => p)`: every part of every reply item, in order.
    pub(crate) parts: Vec<J>,
    /// The `functionCall` of each part that has one.
    pub(crate) calls: Vec<J>,
    /// `processTextResponse(rDatas)`.
    pub text: Text,
    pub meta: Vec<Meta>,
}

#[derive(Debug)]
pub enum GoogleRead {
    Done(Buffered),
    Round(GoogleRound),
}

/// [`read_buffered`] for the tool loop: a reply that asks for tools is a round instead of a decline.
pub fn read_buffered_round(status: u16, body: &[u8], ctx: &ReplyContext, budget: &Budget) -> Result<GoogleRead, BuildError> {
    read_buffered_round_reporting(status, body, ctx, budget, &mut Vec::new(), None)
}

/// Preserve earlier items even if a later one fails. Image rounds report usage in the same queue as the images.
pub(super) fn read_buffered_round_reporting<'a>(status: u16, body: &[u8], ctx: &ReplyContext, budget: &Budget,
    meta: &mut Vec<Meta>, images: Option<(&'a mut Vec<BufferedEvent>, &'a mut dyn FnMut() -> String)>) -> Result<GoogleRead, BuildError> {
    let mode = match images {
        Some((events, next_id)) => Mode::Events { events, next_id, rounds: true },
        None => Mode::Rounds,
    };
    read_text(status, response_text(body, budget)?, ctx, mode, budget, meta)
}

fn read_text(status: u16, text: Text, ctx: &ReplyContext, mut mode: Mode<'_>, budget: &Budget, meta: &mut Vec<Meta>) -> Result<GoogleRead, BuildError> {
    let done = |buffered: Buffered| Ok(GoogleRead::Done(buffered));
    let rounds = matches!(mode, Mode::Rounds | Mode::Events { rounds: true, .. });
    let images = matches!(mode, Mode::Events { .. });
    if !(200..300).contains(&status) {
        let overloaded = contains(&text, "RESOURCE_EXHAUSTED");
        let text = if images && contains_media(&text) { js::text("Unexpected media in error response", budget)? } else { text };
        // `JSON.stringify(await res.text())`.
        let quoted = string_of(&J::Str(text), budget)?;
        if overloaded { return done(fall_back(quoted, ctx, status, budget)?); }
        let mut result = quoted;
        result.append(&js::text(&format!(" (status: {status})"), budget)?)?;
        let failure = buffered_failure(FailureCategory::Http, Some(status), Some(bound_message(&result, budget)?));
        return done(Buffered::Fail { text: result, server_error: false, failure });
    }
    let mut data = match json::parse_text(&text, budget) {
        Ok(value) => value,
        Err(Error::Syntax { .. }) if images && contains_media(&text) => return Err(thrown("Invalid JSON in image response", budget)),
        Err(Error::Syntax { byte }) => return Err(BuildError::Thrown(json_response_error(&text, byte, budget)?)),
        Err(other) => return Err(other.into()),
    };
    drop(text);
    // Keep the budgeted parse tree and move the encoded data straight out of it.
    let items = match &mut data { Value::Array(items) => items.as_mut_slice(), other => std::slice::from_mut(other) };
    let mut parts: Vec<(Text, bool)> = Vec::new();
    let mut calls = false;
    // Preserve the original model parts for a follow-up, but do not duplicate a final image payload.
    let keep_parts = rounds && (!images || items.iter_mut().filter_map(item_parts).any(|parts| {
        parts.array().unwrap_or_default().iter().any(|part| {
            part.object().unwrap_or_default().iter().any(|(key, value)| key.equals_ascii(b"functionCall") && value.truthy())
        })
    }));
    let mut every_part: Vec<J> = Vec::new();
    for item in items {
        if let Some(value) = item_parts(item).filter(|value| value.truthy()) {
            if keep_parts {
                for part in value.array().unwrap_or_else(|| std::slice::from_ref(value)).iter().filter(|part| part.truthy()) {
                    every_part.push(js::from_value(part, budget)?);
                }
            }
            let list: &mut [Value] = match value {
                Value::Array(list) => list.as_mut_slice(),
                // `parts.length` is `undefined` for a number or a boolean, and a string only holds characters.
                Value::Text(_) | Value::Number(_) | Value::Bool(_) => &mut [],
                _ => return Err(BuildError::Unsupported("parts-not-array")),
            };
            for part in list {
                if matches!(part, Value::Null) { return Err(thrown("Cannot read properties of null (reading 'text')", budget)); }
                if let Some(text_value) = part.get(b"text", budget)?.filter(|value| value.truthy()) {
                    let Value::Text(shown) = text_value else { return Err(BuildError::Unsupported("part-text-not-text")) };
                    let thought = part.get(b"thought", budget)?.is_some_and(Value::truthy);
                    parts.push((shown.copy(budget)?, thought));
                }
                if ctx.save_signatures && part.get(b"thoughtSignature", budget)?.is_some_and(Value::truthy) {
                    return Err(BuildError::Unsupported("signature-response"));
                }
                if part.get(b"inlineData", budget)?.is_some_and(Value::truthy) {
                    let mut inline = part.take(b"inlineData", budget)?.expect("truthy inlineData");
                    let image = match inline.get(b"mimeType", budget)? {
                        Some(Value::Text(mime)) => js::starts_with(mime, "image/"),
                        _ => return Err(BuildError::Unsupported("inline-data-response")),
                    };
                    // Sound has no place in the reply text, as in TS, and neither has an image that nothing stores.
                    match &mut mode {
                        Mode::Events { events, next_id, .. } if image => {
                            let Some(Value::Text(data)) = inline.take(b"data", budget)? else { return Err(thrown("Invalid inline image data", budget)); };
                            let id = next_id();
                            let marker = js::text(&format!("{{{{inlayeddata::{id}}}}}"), budget)?;
                            events.push(BufferedEvent::Image { id, data });
                            parts.push((marker, false));
                        }
                        _ => (),
                    }
                }
                if part.get(b"functionCall", budget)?.is_some_and(Value::truthy) { calls = true; }
            }
        }
        if item.get(b"usageMetadata", budget)?.is_some_and(Value::truthy) {
            let field = |name: &[u8]| -> Result<Value, Error> {
                match item.get(name, budget)? {
                    Some(value) => risunest_ir::chat::copy_value(value, 0, budget),
                    None => Ok(Value::Undefined),
                }
            };
            let usage = Meta { usage_metadata: field(b"usageMetadata")?, model_status: field(b"modelStatus")?, prompt_feedback: field(b"promptFeedback")? };
            match &mut mode {
                Mode::Events { events, .. } => events.push(BufferedEvent::Meta(usage)),
                _ => meta.push(usage),
            }
        }
    }
    if calls && !rounds { return Ok(GoogleRead::Round(GoogleRound { parts: Vec::new(), calls: Vec::new(), text: js::text("", budget)?, meta: std::mem::take(meta) })); }

    if let Some(key) = &ctx.extract {
        for (shown, _) in &mut parts {
            *shown = extract_json_text(shown, key, budget)?;
        }
    }
    let (mut thoughts, mut content) = (Vec::<&Text>::new(), Vec::<&Text>::new());
    for (shown, thought) in &parts { if *thought { thoughts.push(shown); } else { content.push(shown); } }
    let joined_thoughts = js::join(&thoughts, "\n\n", budget)?;
    let joined_content = js::join(&content, "\n\n", budget)?;
    let mut result = js::text("", budget)?;
    if joined_thoughts.len_units() != 0 {
        result.append(&js::text("<Thoughts>\n\n", budget)?)?;
        result.append(&joined_thoughts)?;
        result.append(&js::text("\n\n</Thoughts>\n\n", budget)?)?;
    }
    result.append(&joined_content)?;
    if calls {
        let calls = every_part.iter().filter_map(|part| read(Some(part), "functionCall").ok().flatten().filter(|call| js::truthy(call)))
            .map(|call| js::clone_j(call, budget)).collect::<Result<_, _>>()?;
        return Ok(GoogleRead::Round(GoogleRound { parts: every_part, calls, text: result, meta: std::mem::take(meta) }));
    }
    if result.len_units() == 0 {
        let detail = json::stringify(&data, budget)?.expect("parsed JSON");
        let shown = if images && contains_media(&detail) {
            js::text("Got empty response", budget)?
        } else {
            js::concat(&js::text("Got empty response: ", budget)?, &detail, budget)?
        };
        let failure = buffered_failure(FailureCategory::Decode, Some(status), Some(bound_message(&shown, budget)?));
        return done(Buffered::Fail { text: shown, server_error: false, failure });
    }
    done(Buffered::Success { text: result, meta: std::mem::take(meta) })
}

/// `data?.candidates?.[0]?.content?.parts`.
fn item_parts(item: &mut Value) -> Option<&mut Value> {
    fn field<'a>(value: &'a mut Value, name: &[u8]) -> Option<&'a mut Value> {
        let Value::Object(fields) = value else { return None };
        fields.as_mut_slice().iter_mut().find(|(key, _)| key.equals_ascii(name)).map(|(_, value)| value)
    }
    let first = match field(item, b"candidates")? {
        Value::Array(values) => values.as_mut_slice().first_mut()?,
        object => field(object, b"0")?,
    };
    field(field(first, b"content")?, b"parts")
}

/// Whether a body holds the data of a file. An error can name the field of a request that it refuses.
fn contains_media(text: &Text) -> bool {
    contains(text, "\"inlineData\"") || contains(text, "\"inline_data\"") || contains(text, "data:image/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::js::tests::budget;

    const CONTEXT: ReplyContext = ReplyContext { vertex: false, aborted: false, anti_server_overloads: true, save_signatures: false, extract: None };

    #[test]
    fn image_reply_preserves_part_and_usage_order() {
        let b = budget();
        let body = r#"[
            {"candidates":[{"content":{"parts":[
                {"text":"reason","thought":true,"inlineData":{"mimeType":"image/png","data":"YQ=="}},
                {"text":"caption"}
            ]}},{"content":{"parts":[{"inlineData":{"mimeType":"image/png","data":"ignored"}}]}}],
            "usageMetadata":1,"modelStatus":true},
            {"candidates":[{"content":{"parts":[{"text":"next","inlineData":{"mimeType":"image/webp","data":"Yg=="}}]}}],
            "usageMetadata":2,"promptFeedback":false}
        ]"#;
        let mut events = Vec::new();
        let mut ids = ["one", "two"].into_iter();
        let result = read_buffered_events(200, js::text(body, &b).unwrap(), &CONTEXT, &b, &mut events, &mut || ids.next().unwrap().to_string()).unwrap();
        assert!(matches!(events.as_slice(), [
            BufferedEvent::Image { id: first, data: a },
            BufferedEvent::Meta(Meta { usage_metadata: Value::Number(1.0), model_status: Value::Bool(true), prompt_feedback: Value::Undefined }),
            BufferedEvent::Image { id: second, data: b },
            BufferedEvent::Meta(Meta { usage_metadata: Value::Number(2.0), model_status: Value::Undefined, prompt_feedback: Value::Bool(false) }),
        ] if first == "one" && a.equals_ascii(b"YQ==") && second == "two" && b.equals_ascii(b"Yg==")), "ordered image events");
        let Buffered::Success { text, meta } = result else { panic!("expected image reply") };
        assert!(meta.is_empty());
        assert_eq!(text.as_unicode(), Some("<Thoughts>\n\nreason\n\n</Thoughts>\n\n{{inlayeddata::one}}\n\ncaption\n\nnext\n\n{{inlayeddata::two}}"));
        let Buffered::Success { text, meta } = read_buffered(200, body.as_bytes(), &CONTEXT, &b).unwrap() else { panic!("expected the text") };
        assert_eq!((text.as_unicode(), meta.len()), (Some("<Thoughts>\n\nreason\n\n</Thoughts>\n\ncaption\n\nnext"), 2),
            "an image that nothing stores leaves the text alone");

        // A call in a later item needs the original earlier parts for the model as well as the visible marker.
        let body = br#"[
            {"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"image/png","data":"YQ=="}}]}}],"usageMetadata":1},
            {"candidates":[{"content":{"parts":[{"functionCall":{"name":"lookup","args":{}}}]}}]}
        ]"#;
        let mut events = Vec::new();
        let read = read_buffered_round_reporting(200, body, &CONTEXT, &b, &mut Vec::new(), Some((&mut events, &mut || "one".into()))).unwrap();
        let GoogleRead::Round(round) = read else { panic!("expected image tool round") };
        assert_eq!(round.text.as_unicode(), Some("{{inlayeddata::one}}"));
        assert_eq!(string_of(&J::Arr(round.parts), &b).unwrap().as_unicode(),
            Some(r#"[{"inlineData":{"mimeType":"image/png","data":"YQ=="}},{"functionCall":{"name":"lookup","args":{}}}]"#));
        assert!(matches!(events.as_slice(), [BufferedEvent::Image { data, .. }, BufferedEvent::Meta(_)] if data.equals_ascii(b"YQ==")));
    }

    #[test]
    fn image_reply_keeps_events_before_failure() {
        let b = budget();
        let body = r#"[
            {"usageMetadata":1},
            {"candidates":[{"content":{"parts":[
                {"inlineData":{"mimeType":"image/png","data":"YQ=="}},
                {"inlineData":{"data":"Yg=="}}
            ]}}],"usageMetadata":2}
        ]"#;
        let mut events = Vec::new();
        let result = read_buffered_events(200, js::text(body, &b).unwrap(), &CONTEXT, &b, &mut events, &mut || "one".into());
        assert!(matches!(result, Err(BuildError::Unsupported("inline-data-response"))));
        assert!(matches!(events.as_slice(), [BufferedEvent::Meta(Meta { usage_metadata: Value::Number(1.0), .. }),
            BufferedEvent::Image { data, .. }] if data.equals_ascii(b"YQ==")), "image before error");
    }

    #[test]
    fn sound_leaves_the_text_of_a_reply_alone() {
        let b = budget();
        let sound = r#"{"inlineData":{"mimeType":"audio/wav","data":"Yg=="}}"#;
        let body = |parts: String| format!(r#"{{"candidates":[{{"content":{{"parts":[{parts}]}}}}],"usageMetadata":1}}"#);
        let read = read_buffered(200, body(format!(r#"{sound},{{"text":"Hear."}}"#)).as_bytes(), &CONTEXT, &b).unwrap();
        assert!(matches!(read, Buffered::Success { text, meta } if text.equals_ascii(b"Hear.") && meta.len() == 1));
        let read = read_buffered(200, body(sound.to_owned()).as_bytes(), &CONTEXT, &b).unwrap();
        assert!(matches!(read, Buffered::Fail { text, .. } if !contains(&text, "Yg==")), "the sound is not shown as text");
    }

    #[test]
    fn image_reply_redacts_failed_bodies() {
        let b = budget();
        let body = r#"{"candidates":[{},{"content":{"parts":[{"inlineData":{"mimeType":"image/png","data":"YQ=="}}]}}]}"#;
        let proxy = body.replace("inlineData", "inline_data").replace("mimeType", "mime_type");
        for (status, body) in [(200, body), (400, body), (200, proxy.as_str()), (400, proxy.as_str())] {
            let mut events = Vec::new();
            let result = read_buffered_events(status, js::text(body, &b).unwrap(), &CONTEXT, &b, &mut events, &mut || panic!("ignored candidate"));
            let Ok(Buffered::Fail { text, failure, .. }) = result else { panic!("expected failure") };
            assert!(events.is_empty());
            for shown in [&text, failure.sdk_message.as_ref().unwrap()] {
                assert!(!contains(shown, "YQ=="), "media omitted from diagnostics");
            }
        }
        let refusal = r#"{"error":{"message":"Unknown name \"inlineData\" at 'contents[0].parts[0].inline_data'"}}"#;
        let result = read_buffered_events(400, js::text(refusal, &b).unwrap(), &CONTEXT, &b, &mut Vec::new(), &mut || panic!("no image"));
        assert!(matches!(result, Ok(Buffered::Fail { text, .. }) if contains(&text, "contents[0].parts[0]")), "the provider's reason is shown");
    }
}
