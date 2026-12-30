//! Messages without the fields that no prompt, macro, script or memory reads: their stored prompt, the other candidates
//! of a reply, the details of its request, and what an import or a plugin added.

use super::*;
use serde::de::{DeserializeSeed, Deserializer, Error, IgnoredAny, MapAccess, Visitor};
use serde_json::Map;

pub(super) const READ_FIELDS: [&str; 8] = ["role", "data", "saying", "chatId", "time", "name", "disabled", "isComment"];
/// Holds the stored index of a message that is without some of its fields. No stored message has a field of this name.
pub(super) const PARTIAL: &str = "\0partial";

/// Whether `row` has to go through [`complete_rows`] before it is stored.
pub(crate) fn is_partial(row: &Value) -> bool { row.get(PARTIAL).is_some() }

struct ReadField(Option<&'static str>);

impl<'de> DeserializeSeed<'de> for ReadField {
    type Value = Option<&'static str>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct Name(Option<&'static str>);
        impl Visitor<'_> for Name {
            type Value = Option<&'static str>;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { formatter.write_str("a field name") }
            fn visit_str<E: Error>(self, name: &str) -> Result<Self::Value, E> {
                Ok(match self.0 {
                    Some(field) => (name == field).then_some(field),
                    None => READ_FIELDS.into_iter().find(|field| *field == name),
                })
            }
        }
        deserializer.deserialize_str(Name(self.0))
    }
}

struct ReadRow<'a> { fields: Vec<(&'static str, &'a RawValue)>, partial: bool }

impl<'de> Deserialize<'de> for ReadRow<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Select(None).deserialize(deserializer)
    }
}

struct Select(Option<&'static str>);

impl<'de> DeserializeSeed<'de> for Select {
    type Value = ReadRow<'de>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct Row(Option<&'static str>);
        impl<'de> Visitor<'de> for Row {
            type Value = ReadRow<'de>;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { formatter.write_str("a message") }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ReadRow<'de>, A::Error> {
                let mut row = ReadRow { fields: Vec::with_capacity(READ_FIELDS.len()), partial: false };
                while let Some(field) = map.next_key_seed(ReadField(self.0))? {
                    match field {
                        Some(field) => row.fields.push((field, map.next_value()?)),
                        None => { map.next_value::<IgnoredAny>()?; row.partial = true; }
                    }
                }
                Ok(row)
            }
        }
        deserializer.deserialize_map(Row(self.0))
    }
}

/// Borrow just the requested values. A role lookup never decodes a neighboring body.
pub(super) fn projected_fields<'a>(text: &'a str, field: Option<&'static str>) -> StoreResult<Vec<(&'static str, &'a RawValue)>> {
    let mut parser = serde_json::Deserializer::from_str(text);
    let fields = Select(field).deserialize(&mut parser)?.fields;
    parser.end()?;
    Ok(fields)
}

/// Index field ranges without decoding their values, including keys from imported messages.
pub(super) fn visit_fields(text: &str, mut visit: impl FnMut(String, &str) -> Result<(), risunest_ir::stage::StageError>)
    -> Result<(), risunest_ir::stage::StageError> {
    use risunest_ir::stage::StageError;
    struct Fields<F>(F);
    impl<'de, F: FnMut(String, &str) -> Result<(), StageError>> Visitor<'de> for Fields<F> {
        type Value = Result<(), StageError>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("a message") }
        fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut result = Ok(());
            while let Some((key, raw)) = map.next_entry::<String, &'de RawValue>()? {
                if result.is_ok() { result = (self.0)(key, raw.get()); }
            }
            Ok(result)
        }
    }
    let mut parser = serde_json::Deserializer::from_str(text);
    parser.deserialize_map(Fields(&mut visit)).map_err(|_| StageError::Invalid("history-row".into()))?
}

/// The message stored as `text` at `index`, without the fields nothing reads.
pub(super) fn read_row(text: &str, index: i64) -> StoreResult<Value> {
    // Anything but an object is read as it is.
    let Ok(row) = serde_json::from_str::<ReadRow>(text) else { return Ok(serde_json::from_str(text)?) };
    let mut fields = Map::with_capacity(row.fields.len() + 1);
    for (field, value) in row.fields { fields.insert(field.to_owned(), serde_json::from_str(value.get())?); }
    if row.partial { fields.insert(PARTIAL.to_owned(), index.into()); }
    Ok(Value::Object(fields))
}

pub(super) fn read_masked_row(text: &str, index: i64, omit: impl Fn(&str) -> bool) -> StoreResult<Value> {
    if !text.trim_start().starts_with('{') {
        if text.len() > MAX_HISTORY_BYTES { return Err(invalid("history-limit")); }
        return Ok(serde_json::from_str(text)?);
    }
    let row = serde_json::from_str::<ReadRow>(text)?;
    let bytes = object_size(row.fields.iter().filter(|(key, _)| !omit(key)).map(|(key, raw)| (*key, raw.get().len())));
    if bytes > MAX_HISTORY_BYTES { return Err(invalid("history-limit")); }
    let mut fields = Map::with_capacity(row.fields.len() + 1);
    for (key, value) in row.fields {
        fields.insert(key.to_owned(), if omit(key) { Value::Null } else { serde_json::from_str(value.get())? });
    }
    if row.partial { fields.insert(PARTIAL.to_owned(), index.into()); }
    Ok(Value::Object(fields))
}

