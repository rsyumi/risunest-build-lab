//! What `globalFetch` and the WebView's `fetch` send for an image request and what they give back, and the encodings
//! the image code applies to bytes: base64, a multipart form body and `Buffer.prototype.toString`.

use crate::exchange::{HttpNeed, Need, Reply, ServiceError, Transport};
use crate::js::{json_string, lossy, response_json, thrown, to_string, units, utf16, Fault, Held, Js, Units};
use crate::translation::{fetch_url, header_value, FetchUrl};
use risunest_ir::num::{to_int32, to_number};
use risunest_ir::provider::{HttpMethod, HttpRequestSpec, ResponseKind};
use risunest_ir::rng::Rng;
use risunest_ir::{json, Budget, Charge, Error, Text, Value};

/// The largest response body an image request accepts: a base64 image inside JSON is about four thirds of the image.
pub(super) const MAX_RESPONSE_BYTES: u64 = 128 << 20;

/// What `globalFetch` resolves to: `ok` and `data`, which is the parsed JSON or the text of what failed.
pub(super) struct Fetched {
    pub ok: bool,
    pub data: Value,
}

/// A request `globalFetch` sends, or the `data` of the failed result it returns without sending one.
pub(super) enum Request {
    Need(Need),
    Failed(Units),
}

/// `globalFetch(url, { body, headers })` on Tauri: a `POST` of `JSON.stringify(body)` through the HTTP plugin, or the
/// WebView's `fetch` when `usePlainFetch` is set, with `Content-Type: application/json` first and the given headers
/// over it. A URL `new URL` rejects, credentials or a header value `new Request` rejects, and a scheme `fetch` refuses
/// end in a failed result.
pub(super) fn global_fetch(url: &str, headers: &[(&str, Units)], body: &[u16], plain_fetch: bool, budget: &Budget) -> Result<Request, Error> {
    let url = match fetch_url(url, budget)? {
        FetchUrl::Failed(error) => return Ok(Request::Failed(utf16(error))),
        FetchUrl::Refused => None,
        FetchUrl::Send(url) => Some(url),
    };
    let mut wire: Vec<(String, String)> = vec![("Content-Type".to_owned(), "application/json".to_owned())];
    for (name, value) in headers {
        let Some(value) = header_value(value) else { return Ok(Request::Failed(utf16("TypeError: Invalid header value"))) };
        match wire.iter_mut().find(|(existing, _)| existing == name) {
            Some(entry) => entry.1 = value,
            None => wire.push(((*name).to_owned(), value)),
        }
    }
    let Some(url) = url else { return Ok(Request::Failed(utf16("TypeError: Unsupported URL scheme"))) };
    let request = HttpRequestSpec { method: HttpMethod::Post, url, headers: wire, body: lossy(body).into_bytes(), response: ResponseKind::Buffered };
    let transport = if plain_fetch { Transport::WebView } else { Transport::Native };
    Ok(Request::Need(Need::Http(HttpNeed { request, transport, max_response_bytes: MAX_RESPONSE_BYTES, read_body: crate::exchange::ReadBody::Always, idle_timeout_ms: None })))
}

/// The result `globalFetch` resolves to for the reply: a body that is not JSON, or a request that did not complete,
/// is a failed result whose `data` is the error's text.
pub(super) fn fetched(reply: Reply, budget: &Budget) -> Result<Fetched, Fault> {
    match reply {
        Reply::Http(response) => {
            let ok = (200..=299).contains(&response.status);
            match response_json(&response.body, budget) {
                Ok(data) => Ok(Fetched { ok, data }),
                Err(Fault::Thrown(error)) => Ok(Fetched { ok: false, data: Value::Text(crate::js::text(&error, budget)?) }),
                Err(stop) => Err(stop),
            }
        }
        Reply::Failed { error } => Ok(Fetched { ok: false, data: Value::Text(error) }),
        _ => Err(ServiceError::Protocol("image-reply").into()),
    }
}

/// The `data` of a `globalFetch` result with `rawResponse: true`.
pub(super) enum RawData {
    /// The body, whatever the status.
    Bytes(Vec<u8>),
    /// The text of what failed when no response came.
    Text(Units),
}

