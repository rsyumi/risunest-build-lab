//! `requestOpenAIResponseAPI` up to the request (`src/ts/process/request/openAI/responses.ts:46-376,740-854`): URL, headers
//! and body bytes of `LLMFormat.OpenAIResponseAPI`. The builder is pure: tool decoding, the plugin hooks and the local
//! network route (`getLocalNetworkRequestOptions`, a transport option) run in the owner.

use super::js::{self, J};
use super::request::has_tool_marker;
use super::schema::simplify_schema;
use crate::common::built::{url_text, wire_headers, wire_spec, BuiltRequest};
use crate::common::params;
use crate::common::prompt_cache;
use crate::common::settings::SamplingSettings;
use crate::common::tools::{arguments_text, DecodedToolCall, ToolResponsePart};
use crate::common::{wire, BuildError};
use risunest_ir::chat::{Multimodal, MultimodalData, MultimodalKind, PromptMessage, Role};
use risunest_ir::provider::{LlmFlag, LlmFormat, ProviderCall, ResponseKind};
use risunest_ir::{Budget, Error, Text, Value};
use risunest_url::Url;

/// The database fields `requestOpenAIResponseAPI` and the helpers it calls read.
pub struct ResponsesSettings {
    pub openai_key: Text,
    pub proxy_key: Text,
    /// `db.gptVisionQuality`, the `detail` of every image part.
    pub gpt_vision_quality: Text,
    /// `db.newOAIHandle`: an empty user text is still sent when it is `false`.
    pub new_oai_handle: bool,
    pub json_schema_enabled: bool,
    /// `db.strictJsonSchema`; `None` is `undefined` and leaves `strict` out.
    pub strict_json_schema: Option<bool>,
    pub autofill_request_url: bool,
    /// `db.OaiCompAPIKeys`.
    pub oai_comp_api_keys: Vec<(Text, Text)>,
    /// `db.modelTools.includes('search')`.
    pub model_tools_search: bool,
    /// `getAdditionalParameters(aiModel)`.
    pub additional_params: Vec<(Text, Text)>,
}

impl std::fmt::Debug for ResponsesSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const HIDDEN: &str = "<redacted>";
        formatter.debug_struct("ResponsesSettings")
            .field("openai_key", &HIDDEN)
            .field("proxy_key", &HIDDEN)
            .field("gpt_vision_quality", &self.gpt_vision_quality)
            .field("new_oai_handle", &self.new_oai_handle)
            .field("json_schema_enabled", &self.json_schema_enabled)
            .field("strict_json_schema", &self.strict_json_schema)
            .field("autofill_request_url", &self.autofill_request_url)
            .field("oai_comp_api_keys", &format_args!("{} entries, {HIDDEN}", self.oai_comp_api_keys.len()))
            .field("model_tools_search", &self.model_tools_search)
            .field("additional_params", &format_args!("{} entries, {HIDDEN}", self.additional_params.len()))
            .finish()
    }
}

/// What `requestChatDataMain` and `requestOpenAIResponseAPI` take from `arg` besides the [`ProviderCall`].
pub struct ResponsesInputs<'a> {
    /// `arg.aiModel`.
    pub ai_model: &'a Text,
    /// `arg.key`: the proxy key for `reverse_proxy`, the custom model key for `xcustom:::`.
    pub key: Option<&'a Text>,
    /// `arg.customURL`.
    pub custom_url: Option<&'a Text>,
    /// `modelInfo.keyIdentifier`.
    pub key_identifier: Option<&'a Text>,
    /// `arg.maxTokens`.
    pub max_tokens: f64,
    /// `arg.chatSessionId`: the id of the chat the request belongs to.
    pub chat_session_id: Option<&'a Text>,
    pub sampling: &'a SamplingSettings,
    pub settings: &'a ResponsesSettings,
}

fn s(value: &str, budget: &Budget) -> Result<J, Error> { js::str_value(value, budget) }

fn object(entries: Vec<(&str, J)>, budget: &Budget) -> Result<J, Error> {
    let mut result = js::new_object();
    for (key, value) in entries { js::set_str(&mut result, key, value, budget)?; }
    Ok(result)
}

fn output_message(text: &Text, budget: &Budget) -> Result<J, Error> {
    let part = object(vec![("type", s("output_text", budget)?), ("text", J::Str(text.copy(budget)?)), ("annotations", J::Arr(Vec::new()))], budget)?;
    object(vec![("content", J::Arr(vec![part])), ("role", s("assistant", budget)?), ("status", s("completed", budget)?), ("type", s("message", budget)?)], budget)
}

