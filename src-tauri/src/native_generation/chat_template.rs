//! `applyChatTemplate` for the requests that send a rendered chat template as their prompt: the stored template
//! settings, read when the send is captured, rendered from the request's formatted messages on a thread with the stack
//! the Jinja port needs.

use super::{
    cbs::HostCapture,
    ollama_transport::{self as transport, Failure, Stage},
    provider_http as http,
};
use risunest_cbs_experimental::cbs::processor::TimeZone;
use risunest_ir::{chat::PromptMessage, clock::Clock, Budget, Text, Value as Ir};
use risunest_prompt::templates::chat_template::{render_chat_template, ChatTemplateError, ChatTemplateSettings, JinjaError, LocalTime, MonthNames, RenderOptions};
use risunest_providers::{catalog::Source, common::BuildError};

/// The stored fields [`ChatTemplate::capture`] reads.
pub(super) const FIELDS: [&str; 2] = ["instructChatTemplate", "JinjaTemplate"];

/// The stack the Jinja port's depth bounds assume.
const RENDER_STACK: usize = 8 * 1024 * 1024;

/// The names `chatTemplates[type]` finds on `Object.prototype`, which `new Template` cannot read as text.
const PROTOTYPE_NAMES: [&str; 12] = [
    "constructor", "__defineGetter__", "__defineSetter__", "hasOwnProperty", "__lookupGetter__", "__lookupSetter__", "isPrototypeOf",
    "propertyIsEnumerable", "toString", "valueOf", "__proto__", "toLocaleString",
];

/// What `new Template(db.JinjaTemplate)` reads when the stored template is nullish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Missing { Undefined, Null }

/// What `applyChatTemplate` throws, with its message.
fn thrown(message: Vec<u16>) -> Failure { http::diagnostic("type", Stage::Request, Some("chat-template"), None, Some(message)) }

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MonthLabels {
    short: [String; 12],
    long: [String; 12],
}

impl MonthLabels {
    fn names(&self, budget: &Budget) -> Result<MonthNames, risunest_ir::Error> {
        let convert = |labels: &[String; 12]| -> Result<[Text; 12], risunest_ir::Error> {
            let names = labels.iter().map(|label| Text::from_str(label, budget)).collect::<Result<Vec<_>, _>>()?;
            Ok(names.try_into().expect("one name per month"))
        };
        Ok(MonthNames { short: convert(&self.short)?, long: convert(&self.long)? })
    }
}

/// Use the send's captured Date offsets, including transitions between reservation and a retry.
fn local_time(zone: &TimeZone, now: f64) -> Option<LocalTime> {
    if now >= zone.end { return None; }
    let index = zone.transitions.partition_point(|&(start, _)| start <= now).checked_sub(1)?;
    let offset = zone.transitions[index].1;
    let local_ms = now + offset;
    let date = time::OffsetDateTime::from_unix_timestamp((local_ms as i64).div_euclid(1000)).ok()?;
    Some(LocalTime { year: date.year(), month: date.month() as u8, day: date.day(), hour: date.hour(), minute: date.minute() })
}

/// `db.instructChatTemplate`, `db.JinjaTemplate` and the names the template reads.
pub(super) struct ChatTemplate {
    kind: Option<Text>,
    jinja: Result<Text, Missing>,
    /// `getCurrentCharacter().name`; `None` when it is nullish.
    char_name: Option<String>,
    /// `getUserName()`.
    user_name: String,
    zone: Option<TimeZone>,
    month_names: Option<Box<MonthLabels>>,
}

impl ChatTemplate {
    pub(super) fn capture(source: &dyn Source, host: Option<&HostCapture>, budget: &Budget) -> Result<Self, BuildError> {
        let read = |value: Option<&Ir>| value.unwrap_or(&Ir::Undefined).stored_text(budget);
        let kind = read(source.get("instructChatTemplate"))?;
        let source = source.get("JinjaTemplate");
        let jinja = read(source)?.ok_or(if matches!(source, Some(Ir::Null)) { Missing::Null } else { Missing::Undefined });
        let host = host.filter(|_| kind.as_ref().is_some_and(|name| name.equals_ascii(b"jinja")));
        Ok(Self { kind, jinja, char_name: None, user_name: String::new(),
            zone: host.and_then(HostCapture::time_zone), month_names: host.and_then(|host| host.month_names.clone()) })
    }