/// What `globalFetch` with `rawResponse: true` resolves to for the reply.
pub(super) fn raw_fetched(reply: Reply) -> Result<(bool, RawData), Fault> {
    match reply {
        Reply::Http(response) => Ok(((200..=299).contains(&response.status), RawData::Bytes(response.body))),
        Reply::Failed { error } => Ok((false, RawData::Text(units(&error)))),
        _ => Err(ServiceError::Protocol("image-reply").into()),
    }
}

/// `fetch(url, { body: formData, headers, method: 'POST' })` in the WebView: the header values as `new Request` takes
/// them, then the multipart body with a boundary drawn as Blink draws one, and the `Content-Type` the body brings.
pub(super) fn form_fetch(url: &str, headers: &[(&str, Units)], entries: &[(&str, Units)], rng: &mut dyn Rng, budget: &Budget) -> Result<Need, Fault> {
    let mut wire = Vec::with_capacity(headers.len() + 1);
    for (name, value) in headers {
        let Some(value) = header_value(value) else { return Err(thrown("TypeError: Invalid header value")) };
        wire.push(((*name).to_owned(), value));
    }
    let boundary = boundary(rng)?;
    let body = multipart(entries, &boundary);
    budget.work(body.len() + 1)?;
    wire.push(("content-type".to_owned(), format!("multipart/form-data; boundary={boundary}")));
    let request = HttpRequestSpec { method: HttpMethod::Post, url: url.to_owned(), headers: wire, body, response: ResponseKind::Buffered };
    Ok(Need::Http(HttpNeed { request, transport: Transport::WebView, max_response_bytes: MAX_RESPONSE_BYTES, read_body: crate::exchange::ReadBody::Always, idle_timeout_ms: None }))
}

/// The characters Blink draws a multipart boundary from; `A` and `B` appear twice, as there.
const BOUNDARY_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789AB";

/// `----WebKitFormBoundary` and sixteen characters, each picked by one draw.
pub(super) fn boundary(rng: &mut dyn Rng) -> Result<String, Error> {
    let mut boundary = String::from("----WebKitFormBoundary");
    for _ in 0..16 {
        let index = ((rng.random()? * 64.0) as usize).min(63);
        boundary.push(char::from(BOUNDARY_ALPHABET[index]));
    }
    Ok(boundary)
}

/// The `multipart/form-data` encoding of text entries: each value as a scalar value string (an isolated surrogate is
/// U+FFFD) with every line break as CRLF, in UTF-8. The names are fixed ASCII without quotes or line breaks.
pub(super) fn multipart(entries: &[(&str, Units)], boundary: &str) -> Vec<u8> {
    let mut body = String::new();
    for (name, value) in entries {
        body.push_str(&format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n"));
        let value = lossy(value);
        let mut characters = value.chars().peekable();
        while let Some(character) = characters.next() {
            match character {
                '\r' => {
                    if characters.peek() == Some(&'\n') { characters.next(); }
                    body.push_str("\r\n");
                }
                '\n' => body.push_str("\r\n"),
                other => body.push(other),
            }
        }
        body.push_str("\r\n");
    }
    body.push_str(&format!("--{boundary}--\r\n"));
    body.into_bytes()
}

/// `Buffer.from(bytes).toString('base64')`, appended to `output`.
pub(super) fn base64(bytes: &[u8], output: &mut Units) {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    output.reserve(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let value = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        for (index, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            output.push(u16::from(if index <= chunk.len() { ALPHABET[((value >> shift) & 63) as usize] } else { b'=' }));
        }
    }
}

/// `Buffer.from(bytes).toString()` with the `buffer` package's UTF-8 decoder: each byte that does not start a
/// well-formed sequence becomes U+FFFD on its own, and a byte order mark is kept. The text, at most one unit per byte, is
/// charged to `held` before it is built.
pub(super) fn bytes_text(held: &mut Held, bytes: &[u8], budget: &Budget) -> Result<Units, Error> {
    held.charge(bytes.len(), budget)?;
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let first = bytes[index];
        let length = match first { 0xf0..=0xff => 4, 0xe0..=0xef => 3, 0xc0..=0xdf => 2, _ => 1 };
        let point = match bytes.get(index + 1..index + length) {
            None => None,
            Some(_) if length == 1 => (first < 0x80).then_some(u32::from(first)),
            Some(tail) if tail.iter().all(|&byte| byte & 0xc0 == 0x80) => {
                let point = tail.iter().fold(u32::from(first & [0, 0x1f, 0xf, 0xf][length - 1]), |point, &byte| point << 6 | u32::from(byte & 0x3f));
                let valid = match length { 2 => point > 0x7f, 3 => point > 0x7ff && !(0xd800..=0xdfff).contains(&point), _ => point > 0xffff && point < 0x11_0000 };
                valid.then_some(point)
            }
            Some(_) => None,
        };
        match point.and_then(char::from_u32) {
            Some(character) => {
                output.extend_from_slice(character.encode_utf16(&mut [0; 2]));
                index += length;
            }
            None => {
                output.push(0xfffd);
                index += 1;
            }
        }
    }
    Ok(output)
}

