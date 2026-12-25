//! `applyParameters`, `getAdditionalParameters` and `applyAdditionalParameters` (`src/ts/process/request/shared.ts`).

use super::js::{self, J};
use super::settings::{ParameterValues, SamplingSettings};
use super::BuildError;
use risunest_ir::{json, Budget, Error, Text, Value};

fn has(parameters: &[Text], name: &str) -> bool { parameters.iter().any(|parameter| parameter.equals_ascii(name.as_bytes())) }

/// `isReasoningCapabilityParameter(parameter)`: a name that only says which efforts the model takes.
pub(crate) fn is_effort_capability(name: &str) -> bool {
    matches!(name, "reasoning_effort_min_medium" | "reasoning_effort_none" | "reasoning_effort_xhigh" | "reasoning_effort_max")
}

/// `highest` is the strongest effort the model takes: `high`, `xhigh` or `max`.
fn effort_name(effort: f64, disabled: &'static str, supports_xhigh: bool, highest: &'static str, minimum: &'static str) -> &'static str {
    if effort == -1.0 { disabled }
    else if effort == 0.0 { minimum }
    else if effort == 1.0 { "medium" }
    else if effort == 2.0 { "high" }
    else if effort == 3.0 { if supports_xhigh { "xhigh" } else { "high" } }
    else if effort == 4.0 { highest }
    else { "medium" }
}

fn verbosity_name(verbosity: f64) -> &'static str {
    if verbosity == 0.0 { "low" } else if verbosity == 1.0 { "medium" } else if verbosity == 2.0 { "high" } else { "medium" }
}

/// `applyParameters(...)` as the list of `(name, value)` pairs it sets, in order. The owner passes the result as
/// `ProviderCall::sampling`; the builder sets each pair on the body.
///
/// `model_mode` is the `ModelModeExtended` of the request, `model_id` the `LLMModel.id`, and `parameters` the model's
/// `LLMParameter` list. A missing separate-parameter set is a TS exception and returns [`BuildError::Thrown`].
pub fn apply_parameters(
    parameters: &[Text], settings: &SamplingSettings, model_mode: &Text, model_id: &Text, budget: &Budget,
) -> Result<Vec<(Text, Value)>, BuildError> {
    apply_parameters_with(parameters, settings, model_mode, model_id, false, budget)
}

/// [`apply_parameters`] with `arg.ignoreTopKIfZero`: a `top_k` of zero in the chosen set is left out.
pub fn apply_parameters_with(
    parameters: &[Text], settings: &SamplingSettings, model_mode: &Text, model_id: &Text, ignore_top_k_if_zero: bool, budget: &Budget,
) -> Result<Vec<(Text, Value)>, BuildError> {
    let disabled = if has(parameters, "reasoning_effort_none") { "none" } else { "minimal" };
    let minimum = if has(parameters, "reasoning_effort_min_medium") { "medium" } else { "low" };
    let supports_xhigh = has(parameters, "reasoning_effort_xhigh");
    let highest = if has(parameters, "reasoning_effort_max") { "max" } else if supports_xhigh { "xhigh" } else { "high" };
    let is_model = model_mode.equals_ascii(b"model");
    let separate = settings.separate_enabled && (!is_model || settings.separate_by_model);
    let mut chosen: Option<&ParameterValues> = Some(&settings.base);
    if separate {
        let table = if settings.separate_by_model { &settings.overrides } else { &settings.by_mode };
        let key = if settings.separate_by_model { model_id } else { model_mode };
        let found = table.iter().find(|(name, _)| name.equals(key)).map(|(_, values)| values);
        if settings.separate_by_model && found.is_none() {
            let message = format!("No seperate parameters found for model {} in model mode {}. Please set parameters for this model",
                lossy(model_id), lossy(model_mode));
            return Err(BuildError::Thrown(js::text(&message, budget)?));
        }
        chosen = if model_mode.equals_ascii(b"submodel") {
            settings.by_mode.iter().find(|(name, _)| name.equals_ascii(b"otherAx")).map(|(_, values)| values)
        } else { found };
    }
    let mut output = Vec::new();
    for parameter in parameters {
        let Some(name) = parameter.as_unicode() else { continue };
        if is_effort_capability(name) { continue; }
        let chosen = chosen.ok_or(BuildError::Thrown(js::text("Cannot read properties of undefined", budget)?))?;
        if ignore_top_k_if_zero && name == "top_k" && chosen.top_k == 0.0 { continue; }
        let value = match name {
            "temperature" => Number(scaled(chosen.temperature)),
            "top_k" => Number(chosen.top_k),
            "repetition_penalty" => Number(chosen.repetition_penalty),
            "min_p" => Number(chosen.min_p),
            "top_a" => Number(chosen.top_a),
            "top_p" => Number(chosen.top_p),
            "thinking_tokens" => Number(chosen.thinking_tokens),
            "frequency_penalty" => Number(scaled(chosen.frequency_penalty)),
            "presence_penalty" => Number(scaled(chosen.presence_penalty)),
            "reasoning_effort" => Word(effort_name(chosen.reasoning_effort, disabled, supports_xhigh, highest, minimum)),
            "verbosity" => Word(verbosity_name(chosen.verbosity)),
            _ => Number(0.0),
        };
        if let Number(number) = value {
            if number == -1000.0 || (separate && number.is_nan()) { continue; }
            output.push((parameter.copy(budget)?, Value::Number(number)));
        } else if let Word(word) = value {
            output.push((parameter.copy(budget)?, Value::Text(js::text(word, budget)?)));
        }
    }
    Ok(output)
}

