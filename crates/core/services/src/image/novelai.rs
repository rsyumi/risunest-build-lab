//! The `novelai` branch of `generateAIImage`: one request built from the stored NovelAI settings, after the character's
//! image is read for a character reference or for image to image ([`Need::ReadAsset`]) and the reference is
//! letterboxed by the host ([`Need::Letterbox`]). The reply is an archive whose first image the host takes out
//! ([`Need::ArchiveImage`]).
//!
//! The seeds are lodash's `random(0, 2**32 - 1)`, drawn twice from the session's random source as `Math.random`, and
//! image to image draws `random(0, 1e9)` for a seed TypeScript never sends. Everything before the request runs outside
//! TypeScript's `try`, so a failed read of the character's image or a throwing read of the vibe data rejects the call;
//! from the request on, a failure is alerted and the call returns `false`. Where the reference image does not load,
//! TypeScript never settles; this machine goes on with the image it had, as the `catch` around the canvas does for
//! every other failure there.

#[cfg(test)]
mod replay;

use super::wire::{base64, buffer_text, bytes_text, fetched, global_fetch, raw_fetched, Body, RawData, Request, MAX_RESPONSE_BYTES};
use super::{is, stored_string, Finish, Flow, Generation, Orientation, Session, Waiting};
use crate::exchange::{Need, Reply, ServiceError};
use crate::js::{self, json_string, lossy, read, thrown, to_string, units, utf16, Fault, Js, Units};
use risunest_ir::budget::Charge;
use risunest_ir::chat::AssetRef;
use risunest_ir::num::to_number;
use risunest_ir::{json, Budget, Error, Text, Value};

/// The side of the square the character reference is drawn on.
const REFERENCE_SIDE: u32 = 1472;

