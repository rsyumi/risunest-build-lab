//! What the engine finds for a seed without a memory, as one number for each search, so that another build of it can be
//! compared. Only this file and `cases.rs` are compiled for an older engine, which may not know of a memory yet.

use crate::cases::{case, Case, Rng, SHORT};
use regex_compat_experimental::js::{self, JsRegex, MatchBudget};
use risunest_ir::budget::{Budget, Limits};
use risunest_regex::engine::{CompiledPattern, Groups, MatchLimits, DEFAULT_MATCH_LIMITS};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::Duration;

/// The result of a search that takes too long to compare it.
pub const UNKNOWN: u32 = 0;
pub const TEMPLATE: &str = "[$&|$1]";

/// A case with the searches in each of its texts, as start and sticky.
pub struct Searches { pub case: Case, pub starts: Vec<Vec<(usize, bool)>> }

impl Searches {
    pub fn new(seed: u64) -> Self {
        let (case, mut rng) = (case(seed), Rng(!seed));
        let starts = case.texts.iter().map(|text| {
            let mut starts: Vec<usize> = if text.len() <= SHORT { (0..=text.len()).collect() } else { (0..12).map(|_| rng.below(text.len() + 1)).collect() };
            // A memory does not know the order of the searches.
            for at in (1..starts.len()).rev() { starts.swap(at, rng.below(at + 1)); }
            starts.into_iter().map(|start| (start, rng.one_in(3))).collect()
        }).collect();
        Self { case, starts }
    }
}

pub fn budget() -> Budget {
    Budget::new(Limits { max_owned_bytes: 1 << 28, max_json_bytes: 1, max_text_units: 1 << 22, max_values: 1, max_depth: 1, max_work: usize::MAX >> 1 },
        Default::default()).unwrap()
}

pub fn number(value: &impl Hash) -> u32 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish() as u32 | 1
}

pub fn limited(steps: u64) -> MatchBudget<'static> {
    MatchBudget::new(js::MatchLimits { work_units: steps, allocation_bytes: 1 << 27, lookaround_depth: 64 }, None, None)
}

pub fn find(regex: &JsRegex, text: &[u16], start: usize, sticky: bool, steps: u64) -> Option<Option<Groups>> {
    let budget = &mut limited(steps);
    if sticky { regex.find_at(text, start, budget) } else { regex.find_from(text, start, budget) }.ok()
}

/// A replacement of all matches, `None` past a limit or where the engine panics.
pub fn replace(pattern: &CompiledPattern, text: &[u16], limits: MatchLimits) -> Option<Vec<u16>> {
    let template: Vec<u16> = TEMPLATE.encode_utf16().collect();
    catch_unwind(AssertUnwindSafe(|| pattern.replace(text, &template, limits, &budget()).ok())).ok().flatten()
}

/// The pattern for searches and the one for replacements, `None` where it is not accepted.
pub fn compile(case: &Case) -> Option<(JsRegex, CompiledPattern)> {
    JsRegex::compile(&case.pattern, &case.flags).ok().zip(CompiledPattern::compile(&case.pattern, &format!("{}g", case.flags)).ok())
}

/// The searches in each text, each followed by the replacement.
pub fn results(seed: u64, steps: u64) -> Vec<u32> {
    let Searches { case, starts } = Searches::new(seed);
    let Some((regex, global)) = compile(&case) else { return Vec::new() };
    let limits = MatchLimits { work_units: steps, time: Duration::from_secs(2), ..DEFAULT_MATCH_LIMITS };
    let found = |found: Option<Option<Groups>>| found.map_or(UNKNOWN, |found| number(&found));
    let mut numbers = Vec::new();
    for (text, starts) in case.texts.iter().zip(starts) {
        numbers.extend(starts.into_iter().map(|(start, sticky)| found(find(&regex, text, start, sticky, steps))));
        numbers.push(replace(&global, text, limits).map_or(UNKNOWN, |replaced| number(&replaced)));
    }
    numbers
}

/// Writes the results of the seeds to a file, each after their count. Run by `benchmarks/rust-regex-compat/attempts.mjs`.
#[test]
#[ignore]
fn record() {
    let [first, count, steps] = ["ATTEMPTS_FIRST", "ATTEMPTS_COUNT", "ATTEMPTS_STEPS"].map(|name| std::env::var(name).unwrap().parse::<u64>().unwrap());
    std::panic::set_hook(Box::new(|_| {}));
    let mut file = Vec::new();
    for seed in first..first + count {
        let results = results(seed, steps);
        file.extend((results.len() as u32).to_le_bytes());
        file.extend(results.iter().flat_map(|number| number.to_le_bytes()));
    }
    std::fs::write(std::env::var_os("ATTEMPTS_BASE").unwrap(), file).unwrap();
}
