//! `requestOobaLegacy`: the same template and sampling body for buffered HTTP and WebSocket streaming.
//! Only the buffered reply is cut at the first speaker chunk.

use super::{http_failure, stop_list, LegacyServer, OobaBuffered, OobaInputs, OobaOutcome};
use crate::common::built::{finish, url_text, BuiltRequest};
use crate::common::js::{self, J};
use crate::common::jsprop::read;
use crate::common::owner::{classify, BufferedReply};
use crate::common::params;
use crate::common::BuildError;
use crate::text_completion::{field, unstringlize_chat};
use risunest_ir::chat::PromptMessage;
use risunest_ir::provider::{LlmFormat, ProviderCall};
use risunest_ir::{parse_json, Budget, Error, Text, Value};

/// Replace from the first `/api` up to the next line terminator.
fn api_url(source: &Text, path: &str, budget: &Budget) -> Result<Text, BuildError> {
    let units = js::units(source);
    let Some(at) = js::find_units(&units, &js::utf16("/api"), 0) else { return Ok(source.copy(budget)?) };
    let end = units[at..].iter().position(|&unit| matches!(unit, 10 | 13 | 0x2028 | 0x2029)).map_or(units.len(), |offset| at + offset);
    let mut output = units[..at].to_vec();
    output.extend(js::utf16(path));
    output.extend_from_slice(&units[end..]);
    Ok(js::from_units(&output, budget)?)
}

/// The body preview of a send. A stock model shows the buffered request even when the send streams, and a custom one the
/// socket address without a key.
pub fn preview(call: &ProviderCall, inputs: &OobaInputs<'_>, stream: bool, budget: &Budget) -> Result<Text, BuildError> {
    if !stream || matches!(inputs.settings.legacy_server, LegacyServer::Stock) { return Ok(build_request(call, inputs, budget)?.preview(budget)?); }
    let url = api_url(&inputs.settings.stream_url, "/api/v1/stream", budget)?;
    let headers = js::new_object();
    let body = request_body(inputs, &mut js::new_object(), budget)?;
    Ok(finish(url_text(&url), body, &headers, false, budget)?.preview(budget)?)
}

/// The buffered request.
pub fn build_request(call: &ProviderCall, inputs: &OobaInputs<'_>, budget: &Budget) -> Result<BuiltRequest, BuildError> {
    if call.model.format != LlmFormat::OobaLegacy { return Err(BuildError::Unsupported("format")); }
    let stock = || api_url(&inputs.settings.blocking_url, "/api/v1/generate", budget);
    let (url, key) = match &inputs.settings.legacy_server {
        LegacyServer::Stock => (stock()?, (!inputs.ai_model.equals_ascii(b"textgen_webui")).then_some(&inputs.settings.mancer_header)),
        LegacyServer::WithoutKey => (stock()?, None),
        LegacyServer::Custom { url, key } => (url.copy(budget)?, Some(key)),
    };
    let mut headers = js::new_object();
    if let Some(key) = key { js::set_str(&mut headers, "X-API-KEY", J::Str(key.copy(budget)?), budget)?; }
    let body = request_body(inputs, &mut headers, budget)?;
    finish(url_text(&url), body, &headers, false, budget)
}

/// The socket sends only the serialized body. HTTP credentials and additional headers stay out of the handshake.
pub struct StreamRequest {
    pub url: String,
    pub body: String,
}

pub fn build_stream_request(inputs: &OobaInputs<'_>, budget: &Budget) -> Result<StreamRequest, BuildError> {
    let url = api_url(&inputs.settings.stream_url, "/api/v1/stream", budget)?;
    let body = request_body(inputs, &mut js::new_object(), budget)?;
    let bytes = crate::common::wire::stringify(&body, budget)?.ok_or(Error::Invariant("stream-body"))?;
    let body = String::from_utf8(bytes).map_err(|_| Error::Invariant("stream-utf8"))?;
    Ok(StreamRequest { url: url_text(&url), body })
}

