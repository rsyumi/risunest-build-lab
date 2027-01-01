//! Engine selection and the `PatternEngine` adapter.
//!
//! Every pattern compiles on the regress fork, which parses JavaScript syntax and backtracks the way V8 does, and
//! runs on UTF-16 units. A pattern in the subset of [`crate::safe_ir`] also has a plan for the `regex` crate, which runs
//! `test` and `replace` on a text, and takes over a search of units that the general engine does not end soon.

use crate::replacement::{tokenize, UnitMatch};
use crate::safe_ir::{self, Replaced, SafeRegex};
use crate::script::Units16;
use regex_compat_experimental::js::{self, CompileFailure, JsRegex, MatchAbort, MatchBudget};
use risunest_ir::budget::{Budget, Charge};
use risunest_ir::profile::EngineClass;
use risunest_ir::stage::{Pattern, PatternEngine, PatternMatch, StageError};
use risunest_ir::Text;
use std::borrow::Cow;
use std::cell::{Cell, OnceCell};
use std::ops::Range;
use std::time::{Duration, Instant};

pub type Groups = Vec<Option<Range<usize>>>;

/// The `EngineClass` name of the regress fork.
pub const REGRESS: &str = "regress";

pub fn regress_engine() -> EngineClass { EngineClass::NativeRuntime(Cow::Borrowed(REGRESS)) }

/// Limits of the general engine. JavaScript has none; a rule past them fails, which the runner skips.
#[derive(Debug, Clone, Copy)]
pub struct MatchLimits {
    /// The time of one operation: a test, or every search of a replacement.
    pub time: Duration,
    /// The steps of one search.
    pub work_units: u64,
    /// The bytes that a search may hold at once.
    pub allocation_bytes: usize,
    pub lookaround_depth: usize,
    /// The steps for each unit of the input, and [`EXTRA_UNITS`] more, that the searches of one operation take before they
    /// go on with a memory of what has failed. It slows an ordinary search down and lets one end that repeats itself.
    pub patience: u64,
}

/// The time is the page's `DEFAULT_REGEX_WORKER_TIMEOUT_MS`. A loop over a group holds 100 to 400 bytes for each
/// character it can still give back, so that an ordinary rule runs over texts of several hundred thousand characters.
pub const DEFAULT_MATCH_LIMITS: MatchLimits =
    MatchLimits { time: Duration::from_secs(10), work_units: u64::MAX, allocation_bytes: 256 << 20, lookaround_depth: 256, patience: 32 };

/// Search steps between looks at the clock and charges to the run's [`Budget`], which also polls its cancellation.
const PULSE_STEPS: u64 = 4096;

/// Search steps to one unit of the run's work. The limits above bound a search, so an ordinary one leaves the work of
/// the run to its other stages.
const STEPS_PER_WORK: u64 = 64;

/// The steps for each unit of the input, and [`EXTRA_UNITS`] more, that a search takes on the general engine before the
/// plan of its pattern takes over, which has to read the input as UTF-8 first. An ordinary search takes a few. [`SafeRegex::patience`] can ask for more.
const PATIENCE: u64 = 64;
const EXTRA_UNITS: u64 = 1024;

/// The bytes that the memory of an operation holds at most, and those that it takes from the run at once.
const MEMO_BYTES: usize = 16 << 20;
const MEMO_BLOCK: usize = 64 << 10;

/// The name of the limit that [`MatchLimits::time`] sets.
pub(crate) const OUT_OF_TIME: &str = "regex-deadline";
const OUT_OF_STEPS: &str = "regex-work";
const OUT_OF_MEMORY: &str = "regex-allocation";

/// Size limits on a pattern before and after it compiles. Compilation takes no budget, so these bound its time,
/// stack and memory instead. JavaScript runs a pattern past them, so a pattern past them is declined. The defaults
/// assume a stage thread with at least an 8 MiB stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompileLimits {
    pub max_pattern_units: usize,
    /// [`alternation_depth`]: the fork compiles through passes that recurse into alternations. A debug build
    /// overflows a 1 MiB stack at 1000 levels and a release build between 3000 and 4000.
    pub max_alternation_depth: usize,
    pub max_compiled_bytes: usize,
}

pub const DEFAULT_COMPILE_LIMITS: CompileLimits =
    CompileLimits { max_pattern_units: 1 << 18, max_alternation_depth: 512, max_compiled_bytes: 32 << 20 };

/// The deepest nesting of the fork's alternation nodes: an alternation of `n` branches is a balanced tree of
/// `ceil(log2(n))` levels, on top of those of the groups inside it. Skips classes and escapes.
pub fn alternation_depth(pattern: &[u16]) -> usize {
    // The separators of each open group and the deepest closed group inside it.
    let mut open = vec![(0usize, 0usize)];
    let depth = |(separators, inner): (usize, usize)| inner + (separators + 1).next_power_of_two().ilog2() as usize;
    let (mut index, mut class) = (0, false);
    while index < pattern.len() {
        match pattern[index] {
            92 => index += 1,
            91 if !class => class = true,
            93 if class => class = false,
            40 if !class => open.push((0, 0)),
            41 if !class && open.len() > 1 => {
                let closed = depth(open.pop().expect("group"));
                let outer = open.last_mut().expect("group");
                outer.1 = outer.1.max(closed);
            }
            124 if !class => open.last_mut().expect("group").0 += 1,
            _ => {}
        }
        index += 1;
    }
    open.into_iter().rev().fold(0, |inner, (separators, closed)| depth((separators, inner.max(closed))))
}

/// Why `new RegExp(pattern, flags)` produced no pattern here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompileError {
    /// The `SyntaxError` the RegExp constructor throws.
    Syntax,
    /// JavaScript runs the pattern, but this engine does not run it with JavaScript semantics or within
    /// [`CompileLimits`].
    Unsupported(&'static str),
}

impl From<CompileFailure> for CompileError {
    fn from(failure: CompileFailure) -> Self {
        match failure {
            CompileFailure::Syntax => Self::Syntax,
            CompileFailure::Unsupported(name) => Self::Unsupported(name),
        }
    }
}

