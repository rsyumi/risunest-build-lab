//! Lore entry fields, folders and dormant lorePlus fields.
//!
//! [`LoreEntry`] is the selection view of one stored `loreBook` object (`src/ts/storage/database.svelte.ts:1398`).
//! Selection reads `key`, `secondkey`, `insertorder`, `comment`, `content`, `mode`, `alwaysActive`, `selective`,
//! `useRegex` and `id`. A folder is an ordinary entry whose `mode` is `folder` and whose key is
//! `\u{f000}folder:<id>`; `folder` on a member entry is never read. The lorePlus-era fields (`extentions`,
//! `activationPercent`, `loreCache`, `bookVersion`), a `folder` that is not a string and any other property stay in
//! [`LoreEntry::extra`] in stored order. The fields selection reads are coerced to the types it uses, so an entry is
//! not a lossless copy of the stored object.
//!
//! Stored text, order and entry shape are normalized for selection without modifying the records.

use risunest_ir::budget::{Budget, OwnedVec};
use risunest_ir::num::{number_to_text, to_int32};
use risunest_ir::stage::StageError;
use risunest_ir::text::Text;
use risunest_ir::value::Value;

/// A stored ID used in strict child lookup and in an activation variable name.
#[derive(Debug)]
pub enum LoreId {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    Text(Text),
    /// A structured ID has object identity and reads as empty text in a chat variable name.
    Object,
}

impl LoreId {
    pub fn strict_equals(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Undefined, Self::Undefined) | (Self::Null, Self::Null) => true,
            (Self::Bool(left), Self::Bool(right)) => left == right,
            (Self::Number(left), Self::Number(right)) => left == right,
            (Self::Text(left), Self::Text(right)) => left == right,
            _ => false,
        }
    }
    pub fn is_nullish(&self) -> bool { matches!(self, Self::Undefined | Self::Null) }
}

#[derive(Debug)]
pub struct LoreEntry {
    pub key: Text,
    pub secondkey: Text,
    /// The numeric sort order. An absent order compares as NaN.
    pub insertorder: f64,
    pub comment: Text,
    pub content: Text,
    /// `mode` when it is a string.
    pub mode: Option<Text>,
    pub always_active: bool,
    pub selective: bool,
    pub use_regex: bool,
    pub id: LoreId,
    /// `folder` when it is a string: the key of the folder entry this entry belongs to.
    pub folder: Option<Text>,
    /// Every other stored property, in stored order.
    pub extra: Vec<(Text, Value)>,
}

pub(crate) fn stored_text(value: &Value, budget: &Budget) -> Result<Text, StageError> {
    match value.stored_text(budget)? {
        Some(text) => Ok(text),
        None => Ok(Text::from_str("", budget)?),
    }
}

impl LoreEntry {
    /// A non-object entry has no fields but retains its index.
    pub fn from_value(value: &Value, budget: &Budget) -> Result<Self, StageError> {
        budget.work(1)?;
        let mut entry = Self {
            key: Text::from_str("", budget)?, secondkey: Text::from_str("", budget)?, insertorder: f64::NAN,
            comment: Text::from_str("", budget)?, content: Text::from_str("", budget)?,
            mode: None, always_active: false, selective: false, use_regex: false, id: LoreId::Undefined,
            folder: None, extra: Vec::new(),
        };
        for (name, field) in value.stored_fields() {
            budget.work(1)?;
            let Some(name_text) = name.as_unicode() else {
                entry.extra.push((name.copy(budget)?, copy_value(field, budget)?));
                continue;
            };
            match name_text {
                "key" => entry.key = stored_text(field, budget)?,
                "secondkey" => entry.secondkey = stored_text(field, budget)?,
                // In the sort's subtraction an explicit null is zero.
                "insertorder" => entry.insertorder = match field {
                    Value::Null => 0.0,
                    field => field.stored_number(budget)?.unwrap_or(f64::NAN),
                },
                "comment" => entry.comment = stored_text(field, budget)?,
                "content" => entry.content = stored_text(field, budget)?,
                "mode" => entry.mode = match field { Value::Text(text) => Some(text.copy(budget)?), _ => None },
                "alwaysActive" => entry.always_active = field.truthy(),
                "selective" => entry.selective = field.truthy(),
                "useRegex" => entry.use_regex = field.truthy(),
                "id" => entry.id = match field {
                    Value::Undefined => LoreId::Undefined,
                    Value::Null => LoreId::Null,
                    Value::Bool(value) => LoreId::Bool(*value),
                    Value::Number(value) => LoreId::Number(*value),
                    Value::Text(text) => LoreId::Text(text.copy(budget)?),
                    Value::Array(_) | Value::Object(_) => LoreId::Object,
                },
                "folder" => match field {
                    Value::Text(text) => entry.folder = Some(text.copy(budget)?),
                    _ => entry.extra.push((name.copy(budget)?, copy_value(field, budget)?)),
                },
                _ => entry.extra.push((name.copy(budget)?, copy_value(field, budget)?)),
            }
        }
        Ok(entry)
    }

    /// `mode === 'child'`.
    pub fn is_child(&self) -> bool { self.mode.as_ref().is_some_and(|mode| mode.equals_ascii(b"child")) }
    /// `mode === 'folder'`.
    pub fn is_folder(&self) -> bool { self.mode.as_ref().is_some_and(|mode| mode.equals_ascii(b"folder")) }
    pub fn has_key(&self) -> bool { self.key.len_units() != 0 }
    pub fn has_secondkey(&self) -> bool { self.secondkey.len_units() != 0 }

