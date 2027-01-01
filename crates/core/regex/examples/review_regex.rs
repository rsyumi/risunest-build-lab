//! Throwaway harness of a review. `compare <texts.json> <lines>`, `show`, `time`.
use regex_compat_experimental::js::{JsRegex, MatchBudget, MatchLimits as Raw};
use risunest_ir::budget::{Budget, Limits};
use risunest_regex::engine::{CompiledPattern, Groups, MatchLimits, DEFAULT_MATCH_LIMITS};
use risunest_ir::{stage::PatternEngine, Text};
use risunest_regex::engine::JsPatternEngine;
use std::time::{Duration, Instant};

const MAX_STEPS: u64 = 3_000_000;
fn raw(steps: u64) -> MatchBudget<'static> { MatchBudget::new(Raw { work_units: steps, allocation_bytes: 1 << 27, lookaround_depth: 64 }, None, None) }
fn budget() -> Budget {
    Budget::new(Limits { max_owned_bytes: 1 << 30, max_json_bytes: 1, max_text_units: 1 << 24, max_values: 1, max_depth: 1, max_work: usize::MAX >> 1 }, Default::default()).unwrap()
}
struct Hash(u32, u32);
impl Hash {
    fn push(&mut self, v: u32) {
        self.0 = (self.0 ^ v).wrapping_mul(16777619).rotate_left(5);
        self.1 = self.1.wrapping_add(v).wrapping_mul(0x9E3779B1); self.1 ^= self.1 >> 15;
    }
    fn groups(&mut self, g: &Option<Groups>) {
        match g { None => self.push(u32::MAX), Some(g) => for g in g { match g { Some(r) => { self.push(r.start as u32); self.push(r.end as u32); } None => self.push(u32::MAX - 1) } } }
    }
}
fn inside(t: &[u16], i: usize) -> bool { i > 0 && i < t.len() && (0xd800..0xdc00).contains(&t[i - 1]) && (0xdc00..0xe000).contains(&t[i]) }
fn units(s: &str) -> Vec<u16> { if s.is_empty() { vec![] } else { s.split(',').map(|v| v.parse().unwrap()).collect() } }
fn show(t: &[u16]) -> String { t.iter().map(|&c| if (32..127).contains(&c) { (c as u8 as char).to_string() } else { format!("\\u{c:04x}") }).collect() }

