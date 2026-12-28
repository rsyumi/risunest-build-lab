//! Base64 data in a display text. An image that a rule writes into a message is one long run of letters and digits, and
//! the stages from the asset tags to the highlight placeholders only copy it, each with several bytes per character. A
//! short mark stands in for the middle of such a run, so that only the final text holds the data again.
//!
//! The mark must take every branch the run would take. A stage can tell runs apart by their first and last characters,
//! by whether they hold `+` or `/`, by their length up to a limit, and by comparing two of them with each other, which
//! only reference labels do, without their case. The longest limits are the 800 units of the thought preview and the
//! 255 of a host name. So [`KEPT`] characters stay at both ends, a mark holds the special characters of what it stands
//! for, equal contents share a mark, and a text whose contents differ only in case has none.

use crate::error::{RenderError, Result};
use crate::utils::Units;
use risunest_ir::{Budget, Text};
use std::collections::hash_map::{DefaultHasher, Entry, HashMap};
use std::hash::Hasher;
use std::ops::Range;

/// The shortest run that gets a mark.
const LONG: usize = 4096;
/// What stays of a run at each end.
const KEPT: usize = 1024;
/// The digits after the prefix of a mark, which number the contents.
const DIGITS: usize = 6;

/// What the marks of one text stand for, as ranges of its UTF-8.
#[derive(Debug)]
pub struct Held {
    /// Begins every mark and occurs nowhere else in the text, also not as hex.
    prefix: String,
    contents: Vec<(Range<usize>, String)>,
}

/// A mark found in a text, written as it is or as the hex of its bytes.
struct Mark { at: Range<usize>, content: usize, hex: bool }

fn hex(value: &str) -> impl Iterator<Item = char> + '_ {
    value.bytes().flat_map(|byte| [byte >> 4, byte & 15]).map(|digit| char::from_digit(digit as u32, 16).expect("a hex digit"))
}

/// The runs of `A-Z`, `a-z`, `0-9`, `+` and `/` that are long enough, without what stays of them.
fn long_runs(text: &[u8]) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut start = 0;
    for (at, byte) in text.iter().chain([&0]).enumerate() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/') { continue; }
        if at - start >= LONG { found.push(start + KEPT..at - KEPT); }
        start = at + 1;
    }
    found
}

/// Hashes `content` without its ASCII case.
fn folded_hash(content: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    let mut folded = [0; 1024];
    for chunk in content.chunks(folded.len()) {
        let folded = &mut folded[..chunk.len()];
        folded.copy_from_slice(chunk);
        folded.make_ascii_lowercase();
        hasher.write(folded);
    }
    hasher.finish()
}

/// The mark numbered `content`, with the special characters of `data` in their order as far as a pattern can tell.
fn mark(prefix: &str, content: usize, data: &[u8]) -> String {
    let special = |byte: &&u8| matches!(byte, b'+' | b'/');
    let (first, last) = (data.iter().find(special), data.iter().rev().find(special));
    let other = first.and_then(|first| data.iter().filter(special).find(|byte| *byte != first)).filter(|_| first == last);
    let mut mark = format!("{prefix}{content:0DIGITS$}");
    for byte in [first, other, last].into_iter().flatten() {
        mark.push(*byte as char);
        mark.push('x');
    }
    mark
}