const REFUSED: &str = "TypeError: The first argument must be one of type string, Buffer, ArrayBuffer, Array, or Array-like Object. Received type ";

/// `Buffer.from(value).toString()` with the `buffer` package (6.0.3) the app installs as `Buffer`, for a value parsed
/// from JSON. Text stays text, with an isolated surrogate as U+FFFD. An own `valueOf` member is called first. An array,
/// an object with a `length` member, and an object with `type: 'Buffer'` and an array `data` are read as array-like:
/// each element `& 255`, a missing one 0, and a `length` that is not a number gives no bytes. Other values throw the
/// package's `TypeError`. An object the package reads as a buffer (`_isBuffer: true`) or as an `ArrayBuffer` (a
/// `constructor` named like one, on the object or its `buffer` member) is not modelled and throws the object `TypeError`.
pub(super) fn buffer_text(held: &mut Held, value: &Value, budget: &Budget) -> Result<Units, Fault> {
    let refused = |kind: &str| thrown(&format!("{REFUSED}{kind}"));
    budget.work(1)?;
    match value {
        Value::Text(text) => {
            held.charge(text.len_units(), budget)?;
            let mut output = Vec::with_capacity(text.len_units());
            // The package's encoder drops a lead surrogate that ends the text right after another lead.
            let lead = |unit: &u16| (0xd800..=0xdbff).contains(unit);
            let last: Vec<u16> = text.units().skip(text.len_units().saturating_sub(2)).collect();
            let dropped = usize::from(last.len() == 2 && last.iter().all(lead));
            for item in char::decode_utf16(text.units().take(text.len_units() - dropped)) {
                output.extend_from_slice(item.unwrap_or(char::REPLACEMENT_CHARACTER).encode_utf16(&mut [0; 2]));
            }
            Ok(output)
        }
        Value::Number(_) => Err(thrown("TypeError: The \"value\" argument must not be of type number. Received type number")),
        Value::Undefined => Err(refused("undefined")),
        Value::Null => Err(refused("object")),
        Value::Bool(_) => Err(refused("boolean")),
        Value::Array(items) => array_text(held, items.as_slice(), budget),
        Value::Object(members) => {
            let buffer = value.get(b"buffer", budget)?;
            if array_buffer_like(value, budget)? || buffer.map_or(Ok(false), |buffer| array_buffer_like(buffer, budget))? {
                return Err(refused("object"));
            }
            if let Some(own) = value.get(b"valueOf", budget)? {
                if own.truthy() { return Err(thrown("TypeError: value.valueOf is not a function")); }
                if !matches!(own, Value::Null) { return buffer_text(held, own, budget); }
            }
            if matches!(value.get(b"_isBuffer", budget)?, Some(Value::Bool(true))) { return Err(refused("object")); }
            if let Some(length) = value.get(b"length", budget)? {
                let length = match length { Value::Number(length) if !length.is_nan() => *length, _ => return Ok(Vec::new()) };
                if length >= f64::from(0x7fff_ffff_u32) {
                    return Err(thrown("RangeError: Attempt to allocate Buffer larger than maximum size: 0x7fffffff bytes"));
                }
                let (mut bytes, _charge) = zeroed(if length < 0.0 { 0 } else { length as usize }, budget)?;
                for (key, item) in members.as_slice() {
                    budget.work(1)?;
                    if let Some(index) = array_index(key).filter(|&index| index < bytes.len()) { bytes[index] = element_byte(item, budget)?; }
                }
                return Ok(bytes_text(held, &bytes, budget)?);
            }
            if let (Some(Value::Text(kind)), Some(Value::Array(data))) = (value.get(b"type", budget)?, value.get(b"data", budget)?) {
                if kind.equals_ascii(b"Buffer") { return array_text(held, data.as_slice(), budget); }
            }
            Err(refused("object"))
        }
    }
}

