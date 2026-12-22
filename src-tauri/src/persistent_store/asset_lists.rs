//! Reads the fields of a record without its long asset lists, and one such list on its own. A record holds a reference
//! in place of each, so an evaluation that looks up no asset never parses the list.

use super::record_fields::{self, FieldValue};
use super::root_store::{self, RootFieldKind, RootFieldValue};
use super::stored_json::{self, Depth};
use super::named_fields::FieldRecord;
use super::{query, PersistentStore, StoreError, StoreResult};
use crate::asset_lists::{AssetOwner, INLINE_BYTES};
use rusqlite::Connection;
use serde_json::{value::RawValue, Map, Value};
use std::ops::Range;

const CHARACTER_LISTS: [(&str, AssetOwner); 2] = [("additionalAssets", AssetOwner::Additional), ("emotionImages", AssetOwner::Emotions)];
/// The module bodies read at once, unless one alone is longer.
const CHUNK_BYTES: u64 = 1 << 20;

fn damaged() -> StoreError { StoreError::Validation { message: "A stored asset list is malformed".to_owned() } }

/// Where the value of `field` is in the object text `json`; `None` unless the object holds it once.
pub(crate) fn member(json: &str, field: &str) -> Option<Range<usize>> {
    let mut found = stored_json::member_spans(json, Depth::Limited).ok()??.into_iter().filter(|span| span.name == field);
    let span = found.next()?;
    found.next().is_none().then_some(span.value)
}

/// Where the value of `field` is when it is a list too long to stay in the record `json`.
pub(crate) fn long_list(json: &str, field: &str) -> Option<Range<usize>> {
    if json.len() <= INLINE_BYTES { return None; }
    member(json, field).filter(|list| list.len() > INLINE_BYTES && json[list.clone()].starts_with('['))
}

fn text(bytes: &[u8]) -> StoreResult<&str> { std::str::from_utf8(bytes).map_err(|_| damaged()) }

