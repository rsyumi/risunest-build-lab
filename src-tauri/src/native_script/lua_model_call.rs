//! What `LLMMain`, `axLLMMain` and `simpleLLM` of `scriptings.ts` read from their arguments before they ask a model.
use super::lua_edit::host_text;
use crate::native_generation::request_triggers::RequestView;
use risunest_ir::chat::Role;
use risunest_ir::{json, Budget, Error as IrError, OwnedVec, Text, Value};
use risunest_native_lua_experimental::GateArgument;

/// The modes `axLLMMain` accepts.
pub(crate) const AUXILIARY_MODES: [&str; 5] = ["emotion", "memory", "otherAx", "submodel", "translate"];

#[derive(Debug)]
pub(crate) struct ModelMessage {
    pub role: Role,
    pub content: Text,
    /// The inlay ids the message named, in order.
    pub inlays: Vec<Text>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModelReplyForm {
    /// The JSON text of `{ success, result }`, where a stream is read to its end.
    Json,
    /// The object `{ success, result }`, where a stream is no success.
    Object,
}

/// One model call of a script that holds the low-level key.
#[derive(Debug)]
pub(crate) struct ModelCall {
    pub mode: &'static str,
    pub streaming: bool,
    pub form: ModelReplyForm,
    pub messages: Vec<ModelMessage>,
    /// The character's name as the script has left it.
    pub character_name: Option<Text>,
    /// The stored texts the request renders, each before what the script's conversation makes of it.
    pub rendered: Vec<(Text, Text)>,
    /// What the request triggers read of the script's conversation; `None` where it is the stored one.
    pub view: Option<Box<RequestView>>,
}

pub(super) enum Arguments {
    Call(ModelCall),
    /// The call resolves to this text without a request.
    Answer(Text),
    /// The function throws a TypeError of this message.
    Thrown(&'static str),
}

/// `JSON.parse(prompt)`, which runs before the key check, or `None` where it throws.
pub(super) fn prompt(argument: &GateArgument, budget: &Budget) -> Result<Option<Value>, IrError> {
    Ok(Some(match argument {
        // A Lua nil reaches JS as null.
        GateArgument::Nil => Value::Null,
        GateArgument::Boolean(value) => Value::Bool(*value),
        GateArgument::Number(value) if value.is_finite() => Value::Number(*value),
        GateArgument::String(_) => match json::parse_json_text(&host_text(argument, budget)?, budget) {
            Ok(value) => value,
            Err(IrError::Syntax { .. }) => return Ok(None),
            Err(error) => return Err(error),
        },
        GateArgument::Number(_) | GateArgument::Other => return Ok(None),
    }))
}

/// `simpleLLM(id, prompt)`.
pub(super) fn simple(argument: &GateArgument, budget: &Budget) -> Result<Arguments, IrError> {
    // The request unescapes the text with `replace`, which only a string has.
    match argument {
        GateArgument::String(_) => {}
        GateArgument::Nil => return Ok(Arguments::Thrown("Cannot read properties of null (reading 'replace')")),
        _ => return Ok(Arguments::Thrown(NOT_TEXT)),
    }
    Ok(Arguments::Call(ModelCall { mode: "model", streaming: false, form: ModelReplyForm::Object, character_name: None, rendered: Vec::new(), view: None,
        messages: vec![ModelMessage { role: Role::User, content: host_text(argument, budget)?, inlays: Vec::new() }] }))
}

const NOT_TEXT: &str = "text.replace is not a function";

/// `LLMMain(id, prompt, useMultimodal, options)`, or `axLLMMain` with its mode in the options.
pub(super) fn chat(prompt: Value, multimodal: &GateArgument, options: &GateArgument, auxiliary: bool, budget: &Budget)
    -> Result<Arguments, IrError> {
    let mut rows = match prompt {
        Value::Array(rows) => rows,
        Value::Null => return Ok(Arguments::Thrown("Cannot read properties of null (reading 'map')")),
        _ => return Ok(Arguments::Thrown("prompt.map is not a function")),
    };
    let multimodal = match multimodal {
        GateArgument::Nil => false,
        GateArgument::Boolean(value) => *value,
        GateArgument::Number(value) => *value != 0.0 && !value.is_nan(),
        GateArgument::String(text) => !text.is_empty(),
        GateArgument::Other => true,
    };
    if rows.as_slice().iter().any(|row| matches!(row, Value::Null)) {
        return Ok(Arguments::Thrown("Cannot read properties of null (reading 'role')"));
    }
    let mut messages = Vec::with_capacity(rows.as_slice().len());
    for row in rows.as_mut_slice() {
        budget.work(1)?;
        let role = match row.get(b"role", budget)? {
            Some(Value::Text(role)) if role.equals_ascii(b"system") || role.equals_ascii(b"sys") => Role::System,
            Some(Value::Text(role)) if role.equals_ascii(b"user") => Role::User,
            _ => Role::Assistant,
        };
        let content = match row.take(b"content", budget)? {
            None | Some(Value::Null) => Text::from_str("", budget)?,
            Some(Value::Text(content)) => content,
            Some(_) => return Ok(Arguments::Thrown(if multimodal { "msg.content.replace is not a function" } else { NOT_TEXT })),
        };
        let (content, inlays) = if multimodal { take_inlays(content, role, budget)? } else { (content, Vec::new()) };
        messages.push(ModelMessage { role, content, inlays });
    }
    // Options that do not parse to an object are no options.
    let options = match options {
        GateArgument::String(_) => match json::parse_json_text(&host_text(options, budget)?, budget) {
            Ok(value) => value,
            Err(IrError::Syntax { .. }) => Value::Null,
            Err(error) => return Err(error),
        },
        _ => Value::Null,
    };
    let mode = if auxiliary {
        match options.get(b"mode", budget)? {
            None | Some(Value::Null) => "otherAx",
            Some(value) => {
                let known = match value {
                    Value::Text(name) => AUXILIARY_MODES.into_iter().find(|mode| name.equals_ascii(mode.as_bytes())),
                    _ => None,
                };
                match known { Some(mode) => mode, None => return invalid_mode(value, budget) }
            }
        }
    } else { "model" };
    let streaming = matches!(options.get(b"streaming", budget)?, Some(Value::Bool(true)));
    Ok(Arguments::Call(ModelCall { mode, streaming, form: ModelReplyForm::Json, messages, character_name: None, rendered: Vec::new(), view: None }))
}

fn invalid_mode(mode: &Value, budget: &Budget) -> Result<Arguments, IrError> {
    let mut result = Text::from_str("Error: Invalid axLLM mode: ", budget)?;
    match mode.to_text(budget) {
        Ok(text) => result.append(&text)?,
        Err(IrError::Type { .. }) => return Ok(Arguments::Thrown("Cannot convert object to primitive value")),
        Err(error) => return Err(error),
    }
    let mut answer = Value::Object(OwnedVec::new(budget)?);
    answer.define(Text::from_str("result", budget)?, Value::Text(result), budget)?;
    answer.define(Text::from_str("success", budget)?, Value::Bool(false), budget)?;
    Ok(Arguments::Answer(json::stringify(&answer, budget)?.unwrap_or(Text::from_str("", budget)?)))
}

/// `content.replace(/{{(inlay|inlayed|inlayeddata)::(.+?)}}/g, '')` with the ids it found. A model's own message only
/// gives those of `inlayeddata`.
fn take_inlays(content: Text, role: Role, budget: &Budget) -> Result<(Text, Vec<Text>), IrError> {
    let units: Vec<u16> = content.units().collect();
    budget.work(units.len())?;
    let (mut kept, mut inlays, mut at) = (Vec::with_capacity(units.len()), Vec::new(), 0);
    while at < units.len() {
        let Some((data, id)) = inlay_at(&units, at) else {
            kept.push(units[at]);
            at += 1;
            continue;
        };
        if data || role != Role::Assistant { inlays.push(Text::from_units(&units[id.clone()], budget)?); }
        at = id.end + 2;
    }
    if kept.len() == units.len() { return Ok((content, inlays)); }
    Ok((Text::from_units(&kept, budget)?, inlays))
}

fn inlay_at(units: &[u16], at: usize) -> Option<(bool, std::ops::Range<usize>)> {
    let rest = &units[at..];
    let opens = |name: &str| name.len() <= rest.len() && name.bytes().zip(rest).all(|(byte, unit)| u16::from(byte) == *unit);
    let (data, open) = [(false, "{{inlay::"), (false, "{{inlayed::"), (true, "{{inlayeddata::")].into_iter().find(|(_, open)| opens(open))?;
    let start = at + open.len();
    // `.` does not cross a line end, and the id has at least one character.
    let line = units[start..].iter().position(|unit| matches!(unit, 0x0a | 0x0d | 0x2028 | 0x2029)).map_or(units.len(), |end| start + end);
    let end = (start + 1..line.saturating_sub(1)).find(|end| units[*end] == 0x7d && units[end + 1] == 0x7d)?;
    Some((data, start..end))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget() -> Budget { Budget::new(super::super::lua_edit::ir_limits(), Default::default()).unwrap() }

    fn text(value: &str) -> GateArgument { GateArgument::String(value.as_bytes().to_vec()) }

    fn read(prompt_text: &str, multimodal: bool, options: &str) -> Arguments {
        let budget = budget();
        let prompt = prompt(&text(prompt_text), &budget).unwrap().expect("a prompt that parses");
        chat(prompt, &GateArgument::Boolean(multimodal), &text(options), true, &budget).unwrap()
    }

    fn call(prompt: &str, multimodal: bool, options: &str) -> ModelCall {
        match read(prompt, multimodal, options) {
            Arguments::Call(call) => call,
            Arguments::Answer(answer) => panic!("answered {:?}", answer.as_unicode()),
            Arguments::Thrown(message) => panic!("threw {message}"),
        }
    }

    #[test]
    fn inlay_tags_leave_the_text_and_attach_by_role() {
        let rows = serde_json::json!([
            { "role": "user", "content": "a{{inlay::x}}b{{inlayed::y}}{{inlayeddata::z}}" },
            { "role": "char", "content": "a{{inlay::x}}b{{inlayeddata::z}}" },
            { "role": "sys", "content": "{{inlay::}}}}{{inlay::a\nb}}{{inlay::}}{{inlays::c}}" },
        ]).to_string();
        let call = call(&rows, true, "{}");
        let seen: Vec<_> = call.messages.iter().map(|message| (message.role, message.content.as_unicode().unwrap(),
            message.inlays.iter().map(|id| id.as_unicode().unwrap()).collect::<Vec<_>>())).collect();
        assert_eq!(seen, [(Role::User, "ab", vec!["x", "y", "z"]), (Role::Assistant, "ab", vec!["z"]),
            (Role::System, "}{{inlay::a\nb}}", vec!["}", "}}{{inlays::c"])]);
    }

    #[test]
    fn options_choose_the_mode_and_the_stream() {
        for (options, mode, streaming) in [("", "otherAx", false), ("[]", "otherAx", false), ("{", "otherAx", false),
            (r#"{"mode":null,"streaming":1}"#, "otherAx", false), (r#"{"mode":"memory","streaming":true}"#, "memory", true)] {
            let call = call("[]", false, options);
            assert_eq!((call.mode, call.streaming), (mode, streaming), "{options}");
        }
        let Arguments::Answer(answer) = read("[]", false, r#"{"mode":"model"}"#) else { panic!("an unknown mode is answered") };
        assert_eq!(answer.as_unicode(), Some(r#"{"result":"Error: Invalid axLLM mode: model","success":false}"#));
    }
}
