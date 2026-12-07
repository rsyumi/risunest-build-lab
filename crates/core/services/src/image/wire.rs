//! What `globalFetch` and the WebView's `fetch` send for an image request and what they give back, and the encodings
//! the image code applies to bytes: base64, a multipart form body and `Buffer.prototype.toString`.

use crate::exchange::{HttpNeed, Need, Reply, ServiceError, Transport};
use crate::js::{json_string, lossy, response_json, thrown, to_string, units, utf16, Fault, Js, Units};
use crate::translation::header_value;
use crate::url::{href, Href, Unmodeled};
use risunest_ir::num::{to_int32, to_number};
use risunest_ir::provider::{HttpMethod, HttpRequestSpec, ResponseKind};
use risunest_ir::rng::Rng;
use risunest_ir::{json, Budget, Error, Value};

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
    /// A URL form the URL model does not serialize.
    Unmodeled,
}

/// `globalFetch(url, { body, headers })` on Tauri: a `POST` of `JSON.stringify(body)` through the HTTP plugin, or the
/// WebView's `fetch` when `usePlainFetch` is set, with `Content-Type: application/json` first and the given headers
/// over it. A URL `new URL` rejects, credentials or a header value `new Request` rejects, and a scheme `fetch` refuses
/// end in a failed result.
pub(super) fn global_fetch(url: &str, headers: &[(&str, Units)], body: &[u16], plain_fetch: bool) -> Request {
    let url = match href(url) {
        Ok(Href::Invalid) => return Request::Failed(utf16("TypeError: Invalid URL")),
        Ok(Href::Credentials) => return Request::Failed(utf16("TypeError: URL includes credentials")),
        Ok(Href::Scheme) => None,
        Ok(Href::Valid(url)) => Some(url),
        Err(Unmodeled) => return Request::Unmodeled,
    };
    let mut wire: Vec<(String, String)> = vec![("Content-Type".to_owned(), "application/json".to_owned())];
    for (name, value) in headers {
        let Some(value) = header_value(value) else { return Request::Failed(utf16("TypeError: Invalid header value")) };
        match wire.iter_mut().find(|(existing, _)| existing == name) {
            Some(entry) => entry.1 = value,
            None => wire.push(((*name).to_owned(), value)),
        }
    }
    let Some(url) = url else { return Request::Failed(utf16("TypeError: Unsupported URL scheme")) };
    let request = HttpRequestSpec { method: HttpMethod::Post, url, headers: wire, body: lossy(body).into_bytes(), response: ResponseKind::Buffered };
    let transport = if plain_fetch { Transport::WebView } else { Transport::Native };
    Request::Need(Need::Http(HttpNeed { request, transport, max_response_bytes: MAX_RESPONSE_BYTES }))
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
    Ok(Need::Http(HttpNeed { request, transport: Transport::WebView, max_response_bytes: MAX_RESPONSE_BYTES }))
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

/// `Buffer.from(bytes).toString('base64')`.
pub(super) fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let value = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        for (index, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            output.push(if index <= chunk.len() { char::from(ALPHABET[((value >> shift) & 63) as usize]) } else { '=' });
        }
    }
    output
}

/// `Buffer.from(bytes).toString()`: UTF-8 with invalid sequences replaced and a byte order mark kept.
pub(super) fn bytes_text(bytes: &[u8], budget: &Budget) -> Result<Units, Error> {
    budget.work(bytes.len() + 1)?;
    Ok(utf16(&String::from_utf8_lossy(bytes)))
}

/// `Buffer.from(value).toString()` with the `buffer` package the app installs as `Buffer`, for a value parsed from
/// JSON: text stays text (an isolated surrogate becomes U+FFFD), an array becomes one byte per element, and the other
/// values throw the package's `TypeError`.
pub(super) fn buffer_text(value: &Value, budget: &Budget) -> Result<Units, Fault> {
    let refused = |kind: &str| thrown(&format!(
        "TypeError: The first argument must be one of type string, Buffer, ArrayBuffer, Array, or Array-like Object. Received type {kind}"
    ));
    match value {
        Value::Text(text) => {
            budget.work(text.len_units() + 1)?;
            Ok(utf16(&lossy(&units(text))))
        }
        Value::Number(_) => Err(thrown("TypeError: The \"value\" argument must not be of type number. Received type number")),
        Value::Undefined => Err(refused("undefined")),
        Value::Null | Value::Object(_) => Err(refused("object")),
        Value::Bool(_) => Err(refused("boolean")),
        Value::Array(items) => {
            let mut bytes = Vec::with_capacity(items.as_slice().len());
            for item in items.as_slice() {
                let number = match item {
                    Value::Number(number) => *number,
                    Value::Bool(flag) => f64::from(u8::from(*flag)),
                    Value::Text(text) => to_number(text, budget)?,
                    other => {
                        let primitive = crate::js::text(&to_string(Js::Value(other), budget)?, budget)?;
                        to_number(&primitive, budget)?
                    }
                };
                bytes.push((to_int32(number) & 0xff) as u8);
            }
            Ok(bytes_text(&bytes, budget)?)
        }
    }
}

/// `JSON.stringify(value)` of a value parsed from JSON.
pub(super) fn json_text(value: &Value, budget: &Budget) -> Result<Units, Error> {
    Ok(json::stringify(value, budget)?.map_or_else(Vec::new, |text| units(&text)))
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
            Js::Number(number) => json_text(&Value::Number(number), budget)?,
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
    use super::{base64, boundary, multipart};
    use crate::js::utf16;
    use risunest_ir::rng::Tape;

    #[test]
    fn base64_pads_like_buffer() {
        for (input, expected) in [(&b""[..], ""), (b"f", "Zg=="), (b"fo", "Zm8="), (b"foo", "Zm9v"), (b"foob", "Zm9vYg=="), (&[0xfb, 0xff, 0xbf][..], "+/+/")] {
            assert_eq!(base64(input), expected, "{input:?}");
        }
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