fn is_blank(units: &[u16], budget: &Budget) -> Result<bool, Error> { Ok(js::from_units(units, budget)?.trim(budget)?.len_units() == 0) }

/// `decodeRememberedToolCallsForResponses(text)`.
fn decode_remembered(
    content: &Text, decode: &mut dyn FnMut(&Text) -> Result<Option<DecodedToolCall>, Error>, budget: &Budget,
) -> Result<Vec<J>, BuildError> {
    let all = js::units(content);
    let (open, close) = (js::utf16("<tool_call>"), js::utf16("</tool_call>"));
    let mut items = Vec::new();
    let mut current: Vec<u16> = Vec::new();
    let mut at = 0;
    while at < all.len() {
        let Some(start) = js::find_units(&all, &open, at) else { current.extend_from_slice(&all[at..]); break };
        let Some(end) = js::find_units(&all, &close, start + open.len()) else { current.extend_from_slice(&all[at..]); break };
        current.extend_from_slice(&all[at..start]);
        if !is_blank(&current, budget)? {
            items.push(output_message(&js::from_units(&current, budget)?, budget)?);
            current.clear();
        }
        let inner = js::from_units(&all[start + open.len()..end], budget)?;
        if let Some(call) = decode(&inner)? {
            items.push(object(vec![
                ("type", s("function_call", budget)?), ("call_id", J::Str(call.id.copy(budget)?)), ("name", J::Str(call.name.copy(budget)?)),
                ("arguments", arguments_text(&call.arg, budget)?), ("status", s("completed", budget)?),
            ], budget)?);
            let texts: Vec<&Text> = call.response.iter().filter_map(|part| match part { ToolResponsePart::Text(text) => Some(text), _ => None }).collect();
            items.push(object(vec![
                ("type", s("function_call_output", budget)?), ("call_id", J::Str(call.id.copy(budget)?)), ("output", J::Str(js::join(&texts, "\n", budget)?)),
            ], budget)?);
        }
        at = end + close.len();
    }
    if !is_blank(&current, budget)? { items.push(output_message(&js::from_units(&current, budget)?, budget)?); }
    Ok(items)
}

fn input_part(item: &Multimodal, quality: &Text, budget: &Budget) -> Result<J, BuildError> {
    let MultimodalData::Inline(data) = &item.data;
    Ok(if item.kind == MultimodalKind::Image {
        object(vec![("type", s("input_image", budget)?), ("detail", J::Str(quality.copy(budget)?)), ("image_url", J::Str(data.copy(budget)?))], budget)?
    } else {
        object(vec![("type", s("input_file", budget)?), ("file_data", J::Str(data.copy(budget)?))], budget)?
    })
}

/// `buildResponseInputItems(arg)`.
fn input_items(
    call: &ProviderCall, breakpoints: bool, settings: &ResponsesSettings, decode: &mut dyn FnMut(&Text) -> Result<Option<DecodedToolCall>, Error>, budget: &Budget,
) -> Result<Vec<J>, BuildError> {
    let developer = call.model.flags.contains(&LlmFlag::DeveloperRole);
    let mut items = Vec::new();
    for message in &call.messages {
        message_items(message, developer, breakpoints, settings, decode, &mut items, budget)?;
    }
    Ok(items)
}

/// The `tool_calls` a plugin put on an assistant message.
fn message_tool_calls(message: &PromptMessage, budget: &Budget) -> Result<Vec<J>, BuildError> {
    let Some((_, calls)) = message.extra.iter().find(|(key, _)| key.equals_ascii(b"tool_calls")) else { return Ok(Vec::new()) };
    let calls = js::from_value(calls, budget)?;
    if !js::truthy(&calls) { return Ok(Vec::new()); }
    let J::Arr(calls) = calls else { return Err(BuildError::Thrown(js::text("content.tool_calls is not iterable", budget)?)) };
    let member = |value: &J, name: &str| js::get(value, name).map_or(Ok(J::Undefined), |value| js::clone_j(value, budget));
    calls.iter().map(|call| {
        let Some(function) = js::get(call, "function").filter(|value| !nullish(Some(value))) else {
            return Err(BuildError::Thrown(js::text("Cannot read properties of undefined (reading 'name')", budget)?));
        };
        Ok(object(vec![
            ("type", s("function_call", budget)?), ("call_id", member(call, "id")?), ("name", member(function, "name")?),
            ("arguments", member(function, "arguments")?), ("status", s("completed", budget)?),
        ], budget)?)
    }).collect()
}