impl Held {
    /// `source` with marks for its long runs, or `None` when it has none that can stand aside.
    pub fn new(source: &Text, budget: &Budget) -> Result<Option<(Text, Self)>> {
        // A text with a lone surrogate is not UTF-8 and stays as it is.
        let Some(text) = source.as_unicode().filter(|text| text.len() >= LONG) else { return Ok(None) };
        budget.work(text.len())?;
        let runs = long_runs(text.as_bytes());
        if runs.is_empty() || runs.len() >= 10usize.pow(DIGITS as u32) { return Ok(None); }
        // Only its first character is a `Q`, so no part of a mark beside other text can look like another mark.
        let prefix = (0..10_000).map(|number| format!("Qheld{number:04}"))
            .find(|prefix| !text.contains(prefix.as_str()) && !text.contains(&hex(prefix).collect::<String>()));
        let Some(prefix) = prefix else { return Ok(None) };
        let mut held = Self { prefix, contents: Vec::new() };
        let mut known = HashMap::new();
        let removed: usize = runs.iter().map(ExactSizeIterator::len).sum();
        let mut short = Text::with_capacity(text.len() - removed + runs.len() * (held.prefix.len() + DIGITS + 6), budget)?;
        let mut pos = 0;
        for run in runs {
            let data = &text.as_bytes()[run.clone()];
            let content = match known.entry(folded_hash(data)) {
                Entry::Vacant(entry) => {
                    held.contents.push((run.clone(), mark(&held.prefix, held.contents.len(), data)));
                    *entry.insert(held.contents.len() - 1)
                }
                Entry::Occupied(entry) if text.as_bytes()[held.contents[*entry.get()].0.clone()] == *data => *entry.get(),
                Entry::Occupied(_) => return Ok(None),
            };
            short.push_str(&text[pos..run.start])?;
            short.push_str(&held.contents[content].1)?;
            pos = run.end;
        }
        short.push_str(&text[pos..])?;
        Ok(Some((short, held)))
    }

    /// Whether `units` hold a mark.
    pub(crate) fn marks(&self, units: &[u16]) -> bool { crate::utils::find(units, &self.prefix, 0).is_some() }

    fn find(&self, text: &str) -> Result<Vec<Mark>> {
        const CHANGED: RenderError = RenderError::Unsupported("held-run");
        let mut found = Vec::new();
        for (at, _) in text.match_indices(&self.prefix) {
            let number: usize = text[at + self.prefix.len()..].get(..DIGITS).and_then(|digits| digits.parse().ok()).ok_or(CHANGED)?;
            let (_, mark) = self.contents.get(number).filter(|(_, mark)| text[at..].starts_with(mark)).ok_or(CHANGED)?;
            found.push(Mark { at: at..at + mark.len(), content: number, hex: false });
        }
        let prefix: String = hex(&self.prefix).collect();
        for (at, _) in text.match_indices(&prefix) {
            let digits: String = text[at + prefix.len()..].bytes().take(2 * DIGITS).skip(1).step_by(2).map(char::from).collect();
            let number: usize = digits.parse().map_err(|_| CHANGED)?;
            let (_, mark) = self.contents.get(number).filter(|(_, mark)| hex(mark).eq(text[at..].chars().take(2 * mark.len()))).ok_or(CHANGED)?;
            found.push(Mark { at: at..at + 2 * mark.len(), content: number, hex: true });
        }
        found.sort_by_key(|mark| mark.at.start);
        Ok(found)
    }

    /// `text` with what its marks stand for, from the `source` they were made of. A stage that changed a mark would have
    /// changed the run, so its text is declined.
    pub fn restore(&self, text: Text, source: &Text, budget: &Budget) -> Result<Text> {
        budget.work(text.len_units())?;
        let Some(whole) = source.as_unicode() else { return Ok(text) };
        let data = |mark: &Mark| &whole[self.contents[mark.content].0.clone()];
        let Some(short) = text.as_unicode() else {
            // The host wrote a lone surrogate. One byte for each unit keeps the positions.
            let units: Units = text.units().collect();
            let bytes: String = units.iter().map(|unit| if *unit < 0x80 { *unit as u8 as char } else { '?' }).collect();
            let marks = self.find(&bytes)?;
            let added: usize = marks.iter().map(|mark| data(mark).len() * if mark.hex { 2 } else { 1 }).sum();
            let _charge = budget.reserve_owned(2 * (units.len() + added))?;
            let (mut out, mut pos) = (Units::with_capacity(units.len() + added), 0);
            for mark in marks {
                out.extend_from_slice(&units[pos..mark.at.start]);
                if mark.hex { out.extend(hex(data(&mark)).map(|digit| digit as u16)); } else { out.extend(data(&mark).encode_utf16()); }
                pos = mark.at.end;
            }
            out.extend_from_slice(&units[pos..]);
            return Ok(Text::from_units(&out, budget)?);
        };
        let marks = self.find(short)?;
        if marks.is_empty() { return Ok(text); }
        let added: usize = marks.iter().map(|mark| data(mark).len() * if mark.hex { 2 } else { 1 }).sum();
        let mut out = Text::with_capacity(short.len() + added, budget)?;
        let mut pos = 0;
        for mark in &marks {
            out.push_str(&short[pos..mark.at.start])?;
            if mark.hex {
                for chunk in data(mark).as_bytes().chunks(4096) {
                    out.push_str(&hex(std::str::from_utf8(chunk).expect("ASCII data")).collect::<String>())?;
                }
            } else {
                out.push_str(data(mark))?;
            }
            pos = mark.at.end;
        }
        out.push_str(&short[pos..])?;
        Ok(out)
    }
}

