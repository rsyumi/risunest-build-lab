use super::*;
use crate::persistent_store::generation::preparation_tests::stored;
use crate::render_display_regex::tests::{cases, database, expected, on_stack};
use serde_json::{json, Value};

#[path = "render_display_listeners_tests.rs"]
mod listeners;
pub(crate) use listeners::DeliveredPage;

fn request(text: Value, mode: &str) -> RenderDisplayRequest {
    request_with_character(text, mode, Value::Null)
}

fn request_with_character(text: Value, mode: &str, character: Value) -> RenderDisplayRequest {
    let mut request = json!({
        "text": text, "mode": mode, "character": character, "hideAllImages": false, "firstSlot": 0, "imageReservation": false,
        "thoughtMode": "off", "cot": "Thoughts", "toolCalled": "Tool {{tool}}", "error": "Error",
        "quotes": { "customQuotes": false, "customQuotesData": null, "unformatQuotes": false, "blockquoteStyling": false },
        "js": { "caseUnicode": "unicode16", "segmenter": "unicode16" },
    });
    if text.is_null() { request.as_object_mut().unwrap().remove("text"); }
    serde_json::from_value(request).expect("request")
}

fn reply(value: Value) -> RenderDisplayReply {
    serde_json::from_value(value).expect("reply")
}

fn wire(response: &RenderDisplayResponse) -> Value {
    serde_json::to_value(response).expect("response")
}

#[test]
fn style_batch_returns_scoped_css_deferred_cbs_and_error_text_in_payload_order() {
    let sessions = RenderDisplaySessions::default();
    let payloads = [".box{color:red}", ".box{color:{{getvar::tone}}}", ".box{color:red}", ".broken{"]
        .map(|css| WireText::Text(css.bytes().map(|byte| format!("{byte:02x}")).collect()));
    let styles = serde_json::to_value(sessions.styles(&payloads, true)).unwrap();
    assert_eq!(styles[0], json!({"css": ".chattext .x-risu-box{color:red;}"}));
    assert_eq!(styles[1], json!({"decoded": ".box{color:{{getvar::tone}}}"}));
    assert!(styles[2]["fallback"].as_str().unwrap().starts_with("CSS ERROR: "));
    assert_eq!(serde_json::to_value(sessions.styles(&payloads[3..], false)).unwrap(), json!([{"fallback": ""}]));
}

/// The page sends the hex of the sheet, twice as long as the image in it.
#[test]
fn a_style_with_a_large_image_is_scoped() {
    let data = "xY/0+Zk".repeat((12 << 20) / 7);
    let payload = format!(".box{{background:url(data:image/png;base64,{data})}}").bytes().map(|byte| format!("{byte:02x}")).collect();
    let styles = serde_json::to_value(RenderDisplaySessions::default().styles(&[WireText::Text(payload)], true)).unwrap();
    assert!(styles[0]["css"] == json!(format!(".chattext .x-risu-box{{background:url(data:image/png;base64,{data});}}")));
}

fn stored_request(sessions: &RenderDisplaySessions, case: &Value, mut context: Value) -> RenderDisplayRequest {
    let index = &case["index"];
    let mut request = request_with_character(case["text"].clone(), "notrim", json!({
        "assetWidth": 100, "chatId": index, "chaId": "character",
        "characterImage": null, "userImage": null, "sourcesThrow": false,
    }));
    context["characterId"] = json!("character");
    context["conversationId"] = json!("conversation");
    context["presetId"] = json!("preset-a");
    context["totalMessages"] = json!(5);
    context["index"] = index.clone();
    request.context = Some(serde_json::from_value(context).unwrap());
    request.epoch = Some(sessions.epoch());
    request
}

fn display_host(expected: &Value) -> Value {
    let sample = expected["cases"].as_array().unwrap().iter().find(|row| row["result"]["kind"] == "bounded").unwrap();
    sample["result"]["host"].clone()
}

fn run_scripts(expected: &Value, case: &Value, live: bool) -> RenderDisplayReply {
    let mut host = display_host(expected);
    if let Some(time) = case.get("messageTime") { host["messageTime"] = time.clone(); }
    reply(json!({
        "kind": "runScripts", "live": live, "host": host,
        "previousId": case["previousTriggerId"], "scriptstate": case["scriptstate"],
        "scripts": {
            "regexExcluded": false, "displayRecovery": case["recovery"] == true, "pluginEditDisplay": case["plugins"].as_u64().unwrap_or(0),
        },
    }))
}

