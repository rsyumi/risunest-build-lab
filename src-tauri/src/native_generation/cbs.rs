//! The route's CBS stage: the native CBS processor over the stored records `risuChatParser` reads during a send.

use risunest_cbs_experimental::cbs::processor::{Calculator, LocalTime, Processor, Snapshot, Source, TimeZone};
use risunest_ir::clock::Clock;
use risunest_ir::history::HistoryRef;
use risunest_ir::rng::Rng;
use risunest_ir::stage::{Effect, ScopedTextProcessor, StageError, TextContext, TextOutput, TextProcessor, TextScope};
use risunest_ir::{json::parse_json, Budget, Charge, OwnedVec, Text, Value};
use risunest_prompt::machine::PromptInput;
use risunest_records::modules::{module_lorebooks, SelectedModules};
use risunest_records::root::copy;
use risunest_records::settings::Settings;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::mem::size_of;
use std::sync::Arc;
use super::{chat_template, inputs, prepare, profile};

mod host_capture;
mod model_record;

pub(crate) use host_capture::*;
pub(crate) use model_record::*;

/// The stored records and host state consumed by the send's CBS calls.
pub(super) fn snapshot(input: &PromptInput, budget: &Budget, host: Option<&HostCapture>) -> Result<Snapshot, StageError> {
    let crate::cbs_records::Records { user, mut database } =
        crate::cbs_records::read(input, None, true, budget, |settings, model|
            send_model_info(settings, model, host.and_then(HostCapture::provider), host, budget))?;
    database.local_time = host.and_then(HostCapture::time_zone).map(|zone| LocalTime { zone, ..LocalTime::default() });
    crate::cbs_records::send_snapshot(user, database, host.and_then(|host| host.cbs.as_ref()), budget)
}

// The page captures its state for every reservation, so a form declines only when that capture is missing or malformed.
fn refusal(error: StageError) -> StageError {
    let StageError::Unsupported(reason) = error else { return error };
    StageError::Invalid(format!("cbs-{reason}").into())
}

#[derive(Clone)]
pub(super) struct RouteText { text: Box<Processor<super::rng::SharedRng>> }

impl RouteText {
    pub(super) fn new(input: &PromptInput, budget: &Budget, rng: super::rng::SharedRng,
        clock: Arc<dyn Clock + Send + Sync>, host: Option<&HostCapture>) -> Result<Self, StageError> {
        let snapshot = snapshot(input, budget, host)?;
        Ok(Self { text: Box::new(Processor::with_clock(snapshot, rng, clock)) })
    }
}

impl TextProcessor for RouteText {
    fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        self.text.process(input, context, budget).map_err(refusal)
    }
    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        self.text.apply(effect, budget).map_err(refusal)
    }
}

/// A fixed `Date.now()` and `Math.random()` tape, as the TS oracles stub them: without a reading the run reads the
/// system clock, without a tape it draws from the operating system, and a run past its tape fails.
#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub(crate) struct Entropy { pub(crate) now: Option<f64>, pub(crate) draws: Option<Vec<f64>> }

#[cfg(test)]
impl Entropy {
    pub(crate) fn pinned(now: f64, draws: &[f64]) -> Self { Self { now: Some(now), draws: Some(draws.to_vec()) } }
}

/// Where a CBS run reads `Date.now()` and draws `Math.random()`.
pub(crate) enum Draws {
    /// The system clock at each reading and operating-system draws.
    Fresh,
    #[cfg(test)]
    Pinned(Entropy),
}

/// The CBS stage over [`snapshot`] with the reservation's host capture, reading `Date.now()` and drawing `Math.random()`
/// as `draws` says.
pub(super) fn processor(input: &PromptInput, budget: &Budget, draws: &Draws, host: Option<&HostCapture>)
    -> Result<Box<dyn TextProcessor + Send>, StageError> {
    let runtime = super::rng::RunEntropy::new(draws);
    processor_with_runtime(input, budget, runtime.rng, runtime.clock, host)
}

