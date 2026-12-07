//! `applyChatTemplate` for the requests that send a rendered chat template as their prompt: the stored template
//! settings, read when the send is captured, rendered from the request's formatted messages on a thread with the stack
//! the Jinja port needs.

use super::{
    inputs::{unsupported, PreparationError},
    ollama_transport::{self as transport, Failure, Stage},
    provider_http as http,
};
use risunest_ir::{chat::PromptMessage, Budget, Text, Value as Ir};
use risunest_prompt::templates::chat_template::{render_chat_template, ChatTemplateError, ChatTemplateSettings, JinjaError, RenderOptions};
use risunest_providers::catalog::Source;

/// The stored fields [`ChatTemplate::capture`] reads.
pub(super) const FIELDS: [&str; 2] = ["instructChatTemplate", "JinjaTemplate"];

/// The stack the Jinja port's depth bounds assume.
const RENDER_STACK: usize = 8 * 1024 * 1024;

/// The names `chatTemplates[type]` finds on `Object.prototype`, which `new Template` cannot read as text.
const PROTOTYPE_NAMES: [&str; 12] = [
    "constructor", "__defineGetter__", "__defineSetter__", "hasOwnProperty", "__lookupGetter__", "__lookupSetter__", "isPrototypeOf",
    "propertyIsEnumerable", "toString", "valueOf", "__proto__", "toLocaleString",
];

/// What `new Template(db.JinjaTemplate)` reads when the stored template is not text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Missing { Undefined, Null, NotText }

/// What `applyChatTemplate` throws, with its message.
fn thrown(message: Vec<u16>) -> Failure { http::diagnostic("type", Stage::Request, Some("chat-template"), None, Some(message)) }

/// A truthy `db.instructChatTemplate`.
enum Kind {
    Text(Text),
    /// A stored value that is not text, by its string form: `chatTemplates[type]` reads it by that name, while
    /// `type === 'jinja'` is false for it.
    Other(Text),
    /// An object whose string form throws.
    Unnamed,
}

/// `db.instructChatTemplate`, `db.JinjaTemplate` and the names the template reads.
pub(super) struct ChatTemplate {
    /// The template type; `None` when it is falsy.
    kind: Option<Kind>,
    /// `db.JinjaTemplate`, or what it is when it is not text.
    jinja: Result<Text, Missing>,
    /// `getCurrentCharacter().name`; `None` when it is nullish.
    char_name: Option<String>,
    /// `getUserName()`.
    user_name: String,
}

impl ChatTemplate {
    /// Reads the stored template settings. A Jinja template that calls `strftime_now` reads the WebView's clock and
    /// month names, which the native route does not have, so its send stays on the TypeScript route.
    pub(super) fn capture(source: &dyn Source, budget: &Budget) -> Result<Self, PreparationError> {
        let invalid = |_| unsupported("requestBudget");
        let kind = match source.get("instructChatTemplate") {
            Some(value) if value.truthy() => Some(match value {
                Ir::Text(text) => Kind::Text(text.copy(budget).map_err(invalid)?),
                other => match other.to_text(budget) {
                    Ok(text) => Kind::Other(text),
                    Err(risunest_ir::Error::Type { .. }) => Kind::Unnamed,
                    Err(_) => return Err(unsupported("requestBudget")),
                },
            }),
            _ => None,
        };
        let jinja = match source.get("JinjaTemplate") {
            Some(Ir::Text(text)) => Ok(text.copy(budget).map_err(invalid)?),
            None | Some(Ir::Undefined) => Err(Missing::Undefined),
            Some(Ir::Null) => Err(Missing::Null),
            Some(_) => Err(Missing::NotText),
        };
        let template = Self { kind, jinja, char_name: None, user_name: String::new() };
        if template.reads_clock() { return Err(unsupported("JinjaTemplate")); }
        Ok(template)
    }

    fn is_jinja(&self) -> bool { matches!(&self.kind, Some(Kind::Text(kind)) if kind.equals_ascii(b"jinja")) }