fn compare(texts: &str, lines: &str) {
    let sets: Vec<Vec<Vec<u16>>> = serde_json::from_str(&std::fs::read_to_string(texts).unwrap()).unwrap();
    let (mut patterns, mut searches, mut unknown, mut refused, mut v8, mut bad, mut compared) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    for line in std::fs::read_to_string(lines).unwrap().lines() {
        let mut parts = line.split('\t');
        let [h1, h2, set, flags, pattern] = std::array::from_fn(|_| parts.next().unwrap());
        let (pattern, set): (Vec<u16>, &Vec<Vec<u16>>) = (units(pattern), &sets[set.parse::<usize>().unwrap()]);
        patterns += 1;
        let (Ok(regex), Ok(global)) = (JsRegex::compile(&pattern, flags), CompiledPattern::compile(&pattern, &format!("{flags}g"))) else {
            refused += 1; println!("REFUSED /{}/{flags}", show(&pattern)); continue;
        };
        let unicode = regex.unicode();
        let (mut hash, mut whole, mut told) = (Hash(0x811c9dc5, 7), true, false);
        for text in set {
            let starts: Vec<usize> = (0..=text.len()).filter(|i| !unicode || !inside(text, *i)).collect();
            let plain: Vec<[Option<Option<Groups>>; 2]> = starts.iter().map(|&s| [regex.find_from(text, s, &mut raw(MAX_STEPS)).ok(), regex.find_at(text, s, &mut raw(MAX_STEPS)).ok()]).collect();
            for p in &plain { match &p[0] { Some(g) => hash.groups(g), None => whole = false } }
            let mut wrong = |what: &str, start: usize, expected: &dyn std::fmt::Debug, found: &dyn std::fmt::Debug| {
                bad += 1;
                if !told { println!("MEMORY /{}/{flags} {what} start {start} in {}: plain {expected:?} memory {found:?}", show(&pattern), show(text)); told = true; }
            };
            for (order, most) in [(0, usize::MAX), (1, usize::MAX), (2, 2600)] {
                let Some(mut memo) = regex.memo(text.len(), Box::new(move |bytes| bytes <= most)) else { continue };
                for k in 0..starts.len() {
                    let k = match order { 0 => starts.len() - 1 - k, 1 => k, _ => (k * 7 + 3) % starts.len() };
                    for sticky in [false, true] {
                        if order == 1 && sticky { continue; }
                        let Some(expected) = &plain[k][usize::from(sticky)] else { unknown += 1; continue };
                        searches += 1;
                        match regex.find_with_memo(text, starts[k], sticky, &mut memo, &mut raw(MAX_STEPS * 4)) {
                            Ok(found) => if found != *expected { wrong(["descending", "ascending", "little room"][order], starts[k], expected, &found); },
                            Err(e) => wrong("limit", starts[k], expected, &e),
                        }
                    }
                }
            }
            for patience in [0, 1, 3] {
                let run = budget();
                let limits = MatchLimits { patience, time: Duration::from_secs(20), ..DEFAULT_MATCH_LIMITS };
                let (source, g) = (Text::from_units(&pattern, &run).unwrap(), Text::from_str(&format!("{flags}g"), &run).unwrap());
                let stepped = JsPatternEngine::new(limits).compile(&source, &g, &run).unwrap();
                for turn in 0..starts.len().min(7) {
                    let k = if turn == 0 { 0 } else { (turn * 5 + patience as usize * 3 + text.len()) % starts.len() };
                    let Some(expected) = &plain[k][0] else { unknown += 1; continue };
                    compared += 1;
                    let found = stepped.exec_units(text, starts[k], &run).map(|f| f.map(|f| f.groups));
                    if found.as_ref().ok() != Some(expected) { wrong("stepped", starts[k], expected, &found); }
                }
            }
            // The chain of a replacement.
            let mut chain = Vec::new();
            let (mut last, mut ok) = (0usize, true);
            while last <= text.len() {
                let Some(at) = starts.iter().position(|s| *s == last) else { ok = false; break };
                let Some(found) = &plain[at][0] else { ok = false; break };
                let Some(found) = found else { break };
                let w = found[0].clone().unwrap();
                last = if w.is_empty() { if unicode && inside(text, w.end + 1) { w.end + 2 } else { w.end + 1 } } else { w.end };
                chain.push(found.clone());
            }
            if ok {
                for patience in [0, 1, 2, 4, 9] {
                    let limits = MatchLimits { patience, time: Duration::from_secs(20), ..DEFAULT_MATCH_LIMITS };
                    let mut found = Vec::new();
                    let end = global.each_match(text, limits, &budget(), |g| { found.push(g.clone()); Ok(()) });
                    compared += 1;
                    if end.is_err() || found != chain { wrong("replacement", patience as usize, &chain, &found); }
                }
            }
        }
        if whole && h1 != "-" {
            v8 += 1;
            if (hash.0, hash.1) != (h1.parse().unwrap(), h2.parse().unwrap()) { println!("V8 /{}/{flags}\t{line}", show(&pattern)); }
        }
    }
    println!("SUM patterns {patterns} refused {refused} with-v8 {v8} memory-searches {searches} chains {compared} unknown {unknown} wrong {bad}");
}