/// [`processor`] while no character is selected: what reads the character or its chat stays or is empty, as in the app.
pub(super) fn unselected_processor(input: &PromptInput, budget: &Budget, draws: &Draws, host: Option<&HostCapture>)
    -> Result<Box<dyn TextProcessor + Send>, StageError> {
    let mut snapshot = snapshot(input, budget, host)?;
    let Source::Database(database) = &mut snapshot.source;
    database.character = None;
    let runtime = super::rng::RunEntropy::new(draws);
    Ok(Box::new(RouteText { text: Box::new(Processor::with_clock(snapshot, runtime.rng, runtime.clock)) }))
}

pub(super) fn processor_with_runtime(input: &PromptInput, budget: &Budget, rng: super::rng::SharedRng,
    clock: Arc<dyn Clock + Send + Sync>, host: Option<&HostCapture>) -> Result<Box<dyn TextProcessor + Send>, StageError> {
    Ok(Box::new(RouteText::new(input, budget, rng, clock, host)?))
}

trait LuaProcessor: Send + Sync {
    fn processor(&self) -> Box<dyn ScopedTextProcessor + Send>;
    fn history_source(&self, budget: &Budget) -> Result<Option<HistoryRef>, StageError>;
    fn with(&self, effects: &[&Effect], budget: &Budget) -> Result<Arc<dyn LuaProcessor>, StageError>;
}

impl<R: Rng + Send + Sync + Clone + 'static> LuaProcessor for Processor<R> {
    fn processor(&self) -> Box<dyn ScopedTextProcessor + Send> { Box::new(self.clone()) }

    fn history_source(&self, budget: &Budget) -> Result<Option<HistoryRef>, StageError> {
        Processor::history_source(self, budget)
    }

    fn with(&self, effects: &[&Effect], budget: &Budget) -> Result<Arc<dyn LuaProcessor>, StageError> {
        let mut next = self.clone();
        for effect in effects { next.apply(effect, budget)?; }
        Ok(Arc::new(next))
    }
}

/// The stage's unedited CBS view. Each Lua job gets its own overlay on the shared host records
/// and continues drawing from the stage's clock and random source.
#[derive(Clone)]
pub(crate) struct LuaSeed {
    /// The entries of the module lorebooks, as one lorebook.
    pub(crate) module_lore: Arc<[Value]>,
    pub(crate) lore_rng: super::lua_lore::LoreRng,
    pub(crate) zero_toggles: Arc<HashSet<Vec<u16>>>,
    pub(crate) max_context: f64,
    pub(crate) template_default_variables: Arc<str>,
    pub(crate) username: Arc<str>,
    pub(crate) persona_prompt: Arc<str>,
    factory: Arc<dyn LuaProcessor>,
    _charge: Arc<Charge>,
}

impl LuaSeed {
    pub(super) fn capture(input: &PromptInput, modules: &SelectedModules, rng: super::rng::SharedRng,
        clock: Arc<dyn Clock + Send + Sync>, host: Option<&HostCapture>, budget: &Budget) -> Result<Self, StageError> {
        Self::new(snapshot(input, budget, host)?, modules, rng, clock, budget)
    }

