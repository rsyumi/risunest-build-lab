use super::access::{ChargedText, Error, HistoryRows, OutputReservation, ReadResult};
use risunest_native_lua_experimental::{HistoryEvent, HistorySink, Limits, ValueLimits};
use risunest_ir::{Budget, Charge, OwnedVec};
use serde_json::Value;

const JSON: &str = include_str!("../../../public/lua/json.lua");
const HELPERS: &str = include_str!("lua_value_helpers.lua");

pub(super) fn bootstrap(source: &str, mut limits: Limits) -> std::result::Result<(String, Limits), String> {
    if source.len() > limits.source_bytes { return Err("source byte limit exceeded".into()); }
    const BEFORE: &str = "require=(function() local reject=error; local module=(function()\n";
    const AFTER: &str = "\nend)(); return function(name) if name~='json' then reject('unsupported module') end return module end end)()\n";
    let fixed = BEFORE.len().checked_add(JSON.len()).and_then(|n| n.checked_add(AFTER.len()))
        .and_then(|n| n.checked_add(HELPERS.len())).and_then(|n| n.checked_add(1)).ok_or("source byte limit exceeded")?;
    limits.source_bytes = limits.source_bytes.checked_add(fixed).ok_or("source byte limit exceeded")?;
    let mut result = String::new();
    result.try_reserve_exact(fixed + source.len()).map_err(|_| "source allocation failed")?;
    for part in [BEFORE, JSON, AFTER, HELPERS, "\n", source] { result.push_str(part); }
    Ok((result, limits))
}

/// The JSON text owner stays charged until the runtime has copied it into Lua.
pub(super) enum HistoryText { Charged(ChargedText), Request(OwnedVec<u8>) }

impl AsRef<str> for HistoryText {
    fn as_ref(&self) -> &str { match self { Self::Charged(text) => text.as_ref(), Self::Request(text) => std::str::from_utf8(text.as_slice()).expect("history writer emits UTF-8") } }
}

/// A public *Main call requests text. The built-in decoder can consume the same projection as values.
pub(super) struct HistoryOutput<'a> {
    pub full: bool,
    pub limits: ValueLimits,
    pub sink: Option<&'a mut dyn HistorySink>,
}

enum Output {
    Charged(ChargedText),
    Request { text: OwnedVec<u8>, budget: Budget, limit: usize },
    Tables { budget: Budget, bytes: usize, limit: usize, charge: Option<Charge> },
}

enum Scratch { Access { _reservation: OutputReservation }, Request { _charge: Charge } }

struct Writer<'a> {
    text: Output,
    sink: Option<&'a mut dyn HistorySink>,
    nodes: usize,
    max_nodes: usize,
    max_depth: usize,
}
type Result<T> = std::result::Result<T, Error>;

