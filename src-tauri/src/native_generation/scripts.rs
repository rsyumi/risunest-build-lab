//! The stored editprocess and editoutput rules through the native regex runner. Preparation refuses unsupported
//! output plans before reservation; an output-dependent refusal after dispatch is a terminal native failure.

use super::inputs::{unsupported, PreparationError, PreparationSnapshot};
use risunest_ir::stage::{
    ConversationRead, Effect, HostReply, HostRequest, MessageEdit, ScriptMode, ScriptOutput, ScriptRequest, ScriptRunner,
    StageError, Step, TextContext, TextOutput, TextProcessor,
};
use risunest_ir::{Budget, Text, Value as Ir};
use risunest_records::{modules::SelectedModules, root::copy};
use risunest_regex::cache::ResultLimits;
use risunest_regex::runner::{OutputLimits, Runner, ScriptRunnerConfig};
use risunest_regex::script::CustomScript;
use risunest_regex::directives::{self, Directive};
use risunest_prompt::response::{Emotion, OutputScripts};
use serde_json::Value;
use std::borrow::Cow;
use std::sync::{Arc, Mutex, PoisonError};

pub(super) mod dynamic_assets;

fn regex_excluded(snapshot: &PreparationSnapshot) -> bool {
    snapshot.host.as_ref().is_some_and(|host| host.regex_excluded())
}

fn base_scripts<'a>(snapshot: &'a PreparationSnapshot, db: &'a Value) -> impl Iterator<Item = &'a Value> {
    let preset = if regex_excluded(snapshot) { &[] } else { super::inputs::array(&db["presetRegex"]) };
    preset.iter().chain(super::inputs::array(&snapshot.history.character["customscript"]))
}

pub(super) fn has_scripts(snapshot: &PreparationSnapshot, db: &Value, modules: &SelectedModules, budget: &Budget)
    -> Result<bool, StageError> {
    Ok(base_scripts(snapshot, db).next().is_some()
        || (!regex_excluded(snapshot) && !crate::script_records::module_scripts(modules, budget)?.is_empty()))
}

fn scripts<'a>(snapshot: &'a PreparationSnapshot, db: &'a Value, mode: &str) -> Result<Vec<&'a Value>, PreparationError> {
    let mut selected = base_scripts(snapshot, db).filter(|script| script["type"] == mode);
    if snapshot.host.is_none() && selected.next().is_some() { return Err(unsupported("regex.host")); }
    Ok(selected.collect())
}

pub(super) fn edit_process_scripts<'a>(snapshot: &'a PreparationSnapshot, db: &'a Value) -> Result<Vec<&'a Value>, PreparationError> {
    scripts(snapshot, db, "editprocess")
}

pub(super) fn edit_output_scripts<'a>(snapshot: &'a PreparationSnapshot, db: &'a Value) -> Result<Vec<&'a Value>, PreparationError> {
    scripts(snapshot, db, "editoutput")
}

// Startup exclusion skips the selected modules' regex contributions.
pub(super) fn with_modules(snapshot: &PreparationSnapshot, base: &[&Value], modules: &SelectedModules, mode: &str,
    budget: &Budget) -> Result<Vec<Ir>, StageError> {
    let mut scripts = base.iter().map(|script| super::prepare::ir_value(script, 2, budget)).collect::<Result<Vec<_>, _>>()?;
    if regex_excluded(snapshot) { return Ok(scripts); }
    for script in crate::script_records::module_scripts(modules, budget)? {
        if !matches!(script.get(b"type", budget)?, Some(Ir::Text(value)) if value.equals_ascii(mode.as_bytes())) { continue; }
        if snapshot.host.is_none() { return Err(StageError::Unsupported(Cow::Borrowed("regex.host"))); }
        scripts.push(copy(script, budget)?);
    }
    Ok(scripts)
}

/// The prompt machine's CBS processor, which the script runner shares: TS runs every `risuChatParser` of a send
/// against one chat, so the runner's CBS takes the next draw and reads what the machine's CBS wrote.
#[derive(Clone)]
pub(super) struct SharedText(Arc<Mutex<Box<dyn TextProcessor + Send>>>);

impl SharedText {
    pub(super) fn new(text: Box<dyn TextProcessor + Send>) -> Self { Self(Arc::new(Mutex::new(text))) }

    pub(super) fn reset(&mut self, text: Box<dyn TextProcessor + Send>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = text;
    }
}

impl TextProcessor for SharedText {
    fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).process(input, context, budget)
    }
    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).apply(effect, budget)
    }
}

// Both prompt and reply events feed the same five-entry CharEmotion history.
pub(super) const EMOTION_HISTORY: usize = 5;

