//! Image generation: `generateAIImage` (`src/ts/process/stableDiff.ts`) for the providers webui, NovelAI, dalle,
//! stability, fal, Imagen and openai-compat, as one [`Generation`] machine per call over a [`Session`] that holds the
//! clock and the random source.
//!
//! The machine reads the stored settings as TS reads `getDatabase()`: a value goes into a JSON body as stored, and where
//! TS makes a string of it (a URL, a header, a form field) a primitive is its string form and an array or object is
//! empty text. It returns what `generateAIImage` resolved to or the error it rejected with, the messages `alertError`
//! received, and the emotion image it set for the character. It stores nothing: the callers that keep the image write
//! the inlay themselves, and the host applies the `account` write kei makes. A request URL in a form the URL model does
//! not cover is declined (`image-url-form`) before any request.

mod comfy;
mod kei;
mod novelai;
#[cfg(test)]
mod replay;
mod wavespeed;
mod wire;

use crate::exchange::{Machine, Need, Reply, ServiceError, Step};
use crate::js::{self, lossy, read, starts_with, thrown, to_string, units, utf16, Fault, Held, Js, Units};
use crate::url::{href, Href};
use risunest_ir::budget::OwnedVec;
use risunest_ir::clock::Clock;
use risunest_ir::rng::Rng;
use risunest_ir::{Budget, Error, Text, Value};
use wire::{base64, buffer_text, bytes_text, form_fetch, global_fetch, json_text, Body, Fetched, Request};

/// The stored database fields image generation reads.
pub const DATABASE_KEYS: [&str; 31] = [
    "sdProvider", "usePlainFetch", "webUiUrl", "sdSteps", "sdCFG", "sdConfig", "openAIKey", "dallEQuality", "stabilityModel",
    "stabilityKey", "stabllityStyle", "falModel", "falToken", "falLora", "falLoraScale", "ImagenModel", "ImagenImageSize",
    "ImagenAspectRatio", "ImagenPersonGeneration", "google", "openaiCompatImage",
    "NAIImgUrl", "NAIApiKey", "NAIImgModel", "NAII2I", "NAIImgConfig",
    "comfyUiUrl", "comfyConfig", "wavespeedImage", "keiServerURL", "account",
];

/// The decline for a request URL the URL model does not cover: TypeScript sends it, or rejects it with its own text.
const URL_FORM: &str = "image-url-form";

/// The fields of [`DATABASE_KEYS`] the stored database holds, as stored.
pub struct Settings {
    database: Value,
    device: Option<Device>,
}

/// What kei reads beside the database. The provider fails with `Protocol("image-kei-device")` without it.
pub struct Device {
    /// `hubURL`, the account server the app selected at start.
    pub hub_url: Text,
    /// `localStorage.getItem('fallbackRisuToken')`, `None` when the item is absent.
    pub fallback_token: Option<Text>,
}

impl Settings {
    /// Copies the fields of [`DATABASE_KEYS`] from the stored database after the startup normalization; a missing field
    /// reads as `undefined`.
    pub fn from_database(database: &Value, budget: &Budget) -> Result<Self, Error> {
        let mut picked = Value::Object(OwnedVec::new(budget)?);
        for key in DATABASE_KEYS {
            if let Some(value) = database.get(key.as_bytes(), budget)? {
                picked.define(Text::from_str(key, budget)?, copy(value, budget)?, budget)?;
            }
        }
        Ok(Self { database: picked, device: None })
    }

    pub fn with_device(mut self, device: Device) -> Self {
        self.device = Some(device);
        self
    }

    fn get(&self, key: &str, budget: &Budget) -> Result<Js<'_>, Error> {
        Ok(self.database.get(key.as_bytes(), budget)?.map_or(Js::Undefined, Js::Value))
    }
}

