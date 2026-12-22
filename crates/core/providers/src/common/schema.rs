//! `simplifySchema` (`src/ts/util.ts`) and `extractJSON` with `jsonOutputTrimmer` (`src/ts/process/templates/jsonSchema.ts`).

use super::js::{self, J};
use super::BuildError;
use risunest_ir::{json, Budget, Error, Text, Value};

fn lower_ascii_or_unicode(value: &Text, budget: &Budget) -> Result<Text, BuildError> {
    // `toLowerCase` on a type name: ASCII names are the supported case; other text declines.
    let Some(source) = value.as_unicode() else { return Err(BuildError::Unsupported("schema-type-case-mapping")) };
    if !source.is_ascii() { return Err(BuildError::Unsupported("schema-type-case-mapping")); }
    Ok(js::text(&source.to_ascii_lowercase(), budget)?)
}

fn copy_member(source: &J, name: &str, result: &mut J, budget: &Budget) -> Result<(), Error> {
    if let Some(value) = js::get(source, name) {
        if !matches!(value, J::Undefined | J::Null) { js::set_str(result, name, js::clone_j(value, budget)?, budget)?; }
    }
    Ok(())
}

fn length_positive(value: &J) -> Result<bool, BuildError> {
    match value {
        J::Arr(items) => Ok(!items.is_empty()),
        J::Str(text) => Ok(text.len_units() > 0),
        J::Undefined | J::Null => Ok(false),
        J::Obj(_) | J::Num(_) | J::Bool(_) => Ok(false),
    }
}

/// `simplifySchema(schema)`. A schema that is not an object comes back unchanged, as TS returns it.
pub(crate) fn simplify_schema(schema: &J, budget: &Budget) -> Result<J, BuildError> {
    budget.work(1)?;
    if !matches!(schema, J::Obj(_) | J::Arr(_)) { return Ok(js::clone_j(schema, budget)?); }
    let mut nullable = js::get(schema, "nullable").map(js::truthy).unwrap_or(false);
    let mut schema_type: Option<J> = match js::get(schema, "type") {
        Some(J::Arr(types)) => {
            if types.iter().any(|item| matches!(item, J::Str(text) if text.equals_ascii(b"null"))) { nullable = true; }
            types.iter().find(|item| !matches!(item, J::Str(text) if text.equals_ascii(b"null"))).map(|item| js::clone_j(item, budget)).transpose()?
        }
        Some(other) => Some(js::clone_j(other, budget)?),
        None => None,
    };
    if matches!(schema_type, Some(J::Undefined)) { schema_type = None; }
    let is = |expected: &str| matches!(&schema_type, Some(J::Str(text)) if text.equals_ascii(expected.as_bytes()));
    let mut result = js::new_object();
    if let Some(kind) = schema_type.as_ref().filter(|kind| js::truthy(kind)) {
        let J::Str(text) = kind else { return Err(BuildError::Unsupported("schema-type-not-text")) };
        js::set_str(&mut result, "type", J::Str(lower_ascii_or_unicode(text, budget)?), budget)?;
    }
    if is("object") {
        let mut properties = js::new_object();
        match js::get(schema, "properties") {
            Some(J::Obj(entries)) => for (key, value) in entries {
                js::set(&mut properties, key.copy(budget)?, simplify_schema(value, budget)?, budget)?;
            },
            Some(J::Undefined | J::Null) | None => {}
            Some(_) => return Err(BuildError::Unsupported("schema-properties-not-object")),
        }
        js::set_str(&mut result, "properties", properties, budget)?;
        if let Some(required) = js::get(schema, "required") {
            if js::truthy(required) && length_positive(required)? { js::set_str(&mut result, "required", js::clone_j(required, budget)?, budget)?; }
        }
    }
    if is("array") {
        let items = match js::get(schema, "items") { Some(items) => simplify_schema(items, budget)?, None => J::Undefined };
        js::set_str(&mut result, "items", items, budget)?;
    }
    if is("string") {
        if let Some(values) = js::get(schema, "enum") {
            if js::truthy(values) && length_positive(values)? { js::set_str(&mut result, "enum", js::clone_j(values, budget)?, budget)?; }
        }
        if let Some(format) = js::get(schema, "format") {
            if js::truthy(format) { js::set_str(&mut result, "format", js::clone_j(format, budget)?, budget)?; }
        }
    }
    if nullable { js::set_str(&mut result, "nullable", J::Bool(true), budget)?; }
    for name in ["maxLength", "minLength", "minProperties", "maxProperties"] { copy_member(schema, name, &mut result, budget)?; }
    if let Some(description) = js::get(schema, "description") {
        if js::truthy(description) { js::set_str(&mut result, "description", js::clone_j(description, budget)?, budget)?; }
    }
    if let Some(any_of) = js::get(schema, "anyOf") {
        if js::truthy(any_of) {
            match any_of {
                J::Arr(items) if !items.is_empty() => {
                    let mapped = items.iter().map(|item| simplify_schema(item, budget)).collect::<Result<Vec<_>, _>>()?;
                    js::set_str(&mut result, "anyOf", J::Arr(mapped), budget)?;
                }
                J::Arr(_) => {}
                _ => return Err(BuildError::Unsupported("schema-any-of-not-array")),
            }
        }
    }
    Ok(result)
}