/// `isInstance(value, ArrayBuffer)` of the package for a parsed value: a `constructor` member whose `name` member names
/// an `ArrayBuffer` or a `SharedArrayBuffer`.
fn array_buffer_like(value: &Value, budget: &Budget) -> Result<bool, Error> {
    let Some(constructor) = value.get(b"constructor", budget)? else { return Ok(false) };
    Ok(matches!(constructor.get(b"name", budget)?, Some(Value::Text(name)) if name.equals_ascii(b"ArrayBuffer") || name.equals_ascii(b"SharedArrayBuffer")))
}

/// `length` zero bytes, charged before they are allocated; the charge lasts as long as it is kept.
fn zeroed(length: usize, budget: &Budget) -> Result<(Vec<u8>, Charge), Error> {
    budget.work(length + 1)?;
    let charge = budget.reserve_owned(length)?;
    Ok((vec![0; length], charge))
}

/// The package's `fromArrayLike` for an array, then `toString`.
fn array_text(held: &mut Held, items: &[Value], budget: &Budget) -> Result<Units, Fault> {
    let (mut bytes, _charge) = zeroed(items.len(), budget)?;
    for (byte, item) in bytes.iter_mut().zip(items) { *byte = element_byte(item, budget)?; }
    Ok(bytes_text(held, &bytes, budget)?)
}

/// `element & 255`, the byte `fromArrayLike` stores.
fn element_byte(item: &Value, budget: &Budget) -> Result<u8, Fault> {
    let number = match item {
        Value::Number(number) => *number,
        Value::Bool(flag) => f64::from(u8::from(*flag)),
        Value::Text(text) => to_number(text, budget)?,
        other => {
            let primitive = crate::js::text(&to_string(Js::Value(other), budget)?, budget)?;
            to_number(&primitive, budget)?
        }
    };
    Ok((to_int32(number) & 0xff) as u8)
}

/// The index a member key names, when the key is `String(index)`.
fn array_index(key: &Text) -> Option<usize> {
    let digits: String = key.units().map(|unit| char::from_u32(u32::from(unit)).filter(char::is_ascii_digit)).collect::<Option<_>>()?;
    if digits.is_empty() || digits.len() > 10 || (digits.len() > 1 && digits.starts_with('0')) { return None; }
    digits.parse().ok()
}

/// `JSON.stringify(value)` of a value parsed from JSON, charged to `held` before the copy is built.
pub(super) fn json_text(held: &mut Held, value: &Value, budget: &Budget) -> Result<Units, Error> {
    let Some(text) = json::stringify(value, budget)? else { return Ok(Vec::new()) };
    held.text(&text, budget)
}

/// `prefix + String(value)` as units the machine keeps, charged to `held` before they are built: a response can carry
/// a string close to the response bound.
pub(super) fn kept(held: &mut Held, prefix: &[u16], value: Js<'_>, budget: &Budget) -> Result<Units, Fault> {
    let converted: Text;
    let text = match value {
        Js::Value(Value::Text(text)) => text,
        Js::Value(value) => {
            converted = value.to_text(budget).map_err(|error| match error {
                Error::Type { .. } => thrown("TypeError: Cannot convert object to primitive value"),
                other => Fault::from(other),
            })?;
            &converted
        }
        other => {
            converted = crate::js::text(&to_string(other, budget)?, budget)?;
            &converted
        }
    };
    let length = prefix.len() + text.len_units();
    held.charge(length, budget)?;
    let mut output = Vec::with_capacity(length);
    output.extend_from_slice(prefix);
    output.extend(text.units());
    Ok(output)
}

/// A JSON object literal written member by member in source order; `undefined` members are left out, as
/// `JSON.stringify` leaves them out.
pub(super) struct Body {
    output: Units,
    empty: bool,
}

impl Body {
    pub(super) fn new() -> Self { Self { output: utf16("{"), empty: true } }

    fn key(&mut self, key: &str) {
        if !self.empty { self.output.push(u16::from(b',')); }
        self.empty = false;
        self.output.extend(utf16(&format!("\"{key}\":")));
    }

    pub(super) fn text(&mut self, key: &str, value: &[u16], budget: &Budget) -> Result<(), Error> {
        self.key(key);
        json_string(value, &mut self.output, budget)
    }

    /// A member whose JSON text is fixed.
    pub(super) fn raw(&mut self, key: &str, json: &str) {
        self.key(key);
        self.output.extend(utf16(json));
    }