/// `responseTextContentToString(message.content)`.
fn content_text(message: &PromptMessage, budget: &Budget) -> Result<Text, BuildError> {
    let Some(own) = message.own_content() else { return Ok(message.content.copy(budget)?) };
    let mut output = js::text("", budget)?;
    let Value::Array(items) = own else { return Ok(output) };
    for (index, item) in items.as_slice().iter().enumerate() {
        if index != 0 { output.append(&js::text("\n", budget)?)?; }
        if let Some(text) = item.get(b"text", budget)?.filter(|text| !matches!(text, Value::Null | Value::Undefined)) {
            output.append(&text.to_text(budget)?)?;
        }
    }
    Ok(output)
}

/// The reply to a tool call a plugin keeps itself.
fn tool_output(message: &PromptMessage, budget: &Budget) -> Result<J, BuildError> {
    let id = match message.extra.iter().find(|(key, _)| key.equals_ascii(b"tool_call_id")) {
        Some((_, value)) if !matches!(value, Value::Null | Value::Undefined) => js::from_value(value, budget)?,
        _ => s("", budget)?,
    };
    Ok(object(vec![("type", s("function_call_output", budget)?), ("call_id", id), ("output", J::Str(content_text(message, budget)?))], budget)?)
}

fn message_items(
    message: &PromptMessage, developer: bool, breakpoints: bool, settings: &ResponsesSettings,
    decode: &mut dyn FnMut(&Text) -> Result<Option<DecodedToolCall>, Error>, items: &mut Vec<J>, budget: &Budget,
) -> Result<(), BuildError> {
    let own_role = message.role_text(budget)?;
    match message.role {
        Role::Function => {}
        Role::Other if own_role.equals_ascii(b"tool") => items.push(tool_output(message, budget)?),
        Role::Other if !own_role.equals_ascii(b"developer") => {}
        Role::Assistant => {
            if has_tool_marker(message) {
                items.extend(decode_remembered(&message.content, decode, budget)?);
            } else {
                let text = content_text(message, budget)?;
                items.push(if text.len_units() != 0 { output_message(&text, budget)? } else {
                    object(vec![("content", J::Arr(Vec::new())), ("role", s("assistant", budget)?), ("status", s("completed", budget)?), ("type", s("message", budget)?)], budget)?
                });
                items.extend(message_tool_calls(message, budget)?);
            }
        }
        Role::User | Role::System | Role::Other => {
            let role = if message.role == Role::System && developer { js::text("developer", budget)? } else { own_role };
            let mut content = Vec::new();
            let text = content_text(message, budget)?;
            if text.len_units() != 0 || !settings.new_oai_handle {
                content.push(object(vec![("type", s("input_text", budget)?), ("text", J::Str(text))], budget)?);
            }
            for item in message.multimodals.iter().flatten() { content.push(input_part(item, &settings.gpt_vision_quality, budget)?); }
            if breakpoints && message.cache_point == Some(true) { prompt_cache::mark_responses_content(&mut content, budget)?; }
            if !content.is_empty() { items.push(object(vec![("content", J::Arr(content)), ("role", J::Str(role))], budget)?); }
        }
    }
    Ok(())
}

fn nullish(value: Option<&J>) -> bool { matches!(value, None | Some(J::Null | J::Undefined)) }

fn or_else<'a>(value: Option<&'a J>, fallback: &'a J) -> &'a J { if nullish(value) { fallback } else { value.expect("not nullish") } }

fn is_type(item: &J, name: &str) -> bool { matches!(js::get(item, "type"), Some(J::Str(text)) if text.equals_ascii(name.as_bytes())) }