/// Passes the stored modules `wanted` selects, or all, to `visit` with their positions; false without a list of them.
fn visit_modules(connection: &Connection, generation: &str, wanted: Option<usize>, mut visit: impl FnMut(usize, &str) -> StoreResult<()>)
    -> StoreResult<bool> {
    match root_store::read_field(connection, generation, "modules")? {
        RootFieldValue::Json(bytes) => {
            let Ok(modules) = serde_json::from_slice::<Vec<&RawValue>>(&bytes) else { return Ok(false) };
            for (position, module) in modules.iter().enumerate().filter(|(position, _)| wanted.is_none_or(|wanted| wanted == *position)) {
                visit(position, module.get())?;
            }
        }
        RootFieldValue::Members { kind: RootFieldKind::Collection, order } => {
            let sizes = root_store::member_sizes(connection, generation, "modules")?.filter(|sizes| sizes.len() == order.len()).ok_or_else(damaged)?;
            let mut start = wanted.unwrap_or(0);
            let end = wanted.map_or(order.len(), |wanted| order.len().min(wanted.saturating_add(1)));
            while start < end {
                let (mut next, mut bytes) = (start + 1, sizes[start]);
                while next < end && bytes.saturating_add(sizes[next]) <= CHUNK_BYTES {
                    bytes += sizes[next];
                    next += 1;
                }
                let names: Vec<&str> = order[start..next].iter().map(String::as_str).collect();
                for (offset, body) in root_store::read_members(connection, generation, "modules", &names)?.into_iter().enumerate() {
                    visit(start + offset, text(&body.ok_or_else(damaged)?)?)?;
                }
                start = next;
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}

impl PersistentStore {
    /// As [`Self::read_named_fields`], with a reference in place of each long asset list.
    pub(crate) fn read_fields_beside_assets(&self, record: FieldRecord<'_>, names: &[&str], lease: Option<&str>)
        -> StoreResult<Option<Map<String, Value>>> {
        let (connection, target) = self.read_view(lease)?;
        let generation = &target.generation;
        query::one_snapshot(connection, || match record {
            FieldRecord::Character(id) => {
                let lists = CHARACTER_LISTS.map(|(name, _)| name);
                // A character the store lacks, or keeps in an archive, is reported by the read of its other fields.
                let sizes = record_fields::field_sizes(connection, generation, query::character_owner(id), &lists)?.unwrap_or_default();
                let long: Vec<_> = CHARACTER_LISTS.iter().zip(sizes).filter(|((name, _), size)| *size > INLINE_BYTES as u64 && names.contains(name))
                    .map(|(list, _)| *list).collect();
                let names: Vec<&str> = names.iter().copied().filter(|name| long.iter().all(|(list, _)| list != name)).collect();
                let Some(mut fields) = self.read_named_fields(record, &names, lease)? else { return Ok(None) };
                for (name, owner) in long { fields.insert(name.to_owned(), serde_json::from_str(&owner.reference())?); }
                Ok(Some(fields))
            }
            FieldRecord::Root if names.contains(&"modules") => {
                let mut modules = Vec::new();
                let listed = visit_modules(connection, generation, None, |position, module| {
                    modules.push(match long_list(module, "assets") {
                        Some(list) => serde_json::from_str(&[&module[..list.start], &AssetOwner::Module(position).reference(), &module[list.end..]].concat())?,
                        None => serde_json::from_str::<Value>(module)?,
                    });
                    Ok(())
                })?;
                if !listed { return self.read_named_fields(record, names, lease); }
                let names: Vec<&str> = names.iter().copied().filter(|name| *name != "modules").collect();
                let Some(mut fields) = self.read_named_fields(record, &names, lease)? else { return Ok(None) };
                fields.insert("modules".to_owned(), Value::Array(modules));
                Ok(Some(fields))
            }
            _ => self.read_named_fields(record, names, lease),
        })
    }

    /// The JSON of the stored list a reference of [`Self::read_fields_beside_assets`] stands for.
    pub(crate) fn read_asset_list(&self, character_id: Option<&str>, owner: AssetOwner, lease: Option<&str>) -> StoreResult<Option<String>> {
        let (connection, target) = self.read_view(lease)?;
        let generation = &target.generation;
        query::one_snapshot(connection, || {
            if let AssetOwner::Module(position) = owner {
                let mut found = None;
                visit_modules(connection, generation, Some(position), |_, module| {
                    found = long_list(module, "assets").map(|list| module[list].to_owned());
                    Ok(())
                })?;
                return Ok(found);
            }
            let Some((name, id)) = CHARACTER_LISTS.iter().find(|(_, list)| *list == owner).map(|(name, _)| *name).zip(character_id)
                else { return Ok(None) };
            Ok(match record_fields::read_fields(connection, generation, query::character_owner(id), &[name])?.pop() {
                Some(FieldValue::Json(bytes)) => Some(String::from_utf8(bytes).map_err(|_| damaged())?),
                _ => None,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistent_store::tests::edit_root;
    use serde_json::json;

    fn list(name: &str, count: usize) -> Value { (0..count).map(|at| json!([format!("{name} {at}"), format!("{name}/{at}.png"), "png"])).collect() }

    fn stored(character: Value) -> (tempfile::TempDir, PersistentStore) {
        let directory = tempfile::tempdir().unwrap();
        let mut store = PersistentStore::open(directory.path()).unwrap();
        let stage = store.replace_begin().unwrap().staging_id;
        store.replace_put_root(&stage, &json!({"formatversion":3, "modules":[], "plugins":[], "loadouts":[], "personas":[]})).unwrap();
        store.replace_put_presets(&stage, &[json!({"id":"preset", "name":"Preset"})]).unwrap();
        store.replace_add_characters(&stage, &[character]).unwrap();
        store.replace_commit(&stage, Some(store.revision().unwrap())).unwrap();
        (directory, store)
    }

    /// `fields` with the lists their references stand for, and how many there were.
    fn joined(store: &PersistentStore, fields: &mut Value, owners: &[(&str, AssetOwner)]) -> usize {
        owners.iter().filter(|(pointer, owner)| {
            let Some(value) = fields.pointer_mut(pointer).filter(|value| value.is_object()) else { return false };
            assert_eq!(value.to_string(), owner.reference());
            *value = serde_json::from_str(&store.read_asset_list(Some("character"), *owner, None).unwrap().unwrap()).unwrap();
            true
        }).count()
    }

    #[test]
    fn long_lists_are_left_out_of_the_fields_and_read_on_their_own_wherever_they_are_stored() {
        let (_directory, mut store) = stored(json!({"chaId":"character", "name":"Aria", "type":"character", "chats":[],
            "additionalAssets":list("asset", 600), "emotionImages":list("emotion", 600)}));
        let names = ["name", "additionalAssets", "emotionImages"];
        let character = FieldRecord::Character("character");
        let mut fields = Value::Object(store.read_fields_beside_assets(character, &names, None).unwrap().unwrap());
        assert_eq!(joined(&store, &mut fields, &[("/additionalAssets", AssetOwner::Additional), ("/emotionImages", AssetOwner::Emotions)]), 2);
        assert_eq!(fields, Value::Object(store.read_named_fields(character, &names, None).unwrap().unwrap()));

        let module = |id: &str, count: usize| json!({"name":"Module", "id":id, "assets":list(id, count), "description":"after"});
        // The fourth is read apart from the ones before it.
        let modules = json!([module("a", 800), module("b", 1), {"id":"c", "name":"No list"}, module("d", 40_000), module("e", 800)]);
        let owners: Vec<_> = (0..5).map(|at| (format!("/modules/{at}/assets"), AssetOwner::Module(at))).collect();
        let owners: Vec<_> = owners.iter().map(|(pointer, owner)| (pointer.as_str(), *owner)).collect();
        // Two modules of one id keep the field whole, and a repeated name keeps the root whole.
        let repeated = json!([module("a", 800), module("a", 900), 5]);
        for (root, long) in [(format!(r#"{{"username":"Rin","modules":{modules}}}"#), 3), (format!(r#"{{"username":"Rin","modules":{repeated}}}"#), 2),
            (format!(r#"{{"username":"Rin","modules":{modules},"twice":1,"twice":2}}"#), 3), (r#"{"username":"Rin","modules":{"a":1}}"#.into(), 0),
            (r#"{"username":"Rin"}"#.into(), 0)] {
            edit_root(&mut store, |transaction, generation| root_store::write_root(transaction, generation, root.as_bytes()).unwrap());
            let mut fields = Value::Object(store.read_fields_beside_assets(FieldRecord::Root, &["modules", "username"], None).unwrap().unwrap());
            assert_eq!(joined(&store, &mut fields, &owners), long);
            assert_eq!(fields, Value::Object(store.read_named_fields(FieldRecord::Root, &["modules", "username"], None).unwrap().unwrap()));
        }
        assert_eq!(store.read_asset_list(Some("character"), AssetOwner::Module(7), None).unwrap(), None);
    }

    #[test]
    fn a_character_that_is_not_stored_or_archived_reads_as_by_its_named_fields() {
        let (_directory, mut store) = stored(json!({"chaId":"character", "name":"Aria", "type":"character", "chats":[], "additionalAssets":list("asset", 600)}));
        assert!(store.read_fields_beside_assets(FieldRecord::Character("absent"), &["name", "additionalAssets"], None).unwrap().is_none());
        store.archive_character("character", store.revision().unwrap(), 1).unwrap();
        let read = store.read_fields_beside_assets(FieldRecord::Character("character"), &["name", "additionalAssets"], None);
        assert_eq!(format!("{read:?}"), format!("{:?}", store.read_named_fields(FieldRecord::Character("character"), &["name"], None)));
    }
}
