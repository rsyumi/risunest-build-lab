//! The Mistral branch of `requestOpenAI` (`openAI/requests.ts`, `LLMFormat.Mistral`): the chat is folded into strictly
//! alternating `system`/`user`/`assistant` messages and sent to `v1/chat/completions` with four sampling parameters.

use crate::common::built::{finish, url_text, BuiltRequest};
use crate::common::js::{self, J};
use crate::common::{jsprop, params};
use crate::common::settings::SamplingSettings;
use crate::common::BuildError;
use crate::openai_compatible::request::{check_content, has_tool_calls, has_tool_marker, user_content, DecodedToolCall};
use risunest_ir::chat::Role;
use risunest_ir::provider::{LlmFlag, LlmFormat, ProviderCall};
use risunest_ir::{Budget, Error, Text};

const DEFAULT_URL: &str = "https://api.mistral.ai/v1/chat/completions";

/// The database fields the Mistral branch and the shared message preparation read.
pub struct MistralSettings {
    /// `db.mistralKey`.
    pub mistral_key: Text,
    /// `db.newOAIHandle`.
    pub new_oai_handle: bool,
    pub gpt_vision_quality: Text,
    /// `db.reverseProxyOobaMode`.
    pub reverse_proxy_ooba_mode: bool,
}

impl std::fmt::Debug for MistralSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("MistralSettings").field("mistral_key", &"<redacted>")
            .field("new_oai_handle", &self.new_oai_handle).field("reverse_proxy_ooba_mode", &self.reverse_proxy_ooba_mode).finish()
    }
}

/// What `requestChatDataMain` takes from `arg` besides the [`ProviderCall`].
pub struct MistralInputs<'a> {
    /// `targ.aiModel`, which is also the `model` sent.
    pub ai_model: &'a Text,
    /// `arg.key`.
    pub key: Option<&'a Text>,
    /// `arg.customURL`.
    pub custom_url: Option<&'a Text>,
    /// `arg.maxTokens`.
    pub max_tokens: f64,
    pub sampling: &'a SamplingSettings,
    pub settings: &'a MistralSettings,
}

/// A chat entry as the fold reads it: `role` and `content`.
struct Entry {
    role: Text,
    content: J,
}

fn entry_json(entry: Entry, budget: &Budget) -> Result<J, BuildError> {
    let mut object = js::new_object();
    js::set_str(&mut object, "role", J::Str(entry.role), budget)?;
    js::set_str(&mut object, "content", entry.content, budget)?;
    Ok(object)
}

/// `processToolCalls(text, originalMessage)` as the fold reads its result: role, content and whether `newOAIHandle`
/// keeps the entry when its content is empty (a tool call or a tool reply). `new_chat` is the original memo's
/// `NewChat` reset, which the assistant entries keep.
fn process_tool_calls(
    content: &Text, new_chat: bool, decode: &mut dyn FnMut(&Text) -> Result<Option<DecodedToolCall>, Error>, budget: &Budget,
) -> Result<Vec<(&'static str, Text, bool)>, BuildError> {
    let all = js::units(content);
    let open = js::utf16("<tool_call>");
    let close = js::utf16("</tool_call>");
    let assistant = |units: &[u16]| -> Result<Text, BuildError> { if new_chat { Ok(js::text("", budget)?) } else { Ok(js::from_units(units, budget)?) } };
    let mut processed = Vec::new();
    let mut current: Vec<u16> = Vec::new();
    let mut at = 0;
    while at < all.len() {
        let Some(start) = js::find_units(&all, &open, at) else { current.extend_from_slice(&all[at..]); break };
        let Some(end) = js::find_units(&all, &close, start + open.len()) else { current.extend_from_slice(&all[at..]); break };
        current.extend_from_slice(&all[at..start]);
        let inner = js::from_units(&all[start + open.len()..end], budget)?;
        if let Some(call) = decode(&inner)? {
            processed.push(("assistant", assistant(&current)?, true));
            let texts: Vec<&Text> = call.response_texts.iter().collect();
            processed.push(("tool", js::join(&texts, "\n", budget)?, true));
            current.clear();
        }
        at = end + close.len();
    }
    if js::from_units(&current, budget)?.trim(budget)?.len_units() != 0 { processed.push(("assistant", assistant(&current)?, false)); }
    Ok(processed)
}