    /// `id ?? pickHashRand(5555, content).toString()`, the suffix of the keep and dont activate chat variables.
    pub fn variable_suffix(&self, budget: &Budget) -> Result<Text, StageError> {
        Ok(match &self.id {
            LoreId::Undefined | LoreId::Null => number_to_text(pick_hash_rand(5555, &self.content, budget)?, budget)?,
            LoreId::Bool(value) => Text::from_str(if *value { "true" } else { "false" }, budget)?,
            LoreId::Number(value) => number_to_text(*value, budget)?,
            LoreId::Text(text) => text.copy(budget)?,
            LoreId::Object => Text::from_str("", budget)?,
        })
    }
}

/// A deep copy, as `structuredClone` makes of stored JSON.
pub fn copy_value(value: &Value, budget: &Budget) -> Result<Value, StageError> {
    budget.work(1)?;
    Ok(match value {
        Value::Undefined => Value::Undefined,
        Value::Null => Value::Null,
        Value::Bool(value) => Value::Bool(*value),
        Value::Number(value) => Value::Number(*value),
        Value::Text(text) => Value::Text(text.copy(budget)?),
        Value::Array(values) => {
            let mut copy = OwnedVec::new(budget)?;
            for value in values.as_slice() { copy.push(copy_value(value, budget)?)?; }
            Value::Array(copy)
        }
        Value::Object(fields) => {
            let mut copy = OwnedVec::new(budget)?;
            for (name, value) in fields.as_slice() { copy.push((name.copy(budget)?, copy_value(value, budget)?))?; }
            Value::Object(copy)
        }
    })
}

/// `pickHashRand(cid, word)` (`src/ts/util.ts:1044`): a djb2-style hash of `word`, taken four times in a row, seeds
/// `sfc32`, which then skips `cid % 1000` values.
pub fn pick_hash_rand(cid: u32, word: &Text, budget: &Budget) -> Result<f64, StageError> {
    budget.work(word.len_units().saturating_mul(4).saturating_add((cid % 1000) as usize))?;
    // `hashAddress` is a JS number: `<<` works on its Int32 value while `+` adds the full double.
    let mut hash = 5515.0f64;
    let mut state = [0i32; 4];
    for seed in &mut state {
        for unit in word.units() {
            hash = to_int32(hash).wrapping_shl(5) as f64 + hash + unit as f64;
        }
        *seed = to_int32(hash);
    }
    for _ in 0..cid % 1000 { sfc32(&mut state); }
    Ok(sfc32(&mut state))
}

/// One `sfc32` draw (`src/ts/util.ts:453`).
fn sfc32(state: &mut [i32; 4]) -> f64 {
    let [mut a, mut b, mut c, mut d] = *state;
    let t = a.wrapping_add(b).wrapping_add(d);
    d = d.wrapping_add(1);
    a = b ^ ((b as u32) >> 9) as i32;
    b = c.wrapping_add(c.wrapping_shl(3));
    c = c.wrapping_shl(21) | ((c as u32) >> 11) as i32;
    c = c.wrapping_add(t);
    *state = [a, b, c, d];
    (t as u32) as f64 / 4294967296.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::budget::Limits;
    use risunest_ir::json::parse_json;
    use std::sync::{atomic::AtomicBool, Arc};

    fn budget() -> Budget {
        Budget::new(Limits { max_owned_bytes: 1 << 24, max_json_bytes: 1 << 20, max_text_units: 1 << 20, max_values: 1 << 16,
            max_depth: 32, max_work: 1 << 28 }, Arc::new(AtomicBool::new(false))).unwrap()
    }

    #[test]
    fn dormant_lore_plus_fields_and_the_folder_are_kept_in_stored_order() {
        let budget = budget();
        let stored = r#"{"extentions":{"risu_case_sensitive":true},"key":"k","activationPercent":50,"content":"c",
            "folder":"folder:f","loreCache":{"key":"x","data":["y"]},"bookVersion":2,"mode":"normal"}"#;
        let entry = LoreEntry::from_value(&parse_json(stored, &budget).unwrap(), &budget).unwrap();
        let names: Vec<String> = entry.extra.iter().map(|(name, _)| String::from_utf16(&name.units().collect::<Vec<_>>()).unwrap()).collect();
        assert_eq!(names, ["extentions", "activationPercent", "loreCache", "bookVersion"]);
        assert!(matches!(entry.extra[0].1.get(b"risu_case_sensitive", &budget).unwrap(), Some(Value::Bool(true))));
        assert!(matches!(entry.extra[1].1, Value::Number(percent) if percent == 50.0));
        assert!(matches!(entry.extra[2].1.get(b"data", &budget).unwrap(), Some(Value::Array(data)) if data.as_slice().len() == 1));
        assert!(entry.folder.as_ref().is_some_and(|folder| folder.units().eq("\u{f000}folder:f".encode_utf16())));
        // A folder that is not a string is never read and stays with the other properties.
        let entry = LoreEntry::from_value(&parse_json(r#"{"folder":5,"key":"k"}"#, &budget).unwrap(), &budget).unwrap();
        assert!(entry.folder.is_none());
        assert!(matches!(entry.extra.as_slice(), [(name, Value::Number(folder))] if name.equals_ascii(b"folder") && *folder == 5.0));
    }
}
