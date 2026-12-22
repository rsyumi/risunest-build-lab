//! Trigger variables: the script access's stored, pending and default chat variables
//! (`src/ts/process/scriptConversationAccess.ts:93-113`, `:418-434`) and each invocation's local scopes
//! (`src/ts/process/triggers.ts:1262-1338`).

use crate::js::{copy_value, literal, object_prototype_key, strict, unsupported, units};
use risunest_ir::budget::{Budget, Error};
use risunest_ir::stage::StageError;
use risunest_ir::text::Text;
use risunest_ir::value::Value;
use std::collections::{BTreeMap, HashMap};

/// A value as `getVar` returns it: a stored variable reads as its string, while a write of this run keeps the value
/// `setVar` was given, which can be any JSON value or `undefined`. `id` tells arrays and objects apart for `===`; an
/// array or object with id 0 is identical to nothing.
#[derive(Debug)]
pub(crate) struct Var { pub value: Value, pub id: u64 }

impl Var {
    pub fn text(text: Text) -> Self { Self { value: Value::Text(text), id: 0 } }

    pub fn copy(&self, budget: &Budget) -> Result<Self, Error> { Ok(Self { value: copy_value(&self.value, budget)?, id: self.id }) }
}

/// `left === right`.
pub(crate) fn identical(left: &Var, right: &Var) -> bool {
    if left.value.is_object() || right.value.is_object() { return left.id != 0 && left.id == right.id; }
    strict(&left.value, &right.value)
}

#[derive(Debug, Default)]
pub(crate) struct Variables {
    /// `scriptstate['$' + key]` for every stored key.
    stored: HashMap<Vec<u16>, Value>,
    /// The writes buffered since the run began, by key.
    pending: HashMap<Vec<u16>, Var>,
    /// The character's `defaultVariables`, then the template's, first entry per key.
    defaults: HashMap<Vec<u16>, Text>,
    /// The last id given to an array or object.
    last_id: u64,
    /// A display run's `tempVars`.
    temp: Option<Temp>,
    /// The `chatVariables` the CBS of the live streaming row's display trigger reads.
    snapshot: Option<HashMap<Vec<u16>, Text>>,
}

/// `tempVars` of a display run (`src/ts/process/triggers.ts:1303`, `:1382-1412`): `setVar` writes only here and
/// `getVar` reads it after the stored value and the defaults. Keys are own properties in insertion order; an
/// `Object.prototype` name is not inherited.
#[derive(Debug, Default)]
struct Temp {
    entries: Vec<(Text, Var)>,
    index: HashMap<Vec<u16>, usize>,
    /// The request supplied the object, which TS writes in place and returns.
    supplied: bool,
}

impl Temp {
    fn get(&self, key: &[u16]) -> Option<&Var> { self.index.get(key).map(|&at| &self.entries[at].1) }
}

/// `parseKeyValue` (`src/ts/util.ts:939-958`).
fn key_values(template: &Value, budget: &Budget) -> Result<Vec<(Vec<u16>, Vec<u16>)>, StageError> {
    // A falsy template is empty, and any other non-string throws inside the `try`.
    let Value::Text(template) = template else { return Ok(Vec::new()) };
    let template = units(template);
    budget.work(template.len())?;
    let mut entries = Vec::new();
    for line in template.split(|unit| *unit == u16::from(b'\n')) {
        let mut parts = line.split(|unit| *unit == u16::from(b'='));
        let (key, value) = (parts.next().unwrap_or(&[]), parts.next().unwrap_or(&[]));
        if !key.is_empty() && !value.is_empty() { entries.push((key.to_vec(), value.to_vec())); }
    }
    Ok(entries)
}

impl Variables {
    pub fn new(scriptstate: &Value, character_defaults: &Value, template_defaults: &Value, budget: &Budget) -> Result<Self, StageError> {
        let mut variables = Self::default();
        match scriptstate {
            Value::Undefined | Value::Null => {}
            Value::Object(entries) => {
                for (key, value) in entries.as_slice() {
                    budget.work(1)?;
                    let key = units(key);
                    if key.first() == Some(&u16::from(b'$')) {
                        variables.stored.insert(key[1..].to_vec(), copy_value(value, budget)?);
                    }
                }
            }
            // A `scriptstate` that is not an object reads as empty.
            _ => {}
        }
        for (key, value) in key_values(character_defaults, budget)?.into_iter().chain(key_values(template_defaults, budget)?) {
            if !variables.defaults.contains_key(&key) { variables.defaults.insert(key, crate::js::text(&value, budget)?); }
        }
        Ok(variables)
    }

    /// A value a `JSON.parse` or a property read just produced: an array or object gets an identity of its own.
    pub fn fresh(&mut self, value: Value) -> Var {
        if !value.is_object() { return Var { value, id: 0 }; }
        self.last_id += 1;
        Var { value, id: self.last_id }
    }

