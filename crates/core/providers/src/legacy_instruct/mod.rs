//! `LLMFormat.OpenAILegacyInstruct` (`requestOpenAILegacyInstruct`, `src/ts/process/request/openAI/requests.ts`): the
//! OpenAI Completions request with the chat as `## <author>` sections, and `choices[0].text` without `##\n` as its
//! reply. The preview mode returns a fixed error text and builds no request.

pub mod project;

#[cfg(test)]
mod replay;

use crate::common::built::{finish, utf8, BuiltRequest};
use crate::common::js::{self, J};
use crate::common::jsprop::{finish_reason, read, stringify, Failed};
use crate::common::owner::{bound_message, buffered_failure, classify, BufferedReply};
use crate::common::params;
use crate::common::BuildError;
use risunest_ir::chat::{PromptMessage, Role};
use risunest_ir::provider::{FailureCategory, LlmFormat, ProviderCall, ProviderFailure};
use risunest_ir::{Budget, Text, Value};

/// What the preview mode returns for the legacy instruct models instead of a request.
pub const PREVIEW_RESULT: &str = "{\"error\":\"This model is not supported in preview mode\"}";

const DEFAULT_URL: &str = "https://api.openai.com/v1/completions";

/// What `requestOpenAILegacyInstruct` reads from `arg` and the database besides the [`ProviderCall`].
pub struct LegacyInstructInputs<'a> {
    /// `arg.key`: the reverse proxy or custom model key, when there is one.
    pub key: Option<&'a Text>,
    /// `db.openAIKey`.
    pub openai_key: &'a Text,
    /// `arg.customURL`.
    pub custom_url: Option<&'a Text>,
    /// `arg.maxTokens ?? db.maxResponse`.
    pub max_tokens: f64,
    /// `arg.temperature ?? db.temperature / 100`.
    pub temperature: f64,
    /// `db.PresensePenalty / 100` and `db.frequencyPenalty / 100`: the Send carries neither in `arg`.
    pub presence_penalty: f64,
    pub frequency_penalty: f64,
    /// `getAdditionalParameters(aiModel)`.
    pub additional_params: &'a [(Text, Text)],
}

/// The prompt: each message whose trimmed content is not empty as `\n## <author>\n<content>`, then `\n## Response\n`.
pub fn prompt(formated: &[PromptMessage], budget: &Budget) -> Result<Text, BuildError> {
    let mut output: Vec<u16> = Vec::new();
    for message in formated {
        budget.work(message.content.len_units().saturating_add(1))?;
        match message.own_content() {
            Some(Value::Null | Value::Undefined) => continue,
            Some(_) => return Err(BuildError::Thrown(js::text("m.content?.trim is not a function", budget)?)),
            None => {}
        }
        let content = message.content.trim(budget)?;
        if content.len_units() == 0 { continue; }
        output.extend(js::utf16("\n## "));
        match message.role {
            Role::User => output.extend(js::utf16("User")),
            Role::Assistant => output.extend(js::utf16("Assistant")),
            Role::System => output.extend(js::utf16("Instruction")),
            Role::Function | Role::Other => output.extend(message.role_text(budget)?.units()),
        }
        output.push(10);
        output.extend(content.units());
    }
    output.extend(js::utf16("\n## Response\n"));
    Ok(js::from_units(&output, budget)?)
}

/// Builds the request `requestOpenAILegacyInstruct` sends. The request is always buffered.
pub fn build_request(call: &ProviderCall, inputs: &LegacyInstructInputs<'_>, budget: &Budget) -> Result<BuiltRequest, BuildError> {
    if call.model.format != LlmFormat::OpenAILegacyInstruct { return Err(BuildError::Unsupported("format")); }
    let prompt = prompt(&call.messages, budget)?;
    let mut body = js::new_object();
    let mut put = |name: &str, value: J| js::set_str(&mut body, name, value, budget);
    put("model", js::str_value("gpt-3.5-turbo-instruct", budget)?)?;
    put("prompt", J::Str(prompt))?;
    put("max_tokens", J::Num(inputs.max_tokens))?;
    put("temperature", J::Num(inputs.temperature))?;
    put("top_p", J::Num(1.0))?;
    let stop = ["User:", " User:", "user:", " user:"].iter().map(|text| js::str_value(text, budget)).collect::<Result<_, _>>()?;
    put("stop", J::Arr(stop))?;
    put("presence_penalty", J::Num(inputs.presence_penalty))?;
    put("frequency_penalty", J::Num(inputs.frequency_penalty))?;
    let mut headers = js::new_object();
    js::set_str(&mut headers, "Content-Type", js::str_value("application/json", budget)?, budget)?;
    let key = inputs.key.unwrap_or(inputs.openai_key);
    js::set_str(&mut headers, "Authorization", J::Str(js::concat(&js::text("Bearer ", budget)?, key, budget)?), budget)?;
    params::apply_additional_parameters(&mut body, &mut headers, inputs.additional_params, budget)?;
    let url = match inputs.custom_url { Some(url) => utf8(url)?, None => DEFAULT_URL.to_owned() };
    finish(url, body, &headers, false, budget)
}

#[derive(Debug)]
pub enum LegacyInstructOutcome {
    /// `{ type: 'success', result }`.
    Success(Text),
    /// `{ type: 'fail', result }`.
    Fail(Text),
}

#[derive(Debug)]
pub struct LegacyInstructBuffered {
    pub result: LegacyInstructOutcome,
    /// Set when the outcome is a failure.
    pub failure: Option<ProviderFailure>,
    /// `finishReason`.
    pub finish: Option<Text>,
}

/// `text.replace(/##\n/g, '')`.
fn without_markers(text: &Text, budget: &Budget) -> Result<Text, BuildError> {
    let units = js::units(text);
    budget.work(units.len().saturating_add(1))?;
    let mut output = Vec::with_capacity(units.len());
    let mut index = 0;
    while index < units.len() {
        if units[index..].starts_with(&[35, 35, 10]) { index += 3; continue; }
        output.push(units[index]);
        index += 1;
    }
    Ok(js::from_units(&output, budget)?)
}

/// Reads one buffered reply the way `globalFetch` reports it and `requestOpenAILegacyInstruct` handles it. An `ok` reply
/// without `choices[0]` throws (`thrown`), and a `text` that is not a string throws at `replace` (`result-text-not-text`).
pub fn read_buffered(reply: &BufferedReply<'_>, http_error: &Text, budget: &Budget) -> Result<LegacyInstructBuffered, BuildError> {
    let classified = classify(reply, budget)?;
    let data = js::from_value(classified.data(), budget)?;
    if !classified.ok {
        let text = js::concat(http_error, &stringify(&data, budget)?, budget)?;
        let message = match (&classified.category, &classified.message) {
            (FailureCategory::Cancelled, _) => None,
            (_, Some(message)) => Some(bound_message(message, budget)?),
            (_, None) => Some(bound_message(&text, budget)?),
        };
        let failure = buffered_failure(classified.category.clone(), classified.status, message);
        return Ok(LegacyInstructBuffered { result: LegacyInstructOutcome::Fail(text), failure: Some(failure), finish: None });
    }
    let choices = read(Some(&data), "choices").map_err(Failed::from)?;
    let first = read(choices, "0").map_err(Failed::from)?;
    let Some(J::Str(text)) = read(first, "text").map_err(Failed::from)? else { return Err(BuildError::Unsupported("result-text-not-text")) };
    Ok(LegacyInstructBuffered { result: LegacyInstructOutcome::Success(without_markers(text, budget)?), failure: None, finish: finish_reason(first, budget)? })
}
