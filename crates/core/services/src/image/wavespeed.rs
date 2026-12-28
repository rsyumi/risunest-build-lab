//! The `wavespeed` branch of `generateAIImage`: the task is submitted with `globalFetch`, its prediction is read with a
//! `GET` every three seconds until it completes, fails or ten minutes have passed, and the image is read from the result
//! URL as raw bytes.

use super::comfy::caught;
use super::wire::{base64, global_fetch, json_text, kept, raw_fetched, RawData, Request, MAX_RESPONSE_BYTES};
use super::{concat, copy, is, stored_string, Finish, Flow, Generation, Session, Waiting};
use crate::exchange::{Need, Reply, ServiceError, Step, Transport};
use crate::js::{lossy, read, response_json, text, thrown, trim, units, utf16, Fault, Js, Units};
use risunest_ir::budget::{Charge, OwnedVec};
use risunest_ir::chat::AssetRef;
use risunest_ir::provider::HttpMethod;
use risunest_ir::{json, Budget, Error, Text, Value};

/// The selectable part of a WaveSpeed model. The page sorts and searches these rows.
pub struct ImageModel {
    pub model_id: Text,
    pub name: Text,
    pub base_price: Value,
    pub kind: &'static str,
    pub supports_loras: bool,
}

pub enum ModelList {
    Models(OwnedVec<ImageModel>),
    Fetch,
    Parse,
    Invalid,
}

fn supports_loras(model: &Value, budget: &Budget) -> Result<bool, Error> {
    let Some(api) = model.get(b"api_schema", budget)? else { return Ok(false) };
    let Some(Value::Array(schemas)) = api.get(b"api_schemas", budget)? else { return Ok(false) };
    for schema in schemas.as_slice() {
        let Some(request) = schema.get(b"request_schema", budget)? else { continue };
        let Some(properties) = request.get(b"properties", budget)? else { continue };
        if properties.get(b"loras", budget)?.is_some() { return Ok(true); }
    }
    Ok(false)
}

/// The model picker always uses the fixed endpoint and native transport. Only the projection crosses IPC.
pub struct WavespeedModels {
    key: Text,
}

impl WavespeedModels {
    pub fn new(key: Text) -> Self { Self { key } }

    pub fn request(&self, budget: &Budget) -> Result<Step<ModelList>, ServiceError> {
        let key = units(&self.key);
        if trim(&key).is_empty() { return Ok(Step::Done(ModelList::Fetch)); }
        let headers = [("Authorization", concat(&[&utf16("Bearer "), &key]))];
        Ok(match global_get("https://api.wavespeed.ai/api/v3/models", &headers, false, budget)? {
            Request::Need(need) => Step::Need(need),
            Request::Failed(_) => Step::Done(ModelList::Fetch),
        })
    }

