//! The explicit prompt cache points of GPT-5.6 (`src/ts/process/request/openAI/promptCache.ts`).

use super::js::{self, J};
use super::BuildError;
use risunest_ir::{Budget, Error, Text};

const BREAKPOINT: &str = "prompt_cache_breakpoint";
const CHAT_PARTS: &[&str] = &["text", "image_url", "input_audio", "file", "refusal"];
const RESPONSES_PARTS: &[&str] = &["input_text", "input_image", "input_file"];

/// `isGPT56Model(model)`.
pub(crate) fn takes_breakpoints(model: &Text) -> bool { model.equals_ascii(b"gpt-5.6") || js::starts_with(model, "gpt-5.6-") }

fn mark(part: &mut J, budget: &Budget) -> Result<(), Error> {
    let mut breakpoint = js::new_object();
    js::set_str(&mut breakpoint, "mode", js::str_value("explicit", budget)?, budget)?;
    js::set_str(part, BREAKPOINT, breakpoint, budget)
}

/// `addPromptCacheBreakpoint(content, supportedTypes)`: marks the last part that can hold a breakpoint.
fn mark_last(content: &mut [J], types: &[&str], budget: &Budget) -> Result<(), BuildError> {
    for part in content.iter_mut().rev() {
        if matches!(part, J::Undefined | J::Null) {
            return Err(BuildError::Thrown(js::text("Cannot read properties of null (reading 'type')", budget)?));
        }
        if matches!(js::get(part, "type"), Some(J::Str(kind)) if types.iter().any(|name| kind.equals_ascii(name.as_bytes()))) {
            return Ok(mark(part, budget)?);
        }
    }
    Ok(())
}

/// [`mark_last`] for the content of a Responses input item.
pub(crate) fn mark_responses_content(content: &mut [J], budget: &Budget) -> Result<(), BuildError> { mark_last(content, RESPONSES_PARTS, budget) }

/// `applyGPT56ChatCachePoints(messages, model)`: `cachePoint` never reaches the provider.
pub(crate) fn apply_chat_cache_points(messages: &mut [J], model: &Text, budget: &Budget) -> Result<(), BuildError> {
    let takes = takes_breakpoints(model);
    for message in messages {
        let point = js::get(message, "cachePoint").is_some_and(js::truthy);
        js::delete(message, "cachePoint");
        if !takes || !point { continue; }
        match js::get_mut(message, "content") {
            Some(J::Arr(content)) => mark_last(content, CHAT_PARTS, budget)?,
            Some(content @ J::Str(_)) => {
                let mut part = js::new_object();
                js::set_str(&mut part, "type", js::str_value("text", budget)?, budget)?;
                js::set_str(&mut part, "text", std::mem::replace(content, J::Undefined), budget)?;
                mark(&mut part, budget)?;
                *content = J::Arr(vec![part]);
            }
            _ => {}
        }
    }
    Ok(())
}

/// `getGPT56PromptCacheKey(model, items, chatSessionId)`.
pub(crate) fn cache_key(model: &Text, items: &[J], chat_session_id: Option<&Text>, budget: &Budget) -> Result<Option<Text>, Error> {
    let Some(id) = chat_session_id.map(|id| id.trim(budget)).transpose()?.filter(|id| id.len_units() != 0) else { return Ok(None) };
    let marked = |item: &J| matches!(js::get(item, "content"), Some(J::Arr(parts)) if parts.iter().any(|part| js::get(part, BREAKPOINT).is_some_and(js::truthy)));
    if !takes_breakpoints(model) || !items.iter().any(marked) { return Ok(None); }
    id.slice(0, id.len_units().min(64), budget).map(Some)
}
