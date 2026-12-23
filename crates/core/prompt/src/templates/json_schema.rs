//! Structured output templates from src/ts/process/templates/jsonSchema.ts.

use risunest_ir::stage::StageError;
use risunest_ir::text::is_whitespace;
use risunest_ir::{parse_json_text, Budget, Error, OwnedVec, Text, Value};

pub fn is_interface(input: &Text) -> bool {
    ["interface ", "export interface "].iter()
        .any(|prefix| input.units().take(prefix.len()).eq(prefix.encode_utf16()))
}

/// Only interface declarations pass through the caller's CBS context.
pub fn convert_interface_to_schema(
    input: &Text, budget: &Budget, render: impl FnOnce(&Text) -> Result<Text, StageError>,
) -> Result<Value, StageError> {
    budget.check()?;
    if !is_interface(input) {
        return parse_json_text(input, budget).map_err(|error| match error {
            Error::Syntax { byte } => StageError::Invalid(format!("Invalid JSON schema at byte {byte}").into()),
            other => other.into(),
        });
    }

    let rendered = render(input)?;
    budget.work(rendered.len_units())?;
    let _buffer = budget.reserve_owned(rendered.len_units() * 2)?;
    let units: Vec<_> = rendered.units().collect();
    let mut properties = Value::Object(OwnedVec::new(budget)?);
    let mut required = OwnedVec::new(budget)?;
    for (index, line) in units.split(|&u| u == b'\n' as u16).enumerate().skip(1) {
        let line = trim(line);
        if line.is_empty() || ascii(line, "{") || ascii(line, "}") { continue; }
        let invalid = |reason: &str| StageError::Invalid(format!("Schema line {}: {reason}", index + 1).into());
        let Some(colon) = line.iter().position(|&u| u == b':' as u16) else {
            return Err(invalid("expected property: type"));
        };
        if line[..colon].windows(2).any(|pair| ascii(pair, "//")) {
            return Err(invalid("expected property: type"));
        }
        let name = without_spaces(&line[..colon], budget)?;
        let property = property_schema(&line[colon + 1..], budget, invalid)?;
        required.push(Value::Text(name.copy(budget)?))?;
        properties.define(name, property, budget)?;
    }

    let mut schema = Value::Object(OwnedVec::new(budget)?);
    schema.define(Text::from_str("$schema", budget)?, Value::Text(Text::from_str("https://json-schema.org/draft/2020-12/schema", budget)?), budget)?;
    schema.define(Text::from_str("type", budget)?, Value::Text(Text::from_str("object", budget)?), budget)?;
    schema.define(Text::from_str("additionalProperties", budget)?, Value::Bool(false), budget)?;
    schema.define(Text::from_str("properties", budget)?, properties, budget)?;
    schema.define(Text::from_str("required", budget)?, Value::Array(required), budget)?;
    Ok(schema)
}

fn trim(mut units: &[u16]) -> &[u16] {
    while units.first().is_some_and(|&u| is_whitespace(u)) { units = &units[1..]; }
    while units.last().is_some_and(|&u| is_whitespace(u)) { units = &units[..units.len() - 1]; }
    units
}

fn ascii(units: &[u16], value: &str) -> bool { units.iter().copied().eq(value.encode_utf16()) }

fn without_spaces(units: &[u16], budget: &Budget) -> Result<Text, StageError> {
    let mut clean = OwnedVec::new(budget)?;
    for &unit in units {
        if unit != b' ' as u16 { clean.push(unit)?; }
    }
    Ok(Text::from_units(clean.as_slice(), budget)?)
}

fn typed(kind: &str, budget: &Budget) -> Result<Value, StageError> {
    let mut object = Value::Object(OwnedVec::new(budget)?);
    object.define(Text::from_str("type", budget)?, Value::Text(Text::from_str(kind, budget)?), budget)?;
    Ok(object)
}

