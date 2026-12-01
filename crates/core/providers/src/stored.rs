//! Reads of stored settings values for the projector, including values whose type is not the one TypeScript writes.
//! Every conversion of a malformed stored value lives here.
//!
//! - Text: a number or a boolean reads as its JavaScript string, an array or an object as empty text.
//! - Numbers: text and booleans read through `ToNumber`; an array or an object reads as absent, so the caller applies
//!   the field default.
//! - Booleans: JavaScript truthiness.
//!
//! Null and absent values read as `None` everywhere; the caller keeps the default TypeScript applies at that read.

use risunest_ir::{num, Budget, Error, OwnedVec, Text, Value};

pub(crate) fn text(value: Option<&Value>, budget: &Budget) -> Result<Option<Text>, Error> {
    Ok(match value {
        None | Some(Value::Undefined | Value::Null) => None,
        Some(Value::Text(text)) => Some(text.copy(budget)?),
        Some(Value::Array(_) | Value::Object(_)) => Some(Text::from_str("", budget)?),
        Some(other) => Some(other.to_text(budget)?),
    })
}

pub(crate) fn number(value: Option<&Value>, budget: &Budget) -> Result<Option<f64>, Error> {
    Ok(match value {
        Some(Value::Number(number)) => Some(*number),
        Some(Value::Bool(flag)) => Some(if *flag { 1.0 } else { 0.0 }),
        Some(Value::Text(text)) => Some(num::to_number(text, budget)?),
        _ => None,
    })
}

pub(crate) fn truthy(value: Option<&Value>) -> bool { value.is_some_and(Value::truthy) }

/// A sampling value: absent, null, or a finite number. A value that is not a finite number after [`number`] takes the
/// field default, and reads as absent when the field has none.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Sample { Absent, Null, Number(f64) }

pub(crate) fn sample(value: Option<&Value>, default: Option<&Value>, budget: &Budget) -> Result<Sample, Error> {
    let fallback = || match default { Some(Value::Number(number)) if number.is_finite() => Sample::Number(*number), _ => Sample::Absent };
    Ok(match value {
        None | Some(Value::Undefined) => Sample::Absent,
        Some(Value::Null) => Sample::Null,
        other => match number(other, budget)? {
            Some(number) if number.is_finite() => Sample::Number(number),
            _ => fallback(),
        },
    })
}

/// The `(key, value)` entries of a stored object; any other value has none.
pub(crate) fn entries(value: Option<&Value>) -> &[(Text, Value)] { value.and_then(Value::object).unwrap_or(&[]) }

/// The items of a stored array; any other value has none.
pub(crate) fn items(value: Option<&Value>) -> &[Value] { value.and_then(Value::array).unwrap_or(&[]) }

/// A deep copy of a stored value.
pub(crate) fn copy(value: &Value, depth: usize, budget: &Budget) -> Result<Value, Error> {
    budget.work(1)?;
    if depth > budget.limits().max_depth { return Err(Error::Limit("json-depth")); }
    Ok(match value {
        Value::Undefined => Value::Undefined,
        Value::Null => Value::Null,
        Value::Bool(flag) => Value::Bool(*flag),
        Value::Number(number) => Value::Number(*number),
        Value::Text(text) => Value::Text(text.copy(budget)?),
        Value::Array(items) => {
            let mut output = OwnedVec::new(budget)?;
            for item in items.as_slice() { output.push(copy(item, depth + 1, budget)?)?; }
            Value::Array(output)
        }
        Value::Object(entries) => {
            let mut output = OwnedVec::new(budget)?;
            for (key, item) in entries.as_slice() { output.push((key.copy(budget)?, copy(item, depth + 1, budget)?))?; }
            Value::Object(output)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::js::tests::budget;

    fn t(value: &str, b: &Budget) -> Value { Value::Text(Text::from_str(value, b).unwrap()) }
    fn read(value: &Value, b: &Budget) -> Option<String> { text(Some(value), b).unwrap().map(|text| String::from_utf16_lossy(&text.units().collect::<Vec<_>>())) }

    #[test]
    fn text_reads_primitives_as_their_javascript_string_and_containers_as_empty() {
        let b = budget();
        assert_eq!(read(&Value::Number(1.5), &b).as_deref(), Some("1.5"));
        assert_eq!(read(&Value::Number(1e21), &b).as_deref(), Some("1e+21"));
        assert_eq!(read(&Value::Bool(false), &b).as_deref(), Some("false"));
        assert_eq!(read(&Value::Array(risunest_ir::OwnedVec::new(&b).unwrap()), &b).as_deref(), Some(""));
        assert_eq!(read(&Value::Object(risunest_ir::OwnedVec::new(&b).unwrap()), &b).as_deref(), Some(""));
        assert_eq!(read(&Value::Null, &b), None);
        assert_eq!(text(None, &b).unwrap().map(|_| ()), None);
    }

    #[test]
    fn samples_fall_back_to_the_field_default_when_not_finite() {
        let b = budget();
        let default = Value::Number(80.0);
        assert_eq!(sample(Some(&t(" 40 ", &b)), Some(&default), &b).unwrap(), Sample::Number(40.0));
        assert_eq!(sample(Some(&Value::Bool(true)), Some(&default), &b).unwrap(), Sample::Number(1.0));
        assert_eq!(sample(Some(&t("warm", &b)), Some(&default), &b).unwrap(), Sample::Number(80.0));
        assert_eq!(sample(Some(&Value::Number(f64::INFINITY)), Some(&default), &b).unwrap(), Sample::Number(80.0));
        assert_eq!(sample(Some(&Value::Object(risunest_ir::OwnedVec::new(&b).unwrap())), Some(&default), &b).unwrap(), Sample::Number(80.0));
        assert_eq!(sample(Some(&t("warm", &b)), None, &b).unwrap(), Sample::Absent);
        assert_eq!(sample(Some(&Value::Null), Some(&default), &b).unwrap(), Sample::Null);
        assert_eq!(sample(None, Some(&default), &b).unwrap(), Sample::Absent);
    }
}