pub(super) fn record_emotion(names: &mut Vec<String>, name: &Text) {
    if name.len_units() > 256 { return; }
    let Ok(name) = char::decode_utf16(name.units()).collect::<Result<String, _>>() else { return };
    if names.len() == EMOTION_HISTORY { names.remove(0); }
    names.push(name);
}

#[derive(Clone, Default)]
pub(super) struct ProcessEmotions(Arc<Mutex<Vec<String>>>);

impl ProcessEmotions {
    pub(super) fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// The last field holds edits when the runner succeeded but the route rejected its output.
pub(super) struct RouteScripts(Runner<SharedText>, Option<ProcessEmotions>, Vec<Effect>);
pub(super) struct ResponseScripts(Runner<SharedText>, Option<dynamic_assets::DynamicAssets>);

fn emotion_images(character: &Ir, budget: &Budget) -> Result<Option<Vec<(Text, Text)>>, StageError> {
    crate::script_records::emotion_images(character, budget)
}

impl RouteScripts {
    /// `scripts` are the stored records for this mode.
    pub(super) fn new(scripts: &[Ir], character: &Ir, text: SharedText, budget: &Budget) -> Result<Self, StageError> {
        let scripts = scripts.iter().map(|script| CustomScript::from_value(script, budget)).collect::<Result<Vec<_>, _>>()?;
        let mut config = ScriptRunnerConfig::new(scripts);
        let emotion_prefix = "@@emo ";
        if config.scripts.iter().any(|script| script.replacement.units().take(emotion_prefix.len()).eq(emotion_prefix.encode_utf16())) {
            config.emotions = emotion_images(character, budget)?;
        }
        // TS keeps `processScriptCache` across sends, so a later send can return what an earlier one stored. The route
        // reproduces a send whose every call misses it, which is what the oracles record: each send starts cold.
        config.result_cache = true;
        Ok(Self(Runner::new(config, text, ResultLimits::NORMAL), None, Vec::new()))
    }

    pub(super) fn for_response(self) -> (SharedText, ResponseScripts) {
        self.response_runner(true)
    }

    pub(super) fn for_stream_preview(self) -> (SharedText, ResponseScripts) {
        self.response_runner(false)
    }

    fn response_runner(mut self, cache: bool) -> (SharedText, ResponseScripts) {
        let config = self.0.config_mut().expect("response script runner has not started");
        config.preserve_unserved_output = true;
        config.result_cache = cache;
        (self.0.processor().clone(), ResponseScripts(self.0, None))
    }

    pub(super) fn admit_output(&mut self, chat_index: i64, budget: &Budget,
        mut admit_pattern: impl FnMut(&[u16]) -> Result<(), StageError>,
        mut admit_replacement: impl FnMut(&[u16]) -> Result<(), StageError>) -> Result<(), StageError> {
        self.0.admit_static(ScriptMode::EditOutput, chat_index, budget, |entry| {
            // The runner cannot compile a dynamic pattern yet, but the engine flags are already known.
            if entry.dynamic_pattern && entry.flags.contains('v') && !entry.flags.contains('u') {
                return Err(StageError::Unsupported(Cow::Borrowed("regex.engine")));
            }
            if entry.dynamic_pattern { admit_pattern(&entry.pattern)?; }
            match directives::on_match(entry, chat_index) {
                // Emotion names are literal, even when they contain CBS syntax.
                Directive::Emotion => {}
                Directive::Inject => return Err(StageError::Unsupported(Cow::Borrowed("regex.inject"))),
                _ => admit_replacement(&entry.replacement)?,
            }
            Ok(())
        }).map_err(static_error)?;
        self.0.static_output_cache_patterns().try_for_each(admit_pattern).map_err(static_error)
    }

    /// Screen stored rules against the current history. The prompt machine supplies the count again after start triggers.
    pub(super) fn admit_process(scripts: &[Ir], character: &Ir, message_count: usize, budget: &Budget) -> Result<(), StageError> {
        let mut screen = Self::new(scripts, character, SharedText::new(Box::new(NoText)), budget)?;
        if !screen.0.set_message_count(Some(message_count)) { return Err(StageError::Invalid(Cow::Borrowed("script-runner-busy"))); }
        screen.0.admit_static(ScriptMode::EditProcess, 0, budget, |_| Ok(())).map_err(static_error)
    }