    pub(super) fn retained_host_bytes(&self) -> usize {
        let transitions = self.zone.as_ref().map_or(0, |zone| zone.transitions.capacity() * size_of::<(f64, f64)>());
        transitions + self.month_names.as_deref().map_or(0, |labels| {
            size_of::<MonthLabels>() + labels.short.iter().chain(&labels.long).map(String::capacity).sum::<usize>()
        })
    }

    /// The character and user names the send's preparation resolved.
    pub(super) fn set_names(&mut self, char_name: Option<String>, user_name: String) {
        self.char_name = char_name;
        self.user_name = user_name;
    }

    /// `getCurrentCharacter()?.name ?? ''` and `getUserName()`, which the reply cleanup reads.
    pub(super) fn names(&self) -> (&str, &str) { (self.char_name.as_deref().unwrap_or(""), &self.user_name) }

    /// `applyChatTemplate(formated)`. A template that does not render ends the request with the error TS throws.
    pub(super) fn render(&self, messages: &[PromptMessage], clock: &dyn Clock, budget: &Budget) -> Result<Text, Failure> {
        let at = |error| transport::at(Stage::Request, error);
        let char_name = self.char_name.as_deref().map(|name| Text::from_str(name, budget)).transpose().map_err(at)?;
        let user_name = Text::from_str(&self.user_name, budget).map_err(at)?;
        let settings = ChatTemplateSettings {
            type_override: None, custom: None, instruct_chat_template: self.kind.as_ref(), jinja_template: self.jinja.as_ref().ok(),
            char_name: char_name.as_ref(), user_name: &user_name,
        };
        let options = RenderOptions {
            now: self.zone.as_ref().and_then(|zone| local_time(zone, clock.now_ms())),
            month_names: self.month_names.as_ref().map(|labels| labels.names(budget)).transpose().map_err(at)?,
        };
        let rendered = std::thread::scope(|scope| {
            std::thread::Builder::new().name("risunest-chat-template".into()).stack_size(RENDER_STACK)
                .spawn_scoped(scope, || render_chat_template(messages, &settings, &options, budget))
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
            ChatTemplateError::NoTemplate("JinjaTemplate") if matches!(self.jinja, Err(Missing::Null)) =>
                text("Cannot read properties of null (reading 'endsWith')"),
            ChatTemplateError::NoTemplate(_) if self.kind.as_ref().is_some_and(|kind|
                PROTOTYPE_NAMES.iter().any(|name| kind.equals_ascii(name.as_bytes()))) =>
                text("template.endsWith is not a function"),
            ChatTemplateError::NoTemplate(_) => text("Cannot read properties of undefined (reading 'endsWith')"),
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

    #[test]
    fn stored_template_fields_use_text_defaults() {
        let budget = Budget::new(super::super::owner::OwnerLimits::production().compat, Arc::new(AtomicBool::new(false))).unwrap();
        let messages = [PromptMessage::new(Role::User, Text::from_str("Synthetic question.", &budget).unwrap())];
        let render = |stored: &str| {
            let template = ChatTemplate::capture(&Stored(risunest_ir::parse_json(stored, &budget).unwrap()), None, &budget).unwrap();
            match template.render(&messages, &risunest_ir::clock::System, &budget) {
                Ok(text) => Ok(String::from_utf16(&text.units().collect::<Vec<_>>()).unwrap()),
                Err(Failure::Provider { category: "type", message: Some(message), .. }) => Err(String::from_utf16(&message).unwrap()),
                Err(other) => panic!("{other:?}"),
            }
        };
        assert_eq!(render(r#"{"instructChatTemplate":["chatml"]}"#), Err("Template type is not set".to_owned()));
        assert_eq!(render(r#"{"instructChatTemplate":"jinja","JinjaTemplate":42}"#), Ok("42".to_owned()));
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
                let template = ChatTemplate { kind: Some(Text::from_str("jinja", &budget).unwrap()),
                    jinja: Ok(Text::from_str(&source, &budget).unwrap()), char_name: None, user_name: "User".into(),
                    zone: None, month_names: None };
                let messages = [PromptMessage::new(Role::User, Text::from_str("Synthetic question.", &budget).unwrap())];
                match template.render(&messages, &risunest_ir::clock::System, &budget) {
                    Err(Failure::Provider { category, detail, .. }) => (category, detail),
                    other => panic!("{other:?}"),
                }
            }).unwrap().join().unwrap();
            assert_eq!(outcome, ("unsupported", Some("jinja-depth")));
        }
    }
}