/// `sanitizeResponsesContinuationItem(item)`.
pub(crate) fn sanitize_continuation(item: &J, budget: &Budget) -> Result<Option<J>, BuildError> {
    if matches!(item, J::Null | J::Undefined) { return Ok(None); }
    if is_type(item, "function_call") && js::get(item, "call_id").is_some_and(js::truthy) && js::get(item, "name").is_some_and(js::truthy) {
        let empty = s("", budget)?;
        let completed = s("completed", budget)?;
        return Ok(Some(object(vec![
            ("type", s("function_call", budget)?),
            ("call_id", js::clone_j(js::get(item, "call_id").expect("checked"), budget)?),
            ("name", js::clone_j(js::get(item, "name").expect("checked"), budget)?),
            ("arguments", js::clone_j(or_else(js::get(item, "arguments"), &empty), budget)?),
            ("status", js::clone_j(or_else(js::get(item, "status"), &completed), budget)?),
        ], budget)?));
    }
    if is_type(item, "message") {
        let no_content = J::Arr(Vec::new());
        let list = match or_else(js::get(item, "content"), &no_content) { J::Arr(list) => list, _ => return Err(BuildError::Unsupported("continuation-content-not-array")) };
        let mut content = Vec::new();
        for part in list {
            let empty = s("", budget)?;
            let no_annotations = J::Arr(Vec::new());
            if matches!(part, J::Null | J::Undefined) { continue; }
            if is_type(part, "output_text") {
                content.push(object(vec![
                    ("type", s("output_text", budget)?),
                    ("text", js::clone_j(or_else(js::get(part, "text"), &empty), budget)?),
                    ("annotations", js::clone_j(or_else(js::get(part, "annotations"), &no_annotations), budget)?),
                ], budget)?);
            } else if is_type(part, "refusal") {
                content.push(object(vec![("type", s("refusal", budget)?), ("refusal", js::clone_j(or_else(js::get(part, "refusal"), &empty), budget)?)], budget)?);
            }
        }
        let assistant = s("assistant", budget)?;
        let completed = s("completed", budget)?;
        return Ok(Some(object(vec![
            ("type", s("message", budget)?),
            ("role", js::clone_j(or_else(js::get(item, "role"), &assistant), budget)?),
            ("status", js::clone_j(or_else(js::get(item, "status"), &completed), budget)?),
            ("content", J::Arr(content)),
        ], budget)?));
    }
    Ok(None)
}

/// Appends `items` to `body.input`, as `appendResponsesToolOutputs` does, and serializes the body the follow-up sends:
/// `toExternalResponsesBody(body)`, with `stream: true` for a streamed request.
pub(crate) fn push_tool_outputs(request: &mut BuiltRequest, items: Vec<J>, stream: bool, budget: &Budget) -> Result<(), BuildError> {
    let Some(J::Arr(input)) = js::get_mut(&mut request.body, "input") else { return Err(BuildError::Unsupported("body-input")) };
    input.extend(items);
    if stream { js::set_str(&mut request.body, "stream", J::Bool(true), budget)?; }
    let body = external_body(&request.body, budget)?;
    request.spec.body = wire::stringify(&body, budget)?.ok_or(BuildError::Unsupported("undefined-body"))?;
    Ok(())
}

/// `toExternalResponsesBody(body)`.
fn external_body(body: &J, budget: &Budget) -> Result<J, BuildError> {
    let mut copy = js::clone_j(body, budget)?;
    js::delete(&mut copy, "__lastOutput");
    let store_false = matches!(js::get(&copy, "store"), Some(J::Bool(false)));
    if store_false {
        if let Some(J::Arr(input)) = js::get_mut(&mut copy, "input") {
            let mut next = Vec::new();
            for item in std::mem::take(input) {
                if let Some(sanitized) = sanitize_continuation(&item, budget)? { next.push(sanitized); continue; }
                if is_type(&item, "reasoning") { continue; }
                let mut item = item;
                if matches!(item, J::Obj(_)) { js::delete(&mut item, "id"); }
                next.push(item);
            }
            *input = next;
        }
    }
    Ok(copy)
}

fn effective_names(call: &ProviderCall) -> Vec<&Text> {
    call.model.parameters.iter().filter(|name| {
        name.as_unicode().is_some_and(|name| matches!(name, "temperature" | "top_p" | "reasoning_effort" | "verbosity") || params::is_effort_capability(name))
    }).collect()
}