/// The recorded cases with long runs put into them, for comparing a stage on marks with the same stage on the whole text.
#[cfg(test)]
pub(crate) mod cases {
    use super::*;
    use risunest_ir::budget::Limits;
    use std::sync::{atomic::{AtomicBool, AtomicUsize, Ordering}, Arc, Mutex};

    pub(crate) type Compared = std::result::Result<(), String>;

    /// The places of one source that get a run each, spread over all of its words.
    const PLACES: usize = 24;
    const ALPHABETS: [&str; 6] = [
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/", "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz", "0123456789",
        "abcdef0123456789+", "ABCxyz789/", "abcdefghijklmnopqrstuvwxyz",
    ];

    pub(crate) fn budget(max_owned_bytes: usize) -> Budget {
        let limits = Limits { max_owned_bytes, max_json_bytes: 1 << 24, max_text_units: 1 << 24, max_values: 1 << 22, max_depth: 128, max_work: 1 << 40 };
        Budget::new(limits, Arc::new(AtomicBool::new(false))).expect("limits")
    }

    /// `length` characters of `alphabet`, which `seed` picks.
    pub(crate) fn run(alphabet: usize, seed: usize, length: usize) -> String {
        let alphabet = ALPHABETS[alphabet % ALPHABETS.len()].as_bytes();
        let mut state = 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(seed as u64 + 1);
        (0..length).map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            alphabet[(state >> 32) as usize % alphabet.len()] as char
        }).collect()
    }

    /// The well-formed strings under `field` of a recorded case file.
    pub(crate) fn recorded(cases: &[u8], field: &str) -> Vec<String> {
        let file: serde_json::Value = serde_json::from_slice(cases).expect("cases");
        file["cases"].as_array().expect("cases").iter().filter_map(|case| case[field].as_str()).map(str::to_owned).collect()
    }

    /// `source` with a run in one of its words, before it, after it or in its place, for up to [`PLACES`] words, and
    /// with one run in all of its words.
    pub(crate) fn with_runs(source: &str, seed: usize) -> Vec<String> {
        let is_word = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/');
        let mut words = Vec::new();
        for (at, byte) in source.bytes().enumerate() {
            if !is_word(byte) { continue; }
            match words.last_mut() {
                Some(Range { end, .. }) if *end == at => *end = at + 1,
                _ => words.push(at..at + 1),
            }
        }
        let mut found: Vec<String> = (0..words.len().min(PLACES)).map(|place| {
            let word = &words[if words.len() <= PLACES { place } else { (place * words.len() + seed % words.len()) / PLACES % words.len() }];
            let seed = seed + place;
            let run = run(seed / 3, seed, LONG + seed * 37 % 700);
            let (before, after) = match seed % 3 { 0 => (word.end, word.end), 1 => (word.start, word.end), _ => (word.start, word.start) };
            format!("{}{run}{}", &source[..before], &source[after..])
        }).collect();
        if (2..=12).contains(&words.len()) {
            let run = run(seed, seed, LONG);
            let mut all = String::new();
            let mut pos = 0;
            for word in &words {
                all += &source[pos..word.end];
                all += &run;
                pos = word.end;
            }
            found.push(all + &source[pos..]);
        }
        found
    }

    /// Runs `check` on every source, on threads with the 8 MiB stack of a stage thread.
    pub(crate) fn check_all(sources: &[String], check: impl Fn(usize, &str) -> Compared + Sync) {
        let (next, failures) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
        std::thread::scope(|scope| {
            for _ in 0..std::thread::available_parallelism().map_or(4, usize::from) {
                std::thread::Builder::new().stack_size(8 << 20).spawn_scoped(scope, || {
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(source) = sources.get(index) else { break };
                        if let Err(error) = check(index, source) { failures.lock().unwrap().push(error); }
                    }
                }).expect("a thread");
            }
        });
        let failures = failures.into_inner().unwrap();
        assert!(failures.is_empty(), "{} of {} differ:\n{}", failures.len(), sources.len(), failures[..failures.len().min(12)].join("\n"));
    }

    /// Where two results part, with a little of what is around it.
    pub(crate) fn same(held: &str, whole: &str) -> Compared {
        if held == whole { return Ok(()); }
        let at = held.bytes().zip(whole.bytes()).take_while(|(left, right)| left == right).count();
        let around = |text: &str| String::from_utf8_lossy(&text.as_bytes()[at.saturating_sub(60)..text.len().min(at + 60)]).into_owned();
        Err(format!("at {at} of {} and {}\n  held  {:?}\n  whole {:?}", held.len(), whole.len(), around(held), around(whole)))
    }
}

