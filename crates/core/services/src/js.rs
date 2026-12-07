//! The JavaScript string and value operations the services rely on, over UTF-16 code units, and the errors their
//! TypeScript code throws. A thrown error is carried as `String(error)`, such as `TypeError: fetch failed`. Where the
//! engine writes the message, its name is the engine's and its text is a native diagnostic: the property read errors
//! happen to read as V8's, and JavaScript engines word them differently among themselves.

use crate::exchange::ServiceError;
use risunest_ir::budget::Charge;
use risunest_ir::{json, text, Budget, Error, Text, Value};

pub(crate) type Units = Vec<u16>;

/// How a JavaScript step ends when it does not return.
#[derive(Debug)]
pub(crate) enum Fault {
    /// A JavaScript exception, as `String(error)`.
    Thrown(Units),
    Stop(ServiceError),
}

impl From<Error> for Fault {
    fn from(value: Error) -> Self { Self::Stop(value.into()) }
}

impl From<ServiceError> for Fault {
    fn from(value: ServiceError) -> Self { Self::Stop(value) }
}

pub(crate) fn utf16(value: &str) -> Units { value.encode_utf16().collect() }

pub(crate) fn units(value: &Text) -> Units { value.units().collect() }

pub(crate) fn text(units: &[u16], budget: &Budget) -> Result<Text, Error> { Text::from_units(units, budget) }

pub(crate) fn lossy(units: &[u16]) -> String { String::from_utf16_lossy(units) }

pub(crate) fn thrown(message: &str) -> Fault { Fault::Thrown(utf16(message)) }

pub(crate) fn starts_with(value: &[u16], prefix: &str) -> bool {
    let mut units = value.iter();
    prefix.encode_utf16().all(|unit| units.next() == Some(&unit))
}

/// `String.prototype.trim`.
pub(crate) fn trim(value: &[u16]) -> &[u16] {
    let start = value.iter().position(|&unit| !text::is_whitespace(unit)).unwrap_or(value.len());
    let end = value.iter().rposition(|&unit| !text::is_whitespace(unit)).map_or(start, |index| index + 1);
    &value[start..end]
}

/// Code points with each isolated surrogate kept as itself.
fn code_points(value: &[u16]) -> impl Iterator<Item = Result<char, u16>> + '_ {
    char::decode_utf16(value.iter().copied()).map(|item| item.map_err(|error| error.unpaired_surrogate()))
}

/// `encodeURIComponent`, which throws `URIError: URI malformed` on an isolated surrogate.
pub(crate) fn encode_uri_component(value: &[u16]) -> Result<String, Fault> {
    let mut output = String::with_capacity(value.len());
    let mut buffer = [0u8; 4];
    for item in code_points(value) {
        let character = item.map_err(|_| thrown("URIError: URI malformed"))?;
        if character.is_ascii_alphanumeric() || "-_.!~*'()".contains(character) {
            output.push(character);
        } else {
            for byte in character.encode_utf8(&mut buffer).bytes() { output.push_str(&format!("%{byte:02X}")); }
        }
    }
    Ok(output)
}

/// `String.prototype.toUpperCase`: the full Unicode mapping without a locale.
pub(crate) fn to_upper_case(value: &[u16]) -> Units {
    let mut output = Vec::with_capacity(value.len());
    let mut buffer = [0u16; 2];
    for item in code_points(value) {
        match item {
            Ok(character) => for upper in character.to_uppercase() { output.extend_from_slice(upper.encode_utf16(&mut buffer)); },
            Err(unit) => output.push(unit),
        }
    }
    output
}

/// Appends `JSON.stringify(value)` of a string.
pub(crate) fn json_string(value: &[u16], output: &mut Units, budget: &Budget) -> Result<(), Error> {
    let quoted = json::stringify(&Value::Text(Text::from_units(value, budget)?), budget)?.ok_or(Error::Limit("json-string"))?;
    budget.work(quoted.len_units())?;
    output.extend(quoted.units());
    Ok(())
}