fn copy(value: &Value, budget: &Budget) -> Result<Value, Error> {
    budget.work(1)?;
    Ok(match value {
        Value::Undefined => Value::Undefined,
        Value::Null => Value::Null,
        Value::Bool(flag) => Value::Bool(*flag),
        Value::Number(number) => Value::Number(*number),
        Value::Text(text) => Value::Text(text.copy(budget)?),
        Value::Array(items) => {
            let mut copied = OwnedVec::new(budget)?;
            for item in items.as_slice() { copied.push(copy(item, budget)?)?; }
            Value::Array(copied)
        }
        Value::Object(members) => {
            let mut copied = OwnedVec::new(budget)?;
            for (key, item) in members.as_slice() { copied.push((key.copy(budget)?, copy(item, budget)?))?; }
            Value::Object(copied)
        }
    })
}

/// `generateAIImage(genPrompt, currentChar, neg, returnSdData)`.
pub struct Call {
    pub prompt: Text,
    pub negative: Text,
    /// `inlay` returns the image; any other value sets the character's emotion image and is what most providers return.
    pub return_sd_data: Text,
    /// `options.orientation`.
    pub orientation: Option<Orientation>,
    /// `currentChar.image`, `None` where it is `undefined`; NovelAI and the wavespeed character reference read it
    /// through `readImage`.
    pub character_image: Option<Text>,
}

/// `ImageOrientation`: which edge of the configured size becomes the width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orientation { Landscape, Portrait }

/// What the TS module reaches outside the call: `Date.now()` for the emotion entry and the polling timeouts, and the
/// WebView's randomness for a multipart boundary or `Math.random` for the NovelAI and ComfyUI seeds (one call never
/// needs both).
pub struct Session {
    clock: Box<dyn Clock + Send>,
    rng: Box<dyn Rng + Send>,
}

impl Session {
    pub fn new(clock: Box<dyn Clock + Send>, rng: Box<dyn Rng + Send>) -> Self { Self { clock, rng } }
}

/// What `generateAIImage` resolved to.
#[derive(Debug)]
pub enum Returned {
    False,
    /// An image as a `data:` URL or as the URL the service gave, or another string such as `''`.
    Text(Text),
}

#[derive(Debug)]
pub enum Outcome {
    Resolved(Returned),
    /// The call rejected: `String(error)`.
    Rejected(Text),
}

/// The argument `alertError` received. The dialog trims it and shows nothing for `{}`; for an error it shows the
/// message, the part of `String(error)` after the error name.
#[derive(Debug)]
pub enum Alert {
    Message(Text),
    /// A caught error, as `String(error)`.
    Error(Text),
}

/// `CharEmotion[currentChar.chaId] = [[image, image, time]]`.
#[derive(Debug)]
pub struct Emotion {
    pub image: Text,
    pub time: f64,
}

/// `db.account = JSON.parse(localStorage.getItem('fallbackRisuToken'))`, which kei runs when the stored account has no
/// token: the host stores `0` as the database's `account` field. The parsed value may be `null`.
pub struct AccountWrite(pub Value);

impl std::fmt::Debug for AccountWrite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { formatter.write_str("AccountWrite(<redacted>)") }
}

#[derive(Debug)]
pub struct Generated {
    pub outcome: Outcome,
    /// Every argument `alertError` received, in order.
    pub alerts: Vec<Alert>,
    pub emotion: Option<Emotion>,
    pub account: Option<AccountWrite>,
}

#[derive(Debug, Clone, Copy)]
enum Provider { Webui, Dalle, Fal, Imagen, OpenaiCompat, Kei }

enum Waiting {
    Nothing,
    Fetch(Provider),
    Form,
    NovelAi(Box<novelai::Progress>),
    Comfy(Box<comfy::Comfy>),
    Wavespeed(Box<wavespeed::Wavespeed>),
    Finished,
}

/// How a call that did not reject ended; `returned` is `None` for `false`.
struct Finish {
    returned: Option<Units>,
    alert: Option<(bool, Units)>,
    emotion: Option<(Units, f64)>,
}

