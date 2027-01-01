//! The stage contract around declines, failures and host requests, over the oracle's base records.

mod support;

use risunest_ir::budget::Budget;
use risunest_ir::chat::MessageRole;
use risunest_ir::json::{parse_json, stringify};
use risunest_ir::provider::{HttpMethod, HttpRequestSpec, OutputShape, ProviderOutput, ResponseKind};
use risunest_ir::rng::Tape;
use risunest_ir::stage::{
    Effect, HostReply, HostRequest, LuaDeadline, LuaMode, LuaReply, LuaTrigger, MessageEdit, Pattern, PatternEngine, PatternMatch, StageError, Step, TokenCounter, TokenInput,
    TriggerMode, TriggerOutput, TriggerRunner,
};
use risunest_ir::text::Text;
use risunest_ir::value::Value;
use risunest_records::modules::{ModuleSources, SelectedModules};
use risunest_regex::engine::{JsPatternEngine, MatchLimits, DEFAULT_MATCH_LIMITS};
use risunest_tokenizer::counter::{ChatAccounting, Counter};
use risunest_tokenizer::id::TokenizerId;
use risunest_triggers::input::{MessageIds, RandomIds, TriggerInput};
use risunest_triggers::runner::{admit, admit_buffered_output, reaches_counts, reaches_page_calls, reaches_sends, Dependencies, TriggerRun};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use support::*;

/// Runs `effects` as one trigger of `kind` under `mode`, the character's `lowLevelAccess` and `scriptstate` as given.
fn run_effects(effects: &str, scriptstate: &str, low_level: bool, mode: TriggerMode, manual: Option<&str>) -> Driven {
    let budget = budget();
    let kind = if manual.is_some() { "manual" } else { "start" };
    let comment = manual.unwrap_or("t");
    let database = case_database(&format!(r#"{{"character":{{"lowLevelAccess":{low_level},"triggerscript":[
        {{"comment":"{comment}","type":"{kind}","conditions":[],"effect":[{effects}]}}]}},
        "chat":{{"scriptstate":{scriptstate}}}}}"#), &budget);
    let character = character(&database, &budget);
    let input = TriggerInput::from_records(&database, character, conversation(character, &budget), &budget).unwrap();
    let tape = SharedTape::new(Vec::new());
    let mut run = runner(&database, input, &tape, &budget);
    drive(&mut run, request(mode, manual, None, &budget), &budget)
}

fn start(effects: &str, scriptstate: &str) -> Driven { run_effects(effects, scriptstate, false, TriggerMode::Start, None) }

fn kinds(driven: &Driven) -> Vec<&'static str> { driven.effects.iter().map(kind).collect() }

const SET_A: &str = r#"{"type":"v2SetVar","operator":"=","var":"a","valueType":"value","value":"1","indent":0}"#;
const IMPERSONATE: &str = r#"{"type":"v2Impersonate","role":"user","valueType":"value","value":"hi","indent":0}"#;
const SET_NOTE: &str = r#"{"type":"v2SetAuthorNote","valueType":"value","value":"new note","indent":0}"#;

/// A pattern the engine does not compile, which the run declines when it reaches it.
const DECLINED: &str = "regex_nesting_depth";
fn declined_pattern() -> String {
    format!(r#"{{"type":"v2RegexTest","valueType":"value","value":"x","regexType":"value","regex":"{}x{}","flagsType":"value","flags":"",
        "outputVar":"matched","indent":0}}"#, "(?:".repeat(300), ")".repeat(300))
}

#[test]
fn a_decline_the_run_itself_reaches_before_a_host_request_drops_its_effects() {
    let pattern = declined_pattern();
    let declined = start(&pattern, "{}");
    assert_eq!(declined.result.unwrap_err(), StageError::Unsupported(Cow::Borrowed(DECLINED)));
    assert!(declined.effects.is_empty() && declined.tokenizer.is_empty());

    let log = r#"{"type":"v2ConsoleLog","sourceType":"value","source":"x","indent":0}"#;
    let after_effects = start(&format!("{SET_A},{IMPERSONATE},{SET_NOTE},{log},{pattern}"), "{}");
    assert_eq!(after_effects.result.unwrap_err(), StageError::Unsupported(Cow::Borrowed(DECLINED)));
    assert!(after_effects.effects.is_empty() && after_effects.tokenizer.is_empty() && after_effects.console.is_empty());
}

