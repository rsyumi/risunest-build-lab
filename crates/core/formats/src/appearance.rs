//! The appearance preset steps of loading and importing a database (`src/ts/gui/appearancePresets.ts`). The root keeps
//! the display settings of the selected preset beside the list. `appearancePreset` in `defaults_constants.json` holds
//! the fields of `createAppearancePreset()` in order, and the kind of a default is the kind the field accepts.
//! These steps throw nowhere, so they decline nothing.

use crate::database_defaults::{constant, numbered};
use crate::ids::Ids;
use crate::js::{copy, empty_array, empty_object, field, field_mut, object, push, set, text};
use risunest_ir::budget::{Budget, Error, OwnedVec};
use risunest_ir::stage::StageError;
use risunest_ir::text::Text;
use risunest_ir::value::Value;
use std::collections::HashSet;

const PRESETS: &str = "appearancePresets";
const SELECTED: &str = "appearancePresetId";
/// `RADIUS_MAX`; the least scale is 0.
const RADIUS_MAX: f64 = 1.5;

/// The fields of a preset with their defaults, in `APPEARANCE_PRESET_FIELDS` order.
fn defaults<'a>(constants: &'a Value, budget: &Budget) -> Result<Vec<(&'a str, &'a Value)>, Error> {
    let Value::Object(preset) = constant(constants, &["appearancePreset"], budget)? else { unreachable!("the preset is an object") };
    Ok(preset.as_slice().iter().filter_map(|(key, value)| Some((key.as_unicode()?, value))).collect())
}

/// Text that is not blank.
fn named(value: Option<&Value>, budget: &Budget) -> Result<bool, Error> {
    Ok(matches!(value, Some(Value::Text(text)) if text.trim(budget)?.len_units() > 0))
}

/// `normalizeColorScheme` and `normalizeCustomTextTheme`: each member of `fallback`, read from `value` when it is text.
fn members(value: Option<&Value>, fallback: &Value, budget: &Budget) -> Result<Value, StageError> {
    let Value::Object(entries) = fallback else { unreachable!("the default is an object") };
    let mut rebuilt = empty_object(budget)?;
    for (key, default) in entries.as_slice() {
        let key = key.as_unicode().unwrap_or_default();
        let stored = match object(value) { Some(value) => field(value, key, budget)?, None => None };
        let member = match stored {
            Some(Value::Text(text)) if key != "type" || ["light", "dark"].iter().any(|kind| text.equals_ascii(kind.as_bytes())) => stored,
            _ => None,
        };
        set(&mut rebuilt, key, copy(member.unwrap_or(default), budget)?, budget)?;
    }
    Ok(rebuilt)
}

/// The fields of `createAppearancePreset(name, source)`.
fn normalized<'a>(source: &Value, constants: &'a Value, budget: &Budget) -> Result<Vec<(&'a str, Value)>, StageError> {
    let custom = matches!(field(source, "colorSchemeName", budget)?, Some(Value::Text(name)) if name.equals_ascii(b"custom"));
    let mut fields: Vec<(&str, Value)> = Vec::new();
    for (key, default) in defaults(constants, budget)? {
        budget.work(1)?;
        let stored = field(source, key, budget)?;
        let value = match (default, stored) {
            (Value::Object(_), _) => match key {
                "colorScheme" if custom && object(stored).is_none() => members(field(source, "customColorScheme", budget)?, default, budget)?,
                "customColorScheme" if custom => {
                    let (_, scheme) = fields.iter().find(|(key, _)| *key == "colorScheme").unwrap_or_else(|| unreachable!("it comes first"));
                    members(stored, scheme, budget)?
                }
                _ => members(stored, default, budget)?,
            },
            (Value::Array(quotes), stored) => {
                let stored = stored.and_then(Value::array).unwrap_or_default();
                let mut rebuilt = empty_array(budget)?;
                for (index, default) in quotes.as_slice().iter().enumerate() {
                    let quote = stored.get(index).filter(|quote| matches!(quote, Value::Text(_))).unwrap_or(default);
                    push(&mut rebuilt, copy(quote, budget)?)?;
                }
                rebuilt
            }
            (Value::Number(_), Some(Value::Number(number))) if number.is_finite() =>
                Value::Number(if key == "radiusScale" { number.max(0.0).min(RADIUS_MAX) } else { *number }),
            // A color is text or `null`, and empty text is none.
            (Value::Null, Some(Value::Text(color))) if color.len_units() > 0 => Value::Text(color.copy(budget)?),
            (Value::Text(_), Some(value @ Value::Text(_))) | (Value::Bool(_), Some(value @ Value::Bool(_))) => copy(value, budget)?,
            (default, _) => copy(default, budget)?,
        };
        fields.push((key, value));
    }
    Ok(fields)
}

/// `canonicalValuesEqual` with `right` of a normalized preset.
fn same(left: &Value, right: &Value, budget: &Budget) -> Result<bool, Error> {
    budget.work(1)?;
    Ok(match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(left), Value::Bool(right)) => left == right,
        (Value::Number(left), Value::Number(right)) => left == right,
        (Value::Text(left), Value::Text(right)) => left.equals(right),
        (Value::Array(left), Value::Array(right)) => {
            let (left, right) = (left.as_slice(), right.as_slice());
            if left.len() != right.len() { return Ok(false); }
            for (left, right) in left.iter().zip(right) { if !same(left, right, budget)? { return Ok(false); } }
            true
        }
        (Value::Object(members), Value::Object(entries)) => {
            if members.as_slice().len() != entries.as_slice().len() { return Ok(false); }
            for (key, right) in entries.as_slice() {
                let Some((_, left)) = members.as_slice().iter().find(|(name, _)| name.equals(key)) else { return Ok(false) };
                if !same(left, right, budget)? { return Ok(false); }
            }
            true
        }
        _ => false,
    })
}

