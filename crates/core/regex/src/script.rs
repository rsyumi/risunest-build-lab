//! `customscript` fields, ordering and `ableFlag`.

use crate::cache::Compiled;
use crate::flags;
use risunest_ir::budget::{Budget, Charge, Error};
use risunest_ir::stage::{ScriptMode, StageError};
use risunest_ir::{Text, Value};
use std::ops::Deref;
use std::sync::Arc;

/// The `ScriptMode` string TS compares `customscript.type` with.
pub fn mode_name(mode: ScriptMode) -> &'static str {
    match mode {
        ScriptMode::EditInput => "editinput",
        ScriptMode::EditOutput => "editoutput",
        ScriptMode::EditProcess => "editprocess",
        ScriptMode::EditDisplay => "editdisplay",
    }
}

pub fn parse_mode(value: &Text) -> Option<ScriptMode> {
    [ScriptMode::EditInput, ScriptMode::EditOutput, ScriptMode::EditProcess, ScriptMode::EditDisplay]
        .into_iter().find(|mode| value.equals_ascii(mode_name(*mode).as_bytes()))
}

/// One stored `customscript` entry.
#[derive(Debug)]
pub struct CustomScript {
    /// `in`.
    pub pattern: Text,
    /// `out`.
    pub replacement: Text,
    /// `type`; `None` for a value that is not a `ScriptMode`, which no mode runs.
    pub mode: Option<ScriptMode>,
    /// `flag`; empty when absent, which every TS reader treats alike.
    pub flag: Text,
    /// `ableFlag`, as its truthiness.
    pub able_flag: bool,
}

impl CustomScript {
    pub fn new(pattern: Text, replacement: Text, mode: Option<ScriptMode>, flag: Text, able_flag: bool) -> Self {
        Self { pattern, replacement, mode, flag, able_flag }
    }

    /// Reads a stored `customscript` entry. `in`, `out` and `flag` are read as stored text ([`Value::stored_text`]),
    /// and a missing or null one as empty text: `flag ?? ''` for the flag, a rule that never runs for the pattern. An
    /// entry that is not an object has no fields, so no mode runs it and it keeps its place in the list. Only the
    /// budget fails it.
    pub fn from_value(value: &Value, budget: &Budget) -> Result<Self, StageError> {
        let text = |key: &[u8]| -> Result<Text, StageError> {
            let stored = match value.get(key, budget)? { Some(field) => field.stored_text(budget)?, None => None };
            Ok(match stored { Some(text) => text, None => Text::from_str("", budget)? })
        };
        let pattern = text(b"in")?;
        let replacement = text(b"out")?;
        // `script.type === mode`: only text names a mode.
        let mode = match value.get(b"type", budget)? { Some(Value::Text(kind)) => parse_mode(kind), _ => None };
        let flag = text(b"flag")?;
        let able_flag = value.get(b"ableFlag", budget)?.is_some_and(Value::truthy);
        Ok(Self { pattern, replacement, mode, flag, able_flag })
    }
}

/// One entry of `getRegexExecutionPlan` (`src/ts/process/regexExecutionPlan.ts`), whose rule the runners of several
/// texts can share.
#[derive(Debug, Clone)]
pub struct PlanEntry {
    /// Index of the script in the list the runner was built with.
    pub source_index: usize,
    pub(crate) rule: Arc<PlanRule>,
    /// The pattern, when it was compiled for every runner.
    pub(crate) compiled: Option<Compiled>,
}

impl Deref for PlanEntry {
    type Target = PlanRule;
    fn deref(&self) -> &PlanRule { &self.rule }
}

/// What a plan entry takes from its script.
#[derive(Debug)]
pub struct PlanRule {
    /// `script.in`.
    pub pattern: Vec<u16>,
    /// `script.out` after `$n`, `{{data}}` and the trailing-newline rewrite.
    pub replacement: Vec<u16>,
    /// `script.out` as stored for an `@@emo`, which reads it; empty for any other script.
    pub out: Vec<u16>,
    /// The normalized flags, a subset of `dgimsuvy` in first-seen order.
    pub flags: String,
    pub order: f64,
    pub actions: Vec<Vec<u16>>,
    /// The `<cbs>` action: the pattern goes through CBS before each use.
    pub dynamic_pattern: bool,
}