fn unsupported(name: &'static str) -> StageError { StageError::Unsupported(Cow::Borrowed(name)) }

fn abort(error: MatchAbort) -> StageError {
    match error {
        MatchAbort::Cancelled => StageError::Cancelled,
        MatchAbort::DeadlineExceeded => StageError::Limit(Cow::Borrowed(OUT_OF_TIME)),
        MatchAbort::WorkLimit => StageError::Limit(Cow::Borrowed(OUT_OF_STEPS)),
        MatchAbort::AllocationBudget | MatchAbort::AllocationFailure => StageError::Limit(Cow::Borrowed(OUT_OF_MEMORY)),
        MatchAbort::LookaroundDepth => StageError::Limit(Cow::Borrowed("regex-lookaround-depth")),
    }
}

/// Whether a search ran out of [`MatchLimits::time`], so that the same one would cost that time again. The other limits
/// end a search early.
pub(crate) fn ran_out_of_time(error: &StageError) -> bool { matches!(error, StageError::Limit(name) if name == OUT_OF_TIME) }

/// The room of a memory, charged to the run that it belongs to. Three times as much stays free, for the results of the rule.
fn room(budget: &Budget) -> js::Room {
    let budget = budget.clone();
    let mut held: Vec<Charge> = Vec::new();
    Box::new(move |bytes| {
        let blocks = bytes.div_ceil(MEMO_BLOCK);
        held.truncate(blocks);
        let free = || budget.limits().max_owned_bytes.saturating_sub(budget.owned_bytes());
        while bytes <= MEMO_BYTES && held.len() < blocks && free() >= (3 * held.len() + 4) * MEMO_BLOCK {
            match budget.reserve_owned(MEMO_BLOCK) { Ok(charge) => held.push(charge), Err(_) => break }
        }
        held.len() == blocks
    })
}

/// What the searches of one operation have found out about its text.
#[derive(Debug, Default)]
struct Learnt {
    /// Their steps without a memory.
    steps: u64,
    /// Where the last one began its last attempt.
    reached: usize,
    memo: Option<js::Memo>,
    /// A memory had no room, or the search no more with one.
    refused: bool,
}

/// `AdvanceStringIndex`.
fn advance(input: &[u16], index: usize, unicode: bool) -> usize {
    if !unicode || index + 1 >= input.len() { return index + 1; }
    if (0xd800..=0xdbff).contains(&input[index]) && (0xdc00..=0xdfff).contains(&input[index + 1]) { index + 2 } else { index + 1 }
}

/// The bytes that the first `units` units of `text` take, `None` inside a character.
fn byte_index(text: &str, units: usize) -> Option<usize> {
    let mut rest = units;
    for (at, character) in text.char_indices() {
        if rest == 0 { return Some(at); }
        rest = rest.checked_sub(character.len_utf16())?;
    }
    (rest == 0).then_some(text.len())
}

/// `new RegExp(pattern, flags)` with both engines.
#[derive(Debug)]
pub struct CompiledPattern {
    regex: JsRegex,
    safe: Option<SafeRegex>,
    global: bool,
    sticky: bool,
    unicode: bool,
    names: Vec<(Vec<u16>, usize)>,
}

impl CompiledPattern {
    /// `Syntax` is the `SyntaxError` the RegExp constructor throws.
    pub fn compile(pattern: &[u16], flags: &str) -> Result<Self, CompileFailure> {
        let regex = JsRegex::compile(pattern, flags)?;
        let names = (1..=regex.capture_count())
            .filter_map(|index| regex.capture_name(index).map(|name| (name.encode_utf16().collect(), index))).collect();
        Ok(Self {
            safe: safe_ir::compile(pattern, flags),
            global: flags.contains('g'),
            sticky: flags.contains('y'),
            unicode: regex.unicode(),
            names,
            regex,
        })
    }

    /// [`Self::compile`] within `limits`: the pattern length is checked first and the compiled size after.
    pub fn compile_bounded(pattern: &[u16], flags: &str, limits: CompileLimits) -> Result<Self, CompileError> {
        if pattern.len() > limits.max_pattern_units { return Err(CompileError::Unsupported("regex-pattern-units")); }
        if alternation_depth(pattern) > limits.max_alternation_depth { return Err(CompileError::Unsupported("regex-alternation-depth")); }
        let mut compiled = Self::compile(pattern, flags)?;
        if compiled.compiled_bytes() > limits.max_compiled_bytes { compiled.safe = None; }
        if compiled.compiled_bytes() > limits.max_compiled_bytes { return Err(CompileError::Unsupported("regex-compiled-bytes")); }
        Ok(compiled)
    }

    /// An estimate of the compiled programs and the group names.
    pub fn compiled_bytes(&self) -> usize {
        self.regex.compiled_bytes() + self.safe.as_ref().map_or(0, SafeRegex::heap_bytes) + self.names.iter().map(|(name, _)| 2 * name.len() + std::mem::size_of::<(Vec<u16>, usize)>()).sum::<usize>()
    }

    pub fn global(&self) -> bool { self.global }
    pub fn captures(&self) -> usize { self.regex.capture_count() }
    /// `(name, group)` for every named group in pattern order.
    pub fn names(&self) -> &[(Vec<u16>, usize)] { &self.names }
    pub fn has_safe_plan(&self) -> bool { self.safe.is_some() }
    /// The same pattern on the general engine alone.
    #[cfg(test)]
    pub(crate) fn without_plan(self) -> Self { Self { safe: None, ..self } }

    /// The plan and the UTF-8 view of `input`, when there are both.
    pub fn safe_for<'a>(&'a self, input: &'a Text) -> Option<(&'a SafeRegex, &'a str)> { Some((self.safe.as_ref()?, input.as_unicode()?)) }

    /// All UTF-16 inputs are supported by the general engine.
    pub fn admit(&self, _input: &[u16]) -> Result<(), StageError> { Ok(()) }

    /// `RegExpBuiltinExec` with `lastIndex` = `last_index`. JavaScript ignores it unless the pattern is global or sticky,
    /// so a caller that steps through the input with another pattern would never end: that is an error here.
    pub fn exec(&self, input: &[u16], last_index: usize, limits: MatchLimits, budget: &Budget) -> Result<Option<Groups>, StageError> {
        self.search(input, last_index, limits, Instant::now(), &mut Learnt::default(), budget)
    }

    /// [`Self::exec`] as part of the operation that began at `started` and has `learnt` about the same input.
    fn search(&self, input: &[u16], last_index: usize, limits: MatchLimits, started: Instant, learnt: &mut Learnt, budget: &Budget)
        -> Result<Option<Groups>, StageError> {
        if last_index > 0 && !self.global && !self.sticky { return Err(StageError::Invalid(Cow::Borrowed("regex-last-index"))); }
        if last_index > input.len() { return Ok(None); }
        learnt.reached = 0;
        // Under `u` an index between the two units of a character stands for that character.
        let last_index = if self.unicode && last_index > 0 && advance(input, last_index - 1, true) > last_index { last_index - 1 } else { last_index };
        if learnt.memo.is_none() {
            let steps = |patience: u64| patience.saturating_mul(input.len() as u64 + EXTRA_UNITS);
            let plan = self.safe.as_ref().filter(|safe| safe.may_take_over(input.len()));
            let steps = match plan {
                Some(safe) => steps(PATIENCE.max(safe.patience())),
                None if learnt.refused => u64::MAX,
                None => steps(limits.patience).saturating_sub(learnt.steps),
            };
            let patient = MatchLimits { work_units: limits.work_units.min(steps), ..limits };
            let found = self.backtrack(input, last_index, patient, started, learnt, budget);
            let Err(StageError::Limit(name)) = &found else { return found };
            let impatient = name == OUT_OF_STEPS && patient.work_units < limits.work_units;
            if !impatient && name != OUT_OF_MEMORY { return found; }
            if let Some(safe) = plan {
                if let Some(found) = Self::search_plan(safe, input, last_index, budget)? { return Ok(found); }
            }
            if !impatient { return found; }
            if !learnt.refused { learnt.memo = self.regex.memo(input.len(), room(budget)); }
        }
        // All attempts in front of the last one have failed.
        let last_index = last_index.max(learnt.reached);
        if learnt.memo.is_some() {
            let found = self.backtrack(input, last_index, limits, started, learnt, budget);
            // Its notes lie among what the search holds, which can be too much only for that.
            if !matches!(&found, Err(StageError::Limit(name)) if name == OUT_OF_MEMORY) { return found; }
        }
        let last_index = last_index.max(learnt.reached);
        *learnt = Learnt { refused: true, ..Learnt::default() };
        self.backtrack(input, last_index, limits, started, learnt, budget)
    }

    /// [`Self::search`] by the plan, `None` when that does not serve this input or index.
    pub(crate) fn search_plan(safe: &SafeRegex, input: &[u16], last_index: usize, budget: &Budget) -> Result<Option<Option<Groups>>, StageError> {
        budget.work(input.len())?;
        // A unit takes at most three bytes.
        let _text = budget.reserve_owned(3 * input.len())?;
        let Ok(text) = String::from_utf16(input) else { return Ok(None) };
        let Some(found) = byte_index(&text, last_index).and_then(|start| safe.find_from(&text, start)) else { return Ok(None) };
        Ok(Some(found.map(|groups| {
            let start = groups[0].as_ref().map_or(0, |whole| whole.start);
            let units = |bytes: Range<usize>| text[bytes].encode_utf16().count();
            let before = units(0..start);
            groups.into_iter().map(|group| group.map(|group| before + units(start..group.start)..before + units(start..group.end))).collect()
        })))
    }

    /// [`Self::search`] by the general engine, with the memory where there is one.
    fn backtrack(&self, input: &[u16], last_index: usize, limits: MatchLimits, started: Instant, learnt: &mut Learnt, budget: &Budget)
        -> Result<Option<Groups>, StageError> {
        budget.check()?;
        let late = || started.elapsed() >= limits.time;
        if late() { return Err(abort(MatchAbort::DeadlineExceeded)); }
        // The search charges the run's budget as it goes, so cancellation and the run's work limit stop it within
        // one pulse rather than at its own limit.
        let charged = Cell::new(0u64);
        let failure: Cell<Option<StageError>> = Cell::new(None);
        let work = |steps: u64| budget.work(usize::try_from(steps / STEPS_PER_WORK).unwrap_or(usize::MAX));
        let pulse = |steps: u64| {
            let result = if steps - charged.get() >= PULSE_STEPS {
                let charge = work(steps - charged.replace(steps));
                if charge.is_ok() && late() { failure.set(Some(abort(MatchAbort::DeadlineExceeded))); return false; }
                charge
            } else { budget.check() };
            result.map_err(|error| failure.set(Some(error.into()))).is_ok()
        };
        let search = js::MatchLimits { work_units: limits.work_units, allocation_bytes: limits.allocation_bytes, lookaround_depth: limits.lookaround_depth };
        let mut control = MatchBudget::new(search, None, None).with_pulse(&pulse);
        // A sticky search tries `lastIndex` only.
        let found = match &mut learnt.memo {
            Some(memo) => self.regex.find_with_memo(input, last_index, self.sticky, memo, &mut control),
            None if self.sticky => self.regex.find_at(input, last_index, &mut control),
            None => self.regex.find_from(input, last_index, &mut control),
        };
        learnt.steps = learnt.steps.saturating_add(control.usage().work_units);
        learnt.reached = control.reached();
        let found = match (found, failure.take()) {
            (Ok(found), _) => found,
            (Err(MatchAbort::Cancelled), Some(error)) => return Err(error),
            (Err(error), _) => return Err(abort(error)),
        };
        work((control.usage().work_units - charged.get()).max(STEPS_PER_WORK))?;
        Ok(found.filter(|groups| !self.sticky || groups[0].as_ref().is_some_and(|whole| whole.start == last_index)))
    }

    /// The results `replace`, `match` and `matchAll` collect: one search unless the pattern is global, then every
    /// match from index 0, stepping over empty matches by code point under `u`.
    pub fn each_match(&self, input: &[u16], limits: MatchLimits, budget: &Budget,
        mut visit: impl FnMut(&Groups) -> Result<(), StageError>) -> Result<(), StageError> {
        let (started, mut last_index, mut learnt) = (Instant::now(), 0, Learnt::default());
        while let Some(groups) = self.search(input, last_index, limits, started, &mut learnt, budget)? {
            let whole = groups[0].clone().expect("whole match");
            let from = last_index;
            last_index = if whole.is_empty() { advance(input, whole.end, self.unicode) } else { whole.end };
            // As `replace` does, a match that begins before the end of the last one is passed over.
            if whole.start < from { last_index = last_index.max(from + 1); continue; }
            visit(&groups)?;
            if !self.global { break; }
        }
        Ok(())
    }

    /// `regex.test(input)` on a fresh RegExp.
    pub fn test(&self, input: &[u16], limits: MatchLimits, budget: &Budget) -> Result<bool, StageError> {
        Ok(self.exec(input, 0, limits, budget)?.is_some())
    }

    /// `input.replace(regex, template)` for a string template.
    pub fn replace(&self, input: &[u16], template: &[u16], limits: MatchLimits, budget: &Budget) -> Result<Vec<u16>, StageError> {
        Ok(self.replace_units(input, template, limits, budget)?.map_or_else(|| input.to_vec(), Units16::into_vec))
    }

    /// [`Self::replace`] into a buffer whose growth is charged to owned bytes before it is allocated, `None` when nothing
    /// matched.
    pub(crate) fn replace_units(&self, input: &[u16], template: &[u16], limits: MatchLimits, budget: &Budget)
        -> Result<Option<Units16>, StageError> {
        // Most rules of a card match nothing in a text, and a template can hold a whole image.
        let tokens = OnceCell::new();
        let max_units = budget.limits().max_text_units;
        let mut replaced = None;
        let mut next = 0;
        self.each_match(input, limits, budget, |groups| {
            let output = match &mut replaced { Some(output) => output, none => none.insert(Units16::with_capacity(input.len(), budget)?) };
            let whole = groups[0].clone().expect("whole match");
            let found = UnitMatch { input, groups, names: &self.names };
            let tokens = tokens.get_or_init(|| tokenize(template, self.captures(), !self.names.is_empty()));
            let added = whole.start - next + found.substituted_len(tokens);
            budget.work(added)?;
            if output.data.len() + added > max_units { return Err(StageError::Limit(Cow::Borrowed("text-units"))); }
            output.reserve(added, budget)?;
            output.data.extend_from_slice(&input[next..whole.start]);
            found.substitute(tokens, &mut output.data);
            next = whole.end;
            Ok(())
        })?;
        if let Some(output) = &mut replaced {
            output.reserve(input.len() - next, budget)?;
            output.data.extend_from_slice(&input[next..]);
        }
        Ok(replaced)
    }

    /// [`Self::replace`] by the plan of the pattern.
    pub fn replace_text(&self, input: &Text, template: &[u16], limits: MatchLimits, budget: &Budget) -> Result<Replaced, StageError> {
        let Some((safe, view)) = self.safe_for(input) else { return Ok(Replaced::Declined) };
        safe.replace(view, || tokenize(template, self.captures(), !self.names.is_empty()), &self.names, limits.time, budget)
    }
}

/// [`PatternEngine`] over [`CompiledPattern`].
#[derive(Debug)]
pub struct JsPatternEngine { limits: MatchLimits }

impl JsPatternEngine {
    pub fn new(limits: MatchLimits) -> Self { Self { limits } }
}

impl Default for JsPatternEngine {
    fn default() -> Self { Self::new(DEFAULT_MATCH_LIMITS) }
}

pub struct JsPattern {
    compiled: CompiledPattern,
    names: Vec<(Text, usize)>,
    limits: MatchLimits,
    /// When the last search from index 0 began.
    started: Cell<Instant>,
    /// What the searches since then have learnt about the input with this address and length.
    learnt: Cell<Learnt>,
    input: Cell<(usize, usize)>,
}

impl Pattern for JsPattern {
    fn exec_units(&self, input: &[u16], last_index: usize, budget: &Budget) -> Result<Option<PatternMatch>, StageError> {
        self.compiled.admit(input)?;
        if last_index == 0 { self.started.set(Instant::now()); }
        let here = (input.as_ptr() as usize, input.len());
        let known = self.input.replace(here) == here && last_index > 0;
        let mut learnt = Some(self.learnt.take()).filter(|_| known).unwrap_or_default();
        let found = self.compiled.search(input, last_index, self.limits, self.started.get(), &mut learnt, budget)?;
        if found.is_some() {
            // Many callers search from index 0 only, some with a pattern that they keep.
            if last_index == 0 { learnt.memo = None; }
            self.learnt.set(learnt);
        }
        Ok(found.map(|groups| PatternMatch { groups }))
    }

    fn group_names(&self) -> &[(Text, usize)] { &self.names }
}

impl PatternEngine for JsPatternEngine {
    fn compile(&mut self, source: &Text, flags: &Text, budget: &Budget) -> Result<Box<dyn Pattern + Send>, StageError> {
        budget.work(source.len_units() + flags.len_units())?;
        let flags: String = char::decode_utf16(flags.units()).map(|flag| flag.unwrap_or(char::REPLACEMENT_CHARACTER)).collect();
        let pattern: Vec<u16> = source.units().collect();
        let compiled = match CompiledPattern::compile_bounded(&pattern, &flags, DEFAULT_COMPILE_LIMITS) {
            Ok(compiled) => compiled,
            Err(CompileError::Syntax) => return Err(StageError::Invalid(Cow::Borrowed("regex-syntax"))),
            Err(CompileError::Unsupported(name)) => return Err(unsupported(name)),
        };
        let names = compiled.names.iter()
            .map(|(name, group)| Ok((Text::from_units(name, budget)?, *group))).collect::<Result<_, StageError>>()?;
        Ok(Box::new(JsPattern { compiled, names, limits: self.limits, started: Cell::new(Instant::now()),
            learnt: Cell::default(), input: Cell::default() }))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use risunest_ir::budget::Limits;
    use std::sync::{atomic::AtomicBool, Arc};

    /// Divides a short run of `a` in every way. The attempts differ in what the groups hold, so that no memory of them ends it.
    pub(crate) const RUNAWAY: &str = r"(?=a)(a*)(a*)(a*)(a*)(a*)(a*)(a*)(a*)(a*)(a*)\1\2\3\4\5\6\7\8\9\10$";

    fn units(value: &str) -> Vec<u16> { value.encode_utf16().collect() }
    pub(crate) fn budget() -> Budget {
        Budget::new(Limits { max_owned_bytes: 1 << 26, max_json_bytes: 1 << 24, max_text_units: 1 << 22, max_values: 1 << 20,
            max_depth: 64, max_work: 1 << 40 }, Arc::new(AtomicBool::new(false))).unwrap()
    }
    fn replace(pattern: &str, flags: &str, input: &[u16], template: &str) -> Vec<u16> {
        let compiled = CompiledPattern::compile(&units(pattern), flags).unwrap();
        compiled.replace(input, &units(template), DEFAULT_MATCH_LIMITS, &budget()).unwrap()
    }
    fn replace_str(pattern: &str, flags: &str, input: &str, template: &str) -> String {
        String::from_utf16(&replace(pattern, flags, &units(input), template)).unwrap()
    }

    #[test]
    fn replace_follows_global_sticky_and_empty_match_rules() {
        assert_eq!(replace_str("a", "g", "banana", "o"), "bonono");
        assert_eq!(replace_str("a", "", "banana", "o"), "bonana");
        assert_eq!(replace_str("a", "gy", "aab", "x"), "xxb");
        assert_eq!(replace_str("a", "y", "ba", "x"), "ba");
        assert_eq!(replace_str("", "g", "ab", "-"), "-a-b-");
        let pair = [0xd83d, 0xde00, 0x61];
        assert_eq!(replace("", "gu", &pair, "-"), [45, 0xd83d, 0xde00, 45, 0x61, 45]);
        assert_eq!(replace("", "g", &pair, "-"), [45, 0xd83d, 45, 0xde00, 45, 0x61, 45]);
        assert_eq!(replace_str("(?<w>b)(c)?", "g", "abc ab", "[$<w>|$2|$&|$`]"), "a[b|c|bc|a] a[b||b|abc a]");
    }

    #[test]
    fn a_word_list_of_any_usual_length_compiles_and_keeps_its_order() {
        let words = (0..5000).map(|index| format!("w{index}")).collect::<Vec<_>>().join("|");
        // The lookahead keeps the pattern on the backtracking engine, where the first listed word wins.
        let compiled = CompiledPattern::compile_bounded(&units(&format!("(?=w)(?:{words})")), "g", DEFAULT_COMPILE_LIMITS).unwrap();
        assert!(!compiled.has_safe_plan());
        let output = compiled.replace(&units("w4999 w70 x7"), &units("[$&]"), DEFAULT_MATCH_LIMITS, &budget()).unwrap();
        assert_eq!(String::from_utf16(&output).unwrap(), "[w4]999 [w7]0 x7");
    }

    #[test]
    fn legacy_ignore_case_uses_full_uppercase_canonicalization() {
        for (pattern, input, expected) in [
            ("[a-z]+", "sSſ kKK iIİı", "_ſ _K _İı"),
            ("[\\u017f\\u212a\\u0131]", "sSſ kKK iIİı", "sS_ kK_ iIİ_"),
            ("[À-ž]", "iIİıéÉ", "iI____"),
            ("ᾀ", "ᾀᾈ", "_ᾈ"),
            ("[ᾀ]", "ᾀᾈ", "_ᾈ"),
            ("(ᾀ)\\1", "ᾀᾈ ᾀᾀ", "ᾀᾈ _"),
            ("(s)\\1", "sſ sS", "sſ _"),
            ("(?i:k)", "kKK", "__K"),
            ("[^\\w]", "sſK-", "s___"),
            ("[\\W]", "sſK-", "s___"),
            ("[^\\W]", "sſK-", "_ſK-"),
            ("[\\W-z]", "sſK-z", "s____"),
        ] {
            assert_eq!(replace_str(pattern, "gi", input, "_"), expected, "{pattern}");
            let compiled = CompiledPattern::compile(&units(pattern), "gi").unwrap();
            assert!(compiled.admit(&units(input)).is_ok());
        }
        assert_eq!(replace_str("[\\W]", "giu", "sſK-", "_"), "sſK_");
        assert_eq!(replace_str("[^\\W]", "giu", "sſK-", "_"), "___-");
        assert_eq!(replace_str("(?i:[\\W])", "gu", "sſK-", "_"), "sſK_");
        assert_eq!(replace_str("[ᾀ]", "giu", "ᾀᾈ", "_"), "__");
    }

    #[test]
    fn pattern_engine_follows_exec_and_reports_names() {
        let budget = budget();
        let mut engine = JsPatternEngine::default();
        let text = |value: &str| Text::from_str(value, &budget).unwrap();
        assert!(matches!(engine.compile(&text("("), &text("g"), &budget), Err(StageError::Invalid(_))));
        let nested = format!("{}a{}", "(?:".repeat(300), ")".repeat(300));
        assert!(matches!(engine.compile(&text(&nested), &text("v"), &budget), Err(StageError::Unsupported(_))));
        let global = engine.compile(&text("(?<x>a)(b)?"), &text("g"), &budget).unwrap();
        let names: Vec<_> = global.group_names().iter().map(|(name, group)| (name.units().collect::<Vec<_>>(), *group)).collect();
        assert_eq!(names, [(units("x"), 1)]);
        let input = text("aab");
        assert_eq!(global.exec(&input, 1, &budget).unwrap().unwrap().groups, [Some(1..3), Some(1..2), Some(2..3)]);
        assert_eq!(global.exec(&input, 4, &budget).unwrap(), None);
        let plain = engine.compile(&text("a"), &text(""), &budget).unwrap();
        assert_eq!(plain.exec(&input, 0, &budget).unwrap().unwrap().groups, [Some(0..1)]);
        assert_eq!(plain.exec(&input, 1, &budget).unwrap_err(), StageError::Invalid(Cow::Borrowed("regex-last-index")));
        let sticky = engine.compile(&text("b"), &text("y"), &budget).unwrap();
        assert_eq!(sticky.exec(&input, 1, &budget).unwrap(), None);
        assert_eq!(sticky.exec(&input, 2, &budget).unwrap().unwrap().groups, [Some(2..3)]);
        // Under `u` an index inside a character is the one of the character.
        let unicode = engine.compile(&text("(?=.)."), &text("gu"), &budget).unwrap();
        assert_eq!(unicode.exec(&text("a😀b"), 2, &budget).unwrap().unwrap().groups, [Some(1..3)]);
    }

    #[test]
    fn an_operation_ends_at_its_time_limit() {
        let budget = budget();
        let deadline = StageError::Limit(Cow::Borrowed("regex-deadline"));
        let limits = MatchLimits { time: Duration::from_millis(20), ..DEFAULT_MATCH_LIMITS };
        let runaway = CompiledPattern::compile(&units(RUNAWAY), "g").unwrap();
        assert_eq!(runaway.test(&units(&format!("{}!", "a".repeat(64))), limits, &budget).unwrap_err(), deadline);
        // The searches of one replacement share the time.
        let single = CompiledPattern::compile(&units("a"), "g").unwrap();
        let mut found = 0;
        let ended = single.each_match(&units("aa"), limits, &budget, |_| { found += 1; std::thread::sleep(limits.time); Ok(()) });
        assert_eq!((ended.unwrap_err(), found), (deadline.clone(), 1));
        let mut engine = JsPatternEngine::new(limits);
        let pattern = engine.compile(&Text::from_str("a", &budget).unwrap(), &Text::from_str("g", &budget).unwrap(), &budget).unwrap();
        assert!(pattern.exec_units(&units("aa"), 0, &budget).unwrap().is_some());
        std::thread::sleep(limits.time);
        assert_eq!(pattern.exec_units(&units("aa"), 1, &budget).unwrap_err(), deadline);
        assert!(pattern.exec_units(&units("aa"), 0, &budget).unwrap().is_some());
    }

    /// A run that may take `steps` in its searches and hold `bytes` of their memory.
    fn run(steps: u64, bytes: usize) -> (Budget, Arc<AtomicBool>) {
        let cancel = Arc::new(AtomicBool::new(false));
        let limits = Limits { max_owned_bytes: bytes, max_json_bytes: 1, max_text_units: 1 << 22, max_values: 1, max_depth: 1, max_work: (steps / STEPS_PER_WORK) as usize };
        (Budget::new(limits, cancel.clone()).unwrap(), cancel)
    }

    /// Many runs of `length`, each of which is divided in every way from each of its characters, with a match behind it.
    fn repeating(length: usize) -> (CompiledPattern, Vec<u16>) {
        (CompiledPattern::compile(&units("(?=a)(?:a+)+$|x"), "g").unwrap(), units(&format!("{}x", "a".repeat(length)).repeat(1000)))
    }

    #[test]
    fn a_rule_that_repeats_its_attempts_comes_to_its_end() {
        // Some hundred steps for each character.
        let (budget, _) = run(20_000_000, 1 << 20);
        for (pattern, text, expected) in [
            ("(?=a)(?:a+)+$", "a".repeat(40_000) + "!", vec![]),
            (r"(?<!<)(?:\w+\s*)+[^\w\s]", "one two three ".repeat(3000), vec![]),
            (r"(?=\w)(?:\w+\s*)+[^\w\s]", "one two three ".repeat(3000) + ".", vec![0..42_001]),
            (r"([\w ]+\n?)+\1;", "one two\n".repeat(20) + "abab;", vec![0..165]),
        ] {
            let compiled = CompiledPattern::compile(&units(pattern), "g").unwrap();
            assert!(!compiled.has_safe_plan(), "{pattern}");
            let mut found = Vec::new();
            let ended = compiled.each_match(&units(&text), DEFAULT_MATCH_LIMITS, &budget, |groups| { found.extend(groups[0].clone()); Ok(()) });
            assert_eq!((ended, found), (Ok(()), expected), "{pattern}");
        }
    }

    #[test]
    fn the_searches_of_one_operation_share_what_they_learn() {
        // One search takes more than its patience, a million steps, or many of them together do.
        for length in [40, 12] {
            let (pattern, text) = repeating(length);
            let (budget, _) = run(20_000_000, 1 << 20);
            let mut found = 0;
            pattern.each_match(&text, DEFAULT_MATCH_LIMITS, &budget, |_| { found += 1; Ok(()) }).unwrap();
            assert_eq!(found, 1000, "{length}");
        }
        // A caller that steps through the text itself.
        let text = repeating(40).1;
        let (budget, _) = run(20_000_000, 1 << 20);
        let (source, flags) = (Text::from_str("(?=a)(?:a+)+$|x", &budget).unwrap(), Text::from_str("g", &budget).unwrap());
        let pattern = JsPatternEngine::default().compile(&source, &flags, &budget).unwrap();
        let (mut found, mut from) = (0, 0);
        while let Some(next) = pattern.exec_units(&text, from, &budget).unwrap() {
            (found, from) = (found + 1, next.groups[0].clone().unwrap().end);
            // A pattern that is searched from index 0 only keeps nothing.
            assert_eq!(budget.owned_bytes() >= MEMO_BLOCK, found > 1);
        }
        assert_eq!(found, 1000);
        // What fails in one text can match in another one of the same length.
        for from in [0, 41] { assert_eq!(pattern.exec_units(&text, from, &budget).unwrap().unwrap().groups, [Some(from + 40..from + 41)]); }
        let other = units(&"a".repeat(text.len()));
        assert_eq!(pattern.exec_units(&other, 0, &budget).unwrap().unwrap().groups, [Some(0..text.len())]);
    }

    #[test]
    fn a_search_goes_on_with_a_memory_where_it_lost_its_patience() {
        // Some sixty steps for each place, about twice the patience.
        let pattern = CompiledPattern::compile(&units("(?=a)[^;]{60}#"), "g").unwrap();
        let text = units(&format!("{};#", "a".repeat(10_000)));
        for limits in [MatchLimits { patience: u64::MAX, ..DEFAULT_MATCH_LIMITS }, DEFAULT_MATCH_LIMITS] {
            let (budget, _) = run(750_000, 1 << 20);
            assert!(!pattern.test(&text, limits, &budget).unwrap());
            assert_eq!(budget.peak_bytes() >= MEMO_BLOCK, limits.patience < u64::MAX);
        }
        // The next search of a caller that steps through the text itself can begin in front of that place.
        let text = repeating(40).1;
        let (budget, _) = run(20_000_000, 1 << 20);
        let (source, flags) = (Text::from_str("(?=a)(?:a+)+$|x", &budget).unwrap(), Text::from_str("g", &budget).unwrap());
        let pattern = JsPatternEngine::new(MatchLimits { patience: 0, ..DEFAULT_MATCH_LIMITS }).compile(&source, &flags, &budget).unwrap();
        for from in [0, 410, 41] { assert_eq!(pattern.exec_units(&text, from, &budget).unwrap().unwrap().groups, [Some(from + 40..from + 41)]); }
    }

    #[test]
    fn the_memory_of_an_operation_is_charged_to_its_run_and_given_back() {
        let limits = MatchLimits { patience: 0, ..DEFAULT_MATCH_LIMITS };
        let (pattern, text) = repeating(40);
        let runaway = (CompiledPattern::compile(&units(RUNAWAY), "g").unwrap(), units(&format!("{}!", "a".repeat(64))));
        let held = |ended: Result<(), StageError>, budget: &Budget| {
            assert!(budget.peak_bytes() >= MEMO_BLOCK);
            assert!(budget.owned_bytes() < MEMO_BLOCK);
            ended
        };
        let (budget, _) = run(1 << 30, 1 << 20);
        assert_eq!(held(pattern.each_match(&text, limits, &budget, |_| { assert!(budget.owned_bytes() >= MEMO_BLOCK); Ok(()) }), &budget), Ok(()));
        let (budget, cancel) = run(1 << 30, 1 << 20);
        let stop = |_: &Groups| { cancel.store(true, std::sync::atomic::Ordering::Relaxed); Ok(()) };
        assert_eq!(held(pattern.each_match(&text, limits, &budget, stop), &budget), Err(StageError::Cancelled));
        let (budget, _) = run(1 << 30, 1 << 20);
        let ended = runaway.0.test(&runaway.1, MatchLimits { work_units: 200_000, ..limits }, &budget).map(drop);
        assert_eq!(held(ended, &budget), Err(StageError::Limit(Cow::Borrowed("regex-work"))));
        let (budget, _) = run(200_000, 1 << 20);
        assert_eq!(held(runaway.0.test(&runaway.1, limits, &budget).map(drop), &budget), Err(StageError::Limit(Cow::Borrowed("work"))));
        let (budget, _) = run(1 << 30, 1 << 20);
        let broken = std::panic::AssertUnwindSafe(|| pattern.each_match(&text, limits, &budget, |_| panic!("the caller")));
        assert!(std::panic::catch_unwind(broken).is_err());
        assert_eq!(held(Ok(()), &budget), Ok(()));
    }

    #[test]
    fn a_memory_gives_the_run_back_what_it_forgets_and_takes_no_more_than_its_share() {
        let (budget, _) = run(STEPS_PER_WORK, Budget::context_bytes() + 4 * MEMO_BYTES);
        let before = budget.owned_bytes();
        let mut room = room(&budget);
        for (bytes, granted, blocks) in [(1, true, 1), (MEMO_BLOCK + 1, true, 2), (5 * MEMO_BLOCK, true, 5), (MEMO_BLOCK, true, 1), (MEMO_BYTES + 1, false, 1), (MEMO_BYTES, true, MEMO_BYTES / MEMO_BLOCK)] {
            assert_eq!(room(bytes), granted, "{bytes}");
            assert_eq!(budget.owned_bytes() - before, blocks * MEMO_BLOCK, "{bytes}");
        }
        let other = budget.reserve_owned(MEMO_BLOCK).unwrap();
        assert!(room(MEMO_BLOCK) && !room(MEMO_BYTES));
        drop((room, other));
        assert_eq!(budget.owned_bytes(), before);
    }

    #[test]
    fn a_search_that_holds_too_much_with_a_memory_goes_on_without_it() {
        let pattern = CompiledPattern::compile(&units("(?=a)(?:a|b)*"), "g").unwrap();
        let text = units(&"ab".repeat(1000));
        let search = |patience: u64, allocation_bytes: usize| pattern.test(&text, MatchLimits { patience, allocation_bytes, ..DEFAULT_MATCH_LIMITS }, &budget());
        let mut bytes = 4096;
        while search(u64::MAX, bytes).is_err() {
            assert!(search(0, bytes).is_err());
            bytes += bytes / 4;
        }
        for _ in 0..8 {
            assert_eq!(search(0, bytes), Ok(true), "{bytes}");
            bytes += bytes / 4;
        }
    }

    #[test]
    fn a_run_without_room_searches_without_a_memory() {
        let limits = MatchLimits { patience: 0, ..DEFAULT_MATCH_LIMITS };
        let pattern = CompiledPattern::compile(&units("(?=a)(?:a+)+$|x"), "g").unwrap();
        let text = units(&format!("{}x", "a".repeat(12)).repeat(20));
        let peak = |bytes: usize| {
            let (budget, _) = run(1 << 30, Budget::context_bytes() + bytes);
            assert_eq!(pattern.replace(&text, &units("-"), limits, &budget).unwrap(), units(&format!("{}-", "a".repeat(12)).repeat(20)));
            budget.peak_bytes()
        };
        assert!(peak(4 * MEMO_BLOCK) > MEMO_BLOCK);
        assert!(peak(4 * MEMO_BLOCK - 1) < MEMO_BLOCK);
        // More to remember than there is room for.
        let pattern = CompiledPattern::compile(&units(r"(?=\w)(?:\w+\s*)+(?:\w+\s*)+[^\w\s]"), "g").unwrap();
        let text = units(&"one two three ".repeat(6000));
        let peak = [8, 4].map(|blocks| {
            let (budget, _) = run(1 << 30, Budget::context_bytes() + blocks * MEMO_BLOCK);
            assert!(!pattern.test(&text, limits, &budget).unwrap());
            assert!(budget.owned_bytes() < MEMO_BLOCK);
            budget.peak_bytes() / MEMO_BLOCK
        });
        assert_eq!(peak, [2, 1]);
    }

    #[test]
    fn a_backreference_does_not_match_half_of_a_character() {
        // The group holds the same unit that the character begins with.
        let text = [0xd83d, 0x2d, 0xd83d, 0xde00, 0x2d, 0xd83d];
        assert_eq!(replace(r"(\ud83d)-\1", "gu", &text, "$1"), text);
        assert_eq!(replace(r"(\ud83d)-\1", "gu", &text[..3], "$1"), [0xd83d]);
        assert_eq!(replace(r"(\ud83d)-\1", "g", &text, "$1"), [0xd83d, 0xde00, 0x2d, 0xd83d]);
    }

    #[test]
    fn a_match_that_begins_before_the_end_of_the_last_one_is_passed_over() {
        // An engine that matches half of a character, which the next search goes back over.
        let halves = CompiledPattern { regex: JsRegex::compile(&units("."), "g").unwrap(), ..CompiledPattern::compile(&units("(?=.)."), "gu").unwrap() };
        assert_eq!(halves.replace(&[0xd83d, 0xde00, 0x61], &units("_"), DEFAULT_MATCH_LIMITS, &budget()).unwrap(), [0x5f, 0xde00, 0x5f]);
    }

    #[test]
    fn a_long_search_leaves_the_work_of_the_run_to_the_other_stages() {
        let budget = Budget::new(Limits { max_owned_bytes: 1 << 26, max_json_bytes: 1 << 24, max_text_units: 1 << 22, max_values: 1 << 20,
            max_depth: 64, max_work: 60_000 }, Arc::new(AtomicBool::new(false))).unwrap();
        let text = format!("<b>{}</b>", "ab\n".repeat(20_000));
        let rule = CompiledPattern::compile(&units("<b>(.|\\n)*?</b>"), "g").unwrap();
        assert!(rule.test(&units(&text), DEFAULT_MATCH_LIMITS, &budget).unwrap());
    }

    #[test]
    fn sticky_search_tries_last_index_only() {
        let budget = budget();
        let limits = MatchLimits { work_units: 1_000_000, ..DEFAULT_MATCH_LIMITS };
        let sticky = CompiledPattern::compile(&units("a.*b"), "y").unwrap();
        // Trying every start would cost about n * n / 2 steps; the one attempt costs a few steps per unit.
        for size in [8192usize, 65536] { assert_eq!(sticky.exec(&vec![97; size], 0, limits, &budget).unwrap(), None, "{size}"); }
        assert_eq!(sticky.exec(&units("xab"), 1, limits, &budget).unwrap(), Some(vec![Some(1..3)]));
        assert_eq!(sticky.exec(&units("xab"), 0, limits, &budget).unwrap(), None);
    }

    fn best<T>(runs: usize, mut work: impl FnMut() -> T) -> f64 {
        (0..runs).map(|_| {
            let start = std::time::Instant::now();
            std::hint::black_box(work());
            start.elapsed().as_secs_f64() * 1e6
        }).fold(f64::INFINITY, f64::min)
    }

    /// Times the UTF-16 copies around a general-engine search against the searches themselves, in microseconds.
    /// Run with `cargo test --release -p risunest-regex utf16_boundary_cost -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn utf16_boundary_cost() {
        let budget = Budget::new(Limits { max_owned_bytes: 1 << 31, max_json_bytes: 1 << 24, max_text_units: 1 << 24, max_values: 1 << 20,
            max_depth: 64, max_work: 1 << 50 }, Arc::new(AtomicBool::new(false))).unwrap();
        let limits = MatchLimits { allocation_bytes: 1 << 34, ..DEFAULT_MATCH_LIMITS };
        let compile = |pattern: &str, flags: &str| CompiledPattern::compile(&units(pattern), flags).unwrap();
        let (literal, class, word) = (compile("zqx", "g"), compile("\\[([^\\]]*)\\]", "g"), compile("fox", "g"));
        let template = units("cat");
        // `unpulsed` is the literal miss without the budget pulse; `std` is `String::from_utf16`, for reference.
        println!("units utf8-bytes | collect from_units std | regress: literal-miss unpulsed class-miss replace | safe: literal-miss replace");
        for (target, runs) in [(1usize << 10, 200), (1 << 16, 50), (1 << 20, 10), (1 << 23, 3)] {
            let mut source = String::new();
            let mut count = 0;
            for character in "The quick fox 안녕하세요 jumps 😀 over, ".chars().cycle() {
                if count + character.len_utf16() > target { break; }
                count += character.len_utf16();
                source.push(character);
            }
            let text = Text::from_str(&source, &budget).unwrap();
            let data: Vec<u16> = text.units().collect();
            let (literal_safe, view) = literal.safe_for(&text).unwrap();
            println!("{count} {} | {:.1} {:.1} {:.1} | {:.1} {:.1} {:.1} {:.1} | {:.1} {:.1}", source.len(),
                best(runs, || text.units().collect::<Vec<u16>>()),
                best(runs, || Text::from_units(&data, &budget).unwrap()),
                best(runs, || String::from_utf16(&data).unwrap()),
                best(runs, || literal.test(&data, limits, &budget).unwrap()),
                best(runs, || literal.regex.find_from(&data, 0, &mut MatchBudget::new(js::MatchLimits { work_units: 1 << 40, allocation_bytes: 1 << 34, lookaround_depth: 256 }, None, None)).unwrap()),
                best(runs, || class.test(&data, limits, &budget).unwrap()),
                best(runs, || word.replace(&data, &template, limits, &budget).unwrap()),
                best(runs, || literal_safe.is_match(view)),
                best(runs, || word.replace_text(&text, &template, limits, &budget).unwrap()));
        }
    }
}