    pub(crate) fn new<R: Rng + Send + Sync + Clone + 'static>(snapshot: Snapshot, modules: &SelectedModules, rng: R, clock: Arc<dyn Clock + Send + Sync>, budget: &Budget) -> Result<Self, StageError> {
        let Source::Database(database) = &snapshot.source;
        let records = modules.records().iter().collect::<Vec<_>>();
        let entries = module_lorebooks(&records, budget)?;
        let units = snapshot.user.len().saturating_add(database.persona_prompt.len()).saturating_add(database.template_default_variables.len());
        budget.work(units)?;
        let charge = budget.reserve_owned(units.saturating_mul(3).saturating_add(entries.len().saturating_mul(size_of::<Value>())))?;
        let username = String::from_utf16_lossy(&snapshot.user).into();
        let persona_prompt = String::from_utf16_lossy(&database.persona_prompt).into();
        let template_default_variables = String::from_utf16_lossy(&database.template_default_variables).into();
        let (max_context, zero_toggles) = (database.max_context, database.zero_toggles.clone());
        let lore_rng = super::lua_lore::LoreRng::new(rng.clone());
        let processor = Processor::with_clock(snapshot, rng, clock);
        // The CBS host converts entries to its JSON representation. Lua's exact comment lookup needs the original fields.
        let mut module_lore = OwnedVec::new(budget)?;
        for entry in entries { module_lore.push(copy(entry, budget)?)?; }
        Ok(Self { module_lore: [Value::Array(module_lore)].into(), lore_rng, zero_toggles, max_context, template_default_variables, username, persona_prompt,
            factory: Arc::new(processor), _charge: Arc::new(charge) })
    }

    pub(crate) fn processor(&self) -> Box<dyn ScopedTextProcessor + Send> { self.factory.processor() }

    pub(crate) fn history_source(&self, budget: &Budget) -> Result<Option<HistoryRef>, StageError> {
        self.factory.history_source(budget)
    }

    /// A later listener sees the current rows and earlier character and local lore edits together.
    pub(super) fn set_history(&mut self, messages: Value, edits: &[&Effect], budget: &Budget) -> Result<(), StageError> {
        let messages = Effect::Message(risunest_ir::stage::MessageEdit::Replace { messages });
        self.apply(&[&[&messages][..], edits].concat(), budget)
    }

    /// The next jobs read the records as `effects` leave them.
    pub(super) fn apply(&mut self, effects: &[&Effect], budget: &Budget) -> Result<(), StageError> {
        self.factory = self.factory.with(effects, budget)?;
        Ok(())
    }
}

/// The CBS a start trigger evaluates against its own variables (`risuChatParser` inside `runTrigger`): the prompt's
/// snapshot with its declines, drawing from the prompt's `Math.random()` and reading its clock.
pub(super) struct ScopedText { text: Processor<super::rng::SharedRng> }

impl TextProcessor for ScopedText {
    fn process(&mut self, input: &Text, context: &TextContext, budget: &Budget) -> Result<TextOutput, StageError> {
        self.text.process(input, context, budget).map_err(refusal)
    }
    fn apply(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        self.text.apply(effect, budget).map_err(refusal)
    }
}

impl Calculator for ScopedText {
    fn calc_string(&mut self, expression: &[u16], budget: &Budget) -> Result<Option<Text>, StageError> {
        self.text.calc_string(expression, budget).map_err(refusal)
    }
}

impl ScopedTextProcessor for ScopedText {
    fn process_scoped(&mut self, input: &Text, context: &TextContext, scope: TextScope<'_>, budget: &Budget) -> Result<Text, StageError> {
        self.text.process_scoped(input, context, scope, budget).map_err(|error| match error {
            // A truthy value other than a string, such as a number or object a trigger wrote, reads as a `{text, var}`
            // result: TS throws a TypeError reading its missing `var`. An object that holds one ends the same way here.
            StageError::Unsupported(name) if name == "matcher-result-var" => StageError::Invalid(name),
            error => refusal(error),
        })
    }
}

