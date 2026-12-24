//! Reads of stored settings values for the projector, including values whose type is not the one TypeScript writes.
//! Every conversion of a malformed stored value lives here.
//!
//! - Text: a number or a boolean reads as its JavaScript string, an array or an object as empty text.
//! - Numbers: text and booleans read through `ToNumber`; an array or an object reads as absent, so the caller applies
//!   the field default.
//! - Booleans: JavaScript truthiness.
//!
//! Null and absent values read as `None` everywhere; the caller keeps the default TypeScript applies at that read.

use crate::catalog::Source;
use crate::common::settings::{ParameterValues, SamplingSettings};
use crate::common::BuildError;
use risunest_ir::provider::{LlmFormat, ModelDescriptor};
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

fn text_or_empty(value: Option<&Value>, budget: &Budget) -> Result<Text, Error> {
    match text(value, budget)? { Some(text) => Ok(text), None => Text::from_str("", budget) }
}

/// `db.additionalParams`: the `[key, value]` entries, each read as text; an entry that is not an array is skipped.
pub(crate) fn pair_list(value: Option<&Value>, budget: &Budget) -> Result<Vec<(Text, Text)>, Error> {
    let mut output = Vec::new();
    for item in items(value) {
        let Some(pair) = item.array() else { continue };
        output.push((text_or_empty(pair.first(), budget)?, text_or_empty(pair.get(1), budget)?));
    }
    Ok(output)
}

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

/// `targ.key` and `targ.customURL` of a custom model.
pub(crate) struct CustomTarget { pub(crate) key: Text, pub(crate) url: Option<Text> }

pub(crate) struct Reader<'a> {
    pub(crate) source: &'a dyn Source,
    pub(crate) budget: &'a Budget,
}

impl Reader<'_> {
    pub(crate) fn target(&self, id: &Text) -> Result<crate::common::owner::Target, Error> {
        use crate::common::owner::Target;
        if id.equals_ascii(b"reverse_proxy") {
            return Ok(Target { key: Some(self.text("proxyKey")?), custom_url: Some(self.text("forceReplaceUrl")?),
                internal_id: Some(self.text("customProxyRequestModel")?) });
        }
        if crate::common::js::starts_with(id, "xcustom:::") {
            // A configured custom endpoint receives only its own credential, including an empty one. A deleted model has none.
            let record = crate::catalog::custom_model(id, self.source);
            let custom_url = text(named(record, "url"), self.budget)?;
            let key = Some(text(named(record, "key"), self.budget)?.unwrap_or(Text::from_str("", self.budget)?));
            return Ok(Target { key, custom_url, internal_id: None });
        }
        Ok(Target::default())
    }

    /// The format of the Custom API setting.
    pub(crate) fn custom_api_format(&self) -> Result<LlmFormat, BuildError> {
        crate::catalog::format_of(self.number("customAPIFormat", f64::NAN)?).ok_or(BuildError::Unsupported("format"))
    }

    /// The descriptor of a stock or custom model of one of `formats`, with what `requestChatDataMain` hands the request of a
    /// custom one. A custom model brings its own key and never reads a provider's.
    pub(crate) fn text_model(&self, id: &Text, formats: &[LlmFormat]) -> Result<(ModelDescriptor, Option<CustomTarget>), BuildError> {
        let descriptor = crate::catalog::describe(id, self.source, self.budget)?;
        crate::catalog::require(descriptor.format, formats)?;
        let target = self.target(id)?;
        Ok((descriptor, target.key.map(|key| CustomTarget { key, url: target.custom_url })))
    }

    pub(crate) fn additional_parameters(&self, id: &Text) -> Result<Vec<(Text, Text)>, Error> {
        let params = text(named(crate::catalog::custom_model(id, self.source), "params"), self.budget)?;
        crate::common::params::additional_parameters(id, &self.pair_list("additionalParams")?,
            self.flag("applyAdditionalParamsToAll"), params.as_ref(), self.budget)
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Value> { self.source.get(name) }

    pub(crate) fn text(&self, name: &str) -> Result<Text, Error> {
        text_or_empty(self.get(name), self.budget)
    }

    pub(crate) fn optional_text(&self, name: &str) -> Result<Option<Text>, Error> { text(self.get(name), self.budget) }

    pub(crate) fn flag(&self, name: &str) -> bool { truthy(self.get(name)) }

    /// A number field. An array or an object takes the field default; `fallback` is what TS reads for a field that is
    /// absent and has no default.
    pub(crate) fn number(&self, name: &str, fallback: f64) -> Result<f64, Error> {
        if let Some(number) = number(self.get(name), self.budget)? { return Ok(number); }
        if !matches!(self.get(name), Some(Value::Array(_) | Value::Object(_))) { return Ok(fallback); }
        Ok(number(self.source.default(name), self.budget)?.unwrap_or(fallback))
    }

    /// The entries of a stored object, each value read as text.
    pub(crate) fn text_entries(&self, name: &str) -> Result<Vec<(Text, Text)>, Error> {
        entries(self.get(name)).iter().map(|(key, value)| Ok((key.copy(self.budget)?, text_or_empty(Some(value), self.budget)?))).collect()
    }

    pub(crate) fn pair_list(&self, name: &str) -> Result<Vec<(Text, Text)>, Error> {
        pair_list(self.get(name), self.budget)
    }

    pub(crate) fn text_list(&self, value: Option<&Value>) -> Result<Vec<Text>, Error> {
        items(value).iter().filter_map(|item| text(Some(item), self.budget).transpose()).collect()
    }

    pub(crate) fn role(&self, name: &str) -> Result<Option<risunest_ir::chat::Role>, Error> {
        use risunest_ir::chat::Role;
        let Some(text) = self.optional_text(name)? else { return Ok(None) };
        Ok([("system", Role::System), ("user", Role::User), ("assistant", Role::Assistant), ("function", Role::Function)]
            .into_iter().find(|(name, _)| text.equals_ascii(name.as_bytes())).map(|(_, role)| role))
    }

    pub(crate) fn sampling_settings(&self) -> Result<SamplingSettings, Error> {
        let budget = self.budget;
        let base = parameter_values(&|index| {
            let (name, _, scaled, word) = SAMPLING[index];
            Ok(encode(sample(self.get(name), self.source.default(name), budget)?, scaled, word, false))
        })?;
        let table = self.get("seperateParameters");
        let defaults = self.source.default("seperateParameters");
        Ok(SamplingSettings {
            base,
            separate_enabled: self.flag("seperateParametersEnabled"),
            separate_by_model: self.flag("seperateParametersByModel"),
            by_mode: separate_sets(table, defaults, false, budget)?,
            overrides: separate_sets(named(table, "overrides"), named(defaults, "overrides"), true, budget)?,
        })
    }
}

