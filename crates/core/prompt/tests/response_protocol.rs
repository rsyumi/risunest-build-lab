//! The response stage's host protocol: declines before any host request or effect, misuse, cancellation, effect
//! delivery, the output trigger seam, and the effect applier.

mod response_support;

use response_support::*;
use risunest_cbs_experimental::cbs::processor::{Character, Chat, Database, Processor, Snapshot, Source};
use risunest_ir::rng::Tape;
use risunest_ir::stage::{
    Effect, HostReply, HostRequest, LuaMode, LuaReply, LuaTrigger, MessageEdit, PageCall, ScriptMode, ScriptOutput, ScriptRequest, ScriptRunner, StageError, Step, TriggerOutput,
    TriggerRequest, TriggerRunner,
};
use risunest_ir::{Budget, Value};
use risunest_prompt::response::{
    apply_conversation_effect, stream_snapshot, Emotion, OutputScripts, OutputTriggers, PassPolicy, Reply, ResponseEffect,
    ResponseInput, ResponseOutcome, ResponseStage,
};
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const CHARACTER: &str = r#"{"chaId":"character","name":"Synthetic character","type":"character","firstMessage":"Hello.","alternateGreetings":[],"customscript":[],"triggerscript":[]}"#;
const CONVERSATION: &str = r#"{"id":"conversation","fmIndex":-1,"scriptstate":{"$mood":"calm"},"message":[{"role":"user","data":"Question?","chatId":"message-a"}]}"#;

fn entry(character: &str, reply: &str, settings: &str, hooks: usize, budget: &Budget) -> Value {
    parse(&format!(r#"{{"response":{reply},"continue":false,"generationId":"generation","saying":"character","generationInfo":{{"generationId":"generation"}},
        "promptInfo":{{}},"character":{character},"presetRegex":[],"settings":{settings},"plugins":{{"editoutput":{hooks},"chatOutput":0}},
        "conversation":{CONVERSATION}}}"#), budget)
}

const PLAIN: &str = r#"{"removeIncompleteResponse":false,"ttsAutoSpeech":false}"#;
const ONE: &str = r#"{"type":"success","result":"Answer."}"#;
const TWO: &str = r#"{"type":"multiline","result":[["char","First."],["char","Second."]]}"#;

fn stage(entry: &Value, adjust: impl FnOnce(&mut ResponseInput), triggers: Option<Box<dyn OutputTriggers + Send>>, budget: &Budget) -> ResponseStage {
    let mut inputs = inputs(entry, budget);
    adjust(&mut inputs.input);
    let stages = stages(&mut inputs, triggers, budget);
    ResponseStage::new(inputs.input, stages)
}

fn hooked(_: usize, request: &HostRequest, budget: &Budget) -> HostReply {
    match request {
        HostRequest::PluginHook { payload: Value::Text(data), .. } => {
            let mut data = data.copy(budget).unwrap();
            data.append(&text(" [h]", budget)).unwrap();
            HostReply::Value(Value::Text(data))
        }
        other => panic!("unexpected request {other:?}"),
    }
}

fn declined(result: &Result<Step<ResponseOutcome>, StageError>, name: &str) -> bool {
    matches!(result, Err(StageError::Unsupported(declined)) if declined == name)
}

const OUTPUT_TRIGGER: &str = r#"{"chaId":"character","name":"Synthetic character","type":"character","firstMessage":"Hello.","alternateGreetings":[],"customscript":[],
    "triggerscript":[{"comment":"","type":"output","conditions":[],"effect":[{"type":"setvar","operator":"=","var":"seen","value":"yes"}]}]}"#;

