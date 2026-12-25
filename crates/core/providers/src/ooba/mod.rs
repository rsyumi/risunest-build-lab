//! The text-generation-webui formats: `LLMFormat.Ooba` (`requestOoba`, the OpenAI-style `/v1/completions` endpoint) in
//! [`completions`] and `LLMFormat.OobaLegacy` (`requestOobaLegacy`, the `/api/v1/generate` endpoint, `mancer`) in
//! [`legacy`] (`src/ts/process/request/request.ts`). The legacy format also supports a WebSocket stream.

pub mod completions;
pub mod legacy;
pub mod project;

#[cfg(test)]
mod replay;

use crate::common::js::{self, J};
use crate::common::jsprop::stringify;
use crate::common::owner::{bound_message, buffered_failure, Classified};
use crate::common::BuildError;
use crate::text_completion::stop_strings;
use risunest_ir::provider::{FailureCategory, ProviderFailure};
use risunest_ir::{Budget, Error, Text, Value};

/// Where a buffered [`legacy`] request goes and which key it carries.
#[derive(Default)]
pub enum LegacyServer {
    /// `db.textgenWebUIBlockingURL` with `db.mancerHeader`.
    #[default]
    Stock,
    /// `db.textgenWebUIBlockingURL` without a key, for a custom model that lacks an address or a key.
    WithoutKey,
    /// The address and the key of a custom model.
    Custom { url: Text, key: Text },
}

/// The database fields the two formats read.
pub struct OobaSettings {
    /// `db.textgenWebUIBlockingURL`.
    pub blocking_url: Text,
    /// `db.textgenWebUIStreamURL`.
    pub stream_url: Text,
    /// `db.ooba`, read with JavaScript property semantics (a missing field is `undefined`).
    pub ooba: Value,
    /// `db.ooba.formating.userPrefix`; `None` when it is `undefined`.
    pub user_prefix: Option<Text>,
    /// `db.username`.
    pub username: Text,
    /// `db.localStopStrings` after `risuChatParser(v.replace(/\\n/g, "\n"))` ([`unescape_stop_string`] and CBS), when
    /// the stored list is truthy.
    pub local_stop_strings: Option<Vec<Text>>,
    /// `db.top_p`.
    pub top_p: f64,
    /// `db.PresensePenalty` and `db.frequencyPenalty`, unscaled.
    pub presence_penalty: f64,
    pub frequency_penalty: f64,
    /// `db.maxResponse` and `db.temperature` (unscaled), which the legacy body reads directly.
    pub max_response: f64,
    pub temperature: f64,
    /// `db.reverseProxyOobaArgs`.
    pub ooba_args: Value,
    /// `db.mancerHeader`.
    pub mancer_header: Text,
    pub legacy_server: LegacyServer,
    /// `getAdditionalParameters(aiModel)`.
    pub additional_params: Vec<(Text, Text)>,
}

impl std::fmt::Debug for OobaSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("OobaSettings")
            .field("blocking_url", &format_args!("<redacted>"))
            .field("stream_url", &format_args!("<redacted>"))
            .field("user_prefix", &self.user_prefix)
            .field("username", &self.username)
            .field("local_stop_strings", &self.local_stop_strings.as_ref().map(Vec::len))
            .field("mancer_header", &format_args!("<redacted>"))
            .field("additional_params", &format_args!("{} entries", self.additional_params.len()))
            .finish_non_exhaustive()
    }
}

/// `v.replace(/\\n/g, "\n")`: every two-unit `\n` in a `localStopStrings` entry becomes a line feed.
pub fn unescape_stop_string(entry: &Text, budget: &Budget) -> Result<Text, Error> {
    let units = js::units(entry);
    let mut output = Vec::with_capacity(units.len());
    let mut index = 0;
    while index < units.len() {
        if units[index..].starts_with(&[92, 110]) { output.push(10); index += 2; continue; }
        output.push(units[index]);
        index += 1;
    }
    js::from_units(&output, budget)
}

/// What `requestChatDataMain` takes from `arg` besides the [`ProviderCall`](risunest_ir::provider::ProviderCall).
pub struct OobaInputs<'a> {
    /// `targ.aiModel`.
    pub ai_model: &'a Text,
    /// `applyChatTemplate(formated)`, rendered by the template stage.
    pub prompt: &'a Text,
    /// `arg.maxTokens ?? db.maxResponse`.
    pub max_tokens: f64,
    /// `arg.temperature ?? db.temperature / 100`.
    pub temperature: f64,
    /// `arg.PresensePenalty` and `arg.frequencyPenalty`.
    pub presence_penalty: Option<f64>,
    pub frequency_penalty: Option<f64>,
    pub settings: &'a OobaSettings,
}

/// The stop list both formats send: `getStopStrings(false)`, or the evaluated `db.localStopStrings` when it is set.
fn stop_list(settings: &OobaSettings, budget: &Budget) -> Result<J, BuildError> {
    let list = match &settings.local_stop_strings {
        None => stop_strings(settings.user_prefix.as_ref(), &settings.username, budget)?,
        Some(local) => local.iter().map(|entry| entry.copy(budget).map(Some)).collect::<Result<_, _>>()?,
    };
    Ok(J::Arr(list.into_iter().map(|entry| entry.map_or(J::Undefined, J::Str)).collect()))
}

#[derive(Debug)]
pub enum OobaOutcome {
    /// `{ type: 'success', result }`.
    Success(Text),
    /// `{ type: 'fail', result }`.
    Fail(Text),
}

#[derive(Debug)]
pub struct OobaBuffered {
    pub result: OobaOutcome,
    /// Set when the outcome is a failure.
    pub failure: Option<ProviderFailure>,
    /// `finishReason`. Mancer reports none.
    pub finish: Option<Text>,
}

/// `language.errors.httpError + JSON.stringify(res.data)` for a reply that is not `ok`.
fn http_failure(classified: &Classified<'_>, http_error: &Text, budget: &Budget) -> Result<OobaBuffered, BuildError> {
    let data = js::from_value(classified.data(), budget)?;
    let text = js::concat(http_error, &stringify(&data, budget)?, budget)?;
    let message = match (&classified.category, &classified.message) {
        (FailureCategory::Cancelled, _) => None,
        (_, Some(message)) => Some(bound_message(message, budget)?),
        (_, None) => Some(bound_message(&text, budget)?),
    };
    Ok(OobaBuffered { result: OobaOutcome::Fail(text), failure: Some(buffered_failure(classified.category.clone(), classified.status, message)), finish: None })
}
