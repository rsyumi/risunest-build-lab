use risunest_ir::budget::{Budget, Limits};
use risunest_regex::engine::{CompiledPattern, DEFAULT_MATCH_LIMITS};
use std::sync::{atomic::AtomicBool, Arc};
use std::time::Instant;

#[test]
#[ignore]
fn compare() {
    let cases: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(std::env::var("PROBE_CASES").unwrap()).unwrap()).unwrap();
    let units = |value: &serde_json::Value| value.as_str().unwrap().encode_utf16().collect::<Vec<u16>>();
    println!("| rule | units | V8 ms | native ms | work | result |");
    for case in cases.as_array().unwrap() {
        let (input, template) = (units(&case["input"]), units(&case["replacement"]));
        let compiled = match CompiledPattern::compile(&units(&case["pattern"]), case["flags"].as_str().unwrap()) {
            Ok(compiled) => compiled,
            Err(error) => { println!("| {} | {} | | | | COMPILE {error:?} |", case["name"].as_str().unwrap(), input.len()); continue; }
        };
        let budget = Budget::new(Limits { max_owned_bytes: 1 << 31, max_json_bytes: 1 << 24, max_text_units: 1 << 26, max_values: 1 << 20,
            max_depth: 64, max_work: 1 << 60 }, Arc::new(AtomicBool::new(false))).unwrap();
        let start = Instant::now();
        let got = compiled.replace(&input, &template, DEFAULT_MATCH_LIMITS, &budget);
        let ms = start.elapsed().as_secs_f64() * 1e3;
        let verdict = match &got {
            Ok(got) if *got == units(&case["output"]) => "same".into(),
            Ok(_) => "DIFFERENT".into(),
            Err(error) => format!("LIMIT {error:?}"),
        };
        println!("| {} | {} | {:.2} | {:.2} | {verdict} |", case["name"].as_str().unwrap(), input.len(), case["ms"].as_f64().unwrap(), ms);
    }
}