// Replay the page callbacks from the script oracle through the command, including the final Markdown handoff.
#[test]
fn stored_rows_render_the_recorded_live_recovery_and_transient_passes() {
    on_stack(|| {
        let sessions = RenderDisplaySessions::default();
        let (file, expected) = (cases(), expected());
        for id in ["live-trigger-order", "live-trigger-greeting", "live-recovery-all", "live-inject-cbs", "transient-inject"] {
            let case = file["cases"].as_array().unwrap().iter().find(|row| row["id"] == id).unwrap();
            let result = &expected["cases"].as_array().unwrap().iter().find(|row| row["id"] == id).unwrap()["result"];
            let live = result["kind"] == "complete";
            let mut db = database(&file, case);
            // The page exposes variable writes only. Seed the fixture's other Lua change before the pass.
            if let Some(edit) = case["lua"].get("setChat") {
                db["characters"][0]["chats"][0]["message"][edit[0].as_u64().unwrap() as usize]["data"] = edit[1].clone();
            }
            let (_dir, mut store, _) = stored(&db);
            let mut context = json!({});
            if let Some(transient) = case.get("transient") {
                context["chatId"] = transient["chatId"].clone();
                context["transient"] = transient.clone();
                context["transient"]["data"] = case["text"].clone();
            } else if let Some(index) = case["index"].as_u64() {
                context["chatId"] = file["base"]["messages"][index as usize]["chatId"].clone();
            }
            let start = wire(&sessions.start_stored(stored_request(&sessions, case, context), &mut store));
            assert_eq!(start["step"], json!({"kind":"scripts", "text":case["text"]}), "{id}: {start}");
            let session = start["session"].as_u64().unwrap() as u32;
            let mut response = wire(&sessions.resume(session, run_scripts(&expected, case, live)));
            let run = &result["runs"][0];
            if live {
                for call in run["calls"].as_array().unwrap() {
                    assert_eq!(response["step"], json!({"kind":"scriptStep", "value":{"kind":call["kind"], "text":call["data"]}}),
                        "{id}: {response}");
                    let mut value = json!({"kind":call["kind"], "text":call["reply"]});
                    if call["kind"] == "lua" {
                        value["variables"] = json!([case["lua"]["setVar"]]);
                    }
                    response = wire(&sessions.resume(session, reply(json!({"kind":"scriptReply","value":value}))));
                }
            }
            let text = if live { &run["data"] } else { &result["main"] };
            let output = &response["step"]["value"];
            assert_eq!(output["kind"], "done", "{id}: {response}");
            assert_eq!(output["text"], *text, "{id}");
            let edits = if id == "live-inject-cbs" { json!([{"index":4, "data":run["messages"][4]}]) } else { json!([]) };
            assert_eq!(output["edits"], edits, "{id}");
            let done = wire(&sessions.resume(session, reply(json!({"kind":"scripts","text":output["text"]}))));
            assert_eq!(done["step"]["html"], format!("<p>{}</p>\n", text.as_str().unwrap()), "{id}: {done}");
            assert_eq!(done["session"], Value::Null, "{id}");
        }
    });
}

#[test]
fn a_stale_prepared_message_is_declined_before_scripts() {
    on_stack(|| {
        let sessions = RenderDisplaySessions::default();
        let case = json!({"index":3, "text":"Show"});
        let (_dir, mut store, _) = stored(&database(&cases(), &case));
        let request = stored_request(&sessions, &case, json!({"chatId":"m1", "prepared":[1,3]}));
        assert_eq!(wire(&sessions.start_stored(request, &mut store)), json!({"declined":"message"}), "stale prepared row");
    });
}

#[test]
fn inline_pictures_cross_once_after_scripts_and_keep_the_source_until_the_last_host_step() {
    on_stack(|| {
        let image = format!("data:image/png;base64,{}", "A".repeat(8192));
        let run = |suffix: &str, dynamic: bool| {
            let sessions = RenderDisplaySessions::default();
            let out = format!("<img src=\"{image}\"> {{{{getvar::mood}}}}{suffix}");
            let case = json!({"index":2, "text":"Show",
                "character":{"customscript":[{"comment":"","type":"editdisplay","in":"Show","out":out}],"triggerscript":[]},
                "root":{"dynamicAssets":dynamic,"dynamicAssetsEditDisplay":dynamic}});
            let (_dir, store, _) = stored(&database(&cases(), &case));
            let context = json!({"chatId":"m2", "revision":store.revision().unwrap(), "nativeHistory":{"edits":[]}});
            let (_store, access) = crate::render_display_cbs::history::shared(store);
            let request = stored_request(&sessions, &case, context);
            let start = wire(&sessions.start_with(request, |context, budget| sessions.load(context, &access, budget)));
            assert_eq!(start["step"]["kind"], "scripts");
            let session = start["session"].as_u64().unwrap() as u32;
            let result = wire(&sessions.resume(session, reply(json!({
                "kind":"runScripts","live":true,"inlineImages":true,"host":display_host(&expected()),
                "scriptstate":{"$mood":"calm"},"scripts":{"regexExcluded":false,"displayRecovery":false,"pluginEditDisplay":0},
            }))));
            (sessions, session, result)
        };
        let (sessions, session, done) = run("", false);
        assert_eq!(done["response"]["step"]["kind"], "done");
        assert_eq!(done["response"]["session"], Value::Null);
        assert_eq!(done["script"]["kind"], "done");
        assert!(done["script"]["reads"].as_array().unwrap().iter().any(|key| key == "mood"));
        assert_eq!(done.to_string().matches(&image).count(), 1);
        assert!(done["response"]["step"]["html"].as_str().unwrap().contains(&format!("{image}\"> calm")));
        assert_eq!(wire(&sessions.resume(session, reply(json!({"kind":"scripts","text":"replay"}))))["declined"], "display-session");

        let (sessions, session, mixed) = run(" {{raw::banner}}", false);
        assert_eq!(mixed["response"]["step"]["kind"], "assetUrls");
        assert!(mixed["script"]["text"].as_str().unwrap().contains(&image));
        let done = wire(&sessions.resume(session, reply(json!({"kind":"assetUrls","urls":["risu://banner"]}))));
        assert!(done["step"]["html"].as_str().unwrap().contains("calm risu://banner"));

        let (sessions, session, page) = run("", true);
        assert_eq!(page["step"]["kind"], "scriptStep");
        assert_eq!(page["step"]["value"]["dynamicAssets"], true);
        assert!(page["step"]["value"]["text"].as_str().unwrap().contains(&image));
        sessions.cancel(session);
    });
}