    pub fn response(&self, reply: Reply, budget: &Budget) -> Result<ModelList, ServiceError> {
        if matches!(reply, Reply::Cancelled) { return Err(ServiceError::Cancelled); }
        let data = match status_fetched(reply, budget) {
            Ok(status) if status.ok && status.data.truthy() => status.data,
            Err(Fault::Stop(error)) => return Err(error),
            _ => return Ok(ModelList::Fetch),
        };
        let data = if let Value::Text(source) = data {
            match json::parse_json_text(&source, budget) {
                Ok(value) => value,
                Err(Error::Syntax { .. }) => return Ok(ModelList::Parse),
                Err(error) => return Err(error.into()),
            }
        } else { data };
        let Some(&Value::Number(code)) = data.get(b"code", budget)? else { return Ok(ModelList::Invalid) };
        if code != 200.0 { return Ok(ModelList::Invalid); }
        let Some(Value::Array(rows)) = data.get(b"data", budget)? else { return Ok(ModelList::Invalid) };
        let mut models = OwnedVec::new(budget)?;
        let secret = self.key.trim(budget)?;
        for row in rows.as_slice() {
            let kind = match row.get(b"type", budget)? {
                Some(Value::Text(kind)) if kind.equals_ascii(b"text-to-image") => "text-to-image",
                Some(Value::Text(kind)) if kind.equals_ascii(b"image-to-image") => "image-to-image",
                _ => continue,
            };
            let Some(Value::Text(model_id)) = row.get(b"model_id", budget)? else { continue };
            let Some(Value::Text(name)) = row.get(b"name", budget)? else { continue };
            if model_id.len_units() == 0 || name.len_units() == 0 { continue; }
            let base_price = match row.get(b"base_price", budget)? {
                Some(Value::Number(price)) if price.is_finite() => Value::Number(*price),
                Some(Value::Text(price)) => Value::Text(price.copy(budget)?),
                _ => Value::Null,
            };
            if secret.len_units() >= 8 {
                for field in [model_id, name].into_iter().chain(match &base_price {
                    Value::Text(price) => Some(price),
                    _ => None,
                }) {
                    if field.index_of(&secret, budget)?.is_some() { return Ok(ModelList::Invalid); }
                }
            }
            models.push(ImageModel {
                model_id: model_id.copy(budget)?, name: name.copy(budget)?, base_price, kind,
                supports_loras: supports_loras(row, budget)?,
            })?;
        }
        Ok(ModelList::Models(models))
    }
}

/// `MAX_WAIT_TIME`: the poll stops once more than this has passed since the task was submitted.
const MAX_WAIT_MS: f64 = 600_000.0;
const POLL_INTERVAL_MS: f64 = 3000.0;

enum Stage {
    /// `readImage(currentChar.image)`, before the task is submitted to `submit`, whose bytes `_kept` holds.
    Asset { submit: String, _kept: Charge },
    Submit,
    Poll,
    Wait,
    Result,
}

/// The polling state. Its copies are charged as the call keeps them: `bearer` and `id` through the call's `held`.
pub(super) struct Wavespeed {
    /// `"Bearer " + config.key`.
    bearer: Units,
    /// The task id, once the task is submitted.
    id: Units,
    start: f64,
    stage: Stage,
}

/// What `globalFetch` resolves to, with the status: `400` for a request that did not complete or a body that is not
/// JSON.
struct Status {
    ok: bool,
    code: u16,
    data: Value,
}

fn status_fetched(reply: Reply, budget: &Budget) -> Result<Status, Fault> {
    match reply {
        Reply::Http(response) => match response_json(&response.body, budget) {
            Ok(data) => Ok(Status { ok: (200..=299).contains(&response.status), code: response.status, data }),
            Err(Fault::Thrown(error)) => Ok(Status { ok: false, code: 400, data: Value::Text(text(&error, budget)?) }),
            Err(stop) => Err(stop),
        },
        Reply::Failed { error } => Ok(Status { ok: false, code: 400, data: Value::Text(error) }),
        _ => Err(ServiceError::Protocol("image-reply").into()),
    }
}

fn global_get(url: &str, headers: &[(&str, Units)], plain_fetch: bool, budget: &Budget) -> Result<Request, Error> {
    let transport = if plain_fetch { Transport::WebView } else { Transport::Native };
    crate::fetch::global_fetch(url, HttpMethod::Get, headers, Vec::new, transport, MAX_RESPONSE_BYTES, budget)
}

fn no_result() -> Finish { Finish::falsy().message(utf16("Task finished but no result URL")) }