fn request_body(inputs: &OobaInputs<'_>, headers: &mut J, budget: &Budget) -> Result<J, BuildError> {
    let settings = inputs.settings;
    let stop = stop_list(settings, budget)?;
    let mut body = js::new_object();
    let field = |body: &mut J, name: &str| -> Result<(), BuildError> {
        let value = field(&settings.ooba, name, budget)?;
        Ok(js::set_str(body, name, value, budget)?)
    };
    js::set_str(&mut body, "max_new_tokens", J::Num(settings.max_response), budget)?;
    field(&mut body, "do_sample")?;
    js::set_str(&mut body, "temperature", J::Num(settings.temperature / 100.0), budget)?;
    for name in ["top_p", "typical_p", "repetition_penalty", "encoder_repetition_penalty", "top_k", "min_length", "no_repeat_ngram_size",
        "num_beams", "penalty_alpha", "length_penalty"] {
        field(&mut body, name)?;
    }
    js::set_str(&mut body, "early_stopping", J::Bool(false), budget)?;
    js::set_str(&mut body, "truncation_length", J::Num(inputs.max_tokens), budget)?;
    field(&mut body, "ban_eos_token")?;
    js::set_str(&mut body, "stopping_strings", stop, budget)?;
    js::set_str(&mut body, "seed", J::Num(-1.0), budget)?;
    field(&mut body, "add_bos_token")?;
    js::set_str(&mut body, "topP", J::Num(settings.top_p), budget)?;
    js::set_str(&mut body, "prompt", J::Str(inputs.prompt.copy(budget)?), budget)?;

    params::apply_additional_parameters(&mut body, headers, &settings.additional_params, budget)?;
    Ok(body)
}

pub enum StreamEvent { Text(Text), End, Ignore }

/// Decode a socket message. The caller appends each text delta to the current snapshot.
pub fn read_stream_event(message: &str, budget: &Budget) -> Result<StreamEvent, BuildError> {
    let mut value = parse_json(message, budget)?;
    let Some(Value::Text(event)) = value.get(b"event", budget)? else {
        return Err(BuildError::Thrown(js::text("Invalid stream event", budget)?));
    };
    if event.equals_ascii(b"stream_end") { return Ok(StreamEvent::End); }
    if event.equals_ascii(b"text_stream") {
        let Some(Value::Text(text)) = value.take(b"text", budget)? else {
            return Err(BuildError::Thrown(js::text("Invalid stream text", budget)?));
        };
        return Ok(StreamEvent::Text(text));
    }
    Ok(StreamEvent::Ignore)
}

/// What the reply cleanup reads: the messages after `reformater`, the character name and `getUserName()`.
pub struct ReplyContext<'a> {
    /// `language.errors.httpError`.
    pub http_error: &'a Text,
    pub formated: &'a [PromptMessage],
    /// `getCurrentCharacter()?.name ?? ''`.
    pub char_name: &'a Text,
    /// `getUserName()`.
    pub user_name: &'a Text,
}

/// Reads one buffered reply the way `globalFetch` reports it and `requestOobaLegacy` handles it. TS catches the
/// exception of an unreadable `results[0]` or a non-string `text` and fails with its message; both are declined
/// (`result-shape`, `result-text-not-text`).
pub fn read_buffered(reply: &BufferedReply<'_>, context: &ReplyContext<'_>, budget: &Budget) -> Result<OobaBuffered, BuildError> {
    let classified = classify(reply, budget)?;
    if !classified.ok { return http_failure(&classified, context.http_error, budget); }
    let data = js::from_value(classified.data(), budget)?;
    let text = read(Some(&data), "results").and_then(|results| read(results, "0")).and_then(|first| read(first, "text"))
        .map_err(|_| BuildError::Unsupported("result-shape"))?;
    let text = match text {
        None | Some(J::Null) | Some(J::Undefined) => js::text("", budget)?,
        Some(J::Str(text)) => text.copy(budget)?,
        Some(_) => return Err(BuildError::Unsupported("result-text-not-text")),
    };
    let cleaned = unstringlize_chat(&text, context.formated, context.char_name, context.user_name, budget)?;
    Ok(OobaBuffered { result: OobaOutcome::Success(cleaned), failure: None, finish: None })
}