    /// `access.getVariable(key)`: a pending value other than `undefined` as is, else the stored value read as text (an
    /// array or object as empty text), else the default, else `'null'`. A display run reads its `tempVars` before
    /// `'null'` (`tempVars[key] ?? 'null'`).
    pub fn get(&self, key: &[u16], budget: &Budget) -> Result<Var, StageError> {
        if let Some(found) = self.lookup(key, budget)? { return Ok(found); }
        if let Some(value) = self.temp.as_ref().and_then(|temp| temp.get(key)).filter(|value| !matches!(value.value, Value::Undefined | Value::Null)) {
            return Ok(value.copy(budget)?);
        }
        Ok(Var::text(literal("null", budget)?))
    }

    /// The chat variable the CBS parser reads without a trigger scope (`getChatVarFromConversation`,
    /// `src/ts/parser/chatVar.svelte.ts:9-28`): [`Variables::get`] without the locals or `tempVars`, or for the live
    /// streaming row the snapshot's value (`readMatcherChatVar`, `src/ts/parser/parser.svelte.ts:1352-1357`).
    pub fn get_conversation(&self, key: &[u16], budget: &Budget) -> Result<Var, StageError> {
        if let Some(snapshot) = &self.snapshot {
            budget.work(key.len().saturating_add(1))?;
            return Ok(Var::text(match snapshot.get(key) { Some(value) => value.copy(budget)?, None => literal("null", budget)? }));
        }
        match self.lookup(key, budget)? {
            Some(found) => Ok(found),
            None => Ok(Var::text(literal("null", budget)?)),
        }
    }

    /// `commandOperation` flushes pending writes first. Subsequent trigger reads see stored text
    /// even when a prior effect produced a number or boolean. Its ordered effects are already queued.
    pub fn flush_variables(&mut self, budget: &Budget) -> Result<(), StageError> {
        budget.work(self.pending.len())?;
        for (key, var) in std::mem::take(&mut self.pending) { self.stored.insert(key, var.value); }
        Ok(())
    }

    /// Commands read `scriptstate['$' + key]` including earlier commands, without defaults.
    pub fn command_value(&self, key: &[u16], budget: &Budget) -> Result<&Value, StageError> {
        budget.work(key.len().saturating_add(1))?;
        Ok(self.pending.get(key).map(|var| &var.value).or_else(|| self.stored.get(key)).unwrap_or(&Value::Undefined))
    }

    fn lookup(&self, key: &[u16], budget: &Budget) -> Result<Option<Var>, StageError> {
        budget.work(key.len().saturating_add(1))?;
        if let Some(pending) = self.pending.get(key).filter(|pending| !matches!(pending.value, Value::Undefined)) {
            return Ok(Some(pending.copy(budget)?));
        }
        let stored = match self.stored.get(key) {
            // Without a conversation access a stored value reads as `state.toString()` (`triggers.ts:1389-1402`).
            Some(Value::Undefined | Value::Null) if self.temp.is_some() => None,
            Some(value) if self.temp.is_some() => Some(value.to_text(budget)?),
            Some(value) => value.stored_text(budget)?,
            None => None,
        };
        Ok(match stored {
            Some(text) => Some(Var::text(text)),
            None => match self.defaults.get(key) {
                Some(value) => Some(Var::text(value.copy(budget)?)),
                None => None,
            },
        })
    }

    /// Starts a display run's `tempVars` from the request's object (`arg.tempVars ?? {}`). A nullish one starts empty
    /// and is not returned; a request with another value is invalid, as no caller builds one.
    pub fn display(&mut self, supplied: Option<&Value>, budget: &Budget) -> Result<(), StageError> {
        let mut temp = Temp::default();
        match supplied {
            None | Some(Value::Undefined | Value::Null) => {}
            Some(Value::Object(entries)) => {
                temp.supplied = true;
                for (key, value) in entries.as_slice() {
                    budget.work(1)?;
                    let value = self.fresh(copy_value(value, budget)?);
                    temp.index.insert(units(key), temp.entries.len());
                    temp.entries.push((key.copy(budget)?, value));
                }
            }
            Some(_) => return Err(StageError::Invalid(std::borrow::Cow::Borrowed("trigger-temp-vars"))),
        }
        self.temp = Some(temp);
        Ok(())
    }

    /// The `chatVariables` snapshot of the live streaming row's parser context (`captureVariables`,
    /// `src/lib/ChatScreens/DefaultChatScreen.svelte:1122-1131`): the template's defaults, then the character's, then
    /// every `scriptstate` entry as `String(value)` under its key without one leading `$`, a later entry replacing an
    /// earlier one. A `scriptstate` that is not an object reads as empty.
    pub fn snapshot(&mut self, scriptstate: &Value, character_defaults: &Value, template_defaults: &Value, budget: &Budget)
        -> Result<(), StageError> {
        let mut snapshot = HashMap::new();
        for (key, value) in key_values(template_defaults, budget)?.into_iter().chain(key_values(character_defaults, budget)?) {
            snapshot.insert(key, crate::js::text(&value, budget)?);
        }
        if let Value::Object(entries) = scriptstate {
            for (key, value) in entries.as_slice() {
                budget.work(1)?;
                let mut key = units(key);
                if key.first() == Some(&u16::from(b'$')) { key.remove(0); }
                snapshot.insert(key, value.to_text(budget)?);
            }
        }
        self.snapshot = Some(snapshot);
        Ok(())
    }