impl Generation {
    pub(super) fn wavespeed(&mut self, session: &mut Session, budget: &Budget) -> Result<Flow, Fault> {
        let config = self.settings.get("wavespeedImage", budget)?;
        let key = read(config, "key", budget)?;
        if !key.truthy() { return Ok(Flow::Done(Finish::falsy().message(utf16("Please enter wavespeed API key")))); }
        let bearer = concat(&[&utf16("Bearer "), &stored_string(key, budget)?]);
        let submit = format!("https://api.wavespeed.ai/api/v3/{}", lossy(&stored_string(read(config, "model", budget)?, budget)?));
        self.held.charge(bearer.len(), budget)?;
        let mode = read(config, "reference_mode", budget)?;
        let mut state = Wavespeed { bearer, id: Vec::new(), start: 0.0, stage: Stage::Submit };
        if is(mode, "character") {
            // `readImage(currentChar.image)` throws for `undefined` before it reads anything.
            let Some(image) = &self.character_image else { return Err(thrown("TypeError: Cannot read properties of undefined (reading 'startsWith')")) };
            let image = text(image, budget)?;
            state.stage = Stage::Asset { _kept: budget.reserve_owned(submit.len())?, submit };
            self.waiting = Waiting::Wavespeed(Box::new(state));
            return Ok(Flow::Need(Need::ReadAsset(AssetRef(image))));
        }
        let reference = if is(mode, "image") { Some(copy_js(read(config, "reference_base64image", budget)?, budget)?) } else { None };
        self.wavespeed_submit(session, state, &submit, reference, budget)
    }

    /// The body, and the submit request inside the `try`.
    fn wavespeed_submit(&mut self, session: &mut Session, mut state: Wavespeed, submit: &str, reference: Option<Value>, budget: &Budget) -> Result<Flow, Fault> {
        let config = self.settings.get("wavespeedImage", budget)?;
        let mut body = Value::Object(OwnedVec::new(budget)?);
        body.define(Text::from_str("prompt", budget)?, Value::Text(text(&self.prompt, budget)?), budget)?;
        if let Some(image) = reference.filter(Value::truthy) {
            let mut images = OwnedVec::new(budget)?;
            images.push(image)?;
            body.define(Text::from_str("images", budget)?, Value::Array(images), budget)?;
        }
        if let Js::Value(Value::Array(items)) = read(config, "loras", budget)? {
            let mut loras = OwnedVec::new(budget)?;
            for lora in items.as_slice() {
                budget.work(1)?;
                let lora = Js::Value(lora);
                if !lora.truthy() { continue; }
                let path = read(lora, "path", budget)?;
                if !path.truthy() { continue; }
                let Some(path) = path.string() else { return Err(thrown("TypeError: lora.path.trim is not a function")) };
                if trim(&path).is_empty() { continue; }
                let scale = match read(lora, "scale", budget)? {
                    Js::Value(Value::Number(number)) => *number,
                    Js::Number(number) => number,
                    _ => 1.0,
                };
                let mut entry = Value::Object(OwnedVec::new(budget)?);
                entry.define(Text::from_str("path", budget)?, Value::Text(text(&path, budget)?), budget)?;
                entry.define(Text::from_str("scale", budget)?, Value::Number(scale), budget)?;
                loras.push(entry)?;
            }
            body.define(Text::from_str("loras", budget)?, Value::Array(loras), budget)?;
        }
        let body = json::stringify(&body, budget)?.map_or_else(Vec::new, |text| units(&text));
        budget.work(submit.len() + body.len() + 1)?;
        let plain_fetch = self.settings.get("usePlainFetch", budget)?.truthy();
        let headers = [("Content-Type", utf16("application/json")), ("Authorization", state.bearer.clone())];
        match global_fetch(submit, &headers, &body, plain_fetch, budget)? {
            Request::Need(need) => {
                state.stage = Stage::Submit;
                self.waiting = Waiting::Wavespeed(Box::new(state));
                Ok(Flow::Need(need))
            }
            Request::Failed(data) => {
                let data = Value::Text(text(&data, budget)?);
                caught(self.wavespeed_submitted(session, state, Status { ok: false, code: 400, data }, budget))
            }
        }
    }