fn property_schema(
    line: &[u16], budget: &Budget, invalid: impl Fn(&str) -> StageError,
) -> Result<Value, StageError> {
    // Keep delimiters and comment markers inside quoted literals intact.
    let mut rest = line;
    let mut values = OwnedVec::new(budget)?;
    loop {
        while rest.first() == Some(&(b' ' as u16)) { rest = &rest[1..]; }
        let Some(&quote) = rest.first().filter(|&&u| u == b'"' as u16 || u == b'\'' as u16) else {
            if values.as_slice().is_empty() { break; }
            return Err(invalid("expected a quoted alternative"));
        };
        let end = (1..rest.len()).find(|&i| rest[i] == quote && rest[i - 1] != b'\\' as u16)
            .ok_or_else(|| invalid("unterminated string literal"))?;
        if end == 1 { return Err(invalid("empty string literal")); }
        let mut quoted = OwnedVec::new(budget)?;
        quoted.push(b'"' as u16)?;
        quoted.extend(&rest[1..end])?;
        quoted.push(b'"' as u16)?;
        let value = parse_json_text(&Text::from_units(quoted.as_slice(), budget)?, budget).map_err(|error| match error {
            Error::Syntax { .. } => invalid("invalid string literal"),
            other => other.into(),
        })?;
        values.push(value)?;
        rest = &rest[end + 1..];
        while rest.first() == Some(&(b' ' as u16)) { rest = &rest[1..]; }
        if rest.first() != Some(&(b'|' as u16)) { break; }
        rest = &rest[1..];
    }
    let comment = rest.windows(2).position(|pair| ascii(pair, "//")).unwrap_or(rest.len());
    let mut suffix = &rest[..comment];
    while suffix.last().is_some_and(|&u| is_whitespace(u)) { suffix = &suffix[..suffix.len() - 1]; }
    if suffix.last().is_some_and(|&u| u == b',' as u16 || u == b';' as u16) {
        suffix = &suffix[..suffix.len() - 1];
    }
    let kind = without_spaces(suffix, budget)?;
    if !values.as_slice().is_empty() {
        if kind.len_units() != 0 { return Err(invalid("unexpected text after string literal")); }
        let mut property = typed("string", budget)?;
        if let [value] = values.as_mut_slice() {
            property.define(Text::from_str("const", budget)?, std::mem::replace(value, Value::Undefined), budget)?;
        } else {
            property.define(Text::from_str("enum", budget)?, Value::Array(values), budget)?;
        }
        return Ok(property);
    }

    for primitive in ["string", "number", "boolean"] {
        if kind.equals_ascii(primitive.as_bytes()) { return typed(primitive, budget); }
        let shorthand = format!("{primitive}[]");
        if kind.equals_ascii(format!("Array<{primitive}>").as_bytes()) ||
            (kind.equals_ascii(shorthand.as_bytes()) && suffix.windows(shorthand.len()).any(|s| ascii(s, &shorthand))) {
            let mut property = typed("array", budget)?;
            property.define(Text::from_str("items", budget)?, typed(primitive, budget)?, budget)?;
            return Ok(property);
        }
    }
    Err(invalid("unsupported property type"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::{json::stringify, Limits};
    use std::sync::{atomic::AtomicBool, Arc};

    #[test]
    fn schema_conversion() {
        let limits = Limits { max_owned_bytes: 1024 * 1024, max_json_bytes: 128 * 1024, max_text_units: 64 * 1024,
            max_values: 4096, max_depth: 64, max_work: 2 * 1024 * 1024 };
        let budget = &Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
        let text = |s: &str| Text::from_str(s, budget).unwrap();
        let json = |value: Value| stringify(&value, budget).unwrap().unwrap();
        let raw = text(r#"{"title":"{{user}}"}"#);
        assert!(json(convert_interface_to_schema(&raw, budget, |_| panic!("unexpected CBS")).unwrap()).equals(&raw));

        let input = text("export interface Result {\nanswer: {{type}}\n}");
        let schema = convert_interface_to_schema(&input, budget, |_| Ok(text(r#"export interface Result
{
    answer: boolean;
    score: number[], // range
    names: Array<string>
    mode: 'a // b' | "c:|\"d"
    label: "hello world"
}"#))).unwrap();
        assert_eq!(json(schema).as_unicode().unwrap(), concat!(
            r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","additionalProperties":false,"properties":{"#,
            r#""answer":{"type":"boolean"},"score":{"type":"array","items":{"type":"number"}},"names":{"type":"array","items":{"type":"string"}},"#,
            r#""mode":{"type":"string","enum":["a // b","c:|\"d"]},"label":{"type":"string","const":"hello world"}},"#,
            r#""required":["answer","score","names","mode","label"]}"#,
        ));

        for source in ["interface X {\nbad\n}", "interface X {\n// note: string\n}", "interface X {\nx: object\n}", "interface X {\nx: 'a' |\n}"] {
            let error = convert_interface_to_schema(&text(source), budget, |s| Ok(s.copy(budget)?)).unwrap_err();
            assert!(matches!(error, StageError::Invalid(reason) if reason.contains("line 2")));
        }
        for source in [" interface X {}", "interfaceX", "export interfaceX", "{bad}"] {
            assert!(matches!(convert_interface_to_schema(&text(source), budget, |_| panic!("unexpected CBS")),
                Err(StageError::Invalid(reason)) if reason.contains("JSON schema")));
        }
    }
}