impl Writer<'_> {
    fn event(&mut self, event: HistoryEvent<'_>) -> Result<()> {
        if let Some(sink) = self.sink.as_mut() {
            if !sink.emit(event) { return Err(Error::Limit("history-projection")); }
        }
        Ok(())
    }

    fn push(&mut self, value: &str) -> Result<()> {
        match &mut self.text {
            Output::Charged(text) => text.push(value),
            Output::Tables { bytes, limit, .. } => {
                *bytes = bytes.checked_add(value.len()).filter(|n| n <= limit).ok_or(Error::Limit("encoded-history-bytes"))?;
                Ok(())
            }
            Output::Request { text, limit, .. } => {
                if text.as_slice().len().checked_add(value.len()).is_none_or(|length| length > *limit) { return Err(Error::Limit("encoded-history-bytes")); }
                text.extend(value.as_bytes()).map_err(|_| Error::Limit("encoded-history-quota"))
            }
        }
    }

    fn scratch(&self, bytes: usize) -> Result<Scratch> {
        match &self.text {
            Output::Charged(text) => text.scratch(bytes).map(|_reservation| Scratch::Access { _reservation }),
            Output::Request { budget, .. } | Output::Tables { budget, .. } => budget.reserve_owned(bytes).map(|_charge| Scratch::Request { _charge }).map_err(|_| Error::Limit("encoded-history-quota")),
        }
    }

    fn visit(&mut self, depth: usize) -> Result<()> {
        self.nodes = self.nodes.checked_add(1).filter(|n| *n <= self.max_nodes).ok_or(Error::Limit("json-nodes"))?;
        if depth > self.max_depth { return Err(Error::Limit("json-depth")); }
        if self.nodes % 1024 == 0 { self.event(HistoryEvent::Checkpoint)?; }
        Ok(())
    }

    fn children(&self, count: usize, depth: usize) -> Result<()> {
        if self.nodes.checked_add(count).is_none_or(|n| n > self.max_nodes) { return Err(Error::Limit("json-nodes")); }
        if count > 0 && depth > self.max_depth { return Err(Error::Limit("json-depth")); }
        Ok(())
    }

    fn key(&mut self, key: &str, depth: usize) -> Result<()> {
        self.visit(depth)?;
        self.string(key)?;
        self.event(HistoryEvent::Key(key))
    }


    fn string(&mut self, value: &str) -> Result<()> {
        self.push("\"")?;
        let mut start = 0;
        const CHUNK: usize = 32 * 1024;
        for (block, chunk) in value.as_bytes().chunks(CHUNK).enumerate() {
            if block > 0 { self.event(HistoryEvent::Checkpoint)?; }
            for (offset, &byte) in chunk.iter().enumerate() {
                let escape = match byte {
                    b'"' => "\\\"", b'\\' => "\\\\", b'\n' => "\\n", b'\r' => "\\r", b'\t' => "\\t",
                    8 => "\\b", 12 => "\\f", 0..32 => "", _ => continue,
                };
                // Escaped bytes are ASCII, so both slice boundaries are character boundaries.
                let index = block * CHUNK + offset;
                self.push(&value[start..index])?;
                if escape.is_empty() {
                    const HEX: &[u8] = b"0123456789abcdef";
                    let escaped = [b'\\', b'u', b'0', b'0', HEX[(byte >> 4) as usize], HEX[(byte & 15) as usize]];
                    self.push(std::str::from_utf8(&escaped).map_err(|_| Error::Limit("json-escape"))?)?;
                } else { self.push(escape)?; }
                start = index + 1;
            }
        }
        self.push(&value[start..])?;
        self.push("\"")?;
        self.charge()
    }

    // Keep the host's output allowance through the copy even when there is no intermediate string.
    fn charge(&mut self) -> Result<()> {
        if let Output::Tables { budget, bytes, charge, .. } = &mut self.text {
            *charge = None;
            *charge = Some(budget.reserve_owned(*bytes).map_err(|_| Error::Limit("encoded-history-quota"))?);
        }
        Ok(())
    }

    fn value(&mut self, value: &Value, depth: usize) -> Result<()> {
        self.visit(depth)?;
        match value {
            Value::Null => { self.push("null")?; self.event(HistoryEvent::Null) }
            Value::Bool(value) => {
                self.push(if *value { "true" } else { "false" })?;
                self.event(HistoryEvent::Boolean(*value))
            }
            Value::Number(value) => {
                let number = value.as_f64().ok_or(Error::Limit("json-number"))?;
                if !number.is_finite() { self.push("null")?; return self.event(HistoryEvent::Null); }
                let mut buffer = ryu_js::Buffer::new();
                let text = buffer.format(if number == 0.0 { 0.0 } else { number });
                self.push(text)?;
                self.event(HistoryEvent::Number(text))
            }
            Value::String(value) => { self.string(value)?; self.event(HistoryEvent::Text(value)) }
            Value::Array(values) => {
                self.children(values.len(), depth + 1)?;
                self.push("[")?;
                self.event(HistoryEvent::Array(values.len()))?;
                for (index, value) in values.iter().enumerate() {
                    if index > 0 { self.push(",")?; }
                    self.value(value, depth + 1)?;
                }
                self.push("]")?;
                self.event(HistoryEvent::End)
            }
            Value::Object(values) => {
                self.children(values.len().checked_mul(2).ok_or(Error::Limit("json-nodes"))?, depth + 1)?;
                // JavaScript enumerates canonical array indices first, then insertion order.
                let bytes = values.len().checked_mul(std::mem::size_of::<(u32, &str, &Value)>()).ok_or(Error::Limit("json-keys"))?;
                let _scratch = self.scratch(bytes)?;
                let mut indexed = Vec::new();
                indexed.try_reserve_exact(values.len()).map_err(|_| Error::Limit("json-keys"))?;
                let _extra_capacity = self.scratch(indexed.capacity().saturating_sub(values.len()).saturating_mul(std::mem::size_of::<(u32, &str, &Value)>()))?;
                for (key, value) in values {
                    if let Some(index) = array_index(key) { indexed.push((index, key.as_str(), value)); }
                }
                indexed.sort_unstable_by_key(|entry| entry.0);
                self.push("{")?;
                self.event(HistoryEvent::Object)?;
                let mut comma = false;
                for (_, key, value) in indexed {
                    if comma { self.push(",")?; } comma = true;
                    self.key(key, depth + 1)?; self.push(":")?; self.value(value, depth + 1)?;
                }
                for (key, value) in values {
                    if array_index(key).is_some() { continue; }
                    if comma { self.push(",")?; } comma = true;
                    self.key(key, depth + 1)?; self.push(":")?; self.value(value, depth + 1)?;
                }
                self.push("}")?;
                self.event(HistoryEvent::End)
            }
        }
    }

    fn row(&mut self, row: &Value, full: bool, depth: usize) -> Result<()> {
        if row.is_null() { return Err(Error::HistoryCoercion); }
        self.visit(depth)?;
        let keys = ["role", "data", "chatId"];
        let fields = 1 + keys.iter().filter(|key| row.get(**key).is_some()).count();
        self.children(fields * 2, depth + 1)?;
        self.push("{")?;
        self.event(HistoryEvent::Object)?;
        let mut comma = false;
        // `getFullChat` names the ID before the time, the other readers after it.
        for key in &keys[..if full { 3 } else { 2 }] {
            if let Some(value) = row.get(*key) {
                if comma { self.push(",")?; } comma = true;
                self.key(key, depth + 1)?; self.push(":")?; self.value(value, depth + 1)?;
            }
        }
        if comma { self.push(",")?; }
        self.key("time", depth + 1)?; self.push(":")?;
        match row.get("time") {
            None | Some(Value::Null) => { self.visit(depth + 1)?; self.push("0")?; self.event(HistoryEvent::Number("0"))?; }
            Some(value) => self.value(value, depth + 1)?,
        }
        if let Some(id) = row.get("chatId").filter(|_| !full) {
            self.push(",")?; self.key("chatId", depth + 1)?; self.push(":")?; self.value(id, depth + 1)?;
        }
        self.push("}")?;
        self.event(HistoryEvent::End)
    }

    fn one(&mut self, row: Option<&Value>) -> Result<()> {
        match row {
            None | Some(Value::Null | Value::Bool(false)) => self.value(&Value::Null, 0),
            Some(value) if value.as_f64() == Some(0.0) || value.as_str() == Some("") => self.value(&Value::Null, 0),
            Some(row) => self.row(row, false, 0),
        }
    }

    fn begin(&mut self, count: usize) -> Result<()> {
        self.visit(0)?;
        self.children(count, 1)?;
        self.push("[")?;
        self.event(HistoryEvent::Array(count))
    }

    fn end(&mut self) -> Result<()> {
        self.push("]")?;
        self.event(HistoryEvent::End)
    }

    fn finish(mut self) -> Result<Option<HistoryText>> {
        self.charge()?;
        if self.sink.as_ref().is_some_and(|sink| sink.direct()) { return Ok(None); }
        match self.text {
            Output::Charged(text) => Ok(Some(HistoryText::Charged(text))),
            Output::Request { text, .. } => Ok(Some(HistoryText::Request(text))),
            Output::Tables { .. } => Err(Error::Limit("encoded-history-output")),
        }
    }
}

