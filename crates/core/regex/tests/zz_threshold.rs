//! The shortest block that a rule no longer removes, per pattern, through the runner of a send.
use risunest_ir::budget::{Budget, Limits};
use risunest_ir::stage::*;
use risunest_ir::Text;
use risunest_regex::cache::ResultLimits;
use risunest_regex::engine::CompiledPattern;
use risunest_regex::runner::{OutputLimits, Runner, ScriptRunnerConfig};
use risunest_regex::script::CustomScript;
use std::sync::{atomic::{AtomicBool, AtomicUsize, Ordering}, Arc};

struct Plain;
impl TextProcessor for Plain {
    fn process(&mut self, input: &Text, _: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        Ok(TextOutput { text: input.copy(budget)?, effects: Vec::new() })
    }
    fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> { Ok(()) }
}

fn budget() -> Budget {
    Budget::new(Limits { max_owned_bytes: 1 << 31, max_json_bytes: 1 << 24, max_text_units: 1 << 26, max_values: 1 << 20,
        max_depth: 64, max_work: usize::MAX / 4 }, Arc::new(AtomicBool::new(false))).unwrap()
}

/// The text after the rule, and whether a notice was given.
fn send(pattern: &str, flags: &str, replacement: &str, input: &str) -> (String, bool, u128) {
    let budget = budget();
    let text = |value: &str| Text::from_str(value, &budget).unwrap();
    let notices = Arc::new(AtomicUsize::new(0));
    let seen = notices.clone();
    let notice: Arc<dyn Fn() + Send + Sync> = Arc::new(move || { seen.fetch_add(1, Ordering::Relaxed); });
    let mut config = ScriptRunnerConfig::new(vec![CustomScript::new(text(pattern), text(replacement), Some(ScriptMode::EditOutput), text(flags), true)]);
    config.skip_limited = true;
    if let Ok(work) = std::env::var("PROBE_WORK") { config.match_limits.work_units = work.parse().unwrap(); }
    config.result_cache = false;
    let mut runner = Runner::new(config, Plain, ResultLimits::NORMAL);
    runner.set_output_limits(Arc::new(OutputLimits::new(Some(notice))));
    let start = std::time::Instant::now();
    let output = match runner.run(ScriptRequest { mode: ScriptMode::EditOutput, input: text(input), chat_index: 1, conditions: CbsConditions::default() }, &budget) {
        Ok(Step::Done(output)) => output, other => panic!("{other:?}"),
    };
    (String::from_utf16_lossy(&output.text.units().collect::<Vec<_>>()), notices.load(Ordering::Relaxed) > 0, start.elapsed().as_millis())
}

fn prose(length: usize) -> String { "She walks to the window, looks at the rain and thinks about the letter.\n".chars().cycle().take(length).collect() }

#[test]
#[ignore]
fn thresholds() {
    let cases = [
        (r"<thinking>(.|\n)*?</thinking>", "g"), (r"<thinking>(?:.|\n)*?</thinking>", "g"), (r"<thinking>(.|\n)*</thinking>", "g"),
        (r"<thinking>(.|\r|\n)+?</thinking>", "g"), (r"<thinking>(\s|\S)*?</thinking>", "g"), (r"<thinking>((.|\n)*?)</thinking>", "g"),
        (r"<thinking>((?!</thinking>)[\s\S])*</thinking>", "g"), (r"<thinking>(?:(?!</thinking>)[\s\S])*</thinking>", "g"),
        (r"<thinking>(?:[^<]|<(?!/thinking>))*</thinking>", "g"), (r"<thinking>(.*\n)*?.*</thinking>", "g"), (r"<thinking>(?:[^\n]*\n)*.*</thinking>", "g"),
        (r"<thinking>[\s\S]*?</thinking>", "g"), (r"<thinking>[\s\S]*?(</thinking>|$)", "g"), (r"<thinking>.*?</thinking>", "gs"), (r"<thinking>[^]*?</thinking>", "g"),
        (r"(?<=<thinking>)(.|\n)*?(?=</thinking>)", "g"), (r"(.|\n)*</thinking>", "g"),
    ];
    for (pattern, flags) in cases {
        let safe = CompiledPattern::compile(&pattern.encode_utf16().collect::<Vec<_>>(), flags).unwrap().has_safe_plan();
        let ok = |length: usize| { let input = format!("<thinking>{}</thinking>The answer.", prose(length)); let (output, told, ms) = send(pattern, flags, "", &input); (output != input, told, ms) };
        if !ok(10).0 { println!("THRESHOLD {pattern} {flags} safe {safe}: fails at 10"); continue; }
        if ok(60_000).0 { println!("THRESHOLD {pattern} {flags} safe {safe}: works at 60000 in {} ms", ok(60_000).2); continue; }
        let (mut good, mut bad) = (10, 60_000);
        while bad - good > 1 { let middle = (good + bad) / 2; if ok(middle).0 { good = middle } else { bad = middle } }
        println!("THRESHOLD {pattern} {flags} safe {safe}: longest removed block {good}, from {bad} on it stays (notice {})", ok(bad).1);
    }
}

// Which of the limited rules of the big comparison have a plan for the linear engine.
#[test]
#[ignore]
fn plans() {
    for case in serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(std::env::var("PROBE_CASES").unwrap_or_else(|_| concat!(env!("CARGO_MANIFEST_DIR"), "/../../../rfp-regex.json").into())).unwrap()).unwrap().as_array().unwrap() {
        let field = |name: &str| case[name].as_str().unwrap();
        let Ok(compiled) = CompiledPattern::compile(&field("pattern").encode_utf16().collect::<Vec<_>>(), field("flags")) else { continue };
        if field("replacement").starts_with("@@") || field("input").len() > 24_000 { continue; }
        let (output, told, ms) = send(field("pattern"), field("flags"), field("replacement"), field("input"));
        if output != field("output") {
            println!("PLAN {} {} units, safe {}, notice {told}, {ms} ms, V8 {:.2} ms: {} {}", field("name"), field("input").encode_utf16().count(), compiled.has_safe_plan(), case["ms"].as_f64().unwrap(), field("pattern"), field("flags"));
        }
    }
}