#[test]
fn windowed_response_uses_absolute_script_and_edit_indices_with_a_physical_output_slot() {
    let budget = budget();
    let fixture = entry(CHARACTER, ONE, PLAIN, 0, &budget);
    let mut inputs = inputs(&fixture, &budget);
    inputs.input.history_start = 1007;
    inputs.input.conversation = parse(r#"{"message":[{"role":"user","data":"Question for {{char}}.","chatId":"message-a"}],
        "rerollRecovery":{"phase":"generating","startIndex":1007,"outputs":{}}}"#, &budget);
    let make_processor = || Processor::new(Snapshot {
        source: Source::Database(Box::new(Database {
            character: Some(Character { name: units(&inputs.name), chat: Chat {
                window_start: Some(inputs.input.history_start),
                messages: values(field(&inputs.input.conversation, "message", &budget).unwrap())
                    .iter().map(|row| copy(row, &budget)).collect(),
                ..Chat::default()
            }, ..Character::default() }),
            ..Database::default()
        })),
        ..Snapshot::default()
    }, Tape::new(Vec::new()));
    let script = risunest_regex::script::CustomScript::from_value(
        &parse(r#"{"comment":"","in":"Answer","out":"Index {{chatindex}}","type":"editoutput"}"#, &budget), &budget).unwrap();
    let config = risunest_regex::runner::ScriptRunnerConfig::new(vec![script]);
    let processor = make_processor();
    let scripts = make_processor();
    let mut stages = stages(&mut inputs, None, &budget);
    stages.text = Box::new(processor);
    stages.scripts = Box::new(Scripts(risunest_regex::runner::Runner::new(config, scripts, risunest_regex::cache::ResultLimits::NORMAL)));
    let mut stage = ResponseStage::new(inputs.input, stages);
    let Step::Done(ResponseOutcome::Applied(applied)) = stage.start(&budget).unwrap() else { panic!("response did not complete") };
    assert_eq!(applied.output, 1);
    assert_eq!(string(&applied.result), "Index 1008.");
    assert!(applied.effects.iter().any(|effect| matches!(effect,
        ResponseEffect::Conversation(Effect::Message(MessageEdit::SetData { index: 1007.0, .. })))));
    let rows = values(field(stage.conversation(), "message", &budget).unwrap());
    assert_eq!(field(&rows[0], "data", &budget).unwrap().to_text(&budget).unwrap().as_unicode(), Some("Question for Synthetic character."));
    let recovery = field(stage.conversation(), "rerollRecovery", &budget).unwrap();
    assert_eq!(json(field(recovery, "startIndex", &budget).unwrap(), &budget), "1007");
    assert_eq!(json(field(recovery, "firstOutput", &budget).unwrap(), &budget), r#"{"id":"generation","offset":1}"#);
}

fn stream_processor(input: &ResponseInput, budget: &Budget) -> Processor<Tape> {
    Processor::new(Snapshot {
        user: "Synthetic user".encode_utf16().collect(),
        source: Source::Database(Box::new(Database {
            character: Some(Character { chat: Chat {
                window_start: Some(input.history_start),
                messages: values(field(&input.conversation, "message", budget).unwrap()).iter()
                    .map(|row| copy(row, budget)).collect(),
                variables: [("n".encode_utf16().collect(), "0".encode_utf16().collect())].into(),
                ..Chat::default()
            }, ..Character::default() }),
            ..Database::default()
        })),
        ..Snapshot::default()
    }, Tape::new(Vec::new()))
}

#[test]
fn streamed_output_trims_before_scripts_and_parses_variable_writes_only_on_completion() {
    use risunest_regex::{cache::ResultLimits, runner::{Runner, ScriptRunnerConfig}, script::CustomScript};

    let budget = budget();
    let fixture = entry(CHARACTER, ONE, PLAIN, 0, &budget);
    let mut inputs = inputs(&fixture, &budget);
    inputs.input.history_start = 1007;
    inputs.input.settings.remove_incomplete_response = true;
    let source = [r#"{"in":"^Hi ","out":"Hi [{{chatindex}}] ","type":"editoutput"}"#,
        r#"{"in":"\\}$","out":"} script tail","type":"editoutput"}"#];
    let make_scripts = |cache| {
        let rules = source.map(|script| CustomScript::from_value(&parse(script, &budget), &budget).unwrap());
        let mut config = ScriptRunnerConfig::new(rules.into());
        config.result_cache = cache;
        Scripts(Runner::new(config, stream_processor(&inputs.input, &budget), ResultLimits::NORMAL))
    };
    let mut preview = make_scripts(false);
    preview.apply(&Effect::Message(MessageEdit::Append {
        role: risunest_ir::chat::MessageRole::Char, data: Value::Text(text("", &budget)), chat_id: text("generation", &budget),
    }), &budget).unwrap();
    let raw = "  Hi {{user}}.{{addvar::n::1}}unfinished  ";
    let mut previous = text("", &budget);
    for _ in 0..2 {
        previous = stream_snapshot(&mut preview, &text(raw, &budget), 1008, true, &budget).unwrap();
        assert_eq!(string(&previous), "Hi [1008] Synthetic user.{{addvar::n::1}} script tail");
    }
    let runtime_check = stream_snapshot(&mut preview, &text("{{getvar::n}}", &budget), 1008, false, &budget).unwrap();
    assert_eq!(string(&runtime_check), "0");

    let final_scripts = make_scripts(true);
    let final_text = stream_processor(&inputs.input, &budget);
    let mut stages = stages(&mut inputs, None, &budget);
    stages.text = Box::new(final_text);
    stages.scripts = Box::new(final_scripts);
    inputs.input.reply = Reply::Streamed { cumulative: text(raw, &budget), previous };
    let mut stage = ResponseStage::new(inputs.input, stages);
    let Step::Done(ResponseOutcome::Applied(applied)) = stage.start(&budget).unwrap() else { panic!("stream did not complete") };
    assert_eq!(applied.output, 1);
    assert_eq!(string(&applied.result), "  Hi {{user}}.{{addvar::n::1}}");
    let rows = values(field(stage.conversation(), "message", &budget).unwrap());
    assert_eq!(rows.len(), 2);
    assert_eq!(field(&rows[1], "data", &budget).unwrap().to_text(&budget).unwrap().as_unicode(),
        Some("Hi [1008] Synthetic user. script tail"));
    let state = field(stage.conversation(), "scriptstate", &budget).unwrap();
    assert_eq!(field(state, "$n", &budget).unwrap().to_text(&budget).unwrap().as_unicode(), Some("1"));
}

#[test]
fn streamed_output_cbs_reads_previous_text_at_the_transient_reply_slot() {
    use risunest_regex::{cache::ResultLimits, runner::{Runner, ScriptRunnerConfig}};

    let budget = budget();
    let fixture = entry(CHARACTER, ONE, PLAIN, 0, &budget);
    let suffix = "{{lastmessage}} / {{lastmessageid}} / {{chatindex}}";
    let run = |continuing, conversation: &str| {
        let mut inputs = inputs(&fixture, &budget);
        inputs.input.history_start = 1007;
        inputs.input.continue_generation = continuing;
        inputs.input.conversation = parse(conversation, &budget);
        inputs.input.reply = Reply::Streamed {
            cumulative: text(suffix, &budget),
            previous: text("Previous preview", &budget),
        };
        let final_text = stream_processor(&inputs.input, &budget);
        let final_scripts = stream_processor(&inputs.input, &budget);
        let mut stages = stages(&mut inputs, None, &budget);
        stages.text = Box::new(final_text);
        stages.scripts = Box::new(Scripts(Runner::new(ScriptRunnerConfig::new(Vec::new()), final_scripts, ResultLimits::NORMAL)));
        let mut stage = ResponseStage::new(inputs.input, stages);
        let Step::Done(ResponseOutcome::Applied(applied)) = stage.start(&budget).unwrap() else { panic!("stream did not complete") };
        assert_eq!(applied.output, 1);
        assert_eq!(string(&applied.result), suffix);
        stage
    };
    let stage = run(false, r#"{"message":[{"role":"user","data":"{{lastmessage}} / {{lastmessageid}}","chatId":"message-a"}]}"#);
    let rows = values(field(stage.conversation(), "message", &budget).unwrap());
    assert_eq!(rows.len(), 2);
    let data = |index: usize| field(&rows[index], "data", &budget).unwrap().to_text(&budget).unwrap();
    assert_eq!(data(1).as_unicode(), Some("Previous preview / 1008 / 1008"));
    assert_eq!(data(0).as_unicode(), Some("Previous preview / 1008 / 1008 / 1008"));

    let stage = run(true, r#"{"message":[{"role":"char","data":"{{lastmessage}} / {{lastmessageid}}","chatId":"message-a"},
        {"role":"user","data":"  Base ","chatId":"message-b","time":17}]}"#);
    let rows = values(field(stage.conversation(), "message", &budget).unwrap());
    assert_eq!(rows.len(), 2);
    let read = |index: usize, key: &str| string(&field(&rows[index], key, &budget).unwrap().to_text(&budget).unwrap());
    assert_eq!(read(1, "data"), "Base Previous preview / 1008 / 1008");
    assert_eq!(read(1, "role"), "user");
    assert_eq!(read(1, "chatId"), "message-b");
    assert_eq!(read(1, "time"), "17");
    assert_eq!(read(0, "data"), "Base Previous preview / 1008 / 1008 / 1008");

    let stage = run(true, r#"{"message":[{"role":"char","data":"Earlier","chatId":"shared"},
        {"role":"user","data":"Base ","chatId":"shared","time":17}]}"#);
    let rows = values(field(stage.conversation(), "message", &budget).unwrap());
    assert_eq!(rows.len(), 2);
    assert_eq!(json(&rows[0], &budget), r#"{"role":"char","data":"Earlier","chatId":"shared"}"#);
    assert_eq!(json(&rows[1], &budget), r#"{"role":"user","data":"Base Previous preview / 1008 / 1008","chatId":"shared","time":17,"generationInfo":{"generationId":"generation"},"promptInfo":{}}"#);
}

#[test]
fn streamed_repeat_back_reads_the_previous_message_with_the_output_role() {
    let budget = budget();
    let character = CHARACTER.replace(r#""customscript":[]"#,
        r#""customscript":[{"in":"q[0-9]","out":"@@repeat_back end","type":"editoutput"}]"#);
    let fixture = entry(&character, ONE, PLAIN, 0, &budget);
    for (continuing, expected) in [(false, "moreq2"), (true, "Base moreq1")] {
        let mut stage = stage(&fixture, |input| {
            input.history_start = 1007;
            input.continue_generation = continuing;
            input.conversation = parse(r#"{"message":[{"role":"user","data":"q1","chatId":"first"},
                {"role":"char","data":"q2","chatId":"second"},{"role":"user","data":"Base ","chatId":"tail"}]}"#, &budget);
            input.reply = Reply::Streamed { cumulative: text("more", &budget), previous: text("Preview", &budget) };
        }, None, &budget);
        let Step::Done(ResponseOutcome::Applied(applied)) = stage.start(&budget).unwrap() else { panic!("stream did not complete") };
        let rows = values(field(stage.conversation(), "message", &budget).unwrap());
        assert_eq!(string(&field(&rows[applied.output], "data", &budget).unwrap().to_text(&budget).unwrap()), expected);
    }
}

#[test]
fn streamed_output_script_failure_leaves_the_durable_prefix_available_for_closing() {
    let budget = budget();
    let fixture = entry(OUTPUT_TRIGGER, ONE, PLAIN, 1, &budget);
    let mut stage = stage(&fixture, |input| input.reply = Reply::Streamed {
        cumulative: text("Raw failed snapshot.", &budget),
        previous: text("Previous preview.", &budget),
    }, Some(Box::new(Triggers::default())), &budget);
    assert!(matches!(stage.start(&budget), Ok(Step::NeedsHost(HostRequest::PluginHook { .. }))));
    let failure = text("Output script failed.", &budget);
    let result = stage.resume(HostReply::Failed { message: failure.copy(&budget).unwrap() }, &budget);
    assert!(matches!(result, Err(StageError::Host(message)) if message.iter().copied().eq(failure.units())));
    assert!(!stage.output_trigger_started());
    assert!(stage.take_effects().is_empty(), "failed candidate must not replace the previous publication");
    let rows = values(field(stage.conversation(), "message", &budget).unwrap());
    assert_eq!(rows.len(), 1);
}

#[test]
fn buffered_output_keeps_lua_edits_when_later_processing_fails() {
    let budget = budget();
    let fixture = entry(CHARACTER, ONE, PLAIN, 1, &budget);
    let mut inputs = inputs(&fixture, &budget);
    inputs.input.reply = Reply::Success(text("  Answer.  ", &budget));
    inputs.input.history_start = 1007;
    inputs.lua_listeners = true;
    let stages = stages(&mut inputs, None, &budget);
    let mut stage = ResponseStage::new(inputs.input, stages);
    assert!(matches!(stage.start(&budget), Ok(Step::NeedsHost(HostRequest::Lua {
        mode: LuaMode::Script(ScriptMode::EditOutput), trigger: LuaTrigger::Edit { index: Some(1008) },
        payload: Value::Text(input), ..
    })) if input.as_unicode() == Some("Answer.")));

    let listener = HostReply::Lua(LuaReply {
        value: Value::Text(text("Listener output.", &budget)),
        effects: vec![
            Effect::Message(MessageEdit::SetData { index: -1.0, data: Value::Text(text("Edited question.", &budget)) }),
            Effect::Message(MessageEdit::SetData { index: 1008.0, data: Value::Text(text("Ignore the future row.", &budget)) }),
            Effect::ChatVariable { name: text("mood", &budget), value: Value::Text(text("bright", &budget)) },
        ],
        stop_sending: false,
    });
    assert!(matches!(stage.resume_buffered_edit(listener, &budget), Ok(Step::NeedsHost(HostRequest::PluginHook {
        payload: Value::Text(input), ..
    })) if input.as_unicode() == Some("Listener output.")));
    let error = HostReply::Failed { message: text("Output hook failed.", &budget) };
    assert!(matches!(stage.resume(error, &budget), Err(StageError::Host(_))));
    let rows = values(field(stage.conversation(), "message", &budget).unwrap());
    let data = |index: usize| field(&rows[index], "data", &budget).unwrap().to_text(&budget).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(data(0).as_unicode(), Some("Edited question."));
    assert_eq!(data(1).as_unicode(), Some("Answer."));
    let state = field(stage.conversation(), "scriptstate", &budget).unwrap();
    assert_eq!(field(state, "$mood", &budget).unwrap().to_text(&budget).unwrap().as_unicode(), Some("bright"));
    assert!(matches!(stage.take_effects().as_slice(), [
        ResponseEffect::Conversation(Effect::Message(MessageEdit::SetData { index: 1007.0, .. })),
        ResponseEffect::Conversation(Effect::ChatVariable { .. }),
        ResponseEffect::AppendMessage(_),
    ]));
}

#[test]
fn buffered_continue_keeps_both_lua_passes_but_falls_back_to_the_original_tail_on_hook_failure() {
    let budget = budget();
    let mut inputs = inputs(&entry(CHARACTER, ONE, PLAIN, 1, &budget), &budget);
    inputs.input.continue_generation = true;
    inputs.input.reply = Reply::Success(text(" more.  ", &budget));
    inputs.input.history_start = 1007;
    inputs.input.conversation = parse(r#"{"message":[{"role":"user","data":"Question?","chatId":"q"},
        {"role":"char","data":"Say","chatId":"tail"}]}"#, &budget);
    inputs.lua_listeners = true;
    let stages = stages(&mut inputs, None, &budget);
    let mut stage = ResponseStage::new(inputs.input, stages);
    let listener = |index, data: &str| HostReply::Lua(LuaReply {
        value: Value::Text(text("Processed.", &budget)),
        effects: vec![Effect::Message(MessageEdit::SetData { index, data: Value::Text(text(data, &budget)) })],
        stop_sending: false,
    });

    assert!(matches!(stage.start(&budget), Ok(Step::NeedsHost(HostRequest::Lua {
        trigger: LuaTrigger::Edit { index: Some(1009) }, payload: Value::Text(input), ..
    })) if input.as_unicode() == Some("more.")));
    assert!(matches!(stage.resume_buffered_edit(listener(-1.0, "Edited tail."), &budget), Ok(Step::NeedsHost(HostRequest::PluginHook { .. }))));
    assert!(matches!(stage.resume(HostReply::Value(Value::Text(text("Hooked.", &budget))), &budget), Ok(Step::NeedsHost(HostRequest::Lua {
        trigger: LuaTrigger::Edit { index: Some(1008) }, payload: Value::Text(input), ..
    })) if input.as_unicode() == Some("Say more.")));
    assert!(matches!(stage.pending_effects(), [
        ResponseEffect::Conversation(Effect::Message(MessageEdit::SetData { index: 1008.0, data: Value::Text(data) })),
    ] if data.as_unicode() == Some("Edited tail.")));
    assert!(matches!(stage.resume_buffered_edit(listener(1007.0, "Edited question."), &budget), Ok(Step::NeedsHost(HostRequest::PluginHook { .. }))));
    let error = HostReply::Failed { message: text("Output hook failed.", &budget) };
    assert!(matches!(stage.resume(error, &budget), Err(StageError::Host(_))));
    let rows = values(field(stage.conversation(), "message", &budget).unwrap());
    assert_eq!(rows.len(), 2);
    assert_eq!(json(field(&rows[0], "data", &budget).unwrap(), &budget), r#""Edited question.""#);
    assert_eq!(json(field(&rows[1], "data", &budget).unwrap(), &budget), r#""Say more.""#);
    assert_eq!(json(field(&rows[1], "chatId", &budget).unwrap(), &budget), r#""generation""#);
    assert!(matches!(stage.take_effects().as_slice(), [
        ResponseEffect::Conversation(Effect::Message(MessageEdit::SetData { index: 1008.0, .. })),
        ResponseEffect::Conversation(Effect::Message(MessageEdit::SetData { index: 1007.0, .. })),
        ResponseEffect::SetMessage { index: 1, .. },
    ]));
}

fn image_character(base: &str) -> String {
    base.replace(r#""customscript":[]"#, r#""customscript":[],"inlayViewScreen":true,"viewScreen":"imggen",
        "newGenData":{"prompt":"paint {{slot}} and {{slot}}","negative":"blur {{slot}}"}"#)
}

fn image_reply(request: &HostRequest, keyword: &str, result: &str, budget: &Budget) -> HostReply {
    let HostRequest::Page(PageCall::Image { prompt, negative, orientation: None, options: None, v2: true }) = request
        else { panic!("expected image for {keyword}, got {request:?}") };
    assert_eq!(string(prompt), format!("paint {keyword} and {keyword}"));
    assert_eq!(string(negative), "blur {{slot}}");
    HostReply::Value(Value::Text(text(result, budget)))
}

#[test]
fn buffered_images_resolve_edited_choices_before_output_and_survive_a_later_hook_error() {
    use risunest_regex::{cache::ResultLimits, runner::{Runner, ScriptRunnerConfig}};

    let budget = budget();
    let three = r#"{"type":"multiline","result":[["char","First."],["char","Second."],["char","Last."]]}"#;
    for (reply, fail) in [(TWO, false), (three, true)] {
        let fixture = entry(&image_character(OUTPUT_TRIGGER), reply, PLAIN, 1, &budget);
        let mut inputs = inputs(&fixture, &budget);
        inputs.input.settings.remove_incomplete_response = true;
        let mut stages = stages(&mut inputs, Some(Box::new(Triggers::default())), &budget);
        let mut config = ScriptRunnerConfig::new(vec![]);
        config.plugin_hooks.edit_output = 1;
        stages.scripts = Box::new(Scripts(Runner::new(config, stream_processor(&inputs.input, &budget), ResultLimits::NORMAL)));
        stages.text = Box::new(stream_processor(&inputs.input, &budget));
        let mut stage = ResponseStage::new(inputs.input, stages);
        let mut step = stage.start(&budget).unwrap();
        for (edited, images) in [
            (r#"A {{ImGgEn="밤 $&"}} <imggen="skip">/<ImgGen="sky">.unfinished"#,
                &[("skip", "null", "A [Generating...] [Generating...]/[Generating...]."),
                    ("sky", "{{inlay::sky}}", "A [Generating...] /[Generating...]."),
                    ("밤 $&", "{{inlay::night}}", "A [Generating...] /{{inlay::sky}}.")][..]),
            ("B <ImgGen=\"sea\">.\n<ImgGen=\"\">\n<ImgGen=\"line\nbreak\">.",
                &[("sea", "{{inlay::sea}}", "B [Generating...].\n<ImgGen=\"\">\n<ImgGen=\"line\nbreak\">.")][..]),
        ] {
            assert!(matches!(step, Step::NeedsHost(HostRequest::PluginHook { .. })), "{step:?}");
            step = stage.resume(HostReply::Value(Value::Text(text(edited, &budget))), &budget).unwrap();
            for (keyword, answer, shown) in images {
                let Step::NeedsHost(request) = &step else { panic!("missing image for {keyword}") };
                assert_eq!(string(&stage.inline_shown(&budget).unwrap()), *shown);
                step = stage.resume(image_reply(request, keyword, answer, &budget), &budget).unwrap();
            }
        }
        if fail {
            assert!(matches!(step, Step::NeedsHost(HostRequest::PluginHook { .. })), "{step:?}");
            let error = stage.resume(HostReply::Failed { message: text("late hook", &budget) }, &budget);
            assert!(matches!(error, Err(StageError::Host(_))), "{error:?}");
        } else {
            assert!(matches!(step, Step::NeedsHost(HostRequest::PluginTokenizer { .. })), "{step:?}");
        }
        let first = "A {{inlay::night}} /{{inlay::sky}}.";
        let second = "B {{inlay::sea}}.\n<ImgGen=\"\">\n<ImgGen=\"line\nbreak\">.";
        let row = &values(field(stage.conversation(), "message", &budget).unwrap())[1];
        let data = |row: &Value| string(&field(row, "data", &budget).unwrap().to_text(&budget).unwrap());
        assert_eq!(data(row), first);
        let variants = field(row, "responseVariants", &budget).unwrap();
        let candidates = values(field(variants, "candidates", &budget).unwrap());
        let snapshots: Vec<_> = candidates.iter().map(|item| data(&values(field(item, "messages", &budget).unwrap())[0])).collect();
        assert_eq!(snapshots, [first, second]);
        let second_utterance = "B [Generating...].\n<ImgGen=\"\">\n<ImgGen=\"line\nbreak\">.";
        assert_eq!(string(stage.buffered_utterance(0)), "A [Generating...] [Generating...]/[Generating...].");
        assert_eq!(string(stage.buffered_utterance(1)), second_utterance);
        if !fail {
            let done = stage.resume(HostReply::Value(Value::Number(1.0)), &budget).unwrap();
            let Step::Done(ResponseOutcome::Applied(applied)) = done else { panic!("{done:?}") };
            assert_eq!(string(&applied.result), second_utterance);
        }
    }
}

#[test]
fn buffered_continue_generates_only_newly_completed_images() {
    let budget = budget();
    let fixture = entry(&image_character(CHARACTER), ONE, PLAIN, 0, &budget);
    let base = r#"  🌙 <ImgGen="old"> <ImgGen="ra"#;
    let suffix = r#"in"> and <ImgGen="sky">."#;
    for (reply, result) in [
        (Reply::Success(text(suffix, &budget)), r#"🌙 <ImgGen="old"> [Generating...] and [Generating...]."#),
        (Reply::Streamed { cumulative: text(suffix, &budget), previous: text(base, &budget) }, suffix),
        (Reply::EmptyStream, ""),
    ] {
        let mut inputs = inputs(&fixture, &budget);
        inputs.input.continue_generation = true;
        inputs.input.conversation = parse(r#"{"message":[{"role":"char","chatId":"tail","data":"  🌙 <ImgGen=\"old\"> <ImgGen=\"ra"}]}"#, &budget);
        inputs.input.reply = reply;
        let conversation = copy(&inputs.input.conversation, &budget);
        let mut stages = stages(&mut inputs, None, &budget);
        stages.text = Box::new(stream_processor(&inputs.input, &budget));
        let mut stage = ResponseStage::new(inputs.input, stages);
        let (owner, outcome) = drive(&mut stage, conversation, true, &budget, |index, request, budget| match index {
            0 => image_reply(request, "rain", "{{inlay::rain}}", budget),
            1 => image_reply(request, "sky", "null", budget),
            _ => panic!("unexpected image request {request:?}"),
        });
        let Ok(ResponseOutcome::Applied(applied)) = outcome else { panic!("{outcome:?}") };
        assert_eq!(string(&applied.result), result);
        let rows = values(field(&owner.conversation, "message", &budget).unwrap());
        assert_eq!(rows.len(), 1);
        let stored = json(field(&rows[0], "data", &budget).unwrap(), &budget);
        if result.is_empty() {
            assert_eq!(stored, r#""  🌙 <ImgGen=\"old\"> <ImgGen=\"ra""#);
        } else {
            assert_eq!(stored, r#""🌙 <ImgGen=\"old\"> {{inlay::rain}} and .""#);
        }
    }
}

#[test]
fn streamed_images_use_the_output_trigger_edit_only_at_finish() {
    let budget = budget();
    let fixture = entry(&image_character(OUTPUT_TRIGGER), ONE, PLAIN, 0, &budget);
    let raw = r#"<ImgGen="preview">"#;
    let mut inputs = inputs(&fixture, &budget);
    let mut preview = stages(&mut inputs, None, &budget).scripts;
    let previous = stream_snapshot(preview.as_mut(), &text(raw, &budget), 1, false, &budget).unwrap();
    assert_eq!(string(&previous), raw);
    let trigger = Triggers { suffix: Some(r#"After {{ImgGen="final"}}."#.into()), ..Triggers::default() };
    let mut stage = stage(&fixture, |input| input.reply = Reply::Streamed { cumulative: text(raw, &budget), previous },
        Some(Box::new(trigger)), &budget);
    let (owner, outcome) = drive(&mut stage, stage_conversation(&fixture, &budget), true, &budget, |index, request, budget| {
        match (index, request) {
            (0, HostRequest::PluginTokenizer { .. }) => HostReply::Value(Value::Number(1.0)),
            (1, _) => image_reply(request, "final", "{{inlay::stream}}", budget),
            _ => panic!("unexpected streamed request {request:?}"),
        }
    });
    let Ok(ResponseOutcome::Applied(applied)) = outcome else { panic!("{outcome:?}") };
    assert_eq!(string(&applied.result), raw);
    let rows = values(field(&owner.conversation, "message", &budget).unwrap());
    assert_eq!(json(field(&rows[applied.output], "data", &budget).unwrap(), &budget), r#""After {{inlay::stream}}.""#);
}

#[test]
fn declines_come_before_any_host_request_or_effect() {
    let budget = budget();
    let imggen = image_character(CHARACTER);
    // A `triggerlua` first effect runs in every mode, output included.
    let lua = CHARACTER.replace(r#""triggerscript":[]"#, r#""triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[{"type":"triggerlua","code":""}]}]"#);
    for character in [OUTPUT_TRIGGER, &lua] {
        let triggers = Triggers { decline: Some("triggerEffect"), ..Triggers::default() };
        let mut stage = stage(&entry(character, ONE, PLAIN, 1, &budget), |_| {}, Some(Box::new(triggers)), &budget);
        let result = stage.start(&budget);
        assert!(declined(&result, "triggerEffect"), "{result:?}");
        assert!(stage.take_effects().is_empty(), "effects before the decline");
        assert!(matches!(stage.resume(HostReply::Value(Value::Null), &budget), Err(StageError::Invalid(name)) if name == "response-resume"));
    }
    // A multiline reply with no results does not run the inlay.
    const NONE: &str = r#"{"type":"multiline","result":[]}"#;
    let result = stage(&entry(&imggen, NONE, PLAIN, 1, &budget), |_| {}, None, &budget).start(&budget);
    assert!(matches!(result, Ok(Step::Done(ResponseOutcome::Applied(_)))), "{result:?}");

    // A decline of the script runner's own admission is forwarded before its hooks run.
    let entry = entry(CHARACTER, ONE, PLAIN, 1, &budget);
    let mut inputs = inputs(&entry, &budget);
    let mut stages = stages(&mut inputs, None, &budget);
    let mut config = risunest_regex::runner::ScriptRunnerConfig::new(vec![risunest_regex::script::CustomScript::from_value(
        &parse(r#"{"comment":"","in":"a","out":"b","type":"editoutput"}"#, &budget), &budget).unwrap()]);
    config.dynamic_assets = true;
    config.plugin_hooks.edit_output = 1;
    stages.scripts = Box::new(Scripts(risunest_regex::runner::Runner::new(config,
        LiteralCbs::new(&text("Synthetic character", &budget), None, &budget), risunest_regex::cache::ResultLimits::NORMAL)));
    let mut stage = ResponseStage::new(inputs.input, stages);
    let result = stage.start(&budget);
    assert!(declined(&result, "dynamicAssets"), "{result:?}");
    assert!(stage.take_effects().is_empty());
}

#[test]
fn start_and_resume_follow_the_protocol() {
    let budget = budget();
    let entry = entry(CHARACTER, ONE, PLAIN, 1, &budget);
    let mut stage = stage(&entry, |_| {}, None, &budget);
    assert!(matches!(stage.resume(HostReply::Value(Value::Null), &budget), Err(StageError::Invalid(name)) if name == "response-resume"));
    assert!(matches!(stage.start(&budget), Ok(Step::NeedsHost(HostRequest::PluginHook { .. }))));
    assert!(matches!(stage.start(&budget), Err(StageError::Invalid(name)) if name == "response-started"));
    let done = stage.resume(HostReply::Value(Value::Undefined), &budget);
    let Ok(Step::Done(ResponseOutcome::Applied(applied))) = done else { panic!("{done:?}") };
    assert_eq!(string(&applied.result), "Answer.");
    assert!(stage.take_effects().is_empty(), "Done carries every undelivered effect");
    assert!(matches!(stage.resume(HostReply::Value(Value::Null), &budget), Err(StageError::Invalid(name)) if name == "response-resume"));

    // Scripts still waiting for the host are the adapter's misuse, not a `processOutput` throw: no fallback commit.
    let mut inputs = inputs(&entry, &budget);
    let mut stages = stages(&mut inputs, None, &budget);
    stages.scripts = Box::new(Busy);
    let mut stage = ResponseStage::new(inputs.input, stages);
    let busy = stage.start(&budget);
    assert!(matches!(&busy, Err(StageError::Invalid(name)) if name == "response-scripts-busy"), "{busy:?}");
    assert!(stage.take_effects().is_empty(), "a fallback was committed");
}

/// Scripts whose earlier run still waits for the host.
struct Busy;

impl ScriptRunner for Busy {
    fn run(&mut self, _: ScriptRequest, _: &Budget) -> Result<Step<ScriptOutput>, StageError> { panic!("a busy runner is not run") }
    fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<ScriptOutput>, StageError> { panic!("a busy runner is not resumed") }
}

impl OutputScripts for Busy {
    fn set_message_count(&mut self, _: usize) -> bool { false }
    fn take_emotions(&mut self, _: &Budget) -> Result<Vec<Emotion>, StageError> { Ok(Vec::new()) }
    fn apply(&mut self, _: &Effect, _: &Budget) -> Result<(), StageError> { Ok(()) }
}

#[test]
fn effects_are_delivered_once_whether_drained_or_not() {
    let budget = budget();
    let entry = entry(CHARACTER, TWO, PLAIN, 1, &budget);
    let run = |drain: bool| {
        let mut stage = stage(&entry, |_| {}, None, &budget);
        let conversation = copy(&stage_conversation(&entry, &budget), &budget);
        let (owner, result) = drive(&mut stage, conversation, drain, &budget, hooked);
        assert!(matches!(result, Ok(ResponseOutcome::Applied(_))), "{result:?}");
        (json(&owner.conversation, &budget), owner.effects.len(), owner.drained, json(stage.conversation(), &budget))
    };
    let (whole, count, none, stage_whole) = run(false);
    let (drained, drained_count, taken, stage_drained) = run(true);
    assert_eq!(none, 0);
    // The second output's hook is asked after the first output was appended.
    assert!(taken >= 1, "nothing was delivered before the second hook");
    assert_eq!((whole.as_str(), count), (drained.as_str(), drained_count));
    assert_eq!(whole, stage_whole);
    assert_eq!(drained, stage_drained);
    assert!(whole.contains(r#""data":"First. [h]""#) && whole.contains(r#""responseVariants""#), "{whole}");
}

fn stage_conversation(entry: &Value, budget: &Budget) -> Value { copy(field(entry, "conversation", budget).unwrap(), budget) }

#[test]
fn malformed_stored_values_are_read_without_rewriting_untouched_data() {
    let budget = budget();
    let entry = entry(CHARACTER, ONE, PLAIN, 0, &budget);
    let conversation = r#"{"rerollRecovery":{"phase":"generating","startIndex":2,"outputs":["stale"]},"message":[
        {"role":"user","data":["{{char}}"],"chatId":"array"},
        {"role":"user","data":"{{setvar::mood::happy}}Wait.","chatId":"setter"},
        {"role":"user","data":"{{getvar::mood}}","chatId":"reader"},
        {"role":"char","data":27,"chatId":"last"}]}"#;
    let mut stage = stage(&entry, |input| {
        input.continue_generation = true;
        input.conversation = parse(conversation, &budget);
    }, None, &budget);
    let (owner, outcome) = drive(&mut stage, parse(conversation, &budget), true, &budget,
        |_, request, _| panic!("unexpected request {request:?}"));
    let Ok(ResponseOutcome::Applied(applied)) = outcome else { panic!("{outcome:?}") };
    assert_eq!(applied.output, 3);
    assert_eq!(string(&applied.result), "27Answer.");

    let stored = &owner.conversation;
    let rows = values(field(stored, "message", &budget).unwrap());
    let data = |index: usize| json(field(&rows[index], "data", &budget).unwrap(), &budget);
    assert_eq!([data(0), data(1), data(2), data(3)], [r#"["{{char}}"]"#, r#""Wait.""#, r#""happy""#, r#""27Answer.""#]);
    assert_eq!(json(field(stored, "scriptstate", &budget).unwrap(), &budget), r#"{"$mood":"happy"}"#);

    let recovery = field(stored, "rerollRecovery", &budget).unwrap();
    assert_eq!(json(field(recovery, "firstOutput", &budget).unwrap(), &budget), r#"{"id":"generation","offset":1}"#);
    // The continued row never was an output of the reroll, so the record holds no copy of it.
    assert_eq!(json(field(recovery, "outputs", &budget).unwrap(), &budget), r#"["stale"]"#);
    assert_eq!(json(stored, &budget), json(stage.conversation(), &budget));
}

#[test]
fn paged_output_skips_only_verified_text_and_keeps_the_reply_after_a_failed_read() {
    use risunest_ir::history::{HistoryRef, HistorySource, HistorySpan, Projection};

    #[derive(Debug)]
    struct Original(HistoryRef, bool);
    impl HistorySource for Original {
        fn len(&self) -> usize { self.0.len() }
        fn read(&self, at: usize, projection: Projection, b: &Budget) -> Result<Value, StageError> {
            if matches!(projection, Projection::Field("data")) && (at == 0 || self.1 && at == 1) {
                return Err(StageError::Invalid("history-gap".into()));
            }
            self.0.read(at, projection, b)
        }
        fn span(&self, range: std::ops::Range<usize>, b: &Budget) -> Result<HistorySpan, StageError> {
            // All stored messages are one page, and only the first is known to be plain.
            let end = range.end;
            let mut span = self.0.span(range, b)?;
            span.end = end;
            span.parse_identity = end == 1;
            Ok(span)
        }
    }

    let budget = budget();
    let fixture = entry(CHARACTER, ONE, PLAIN, 0, &budget);
    let messages = parse(r#"[{"role":"char","data":"Earlier.","chatId":"a"},
        {"role":"user","data":"{{setvar::mood::ready}}Parsed.","chatId":"b","extra":{"n":3}},
        {"role":"user","data":"Question?","chatId":"message-a"}]"#, &budget);
    let stored = risunest_records::history::stored(messages, 0);
    for fail in [false, true] {
        let mut inputs = inputs(&fixture, &budget);
        let mut stages = stages(&mut inputs, None, &budget);
        stages.pass = PassPolicy::Defer;
        stages.text = Box::new(Processor::new(Snapshot {
            source: Source::Database(Box::new(Database { character: Some(Character::default()), ..Database::default() })),
            ..Snapshot::default()
        }, Tape::new(Vec::new())));
        let mut stage = ResponseStage::new(inputs.input, stages).with_history(Arc::new(Original(stored.clone(), fail)));
        let result = stage.start(&budget);
        let history = stage.history(&budget).unwrap().unwrap();
        assert_eq!(stage.output_position(), Some(3));
        assert_eq!(json(&history.read(3, Projection::Field("data"), &budget).unwrap(), &budget), r#""Answer.""#);
        if fail {
            assert!(matches!(result, Err(StageError::Invalid(name)) if name == "history-gap"));
        } else {
            let Ok(Step::Done(ResponseOutcome::Applied(applied))) = result else { panic!("response did not complete") };
            assert_eq!(applied.output, 3);
            assert_eq!(json(&history.read(1, Projection::Full, &budget).unwrap(), &budget),
                r#"{"role":"user","data":"Parsed.","chatId":"b","extra":{"n":3}}"#);
            assert_eq!(json(field(stage.conversation(), "scriptstate", &budget).unwrap(), &budget), r#"{"$mood":"ready"}"#);
        }
    }
}

#[test]
fn real_cbs_defers_failed_rows_without_leaking_writes_or_losing_later_rows() {
    let fixture_budget = budget();
    let run_budget = Budget::new(risunest_ir::Limits { max_text_units: 96, ..*fixture_budget.limits() },
        Arc::new(AtomicBool::new(false))).unwrap();
    let entry = entry(CHARACTER, ONE, PLAIN, 0, &fixture_budget);
    let conversation = r#"{"message":[
        {"role":"user","data":"{{setvar::mood::kept}}First.","chatId":"first"},
        {"role":"user","data":"{{setvar::mood::lost}}{{screenwidth}}","chatId":"unsupported"},
        {"role":"user","data":"{{setvar::mood::lost}}{{replace::aaaa::a::01234567890123456789012345678901}}","chatId":"limited"},
        {"role":"user","data":"{{getvar::mood}}/{{previouscharchat}}","chatId":"later"}]}"#;
    let run = |policy| {
        let mut inputs = inputs(&entry, &fixture_budget);
        inputs.input.conversation = parse(conversation, &fixture_budget);
        let mut stages = stages(&mut inputs, None, &fixture_budget);
        let chat = Chat {
            messages: values(field(&inputs.input.conversation, "message", &fixture_budget).unwrap())
                .iter().map(|row| copy(row, &fixture_budget)).collect(),
            ..Chat::default()
        };
        stages.pass = policy;
        stages.text = Box::new(Processor::new(Snapshot {
            source: Source::Database(Box::new(Database {
                character: Some(Character { chat, ..Character::default() }),
                ..Database::default()
            })),
            declined: vec!["screenwidth"],
            ..Snapshot::default()
        }, Tape::new(Vec::new())));
        let conversation = copy(&inputs.input.conversation, &fixture_budget);
        let mut stage = ResponseStage::new(inputs.input, stages);
        drive(&mut stage, conversation, true, &run_budget, |_, request, _| panic!("unexpected request {request:?}"))
    };
    let (strict, result) = run(PassPolicy::Strict);
    assert!(matches!(&result, Err(StageError::Invalid(name)) if name == "declined:screenwidth-after-host"), "{result:?}");
    let (deferred, result) = run(PassPolicy::Defer);
    let Ok(ResponseOutcome::Applied(applied)) = result else { panic!("{result:?}") };
    let deferred_rows: Vec<_> = applied.deferred.as_slice().iter().map(|row| (row.index, row.reason.as_ref())).collect();
    assert_eq!(deferred_rows, [(1, "declined:screenwidth"), (2, "text-units")]);
    for owner in [&strict, &deferred] {
        assert_eq!(json(field(&owner.conversation, "scriptstate", &fixture_budget).unwrap(), &fixture_budget), r#"{"$mood":"kept"}"#);
        let rows = values(field(&owner.conversation, "message", &fixture_budget).unwrap());
        assert_eq!(json(field(&rows[0], "data", &fixture_budget).unwrap(), &fixture_budget), r#""First.""#);
        let original = parse(conversation, &fixture_budget);
        let original_rows = values(field(&original, "message", &fixture_budget).unwrap());
        for index in [1, 2] {
            assert_eq!(json(&rows[index], &fixture_budget), json(&original_rows[index], &fixture_budget));
        }
    }
    let rows = values(field(&deferred.conversation, "message", &fixture_budget).unwrap());
    assert_eq!(json(&rows[3], &fixture_budget), r#"{"role":"user","data":"kept/Answer.","chatId":"later"}"#);
    assert_eq!(applied.output, 4);
}

#[test]
fn buffered_reply_recovers_unserved_input_and_keeps_running_output_rules() {
    let budget = budget();
    let run_budget = Budget::new(risunest_ir::Limits { max_text_units: 96, ..*budget.limits() },
        Arc::new(AtomicBool::new(false))).unwrap();
    let unserved = "{{setvar::mood::lost}}{{screenwidth}}";
    let limited = "{{setvar::mood::lost}}{{replace::aaaa::a::01234567890123456789012345678901}}";
    let scripted = CHARACTER.replace(r#""customscript":[]"#, r#""customscript":[
        {"comment":"","in":"MARK","out":"INTERMEDIATE","type":"editoutput"},
        {"comment":"","in":"INTERMEDIATE","out":"Final.","type":"editoutput"}]"#);
    for (character, raw, expected, reason, hooks) in [
        (CHARACTER, "{{setvar::mood::kept}}{{char}}.".to_owned(), "Synthetic character.".to_owned(), None, 0),
        (CHARACTER, unserved.to_owned(), unserved.to_owned(), Some("declined:screenwidth"), 0),
        (CHARACTER, limited.to_owned(), limited.to_owned(), Some("text-units"), 0),
        (scripted.as_str(), format!("{unserved} MARK"), format!("{unserved} Final."), Some("declined:screenwidth"), 1),
    ] {
        let entry = entry(character, &format!(r#"{{"type":"success","result":"{raw}"}}"#), PLAIN, hooks, &budget);
        let mut inputs = inputs(&entry, &budget);
        inputs.input.conversation = parse(&CONVERSATION.replace("calm", "old"), &budget);
        let make_processor = || {
            let chat = Chat {
                messages: values(field(&inputs.input.conversation, "message", &budget).unwrap())
                    .iter().map(|row| copy(row, &budget)).collect(),
                variables: [("mood".encode_utf16().collect(), "old".encode_utf16().collect())].into_iter().collect(),
                ..Chat::default()
            };
            Processor::new(Snapshot {
                source: Source::Database(Box::new(Database {
                    character: Some(Character { name: units(&inputs.name), chat, ..Character::default() }),
                    ..Database::default()
                })),
                declined: vec!["screenwidth"],
                ..Snapshot::default()
            }, Tape::new(Vec::new()))
        };
        if raw == unserved {
            let run_scripts = |mode, preserve, run_budget| {
                let mut config = risunest_regex::runner::ScriptRunnerConfig::new(Vec::new());
                config.preserve_unserved_output = preserve;
                config.result_cache = false;
                risunest_regex::runner::Runner::new(config, make_processor(), risunest_regex::cache::ResultLimits::NORMAL)
                    .run(ScriptRequest { mode, input: text(&raw, &budget), chat_index: 1, conditions: Default::default() }, run_budget)
            };
            for (mode, preserve) in [(ScriptMode::EditOutput, false), (ScriptMode::EditProcess, true)] {
                let result = run_scripts(mode, preserve, &run_budget);
                assert!(matches!(&result, Err(StageError::Unsupported(name)) if name == "declined:screenwidth"), "{result:?}");
            }
            let exhausted = Budget::new(risunest_ir::Limits { max_work: 1, ..*budget.limits() },
                Arc::new(AtomicBool::new(false))).unwrap();
            let result = run_scripts(ScriptMode::EditOutput, true, &exhausted);
            assert!(matches!(&result, Err(StageError::Limit(name)) if name == "work"), "{result:?}");
        }
        let text_processor = make_processor();
        let script_processor = make_processor();
        let mut config = risunest_regex::runner::ScriptRunnerConfig::new(std::mem::take(&mut inputs.scripts));
        config.plugin_hooks.edit_output = hooks;
        config.preserve_unserved_output = true;
        let mut stages = stages(&mut inputs, None, &budget);
        stages.pass = PassPolicy::Defer;
        stages.text = Box::new(text_processor);
        stages.scripts = Box::new(Scripts(risunest_regex::runner::Runner::new(config, script_processor,
            risunest_regex::cache::ResultLimits::NORMAL)));
        let conversation = copy(&inputs.input.conversation, &budget);
        let mut stage = ResponseStage::new(inputs.input, stages);
        let (owner, outcome) = drive(&mut stage, conversation, true, &run_budget, |index, request, _| {
            assert!(hooks == 1 && index == 0 && matches!(request, HostRequest::PluginHook { .. }), "{request:?}");
            HostReply::Value(Value::Undefined)
        });
        let Ok(ResponseOutcome::Applied(applied)) = outcome else { panic!("{raw}: {outcome:?}") };
        assert_eq!(owner.served.len(), hooks);
        let rows = values(field(&owner.conversation, "message", &budget).unwrap());
        let Value::Text(stored) = field(&rows[applied.output], "data", &budget).unwrap() else { panic!("buffered text") };
        assert_eq!(string(stored), expected);
        let mood = if reason.is_some() { "old" } else { "kept" };
        assert_eq!(json(field(&owner.conversation, "scriptstate", &budget).unwrap(), &budget), format!(r#"{{"$mood":"{mood}"}}"#));
        let writes = owner.effects.iter().filter(|effect| matches!(effect, ResponseEffect::Conversation(Effect::ChatVariable { .. }))).count();
        assert_eq!(writes, usize::from(reason.is_none()));
        let rows: Vec<_> = applied.deferred.as_slice().iter().map(|row| (row.index, row.reason.as_ref())).collect();
        assert_eq!(rows, reason.map(|reason| (applied.output, reason)).into_iter().collect::<Vec<_>>());
    }
}

#[test]
fn a_continue_with_no_writable_tail_stops_before_running_scripts() {
    let budget = budget();
    let entry = entry(CHARACTER, ONE, PLAIN, 1, &budget);
    let conversation = r#"{"message":[{"role":"user","data":"Question?"},null]}"#;
    let mut stage = stage(&entry, |input| {
        input.continue_generation = true;
        input.conversation = parse(conversation, &budget);
    }, None, &budget);
    let result = stage.start(&budget);
    assert!(matches!(&result, Ok(Step::Done(ResponseOutcome::Stale { effects, .. })) if effects.is_empty()), "{result:?}");
    assert_eq!(json(stage.conversation(), &budget), conversation);
}

#[test]
fn a_continue_stops_if_the_first_script_removes_its_writable_tail() {
    let budget = budget();
    let entry = entry(CHARACTER, ONE, PLAIN, 0, &budget);
    let mut inputs = inputs(&entry, &budget);
    inputs.lua_listeners = true;
    inputs.input.continue_generation = true;
    inputs.input.conversation = parse(r#"{"message":[{"role":"char","data":"Prefix."}]}"#, &budget);
    let conversation = copy(&inputs.input.conversation, &budget);
    let stages = stages(&mut inputs, None, &budget);
    let mut stage = ResponseStage::new(inputs.input, stages);
    let (owner, outcome) = drive(&mut stage, conversation, true, &budget, |index, request, _| {
        assert!(index == 0 && matches!(request, HostRequest::Lua { .. }), "unexpected request {request:?}");
        HostReply::Lua(LuaReply {
            value: Value::Undefined,
            effects: vec![Effect::Message(MessageEdit::Replace { messages: parse("[null]", &budget) })],
            stop_sending: false,
        })
    });
    assert!(matches!(&outcome, Ok(ResponseOutcome::Stale { .. })), "{outcome:?}");
    assert_eq!(json(&owner.conversation, &budget), r#"{"message":[null]}"#);
}

#[test]
fn cancellation_keeps_the_committed_prefix_without_a_fallback() {
    let cancel = Arc::new(AtomicBool::new(false));
    let budget = budget_with(cancel.clone());
    let entry = entry(CHARACTER, TWO, PLAIN, 1, &budget);
    let mut stage = stage(&entry, |_| {}, None, &budget);
    let mut owner = budget_owner(&entry);
    assert!(matches!(stage.start(&budget), Ok(Step::NeedsHost(_))));
    let second = stage.resume(HostReply::Value(Value::Undefined), &budget);
    assert!(matches!(second, Ok(Step::NeedsHost(HostRequest::PluginHook { .. }))), "{second:?}");
    owner.deliver(stage.take_effects());
    cancel.store(true, Ordering::Relaxed);
    let result = stage.resume(HostReply::Value(Value::Text(text("Second. [h]", &owner.budget))), &budget);
    assert!(matches!(result, Err(StageError::Cancelled)), "{result:?}");
    owner.deliver(stage.take_effects());
    let stored = json(&owner.conversation, &owner.budget);
    // The first output stays as appended: no fallback replaces its data and no variants are added.
    assert!(stored.contains(r#""data":"First.""#) && !stored.contains("Second") && !stored.contains("responseVariants"), "{stored}");

    // A host reply of `Cancelled` ends the run the same way.
    let budget = response_support::budget();
    let mut stage = stage_for(&entry, &budget);
    assert!(matches!(stage.start(&budget), Ok(Step::NeedsHost(_))));
    assert!(matches!(stage.resume(HostReply::Cancelled, &budget), Err(StageError::Cancelled)));
    assert!(stage.take_effects().is_empty());
}

fn stage_for(entry: &Value, budget: &Budget) -> ResponseStage { stage(entry, |_| {}, None, budget) }

/// An owner with its own budget, which a cancelled send leaves usable.
struct BudgetOwner { budget: Budget, conversation: Value }
fn budget_owner(entry: &Value) -> BudgetOwner {
    let budget = response_support::budget();
    let conversation = stage_conversation(entry, &budget);
    BudgetOwner { budget, conversation }
}
impl BudgetOwner {
    fn deliver(&mut self, effects: Vec<ResponseEffect>) {
        for effect in effects { risunest_prompt::response::apply_effect(&mut self.conversation, &effect, &self.budget).unwrap(); }
    }
}

/// The trigger seam stand-in: records the conversation it was built over, delivers `prefix`, with `desc` as the description
/// it writes, before one host request, then finishes with `suffix`.
#[derive(Default)]
struct Triggers { decline: Option<&'static str>, run_error: Option<&'static str>, built: Arc<Mutex<Vec<String>>>, desc: Option<&'static str>,
    suffix: Option<String> }

struct FakeRunner { prefix: Vec<Effect>, suffix: Option<String>, run_error: Option<&'static str>, requested: Option<TriggerRequest> }

impl OutputTriggers for Triggers {
    fn admit(&mut self, _: &Value, _: &Value, _: &[Value], _: &Budget) -> Result<(), StageError> {
        match self.decline { Some(name) => Err(StageError::Unsupported(Cow::Borrowed(name))), None => Ok(()) }
    }
    fn runner(&mut self, conversation: &Value, budget: &Budget) -> Result<Box<dyn TriggerRunner + Send>, StageError> {
        self.built.lock().unwrap().push(json(conversation, budget));
        let mut prefix = vec![Effect::ChatVariable { name: text("seen", budget), value: Value::Text(text("yes", budget)) }];
        prefix.extend(self.desc.map(|desc| description(desc, budget)));
        Ok(Box::new(FakeRunner { prefix, suffix: self.suffix.clone(), run_error: self.run_error, requested: None }))
    }
}

fn description(desc: &str, budget: &Budget) -> Effect {
    Effect::CharacterValue { field: text("desc", budget), value: Value::Text(text(desc, budget)) }
}

fn output(effects: Vec<Effect>, budget: &Budget) -> TriggerOutput {
    TriggerOutput { system_prompt_start: text("", budget), system_prompt_history_end: text("", budget), system_prompt_end: text("", budget),
        effects, tokens: 0, stop_sending: false, send_ai_prompt: true, display: None, temp_vars: None, current_trigger_id: None }
}

impl TriggerRunner for FakeRunner {
    fn run(&mut self, request: TriggerRequest, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
        if let Some(name) = self.run_error { return Err(StageError::Unsupported(Cow::Borrowed(name))); }
        self.requested = Some(request);
        Ok(Step::NeedsHost(HostRequest::PluginTokenizer { text: text("trigger", budget) }))
    }
    fn resume(&mut self, _: HostReply, budget: &Budget) -> Result<Step<TriggerOutput>, StageError> {
        let suffix = match self.suffix.as_deref() {
            Some("cut") => vec![Effect::Message(MessageEdit::Cut { start: 0.0, end: Some(1.0) })],
            data => vec![Effect::Message(MessageEdit::SetData { index: 1.0, data: Value::Text(text(data.unwrap_or("Triggered."), budget)) })],
        };
        Ok(Step::Done(output(suffix, budget)))
    }
    fn take_effects(&mut self) -> Vec<Effect> { std::mem::take(&mut self.prefix) }
}

#[test]
fn the_output_trigger_runs_over_the_parsed_conversation() {
    let budget = budget();
    let reply = r#"{"type":"success","result":"Hi{{setvar::mood::happy}} {{char}}."}"#;
    let entry = entry(OUTPUT_TRIGGER, reply, PLAIN, 0, &budget);
    let built = Arc::new(Mutex::new(Vec::new()));
    let mut stage = stage(&entry, |_| {}, Some(Box::new(Triggers { built: built.clone(), ..Triggers::default() })), &budget);
    let step = stage.start(&budget);
    assert!(matches!(step, Ok(Step::NeedsHost(HostRequest::PluginTokenizer { .. }))), "{step:?}");
    let before: Vec<String> = stage.take_effects().iter().map(|effect| format!("{effect:?}")).collect();
    // The trigger's completed prefix is delivered before its request goes out.
    assert!(before.last().is_some_and(|last| last.contains("ChatVariable") && last.contains("seen")), "{before:?}");
    let conversation = built.lock().unwrap().clone();
    assert_eq!(conversation.len(), 1);
    assert!(conversation[0].contains(r#""data":"Hi Synthetic character.""#) && conversation[0].contains(r#""$mood":"happy""#), "{}", conversation[0]);
    let done = stage.resume(HostReply::Value(Value::Number(1.0)), &budget);
    let Ok(Step::Done(ResponseOutcome::Applied(applied))) = done else { panic!("{done:?}") };
    assert!(applied.resend_chat);
    assert_eq!(applied.output, 1);
    assert_eq!(string(&applied.result), "Hi{{setvar::mood::happy}} Synthetic character.");
    let stored = json(stage.conversation(), &budget);
    assert!(stored.contains(r#""data":"Triggered.""#) && stored.contains(r#""$seen":"yes""#), "{stored}");
}

#[test]
fn a_description_others_store_after_the_one_of_the_output_trigger_is_the_last_one() {
    let budget = budget();
    let entry = entry(OUTPUT_TRIGGER, ONE, PLAIN, 0, &budget);
    for (own, delivered) in [(Some("Mine."), vec!["Mine.", "Theirs."]), (None, vec![])] {
        let mut stage = stage(&entry, |_| {}, Some(Box::new(Triggers { desc: own, ..Triggers::default() })), &budget);
        assert!(matches!(stage.start(&budget), Ok(Step::NeedsHost(_))));
        stage.observe(&description("Theirs.", &budget), &budget).unwrap();
        let effects = stage.take_effects();
        let written: Vec<_> = effects.iter().filter_map(|effect| match effect {
            ResponseEffect::Conversation(Effect::CharacterValue { value: Value::Text(value), .. }) => Some(string(value)),
            _ => None,
        }).collect();
        assert_eq!(written, delivered);
    }
}

#[test]
fn a_trigger_that_removes_the_output_leaves_the_response_stale() {
    let budget = budget();
    let entry = entry(OUTPUT_TRIGGER, ONE, PLAIN, 0, &budget);
    let mut stage = stage(&entry, |_| {}, Some(Box::new(Triggers { suffix: Some("cut".into()), ..Triggers::default() })), &budget);
    assert!(matches!(stage.start(&budget), Ok(Step::NeedsHost(_))));
    let done = stage.resume(HostReply::Value(Value::Null), &budget);
    let Ok(Step::Done(ResponseOutcome::Stale { effects, .. })) = done else { panic!("{done:?}") };
    assert!(effects.iter().any(|effect| matches!(effect, ResponseEffect::Conversation(Effect::Message(MessageEdit::Cut { .. })))));

    // A trigger decline once the output is committed can no longer fall back to TS.
    let mut stage = stage_with_run_error(&entry, &budget);
    let result = stage.start(&budget);
    assert!(matches!(&result, Err(StageError::Invalid(name)) if name == "triggerEffect-after-host"), "{result:?}");
    assert!(stage.output_trigger_started());
    assert!(stage.take_effects().iter().any(|effect| matches!(effect, ResponseEffect::AppendMessage(_))));
}

fn stage_with_run_error(entry: &Value, budget: &Budget) -> ResponseStage {
    stage(entry, |_| {}, Some(Box::new(Triggers { run_error: Some("triggerEffect"), ..Triggers::default() })), budget)
}

#[test]
fn effects_apply_as_typescript_stores_them() {
    let budget = budget();
    let base = r#"{"message":[{"role":"user","data":"a","chatId":"1"},{"role":"char","data":"b","chatId":"2"},{"role":"user","data":"c","chatId":"3"}]}"#;
    let apply = |edit: MessageEdit| {
        let mut conversation = parse(base, &budget);
        apply_conversation_effect(&mut conversation, &Effect::Message(edit), &budget).unwrap();
        values(field(&conversation, "message", &budget).unwrap()).iter()
            .map(|message| match field(message, "data", &budget) { Some(Value::Text(data)) => string(data), _ => "?".into() }).collect::<Vec<_>>().join("")
    };
    let data = |value: &str| Value::Text(text(value, &budget));
    // `Array.prototype.at`: from the end when negative, truncated, nothing past the end.
    assert_eq!(apply(MessageEdit::SetData { index: -1.0, data: data("z") }), "abz");
    assert_eq!(apply(MessageEdit::SetData { index: 1.7, data: data("z") }), "azc");
    assert_eq!(apply(MessageEdit::SetData { index: f64::NAN, data: data("z") }), "zbc");
    assert_eq!(apply(MessageEdit::SetData { index: 3.0, data: data("z") }), "abc");
    // `slice`: an undefined end keeps the rest, a `NaN` end keeps nothing.
    assert_eq!(apply(MessageEdit::Cut { start: 1.0, end: None }), "bc");
    assert_eq!(apply(MessageEdit::Cut { start: 1.0, end: Some(f64::NAN) }), "");
    assert_eq!(apply(MessageEdit::Cut { start: -2.0, end: Some(-1.0) }), "b");
    // `splice` starts.
    assert_eq!(apply(MessageEdit::Remove { index: -1.0 }), "ab");
    assert_eq!(apply(MessageEdit::Remove { index: 9.0 }), "abc");
    let insert = |index: f64| MessageEdit::Insert { index, role: risunest_ir::chat::MessageRole::Char, data: data("z"), chat_id: text("4", &budget) };
    assert_eq!(apply(insert(1.0)), "azbc");
    assert_eq!(apply(insert(9.0)), "abcz");
    assert_eq!(apply(insert(-1.0)), "abzc");
    // The data is stored as the edit carries it, a non-string included.
    let mut conversation = parse(r#"{"message":[{"role":"user","data":"a","chatId":"1"}]}"#, &budget);
    for edit in [MessageEdit::SetData { index: 0.0, data: Value::Number(5.0) },
        MessageEdit::Append { role: risunest_ir::chat::MessageRole::Char, data: Value::Bool(true), chat_id: text("2", &budget) }] {
        apply_conversation_effect(&mut conversation, &Effect::Message(edit), &budget).unwrap();
    }
    assert_eq!(json(&conversation, &budget), r#"{"message":[{"role":"user","data":5,"chatId":"1"},{"role":"char","data":true,"chatId":"2"}]}"#);

    // `setChatVar` creates `scriptstate` and stores under `$name`; an unchanged value keeps its place.
    let mut conversation = parse(r#"{"message":[]}"#, &budget);
    let write = |conversation: &mut Value, name: &str, value: &str| apply_conversation_effect(conversation,
        &Effect::ChatVariable { name: text(name, &budget), value: data(value) }, &budget).unwrap();
    write(&mut conversation, "a", "1");
    write(&mut conversation, "b", "2");
    write(&mut conversation, "a", "1");
    assert_eq!(json(&conversation, &budget), r#"{"message":[],"scriptstate":{"$a":"1","$b":"2"}}"#);
}
