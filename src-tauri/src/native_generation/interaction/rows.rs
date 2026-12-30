use super::{invalid, message_edits, stored, Budget, Effect, HistoryRef, LuaHistorySource, MessageFence, Splice, StageError, StoreResult, Value};
use crate::native_generation::wait_reads::HistoryPlaces;
use crate::persistent_store::script_access::owned_value_bytes;
use risunest_ir::budget::Charge;
use risunest_ir::history::{HistoryMask, Projection};
use risunest_ir::{OwnedVec, Value as Ir};
use risunest_records::history::{History, Piece};
use serde_json::Map;
use std::collections::BTreeMap;

fn rejected() -> StageError { invalid("effect.message") }
fn index(i: usize) -> Result<i64, StageError> { i64::try_from(i).map_err(|_| rejected()) }

pub(crate) fn edited(base: &HistoryRef, effects: &[Effect], budget: &Budget) -> Result<History, StageError> {
    let mut view = History::new(base.clone());
    for edit in message_edits(effects) { view.apply(edit, budget)?; }
    Ok(view)
}

#[derive(Debug, Default)]
pub(crate) struct Changes {
    pub(crate) edits: BTreeMap<i64, Value>,
    pub(crate) splices: Vec<Splice>,
    charges: Vec<Charge>,
}

impl Changes {
    fn keep(&mut self, row: &Value, budget: &Budget) -> Result<(), StageError> {
        self.charges.push(budget.reserve_owned(owned_value_bytes(row))?);
        Ok(())
    }

    fn point(&mut self, at: usize, fields: &Ir, original: Option<(&HistoryRef, usize)>,
        row: impl FnOnce(usize, HistoryMask) -> StoreResult<Value>, budget: &Budget) -> Result<(), StageError> {
        let mut changes = Map::new();
        for (field, value) in fields.stored_fields() {
            let key = ["role", "data", "chatId"].into_iter().find(|name| field.equals_ascii(name.as_bytes())).ok_or_else(rejected)?;
            let Ir::Text(text) = value else { return Err(rejected()) };
            let value = Value::String(match text.as_unicode() {
                Some(s) => s.to_owned(),
                None => String::from_utf16(&text.units().collect::<Vec<_>>()).map_err(|_| rejected())?,
            });
            // A field restored by the script may have changed in the meantime.
            if let Some((source, index)) = original {
                if stored(&source.read(index, Projection::Field(key), budget)?).as_ref() == Some(&value) { continue; }
            }
            changes.insert(key.to_owned(), value);
        }
        if changes.is_empty() { return Ok(()); }
        let mask = HistoryMask { role: changes.contains_key("role"), data: changes.contains_key("data"), chat_id: changes.contains_key("chatId") };
        let mut value = row(at, mask).map_err(|_| invalid("interaction-history"))?;
        value.as_object_mut().ok_or_else(rejected)?.extend(changes);
        self.keep(&value, budget)?;
        self.edits.insert(index(at)?, value);
        Ok(())
    }

    /// Field changes use stored positions. The remaining splices run left to right on the changing list.
    pub(crate) fn plan(history: &History, row: impl Fn(usize, HistoryMask) -> StoreResult<Value>, budget: &Budget) -> Result<Self, StageError> {
        let mut writes = Self::default();
        let mut inserted = Vec::new();
        let (mut original, mut position) = (history.floor(), history.floor());
        for part in history.changes().map(Some).chain([None]) {
            budget.work(1)?;
            let range = match part {
                Some(Piece::Original(range)) => range,
                Some(Piece::Changed { origin, fields }) => {
                    writes.point(origin, fields, None, &row, budget)?;
                    origin..origin + 1
                }
                Some(Piece::Inserted(item)) => {
                    let value = stored(item).filter(|r| r["data"].is_string()).ok_or_else(rejected)?;
                    writes.keep(&value, budget)?;
                    inserted.push(value);
                    continue;
                }
                None => history.base_count()..history.base_count(),
            };
            let removed = range.start.checked_sub(original).ok_or_else(rejected)?;
            if removed > 0 || !inserted.is_empty() {
                let length = inserted.len();
                let mut same = removed == length;
                if same {
                    for (offset, item) in inserted.iter().enumerate() {
                        if stored(&history.original(original + offset, Projection::Full, budget)?).as_ref() != Some(item) {
                            same = false;
                            break;
                        }
                    }
                }
                if same {
                    inserted.clear();
                } else {
                    writes.splices.push(Splice { start: index(position)?, delete_count: index(removed)?, messages: std::mem::take(&mut inserted) });
                }
                position = position.checked_add(length).ok_or_else(rejected)?;
            }
            original = range.end;
            position = position.checked_add(range.len()).ok_or_else(rejected)?;
        }
        if position != history.len() { return Err(rejected()); }
        Ok(writes)
    }