/// A width or height of the request: the stored `NAIImgConfig` field, or the number `applyImageOrientation` gave.
#[derive(Clone, Copy)]
enum Dimension { Stored(&'static str), Number(f64) }

/// A `base64img`: text TypeScript computed, or a stored `NAIImgConfig` field as stored.
pub(super) enum Image { Text(Units), Stored(&'static str) }

/// Which `NAIImgModel.includes(...)` checks hold.
#[derive(Clone, Copy)]
struct Family { v3: bool, v3_or_2: bool, v4_full: bool, v4_curated: bool, v45_full: bool, v45_curated: bool }

/// What the branch has computed before the needs that precede the request.
pub(super) struct Draft {
    prompt: Units,
    width: Dimension,
    height: Dimension,
    family: Family,
    seed: f64,
    extra_noise_seed: f64,
    /// `skip_cfg_above_sigma`, `null` while `None`.
    skip_cfg: Option<f64>,
    /// The JSON of the vibe encoding and strength pushed onto the reference arrays.
    vibe: Option<(Units, Units)>,
    reference: Option<Image>,
    characters: Characters,
    /// The owned bytes of `prompt`, `vibe` and `characters`, charged once the draft waits on a need.
    kept: Option<Charge>,
}

impl Draft {
    /// Charges the copies the draft keeps while the branch waits on a need; a draft charged before keeps its charge.
    fn keep(&mut self, budget: &Budget) -> Result<(), Error> {
        if self.kept.is_none() {
            let characters = [&self.characters.positive, &self.characters.negative, &self.characters.prompts];
            let units = self.prompt.len() + self.vibe.as_ref().map_or(0, |(encoding, strength)| encoding.len() + strength.len())
                + characters.into_iter().flatten().map(Vec::len).sum::<usize>();
            budget.work(units + 1)?;
            self.kept = Some(budget.reserve_owned(units.saturating_mul(2))?);
        }
        Ok(())
    }
}

/// `buildNAICharacterPrompts`: the JSON of each character in the three lists that hold it.
struct Characters { use_coords: bool, positive: Vec<Units>, negative: Vec<Units>, prompts: Vec<Units> }

/// A coordinate as NovelAI takes it. Anything but a finite number is `0`, where both at `0` leave the placement to it.
fn position(value: Js<'_>) -> f64 {
    match value { Js::Value(Value::Number(number)) if number.is_finite() => number.clamp(0.0, 0.9), _ => 0.0 }
}

fn characters(given: &Value, use_coords: Option<bool>, budget: &Budget) -> Result<Characters, Fault> {
    let given = given.array().unwrap_or_default();
    let mut built = Characters { use_coords: false, positive: Vec::new(), negative: Vec::new(), prompts: Vec::new() };
    let mut placed = false;
    for character in given {
        // `c?.key`, where `null` reads as nothing given.
        let field = |key: &str| -> Result<Js<'_>, Fault> {
            if matches!(character, Value::Null | Value::Undefined) { return Ok(Js::Undefined); }
            read(Js::Value(character), key, budget)
        };
        let (x, y) = (position(field("x")?), position(field("y")?));
        placed |= x != 0.0 || y != 0.0;
        let prompt = match field("prompt")? {
            Js::Undefined | Js::Value(Value::Null | Value::Undefined) => Vec::new(),
            prompt => weighted(&prompt.string().ok_or_else(|| thrown("TypeError: s.replaceAll is not a function"))?, budget)?,
        };
        let negative = match field("negative")? { Js::Undefined | Js::Value(Value::Null | Value::Undefined) => None, negative => Some(negative) };
        let uc = |body: &mut Body, key: &str| match negative {
            Some(negative) => body.value(key, negative, budget),
            None => body.text(key, &[], budget),
        };
        let center = || -> Result<Body, Fault> {
            let mut center = Body::new();
            center.value("x", Js::Number(x), budget)?;
            center.value("y", Js::Number(y), budget)?;
            Ok(center)
        };
        let mut positive = Body::new();
        positive.text("char_caption", &prompt, budget)?;
        positive.single("centers", center()?);
        built.positive.push(positive.finish());
        let mut caption = Body::new();
        uc(&mut caption, "char_caption")?;
        caption.single("centers", center()?);
        built.negative.push(caption.finish());
        let mut entry = Body::new();
        entry.text("prompt", &prompt, budget)?;
        uc(&mut entry, "uc")?;
        entry.object("center", center()?);
        entry.raw("enabled", "true");
        built.prompts.push(entry.finish());
    }
    built.use_coords = use_coords.unwrap_or(placed);
    Ok(built)
}

enum Action {
    Generate,
    ImageToImage(Image),
    /// Image to image without an image: TypeScript sends the empty `reqlist`, so no body, no key and no `rawResponse`.
    Empty,
}

/// The need the branch waits on.
pub(super) enum Progress {
    ReferenceAsset(Draft),
    Letterbox(Draft, Image),
    SourceAsset(Draft),
    Fetch { raw: bool },
    Archive,
}

/// The `db.NAIImgModel.includes(...)` checks: a substring check on a string, an element check on an array, and a
/// `TypeError` for anything else.
fn family(model: Js<'_>, budget: &Budget) -> Result<Family, Fault> {
    let includes: Box<dyn Fn(&str) -> bool + '_> = match model {
        Js::Value(Value::Text(text)) => {
            budget.work(text.len_units().saturating_mul(7) + 1)?;
            let text = units(text);
            Box::new(move |needle| {
                let needle = utf16(needle);
                text.windows(needle.len()).any(|window| window == needle)
            })
        }
        Js::Value(Value::Array(items)) => {
            budget.work(items.as_slice().len().saturating_mul(7) + 1)?;
            Box::new(move |needle| items.as_slice().iter().any(|item| matches!(item, Value::Text(text) if text.equals_ascii(needle.as_bytes()))))
        }
        Js::Undefined | Js::Value(Value::Undefined) => return Err(thrown("TypeError: Cannot read properties of undefined (reading 'includes')")),
        Js::Value(Value::Null) => return Err(thrown("TypeError: Cannot read properties of null (reading 'includes')")),
        _ => return Err(thrown("TypeError: db.NAIImgModel.includes is not a function")),
    };
    let v3 = includes("nai-diffusion-3") || includes("nai-diffusion-furry-3");
    Ok(Family {
        v3,
        v3_or_2: v3 || includes("nai-diffusion-2"),
        v4_full: includes("nai-diffusion-4-full"),
        v4_curated: includes("nai-diffusion-4-curated"),
        v45_full: includes("nai-diffusion-4-5-full"),
        v45_curated: includes("nai-diffusion-4-5-curated"),
    })
}

/// `text.replaceAll(from, to)` for a nonempty `from`.
fn replace_all(text: &[u16], from: &[u16], to: &[u16]) -> Units {
    let mut output = Vec::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        if text[index..].starts_with(from) {
            output.extend_from_slice(to);
            index += from.len();
        } else {
            output.push(text[index]);
            index += 1;
        }
    }
    output
}

/// NovelAI's weighting: `(` and `)` become braces, and an escaped `\(` or `\)` becomes the plain parenthesis.
fn weighted(prompt: &[u16], budget: &Budget) -> Result<Units, Error> {
    budget.work(prompt.len().saturating_mul(6) + 1)?;
    let mut text = prompt.to_vec();
    for (from, to) in [("\\(", "\u{2667}"), ("\\)", "\u{2664}"), ("(", "{"), (")", "}"), ("\u{2667}", "("), ("\u{2664}", ")")] {
        text = replace_all(&text, &utf16(from), &utf16(to));
    }
    Ok(text)
}

/// lodash `random(0, upper)` for an integer `upper`: `floor(Math.random() * (upper + 1))`.
fn lodash_random(session: &mut Session, upper: f64) -> Result<f64, Error> {
    Ok((session.rng.random()? * (upper + 1.0)).floor())
}

/// `ToNumber(value)`: an array or object through its string form, which throws for an object with its own `toString`.
fn number(value: Js<'_>, budget: &Budget) -> Result<f64, Fault> {
    Ok(match value {
        Js::Undefined | Js::Value(Value::Undefined) => f64::NAN,
        Js::Value(Value::Null) => 0.0,
        Js::Value(Value::Bool(flag)) => f64::from(u8::from(*flag)),
        Js::Value(Value::Number(number)) => *number,
        Js::Number(number) => number,
        Js::Value(Value::Text(text)) => to_number(text, budget)?,
        Js::Unit(_) | Js::Value(Value::Array(_) | Value::Object(_)) => to_number(&js::text(&to_string(value, budget)?, budget)?, budget)?,
    })
}

/// `Math.max` and `Math.min` of two numbers: `NaN` when either is.
fn max(a: f64, b: f64) -> f64 { if a.is_nan() || b.is_nan() { f64::NAN } else { a.max(b) } }
fn min(a: f64, b: f64) -> f64 { if a.is_nan() || b.is_nan() { f64::NAN } else { a.min(b) } }

fn ascii(key: &[u16]) -> Option<String> {
    key.iter().all(|&unit| unit < 0x80).then(|| key.iter().map(|&unit| char::from(unit as u8)).collect())
}

/// `base[key]` for a key that may be any text.
fn member<'a>(base: Js<'a>, key: &[u16], budget: &Budget) -> Result<Js<'a>, Fault> {
    if let Some(key) = ascii(key) { return read(base, &key, budget); }
    match base {
        Js::Undefined | Js::Value(Value::Undefined | Value::Null) => {
            let what = if matches!(base, Js::Value(Value::Null)) { "null" } else { "undefined" };
            Err(thrown(&format!("TypeError: Cannot read properties of {what} (reading '{}')", lossy(key))))
        }
        Js::Value(Value::Object(members)) => {
            for (name, value) in members.as_slice() {
                budget.work(name.len_units().min(key.len()) + 1)?;
                if name.units().eq(key.iter().copied()) { return Ok(Js::Value(value)); }
            }
            Ok(Js::Undefined)
        }
        _ => Ok(Js::Undefined),
    }
}

