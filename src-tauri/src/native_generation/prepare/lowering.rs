//! Stored records as the prompt machine reads them, and its messages as the request sends them.

use super::*;

pub(in crate::native_generation) struct Names { pub(in crate::native_generation) character_name: String, pub(in crate::native_generation) user_name: String, pub(in crate::native_generation) prompt_info: Option<Value>,
    pub(in crate::native_generation) lua_edit_output: bool, pub(super) request_triggers: bool, pub(super) dynamic_assets: bool, pub(in crate::native_generation) tools: super::tool_entries::ToolSelection, pub(super) banned: BannedScripts }

// The greeting index after `characterFormatUpdate`, which sets `chat.fmIndex ??= cha.firstMsgIndex ?? -1`.
pub(in crate::native_generation) fn greeting_index(snapshot: &PreparationSnapshot) -> Value {
    let stored = &snapshot.history.conversation["fmIndex"];
    if !stored.is_null() { return stored.clone(); }
    let first = &snapshot.history.character["firstMsgIndex"];
    if first.is_null() { json!(-1) } else { first.clone() }
}

// These scalar reads do not inspect or copy the children of a malformed container.
pub(in crate::native_generation) fn stored_scalar(value: &Value, budget: &Budget) -> Result<Ir, risunest_ir::Error> {
    match value {
        Value::Array(_) => Ok(Ir::Array(OwnedVec::new(budget)?)),
        Value::Object(_) => Ok(Ir::Object(OwnedVec::new(budget)?)),
        _ => ir_value(value, 0, budget),
    }
}

// The names the response markers read. A bound persona reads its own name, and an unbound user uses the effective
// username, with the load default when it is nullish.
pub(in crate::native_generation) fn names(snapshot: &PreparationSnapshot, db: &Value, budget: &Budget) -> Result<Names, PreparationError> {
    let marker = |name: &Value, default: &str| {
        stored_scalar(name, budget).and_then(|value| value.stored_text(budget))
            .map(|text| text.as_ref().map_or_else(|| default.to_owned(), saved_text))
            .map_err(|_| PreparationError::Invalid("response-marker".into()))
    };
    let character_name = marker(&snapshot.history.character["name"], "")?;
    let (_, bound) = selected_persona(&snapshot.root, &snapshot.history.conversation);
    let user_name = match bound {
        Some(bound) => marker(&bound["name"], "")?,
        None => marker(&db["username"], "User")?,
    };
    Ok(Names { character_name, user_name, prompt_info: None, lua_edit_output: false, request_triggers: false,
        dynamic_assets: false, tools: Default::default(), banned: Default::default() })
}

// `promptInfo`, which `sendChat` builds before it prepares the request, from the records the send started with.
pub(super) fn prompt_info(evaluation: &Evaluation, budget: &Budget) -> Result<Option<Value>, PreparationError> {
    let info = risunest_prompt::machine::prompt_info(&evaluation.input, &evaluation.modules, budget)
        .map_err(|error| preparation_error(error, &TokenizerFailure::default()))?;
    Ok(info.as_ref().and_then(stored))
}

// `JSON.parse` of a stored record: JS property order (array-index keys ascending, then the others in stored order) and
// JS numbers. serde_json holds each key once, so no key is defined twice.
pub(in crate::native_generation) fn ir_value(value: &Value, depth: usize, budget: &Budget) -> Result<Ir, risunest_ir::Error> {
    budget.work(1)?;
    if depth > PREPARATION_LIMITS.max_depth { return Err(risunest_ir::Error::Limit("json-depth")); }
    Ok(match value {
        Value::Null => Ir::Null,
        Value::Bool(value) => Ir::Bool(*value),
        Value::Number(number) => Ir::Number(number.as_f64().ok_or(risunest_ir::Error::Invariant("json-number"))?),
        Value::String(value) => Ir::Text(Text::from_str(value, budget)?),
        Value::Array(values) => {
            let mut array = OwnedVec::new(budget)?;
            for value in values { array.push(ir_value(value, depth + 1, budget)?)?; }
            Ir::Array(array)
        }
        Value::Object(entries) => {
            let (mut indexed, mut named) = (Vec::new(), Vec::new());
            for (key, value) in entries {
                match array_index(key) { Some(index) => indexed.push((index, key, value)), None => named.push((key, value)) }
            }
            indexed.sort_unstable_by_key(|(index, ..)| *index);
            let mut object = OwnedVec::new(budget)?;
            for (key, value) in indexed.into_iter().map(|(_, key, value)| (key, value)).chain(named) {
                object.push((Text::from_str(key, budget)?, ir_value(value, depth + 1, budget)?))?;
            }
            Ir::Object(object)
        }
    })
}