    /// The name `chatTemplates[type]` reads.
    fn name(&self) -> Option<&Text> {
        match &self.kind { Some(Kind::Text(name) | Kind::Other(name)) => Some(name), _ => None }
    }

    fn reads_clock(&self) -> bool {
        let Ok(source) = self.jinja.as_ref().map(|source| source.units().collect::<Vec<_>>()) else { return false };
        let needle: Vec<u16> = "strftime_now".encode_utf16().collect();
        self.is_jinja() && source.windows(needle.len()).any(|window| window == needle.as_slice())
    }

    /// The character and user names the send's preparation resolved.
    pub(super) fn set_names(&mut self, char_name: Option<String>, user_name: String) {
        self.char_name = char_name;
        self.user_name = user_name;
    }

    /// `getCurrentCharacter()?.name ?? ''` and `getUserName()`, which the reply cleanup reads.
    pub(super) fn names(&self) -> (&str, &str) { (self.char_name.as_deref().unwrap_or(""), &self.user_name) }

    /// `applyChatTemplate(formated)`. A template that does not render ends the request with the error TS throws.
    pub(super) fn render(&self, messages: &[PromptMessage], budget: &Budget) -> Result<Text, Failure> {
        let at = |error| transport::at(Stage::Request, error);
        let renamed;
        let kind = match &self.kind {
            None => None,
            Some(Kind::Unnamed) => return Err(thrown("Cannot convert object to primitive value".encode_utf16().collect())),
            // Not the string `'jinja'`, so `chatTemplates['jinja']`, which holds no template.
            Some(Kind::Other(name)) if name.equals_ascii(b"jinja") => {
                renamed = Text::from_str("[object Object]", budget).map_err(at)?;
                Some(&renamed)
            }
            Some(Kind::Text(name) | Kind::Other(name)) => Some(name),
        };
        let char_name = self.char_name.as_deref().map(|name| Text::from_str(name, budget)).transpose().map_err(at)?;
        let user_name = Text::from_str(&self.user_name, budget).map_err(at)?;
        let settings = ChatTemplateSettings {
            type_override: None, custom: None, instruct_chat_template: kind, jinja_template: self.jinja.as_ref().ok(),
            char_name: char_name.as_ref(), user_name: &user_name,
        };
        let rendered = std::thread::scope(|scope| {
            std::thread::Builder::new().name("risunest-chat-template".into()).stack_size(RENDER_STACK)
                .spawn_scoped(scope, || render_chat_template(messages, &settings, &RenderOptions::default(), budget))
                .map(|worker| worker.join())
        });
        match rendered {
            Ok(Ok(result)) => result.map_err(|error| self.failure(error)),
            Ok(Err(_)) => Err(Failure::Type { stage: Stage::Request, operation: "chat-template" }),
            Err(_) => Err(Failure::Allocation),
        }
    }

