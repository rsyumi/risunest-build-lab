//! The `kei` branch of `generateAIImage`: the prompt posted to the account server with the stored account token, or,
//! when the stored account has none, the token of the account `localStorage.fallbackRisuToken` holds, which TS also
//! stores as the database's `account` when none is stored.

use super::comfy::json_parse;
use super::wire::{buffer_text, kept, Body, Fetched};
use super::{concat, optional, stored_string, Finish, Flow, Generation, Provider, Session};
use crate::exchange::ServiceError;
use crate::js::{lossy, read, units, utf16, Fault, Js};
use risunest_ir::{Budget, Text, Value};

impl Generation {
    pub(super) fn kei(&mut self, session: &mut Session, budget: &Budget) -> Result<Flow, Fault> {
        let Some(device) = self.settings.device.as_ref() else { return Err(ServiceError::Protocol("image-kei-device").into()) };
        let hub_url = units(&device.hub_url);
        let fallback = device.fallback_token.as_ref().map(units);
        let stored = self.settings.get("account", budget)?;
        let token = optional(stored, &["token"], budget)?;
        let auth = if token.truthy() {
            stored_string(token, budget)?
        } else {
            // `JSON.parse(localStorage.getItem("fallbackRisuToken"))`, where a missing item parses as `null`.
            let parsed = match fallback {
                Some(source) => json_parse(&source, budget)?,
                None => Value::Null,
            };
            let auth = stored_string(optional(Js::Value(&parsed), &["token"], budget)?, budget)?;
            // An existing account, such as a sionyw login, stays.
            if parsed.truthy() && !stored.truthy() { self.account = Some(parsed); }
            auth
        };
        let server = self.settings.get("keiServerURL", budget)?;
        let url = if server.truthy() { concat(&[&stored_string(server, budget)?, &utf16("/imaggen")]) } else { concat(&[&hub_url, &utf16("/kei/imaggen")]) };
        let mut body = Body::new();
        body.text("prompt", &self.prompt, budget)?;
        let body = body.finish();
        self.send(session, Provider::Kei, &lossy(&url), &[("x-api-key", auth)], &body, budget)
    }

    /// Nothing catches a thrown error here.
    pub(super) fn kei_fetched(&mut self, session: &mut Session, fetched: &Fetched, budget: &Budget) -> Result<Flow, Fault> {
        let data = Js::Value(&fetched.data);
        if !fetched.ok || !read(data, "success", budget)?.truthy() {
            let message = read(data, "message", budget)?;
            let chosen = if message.truthy() { message } else { data };
            let text = match chosen {
                Js::Value(value) => buffer_text(&mut self.held, value, budget)?,
                Js::Undefined => buffer_text(&mut self.held, &Value::Undefined, budget)?,
                Js::Number(number) => buffer_text(&mut self.held, &Value::Number(number), budget)?,
                Js::Unit(unit) => buffer_text(&mut self.held, &Value::Text(Text::from_units(&[unit], budget)?), budget)?,
            };
            return Ok(Flow::Done(Finish::falsy().message(text)));
        }
        let image = read(data, "data", budget)?;
        // TS returns `da.data.data` with `inlay` whatever it is; only a string or `false` is a result the callers take.
        if self.inlay && image.string().is_none() && !image.truthy() { return Ok(Flow::Done(Finish::falsy())); }
        let image = kept(&mut self.held, &[], image, budget)?;
        Ok(Flow::Done(if self.inlay { Finish::returned(image) } else { self.emotion(session, image) }))
    }
}