impl PlanRule {
    pub fn has_action(&self, name: &str) -> bool { self.actions.iter().any(|action| equals(action, name)) }
}

impl PlanEntry {
    pub(crate) fn read(script: &CustomScript, source_index: usize, budget: &Budget) -> Result<Self, StageError> {
        budget.work(script.pattern.len_units() + script.replacement.len_units() + script.flag.len_units() + 1)?;
        Ok(Self { source_index, rule: Arc::new(flags::parse_rule(script, budget)?), compiled: None })
    }
}

/// `getRegexExecutionPlan(scripts, mode).entries`.
pub fn plan(scripts: &[CustomScript], mode: ScriptMode, budget: &Budget) -> Result<Vec<PlanEntry>, StageError> {
    let entries = scripts.iter().enumerate().filter(|(_, script)| script.mode == Some(mode))
        .map(|(source_index, script)| PlanEntry::read(script, source_index, budget)).collect::<Result<_, _>>()?;
    Ok(ordered(entries))
}

/// The entries of a list in the order they run.
pub(crate) fn ordered(mut entries: Vec<PlanEntry>) -> Vec<PlanEntry> {
    if entries.iter().any(|entry| entry.order != 0.0) { sort(&mut entries); }
    entries
}

/// `(left, right) => right.order - left.order || left.sourceIndex - right.sourceIndex`.
fn compare(left: &PlanEntry, right: &PlanEntry) -> f64 {
    let order = right.order - left.order;
    if order != 0.0 && !order.is_nan() { order } else { left.source_index as f64 - right.source_index as f64 }
}

/// `Array.prototype.sort` with the plan comparator. A `NaN` order (`<order x>`) makes the comparator inconsistent, so
/// the result depends on V8's TimSort; below 64 entries that is one counted run finished by binary insertion, ported
/// here. A larger plan with a `NaN` order is sorted the same way, so V8's merges can leave its rules around that one
/// in another order.
fn sort(entries: &mut Vec<PlanEntry>) {
    let length = entries.len();
    if length < 2 { return; }
    if length >= 64 && !entries.iter().any(|entry| entry.order.is_nan()) {
        entries.sort_by(|left, right| compare(left, right).partial_cmp(&0.0).expect("finite comparator"));
        return;
    }
    // CountAndMakeRun.
    let mut run = 2;
    let descending = compare(&entries[1], &entries[0]) < 0.0;
    while run < length {
        let order = compare(&entries[run], &entries[run - 1]);
        if (descending && order >= 0.0) || (!descending && order < 0.0) { break; }
        run += 1;
    }
    if descending { entries[..run].reverse(); }
    // BinaryInsertionSort(low, low + run, high).
    for start in run..length {
        let (mut left, mut right) = (0, start);
        while left < right {
            let middle = left + ((right - left) >> 1);
            if compare(&entries[start], &entries[middle]) < 0.0 { right = middle; } else { left = middle + 1; }
        }
        entries[left..=start].rotate_right(1);
    }
}

/// An owned-bytes charge that grows with what it covers; growing replaces it, so it is one charge.
#[derive(Debug)]
pub(crate) struct Held { bytes: usize, _charge: Charge }

impl Held {
    pub(crate) fn new(bytes: usize, budget: &Budget) -> Result<Self, Error> { Ok(Self { bytes, _charge: budget.reserve_owned(bytes)? }) }

    /// Covers `bytes` before they are allocated, growing by at least half when it grows.
    pub(crate) fn cover(&mut self, bytes: usize, budget: &Budget) -> Result<(), Error> {
        if bytes <= self.bytes { return Ok(()); }
        let bytes = bytes.max(self.bytes.saturating_add(self.bytes / 2));
        *self = Self::new(bytes, budget)?;
        Ok(())
    }
}

/// UTF-16 units charged to the budget while they live.
pub(crate) struct Units16 {
    pub(crate) data: Vec<u16>,
    held: Held,
}