impl Finish {
    fn returned(value: Units) -> Self { Self { returned: Some(value), alert: None, emotion: None } }
    fn falsy() -> Self { Self { returned: None, alert: None, emotion: None } }
    fn message(mut self, message: Units) -> Self { self.alert = Some((false, message)); self }
    fn error(mut self, error: Units) -> Self { self.alert = Some((true, error)); self }
}

enum Flow {
    Need(Need),
    Done(Finish),
}

/// `value === expected` for a string `expected`.
fn is(value: Js<'_>, expected: &str) -> bool {
    match value {
        Js::Value(Value::Text(text)) => text.equals_ascii(expected.as_bytes()),
        Js::Unit(unit) => expected.len() == 1 && u16::from(expected.as_bytes()[0]) == unit,
        _ => false,
    }
}

/// A stored value where TS makes a string of it: a primitive in its string form, an array or object as empty text.
fn stored_string(value: Js<'_>, budget: &Budget) -> Result<Units, Fault> {
    match value {
        Js::Value(Value::Array(_) | Value::Object(_)) => Ok(Vec::new()),
        other => to_string(other, budget),
    }
}

/// `value?.a?.b`: `undefined` from the first `null` or `undefined` on.
fn optional<'a>(mut value: Js<'a>, path: &[&str], budget: &Budget) -> Result<Js<'a>, Fault> {
    for key in path {
        if matches!(value, Js::Undefined | Js::Value(Value::Undefined | Value::Null)) { return Ok(Js::Undefined); }
        value = read(value, key, budget)?;
    }
    Ok(value)
}

fn concat(parts: &[&[u16]]) -> Units { parts.concat() }

/// `uri.pathname = path` on `new URL(source)`, as a URL string the URL parser reads to the same URL: a special scheme's
/// slashes and backslashes before the host are one `//`, and the query and fragment stay as written. A URL of another
/// scheme without a host whose path starts with `/`, such as `foo:/x`, takes the path the same way; an opaque path,
/// which the setter leaves alone, keeps the whole URL.
fn with_path(source: &str, path: &str) -> String {
    let cleaned: String = source.trim_matches(|character: char| character <= ' ').chars().filter(|character| !matches!(character, '\t' | '\n' | '\r')).collect();
    let Some(colon) = cleaned.find(':') else { return cleaned };
    let scheme = cleaned[..colon].to_ascii_lowercase();
    let rest = &cleaned[colon + 1..];
    let (authority, tail) = if matches!(scheme.as_str(), "http" | "https" | "ws" | "wss" | "ftp") {
        let rest = rest.trim_start_matches(['/', '\\']);
        rest.split_at(rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len()))
    } else if let Some(rest) = rest.strip_prefix("//") {
        rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()))
    } else if rest.starts_with('/') {
        let kept = rest.find(['?', '#']).map_or("", |at| &rest[at..]);
        return format!("{scheme}:{path}{kept}");
    } else {
        return cleaned;
    };
    let kept = tail.find(['?', '#']).map_or("", |at| &tail[at..]);
    format!("{scheme}://{authority}{path}{kept}")
}

/// One `generateAIImage` call.
pub struct Generation {
    settings: Settings,
    prompt: Units,
    negative: Units,
    return_sd_data: Units,
    inlay: bool,
    orientation: Option<Orientation>,
    character_image: Option<Units>,
    waiting: Waiting,
    /// The alerts raised before the one the call ends with, as `(error, text)`.
    alerts: Vec<(bool, Units)>,
    account: Option<Value>,
    #[allow(dead_code)]
    held: Held,
}

impl Generation {
    pub fn new(settings: Settings, call: Call, budget: &Budget) -> Result<Self, ServiceError> {
        let mut held = Held::default();
        Ok(Self {
            prompt: held.text(&call.prompt, budget)?,
            negative: held.text(&call.negative, budget)?,
            inlay: call.return_sd_data.equals_ascii(b"inlay"),
            return_sd_data: held.text(&call.return_sd_data, budget)?,
            orientation: call.orientation,
            character_image: call.character_image.as_ref().map(|image| held.text(image, budget)).transpose()?,
            settings,
            waiting: Waiting::Nothing,
            alerts: Vec::new(),
            account: None,
            held,
        })
    }