    fn failure(&self, error: ChatTemplateError) -> Failure {
        let text = |message: &str| thrown(message.encode_utf16().collect());
        match error {
            ChatTemplateError::TypeNotSet => text("Template type is not set"),
            ChatTemplateError::NoTemplate(_) => {
                let missing = if self.is_jinja() { self.jinja.as_ref().err().copied().unwrap_or(Missing::Undefined) }
                    else if self.name().is_some_and(|kind| PROTOTYPE_NAMES.iter().any(|name| kind.equals_ascii(name.as_bytes()))) { Missing::NotText }
                    else { Missing::Undefined };
                text(match missing {
                    Missing::Undefined => "Cannot read properties of undefined (reading 'endsWith')",
                    Missing::Null => "Cannot read properties of null (reading 'endsWith')",
                    Missing::NotText => "template.endsWith is not a function",
                })
            }
            ChatTemplateError::Jinja(JinjaError::Raised(message)) => thrown(message),
            ChatTemplateError::Jinja(JinjaError::Syntax(message) | JinjaError::Runtime(message)) => text(&message),
            ChatTemplateError::Jinja(JinjaError::Unsupported(name)) => http::diagnostic("unsupported", Stage::Request, Some(name), None, None),
            ChatTemplateError::Jinja(JinjaError::Budget(error)) | ChatTemplateError::Budget(error) => transport::at(Stage::Request, error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::chat::Role;
    use std::sync::{atomic::AtomicBool, Arc};

    struct Stored(Ir);

    impl Source for Stored {
        fn get(&self, name: &str) -> Option<&Ir> {
            self.0.object()?.iter().find(|(key, _)| key.equals_ascii(name.as_bytes())).map(|(_, value)| value)
        }
        fn default(&self, _: &str) -> Option<&Ir> { None }
    }

    // `chatTemplates[type]` reads a stored type by its string form, and `type === 'jinja'` holds only for text.
    #[test]
    fn a_stored_type_that_is_not_text_names_a_template_by_its_string_form() {
        let budget = Budget::new(super::super::owner::OwnerLimits::production().compat, Arc::new(AtomicBool::new(false))).unwrap();
        let messages = [PromptMessage::new(Role::User, Text::from_str("Synthetic question.", &budget).unwrap())];
        let render = |stored: &str| {
            let template = ChatTemplate::capture(&Stored(risunest_ir::parse_json(stored, &budget).unwrap()), &budget).unwrap();
            match template.render(&messages, &budget) {
                Ok(text) => Ok(String::from_utf16(&text.units().collect::<Vec<_>>()).unwrap()),
                Err(Failure::Provider { category: "type", message: Some(message), .. }) => Err(String::from_utf16(&message).unwrap()),
                Err(other) => panic!("{other:?}"),
            }
        };
        assert_eq!(render(r#"{"instructChatTemplate":["chatml"]}"#),
            Ok("<|im_start|>user\nSynthetic question.<|im_end|>\n<|im_start|>assistant\n".to_owned()));
        assert_eq!(render(r#"{"instructChatTemplate":["jinja"],"JinjaTemplate":"Synthetic {{ risu_user }}"}"#),
            Err("Cannot read properties of undefined (reading 'endsWith')".to_owned()));
        assert_eq!(render(r#"{"instructChatTemplate":{"toString":"chatml"}}"#), Err("Cannot convert object to primitive value".to_owned()));
    }

    // The owner renders on runtime threads with the default 2 MiB stack; templates that nest to the port's depth bounds
    // need more, so the render runs on its own thread.
    #[test]
    fn a_template_at_the_depth_bounds_renders_from_a_runtime_sized_thread() {
        let sources = [
            "{% macro f() %}{% for x in [1] %}{% if true %}{{ f()|upper }}{% endif %}{% endfor %}{% endmacro %}{{ f() }}".to_owned(),
            "{% macro f(n) %}{{ f(n + 1) }}{% endmacro %}{{ f(0) }}".to_owned(),
            format!("{{{{ {}1{} }}}}", "(".repeat(5000), ")".repeat(5000)),
            format!("{}x{}", "{% if true %}".repeat(5000), "{% endif %}".repeat(5000)),
        ];
        for source in sources {
            let outcome = std::thread::Builder::new().stack_size(2 * 1024 * 1024).spawn(move || {
                let budget = Budget::new(super::super::owner::OwnerLimits::production().compat, Arc::new(AtomicBool::new(false))).unwrap();
                let template = ChatTemplate { kind: Some(Kind::Text(Text::from_str("jinja", &budget).unwrap())),
                    jinja: Ok(Text::from_str(&source, &budget).unwrap()), char_name: None, user_name: "User".into() };
                let messages = [PromptMessage::new(Role::User, Text::from_str("Synthetic question.", &budget).unwrap())];
                match template.render(&messages, &budget) {
                    Err(Failure::Provider { category, detail, .. }) => (category, detail),
                    other => panic!("{other:?}"),
                }
            }).unwrap().join().unwrap();
            assert_eq!(outcome, ("unsupported", Some("jinja-depth")));
        }
    }
}