/// The `autofillRequestUrl` branch of `getResponsesRequestURL`: the `URL` API for a URL `new URL` accepts, string
/// operations in its `catch` for any other.
fn autofill_url(url: &Text, budget: &Budget) -> Result<Text, BuildError> {
    let source = url_text(url);
    let last_segment = |path: &str| path.split('/').rfind(|segment| !segment.is_empty()).unwrap_or("").to_owned();
    if let Ok(mut parsed) = Url::parse_in(&source, None, budget)? {
        let pathname = parsed.pathname().to_owned();
        let last = last_segment(&pathname);
        // `pathname.replace(/\/?$/, suffix)`.
        let trimmed = pathname.strip_suffix('/').unwrap_or(&pathname);
        let next = if parsed.search_params().has("api-version") && pathname.contains("/responses") || last == "responses" { None }
            else if last == "v1" { Some(format!("{trimmed}/responses")) } else { Some(format!("{trimmed}/v1/responses")) };
        if let Some(next) = next { parsed.set_pathname(&next)?; }
        return Ok(js::text(parsed.href(), budget)?);
    }
    // `requestURL.split('?', 2)`: a second `?` and what follows it are dropped.
    let mut parts = source.split('?');
    let base = parts.next().unwrap_or("");
    let query = parts.next();
    let last = last_segment(base);
    let slash = |suffix: &str| if base.ends_with('/') { format!("{base}{suffix}") } else { format!("{base}/{suffix}") };
    let next = if query.is_some_and(|query| query.contains("api-version=")) && base.contains("/responses") || last == "responses" { base.to_owned() }
        else if last == "v1" { slash("responses") } else { slash("v1/responses") };
    Ok(js::text(&match query { Some(query) if !query.is_empty() => format!("{next}?{query}"), _ => next }, budget)?)
}

const DEFAULT_URL: &str = "https://api.openai.com/v1/responses";

