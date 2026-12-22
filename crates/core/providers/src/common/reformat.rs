//! `reformater` (`src/ts/process/request/request.ts:362`): the flag-driven message shaping that runs before every
//! provider format.

use super::js;
use super::BuildError;
use crate::{catalog, stored::Reader};
use risunest_ir::chat::{PromptMessage, Role};
use risunest_ir::provider::LlmFlag;
use risunest_ir::{Budget, Text};

/// `db.systemContentReplacement` and `db.systemRoleReplacement`; an empty content or no role uses the defaults.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemReplacement<'a> {
    pub content: Option<&'a Text>,
    pub role: Option<Role>,
}

/// The message settings for a transport without a full provider projection.
#[derive(Debug)]
pub struct MessageFormat {
    flags: Vec<LlmFlag>,
    content: Option<Text>,
    role: Option<Role>,
}

impl MessageFormat {
    pub fn project(id: &Text, source: &dyn catalog::Source, budget: &Budget) -> Result<Self, BuildError> {
        let reader = Reader { source, budget };
        Ok(Self {
            flags: catalog::describe(id, source, budget)?.flags,
            content: reader.optional_text("systemContentReplacement")?,
            role: reader.role("systemRoleReplacement")?,
        })
    }

    pub fn apply(&self, messages: Vec<PromptMessage>, budget: &Budget) -> Result<Vec<PromptMessage>, BuildError> {
        let replacement = SystemReplacement { content: self.content.as_ref(), role: self.role };
        reformat(messages, &self.flags, &replacement, budget)
    }

    pub fn flag_bytes(&self) -> usize { self.flags.capacity() * std::mem::size_of::<LlmFlag>() }
}

fn flagged(flags: &[LlmFlag], flag: LlmFlag) -> bool { flags.contains(&flag) }

pub fn first_system_only(flags: &[LlmFlag]) -> bool {
    !flagged(flags, LlmFlag::HasFullSystemPrompt) && flagged(flags, LlmFlag::HasFirstSystemPrompt)
}

/// The first non-system message must exist before any provider can handle this prompt.
pub fn first_system_prefix(messages: &[PromptMessage]) -> Result<usize, &'static str> {
    messages.iter().position(|message| message.role != Role::System)
        .ok_or("Cannot read properties of undefined (reading 'role')")
}

/// `reformater(formated, modelInfo)`. A conversation made only of system messages with `HasFirstSystemPrompt` throws in
/// TS (`formated[0].role` of an empty array) and returns [`BuildError::Thrown`] here.
pub fn reformat(
    mut formated: Vec<PromptMessage>, flags: &[LlmFlag], settings: &SystemReplacement<'_>, budget: &Budget,
) -> Result<Vec<PromptMessage>, BuildError> {
    let mut system_prompt: Option<PromptMessage> = None;
    if !flagged(flags, LlmFlag::HasFullSystemPrompt) {
        if first_system_only(flags) {
            let count = match first_system_prefix(&formated) {
                Ok(count) => count,
                Err(message) => return Err(BuildError::Thrown(js::text(message, budget)?)),
            };
            for first in formated.drain(..count) {
                match system_prompt.as_mut() {
                    Some(prompt) => {
                        prompt.content.append(&js::text("\n\n", budget)?)?;
                        prompt.content.append(&first.content)?;
                    }
                    None => system_prompt = Some(first),
                }
            }
        }
        let replacement = settings.content.filter(|value| value.len_units() != 0);
        for message in formated.iter_mut() {
            if message.role != Role::System { continue; }
            message.content = match replacement {
                Some(template) => js::replace_first(template, "{{slot}}", &message.content, budget)?,
                None => js::concat(&js::text("system: ", budget)?, &message.content, budget)?,
            };
            message.role = settings.role.unwrap_or(Role::User);
        }
    }

    if flagged(flags, LlmFlag::RequiresAlternateRole) {
        let mut merged: Vec<PromptMessage> = Vec::new();
        for message in formated {
            let Some(last) = merged.last_mut() else { merged.push(message); continue };
            if last.role != message.role { merged.push(message); continue; }
            last.content.append(&js::text("\n", budget)?)?;
            last.content.append(&message.content)?;
            if let Some(extra) = message.multimodals { last.multimodals.get_or_insert_with(Vec::new).extend(extra); }
            if let Some(extra) = message.thoughts { last.thoughts.get_or_insert_with(Vec::new).extend(extra); }
            if message.cache_point == Some(true) && last.cache_point != Some(true) { last.cache_point = Some(true); }
        }
        formated = merged;
    }

    if flagged(flags, LlmFlag::MustStartWithUserInput) && formated.first().is_none_or(|first| first.role != Role::User) {
        formated.insert(0, PromptMessage::new(Role::User, Text::from_str(" ", budget)?));
    }
    if let Some(prompt) = system_prompt { formated.insert(0, prompt); }
    Ok(formated)
}