/// Prompt preparation assigns missing IDs and evaluates CBS with variable writes, even in
/// messages the context will drop. Inspect borrowed fields without building another chat.
pub(super) fn needs_preparation(text: &str) -> bool {
    let Ok(row) = serde_json::from_str::<ReadRow>(text) else { return true };
    let field = |key| row.fields.iter().find(|(name, _)| *name == key).map(|(_, raw)| raw.get());
    if field("chatId").is_none_or(|id| id == "null" || id == "\"\"") { return true; }
    let Some(data) = field("data") else { return true };
    if !data.starts_with('"') { return true; }
    let has_cbs = crate::native_generation::prepare::has_message_cbs;
    if !data.contains("\\u") { return has_cbs(data); }
    data.len() > MAX_HISTORY_BYTES || serde_json::from_str::<String>(data).map_or(true, |value| has_cbs(&value))
}

/// The size of what [`read_row`] reads of `text`.
pub(super) fn read_size(text: &str) -> usize {
    serde_json::from_str::<ReadRow>(text)
        .map_or(text.len(), |row| object_size(row.fields.iter().map(|(field, value)| (*field, value.get().len()))))
}

/// The same size of a loaded message once it has an ID.
pub(super) fn row_size(row: &Value, include_empty: bool) -> StoreResult<usize> {
    let Some(fields) = row.as_object() else { return json_size(row) };
    let vacant = history_id_vacant(row, include_empty);
    let sizes = READ_FIELDS.into_iter().filter_map(|field| match field {
        "chatId" if vacant => Some(Ok((field, uuid::fmt::Hyphenated::LENGTH + 2))),
        _ => fields.get(field).map(|value| Ok((field, json_size(value)?))),
    }).collect::<StoreResult<Vec<_>>>()?;
    Ok(object_size(sizes))
}

