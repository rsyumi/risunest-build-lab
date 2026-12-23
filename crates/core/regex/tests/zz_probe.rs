use regex_compat_experimental::js::MatchLimits;
use risunest_ir::budget::{Budget, Limits};
use risunest_regex::engine::{CompiledPattern, DEFAULT_MATCH_LIMITS};
use std::sync::{atomic::AtomicBool, Arc};
use std::time::Instant;

#[test]
#[ignore]
fn compare() {
    let cases: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(std::env::var("PROBE_CASES").unwrap()).unwrap()).unwrap();
    let units = |value: &serde_json::Value| value.as_str().unwrap().encode_utf16().collect::<Vec<u16>>();
    let fresh = || Budget::new(Limits { max_owned_bytes: 1 << 31, max_json_bytes: 1 << 24, max_text_units: 1 << 26, max_values: 1 << 20,
        max_depth: 64, max_work: 1 << 60 }, Arc::new(AtomicBool::new(false))).unwrap();
    println!("| rule | units | V8 ms | native ms | steps | result | unlimited ms |");
    for case in cases.as_array().unwrap() {
        let (input, template) = (units(&case["input"]), units(&case["replacement"]));
        let compiled = match CompiledPattern::compile(&units(&case["pattern"]), case["flags"].as_str().unwrap()) {
            Ok(compiled) => compiled,
            Err(error) => { println!("| {} | {} | | | | compile {error:?} | |", case["name"].as_str().unwrap(), input.len()); continue; }
        };
        let budget = fresh();
        let start = Instant::now();
        let got = compiled.replace(&input, &template, DEFAULT_MATCH_LIMITS, &budget);
        let ms = start.elapsed().as_secs_f64() * 1e3;
        let (verdict, long) = match &got {
            Ok(got) if *got == units(&case["output"]) => ("same".into(), String::new()),
            Ok(_) => ("DIFFERENT".into(), String::new()),
            Err(error) => {
                let start = Instant::now();
                let free = compiled.replace(&input, &template, MatchLimits { work_units: 3_000_000_000, allocation_bytes: 1 << 30, lookaround_depth: 256 }, &fresh());
                (format!("{error:?}"), format!("{:.0} {}", start.elapsed().as_secs_f64() * 1e3, if free.is_ok() { "ok" } else { "also limited" }))
            }
        };
        // The power of two of run work the rule needs.
        let steps = (14..34).find(|power| {
            let small = Budget::new(Limits { max_owned_bytes: 1 << 31, max_json_bytes: 1 << 24, max_text_units: 1 << 26, max_values: 1 << 20,
                max_depth: 64, max_work: 1 << power }, Arc::new(AtomicBool::new(false))).unwrap();
            !matches!(compiled.replace(&input, &template, DEFAULT_MATCH_LIMITS, &small), Err(risunest_ir::stage::StageError::Limit(name)) if name == "work")
        }).unwrap_or(99);
        println!("| {} | {} | {:.2} | {:.2} | {} | {verdict} | {long} |", case["name"].as_str().unwrap(), input.len(), case["ms"].as_f64().unwrap(), ms, steps);
    }
}
