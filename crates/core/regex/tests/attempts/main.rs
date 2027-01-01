//! Random patterns with the memory of failed attempts against the same searches without one. `cargo test` runs a few.
//! `benchmarks/rust-regex-compat/attempts.mjs` runs as many as it is told to against the engine of an older commit, and has
//! V8 judge what differs.

mod cases;
mod results;

use regex_compat_experimental::js::{JsRegex, Memo};
use results::{budget, compile, find, limited, number, replace, results, Searches, UNKNOWN};
use risunest_regex::engine::{CompiledPattern, Groups, MatchLimits, DEFAULT_MATCH_LIMITS};
use std::fmt::Write;
use std::time::Duration;

/// What a search with a memory takes at most, where the one without had an answer and where it had none.
const MOST_STEPS: u64 = 20_000_000;
const FEW_STEPS: u64 = 20_000;
/// A search that ends after these without a memory has to end with one. The other engine can end where this one does not,
/// with another result.
const PLAIN_STEPS: u64 = MOST_STEPS / 10;

#[derive(Default)]
struct Report {
    patterns: u64,
    refused: u64,
    searches: u64,
    found: u64,
    replacements: u64,
    /// Without an answer to compare with.
    unknown: u64,
    /// Searches and replacements that reach their limit only with a memory.
    limited: Vec<String>,
    /// Replacements in which a search lost its patience.
    impatient: u64,
    /// From the results of the other engine.
    differences: Vec<String>,
    /// From the same engine without a memory, where that comes to an end.
    wrong: Vec<String>,
    /// Differences from inside a character.
    inside: u64,
    /// JSON lines for V8.
    lines: String,
}

fn list(groups: &Option<Groups>) -> String {
    let Some(groups) = groups else { return "null".into() };
    let groups: Vec<String> = groups.iter().map(|group| group.as_ref().map_or("null".into(), |group| format!("[{},{}]", group.start, group.end))).collect();
    format!("[{}]", groups.join(","))
}

fn remembering(regex: &JsRegex, text: &[u16], start: usize, sticky: bool, memo: &mut Memo, steps: u64) -> Option<Option<Groups>> {
    regex.find_with_memo(text, start, sticky, memo, &mut limited(steps)).ok()
}

/// All searches of a seed against the results of another engine.
fn check(seed: u64, other: &[u32], lines: bool, report: &mut Report) {
    let Searches { case, starts } = Searches::new(seed);
    report.patterns += 1;
    let Some((regex, global)) = compile(&case) else {
        report.refused += 1;
        if !other.is_empty() { report.differences.push(format!("seed {seed} is refused")); }
        return;
    };
    if other.is_empty() { report.differences.push(format!("seed {seed} was refused")); return; }
    let mut other = other.iter().copied();
    for (text, starts) in case.texts.iter().zip(starts) {
        let row = |found: &str, replaced: &str, differs: bool| format!("{{\"seed\":{seed},\"pattern\":{:?},\"flags\":\"{}\",\"text\":{text:?},\"found\":[{found}],\"replaced\":{replaced},\"differs\":{differs}}}\n",
            case.pattern, case.flags);
        // Every third one gets so little room that it has to forget again and again.
        let most = if seed % 3 == 0 { 3000 + 700 * (seed as usize / 3 % 40) } else { 64 << 20 };
        let mut memo = regex.memo(text.len(), Box::new(move |bytes| bytes <= most));
        let mut rows = String::new();
        for (start, sticky) in starts {
            let expected = other.next().unwrap();
            let Some(memo) = &mut memo else { continue };
            let found = remembering(&regex, text, start, sticky, memo, if expected == UNKNOWN { FEW_STEPS } else { MOST_STEPS });
            report.searches += 1;
            report.unknown += u64::from(expected == UNKNOWN);
            let Some(found) = found else {
                if expected == UNKNOWN { continue; }
                if find(&regex, text, start, sticky, PLAIN_STEPS).is_none() { report.unknown += 1; continue; }
                report.limited.push(format!("seed {seed} start {start} sticky {sticky} in {} units", text.len()));
                continue;
            };
            report.found += u64::from(found.is_some());
            let inside = case.unicode && start > 0 && start < text.len() && (0xd800..0xdc00).contains(&text[start - 1]) && (0xdc00..0xe000).contains(&text[start]);
            let result = format!("[{start},{sticky},{}]", list(&found));
            if expected != UNKNOWN && number(&found) != expected {
                let name = format!("seed {seed} start {start} sticky {sticky}: {}", list(&found));
                if find(&regex, text, start, sticky, MOST_STEPS).is_some_and(|plain| plain != found) { report.wrong.push(name.clone()); }
                report.differences.push(name);
                // V8 begins a search from inside a character at the character.
                if inside { report.inside += 1; } else { report.lines += &row(&result, "null", true); }
            }
            if !inside { write!(rows, "{}{result}", if rows.is_empty() { "" } else { "," }).unwrap(); }
        }
        let expected = other.next().unwrap();
        let limits = MatchLimits { time: Duration::from_secs(60), work_units: if expected == UNKNOWN { FEW_STEPS } else { MOST_STEPS }, ..DEFAULT_MATCH_LIMITS };
        let mut replaced = String::from("null");
        for patience in [0, 1, limits.patience] {
            report.replacements += 1;
            report.unknown += u64::from(expected == UNKNOWN);
            let Some(output) = replace(&global, text, MatchLimits { patience, ..limits }) else {
                if expected == UNKNOWN { continue; }
                if replace(&global, text, MatchLimits { patience: u64::MAX, work_units: PLAIN_STEPS, ..limits }).is_none() { report.unknown += 1; continue; }
                report.limited.push(format!("seed {seed} replaced with patience {patience} in {} units", text.len()));
                continue;
            };
            replaced = format!("{output:?}");
            if expected != UNKNOWN && number(&output) != expected {
                report.differences.push(format!("seed {seed} replaced with patience {patience}: {replaced}"));
                report.lines += &row("", &replaced, true);
            }
        }
        report.impatient += u64::from(impatient(&global, text, limits));
        if lines && text.len() <= cases::SHORT { report.lines += &row(&rows, &replaced, false); }
    }
    assert!(other.next().is_none(), "seed {seed}");
}