#[test]
fn live_scripts_see_the_latest_variables_and_resolve_an_asset_added_by_a_plugin() {
    on_stack(|| {
        let sessions = RenderDisplaySessions::default();
        let case = json!({"index":2, "text":"Show", "plugins":1, "scriptstate":{"$mood":"recent"}});
        let (_dir, mut store, _) = stored(&database(&cases(), &case));
        let (session, plugin) = begin_stored_pass(&sessions, &case, json!({"chatId":"m2"}), true, &mut store);
        assert_eq!(plugin["step"]["value"], json!({"kind":"plugin", "text":"Show"}), "{plugin}");
        let callback = reply(json!({"kind":"scriptReply", "value":{
            "kind":"plugin", "text":"{{getvar::mood}} {{getvar::color}} {{raw::banner}}", "variables":[["color","pink"]],
        }}));
        let response = wire(&sessions.resume(session, callback));
        let output = &response["step"]["value"];
        assert_eq!(output["text"], "recent pink {{raw::banner}}", "post-lock variables: {response}");
        let assets = wire(&sessions.resume(session, reply(json!({"kind":"scripts","text":output["text"]}))));
        assert_eq!(assets["step"], json!({"kind":"assetUrls", "pass":1, "requests":[{"path":"asset-banner","image":true}]}));
        let done = wire(&sessions.resume(session, reply(json!({"kind":"assetUrls","urls":["risu://banner"]}))));
        assert_eq!(done["step"]["html"], "<p>recent pink risu://banner</p>\n");
    });
}