/// `jsonOutputTrimmer(data)`.
pub(crate) fn json_output_trimmer(data: &Text, budget: &Budget) -> Result<Text, Error> {
    let all = js::units(data);
    let open = js::utf16("<Thoughts>");
    let close = js::utf16("</Thoughts>");
    let mut kept: Vec<u16> = Vec::with_capacity(all.len());
    let mut at = 0;
    while at < all.len() {
        if all[at..].starts_with(&open) {
            if let Some(end) = js::find_units(&all, &close, at + open.len() + 1) {
                at = end + close.len();
                continue;
            }
        }
        kept.push(all[at]);
        at += 1;
    }
    let mut value = js::from_units(&kept, budget)?.trim(budget)?;
    if js::starts_with(&value, "```json") && js::ends_with(&value, "```") {
        let length = value.len_units();
        let end = length.saturating_sub(3);
        value = if 7 >= end { js::text("", budget)? } else { value.slice(7, end, budget)? }.trim(budget)?;
    }
    value.trim(budget)
}

/// The owner has already evaluated the extraction key. Incomplete streamed JSON stays visible as text.
pub(crate) fn extract_json(data: &Text, format: &Text, budget: &Budget) -> Result<Text, BuildError> {
    Ok(extract_json_text(data, format, budget)?)
}

pub(crate) fn extract_json_text(data: &Text, format: &Text, budget: &Budget) -> Result<Text, Error> {
    let whitespace = |ch: char| ch <= '\u{ffff}' && risunest_ir::text::is_whitespace(ch as u16);
    let parsed = match data.as_unicode().map(|raw| raw.trim_matches(whitespace)) {
        // A streamed object cannot be complete until it closes. A trailing thoughts block may hide that close.
        Some(text) if !text.starts_with('{') || (!text.ends_with('}') && !text.ends_with("</Thoughts>")) => {
            return js::text(text, budget);
        }
        Some(text) if !text.contains("<Thoughts>") => json::parse(text, budget),
        _ => {
            let trimmed = data.trim(budget)?;
            if !js::starts_with(&trimmed, "{") { return Ok(trimmed); }
            json::parse_text(&json_output_trimmer(&trimmed, budget)?, budget)
        }
    };
    match parsed {
        Ok(parsed) => extract_member(parsed, format, budget),
        Err(Error::Syntax { .. }) => data.trim(budget),
        Err(other) => Err(other),
    }
}

// Keep the first scalar even if the path continues. For a nested object, follow the path to a text
// result instead of passing an object to the caller as the recursive TypeScript call can do.
pub(crate) fn extract_member(parsed: Value, format: &Text, budget: &Budget) -> Result<Text, Error> {
    let mut current = &parsed;
    for segment in js::units(format).split(|&unit| unit == u16::from(b'.')) {
        let key = js::from_units(segment, budget)?;
        let next = match current {
            Value::Object(entries) => entries.as_slice().iter().find(|(name, _)| name.equals(&key)).map(|(_, value)| value),
            Value::Array(items) => js::array_index(&key).and_then(|index| items.as_slice().get(index as usize)),
            _ => break,
        };
        let Some(next) = next else { return js::text("", budget) };
        current = next;
    }
    if matches!(current, Value::Undefined | Value::Null) { return js::text("", budget); }
    match current.to_text(budget) {
        Ok(text) => Ok(text),
        Err(Error::Type { .. }) => js::text("", budget),
        Err(other) => Err(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicBool, Arc};

    #[test]
    fn streamed_json_keeps_partial_text_within_budget() {
        let inputs = js::tests::budget();
        let limits = risunest_ir::Limits { max_work: 32 * 1024, ..*inputs.limits() };
        let budget = Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
        let key = js::text("answer", &inputs).unwrap();
        let mut answer = String::new();
        let read = |raw: &str| extract_json_text(&js::text(raw, &inputs).unwrap(), &key, &budget).unwrap();
        for _ in 0..64 {
            answer.push_str("word");
            let partial = format!(r#"{{"answer":"{answer}"#);
            assert_eq!(read(&format!("  {partial}\n")).as_unicode(), Some(partial.as_str()));
        }
        let complete = format!(r#"{{"answer":"{answer}"}}"#);
        assert_eq!(read(&complete).as_unicode(), Some(answer.as_str()));
        assert_eq!(read(r#"{"answer":"done"} <Thoughts>note</Thoughts>"#).as_unicode(), Some("done"));
    }
}