fn print(texts: &str, lines: &str) {
    let sets: Vec<Vec<Vec<u16>>> = serde_json::from_str(&std::fs::read_to_string(texts).unwrap()).unwrap();
    for line in std::fs::read_to_string(lines).unwrap().lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        let (set, flags, pattern) = (&sets[parts[2].parse::<usize>().unwrap()], parts[3], units(parts[4]));
        let Ok(regex) = JsRegex::compile(&pattern, flags) else { continue };
        for (at, text) in set.iter().enumerate() {
            for start in (0..=text.len()).filter(|i| !regex.unicode() || !inside(text, *i)) {
                let found = regex.find_from(text, start, &mut raw(MAX_STEPS));
                let found = match found { Err(_) => "?".into(), Ok(None) => "null".into(), Ok(Some(g)) => format!("[{}]", g.iter().map(|g| g.as_ref().map_or("null".into(), |r| format!("[{},{}]", r.start, r.end))).collect::<Vec<_>>().join(",")) };
                println!("{at}\t{start}\t{found}");
            }
        }
        println!("END");
    }
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize { self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15); let mut z = self.0; z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9); z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb); (((z ^ (z >> 31)) >> 8) % n as u64) as usize }
}

/// Long texts: the product with and without its memory, and searches from some places with one memory.
fn long(texts: &str, lines: &str, seed: u64) {
    let sets: Vec<Vec<Vec<u16>>> = serde_json::from_str(&std::fs::read_to_string(texts).unwrap()).unwrap();
    let mut rng = Rng(seed);
    let (mut patterns, mut chains, mut unknown, mut saved, mut searches, mut wrong, mut matches) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let mut slower: Vec<(f64, String)> = Vec::new();
    for line in std::fs::read_to_string(lines).unwrap().lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        let (set, flags, pattern) = (&sets[parts[2].parse::<usize>().unwrap()], parts[3], units(parts[4]));
        let (Ok(regex), Ok(global)) = (JsRegex::compile(&pattern, flags), CompiledPattern::compile(&pattern, &format!("{flags}g"))) else { continue };
        patterns += 1;
        for kind in 0..3 {
            let target = [60 + rng.below(300), 400 + rng.below(2000), 4000 + rng.below(5000)][kind];
            let mut text: Vec<u16> = Vec::new();
            let pieces: Vec<&Vec<u16>> = (0..1 + rng.below(6)).map(|_| &set[rng.below(set.len())]).collect();
            while text.len() < target {
                let piece = pieces[rng.below(pieces.len())];
                let times = if rng.below(12) == 0 { 1 + rng.below(target) / piece.len().max(1) } else { 1 + rng.below(4) };
                for _ in 0..times { text.extend(piece); if piece.is_empty() { text.push(97); } if text.len() > target + 40 { break; } }
            }
            let run = |patience: u64, work_units: u64, bytes: usize| {
                let limits = MatchLimits { patience, work_units, time: Duration::from_secs(30), ..DEFAULT_MATCH_LIMITS };
                let budget = Budget::new(Limits { max_owned_bytes: bytes, max_json_bytes: 1, max_text_units: 1 << 24, max_values: 1, max_depth: 1, max_work: usize::MAX >> 1 }, Default::default()).unwrap();
                let (started, mut found) = (Instant::now(), Vec::new());
                let end = global.each_match(&text, limits, &budget, |g| { found.push(g.clone()); Ok(()) });
                let took = started.elapsed().as_secs_f64() * 1000.0;
                let why = match &end { Ok(()) => String::new(), Err(error) => format!("{error:?} after {took:.0} ms, peak {}", budget.peak_bytes()) };
                (end.is_ok().then_some(found), took, why)
            };
            let (plain, took, _) = run(u64::MAX, 3_000_000, 1 << 30);
            let most = if plain.is_some() { 400_000_000 } else { 200_000 };
            for (patience, bytes) in [(0, 1 << 30), (32, 1 << 30), (rng.below(40) as u64, (1 << 16) * (4 + rng.below(60)) + 30_000)] {
                let (found, with, why) = run(patience, most, bytes);
                chains += 1;
                // A plan or the text itself can need more than little room, with the memory or without it.
                let same = if bytes == 1 << 30 { None } else { Some(run(u64::MAX, 3_000_000, bytes).0) };
                let plain = same.as_ref().unwrap_or(&plain);
                match (&plain, &found) {
                    (Some(plain), Some(found)) if plain == found => matches += found.len() as u64,
                    (Some(_), _) => { wrong += 1; if let Ok(file) = std::env::var("DUMP") { use std::io::Write; let list = |v: &[u16]| v.iter().map(|u| u.to_string()).collect::<Vec<_>>().join(","); writeln!(std::fs::OpenOptions::new().append(true).create(true).open(file).unwrap(), "ends-{patience}-{bytes}\t{flags}g\t{}\t{}", list(&pattern), list(&text)).unwrap(); }
                        println!("LONG {} ({why}; plain {took:.1} ms) /{}/{flags} patience {patience} bytes {bytes} in {} units: {}", if found.is_some() { "differs" } else { "ends" }, show(&pattern), text.len(), if text.len() < 400 { show(&text) } else { String::new() }); }
                    (None, Some(_)) => saved += 1,
                    _ => unknown += 1,
                }
                if patience == 32 && bytes == 1 << 30 && plain.is_some() && took > 0.5 { slower.push((with / took, format!("{took:.2} -> {with:.2} ms /{}/{flags} in {} units of {}", show(&pattern), text.len(), pieces.iter().map(|p| show(p)).collect::<Vec<_>>().join(" ")))); }
            }
            let Some(mut memo) = regex.memo(text.len(), Box::new(|bytes| bytes < 16 << 20)) else { continue };
            for _ in 0..8 {
                let (start, sticky) = (rng.below(text.len() + 1), rng.below(2) == 0);
                if regex.unicode() && inside(&text, start) { continue; }
                let plain = if sticky { regex.find_at(&text, start, &mut raw(1_000_000)) } else { regex.find_from(&text, start, &mut raw(1_000_000)) };
                let Ok(plain) = plain else { unknown += 1; continue };
                searches += 1;
                let found = regex.find_with_memo(&text, start, sticky, &mut memo, &mut raw(200_000_000));
                if found.as_ref().ok() != Some(&plain) { wrong += 1; println!("SHARED /{}/{flags} from {start} sticky {sticky} in {} units", show(&pattern), text.len()); }
            }
        }
    }
    slower.sort_by(|a, b| b.0.total_cmp(&a.0));
    let median = slower.get(slower.len() / 2).map_or(0.0, |s| s.0);
    for (ratio, what) in slower.iter().take(12) { println!("SLOWER {ratio:.1} {what}"); }
    println!("LONGSUM patterns {patterns} chains {chains} matches {matches} searches {searches} only-with-memory {saved} unknown {unknown} wrong {wrong} timed {} median {median:.2}", slower.len());
}