    fn begin(&mut self, session: &mut Session, budget: &Budget) -> Result<Flow, Fault> {
        let provider = self.settings.get("sdProvider", budget)?;
        let name = match provider { Js::Value(Value::Text(text)) => Some(lossy(&units(text))), _ => None };
        match name.as_deref() {
            Some("webui") => self.webui(session, budget),
            Some("novelai") => self.novelai(session, budget),
            Some("dalle") => self.dalle(session, budget),
            Some("stability") => self.stability(session, budget),
            Some("comfy") => self.comfy(session, true, budget),
            Some("comfyui") => self.comfy(session, false, budget),
            Some("kei") => self.kei(session, budget),
            Some("fal") => self.fal(session, budget),
            Some("Imagen") => self.imagen(session, budget),
            Some("openai-compat") => self.openai_compat(session, budget),
            Some("wavespeed") => self.wavespeed(session, budget),
            _ => Ok(Flow::Done(Finish::returned(Vec::new()))),
        }
    }

    /// `globalFetch(url, { body, headers })`, and its result handled at once when it failed before sending. A URL form
    /// the URL model does not cover is declined.
    fn send(&mut self, session: &mut Session, provider: Provider, url: &str, headers: &[(&str, Units)], body: &[u16], budget: &Budget) -> Result<Flow, Fault> {
        budget.work(url.len() + body.len() + 1)?;
        let plain_fetch = self.settings.get("usePlainFetch", budget)?.truthy();
        match global_fetch(url, headers, body, plain_fetch) {
            Request::Need(need) => {
                self.waiting = Waiting::Fetch(provider);
                Ok(Flow::Need(need))
            }
            Request::Failed(data) => {
                let data = Value::Text(js::text(&data, budget)?);
                self.fetched(session, provider, Fetched { ok: false, data }, budget)
            }
            Request::Unmodeled => Err(ServiceError::Unsupported(URL_FORM).into()),
        }
    }

    fn fetched(&mut self, session: &mut Session, provider: Provider, fetched: Fetched, budget: &Budget) -> Result<Flow, Fault> {
        match provider {
            // The request and its result are inside a `try` that alerts the error and returns `false`.
            Provider::Webui => match self.webui_fetched(session, &fetched, budget) {
                Err(Fault::Thrown(error)) => Ok(Flow::Done(Finish::falsy().error(error))),
                other => other,
            },
            Provider::Dalle => self.b64_fetched(session, &fetched, true, budget),
            Provider::OpenaiCompat => self.b64_fetched(session, &fetched, false, budget),
            Provider::Fal => self.fal_fetched(session, &fetched, budget),
            Provider::Imagen => self.imagen_fetched(&fetched, budget),
            Provider::Kei => self.kei_fetched(session, &fetched, budget),
        }
    }

    /// Sets the emotion image and returns `returnSdData`.
    fn emotion(&self, session: &Session, image: Units) -> Finish {
        Finish { returned: Some(self.return_sd_data.clone()), alert: None, emotion: Some((image, session.clock.now_ms())) }
    }

    fn webui(&mut self, session: &mut Session, budget: &Budget) -> Result<Flow, Fault> {
        let source = lossy(&stored_string(self.settings.get("webUiUrl", budget)?, budget)?);
        // `new URL(db.webUiUrl)` comes before the `try`.
        if href(&source) == Ok(Href::Invalid) { return Err(thrown("TypeError: Invalid URL")); }
        let url = with_path(&source, "/sdapi/v1/txt2img");
        // A form the URL model does not cover may be one `new URL` rejects, so the decline also comes first.
        if href(&url).is_err() { return Err(ServiceError::Unsupported(URL_FORM).into()); }
        let body = match self.webui_body(budget) {
            Ok(body) => body,
            Err(Fault::Thrown(error)) => return Ok(Flow::Done(Finish::falsy().error(error))),
            Err(stop) => return Err(stop),
        };
        self.send(session, Provider::Webui, &url, &[("Content-Type", utf16("application/json"))], &body, budget)
    }