    pub(super) fn set_process_emotions(&mut self, emotions: ProcessEmotions) {
        self.1 = Some(emotions);
    }
}

// `Runner::admit_static` parses no CBS.
struct NoText;
impl TextProcessor for NoText {
    fn process(&mut self, _: &Text, _: &TextContext, _: &Budget) -> Result<TextOutput, StageError> {
        Err(StageError::Invalid(Cow::Borrowed("script-screen")))
    }
    fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> { Ok(()) }
}

fn static_error(error: StageError) -> StageError {
    match &error {
        StageError::Unsupported(name) if name.starts_with("regex.") => error,
        _ => script_error(error),
    }
}

fn script_error(error: StageError) -> StageError {
    match error {
        StageError::Unsupported(name) if name.starts_with("cbs") => StageError::Unsupported(name),
        StageError::Unsupported(name) => match &*name {
            "@@inject" => StageError::Unsupported(Cow::Borrowed("regex.inject")),
            _ => StageError::Unsupported(Cow::Borrowed("regex.engine")),
        },
        error => error,
    }
}

impl RouteScripts {
    /// Hands each run's text to the `editprocess` handlers the reservation sampled: the WebView runs the whole chain
    /// as one host request, as `processScriptFull` loops over `pluginV2.editprocess`.
    pub(super) fn with_process_hooks(mut self, host: Option<&super::cbs::HostCapture>) -> Self {
        if host.is_some_and(super::cbs::HostCapture::has_edit_process) {
            self.0.config_mut().expect("prompt script runner has not started").plugin_hooks.edit_process = 1;
        }
        self
    }

    fn finish(&mut self, step: Result<Step<ScriptOutput>, StageError>) -> Result<Step<ScriptOutput>, StageError> {
        let output = match step {
            Ok(Step::Done(output)) => output,
            Ok(Step::NeedsHost(request @ HostRequest::Conversation(ConversationRead::RepeatBackSource { .. }))) => return Ok(Step::NeedsHost(request)),
            Ok(Step::NeedsHost(request @ HostRequest::PluginHook { .. })) => return Ok(Step::NeedsHost(request)),
            // Prompt regex does not have any live script callbacks.
            Ok(Step::NeedsHost(_)) => return Err(StageError::Unsupported(Cow::Borrowed("regex.host"))),
            Err(error) => return Err(script_error(error)),
        };
        let report = self.0.report();
        if !output.effects.iter().all(is_injection) {
            self.2 = output.effects;
            return Err(StageError::Unsupported(Cow::Borrowed("regex.effect")));
        }
        // A search past the native limits, which TS finishes.
        if report.skipped.iter().any(|rule| matches!(rule.error, StageError::Limit(_))) {
            self.2 = output.effects;
            return Err(StageError::Unsupported(Cow::Borrowed("regex.limit")));
        }
        if !report.emotions.is_empty() {
            if let Some(emotions) = &self.1 {
                let mut names = emotions.0.lock().unwrap_or_else(PoisonError::into_inner);
                for event in &report.emotions {
                    if event.image.is_some() { record_emotion(&mut names, &event.name); }
                }
            }
        }
        Ok(Step::Done(output))
    }
}

// Script CBS runs without run_var. Only inject writes the rule input back to the conversation.
fn is_injection(effect: &Effect) -> bool {
    matches!(effect, Effect::Message(MessageEdit::SetData { data: Ir::Text(_), .. }))
}

impl ScriptRunner for RouteScripts {
    fn take_failure_effects(&mut self) -> Vec<Effect> {
        let mut effects = if self.2.is_empty() { self.0.take_failure_effects() } else { std::mem::take(&mut self.2) };
        effects.retain(is_injection);
        effects
    }

    fn set_prompt_message(&mut self, count: usize, index: usize) -> bool { self.0.set_prompt_message(count, index) }
    fn run(&mut self, request: ScriptRequest, budget: &Budget) -> Result<Step<ScriptOutput>, StageError> {
        self.2.clear();
        let step = self.0.run(request, budget);
        self.finish(step)
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<ScriptOutput>, StageError> {
        let step = self.0.resume(reply, budget);
        self.finish(step)
    }
}

impl ScriptRunner for ResponseScripts {
    fn run(&mut self, request: ScriptRequest, budget: &Budget) -> Result<Step<ScriptOutput>, StageError> {
        let step = self.0.run(request, budget)?;
        self.finish(step, budget)
    }

    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<ScriptOutput>, StageError> {
        let step = self.0.resume(reply, budget)?;
        self.finish(step, budget)
    }
}

impl ResponseScripts {
    pub(super) fn set_dynamic_assets(&mut self, assets: Option<dynamic_assets::DynamicAssets>) {
        self.1 = assets;
    }

