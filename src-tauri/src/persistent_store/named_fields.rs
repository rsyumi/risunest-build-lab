//! Reads named fields of one stored record. No other field of the record is read.

use super::record_fields::{self, FieldValue};
use super::{archive, query, PersistentStore, StoreResult};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy)]
pub(crate) enum FieldRecord<'a> {
    Root,
    Preset(&'a str),
    Character(&'a str),
}

impl PersistentStore {
    /// The stored fields of `record` among `names`, in the order named; `None` when the record is not stored.
    pub(crate) fn read_named_fields(&self, record: FieldRecord<'_>, names: &[&str], lease: Option<&str>)
        -> StoreResult<Option<Map<String, Value>>> {
        let (connection, target) = self.read_view(lease)?;
        let generation = &target.generation;
        let owner = match record {
            FieldRecord::Root => return Ok(Some(query::read_root_fields(connection, generation, names)?)),
            FieldRecord::Preset(id) => query::preset_owner(id),
            FieldRecord::Character(id) => query::character_owner(id),
        };
        query::one_snapshot(connection, || {
            if !query::record_exists(connection, generation, owner)? { return Ok(None); }
            // The body of an archived character is only a marker.
            if let FieldRecord::Character(id) = record {
                if archive::is_archived(connection, generation, id)? { return Err(archive::archived_error(id)); }
            }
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
pub(crate) mod tests {
    use super::*;
    use crate::persistent_store::{active_generation, generation::preparation_tests::stored};
    use serde_json::json;

    /// Gives every record of `database` a field that no caller names, large enough for a row of its own, and a
    /// `hypaV3Data` to each conversation.
    pub(crate) fn with_unnamed_fields(mut database: Value) -> Value {
        let large = json!("x".repeat(32 * 1024));
        database["unnamed"] = large.clone();
        for preset in database["botPresets"].as_array_mut().unwrap() { preset["unnamed"] = large.clone(); }
        for character in database["characters"].as_array_mut().unwrap() {
            character["unnamed"] = large.clone();
            for chat in character["chats"].as_array_mut().unwrap() { chat["hypaV3Data"] = json!({"summaries": [{"text": "kept"}]}); }
        }
        database
    }

    /// Makes those fields unreadable, so that a read which touches one fails.
    pub(crate) fn damage_unnamed_fields(store: &PersistentStore) {
        let generation = active_generation(&store.connection).unwrap();
        let root = store.connection.execute("UPDATE root_fields SET value = x'FF', byte_size = 1 WHERE generation = ?1 AND field = 'unnamed'",
            [&generation]).unwrap();
        let records = store.connection.execute("UPDATE record_fields SET payload = x'FF', byte_size = 1
            WHERE generation = ?1 AND field IN ('unnamed', 'hypaV3Data')", [&generation]).unwrap();
        assert_eq!((root, records), (1, 3), "each unnamed field has a row of its own");
    }

    #[test]
    fn only_the_named_fields_of_a_record_are_read() {
        let large = json!(["y".repeat(32 * 1024)]);
        let database = with_unnamed_fields(json!({
            "username": "Root name", "modules": [{"id": "a", "name": "A"}], "globalChatVariables": {"b": "2", "a": "1"},
            "botPresets": [{"id": "preset", "name": "Preset", "mainPrompt": "Main", "regex": large}], "botPresetsId": "preset",
            "characters": [{"type": "character", "chaId": "character", "name": "Aster", "globalLore": large, "desc": null, "chatPage": 0,
                "chats": [{"id": "conversation", "name": "Chat", "message": []}]}],
        }));
        let (_directory, store, _) = stored(&database);
        damage_unnamed_fields(&store);
        let read = |record, names: &[&str]| store.read_named_fields(record, names, None).map(|fields| fields.map(Value::Object));
        assert_eq!(read(FieldRecord::Root, &["globalChatVariables", "absent", "username", "modules"]).unwrap(),
            Some(json!({"globalChatVariables": {"b": "2", "a": "1"}, "username": "Root name", "modules": [{"id": "a", "name": "A"}]})));
        assert_eq!(read(FieldRecord::Preset("preset"), &["regex", "mainPrompt", "absent"]).unwrap(),
            Some(json!({"regex": large, "mainPrompt": "Main"})));
        assert_eq!(read(FieldRecord::Character("character"), &["desc", "globalLore", "name", "absent"]).unwrap(),
            Some(json!({"desc": null, "globalLore": large, "name": "Aster"})));
        assert_eq!((read(FieldRecord::Preset("other"), &["name"]).unwrap(), read(FieldRecord::Character("other"), &["name"]).unwrap()), (None, None));
        for (record, whole) in [(FieldRecord::Root, store.read_root(None).is_err()),
            (FieldRecord::Preset("preset"), store.read_preset("preset", None).is_err()),
            (FieldRecord::Character("character"), store.read_character("character", None).is_err())] {
            assert!(whole && read(record, &["unnamed"]).is_err(), "{record:?} is damaged");
        }
    }
}