    pub(crate) fn is_empty(&self) -> bool { self.edits.is_empty() && self.splices.is_empty() }
}

pub(super) struct Draft {
    fence: MessageFence,
    base: HistoryRef,
    result: History,
}

impl Draft {
    pub(super) fn new(fence: &MessageFence, base: &HistoryRef) -> Self {
        Self { fence: fence.clone(), base: base.clone(), result: History::new(base.clone()) }
    }

    pub(super) fn apply(&mut self, edit: &risunest_ir::stage::MessageEdit, budget: &Budget) -> Result<(), StageError> {
        self.result.apply(edit, budget)
    }

    pub(super) fn source(&self, budget: &Budget) -> Result<HistoryRef, StageError> {
        self.result.as_source(budget)
    }

    pub(super) fn prepare(&self, fence: &MessageFence, current: &LuaHistorySource, budget: &Budget) -> Result<Option<Changes>, StageError> {
        let row = |i, mask| current.row_masked(i, mask);
        if self.fence == *fence { return Changes::plan(&self.result, row, budget).map(Some); }
        let now = current.source(&[], budget)?;
        let mut changed = OwnedVec::new(budget)?;
        let mut structural = self.result.len() < self.base.len();
        let mut at = 0;
        for piece in self.result.changes() {
            match piece {
                Piece::Original(range) => {
                    structural |= range.start != at;
                    at += range.len();
                }
                Piece::Changed { origin, fields } => {
                    structural |= at != origin;
                    changed.push((origin, Some(fields)))?;
                    at += 1;
                }
                Piece::Inserted(_) => {
                    structural |= at < self.base.len();
                    at += 1;
                }
            }
        }
        // Only a structural change needs proof that another writer restored every original row.
        if structural {
            let mut restored = self.base.len() == now.len();
            if restored {
                for i in 0..now.len() {
                    if stored(&self.base.read(i, Projection::Full, budget)?) != stored(&now.read(i, Projection::Full, budget)?) {
                        restored = false;
                        break;
                    }
                }
            }
            if restored { return Changes::plan(&self.result, row, budget).map(Some); }
            if self.result.len() < self.base.len() { return Ok(None); }
            changed.truncate(0);
            for i in 0..self.base.len() {
                let left = stored(&self.base.read(i, Projection::Full, budget)?);
                let right = stored(&self.result.row(i, Projection::Full, budget)?);
                if left.as_ref().and_then(|row| row.get("chatId")) != right.as_ref().and_then(|row| row.get("chatId")) {
                    return Ok(None);
                }
                if left != right { changed.push((i, None))?; }
            }
        }
        let places = HistoryPlaces::new(&self.base, &now, changed.as_slice().iter().map(|&(at, _)| at), budget)?;
        let mut writes = Changes::default();
        for &(at, patch) in changed.as_slice() {
            let Some(found) = places.find(at) else { continue };
            if let Some(fields) = patch {
                writes.point(found, fields, Some((&self.base, at)), row, budget)?;
                continue;
            }
            let Some(Value::Object(before)) = stored(&self.base.read(at, Projection::Full, budget)?) else { continue };
            let Some(Value::Object(after)) = stored(&self.result.row(at, Projection::Full, budget)?) else { continue };
            let mut target = row(found, HistoryMask::default()).map_err(|_| invalid("interaction-history"))?;
            let Some(fields) = target.as_object_mut() else { continue };
            copy_changes(fields, &before, &after);
            writes.keep(&target, budget)?;
            writes.edits.insert(index(found)?, target);
        }
        if self.result.len() > self.base.len() {
            let mut messages = Vec::new();
            for at in self.base.len()..self.result.len() {
                let value = stored(&self.result.row(at, Projection::Full, budget)?).filter(|r| r["data"].is_string()).ok_or_else(rejected)?;
                writes.keep(&value, budget)?;
                messages.push(value);
            }
            writes.splices.push(Splice { start: index(now.len())?, delete_count: 0, messages });
        }
        Ok(Some(writes))
    }
}

fn copy_changes(fields: &mut Map<String, Value>, before: &Map<String, Value>, after: &Map<String, Value>) {
    for key in before.keys().chain(after.keys().filter(|key| !before.contains_key(*key))) {
        if before.get(key) == after.get(key) { continue; }
        match after.get(key) {
            Some(value) => { fields.insert(key.clone(), value.clone()); }
            None => { fields.shift_remove(key); }
        }
    }
}
