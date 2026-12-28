//! Searches that ran out of time in the run with these limits, without the wait. Only the notice of the limits tells of them.

use super::triggers::LimitedPattern;
use risunest_ir::stage::{CbsConditions, Effect, Pattern, PatternEngine, ScriptRequest, ScriptRunner, StageError, TextContext, TextOutput, TextProcessor};
use risunest_ir::{Budget, Text};
use risunest_regex::cache::ResultLimits;
use risunest_regex::engine::{JsPatternEngine, MatchLimits, DEFAULT_MATCH_LIMITS};
use risunest_regex::runner::{OutputLimits, Runner, ScriptRunnerConfig, Untold};
use risunest_regex::script::CustomScript;
use std::sync::Arc;
use std::time::Duration;

const NO_TIME: MatchLimits = MatchLimits { time: Duration::ZERO, ..DEFAULT_MATCH_LIMITS };

struct NoCbs;
impl TextProcessor for NoCbs {
    fn process(&mut self, _: &Text, _: &TextContext, _: &Budget) -> Result<TextOutput, StageError> { Err(StageError::Invalid("cbs".into())) }
    fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> { Ok(()) }
}

fn budget() -> Budget { Budget::new(super::prepare::PREPARATION_LIMITS, Arc::default()).unwrap() }

/// The stored regex script `rule` on `text`. Nothing changes when the memory holds that search already.
pub(crate) fn rule(limits: Arc<OutputLimits>, rule: &serde_json::Value, text: &str) {
    let budget = budget();
    let rule = CustomScript::from_value(&risunest_ir::parse_json(&rule.to_string(), &budget).unwrap(), &budget).unwrap();
    let request = ScriptRequest { mode: rule.mode.unwrap(), input: Text::from_str(text, &budget).unwrap(), chat_index: -1,
        conditions: CbsConditions::default() };
    let mut config = ScriptRunnerConfig::new(vec![rule]);
    config.match_limits = NO_TIME;
    let mut runner = Runner::new(config, NoCbs, ResultLimits::NORMAL);
    runner.set_output_limits(limits);
    let _ = runner.run(request, &budget).unwrap();
}

/// The search of a trigger or a lorebook key on `text`, begun at `from`.
pub(crate) fn pattern(limits: Arc<OutputLimits>, source: &str, flags: &str, text: &str, from: usize) {
    let budget = budget();
    let [source, flags] = [source, flags].map(|value| Text::from_str(value, &budget).unwrap());
    let pattern = JsPatternEngine::new(NO_TIME).compile(&source, &flags, &budget).unwrap();
    let pattern = LimitedPattern::new(pattern, &source, &flags, limits, Untold::default());
    assert!(pattern.exec_units(&text.encode_utf16().collect::<Vec<_>>(), from, &budget).is_err());
}
