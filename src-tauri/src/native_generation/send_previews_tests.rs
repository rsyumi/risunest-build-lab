//! Previews of a prompt and of a request body.
use crate::native_generation::{
    aux_request::tests::numbers_as_f64, commands::{self, Preview}, host_port::HostCall,
    ollama_transport_tests::generation::loopback::{respond, serve, End},
    preview_tests::{case_records, embedding_answer, hook_host, hooked, listed_form, page_call_list, page_calls, records, setup, Harness},
};
use serde_json::{json, Value};

const CASES: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/native-generation/previews/calls.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/native-generation/previews/calls.expected.json");

fn body(id: &str, preview: Preview) -> Value {
    match preview {
        Preview::Body { body, .. } => serde_json::from_str(&body).unwrap(),
        other => panic!("{id}: {}", serde_json::to_value(other).unwrap()),
    }
}

/// What the page answers to one call, and the plugin calls TypeScript made for the same preview.
struct Page<'a> { id: &'a str, lists: &'a Value, tape: std::slice::Iter<'a, Value>, listed: Vec<&'a str> }

impl<'a> Page<'a> {
    fn answer(&mut self, call: &Value) -> Value {
        let id = self.id;
        if call["kind"] == "mcp" {
            let (entry, tools) = self.lists.as_object().unwrap().iter().find(|(entry, _)| call["entry"] == entry.as_str())
                .unwrap_or_else(|| panic!("{id}: {call}"));
            if call["action"] == "initialize" { return json!({"ok":true,"value":true}); }
            assert_eq!(call["action"], "list", "{id}: a preview runs no tool");
            self.listed.push(entry);
            return json!({"ok":true,"value":tools});
        }
        let event = self.tape.next().unwrap_or_else(|| panic!("{id}: unexpected {call}"));
        let mut output = event["output"].clone();
        let mut expected = match event["kind"].as_str().unwrap() {
            "before" => json!({"kind":"replacerBeforeRequest","mode":event["mode"],"messages":event["input"]}),
            "after" => json!({"kind":"replacerAfterRequest","mode":event["mode"],"text":event["input"]}),
            _ => {
                // The page changes the mode before it calls the plugin.
                let mut argument = event["input"].clone();
                assert_eq!(argument["mode"], "v3");
                argument["mode"] = json!("submodel");
                output = match output["chunks"].as_array() {
                    Some(chunks) => {
                        let mut units = vec![json!({"kind":"open"})];
                        units.extend(chunks.iter().map(|chunk| json!({"kind":"delta","value":chunk})));
                        units.push(json!({"kind":"end"}));
                        Value::Array(units)
                    }
                    None => json!({"kind":"success","value":output["content"]}),
                };
                // The page reads a stream only for a reader that says so.
                json!({"kind":"provider","name":"synthetic","argument":argument,"collectStream":true})
            }
        };
        if event["mode"] != "model" { expected["preparing"] = json!(true); }
        assert_eq!(numbers_as_f64(call), numbers_as_f64(&expected), "{id}");
        match output {
            Value::Array(units) if call["kind"] == "provider" => units.into_iter().map(|unit| json!({"ok":true,"value":unit})).collect(),
            output => json!({"ok":true,"value":output}),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn previews_match_typescript_for_tools_bans_reply_settings_and_start_trigger_models() {
    let corpus: Value = serde_json::from_slice(CASES).unwrap();
    let oracle: Value = serde_json::from_slice(EXPECTED).unwrap();
    let cases = oracle["cases"].as_array().unwrap();
    assert_eq!(cases.len(), corpus["cases"].as_array().unwrap().len());
    let first = &cases[0]["result"];
    for case in cases {
        let (id, result) = (case["id"].as_str().unwrap(), &case["result"]);
        let requests = result["requests"].as_array().unwrap();
        let server = serve(|_, _| requests.iter().map(|request| respond("200 OK", &[("content-type", "application/json")],
            vec![request["reply"].to_string().into_bytes()], End::Finish)).collect()).await;
        let (mut root, preset, character) = records(first, result);
        if !requests.is_empty() { root["ollamaURL"] = json!(server.origin); }
        let harness = setup(&root, &preset, &character);
        let before = harness.stored().await;
        let mut host = hook_host(false, false, false);
        host["plugins"] = result["plugins"].clone();
        host["pageCalls"] = json!(true);
        let empty = vec![];
        // The last event is the page's own afterRequest over the returned body.
        let tape = result["tape"].as_array().unwrap_or(&empty);
        let (body_input, tape) = match tape.split_last() { Some((last, tape)) => (Some(&last["input"]), tape), None => (None, tape.as_slice()) };
        let mut page = Page { id, lists: &result["lists"], tape: tape.iter(), listed: vec![] };
        for kind in ["prompt", "body"] {
            let calls = !tape.is_empty() || kind == "body" && result["lists"].is_object();
            let preview = if calls { hooked(&harness, kind, host.clone(), |call| Some(page.answer(call))).await }
                else { commands::preview(harness.handle(), harness.request(kind, Some(host.clone()))).await }.unwrap();
            match (kind, preview) {
                ("prompt", Preview::Prompt { prompt, .. }) => {
                    assert_eq!(prompt.get(), serde_json::to_string(&result["prompt"]).unwrap(), "{id}: prompt");
                    assert_eq!(server.requests().len(), requests.len() / 2, "{id}");
                }
                ("body", Preview::Body { body, .. }) => {
                    assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), result["body"], "{id}: body");
                    assert_eq!(body, serde_json::to_string(&result["body"]).unwrap(), "{id}: body text");
                    if let Some(input) = body_input { assert_eq!(body, input.as_str().unwrap(), "{id}: afterRequest input"); }
                }
                ("body", Preview::Failure { failure, .. }) => {
                    assert_eq!(result["returned"]["body"], false, "{id}: {:?} {:?} {:?}", failure.category, failure.field, failure.sdk_message);
                    assert_eq!(failure.sdk_message.as_deref(), result["alerts"][0]["msg"].as_str(), "{id}");
                }
                (_, other) => panic!("{id} {kind}: {}", serde_json::to_value(other).unwrap()),
            }
        }
        assert_eq!(page.tape.len(), 0, "{id}: plugin calls");
        let lists = result["lists"].as_object().map(|lists| lists.keys().map(String::as_str).collect::<Vec<_>>()).unwrap_or_default();
        assert_eq!(page.listed, lists, "{id}: every page client lists its tools once");
        let seen = server.requests();
        assert_eq!(seen.len(), requests.len(), "{id}: model requests");
        for (seen, request) in seen.iter().zip(requests) {
            assert_eq!(seen.path, request["url"].as_str().unwrap(), "{id}");
            assert_eq!(serde_json::from_slice::<Value>(&seen.body).unwrap(), request["body"], "{id}");
        }
        assert_eq!(harness.stored().await, before, "{id}: stored state");
    }
}

fn tool_case(entry: Value, root: Value) -> (Value, Value, Value) {
    let (mut settings, preset, character) = case_records("openai-compatible-reverse-proxy");
    settings["modules"] = json!([{"name":"Tools","description":"","id":"tools","lorebook":[],"mcp":{"url":entry}},
        {"name":"Dice","description":"","id":"dice","lorebook":[],"mcp":{"url":"internal:dice"}}]);
    settings["enabledModules"] = json!(["tools", "dice"]);
    settings.as_object_mut().unwrap().extend(root.as_object().unwrap().clone());
    (settings, preset, character)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_server_that_fails_after_a_start_trigger_model_never_repeats_the_request() {
    for starts in [true, false] { for asked in [false, true] { plugin_server_failure(starts, asked).await; } }
}

/// A server that does not start fails the preview. One that starts and lists nothing is left out. With the switch on, the model of
/// the start trigger has `asked` it before.
async fn plugin_server_failure(starts: bool, asked: bool) {
    let reply = json!({"model":"synthetic-model","message":{"role":"assistant","content":"Harbor"},"done":true}).to_string().into_bytes();
    let server = serve(|_, _| vec![respond("200 OK", &[("content-type", "application/json")], vec![reply], End::Finish)]).await;
    let (root, mut preset, mut character) = tool_case(json!("plugin:synthetic"),
        json!({"ollamaURL":server.origin,"ollamaModel":"synthetic-model","ollamaThinkingMode":"auto","subModel":"ollama-hosted",
            "risunestMcpScript":asked}));
    preset["subModel"] = json!("ollama-hosted");
    character["lowLevelAccess"] = json!(true);
    character["triggerscript"] = json!([{"type":"start","comment":"","conditions":[],"effect":[
        {"type":"v2RunLLM","model":"submodel","value":"Name a place.","valueType":"value","outputVar":"place","streaming":false,"indent":0}]}]);
    let harness = setup(&root, &preset, &character);
    let mut host = hook_host(false, false, false);
    host["pageCalls"] = json!(true);
    host["plugins"]["mcpIds"] = json!(["plugin:synthetic"]);
    let calls = page_calls();
    let mut preparing = Vec::new();
    let preview = hooked(&harness, "body", host, |call| {
        let mut call = call.clone();
        let own = call.as_object_mut().unwrap().remove("preparing").is_none();
        if call["action"] == "initialize" { preparing.push(!own); }
        Some(if starts && call == calls["initialize"] { json!({"ok":true,"value":true}) }
            else { assert_eq!(call, calls[if starts { "list" } else { "initialize" }]); json!({"ok":false,"message":"Error: Synthetic failure"}) })
    }).await.unwrap();
    match preview {
        Preview::Failure { failure, .. } if !starts => assert!(
            failure.sdk_message.as_deref().is_some_and(|message| message.contains("Synthetic failure")), "{:?}", failure.sdk_message),
        preview if starts => {
            let body = body("listing", preview);
            let names = body["body"]["tools"].as_array().unwrap().iter().map(|tool| tool["function"]["name"].clone()).collect::<Vec<_>>();
            assert_eq!(names, [json!("rollDice")]);
        }
        other => panic!("{}", serde_json::to_value(other).unwrap()),
    }
    // A trigger whose model cannot be asked ends the preview.
    assert_eq!(server.requests().len(), usize::from(starts || !asked));
    assert_eq!(preparing, match (asked, starts) { (false, _) => vec![false], (true, false) => vec![true], (true, true) => vec![true, false] });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_preview_leaves_out_the_tools_of_a_server_that_asks_for_a_login() {
    let server = serve(|_, _| (0..4).map(|_| respond("401 Unauthorized", &[("content-type", "application/json")], vec![b"{}".to_vec()], End::Finish)).collect()).await;
    let (root, preset, character) = tool_case(json!(format!("{}/mcp", server.origin)), json!({}));
    let harness = setup(&root, &preset, &character);
    let mut host = hook_host(false, false, false);
    host["pageCalls"] = json!(true);
    // No page answers here, so a client that asks for the stored login would wait.
    let preview = tokio::time::timeout(std::time::Duration::from_secs(20), commands::preview(harness.handle(), harness.request("body", Some(host))))
        .await.expect("the preview asked for a login").unwrap();
    let names = body("login", preview)["body"]["tools"].as_array().unwrap().iter().map(|tool| tool["function"]["name"].clone()).collect::<Vec<_>>();
    assert_eq!(names, [json!("rollDice")]);
    assert_eq!(server.requests().iter().map(|request| request.path.as_str()).collect::<Vec<_>>(), ["/mcp"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_preview_shows_the_tools_only_with_the_switch_of_the_chat_reply_on() {
    for (root, shown) in [(json!({}), true), (json!({"risunestMcpChat":true}), true), (json!({"risunestMcpChat":false}), false)] {
        let (root, preset, character) = tool_case(json!("internal:dice"), root);
        let harness = setup(&root, &preset, &character);
        let mut host = hook_host(false, false, false);
        host["pageCalls"] = json!(true);
        let preview = commands::preview(harness.handle(), harness.request("body", Some(host))).await.unwrap();
        let tools = body("switch", preview)["body"]["tools"].take();
        assert_eq!(tools[0]["function"]["name"], if shown { json!("rollDice") } else { Value::Null }, "{tools}");
        assert_eq!(tools.is_null(), !shown);
    }
}

macro_rules! host_calls {
    ($($call:pat => $kind:literal, $sent:literal;)*) => {
        fn _each_kind_is_placed(call: &HostCall) { match call { $($call => {})* } }
        /// The wire name of every kind of page call, and whether a preview sends it.
        const HOST_CALLS: &[(&str, bool)] = &[$(($kind, $sent)),*];
    };
}

// A new kind compiles only after it is placed here. If a preview sends it, the list and the scenarios below need it too.
host_calls! {
    HostCall::Mcp { .. } => "mcp", true;
    HostCall::InlayImage(_) => "inlayImage", true;
    HostCall::InlayCaption(_) => "inlayCaption", true;
    HostCall::AssetImage(_) => "assetImage", true;
    HostCall::InlayPublished { .. } => "inlayPublished", false;
    HostCall::ReplacerBefore { .. } => "replacerBeforeRequest", true;
    HostCall::ReplacerAfter { .. } => "replacerAfterRequest", true;
    HostCall::PreviewBody { .. } => "previewBody", true;
    HostCall::IgpPrimary { .. } => "igpPrimary", false;
    HostCall::Embed { .. } => "embed", true;
    HostCall::LocalSummary(_) => "localSummary", true;
    HostCall::LocalChat { .. } => "localSummary", true;
    HostCall::Script { .. } => "script", true;
    HostCall::BodyIntercepter { .. } => "bodyIntercepter", true;
    HostCall::ToolRoundIntercepter { .. } => "toolRoundIntercepter", true;
    HostCall::Provider { .. } => "provider", true;
    HostCall::Dialog(_) => "dialog", true;
    HostCall::LuaAvatar { .. } => "luaAvatar", true;
    HostCall::Image { .. } => "image", true;
    HostCall::StoreInlay { .. } => "storeInlay", true;
}

fn store_inlay(harness: &Harness, mime: &str) {
    use crate::persistent_store::{commands::{with_store, with_store_mut}, AssetAlias, PersistentStoreState};
    use tauri::Manager;
    let app = harness.handle();
    let root = with_store(app.state::<PersistentStoreState>(), |store| Ok(store.repository_root().to_path_buf())).unwrap();
    app.manage(crate::app_paths::AppPaths::isolated(root).unwrap());
    app.manage(crate::native_media::ipc::NativeMediaIpcState::default());
    with_store_mut(app.state::<PersistentStoreState>(), |store| {
        let hash = crate::external_storage::lww_tests::small_asset(store, "assets/photo.png", &[1, 2, 3]);
        store.commit_asset_alias(&AssetAlias { key: "photo".into(), object_hash: Some(hash), kind: "inlay".into(), size: 3,
            mime: mime.into(), name: "photo".into(), ext: "png".into(), inlay_type: Some("image".into()),
            width: Some(3), height: Some(2), metadata: json!({}) }, store.revision()?)?;
        Ok(())
    }).unwrap();
}

fn page_answer(call: &Value) -> Value {
    let value = match call["kind"].as_str().unwrap() {
        "mcp" if call["action"] == "list" => json!([{"name":"look","description":"","inputSchema":{"type":"object"}}]),
        "mcp" if call["action"] == "call" => json!([{"type":"text","text":"Fog."}]),
        "mcp" | "previewBody" => json!(true),
        "embed" => return embedding_answer(&json!(vec![[1, 0]; call["texts"].as_array().unwrap().len()])),
        "provider" => json!({"kind":"success","value":"Harbor"}),
        "inlayImage" => json!("stored"),
        "inlayCaption" => json!("A lake."),
        "localSummary" => json!("Two turns."),
        "assetImage" => json!("data:image/png;base64,BwgJ"),
        "image" => json!("null"),
        "luaAvatar" => json!("{{inlayed::avatar}}"),
        "dialog" if call["type"] == "confirm" => json!(true),
        "dialog" if call["type"] == "input" || call["type"] == "select" => json!("0"),
        _ => return json!({"ok":true}),
    };
    json!({"ok":true,"value":value})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn previews_send_every_page_call_on_the_list_and_no_other() {
    let list = page_call_list();
    let kinds = |calls: &[Value]| calls.iter().map(|call| call["kind"].as_str().unwrap().to_owned()).collect::<std::collections::BTreeSet<_>>();
    let placed = HOST_CALLS.iter().filter(|(_, sent)| *sent).map(|(kind, _)| (*kind).to_owned()).collect();
    assert_eq!(kinds(&list), placed);

    let run = |effect: Value| json!({"type":"start","comment":"","conditions":[],"effect":effect});
    let model = |model: &str| json!({"type":"v2RunLLM","model":model,"value":"Draw.","valueType":"value","outputVar":"place","streaming":false,"indent":0});
    let reply = |value: Value| respond("200 OK", &[("content-type", "application/json")], vec![value.to_string().into_bytes()], End::Finish);
    let server = serve(|_, _| vec![
        reply(json!({"candidates":[{"content":{"role":"model","parts":[{"inlineData":{"mimeType":"image/png","data":page_calls()["drawn"]["data"]}}]}}]})),
        reply(json!({"choices":[{"message":{"role":"assistant","content":"","tool_calls":[
            {"id":"call_1","type":"function","function":{"name":"look","arguments":"{}"}}]}}]})),
        reply(json!({"choices":[{"message":{"role":"assistant","content":"Low tide."}}]})),
    ]).await;
    let plugins = json!([{"name":"synthetic","enabled":true,"version":"3.0"}]);
    let show = |character: &mut Value, mut effects: Vec<Value>| {
        character["lowLevelAccess"] = json!(true);
        character["additionalAssets"] = json!([["legacy","legacy.png","png"]]);
        character["chats"][0]["message"].as_array_mut().unwrap().last_mut().unwrap()["data"] = json!("Look {{inlay::photo}} {{asset_prompt::legacy}}");
        character["triggerscript"] = Value::Array(effects.drain(..).map(&run).collect());
    };

    let (root, mut preset, mut character) = tool_case(json!("plugin:synthetic"),
        json!({"plugins":plugins,"hypaModel":"MiniLM","subModel":"pluginmodel:::synthetic"}));
    preset["subModel"] = json!("pluginmodel:::synthetic");
    preset["fallbackModels"] = json!({"model":["", preset["aiModel"]]});
    preset["fallbackWhenBlankResponse"] = json!(true);
    let alert = |kind: &str| json!({"type":"showAlert","alertType":kind,"value":"Harbor","inputVar":"place"});
    show(&mut character, vec![
        json!([alert("normal"), alert("error"), alert("input"), alert("select"), {"type":"command","value":"/speak Harbor"}]),
        json!([{"type":"triggerlua","code":r#"onStart = async(function(id)
            alertInput(id, "Where?"):await()
            alertSelect(id, {"Harbor", "Bridge"}):await()
            alertConfirm(id, "Go?"):await()
            getCharacterImage(id)
            similarity(id, "q", {"far"}):await()
            generateImage(id, "sky", "clouds"):await()
        end)"#}]),
        json!([model("submodel")]),
    ]);
    let tools = setup(&root, &preset, &character);
    store_inlay(&tools, "image/png");
    let mut tool_host = hook_host(true, true, true);
    tool_host["localMiniLM"] = json!(true);
    tool_host["plugins"]["mcpIds"] = json!(["plugin:synthetic"]);
    let provider = json!([{"name":"synthetic","registered":true,"model":{"id":"pluginmodel:::synthetic","flags":[6]}}]);
    tool_host["plugins"]["auxProviders"] = provider.clone();
    tool_host["plugins"]["scriptProviders"] = provider;

    let (mut root, mut preset, mut character) = case_records("custom-openai");
    let mut chat = root["customModels"][0].clone();
    chat["url"] = json!(format!("{}/chat", server.origin));
    chat["flags"] = json!([0, 6, 8, 14]);
    root["customModels"] = json!([chat, {"id":"xcustom:::drawing","internalId":"drawing","format":5,"url":format!("{}/drawing", server.origin),
        "key":"synthetic-drawing","flags":[1]}]);
    root["plugins"] = plugins;
    root["modules"] = json!([{"name":"Tools","description":"","id":"tools","lorebook":[],"mcp":{"url":"plugin:synthetic"}}]);
    root["enabledModules"] = json!(["tools"]);
    preset["subModel"] = json!("xcustom:::drawing");
    show(&mut character, vec![json!([model("submodel"), model("model")])]);
    let models = setup(&root, &preset, &character);
    store_inlay(&models, "image/gif");
    let mut model_host = hook_host(false, false, false);
    model_host["plugins"]["bodyIntercepters"] = json!(1);
    model_host["plugins"]["mcpIds"] = json!(["plugin:synthetic"]);

    let (mut root, _, _) = super::memory_send::preview_case("hypav3-summary-success", &server.origin);
    let character = root.as_object_mut().unwrap().remove("characters").unwrap();
    let preset = root.as_object_mut().unwrap().remove("botPresets").unwrap();
    root["hypaV3Presets"][0]["settings"]["summarizationModel"] = json!("Qwen3-1.7B-q4f32_1-MLC");
    let memory = setup(&root, &preset[0], &character[0]);
    let mut memory_host = hook_host(false, false, false);
    memory_host["localDistilBart"] = json!(true);

    let mut sent = Vec::new();
    for (harness, mut host) in [(tools, tool_host), (models, model_host), (memory, memory_host)] {
        host["pageCalls"] = json!(true);
        let before = harness.stored().await;
        let preview = hooked(&harness, "body", host, |call| { sent.push(listed_form(call)); Some(page_answer(call)) }).await.unwrap();
        assert!(matches!(preview, Preview::Body { .. }), "{}", serde_json::to_value(preview).unwrap());
        assert_eq!(harness.stored().await, before);
    }
    let missing = list.iter().filter(|call| !sent.contains(call)).collect::<Vec<_>>();
    assert!(missing.is_empty(), "no preview sent {missing:?}");
    assert_eq!(server.requests().len(), 3);
}

// TypeScript would build the same body again and again: its reply check reads the preview as a reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_preview_shows_a_request_that_contains_a_banned_script() {
    let (mut root, preset, character) = case_records("openai-compatible-reverse-proxy");
    let mut shown = vec![];
    for bans in [json!([]), json!(["Latin"])] {
        root["banCharacterset"] = bans;
        let harness = setup(&root, &preset, &character);
        shown.push(body("bans", commands::preview(harness.handle(), harness.request("body", None)).await.unwrap()));
    }
    assert_eq!(shown[0], shown[1]);
}
