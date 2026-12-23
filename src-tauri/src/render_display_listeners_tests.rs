//! Display rows whose history Rust reads and whose Lua listeners it runs, through the session the page drives.
use super::*;
use crate::persistent_store::{PersistentStore, RootMutation, WorkingSetCommit, DATABASE_FILE};
use crate::render_display_cbs::{history::shared, record};
use sha2::{Digest, Sha256};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const CASES: &[u8] = include_bytes!("../../tests/fixtures/rust-core/render/display-listeners.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../tests/fixtures/rust-core/render/display-listeners.expected.json");

fn listener(code: &str) -> Value {
    json!({"comment":"lua", "type":"start", "conditions":[], "lowLevelAccess":false, "effect":[{"type":"triggerlua", "code":code}]})
}

fn listeners(codes: &Value) -> Vec<Value> { codes.as_array().into_iter().flatten().map(|code| listener(code.as_str().unwrap())).collect() }

fn merge(base: &Value, fields: &Value) -> Value {
    let mut out = base.clone();
    for (key, value) in fields.as_object().into_iter().flatten() { out[key] = value.clone(); }
    out
}

/// The chat of a case as the page has it.
fn live_messages(file: &Value, case: &Value) -> Vec<Value> {
    let mut messages = case.get("messages").unwrap_or(&file["base"]["messages"]).as_array().unwrap().clone();
    if let Some(index) = case["index"].as_u64() { messages[index as usize]["data"] = case["text"].clone(); }
    messages
}

fn listener_database(file: &Value, case: &Value, messages: &[Value]) -> Value {
    let base = &file["base"];
    let mut character = merge(&base["character"], &case["character"]);
    let mut triggers = listeners(&case["lua"]);
    triggers.extend(character["triggerscript"].as_array().unwrap().iter().cloned());
    character["triggerscript"] = json!(triggers);
    let mut conversation = merge(&base["conversation"], &case["conversation"]);
    conversation["message"] = json!(messages);
    character["chats"] = json!([conversation]);
    let mut root = merge(&base["root"], &case["root"]);
    root["modules"][0]["trigger"] = json!(listeners(&case["moduleLua"]));
    root["botPresets"] = json!([base["preset"]]);
    root["characters"] = json!([character]);
    root
}

/// A page over one store: its live messages and variables, and the display commands.
struct Page {
    sessions: RenderDisplaySessions,
    store: Arc<Mutex<PersistentStore>>,
    access: StoreAccess,
    revision: i64,
    chat: &'static str,
    stored: Vec<Value>,
    messages: Vec<Value>,
    state: serde_json::Map<String, Value>,
    recovery: bool,
    plugins: u64,
    /// The unsaved ranges it sends in place of its own.
    ranges: Option<Value>,
    /// The live reply it shows, which `messages` does not hold.
    reply: Option<Reply>,
    directory: tempfile::TempDir,
}

/// A reply as the send of `ticket` delivers it. `continues` puts it in the place of the last message.
struct Reply { message: Value, continues: bool, ticket: u32 }

struct Shown { value: Value, plugins: Vec<Value>, variables: Vec<Value>, session: u32 }

impl Page {
    fn new(sessions: RenderDisplaySessions, file: &Value, case: &Value) -> Self {
        let mut messages = live_messages(file, case);
        let stored_messages = case["stored"].as_array().cloned().unwrap_or_else(|| messages.clone());
        let reply = case["stream"].is_array().then(|| {
            let message = messages[case["index"].as_u64().unwrap() as usize].clone();
            messages = stored_messages.clone();
            Reply { message, continues: case["continues"] == true, ticket: 1 }
        });
        let (directory, store, _) = stored(&listener_database(file, case, &stored_messages));
        let revision = store.revision().unwrap();
        let (store, access) = shared(store);
        Self { sessions, store, access, revision, chat: "conversation", stored: stored_messages, messages, recovery: case["recovery"] == true,
            state: merge(&file["base"]["conversation"], &case["conversation"])["scriptstate"].as_object().cloned().unwrap_or_default(),
            plugins: case["plugins"].as_u64().unwrap_or(0), ranges: None, reply, directory }
    }

    fn open_with(file: &Value, case: &Value) -> Self { Self::new(RenderDisplaySessions::default(), file, case) }

    fn open(case: &Value) -> Self { Self::new(RenderDisplaySessions::default(), &listener_cases(), case) }

    /// The ranges that turn the stored messages into the page's.
    fn edits(&self) -> Value {
        if let Some(ranges) = &self.ranges { return ranges.clone(); }
        let shared = self.messages.len().min(self.stored.len());
        let mut ranges: Vec<_> = (0..shared).filter(|index| self.stored[*index] != self.messages[*index])
            .map(|index| json!({"start":index, "deleteCount":1, "messages":[self.messages[index]]})).collect();
        if self.messages.len() != self.stored.len() {
            ranges.push(json!({"start":shared, "deleteCount":self.stored.len() - shared, "messages":self.messages[shared..]}));
        }
        json!(ranges)
    }

    fn request(&self, index: i64, text: &Value) -> RenderDisplayRequest {
        let mut context = json!({"revision":self.revision, "nativeHistory":{"edits":self.edits()}});
        if let Some(Reply { message, continues, ticket }) = &self.reply {
            context["chatId"] = message["chatId"].clone();
            context["live"] = json!({"ticket":{"epoch":"1", "sequence":ticket.to_string()}, "sequence":"1", "replaceTail":continues});
        } else if let Ok(index) = usize::try_from(index) { context["chatId"] = self.messages[index]["chatId"].clone(); }
        context["totalMessages"] = json!(self.messages.len());
        let mut request = stored_request(&self.sessions, &json!({"index":index, "text":text}), json!({}));
        for (key, value) in [("characterId", "character"), ("conversationId", self.chat), ("presetId", "preset-a")] { context[key] = json!(value); }
        context["index"] = json!(index);
        request.context = Some(serde_json::from_value(context).unwrap());
        request
    }

    fn start(&self, index: i64, text: &Value) -> Value {
        wire(&self.sessions.start_with(self.request(index, text), |context, budget| {
            let Some(reply) = &self.reply else { return self.sessions.load(context, &self.access, budget) };
            // No send runs here to look the delivery up in.
            let stored: DisplayContext = serde_json::from_value(json!({"characterId":"character", "conversationId":"conversation", "presetId":"preset-a",
                "revision":self.revision, "nativeHistory":{"edits":self.edits()}, "totalMessages":self.messages.len(), "index":-1})).unwrap();
            let (mut records, _) = self.sessions.load(&stored, &self.access, budget)?;
            if reply.continues { records.history.as_mut().unwrap().pop(budget)?; }
            Ok((records, DisplayRow::Delivered(record(&reply.message, budget)?)))
        }))
    }

    fn run_scripts(&self) -> Value {
        json!({"kind":"runScripts", "live":true, "host":display_host(&expected()), "previousId":null, "scriptstate":self.state,
            "scripts":{"regexExcluded":false, "displayRecovery":self.recovery, "pluginEditDisplay":if self.recovery { 0 } else { self.plugins }},
            "history":{"revision":self.revision, "totalMessages":self.messages.len(), "edits":self.edits()}})
    }

    fn resume(&self, session: u32, value: Value) -> Value { wire(&self.sessions.resume(session, reply(value))) }

    /// Displays the row up to its text, as the page answers it, and keeps what the display writes.
    fn show(&mut self, index: i64, text: &Value) -> Shown {
        let start = self.start(index, text);
        assert_eq!(start["step"], json!({"kind":"scripts", "text":text}), "{start}");
        let session = start["session"].as_u64().unwrap() as u32;
        let mut response = self.resume(session, self.run_scripts());
        let (mut plugins, mut variables) = (Vec::new(), Vec::new());
        loop {
            let value = response["step"]["value"].clone();
            for variable in value["variables"].as_array().into_iter().flatten() {
                let name = format!("${}", variable["name"].as_str().unwrap());
                match variable.get("value") { Some(value) => { self.state.insert(name, value.clone()); } None => { self.state.remove(&name); } }
                variables.push(variable.clone());
            }
            if value["kind"] == "plugin" {
                let text = format!("{}|plugin{}", value["text"].as_str().unwrap(), plugins.len());
                plugins.push(value["text"].clone());
                response = self.resume(session, json!({"kind":"scriptReply", "value":{"kind":"plugin", "text":text}}));
                continue;
            }
            // No synthetic card has an avatar.
            if value["kind"] == "avatar" {
                response = self.resume(session, json!({"kind":"scriptReply", "value":{"kind":"avatar", "text":""}}));
                continue;
            }
            assert_eq!(value["kind"], "done", "{response}");
            for edit in value["edits"].as_array().unwrap() {
                let row = match &mut self.reply {
                    Some(reply) => { assert_eq!(edit["index"], json!(index)); &mut reply.message }
                    None => &mut self.messages[edit["index"].as_u64().unwrap() as usize],
                };
                row["data"] = edit["data"].clone();
            }
            return Shown { value, plugins, variables, session };
        }
    }

    fn lease(&self) -> Option<String> { self.sessions.0.conversations.lease() }
}

/// The display commands beside a running send, showing the text that it delivered.
#[derive(Clone)]
pub(crate) struct DeliveredPage { sessions: RenderDisplaySessions, access: StoreAccess, context: Value }

impl DeliveredPage {
    pub(crate) fn new(access: StoreAccess, context: Value) -> Self {
        let deadlines = Deadlines { listener: Duration::from_secs(120), ..Deadlines::default() };
        Self { sessions: RenderDisplaySessions::new(SESSION_BYTES, TOTAL_BYTES, deadlines), access, context }
    }