/// As `time` with a limit in milliseconds: name, units, time without and with the memory, peak with it.
fn rules(lines: &str, most: u64) {
    for line in std::fs::read_to_string(lines).unwrap().lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        let (name, flags, pattern, text) = (parts[0], parts[1], units(parts[2]), units(parts[3]));
        let compiled = CompiledPattern::compile(&pattern, flags).unwrap();
        let mut row = Vec::new();
        for patience in [u64::MAX, 32] {
            let limits = MatchLimits { patience, time: Duration::from_millis(most), ..DEFAULT_MATCH_LIMITS };
            let (mut best, mut result, mut peak) = (f64::MAX, 0, 0);
            for _ in 0..3 {
                let (budget, started) = (budget(), Instant::now());
                let output = compiled.replace(&text, &units("60,36,38,62"), limits, &budget);
                let took = started.elapsed().as_secs_f64() * 1000.0;
                best = best.min(took);
                peak = budget.peak_bytes();
                result = match output { Ok(v) => { let mut h = Hash(1, 2); v.iter().for_each(|u| h.push(u32::from(*u))); h.0 ^ h.1 } Err(_) => 0 };
                if took > 60.0 { break; }
            }
            row.push((best, result, peak));
        }
        println!("{name}\t{}\t{:.3}\t{:.3}\t{}\t{}\t{}", text.len(), row[0].0, row[1].0, row[1].2, if row[0].1 == 0 { "limit" } else { "ends" }, if row[1].1 == 0 { "limit" } else if row[0].1 == 0 || row[0].1 == row[1].1 { "ends" } else { "DIFFERS" });
    }
}