/// Owned-byte charges for the UTF-16 copies a machine keeps, released when the machine is dropped.
#[derive(Default)]
pub(crate) struct Held(Vec<Charge>);

impl Held {
    /// A kept copy of `units`.
    pub(crate) fn copy(&mut self, units: &[u16], budget: &Budget) -> Result<Units, Error> {
        self.charge(units.len(), budget)?;
        Ok(units.to_vec())
    }

    /// A kept copy of the code units of `text`.
    pub(crate) fn text(&mut self, text: &Text, budget: &Budget) -> Result<Units, Error> {
        self.charge(text.len_units(), budget)?;
        Ok(units(text))
    }

    /// Charges `units` code units the machine keeps.
    pub(crate) fn charge(&mut self, units: usize, budget: &Budget) -> Result<(), Error> {
        budget.work(units + 1)?;
        self.0.push(budget.reserve_owned(units.saturating_mul(2))?);
        Ok(())
    }
}

/// A value a JavaScript expression reads from parsed JSON.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Js<'a> {
    Undefined,
    Value(&'a Value),
    Number(f64),
    /// A one-unit string, such as `'abc'[0]`.
    Unit(u16),
}

impl Js<'_> {
    pub(crate) fn truthy(self) -> bool {
        match self {
            Js::Undefined => false,
            Js::Value(value) => value.truthy(),
            Js::Number(number) => number != 0.0 && !number.is_nan(),
            Js::Unit(_) => true,
        }
    }

    /// The string, when the value is one.
    pub(crate) fn string(self) -> Option<Units> {
        match self {
            Js::Value(Value::Text(text)) => Some(units(text)),
            Js::Unit(unit) => Some(vec![unit]),
            _ => None,
        }
    }
}

fn index_key(key: &str) -> Option<usize> {
    if key == "0" { return Some(0); }
    if key.starts_with('0') || key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_digit()) { return None; }
    key.parse().ok()
}

/// `base[key]` for an ASCII key; a read on `null` or `undefined` throws V8's `TypeError`.
pub(crate) fn read<'a>(base: Js<'a>, key: &str, budget: &Budget) -> Result<Js<'a>, Fault> {
    let missing = |what: &str| thrown(&format!("TypeError: Cannot read properties of {what} (reading '{key}')"));
    Ok(match base {
        Js::Undefined | Js::Value(Value::Undefined) => return Err(missing("undefined")),
        Js::Value(Value::Null) => return Err(missing("null")),
        Js::Value(Value::Text(text)) => {
            if key == "length" { return Ok(Js::Number(text.len_units() as f64)); }
            match index_key(key) { Some(index) => text.units().nth(index).map_or(Js::Undefined, Js::Unit), None => Js::Undefined }
        }
        Js::Unit(unit) => match (key, index_key(key)) {
            ("length", _) => Js::Number(1.0),
            (_, Some(0)) => Js::Unit(unit),
            _ => Js::Undefined,
        },
        Js::Value(Value::Array(items)) => {
            let items = items.as_slice();
            if key == "length" { return Ok(Js::Number(items.len() as f64)); }
            index_key(key).and_then(|index| items.get(index)).map_or(Js::Undefined, Js::Value)
        }
        Js::Value(object @ Value::Object(_)) => object.get(key.as_bytes(), budget)?.map_or(Js::Undefined, Js::Value),
        Js::Value(Value::Number(_) | Value::Bool(_)) | Js::Number(_) => Js::Undefined,
    })
}

/// `String(value)`, which also gives `'' + value` for the values JSON can hold.
pub(crate) fn to_string(value: Js<'_>, budget: &Budget) -> Result<Units, Fault> {
    Ok(match value {
        Js::Undefined => utf16("undefined"),
        Js::Unit(unit) => vec![unit],
        Js::Number(number) => units(&Value::Number(number).to_text(budget)?),
        Js::Value(value) => match value.to_text(budget) {
            Ok(text) => units(&text),
            Err(Error::Type { .. }) => return Err(thrown("TypeError: Cannot convert object to primitive value")),
            Err(other) => return Err(other.into()),
        },
    })
}

