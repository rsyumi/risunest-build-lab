//! Compares replacements with those that Node made.
use risunest_ir::{Budget, Limits, Text};
use risunest_regex::engine::{CompiledPattern, DEFAULT_MATCH_LIMITS};
use std::sync::Arc;

fn units(hex: &str) -> Vec<u16> {
    if hex == "-" { return Vec::new(); }
    (0..hex.len() / 4).map(|at| u16::from_str_radix(&hex[4 * at..4 * at + 4], 16).unwrap()).collect()
}

#[test]
fn review_replacements_equal_those_of_node() {
    let cases = std::fs::read_to_string(std::env::var("REVIEW_CASES").unwrap()).unwrap();
    let (mut compared, mut safe_runs, mut safe_refused, mut declined, mut wrong) = (0, 0, 0, 0, Vec::new());
    for line in cases.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        let [source, flags, template, input, expected] = fields[..] else { panic!("{line}") };
        let flags = if flags == "-" { "" } else { flags };
        let [source, template, input, expected] = [source, template, input, expected].map(units);
        let budget = Budget::new(Limits { max_owned_bytes: 1 << 26, max_json_bytes: 1 << 26, max_text_units: 1 << 24, max_values: 1 << 20, max_depth: 128,
            max_work: usize::MAX }, Arc::default()).unwrap();
        let Ok(compiled) = CompiledPattern::compile(&source, flags) else { declined += 1; continue };
        let shown = compiled.replace(&input, &template, DEFAULT_MATCH_LIMITS, &budget).unwrap();
        if shown != expected { wrong.push(format!("units {:?} {flags} {:?} {:?}: {:?} not {:?}", String::from_utf16_lossy(&source), String::from_utf16_lossy(&template),
            String::from_utf16_lossy(&input), String::from_utf16_lossy(&shown), String::from_utf16_lossy(&expected))); }
        let text = Text::from_units(&input, &budget).unwrap();
        if let Some((safe, view)) = compiled.safe_for(&text) {
            match CompiledPattern::safe_replace(safe, view, &template, &budget).unwrap() {
                Some(shown) => {
                    safe_runs += 1;
                    if shown.encode_utf16().ne(expected.iter().copied()) { wrong.push(format!("safe {:?} {flags} {:?} {view:?}: {shown:?}", String::from_utf16_lossy(&source), String::from_utf16_lossy(&template))); }
                }
                None => safe_refused += 1,
            }
        }
        compared += 1;
    }
    println!("PROBE replace: compared {compared}, safe {safe_runs}, safe refused {safe_refused}, not compiled {declined}, wrong {}", wrong.len());
    for line in wrong.iter().take(25) { println!("WRONG {line}"); }
    assert!(wrong.is_empty());
}