#[test]
fn a_prepared_row_uses_stored_assets_and_current_variables_through_the_style_batch() {
    on_stack(|| {
        let sessions = RenderDisplaySessions::default();
        // Each of the five passes over the text takes one wrapper off, so the style element reads its own CBS.
        let text = format!("{}<style>{}{}{}</style>",
            "{{raw::baner}} {{raw::alpha-asset}} {{chat_index}} {{getvar::mood}} {{previouscharchat}} ",
            "{{#pure}}".repeat(5), ".x{color:{{getvar::color}}}", "{{/pure}}".repeat(5));
        let file = cases();
        let case = json!({"index":3, "text":text, "root":{"legacyMediaFindings":true, "assetMaxDifference":0}, "messageTime":{
            "timestamp":file["base"]["messages"][3]["time"], "time":"15:54", "date":"15.01.2026",
        }});
        let (_dir, mut store, _) = stored(&database(&file, &case));
        let context = json!({
            "legacyMediaFindings":false, "assetMaxDifference":1,
            "chatId":"m3", "prepared":[1,3], "searches":["char:3:1"], "scriptstate":{"$mood":"unflushed"}, "revision":store.revision().unwrap(),
        });
        let start = wire(&sessions.start_stored(stored_request(&sessions, &case, context), &mut store));
        assert_eq!(start["step"], json!({"kind":"assetUrls", "pass":0, "requests":[
            {"path":"asset-banner","image":true}, {"path":"path-alpha","image":true},
        ]}), "{start}");
        let session = start["session"].as_u64().unwrap() as u32;
        let urls = reply(json!({"kind":"assetUrls", "urls":["risu://banner","risu://alpha"]}));
        let scripts = wire(&sessions.resume(session, urls));
        assert_eq!(scripts["step"]["kind"], "scripts", "{scripts}");
        let response = wire(&sessions.resume(session, run_scripts(&expected(), &case, false)));
        let output = &response["step"]["value"];
        assert_eq!(output["text"],
            "risu://banner risu://alpha 3 unflushed Hi, traveler. Code 42. <style>.x{color:{{getvar::color}}}</style>", "{response}");
        assert_eq!(output["reads"], json!(["mood"]), "captured mood dependency");
        let done = wire(&sessions.resume(session, reply(json!({"kind":"scripts","text":output["text"]}))));
        assert_eq!(done["session"], session, "{done}");
        let html = done["step"]["html"].as_str().unwrap();
        let payload = html.split_once("<risu-style>").unwrap().1.split_once("</risu-style>").unwrap().0;
        // A surviving authored element needs a row the message pass did not request.
        let history = WireText::Text(hex::encode(r#".box::after{content:"{{previouschatlog::2}} {{messagedate}} {{messagetime}}"}"#));
        let payloads = [WireText::Text(payload.into()), history, WireText::Text(payload.into())];
        let batch = sessions.session_styles_with(session, &payloads, true, |target, budget| {
            target.read(&mut store, Some(vec![1,2,3]), vec![], budget)
        });
        let styles = serde_json::to_value(batch).unwrap();
        assert_eq!(styles["styles"], json!([
            {"css":".chattext .x-risu-x{color:blue;}"},
            {"css":r#".chattext .x-risu-box::after{content:"How is the harbor? 15.01.2026 15:54";}"#},
            {"css":".chattext .x-risu-x{color:blue;}"},
        ]));
        assert!(styles["reads"].as_array().unwrap().contains(&json!("color")));
        assert!(sessions.session_styles(session, &payloads, true).is_none());
    });
}

#[test]
fn style_history_conflict_returns_the_surviving_cbs_for_the_original_projection() {
    on_stack(|| {
        let sessions = RenderDisplaySessions::default();
        let css = r#".box::after{content:"{{previouschatlog::2}}"}"#;
        let payload = hex::encode(css);
        let case = json!({"index":3, "text":format!("x <risu-style>{payload}</risu-style>")});
        let (_dir, mut store, _) = stored(&database(&cases(), &case));
        let revision = store.revision().unwrap();
        let request = stored_request(&sessions, &case, json!({"chatId":"m3", "prepared":[3], "revision":revision}));
        let start = wire(&sessions.start_stored(request, &mut store));
        let session = start["session"].as_u64().unwrap() as u32;
        let response = wire(&sessions.resume(session, run_scripts(&expected(), &case, false)));
        let done = wire(&sessions.resume(session, reply(json!({"kind":"scripts","text":response["step"]["value"]["text"]}))));
        assert_eq!(done["session"], session, "{done}");
        store.archive_character("character", revision, 10).unwrap();
        let batch = sessions.session_styles_with(session, &[WireText::Text(payload)], true, |target, budget| {
            target.read(&mut store, Some(vec![2,3]), vec![], budget)
        });
        assert_eq!(serde_json::to_value(batch).unwrap()["styles"], json!([{"decoded":css}]), "style revision conflict");
        assert_eq!(wire(&sessions.resume(session, math())), json!({"declined":"display-session"}));
    });
}

fn begin_stored_pass(sessions: &RenderDisplaySessions, case: &Value, context: Value, live: bool,
    store: &mut crate::persistent_store::PersistentStore) -> (u32, Value) {
    let start = wire(&sessions.start_stored(stored_request(sessions, case, context), store));
    assert_eq!(start["step"]["kind"], "scripts", "stored script handoff: {start}");
    let session = start["session"].as_u64().unwrap() as u32;
    (session, wire(&sessions.resume(session, run_scripts(&expected(), case, live))))
}

fn delivery_request(sessions: &RenderDisplaySessions, context: &Value, oracle: &Value) -> RenderDisplayPrepareRequest {
    serde_json::from_value(json!({
        "epoch":sessions.epoch(), "context":context, "host":display_host(oracle),
    })).unwrap()
}

// The owner test supplies a real stream and the sequence that the reader delivered.
pub(crate) fn prepare_delivery(store: &mut crate::persistent_store::PersistentStore, context: &Value) -> Value {
    let sessions = RenderDisplaySessions::default();
    let request = delivery_request(&sessions, context, &expected());
    wire(&sessions.prepare_with(request, |context, budget| context.read(store, budget)))
}

pub(crate) fn check_live_render(store: &mut crate::persistent_store::PersistentStore, context: &Value) {
    let sessions = RenderDisplaySessions::default();
    let oracle = expected();
    let request = |text| {
        let mut request = request_with_character(text, "notrim", json!({
            "assetWidth":100, "chatId":context["index"], "chaId":context["characterId"], "sourcesThrow":false,
        }));
        request.context = Some(serde_json::from_value(context.clone()).unwrap());
        request.epoch = Some(sessions.epoch());
        request
    };
    let continuing = context["live"]["replaceTail"] == true;
    let (source, translated) = if continuing { ("Start Hello", "Translated from Start Hello at 2") }
        else { ("Hello", "Translated from Hello at 3") };
    let case = if continuing { json!({"messageTime":{"timestamp":1768488840000_i64, "time":"15:54", "date":"15.01.2026"}}) }
        else { json!({}) };
    let css = r#".tail::after{content:"{{previouschatlog::1}}|{{lastmessage}}|{{lastmessageid}}|{{messagetime}}"}"#;
    let style = format!(" <risu-style>{}</risu-style>", hex::encode(css));
    let mut renders = vec![(None, source, ""), (Some("Translated"), translated, "")];
    if continuing { renders.push((Some("Translated"), translated, style.as_str())); }
    for (input, rendered, suffix) in renders {
        let raw = input.is_none();
        let input = format!("{}{suffix}", input.unwrap_or(source));
        let rendered = format!("{rendered}{suffix}");
        let text = if raw { Value::Null } else { json!(input) };
        let start = wire(&sessions.start_stored(request(text), store));
        assert_eq!(start["step"], json!({"kind":"scripts","text":input}), "delivered source: {start}");
        let id = start["session"].as_u64().unwrap() as u32;
        let response = wire(&sessions.resume(id, run_scripts(&oracle, &case, false)));
        let output = &response["step"]["value"];
        assert_eq!(output["text"], rendered, "raw transient in history: {response}");
        assert_eq!(output["edits"], json!([]));
        let scripts = if raw { json!({"kind":"scripts"}) } else { json!({"kind":"scripts","text":output["text"]}) };
        let done = wire(&sessions.resume(id, reply(scripts)));
        assert_eq!(done["step"]["html"], format!("<p>{rendered}</p>\n"), "{done}");
        if suffix.is_empty() {
            assert_eq!(done["session"], Value::Null, "{done}");
        } else {
            // A surviving style asks for the missing middle row after the translated render.
            assert_eq!(done["session"], id, "{done}");
            let html = done["step"]["html"].as_str().unwrap();
            let payload = html.split_once("<risu-style>").unwrap().1.split_once("</risu-style>").unwrap().0;
            let batch = sessions.session_styles_with(id, &[WireText::Text(payload.into())], true, |target, budget| {
                target.read(store, Some(vec![1,2]), vec![], budget)
            });
            assert_eq!(serde_json::to_value(batch).unwrap()["styles"], json!([
                {"css":r#".chattext .x-risu-tail::after{content:"Middle|Start Hello|2|15:54";}"#},
            ]));
        }
    }

    let queued = delivery_request(&sessions, context, &oracle);
    sessions.reset_renderer_session();
    assert_eq!(wire(&sessions.prepare_with(queued, |_, _| panic!("stale page read the store"))),
        json!({"declined":"display-session"}), "queued preparation after reload");
    let active = delivery_request(&sessions, context, &oracle);
    let stopped = sessions.prepare_with(active, |context, budget| {
        let result = context.read(store, budget);
        sessions.reset_renderer_session();
        result
    });
    assert_eq!(wire(&stopped), json!({"failed":"budget"}), "in-flight preparation after reload");
}

#[test]
fn sparse_transient_and_its_styles_read_only_their_windows_and_keep_the_reply() {
    on_stack(|| {
        let cap = 1 << 20;
        let sessions = RenderDisplaySessions::with_caps(cap, cap * 2);
        let css = r#".tail::after{content:"{{previouschatlog::2}}|{{lastmessage}}|{{chat_index}}"}"#;
        let payload = hex::encode(css);
        let case = json!({
            "index":5, "text":"Stream", "transient":{"role":"char", "chatId":"live", "data":"Stream"},
            "character":{"customscript":[{"type":"editdisplay", "comment":"", "ableFlag":false,
                "in":"Stream", "out":format!("{{{{chat_index}}}} {{{{previouscharchat}}}} <risu-style>{payload}</risu-style>")}]},
        });
        let mut db = database(&cases(), &case);
        // Reading all messages in either pass would exceed the session's JSON budget.
        db["characters"][0]["chats"][0]["message"][0]["data"] = json!("x".repeat(cap));
        let (_dir, mut store, _) = stored(&db);
        let context = json!({"chatId":"live", "transient":case["transient"], "revision":store.revision().unwrap(),
            "prepared":[3,5], "searches":["char:5:1"]});
        let (session, response) = begin_stored_pass(&sessions, &case, context, false, &mut store);
        let text = &response["step"]["value"]["text"];
        assert_eq!(*text, format!("5 Quiet today. Code 9. <risu-style>{payload}</risu-style>\n"), "{response}");
        let done = wire(&sessions.resume(session, reply(json!({"kind":"scripts","text":text}))));
        assert_eq!(done["session"], session, "{done}");
        let batch = sessions.session_styles_with(session, &[WireText::Text(payload)], true, |target, budget| {
            target.read(&mut store, Some(vec![2,3,5]), vec![], budget)
        });
        assert_eq!(serde_json::to_value(batch).unwrap()["styles"], json!([
            {"css":r#".chattext .x-risu-tail::after{content:"How is the harbor?|Stream|5";}"#},
        ]));
    });
}

#[test]
fn a_standalone_lua_listener_does_not_subscribe_to_all_variables() {
    on_stack(|| {
        let sessions = RenderDisplaySessions::default();
        let file = cases();
        let case = file["cases"].as_array().unwrap().iter().find(|row| row["id"] == "live-lua-trigger").unwrap();
        let (_dir, mut store, _) = stored(&database(&file, case));
        let (session, lua) = begin_stored_pass(&sessions, case, json!({"chatId":"m1"}), true, &mut store);
        assert_eq!(lua["step"]["value"]["kind"], "lua", "{lua}");
        let callback = reply(json!({"kind":"scriptReply", "value":{"kind":"lua", "text":case["text"]}}));
        let output = wire(&sessions.resume(session, callback));
        assert_eq!(output["step"]["value"]["untracked"], false, "standalone Lua dependencies");
        assert_eq!(output["step"]["value"]["text"], "Hi, x. Code 42.");
        sessions.cancel(session);
    });
}

#[test]
fn calculator_global_reads_invalidate_the_render_on_variable_changes() {
    on_stack(|| {
        let sessions = RenderDisplaySessions::default();
        let case = json!({"index":1, "text":"{{calc::@score+1}}", "root":{"globalChatVariables":{"score":"41"}}});
        let (_dir, mut store, _) = stored(&database(&cases(), &case));
        let (session, response) = begin_stored_pass(&sessions, &case, json!({"prepared":[1]}), false, &mut store);
        let output = &response["step"]["value"];
        assert_eq!(output["text"], "42", "{response}");
        assert_eq!(output["untracked"], true, "calculator global dependency");
        sessions.cancel(session);
        // Toggles without a value, defined by the preset, the character and a module in use.
        let case = json!({"index":1, "text":"{{getglobalvar::toggle_a}}{{getglobalvar::toggle_b}}{{getglobalvar::toggle_c}}{{getglobalvar::toggle_d}}",
            "root":{"enabledModules":["on"], "modules":[{"id":"on","name":"On","customModuleToggle":"c=C"}, {"id":"off","name":"Off","customModuleToggle":"d=D"}]},
            "preset":{"customPromptTemplateToggle":"a=A"}, "character":{"customModuleToggle":"b=B"}});
        let (_dir, mut store, _) = stored(&database(&cases(), &case));
        let (session, response) = begin_stored_pass(&sessions, &case, json!({"prepared":[1]}), false, &mut store);
        assert_eq!((&response["step"]["value"]["text"], &response["step"]["value"]["untracked"]), (&json!("000null"), &json!(true)), "{response}");
        sessions.cancel(session);
    });
}

#[test]
fn plugin_output_uses_the_local_row_time_and_live_styles_have_no_row_index() {
    on_stack(|| {
        let sessions = RenderDisplaySessions::default();
        let file = cases();
        let case = json!({"index":1, "text":"Time", "plugins":1, "messageTime":{
            "timestamp":file["base"]["messages"][1]["time"], "time":"15:34", "date":"15.01.2026",
        }});
        let (_dir, mut store, _) = stored(&database(&file, &case));
        let (session, plugin) = begin_stored_pass(&sessions, &case, json!({"chatId":"m1"}), true, &mut store);
        assert_eq!(plugin["step"]["value"]["kind"], "plugin", "{plugin}");
        let css = r#".stamp::after{content:"{{chat_index}}"}"#;
        let payload = hex::encode(css);
        let text = format!("{{{{messagetime}}}} {{{{messagedate}}}} <risu-style>{payload}</risu-style>");
        let callback = reply(json!({"kind":"scriptReply", "value":{"kind":"plugin", "text":text}}));
        let response = wire(&sessions.resume(session, callback));
        let output = &response["step"]["value"]["text"];
        assert_eq!(*output, format!("15:34 15.01.2026 <risu-style>{payload}</risu-style>"), "message time after plugin: {response}");
        let done = wire(&sessions.resume(session, reply(json!({"kind":"scripts","text":output}))));
        assert_eq!(done["session"], session, "{done}");
        let batch = sessions.session_styles(session, &[WireText::Text(payload)], true);
        assert_eq!(serde_json::to_value(batch).unwrap()["styles"], json!([
            {"css":r#".chattext .x-risu-stamp::after{content:"-1";}"#},
        ]));
    });
}

#[test]
fn a_page_script_reply_uses_current_page_assets_after_a_stored_first_pass() {
    on_stack(|| {
        let sessions = RenderDisplaySessions::default();
        let case = json!({"index":1, "text":"{{raw::banner}}"});
        let (_dir, mut store, _) = stored(&database(&cases(), &case));
        let request = stored_request(&sessions, &case, json!({"chatId":"m1"}));
        let start = wire(&sessions.start_stored(request, &mut store));
        assert_eq!(start["step"]["kind"], "assetUrls", "{start}");
        let session = start["session"].as_u64().unwrap() as u32;
        let scripts = wire(&sessions.resume(session, reply(json!({"kind":"assetUrls", "urls":["risu://old"]}))));
        assert_eq!(scripts["step"]["kind"], "scripts", "{scripts}");
        let page = reply(json!({"kind":"scripts", "text":"{{raw::banner}} <style>.x{color:red}</style>"}));
        let lookup = wire(&sessions.resume(session, page));
        assert_eq!(lookup["step"], json!({"kind":"assetLookups", "pass":1, "lookups":[{"tag":"raw","name":"banner"}]}),
            "page asset after stale scripts");
        let current = reply(json!({"kind":"assetLookups", "found":[{"srcPaths":["updated"], "ext":"png"}]}));
        let urls = wire(&sessions.resume(session, current));
        assert_eq!(urls["step"]["requests"][0]["path"], "updated", "{urls}");
        let done = wire(&sessions.resume(session, reply(json!({"kind":"assetUrls", "urls":["risu://new"]}))));
        assert!(done["step"]["html"].as_str().unwrap().contains("risu://new"));
        assert_eq!(done["session"], Value::Null);
    });
}

/// Starts a render that waits for its KaTeX answer and returns its session.
/// The page renders a text without CBS, styles and display scripts on its own. Every such text of the recorded
/// displays must look as it does over its conversation.
#[test]
fn a_text_that_nothing_changes_looks_the_same_without_its_conversation() {
    on_stack(|| {
        let recorded = [
            include_str!("../../tests/fixtures/rust-core/render/markdown.cases.json"),
            include_str!("../../tests/fixtures/rust-core/render/display.cases.json"),
            include_str!("../../tests/fixtures/rust-core/render/pipeline.cases.json"),
        ].map(|file| serde_json::from_str::<Value>(file).unwrap());
        let settings = |case: &Value| {
            let quotes = &case["settings"];
            json!({
                "customQuotes": quotes["customQuotes"] == true, "customQuotesData": quotes["customQuotesData"],
                "unformatQuotes": quotes["unformatQuotes"] == true, "blockquoteStyling": quotes["blockquoteStyling"] == true,
            })
        };
        let mut texts: Vec<(Value, Value)> = recorded.iter().flat_map(|file| file["cases"].as_array().unwrap())
            .filter(|case| !case["source"].is_null()).map(|case| (case["source"].clone(), settings(case))).collect();
        let other_line_ends: Vec<_> = texts.iter().filter_map(|(text, quotes)| {
            let text = text.as_str().filter(|text| text.contains('\n'))?;
            Some((json!(text.replace("\r\n", "\n").replace('\n', "\r\n")), quotes.clone()))
        }).collect();
        texts.extend(other_line_ends);
        texts.retain(|(text, _)| {
            let text = match text.as_str() {
                Some(text) => text.to_owned(),
                None => String::from_utf16_lossy(&serde_json::from_value::<Vec<u16>>(text["u"].clone()).unwrap()),
            }.to_lowercase();
            !["{{", "{#", "<user>", "<char>", "<bot>", "<style", "<risu-style"].iter().any(|syntax| text.contains(syntax))
        });

        let sessions = RenderDisplaySessions::default();
        let (file, expected) = (cases(), expected());
        let row = json!({ "text": "row", "index": 4, "character": { "customscript": [], "triggerscript": [] } });
        let (_directory, mut store, _) = stored(&database(&file, &row));
        let finished = |mut response: Value| {
            while let Some(session) = response["session"].as_u64() {
                let step = &response["step"];
                let list = |key: &str| step[key].as_array().unwrap().iter().map(|value| json!(format!("<b>{value}</b>"))).collect::<Vec<_>>();
                let answer = match step["kind"].as_str().unwrap() {
                    "scripts" => run_scripts(&expected, &row, true),
                    "scriptStep" => reply(json!({ "kind": "scripts", "text": step["value"]["text"] })),
                    "math" => reply(json!({ "kind": "math", "values": list("tex") })),
                    "highlights" => reply(json!({ "kind": "highlights", "values": list("blocks") })),
                    kind => panic!("{kind}"),
                };
                response = wire(&sessions.resume(session as u32, answer));
            }
            response
        };
        let mut compared = 0;
        for (text, quotes) in &texts {
            for thoughts in ["off", "recent", "collapsed"] {
                let ways = [true, false].map(|conversation| {
                    let mut request = stored_request(&sessions, &json!({ "text": text, "index": 4 }), json!({
                        "chatId": file["base"]["messages"][4]["chatId"],
                    }));
                    request.quotes = serde_json::from_value(quotes.clone()).unwrap();
                    request.thought_mode = serde_json::from_value(json!(thoughts)).unwrap();
                    if conversation { return finished(wire(&sessions.start_stored(request, &mut store))); }
                    (request.context, request.character) = (None, None);
                    finished(wire(&sessions.start(request)))
                });
                assert_eq!(ways[0], ways[1], "{thoughts}: {text}");
                compared += usize::from(ways[0]["step"]["kind"] == "done");
            }
        }
        assert!(compared > texts.len() * 2, "{compared} of {} texts", texts.len());
    });
}

fn waiting(sessions: &RenderDisplaySessions) -> u32 {
    let response = wire(&sessions.start(request(json!("$$x$$"), "normal")));
    assert_eq!(response["step"], json!({ "kind": "math", "tex": ["x"] }), "{response}");
    response["session"].as_u64().expect("session") as u32
}

fn math() -> RenderDisplayReply {
    reply(json!({ "kind": "math", "values": ["<math>x</math>"] }))
}

/// A render asks for one answer at a time in the wire form and ends its session with the HTML.
#[test]
fn a_session_takes_one_answer_per_step_and_ends_with_the_html() {
    let sessions = RenderDisplaySessions::default();
    let response = wire(&sessions.start(request(json!("$$x$$\n\n```js\nf()\n```"), "normal")));
    assert_eq!(response["step"], json!({ "kind": "math", "tex": ["x"] }), "{response}");
    let id = response["session"].as_u64().expect("session") as u32;
    let response = wire(&sessions.resume(id, math()));
    assert_eq!(response["session"], json!(id), "{response}");
    assert_eq!(response["step"]["kind"], "highlights", "{response}");
    assert_eq!(response["step"]["blocks"][0]["language"], "javascript", "{response}");
    let response = wire(&sessions.resume(id, reply(json!({ "kind": "highlights", "values": ["<b>f()</b>"] }))));
    assert_eq!(response["session"], Value::Null, "{response}");
    assert_eq!(response["step"]["kind"], "done", "{response}");
    let html = response["step"]["html"].as_str().expect("html");
    assert!(html.contains("<math>x</math>") && html.contains("<b>f()</b>"), "{html}");
    assert_eq!(response["step"]["trim"], true);
    assert_eq!(wire(&sessions.resume(id, math())), json!({ "declined": "display-session" }));
}

/// The camelCase character wire fields reach the render, including whether source tags must fall back to TS.
#[test]
fn character_wire_sources_throw_controls_the_source_decline() {
    let sessions = RenderDisplaySessions::default();
    for sources_throw in [false, true] {
        let request = request_with_character(json!("{{source::char}}"), "normal", json!({
            "assetWidth": 100, "chatId": 3, "chaId": "synthetic-character",
            "characterImage": null, "userImage": null, "sourcesThrow": sources_throw,
        }));
        let response = wire(&sessions.start(request));
        if sources_throw {
            assert_eq!(response, json!({ "declined": "asset-source" }));
        } else {
            assert_eq!(response["step"]["kind"], "scripts", "{response}");
            let id = response["session"].as_u64().expect("session") as u32;
            sessions.cancel(id);
        }
    }
}

/// A string with an isolated surrogate goes in and comes back as UTF-16 units; a well-formed one as a string.
#[test]
fn isolated_surrogates_travel_as_units() {
    let sessions = RenderDisplaySessions::default();
    let response = wire(&sessions.start(request(json!({ "u": [0x61, 0xd800] }), "pretranslate")));
    assert_eq!(response["session"], Value::Null, "{response}");
    assert_eq!(response["step"]["html"], json!({ "u": [0x61, 0xd800] }), "{response}");
    let response = wire(&sessions.start(request(json!({ "u": [0x61, 0xd83d, 0xde00] }), "pretranslate")));
    assert_eq!(response["step"]["html"], json!("a\u{1f600}"), "{response}");
}

/// A reply of another kind declines and leaves the request open for the right one.
#[test]
fn a_reply_of_another_kind_keeps_the_session() {
    let sessions = RenderDisplaySessions::default();
    let id = waiting(&sessions);
    assert_eq!(wire(&sessions.resume(id, reply(json!({ "kind": "scripts", "text": "x" })))), json!({ "declined": "display-reply" }));
    assert_eq!(wire(&sessions.resume(id, math()))["step"]["kind"], "done");
}

/// Past the cap the oldest session is dropped and the newest still answers.
#[test]
fn the_oldest_session_is_dropped_past_the_cap() {
    let sessions = RenderDisplaySessions::default();
    let ids: Vec<u32> = (0..=MAX_SESSIONS).map(|_| waiting(&sessions)).collect();
    assert_eq!(wire(&sessions.resume(ids[0], math())), json!({ "declined": "display-session" }));
    assert_eq!(wire(&sessions.resume(ids[1], math()))["step"]["kind"], "done");
    assert_eq!(wire(&sessions.resume(ids[MAX_SESSIONS], math()))["step"]["kind"], "done");
}

/// A cancel or a reload ends a waiting session, and a render that runs, a start included, does not keep its session
/// when it finishes.
#[test]
fn cancel_and_reload_end_sessions_even_while_they_run() {
    let sessions = RenderDisplaySessions::default();
    let mut queued = request(json!("$$x$$"), "normal");
    queued.epoch = Some(sessions.epoch());
    sessions.reset_renderer_session();
    assert_eq!(wire(&sessions.start(queued)), json!({ "declined": "display-session" }), "queued before reset");
    let mut current = request(json!("$$x$$"), "normal");
    current.epoch = Some(sessions.epoch());
    assert_eq!(wire(&sessions.start(current))["step"]["kind"], "math");

    let (cancelled, reloaded) = (waiting(&sessions), waiting(&sessions));
    sessions.cancel(cancelled);
    assert_eq!(wire(&sessions.resume(cancelled, math())), json!({ "declined": "display-session" }));
    sessions.reset_renderer_session();
    assert_eq!(wire(&sessions.resume(reloaded, math())), json!({ "declined": "display-session" }));

    let ends: [fn(&RenderDisplaySessions, u32); 2] = [RenderDisplaySessions::cancel, |sessions, _| sessions.reset_renderer_session()];
    for end in ends {
        let id = waiting(&sessions);
        let (run, entry) = sessions.take(id).expect("waiting");
        end(&sessions, id);
        // The resume that was running answers with another request, which no session waits for any more.
        assert_eq!(wire(&sessions.finish(run, entry, Ok(WireStep::Math { tex: Vec::new() }))), json!({ "failed": "budget" }));
        assert_eq!(wire(&sessions.resume(id, math())), json!({ "declined": "display-session" }));

        let (run, budget) = sessions.begin().expect("room");
        end(&sessions, run.id);
        assert_eq!(wire(&sessions.render_start(run, budget, request(json!("$$x$$"), "normal"), None)), json!({ "failed": "budget" }));
    }
}

/// A render that does not fit in the total beside the bytes the waiting sessions hold and a session's bytes for each
/// render that runs is declined, and fits again once another ends.
#[test]
fn renders_that_do_not_fit_together_are_declined() {
    let done = || request(json!("a"), "pretranslate");
    let sessions = RenderDisplaySessions::with_caps(1 << 20, 1 << 20);
    let id = waiting(&sessions);
    assert_eq!(wire(&sessions.start(done())), json!({ "declined": "display-memory" }));
    sessions.cancel(id);
    assert_eq!(wire(&sessions.start(done()))["step"]["kind"], "done");

    let sessions = RenderDisplaySessions::with_caps(1 << 20, (2 << 20) - 1);
    let id = waiting(&sessions);
    let (run, _budget) = sessions.begin().expect("room beside a waiting session");
    // A resume would make two renders run, so it ends its session.
    assert_eq!(wire(&sessions.resume(id, math())), json!({ "declined": "display-memory" }));
    assert_eq!(wire(&sessions.resume(id, math())), json!({ "declined": "display-session" }));
    assert_eq!(wire(&sessions.start(done())), json!({ "declined": "display-memory" }));
    drop(run);
    assert_eq!(wire(&sessions.start(done()))["step"]["kind"], "done");

    on_stack(|| {
        let sessions = RenderDisplaySessions::with_caps(4 << 20, 6 << 20);
        let case = json!({"index":1, "text":"Show", "plugins":1});
        let (_dir, mut store, _) = stored(&database(&cases(), &case));
        let (session, plugin) = begin_stored_pass(&sessions, &case, json!({}), true, &mut store);
        assert_eq!(plugin["step"]["value"]["kind"], "plugin", "{plugin}");
        let other = || sessions.start(request(json!("a"), "pretranslate"));
        assert_eq!(wire(&other()), json!({"declined":"display-memory"}), "reserve the callback");
        let callback = reply(json!({"kind":"scriptReply", "value":{"kind":"plugin", "text":"done"}}));
        let response = wire(&sessions.resume(session, callback));
        let done = wire(&sessions.resume(session, reply(json!({"kind":"scripts","text":response["step"]["value"]["text"]}))));
        assert_eq!(done["step"]["html"], "<p>done</p>\n");
        assert_eq!(wire(&other())["step"]["kind"], "done");
    });
}

/// A render past a session's bytes fails as `budget`.
#[test]
fn a_render_past_its_session_bytes_fails() {
    let text = json!("a".repeat(100_000));
    assert_eq!(wire(&RenderDisplaySessions::with_caps(64 << 10, 1 << 20).start(request(text.clone(), "pretranslate"))), json!({ "failed": "budget" }));
    assert_eq!(wire(&RenderDisplaySessions::default().start(request(text, "pretranslate")))["step"]["kind"], "done");
}

/// A render that panics no longer counts against the total.
#[test]
fn a_render_that_panics_gives_its_room_back() {
    let sessions = RenderDisplaySessions::with_caps(1 << 20, 1 << 20);
    let panicking = sessions.clone();
    let worker = std::thread::spawn(move || {
        let (_run, _budget) = panicking.begin().expect("room");
        panic!("the render panicked");
    });
    assert!(worker.join().is_err());
    assert_eq!(wire(&sessions.start(request(json!("a"), "pretranslate")))["step"]["kind"], "done");
}

/// Every page load handler resets the sessions, so a reload stops the renders of the page it replaces. The mock runtime
/// loads no page, so this reads the handlers of each platform's branch.
#[test]
fn every_page_load_handler_resets_the_sessions() {
    let source = include_str!("lib.rs");
    assert!(source.contains(".manage(render_display::RenderDisplaySessions::default())"));
    let marker = "try_state::<render_display::RenderDisplaySessions>() {";
    let handlers: Vec<&str> = source.split(".on_page_load(").skip(1).collect();
    assert!(!handlers.is_empty());
    assert_eq!(source.matches(marker).count(), handlers.len());
    for handler in handlers {
        let after = handler.find(marker).map(|at| handler[at + marker.len()..].trim_start());
        assert!(after.is_some_and(|after| after.starts_with("state.reset_renderer_session();")), "{handler}");
    }
}