    /// Begins a display up to its scripts.
    pub(crate) async fn start(&self) -> u32 {
        let page = self.clone();
        let start = on_render_thread(move || {
            let mut request = request_with_character(Value::Null, "notrim", json!({
                "assetWidth":100, "chatId":page.context["index"], "chaId":page.context["characterId"], "sourcesThrow":false,
            }));
            request.context = Some(serde_json::from_value(page.context.clone()).unwrap());
            request.epoch = Some(page.sessions.epoch());
            wire(&page.sessions.start_with(request, |context, budget| page.sessions.load(context, &page.access, budget)))
        }).await.unwrap();
        start["session"].as_u64().unwrap_or_else(|| panic!("{start}")) as u32
    }

    pub(crate) async fn run_scripts(&self, session: u32, scriptstate: Value) -> Value {
        let page = self.clone();
        on_render_thread(move || wire(&page.sessions.resume(session, reply(json!({
            "kind":"runScripts", "live":true, "host":display_host(&expected()), "previousId":null, "scriptstate":scriptstate,
            "scripts":{"regexExcluded":false, "displayRecovery":false, "pluginEditDisplay":0},
            "history":{"revision":page.context["revision"], "totalMessages":page.context["totalMessages"], "edits":[]},
        }))))).await.unwrap()
    }

    /// The scripts on another text of the same message.
    pub(crate) async fn display_text(&self, text: &str) -> Value {
        let page = self.clone();
        let request = json!({"context":page.context, "host":display_host(&expected()), "text":text, "live":true,
            "scripts":{"regexExcluded":false, "displayRecovery":false, "pluginEditDisplay":0}});
        on_render_thread(move || crate::text_service::tests::display_text(&page.sessions, &page.access, request)).await.unwrap()
    }

    pub(crate) fn cancel(&self, session: u32) { self.sessions.cancel(session); }
}

fn listener_cases() -> Value { serde_json::from_slice(CASES).unwrap() }

fn listen(body: &str) -> String { format!("listenEdit('editDisplay', function(id, value, meta) {body} end)") }

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn listeners_and_the_steps_after_them_replay_the_typescript_display() {
    on_stack(|| {
        let (file, recorded) = (listener_cases(), serde_json::from_slice::<Value>(EXPECTED).unwrap());
        assert_eq!(recorded["fixtureSha256"].as_str(), Some(hex::encode(Sha256::digest(CASES)).as_str()), "the expected file is stale");
        let (cases, results) = (file["cases"].as_array().unwrap(), recorded["cases"].as_array().unwrap());
        assert_eq!(cases.len(), results.len());
        let mut mismatches = Vec::new();
        for (case, result) in cases.iter().zip(results) {
            let id = case["id"].as_str().unwrap();
            assert_eq!(id, result["id"]);
            let sessions = if id.ends_with("-timeout") {
                RenderDisplaySessions::new(SESSION_BYTES, TOTAL_BYTES, Deadlines { listener: Duration::from_secs(1), ..Deadlines::default() })
            } else { RenderDisplaySessions::default() };
            let mut page = Page::new(sessions, &file, case);
            let before = page.messages.clone();
            for (run, expected) in result["result"]["runs"].as_array().unwrap().iter().enumerate() {
                // The display interval decided which texts of a stream were shown.
                let text = expected.get("text").unwrap_or(&case["text"]);
                if let Some(reply) = &mut page.reply { reply.message["data"] = text.clone(); }
                let shown = page.show(case["index"].as_i64().unwrap(), text);
                let rows: Vec<_> = page.messages.iter().zip(&before).enumerate().filter(|(_, (now, before))| now != before)
                    .map(|(index, (now, _))| json!([index, now["data"]])).collect();
                let actual = json!({
                    "data":shown.value["text"], "emoChanged":shown.value["emotions"] != json!([]), "plugins":shown.plugins,
                    "timedOut":shown.value["timedOut"] == true, "state":page.state, "rows":rows, "emotions":shown.value["emotions"],
                    "length":page.messages.len() + usize::from(page.reply.as_ref().is_some_and(|reply| !reply.continues)),
                    "row":page.reply.as_ref().map(|reply| &reply.message["data"]),
                });
                for (key, value) in expected.as_object().unwrap().iter().filter(|(key, _)| !["at", "text"].contains(&key.as_str())) {
                    if actual[key] != *value { mismatches.push(format!("{id} run {run} {key}: {} != {value}", actual[key])); }
                }
                if shown.value.get("skipped").is_some() { mismatches.push(format!("{id} run {run} skipped {}", shown.value["skipped"])); }
                // A second carrier would write the variables twice.
                let mut names: Vec<_> = shown.variables.iter().map(|variable| variable["name"].as_str().unwrap()).collect();
                names.sort_unstable();
                let count = names.len();
                names.dedup();
                if names.len() != count { mismatches.push(format!("{id} run {run} repeats a variable: {:?}", shown.variables)); }
            }
        }
        assert!(mismatches.is_empty(), "{} differences:\n{}", mismatches.len(), mismatches.join("\n"));
    });
}

#[test]
fn only_a_changed_variable_travels_and_the_plugin_request_takes_it() {
    on_stack(|| {
        let code = listen("setChatVar(id, 'count', '3') setChatVar(id, 'mood', 'first') setChatVar(id, 'mood', 'last') return value");
        let mut page = Page::open(&json!({"index":1, "text":"Hi.", "lua":[code], "plugins":1}));
        let start = page.start(1, &json!("Hi."));
        let session = start["session"].as_u64().unwrap() as u32;
        let plugin = page.resume(session, page.run_scripts());
        assert_eq!(plugin["step"]["value"], json!({"kind":"plugin", "text":"Hi.", "variables":[{"name":"mood", "value":"last"}]}));
        let done = page.resume(session, json!({"kind":"scriptReply", "value":{"kind":"plugin", "text":"Hi."}}));
        assert_eq!(done["step"]["value"], json!({"kind":"done", "text":"Hi.", "edits":[], "emotions":[], "reads":[], "untracked":false,
            "history":{"all":true}}));
        // The next display finds the value stored.
        page.state.insert("$mood".into(), json!("last"));
        assert_eq!(page.show(1, &json!("Hi.")).variables, Vec::<Value>::new());
    });
}

#[test]
fn a_listener_subscribes_the_row_to_the_variables_it_reads() {
    on_stack(|| {
        let mut page = Page::open(&json!({"index":1, "text":"Hi.",
            "lua":[listen("return value .. getChatVar(id, 'mood') .. cbs('{{getvar::color}}')")]}));
        let shown = page.show(1, &json!("Hi."));
        assert_eq!(shown.value["text"], "Hi.scripted moodblue");
        assert_eq!((&shown.value["reads"], &shown.value["untracked"]), (&json!(["color", "mood"]), &json!(false)));
        let mut page = Page::open(&json!({"index":1, "text":"Hi.", "lua":[listen("return value .. getGlobalVar(id, 'shared')")]}));
        assert_eq!(page.show(1, &json!("Hi.")).value["untracked"], true, "a global variable has no reader list");
    });
}

fn rule(pattern: &str, out: &str) -> Value { json!({"comment":"", "in":pattern, "out":out, "type":"editdisplay", "ableFlag":false}) }

/// A row names the messages it read, so that only their changes display it again.
#[test]
fn a_row_reports_the_messages_it_read() {
    on_stack(|| {
        let read = |lua: Value, character: Value| {
            let case = json!({"index":2, "text":"Hi.", "character":character, "lua":lua});
            Page::open(&case).show(2, &case["text"]).value["history"].clone()
        };
        assert_eq!(read(json!([]), json!({"customscript":[rule("$", "|{{char}}")]})), Value::Null);
        let rows = "|{{previouschatlog::1}}|{{previouschatlog::0}}|{{lastmessage}}";
        assert_eq!(read(json!([]), json!({"customscript":[rule("$", rows)]})), json!({"count":true, "rows":[[0, 2], [4, 5]]}));
        assert_eq!(read(json!([]), json!({"customscript":[rule("there \\d", "@@repeat_back end")]})), json!({"rows":[[0, 3]]}));
        let trigger = json!({"comment":"", "type":"display", "conditions":[{"type":"exists", "value":"harbor", "type2":"loose", "depth":2}],
            "effect":[{"type":"v2SetDisplayState", "value":"seen", "valueType":"value", "indent":0}]});
        assert_eq!(read(json!([]), json!({"triggerscript":[trigger]})), json!({"count":true, "rows":[[3, 5]]}));
        assert_eq!(read(json!([listen("return value")]), json!({"customscript":[rule("$", rows)]})), json!({"all":true}));
    });
}

#[test]
fn a_rule_this_engine_declines_leaves_the_others_running() {
    on_stack(|| {
        let long = "a".repeat((1 << 18) + 1);
        let case = json!({"index":1, "text":"Hi.", "character":{"customscript":[rule(&long, "X"), rule("Hi", "Hey")]}, "lua":[]});
        let shown = Page::open(&case).show(1, &case["text"]).value;
        assert_eq!((&shown["text"], &shown["skipped"]), (&json!("Hey."), &json!(["regex"])));
        assert_eq!(shown.get("regexTimedOut"), None);

        let case = json!({"index":1, "text":format!("Hi. {}", "a".repeat(40)), "character":{"customscript":[rule("(a+)+b", "X"), rule("Hi", "Hey")]}, "lua":[]});
        let shown = Page::open(&case).show(1, &case["text"]).value;
        assert_eq!((&shown["text"], &shown["regexTimedOut"]), (&json!(format!("Hey. {}", "a".repeat(40))), &json!(true)));
    });
}