/// Steps and time of one dumped case by the room that the run has.
fn rooms(lines: &str) {
    for line in std::fs::read_to_string(lines).unwrap().lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        let (pattern, text) = (units(parts[2]), units(parts[3]));
        let global = CompiledPattern::compile(&pattern, parts[1]).unwrap();
        println!("/{}/{} in {} units", show(&pattern), parts[1], text.len());
        for (patience, bytes) in [(u64::MAX, 1usize << 30), (32, 95_536), (32, 161_072), (32, 300_000), (32, 400_000), (32, 800_000), (32, 1 << 20), (32, 2 << 20), (32, 4 << 20), (32, 1 << 30)] {
            let budget = Budget::new(Limits { max_owned_bytes: bytes, max_json_bytes: 1, max_text_units: 1 << 24, max_values: 1, max_depth: 1, max_work: 1 << 42 }, Default::default()).unwrap();
            let limits = MatchLimits { patience, ..DEFAULT_MATCH_LIMITS };
            let (started, mut count) = (Instant::now(), 0);
            let end = global.each_match(&text, limits, &budget, |_| { count += 1; Ok(()) });
            println!("  patience {patience} bytes {bytes}: {:?} {count} matches, {:.2} ms, work left of 2^42 {}, peak {}", end.map(|_| ()), started.elapsed().as_secs_f64() * 1000.0, (0..43).rev().fold(0usize, |left, bit| if budget.work(1 << bit).is_ok() { left + (1 << bit) } else { left }), budget.peak_bytes());
        }
    }
}

/// Lines of name, flags, pattern, text units. Times a replacement of each.
fn time(lines: &str) {
    for line in std::fs::read_to_string(lines).unwrap().lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        let (name, flags, pattern, text) = (parts[0], parts[1], units(parts[2]), units(parts[3]));
        let compiled = CompiledPattern::compile(&pattern, flags).unwrap();
        for patience in [u64::MAX, 32] {
            let limits = MatchLimits { patience, ..DEFAULT_MATCH_LIMITS };
            let mut best = f64::MAX;
            let (mut result, mut peak) = (String::new(), 0);
            for _ in 0..3 {
                let budget = budget();
                let started = Instant::now();
                let output = compiled.replace(&text, &units("60,36,38,62"), limits, &budget);
                let took = started.elapsed().as_secs_f64() * 1000.0;
                best = best.min(took);
                peak = budget.peak_bytes();
                result = match output { Ok(v) => { let mut h = Hash(1, 2); v.iter().for_each(|u| h.push(u32::from(*u))); format!("{:08x}", h.0 ^ h.1) } Err(e) => format!("{e:?}") };
                if took > 300.0 { break; }
            }
            println!("{name}\t{}\t{}\t{best:.2}\t{result}\t{peak}", text.len(), if patience == 32 { "product" } else { "no-memory" });
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    std::thread::Builder::new().stack_size(64 << 20).spawn(move || match args[1].as_str() {
        "compare" => compare(&args[2], &args[3]),
        "print" => print(&args[2], &args[3]),
        "time" => time(&args[2]),
        "rooms" => rooms(&args[2]),
        "rules" => rules(&args[2], args[3].parse().unwrap()),
        "long" => long(&args[2], &args[3], args[4].parse().unwrap()),
        _ => panic!(),
    }).unwrap().join().unwrap();
}