    fn webui_body(&self, budget: &Budget) -> Result<Units, Fault> {
        let config = self.settings.get("sdConfig", budget)?;
        let mut body = Body::new();
        body.value("width", read(config, "width", budget)?, budget)?;
        body.value("height", read(config, "height", budget)?, budget)?;
        body.raw("seed", "-1");
        body.value("steps", self.settings.get("sdSteps", budget)?, budget)?;
        body.value("cfg_scale", self.settings.get("sdCFG", budget)?, budget)?;
        body.text("prompt", &self.prompt, budget)?;
        body.text("negative_prompt", &self.negative, budget)?;
        for key in ["sampler_name", "enable_hr", "denoising_strength", "hr_scale", "hr_upscaler"] {
            body.value(key, read(config, key, budget)?, budget)?;
        }
        Ok(body.finish())
    }

    /// `` `data:image/png;base64,${da.data.images[0]}` ``.
    fn webui_image(held: &mut Held, data: &Value, budget: &Budget) -> Result<Units, Fault> {
        let images = read(Js::Value(data), "images", budget)?;
        wire::kept(held, &utf16("data:image/png;base64,"), read(images, "0", budget)?, budget)
    }

    fn webui_fetched(&mut self, session: &mut Session, fetched: &Fetched, budget: &Budget) -> Result<Flow, Fault> {
        let done = if self.inlay {
            if fetched.ok { Finish::returned(Self::webui_image(&mut self.held, &fetched.data, budget)?) } else { Finish::returned(Vec::new()).message(json_text(&mut self.held, &fetched.data, budget)?) }
        } else if fetched.ok {
            let image = Self::webui_image(&mut self.held, &fetched.data, budget)?;
            self.emotion(session, image)
        } else {
            Finish::falsy().message(json_text(&mut self.held, &fetched.data, budget)?)
        };
        Ok(Flow::Done(done))
    }

    fn dalle(&mut self, session: &mut Session, budget: &Budget) -> Result<Flow, Fault> {
        let mut body = Body::new();
        body.text("prompt", &self.prompt, budget)?;
        body.raw("model", "\"dall-e-3\"");
        body.raw("response_format", "\"b64_json\"");
        body.raw("style", "\"natural\"");
        let quality = self.settings.get("dallEQuality", budget)?;
        if quality.truthy() { body.value("quality", quality, budget)?; } else { body.raw("quality", "\"standard\""); }
        let key = concat(&[&utf16("Bearer "), &stored_string(self.settings.get("openAIKey", budget)?, budget)?]);
        self.send(session, Provider::Dalle, "https://api.openai.com/v1/images/generations", &[("Authorization", key)], &body.finish(), budget)
    }

    fn openai_compat(&mut self, session: &mut Session, budget: &Budget) -> Result<Flow, Fault> {
        let config = self.settings.get("openaiCompatImage", budget)?;
        let url = read(config, "url", budget)?;
        if !url.truthy() { return Ok(Flow::Done(Finish::falsy().message(utf16("OpenAI Compatible API URL is not set")))); }
        let mut body = Body::new();
        body.text("prompt", &self.prompt, budget)?;
        body.raw("response_format", "\"b64_json\"");
        for (key, fallback) in [("size", "\"1024x1024\""), ("quality", "\"auto\"")] {
            let value = read(config, key, budget)?;
            if value.truthy() { body.value(key, value, budget)?; } else { body.raw(key, fallback); }
        }
        let model = read(config, "model", budget)?;
        if model.truthy() { body.value("model", model, budget)?; }
        let mut headers = vec![("Content-Type", utf16("application/json"))];
        let key = read(config, "key", budget)?;
        if key.truthy() { headers.push(("Authorization", concat(&[&utf16("Bearer "), &stored_string(key, budget)?]))); }
        let url = lossy(&stored_string(url, budget)?);
        let body = body.finish();
        self.send(session, Provider::OpenaiCompat, &url, &headers, &body, budget)
    }