#[test]
fn buffered_output_failure_discards_message_edits_and_keeps_only_complete_chat_variable_writes() {
    let edit = r#"{"type":"v2ModifyChat","indexType":"value","index":"0","valueType":"value","value":"edited","indent":0}"#;
    let extract = r#"{"type":"extractRegex","value":"actual reply","regex":"^different$","flags":"","result":"$0","inputVar":"out"}"#;
    let lua = r#"{"type":"triggerlua","code":"function onOutput(id) end"},"#;
    let budget = budget();
    for middle in ["", lua] {
        let card_trigger = trigger("output", "t", &format!("{SET_A},{edit},{middle}{extract}"));
        let database = case_database(&format!(r#"{{"character":{{"lowLevelAccess":true,"triggerscript":[{card_trigger}]}}}}"#), &budget);
        let card = character(&database, &budget);
        for keep_failed_variables in [true, false] {
            let input = TriggerInput::from_card_records(&database, card, conversation(card, &budget), &budget).unwrap();
            let request = request(TriggerMode::Output, None, None, &budget);
            let with_lua = !middle.is_empty();
            admit_buffered_output(&input, &request, Dependencies { lua: with_lua, ..Dependencies::default() }, &budget).unwrap();
            let mut run = runner(&database, input, &SharedTape::new(Vec::new()), &budget).for_buffered_output(keep_failed_variables);
            if with_lua { run = run.with_lua(); }
            let mut result = run.run(request, &budget);
            if with_lua {
                let Step::NeedsHost(HostRequest::Lua { mode: LuaMode::Trigger(TriggerMode::Output), view, .. }) =
                    result.unwrap() else { panic!("the buffered trigger must reach onOutput"); };
                assert!(matches!(view.effects.as_slice(), [Effect::ChatVariable { name, .. }, Effect::Message(_)] if name.equals_ascii(b"a")));
                assert!(run.take_effects().is_empty(), "a Lua yield cannot publish the buffered draft");
                result = run.resume(HostReply::Lua(LuaReply {
                    value: Value::Undefined, effects: Vec::new(), stop_sending: false,
                }), &budget);
            }
            assert_eq!(result.unwrap_err(), StageError::Invalid(Cow::Borrowed("trigger-extract-null")));
            let effects = run.take_effects();
            if keep_failed_variables {
                assert!(matches!(effects.as_slice(), [Effect::ChatVariable { name, value: Value::Text(value) }]
                    if name.equals_ascii(b"a") && value.equals_ascii(b"1")), "{effects:?}");
            } else {
                assert!(effects.is_empty(), "{effects:?}");
            }
            assert!(run.take_effects().is_empty());
        }
    }
    // Without low-level access the interpreter ignores the effect, so even an invalid pattern is not compiled.
    let ignored = extract.replace("^different$", "(");
    let card_trigger = trigger("output", "t", &format!("{SET_A},{ignored}"));
    let database = case_database(&format!(r#"{{"character":{{"lowLevelAccess":false,"triggerscript":[{card_trigger}]}}}}"#), &budget);
    let card = character(&database, &budget);
    let input = TriggerInput::from_card_records(&database, card, conversation(card, &budget), &budget).unwrap();
    let output = request(TriggerMode::Output, None, None, &budget);
    admit_buffered_output(&input, &output, Dependencies::default(), &budget).unwrap();
    let mut run = runner(&database, input, &SharedTape::new(Vec::new()), &budget).for_buffered_output(true);
    let Step::Done(output) = run.run(output, &budget).unwrap() else { panic!("ignored effect must not reach the host") };
    assert!(matches!(output.effects.as_slice(), [Effect::ChatVariable { name, value: Value::Text(value) }]
        if name.equals_ascii(b"a") && value.equals_ascii(b"1")));
}

#[test]
fn buffered_output_waits_deliver_each_variable_once_and_hold_message_edits() {
    let budget = budget();
    let edit = r#"{"type":"v2ModifyChat","indexType":"value","index":"0","valueType":"value","value":"edited","indent":0}"#;
    let desc = r#"{"type":"v2SetCharacterDesc","valueType":"value","value":"updated","indent":0}"#;
    let ask = r#"{"type":"v2GetAlertInput","displayType":"value","display":"name?","outputVar":"name","indent":0}"#;
    let wait = r#"{"type":"v2Wait","valueType":"value","value":"0","indent":0}"#;
    let lua = r#"{"type":"triggerlua","code":"function onOutput(id) return getDescription(id) end"}"#;
    let set_b = SET_A.replace(r#""var":"a""#, r#""var":"b""#);
    let llm = r#"{"type":"v2RunLLM","valueType":"value","value":"hi","outputVar":"reply","model":"model","indent":0}"#;
    let card_trigger = trigger("output", "t", &format!("{SET_A},{edit},{desc},{ask},{wait},{lua},{set_b},{llm}"));
    let database = case_database(&format!(r#"{{"character":{{"lowLevelAccess":true,"triggerscript":[{card_trigger}]}}}}"#), &budget);
    let card = character(&database, &budget);
    for keep_failed_variables in [true, false] {
        let input = TriggerInput::from_card_records(&database, card, conversation(card, &budget), &budget).unwrap();
        let mut run = runner(&database, input, &SharedTape::new(Vec::new()), &budget).with_lua().with_llm().for_buffered_output(keep_failed_variables);
        let driven = drive_with(&mut run, request(TriggerMode::Output, None, None, &budget), &mut |host, _| match host {
            HostRequest::Page(_) => HostReply::Value(Value::Text(Text::from_str("Sam", &budget).unwrap())),
            HostRequest::Wait { .. } => HostReply::Value(Value::Undefined),
            HostRequest::Lua { .. } => lua_reply(Vec::new(), false),
            HostRequest::Llm(_) => HostReply::Llm(Ok(ProviderOutput { texts: vec![Text::from_str("answer", &budget).unwrap()],
                shape: OutputShape::Text, thoughts: Vec::new(), tool_calls: Vec::new(), usage: None, finish: None })),
            other => panic!("unexpected host request {other:?}"),
        }, &budget);
        driven.result.unwrap();
        assert_eq!(driven.drained, [vec!["variable", "other"], vec!["variable"], vec![], vec!["variable"]]);
        let [HostRequest::Page(_), HostRequest::Wait { .. }, HostRequest::Lua { mode: LuaMode::Trigger(TriggerMode::Output), view, .. },
            HostRequest::Llm(_)] = driven.hosts.as_slice() else { panic!("expected a dialog, timer, Lua output handler and model call") };
        let updated = |effect: &Effect| matches!(effect, Effect::CharacterValue { field, value: Value::Text(value) }
            if field.equals_ascii(b"desc") && value.equals_ascii(b"updated"));
        assert!(view.effects.iter().any(updated), "Lua must see the description delivered before the dialog");
        assert!(matches!(driven.effects.as_slice(), [
            Effect::ChatVariable { name: first, .. },
            description,
            Effect::ChatVariable { name, value: Value::Text(answer) },
            Effect::ChatVariable { name: second, .. },
            Effect::Message(_),
            Effect::ChatVariable { name: reply, .. },
        ] if second.equals_ascii(b"b") && reply.equals_ascii(b"reply") && first.equals_ascii(b"a") && updated(description) && name.equals_ascii(b"name") && answer.equals_ascii(b"Sam")), "{:?}", driven.effects);
    }
}

#[test]
fn buffered_output_follows_repeated_history_changes_without_replaying_held_edits() {
    let budget = budget();
    let wait = r#"{"type":"v2Wait","valueType":"value","value":"0","indent":0}"#;
    let first = r#"{"type":"v2GetMessageAtIndex","index":"0","indexType":"value","outputVar":"observed","indent":0}"#;
    let cbs = r#"{"type":"v2SetVar","operator":"=","var":"cbs","valueType":"value","value":"{{previous_chat_log::0}}","indent":0}"#;
    let count = r#"{"type":"v2GetMessageCount","outputVar":"count","indent":0}"#;
    let script = trigger("output", "t", &[IMPERSONATE, wait, first, wait, cbs, count].join(","));
    let database = case_database(&character_triggers(&[script]), &budget);
    let card = character(&database, &budget);
    let mut input = TriggerInput::from_card_records(&database, card, conversation(card, &budget), &budget).unwrap();
    input.history_start = 7;
    let mut run = runner(&database, input, &SharedTape::new(Vec::new()), &budget).for_buffered_output(true);
    let started = run.run(request(TriggerMode::Output, None, None, &budget), &budget).unwrap();
    assert!(matches!(started, Step::NeedsHost(HostRequest::Wait { .. })));
    assert!(run.take_effects().is_empty());
    let held = run.held()[0].copy(&budget).unwrap();
    let source = risunest_records::history::stored(parse_json(r#"[{"role":"char","data":"fresh"}]"#, &budget).unwrap(), 0);
    let previous = std::sync::Arc::downgrade(&source);
    run.observe(&Effect::ObservedHistory { source }, &budget).unwrap();
    run.observe(&held, &budget).unwrap();
    let next = run.resume(HostReply::Value(Value::Undefined), &budget).unwrap();
    assert!(matches!(next, Step::NeedsHost(HostRequest::Wait { .. })));
    assert!(matches!(run.take_effects().as_slice(), [Effect::ChatVariable { name, value: Value::Text(text) }]
        if name.equals_ascii(b"observed") && text.equals_ascii(b"fresh")));
    let source = risunest_records::history::stored(parse_json("[]", &budget).unwrap(), 0);
    run.observe(&Effect::ObservedHistory { source }, &budget).unwrap();
    assert!(previous.upgrade().is_none());
    run.observe(&held, &budget).unwrap();
    let Step::Done(output) = run.resume(HostReply::Value(Value::Undefined), &budget).unwrap() else { panic!("unexpected host request") };
    assert!(matches!(output.effects.as_slice(), [
        Effect::Message(MessageEdit::Append { data: Value::Text(held), .. }),
        Effect::ChatVariable { name: first, value: Value::Text(cbs) },
        Effect::ChatVariable { name: second, value: Value::Text(count) },
    ] if held.equals_ascii(b"hi") && first.equals_ascii(b"cbs") && cbs.equals_ascii(b"hi")
        && second.equals_ascii(b"count") && count.equals_ascii(b"1")), "{:?}", output.effects);
}

#[test]
fn buffered_output_needs_a_page_only_for_enabled_dialogs_and_images() {
    let budget = budget();
    let check = |effects: &str, low_level: bool, decline: Option<&'static str>| {
        let card_trigger = trigger("output", "t", effects);
        let database = case_database(&format!(r#"{{"character":{{"lowLevelAccess":{low_level},"triggerscript":[{card_trigger}]}}}}"#), &budget);
        let card = character(&database, &budget);
        let input = TriggerInput::from_card_records(&database, card, conversation(card, &budget), &budget).unwrap();
        let event = request(TriggerMode::Output, None, None, &budget);
        let screen = |page| admit_buffered_output(&input, &event, Dependencies { page, ..Dependencies::default() }, &budget);
        assert_eq!(screen(true), Ok(decline.is_some()), "{effects}");
        assert_eq!(screen(false), decline.map_or(Ok(false), |name| Err(StageError::Unsupported(Cow::Borrowed(name)))), "{effects}");
    };
    let wait = r#"{"type":"v2Wait","valueType":"value","value":"1","indent":0}"#;
    let alert = r#"{"type":"showAlert","alertType":"input","value":"name","inputVar":"o"}"#;
    let image = r#"{"type":"runImgGen","value":"sky","negValue":"","inputVar":"o"}"#;
    let image_v2 = r#"{"type":"v2ImgGen","valueType":"value","value":"sky","negValueType":"value","negValue":"","outputVar":"o","indent":0}"#;
    check(&format!("{alert},{image},{image_v2},{wait}"), false, None);
    check(alert, true, Some("trigger-effect-showAlert"));
    check(image, true, Some("trigger-effect-runImgGen"));
    check(image_v2, true, Some("trigger-effect-v2ImgGen"));
    for (kind, decline) in [("v2ShowAlert", "trigger-effect-v2ShowAlert"), ("v2GetAlertInput", "trigger-effect-v2GetAlertInput"),
        ("v2GetAlertSelect", "trigger-effect-v2GetAlertSelect")] {
        check(&format!(r#"{{"type":"{kind}","valueType":"value","value":"a|b","displayType":"value","display":"d","outputVar":"o","indent":0}}"#),
            false, Some(decline));
    }
}

/// Runs the case's triggers in `Start` mode to the end, after its admission passed.
fn run_case(case: &str) -> Driven {
    let budget = budget();
    let database = case_database(case, &budget);
    let record = character(&database, &budget);
    let input = TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
    assert_eq!(admit(&input, &request(TriggerMode::Start, None, None, &budget), Dependencies::default(), &budget), Ok(()), "{case}");
    let tape = SharedTape::new(Vec::new());
    let mut run = runner(&database, input, &tape, &budget);
    let driven = drive(&mut run, request(TriggerMode::Start, None, None, &budget), &budget);
    assert!(driven.result.is_ok(), "{case}: {:?}", driven.result.as_ref().err());
    driven
}

/// The last value the run wrote to the variable `name`, as JSON, or `unwritten`: a variable set to undefined that was
/// never set before changes nothing.
fn written(driven: &Driven, name: &str) -> String {
    let budget = budget();
    driven.effects.iter().rev().find_map(|effect| match effect {
        Effect::ChatVariable { name: key, value } if string(key) == name => {
            Some(stringify(value, &budget).unwrap().map_or_else(|| "undefined".to_string(), |json| string(&json)))
        }
        _ => None,
    }).unwrap_or_else(|| "unwritten".to_string())
}

fn start_case(effects: &str, records: &str) -> Driven {
    run_case(&format!(r#"{{"character":{{"triggerscript":[{}]{records}}}}}"#, trigger("start", "t", effects)))
}

#[test]
fn a_message_list_that_is_not_a_list_reads_as_empty() {
    let count = r#"{"type":"v2GetMessageCount","outputVar":"count","indent":0}"#;
    for message in ["{}", r#""text""#, "5"] {
        assert_eq!(written(&start_case(count, &format!(r#"}},"chat":{{"message":{message}"#)), "count"), r#""0""#, "{message}");
    }
}

#[test]
fn stored_message_rows_of_another_type_read_by_the_stored_value_rule() {
    // Nothing declines: a row that is not an object reads as one without fields, a role reads as text, and data keeps
    // its stored form, read as text where the run joins it.
    let count = r#"{"type":"v2GetMessageCount","outputVar":"count","indent":0}"#;
    let reads = [count,
        r#"{"type":"v2GetMessageAtIndex","index":"0","indexType":"value","outputVar":"at0","indent":0}"#,
        r#"{"type":"v2GetMessageAtIndex","index":"1","indexType":"value","outputVar":"at1","indent":0}"#,
        r#"{"type":"v2GetLastUserMessage","outputVar":"user","indent":0}"#,
        r#"{"type":"v2QuickSearchChat","value":"x    7","valueType":"value","condition":"loose","depth":"9","depthType":"value","outputVar":"joined","indent":0}"#,
    ].join(",");
    let rows = r#"[{"role":5,"data":"x"},"loose",{"role":"char","data":["y"]},{"role":"char","data":{"k":"v"}},{"role":"user","data":7}]"#;
    let driven = start_case(&reads, &format!(r#"}},"chat":{{"message":{rows}"#));
    // The search finds `x`, three empty texts and `7` joined with spaces.
    for (name, value) in [("count", r#""5""#), ("at0", r#""x""#), ("at1", r#""null""#), ("user", "7"), ("joined", r#""1""#)] {
        assert_eq!(written(&driven, name), value, "{name}");
    }

    let edits_and_reads = [
        r#"{"type":"v2ModifyChat","index":"0","indexType":"value","value":"ignored","valueType":"value","indent":0}"#,
        r#"{"type":"v2ModifyChat","index":"1","indexType":"value","value":"ignored","valueType":"value","indent":0}"#,
        r#"{"type":"v2ModifyChat","index":"2","indexType":"value","value":"changed","valueType":"value","indent":0}"#,
        r#"{"type":"v2GetMessageAtIndex","index":"0","indexType":"value","outputVar":"number","indent":0}"#,
        r#"{"type":"v2GetMessageAtIndex","index":"1","indexType":"value","outputVar":"nullRow","indent":0}"#,
        r#"{"type":"v2GetMessageAtIndex","index":"2","indexType":"value","outputVar":"object","indent":0}"#,
    ].join(",");
    let driven = start_case(&edits_and_reads, r#"},"chat":{"message":[7,null,{"role":"char","data":"old"}]"#);
    for (name, value) in [("number", r#""null""#), ("nullRow", r#""null""#), ("object", r#""changed""#)] {
        assert_eq!(written(&driven, name), value, "{name}");
    }
}

/// `v2SetVar` of the variable `name` to itself.
fn copy_var(name: &str) -> String {
    format!(r#"{{"type":"v2SetVar","operator":"=","var":"{name}","valueType":"var","value":"{name}","indent":0}}"#)
}

#[test]
fn a_scriptstate_that_is_not_an_object_reads_as_empty() {
    for state in [r#""state""#, "5", "[1]", "true"] {
        assert_eq!(written(&start_case(&copy_var("hp"), &format!(r#"}},"chat":{{"scriptstate":{state}"#)), "hp"), r#""null""#, "{state}");
    }
}

#[test]
fn a_stored_variable_of_another_type_reads_as_text() {
    // An array or object reads as empty text and a primitive as its string form; null falls to the default.
    let state = r#"{"$list":[1,2],"$object":{"k":"v"},"$number":5,"$flag":false,"$dflt":null,"$both":[1]}"#;
    let names = ["list", "object", "number", "flag", "dflt", "both"];
    let cbs = r#"{"type":"v2SetVar","operator":"=","var":"cbs","valueType":"value","value":"[{{getvar::object}}|{{getvar::number}}]","indent":0}"#;
    let driven = start_case(&format!("{},{cbs}", names.map(copy_var).join(",")), &format!(r#"}},"chat":{{"scriptstate":{state}"#));
    let read = names.map(|name| written(&driven, name));
    assert_eq!(read, [r#""""#, r#""""#, r#""5""#, r#""false""#, r#""fromChar""#, r#""""#]);
    assert_eq!(written(&driven, "cbs"), r#""[|5]""#);
}

#[test]
fn a_write_into_a_container_that_is_not_one_stores_a_fresh_container() {
    let budget = budget();
    let text = |value: &str| Text::from_str(value, &budget).unwrap();
    let database = case_database(r#"{"chat":{"message":{"k":"v"},"scriptstate":"state"}}"#, &budget);
    let record = character(&database, &budget);
    let mut input = TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
    input.apply(&Effect::ChatVariable { name: text("a"), value: Value::Text(text("1")) }, &budget).unwrap();
    let appended = MessageEdit::Append { role: MessageRole::User, data: Value::Text(text("m")), chat_id: text("id") };
    input.apply(&Effect::Message(appended), &budget).unwrap();
    let json = |value: &Value| string(&stringify(value, &budget).unwrap().unwrap());
    assert_eq!(json(&input.scriptstate), r#"{"$a":"1"}"#);
    assert_eq!(json(&input.messages), r#"[{"role":"user","data":"m","chatId":"id"}]"#);
}

#[test]
fn stored_trigger_records_of_another_type_read_by_the_stored_value_rule() {
    // Nothing declines: a list or an object that is something else reads as empty, a text field gives a number or
    // boolean in its string form and an array or object as empty text, and a number field reads text through ToNumber.
    for script in [r#""x""#, "5", "{}"] {
        let driven = run_case(&format!(r#"{{"character":{{"triggerscript":{script}}}}}"#));
        assert!(driven.effects.is_empty(), "{script}");
    }
    let set = |var: &str, value: &str| format!(r#"{{"type":"v2SetVar","operator":"=","var":{var},"valueType":"value","value":{value},"indent":0}}"#);
    let triggers = [
        "5".to_string(),
        r#""t""#.to_string(),
        format!(r#"{{"comment":"c","type":"start","conditions":"x","effect":[{}]}}"#, set(r#""conditions""#, r#""1""#)),
        format!(r#"{{"comment":"e","type":"start","conditions":[],"effect":{{"0":{}}}}}"#, set(r#""effects""#, r#""1""#)),
        format!(r#"{{"comment":"f","type":"start","conditions":[5],"effect":[7,null,{}]}}"#, set(r#""fields""#, r#""1""#)),
        format!(r#"{{"comment":"g","type":"start","conditions":[],"effect":[{},{},{},{},{},{}]}}"#, set("5", r#""n""#), set(r#""number""#, "5"),
            set(r#""flag""#, "false"), set(r#""list""#, "[1]"), set(r#""object""#, r#"{"k":"v"}"#),
            r#"{"type":"v2DeclareLocalVar","var":"local","valueType":"value","value":"1","indent":"0"}"#),
        // `0 - depth`: the last message alone, then the whole chat for an object.
        format!(r#"{{"comment":"h","type":"start","conditions":[{{"type":"exists","value":"hello","type2":"strict","depth":"1"}}],"effect":[{}]}}"#,
            set(r#""lastOnly""#, r#""1""#)),
        format!(r#"{{"comment":"i","type":"start","conditions":[{{"type":"exists","value":"hello","type2":"strict","depth":{{}}}}],"effect":[{}]}}"#,
            set(r#""wholeChat""#, r#""1""#)),
    ];
    let driven = run_case(&format!(r#"{{"character":{{"triggerscript":[{}]}}}}"#, triggers.join(",")));
    assert_eq!(writes(&driven), pairs(&[("conditions", "1"), ("fields", "1"), ("5", "n"), ("number", "5"), ("flag", "false"), ("list", ""),
        ("object", ""), ("wholeChat", "1")]));
}

#[test]
fn the_greeting_reads_its_index_as_a_number_and_the_greetings_as_a_list() {
    // An index or a list that names no greeting gives undefined, which leaves the unset variable unwritten.
    let first = r#"{"type":"v2GetFirstMessage","outputVar":"first","indent":0}"#;
    for (records, value) in [
        (r#"},"chat":{"fmIndex":"1""#, r#""Alt one""#),
        (r#"},"chat":{"fmIndex":"-1""#, r#""Hello there""#),
        (r#"},"chat":{"fmIndex":true"#, r#""Alt one""#),
        (r#"},"chat":{"fmIndex":{}"#, "unwritten"),
        (r#"},"chat":{"fmIndex":[0]"#, "unwritten"),
        // A chat without an index shows the character's, and one of neither the first message.
        (r#"},"chat":{"fmIndex":null"#, r#""Hello there""#),
        (r#","firstMsgIndex":1},"chat":{"fmIndex":null"#, r#""Alt one""#),
        (r#","firstMessage":null},"chat":{"fmIndex":null"#, r#""""#),
        (r#","alternateGreetings":"Alt"},"chat":{"fmIndex":0"#, "unwritten"),
        (r#","alternateGreetings":null},"chat":{"fmIndex":0"#, "unwritten"),
        (r#","alternateGreetings":[5,{"k":"v"}]},"chat":{"fmIndex":1"#, r#"{"k":"v"}"#),
    ] {
        assert_eq!(written(&start_case(first, records), "first"), value, "{records}");
    }
}

#[test]
fn a_character_without_a_description_reads_as_an_empty_one() {
    let desc = r#"{"type":"v2GetCharacterDesc","outputVar":"desc","indent":0}"#;
    assert_eq!(written(&start_case(desc, r#","desc":null"#), "desc"), r#""""#);
}

#[test]
fn a_lua_trigger_declines_before_any_host_request_or_effect() {
    // The first trigger would write a variable and request a token count; the Lua trigger after it runs in every mode.
    let budget = budget();
    let database = case_database(&format!(r#"{{"character":{{"triggerscript":[
        {{"comment":"first","type":"start","conditions":[],"effect":[{SET_A},
            {{"type":"v2SystemPrompt","location":"start","valueType":"value","value":"x","indent":0}}]}},
        {{"comment":"lua","type":"output","conditions":[],"effect":[{{"type":"triggerlua","code":"setChatVar(triggerId, 'b', '1')"}}]}}]}}}}"#), &budget);
    let character = character(&database, &budget);
    let input = TriggerInput::from_records(&database, character, conversation(character, &budget), &budget).unwrap();
    let tape = SharedTape::new(Vec::new());
    let mut run = runner(&database, input, &tape, &budget);
    let declined = drive(&mut run, request(TriggerMode::Start, None, None, &budget), &budget);
    assert_eq!(declined.result.unwrap_err(), StageError::Unsupported(Cow::Borrowed("trigger-effect-triggerlua")));
    assert!(declined.tokenizer.is_empty() && declined.effects.is_empty());
}

#[test]
fn the_live_streaming_row_over_a_history_window_reads_only_the_reply() {
    // The preview chat holds every stored message before the reply; a window holds only its tail.
    let budget = budget();
    let database = case_database("{}", &budget);
    let character = character(&database, &budget);
    let windowed = || {
        let mut input = TriggerInput::from_records(&database, character, conversation(character, &budget), &budget).unwrap();
        input.history_start = 1;
        input
    };
    let reply = || parse_json(r#"{"role":"char","data":"streaming","chatId":"reply"}"#, &budget).unwrap();
    assert_eq!(windowed().detach_display(reply(), true, &budget).unwrap_err(),
        StageError::Unsupported(Cow::Borrowed("trigger-detached-history")));
    let mut row_only = windowed();
    row_only.detach_display(reply(), false, &budget).unwrap();
    let rows = row_only.messages.array().unwrap();
    assert_eq!(rows.len(), 1);
    let json = |value: &Value| string(&stringify(value, &budget).unwrap().unwrap());
    assert_eq!(json(&rows[0]), json(&reply()));
    assert_eq!(row_only.history_start, 0);
}

#[test]
fn a_null_effect_entry_is_skipped_and_the_effects_after_it_run() {
    // TS throws reading the `type` of a null entry. A malformed stored entry is skipped in every mode; in a display run
    // it leaves the indent as it was, so the next trigger still reads the local the first one declared.
    let budget = budget();
    let database = case_database(r#"{"character":{"triggerscript":[
        {"comment":"","type":"display","conditions":[],"effect":[
            {"type":"v2DeclareLocalVar","var":"x","valueType":"value","value":"in","indent":1},null]},
        {"comment":"","type":"display","conditions":[{"type":"var","var":"x","operator":"=","value":"in"}],"effect":[null,
            {"type":"v2SetDisplayState","valueType":"value","value":"pass","indent":0}]}]}}"#, &budget);
    let record = character(&database, &budget);
    let input = TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
    let tape = SharedTape::new(Vec::new());
    let mut run = runner(&database, input, &tape, &budget);
    let shown = drive(&mut run, request(TriggerMode::Display, None, None, &budget), &budget);
    assert!(matches!(shown.result.unwrap().display, Some(Value::Text(text)) if string(&text) == "pass"));
    assert_eq!(written(&start_case(&format!("null,{SET_A}"), ""), "a"), r#""1""#);
}

#[test]
fn a_variable_may_be_named_like_an_object_prototype_member() {
    // `scope[key] !== undefined` finds `Object.prototype.constructor`, so TS writes a local the trigger's end drops.
    let run = start(r#"{"type":"v2DeclareLocalVar","var":"x","valueType":"value","value":"1","indent":0},
        {"type":"v2SetVar","operator":"=","var":"constructor","valueType":"value","value":"2","indent":0},
        {"type":"v2SetVar","operator":"=","var":"read","valueType":"var","value":"constructor","indent":0}"#, "{}");
    assert_eq!((written(&run, "constructor"), written(&run, "read")), (r#""2""#.into(), r#""2""#.into()));
}

#[test]
fn a_number_from_an_array_counts_as_its_text() {
    let run = start(r#"{"type":"v2GetArrayVar","var":"list","index":"0","indexType":"value","outputVar":"n","indent":0},
        {"type":"v2Tokenize","valueType":"var","value":"n","outputVar":"count","indent":0}"#, r#"{"$list":"[125]"}"#);
    run.result.as_ref().unwrap();
    assert_eq!(run.tokenizer, ["125"]);
}

#[test]
fn message_edits_wait_for_done_while_token_counts_are_requested() {
    let prompt = r#"{"type":"v2SystemPrompt","location":"start","valueType":"value","value":"x","indent":0}"#;
    let driven = start(&format!("{SET_A},{IMPERSONATE},{SET_NOTE},{prompt}"), "{}");
    let output = driven.result.as_ref().unwrap();
    assert_eq!(driven.tokenizer, ["x\n\n"]);
    assert_eq!(output.tokens, 1);
    assert_eq!(driven.drained, [vec!["variable", "field"]]);
    assert_eq!(kinds(&driven), ["variable", "field", "message"]);
}

/// A plugin tokenizer whose answer declines.
struct DecliningTokenizer;

impl TokenCounter for DecliningTokenizer {
    fn count(&mut self, input: TokenInput<'_>, budget: &Budget) -> Result<Step<u32>, StageError> {
        let TokenInput::Text(text) = input else { panic!("a system prompt count") };
        Ok(Step::NeedsHost(HostRequest::PluginTokenizer { text: text.copy(budget)? }))
    }
    fn resume(&mut self, _reply: HostReply, _budget: &Budget) -> Result<Step<u32>, StageError> {
        Err(StageError::Unsupported(Cow::Borrowed("tokenizer-reply")))
    }
}

#[test]
fn a_decline_after_only_token_counts_leaves_the_run_to_ts() {
    // A plugin tokenizer count does not commit (`HostKind::commits`), so a decline after one is still a decline, with
    // nothing left to take, as the prompt machine treats it.
    let budget = budget();
    let prompt = r#"{"type":"v2SystemPrompt","location":"start","valueType":"value","value":"x","indent":0}"#;
    let database = case_database(&format!(r#"{{"character":{{"triggerscript":[{{"comment":"t","type":"start","conditions":[],
        "effect":[{SET_A},{IMPERSONATE},{prompt}]}}]}}}}"#), &budget);
    let character = character(&database, &budget);
    let input = TriggerInput::from_records(&database, character, conversation(character, &budget), &budget).unwrap();
    let tape = SharedTape::new(Vec::new());
    let processor = processor(&database, tape.clone(), &budget);
    let mut run = TriggerRun::new(input, processor, DecliningTokenizer, JsPatternEngine::default(), tape, CountingIds(0));
    let step = run.run(request(TriggerMode::Start, None, None, &budget), &budget).unwrap();
    assert!(matches!(step, Step::NeedsHost(HostRequest::PluginTokenizer { .. })));
    assert_eq!(run.take_effects().iter().map(kind).collect::<Vec<_>>(), ["variable"]);
    let declined = run.resume(HostReply::Tokens(vec![0.0]), &budget).unwrap_err();
    assert_eq!(declined, StageError::Unsupported(Cow::Borrowed("tokenizer-reply")));
    assert!(run.take_effects().is_empty());
}

/// A tokenizer whose count is a network request, as Google Cloud's `countTokens` is: it commits.
struct HttpTokenizer;

impl TokenCounter for HttpTokenizer {
    fn count(&mut self, _input: TokenInput<'_>, _budget: &Budget) -> Result<Step<u32>, StageError> {
        Ok(Step::NeedsHost(HostRequest::Http(HttpRequestSpec { method: HttpMethod::Post, url: String::new(), headers: vec![],
            body: vec![], response: ResponseKind::Buffered })))
    }
    fn resume(&mut self, _reply: HostReply, _budget: &Budget) -> Result<Step<u32>, StageError> { Ok(Step::Done(3)) }
}

/// A run over `effects` as one start trigger, with `counter` and without a similarity search.
fn bare_run<C: TokenCounter>(effects: &str, counter: C, budget: &Budget) -> TriggerRun<Logged, C, JsPatternEngine, SharedTape, CountingIds> {
    let database = case_database(&format!(r#"{{"character":{{"lowLevelAccess":true,"triggerscript":[{{"comment":"t","type":"start",
        "conditions":[],"effect":[{effects}]}}]}}}}"#), budget);
    let record = character(&database, budget);
    let input = TriggerInput::from_records(&database, record, conversation(record, budget), budget).unwrap();
    let tape = SharedTape::new(Vec::new());
    TriggerRun::new(input, processor(&database, tape.clone(), budget), counter, JsPatternEngine::default(), tape, CountingIds(0))
}

#[test]
fn a_decline_after_a_tokenize_count_that_commits_fails_and_keeps_the_writes() {
    // The count went out as a request TS would make again, so the decline after it cannot leave the run to TS: it fails,
    // and the writes the run made stay while its messages are dropped.
    let budget = budget();
    let tokenize = r#"{"type":"v2Tokenize","valueType":"value","value":"abcd","outputVar":"out","indent":0}"#;
    let mut run = bare_run(&format!("{SET_A},{tokenize},{IMPERSONATE},{SET_NOTE},{}", declined_pattern()), HttpTokenizer, &budget);
    let step = run.run(request(TriggerMode::Start, None, None, &budget), &budget).unwrap();
    assert!(matches!(step, Step::NeedsHost(HostRequest::Http(_))));
    assert_eq!(run.take_effects().iter().map(kind).collect::<Vec<_>>(), ["variable"]);
    let failed = run.resume(HostReply::Http { status: 200, body: Vec::new() }, &budget).unwrap_err();
    assert_eq!(failed, StageError::Invalid(Cow::Borrowed(DECLINED)));
    let kept = run.take_effects();
    assert_eq!(kept.iter().map(kind).collect::<Vec<_>>(), ["variable", "field"]);
    assert!(matches!(&kept[0], Effect::ChatVariable { name, value: Value::Text(count) } if string(name) == "out" && string(count) == "3"));
}

#[test]
fn what_the_dependencies_cannot_run_declines_in_admission() {
    // A tokenizer this build does not run declines every count, so a run that counts declines before anything happens,
    // as admission tells an owner before its own first request.
    let budget = budget();
    let local = || Counter::new(TokenizerId::Local, ChatAccounting::default());
    let tokenize = r#"{"type":"v2Tokenize","valueType":"value","value":"abcd","outputVar":"out","indent":0}"#;
    let prompt = r#"{"type":"v2SystemPrompt","location":"start","valueType":"value","value":"x","indent":0}"#;
    let similar = r#"{"type":"v2CheckSimilarity","sourceType":"value","source":"a","valueType":"value","value":"a§b","outputVar":"sim","indent":0}"#;
    let declined = |name: &'static str| StageError::Unsupported(Cow::Borrowed(name));
    for (effects, name) in [(tokenize, "tokenizer-local"), (prompt, "tokenizer-local")] {
        let mut run = bare_run(&format!("{SET_A},{effects}"), local(), &budget);
        let start = request(TriggerMode::Start, None, None, &budget);
        assert_eq!(run.admit(&start, &budget).unwrap_err(), declined(name));
        assert_eq!(run.run(start, &budget).unwrap_err(), declined(name));
        assert!(run.take_effects().is_empty());
    }
    // A run that never counts does not need the tokenizer.
    let mut run = bare_run(SET_A, local(), &budget);
    assert!(run.admit(&request(TriggerMode::Start, None, None, &budget), &budget).is_ok());
    assert!(matches!(run.run(request(TriggerMode::Start, None, None, &budget), &budget), Ok(Step::Done(_))));
    // Without a search wired, `v2CheckSimilarity` and v1 `checkSimilarity` decline before anything happens.
    let similar_v1 = r#"{"type":"checkSimilarity","source":"a","value":"a§b","inputVar":"sim"}"#;
    for (similar, name) in [(similar, "trigger-effect-v2CheckSimilarity"), (similar_v1, "trigger-effect-checkSimilarity")] {
        let mut run = bare_run(&format!("{SET_A},{similar}"), Counter::new(TokenizerId::Plugin, ChatAccounting::default()), &budget);
        let start = request(TriggerMode::Start, None, None, &budget);
        assert_eq!(run.admit(&start, &budget).unwrap_err(), declined(name));
        assert_eq!(run.run(start, &budget).unwrap_err(), declined(name));
        assert!(run.take_effects().is_empty());
    }
}

#[test]
fn a_tokenize_count_the_tokenizer_answers_itself_needs_no_host_request() {
    // Without the plugin's tokenizer function every text encodes as `[0]` (`src/ts/tokenizer.ts`), one token the
    // counter gives without the host, so the run stores it and goes on.
    let budget = budget();
    let effects = r#"{"type":"v2Tokenize","valueType":"value","value":"abcdefgh","outputVar":"out","indent":0},
        {"type":"v2SetVar","operator":"=","var":"after","valueType":"value","value":"{{getvar::out}}","indent":0}"#;
    let database = case_database(&format!(r#"{{"character":{{"triggerscript":[{{"comment":"t","type":"start","conditions":[],
        "effect":[{effects}]}}]}}}}"#), &budget);
    let record = character(&database, &budget);
    let input = TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
    let tape = SharedTape::new(Vec::new());
    let counter = Counter::new(TokenizerId::PluginMissing, ChatAccounting::default());
    let mut run = TriggerRun::new(input, processor(&database, tape.clone(), &budget), counter, JsPatternEngine::default(), tape.clone(),
        CountingIds(0));
    let driven = drive(&mut run, request(TriggerMode::Start, None, None, &budget), &budget);
    assert!(driven.result.is_ok(), "{:?}", driven.result.as_ref().err());
    assert!(driven.tokenizer.is_empty());
    let writes: Vec<(String, String)> = driven.effects.iter().filter_map(|effect| match effect {
        Effect::ChatVariable { name, value: Value::Text(value) } => Some((string(name), string(value))),
        _ => None,
    }).collect();
    assert_eq!(writes, [("out", "1"), ("after", "1")].map(|(name, value)| (name.to_string(), value.to_string())));
}

#[test]
fn a_search_past_a_limit_finds_nothing_and_the_run_goes_on() {
    // `unmatchedRegexOperation`, which a timed out operation returns; `extractRegex` leaves its variable alone.
    let budget = budget();
    const STUCK: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa!";
    let v2 = |kind: &str, fields: &str| format!(r#"{{"type":"{kind}","valueType":"value","value":"{STUCK}","sourceType":"value","source":"{STUCK}",
        "regexType":"value","regex":"(a+)+$","flagsType":"value","flags":"g","resultType":"value","result":"[$1]",{fields},"indent":0}}"#);
    let effects = [
        format!(r#"{{"type":"extractRegex","value":"{STUCK}","regex":"(a+)+$","flags":"","result":"$0","inputVar":"legacy"}}"#),
        v2("v2ExtractRegex", r#""outputVar":"extracted""#),
        v2("v2RegexTest", r#""outputVar":"tested""#),
        v2("v2ReplaceString", r#""replacementType":"value","replacement":"x","outputVar":"replaced""#),
        v2("v2SplitString", r#""delimiterType":"regex","delimiter":"(a+)+$","outputVar":"split""#),
        format!(r#"{{"type":"v2GetLorebookByName","nameType":"value","name":"^kept$|^(a+)+$","outputVar":"found","indent":0}}"#),
        SET_A.to_owned(),
    ].join(",");
    let lore = |comment: &str| format!(r#"{{"key":"","content":"","comment":"{comment}"}}"#);
    let database = case_database(&format!(r#"{{"character":{{"lowLevelAccess":true,"globalLore":[{},{},{}],
        "triggerscript":[{{"comment":"t","type":"start","conditions":[],"effect":[{effects}]}}]}},"chat":{{"localLore":[]}}}}"#,
        lore("kept"), lore(STUCK), lore("kept")), &budget);
    let record = character(&database, &budget);
    let input = TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
    let tape = SharedTape::new(Vec::new());
    let patterns = JsPatternEngine::new(MatchLimits { work_units: 10_000, ..DEFAULT_MATCH_LIMITS });
    let mut run = TriggerRun::new(input, processor(&database, tape.clone(), &budget), Counter::new(TokenizerId::Plugin, ChatAccounting::default()),
        patterns, tape, CountingIds(0));
    let driven = drive(&mut run, request(TriggerMode::Start, None, None, &budget), &budget);
    assert!(driven.result.is_ok(), "{:?}", driven.result.as_ref().err());
    let writes: Vec<(String, String)> = driven.effects.iter().filter_map(|effect| match effect {
        Effect::ChatVariable { name, value: Value::Text(value) } => Some((string(name), string(value))),
        _ => None,
    }).collect();
    let split = format!(r#"["{STUCK}"]"#);
    assert_eq!(writes, [("extracted", "[]"), ("tested", "0"), ("replaced", STUCK), ("split", split.as_str()), ("found", "[0]"), ("a", "1")]
        .map(|(name, value)| (name.to_string(), value.to_string())));
}

#[test]
fn a_match_that_begins_before_the_end_of_the_last_one_does_not_end_the_run() {
    /// Finds two units from each place, as an engine would that goes back over half of a character.
    struct Back;
    impl PatternEngine for Back {
        fn compile(&mut self, _: &Text, _: &Text, _: &Budget) -> Result<Box<dyn Pattern + Send>, StageError> { Ok(Box::new(Back)) }
    }
    impl Pattern for Back {
        fn exec_units(&self, input: &[u16], last_index: usize, _: &Budget) -> Result<Option<PatternMatch>, StageError> {
            let start = last_index.saturating_sub(1);
            Ok((last_index + 1 < input.len()).then(|| PatternMatch { groups: vec![Some(start..last_index + 1)] }))
        }
        fn group_names(&self) -> &[(Text, usize)] { &[] }
    }
    let budget = budget();
    let effects = [r#"{"type":"v2ReplaceString","sourceType":"value","source":"abcd","regexType":"value","regex":"x","flagsType":"value","flags":"g",
        "resultType":"value","result":"$&","replacementType":"value","replacement":"-","outputVar":"replaced","indent":0}"#,
        r#"{"type":"v2SplitString","sourceType":"value","source":"abcd","delimiterType":"regex","delimiter":"x","outputVar":"split","indent":0}"#].join(",");
    let database = case_database(&format!(r#"{{"character":{{"lowLevelAccess":true,"triggerscript":[{{"comment":"t","type":"start","conditions":[],"effect":[{effects}]}}]}}}}"#), &budget);
    let record = character(&database, &budget);
    let input = TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
    let tape = SharedTape::new(Vec::new());
    let mut run = TriggerRun::new(input, processor(&database, tape.clone(), &budget), Counter::new(TokenizerId::Plugin, ChatAccounting::default()), Back, tape, CountingIds(0));
    let Step::Done(output) = run.run(request(TriggerMode::Start, None, None, &budget), &budget).unwrap() else { panic!("the run asks for nothing") };
    let writes: Vec<(String, String)> = output.effects.iter().filter_map(|effect| match effect {
        Effect::ChatVariable { name, value: Value::Text(value) } => Some((string(name), string(value))),
        _ => None,
    }).collect();
    assert_eq!(writes, [("replaced", "aabbcd"), ("split", r#"["","","","d"]"#)].map(|(name, value)| (name.to_string(), value.to_string())));
}

#[test]
fn a_failed_run_keeps_its_variable_and_note_writes_without_its_message_edits() {
    let invalid = r#"{"type":"v2ExtractRegex","valueType":"value","value":"x","regexType":"value","regex":"(","flagsType":"value","flags":"",
        "resultType":"value","result":"$1","outputVar":"out","indent":0}"#;
    let failed = start(&format!("{SET_A},{IMPERSONATE},{SET_NOTE},{invalid}"), "{}");
    assert!(matches!(failed.result, Err(StageError::Invalid(_))));
    assert_eq!(kinds(&failed), ["variable", "field"]);
}

#[test]
fn a_regex_test_cannot_turn_a_failed_history_read_into_a_negative_match() {
    use risunest_ir::history::{HistorySource, Projection};
    #[derive(Debug)]
    struct MissingPage;
    impl HistorySource for MissingPage {
        fn len(&self) -> usize { 1 }
        fn read(&self, _: usize, _: Projection, _: &Budget) -> Result<Value, StageError> {
            Err(StageError::Invalid("history-gap".into()))
        }
    }

    let budget = budget();
    let test = r#"{"type":"v2RegexTest","valueType":"value","value":"{{previous_chat_log::0}}",
        "regexType":"value","regex":"match","flagsType":"value","flags":"","outputVar":"tested","indent":0}"#;
    let script = trigger("start", "t", &[SET_A, test, IMPERSONATE].join(","));
    let database = case_database(&character_triggers(&[script]), &budget);
    let card = character(&database, &budget);
    let input = TriggerInput::from_card_records(&database, card, conversation(card, &budget), &budget).unwrap();
    let mut run = runner(&database, input, &SharedTape::new(Vec::new()), &budget);
    run.apply(&Effect::ObservedHistory { source: std::sync::Arc::new(MissingPage) }, &budget).unwrap();
    let driven = drive(&mut run, request(TriggerMode::Start, None, None, &budget), &budget);
    assert_eq!(driven.result.as_ref().err(), Some(&StageError::History("history-gap".into())));
    assert_eq!(writes(&driven), pairs(&[("a", "1")]));
}

#[test]
fn manual_history_reads_only_needed_fields_and_reports_an_oversized_requested_body() {
    let records = budget();
    let rows = parse_json(&format!(r#"[
        {{"role":"user","data":"first"}},{{"role":"char","data":"{}","chatId":"drop"}},
        {{"role":"char","data":"also removed","chatId":"drop"}},{{"role":"char","data":"tail"}}
    ]"#, "x".repeat(8192)), &records).unwrap();
    let source = risunest_records::history::stored(rows, 0);
    let manual = |effects: &str| {
        let mut limits = *records.limits();
        limits.max_text_units = 4096;
        let budget = Budget::new(limits, std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))).unwrap();
        let database = case_database(&character_triggers(&[trigger("manual", "read", effects)]), &budget);
        let card = character(&database, &budget);
        let input = TriggerInput::from_records_on_history(&database, card, conversation(card, &budget), None, source.clone(), &budget).unwrap();
        let mut run = runner(&database, input, &SharedTape::new(Vec::new()), &budget);
        run.apply(&Effect::Message(MessageEdit::SetData { index: -1.0, data: Value::Text(Text::from_str("edited", &budget).unwrap()) }), &budget).unwrap();
        drive(&mut run, request(TriggerMode::Manual, Some("read"), None, &budget), &budget)
    };
    let read = r#"{"type":"v2GetMessageAtIndex","index":"1","indexType":"value","outputVar":"at","indent":0}"#;
    let driven = manual(&format!(r#"{{"type":"v2GetLastUserMessage","outputVar":"user","indent":0}},
        {{"type":"v2Command","valueType":"value","value":"/cut drop","indent":0}},{read},
        {{"type":"v2GetMessageAtIndex","index":"-1","indexType":"value","outputVar":"negative","indent":0}}"#));
    assert!(driven.result.is_ok(), "{:?}", driven.result.as_ref().err());
    assert_eq!(writes(&driven), pairs(&[("user", "first"), ("at", "edited"), ("negative", "null")]));
    assert_eq!(manual(read).result.unwrap_err(), StageError::Limit("text-units".into()));
}

#[test]
fn object_data_keeps_its_identity_after_a_trigger_assignment_and_cut() {
    let effects = r#"{"type":"v2GetMessageAtIndex","index":"0","indexType":"value","outputVar":"source","indent":0},
        {"type":"v2ModifyChat","index":"1","indexType":"value","value":"source","valueType":"var","indent":0},
        {"type":"v2CutChat","start":"1","startType":"value","end":"2","endType":"value","indent":0},
        {"type":"v2GetLastMessage","outputVar":"after","indent":0},
        {"type":"v2IfAdvanced","condition":"=","sourceType":"var","source":"source","targetType":"var","target":"after","indent":0},
        {"type":"v2SetVar","operator":"=","var":"same","valueType":"value","value":"yes","indent":1},
        {"type":"v2EndIndent","indent":1,"endOfLoop":false}"#;
    let driven = start_case(effects, r#"},"chat":{"message":[{"data":{"key":1}},{"data":"last"}]"#);
    assert!(driven.result.is_ok(), "{:?}", driven.result.as_ref().err());
    assert_eq!(written(&driven, "same"), r#""yes""#);
}

#[test]
fn changes_applied_before_the_run_are_the_conversation_it_reads() {
    // TS's trigger reads the conversation as earlier stages left it (`getVar` through the session,
    // `src/ts/process/triggers.ts:1339-1345`; the messages and note of the chat it is given). The oracle's `earlier`
    // cases compare applied variable writes with TS; these are the message and note changes.
    let budget = budget();
    let reads = r#"{"type":"v2GetLastMessage","outputVar":"last","indent":0},{"type":"v2GetMessageCount","outputVar":"count","indent":0},
        {"type":"v2GetMessageAtIndex","index":"0","indexType":"value","outputVar":"first","indent":0},
        {"type":"v2GetAuthorNote","outputVar":"note","indent":0},{"type":"v2SetVar","operator":"=","var":"seen","valueType":"var","value":"gate","indent":0},
        {"type":"v2SetVar","operator":"=","var":"cbs","valueType":"value","value":"{{lastmessage}}","indent":0}"#;
    let database = case_database(&format!(r#"{{"character":{{"triggerscript":[{{"comment":"t","type":"start","conditions":[],"effect":[{reads}]}}]}}}}"#), &budget);
    let character = character(&database, &budget);
    let input = TriggerInput::from_records(&database, character, conversation(character, &budget), &budget).unwrap();
    let tape = SharedTape::new(Vec::new());
    let mut run = runner(&database, input, &tape, &budget);
    let text = |value: &str| Text::from_str(value, &budget).unwrap();
    for effect in [
        Effect::Message(MessageEdit::Cut { start: 1.0, end: None }),
        Effect::Message(MessageEdit::SetData { index: -3.0, data: Value::Text(text("edited")) }),
        Effect::Message(MessageEdit::Append { role: MessageRole::User, data: Value::Text(text("appended")), chat_id: text("earlier-id") }),
        Effect::ChatField { field: text("note"), value: Value::Text(text("earlier note")) },
        Effect::ChatVariable { name: text("gate"), value: Value::Text(text("open")) },
    ] { run.apply(&effect, &budget).unwrap(); }
    let driven = drive(&mut run, request(TriggerMode::Start, None, None, &budget), &budget);
    assert!(driven.result.is_ok(), "{:?}", driven.result.as_ref().err());
    let writes: Vec<(String, String)> = driven.effects.iter().filter_map(|effect| match effect {
        Effect::ChatVariable { name, value: Value::Text(value) } => Some((string(name), string(value))),
        _ => None,
    }).collect();
    // CBS reads them through the processor.
    let expected = [("last", "appended"), ("count", "4"), ("first", "edited"), ("note", "earlier note"), ("seen", "open"), ("cbs", "appended")];
    assert_eq!(writes, expected.map(|(name, value)| (name.to_string(), value.to_string())));
    // Only before the run.
    let late = Effect::ChatVariable { name: text("late"), value: Value::Text(text("1")) };
    assert_eq!(run.apply(&late, &budget).unwrap_err(), StageError::Invalid(Cow::Borrowed("trigger-apply")));

    // The Lua edits (`setFullChatMain`, `removeChat`, `insertChat`, `setChatRole`) are the oracle's `earlierEdits` cases.
    // No stage stores these chat fields, so they decline instead of standing for the conversation's.
    let mut input = TriggerInput::from_records(&database, character, conversation(character, &budget), &budget).unwrap();
    for field in ["scriptstate", "message", "fmIndex"] {
        let replaced = Effect::ChatField { field: text(field), value: Value::Null };
        assert_eq!(input.apply(&replaced, &budget).unwrap_err(), StageError::Unsupported(Cow::Borrowed("trigger-applied-effect")));
    }
}

#[test]
fn case_mapping_uses_rusts_root_tables() {
    let compare = |source: &str, target: &str| run_effects(&format!(
        r#"{{"type":"v2IfAdvanced","condition":"≒","sourceType":"value","source":"{source}","targetType":"value","target":"{target}","indent":0}},
        {SET_A},{{"type":"v2EndIndent","indent":1,"endOfLoop":false}}"#), "{}", false, TriggerMode::Start, None);
    for (source, target) in [("I a", "ia"), ("Àb", "à B"), ("1", "1.00001")] {
        let driven = compare(source, target);
        assert!(driven.result.is_ok(), "{source}: {:?}", driven.result.as_ref().err());
        assert_eq!(kinds(&driven), ["variable"], "{source}");
    }
    let mapped = |kind: &str, source: &str, output: &str| {
        format!(r#"{{"type":"{kind}","source":"{source}","sourceType":"value","outputVar":"{output}","indent":0}}"#)
    };
    let effects = [mapped("v2ToUpperCase", "àb", "upper"), mapped("v2ToLowerCase", "x\u{a7ce}", "lower"),
        mapped("v2ToLowerCase", "ÀBÇ ΟΔΟΣ", "sigma"), mapped("v2ToUpperCase", "straße", "sharp")].join(",");
    let driven = run_effects(&effects, "{}", false, TriggerMode::Start, None);
    assert!(driven.result.is_ok(), "{:?}", driven.result.as_ref().err());
    // U+A7CE lowers in the Unicode 17 tables and not in the Unicode 16 ones, and a final sigma takes its final form.
    assert_eq!(writes(&driven), pairs(&[("upper", "ÀB"), ("lower", "x\u{a7cf}"), ("sigma", "àbç οδο\u{3c2}"), ("sharp", "STRASSE")]));
}

#[test]
fn unbounded_low_level_recursion_stops_at_the_depth_limit() {
    // With `lowLevelAccess` TS has no recursion bound; the stage stops at `Limits::max_depth`.
    let again = r#"{"type":"v2SetVar","operator":"+=","var":"count","valueType":"value","value":"1","indent":0},
        {"type":"v2RunTrigger","target":"again","indent":0}"#;
    let failed = run_effects(again, "{}", true, TriggerMode::Manual, Some("again"));
    assert_eq!(failed.result.as_ref().unwrap_err(), &StageError::Limit(Cow::Borrowed("depth")));
    assert_eq!(written(&failed, "count"), r#""65""#, "one write per invocation up to the limit");
}

#[test]
fn appended_message_ids_are_version_4_uuids_from_three_draws() {
    let budget = budget();
    let mut ids = RandomIds(Tape::new(vec![0.0, 0.5, 0.999_999_999, 0.25, 0.75, 0.125]));
    let first = string(&ids.next_id(&budget).unwrap());
    let second = string(&ids.next_id(&budget).unwrap());
    for id in [&first, &second] {
        let parts: Vec<&str> = id.split('-').collect();
        assert_eq!(parts.iter().map(|part| part.len()).collect::<Vec<_>>(), [8, 4, 4, 4, 12], "{id}");
        assert!(id.chars().all(|character| character == '-' || character.is_ascii_hexdigit() && !character.is_ascii_uppercase()), "{id}");
        assert!(parts[2].starts_with('4') && "89ab".contains(&parts[3][..1]), "{id}");
    }
    assert_ne!(first, second);
    assert_eq!(ids.0.consumed(), 6);
}

#[test]
fn captured_modules_select_the_module_triggers_instead_of_the_root_mirror() {
    // The stored root mirror names `mirror` and the effective preset `effective`; the owner captures the modules once with
    // the effective setting for every preparation stage, and the run takes that capture.
    let budget = budget();
    const CONCAT: &str = r#"{"type":"v2ConcatString","source1":"seq","source1Type":"var","source2":"ID","source2Type":"value","outputVar":"seq","indent":0}"#;
    let module = |id: &str| r#"{"id":"ID","name":"ID","trigger":[{"comment":"","type":"start","conditions":[],"effect":[EFFECT]}]}"#
        .replace("EFFECT", CONCAT).replace("ID", id);
    let case = r#"{"root":{"modules":[MODULES],"moduleIntergration":"mirror"},
        "character":{"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[SET]}]}}"#
        .replace("MODULES", &format!("{},{}", module("mirror"), module("effective")))
        .replace("SET", r#"{"type":"v2SetVar","operator":"=","var":"seq","valueType":"value","value":"c","indent":0}"#);
    let database = case_database(&case, &budget);
    let record = character(&database, &budget);
    let chat = conversation(record, &budget);
    let seq = |input: TriggerInput| -> String {
        let tape = SharedTape::new(Vec::new());
        let mut run = runner(&database, input, &tape, &budget);
        let driven = drive(&mut run, request(TriggerMode::Start, None, None, &budget), &budget);
        assert!(driven.result.is_ok(), "{:?}", driven.result.as_ref().err());
        written(&driven, "seq")
    };
    let sources = ModuleSources::for_conversation(&database, record, chat, &budget).unwrap();
    let effective = Value::Text(Text::from_str("effective", &budget).unwrap());
    let captured = SelectedModules::capture(&sources, Some(&effective), &budget).unwrap();
    assert_eq!(seq(TriggerInput::from_records_with_modules(&database, record, chat, &captured, &budget).unwrap()), r#""ceffective""#);
    // An absent effective setting integrates nothing, never the mirror.
    let none = SelectedModules::capture(&sources, None, &budget).unwrap();
    assert_eq!(seq(TriggerInput::from_records_with_modules(&database, record, chat, &none, &budget).unwrap()), r#""c""#);
    // `from_records` reads the stored root as it stands.
    assert_eq!(seq(TriggerInput::from_records(&database, record, chat, &budget).unwrap()), r#""cmirror""#);
}

#[test]
fn token_counts_are_reachable_through_the_program_admission_compiles() {
    // An owner that counts approximately in admission counts exactly when the run can count, so a branch on a count
    // takes the same path in admission and in the owned run.
    let budget = budget();
    let tokenize = r#"{"type":"v2Tokenize","valueType":"value","value":"abcd","outputVar":"out","indent":0}"#;
    let trigger = |kind: &str, comment: &str, effects: &str| {
        format!(r#"{{"comment":"{comment}","type":"{kind}","conditions":[],"effect":[{effects}]}}"#)
    };
    let reaches = |triggers: String, mode: TriggerMode| -> Result<bool, StageError> {
        let database = case_database(&format!(r#"{{"character":{{"triggerscript":[{triggers}]}}}}"#), &budget);
        let record = character(&database, &budget);
        let input = TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
        let event = request(mode, None, None, &budget);
        let counts = reaches_counts(&input, &event, &budget);
        // A tokenizer this build does not run declines exactly the runs that count.
        let local = Dependencies { tokenizer: Some("tokenizer-local"), ..Dependencies::default() };
        if let Ok(counts) = counts { assert_eq!(admit(&input, &event, local, &budget).is_err(), counts, "{triggers}"); }
        counts
    };
    assert_eq!(reaches(String::new(), TriggerMode::Start), Ok(false));
    assert_eq!(reaches(trigger("start", "t", SET_A), TriggerMode::Start), Ok(false));
    assert_eq!(reaches(trigger("start", "t", &format!("{SET_A},{tokenize}")), TriggerMode::Start), Ok(true));
    // v1 and v2 system prompts are counted at the end of the invocation.
    assert_eq!(reaches(trigger("start", "t", r#"{"type":"systemprompt","location":"start","value":"x"}"#), TriggerMode::Start), Ok(true));
    let prompt = r#"{"type":"v2SystemPrompt","location":"promptend","valueType":"value","value":"x","indent":0}"#;
    assert_eq!(reaches(trigger("start", "t", prompt), TriggerMode::Start), Ok(true));
    // Through a called trigger, and not through one nothing calls or another event's.
    let sub = trigger("manual", "sub", tokenize);
    let call = r#"{"type":"v2RunTrigger","target":"sub","indent":0}"#;
    assert_eq!(reaches(format!("{},{sub}", trigger("start", "t", call)), TriggerMode::Start), Ok(true));
    assert_eq!(reaches(format!("{},{sub}", trigger("start", "t", SET_A)), TriggerMode::Start), Ok(false));
    assert_eq!(reaches(trigger("output", "o", tokenize), TriggerMode::Start), Ok(false));
    assert_eq!(reaches(trigger("output", "o", tokenize), TriggerMode::Output), Ok(true));
}

#[test]
fn a_command_text_only_the_run_can_read_needs_a_page() {
    let budget = budget();
    let check = |triggers: String, mode, page| {
        let database = case_database(&format!(r#"{{"character":{{"triggerscript":[{triggers}]}}}}"#), &budget);
        let record = character(&database, &budget);
        let input = TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
        admit(&input, &request(mode, None, None, &budget), Dependencies { page, ..Dependencies::default() }, &budget)
    };
    let via = |effect: &str| format!("{},{}", trigger("start", "t", r#"{"type":"v2RunTrigger","target":"sub","indent":0}"#), trigger("manual", "sub", effect));
    let command = |value: &str| format!(r#"{{"type":"v2Command","valueType":"value","value":"{value}","indent":0}}"#);
    let declined = Err(StageError::Unsupported(Cow::Borrowed("trigger-effect-v2Command")));
    assert_eq!(check(via(&command("/pass text | /setvar key=answer")), TriggerMode::Start, false), Ok(()));
    let variable = r#"{"type":"v2Command","valueType":"var","value":"script","indent":0}"#.to_owned();
    for effect in [variable, command("/{{getvar::cmd}} arg"), command("/pass {{getvar::script}}"), command("/pass <ChAr>"), command(r"/pass {#if 1\ntext#}")] {
        assert_eq!(check(via(&effect), TriggerMode::Start, false), declined, "{effect}");
        assert_eq!(check(via(&effect), TriggerMode::Start, true), Ok(()), "{effect}");
    }
    // A trigger a command can call is part of the run: the one a stored name gives, any trigger for a computed name.
    let called = |value: &str| format!("{},{}", trigger("start", "t", &command(value)), trigger("manual", "sub", &command("/echo shown")));
    for (value, reached) in [("/trigger sub", true), ("/pass sub | /trigger {{pipe}}", true), ("/trigger other", false), ("/pass sub", false)] {
        assert_eq!(check(called(value), TriggerMode::Start, false), if reached { declined.clone() } else { Ok(()) }, "{value}");
    }
}

#[test]
fn a_command_calls_the_trigger_a_computed_name_gives() {
    let budget = budget();
    let calls = [r"/trigger {{getvar::name}}", r"/{{getvar::command}} sub", r"/pass x | {{getvar::command}} sub", "{{getvar::line}}",
        "/pass {{getvar::text}}", r"/pass <user>{{getvar::text}}"];
    for value in calls {
        let database = case_database(&format!(r#"{{"character":{{"triggerscript":[{},{}]}},
            "chat":{{"scriptstate":{{"$name":"sub","$command":"trigger","$line":"/trigger sub","$text":"x | /trigger sub"}}}}}}"#,
            trigger("start", "t", &format!(r#"{{"type":"v2Command","valueType":"value","value":"{value}","indent":0}}"#)),
            trigger("manual", "sub", SET_A)), &budget);
        let record = character(&database, &budget);
        let input = TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
        let mut run = runner(&database, input, &SharedTape::new(Vec::new()), &budget);
        let driven = drive(&mut run, request(TriggerMode::Start, None, None, &budget), &budget);
        driven.result.unwrap();
        assert_eq!(driven.effects.iter().map(kind).collect::<Vec<_>>(), ["variable"], "{value}");
    }
}

#[test]
fn a_multisend_adds_its_messages_in_a_send_and_goes_to_the_owner_of_a_run_before_one() {
    let budget = budget();
    // A bar outside quotes ends a command, and the quotes stay in the text.
    let effects = r#"{"type":"v2Command","valueType":"value","value":"/pass a | /multisend \"{{pipe}}|||b\" | /setvar key=left [{{pipe}}]","indent":0},
        {"type":"command","value":"/getvar key=list | /multisend"}"#;
    for (mode, kind_name, manual) in [(TriggerMode::Start, "start", None), (TriggerMode::Manual, "start", Some("t")), (TriggerMode::Input, "input", None)] {
        let database = case_database(&format!(r#"{{"character":{{"triggerscript":[{}]}},"chat":{{"scriptstate":{{"$list":"clear|||c"}}}}}}"#,
            trigger(kind_name, "t", effects)), &budget);
        let record = character(&database, &budget);
        let input = TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
        let apart = mode != TriggerMode::Start;
        assert_eq!(reaches_sends(&input, &request(mode, manual, None, &budget), &budget).unwrap(), apart);
        let mut run = runner(&database, input, &SharedTape::new(Vec::new()), &budget);
        let driven = drive(&mut run, request(mode, manual, None, &budget), &budget);
        driven.result.unwrap();
        let sends: Vec<String> = run.take_sends().iter().map(string).collect();
        let kinds: Vec<_> = driven.effects.iter().map(kind).collect();
        let left = driven.effects.iter().find_map(|effect| match effect {
            Effect::ChatVariable { value: Value::Text(value), .. } => Some(string(value)),
            _ => None,
        });
        assert_eq!(left.as_deref(), Some("[]"));
        if apart {
            assert_eq!((sends, kinds), (vec!["\"a|||b\"".to_owned(), "clear|||c".to_owned()], vec!["variable"]));
        } else {
            assert_eq!((sends.len(), kinds.len()), (0, 5), "{kinds:?}");
        }
    }
}

#[test]
fn the_composer_help_commands_end_a_pipeline_without_a_dialog() {
    // TS shows the active lorebook or the help text there; a trigger has nobody who asked for it.
    for help in ["/test_lorebook", "/?"] {
        let driven = start(&format!(r#"{{"type":"v2Command","valueType":"value","value":"/setvar key=a 1 | {help} | /setvar key=b 2","indent":0}}"#), "{}");
        driven.result.unwrap();
        assert!(matches!(driven.effects.as_slice(), [Effect::ChatVariable { name, .. }] if string(name) == "a"), "{help}");
        assert!(driven.hosts.is_empty(), "{help}");
    }
}

#[test]
fn a_command_edits_the_messages_the_later_effects_read() {
    // TS writes a command's messages past the copy the trigger edits, so a later effect does not see them there.
    let edits = concat!(r#"{"type":"v2ModifyChat","index":"0","indexType":"value","value":"edited","valueType":"value","indent":0},"#,
        r#"{"type":"v2Command","valueType":"value","value":"/send sent | /comment noted","indent":0},"#,
        r#"{"type":"v2GetLastMessage","outputVar":"last","indent":0},"#,
        r#"{"type":"v2Command","valueType":"value","value":"/cut 1-9","indent":0},"#,
        r#"{"type":"v2GetMessageCount","outputVar":"count","indent":0}"#);
    let driven = start(edits, "{}");
    driven.result.unwrap();
    let variables: Vec<_> = driven.effects.iter().filter_map(|effect| match effect {
        Effect::ChatVariable { name, value: Value::Text(value) } => Some((string(name), string(value))),
        _ => None,
    }).collect();
    assert_eq!(variables, [("last".to_owned(), "sent<Comment>\nnoted\n</Comment>".to_owned()), ("count".to_owned(), "4".to_owned())]);
}

/// A run of a route contract case. With `off` the case's switches are off, as the route owner sets them; otherwise the
/// owner answers model requests and acts on both outcomes.
fn route_run(database: &Value, switches: &Value, off: bool, budget: &Budget) -> Run {
    let disabled = |key: &str| off && matches!(field(switches, key, budget), Some(Value::Bool(false)));
    let record = character(database, budget);
    let input = TriggerInput::from_records(database, record, conversation(record, budget), budget).unwrap();
    let tape = SharedTape::new(Vec::new());
    let mut run = TriggerRun::new(input, processor(database, tape.clone(), budget), Counter::new(TokenizerId::Plugin, ChatAccounting::default()),
        JsPatternEngine::default(), tape, CountingIds(0)).with_similarity(Box::new(ReversedSimilarity::default()));
    if !disabled("llm") { run = run.with_llm(); }
    if disabled("stopSending") { run = run.without_stop_sending(); }
    if disabled("sendAiPrompt") { run = run.without_send_ai_prompt(); }
    if !disabled("records") { run = run.with_records(); }
    run
}

#[test]
fn route_declines_come_before_any_host_request_or_effect() {
    // The route contract (`tests/fixtures/rust-core/triggers/route-declines.*.json`): TS runs every case, and an owner
    // that answers no model request or does not act on `stopSending` or `sendAIprompt` declines it before a token count,
    // a model request or an effect reaches the owner. The native Send route now acts on `stopSending`, so those cases
    // pin the decline the crate offers such an owner. Each case turns one switch off, and with the switch on it runs to
    // the end.
    let budget = budget();
    let file = parse_json(std::str::from_utf8(ROUTE_CASES).unwrap(), &budget).unwrap();
    let expected = parse_json(std::str::from_utf8(ROUTE_EXPECTED).unwrap(), &budget).unwrap();
    let digest: String = Sha256::digest(ROUTE_CASES).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(text_field(&expected, "fixtureSha256", &budget), Some(digest), "the expected file was recorded from other cases");
    assert!(!ROUTE_CASES.contains(&b'\r'));
    let base = field(&file, "base", &budget).unwrap();
    let cases = field(&file, "cases", &budget).and_then(Value::array).unwrap();
    let results = field(&expected, "cases", &budget).and_then(Value::array).unwrap();
    assert_eq!(cases.len(), results.len());
    let mut reply = |_: &HostRequest, _: &[Effect]| HostReply::Llm(Ok(ProviderOutput { texts: vec![Text::from_str("reply", &budget).unwrap()],
        shape: OutputShape::Text, thoughts: Vec::new(), tool_calls: Vec::new(), usage: None, finish: None }));
    let mut declined = std::collections::BTreeSet::new();
    for (case, recorded) in cases.iter().zip(results) {
        let id = text_field(case, "id", &budget).unwrap();
        assert_eq!(text_field(recorded, "id", &budget).as_deref(), Some(id.as_str()));
        let result = field(recorded, "result", &budget).unwrap();
        assert_eq!(text_field(result, "contract", &budget).as_deref(), Some("route"), "{id}");
        let decline = text_field(result, "decline", &budget);
        let phase = text_field(result, "phase", &budget);
        let mode = match text_field(case, "mode", &budget).as_deref() {
            Some("start") => TriggerMode::Start,
            Some("output") => TriggerMode::Output,
            other => panic!("{id}: mode {other:?}"),
        };
        let database = parse_json(&database_text(base, case, &budget), &budget).unwrap();
        let switches = field(case, "route", &budget).unwrap();
        for off in [true, false] {
            let mut run = route_run(&database, switches, off, &budget);
            let admission = run.admit(&request(mode, None, None, &budget), &budget);
            let driven = drive_with(&mut run, request(mode, None, None, &budget), &mut reply, &budget);
            let Some(name) = decline.as_deref().filter(|_| off) else {
                assert_eq!(admission, Ok(()), "{id}");
                assert!(driven.result.is_ok(), "{id} (switches off: {off}): {:?}", driven.result.as_ref().err());
                continue;
            };
            let unsupported = StageError::Unsupported(Cow::Owned(name.to_string()));
            match phase.as_deref() {
                Some("admission") => assert_eq!(admission.as_ref().err(), Some(&unsupported), "{id}"),
                Some("running") => assert_eq!(admission, Ok(()), "{id}"),
                other => panic!("{id}: phase {other:?}"),
            }
            assert_eq!(driven.result.as_ref().err(), Some(&unsupported), "{id}");
            assert!(driven.drained.is_empty() && driven.tokenizer.is_empty() && driven.hosts.is_empty(), "{id}: a host request before the decline");
            assert!(driven.effects.is_empty() && driven.after_error == 0 && driven.console.is_empty(), "{id}: effects before the decline");
            declined.insert(name.to_string());
        }
    }
    assert_eq!(declined.into_iter().collect::<Vec<_>>(),
        ["trigger-effect-runLLM", "trigger-effect-v2CreateLorebook", "trigger-effect-v2DeleteLorebookByIndex", "trigger-effect-v2ModifyLorebook",
            "trigger-effect-v2ModifyLorebookByIndex", "trigger-effect-v2RunLLM", "trigger-effect-v2SetCharacterDesc",
            "trigger-effect-v2SetLorebookActivation", "trigger-effect-v2SetLorebookAlwaysActive", "trigger-effect-v2SetPersonaDesc",
            "trigger-effect-v2SetReplaceGlobalNote", "trigger-send-ai-prompt", "trigger-stop-sending"]);
}

fn trigger(kind: &str, comment: &str, effects: &str) -> String {
    format!(r#"{{"comment":"{comment}","type":"{kind}","conditions":[],"effect":[{effects}]}}"#)
}

fn lua_effect(code: &str, indent: u32) -> String { format!(r#"{{"type":"triggerlua","code":"{code}","indent":{indent}}}"#) }

fn local(name: &str, value: &str, indent: u32) -> String {
    format!(r#"{{"type":"v2DeclareLocalVar","var":"{name}","valueType":"value","value":"{value}","indent":{indent}}}"#)
}

/// A run with Lua over the case's records.
fn lua_run(case: &str, budget: &Budget) -> Run {
    let database = case_database(case, budget);
    let record = character(&database, budget);
    let input = TriggerInput::from_records(&database, record, conversation(record, budget), budget).unwrap();
    runner(&database, input, &SharedTape::new(Vec::new()), budget).with_lua()
}

fn character_triggers(triggers: &[String]) -> String { format!(r#"{{"character":{{"triggerscript":[{}]}}}}"#, triggers.join(",")) }

fn lua_reply(effects: Vec<Effect>, stop_sending: bool) -> HostReply { HostReply::Lua(LuaReply { value: Value::Undefined, effects, stop_sending }) }

/// A `triggerlua` request, with the kinds of the effects its view lists and its locals.
#[derive(Debug, PartialEq)]
struct Call { trigger: usize, effect: usize, code: String, entry: String, low_level: bool, user_started: bool, mode: LuaMode, view: Vec<&'static str>,
    locals: Vec<(String, String)> }

fn lua_call(step: Result<Step<TriggerOutput>, StageError>) -> Call {
    match step {
        Ok(Step::NeedsHost(HostRequest::Lua { trigger: LuaTrigger::Effect { trigger, effect, call }, mode, payload: Value::Undefined, view })) => Call {
            trigger, effect, code: string(&call.code), entry: string(&call.entry), low_level: call.low_level,
            user_started: call.deadline == LuaDeadline::UserStarted, mode, view: view.effects.iter().map(kind).collect(),
            locals: view.locals.iter().map(|(name, value)| match value {
                Value::Text(value) => (string(name), string(value)),
                other => panic!("a trigger local is a string, not {other:?}"),
            }).collect(),
        },
        Ok(Step::NeedsHost(other)) => panic!("not a Lua request: {other:?}"),
        other => panic!("not a host request: {:?}", other.err()),
    }
}

fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> { pairs.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect() }

fn writes(driven: &Driven) -> Vec<(String, String)> {
    driven.effects.iter().filter_map(|effect| match effect {
        Effect::ChatVariable { name, value: Value::Text(value) } => Some((string(name), string(value))),
        _ => None,
    }).collect()
}

#[test]
fn a_lua_effect_asks_with_the_call_ts_makes_and_a_view_of_only_what_the_run_still_holds() {
    let budget = budget();
    let module = format!(r#"{{"root":{{"modules":[{{"id":"m1","name":"m1","description":"","lowLevelAccess":true,"trigger":[{}]}}],
        "enabledModules":["m1"]}},"character":{{"triggerscript":[{}]}}}}"#,
        trigger("start", "", &lua_effect("module", 0)), trigger("start", "t", &format!("{SET_A},{IMPERSONATE},{}", lua_effect("character", 0))));
    let mut run = lua_run(&module, &budget);
    let call = lua_call(run.run(request(TriggerMode::Start, None, None, &budget), &budget));
    assert_eq!(call, Call { trigger: 0, effect: 2, code: "character".into(), entry: "start".into(), low_level: false, user_started: false,
        mode: LuaMode::Trigger(TriggerMode::Start), view: vec!["message"], locals: Vec::new() });
    // The variable write leaves through `take_effects`, and the owner lists it ahead of the view itself.
    assert_eq!(run.take_effects().iter().map(kind).collect::<Vec<_>>(), ["variable"]);
    // The module's trigger follows the character's in the list, with the module's `lowLevelAccess`.
    let call = lua_call(run.resume(lua_reply(Vec::new(), false), &budget));
    assert_eq!(call, Call { trigger: 1, effect: 0, code: "module".into(), entry: "start".into(), low_level: true, user_started: false,
        mode: LuaMode::Trigger(TriggerMode::Start), view: vec!["message"], locals: Vec::new() });
    assert!(matches!(run.resume(lua_reply(Vec::new(), false), &budget), Ok(Step::Done(_))));
}

#[test]
fn lua_writes_go_through_the_trigger_set_var_and_its_stop_and_edits_reach_the_run() {
    let budget = budget();
    let text = |value: &str| Text::from_str(value, &budget).unwrap();
    let effects = [local("hp", "loc", 0), lua_effect("x", 0),
        r#"{"type":"v2SetVar","operator":"=","var":"out","valueType":"var","value":"hp","indent":0}"#.into(),
        r#"{"type":"v2GetMessageAtIndex","index":"1","indexType":"value","outputVar":"second","indent":0}"#.into()].join(",");
    let mut run = lua_run(&character_triggers(&[trigger("start", "t", &effects)]), &budget);
    let driven = drive_with(&mut run, request(TriggerMode::Start, None, None, &budget), &mut |_, _| lua_reply(vec![
        Effect::ChatVariable { name: text("hp"), value: Value::Text(text("lua")) },
        Effect::ChatVariable { name: text("name"), value: Value::Text(text("Lua")) },
        Effect::Message(MessageEdit::SetData { index: 1.0, data: Value::Text(text("edited")) }),
    ], true), &budget);
    let output = driven.result.as_ref().unwrap();
    assert!(output.stop_sending);
    // The local of that name takes Lua's `hp`, so the chat variable is not written.
    assert_eq!(writes(&driven), pairs(&[("name", "Lua"), ("out", "lua"), ("second", "edited")]));
    assert!(driven.effects.iter().any(|effect| matches!(effect, Effect::Message(MessageEdit::SetData { index, .. }) if *index == 1.0)));
}

#[test]
fn the_view_lists_each_visible_local_once_with_its_innermost_value() {
    let budget = budget();
    // `hp` declared at indent 1 before indent 0 holds it stays in both scopes, as `setLocalVar` leaves them.
    let effects = [local("only", "o", 0), local("hp", "inner", 1), local("hp", "outer", 0), lua_effect("inner", 1), lua_effect("outer", 0)];
    let mut run = lua_run(&character_triggers(&[trigger("start", "t", &effects.join(","))]), &budget);
    let call = lua_call(run.run(request(TriggerMode::Start, None, None, &budget), &budget));
    assert_eq!(call.locals, pairs(&[("hp", "inner"), ("only", "o")]));
    let call = lua_call(run.resume(lua_reply(Vec::new(), false), &budget));
    assert_eq!(call.locals, pairs(&[("hp", "outer"), ("only", "o")]));
}

#[test]
fn a_lua_init_failure_ends_the_run_as_a_thrown_trigger_while_a_handler_error_goes_on() {
    let budget = budget();
    let text = |value: &str| Text::from_str(value, &budget).unwrap();
    let set_b = r#"{"type":"v2SetVar","operator":"=","var":"b","valueType":"value","value":"2","indent":0}"#;
    let case = character_triggers(&[trigger("start", "t", &format!("{SET_A},{IMPERSONATE},{SET_NOTE},{},{set_b}", lua_effect("x", 0)))]);
    // `runScripted` throws when the code's top level fails: the run keeps its variable and note writes and drops its messages.
    let mut run = lua_run(&case, &budget);
    let failed = drive_with(&mut run, request(TriggerMode::Start, None, None, &budget), &mut |_, _| HostReply::Failed { message: text("init") }, &budget);
    assert_eq!(failed.result.as_ref().unwrap_err(), &StageError::Host(units("init")));
    assert_eq!(kinds(&failed), ["variable", "field"]);
    // An error inside the handler is caught: the reply carries the writes before it and the run goes on.
    let mut run = lua_run(&case, &budget);
    let caught = drive_with(&mut run, request(TriggerMode::Start, None, None, &budget), &mut |_, _| lua_reply(vec![
        Effect::ChatVariable { name: text("partial"), value: Value::Text(text("yes")) }], false), &budget);
    assert!(!caught.result.as_ref().unwrap().stop_sending);
    assert_eq!(writes(&caught), pairs(&[("a", "1"), ("partial", "yes"), ("b", "2")]));
}

#[test]
fn every_manual_run_calls_lua_with_its_manual_name_and_the_user_started_deadline() {
    let budget = budget();
    let go = trigger("manual", "go", &lua_effect("go", 0));
    let call = r#"{"type":"v2RunTrigger","target":"go","indent":0}"#;
    let summary = |call: Call| (call.trigger, call.effect, call.entry, call.user_started, call.mode);
    // Called from a start run, then at the top level, since a trigger whose first effect is Lua runs in every invocation.
    let mut run = lua_run(&character_triggers(&[trigger("start", "t", call), go.clone()]), &budget);
    assert_eq!(summary(lua_call(run.run(request(TriggerMode::Start, None, None, &budget), &budget))),
        (1, 0, "go".into(), true, LuaMode::Trigger(TriggerMode::Manual)));
    assert_eq!(summary(lua_call(run.resume(lua_reply(Vec::new(), false), &budget))),
        (1, 0, "start".into(), false, LuaMode::Trigger(TriggerMode::Start)));
    assert!(matches!(run.resume(lua_reply(Vec::new(), false), &budget), Ok(Step::Done(_))));
    // At the top level: a manual run by name and without one, and a start run given a name, which TS ignores for the mode.
    for (mode, name, entry, user_started) in [(TriggerMode::Manual, Some("go"), "go", true), (TriggerMode::Manual, None, "manual", true),
        (TriggerMode::Manual, Some(""), "", true), (TriggerMode::Start, Some("go"), "start", false)] {
        let mut run = lua_run(&character_triggers(std::slice::from_ref(&go)), &budget);
        let call = lua_call(run.run(request(mode, name, None, &budget), &budget));
        assert_eq!((call.entry.as_str(), call.user_started, call.mode), (entry, user_started, LuaMode::Trigger(mode)), "{name:?}");
    }
}

#[test]
fn a_lua_run_without_stop_sending_declines_before_any_request_or_effect() {
    let budget = budget();
    let declined = StageError::Unsupported(Cow::Borrowed("trigger-stop-sending"));
    let mut run = lua_run(&character_triggers(&[trigger("start", "t", &format!("{SET_A},{}", lua_effect("x", 0)))]), &budget).without_stop_sending();
    let start = request(TriggerMode::Start, None, None, &budget);
    assert_eq!(run.admit(&start, &budget).unwrap_err(), declined);
    let driven = drive(&mut run, start, &budget);
    assert_eq!(driven.result.unwrap_err(), declined);
    assert!(driven.effects.is_empty() && driven.hosts.is_empty() && driven.tokenizer.is_empty());
}

#[test]
fn a_lua_code_or_called_name_of_another_type_reads_as_text() {
    // The code and the mode `runScripted` gets read by the stored-value rule, a missing code as empty.
    let budget = budget();
    let lua = trigger("manual", "go", &lua_effect("x", 0));
    let numbered = trigger("start", "t", &format!(r#"{SET_A},{{"type":"v2RunTrigger","target":5,"indent":0}}"#));
    for (triggers, code, entry) in [
        (vec![trigger("start", "t", &format!(r#"{SET_A},{{"type":"triggerlua","indent":0}}"#))], "", "start"),
        (vec![trigger("start", "t", &format!(r#"{SET_A},{{"type":"triggerlua","code":7,"indent":0}}"#))], "7", "start"),
        (vec![trigger("start", "t", &format!(r#"{SET_A},{{"type":"triggerlua","code":["x"],"indent":0}}"#))], "", "start"),
        // A called run whose manual name is a number selects no trigger by name, so only the Lua trigger, which runs in
        // every mode, gets the number as text.
        (vec![numbered, lua], "x", "5"),
    ] {
        let mut run = lua_run(&character_triggers(&triggers), &budget);
        let start = request(TriggerMode::Start, None, None, &budget);
        assert_eq!(run.admit(&start, &budget), Ok(()));
        let call = lua_call(run.run(start, &budget));
        assert_eq!((call.code.as_str(), call.entry.as_str()), (code, entry));
    }
}

#[test]
fn a_cancelled_or_refused_lua_call_ends_the_run_after_its_commit() {
    let budget = budget();
    let text = |value: &str| Text::from_str(value, &budget).unwrap();
    let case = character_triggers(&[trigger("start", "t", &format!("{SET_A},{},{SET_NOTE}", lua_effect("x", 0)))]);
    let note = || Effect::ChatField { field: text("note"), value: Value::Text(text("n")) };
    for (reply, expected) in [
        (HostReply::Cancelled, StageError::Cancelled),
        // The call went out, so a refusal can no longer leave the run to TS.
        (HostReply::Unsupported(Cow::Borrowed("lua-engine")), StageError::Invalid(Cow::Borrowed("lua-engine"))),
        (lua_reply(vec![note()], false), StageError::Invalid(Cow::Borrowed("trigger-lua-effect"))),
    ] {
        let mut run = lua_run(&case, &budget);
        let mut reply = Some(reply);
        let driven = drive_with(&mut run, request(TriggerMode::Start, None, None, &budget), &mut |_, _| reply.take().unwrap(), &budget);
        assert_eq!(driven.result.as_ref().unwrap_err(), &expected);
        assert_eq!(kinds(&driven), ["variable"]);
    }
}

#[test]
fn lua_message_edits_change_the_conversation_the_run_reads() {
    let budget = budget();
    let text = |value: &str| Text::from_str(value, &budget).unwrap();
    let id = |n: u32| text(&format!("00000000-0000-4000-8000-{n:012}"));
    let reads = [r#"{"type":"v2GetMessageCount","outputVar":"count","indent":0}"#,
        r#"{"type":"v2GetMessageAtIndex","index":"0","indexType":"value","outputVar":"first","indent":0}"#,
        r#"{"type":"v2GetLastMessage","outputVar":"last","indent":0}"#].join(",");
    let mut run = lua_run(&character_triggers(&[trigger("start", "t", &format!("{},{reads}", lua_effect("x", 0)))]), &budget);
    // [hello world, Hi!, I am Fine, Great] -> the last edited by `at`, the first removed, one inserted at 1, a slice of
    // [1, 3), then one appended: [inserted, I am Fine, appended].
    let driven = drive_with(&mut run, request(TriggerMode::Start, None, None, &budget), &mut |_, _| lua_reply(vec![
        Effect::Message(MessageEdit::SetData { index: -1.0, data: Value::Text(text("edited last")) }),
        Effect::Message(MessageEdit::Remove { index: 0.0 }),
        Effect::Message(MessageEdit::Insert { index: 1.0, role: MessageRole::Char, data: Value::Text(text("inserted")), chat_id: id(1) }),
        Effect::Message(MessageEdit::SetRole { index: 9.0, role: MessageRole::User }),
        Effect::Message(MessageEdit::Cut { start: 1.0, end: Some(3.0) }),
        Effect::Message(MessageEdit::Append { role: MessageRole::User, data: Value::Text(text("appended")), chat_id: id(2) }),
    ], false), &budget);
    assert!(driven.result.is_ok(), "{:?}", driven.result.as_ref().err());
    assert_eq!(writes(&driven), pairs(&[("count", "3"), ("first", "inserted"), ("last", "appended")]));
    assert_eq!(kinds(&driven).iter().filter(|kind| **kind == "message").count(), 6);
}

#[test]
fn record_writes_leave_as_whole_values_for_an_owner_that_stores_them_and_decline_in_admission_otherwise() {
    let budget = budget();
    let value = |kind: &str, fields: &str| format!(r#"{{"type":"{kind}",{fields},"indent":0}}"#);
    let writes = [
        value("v2ModifyLorebook", r#""targetType":"value","target":"k","valueType":"value","value":"w""#),
        value("v2SetLorebookActivation", r#""indexType":"value","index":"0","value":true"#),
        value("v2CreateLorebook", r#""nameType":"value","name":"N","keyType":"value","key":"nk","contentType":"value","content":"nc","insertOrderType":"value","insertOrder":"7""#),
        value("v2ModifyLorebookByIndex", r#""indexType":"value","index":"1","nameType":"value","name":"M","keyType":"value","key":"mk","contentType":"value","content":"mc","insertOrderType":"value","insertOrder":"x""#),
        value("v2SetLorebookAlwaysActive", r#""indexType":"value","index":"1","value":true"#),
        value("v2DeleteLorebookByIndex", r#""indexType":"value","index":"0""#),
        value("v2SetCharacterDesc", r#""valueType":"value","value":"d""#),
        value("v2SetReplaceGlobalNote", r#""valueType":"value","value":"n""#),
        value("v2SetPersonaDesc", r#""valueType":"value","value":"p""#),
    ];
    let case = |effects: &[String]| format!(r#"{{"character":{{"globalLore":[["k","v"]],"triggerscript":[{}]}},
        "root":{{"personas":[{{"name":"P0","personaPrompt":"old","id":"p0"}}],"selectedPersona":0}}}}"#,
        trigger("start", "t", &effects.join(",")));
    let database = case_database(&case(&writes[..]), &budget);
    let record = character(&database, &budget);
    let input = || TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
    let start = request(TriggerMode::Start, None, None, &budget);
    let (mut run, log) = logged_runner(&database, input(), &SharedTape::new(Vec::new()), &budget);
    let driven = drive(&mut run, request(TriggerMode::Start, None, None, &budget), &budget);
    assert!(driven.result.is_ok(), "{:?}", driven.result.as_ref().err());
    let json = |value: &Value| stringify(value, &budget).unwrap().map_or_else(|| "undefined".into(), |text| string(&text));
    let shown = |effects: &[Effect]| -> Vec<String> {
        effects.iter().map(|effect| match effect {
            Effect::CharacterValue { field, value } => format!("{} {}", string(field), json(value)),
            Effect::PersonaPrompt { value } => format!("persona {}", json(value)),
            other => format!("{other:?}"),
        }).collect()
    };
    let emitted = shown(&log.take());
    let created = r#"{"key":"nk","comment":"N","content":"nc","mode":"normal","insertorder":7,"alwaysActive":false,"secondkey":"","selective":false}"#;
    let modified = r#"{"key":"mk","comment":"M","content":"mc","mode":"normal","insertorder":7,"alwaysActive":false,"secondkey":"","selective":false}"#;
    let always = modified.replace(r#""alwaysActive":false"#, r#""alwaysActive":true"#);
    assert_eq!(emitted, [
        r#"globalLore [["k","w"]]"#.to_string(),
        r#"globalLore [["k","w",true]]"#.into(),
        format!(r#"globalLore [["k","w",true],{created}]"#),
        format!(r#"globalLore [["k","w",true],{modified}]"#),
        format!(r#"globalLore [["k","w",true],{always}]"#),
        format!("globalLore [{always}]"),
        r#"desc "d""#.into(),
        r#"replaceGlobalNote "n""#.into(),
        r#"persona "p""#.into(),
    ]);
    // The owner gets the last write of each record.
    assert_eq!(shown(&driven.effects), [format!("globalLore [{always}]"), r#"desc "d""#.into(), r#"replaceGlobalNote "n""#.into(), r#"persona "p""#.into()]);

    // The app's owner leaves the switch off: each write, a called trigger's included, declines before anything runs,
    // and the reads pass.
    let off = Dependencies::default();
    for write in &writes {
        let database = case_database(&case(std::slice::from_ref(write)), &budget);
        let record = character(&database, &budget);
        let input = TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
        let name = text_field(&parse_json(write, &budget).unwrap(), "type", &budget).unwrap();
        assert_eq!(admit(&input, &start, off, &budget), Err(StageError::Unsupported(Cow::Owned(format!("trigger-effect-{name}")))));
        assert_eq!(admit(&input, &start, Dependencies { records: true, ..off }, &budget), Ok(()), "{name}");
    }
    let reads = ["v2GetLorebook", "v2GetLorebookCount", "v2GetLorebookCountNew", "v2GetLorebookEntry", "v2GetLorebookIndexViaName",
        "v2GetAllLorebooks", "v2GetLorebookByName", "v2GetLorebookByIndex", "v2GetCharacterDesc", "v2GetPersonaDesc", "v2GetReplaceGlobalNote"]
        .map(|kind| value(kind, r#""outputVar":"o""#));
    let called = [value("v2RunTrigger", r#""target":"sub""#)];
    for (effects, expected) in [(&reads[..], Ok(())), (&called[..], Err(StageError::Unsupported(Cow::Borrowed("trigger-effect-v2SetCharacterDesc"))))] {
        let database = case_database(&format!(r#"{{"character":{{"triggerscript":[{},{}]}}}}"#, trigger("start", "t", &effects.join(",")),
            trigger("manual", "sub", &writes[6])), &budget);
        let record = character(&database, &budget);
        let input = TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
        assert_eq!(admit(&input, &start, off, &budget), expected);
    }
}

#[test]
fn page_calls_decline_in_admission_exactly_where_they_are_reachable() {
    // An owner that cannot show a dialog learns it from the stored triggers before the run starts, and
    // `reaches_page_calls` names exactly the runs that decline. A wait and a display refresh need no page.
    let budget = budget();
    let declined = |triggers: String, low_level: bool| -> Option<String> {
        let database = case_database(&format!(r#"{{"character":{{"lowLevelAccess":{low_level},"triggerscript":[{triggers}]}}}}"#), &budget);
        let record = character(&database, &budget);
        let input = TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
        let event = request(TriggerMode::Start, None, None, &budget);
        assert_eq!(admit(&input, &event, Dependencies { page: true, ..Dependencies::default() }, &budget), Ok(()), "{triggers}");
        let declined = admit(&input, &event, Dependencies::default(), &budget).err().map(|error| match error {
            StageError::Unsupported(name) => name.into_owned(),
            other => panic!("{triggers}: {other:?}"),
        });
        assert_eq!(reaches_page_calls(&input, &event, &budget), Ok(declined.is_some()), "{triggers}");
        declined
    };
    let effect = |kind: &str| format!(r#"{{"type":"{kind}","valueType":"value","value":"a|b","displayType":"value","display":"d","outputVar":"o","indent":0}}"#);
    let start = |effects: &str| trigger("start", "t", effects);
    for kind in ["v2ShowAlert", "v2GetAlertInput", "v2GetAlertSelect"] {
        assert_eq!(declined(start(&effect(kind)), false), Some(format!("trigger-effect-{kind}")));
    }
    for (kind, notice) in [("command", "echo"), ("v2Command", "popup")] {
        let script = format!(r#"{{"type":"{kind}","valueType":"value","value":"/pass x | /{notice}","indent":0}}"#);
        assert_eq!(declined(start(&script), false), Some(format!("trigger-effect-{kind}")), "{notice} needs a page");
    }
    for kind in ["v2Wait", "v2UpdateGUI", "v2UpdateChatAt"] { assert_eq!(declined(start(&effect(kind)), false), None, "{kind}"); }
    let show = |alert: &str| format!(r#"{{"type":"showAlert","alertType":"{alert}","value":"v","inputVar":"o","indent":0}}"#);
    for alert in ["normal", "error", "input", "select"] {
        assert_eq!(declined(start(&show(alert)), true).as_deref(), Some("trigger-effect-showAlert"), "{alert}");
        assert_eq!(declined(start(&show(alert)), false), None, "without low-level access `showAlert` is a `break`");
    }
    assert_eq!(declined(start(&show("Normal")), true), None, "an alert type TS has no case for shows nothing");
    // Through a called trigger, and not through another event's.
    let call = r#"{"type":"v2RunTrigger","target":"sub","indent":0}"#;
    assert_eq!(declined(format!("{},{}", start(call), trigger("manual", "sub", &effect("v2ShowAlert"))), false).as_deref(),
        Some("trigger-effect-v2ShowAlert"));
    assert_eq!(declined(trigger("output", "o", &effect("v2ShowAlert")), false), None);
}

#[test]
fn a_dialog_commits_the_run_and_a_wait_does_not() {
    let budget = budget();
    let wait = r#"{"type":"v2Wait","valueType":"value","value":"0","indent":0}"#;
    let notice = r#"{"type":"v2ShowAlert","valueType":"value","value":"hi","indent":0}"#;
    let run = |effects: String| {
        let database = case_database(&format!(r#"{{"character":{{"triggerscript":[{}]}},"chat":{{}}}}"#,
            trigger("start", "t", &effects)), &budget);
        let record = character(&database, &budget);
        let input = TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
        let mut run = runner(&database, input, &SharedTape::new(Vec::new()), &budget);
        drive_with(&mut run, request(TriggerMode::Start, None, None, &budget), &mut |_, _| HostReply::Value(Value::Undefined), &budget)
    };
    // A decline the run reaches after a wait still leaves the run to TS; after a shown notice it is a failure.
    let pattern = declined_pattern();
    assert_eq!(run(format!("{SET_A},{wait},{pattern}")).result.unwrap_err(), StageError::Unsupported(Cow::Borrowed(DECLINED)));
    assert_eq!(run(format!("{SET_A},{notice},{pattern}")).result.unwrap_err(), StageError::Invalid(Cow::Borrowed(DECLINED)));
}

#[test]
fn wait_delays_as_set_timeout_converts_its_milliseconds() {
    // `setTimeout` reads its delay as a WebIDL `long`, and a negative one as 0.
    let budget = budget();
    for (seconds, expected) in [("1.5", 1500), ("0.0015", 1), ("-1", 0), ("x", 0), ("Infinity", 0), ("2147483.647", 2_147_483_647),
        ("2147483.648", 0), ("4294968.296", 1000), ("4294967.2955", 0)] {
        let wait = format!(r#"{{"type":"v2Wait","valueType":"value","value":"{seconds}","indent":0}}"#);
        let database = case_database(&format!(r#"{{"character":{{"triggerscript":[{}]}}}}"#, trigger("start", "t", &wait)), &budget);
        let record = character(&database, &budget);
        let input = TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
        let mut run = runner(&database, input, &SharedTape::new(Vec::new()), &budget);
        let driven = drive_with(&mut run, request(TriggerMode::Start, None, None, &budget), &mut |_, _| HostReply::Value(Value::Undefined), &budget);
        assert!(driven.result.is_ok(), "{seconds}: {:?}", driven.result.as_ref().err());
        let [HostRequest::Wait { milliseconds }] = driven.hosts.as_slice() else { panic!("{seconds}: {:?}", driven.hosts) };
        assert_eq!(*milliseconds, expected, "{seconds}");
    }
}

#[test]
fn a_long_loop_lets_an_owner_that_asks_for_it_go_on_and_keeps_its_variables() {
    let effects = [
        r#"{"type":"v2SetVar","operator":"=","var":"own","valueType":"value","value":"mine","indent":0}"#,
        r#"{"type":"v2Loop","indent":0}"#,
        r#"{"type":"v2IfAdvanced","condition":"=","targetType":"var","target":"picked","sourceType":"value","source":"1","indent":1}"#,
        r#"{"type":"v2BreakLoop","indent":2}"#, r#"{"type":"v2EndIndent","indent":2}"#,
        r#"{"type":"v2SetVar","operator":"+=","var":"rounds","valueType":"value","value":"1","indent":1}"#,
        r#"{"type":"v2EndIndent","indent":1,"endOfLoop":true}"#,
        r#"{"type":"v2SetVar","operator":"=","var":"read","valueType":"value","value":"{{getvar::own}}","indent":0}"#,
    ].join(",");
    let budget = budget();
    let database = case_database(&format!(r#"{{"character":{{"triggerscript":[{}]}}}}"#, trigger("start", "t", &effects)), &budget);
    let record = character(&database, &budget);
    let input = TriggerInput::from_records(&database, record, conversation(record, &budget), &budget).unwrap();
    let variable = |name: &str, value: &str| Effect::ChatVariable { name: Text::from_str(name, &budget).unwrap(), value: Value::Text(Text::from_str(value, &budget).unwrap()) };
    let mut run = runner(&database, input, &SharedTape::new(Vec::new()), &budget).with_loop_pauses();
    let mut step = run.run(request(TriggerMode::Start, None, None, &budget), &budget).unwrap();
    for pause in 1..=3 {
        assert!(matches!(&step, Step::NeedsHost(HostRequest::Wait { milliseconds: 1 })), "pause {pause}");
        assert!(run.pauses_loop());
        // Another writer sets what the loop waits for during the third pause.
        if pause == 3 { run.observe(&variable("picked", "1"), &budget).unwrap(); }
        step = run.resume(HostReply::Value(Value::Undefined), &budget).unwrap();
    }
    let Step::Done(output) = step else { panic!("the loop goes on") };
    assert!(!run.pauses_loop());
    let last = |name: &str| output.effects.iter().find_map(|effect| match effect {
        Effect::ChatVariable { name: written, value: Value::Text(value) } if written.as_unicode() == Some(name) => Some(string(value)),
        _ => None,
    });
    assert_eq!((last("own"), last("rounds"), last("read")), (Some("mine".into()), Some("303".into()), Some("mine".into())));
}

#[test]
fn a_loop_that_writes_one_place_again_and_again_holds_its_last_write() {
    let long = "x".repeat(8000);
    let peak = |write: &str, rounds: usize| {
        let effects = [
            r#"{"type":"v2SetVar","operator":"=","var":"i","valueType":"value","value":"0","indent":0}"#.to_owned(),
            format!(r#"{{"type":"v2LoopNTimes","valueType":"value","value":"{rounds}","indent":0}}"#), write.to_owned(),
            r#"{"type":"v2SetVar","operator":"+=","var":"i","valueType":"value","value":"1","indent":1}"#.to_owned(),
            r#"{"type":"v2EndIndent","indent":1,"endOfLoop":true}"#.to_owned(),
        ].join(",");
        // Reading the records takes far more than the run holds, so they have a budget of their own.
        let (stored, budget) = (budget(), budget());
        let database = case_database(&format!(r#"{{"character":{{"desc":"","globalLore":[{{"key":"k","comment":"c","content":"{long}"}}],
            "triggerscript":[{}]}},"chat":{{"message":[{{"role":"user","data":"first"}}]}},
            "root":{{"personas":[{{"name":"P0","personaPrompt":"old","id":"p0"}}],"selectedPersona":0}}}}"#, trigger("start", "t", &effects)), &stored);
        let record = character(&database, &stored);
        let input = TriggerInput::from_records(&database, record, conversation(record, &stored), &budget).unwrap();
        let mut run = runner(&database, input, &SharedTape::new(Vec::new()), &budget);
        let driven = drive(&mut run, request(TriggerMode::Start, None, None, &budget), &budget);
        assert!(driven.result.is_ok(), "{write}: {:?}", driven.result.as_ref().err());
        assert_eq!(written(&driven, "i"), format!(r#""{rounds}""#), "{write}");
        assert_eq!(driven.effects.len(), 2, "{write}");
        budget.peak_bytes()
    };
    let value = format!(r#""value":"{{{{getvar::i}}}}{long}","valueType":"value""#);
    for write in [
        r#"{"type":"v2SetLorebookAlwaysActive","index":"0","indexType":"value","value":true,"indent":1}"#.to_owned(),
        format!(r#"{{"type":"v2SetVar","operator":"=","var":"state",{value},"indent":1}}"#),
        format!(r#"{{"type":"v2ModifyChat","index":"0","indexType":"value",{value},"indent":1}}"#),
        format!(r#"{{"type":"v2SetCharacterDesc",{value},"indent":1}}"#),
        format!(r#"{{"type":"v2SetReplaceGlobalNote",{value},"indent":1}}"#),
        format!(r#"{{"type":"v2SetPersonaDesc",{value},"indent":1}}"#),
        format!(r#"{{"type":"v2SetAuthorNote",{value},"indent":1}}"#),
    ] {
        let (once, twice) = (peak(&write, 20), peak(&write, 40));
        assert!(twice < once + long.len(), "{write}: {once} bytes for 20 rounds and {twice} for 40");
    }
}