/// Sets each field whose value differs, so that the others keep their place and the order of their members.
fn update(target: &mut Value, fields: Vec<(&str, Value)>, budget: &Budget) -> Result<(), StageError> {
    for (key, value) in fields {
        let kept = match field(target, key, budget)? { Some(stored) => same(stored, &value, budget)?, None => false };
        if !kept { set(target, key, value, budget)?; }
    }
    Ok(())
}

fn presets<'a>(data: &'a Value, budget: &Budget) -> Result<Option<&'a OwnedVec<Value>>, Error> {
    Ok(match field(data, PRESETS, budget)? { Some(Value::Array(presets)) => Some(presets), _ => None })
}

/// `normalizeAppearancePresetState(data)`.
pub(crate) fn normalize(data: &mut Value, ids: &mut dyn Ids, constants: &Value, budget: &Budget) -> Result<(), StageError> {
    if presets(data, budget)?.is_none_or(|presets| presets.as_slice().is_empty()) {
        if presets(data, budget)?.is_none() { set(data, PRESETS, empty_array(budget)?, budget)?; }
        return Ok(set(data, SELECTED, Value::Number(0.0), budget)?);
    }
    let Some(Value::Array(presets)) = field_mut(data, PRESETS, budget)? else { unreachable!("the list was just read") };
    let mut used: HashSet<Vec<u16>> = HashSet::new();
    let mut assigned: Vec<Text> = Vec::new();
    for (index, preset) in presets.as_mut_slice().iter_mut().enumerate() {
        budget.work(1)?;
        if !matches!(preset, Value::Object(_)) { *preset = empty_object(budget)?; }
        let fields = normalized(preset, constants, budget)?;
        let mut id = match field(preset, "id", budget)? {
            Some(Value::Text(id)) if named(field(preset, "id", budget)?, budget)? => id.copy(budget)?,
            _ => ids.next_id(budget)?,
        };
        if used.contains(&id.units().collect::<Vec<_>>()) { id = ids.next_id(budget)?; }
        used.insert(id.units().collect());
        assigned.push(id.copy(budget)?);
        set(preset, "id", Value::Text(id), budget)?;
        if !named(field(preset, "name", budget)?, budget)? {
            let name = if index == 0 { text("Default", budget)? } else { numbered("Preset ", index, budget)? };
            set(preset, "name", name, budget)?;
        }
        update(preset, fields, budget)?;
    }
    let requested = match field(data, SELECTED, budget)? {
        Some(Value::Text(id)) => assigned.iter().position(|preset| preset.equals(id)).unwrap_or(0) as f64,
        Some(Value::Number(index)) if index.is_finite() && index.trunc() == *index => *index,
        _ => 0.0,
    };
    let selected = requested.max(0.0).min((assigned.len() - 1) as f64);
    Ok(set(data, SELECTED, Value::Number(selected), budget)?)
}

/// The position of the selected preset of a normalized `data`.
fn selected(data: &Value, budget: &Budget) -> Result<Option<usize>, Error> {
    let count = presets(data, budget)?.map_or(0, |presets| presets.as_slice().len());
    Ok(match field(data, SELECTED, budget)? { Some(Value::Number(index)) if (*index as usize) < count => Some(*index as usize), _ => None })
}

/// `prepareImportedAppearanceState(data)`: the selected preset takes the display settings the root holds.
pub(crate) fn adopt_imported(data: &mut Value, ids: &mut dyn Ids, constants: &Value, budget: &Budget) -> Result<(), StageError> {
    if presets(data, budget)?.is_none() { return Ok(()); }
    normalize(data, ids, constants, budget)?;
    let Some(index) = selected(data, budget)? else { return Ok(()) };
    // `snapshotLiveFields` builds a whole preset from the root, which draws an ID that nothing keeps.
    if !named(field(data, "id", budget)?, budget)? { ids.next_id(budget)?; }
    let mut fields = Vec::new();
    for (key, value) in normalized(data, constants, budget)? {
        if field(data, key, budget)?.is_some() { fields.push((key, value)); }
    }
    let Some(Value::Array(presets)) = field_mut(data, PRESETS, budget)? else { unreachable!("the list was just read") };
    for (key, value) in fields { set(&mut presets.as_mut_slice()[index], key, value, budget)?; }
    Ok(())
}

/// The appearance steps of a restore before the defaults fill the settings the root does not hold
/// (`OfficialAccountSnapshotAdapter.pull`): `prepareImportedAppearanceState(data)`, then
/// `deriveEffectiveAppearanceMirrors(data)` of a database that was not loaded before.
pub fn restore_appearance(data: &mut Value, ids: &mut dyn Ids, budget: &Budget) -> Result<(), StageError> {
    if presets(data, budget)?.is_none_or(|presets| presets.as_slice().is_empty()) { return Ok(()); }
    let constants = crate::database_defaults::constants(budget)?;
    adopt_imported(data, ids, &constants, budget)?;
    let Some(index) = selected(data, budget)? else { return Ok(()) };
    let mut fields = Vec::new();
    if let Some(preset) = presets(data, budget)?.and_then(|presets| presets.as_slice().get(index)) {
        for (key, _) in defaults(&constants, budget)? {
            if let Some(value) = field(preset, key, budget)? { fields.push((key, copy(value, budget)?)); }
        }
    }
    update(data, fields, budget)
}