/// The page looks the closest asset names up, after the scripts and only where they would run.
#[test]
fn the_page_gets_the_text_that_may_name_missing_assets() {
    on_stack(|| {
        let shown = |on_display: bool, recovery: bool, scripts: Value| {
            let case = json!({"index":1, "text":"Hi.", "recovery":recovery, "root":{"dynamicAssets":true, "dynamicAssetsEditDisplay":on_display},
                "character":{"additionalAssets":[["sky", "sky-path", "png"]], "customscript":scripts}, "lua":[]});
            let shown = Page::open(&case).show(1, &case["text"]).value;
            (shown["text"].clone(), shown["dynamicAssets"] == true)
        };
        assert_eq!(shown(true, false, json!([rule("Hi", "Hey")])), (json!("Hey."), true));
        assert_eq!(shown(false, false, json!([rule("Hi", "Hey")])), (json!("Hey."), false));
        assert_eq!(shown(true, true, json!([rule("Hi", "Hey")])), (json!("Hi."), false));
        assert_eq!(shown(true, false, json!([])), (json!("Hi."), false));
    });
}

/// The text of a row and the custom HTML around it are parsed over the messages they name, before the scripts.
#[test]
fn a_row_text_is_prepared_over_the_stored_history() {
    on_stack(|| {
        let page = Page::open(&json!({"index":1, "text":"Hi.", "lua":[]}));
        let prepare = |index: i64, text: &str, markup: bool| {
            let mut context = json!({"characterId":"character", "conversationId":"conversation", "presetId":"preset-a", "revision":page.revision,
                "totalMessages":page.messages.len(), "index":index, "nativeHistory":{"edits":page.edits()}});
            if let Ok(index) = usize::try_from(index) { context["chatId"] = page.messages[index]["chatId"].clone(); }
            let request = serde_json::from_value(json!({"epoch":page.sessions.epoch(), "context":context, "host":display_host(&expected()),
                "text":text, "markup":markup})).unwrap();
            wire(&page.sessions.prepare_with(request, |context, budget| page.sessions.load(context, &page.access, budget)))
        };
        let text = "{{setvar::mood::new}}{{previouscharchat}}|{{lastmessage}}";
        assert_eq!(prepare(3, text, false), json!({"text":"Hi.|Good to hear.", "reads":[], "untracked":false,
            "history":{"count":true, "rows":[[0, 3], [4, 5]]}}));
        assert_eq!(prepare(3, text, true)["text"], "{{setvar::mood::new}}Hi.|Good to hear.");
        assert_eq!(prepare(-1, "{{lastmessage}}", false)["text"], "Good to hear.");
    });
}

// 120 messages with one that alone exceeds the memory of a display.
fn messages_past_the_memory_of_a_display() -> Vec<Value> {
    let mut messages: Vec<Value> = (0..120).map(|index| json!({"role":if index % 2 == 0 { "user" } else { "char" },
        "data":format!("Row {index}."), "chatId":format!("m{index}")})).collect();
    messages[3]["data"] = json!("x".repeat(6 << 20));
    messages
}

