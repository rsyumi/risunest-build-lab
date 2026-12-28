//! The regex rules of a preset, a character and modules, whose replacements can hold whole images. They stay out of the
//! records that each text parses: a record holds a reference in place of a list, and the list is prepared once for all
//! the texts that run it.

use crate::asset_lists::scratch;
use crate::render_display_cbs::history::CANCEL_POLL;
use risunest_ir::stage::{ScriptMode, StageError};
use risunest_ir::{json::parse_json, Budget, Value};
use risunest_regex::prepared::PreparedScripts;
use risunest_regex::script::CustomScript;
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use std::io;
use std::sync::{Arc, Condvar, Mutex, PoisonError};

const REFERENCE: &str = "ruleList";
/// The JSON of the rules that the records of one conversation leave out. A list past it stays in them and counts for each
/// text that parses it.
pub(crate) const MAX_BYTES: usize = 128 << 20;
/// The longest unsaved fields that keep their rules.
const UNSAVED_BYTES: usize = 1 << 20;

fn invalid() -> StageError { StageError::Invalid("rule-list".into()) }

/// The list a reference stands for, by its position.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum RuleOwner {
    /// Among those of the stored records.
    Stored(usize),
    /// Among those the page sent.
    Unsaved(usize),
}

impl RuleOwner {
    /// The value a record holds in place of the list. It is an object, which no list is.
    fn reference(self) -> Json {
        let (unsaved, position) = match self { Self::Stored(position) => (false, position), Self::Unsaved(position) => (true, position) };
        serde_json::json!({ REFERENCE: [unsaved, position] })
    }

    /// The list `value` refers to; `None` for a list the record holds itself and for any other value.
    pub(crate) fn of(value: &Value, budget: &Budget) -> Result<Option<Self>, StageError> {
        let Value::Object(_) = value else { return Ok(None) };
        let Some([Value::Bool(unsaved), Value::Number(position)]) = value.get(REFERENCE.as_bytes(), budget)?.and_then(Value::array) else { return Ok(None) };
        let position = *position as usize;
        Ok(Some(if *unsaved { Self::Unsaved(position) } else { Self::Stored(position) }))
    }
}

enum Rules { Stored(Vec<Json>), Preparing, Prepared(ScriptMode, Result<Arc<PreparedScripts>, StageError>) }

/// One list, which the records of later revisions share while its content is the same.
pub(crate) struct RuleList { content: [u8; 32], rules: Mutex<Rules>, prepared: Condvar }

/// The end of a preparation, which the other texts wait for. Without a result the list stays invalid.
struct Preparing<'a> { list: &'a RuleList, mode: ScriptMode, rules: Option<Result<Arc<PreparedScripts>, StageError>> }

impl Drop for Preparing<'_> {
    fn drop(&mut self) {
        let rules = self.rules.take().unwrap_or_else(|| Err(invalid()));
        *self.list.rules.lock().unwrap_or_else(PoisonError::into_inner) = Rules::Prepared(self.mode, rules);
        self.list.prepared.notify_all();
    }
}

impl RuleList {
    fn new(content: [u8; 32], stored: Vec<Json>) -> Self { Self { content, rules: Mutex::new(Rules::Stored(stored)), prepared: Condvar::new() } }

    /// The rules of `mode`. The first text that runs them prepares them while the others wait, and gives up the stored form,
    /// so that a list serves one mode.
    pub(crate) fn prepared(&self, mode: ScriptMode, budget: &Budget) -> Result<Arc<PreparedScripts>, StageError> {
        let mut rules = self.rules.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            match &*rules {
                Rules::Stored(_) => break,
                Rules::Preparing => budget.check()?,
                Rules::Prepared(prepared, rules) if *prepared == mode => return rules.clone(),
                Rules::Prepared(..) => return Err(invalid()),
            }
            rules = self.prepared.wait_timeout(rules, CANCEL_POLL).unwrap_or_else(PoisonError::into_inner).0;
        }
        let Rules::Stored(stored) = std::mem::replace(&mut *rules, Rules::Preparing) else { return Err(invalid()) };
        drop(rules);
        let mut preparing = Preparing { list: self, mode, rules: None };
        let prepared = prepare(stored, mode);
        preparing.rules = Some(prepared.clone());
        prepared
    }
}