/// The body as `Response.text()` and `TextDecoder.decode` read it: UTF-8 with a leading byte order mark removed and
/// invalid sequences replaced.
pub(crate) fn response_text(body: &[u8], budget: &Budget) -> Result<String, Error> {
    budget.work(body.len() + 1)?;
    Ok(String::from_utf8_lossy(body.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(body)).into_owned())
}

/// `await response.json()`. A body that is not JSON throws a `SyntaxError` naming where parsing stopped; engines word
/// it differently, and this follows none of them.
pub(crate) fn response_json(body: &[u8], budget: &Budget) -> Result<Value, Fault> {
    let source = response_text(body, budget)?;
    match json::parse_json(&source, budget) {
        Ok(value) => Ok(value),
        Err(Error::Syntax { byte }) => {
            let rest = source.get(byte..).unwrap_or("");
            let message = if rest.bytes().all(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r')) {
                "SyntaxError: Unexpected end of JSON input".to_owned()
            } else {
                let position = source.get(..byte).map_or(0, |before| before.encode_utf16().count());
                format!("SyntaxError: Invalid JSON at position {position}")
            };
            Err(Fault::Thrown(utf16(&message)))
        }
        Err(other) => Err(other.into()),
    }
}

/// `JSON.stringify(value, null, 2)`: every key and leaf is [`json::stringify`]'s text, each member starts on a new line
/// indented by two spaces per level, a key is followed by `": "`, and an empty array or an object without members
/// stays `[]` or `{}`. `None` where JS returns `undefined`.
pub(crate) fn stringify_indented(value: &Value, budget: &Budget) -> Result<Option<Text>, Error> {
    if matches!(value, Value::Undefined) { budget.work(1)?; return Ok(None); }
    let mut writer = Indented { out: Text::from_str("", budget)?, lines: Vec::new(), budget };
    writer.value(value, 0)?;
    Ok(Some(writer.out))
}

struct Indented<'a> { out: Text, lines: Vec<Text>, budget: &'a Budget }

impl Indented<'_> {
    fn ascii(&mut self, value: &str) -> Result<(), Error> { self.out.append(&Text::from_str(value, self.budget)?) }

    // A new line and the indent of `depth`, built once per depth.
    fn line(&mut self, depth: usize) -> Result<(), Error> {
        while self.lines.len() <= depth {
            let line = format!("\n{}", "  ".repeat(self.lines.len()));
            self.lines.push(Text::from_str(&line, self.budget)?);
        }
        self.out.append(&self.lines[depth])
    }

    fn leaf(&mut self, value: &Value) -> Result<(), Error> {
        let text = json::stringify(value, self.budget)?.ok_or(Error::Invariant("json-leaf"))?;
        self.out.append(&text)
    }

    fn value(&mut self, value: &Value, depth: usize) -> Result<(), Error> {
        self.budget.work(1)?;
        if depth > self.budget.limits().max_depth { return Err(Error::Limit("json-depth")); }
        match value {
            Value::Array(values) if values.as_slice().is_empty() => self.ascii("[]"),
            Value::Array(values) => {
                self.ascii("[")?;
                for (index, value) in values.as_slice().iter().enumerate() {
                    if index != 0 { self.ascii(",")?; }
                    self.line(depth + 1)?;
                    // An undefined element is written as null.
                    if matches!(value, Value::Undefined) { self.ascii("null")?; } else { self.value(value, depth + 1)?; }
                }
                self.line(depth)?;
                self.ascii("]")
            }
            Value::Object(entries) => {
                let mut any = false;
                for (key, value) in entries.as_slice() {
                    self.budget.work(1)?;
                    if matches!(value, Value::Undefined) { continue; }
                    self.ascii(if any { "," } else { "{" })?;
                    any = true;
                    self.line(depth + 1)?;
                    self.leaf(&Value::Text(key.copy(self.budget)?))?;
                    self.ascii(": ")?;
                    self.value(value, depth + 1)?;
                }
                if !any { return self.ascii("{}"); }
                self.line(depth)?;
                self.ascii("}")
            }
            leaf => self.leaf(leaf),
        }
    }
}