    /// The `data[0].b64_json` handling of dalle and openai-compat. With `inlay` neither looks at the status.
    fn b64_fetched(&mut self, session: &mut Session, fetched: &Fetched, dalle: bool, budget: &Budget) -> Result<Flow, Fault> {
        if !self.inlay && !fetched.ok {
            // dalle reads the failure through `Buffer.from`, which throws for most JSON values.
            let message = if dalle { buffer_text(&mut self.held, &fetched.data, budget)? } else { json_text(&mut self.held, &fetched.data, budget)? };
            return Ok(Flow::Done(Finish::falsy().message(message)));
        }
        let image = optional(Js::Value(&fetched.data), &["data", "0", "b64_json"], budget)?;
        if !image.truthy() {
            let failed = if self.inlay { Finish::returned(Vec::new()) } else { Finish::falsy() };
            return Ok(Flow::Done(failed.message(json_text(&mut self.held, &fetched.data, budget)?)));
        }
        let image = wire::kept(&mut self.held, &utf16("data:image/png;base64,"), image, budget)?;
        Ok(Flow::Done(if self.inlay { Finish::returned(image) } else { self.emotion(session, image) }))
    }

    fn stability(&mut self, session: &mut Session, budget: &Budget) -> Result<Flow, Fault> {
        let model = self.settings.get("stabilityModel", budget)?;
        let (core, ultra) = (is(model, "core"), is(model, "ultra"));
        let mut entries = vec![("prompt", self.prompt.clone())];
        if !core && !ultra {
            entries.push(("negative_prompt", self.negative.clone()));
            entries.push(("model", stored_string(model, budget)?));
        }
        if core {
            let style = self.settings.get("stabllityStyle", budget)?;
            if style.truthy() { entries.push(("style_preset", stored_string(style, budget)?)); }
        }
        if ultra { entries.push(("negative_prompt", self.negative.clone())); }
        let url = format!("https://api.stability.ai/v2beta/stable-image/generate/{}", if core { "core" } else if ultra { "ultra" } else { "sd3" });
        let key = concat(&[&utf16("Bearer "), &stored_string(self.settings.get("stabilityKey", budget)?, budget)?]);
        let need = form_fetch(&url, &[("authorization", key), ("accept", utf16("image/*"))], &entries, session.rng.as_mut(), budget)?;
        self.waiting = Waiting::Form;
        Ok(Flow::Need(need))
    }

    /// The WebView's `fetch` rejects on a failed request, and nothing catches it.
    fn form_replied(&mut self, session: &mut Session, reply: Reply, budget: &Budget) -> Result<Flow, Fault> {
        let response = match reply {
            Reply::Http(response) => response,
            Reply::Failed { error } => return Err(Fault::Thrown(units(&error))),
            _ => return Err(ServiceError::Protocol("image-reply").into()),
        };
        if !(200..=299).contains(&response.status) { return Ok(Flow::Done(Finish::falsy().message(bytes_text(&mut self.held, &response.body, budget)?))); }
        // The JSON check TS makes reads `headers['content-type']` of a `Headers` object, which is always undefined.
        let prefix = utf16("data:image/png;base64,");
        let length = prefix.len() + response.body.len().div_ceil(3) * 4;
        self.held.charge(length, budget)?;
        let mut image = Vec::with_capacity(length);
        image.extend_from_slice(&prefix);
        base64(&response.body, &mut image);
        Ok(Flow::Done(if self.inlay { Finish::returned(image) } else { self.emotion(session, image) }))
    }

