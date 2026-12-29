//! `applyChatTemplate` for a preview the page shows, with a built-in template or a Jinja source that the page holds.

use super::{optional, TextFailure};
use crate::render_display::WireText;
use crate::render_display_cbs::DisplayReadError;
use risunest_ir::chat::{PromptMessage, Role};
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, Text};
use risunest_prompt::templates::chat_template::{
    render_chat_template, ChatTemplateError, ChatTemplateSettings, JinjaError, LocalTime, MonthNames, RenderOptions,
};
use serde::Deserialize;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
enum TemplateRole { User, Assistant, System }

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TemplateMessage { role: TemplateRole, content: WireText }

/// `new Date()` in the page's time zone, with a month from 1 to 12.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TemplateTime { year: i32, month: u8, day: u8, hour: u8, minute: u8 }

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TemplateMonths { short: [String; 12], long: [String; 12] }

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TextChatTemplateRequest {
    messages: Vec<TemplateMessage>,
    /// The name of a built-in template, or `jinja` for `custom`.
    template: WireText,
    custom: WireText,
    char_name: Option<WireText>,
    user_name: WireText,
    now: TemplateTime,
    month_names: TemplateMonths,
}

pub(super) fn render(request: &TextChatTemplateRequest, budget: &Budget) -> Result<WireText, TextFailure> {
    let stage = |error| TextFailure::from(DisplayReadError::from(error));
    let (messages, template, custom, char_name, user_name, options) = inputs(request, budget).map_err(stage)?;
    let settings = ChatTemplateSettings {
        type_override: Some(&template), custom: Some(&custom), instruct_chat_template: None, jinja_template: None,
        char_name: char_name.as_ref(), user_name: &user_name,
    };
    match render_chat_template(&messages, &settings, &options, budget) {
        Ok(text) => Ok(WireText::of(&text)),
        Err(ChatTemplateError::Jinja(JinjaError::Raised(message))) => Err(rejected(String::from_utf16_lossy(&message))),
        Err(ChatTemplateError::Jinja(JinjaError::Syntax(message) | JinjaError::Runtime(message))) => Err(rejected(message)),
        Err(error) => Err(stage(error.into())),
    }
}

/// The page shows what the template itself is rejected for.
fn rejected(message: String) -> TextFailure { TextFailure { code: "rejected", name: Some(message) } }

type Inputs = (Vec<PromptMessage>, Text, Text, Option<Text>, Text, RenderOptions);

fn inputs(request: &TextChatTemplateRequest, budget: &Budget) -> Result<Inputs, StageError> {
    let messages = request.messages.iter().map(|message| {
        let role = match message.role {
            TemplateRole::User => Role::User,
            TemplateRole::Assistant => Role::Assistant,
            TemplateRole::System => Role::System,
        };
        Ok(PromptMessage::new(role, message.content.text(budget)?))
    }).collect::<Result<Vec<_>, StageError>>()?;
    let names = |labels: &[String; 12]| -> Result<[Text; 12], StageError> {
        let names = labels.iter().map(|label| Text::from_str(label, budget)).collect::<Result<Vec<_>, _>>()?;
        Ok(names.try_into().expect("one name per month"))
    };
    let TemplateTime { year, month, day, hour, minute } = request.now;
    let options = RenderOptions {
        now: Some(LocalTime { year, month, day, hour, minute }),
        month_names: Some(MonthNames { short: names(&request.month_names.short)?, long: names(&request.month_names.long)? }),
    };
    Ok((messages, request.template.text(budget)?, request.custom.text(budget)?, optional(&request.char_name, budget)?,
        request.user_name.text(budget)?, options))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_service::{limits, tests::on_stack};
    use serde_json::json;
    use std::sync::{atomic::AtomicBool, Arc};

    fn rendered(template: &str, custom: &str) -> Result<WireText, TextFailure> {
        let months = |suffix: &str| (1..=12).map(|month| format!("{month}{suffix}")).collect::<Vec<_>>();
        // The request `renderChatTemplate` sends.
        let request = serde_json::from_value(json!({
            "messages": [{"role": "system", "content": "Rules"}, {"role": "user", "content": "Hi"}, {"role": "assistant", "content": {"u": [0xd800]}}],
            "template": template, "custom": custom, "charName": "Aster", "userName": "Mina",
            "now": {"year": 2024, "month": 3, "day": 5, "hour": 6, "minute": 7}, "monthNames": {"short": months("s"), "long": months("l")},
        })).unwrap();
        render(&request, &Budget::new(limits(), Arc::new(AtomicBool::new(false))).unwrap())
    }

    #[test]
    fn a_preview_renders_the_named_template_or_the_source_of_the_page() {
        on_stack(|| {
            let mut chatml = "<|im_start|>system\nRules<|im_end|>\n<|im_start|>user\nHi<|im_end|>\n<|im_start|>assistant\n".encode_utf16().collect::<Vec<_>>();
            chatml.push(0xd800);
            chatml.extend("<|im_end|>\n<|im_start|>assistant\n".encode_utf16());
            assert_eq!(rendered("chatml", "unused"), Ok(WireText::Units { u: chatml }));
            assert_eq!(rendered("jinja", "{{ risu_char }}/{{ risu_user }}/{{ messages|length }}/{{ strftime_now('%d %b %B %Y') }}"),
                Ok(WireText::Text("Aster/Mina/3/05 3s 3l 2024".into())));
        });
    }

    #[test]
    fn a_template_that_throws_answers_its_message() {
        on_stack(|| {
            let failure = |code, name: &str| Err(TextFailure { code, name: Some(name.into()) });
            assert_eq!(rendered("jinja", "{{ raise_exception('No system role') }}"), failure("rejected", "No system role"));
            assert!(matches!(rendered("jinja", "{% if %}"), Err(TextFailure { code: "rejected", name: Some(_) })));
            assert_eq!(rendered("jinja", &format!("{{{{ {}1{} }}}}", "(".repeat(5000), ")".repeat(5000))), failure("unsupported", "jinja-depth"));
        });
    }
}