// The braces, and the quotes, colon and comma of each field.
fn object_size(fields: impl IntoIterator<Item = (&'static str, usize)>) -> usize {
    fields.into_iter().fold(1, |size, (field, value)| size + field.len() + 4 + value)
}

fn json_size(value: &Value) -> StoreResult<usize> {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> { self.0 += bytes.len(); Ok(bytes.len()) }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    let mut size = Count(0);
    serde_json::to_writer(&mut size, value)?;
    Ok(size.0)
}

/// Gives each partial row its other stored fields back, so writing it keeps them. The rows were read from the revision
/// that `db` reads.
pub(in crate::persistent_store) fn complete_rows(db: &Connection, generation: &str, character_id: &str, conversation_id: &str,
    rows: &mut [Value]) -> StoreResult<()> {
    for row in rows {
        let Some(index) = row.get(PARTIAL).and_then(Value::as_i64) else { continue };
        let mut stored = None;
        query::visit_messages(db, generation, character_id, conversation_id, index..index + 1, false, |_, text| -> StoreResult<bool> {
            stored = Some(serde_json::from_str(text)?);
            Ok(false)
        })?;
        let (Some(Value::Object(mut stored)), Value::Object(fields)) = (stored, row.take()) else { return Err(invalid("history-gap")) };
        stored.retain(|field, _| !READ_FIELDS.contains(&field.as_str()) || fields.contains_key(field));
        stored.extend(fields.into_iter().filter(|(field, _)| field != PARTIAL));
        *row = Value::Object(stored);
    }
    Ok(())
}

/// Tells a partial row the index its stored message has now. One that is gone keeps only what was read.
pub(crate) fn move_partial_row(fields: &mut Map<String, Value>, position: impl FnOnce(usize) -> Option<usize>) {
    let Some(index) = fields.get(PARTIAL).and_then(Value::as_u64) else { return };
    match usize::try_from(index).ok().and_then(position) {
        Some(index) => { fields.insert(PARTIAL.to_owned(), index.into()); }
        None => { fields.shift_remove(PARTIAL); }
    }
}

/// Whether two reads of a message have the same fields, as far as both read them.
fn same_read(left: &Value, right: &Value) -> bool {
    match (left.as_object(), right.as_object()) {
        (Some(left_fields), Some(right_fields)) if is_partial(left) || is_partial(right) =>
            READ_FIELDS.iter().all(|field| left_fields.get(*field) == right_fields.get(*field)),
        _ => left == right,
    }
}

/// `started` and `result`, which was made of it, with the stored indexes that the messages of `started` have in `current`.
/// None when `current` has other messages.
pub(crate) fn restored_rows(started: &[Value], result: &[Value], current: &[Value]) -> Option<[Vec<Value>; 2]> {
    if started.len() != current.len() || !started.iter().zip(current).all(|(left, right)| same_read(left, right)) { return None; }
    let places: std::collections::HashMap<u64, usize> = started.iter().enumerate()
        .filter_map(|(at, row)| Some((row.get(PARTIAL)?.as_u64()?, at))).collect();
    Some([started, result].map(|rows| rows.iter().cloned().map(|mut row| {
        if let Some(fields) = row.as_object_mut() { move_partial_row(fields, |index| places.get(&(index as u64)).copied()); }
        row
    }).collect()))
}

/// Removes a field. The mark of a partial row stands for the fields that nothing read.
pub(crate) fn remove_field(fields: &mut Map<String, Value>, field: &str) {
    if field == PARTIAL { fields.retain(|field, _| READ_FIELDS.contains(&field.as_str())); } else { fields.shift_remove(field); }
}

#[cfg(test)]
pub(crate) mod test_rows {
    use super::*;

    fn unread(index: usize, last: bool) -> Map<String, Value> {
        let mut fields = json!({"promptInfo":{"promptName":"Synthetic prompt","promptToggles":[],"promptText":[{"role":"system",
            "content":format!("Stored prompt {index}.")}]}, "imported":{"index":index}});
        // The last message takes part in a reroll.
        if !last { fields["responseVariants"] = json!({"groupId":format!("group-{index}"),"selectedId":"kept","candidates":[{"id":"kept","messages":[]}]}); }
        let Value::Object(fields) = fields else { unreachable!() };
        fields
    }

    /// Gives each message fields that no send reads, with its index in them.
    pub(crate) fn add_unread(messages: &mut Value) {
        let messages = messages.as_array_mut().unwrap();
        let count = messages.len();
        for (index, row) in messages.iter_mut().enumerate() {
            if let Some(row) = row.as_object_mut() { row.extend(unread(index, index + 1 == count)); }
        }
    }

    /// Takes them out of stored messages again. A message of `given` that is still there has to have its own.
    pub(crate) fn take_unread(stored: &mut Value, given: &Value) {
        let given = given.as_array().unwrap();
        for row in stored.as_array_mut().unwrap().iter_mut().filter_map(Value::as_object_mut) {
            let places: Vec<usize> = given.iter().enumerate().filter(|(_, given)| given["chatId"].is_string() && row.get("chatId") == Some(&given["chatId"]))
                .map(|(index, _)| index).collect();
            // A reply has its own.
            if let ([index], false) = (&places[..], row.contains_key("generationInfo")) {
                for (field, value) in unread(*index, index + 1 == given.len()) { assert_eq!(row.get(&field), Some(&value), "message {index}: {field}"); }
            }
            for field in ["promptInfo", "imported"] { row.shift_remove(field); }
            if row.get("responseVariants").is_some_and(|variants| variants["selectedId"] == "kept") { row.shift_remove("responseVariants"); }
        }
    }

    /// What the history limits count of messages that have their IDs.
    pub(crate) fn read_bytes(messages: &[Value]) -> usize { messages.iter().map(|row| row_size(row, true).unwrap()).sum() }

    /// The messages from `offset` on as a send holds them.
    pub(crate) fn as_read(messages: &[Value], offset: usize) -> Vec<Value> {
        messages.iter().enumerate().skip(offset).map(|(index, row)| {
            let mut row = row.clone();
            if index + 1 < messages.len() {
                let fields = row.as_object_mut().unwrap();
                let count = fields.len();
                fields.retain(|field, _| READ_FIELDS.contains(&field.as_str()));
                if fields.len() < count { fields.insert(PARTIAL.into(), index.into()); }
            }
            row
        }).collect()
    }

    #[test]
    fn a_message_is_read_and_measured_without_its_other_fields() {
        let text = r#"{ "r\u006fle":"user","unknown":{"data":"no \"message\""}, "data": "One \n\u00e9","responseVariants":[1e400],"chatId":null}"#;
        let row = read_row(text, 7).unwrap();
        assert_eq!(row, json!({"role":"user","data":"One \n\u{e9}","chatId":null, PARTIAL:7}));
        assert_eq!(read_size(text), r#"{"role":"user","data":"One \n\u00e9","chatId":null}"#.len());
        // A message without an ID is measured with the one it gets.
        let sized = |id: &str| json!({"role":"user","data":"One \n\u{e9}","chatId":id}).to_string().len();
        let id = uuid::Uuid::nil().to_string();
        assert_eq!((row_size(&row, false).unwrap(), row_size(&row, true).unwrap()), (sized(&id), sized(&id)));
        let empty = json!({"role":"user","data":"One \n\u{e9}","chatId":"", PARTIAL:7});
        assert_eq!((row_size(&empty, false).unwrap(), row_size(&empty, true).unwrap()), (sized(""), sized(&id)));
        let whole = json!({"role":"char","data":"Two","chatId":"two","time":3,"disabled":"allBefore"});
        assert_eq!(read_row(&whole.to_string(), 8).unwrap(), whole);
        assert_eq!((read_size(&whole.to_string()), row_size(&whole, true).unwrap()), (whole.to_string().len(), whole.to_string().len()));
        for text in ["null", "[1,2]", r#""text""#] {
            assert_eq!((read_row(text, 0).unwrap(), read_size(text)), (serde_json::from_str::<Value>(text).unwrap(), text.len()));
        }
        assert!(read_row(r#"{"role":"user""#, 0).is_err());
    }
}