    // A Lua, plugin or repeat-back reply can finish this pass of editoutput.
    fn finish(&mut self, step: Step<ScriptOutput>, budget: &Budget) -> Result<Step<ScriptOutput>, StageError> {
        match (step, &mut self.1) {
            (Step::Done(output), Some(assets)) => assets.run(output, budget).map(Step::Done),
            (step, _) => Ok(step),
        }
    }

    pub(super) fn emotion_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for event in &self.0.report().emotions {
            if event.image.is_some() { record_emotion(&mut names, &event.name); }
        }
        names
    }

    pub(super) fn set_output_limits(&mut self, limits: Arc<OutputLimits>) {
        self.0.set_output_limits(limits);
    }

    pub(super) fn needs_repeat_back(&mut self, chat_index: i64, budget: &Budget) -> Result<bool, StageError> {
        self.0.needs_repeat_back(chat_index, budget)
    }

    pub(super) fn enable_lua_output(&mut self) {
        self.0.config_mut().expect("response script runner has not started").lua_listeners = true;
    }

    /// Hands each run's text to the sampled `editoutput` handlers: the WebView runs the whole chain as one host
    /// request, as `processScriptFull` loops over `pluginV2.editoutput`.
    pub(super) fn enable_plugin_output(&mut self) {
        self.0.config_mut().expect("response script runner has not started").plugin_hooks.edit_output = 1;
    }
}

impl OutputScripts for ResponseScripts {
    fn set_message_count(&mut self, count: usize) -> bool { self.0.set_message_count(Some(count)) }
    fn take_emotions(&mut self, budget: &Budget) -> Result<Vec<Emotion>, StageError> {
        self.0.report().emotions.iter().map(|event| Ok(Emotion {
            name: event.name.copy(budget)?, image: event.image.as_ref().map(|image| image.copy(budget)).transpose()?,
        })).collect()
    }
    fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> {
        // The response's current-chat pass and its scripts share one CBS snapshot. The pass already applied the edit.
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::stage::{CbsConditions, ScriptMode};
    use risunest_ir::Limits;
    use std::sync::atomic::AtomicBool;

    // CBS that writes a chat variable on every parse, which the route's processor does only under `run_var`.
    struct Writes;
    impl TextProcessor for Writes {
        fn process(&mut self, input: &Text, _: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
            Ok(TextOutput { text: input.copy(budget)?, effects: vec![Effect::ChatVariable { name: Text::from_str("seen", budget)?, value: Ir::Undefined }] })
        }
        fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> { Ok(()) }
    }

    fn budget() -> Budget {
        Budget::new(Limits { max_owned_bytes: 1 << 24, max_json_bytes: 1 << 20, max_text_units: 1 << 20, max_values: 1 << 16,
            max_depth: 64, max_work: 1 << 30 }, Arc::new(AtomicBool::new(false))).unwrap()
    }

    #[test]
    fn a_cached_process_result_does_not_repeat_its_emotion() {
        let budget = budget();
        let rule = risunest_ir::parse_json(r#"{"type":"editprocess","in":"hello","out":"@@emo happy"}"#, &budget).unwrap();
        for (kind, expected) in [("character", vec!["happy"]), ("simple", vec![])] {
            let character = risunest_ir::parse_json(&format!(r#"{{"type":"{kind}","emotionImages":[["happy","assets/happy.png"]]}}"#), &budget).unwrap();
            let mut scripts = RouteScripts::new(std::slice::from_ref(&rule), &character, SharedText::new(Box::new(NoText)), &budget).unwrap();
            let emotions = ProcessEmotions::default();
            scripts.set_process_emotions(emotions.clone());
            for _ in 0..2 {
                let request = ScriptRequest { mode: ScriptMode::EditProcess, input: Text::from_str("hello", &budget).unwrap(),
                    chat_index: 0, conditions: CbsConditions::default() };
                assert!(matches!(scripts.run(request, &budget), Ok(Step::Done(_))));
            }
            assert_eq!(emotions.take(), expected, "{kind}");
        }
    }

    #[test]
    fn a_run_that_writes_declines() {
        let budget = budget();
        let mut scripts = RouteScripts::new(&[], &Ir::Null, SharedText::new(Box::new(Writes)), &budget).unwrap();
        let request = |input: &str| ScriptRequest { mode: ScriptMode::EditProcess, input: Text::from_str(input, &budget).unwrap(), chat_index: -1,
            conditions: CbsConditions::default() };
        assert!(matches!(scripts.run(request("plain"), &budget), Ok(Step::Done(_))));
        assert_eq!(scripts.run(request("{{x}}"), &budget).err(), Some(StageError::Unsupported(Cow::Borrowed("regex.effect"))));
    }
}