enum Parameter { Number(f64), Word(&'static str) }
use Parameter::{Number, Word};

fn scaled(value: f64) -> f64 { if value == -1000.0 { -1000.0 } else { value / 100.0 } }

fn lossy(value: &Text) -> String { String::from_utf16_lossy(&value.units().collect::<Vec<u16>>()) }

/// `getAdditionalParameters(aiModel)`. `custom_params` is `customModels.find(id === aiModel)?.params`.
pub fn additional_parameters(
    ai_model: &Text, additional_params: &[(Text, Text)], apply_to_all: bool, custom_params: Option<&Text>, budget: &Budget,
) -> Result<Vec<(Text, Text)>, Error> {
    let copy = |pairs: &[(Text, Text)]| -> Result<Vec<(Text, Text)>, Error> {
        pairs.iter().map(|(key, value)| Ok((key.copy(budget)?, value.copy(budget)?))).collect()
    };
    if ai_model.len_units() == 0 { return Ok(Vec::new()); }
    if ai_model.equals_ascii(b"reverse_proxy") { return copy(additional_params); }
    if !js::starts_with(ai_model, "xcustom:::") { return if apply_to_all { copy(additional_params) } else { Ok(Vec::new()) }; }
    let Some(params) = custom_params.filter(|value| value.len_units() != 0) else { return Ok(Vec::new()) };
    let all = js::units(params);
    let mut output = Vec::new();
    for line in all.split(|&unit| unit == 10) {
        let mut parts = line.split(|&unit| unit == 61);
        let first = parts.next().unwrap_or(&[]);
        let rest: Vec<&[u16]> = parts.collect();
        if rest.is_empty() { continue; }
        let mut value: Vec<u16> = Vec::new();
        for (index, part) in rest.iter().enumerate() {
            if index != 0 { value.push(61); }
            value.extend_from_slice(part);
        }
        output.push((js::from_units(first, budget)?, js::from_units(&value, budget)?));
    }
    Ok(output)
}

fn boundary(unit: Option<u16>) -> bool {
    match unit {
        None => true,
        Some(unit) => !(unit < 128 && ((unit as u8).is_ascii_alphanumeric() || unit == 95 || unit == 36)),
    }
}

fn normalize_relaxed_keywords(value: &[u16]) -> Vec<u16> {
    let keywords: [(&str, &str); 3] = [("True", "true"), ("False", "false"), ("None", "null")];
    let mut output = Vec::with_capacity(value.len());
    let mut quote: Option<u16> = None;
    let mut index = 0;
    while index < value.len() {
        let unit = value[index];
        if let Some(open) = quote {
            output.push(unit);
            if unit == 92 && index + 1 < value.len() { index += 1; output.push(value[index]); index += 1; continue; }
            if unit == open { quote = None; }
            index += 1;
            continue;
        }
        if unit == 34 || unit == 39 { quote = Some(unit); output.push(unit); index += 1; continue; }
        let mut replaced = false;
        for (keyword, replacement) in keywords {
            let word = js::utf16(keyword);
            if value[index..].starts_with(&word)
                && boundary(index.checked_sub(1).map(|at| value[at]))
                && boundary(value.get(index + word.len()).copied()) {
                output.extend(js::utf16(replacement));
                index += word.len();
                replaced = true;
                break;
            }
        }
        if !replaced { output.push(unit); index += 1; }
    }
    output
}

/// `parseAdditionalParamJsonValue`; `None` is `undefined`.
fn parse_additional_json(value: &Text, budget: &Budget) -> Result<Option<J>, BuildError> {
    let parse = |text: &Text| -> Result<Option<J>, BuildError> {
        match json::parse_text(text, budget) {
            Ok(parsed) => Ok(Some(js::from_value(&parsed, budget)?)),
            Err(Error::Syntax { .. }) => Ok(None),
            Err(other) => Err(other.into()),
        }
    };
    if let Some(parsed) = parse(value)? { return Ok(Some(parsed)); }
    let original = js::units(value);
    let normalized = normalize_relaxed_keywords(&original);
    if normalized == original { return Ok(None); }
    parse(&js::from_units(&normalized, budget)?)
}

const PROTOTYPE_NAMES: [&str; 12] = ["constructor", "toString", "toLocaleString", "valueOf", "hasOwnProperty", "isPrototypeOf",
    "propertyIsEnumerable", "__proto__", "__defineGetter__", "__defineSetter__", "__lookupGetter__", "__lookupSetter__"];

/// Fills the indexes up to `length` with holes, which `JSON.stringify` writes as `null`.
fn grow(items: &mut Vec<J>, length: usize, budget: &Budget) -> Result<(), BuildError> {
    let holes = length.saturating_sub(items.len());
    if holes > budget.limits().max_values { return Err(Error::Limit("json-values").into()); }
    budget.work(holes)?;
    items.resize_with(items.len() + holes, || J::Undefined);
    Ok(())
}

/// `setObjectValue(obj, key, value)`: missing containers are objects, even before a numeric key. A write that no
/// request body shows is left out: an inherited property of an object and a named key of a list.
pub(crate) fn set_object_value(object: &mut J, key: &Text, value: J, budget: &Budget) -> Result<(), BuildError> {
    budget.work(key.len_units())?;
    let all = js::units(key);
    let mut parts = all.split(|&unit| unit == 46).enumerate().peekable();
    let mut object = object;
    while let Some((depth, part)) = parts.next() {
        if depth >= budget.limits().max_depth { return Err(Error::Limit("json-depth").into()); }
        let key = js::from_units(part, budget)?;
        let last = parts.peek().is_none();
        object = if let J::Arr(items) = object {
            budget.work(1)?;
            let Some(index) = js::array_index(&key).map(|index| index as usize) else {
                if let (true, true, J::Num(length)) = (last, key.equals_ascii(b"length"), &value) {
                    if !(0.0..=f64::from(u32::MAX)).contains(length) || length.fract() != 0.0 {
                        return Err(BuildError::Thrown(js::text("Invalid array length", budget)?));
                    }
                    items.truncate(*length as usize);
                    grow(items, *length as usize, budget)?;
                }
                return Ok(());
            };
            grow(items, index + 1, budget)?;
            if last { items[index] = value; return Ok(()); }
            &mut items[index]
        } else {
            let receiver = match object {
                J::Str(_) => "string",
                J::Num(_) => "number",
                J::Bool(_) => "boolean",
                _ => "undefined",
            };
            let J::Obj(entries) = object else {
                let message = format!("Cannot create property '{}' on {receiver}", String::from_utf16_lossy(part));
                return Err(BuildError::Thrown(js::text(&message, budget)?));
            };
            if last {
                return if key.equals_ascii(b"__proto__") { Ok(()) } else { Ok(js::set(object, key, value, budget)?) };
            }
            let own = js::find(entries, &key).map(|at| &entries[at].1);
            if matches!(own, None | Some(J::Undefined)) {
                if PROTOTYPE_NAMES.iter().any(|name| key.equals_ascii(name.as_bytes())) {
                    // JavaScript makes the inherited function an own property here. JSON leaves it out, but a later value keeps its place.
                    return if key.equals_ascii(b"__proto__") { Ok(()) } else { Ok(js::set(object, key, J::Undefined, budget)?) };
                }
                js::set(object, key.copy(budget)?, js::new_object(), budget)?;
            }
            let J::Obj(entries) = object else { unreachable!() };
            let at = js::find(entries, &key).expect("set above");
            &mut entries[at].1
        };
        if !js::truthy(object) { *object = js::new_object(); }
    }
    unreachable!("split always yields a final key")
}

/// `applyAdditionalParameters(body, headers, additionalParams)`.
pub(crate) fn apply_additional_parameters(
    body: &mut J, headers: &mut J, params: &[(Text, Text)], budget: &Budget,
) -> Result<(), BuildError> {
    for (key, value) in params {
        if key.len_units() == 0 || value.len_units() == 0 { continue; }
        let is_header = js::starts_with(key, "header::");
        if value.equals_ascii(b"{{none}}") {
            if is_header { js::delete_text(headers, &replace_prefix(key, "header::", budget)?); } else { js::delete_text(body, key); }
            continue;
        }
        if is_header {
            let name = replace_prefix(key, "header::", budget)?;
            // Assigning a string to `headers.__proto__` sets no property.
            if !name.equals_ascii(b"__proto__") { js::set(headers, name, J::Str(value.copy(budget)?), budget)?; }
            continue;
        }
        if js::starts_with(value, "json::") {
            if let Some(parsed) = parse_additional_json(&replace_prefix(value, "json::", budget)?, budget)? {
                set_object_value(body, key, parsed, budget)?;
            }
            continue;
        }
        let length = value.len_units();
        let quoted = |mark: u16| length >= 1 && value.units().next() == Some(mark) && value.units().last() == Some(mark);
        if quoted(34) || quoted(39) {
            let inner = value.slice(1, length.saturating_sub(1).max(1), budget)?;
            set_object_value(body, key, J::Str(if length == 1 { js::text("", budget)? } else { inner }), budget)?;
            continue;
        }
        if value.equals_ascii(b"true") || value.equals_ascii(b"false") {
            set_object_value(body, key, J::Bool(value.equals_ascii(b"true")), budget)?;
            continue;
        }
        if value.equals_ascii(b"null") { set_object_value(body, key, J::Null, budget)?; continue; }
        let number = risunest_ir::num::to_number(value, budget)?;
        set_object_value(body, key, if number.is_nan() { J::Str(value.copy(budget)?) } else { J::Num(number) }, budget)?;
    }
    Ok(())
}

/// Apply the enabled additionalParams array to an Ollama SDK body and its custom headers.
/// A preview keeps the user's stream field. The SDK call forces the selected delivery mode.
pub fn apply_ollama_parameters(
    body: &Value, authorization: Option<&str>, params: &Value, stream: Option<bool>, budget: &Budget,
) -> Result<(Vec<u8>, Vec<(String, String)>), BuildError> {
    if !matches!(body, Value::Object(_)) { return Err(Error::Type { operation: "ollama-request-body" }.into()); }
    let mut body = js::from_value(body, budget)?;
    let mut headers = js::new_object();
    if let Some(value) = authorization {
        js::set_str(&mut headers, "Authorization", js::str_value(value, budget)?, budget)?;
    }
    let pairs = crate::stored::pair_list(Some(params), budget)?;
    apply_additional_parameters(&mut body, &mut headers, &pairs, budget)?;
    if let Some(stream) = stream { js::set_str(&mut body, "stream", J::Bool(stream), budget)?; }
    let bytes = super::wire::stringify(&body, budget)?.expect("parameter edits preserve the Ollama request object");
    Ok((bytes, super::built::wire_headers(&headers, risunest_ir::provider::ResponseKind::NdJson)?))
}

/// `string.replace(prefix, '')` for a prefix known to start the string.
fn replace_prefix(value: &Text, prefix: &str, budget: &Budget) -> Result<Text, Error> {
    value.slice(prefix.encode_utf16().count(), value.len_units(), budget)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::wire;

    #[test]
    fn additional_parameters_write_array_entries() {
        let budget = js::tests::budget();
        let text = |s: &str| js::text(s, &budget).unwrap();
        let mut body = js::new_object();
        let params = [
            ("groups", r#"json::[{"labels":["first","old"]},[null]]"#),
            ("groups.0.labels.1", "new"),
            ("groups.0.labels.2", "last"),
            ("groups.1.0.active", "true"),
            ("groups.2.name", "added"),
            ("groups.2.0", "1"),
        ].map(|(key, value)| (text(key), text(value)));
        apply_additional_parameters(&mut body, &mut js::new_object(), &params, &budget).unwrap();
        let bytes = wire::stringify(&body, &budget).unwrap().unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(),
            r#"{"groups":[{"labels":["first","new","last"]},[{"active":true}],{"0":1,"name":"added"}]}"#,
            "additional parameter array body");
    }

    #[test]
    fn a_parameter_through_an_inherited_property_shows_only_its_place() {
        let budget = js::tests::budget();
        let build = |params: &[(&str, &str)]| {
            let params: Vec<_> = params.iter().map(|(key, value)| (js::text(key, &budget).unwrap(), js::text(value, &budget).unwrap())).collect();
            let mut body = js::new_object();
            apply_additional_parameters(&mut body, &mut js::new_object(), &params, &budget).unwrap();
            String::from_utf8(wire::stringify(&body, &budget).unwrap().unwrap()).unwrap()
        };
        let paths = [("__proto__.shared", "1"), ("constructor.first", "1"), ("constructor.second.third", "2"), ("model", "own")];
        assert_eq!(build(&paths), r#"{"model":"own"}"#);
        assert_eq!(build(&[&paths[..], &[("constructor", "set")]].concat()), r#"{"constructor":"set","model":"own"}"#);
    }

    #[test]
    fn a_parameter_a_list_cannot_hold_ends_the_build() {
        let budget = js::tests::budget();
        let text = |s: &str| js::text(s, &budget).unwrap();
        let set = |path: &str, value: &str| {
            let params = [(text("groups"), text("json::[true,{}]")), (text(path), text(value))];
            apply_additional_parameters(&mut js::new_object(), &mut js::new_object(), &params, &budget)
        };
        for (path, value) in [("groups.4294967294.name", "true"), ("groups.length", "4294967295")] {
            assert!(matches!(set(path, value), Err(BuildError::Budget(Error::Limit("json-values")))), "{path}");
        }
        assert!(matches!(set("groups.length", "1.5"), Err(BuildError::Thrown(_))));
    }

    #[test]
    fn additional_parameters_edit_array_members() {
        let b = js::tests::budget();
        let body = json::parse_json(r#"{"messages":[{"content":"first"}]}"#, &b).unwrap();
        let apply = |params: &str| {
            let params = json::parse_json(params, &b).unwrap();
            apply_ollama_parameters(&body, None, &params, None, &b)
        };
        let (bytes, _) = apply(r#"[["messages.1.role","user"],["messages.1.content","second"]]"#)
            .expect("append a parameter to a populated array");
        assert_eq!(bytes.as_slice(), br#"{"messages":[{"content":"first"},{"role":"user","content":"second"}]}"#);
        assert!(matches!(apply(r#"[["messages.0.content.key","value"]]"#), Err(BuildError::Thrown(_))));
        let path = "x.".repeat(b.limits().max_depth - 2);
        let result = apply(&format!(r#"[["messages.0.{path}name","value"]]"#));
        assert!(matches!(result, Err(BuildError::Budget(Error::Limit("json-depth")))));
    }
}