impl Units16 {
    pub(crate) fn of(text: &Text, budget: &Budget) -> Result<Self, Error> {
        budget.work(text.len_units())?;
        let held = Held::new(text.len_units().saturating_mul(2), budget)?;
        Ok(Self { data: text.units().collect(), held })
    }

    pub(crate) fn from_vec(data: Vec<u16>, budget: &Budget) -> Result<Self, Error> {
        let held = Held::new(data.len().saturating_mul(2), budget)?;
        Ok(Self { data, held })
    }

    pub(crate) fn with_capacity(capacity: usize, budget: &Budget) -> Result<Self, Error> {
        let mut units = Self { data: Vec::new(), held: Held::new(0, budget)? };
        units.reserve(capacity, budget)?;
        Ok(units)
    }

    /// Makes room for `additional` more units, charging the grown capacity first.
    pub(crate) fn reserve(&mut self, additional: usize, budget: &Budget) -> Result<(), Error> {
        let needed = self.data.len().checked_add(additional).ok_or(Error::Limit("owned-bytes"))?;
        if needed <= self.data.capacity() { return Ok(()); }
        let target = needed.max(self.data.capacity().saturating_mul(2));
        self.held.cover(target.saturating_mul(2), budget)?;
        self.data.try_reserve_exact(target - self.data.len()).map_err(|_| Error::Allocation)
    }

    /// Appends `values`, charging their work and room.
    pub(crate) fn extend(&mut self, values: &[u16], budget: &Budget) -> Result<(), Error> {
        budget.work(values.len())?;
        self.reserve(values.len(), budget)?;
        self.data.extend_from_slice(values);
        Ok(())
    }

    pub(crate) fn into_vec(self) -> Vec<u16> { self.data }
}

pub(crate) fn ascii(value: &str) -> Vec<u16> { value.encode_utf16().collect() }

pub(crate) fn starts_with(value: &[u16], prefix: &str) -> bool {
    value.len() >= prefix.len() && value.iter().zip(prefix.bytes()).all(|(unit, byte)| *unit == byte as u16)
}

pub(crate) fn equals(value: &[u16], other: &str) -> bool { value.len() == other.len() && starts_with(value, other) }

/// `String.prototype.indexOf(needle, from)`.
pub(crate) fn find(haystack: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() { return Some(from.min(haystack.len())); }
    if needle.len() > haystack.len() { return None; }
    (from..=haystack.len() - needle.len()).find(|index| &haystack[*index..*index + needle.len()] == needle)
}

/// `String.prototype.trim`, through [`Text::trim`].
pub(crate) fn trim(value: &[u16], budget: &Budget) -> Result<Vec<u16>, StageError> {
    Ok(Text::from_units(value, budget)?.trim(budget)?.units().collect())
}

/// [`has_cbs_syntax`] on UTF-8, whose multi-byte sequences hold no ASCII byte.
pub(crate) fn has_cbs_syntax_str(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.iter().enumerate().any(|(index, byte)| match byte {
        b'{' => matches!(bytes.get(index + 1), Some(b'{' | b'#')),
        b'<' => [&b"user>"[..], b"char>", b"bot>"].iter()
            .any(|word| bytes.get(index + 1..index + 1 + word.len()).is_some_and(|slice| slice.eq_ignore_ascii_case(word))),
        _ => false,
    })
}

/// `/\{[{#]|<(?:user|char|bot)>/i`: `risuChatParser` returns any other text unchanged.
pub(crate) fn has_cbs_syntax(value: &[u16]) -> bool {
    let lower = |unit: u16| if (65..=90).contains(&unit) { unit + 32 } else { unit };
    value.iter().enumerate().any(|(index, unit)| match unit {
        123 => matches!(value.get(index + 1), Some(123 | 35)),
        60 => ["user>", "char>", "bot>"].iter().any(|word| {
            value.len() >= index + 1 + word.len()
                && value[index + 1..index + 1 + word.len()].iter().zip(word.bytes()).all(|(unit, byte)| lower(*unit) == byte as u16)
        }),
        _ => false,
    })
}