#[cfg(test)]
mod tests {
    use super::cases::{budget, run};
    use super::*;

    fn text(value: &str) -> Text { Text::from_str(value, &budget(1 << 30)).expect("text") }

    #[test]
    fn equal_runs_share_a_mark_and_runs_that_differ_in_case_have_none() {
        let budget = budget(1 << 30);
        let (first, second) = (run(0, 1, 5000), run(0, 2, 5000));
        let source = text(&format!("a {first} b {second} c {first}"));
        let (short, held) = Held::new(&source, &budget).expect("within the budget").expect("long runs");
        assert_eq!(held.contents.len(), 2);
        let marks: Vec<usize> = held.find(short.as_unicode().unwrap()).unwrap().iter().map(|mark| mark.content).collect();
        assert_eq!(marks, [0, 1, 0]);
        assert!(short.len_units() < 3 * (2 * KEPT + 40));
        assert_eq!(held.restore(short, &source, &budget).expect("within the budget"), source);
        assert!(Held::new(&text(&format!("{first} {}", first.to_ascii_lowercase())), &budget).expect("within the budget").is_none());
        assert!(Held::new(&text(&first[..LONG - 1]), &budget).expect("within the budget").is_none());
    }

    /// The text already holds what the first marks would be, plain and as hex.
    #[test]
    fn a_text_that_looks_like_a_mark_stays_as_it_is() {
        let budget = budget(1 << 30);
        let hex_of = |value: &str| hex(value).collect::<String>();
        let run = run(0, 3, 5000);
        let source = text(&format!("Qheld0000000000 {} {run}", hex_of("Qheld0001000000")));
        let (short, held) = Held::new(&source, &budget).expect("within the budget").expect("a long run");
        assert_eq!(held.prefix, "Qheld0002");
        assert_eq!(held.restore(short.copy(&budget).unwrap(), &source, &budget).expect("within the budget"), source);
        let (kept, mark) = (&run[KEPT..run.len() - KEPT], &held.contents[0].1);
        let written = text(&format!("한{mark} Q {} Qheld0001 {mark}{mark}", hex_of(mark)));
        assert_eq!(held.restore(written, &source, &budget).expect("within the budget").as_unicode().unwrap(),
            format!("한{kept} Q {} Qheld0001 {kept}{kept}", hex_of(kept)));
        for changed in [&mark[..mark.len() - 1], "Qheld0002000001", "Qheld0002", "Qheld0002한", &hex_of(mark)[..40], &hex_of(&mark.replace('x', "y"))] {
            let declined = held.restore(text(&format!("a {changed}")), &source, &budget);
            assert!(matches!(declined, Err(RenderError::Unsupported("held-run"))), "{changed}: {declined:?}");
        }
    }

    #[test]
    fn a_host_text_with_a_lone_surrogate_gets_its_runs_back() {
        let budget = budget(1 << 30);
        let run = run(0, 4, 5000);
        let source = text(&format!("a {run}"));
        let (short, held) = Held::new(&source, &budget).expect("within the budget").expect("a long run");
        let with = |value: &str| [&[0xd800, 0xe9][..], &value.encode_utf16().collect::<Units>(), &[0xdc00]].concat();
        let written = Text::from_units(&with(short.as_unicode().unwrap()), &budget).unwrap();
        assert_eq!(held.restore(written, &source, &budget).expect("within the budget").units().collect::<Units>(), with(source.as_unicode().unwrap()));
    }
}