    /// Whether the run writes `tempVars` instead of chat variables.
    pub fn is_display(&self) -> bool { self.temp.is_some() }

    /// `setVar` in a display run: `tempVars[key] = value` unless it already holds that value by strict equality.
    pub fn set_temp(&mut self, key: &Text, value: Var, budget: &Budget) -> Result<bool, StageError> {
        let units = units(key);
        budget.work(units.len().saturating_add(1))?;
        let temp = self.temp.as_mut().ok_or(StageError::Invalid(std::borrow::Cow::Borrowed("trigger-temp-vars")))?;
        match temp.index.get(&units) {
            Some(&at) => {
                if identical(&temp.entries[at].1, &value) { return Ok(false); }
                temp.entries[at].1 = value;
            }
            None => {
                // An absent key reads as `undefined`.
                if matches!(value.value, Value::Undefined) { return Ok(false); }
                temp.index.insert(units, temp.entries.len());
                temp.entries.push((key.copy(budget)?, value));
            }
        }
        Ok(true)
    }

    /// The request's `tempVars` object as the run left it, when the request supplied one.
    pub fn temp_object(&self, budget: &Budget) -> Result<Option<Value>, StageError> {
        let Some(temp) = self.temp.as_ref().filter(|temp| temp.supplied) else { return Ok(None) };
        let mut object = Value::Object(risunest_ir::budget::OwnedVec::new(budget)?);
        for (key, value) in &temp.entries {
            object.define(key.copy(budget)?, copy_value(&value.value, budget)?, budget)?;
        }
        Ok(Some(object))
    }

    /// `access.setVariable(key, value)`: buffers the write and returns whether it differs, by strict equality, from
    /// the pending value, or the stored one when none is pending.
    pub fn set(&mut self, key: &[u16], value: Var, budget: &Budget) -> Result<bool, StageError> {
        budget.work(key.len().saturating_add(1))?;
        let same = match self.pending.get(key) {
            Some(current) => identical(current, &value),
            // A stored array or object is never the value being written.
            None => match self.stored.get(key) {
                None => matches!(value.value, Value::Undefined),
                Some(stored) => strict(stored, &value.value),
            },
        };
        if same { return Ok(false); }
        self.pending.insert(key.to_vec(), value);
        Ok(true)
    }
}

/// One invocation's `localVarScopes[last]`: values by indent, then key.
#[derive(Debug, Default)]
pub(crate) struct Locals {
    scopes: BTreeMap<u32, HashMap<Vec<u16>, Var>>,
}

impl Locals {
    // `scope[key] !== undefined` also finds an inherited `Object.prototype` member on every scope object.
    fn inherited(&self, key: &[u16], indent: u32) -> Result<(), StageError> {
        if object_prototype_key(key) && self.scopes.range(..=indent).next().is_some() { return Err(unsupported("trigger-local-key")); }
        Ok(())
    }

    /// `getLocalVar(key)` from `indent` down to 0.
    pub fn get(&self, key: &[u16], indent: u32, budget: &Budget) -> Result<Option<&Var>, StageError> {
        self.inherited(key, indent)?;
        for (_, scope) in self.scopes.range(..=indent).rev() {
            budget.work(1)?;
            if let Some(value) = scope.get(key) { return Ok(Some(value)); }
        }
        Ok(None)
    }

    /// Every key `getLocalVar` finds from `indent` down to 0, once, with the value of the innermost scope that holds it,
    /// in key order.
    pub fn visible(&self, indent: u32, budget: &Budget) -> Result<Vec<(&[u16], &Var)>, StageError> {
        let mut found: BTreeMap<&[u16], &Var> = BTreeMap::new();
        for (_, scope) in self.scopes.range(..=indent).rev() {
            for (key, value) in scope {
                budget.work(1)?;
                found.entry(key.as_slice()).or_insert(value);
            }
        }
        Ok(found.into_iter().collect())
    }

    /// `setLocalVar(key, value, indent)`: the nearest scope at or below `indent` that holds `key`, else `indent`.
    pub fn set(&mut self, key: &[u16], value: Var, indent: u32, budget: &Budget) -> Result<bool, StageError> {
        if object_prototype_key(key) { return Err(unsupported("trigger-local-key")); }
        let value = match value.value { Value::Undefined | Value::Null => Var::text(literal("null", budget)?), _ => value };
        let mut target = indent;
        for (at, scope) in self.scopes.range(..=indent).rev() {
            budget.work(1)?;
            if scope.contains_key(key) { target = *at; break; }
        }
        let scope = self.scopes.entry(target).or_default();
        if scope.get(key).is_some_and(|current| identical(current, &value)) { return Ok(false); }
        scope.insert(key.to_vec(), value);
        Ok(true)
    }

    /// `clearLocalVarsAtIndent(indent)`: every scope at `indent` or deeper.
    pub fn clear_from(&mut self, indent: u32) {
        let _ = self.scopes.split_off(&indent);
    }
}
