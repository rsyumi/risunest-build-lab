//! Reads the fields of a record without its long asset lists and lorebooks, and one such list on its own. A record
//! holds a reference in place of each, so an evaluation that does not use the list never parses it.

use super::record_fields::{self, FieldValue};
use super::root_store::{self, RootFieldKind, RootFieldValue};
use super::stored_json::{self, Depth};
use super::named_fields::FieldRecord;
use super::{query, ConversationSelection, PersistentStore, ReadTarget, StoreError, StoreResult};
use crate::asset_lists::{AssetOwner, SendAssets, INLINE_BYTES};
use rusqlite::Connection;
use serde_json::{value::RawValue, Map, Value};
use std::{borrow::Cow, ops::Range};

const CHARACTER_LISTS: [(&str, AssetOwner); 3] = [("additionalAssets", AssetOwner::Additional), ("emotionImages", AssetOwner::Emotions),
    ("globalLore", AssetOwner::GlobalLore)];
const LOCAL_LORE: &str = "localLore";
/// The module bodies read at once, unless one alone is longer.
const CHUNK_BYTES: u64 = 1 << 20;

fn damaged() -> StoreError { StoreError::Validation { message: "A stored list is malformed".to_owned() } }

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

/// The stored `module` with a reference in place of each long list.
fn module_beside_lists(module: &str, position: usize) -> StoreResult<Value> {
    let mut rest = Cow::Borrowed(module);
    for (field, owner) in [("assets", AssetOwner::Module(position)), ("lorebook", AssetOwner::ModuleLore(position))] {
        if let Some(list) = long_list(&rest, field) { rest = [&rest[..list.start], &owner.reference(), &rest[list.end..]].concat().into(); }
    }
    Ok(serde_json::from_str(&rest)?)
}

fn text(bytes: &[u8]) -> StoreResult<&str> { std::str::from_utf8(bytes).map_err(|_| damaged()) }