    fn wavespeed_submitted(&mut self, session: &mut Session, mut state: Wavespeed, status: Status, budget: &Budget) -> Result<Flow, Fault> {
        if !status.ok {
            let prefix = utf16(&format!("Submit task failed {}: ", status.code));
            return Ok(Flow::Done(Finish::falsy().message(kept(&mut self.held, &prefix, Js::Value(&status.data), budget)?)));
        }
        let id = read(read(Js::Value(&status.data), "data", budget)?, "id", budget)?;
        state.id = kept(&mut self.held, &[], id, budget)?;
        state.start = session.clock.now_ms();
        self.wavespeed_poll(session, state, budget)
    }

    fn wavespeed_poll(&mut self, session: &mut Session, mut state: Wavespeed, budget: &Budget) -> Result<Flow, Fault> {
        if session.clock.now_ms() - state.start > MAX_WAIT_MS {
            self.alerts.push((false, utf16("Task timeout after 600s")));
            return Ok(Flow::Done(no_result()));
        }
        let plain_fetch = self.settings.get("usePlainFetch", budget)?.truthy();
        let endpoint = format!("https://api.wavespeed.ai/api/v3/predictions/{}/result", lossy(&state.id));
        match global_get(&endpoint, &[("Authorization", state.bearer.clone())], plain_fetch, budget)? {
            Request::Need(need) => {
                state.stage = Stage::Poll;
                self.waiting = Waiting::Wavespeed(Box::new(state));
                Ok(Flow::Need(need))
            }
            Request::Failed(data) => {
                let data = Value::Text(text(&data, budget)?);
                self.wavespeed_polled(session, state, Status { ok: false, code: 400, data }, budget)
            }
        }
    }

    fn wavespeed_polled(&mut self, session: &mut Session, mut state: Wavespeed, status: Status, budget: &Budget) -> Result<Flow, Fault> {
        if !status.ok {
            let alert = json_text(&mut self.held, &status.data, budget)?;
            self.alerts.push((false, alert));
            return Ok(Flow::Done(no_result()));
        }
        let task = read(Js::Value(&status.data), "data", budget)?;
        let current = read(task, "status", budget)?;
        if is(current, "completed") {
            let output = read(read(task, "outputs", budget)?, "0", budget)?;
            if !output.truthy() { return Ok(Flow::Done(no_result())); }
            // `globalFetch` makes a string of the URL inside its own `try`.
            let url = match kept(&mut self.held, &[], output, budget) {
                Ok(url) => Ok(lossy(&url)),
                Err(Fault::Thrown(error)) => Err(error),
                Err(stop) => return Err(stop),
            };
            return self.wavespeed_result(session, state, url, budget);
        }
        if is(current, "failed") {
            let alert = json_text(&mut self.held, &status.data, budget)?;
            self.alerts.push((false, alert));
            return Ok(Flow::Done(no_result()));
        }
        state.stage = Stage::Wait;
        self.waiting = Waiting::Wavespeed(Box::new(state));
        Ok(Flow::Need(Need::Wait { ms: POLL_INTERVAL_MS }))
    }

    fn wavespeed_result(&mut self, session: &mut Session, mut state: Wavespeed, url: Result<String, Units>, budget: &Budget) -> Result<Flow, Fault> {
        let plain_fetch = self.settings.get("usePlainFetch", budget)?.truthy();
        let request = match url {
            Ok(url) => global_get(&url, &[("Authorization", state.bearer.clone())], plain_fetch, budget)?,
            Err(error) => Request::Failed(error),
        };
        match request {
            Request::Need(need) => {
                state.stage = Stage::Result;
                self.waiting = Waiting::Wavespeed(Box::new(state));
                Ok(Flow::Need(need))
            }
            Request::Failed(data) => self.wavespeed_image(session, Reply::Failed { error: text(&data, budget)? }, budget),
        }
    }

