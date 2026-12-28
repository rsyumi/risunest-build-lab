//! The scripts of one stored list, prepared once for the runners of many texts.

use crate::cache::{PatternCache, PatternLimits};
use crate::directives;
use crate::runner::parses_cache_pattern;
use crate::script::{CustomScript, PlanEntry};
use risunest_ir::budget::Budget;
use risunest_ir::stage::{ScriptMode, StageError};

/// The rules a list has for one mode, with their compiled patterns.
#[derive(Debug)]
pub struct PreparedScripts {
    mode: ScriptMode,
    /// The scripts of every mode.
    len: usize,
    /// In list order.
    entries: Vec<PlanEntry>,
    /// The entries whose pattern CBS parses once more before the rules run.
    cbs: Vec<usize>,
    /// Whether a rule reads or writes what the key of a result does not hold.
    runs_again: bool,
}

impl PreparedScripts {
    /// Takes `scripts` one after another, so that a list that is read as it goes is never held in both forms.
    pub fn read(scripts: impl IntoIterator<Item = Result<CustomScript, StageError>>, mode: ScriptMode, budget: &Budget) -> Result<Self, StageError> {
        let limits = PatternLimits::default();
        // Past the room of one runner's patterns each runner compiles the rest.
        let (mut patterns, mut room) = (PatternCache::new(limits), limits.max_bytes);
        let mut prepared = Self { mode, len: 0, entries: Vec::new(), cbs: Vec::new(), runs_again: false };
        for script in scripts {
            let script = script?;
            prepared.len += 1;
            if script.mode != Some(mode) { continue; }
            let mut entry = PlanEntry::read(&script, prepared.len - 1, budget)?;
            if !entry.pattern.is_empty() && !entry.dynamic_pattern {
                let (compiled, known) = patterns.get_or_compile(&entry.pattern, &entry.flags, budget)?;
                let bytes = if known { 0 } else { compiled.as_ref().map_or(0, |compiled| compiled.compiled_bytes()) };
                if bytes <= room {
                    room -= bytes;
                    entry.compiled = Some(compiled);
                }
            }
            if parses_cache_pattern(&script) { prepared.cbs.push(prepared.entries.len()); }
            prepared.runs_again |= directives::runs_again(&entry);
            prepared.entries.push(entry);
        }
        Ok(prepared)
    }

    pub fn mode(&self) -> ScriptMode { self.mode }
    /// The number of scripts in the list, those of other modes included.
    pub fn len(&self) -> usize { self.len }
    pub fn is_empty(&self) -> bool { self.len == 0 }
    /// The rules of the mode, in list order.
    pub fn entries(&self) -> &[PlanEntry] { &self.entries }
    pub(crate) fn runs_again(&self) -> bool { self.runs_again }
    pub(crate) fn cbs_patterns(&self) -> impl Iterator<Item = &[u16]> { self.cbs.iter().map(|at| &self.entries[*at].pattern[..]) }
}
