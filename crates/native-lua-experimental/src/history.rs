//! Fresh Lua values for the built-in history decoder. Host projections stream borrowed fields here.
use super::value_input::{limit, Input};
use mlua::{Lua, Table, Value};
use risunest_lua_engine::{HistoryEvent, HistorySink};

enum Frame { Array(Table, usize), Object(Table, Option<mlua::LuaString>) }

pub(super) struct Tables<'a, 'b> {
    lua: &'a Lua,
    direct: bool,
    conversion: &'a Input<'b>,
    stack: Vec<Frame>,
    result: Option<Value>,
    pub(super) error: Option<mlua::Error>,
}

impl<'a, 'b> Tables<'a, 'b> {
    pub(super) fn new(lua: &'a Lua, conversion: &'a Input<'b>, direct: bool) -> Self {
        Self { lua, conversion, direct, stack: Vec::new(), result: None, error: None }
    }

    pub(super) fn finish(self) -> mlua::Result<Value> {
        self.result.filter(|_| self.stack.is_empty()).ok_or_else(|| mlua::Error::runtime("incomplete history projection"))
    }

    fn write(&mut self, event: HistoryEvent<'_>) -> mlua::Result<()> {
        use HistoryEvent::*;
        if !self.direct {
            return if matches!(event, Object | Array(_) | Checkpoint) { self.conversion.check() } else { Ok(()) };
        }
        let value = match event {
            Null => Value::Nil,
            Boolean(value) => Value::Boolean(value),
            // Match tonumber on the JS-formatted number, including integer subtype and rounding.
            Number(text) => match text.parse::<i64>() {
                Ok(integer) => Value::Integer(integer),
                Err(_) => Value::Number(text.parse().map_err(mlua::Error::external)?),
            },
            Text(text) => Value::String(self.lua.create_string(text)?),
            Key(key) => {
                let Some(Frame::Object(_, pending)) = self.stack.last_mut() else { return Err(mlua::Error::runtime("history key outside object")) };
                *pending = Some(self.lua.create_string(key)?);
                return Ok(());
            }
            Array(count) => {
                self.conversion.check()?;
                // Only the outer history is dense. Nested JSON nulls leave holes, as in json.decode.
                let capacity = if self.stack.is_empty() { count } else { 0 };
                self.stack.push(Frame::Array(self.lua.create_table_with_capacity(capacity, 0)?, 0));
                return Ok(());
            }
            Object => {
                self.conversion.check()?;
                self.stack.push(Frame::Object(self.lua.create_table()?, None));
                return Ok(());
            }
            Checkpoint => return self.conversion.check(),
            End => match self.stack.pop() {
                Some(Frame::Array(table, _)) | Some(Frame::Object(table, None)) => Value::Table(table),
                _ => return Err(mlua::Error::runtime("invalid history container")),
            },
        };
        match self.stack.last_mut() {
            None => self.result = Some(value),
            Some(Frame::Array(table, index)) => {
                *index += 1;
                table.raw_set(*index, value)?;
            }
            Some(Frame::Object(table, key)) => {
                let key = key.take().ok_or_else(|| mlua::Error::runtime("missing history key"))?;
                table.raw_set(key, value)?;
            }
        }
        Ok(())
    }
}

impl HistorySink for Tables<'_, '_> {
    fn direct(&self) -> bool { self.direct }

    fn emit(&mut self, event: HistoryEvent<'_>) -> bool {
        if self.error.is_none() { self.error = self.write(event).err(); }
        self.error.is_none()
    }

    fn text(&mut self, text: &str) -> bool {
        if self.error.is_none() {
            let value = if self.direct { Err(mlua::Error::runtime("history text in place of tables")) }
                else if text.len() > self.conversion.max_text() { Err(limit("values output byte limit exceeded")) }
                else { self.lua.create_string(text) };
            match value {
                Ok(text) => self.result = Some(Value::String(text)),
                Err(error) => self.error = Some(error),
            }
        }
        self.error.is_none()
    }
}