    /// The result read with `rawResponse: true`: `data` is the body's bytes, or the text of what failed.
    fn wavespeed_image(&mut self, session: &mut Session, reply: Reply, budget: &Budget) -> Result<Flow, Fault> {
        let content_type = match &reply { Reply::Http(response) => response.header("content-type"), _ => None };
        let body = match raw_fetched(reply)? {
            (_, RawData::Text(error)) => {
                let error = Value::Text(Text::from_units(&error, budget)?);
                return Ok(Flow::Done(Finish::falsy().message(json_text(&mut self.held, &error, budget)?)));
            }
            (true, RawData::Bytes(body)) => body,
            (false, RawData::Bytes(body)) => {
                // `JSON.stringify` of a `Uint8Array`: `"index":byte` for each byte, joined with commas, in braces.
                let digits = |number: usize| number.checked_ilog10().map_or(1, |log| log as usize + 1);
                budget.work(body.len().saturating_mul(10) + 2)?;
                let members: usize = body.iter().enumerate().map(|(index, &byte)| digits(index) + digits(usize::from(byte)) + 3).sum();
                let length = 2 + members + body.len().saturating_sub(1);
                self.held.charge(length, budget)?;
                let mut shown = Vec::with_capacity(length);
                shown.push(u16::from(b'{'));
                for (index, byte) in body.iter().enumerate() {
                    if index != 0 { shown.push(u16::from(b',')); }
                    shown.extend(format!("\"{index}\":{byte}").encode_utf16());
                }
                shown.push(u16::from(b'}'));
                return Ok(Flow::Done(Finish::falsy().message(shown)));
            }
        };
        let content_type = content_type.filter(|value| !value.is_empty()).unwrap_or_else(|| "image/jpeg".to_owned());
        let prefix = utf16(&format!("data:{};base64,", content_type.split(';').next().unwrap_or_default()));
        let length = prefix.len() + body.len().div_ceil(3) * 4;
        self.held.charge(length, budget)?;
        let mut image = Vec::with_capacity(length);
        image.extend_from_slice(&prefix);
        base64(&body, &mut image);
        Ok(Flow::Done(if self.inlay { Finish::returned(image) } else { self.emotion(session, image) }))
    }

    pub(super) fn wavespeed_replied(&mut self, session: &mut Session, mut state: Wavespeed, reply: Reply, budget: &Budget) -> Result<Flow, Fault> {
        match std::mem::replace(&mut state.stage, Stage::Submit) {
            // `readImage` comes before the `try`, so what it throws rejects the call.
            Stage::Asset { submit, .. } => {
                let bytes = match reply {
                    Reply::Asset(bytes) => bytes,
                    Reply::Failed { error } => return Err(Fault::Thrown(units(&error))),
                    _ => return Err(ServiceError::Protocol("image-reply").into()),
                };
                // The encoded copy lives until it becomes the body's text.
                let length = bytes.len().div_ceil(3) * 4;
                budget.work(length + 1)?;
                let _encoded = budget.reserve_owned(length.saturating_mul(2))?;
                let mut encoded = Vec::with_capacity(length);
                base64(&bytes, &mut encoded);
                let reference = if encoded.is_empty() { None } else { Some(Value::Text(Text::from_units(&encoded, budget)?)) };
                self.wavespeed_submit(session, state, &submit, reference, budget)
            }
            Stage::Submit => {
                let status = status_fetched(reply, budget)?;
                caught(self.wavespeed_submitted(session, state, status, budget))
            }
            Stage::Poll => {
                let status = status_fetched(reply, budget)?;
                caught(self.wavespeed_polled(session, state, status, budget))
            }
            Stage::Wait => {
                if !matches!(reply, Reply::Waited) { return Err(ServiceError::Protocol("image-reply").into()); }
                caught(self.wavespeed_poll(session, state, budget))
            }
            Stage::Result => caught(self.wavespeed_image(session, reply, budget)),
        }
    }
}

/// A stored value as `body.images = [value]` puts it in the body.
fn copy_js(value: Js<'_>, budget: &Budget) -> Result<Value, Fault> {
    Ok(match value {
        Js::Undefined => Value::Undefined,
        Js::Value(value) => copy(value, budget)?,
        Js::Number(number) => Value::Number(number),
        Js::Unit(unit) => Value::Text(Text::from_units(&[unit], budget)?),
    })
}