/// Whether the normal patience is not enough for the first search of a pattern without a plan.
fn impatient(pattern: &CompiledPattern, text: &[u16], limits: MatchLimits) -> bool {
    let steps = limits.patience * (text.len() as u64 + 1024);
    !pattern.has_safe_plan() && pattern.test(text, MatchLimits { work_units: steps, ..limits }, &budget()).is_err()
}

#[test]
fn a_memory_changes_no_result() {
    let mut report = Report::default();
    for seed in 0..60 { check(seed, &results(seed, 10_000), false, &mut report); }
    assert_eq!(report.differences, Vec::<String>::new());
    assert_eq!(report.limited, Vec::<String>::new());
    assert!(report.searches > 10_000 && report.found > 1_000 && report.impatient > 0, "{} {} {}", report.searches, report.found, report.impatient);
}

/// Checks the seeds against a file of `record` and writes what V8 needs to judge them. Run by
/// `benchmarks/rust-regex-compat/attempts.mjs`.
#[test]
#[ignore]
fn compare() {
    let [first, count, every] = ["ATTEMPTS_FIRST", "ATTEMPTS_COUNT", "ATTEMPTS_V8_EVERY"].map(|name| std::env::var(name).unwrap().parse::<u64>().unwrap());
    let file = std::fs::read(std::env::var_os("ATTEMPTS_BASE").unwrap()).unwrap();
    let mut numbers = file.chunks_exact(4).map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()));
    let mut report = Report::default();
    for seed in first..first + count {
        let length = numbers.next().unwrap() as usize;
        let other: Vec<u32> = numbers.by_ref().take(length).collect();
        check(seed, &other, seed % every == 0, &mut report);
    }
    assert!(numbers.next().is_none());
    std::fs::write(std::env::var_os("ATTEMPTS_LINES").unwrap(), &report.lines).unwrap();
    println!("RESULT {{\"patterns\":{},\"refused\":{},\"searches\":{},\"found\":{},\"replacements\":{},\"impatient\":{},\"unknown\":{},\"inside\":{},\"limited\":{:?},\"wrong\":{:?},\"differences\":{:?}}}",
        report.patterns, report.refused, report.searches, report.found, report.replacements, report.impatient, report.unknown, report.inside, report.limited, report.wrong, report.differences);
}