/// Builds the request. `call.messages` are the messages after `reformat`. `decode_tool_call` answers `decodeToolCall`
/// for a `<tool_call>` marker in message content.
pub fn build_request(
    call: &ProviderCall, inputs: &MistralInputs<'_>, decode_tool_call: &mut dyn FnMut(&Text) -> Result<Option<DecodedToolCall>, Error>,
    budget: &Budget,
) -> Result<BuiltRequest, BuildError> {
    let settings = inputs.settings;
    if call.model.format != LlmFormat::Mistral { return Err(BuildError::Unsupported("format")); }

    // The preparation `requestOpenAI` does for every format.
    let mut chat: Vec<(Text, J, bool)> = Vec::new();
    for message in &call.messages {
        let new_chat = settings.new_oai_handle && message.memo.as_ref().is_some_and(|memo| js::starts_with(memo, "NewChat"));
        check_content(message, budget)?;
        if has_tool_marker(message) {
            for (role, text, keep) in process_tool_calls(&message.content, new_chat, decode_tool_call, budget)? {
                chat.push((js::text(role, budget)?, J::Str(text), keep));
            }
            continue;
        }
        let media = message.multimodals.as_deref().unwrap_or_default();
        let content = if new_chat && message.role != Role::Function {
            J::Str(js::text("", budget)?)
        } else if message.role == Role::User && !media.is_empty() {
            user_content(media, js::content_of(message, budget)?, &settings.gpt_vision_quality, budget)?
        } else {
            js::content_of(message, budget)?
        };
        let role = message.role_text(budget)?;
        let keep = (message.role == Role::Function && !media.is_empty()) || has_tool_calls(message) || role.equals_ascii(b"tool");
        chat.push((role, content, keep));
    }
    if inputs.ai_model.equals_ascii(b"reverse_proxy") && settings.reverse_proxy_ooba_mode {
        let mut system = Vec::new();
        for (role, content, _) in &mut chat {
            if let (true, J::Str(text)) = (role.equals_ascii(b"system"), content) {
                system.push(std::mem::replace(text, js::text("", budget)?));
            }
        }
        if !system.is_empty() {
            let parts: Vec<_> = system.iter().collect();
            chat.push((js::text("system", budget)?, J::Str(js::join(&parts, "\n", budget)?), false));
        }
    }
    if settings.new_oai_handle { chat.retain(|(_, content, kept)| *kept || !matches!(content, J::Str(text) if text.len_units() == 0)); }
    let developer = call.model.flags.contains(&LlmFlag::DeveloperRole);

    // The fold into alternating roles.
    let mut folded: Vec<Entry> = Vec::new();
    for (role, content, _) in chat {
        let name = if developer && role.equals_ascii(b"system") { js::text("developer", budget)? } else { role };
        let system = name.equals_ascii(b"system");
        if folded.is_empty() {
            if system || name.equals_ascii(b"user") {
                folded.push(Entry { role: name, content });
            } else {
                let text = jsprop::to_text(&content, budget)?;
                folded.push(Entry { role: js::text("system", budget)?, content: J::Str(js::join(&[&name, &text], ":", budget)?) });
            }
            continue;
        }
        let last = folded.last_mut().expect("nonempty");
        let same = last.role.equals(&name);
        if same || (system && last.role.equals_ascii(b"user")) {
            // Only the concatenation arms coerce a content array to a comma-separated string.
            let separator = if same { "\n" } else { "\nSystem:" };
            let previous = jsprop::to_text(&last.content, budget)?;
            let next = jsprop::to_text(&content, budget)?;
            last.content = J::Str(js::join(&[&previous, &next], separator, budget)?);
        } else if system {
            let text = jsprop::to_text(&content, budget)?;
            folded.push(Entry { role: js::text("user", budget)?, content: J::Str(js::concat(&js::text("System:", budget)?, &text, budget)?) });
        } else {
            folded.push(Entry { role: if name.equals_ascii(b"function") { js::text("user", budget)? } else { name }, content });
        }
    }

    let mut body = js::new_object();
    js::set_str(&mut body, "model", J::Str(inputs.ai_model.copy(budget)?), budget)?;
    let messages = folded.into_iter().map(|entry| entry_json(entry, budget)).collect::<Result<Vec<_>, _>>()?;
    js::set_str(&mut body, "messages", J::Arr(messages), budget)?;
    js::set_str(&mut body, "safe_prompt", J::Bool(false), budget)?;
    js::set_str(&mut body, "max_tokens", J::Num(inputs.max_tokens), budget)?;
    let names: Vec<Text> = ["temperature", "presence_penalty", "frequency_penalty", "top_p"].iter().map(|name| js::text(name, budget)).collect::<Result<_, _>>()?;
    for (name, value) in params::apply_parameters(&names, inputs.sampling, &call.mode, &call.model.id, budget)? {
        js::set(&mut body, name, js::from_value(&value, budget)?, budget)?;
    }

    let key = inputs.key.unwrap_or(&settings.mistral_key);
    let mut headers = js::new_object();
    js::set_str(&mut headers, "Authorization", J::Str(js::concat(&js::text("Bearer ", budget)?, key, budget)?), budget)?;
    let url = match inputs.custom_url { Some(url) => url_text(url), None => DEFAULT_URL.to_owned() };
    finish(url, body, &headers, false, budget)
}

