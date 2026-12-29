//! Reads named fields of one stored record. A field the caller does not name is not read, so it costs nothing however
//! large it is.

use super::record_fields::{self, FieldValue};
use super::{archive, query, PersistentStore, StoreResult};
use rusqlite::{params, OptionalExtension};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy)]
pub(crate) enum FieldRecord<'a> {
    Root,
    Preset(&'a str),
    Character(&'a str),
}

impl PersistentStore {
    /// The stored fields of `record` among `names`; `None` when the record is not stored. A field the record lacks is
    /// left out.
    pub(crate) fn read_named_fields(&self, record: FieldRecord<'_>, names: &[&str], lease: Option<&str>)
        -> StoreResult<Option<Map<String, Value>>> {
        let (connection, target) = self.read_view(lease)?;
        let generation = &target.generation;
        query::one_snapshot(connection, || {
            let owner = match record {
                FieldRecord::Root => return query::read_root_fields(connection, generation, names).map(Some),
                FieldRecord::Preset(id) => {
                    let stored = connection.query_row("SELECT 1 FROM bot_presets WHERE generation = ?1 AND preset_id = ?2",
                        params![generation, id], |_| Ok(())).optional()?;
                    if stored.is_none() { return Ok(None); }
                    query::preset_owner(id)
                }
                FieldRecord::Character(id) => {
                    let archived: Option<Option<String>> = connection.query_row(
                        "SELECT archived_object FROM characters WHERE generation = ?1 AND character_id = ?2",
                        params![generation, id], |row| row.get(0)).optional()?;
                    match archived {
                        None => return Ok(None),
                        Some(Some(_)) => return Err(archive::archived_error(id)),
                        Some(None) => query::character_owner(id),
                    }
                }
            };
            let mut fields = Map::new();
            for (name, value) in names.iter().zip(record_fields::read_fields(connection, generation, owner, names)?) {
                let bytes = match value {
                    FieldValue::Absent => continue,
                    FieldValue::Json(bytes) => bytes,
                    FieldValue::Map { .. } => {
                        let mut bytes = Vec::new();
                        record_fields::stream_field(connection, generation, owner, name, &mut bytes)?;
                        bytes
                    }
                };
                fields.insert((*name).to_owned(), serde_json::from_slice(&bytes)?);
            }
            Ok(Some(fields))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stored(root: Value, preset: Value, character: Value) -> (tempfile::TempDir, PersistentStore) {
        let directory = tempfile::tempdir().unwrap();
        let mut store = PersistentStore::open(directory.path()).unwrap();
        let stage = store.replace_begin().unwrap().staging_id;
        store.replace_put_root(&stage, &root).unwrap();
        store.replace_put_presets(&stage, &[preset]).unwrap();
        store.replace_add_characters(&stage, &[character]).unwrap();
        store.replace_commit(&stage, Some(store.revision().unwrap())).unwrap();
        (directory, store)
    }

    /// Fields kept in the record body, in rows of their own and in root members, beside fields that no longer parse.
    #[test]
    fn named_fields_are_read_wherever_they_are_stored_and_no_other() {
        let large = "x".repeat(record_fields::EXTRACTION_BYTES + 1);
        let (_directory, store) = stored(
            json!({"formatversion":3, "username":"Rin", "language":null, "unread":large, "plugins":[], "loadouts":[], "personas":[],
                "modules":[{"id":"a", "name":"A"}, {"id":"b", "name":"B"}], "protectedPresetValues":{"b":1, "a":2}}),
            json!({"id":"preset", "name":"Preset", "mainPrompt":large, "unread":large}),
            json!({"chaId":"character", "name":"Aria", "type":"character", "desc":large, "unread":large, "chats":[]}));
        for (table, value, rows) in [("root_fields", "value", 1), ("record_fields", "payload", 2)] {
            let damage = format!("UPDATE {table} SET {value} = CAST('damaged' AS BLOB), byte_size = 7 WHERE field = 'unread'");
            assert_eq!(store.connection.execute(&damage, []).unwrap(), rows, "{table}");
        }
        assert!(store.read_root(None).is_err() && store.read_preset("preset", None).is_err() && store.read_character("character", None).is_err());

        let read = |record, names: &[&str]| store.read_named_fields(record, names, None).unwrap().map(Value::Object);
        assert_eq!(read(FieldRecord::Root, &["username", "language", "modules", "protectedPresetValues", "absent"]),
            Some(json!({"username":"Rin", "language":null, "modules":[{"id":"a", "name":"A"}, {"id":"b", "name":"B"}],
                "protectedPresetValues":{"b":1, "a":2}})));
        assert_eq!(read(FieldRecord::Preset("preset"), &["mainPrompt", "name", "absent"]), Some(json!({"mainPrompt":large, "name":"Preset"})));
        assert_eq!(read(FieldRecord::Character("character"), &["name", "desc"]), Some(json!({"name":"Aria", "desc":large})));
        assert_eq!(read(FieldRecord::Preset("absent"), &["name"]), None);
        assert_eq!(read(FieldRecord::Character("absent"), &["name"]), None);
    }

    /// The archived record is a marker whose fields would read as absent.
    #[test]
    fn an_archived_character_is_refused() {
        let (_directory, mut store) = stored(json!({"formatversion":3, "modules":[], "plugins":[], "loadouts":[], "personas":[]}),
            json!({"id":"preset", "name":"Preset"}), json!({"chaId":"character", "name":"Aria", "type":"character", "chats":[]}));
        store.archive_character("character", store.revision().unwrap(), 1).unwrap();
        let error = |error: crate::persistent_store::StoreError| format!("{error:?}");
        assert_eq!(store.read_named_fields(FieldRecord::Character("character"), &["name"], None).map_err(error),
            Err(format!("{:?}", archive::archived_error("character"))));
    }
}
