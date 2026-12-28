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
    const PLACES: usize = 6;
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
        for changed in [&mark[..mark.len() - 1], "Qheld0002000001", "Qheld0002", "Qheld0002한", &hex_of(mark)[..24], &hex_of(&mark.replace('x', "y"))] {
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

/// Random texts with long runs, on marks against the whole text.
#[cfg(test)]
mod review {
    use super::cases::{budget, run};
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    pub(crate) struct Random(pub u64);
    impl Random {
        pub(crate) fn next(&mut self, below: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut value = self.0;
            value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((value ^ (value >> 31)) % below as u64) as usize
        }
    }

    /// A few runs, some at the bound of the length, some with their special characters only where a mark stands.
    pub(crate) fn runs(random: &mut Random) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        for _ in 0..3 {
            let length = [4095, 4096, 4097, 4100, 4500, 5000, 8191][random.next(7)];
            let mut made = run(random.next(6), random.next(1 << 20), length);
            if random.next(3) == 0 {
                made = made.replace(['+', '/'], "k");
                for _ in 0..1 + random.next(3) {
                    let at = KEPT + 20 + random.next(length - 2 * KEPT - 60);
                    made.replace_range(at..at + 2, ["+a", "/a", "//", "++", "+/", "/+", "a/", "1+"][random.next(8)]);
                }
            }
            if random.next(12) == 0 { if let Some(first) = found.first() { made = first.to_ascii_uppercase(); } }
            found.push(made);
        }
        found
    }

    pub(crate) fn fill(piece: &str, runs: &[String], random: &mut Random) -> String {
        let mut out = String::new();
        for (index, part) in piece.split('§').enumerate() {
            if index > 0 { out += if random.next(6) == 0 { "ab" } else { &runs[random.next(runs.len())] }; }
            out += part;
        }
        out
    }

    const PIECES: &[&str] = &[
        "<img src=\"data:image/png;base64,§\">", "<img src='§==' alt=§>", "<a href=\"§\">x</a>", "[x](§)", "[x](<§> \"§\")", "![a§](data:image/png;base64,§)", "[§]", "[y][§]",
        "\n\n[§]: /u '§'\n\n", "\n[§]:§\n", "`§`", "``§` §``", "\n```js\n§\n```\n", "\n```§\ncode §\n```\n", "\n```js §\n§\n```\n", "\n~~~\n§", "\n\n    §\n\n", "\n> §\n", "\n- §\n", "\n1. §\n",
        "\n§. §\n", "\n# §\n", "\n§\n===\n", "\n| § | b |\n|---|---|\n| § | § |\n", "**§**", "*§", "_§_", "~~§~~", "\"§\"", "'§'", "“§”", "‘§", "$$§$$", "$$", "$§$", "&§;", "&#§;", "&#x§;", "&amp;§",
        "\\§", "<§>", "</§>", "<§", "<div §=\"§\">", "<div §", "<div a=§>", "</div>", "<!--§-->", "<!-- §", "-->", "<style>.a{background:url(data:image/png;base64,§)}</style>", "<style>§</style>",
        "<style>§", "<style §>§</style>", "<STYLE>§</STYLE>", "<risu-style>§</risu-style>", "<Thoughts>§</Thoughts>", "<Thoughts>§", "<Thoughts>§ § \n§</Thoughts>", "<tool_call>§</tool_call>",
        "<tool_call>§\u{f100}§</tool_call>", "{{img::§}}", "{{raw::§}}", "{{asset::a}}", "{{image::b§}}", "{{inlay::§}}", "{{inlayed::x}}", "{{§}}", "{{bg::§}}", "<script>§</script>", "<svg onload=§>",
        "<a href=\"javascript:§\">", "[x](javascript:§)", "[x](data:text/html;base64,§)", "[x](data:image/svg+xml;base64,§)", "<http://§.com/§>", "<§@§.com>", "<https://a@§:§/§?§#§>", "http://§", "[z](https://[§]/§)",
        "[z](//§/§)", "§://§", "[z](§:§)", "[z](%§)", "(c)§", "§...", "§--§", "§+-", "+-§", "\n§\n", "§§", "한§한", "\u{1f600}§", "§\u{301}", "  \n", "\\\n", "\t", "|", " ", "\n\n", "a", "\"", "'", ">", "<br>",
        "<pre-hljs-placeholder lang=\"§\">§</pre-hljs-placeholder>", "<pre><code>§</code></pre>", "Qheld0000", "Qheld0000000000", "5168656c6430303030", "5168656C6430303030", "<details><summary>§</summary>§</details>", "\u{e9b8}§\u{e9b9}",
    ];

    pub(crate) fn text(random: &mut Random, pieces: &[&str]) -> String {
        let runs = runs(random);
        (0..1 + random.next(6)).map(|_| fill(pieces[random.next(pieces.len())], &runs, random)).collect()
    }

    /// Checks `count` texts on all threads and prints how many differ, with the first of them.
    pub(crate) fn all(name: &str, pieces: &'static [&'static str], count: usize, check: impl Fn(usize, &str) -> super::cases::Compared + Sync) {
        let (next, held, differ) = (AtomicUsize::new(0), AtomicUsize::new(0), Mutex::new(Vec::new()));
        std::thread::scope(|scope| for _ in 0..std::thread::available_parallelism().map_or(4, usize::from) {
            std::thread::Builder::new().stack_size(8 << 20).spawn_scoped(scope, || loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= count { break; }
                let source = text(&mut Random(index as u64 * 7919), pieces);
                let whole = Text::from_str(&source, &budget(1 << 30)).unwrap();
                if Held::new(&whole, &budget(1 << 30)).unwrap().is_some() { held.fetch_add(1, Ordering::Relaxed); }
                if let Err(error) = check(index, &source) {
                    let mut short = String::new();
                    let mut count = 0;
                    for character in source.chars() {
                        count = if character.is_ascii_alphanumeric() || "+/".contains(character) { count + 1 } else { 0 };
                        if count < 24 { short.push(character); } else if count == 24 { short.push('…'); }
                    }
                    differ.lock().unwrap().push(format!("#{index} {short:?}\n{error}"));
                }
            }).unwrap();
        });
        let differ = differ.into_inner().unwrap();
        println!("PROBE {name}: {count} texts, {} with marks, {} differ", held.into_inner(), differ.len());
        let known = |one: &String| (name == "sheets" && one.contains("whole \"fallback CSS ERROR: Error: Unexpected '/'") && one.contains("held  \"style"))
            || (name == "texts" && one.contains("<https://a@"));
        println!("PROBE {name}: {} of another kind", differ.iter().filter(|one| !known(one)).count());
        for one in differ.iter().filter(|one| !known(one)).take(15) { println!("DIFFER {name} {}", one.replace('\n', "\nDIFFER ")); }
    }

    #[test]
    #[ignore]
    fn review_random_texts() { all("texts", PIECES, 500_000, |index, source| crate::pipeline::review_compare(index, source)); }

    const SHEETS: &[&str] = &[
        ".a{background:url(data:image/png;base64,§)}", ".§{a:b}", "#§{a:b}", "§{a:b}", ".a+§{a:b}", ".a>§~§ §{a:b}", ".§,.§{a:b}", "[§=§]{a:b}", "[a=\"§\"]{a:b}", ":§{a:b}", ":not(.§){a:b}", "::§(§){a:b}",
        "/*§*/", "/*§", "@media §{.a{a:b}}", "@media (min-width:§px){.§{§:§}}", "@import §;", "@import url(§);", "@charset \"§\";", "@namespace §;", "@keyframes §{from{a:b}}", "@keyframes a{§%{a:b}}",
        "@keyframes a{§{a:b}}", "@font-face{src:url(data:font/woff2;base64,§) format('woff2')}", "@supports (§:§){.a{a:§}}", "@§{a:b}", "@§;", "@layer §;", "@layer §{.a{a:b}}", "@container §{.a{a:b}}", "@property --§{a:§}",
        "@page §{a:b}", ".a{§:§}", ".a{§:§;§}", ".a{a:\"§\"}", ".a{a:'§}", ".a{a:§!important;b:§}", ".a{.§{a:b}}", ".a{&§{a:b}}", ".a{--§:{§}}", "}", "{", ";", " ", "\n", ".b{c:d}", "\\§", ".\\§{a:b}", "</style§>", "§", ".a{b:url('§')}",
        ".a{b:url(\"data:image/svg+xml,§\")}", ".a:is(§,§){a:b}", "@document url(§){.a{a:b}}", "@scope (.§) to (.§){.a{a:b}}", "Qheld0000", "5168656c6430303030", ".a{b:expression(§)}", ".a{behavior:url(§)}", ".x-risu-§{a:b}", "|§{a:b}", "§|§{a:b}",
    ];

    #[test]
    #[ignore]
    fn review_random_sheets() { all("sheets", SHEETS, 500_000, |_, source| crate::style::review_compare(source)); }

    /// What a card gets that makes a stage write a mark, and what the search for a free mark costs.
    #[test]
    #[ignore]
    fn review_marks_that_a_card_writes() {
        let data = run(0, 9, 6000);
        for (name, source) in [
            ("joined by a missing asset", format!("<img src=\"{data}\"> A Qhe{{{{img::no}}}}ld0000000000 B")),
            ("joined by a missing inlay", format!("<img src=\"{data}\"> A Qhe{{{{inlay::no}}}}ld0000000000 B")),
            ("half", format!("<img src=\"{data}\"> A Qhe{{{{img::no}}}}ld0000 B")),
            ("as an entity", format!("<img src=\"{data}\"> A &#81;held0000000000 B")),
            ("as an escape in an attribute", format!("<img src=\"{data}\"> <b title=\"&#81;held0000000000\">B</b> [a](/x \"&#81;held0000000000\")")),
            ("as an escaped link", format!("<img src=\"{data}\"> [a](/&#81;held0000000000)")),
            ("in a sheet", format!("<style>.a{{b:url({data})}} .\\51 held0000000000{{c:d}}</style>")),
        ] {
            println!("PROBE mark {name}: {}", crate::pipeline::review_show(&source).replace(&data, "[whole run]").replace(&data[KEPT..data.len() - KEPT], "[middle of the run]"));
        }
        for megabytes in [1, 4, 12] {
            let mut source = run(0, 10, megabytes << 20);
            let started = std::time::Instant::now();
            let text = |source: &str| Text::from_str(source, &budget(1 << 30)).unwrap();
            let plain = Held::new(&text(&source), &budget(1 << 30)).unwrap().is_some();
            let first = started.elapsed().as_millis();
            source.push('\n');
            for number in 0..10_000 { source += &format!("Qheld{number:04} "); }
            let started = std::time::Instant::now();
            let taken = Held::new(&text(&source), &budget(1 << 30)).unwrap().is_some();
            println!("PROBE every prefix taken, {megabytes} MB: {first} ms ({plain}) without, {} ms ({taken}) with", started.elapsed().as_millis());
        }
    }
}