/// `Object.keys(value)` of a truthy stored value.
fn own_keys(value: Js<'_>, budget: &Budget) -> Result<Vec<Units>, Error> {
    let indices = |count: usize| -> Result<Vec<Units>, Error> {
        budget.work(count + 1)?;
        Ok((0..count).map(|index| utf16(&index.to_string())).collect())
    };
    match value {
        Js::Value(Value::Object(members)) => {
            budget.work(members.as_slice().len() + 1)?;
            Ok(members.as_slice().iter().map(|(name, _)| units(name)).collect())
        }
        Js::Value(Value::Array(items)) => indices(items.as_slice().len()),
        Js::Value(Value::Text(text)) => indices(text.len_units()),
        Js::Unit(_) => indices(1),
        _ => Ok(Vec::new()),
    }
}

/// `a === b` for values read from the stored database: two objects are never the same object there.
fn strict_equals(a: Js<'_>, b: Js<'_>) -> bool {
    enum Scalar { Undefined, Null, Bool(bool), Number(f64), Text(Units), Object }
    fn scalar(value: Js<'_>) -> Scalar {
        match value {
            Js::Undefined | Js::Value(Value::Undefined) => Scalar::Undefined,
            Js::Value(Value::Null) => Scalar::Null,
            Js::Value(Value::Bool(flag)) => Scalar::Bool(*flag),
            Js::Value(Value::Number(number)) => Scalar::Number(*number),
            Js::Number(number) => Scalar::Number(number),
            Js::Value(Value::Text(text)) => Scalar::Text(units(text)),
            Js::Unit(unit) => Scalar::Text(vec![unit]),
            Js::Value(Value::Array(_) | Value::Object(_)) => Scalar::Object,
        }
    }
    match (scalar(a), scalar(b)) {
        (Scalar::Undefined, Scalar::Undefined) | (Scalar::Null, Scalar::Null) => true,
        (Scalar::Bool(a), Scalar::Bool(b)) => a == b,
        (Scalar::Number(a), Scalar::Number(b)) => a == b,
        (Scalar::Text(a), Scalar::Text(b)) => a == b,
        _ => false,
    }
}