// A canonical array index: `0` or digits without a leading zero, below 2^32 - 1.
fn array_index(key: &str) -> Option<u32> {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > 10 || !bytes.iter().all(u8::is_ascii_digit) || (bytes[0] == b'0' && bytes.len() > 1) { return None; }
    key.parse::<u64>().ok().filter(|index| *index < u64::from(u32::MAX)).map(|index| index as u32)
}

// Admission reads the stored IDs. The owned run and preview receive their own normalized snapshots.
pub(in crate::native_generation) fn prompt_input(snapshot: &PreparationSnapshot, budget: &Budget) -> Result<PromptInput, risunest_ir::Error> {
    let mut messages = OwnedVec::new(budget)?;
    for entry in &snapshot.history.messages {
        messages.push(ir_value(entry, 2, budget)?)?;
    }
    let mut conversation = ir_value(&snapshot.history.conversation, 0, budget)?;
    conversation.define(Text::from_str("message", budget)?, Ir::Array(messages), budget)?;
    // `characterFormatUpdate` sets these defaults on the selected character and its chats before TS sends.
    if snapshot.history.conversation.get("fmIndex").is_none_or(Value::is_null) {
        conversation.define(Text::from_str("fmIndex", budget)?, ir_value(&greeting_index(snapshot), 1, budget)?, budget)?;
    }
    let mut character = ir_value(&snapshot.history.character, 0, budget)?;
    if snapshot.history.character.is_object() && snapshot.history.character.get("exampleMessage").is_none_or(Value::is_null) {
        character.define(Text::from_str("exampleMessage", budget)?, Ir::Text(Text::from_str("", budget)?), budget)?;
    }
    if snapshot.history.character.is_object() && snapshot.history.character.get("triggerscript").is_none_or(Value::is_null) {
        character.define(Text::from_str("triggerscript", budget)?, Ir::Array(OwnedVec::new(budget)?), budget)?;
    }
    if inline_image(&snapshot.history.character) && !truth(&snapshot.history.character["newGenData"]) {
        let data = json!({ "prompt": "best quality, {{slot}}", "negative": "worse quality", "emotionInstructions": "",
            "instructions": concat!("You must always output the character's image as a keyword-formatted prompts that can be used ",
                "in stable diffusion  at the end of a conversation. Use one image, depending on character, place, situation, etc. ",
                r#"keyword should be long enough. Form: <ImgGen="<keyword-formatted prompt>">"#)
        });
        character.define(Text::from_str("newGenData", budget)?, ir_value(&data, 1, budget)?, budget)?;
    }
    if snapshot.history.character["viewScreen"] == "emotion" && truth(&snapshot.history.character["inlayViewScreen"])
        && !truth(&snapshot.history.character["newGenData"]) {
        let data = json!({ "prompt": "", "negative": "", "instructions": "",
            "emotionInstructions": concat!("You must always output the character's emotional image as a command at the end of a conversation. ",
                "The command must be selected from a given list, and it's better to have variety than to repeat images used in previous chats. ",
                "Use one image, depending on the character's emotion. See the list below. ",
                r#"Form: <Emotion="<image command>"> Example: <Emotion="Agree"> List of commands: {{slot}}"#)
        });
        character.define(Text::from_str("newGenData", budget)?, ir_value(&data, 1, budget)?, budget)?;
    }
    let mut root = ir_value(&snapshot.root, 0, budget)?;
    if snapshot.root["supaModelType"].is_null() {
        root.define(Text::from_str("supaModelType", budget)?, Ir::Text(Text::from_str("none", budget)?), budget)?;
    }
    // A legacy deferred Lua reader can accompany a prompt that intentionally sees only its window.
    let source = snapshot.history.lua_history.as_ref();
    let history = if source.is_some_and(|s| s.paged_default() || s.explicit() || s.len() == 0) {
        snapshot.history.source(budget)?
    } else { None };
    let window = snapshot.history.window.filter(|_| !snapshot.history.paged_default());
    Ok(PromptInput { assets: snapshot.assets.lower(budget)?, root, preset: Some(ir_value(&snapshot.preset, 0, budget)?), character,
        history, conversation, history_start: window.map(|window| window.start),
        history_ended_at_all_before: window.is_some_and(|window| window.ended_at_all_before),
        continue_instruction: snapshot.mode.is_continue() && snapshot.preset["aiModel"].as_str().is_some_and(|model|
            ["claude", "gpt", "openrouter", "reverse_proxy"].iter().any(|prefix| model.starts_with(*prefix))) })
}

pub(super) fn invalid(name: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(name)) }

pub(super) fn finite_metadata(value: f64, field: &'static str) -> Result<Number, PreparationError> {
    if !value.is_finite() { return Err(PreparationError::Invalid(field.into())); }
    // Keep ordinary whole counters in their existing JSON form and preserve an exact fractional value.
    let number = if value.fract() == 0.0 {
        let value = if value == 0.0 { 0.0 } else { value };
        serde_json::from_str(ryu_js::Buffer::new().format_finite(value)).ok()
    } else {
        Number::from_f64(value)
    };
    number.ok_or_else(|| PreparationError::Invalid(field.into()))
}

fn unescape_replacement(unit: u16) -> Option<&'static str> {
    match unit {
        0xe9b8 => Some("{"), 0xe9b9 => Some("}"), 0xe9ba => Some("("), 0xe9bb => Some(")"),
        0xe9bc => Some("&lt;"), 0xe9bd => Some("&gt;"), 0xe9be => Some(":"), 0xe9bf => Some(";"),
        _ => None,
    }
}

