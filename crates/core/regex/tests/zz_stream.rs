use risunest_ir::budget::{Budget, Limits};
use risunest_ir::stage::*;
use risunest_ir::Text;
use risunest_regex::cache::ResultLimits;
use risunest_regex::runner::{OutputLimits, Runner, ScriptRunnerConfig};
use risunest_regex::script::CustomScript;
use std::sync::{atomic::{AtomicBool, AtomicUsize, Ordering}, Arc};
use std::time::Instant;

struct Plain;
impl TextProcessor for Plain {
    fn process(&mut self, input: &Text, _: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        Ok(TextOutput { text: input.copy(budget)?, effects: Vec::new() })
    }
    fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> { Ok(()) }
}

// A reply whose thinking has no opening tag, streamed in steps, with the rule that removes the thinking.
#[test]
#[ignore]
fn a_streamed_reply_with_long_thinking() {
    let budget = Budget::new(Limits { max_owned_bytes: 1 << 31, max_json_bytes: 1 << 24, max_text_units: 1 << 26, max_values: 1 << 20,
        max_depth: 64, max_work: usize::MAX / 4 }, Arc::new(AtomicBool::new(false))).unwrap();
    let text = |value: &str| Text::from_str(value, &budget).unwrap();
    for (pattern, flag) in [(r"[\s\S]*?</think>", "g"), (r"[\s\S]*</think>", "g"), (r".*</think>", "gs"), (r"(.|\n)*</think>", "g"), (r"[^<]*</think>", "g"), (r"^[\s\S]*?</think>", "g")] {
        for size in [4000usize, 8000, 12000, 16000, 24000] {
            let notices = Arc::new(AtomicUsize::new(0));
            let seen = notices.clone();
            let notice: Arc<dyn Fn() + Send + Sync> = Arc::new(move || { seen.fetch_add(1, Ordering::Relaxed); });
            let mut limits = Arc::new(OutputLimits::new(None));
            let thinking = "I should think about the old lamps on the wall and what she wants to say next. \n".repeat(size / 80);
            let run = |limits: &Arc<OutputLimits>, reply: &str| {
                let mut config = ScriptRunnerConfig::new(vec![CustomScript::new(text(pattern), text(""), Some(ScriptMode::EditOutput), text(flag), true)]);
                config.skip_limited = true;
    if let Ok(work) = std::env::var("PROBE_WORK") { config.match_limits.work_units = work.parse().unwrap(); }
                config.result_cache = false;
                let mut runner = Runner::new(config, Plain, ResultLimits::NORMAL);
                runner.set_output_limits(limits.clone());
                let started = Instant::now();
                let output = match runner.run(ScriptRequest { mode: ScriptMode::EditOutput, input: text(reply), chat_index: 1, conditions: CbsConditions::default() }, &budget) {
                    Ok(Step::Done(output)) => output, other => panic!("{other:?}"),
                };
                (String::from_utf16_lossy(&output.text.units().collect::<Vec<_>>()), started.elapsed().as_millis())
            };
            let alone = run(&limits, &format!("{thinking}</think>The answer.")).0 == "The answer.";
            limits = Arc::new(OutputLimits::new(None));
            let tail = run(&limits, &format!("plan</think>{thinking}")).0 == thinking;
            limits = Arc::new(OutputLimits::new(Some(notice)));
            let mut slowest = 0;
            for end in (2000..=thinking.len()).step_by(2000) { slowest = slowest.max(run(&limits, &thinking[..end]).1); }
            let last = run(&limits, &format!("{thinking}</think>The answer.")).0;
            println!("STREAM {pattern} {flag} thinking {}: whole reply at once {}, long answer after it {}, after the stream {} ({} units), notices {}, slowest update {slowest} ms",
                thinking.len(), if alone { "answer" } else { "NOT REMOVED" }, if tail { "answer" } else { "NOT REMOVED" }, if last == "The answer." { "answer" } else { "NOT REMOVED" }, last.len(), notices.load(Ordering::Relaxed));
        }
    }
}