#[test]
fn a_row_does_not_read_the_messages_its_scripts_do_not_name() {
    on_stack(|| {
        let messages = messages_past_the_memory_of_a_display();
        let rules = json!([{"comment":"", "in":"$", "out":"{{lastmessage}}|{{previoususerchat}}", "type":"editdisplay", "ableFlag":false},
            {"comment":"", "in":"Row 9\\d", "out":"@@repeat_back end", "type":"editdisplay", "ableFlag":false}]);
        let case = json!({"index":101, "text":"Hi.", "messages":messages, "character":{"customscript":rules},
            "lua":[listen("return value .. getChatLength(id) .. getChatData(id, 100)")]});
        let sessions = RenderDisplaySessions::with_caps(4 << 20, 16 << 20);
        let mut page = Page::new(sessions, &listener_cases(), &case);
        let shown = page.show(101, &case["text"]);
        assert_eq!(shown.value["text"], "Hi.120Row 100.Row 119.|Row 100.Row 99");
        assert_eq!(shown.value.get("skipped"), None);
        // A style that outlives the sanitizer reads the same history.
        let html = page.resume(shown.session, json!({"kind":"scripts", "text":r#"x <style>.box::after{content:"{{lastmessage}}"}</style>"#}));
        let html = html["step"]["html"].as_str().unwrap();
        let payload = html.split_once("<risu-style>").unwrap().1.split_once("</risu-style>").unwrap().0;
        let styles = serde_json::to_value(page.sessions.session_styles(shown.session, &[WireText::Text(payload.into())], true)).unwrap();
        assert_eq!(styles["styles"], json!([{"css":r#".chattext .x-risu-box::after{content:"Row 119.";}"#}]));
    });
}

#[test]
fn a_row_does_not_read_the_fields_no_script_can_name() {
    on_stack(|| {
        let file = listener_cases();
        for record in ["root", "preset", "character", "conversation"] {
            let mut file = file.clone();
            // Past the memory of a display.
            file["base"][record][if record == "conversation" { "hypaV3Data" } else { "unread" }] = json!({"text":"x".repeat(6 << 20)});
            let case = json!({"index":1, "text":"Hi.", "lua":[listen("return value .. getName(id) .. getPersonaName(id)")]});
            let mut page = Page::new(RenderDisplaySessions::with_caps(4 << 20, 16 << 20), &file, &case);
            assert_eq!(page.show(1, &case["text"]).value["text"], "Hi.AriaRin", "{record}");
        }
    });
}

/// The replays set none of these.
#[test]
fn a_row_reads_the_fields_only_some_cards_set() {
    on_stack(|| {
        let mut file = listener_cases();
        file["base"]["preset"]["aiModel"] = json!("xcustom:::own");
        let rules = json!([{"comment":"", "in":"$", "out":"|{{metadata::modelname}}", "type":"editdisplay", "ableFlag":false},
            {"comment":"", "in":"greeting \\d", "out":"@@repeat_back end", "type":"editdisplay", "ableFlag":false}]);
        let case = json!({"index":0, "text":"Hi.", "messages":[{"role":"char", "data":"Hi.", "chatId":"m0"}],
            "root":{"authorNotePresets":[{"id":"note", "name":"Note", "text":"Preset note."}], "customModels":[{"id":"xcustom:::own", "name":"Own model"}]},
            "conversation":{"fmIndex":null, "authorNotePreset":{"id":"note", "fingerprint":"12:72c2a400"}},
            "character":{"firstMsgIndex":0, "alternateGreetings":["Alternate greeting 8."], "customscript":rules},
            "lua":[listen("return value .. '|' .. getAuthorsNote(id)")]});
        assert_eq!(Page::new(RenderDisplaySessions::default(), &file, &case).show(0, &case["text"]).value["text"],
            "Hi.|Preset note.|Own modelgreeting 8");
    });
}

#[test]
fn a_row_does_not_read_a_module_the_conversation_does_not_select() {
    on_stack(|| {
        let mut file = listener_cases();
        let modules = file["base"]["root"]["modules"].as_array_mut().unwrap();
        // The case's module listener goes to the first one.
        modules.push(json!({"id":"module-b", "name":"Beta", "namespace":"beta", "description":"x".repeat(6 << 20)}));
        modules.push(json!({"id":"module-c", "name":"Gamma", "namespace":"gamma", "trigger":listeners(&json!([listen("return value .. '|gamma'")]))}));
        let case = json!({"index":1, "text":"Hi.", "root":{"enabledModules":["alpha"]}, "character":{"modules":["module-c"]}, "lua":[],
            "moduleLua":[listen("return value .. '|alpha'")]});
        let mut page = Page::new(RenderDisplaySessions::with_caps(4 << 20, 16 << 20), &file, &case);
        assert_eq!(page.show(1, &case["text"]).value["text"], "Hi.|alpha|gamma");
    });
}

/// The records outlive the rows that read them, and no longer: a new revision and a store opened again are read anew.
#[test]
fn rows_of_one_revision_read_the_records_once() {
    on_stack(|| {
        let text = json!("Hi.");
        let mut page = Page::open(&json!({"index":1, "text":text, "lua":[listen("return value .. getName(id) .. getPersonaName(id)")]}));
        let row = |page: &mut Page| {
            let shown = page.show(1, &text);
            page.sessions.cancel(shown.session);
            wait_until("the lease ends with its display", || page.lease().is_none());
            shown.value["text"].as_str().unwrap().to_owned()
        };
        assert_eq!(row(&mut page), "Hi.AriaRin");
        // No save writes a record without a new revision.
        let database = rusqlite::Connection::open(page.directory.path().join("persistent").join(DATABASE_FILE)).unwrap();
        assert_eq!(database.execute(r#"UPDATE characters SET compact_detail = replace(compact_detail, '"Aria"', '"Mira"')"#, []).unwrap(), 1);
        drop(database);
        assert_eq!(row(&mut page), "Hi.AriaRin");
        let reopened = PersistentStore::open(page.directory.path()).unwrap();
        *page.store.lock().unwrap() = reopened;
        assert_eq!(row(&mut page), "Hi.MiraRin");
        page.store.lock().unwrap().commit(&WorkingSetCommit { expected_revision: page.revision,
            root_mutations: Some(vec![RootMutation::Set { key: "personas".into(), value: json!([{"id":"persona-a", "name":"Sol", "personaPrompt":""}]) }]),
            ..Default::default() }).unwrap();
        page.revision = page.store.lock().unwrap().revision().unwrap();
        assert_eq!(row(&mut page), "Hi.MiraSol");
    });
}

fn lore_entry(comment: &str, content: &str) -> Value { json!({"key":"", "secondkey":"", "comment":comment, "content":content}) }

/// The macro and a listener get the entries of the character, the chat and the module as the page has them, whether a list
/// is short or stays out of the records.
#[test]
fn the_macro_and_a_listener_get_the_entries_of_long_lorebooks() {
    on_stack(|| {
        for long in 0..8 {
            let list = |place: usize, first: Value| {
                let filler = if long & (1 << place) == 0 { 1 } else { 20 << 10 };
                vec![first, lore_entry("filler", &"x".repeat(filler))]
            };
            let (global, local) = (list(0, lore_entry("same", "Global {{user}}")), list(1, lore_entry("same", "Local")));
            // The module still holds an entry of an older version.
            let module = list(2, json!({"comment":"same", "content":"@@end\nModule", "activationPercent":50}));
            let mut file = listener_cases();
            file["base"]["root"]["modules"][0]["lorebook"] = json!(module);
            let loaded = |entry: &Value| {
                let mut entry = entry.clone();
                if entry["comment"] == "same" { entry["content"] = json!("@@probability 50\n@@depth 0\nModule"); }
                for (name, value) in [("key", json!("")), ("secondkey", json!("")), ("bookVersion", json!(2))] { entry[name] = value; }
                if entry["comment"] == "same" { entry["activationPercent"] = Value::Null; }
                entry
            };
            let entries: Vec<_> = global.iter().chain(&local).cloned().chain(module.iter().map(loaded)).map(|entry| entry.to_string()).collect();
            let case = json!({"index":1, "text":"Hi.", "character":{"globalLore":global, "customscript":[rule("^Hi", "{{lorebook}}")]},
                "conversation":{"localLore":local}, "lua":[]});
            let shown = Page::new(RenderDisplaySessions::default(), &file, &case).show(1, &case["text"]).value;
            let text = shown["text"].as_str().unwrap().strip_suffix('.').unwrap();
            let macro_entries: Vec<String> = serde_json::from_str(text).unwrap_or_else(|_| panic!("{long}: {}", &text[..200]));
            assert_eq!(macro_entries.iter().map(|entry| entry.parse().unwrap()).collect::<Vec<Value>>(),
                entries.iter().map(|entry| entry.parse().unwrap()).collect::<Vec<Value>>(), "{long}");

            let listener = "for _, entry in ipairs(getLoreBooks(id, 'same')) do value = value .. '|' .. entry.content end return value .. #getLoreBooks(id, 'filler')";
            let case = json!({"index":1, "text":"Hi.", "character":{"globalLore":global}, "conversation":{"localLore":local}, "lua":[listen(listener)]});
            let shown = Page::new(RenderDisplaySessions::default(), &file, &case).show(1, &case["text"]).value;
            assert_eq!((&shown["text"], &shown["skipped"]), (&json!("Hi.|Local|Global Rin|@@probability 50\n@@depth 0\nModule3"), &Value::Null), "{long}");
        }
    });
}

#[test]
fn a_row_that_uses_no_lorebook_has_room_whatever_their_size() {
    on_stack(|| {
        let mut file = listener_cases();
        let lorebook = json!([lore_entry("entry", &"x".repeat(6 << 20))]);
        file["base"]["root"]["modules"][0]["lorebook"] = lorebook.clone();
        file["base"]["root"]["modules"][0]["backgroundEmbedding"] = json!("x".repeat(6 << 20));
        file["base"]["preset"]["promptTemplate"] = json!([{"type":"plain", "type2":"normal", "role":"system", "text":"x".repeat(6 << 20)},
            {"type":"authornote", "defaultText":"Template note."}]);
        let greetings = json!(["x".repeat(6 << 20), "Second greeting."]);
        let case = json!({"index":0, "text":"Hi.", "character":{"globalLore":lorebook, "alternateGreetings":greetings,
            "customscript":[rule("Hi", "{{previouscharchat}} {{authornote}}")]},
            "conversation":{"localLore":lorebook, "note":"", "fmIndex":1}, "lua":[listen("return value .. getName(id)")]});
        let mut page = Page::new(RenderDisplaySessions::with_caps(4 << 20, 16 << 20), &file, &case);
        assert_eq!(page.show(0, &case["text"]).value["text"], "Second greeting. Template note..Aria");
    });
}

#[test]
fn a_lorebook_too_long_to_print_is_reported() {
    on_stack(|| {
        let lorebook = json!([lore_entry("entry", &"x".repeat(3 << 20))]);
        for (text, rules, skipped, limited) in [("Hi.", vec![rule("Hi", "{{lorebook}}")], json!(["regex"]), true),
            ("Hi. {{lorebook}}", vec![], json!(["regex", "cbs"]), false)] {
            let case = json!({"index":1, "text":text, "character":{"globalLore":lorebook, "customscript":rules}, "lua":[]});
            let shown = Page::new(RenderDisplaySessions::with_caps(4 << 20, 16 << 20), &listener_cases(), &case).show(1, &case["text"]).value;
            let shown_text: String = shown["text"].as_str().unwrap_or_default().chars().take(40).collect();
            assert_eq!((shown_text.as_str(), &shown["skipped"], shown["regexTimedOut"] == true), (text, &skipped, limited));
        }
    });
}

#[test]
fn a_trigger_past_the_memory_of_the_display_leaves_the_rules_running() {
    on_stack(|| {
        // No depth: the condition joins the whole conversation.
        let trigger = json!({"comment":"", "type":"display", "conditions":[{"type":"exists", "value":"Row", "type2":"loose"}],
            "effect":[{"type":"v2SetDisplayState", "value":"seen", "valueType":"value", "indent":0}]});
        let case = json!({"index":101, "text":"Hi.", "messages":messages_past_the_memory_of_a_display(), "character":{"triggerscript":[trigger],
            "customscript":[{"comment":"", "in":"Hi", "out":"Hey", "type":"editdisplay", "ableFlag":false}]}});
        let sessions = RenderDisplaySessions::with_caps(4 << 20, 16 << 20);
        let shown = Page::new(sessions, &listener_cases(), &case).show(101, &case["text"]);
        assert_eq!((&shown.value["text"], &shown.value["skipped"]), (&json!("Hey."), &json!(["display-trigger"])));
    });
}

/// Rows displayed together read one leased revision, which ends with the last of them.
#[test]
fn rows_of_one_revision_share_its_lease() {
    on_stack(|| {
        let page = Page::open(&json!({"index":1, "text":"Hi.", "lua":[listen("return value")]}));
        let start = |index| page.start(index, &json!("Hi."))["session"].as_u64().unwrap() as u32;
        let first = start(1);
        let lease = page.lease().unwrap();
        let second = start(3);
        assert_eq!(page.lease().as_ref(), Some(&lease));
        let readable = || page.store.lock().unwrap().read_root(Some(&lease)).is_ok();
        page.sessions.cancel(first);
        assert!(readable(), "the second row still reads");
        page.sessions.cancel(second);
        wait_until("the lease ends with its displays", || !readable());
    });
}

#[test]
fn a_row_of_an_older_revision_or_another_message_is_captured_again() {
    on_stack(|| {
        let stale = json!({"declined":"display-stale"});
        let mut page = Page::open(&json!({"index":1, "text":"Hi.", "lua":[listen("return value .. '|' .. getChatData(id, 0)")]}));
        let start = page.start(1, &json!("Hi."));
        let session = start["session"].as_u64().unwrap() as u32;
        // Another save advances the store while this row waits for its turn.
        page.store.lock().unwrap().commit(&WorkingSetCommit { expected_revision: page.revision,
            root_mutations: Some(vec![RootMutation::Set { key: "language".into(), value: json!("changed") }]), ..Default::default() }).unwrap();
        let captured = page.revision;
        page.revision = page.store.lock().unwrap().revision().unwrap();
        assert_ne!(captured, page.revision);
        page.messages[0]["data"] = json!("Unsaved.");
        let done = page.resume(session, page.run_scripts());
        assert_eq!(done["step"]["value"]["text"], "Hi.|Unsaved.", "{done}");
        // No display holds the older revision any more.
        let current = std::mem::replace(&mut page.revision, captured);
        assert_eq!(page.start(1, &json!("Hi.")), stale);
        page.revision = current;

        page.messages.truncate(3);
        assert_eq!(page.start(1, &json!("Hi."))["step"]["kind"], "scripts", "unsaved truncation");
        page.messages.push(json!({"role":"char", "data":"New.", "chatId":"n3"}));
        let mut context = page.request(3, &json!("New."));
        context.context = Some(serde_json::from_value(json!({"characterId":"character", "conversationId":"conversation", "presetId":"preset-a",
            "revision":page.revision, "totalMessages":4, "index":3, "chatId":"n3",
            "nativeHistory":{"edits":[{"start":4, "deleteCount":1, "messages":[]}]}})).unwrap());
        let other = page.sessions.start_with(context, |context, budget| page.sessions.load(context, &page.access, budget));
        assert_eq!(wire(&other), stale, "the stored row is another message");
    });
}

/// A rule that reads a message the store no longer has at that revision is not left out: the page asks for the row again.
#[test]
fn a_row_whose_revision_went_away_is_captured_again() {
    on_stack(|| {
        let messages: Vec<Value> = (0..120).map(|index| json!({"role":if index % 2 == 0 { "user" } else { "char" },
            "data":format!("Row {index}."), "chatId":format!("m{index}")})).collect();
        let rules = json!([rule("$", "{{previouschatlog::3}}"), rule("Hi", "Hey")]);
        let mut page = Page::open(&json!({"index":101, "text":"Hi.", "messages":messages, "character":{"customscript":rules}}));
        let session = page.start(101, &json!("Hi."))["session"].as_u64().unwrap() as u32;
        page.store.lock().unwrap().release_all_revision_leases().unwrap();
        assert_eq!(page.resume(session, page.run_scripts()), json!({"declined":"display-stale"}));
        let shown = page.show(101, &json!("Hi."));
        assert_eq!(shown.value["text"], "Hey.Row 3.");

        // The page does not run a plugin again, so what ran up to it stays. No other row holds the messages here.
        page.sessions.cancel(shown.session);
        page.plugins = 1;
        let session = page.start(101, &json!("Hi."))["session"].as_u64().unwrap() as u32;
        assert_eq!(page.resume(session, page.run_scripts())["step"]["value"]["kind"], "plugin");
        page.store.lock().unwrap().release_all_revision_leases().unwrap();
        let done = page.resume(session, json!({"kind":"scriptReply", "value":{"kind":"plugin", "text":"Hi.|plugin"}}));
        assert_eq!((&done["step"]["value"]["text"], &done["step"]["value"]["skipped"]), (&json!("Hi.|plugin"), &json!(["regex"])), "{done}");

        // Nor does a listener run a second time.
        let code = format!("count = 0\n{}", listen("count = count + 1 setChatVar(id, 'mood', 'written') return value .. count"));
        let page = Page::open(&json!({"index":101, "text":"Hi.", "messages":messages, "character":{"customscript":rules}, "lua":[code]}));
        let session = page.start(101, &json!("Hi."))["session"].as_u64().unwrap() as u32;
        page.store.lock().unwrap().release_all_revision_leases().unwrap();
        let done = page.resume(session, page.run_scripts());
        assert_eq!((&done["step"]["value"]["text"], &done["step"]["value"]["skipped"]), (&json!("Hi.1"), &json!(["regex"])), "{done}");
        assert_eq!(done["step"]["value"]["variables"], json!([{"name":"mood", "value":"written"}]), "{done}");
    });
}

/// Each range counts the messages as the ranges before it left them.
#[test]
fn unsaved_ranges_apply_in_order() {
    on_stack(|| {
        let message = |id: &str| json!({"role":"char", "data":id, "chatId":id});
        let all = listen("local out = '' for i = 0, getChatLength(id) - 1 do out = out .. '|' .. getChatData(id, i) end return out");
        let mut page = Page::open(&json!({"index":1, "text":"m1", "messages":(0..5).map(|index| message(&format!("m{index}"))).collect::<Vec<_>>(), "lua":[all]}));
        page.ranges = Some(json!([
            {"start":1, "deleteCount":0, "messages":[message("a"), message("b")]},
            {"start":0, "deleteCount":1, "messages":[]},
            {"start":1, "deleteCount":2, "messages":[message("c")]},
            {"start":5, "deleteCount":0, "messages":[message("d")]},
        ]));
        page.messages = ["a", "c", "m2", "m3", "m4", "d"].map(message).into();
        assert_eq!(page.show(2, &json!("m2")).value["text"], "|a|c|m2|m3|m4|d");

        let mut declined = |ranges: Value| { page.ranges = Some(ranges); page.start(2, &json!("m2")) };
        assert_eq!(declined(json!([{"start":9, "deleteCount":0, "messages":[message("d")]}])), json!({"declined":"display-edits"}));
        assert_eq!(declined(json!([{"start":4, "deleteCount":2, "messages":[]}])), json!({"declined":"display-edits"}));
        assert_eq!(declined(json!([{"start":5, "deleteCount":0, "messages":["d"]}])), json!({"declined":"display-edits"}));
        assert_eq!(declined(json!([])), json!({"declined":"display-stale"}), "the page has a message no range brings");
    });
}

/// A screenshot reads the revision it began with, through a lease that ends when the page says so.
#[test]
fn a_lease_the_page_holds_outlives_the_revision_and_the_display() {
    on_stack(|| {
        let rules = json!([{"comment":"", "in":"$", "out":"|{{user}}|{{lastmessage}}", "type":"editdisplay", "ableFlag":false}]);
        let page = Page::open(&json!({"index":1, "text":"Hi.", "character":{"customscript":rules}}));
        let capture_from = |access: &StoreAccess, revision: i64, lease: Option<&str>| {
            let mut request = page.request(1, &json!("Hi."));
            let mut history = json!({"edits":page.edits()});
            if let Some(lease) = lease { history["lease"] = json!(lease); }
            request.context = Some(serde_json::from_value(json!({"characterId":"character", "conversationId":"conversation", "presetId":"preset-a",
                "revision":revision, "totalMessages":page.messages.len(), "index":1, "chatId":page.messages[1]["chatId"], "nativeHistory":history})).unwrap());
            let start = wire(&page.sessions.start_with(request, |context, budget| page.sessions.load(context, access, budget)));
            let Some(session) = start["session"].as_u64() else { return start };
            let mut run = page.run_scripts();
            run["live"] = json!(false);
            run.as_object_mut().unwrap().remove("history");
            let done = page.resume(session as u32, run);
            page.sessions.cancel(session as u32);
            done["step"]["value"]["text"].clone()
        };
        let capture = |revision, lease| capture_from(&page.access, revision, lease);
        let busy: StoreAccess = Arc::new(|_| Err(StoreError::CommitBusy.into()));
        assert_eq!(capture_from(&busy, page.revision, None), json!({"declined":"display-stale"}), "a commit that held the store asks again");
        let lease = page.store.lock().unwrap().acquire_revision(page.revision).unwrap().lease;
        let shown = capture(page.revision, Some(&lease));
        page.store.lock().unwrap().commit(&WorkingSetCommit { expected_revision: page.revision,
            root_mutations: Some(vec![RootMutation::Set { key: "personas".into(), value: json!([{"id":"persona-a", "name":"Sol", "personaPrompt":""}]) },
                RootMutation::Set { key: "username".into(), value: json!("Sol") }]), ..Default::default() }).unwrap();
        let current = page.store.lock().unwrap().revision().unwrap();
        assert!(capture(current, None).as_str().is_some_and(|text| text.starts_with("Hi.|Sol|")));
        assert_eq!(capture(page.revision, None), json!({"declined":"display-stale"}));
        assert_eq!(capture(page.revision, Some(&lease)), shown, "the later save is not read");
        assert!(shown.as_str().is_some_and(|text| text.starts_with("Hi.|") && !text.contains("Sol")), "{shown}");
        assert!(page.store.lock().unwrap().read_root(Some(&lease)).is_ok(), "the display released a lease it does not own");
        assert_eq!(capture(current, Some(&lease)), json!({"declined":"revision"}), "the lease is of another revision");
    });
}

#[test]
fn an_avatar_request_waits_for_the_page() {
    on_stack(|| {
        let code = listen("return value .. getCharacterImage(id) .. getPersonaImage(id)");
        let page = Page::open(&json!({"index":1, "text":"Hi.", "lua":[code]}));
        let session = page.start(1, &json!("Hi."))["session"].as_u64().unwrap() as u32;
        let answer = |value: Value| { let mut value = value; value["kind"] = json!("avatar"); json!({"kind":"scriptReply", "value":value}) };
        assert_eq!(page.resume(session, page.run_scripts())["step"]["value"], json!({"kind":"avatar", "avatar":"character"}));
        assert_eq!(page.resume(session, answer(json!({"text":"{{inlayed::face}}"})))["step"]["value"], json!({"kind":"avatar", "avatar":"persona"}));
        assert_eq!(page.resume(session, answer(json!({})))["step"]["value"]["text"], "Hi.{{inlayed::face}}");
    });
}

/// What does not fit is left out, and what ran before it stays: a retry would run the listeners again.
#[test]
fn a_result_past_the_memory_of_the_display_keeps_the_text_and_the_writes() {
    on_stack(|| {
        let case = json!({"index":1, "text":"Hi.", "lua":[listen("setChatVar(id, 'mood', 'written') return string.rep('x', 3000000)")]});
        let mut page = Page::new(RenderDisplaySessions::with_caps(2 << 20, 8 << 20), &listener_cases(), &case);
        let shown = page.show(1, &json!("Hi."));
        assert_eq!(shown.value["text"], "Hi.");
        assert_eq!(shown.variables, [json!({"name":"mood", "value":"written"})]);
        assert_eq!((&shown.value["skipped"], &shown.value["regexTimedOut"]), (&json!(["regex"]), &json!(true)));
    });
}

/// A helper that returns a table, one that nothing waits for, and a function this display does not offer.
#[test]
fn a_listener_waits_for_its_helpers_and_its_errors_leave_the_next_one_running() {
    on_stack(|| {
        let helper = format!("local pair = async(function(value) return {{ value = value }} end)\n{}",
            listen("local text = value .. pair(' [helper]'):await().value pair('forgotten'):next(function() setChatVar(id, 'mood', 'late') end) return text"));
        let mut page = Page::open(&json!({"index":1, "text":"Hi.",
            "lua":[helper, listen("return value .. alertInput(id, 'Name?'):await().missing"), listen("return value .. ' [next]'")]}));
        let shown = page.show(1, &json!("Hi."));
        assert_eq!((&shown.value["text"], shown.value.get("skipped")), (&json!("Hi. [helper] [next]"), None));
        assert_eq!(shown.variables, Vec::<Value>::new());
    });
}

#[test]
fn a_page_load_starts_the_listeners_afresh() {
    on_stack(|| {
        let code = format!("count = 0\n{}", listen("count = count + 1 return value .. count"));
        let mut page = Page::open(&json!({"index":1, "text":"Hi.", "lua":[code]}));
        assert_eq!(page.show(1, &json!("Hi.")).value["text"], "Hi.1");
        assert_eq!(page.show(1, &json!("Hi.")).value["text"], "Hi.2");
        let waiting = page.start(1, &json!("Hi."))["session"].as_u64().unwrap() as u32;
        page.sessions.reset_renderer_session();
        page.store.lock().unwrap().release_all_revision_leases().unwrap();
        assert_eq!(page.resume(waiting, page.run_scripts()), json!({"declined":"display-session"}));
        assert_eq!(page.show(1, &json!("Hi.")).value["text"], "Hi.1");
    });
}

#[test]
fn a_cancelled_display_ends_its_listener() {
    on_stack(|| {
        let deadlines = Deadlines { listener: Duration::from_secs(120), ..Deadlines::default() };
        let mut page = Page::new(RenderDisplaySessions::new(SESSION_BYTES, TOTAL_BYTES, deadlines), &listener_cases(),
            &json!({"index":1, "text":"Hi.", "lua":[listen("if value == 'Hi.' then while true do end end return value .. '|heard'")]}));
        let session = page.start(1, &json!("Hi."))["session"].as_u64().unwrap() as u32;
        let started = Instant::now();
        let response = std::thread::scope(|scope| {
            let running = std::thread::Builder::new().stack_size(8 << 20).spawn_scoped(scope, || page.resume(session, page.run_scripts())).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            page.sessions.cancel(session);
            running.join().unwrap()
        });
        assert_eq!(response, json!({"failed":"budget"}));
        // The next row of the card gets the engine.
        assert_eq!(page.show(1, &json!("Other.")).value["text"], "Other.|heard");
        assert!(started.elapsed() < Duration::from_secs(60), "a row waited for the listener's own limit");
    });
}

/// A page that shows `text` as the reply after the five base messages, and a listener body for its card.
fn streamed(sessions: RenderDisplaySessions, text: &str, listener: &str, character: Value) -> Page {
    let file = listener_cases();
    let mut messages = file["base"]["messages"].as_array().unwrap().clone();
    let stored = messages.clone();
    messages.push(json!({"role":"char", "data":text, "chatId":"live"}));
    Page::new(sessions, &file, &json!({"index":5, "text":text, "messages":messages, "stored":stored, "stream":[[0, text]],
        "character":character, "lua":[listen(listener)]}))
}

/// Every partial text is another one, so without the reply's own memory a listener would hold up each of them.
#[test]
fn a_listener_that_times_out_is_left_out_of_the_rest_of_the_streamed_reply() {
    on_stack(|| {
        let deadlines = Deadlines { listener: Duration::from_secs(1), ..Deadlines::default() };
        let mut page = streamed(RenderDisplaySessions::new(SESSION_BYTES, TOTAL_BYTES, deadlines), "One",
            "if getChatVar(id, 'slow') == 'yes' then while true do end end return value .. '|heard'", json!({}));
        page.state.insert("$slow".into(), json!("yes"));
        let show = |page: &mut Page, text: &str| {
            // The timeout also skips the displays asked for before it.
            std::thread::sleep(Duration::from_millis(5));
            page.reply.as_mut().unwrap().message["data"] = json!(text);
            let shown = page.show(5, &json!(text)).value;
            (shown["text"].as_str().unwrap().to_owned(), shown["timedOut"] == true)
        };
        assert_eq!(show(&mut page, "One"), ("One".into(), true));
        page.state.insert("$slow".into(), json!("no"));
        assert_eq!(show(&mut page, "One two"), ("One two".into(), false));
        page.reply.as_mut().unwrap().ticket = 2;
        assert_eq!(show(&mut page, "One two"), ("One two|heard".into(), false), "another send");
        // The stored row of the first reply.
        let reply = page.reply.take().unwrap().message;
        page.messages.push(reply);
        assert_eq!(page.show(5, &json!("One two")).value["text"], "One two|heard");
    });
}

#[test]
fn a_streamed_reply_is_displayed_only_as_the_last_message() {
    on_stack(|| {
        let superseded = json!({"declined":"display-live"});
        let start = |page: &Page, index| page.start(index, &json!("Hi."))["session"].as_u64().unwrap() as u32;
        let mut page = streamed(RenderDisplaySessions::default(), "Hi.", "return value .. getChatLength(id)", json!({}));
        let session = start(&page, 5);
        assert_eq!(page.resume(session, page.run_scripts())["step"]["value"]["text"], "Hi.6");
        // The stored reply arrives while the pass waits for its turn.
        let session = start(&page, 5);
        page.messages.push(json!({"role":"char", "data":"Hi.", "chatId":"live"}));
        assert_eq!(page.resume(session, page.run_scripts()), superseded);

        // Continue: the reply is the last message with more text.
        page.reply.as_mut().unwrap().continues = true;
        let session = start(&page, 5);
        assert_eq!(page.resume(session, page.run_scripts())["step"]["value"]["text"], "Hi.6");
        let session = start(&page, 5);
        page.messages[5]["chatId"] = json!("other");
        assert_eq!(page.resume(session, page.run_scripts()), superseded);
    });
}

/// The page leaves a text out when it is the delivered one, whatever an `@@inject` left in the row.
#[test]
fn an_answer_without_a_text_is_the_delivered_reply() {
    on_stack(|| {
        let rules = json!([rule("shown", "hidden"), rule("secret", "@@inject"), rule("hidden ", "shown secret")]);
        let mut page = streamed(RenderDisplaySessions::default(), "shown secret", "return value", json!({"customscript":rules}));
        let shown = page.show(5, &json!("shown secret"));
        assert_eq!((&shown.value["text"], &page.reply.as_ref().unwrap().message["data"]), (&json!("shown secret"), &json!("hidden secret")));
        let done = page.resume(shown.session, json!({"kind":"scripts"}));
        assert_eq!(done["step"]["html"], "<p>shown secret</p>\n", "{done}");
    });
}

/// A live reply after the stored messages runs the display triggers and rules over a history Rust reads.
#[test]
fn a_transient_row_reads_the_stored_messages_on_demand() {
    on_stack(|| {
        let trigger = json!({"comment":"", "type":"display", "conditions":[{"type":"exists", "value":"streaming", "type2":"loose", "depth":1}],
            "effect":[{"type":"v2SetDisplayState", "value":"seen", "valueType":"value", "indent":0}]});
        let page = Page::open(&json!({"index":4, "text":"Good to hear.", "character":{"triggerscript":[trigger],
            "customscript":[rule(&"a".repeat((1 << 18) + 1), "X"), rule("$", "|{{lastmessage}}|{{previouscharchat}}")]}}));
        let mut request = page.request(4, &json!("streaming reply"));
        request.context = Some(serde_json::from_value(json!({"characterId":"character", "conversationId":"conversation", "presetId":"preset-a",
            "revision":page.revision, "totalMessages":5, "index":5, "chatId":"live", "nativeHistory":{"edits":[]},
            "transient":{"role":"char", "chatId":"live", "data":"streaming reply"}})).unwrap());
        let start = wire(&page.sessions.start_with(request, |context, budget| page.sessions.load(context, &page.access, budget)));
        let mut run = page.run_scripts();
        run["live"] = json!(false);
        run.as_object_mut().unwrap().remove("history");
        let done = page.resume(start["session"].as_u64().unwrap() as u32, run);
        assert_eq!(done["step"]["value"]["text"], "seen|streaming reply|Quiet today. Code 9.", "{done}");
        assert_eq!(done["step"]["value"]["skipped"], json!(["regex"]), "the rule no engine here runs");
    });
}

#[test]
fn probe_display_row_cost() {
    on_stack(|| {
        let lore = |megabytes: usize| -> Value {
            let content = "The old library keeps {{char}} and its books in the north tower. ".repeat(63);
            json!((0..megabytes * 256).map(|index| json!({"key":format!("key{index}"), "secondkey":"", "insertorder":100, "comment":format!("entry {index}"),
                "content":content, "mode":"normal", "alwaysActive":false, "selective":false})).collect::<Vec<_>>())
        };
        let rules = |count: usize| -> Vec<Value> { (0..count).map(|index| match index % 5 {
            0 => rule(&format!("<tag{index}>([\\s\\S]*?)</tag{index}>"), "<div class=\"a\">$1</div>"),
            1 => rule(&format!("\\[Name{index}: (.*?) \\| Age: (\\d+) \\| Mood: (.*?)\\]"), "<b>$1</b> $2 $3"),
            2 => rule(&format!("(?<!\\w)word{index}(?!\\w)"), "<i>$&</i>"),
            3 => rule(&format!("^#{index} (.+)$"), "<h1>$1</h1>"),
            _ => rule(&format!("\\{{\\{{img::(pic{index}[^}}]*)\\}}\\}}"), "<img src=\"{{raw::$1}}\">"),
        }).collect() };
        let text = |units: usize| "\"Good evening,\" she says and *closes* the door. word7 [Name1: Ann | Age: 20 | Mood: calm]\nThe rain goes on.\n\n".repeat(units / 110 + 1);
        let cases = [
            ("plain", 4000, json!({})), ("lore 2 MB", 4000, json!({"globalLore":lore(2)})), ("lore 8 MB", 4000, json!({"globalLore":lore(8)})),
            ("lore 16 MB", 4000, json!({"globalLore":lore(16)})), ("lore 32 MB", 4000, json!({"globalLore":lore(32)})),
            ("rules 30", 4000, json!({"customscript":rules(30)})), ("rules 150", 4000, json!({"customscript":rules(150)})),
            ("lore 4 MB", 4000, json!({"globalLore":lore(4)})), ("lore 6 MB", 4000, json!({"globalLore":lore(6)})),
            ("image 1 MB in a rule", 4000, json!({"customscript":[rule("word7", &format!("<img src=\"data:image/png;base64,{}\">", "iVBORw0KGgoA".repeat(87_000)))]})),
            ("image 4 MB in a rule", 4000, json!({"customscript":[rule("word7", &format!("<img src=\"data:image/png;base64,{}\">", "iVBORw0KGgoA".repeat(350_000)))]})),
            ("image 4 MB in a rule that does not match", 4000, json!({"customscript":[rule("word99", &format!("<img src=\"data:image/png;base64,{}\">", "iVBORw0KGgoA".repeat(350_000)))]})),
            ("lore 256 KB", 4000, json!({"globalLore":lore(1).as_array().unwrap()[..64].to_vec()})), ("lore 1 MB", 4000, json!({"globalLore":lore(1)})),
            ("one image 500 KB", 4000, json!({"customscript":[rule("^\\\"Good", &format!("<img src=\"data:image/png;base64,{}\">", "iVBORw0KGgoA".repeat(41_666)))]})),
            ("one image 1 MB", 4000, json!({"customscript":[rule("^\\\"Good", &format!("<img src=\"data:image/png;base64,{}\">", "iVBORw0KGgoA".repeat(87_000)))]})),
            ("one image 2 MB", 4000, json!({"customscript":[rule("^\\\"Good", &format!("<img src=\"data:image/png;base64,{}\">", "iVBORw0KGgoA".repeat(174_000)))]})),
            ("one image 3 MB", 4000, json!({"customscript":[rule("^\\\"Good", &format!("<img src=\"data:image/png;base64,{}\">", "iVBORw0KGgoA".repeat(262_000)))]})),
            ("one image 3 MB and a macro", 4000, json!({"customscript":[rule("^\\\"Good", &format!("<img src=\"data:image/png;base64,{}\">{{{{char}}}}", "iVBORw0KGgoA".repeat(262_000)))]})),
            ("one image 6 MB", 4000, json!({"customscript":[rule("^\\\"Good", &format!("<img src=\"data:image/png;base64,{}\">", "iVBORw0KGgoA".repeat(524_000)))]})),
            ("rules 150 long", 20000, json!({"customscript":rules(150)})), ("rules 150 lore 2 MB", 4000, json!({"customscript":rules(150), "globalLore":lore(2)})),
        ];
        for (name, units, character) in cases {
            let data = json!(text(units));
            let page = Page::open(&json!({"index":4, "text":data, "stored":Value::Null, "character":character}));
            let mut times = Vec::new();
            let mut last = Value::Null;
            for _ in 0..8 {
                let started = Instant::now();
                let start = page.start(4, &data);
                let read = started.elapsed();
                let Some(session) = start["session"].as_u64() else { last = start; break };
                let ran = page.resume(session as u32, page.run_scripts());
                let scripts = started.elapsed();
                last = json!({"kind":ran["step"]["value"]["kind"], "skipped":ran["step"]["value"]["skipped"], "declined":ran["declined"], "failed":ran["failed"]});
                let done = page.resume(session as u32, json!({"kind":"scripts"}));
                if done["step"]["html"].is_null() { last["html"] = json!(done.to_string().chars().take(200).collect::<String>()); }
                times.push((read.as_millis(), scripts.as_millis(), started.elapsed().as_millis()));
            }
            println!("PROBE row {name}: (start, scripts, all) ms {times:?} {last}");
        }
    });
}

/// `renderCommand` of the page: three commands at a time, the others in their order.
#[derive(Default)]
struct ProbeGate(std::sync::Mutex<(usize, std::collections::VecDeque<std::sync::mpsc::Sender<()>>)>);

impl ProbeGate {
    fn run<T>(&self, command: impl FnOnce() -> T) -> T {
        let turn = {
            let mut state = self.0.lock().unwrap();
            if state.0 < 3 { state.0 += 1; None } else {
                let (next, turn) = std::sync::mpsc::channel();
                state.1.push_back(next);
                Some(turn)
            }
        };
        if let Some(turn) = turn { turn.recv().unwrap(); }
        let value = command();
        let mut state = self.0.lock().unwrap();
        match state.1.pop_front() { Some(next) => next.send(()).unwrap(), None => state.0 -= 1 }
        value
    }
}

/// Every mounted row asks for its display at once, as after a change of a variable, with the three commands at a time,
/// the turns of an ordered pass and the tries of the page.
#[test]
fn probe_rows_at_once() {
    on_stack(|| {
        let mut file = listener_cases();
        for quarters in [0usize, 1, 4, 8, 16, 32, 64] {
            let content = "The old library keeps {{char}} and its books in the north tower. ".repeat(63);
            let lore: Vec<Value> = (0..quarters * 64).map(|index| json!({"key":format!("key{index}"), "secondkey":"", "insertorder":100, "comment":format!("entry {index}"),
                "content":content, "mode":"normal", "alwaysActive":false, "selective":false})).collect();
            for (rows, ordered) in [(6usize, true), (12, true), (24, true), (24, false)] {
                let text = "\"Good evening,\" she says and *closes* the door. [HP: 4/9] The rain goes on.\n\n".repeat(40);
                let messages: Vec<Value> = (0..rows).map(|index| json!({"role":if index % 2 == 0 { "user" } else { "char" }, "data":text, "chatId":format!("m{index}")})).collect();
                file["base"]["messages"] = json!(messages);
                let case = json!({"index":0, "text":text, "character":{"globalLore":lore,
                    "customscript":[rule("\\[HP: (\\d+)/(\\d+)\\]", "<b>$1</b>"), rule("\"([^\"]+)\"", "<q>$1</q>"), rule("\\*(.+?)\\*", "<i>$1</i>")]}});
                let page = Page::open_with(&file, &case);
                let text = json!(text);
                let (gate, turns) = (ProbeGate::default(), std::sync::Mutex::new(()));
                let began = Instant::now();
                let results: Vec<(Option<String>, u32, u128)> = std::thread::scope(|scope| {
                    let (page, text, gate, turns) = (&page, &text, &gate, &turns);
                    let running: Vec<_> = (0..rows).map(|index| std::thread::Builder::new().stack_size(8 << 20).spawn_scoped(scope, move || {
                        let mut attempt = 0;
                        loop {
                            let turn = || std::thread::sleep(Duration::from_millis(4));
                            let reason = 'pass: {
                                let start = gate.run(|| page.start(index as i64, text));
                                let Some(session) = start["session"].as_u64() else { break 'pass start };
                                let session = session as u32;
                                turn();
                                let ran = {
                                    let _turn = ordered.then(|| turns.lock().unwrap());
                                    let ran = gate.run(|| page.resume(session, page.run_scripts()));
                                    turn();
                                    ran
                                };
                                if ran["step"]["value"]["kind"] != "done" { break 'pass ran; }
                                if !ran["step"]["value"]["skipped"].is_null() { break 'pass ran; }
                                let shown = ran["step"]["value"]["text"].clone();
                                let mut done = gate.run(|| page.resume(session, json!({"kind":"scripts", "text":shown})));
                                while done["step"]["kind"] == "highlights" || done["step"]["kind"] == "math" || done["step"]["kind"] == "inlays" {
                                    let kind = done["step"]["kind"].clone();
                                    let reply = if kind == "inlays" { json!({"kind":kind, "inlays":[]}) } else { json!({"kind":kind, "values":[]}) };
                                    turn();
                                    done = gate.run(|| page.resume(session, reply.clone()));
                                }
                                if done["step"]["kind"] != "done" { break 'pass done; }
                                page.sessions.cancel(session);
                                return (None, attempt, began.elapsed().as_millis());
                            };
                            let name = ["declined", "failed"].iter().find_map(|kind| reason[*kind].as_str()).map_or_else(|| reason.to_string().chars().take(200).collect(), str::to_owned);
                            if !["display-memory", "display-session"].contains(&name.as_str()) || attempt >= if name == "display-memory" { 10 } else { 5 } {
                                return (Some(name), attempt, began.elapsed().as_millis());
                            }
                            std::thread::sleep(Duration::from_millis(500.min(20 << attempt)));
                            attempt += 1;
                        }
                    }).unwrap()).collect();
                    running.into_iter().map(|row| row.join().unwrap()).collect()
                });
                let gave_up: Vec<_> = results.iter().filter_map(|row| row.0.clone()).collect();
                println!("PROBE at once: lorebook {} KB, {rows} rows, ordered {ordered}: shown {}, most tries {}, first {} ms, last {} ms, gave up {gave_up:?}", quarters * 256,
                    rows - gave_up.len(), results.iter().map(|row| row.1).max().unwrap() + 1, results.iter().map(|row| row.2).min().unwrap(),
                    results.iter().map(|row| row.2).max().unwrap());
            }
        }
        // One row alone: what it holds between its commands.
        for quarters in [0usize, 4, 16, 32] {
            let content = "The old library keeps {{char}} and its books in the north tower. ".repeat(63);
            let lore: Vec<Value> = (0..quarters * 64).map(|index| json!({"key":format!("key{index}"), "secondkey":"", "insertorder":100, "comment":format!("entry {index}"),
                "content":content, "mode":"normal", "alwaysActive":false, "selective":false})).collect();
            let text = "One line.".to_owned();
            file["base"]["messages"] = json!([{"role":"char", "data":text, "chatId":"m0"}]);
            let page = Page::open_with(&file, &json!({"index":0, "text":text, "character":{"globalLore":lore}}));
            let started = page.start(0, &json!(text));
            let held = page.sessions.lock().waiting.values().map(|entry| entry.budget.owned_bytes()).sum::<usize>();
            println!("PROBE held: lorebook {} KB, a waiting row holds {} KB {}", quarters * 256, held >> 10, started["declined"]);
        }
    });
}

/// Puts `database` in place of the library in `store` and returns the new revision.
fn probe_replace(store: &Mutex<PersistentStore>, database: &Value) -> i64 {
    let mut store = store.lock().unwrap();
    let mut root = database.clone();
    let mut take = |name: &str| root.as_object_mut().unwrap().remove(name).unwrap();
    let (characters, presets) = (take("characters"), take("botPresets"));
    let (stage, revision) = (store.replace_begin().unwrap().staging_id, store.revision().unwrap());
    store.replace_put_root(&stage, &root).unwrap();
    store.replace_put_presets(&stage, presets.as_array().unwrap()).unwrap();
    store.replace_add_characters(&stage, characters.as_array().unwrap()).unwrap();
    store.replace_commit(&stage, Some(revision)).unwrap();
    store.revision().unwrap()
}

/// One lorebook of the random library.
#[derive(Clone)]
struct ProbeBook { name: String, version: u64, long: bool, older: bool }

impl ProbeBook {
    fn new(name: &str) -> Self { Self { name: name.into(), version: 0, long: true, older: false } }

    fn entries(&self, long: bool) -> Value {
        let content = format!("{}#{} of {{{{user}}}}", self.name, self.version);
        let filler = "x".repeat(if self.long && long { 20 << 10 } else { 1 });
        if self.older { return json!([{"comment":"same", "content":format!("@@end\n{content} <user>"), "activationPercent":50}, lore_entry("filler", &filler)]); }
        json!([lore_entry("same", &content), lore_entry("filler", &filler), lore_entry("same", "again")])
    }
}

/// The parts of `text` with each run of the filler as one letter.
fn probe_short(text: &str) -> String {
    let mut out = String::new();
    for letter in text.chars() { if letter != 'x' || !out.ends_with('x') { out.push(letter); } }
    out
}

/// Random edits, module toggles, moves and chat switches on one page, whose lists stay beside the records, against a
/// new page over a new store each time, whose lists are short and stay in them.
#[test]
fn probe_random_lorebooks() {
    on_stack(|| {
        let (mut same, mut different) = (0, 0);
        for start in [7u64, 99, 12345] {
            let mut seed = start;
            let mut next = move |below: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % below };
            let mut books = vec![ProbeBook::new("global"), ProbeBook::new("chat one"), ProbeBook::new("chat two")];
            let mut modules: Vec<(String, ProbeBook)> = (0..4).map(|at| (format!("module-{at}"), ProbeBook::new(&format!("module {at}")))).collect();
            modules[1].1.older = true;
            let (mut enabled, mut own, mut chat) = (vec!["module-0".to_owned(), "module-1".to_owned()], vec!["module-2".to_owned()], 0usize);
            let code = listen("for _, entry in ipairs(getLoreBooks(id, 'same')) do value = value .. '|' .. entry.content end return value .. #getLoreBooks(id, 'filler')");
            let file = listener_cases();
            let case = |books: &[ProbeBook], modules: &[(String, ProbeBook)], enabled: &[String], own: &[String], chat: usize, long: bool| {
                json!({"index":1, "text":"Hi.", "lua":[code], "root":{"enabledModules":enabled, "modules":modules.iter().map(|(id, book)|
                    json!({"id":id, "name":id, "description":"", "namespace":id, "lorebook":book.entries(long), "regex":[], "trigger":[], "assets":[]})).collect::<Vec<_>>()},
                    "character":{"globalLore":books[0].entries(long), "customscript":[rule("^Hi", "{{lorebook}}")]},
                    "conversation":{"localLore":books[1 + chat].entries(long), "modules":own}})
            };
            let whole = |books: &[ProbeBook], modules: &[(String, ProbeBook)], enabled: &[String], own: &[String]| {
                let case = case(books, modules, enabled, own, 0, true);
                let mut library = listener_database(&file, &case, &live_messages(&file, &case));
                let mut other = library["characters"][0]["chats"][0].clone();
                (other["id"], other["name"], other["localLore"]) = (json!("other"), json!("Other"), books[2].entries(true));
                library["characters"][0]["chats"].as_array_mut().unwrap().push(other);
                library
            };
            let mut page = Page::open_with(&file, &case(&books, &modules, &enabled, &own, 0, true));
            for step in 0..60 {
                let mut names = Vec::new();
                let mut toggled = false;
                for _ in 0..1 + next(2) {
                    let action = next(8);
                    names.push(action);
                    match action {
                        0 | 1 => { let at = next(3) as usize; books[at].version += 1; }
                        2 => { let at = next(3) as usize; books[at].long = !books[at].long; }
                        3 => { let at = next(4) as usize; modules[at].1.version += 1; }
                        4 => { let at = next(4) as usize; modules[at].1.long = !modules[at].1.long; }
                        5 => { let (a, b) = (next(4) as usize, next(4) as usize); modules.swap(a, b); }
                        6 => {
                            let id = format!("module-{}", next(4));
                            if let Some(at) = enabled.iter().position(|known| *known == id) { enabled.remove(at); } else { enabled.push(id); }
                            toggled = true;
                        }
                        _ => chat = 1 - chat,
                    }
                }
                if next(5) == 0 { own = if own.is_empty() { vec![format!("module-{}", next(4))] } else { Vec::new() }; toggled = false; names.push(9); }
                // A toggle alone is a commit of the root, everything else a replaced library.
                page.revision = if toggled && names.iter().all(|name| [6, 7].contains(name)) {
                    let mut store = page.store.lock().unwrap();
                    store.commit(&WorkingSetCommit { expected_revision: page.revision,
                        root_mutations: Some(vec![RootMutation::Set { key: "enabledModules".into(), value: json!(enabled) }]), ..Default::default() }).unwrap();
                    store.revision().unwrap()
                } else { probe_replace(&page.store, &whole(&books, &modules, &enabled, &own)) };
                page.chat = ["conversation", "other"][chat];
                let shown = page.show(1, &json!("Hi.")).value;
                let expected = Page::open_with(&file, &case(&books, &modules, &enabled, &own, chat, false)).show(1, &json!("Hi.")).value;
                let (shown, expected) = (format!("{} {}", probe_short(shown["text"].as_str().unwrap_or("none")), shown["skipped"]),
                    format!("{} {}", probe_short(expected["text"].as_str().unwrap_or("none")), expected["skipped"]));
                if shown == expected { same += 1; } else {
                    different += 1;
                    println!("PROBE DIFFERENT lorebooks {start} step {step} {names:?}:\n  long  {}\n  short {}", &shown[..shown.len().min(900)], &expected[..expected.len().min(900)]);
                }
                if step == 0 { println!("PROBE sample {}", expected.chars().take(700).collect::<String>()); }
            }
        }
        println!("PROBE total lorebooks same {same} different {different}");
    });
}

/// What a macro and a listener show of a lorebook, by its size.
#[test]
fn probe_macro_sizes() {
    on_stack(|| {
        for kilobytes in [256usize, 512, 1024, 2048, 3072, 4096, 6144, 8192, 12288] {
            let content = "The old library keeps {{char}} and its books in the north tower. ".repeat(63);
            let lore: Vec<Value> = (0..kilobytes / 4).map(|index| json!({"key":format!("key{index}"), "secondkey":"", "insertorder":100, "comment":format!("entry {index}"),
                "content":content, "mode":"normal", "alwaysActive":false, "selective":false})).collect();
            for (name, out) in [("print", "{{lorebook}}"), ("length", "{{arraylength::{{lorebook}}}}"), ("element", "{{arrayelement::{{lorebook}}::0}}"),
                ("one name", "{{dictelement::{{arrayelement::{{lorebook}}::1}}::comment}}"),
                ("names", "{{#each {{lorebook}} as e}}[{{dictelement::{{slot::e}}::comment}}]{{/each}}"), ("listener", "")] {
                let lua = if out.is_empty() { json!([listen("return value .. #getLoreBooks(id, 'entry 3') .. getLoreBooks(id, 'entry 5')[1].content")]) } else { json!([]) };
                let rules = if out.is_empty() { json!([]) } else { json!([rule("^Hi", out)]) };
                let mut page = Page::open(&json!({"index":1, "text":"Hi.", "character":{"globalLore":lore, "customscript":rules}, "lua":lua}));
                let mut times = Vec::new();
                let mut last = Value::Null;
                for _ in 0..3 {
                    let started = Instant::now();
                    last = page.show(1, &json!("Hi.")).value;
                    times.push(started.elapsed().as_millis());
                }
                let text = last["text"].as_str().unwrap_or("none");
                println!("PROBE macro {kilobytes} KB {name}: {times:?} ms, {} units, skipped {}, past a limit {}: {}", text.encode_utf16().count(), last["skipped"], last["regexTimedOut"],
                    text.chars().take(60).collect::<String>().replace('\n', " "));
            }
        }
    });
}