pub(super) fn scoped_processor(input: &PromptInput, budget: &Budget, rng: super::rng::SharedRng, clock: Arc<dyn Clock + Send + Sync>,
    host: Option<&HostCapture>) -> Result<ScopedText, StageError> {
    Ok(ScopedText { text: Processor::with_clock(snapshot(input, budget, host)?, rng, clock) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_cbs_experimental::cbs::processor::{AssetEntries, Character as Card, Chat, Database};
    use risunest_cbs_experimental::cbs::Units;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn global_variables_keep_nullish_defaults_and_stored_empty_text() {
        let budget = Budget::new(risunest_ir::Limits {
            max_owned_bytes: 1 << 24, max_json_bytes: 1 << 20, max_text_units: 1 << 20, max_values: 1 << 16,
            max_depth: 64, max_work: 1 << 20,
        }, Arc::new(AtomicBool::new(false))).unwrap();
        let parse = |json| parse_json(json, &budget).unwrap();
        let input = PromptInput {
            assets: Default::default(),
            history: None,
            root: parse(r#"{"globalChatVariables":{
                "rootNull":null,"rootEmpty":"","localNull":"root","localEmpty":"root","override":"root"
            }}"#),
            preset: None,
            character: parse(r#"{"chaId":"synthetic","name":"Card"}"#),
            conversation: parse(r#"{"id":"synthetic-chat","message":[],
                "GLGlobalVariables":{"localNull":null,"localEmpty":"","override":"local"}
            }"#),
            history_start: None,
            history_ended_at_all_before: false,
            continue_instruction: false,
        };
        let mut processor = processor(&input, &budget, &Draws::Fresh, None).unwrap();
        let source = Text::from_str(concat!("{{getglobalvar::rootNull}}|{{getglobalvar::rootEmpty}}|",
            "{{getglobalvar::localNull}}|{{getglobalvar::localEmpty}}|{{getglobalvar::override}}"), &budget).unwrap();
        let output = processor.process(&source, &TextContext::default(), &budget).unwrap();
        assert_eq!(output.text.as_unicode(), Some("null||root|root|local"));
    }

    #[test]
    fn the_lua_seed_keeps_prior_history_edits_in_a_later_listener() {
        let budget = Budget::new(prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap();
        let parse = |json| parse_json(json, &budget).unwrap();
        let rows = parse(r#"[{"role":"user","data":"first","extra":42},{"role":"char","data":"tail"}]"#);
        let input = PromptInput {
            assets: Default::default(), history: Some(risunest_records::history::stored(rows, 0)),
            root: parse("{}"), preset: None, character: parse(r#"{"chaId":"synthetic","name":"Card"}"#),
            conversation: parse(r#"{"id":"chat","message":[{"role":"char","data":"tail"}]}"#),
            history_start: None, history_ended_at_all_before: false, continue_instruction: false,
        };
        let modules = crate::script_records::selected_modules(&input, &budget).unwrap();
        let rng = super::super::rng::RunEntropy::new(&Draws::Fresh);
        let mut seed = LuaSeed::capture(&input, &modules, rng.rng, rng.clock, None, &budget).unwrap();
        let text = |value| Text::from_str(value, &budget).unwrap();
        seed.apply(&[&Effect::Message(risunest_ir::stage::MessageEdit::SetData {
            index: 0.0, data: Value::Text(text("edited")),
        })], &budget).unwrap();
        let mut later = seed.processor();
        let output = later.process(&text("{{previous_chat_log::0}}|{{lastmessage}}"), &TextContext::default(), &budget).unwrap();
        assert_eq!(output.text.as_unicode(), Some("edited|tail"));
        let view = seed.history_source(&budget).unwrap().unwrap();
        let row = view.read(0, risunest_ir::history::Projection::Full, &budget).unwrap();
        assert_eq!(risunest_ir::json::stringify(&row, &budget).unwrap().unwrap().as_unicode(),
            Some(r#"{"role":"user","data":"edited","extra":42}"#));
    }

    // The send snapshot field by field: maps sorted, values as `JSON.stringify` writes them.
    fn describe(snapshot: Snapshot, budget: &Budget) -> String {
        use std::collections::BTreeMap;
        use std::fmt::Write as _;
        let text = |units: &[u16]| String::from_utf16_lossy(units);
        let opt = |units: &Option<Units>| units.as_deref().map_or("<undefined>".to_owned(), |units| format!("{:?}", text(units)));
        let json = |value: &Value| risunest_ir::json::stringify(value, budget).unwrap()
            .map_or("<undefined>".to_owned(), |text| String::from_utf16_lossy(&text.units().collect::<Vec<_>>()));
        let list = |values: &[Value]| format!("[{}]", values.iter().map(json).collect::<Vec<_>>().join(","));
        let entries = |values: &Option<Vec<Value>>| values.as_deref().map_or("<undefined>".to_owned(), list);
        let assets = |entries: &Option<AssetEntries>| match entries {
            None => "<undefined>".to_owned(),
            Some(AssetEntries::Loaded(entries)) => list(entries),
            Some(AssetEntries::Stored(reader)) => format!("{reader:?}"),
        };
        let lore = |lorebooks: &[AssetEntries]| format!("[{}]", lorebooks.iter().flat_map(|entries| match entries {
            AssetEntries::Loaded(entries) => entries.iter().map(json),
            AssetEntries::Stored(_) => panic!("a send reads whole records"),
        }).collect::<Vec<_>>().join(","));
        let map = |values: &HashMap<Units, Units>| {
            format!("{:?}", values.iter().map(|(key, value)| (text(key), text(value))).collect::<BTreeMap<_, _>>())
        };
        let Snapshot { user, source, consistant_char, tokenize_accurate, declined } = snapshot;
        let Source::Database(database) = source;
        let Database { character, persona_prompt, main_prompt, jailbreak, global_note, author_notes, template_default_variables,
            global_variables, zero_toggles, model, sub_model, jailbreak_toggle, max_context, trigger_id, viewport, modules, module_lorebooks,
            model_info, language, platform, local_time } = *database;
        let mut out = String::new();
        writeln!(out, "user={:?} consistant_char={consistant_char} tokenize_accurate={tokenize_accurate}", text(&user)).unwrap();
        writeln!(out, "declined={declined:?}").unwrap();
        writeln!(out, "persona_prompt={:?} main_prompt={} jailbreak={} global_note={}", text(&persona_prompt), opt(&main_prompt),
            opt(&jailbreak), opt(&global_note)).unwrap();
        writeln!(out, "author_notes={:?} template_default_variables={:?}", author_notes.iter().map(|note| text(note)).collect::<Vec<_>>(),
            text(&template_default_variables)).unwrap();
        writeln!(out, "global_variables={} zero_toggles={:?}", map(&global_variables),
            zero_toggles.iter().map(|key| text(key)).collect::<std::collections::BTreeSet<_>>()).unwrap();
        writeln!(out, "model={} sub_model={} jailbreak_toggle={jailbreak_toggle} max_context={max_context} trigger_id={}", opt(&model),
            opt(&sub_model), opt(&trigger_id)).unwrap();
        writeln!(out, "viewport={viewport:?} language={} platform={platform:?} local_time={local_time:?}", opt(&language)).unwrap();
        let modules = modules.iter().map(|module| format!("{}:{}", json(&module.namespace), assets(&module.assets))).collect::<Vec<_>>();
        writeln!(out, "modules={modules:?} module_lorebooks={}", lore(&module_lorebooks)).unwrap();
        writeln!(out, "model_info={}", model_info.as_ref().map_or("<none>".to_owned(), json)).unwrap();
        let Some(Card { id, name, nickname, personality, description, scenario, example_message, first_message, alternate_greetings,
            default_variables, global_lore, emotion_images, additional_assets, prebuilt_asset_command, prebuilt_asset_exclude, chat }) = character
        else {
            writeln!(out, "character=<none>").unwrap();
            return out;
        };
        writeln!(out, "character id={:?} name={:?} nickname={:?} personality={} description={} scenario={} example_message={}",
            text(&id), text(&name), text(&nickname), opt(&personality), opt(&description), opt(&scenario), opt(&example_message)).unwrap();
        writeln!(out, "first_message={} alternate_greetings={:?} default_variables={:?}", opt(&first_message),
            alternate_greetings.iter().map(|greeting| text(greeting)).collect::<Vec<_>>(), text(&default_variables)).unwrap();
        writeln!(out, "global_lore={} emotion_images={} additional_assets={} prebuilt_asset_command={prebuilt_asset_command} \
            prebuilt_asset_exclude={}", lore(&[global_lore]), assets(&emotion_images), assets(&additional_assets),
            entries(&prebuilt_asset_exclude)).unwrap();
        let Chat { id, first_message_index, note, variables, unreadable_variables, local_variables, messages,
            local_lore, window_start, history_source: _ } = chat;
        writeln!(out, "chat id={} first_message_index={first_message_index} note={}", opt(&id),
            note.as_ref().map_or("<undefined>".to_owned(), json)).unwrap();
        writeln!(out, "variables={} unreadable_variables={:?} local_variables={}", map(&variables),
            unreadable_variables.iter().map(|key| text(key)).collect::<std::collections::BTreeSet<_>>(), map(&local_variables)).unwrap();
        writeln!(out, "messages={} local_lore={} window_start={window_start:?}", list(&messages), lore(&[local_lore])).unwrap();
        out
    }

    // The snapshots the send's CBS reads for a battery of stored records, compared with the committed rendering; with
    // `RUST_CORE_SEND_SNAPSHOT_WRITE=1` the rendering is written instead.
    #[test]
    fn send_snapshot_reads_the_stored_records_as_pinned() {
        let budget = Budget::new(risunest_ir::Limits {
            max_owned_bytes: 1 << 24, max_json_bytes: 1 << 20, max_text_units: 1 << 20, max_values: 1 << 16,
            max_depth: 64, max_work: 1 << 28,
        }, Arc::new(AtomicBool::new(false))).unwrap();
        let parse = |json: &str| parse_json(json, &budget).unwrap();
        let input = |root: &str, preset: Option<&str>, character: &str, conversation: &str, history_start| PromptInput {
            assets: Default::default(),
            history: None,
            root: parse(root), preset: preset.map(parse), character: parse(character), conversation: parse(conversation), history_start,
            history_ended_at_all_before: false, continue_instruction: false,
        };
        let rich = input(
            r#"{"username":"Root User","personaPrompt":"root persona","personas":[{"id":"p-1","name":"Bound Name",
                "personaPrompt":"bound prompt {{char}}","note":"","icon":""}],"selectedPersona":"p-1",
                "authorNotePresets":[{"id":"an-1","name":"Preset","text":"preset note text"}],
                "globalChatVariables":{"g1":"root","g2":null,"g3":5,"g4":{"x":1}},"templateDefaultVariables":"t1=template\nt2=two",
                "customPromptTemplateToggle":"root=Root",
                "language":"ko","enabledModules":["m-1"],"modules":[{"id":"m-1","name":"M","namespace":"ns","customModuleToggle":"module=Module"},
                {"id":"m-2","name":"Off","customModuleToggle":"off=Off"}]}"#,
            Some(r#"{"name":"P","aiModel":"claude-sonnet-4-6","subModel":"sub","mainPrompt":"main {{user}}","jailbreak":"jb",
                "globalNote":"gn","jailbreakToggle":true,"maxContext":12345,"templateDefaultVariables":"t1=preset",
                "customPromptTemplateToggle":"switch=Switch\nselect=Select=select=a,b\ntext=Text=text",
                "promptTemplate":[{"type":"plain","text":"x","role":"system","type2":"normal"},{"type":"authornote","defaultText":""},
                {"type":"authornote","defaultText":"template note"}]}"#),
            r#"{"chaId":"char-1","name":"Card","nickname":"Nick","personality":"pers","desc":"desc","scenario":"scen",
                "exampleMessage":"ex","firstMessage":"first","alternateGreetings":["alt0",7,null],"defaultVariables":"d1=char\nt1=char",
                "emotionImages":[["happy","asset-1"]],"additionalAssets":[["bg","asset-2","png"]],"prebuiltAssetCommand":true,
                "prebuiltAssetExclude":["x"],"firstMsgIndex":0,"globalLore":[{"key":"k","content":"c"}],
                "customModuleToggle":"own=Own"}"#,
            r#"{"id":"chat-1","fmIndex":1,"authorNotePreset":{"id":"an-1","fingerprint":"0:811c9dc5"},
                "scriptstate":{"$a":"1","$b":null,"$c":2,"$d":{"o":1},"$e":"","plain":"kept"},
                "GLGlobalVariables":{"g1":"local","g2":"null","g5":""},"bindedPersona":"p-1","localLore":[{"key":"l"}],
                "modules":["m-1"],"message":[{"role":"user","data":"hi","chatId":"m0","time":1000},{"role":"char","data":"yo","chatId":"m1"}]}"#,
            Some(2),
        );
        let plain = input(
            r#"{"username":"Root User","personaPrompt":"root persona"}"#,
            None,
            r#"{"chaId":"char-2","name":"Plain"}"#,
            r#"{"id":"chat-2","note":"raw note","authorNotePreset":{"id":"an-1","fingerprint":"1:00000000"},"message":[]}"#,
            None,
        );
        let host = HostCapture::new(vec![(0, 32_400_000)], 4_000_000_000_000);
        let mut out = String::new();
        out.push_str("## rich\n");
        out.push_str(&describe(snapshot(&rich, &budget, Some(&host)).unwrap(), &budget));
        out.push_str("## rich without host\n");
        out.push_str(&describe(snapshot(&rich, &budget, None).unwrap(), &budget));
        out.push_str("## plain\n");
        out.push_str(&describe(snapshot(&plain, &budget, None).unwrap(), &budget));
        for (model, extra) in [
            (r#""reverse_proxy""#, r#","customAPIFormat":2,"enableCustomFlags":true,"customFlags":[1,99]"#),
            (r#""openrouter""#, ""), (r#""nanogpt""#, ""), (r#""claude-sonnet-4-6""#, ""), (r#""gpt-5.5""#, ""),
            (r#""gpt-5.5-response-api""#, ""), (r#""deepseek-chat""#, ""), (r#""gemini-flash-lite-latest""#, ""),
            (r#""ollama-hosted""#, ""), (r#""ollama-hosted""#, r#","enableCustomFlags":true"#), (r#""ollama-cloud""#, ""),
            (r#""unknown-model""#, ""), ("17", ""),
        ] {
            let preset = format!(r#"{{"name":"P","aiModel":{model}{extra}}}"#);
            let arm = input(r#"{}"#, Some(&preset), r#"{"chaId":"c"}"#, r#"{"message":[]}"#, None);
            let Snapshot { source: Source::Database(database), declined, .. } = snapshot(&arm, &budget, None).unwrap();
            let info = database.model_info.as_ref().map_or("<none>".to_owned(), |value| {
                String::from_utf16_lossy(&risunest_ir::json::stringify(value, &budget).unwrap().unwrap().units().collect::<Vec<_>>())
            });
            out.push_str(&format!("## model {model}{extra}\nmodel_info={info}\ndeclined={declined:?}\n"));
        }
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/rust-core/native-generation/send-cbs-snapshot.txt");
        if std::env::var("RUST_CORE_SEND_SNAPSHOT_WRITE").as_deref() == Ok("1") {
            std::fs::write(&path, &out).unwrap();
            return;
        }
        let expected = include_str!("../../../tests/fixtures/rust-core/native-generation/send-cbs-snapshot.txt");
        assert!(!expected.is_empty(), "the pinned rendering is missing");
        for (line, (actual, expected)) in out.lines().zip(expected.lines()).enumerate() {
            assert_eq!(actual, expected, "line {}", line + 1);
        }
        assert_eq!(out.lines().count(), expected.lines().count());
    }
}

#[cfg(test)]
#[test]
fn buffered_cbs_reads_the_catalog_model_from_the_bound_preset() {
    use super::prepare::{prompt_input, PREPARATION_LIMITS};
    use crate::persistent_store::generation::preparation_tests::{database, stored};

    use serde_json::json;

    for (id, expected_name, short_name, format, provider, tokenizer) in [
        ("custom", "Plugin Legacy", "Plugin Legacy", 12, 4, 0),
        ("ollama-hosted", "Local", "Local", 15, 16, 0),
        ("ollama-cloud", "Cloud", "Cloud", 15, 16, 0),
        ("reverse_proxy", "Custom API", "Custom API", 0, 4, 0),
        ("claude-sonnet-4-6", "Claude 4.6 Sonnet", "4.6 Sonnet", 2, 1, 6),
        ("gemini-flash-lite-latest", "Gemini Flash Lite Latest", "Gemini Flash Lite Latest", 5, 2, 10),
        ("gemini-flash-lite-latest-vertex", "Gemini Flash Lite Latest Vertex", "Gemini Flash Lite Latest", 6, 3, 10),
        ("novelai_kayra", "Kayra", "Kayra", 9, 8, 5),
        ("novellist", "SuperTrin", "SuperTrin", 7, 6, 7),
        ("novellist_damsel", "Damsel", "Damsel", 7, 6, 7),
        ("instructgpt35", "InstructGPT-3.5", "InstructGPT-3.5", 1, 0, 1),
        ("echo_model", "Echo", "Echo", 19, 14, 0),
        ("horde:::worker/Model", "worker/Model", "worker/Model", 16, 10, 0),
    ] {
        let card = database(&json!({"root":{"aiModel":"ollama-hosted"},"preset":{"aiModel":id,
            "customAPIFormat":2, "enableCustomFlags":id == "reverse_proxy" || id.starts_with("ollama-"), "customFlags":[4]}}));
        let (_directory, mut store, intent) = stored(&card);
        let captured = store.generation_preparation_snapshot(&intent).unwrap();
        let budget = Budget::new(PREPARATION_LIMITS, std::sync::Arc::default()).unwrap();
        let input = prompt_input(&captured, &budget).unwrap();
        let Source::Database(database) = snapshot(&input, &budget, captured.host.as_ref()).unwrap().source;
        let model = database.model_info.unwrap_or_else(|| panic!("{id}: CBS model info missing"));
        let Some(Value::Text(name)) = model.get(b"name", &budget).unwrap() else { panic!("model name missing") };
        assert_eq!(name.as_unicode(), Some(expected_name));
        let mut host = HostCapture::new(vec![(0, 0)], 1000);
        host.cbs = Some(crate::cbs_records::CbsHost { screen_width: 1, screen_height: 1, app_version: "1".into(), language: "en".into(),
            browser_language: "fr-CA".into(), trigger_id: None, locale_formats: None });
        let mut cbs = processor(&input, &budget, &Draws::Fresh, Some(&host)).unwrap();
        let metadata = concat!(
            "{{metadata::modelName}} / {{metadata::modelshortname}} / {{metadata::modelinternalid}} / ",
            "{{metadata::modelformat}} / {{metadata::modelprovider}} / {{metadata::modeltokenizer}}");
        let source = Text::from_str(&format!("Prefill={{{{prefill_supported}}}}. {metadata}"), &budget).unwrap();
        let result = cbs.process(&source, &TextContext::default(), &budget).unwrap();
        let internal = match id {
            "instructgpt35" => "gpt-3.5-turbo-instruct",
            "gemini-flash-lite-latest-vertex" => "gemini-flash-lite-latest",
            _ => id.strip_prefix("horde:::").unwrap_or(id),
        };
        let expected = format!("Prefill=0. {expected_name} / {short_name} / {internal} / {format} / {provider} / {tokenizer}");
        assert_eq!(result.text.as_unicode(), Some(expected.as_str()));
        let browser = Text::from_str("{{metadata::browserlanguage}}", &budget).unwrap();
        assert_eq!(cbs.process(&browser, &TextContext::default(), &budget).unwrap().text.as_unicode(), Some("fr-CA"));
    }
}