    pub(super) fn value(&mut self, key: &str, value: Js<'_>, budget: &Budget) -> Result<(), Error> {
        let text = match value {
            Js::Undefined => return Ok(()),
            Js::Value(value) => match json::stringify(value, budget)? {
                Some(text) => units(&text),
                None => return Ok(()),
            },
            Js::Number(number) => json::stringify(&Value::Number(number), budget)?.map_or_else(Vec::new, |text| units(&text)),
            Js::Unit(unit) => {
                let mut quoted = Vec::new();
                json_string(&[unit], &mut quoted, budget)?;
                quoted
            }
        };
        budget.work(text.len() + 1)?;
        self.key(key);
        self.output.extend(text);
        Ok(())
    }

    pub(super) fn object(&mut self, key: &str, inner: Body) {
        self.key(key);
        self.output.extend(inner.finish());
    }

    /// A member holding an array of one object.
    pub(super) fn single(&mut self, key: &str, inner: Body) {
        self.key(key);
        self.output.push(u16::from(b'['));
        self.output.extend(inner.finish());
        self.output.push(u16::from(b']'));
    }

    pub(super) fn finish(mut self) -> Units {
        self.output.push(u16::from(b'}'));
        self.output
    }
}

#[cfg(test)]
mod tests {
    use super::{base64, boundary, global_fetch, multipart, Request};
    use crate::js::{lossy, utf16, Units};
    use risunest_ir::rng::Tape;
    use risunest_ir::{Budget, Limits};
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    #[test]
    fn base64_pads_like_buffer() {
        for (input, expected) in [(&b""[..], ""), (b"f", "Zg=="), (b"fo", "Zm8="), (b"foo", "Zm9v"), (b"foob", "Zm9vYg=="), (&[0xfb, 0xff, 0xbf][..], "+/+/")] {
            let mut output = Vec::new();
            base64(input, &mut output);
            assert_eq!(lossy(&output), expected, "{input:?}");
        }
    }

    // `new URL` runs first, then `new Request` checks credentials and header values, then `fetch` refuses the scheme.
    #[test]
    fn global_fetch_fails_in_the_platform_order() {
        let b = Budget::new(Limits { max_owned_bytes: 1 << 24, max_json_bytes: 1 << 20, max_text_units: 1 << 20, max_values: 1 << 16, max_depth: 64, max_work: 1 << 30 },
            Arc::new(AtomicBool::new(false))).unwrap();
        let invalid = [("Authorization", utf16("키"))];
        let outcome = |url: &str, headers: &[(&str, Units)]| match global_fetch(url, headers, &[], false, &b).unwrap() {
            Request::Failed(message) => lossy(&message),
            Request::Need(_) => "need".to_owned(),
        };
        assert_eq!(outcome("not a url", &invalid), "TypeError: Invalid URL");
        assert_eq!(outcome("http://user:pass@127.0.0.1:7860/", &invalid), "TypeError: URL includes credentials");
        assert_eq!(outcome("localhost:7860/sdapi", &invalid), "TypeError: Invalid header value");
        assert_eq!(outcome("localhost:7860/sdapi", &[]), "TypeError: Unsupported URL scheme");
        assert_eq!(outcome("http://127.0.0.1:7860/", &[]), "need");
    }

    // The framing is the HTML multipart/form-data encoding the WebView applies; the boundary draws are this module's.
    #[test]
    fn multipart_framing_for_a_fixed_tape() {
        let mut tape = Tape::new(vec![0.0, 0.999, 0.5, 0.25, 0.75, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.984375]);
        let boundary = boundary(&mut tape).unwrap();
        assert_eq!(boundary, "----WebKitFormBoundaryABgQwAAAAAAAAAAB");
        assert_eq!(tape.consumed(), 16);
        let mut prompt = utf16("a\nb\rc\r\nd ");
        prompt.push(0xd800);
        let body = multipart(&[("prompt", prompt), ("model", utf16(""))], &boundary);
        assert_eq!(String::from_utf8(body).unwrap(), concat!(
            "------WebKitFormBoundaryABgQwAAAAAAAAAAB\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\na\r\nb\r\nc\r\nd \u{fffd}\r\n",
            "------WebKitFormBoundaryABgQwAAAAAAAAAAB\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n\r\n",
            "------WebKitFormBoundaryABgQwAAAAAAAAAAB--\r\n",
        ));
    }
}