/// Passes the stored members `wanted` selects, or all, to `visit` with their positions; false without a list of them.
fn visit_collection(connection: &Connection, generation: &str, field: &str, wanted: Option<usize>, mut visit: impl FnMut(usize, &str) -> StoreResult<()>)
    -> StoreResult<bool> {
    match root_store::read_field(connection, generation, field)? {
        RootFieldValue::Json(bytes) => {
            let Ok(modules) = serde_json::from_slice::<Vec<&RawValue>>(&bytes) else { return Ok(false) };
            for (position, module) in modules.iter().enumerate().filter(|(position, _)| wanted.is_none_or(|wanted| wanted == *position)) {
                visit(position, module.get())?;
            }
        }
        RootFieldValue::Members { kind: RootFieldKind::Collection, order } => {
            let sizes = root_store::member_sizes(connection, generation, field)?.filter(|sizes| sizes.len() == order.len()).ok_or_else(damaged)?;
            let mut start = wanted.unwrap_or(0);
            let end = wanted.map_or(order.len(), |wanted| order.len().min(wanted.saturating_add(1)));
            while start < end {
                let (mut next, mut bytes) = (start + 1, sizes[start]);
                while next < end && bytes.saturating_add(sizes[next]) <= CHUNK_BYTES {
                    bytes += sizes[next];
                    next += 1;
                }
                let names: Vec<&str> = order[start..next].iter().map(String::as_str).collect();
                for (offset, body) in root_store::read_members(connection, generation, field, &names)?.into_iter().enumerate() {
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
    fn pin_list(&self, body: &str, range: Range<usize>, lists: &mut SendAssets) -> StoreResult<Value> {
        let reference = lists.capture(&self.send_assets, &body[range.clone()]).map_err(|_| damaged())?;
        let projected = [&body[..range.start], &reference.to_string(), &body[range.end..]].concat();
        Ok(serde_json::from_str(&projected)?)
    }

    pub(crate) fn generation_character(&self, id: &str, lease: &str, assets: &mut SendAssets) -> StoreResult<Option<Value>> { let _span = risunest_ir::span!("asset_lists.generation_character");
        let (db, read) = self.read_view(lease)?;
        Ok(query::read_character_with(db, id, &read, || {
            let mut card = Value::Null;
            // Character fields are JSON values. Only conversation variables use the entry map representation.
            record_fields::visit_record_values(db, &read.generation, query::character_owner(id), |field, body| {
                match field {
                    None => card = serde_json::from_slice(body)?,
                    Some("additionalAssets") if body.len() > INLINE_BYTES && body.starts_with(b"[") => {
                        card["additionalAssets"] = assets.capture(&self.send_assets, text(body)?).map_err(|_| damaged())?;
                    }
                    Some(name) => card[name] = serde_json::from_slice(body)?,
                }
                Ok(())
            })?;
            Ok(card)
        })?.map(|card| card.value))
    }

    pub(super) fn generation_collection(&self, db: &Connection, generation: &str, field: &str, lists: &mut SendAssets)
        -> StoreResult<Option<Value>> {
        let mut members = Vec::new();
        let listed = visit_collection(db, generation, field, None, |_, body| {
            let list = if body.len() <= INLINE_BYTES { None } else if field == "personas" {
                member(body, "embeddedModule").and_then(|module| long_list(&body[module.clone()], "assets")
                    .map(|list| list.start + module.start..list.end + module.start))
            } else { long_list(body, "assets") };
            members.push(match list {
                Some(range) => self.pin_list(body, range, lists)?,
                None => serde_json::from_str(body)?,
            });
            Ok(())
        })?;
        Ok(listed.then_some(Value::Array(members)))
    }

    /// As [`Self::read_named_fields`], with a reference in place of each long list.
    pub(crate) fn read_fields_beside_lists(&self, record: FieldRecord<'_>, names: &[&str], lease: Option<&str>)
        -> StoreResult<Option<Map<String, Value>>> {
        self.read_at(lease, |connection, ReadTarget { generation, .. }| match record {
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
                let listed = visit_collection(connection, generation, "modules", None, |position, module| {
                    modules.push(module_beside_lists(module, position)?);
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

    /// As [`Self::read_conversation_selection`] without chat variables, with a reference in place of a long lorebook.
    pub(crate) fn read_conversation_beside_lists(&self, character_id: &str, conversation_id: &str, names: &[&str], lease: Option<&str>)
        -> StoreResult<Option<ConversationSelection>> {
        self.read_at(lease, |connection, target| {
            let owner = query::conversation_owner(character_id, conversation_id);
            let size = record_fields::field_sizes(connection, &target.generation, owner, &[LOCAL_LORE])?.map_or(0, |sizes| sizes[0]);
            let long = size > INLINE_BYTES as u64 && names.contains(&LOCAL_LORE);
            let names: Vec<String> = names.iter().filter(|name| !long || **name != LOCAL_LORE).map(|name| (*name).to_owned()).collect();
            let Some(mut selected) = self.read_conversation_selection(character_id, conversation_id, &names, &[], lease)? else { return Ok(None) };
            if long { selected.fields.insert(LOCAL_LORE.to_owned(), serde_json::from_str(&AssetOwner::LocalLore.reference())?); }
            Ok(Some(selected))
        })
    }

    /// The JSON of the stored list that a reference in the fields of this character, or of this chat of it, stands for.
    pub(crate) fn read_long_list(&self, character_id: Option<&str>, conversation_id: Option<&str>, owner: AssetOwner, lease: Option<&str>)
        -> StoreResult<Option<String>> {
        self.read_at(lease, |connection, ReadTarget { generation, .. }| {
            if let Some((position, field)) = match owner {
                AssetOwner::Module(position) => Some((position, "assets")),
                AssetOwner::ModuleLore(position) => Some((position, "lorebook")),
                _ => None,
            } {
                let mut found = None;
                visit_collection(connection, generation, "modules", Some(position), |_, module| {
                    found = long_list(module, field).map(|list| module[list].to_owned());
                    Ok(())
                })?;
                return Ok(found);
            }
            let Some(character_id) = character_id else { return Ok(None) };
            let (name, record) = match (owner, conversation_id) {
                (AssetOwner::LocalLore, Some(conversation_id)) => (LOCAL_LORE, query::conversation_owner(character_id, conversation_id)),
                _ => match CHARACTER_LISTS.iter().find(|(_, list)| *list == owner) {
                    Some((name, _)) => (*name, query::character_owner(character_id)),
                    None => return Ok(None),
                },
            };
            Ok(match record_fields::read_fields(connection, generation, record, &[name])?.pop() {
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
            *value = serde_json::from_str(&store.read_long_list(Some("character"), Some("chat"), *owner, None).unwrap().unwrap()).unwrap();
            true
        }).count()
    }

    #[test]
    fn long_lists_are_left_out_of_the_fields_and_read_on_their_own_wherever_they_are_stored() {
        let chat = |id: &str, count: usize| json!({"id":id, "name":id, "message":[], "localLore":list(id, count)});
        let (_directory, mut store) = stored(json!({"chaId":"character", "name":"Aria", "type":"character", "chats":[chat("chat", 800), chat("short", 1)],
            "additionalAssets":list("asset", 600), "emotionImages":list("emotion", 600), "globalLore":list("lore", 600)}));
        let names = ["name", "additionalAssets", "emotionImages", "globalLore"];
        let character = FieldRecord::Character("character");
        let mut fields = Value::Object(store.read_fields_beside_lists(character, &names, None).unwrap().unwrap());
        assert_eq!(joined(&store, &mut fields, &[("/additionalAssets", AssetOwner::Additional), ("/emotionImages", AssetOwner::Emotions),
            ("/globalLore", AssetOwner::GlobalLore)]), 3);
        assert_eq!(fields, Value::Object(store.read_named_fields(character, &names, None).unwrap().unwrap()));
        for (id, long) in [("chat", 1), ("short", 0)] {
            let names = ["name", "localLore", "note"];
            let mut selected = store.read_conversation_beside_lists("character", id, &names, None).unwrap().unwrap();
            let mut fields = Value::Object(selected.fields);
            assert_eq!(joined(&store, &mut fields, &[("/localLore", AssetOwner::LocalLore)]), long);
            selected.fields = serde_json::from_value(fields).unwrap();
            let whole = store.read_conversation_selection("character", id, &names.map(String::from), &[], None).unwrap().unwrap();
            assert_eq!((selected.total_messages, selected.fields), (whole.total_messages, whole.fields));
        }

        let module = |id: &str, count: usize| json!({"name":"Module", "id":id, "assets":list(id, count), "description":"after", "lorebook":list("lore", count)});
        // The fourth is read apart from the ones before it.
        let modules = json!([module("a", 800), module("b", 1), {"id":"c", "name":"No list"}, module("d", 40_000), module("e", 800)]);
        let owners: Vec<_> = (0..5).flat_map(|at| [(format!("/modules/{at}/assets"), AssetOwner::Module(at)),
            (format!("/modules/{at}/lorebook"), AssetOwner::ModuleLore(at))]).collect();
        let owners: Vec<_> = owners.iter().map(|(pointer, owner)| (pointer.as_str(), *owner)).collect();
        // Two modules of one id keep the field whole, and a repeated name keeps the root whole.
        let repeated = json!([module("a", 800), module("a", 900), 5]);
        for (root, long) in [(format!(r#"{{"username":"Rin","modules":{modules}}}"#), 6), (format!(r#"{{"username":"Rin","modules":{repeated}}}"#), 4),
            (format!(r#"{{"username":"Rin","modules":{modules},"twice":1,"twice":2}}"#), 6), (r#"{"username":"Rin","modules":{"a":1}}"#.into(), 0),
            (r#"{"username":"Rin"}"#.into(), 0)] {
            edit_root(&mut store, |transaction, generation| root_store::write_root(transaction, generation, root.as_bytes()).unwrap());
            let mut fields = Value::Object(store.read_fields_beside_lists(FieldRecord::Root, &["modules", "username"], None).unwrap().unwrap());
            assert_eq!(joined(&store, &mut fields, &owners), long);
            assert_eq!(fields, Value::Object(store.read_named_fields(FieldRecord::Root, &["modules", "username"], None).unwrap().unwrap()));
        }
        assert_eq!(store.read_long_list(Some("character"), None, AssetOwner::Module(7), None).unwrap(), None);
    }

    #[test]
    fn a_character_that_is_not_stored_or_archived_reads_as_by_its_named_fields() {
        let (_directory, mut store) = stored(json!({"chaId":"character", "name":"Aria", "type":"character", "chats":[], "additionalAssets":list("asset", 600)}));
        assert!(store.read_fields_beside_lists(FieldRecord::Character("absent"), &["name", "additionalAssets"], None).unwrap().is_none());
        store.archive_character("character", store.revision().unwrap(), 1).unwrap();
        let read = store.read_fields_beside_lists(FieldRecord::Character("character"), &["name", "additionalAssets"], None);
        assert_eq!(format!("{read:?}"), format!("{:?}", store.read_named_fields(FieldRecord::Character("character"), &["name"], None)));
    }
}