fn array_index(key: &str) -> Option<u32> {
    let index = key.parse::<u32>().ok()?;
    (index != u32::MAX && (key == "0" || !key.starts_with('0')) && key.bytes().all(|b| b.is_ascii_digit())).then_some(index)
}

fn failure(error: Error) -> String {
    match error {
        Error::Limit(_) => "lua-host-limit".into(),
        error => format!("script access: {error:?}"),
    }
}

impl<'a> HistoryOutput<'a> {
    fn writer(self, text: Output) -> Writer<'a> {
        Writer { text, sink: self.sink, nodes: 0, max_nodes: self.limits.nodes, max_depth: self.limits.depth }
    }

    fn request(self, budget: &Budget) -> Result<Writer<'a>> {
        let limit = self.limits.utf8_bytes;
        let output = if self.sink.as_ref().is_some_and(|sink| sink.direct()) {
            Output::Tables { budget: budget.clone(), limit, bytes: 0, charge: None }
        } else {
            let text = OwnedVec::new(budget).map_err(|_| Error::Limit("encoded-history-quota"))?;
            Output::Request { text, budget: budget.clone(), limit }
        };
        Ok(self.writer(output))
    }

    pub(super) fn project_one(self, row: Option<&Value>, budget: &Budget) -> Result<Option<HistoryText>> {
        let mut writer = self.request(budget)?;
        writer.one(row)?;
        writer.finish()
    }

    pub(super) fn one(self, row: Option<&Value>, budget: &Budget) -> std::result::Result<Option<HistoryText>, String> {
        self.project_one(row, budget).map_err(failure)
    }

    /// Admit the range before fetching any rows. Each row can be released as soon as write returns.
    pub(super) fn many(self, count: usize, budget: &Budget,
        read: impl FnOnce(&mut dyn FnMut(&Value) -> std::result::Result<(), String>) -> std::result::Result<(), String>,
    ) -> std::result::Result<Option<HistoryText>, String> {
        let full = self.full;
        let mut writer = self.request(budget).map_err(failure)?;
        writer.begin(count).map_err(failure)?;
        let mut seen = 0;
        read(&mut |row| {
            if seen >= count { return Err("inconsistent history count".into()); }
            if seen > 0 { writer.push(",").map_err(failure)?; }
            seen += 1;
            writer.row(row, full, 1).map_err(failure)
        })?;
        if seen != count { return Err("inconsistent history count".into()); }
        writer.end().map_err(failure)?;
        writer.finish().map_err(failure)
    }

    /// The store-access profile has its own result-size and allocation limits.
    pub(super) fn project(self, rows: &ReadResult<HistoryRows>) -> Result<Option<HistoryText>> {
        let full = self.full;
        let text = Output::Charged(rows.text_writer(self.limits.utf8_bytes)?);
        let mut writer = self.writer(text);
        match rows.value() {
            HistoryRows::One(row) => writer.one(row.as_ref())?,
            HistoryRows::Many(rows) => {
                writer.begin(rows.len())?;
                for (index, row) in rows.iter().enumerate() {
                    if index > 0 { writer.push(",")?; }
                    writer.row(row, full, 1)?;
                }
                writer.end()?;
            }
        }
        writer.finish()
    }
}
