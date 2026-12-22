//! Reads named fields of one stored record. A field the caller does not name is skipped without building its value.

use super::{archive, PersistentStore, StoreResult};
use rusqlite::{params, OptionalExtension};
use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy)]
pub(crate) enum FieldRecord<'a> {
    Root,
    Preset(&'a str),
    Character(&'a str),
}

struct Fields<'a>(&'a [&'a str]);

impl<'de> DeserializeSeed<'de> for Fields<'_> {
    type Value = Map<String, Value>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Fields<'_> {
    type Value = Map<String, Value>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a stored record")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut fields = Map::new();
        while let Some(name) = map.next_key::<String>()? {
            if self.0.contains(&name.as_str()) {
                let value = map.next_value()?;
                fields.insert(name, value);
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(fields)
    }
}

fn named_fields(record: &str, names: &[&str]) -> serde_json::Result<Map<String, Value>> {
    let mut deserializer = serde_json::Deserializer::from_str(record);
    let fields = Fields(names).deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(fields)
}

impl PersistentStore {
    /// The stored fields of `record` among `names`, in stored order; `None` when the record is not stored.
    pub(crate) fn read_record_fields(&self, record: FieldRecord<'_>, names: &[&str], lease: Option<&str>)
        -> StoreResult<Option<Map<String, Value>>> {
        let (connection, target) = self.read_view(lease)?;
        let text: Option<String> = match record {
            FieldRecord::Root => connection.query_row("SELECT value FROM root WHERE generation = ?1", [&target.generation],
                |row| row.get(0)).optional()?,
            FieldRecord::Preset(id) => connection.query_row("SELECT value FROM bot_presets WHERE generation = ?1 AND preset_id = ?2",
                params![target.generation, id], |row| row.get(0)).optional()?,
            FieldRecord::Character(id) => {
                let row: Option<(String, Option<String>)> = connection.query_row(
                    "SELECT detail, archived_object FROM characters WHERE generation = ?1 AND character_id = ?2",
                    params![target.generation, id], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
                match row {
                    Some((_, Some(_))) => return Err(archive::archived_error(id)),
                    row => row.map(|(detail, _)| detail),
                }
            }
        };
        Ok(text.map(|text| named_fields(&text, names)).transpose()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_named_members_of_the_record_itself_are_read() {
        let record = json!({"other": {"wanted": 1}, "wanted": {"other": [1, {"wanted": 2}]}, "also": null}).to_string();
        let fields = named_fields(&record, &["also", "wanted", "absent"]).unwrap();
        assert_eq!(Value::Object(fields).to_string(), r#"{"wanted":{"other":[1,{"wanted":2}]},"also":null}"#);
        assert!(named_fields("[]", &["wanted"]).is_err());
    }
}