/// `(database name, separate-set name, divided by 100, a word)` for each `ParameterValues` field, in field order.
const SAMPLING: [(&str, &str, bool, bool); 11] = [
    ("temperature", "temperature", true, false), ("top_k", "top_k", false, false),
    ("repetition_penalty", "repetition_penalty", false, false), ("min_p", "min_p", false, false), ("top_a", "top_a", false, false),
    ("top_p", "top_p", false, false), ("frequencyPenalty", "frequency_penalty", true, false),
    ("PresensePenalty", "presence_penalty", true, false), ("thinkingTokens", "thinking_tokens", false, false),
    ("reasoningEffort", "reasoning_effort", false, true), ("verbosity", "verbosity", false, true),
];

/// The value [`crate::common::params::apply_parameters`] reads for a sample. On the database path an absent value is left out of the
/// body (`-1000`), and an absent scaled one is `undefined / 100`, sent as `null` (`NaN`); a separate set skips both.
/// `null / 100` is `0`; an unscaled `null` is sent as `null` (`NaN`), and a separate set skips it.
fn encode(sample: Sample, scaled: bool, word: bool, separate: bool) -> f64 {
    match sample {
        Sample::Number(number) => number,
        _ if word => f64::NAN,
        Sample::Absent => if separate || scaled { f64::NAN } else { -1000.0 },
        Sample::Null => if scaled { 0.0 } else { f64::NAN },
    }
}

fn parameter_values(read: &dyn Fn(usize) -> Result<f64, Error>) -> Result<ParameterValues, Error> {
    Ok(ParameterValues {
        temperature: read(0)?, top_k: read(1)?, repetition_penalty: read(2)?, min_p: read(3)?, top_a: read(4)?, top_p: read(5)?,
        frequency_penalty: read(6)?, presence_penalty: read(7)?, thinking_tokens: read(8)?, reasoning_effort: read(9)?, verbosity: read(10)?,
    })
}

fn field<'a>(value: Option<&'a Value>, key: &Text) -> Option<&'a Value> {
    entries(value).iter().find(|(name, _)| name.equals(key)).map(|(_, value)| value)
}

pub(crate) fn named<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    entries(value).iter().find(|(name, _)| name.equals_ascii(key.as_bytes())).map(|(_, value)| value)
}

/// The separate-parameter sets of a stored table. A set that is `null` is left out, so choosing it throws as
/// `sepParams.temperature` does; `skip_falsy` leaves out every falsy set, as the `!sepParams` check of the overrides
/// does. A set that is not an object reads every field as absent.
fn separate_sets(table: Option<&Value>, defaults: Option<&Value>, skip_falsy: bool, budget: &Budget) -> Result<Vec<(Text, ParameterValues)>, Error> {
    let mut output = Vec::new();
    for (key, set) in entries(table) {
        if matches!(set, Value::Undefined | Value::Null) || (skip_falsy && !set.truthy()) { continue; }
        let default_set = field(defaults, key);
        let values = parameter_values(&|index| {
            let (_, name, scaled, word) = SAMPLING[index];
            Ok(encode(sample(named(Some(set), name), named(default_set, name), budget)?, scaled, word, true))
        })?;
        output.push((key.copy(budget)?, values));
    }
    Ok(output)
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