/// Builds the request `requestOpenAIResponseAPI` sends for `LLMFormat.OpenAIResponseAPI`. `call.schema` is the JSON schema
/// object `getOpenAIJSONSchema` wraps (the owner converts an interface text); `call.messages` are the messages after
/// `reformat`; `call.stream` is `arg.useStreaming`.
pub fn build_request(
    call: &ProviderCall, inputs: &ResponsesInputs<'_>,
    decode_tool_call: &mut dyn FnMut(&Text) -> Result<Option<DecodedToolCall>, Error>, budget: &Budget,
) -> Result<BuiltRequest, BuildError> {
    let settings = inputs.settings;
    let ai_model = inputs.ai_model;
    if call.model.format != LlmFormat::OpenAIResponseAPI { return Err(BuildError::Unsupported("format")); }
    if ai_model.equals_ascii(b"nanogpt") { return Err(BuildError::Unsupported("nanogpt")); }
    let reverse_proxy = ai_model.equals_ascii(b"reverse_proxy");
    if (settings.json_schema_enabled || call.schema.is_some()) && call.schema.is_none() { return Err(BuildError::Unsupported("schema-from-database")); }

    // Body.
    let mut tools: Vec<J> = Vec::new();
    for tool in &call.tools {
        tools.push(object(vec![
            ("type", s("function", budget)?), ("name", js::from_value(&tool.name, budget)?), ("description", js::from_value(&tool.description, budget)?),
            ("parameters", simplify_schema(&js::from_value(&tool.input_schema, budget)?, budget)?),
        ], budget)?);
    }
    if settings.model_tools_search { tools.push(object(vec![("type", s("web_search_preview", budget)?)], budget)?); }
    let model = match call.model.internal_id.as_ref().filter(|id| id.len_units() != 0) {
        Some(id) => id.copy(budget)?,
        None if ai_model.len_units() != 0 => ai_model.copy(budget)?,
        None => js::text("gpt-4.1", budget)?,
    };
    let items = input_items(call, prompt_cache::takes_breakpoints(&model), settings, decode_tool_call, budget)?;
    let cache_key = prompt_cache::cache_key(&model, &items, inputs.chat_session_id, budget)?;
    let mut body = object(vec![
        ("model", J::Str(model)), ("input", J::Arr(items)), ("max_output_tokens", J::Num(inputs.max_tokens)),
        ("tools", J::Arr(tools)), ("store", J::Bool(false)),
    ], budget)?;
    let names: Vec<Text> = effective_names(call).into_iter().map(|name| name.copy(budget)).collect::<Result<_, _>>()?;
    for (name, value) in params::apply_parameters(&names, inputs.sampling, &call.mode, &call.model.id, budget)? {
        let key = if name.equals_ascii(b"reasoning_effort") { js::text("reasoning.effort", budget)? }
            else if name.equals_ascii(b"verbosity") { js::text("text.verbosity", budget)? } else { name };
        params::set_object_value(&mut body, &key, js::from_value(&value, budget)?, budget)?;
    }
    if matches!(js::get(&body, "tools"), Some(J::Arr(list)) if list.is_empty()) { js::delete(&mut body, "tools"); }
    if call.model.parameters.iter().any(|name| name.equals_ascii(b"reasoning_effort")) {
        if !js::get(&body, "reasoning").is_some_and(|value| !matches!(value, J::Null | J::Undefined)) {
            js::set_str(&mut body, "reasoning", js::new_object(), budget)?;
        }
        let reasoning = js::get_mut(&mut body, "reasoning").expect("set above");
        if !matches!(reasoning, J::Obj(_)) { return Err(BuildError::Unsupported("reasoning-not-object")); }
        if nullish(js::get(reasoning, "summary")) { js::set_str(reasoning, "summary", s("auto", budget)?, budget)?; }
    }
    if ai_model.equals_ascii(b"ollama-cloud") { js::delete(&mut body, "store"); }
    if let Some(schema) = &call.schema {
        if !matches!(js::get(&body, "text"), Some(J::Obj(_))) { js::set_str(&mut body, "text", js::new_object(), budget)?; }
        let wrapper = object(vec![
            ("type", s("json_schema", budget)?), ("name", s("format", budget)?),
            ("strict", settings.strict_json_schema.map_or(J::Undefined, J::Bool)), ("schema", js::from_value(schema, budget)?),
        ], budget)?;
        js::set_str(js::get_mut(&mut body, "text").expect("set above"), "format", wrapper, budget)?;
    }
    if let Some(key) = cache_key { js::set_str(&mut body, "prompt_cache_key", J::Str(key), budget)?; }

    // URL and headers.
    let mut url = inputs.custom_url.map(|value| value.copy(budget)).transpose()?.unwrap_or(js::text(DEFAULT_URL, budget)?);
    if let Some(endpoint) = call.model.endpoint.as_ref().filter(|value| value.len_units() != 0) { url = endpoint.copy(budget)?; }
    let mut risu_identify = false;
    if js::starts_with(&url, "risu::") { risu_identify = true; url = url.slice(6, url.len_units(), budget)?; }
    if reverse_proxy && settings.autofill_request_url { url = autofill_url(&url, budget)?; }
    let bearer = |key: &Text| js::concat(&js::text("Bearer ", budget)?, key, budget);
    let mut authorization = match inputs.key { Some(key) => bearer(key)?, None => bearer(if reverse_proxy { &settings.proxy_key } else { &settings.openai_key })? };
    if let Some(identifier) = inputs.key_identifier.filter(|value| value.len_units() != 0) {
        authorization = match settings.oai_comp_api_keys.iter().find(|(name, _)| name.equals(identifier)) {
            Some((_, key)) => bearer(key)?,
            None => js::text("Bearer undefined", budget)?,
        };
    }
    let mut headers = js::new_object();
    js::set_str(&mut headers, "Authorization", J::Str(authorization), budget)?;
    js::set_str(&mut headers, "Content-Type", s("application/json", budget)?, budget)?;
    if risu_identify { js::set_str(&mut headers, "X-Proxy-Risu", s("RisuAI", budget)?, budget)?; }
    if reverse_proxy || js::starts_with(ai_model, "xcustom:::") {
        params::apply_additional_parameters(&mut body, &mut headers, &settings.additional_params, budget)?;
    }
    if !call.stream { js::set_str(&mut body, "stream", J::Bool(false), budget)?; }

    // The preview is taken before `body.stream = true`.
    let preview_body = external_body(&body, budget)?;
    let kind = if call.stream { ResponseKind::Sse } else { ResponseKind::Buffered };
    let wire_body = if call.stream {
        js::set_str(&mut body, "stream", J::Bool(true), budget)?;
        external_body(&body, budget)?
    } else { js::clone_j(&preview_body, budget)? };
    let bytes = wire::stringify(&wire_body, budget)?.ok_or(BuildError::Unsupported("undefined-body"))?;
    let raw_url = url_text(&url);
    let (spec, fetch_error) = wire_spec(&raw_url, wire_headers(&headers, kind)?, bytes, kind, budget)?;
    Ok(BuiltRequest { spec, raw_url, fetch_error, body: preview_body, headers })
}