    fn fal(&mut self, session: &mut Session, budget: &Budget) -> Result<Flow, Fault> {
        let model = self.settings.get("falModel", budget)?;
        let config = self.settings.get("sdConfig", budget)?;
        let mut size = Body::new();
        size.value("width", read(config, "width", budget)?, budget)?;
        size.value("height", read(config, "height", budget)?, budget)?;
        let lora = if is(model, "fal-ai/flux-lora") {
            let path = match self.settings.get("falLora", budget)? {
                Js::Undefined | Js::Value(Value::Undefined) => return Err(thrown("TypeError: Cannot read properties of undefined (reading 'startsWith')")),
                Js::Value(Value::Null) => return Err(thrown("TypeError: Cannot read properties of null (reading 'startsWith')")),
                other => stored_string(other, budget)?,
            };
            let path = if starts_with(&path, "urn:") || starts_with(&path, "civitai:") {
                let id = path.rsplit(|&unit| unit == u16::from(b'@')).next().unwrap_or(&[]);
                concat(&[&utf16("https://civitai.com/api/download/models/"), id, &utf16("?type=Model&format=SafeTensor")])
            } else {
                path
            };
            let mut entry = Body::new();
            entry.text("path", &path, budget)?;
            entry.value("scale", self.settings.get("falLoraScale", budget)?, budget)?;
            Some(entry)
        } else {
            None
        };
        let mut body = Body::new();
        body.text("prompt", &self.prompt, budget)?;
        if !is(model, "fal-ai/flux-pro") { body.raw("enable_safety_checker", "false"); }
        body.raw("sync_mode", "true");
        body.object("image_size", size);
        if let Some(entry) = lora { body.single("loras", entry); }
        let url = format!("https://fal.run/{}", lossy(&stored_string(model, budget)?));
        let token = concat(&[&utf16("Key "), &stored_string(self.settings.get("falToken", budget)?, budget)?]);
        let headers = [("Authorization", token), ("Content-Type", utf16("application/json"))];
        self.send(session, Provider::Fal, &url, &headers, &body.finish(), budget)
    }

    /// fal returns the image URL with `inlay`; otherwise it sets the emotion and, with no `return` after it, reaches the
    /// final `return ''`.
    fn fal_fetched(&mut self, session: &mut Session, fetched: &Fetched, budget: &Budget) -> Result<Flow, Fault> {
        if !fetched.ok { return Ok(Flow::Done(Finish::falsy().message(json_text(&mut self.held, &fetched.data, budget)?))); }
        let image = optional(Js::Value(&fetched.data), &["images", "0", "url"], budget)?;
        if !image.truthy() { return Ok(Flow::Done(Finish::falsy().message(json_text(&mut self.held, &fetched.data, budget)?))); }
        let image = wire::kept(&mut self.held, &[], image, budget)?;
        if self.inlay { return Ok(Flow::Done(Finish::returned(image))); }
        Ok(Flow::Done(Finish { returned: Some(Vec::new()), alert: None, emotion: Some((image, session.clock.now_ms())) }))
    }

    fn imagen(&mut self, session: &mut Session, budget: &Budget) -> Result<Flow, Fault> {
        let model = self.settings.get("ImagenModel", budget)?;
        let mut parameters = Body::new();
        parameters.raw("sampleCount", "1");
        parameters.value("aspectRatio", self.settings.get("ImagenAspectRatio", budget)?, budget)?;
        parameters.value("personGeneration", self.settings.get("ImagenPersonGeneration", budget)?, budget)?;
        if is(model, "imagen-4.0-generate-001") || is(model, "imagen-4.0-ultra-generate-001") {
            parameters.value("sampleImageSize", self.settings.get("ImagenImageSize", budget)?, budget)?;
        }
        let mut instance = Body::new();
        instance.text("prompt", &self.prompt, budget)?;
        let mut body = Body::new();
        body.single("instances", instance);
        body.object("parameters", parameters);
        let model = stored_string(model, budget)?;
        let key = stored_string(read(self.settings.get("google", budget)?, "accessToken", budget)?, budget)?;
        let url = format!("https://generativelanguage.googleapis.com/v1beta/models/{}:predict?key={}", lossy(&model), lossy(&key));
        self.send(session, Provider::Imagen, &url, &[("Content-Type", utf16("application/json"))], &body.finish(), budget)
    }