pub(in crate::native_generation) fn unescape_text(text: &Text, budget: &Budget) -> Result<Text, risunest_ir::Error> {
    let mut output = risunest_ir::TextBuilder::new(budget)?;
    for unit in text.units() {
        if let Some(replacement) = unescape_replacement(unit) {
            for unit in replacement.encode_utf16() { output.unit(unit)?; }
        } else { output.unit(unit)?; }
    }
    output.finish()
}

// `risuUnescape`, which `requestChatData` applies after the token recheck.
pub(in crate::native_generation) fn unescape_messages(messages: &mut [PromptMessage], budget: &Budget) -> Result<(), risunest_ir::Error> {
    for message in messages {
        if message.content.units().any(|unit| unescape_replacement(unit).is_some()) {
            message.content = unescape_text(&message.content, budget)?;
        }
    }
    Ok(())
}

fn unescape(text: &Text) -> String {
    saved_text(text).chars().map(|c| {
        match u16::try_from(c as u32).ok().and_then(unescape_replacement) {
            Some(replacement) => replacement.into(), None => c.to_string(),
        }
    }).collect()
}

pub(in crate::native_generation) fn lower_messages(messages: &[PromptMessage], content: impl Fn(&Text) -> String) -> Vec<PreparedMessage> {
    messages.iter().map(|message| {
        let name = message.name.as_ref().map(saved_text);
        PreparedMessage { role: message.role.name().into(), content: content(&message.content), name }
    }).collect()
}

pub(super) fn prepared_turn(output: PromptOutput, variables: &PreparedVariablePlan, mut names: Names, profile: Profile, snapshot: &PreparationSnapshot,
    ollama_format: Option<risunest_providers::common::reformat::MessageFormat>, retain_bias: bool)
    -> Result<PreparedOllamaTurn, PreparationError>
{
    let before_request = snapshot.host.as_ref().is_some_and(HostCapture::has_before_request);
    if let (Some(info), Some(text)) = (&mut names.prompt_info, output.prompt_text.as_ref().and_then(stored)) {
        info["promptText"] = text;
    }
    let (messages, before_request, buffered_messages) = match profile {
        Profile::OpenAiCompatible | Profile::Anthropic | Profile::Gemini | Profile::Mistral | Profile::TextTemplate(_)
            | Profile::NovelAi | Profile::NovelList | Profile::LegacyInstruct | Profile::Echo | Profile::Cohere | Profile::Plugin => (Vec::new(), None, Some(output.messages)),
        Profile::Ollama | Profile::OllamaCloud if before_request || names.request_triggers => (Vec::new(), Some(output.messages), None),
        Profile::Ollama | Profile::OllamaCloud if ollama_format.is_some() => (Vec::new(), None, Some(output.messages)),
        Profile::Ollama | Profile::OllamaCloud => (lower_messages(&output.messages, unescape), None, Some(output.messages)),
    };
    let bias = if retain_bias { output.biases } else { Vec::new() };
    // `{}` when no message has a token, as TS stores it.
    let token_breakdown = output.token_breakdown.iter()
        .map(|(source, tokens)| Ok((source.name().to_owned(), Value::Number(finite_metadata(*tokens, "tokenBreakdown")?))))
        .collect::<Result<serde_json::Map<_, _>, PreparationError>>()?;
    Ok(PreparedOllamaTurn { messages, before_request, buffered_messages, ollama_format, bias, bias_tokens: Default::default(),
        chat_bias: Vec::new(), deferred_chat_bias_error: None, deferred_novelai_bias_error: None, input_tokens: finite_metadata(output.input_tokens, "inputTokens")?,
        output_tokens: finite_metadata(output.output_tokens, "outputTokens")?, max_context: finite_metadata(output.max_context, "maxContext")?,
        last_memory: variables.last_memory.as_ref().map(|memory| memory.value.clone()),
        character_name: names.character_name, user_name: names.user_name, prompt_info: names.prompt_info, token_breakdown: Some(Value::Object(token_breakdown)), stop_strings: None, schema: None,
        lua_edit_output: names.lua_edit_output, request_triggers: names.request_triggers, tools: names.tools, banned: names.banned.into() })
}