/// `JSON.stringify` of an array element, where `undefined` is `null`.
fn element(value: Js<'_>, budget: &Budget) -> Result<Units, Error> {
    Ok(match value {
        Js::Undefined => utf16("null"),
        Js::Value(value) => json::stringify(value, budget)?.map_or_else(|| utf16("null"), |text| units(&text)),
        Js::Number(number) => json::stringify(&Value::Number(number), budget)?.map_or_else(|| utf16("null"), |text| units(&text)),
        Js::Unit(unit) => {
            let mut quoted = Vec::new();
            json_string(&[unit], &mut quoted, budget)?;
            quoted
        }
    })
}

/// A JSON array of the given element texts.
fn list(elements: &[&Units]) -> String {
    let mut output = String::from("[");
    for (index, element) in elements.iter().enumerate() {
        if index != 0 { output.push(','); }
        output.push_str(&lossy(element));
    }
    output.push(']');
    output
}

/// The infra standard's forgiving-base64 decode.
fn forgiving_base64(input: &[u8]) -> Option<Vec<u8>> {
    let mut data: Vec<u8> = input.iter().copied().filter(|byte| !matches!(byte, b'\t' | b'\n' | 0x0c | b'\r' | b' ')).collect();
    if data.len() % 4 == 0 {
        if data.ends_with(b"==") { data.truncate(data.len() - 2); } else if data.ends_with(b"=") { data.truncate(data.len() - 1); }
    }
    if data.len() % 4 == 1 { return None; }
    let mut output = Vec::with_capacity(data.len() / 4 * 3 + 2);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for byte in data {
        let digit = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(digit);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(output)
}

/// The bytes the WebView's `fetch` gives for `data:image/png;base64,${text}`, `None` where it fails. The URL parser
/// drops trailing C0 controls and spaces, then every tab and line break, and the fragment; the data URL processor
/// percent-decodes the rest and decodes it as forgiving base64, which skips ASCII whitespace.
fn data_url_bytes(text: &[u16], budget: &Budget) -> Result<Option<Vec<u8>>, Error> {
    budget.work(text.len().saturating_mul(3) + 1)?;
    let source = lossy(text);
    let mut body = Vec::with_capacity(source.len());
    for character in source.trim_end_matches(|character: char| character <= ' ').chars() {
        match character {
            '\t' | '\n' | '\r' => {}
            '#' => break,
            other => body.extend_from_slice(other.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    let mut decoded = Vec::with_capacity(body.len());
    let mut index = 0;
    while index < body.len() {
        let hex = |at: usize| body.get(at).and_then(|&byte| char::from(byte).to_digit(16));
        match (body[index], hex(index + 1), hex(index + 2)) {
            (b'%', Some(high), Some(low)) => {
                decoded.push((high * 16 + low) as u8);
                index += 3;
            }
            (byte, _, _) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    Ok(forgiving_base64(&decoded))
}

/// The bytes `readImage` resolved to; what it threw rejects the call, as it runs before the `try`.
fn asset(reply: Reply) -> Result<Vec<u8>, Fault> {
    match reply {
        Reply::Asset(bytes) => Ok(bytes),
        Reply::Failed { error } => Err(Fault::Thrown(units(&error))),
        _ => Err(ServiceError::Protocol("image-reply").into()),
    }
}

/// The request and its result are inside a `try` that alerts the error and returns `false`.
fn caught(flow: Result<Flow, Fault>) -> Result<Flow, Fault> {
    match flow {
        Err(Fault::Thrown(error)) => Ok(Flow::Done(Finish::falsy().error(error))),
        other => other,
    }
}

impl Generation {
    pub(super) fn novelai(&mut self, session: &mut Session, budget: &Budget) -> Result<Flow, Fault> {
        let config = self.settings.get("NAIImgConfig", budget)?;
        let stored_width = read(config, "width", budget)?;
        let stored_height = read(config, "height", budget)?;
        let (width, height) = match self.orientation {
            None => (Dimension::Stored("width"), Dimension::Stored("height")),
            Some(orientation) => {
                let (height, width) = (number(stored_height, budget)?, number(stored_width, budget)?);
                let (longer, shorter) = (max(height, width), min(height, width));
                match orientation {
                    Orientation::Landscape => (Dimension::Number(longer), Dimension::Number(shorter)),
                    Orientation::Portrait => (Dimension::Number(shorter), Dimension::Number(longer)),
                }
            }
        };
        let prompt = weighted(&self.prompt, budget)?;
        let characters = characters(&self.characters, self.use_coords, budget)?;
        let family = family(self.settings.get("NAIImgModel", budget)?, budget)?;
        let seed = lodash_random(session, 4_294_967_295.0)?;
        let extra_noise_seed = lodash_random(session, 4_294_967_295.0)?;
        let mut skip_cfg = None;
        if read(config, "variety_plus", budget)?.truthy() {
            // Each family's branch converts the stored size itself; a model in neither converts nothing.
            let sigma = || -> Result<f64, Fault> { Ok((number(stored_width, budget)? * number(stored_height, budget)?).sqrt()) };
            if family.v4_full || family.v4_curated || family.v3 { skip_cfg = Some(sigma()? * 0.01889); }
            if family.v45_full || family.v45_curated { skip_cfg = Some(sigma()? * 0.05766); }
        }
        let vibe = self.vibe(family, budget)?;
        let reference = is(read(config, "reference_mode", budget)?, "character") && (family.v45_full || family.v45_curated);
        let character_image = read(config, "character_image", budget)?.truthy();
        let draft = Draft { prompt, width, height, family, seed, extra_noise_seed, skip_cfg, vibe, reference: None, characters, kept: None };
        if !reference { return self.novelai_source(session, draft, budget); }
        if !character_image { return self.read_character(Progress::ReferenceAsset(draft), budget); }
        self.letterbox(session, draft, Image::Stored("character_base64image"), budget)
    }

    /// The vibe encoding and strength TypeScript pushes, as JSON.
    fn vibe(&self, family: Family, budget: &Budget) -> Result<Option<(Units, Units)>, Fault> {
        let config = self.settings.get("NAIImgConfig", budget)?;
        if !is(read(config, "reference_mode", budget)?, "vibe") { return Ok(None); }
        let data = read(config, "vibe_data", budget)?;
        if !data.truthy() { return Ok(None); }
        let selection = read(config, "vibe_model_selection", budget)?;
        let key = if selection.truthy() {
            stored_string(selection, budget)?
        } else if family.v4_full {
            utf16("v4full")
        } else if family.v4_curated {
            utf16("v4curated")
        } else if family.v45_full {
            utf16("v4-5full")
        } else if family.v45_curated {
            utf16("v4-5curated")
        } else {
            return Ok(None);
        };
        let encodings = read(data, "encodings", budget)?;
        if !encodings.truthy() { return Ok(None); }
        let group = member(encodings, &key, budget)?;
        if !group.truthy() { return Ok(None); }
        let keys = own_keys(group, budget)?;
        let chosen = if selection.truthy() {
            let mut found = None;
            for candidate in keys {
                let extracted = read(read(member(group, &candidate, budget)?, "params", budget)?, "information_extracted", budget)?;
                let wanted = read(config, "InfoExtracted", budget)?;
                if strict_equals(extracted, if wanted.truthy() { wanted } else { Js::Number(1.0) }) {
                    found = Some(candidate);
                    break;
                }
            }
            found
        } else {
            keys.into_iter().next()
        };
        let Some(chosen) = chosen.filter(|key| !key.is_empty()) else { return Ok(None) };
        let encoding = read(member(group, &chosen, budget)?, "encoding", budget)?;
        let strengths = read(config, "reference_strength_multiple", budget)?;
        let strength = if strengths.truthy() && number(read(strengths, "length", budget)?, budget)? > 0.0 {
            read(strengths, "0", budget)?
        } else {
            Js::Number(0.5)
        };
        Ok(Some((element(encoding, budget)?, element(strength, budget)?)))
    }

    /// `readImage(currentChar.image)`, which throws for `undefined` before it reads anything.
    fn read_character(&mut self, mut progress: Progress, budget: &Budget) -> Result<Flow, Fault> {
        let Some(image) = &self.character_image else {
            return Err(thrown("TypeError: Cannot read properties of undefined (reading 'startsWith')"));
        };
        if let Progress::ReferenceAsset(draft) | Progress::SourceAsset(draft) = &mut progress { draft.keep(budget)?; }
        let need = Need::ReadAsset(AssetRef(js::text(image, budget)?));
        self.waiting = Waiting::NovelAi(Box::new(progress));
        Ok(Flow::Need(need))
    }

    fn stored_image(&self, key: &'static str, budget: &Budget) -> Result<Js<'_>, Fault> {
        read(self.settings.get("NAIImgConfig", budget)?, key, budget)
    }

    fn image_truthy(&self, image: &Image, budget: &Budget) -> Result<bool, Fault> {
        Ok(match image { Image::Text(text) => !text.is_empty(), Image::Stored(key) => self.stored_image(key, budget)?.truthy() })
    }

    /// The JSON of a `base64img` as an array element.
    fn image_json(&self, image: &Image, budget: &Budget) -> Result<Units, Fault> {
        Ok(match image {
            Image::Text(text) => {
                let mut quoted = Vec::new();
                json_string(text, &mut quoted, budget)?;
                quoted
            }
            Image::Stored(key) => element(self.stored_image(key, budget)?, budget)?,
        })
    }

    /// `prefix + Buffer.from(bytes).toString('base64')`, charged as a kept copy before it is built.
    fn base64_kept(&mut self, prefix: &str, bytes: &[u8], budget: &Budget) -> Result<Units, Error> {
        let length = prefix.len() + bytes.len().div_ceil(3) * 4;
        self.held.charge(length, budget)?;
        let mut output = Vec::with_capacity(length);
        output.extend(prefix.encode_utf16());
        base64(bytes, &mut output);
        Ok(output)
    }

    /// `Buffer.from(data).toString()` of the text `globalFetch` gives when no response came.
    fn failure_text(&mut self, data: &[u16], budget: &Budget) -> Result<Units, Fault> {
        let text = Text::from_units(data, budget)?;
        buffer_text(&mut self.held, &Value::Text(text), budget)
    }

    /// The canvas: the image loads from `data:image/png;base64,${base64img}` and is drawn by the host.
    fn letterbox(&mut self, session: &mut Session, mut draft: Draft, image: Image, budget: &Budget) -> Result<Flow, Fault> {
        let bytes = match &image {
            Image::Text(text) => data_url_bytes(text, budget)?,
            Image::Stored(key) => match to_string(self.stored_image(key, budget)?, budget) {
                Ok(source) => data_url_bytes(&source, budget)?,
                // The template literal throws inside the `try` around the canvas, which keeps the image.
                Err(Fault::Thrown(_)) => return self.referenced(session, draft, image, budget),
                Err(stop) => return Err(stop),
            },
        };
        match bytes {
            Some(bytes) if !bytes.is_empty() => {
                draft.keep(budget)?;
                self.waiting = Waiting::NovelAi(Box::new(Progress::Letterbox(draft, image)));
                Ok(Flow::Need(Need::Letterbox { image: bytes, side: REFERENCE_SIDE }))
            }
            // Nothing loads from the URL, which keeps the image as a failed draw does.
            _ => self.referenced(session, draft, image, budget),
        }
    }

    fn referenced(&mut self, session: &mut Session, mut draft: Draft, image: Image, budget: &Budget) -> Result<Flow, Fault> {
        if self.image_truthy(&image, budget)? { draft.reference = Some(image); }
        self.novelai_source(session, draft, budget)
    }

    /// `if(db.NAII2I)`, which draws the unused image to image seed first.
    fn novelai_source(&mut self, session: &mut Session, draft: Draft, budget: &Budget) -> Result<Flow, Fault> {
        if !self.settings.get("NAII2I", budget)?.truthy() { return self.novelai_send(draft, Action::Generate, budget); }
        lodash_random(session, 1_000_000_000.0)?;
        if !self.stored_image("image", budget)?.truthy() { return self.read_character(Progress::SourceAsset(draft), budget); }
        self.sourced(draft, Image::Stored("base64image"), budget)
    }

    fn sourced(&mut self, draft: Draft, image: Image, budget: &Budget) -> Result<Flow, Fault> {
        let action = if self.image_truthy(&image, budget)? { Action::ImageToImage(image) } else { Action::Empty };
        self.novelai_send(draft, action, budget)
    }

    /// `globalFetch(db.NAIImgUrl, reqlist)`.
    fn novelai_send(&mut self, draft: Draft, action: Action, budget: &Budget) -> Result<Flow, Fault> {
        let url = lossy(&stored_string(self.settings.get("NAIImgUrl", budget)?, budget)?);
        let plain_fetch = self.settings.get("usePlainFetch", budget)?.truthy();
        let raw = !matches!(action, Action::Empty);
        let request = if raw {
            let body = self.novelai_body(&draft, &action, budget)?;
            budget.work(url.len() + body.len() + 1)?;
            let key = [utf16("Bearer "), stored_string(self.settings.get("NAIApiKey", budget)?, budget)?].concat();
            global_fetch(&url, &[("Authorization", key)], &body, plain_fetch, budget)?
        } else {
            global_fetch(&url, &[], &[], plain_fetch, budget)?
        };
        match request {
            Request::Need(need) => {
                self.waiting = Waiting::NovelAi(Box::new(Progress::Fetch { raw }));
                Ok(Flow::Need(need))
            }
            Request::Failed(data) => {
                let message = self.failure_text(&data, budget)?;
                self.novelai_failed(message)
            }
        }
    }

    fn novelai_body(&self, draft: &Draft, action: &Action, budget: &Budget) -> Result<Units, Fault> {
        let config = self.settings.get("NAIImgConfig", budget)?;
        let field = |key: &str| read(config, key, budget);
        let family = draft.family;
        let mut parameters = Body::new();
        parameters.raw("params_version", "3");
        parameters.raw("add_original_image", "true");
        parameters.value("cfg_rescale", field("cfg_rescale")?, budget)?;
        parameters.raw("controlnet_strength", "1");
        if family.v3_or_2 { parameters.value("dynamic_thresholding", field("decrisp")?, budget)?; } else { parameters.raw("dynamic_thresholding", "false"); }
        parameters.raw("n_samples", "1");
        for (key, dimension) in [("width", draft.width), ("height", draft.height)] {
            let value = match dimension { Dimension::Stored(key) => field(key)?, Dimension::Number(number) => Js::Number(number) };
            parameters.value(key, value, budget)?;
        }
        for key in ["sampler", "steps", "scale"] { parameters.value(key, field(key)?, budget)?; }
        parameters.text("negative_prompt", &self.negative, budget)?;
        if family.v3_or_2 { parameters.value("sm", field("sm")?, budget)?; }
        if family.v3 { parameters.value("sm_dyn", field("sm_dyn")?, budget)?; }
        parameters.value("noise_schedule", field("noise_schedule")?, budget)?;
        parameters.raw("normalize_reference_strength_multiple", "true");
        parameters.raw("ucPreset", "3");
        parameters.raw("uncond_scale", "1");
        for key in ["qualityToggle", "legacy_v3_extend", "legacy", "autoSmea"] { parameters.raw(key, "false"); }
        let characters = &draft.characters;
        let entries = |list_of: &[Units]| -> Result<String, Error> {
            budget.work(list_of.iter().map(Vec::len).sum::<usize>() + 1)?;
            Ok(list(&list_of.iter().collect::<Vec<_>>()))
        };
        let use_coords = if characters.use_coords { "true" } else { "false" };
        parameters.raw("use_coords", use_coords);
        if !characters.prompts.is_empty() { parameters.raw("characterPrompts", &entries(&characters.prompts)?); }
        let legacy_uc = field("legacy_uc")?;
        parameters.value("legacy_uc", legacy_uc, budget)?;
        let mut caption = Body::new();
        caption.text("base_caption", &draft.prompt, budget)?;
        caption.raw("char_captions", &entries(&characters.positive)?);
        let mut prompt = Body::new();
        prompt.object("caption", caption);
        prompt.raw("use_coords", use_coords);
        prompt.raw("use_order", "true");
        parameters.object("v4_prompt", prompt);
        let mut caption = Body::new();
        caption.text("base_caption", &self.negative, budget)?;
        caption.raw("char_captions", &entries(&characters.negative)?);
        let mut negative = Body::new();
        negative.object("caption", caption);
        negative.value("legacy_uc", legacy_uc, budget)?;
        parameters.object("v4_negative_prompt", negative);
        let vibe = draft.vibe.as_ref();
        parameters.raw("reference_image_multiple", &list(&vibe.map(|(encoding, _)| encoding).into_iter().collect::<Vec<_>>()));
        parameters.raw("reference_strength_multiple", &list(&vibe.map(|(_, strength)| strength).into_iter().collect::<Vec<_>>()));
        if let Action::ImageToImage(image) = action {
            match image {
                Image::Text(text) => parameters.text("image", text, budget)?,
                Image::Stored(key) => parameters.value("image", field(key)?, budget)?,
            }
            for (key, fallback) in [("strength", "0.7"), ("noise", "0")] {
                let value = field(key)?;
                if value.truthy() { parameters.value(key, value, budget)?; } else { parameters.raw(key, fallback); }
            }
        }
        parameters.value("seed", Js::Number(draft.seed), budget)?;
        parameters.value("extra_noise_seed", Js::Number(draft.extra_noise_seed), budget)?;
        parameters.raw("prefer_brownian", "true");
        parameters.raw("deliberate_euler_ancestral_bug", "false");
        match draft.skip_cfg {
            Some(sigma) => parameters.value("skip_cfg_above_sigma", Js::Number(sigma), budget)?,
            None => parameters.raw("skip_cfg_above_sigma", "null"),
        }
        match &draft.reference {
            Some(image) => {
                let image = self.image_json(image, budget)?;
                budget.work(image.len() + 1)?;
                parameters.raw("director_reference_images", &list(&[&image]));
                let mut caption = Body::new();
                caption.raw("base_caption", if field("style_aware")?.truthy() { "\"character&style\"" } else { "\"character\"" });
                caption.raw("char_captions", "[]");
                let mut description = Body::new();
                description.object("caption", caption);
                description.value("legacy_uc", legacy_uc, budget)?;
                parameters.single("director_reference_descriptions", description);
                parameters.raw("director_reference_information_extracted", "[1]");
                parameters.raw("director_reference_strength_values", "[1]");
            }
            None => for key in ["director_reference_images", "director_reference_descriptions", "director_reference_information_extracted", "director_reference_strength_values"] {
                parameters.raw(key, "[]");
            },
        }
        let mut body = Body::new();
        body.text("input", &draft.prompt, budget)?;
        body.value("model", self.settings.get("NAIImgModel", budget)?, budget)?;
        body.object("parameters", parameters);
        body.raw("action", if matches!(action, Action::ImageToImage(_)) { "\"img2img\"" } else { "\"generate\"" });
        Ok(body.finish())
    }

    /// `alertError(Buffer.from(da.data).toString())` for a result that is not ok: `''` with `inlay`, else `false`.
    fn novelai_failed(&self, message: Units) -> Result<Flow, Fault> {
        Ok(Flow::Done(if self.inlay { Finish::returned(Vec::new()).message(message) } else { Finish::falsy().message(message) }))
    }

    fn novelai_fetched(&mut self, raw: bool, reply: Reply, budget: &Budget) -> Result<Flow, Fault> {
        if raw {
            return match raw_fetched(reply)? {
                (true, RawData::Bytes(archive)) => {
                    budget.work(archive.len() + 1)?;
                    self.waiting = Waiting::NovelAi(Box::new(Progress::Archive));
                    Ok(Flow::Need(Need::ArchiveImage { archive, max_entry_bytes: MAX_RESPONSE_BYTES }))
                }
                (_, RawData::Bytes(body)) => {
                    let message = bytes_text(&mut self.held, &body, budget)?;
                    self.novelai_failed(message)
                }
                (_, RawData::Text(error)) => {
                    let message = self.failure_text(&error, budget)?;
                    self.novelai_failed(message)
                }
            };
        }
        let fetched = fetched(reply, budget)?;
        if fetched.ok {
            // `processZip` of parsed JSON, in which `fflate` finds no archive.
            return Err(thrown(if matches!(fetched.data, Value::Null) { "TypeError: Cannot read properties of null (reading 'length')" } else { "Error: invalid zip data" }));
        }
        let message = buffer_text(&mut self.held, &fetched.data, budget)?;
        self.novelai_failed(message)
    }

    fn archived(&mut self, session: &Session, reply: Reply, budget: &Budget) -> Result<Flow, Fault> {
        let entry = match reply {
            Reply::ArchiveImage(Some(entry)) => entry,
            Reply::ArchiveImage(None) => return Err(thrown("Error: No image found in ZIP file")),
            Reply::Failed { error } => return Err(Fault::Thrown(units(&error))),
            _ => return Err(ServiceError::Protocol("image-reply").into()),
        };
        // `FileReader.readAsDataURL` of a blob typed `image/png`, whatever the entry holds.
        let image = self.base64_kept("data:image/png;base64,", &entry, budget)?;
        Ok(Flow::Done(if self.inlay { Finish::returned(image) } else { self.emotion(session, image) }))
    }

    pub(super) fn novelai_resumed(&mut self, session: &mut Session, progress: Progress, reply: Reply, budget: &Budget) -> Result<Flow, Fault> {
        match progress {
            Progress::ReferenceAsset(draft) => {
                let image = self.base64_kept("", &asset(reply)?, budget)?;
                self.letterbox(session, draft, Image::Text(image), budget)
            }
            Progress::Letterbox(draft, original) => match reply {
                Reply::Png(png) => {
                    let image = self.base64_kept("", &png, budget)?;
                    self.referenced(session, draft, Image::Text(image), budget)
                }
                // The `catch` around the canvas keeps the image it had.
                Reply::Failed { .. } => self.referenced(session, draft, original, budget),
                _ => Err(ServiceError::Protocol("image-reply").into()),
            },
            Progress::SourceAsset(draft) => {
                let image = self.base64_kept("", &asset(reply)?, budget)?;
                self.sourced(draft, Image::Text(image), budget)
            }
            Progress::Fetch { raw } => caught(self.novelai_fetched(raw, reply, budget)),
            Progress::Archive => caught(self.archived(session, reply, budget)),
        }
    }
}