    /// Imagen returns the image whatever `returnSdData` is and sets no emotion.
    fn imagen_fetched(&mut self, fetched: &Fetched, budget: &Budget) -> Result<Flow, Fault> {
        if !fetched.ok { return Ok(Flow::Done(Finish::falsy().message(json_text(&mut self.held, &fetched.data, budget)?))); }
        let data = Js::Value(&fetched.data);
        let image = optional(data, &["predictions", "0", "bytesBase64Encoded"], budget)?;
        if !image.truthy() { return Ok(Flow::Done(Finish::falsy().message(json_text(&mut self.held, &fetched.data, budget)?))); }
        let mime = optional(data, &["predictions", "0", "mimeType"], budget)?;
        let mut prefix = if mime.truthy() { wire::kept(&mut self.held, &utf16("data:"), mime, budget)? } else { utf16("data:image/png") };
        prefix.extend(utf16(";base64,"));
        Ok(Flow::Done(Finish::returned(wire::kept(&mut self.held, &prefix, image, budget)?)))
    }

    fn settle(&mut self, flow: Result<Flow, Fault>, budget: &Budget) -> Result<Step<Generated>, ServiceError> {
        let mut alerts = Vec::new();
        let mut account = None;
        if !matches!(flow, Ok(Flow::Need(_))) {
            let last = match &flow { Ok(Flow::Done(finish)) => finish.alert.clone(), _ => None };
            for (error, text) in std::mem::take(&mut self.alerts).into_iter().chain(last) {
                let text = js::text(&text, budget)?;
                alerts.push(if error { Alert::Error(text) } else { Alert::Message(text) });
            }
            account = self.account.take().map(AccountWrite);
        }
        let generated = match flow {
            Ok(Flow::Need(need)) => return Ok(Step::Need(need)),
            Ok(Flow::Done(finish)) => Generated {
                outcome: Outcome::Resolved(match finish.returned {
                    Some(value) => Returned::Text(js::text(&value, budget)?),
                    None => Returned::False,
                }),
                alerts,
                emotion: match finish.emotion {
                    Some((image, time)) => Some(Emotion { image: js::text(&image, budget)?, time }),
                    None => None,
                },
                account,
            },
            Err(Fault::Thrown(error)) => Generated { outcome: Outcome::Rejected(js::text(&error, budget)?), alerts, emotion: None, account },
            Err(Fault::Stop(error)) => {
                self.waiting = Waiting::Finished;
                return Err(error);
            }
        };
        self.waiting = Waiting::Finished;
        Ok(Step::Done(generated))
    }
}

impl Machine for Generation {
    type Context = Session;
    type Output = Generated;

    fn start(&mut self, session: &mut Session, budget: &Budget) -> Result<Step<Generated>, ServiceError> {
        if !matches!(self.waiting, Waiting::Nothing) { return Err(ServiceError::Protocol("image-step-order")); }
        budget.check()?;
        let flow = self.begin(session, budget);
        self.settle(flow, budget)
    }

    fn resume(&mut self, session: &mut Session, reply: Reply, budget: &Budget) -> Result<Step<Generated>, ServiceError> {
        let waiting = std::mem::replace(&mut self.waiting, Waiting::Finished);
        let flow = match waiting {
            Waiting::Nothing | Waiting::Finished => return Err(ServiceError::Protocol("image-step-order")),
            _ if matches!(reply, Reply::Cancelled) => return Err(ServiceError::Cancelled),
            Waiting::Fetch(provider) => {
                budget.check()?;
                wire::fetched(reply, budget).and_then(|fetched| self.fetched(session, provider, fetched, budget))
            }
            Waiting::Form => {
                budget.check()?;
                self.form_replied(session, reply, budget)
            }
            Waiting::NovelAi(progress) => {
                budget.check()?;
                self.novelai_resumed(session, *progress, reply, budget)
            }
            Waiting::Comfy(state) => {
                budget.check()?;
                self.comfy_replied(session, *state, reply, budget)
            }
            Waiting::Wavespeed(state) => {
                budget.check()?;
                self.wavespeed_replied(session, *state, reply, budget)
            }
        };
        self.settle(flow, budget)
    }
}