// Each rule leaves its stored form as it is read, so the images are not held twice.
fn prepare(stored: Vec<Json>, mode: ScriptMode) -> Result<Arc<PreparedScripts>, StageError> {
    let budget = scratch()?;
    let scripts = stored.into_iter().map(|script| {
        let json = serde_json::to_string(&script).map_err(|_| invalid())?;
        drop(script);
        CustomScript::from_value(&parse_json(&json, &budget)?, &budget)
    });
    Ok(Arc::new(PreparedScripts::read(scripts, mode, &budget)?))
}

struct Content { hash: Sha256, bytes: usize }

impl io::Write for Content {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.hash.update(bytes);
        self.bytes = self.bytes.saturating_add(bytes.len());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

/// The places of `settings` that can hold rules: the preset's own under their root name, and those of the modules, the ones
/// that a persona embeds included.
pub(crate) fn settings_lists(settings: &mut Json) -> Vec<&mut Json> {
    let mut lists = Vec::new();
    for (name, value) in settings.as_object_mut().into_iter().flatten() {
        let records = |value| Json::as_array_mut(value).into_iter().flatten();
        match name.as_str() {
            "presetRegex" => lists.push(value),
            "modules" => lists.extend(records(value).filter_map(|module| module.get_mut("regex"))),
            "personas" => lists.extend(records(value).filter_map(|persona| persona.get_mut("embeddedModule")?.get_mut("regex"))),
            _ => {}
        }
    }
    lists
}

/// The place of `character` that can hold rules.
pub(crate) fn character_lists(character: &mut Json) -> Vec<&mut Json> { character.get_mut("customscript").into_iter().collect() }

/// Puts a reference in place of each of `lists`, up to `room` bytes of them, and adds what the references of `owner` stand
/// for to `found`. A list that is among `known` stays the one that is prepared already.
pub(crate) fn apart(lists: Vec<&mut Json>, owner: fn(usize) -> RuleOwner, known: &[Arc<RuleList>], mut room: usize, found: &mut Vec<Arc<RuleList>>)
    -> Result<(), StageError> {
    for list in lists {
        // An object could pass for a reference, and no rules are read from one.
        if list.is_object() { *list = Json::Array(Vec::new()); }
        if list.as_array().is_none_or(Vec::is_empty) { continue; }
        let mut content = Content { hash: Sha256::new(), bytes: 0 };
        serde_json::to_writer(&mut content, list).map_err(|_| invalid())?;
        if content.bytes > room { continue; }
        room -= content.bytes;
        let content: [u8; 32] = content.hash.finalize().into();
        let Json::Array(stored) = std::mem::replace(list, owner(found.len()).reference()) else { return Err(invalid()) };
        found.push(known.iter().find(|known| known.content == content).cloned()
            .unwrap_or_else(|| Arc::new(RuleList::new(content, stored))));
    }
    Ok(())
}

/// The unsaved fields `json` with a reference in place of each of the lists that `lists` finds in them, which join
/// `unsaved`. `None` leaves fields as they are that are too short to matter or that only the reader of the text can parse.
pub(crate) fn unsaved_apart(json: &str, lists: fn(&mut Json) -> Vec<&mut Json>, known: &[Arc<RuleList>], unsaved: &mut Vec<Arc<RuleList>>)
    -> Result<Option<String>, StageError> {
    if json.len() <= UNSAVED_BYTES { return Ok(None); }
    let Ok(mut fields) = serde_json::from_str::<Json>(json) else { return Ok(None) };
    apart(lists(&mut fields), RuleOwner::Unsaved, known, MAX_BYTES, unsaved)?;
    serde_json::to_string(&fields).map(Some).map_err(|_| invalid())
}

#[cfg(test)]
#[path = "rule_lists_tests.rs"]
mod tests;
