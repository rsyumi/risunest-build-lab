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
        Self { sessions, store, access, revision, stored: stored_messages, messages, recovery: case["recovery"] == true,
            state: merge(&file["base"]["conversation"], &case["conversation"])["scriptstate"].as_object().cloned().unwrap_or_default(),
            plugins: case["plugins"].as_u64().unwrap_or(0), ranges: None, reply, directory }
    }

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
        for (key, value) in [("characterId", "character"), ("conversationId", "conversation"), ("presetId", "preset-a")] { context[key] = json!(value); }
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

/// A waiting session holds the sessions it waits in, and with them its store and the files the store has open.
impl Drop for Page {
    fn drop(&mut self) { self.sessions.reset_renderer_session(); }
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

        let stuck = crate::native_generation::stuck_pattern();
        let run = "a".repeat(3000);
        let test = json!({"type":"v2RegexTest", "valueType":"value", "value":format!("{run}!"), "regexType":"value", "regex":stuck, "flagsType":"value", "flags":"",
            "outputVar":"found", "indent":0});
        let trigger = json!({"comment":"", "type":"display", "conditions":[], "effect":[test,
            {"type":"v2SetDisplayState", "value":"found", "valueType":"var", "indent":0}]});
        for (character, text, shows) in [
            (json!({"customscript":[rule(&stuck, "X"), rule("Hi", "Hey")]}), format!("Hi. {run}"), format!("Hey. {run}")),
            (json!({"triggerscript":[trigger]}), "Hi.".to_owned(), "0".to_owned()),
        ] {
            let case = json!({"index":1, "text":text, "character":character, "lua":[]});
            let mut page = Page::open(&case);
            let mut tells = || {
                let shown = page.show(1, &case["text"]).value;
                assert_eq!(shown["text"], shows);
                shown["regexTimedOut"] == true
            };
            // Only the first display waits for the limit and tells it. Another test can load its page in between.
            assert!(tells());
            assert!((0..3).any(|_| !tells()));
            crate::render_display_regex::reset_display_limits();
            assert!(tells(), "a page that loads again tries every rule again");
        }
    });
}

/// The page looks the closest asset names up after the scripts, also without any, and not in display recovery.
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
        assert_eq!(shown(true, false, json!([])), (json!("Hi."), true));
        assert_eq!(shown(false, false, json!([])), (json!("Hi."), false));
        assert_eq!(shown(true, true, json!([])), (json!("Hi."), false));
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

/// Card makers put whole images into their rules.
#[test]
fn rules_past_the_memory_of_a_display_apply_to_every_text_of_the_chat() {
    on_stack(|| {
        let mut file = listener_cases();
        let image = format!("<img src=\"data:image/png;base64,{}\">", "iVBORw0KGgoA".repeat((1 << 20) / 12));
        let rules = |pattern: &str, out: &str| json!([rule(&format!("no {pattern}"), &image), rule(&format!("no other {pattern}"), &image), rule(pattern, out)]);
        file["base"]["preset"]["regex"] = rules("Hi", "Hey");
        file["base"]["root"]["modules"][0]["regex"] = rules("Hey", "Hello");
        let case = json!({"index":1, "text":"Hi.", "character":{"customscript":rules("\\.", "!")}, "lua":[]});
        let mut page = Page::new(RenderDisplaySessions::with_caps(4 << 20, 16 << 20), &file, &case);
        for index in [1, -1] {
            let shown = page.show(index, &case["text"]).value;
            assert_eq!((&shown["text"], shown.get("skipped")), (&json!("Hello!"), None), "{index}");
        }
        let context = json!({"characterId":"character", "conversationId":"conversation", "presetId":"preset-a", "revision":page.revision,
            "totalMessages":page.messages.len(), "index":1, "nativeHistory":{"edits":[]}});
        let text = crate::text_service::tests::display_text(&page.sessions, &page.access, json!({"context":context, "host":display_host(&expected()),
            "text":"Hi.", "live":true, "scripts":{"regexExcluded":false, "displayRecovery":false, "pluginEditDisplay":0}}));
        assert_eq!(text["step"]["text"], "Hello!", "{text}");

        // What a text shows still counts for it.
        let case = json!({"index":1, "text":"Hi.", "character":{"customscript":[rule("Hi", &image.repeat(4))]}, "lua":[]});
        let shown = Page::new(RenderDisplaySessions::with_caps(4 << 20, 16 << 20), &listener_cases(), &case).show(1, &case["text"]).value;
        assert_eq!((&shown["text"], &shown["skipped"]), (&json!("Hi."), &json!(["regex"])));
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
fn a_listener_reads_the_greetings_the_conversation_does_not_show() {
    on_stack(|| {
        let reader = listen("return value .. getCharacterFirstMessage(id, 1)");
        for lists in [json!({"lua":[reader]}), json!({"lua":[], "moduleLua":[reader]})] {
            let case = merge(&json!({"index":0, "text":"Hi. ", "character":{"alternateGreetings":["Shown.", "Hidden."]},
                "conversation":{"fmIndex":0}}), &lists);
            assert_eq!(Page::open(&case).show(0, &case["text"]).value["text"], "Hi. Hidden.", "{lists}");
        }
    });
}

#[test]
fn a_lorebook_too_long_to_print_is_reported() {
    on_stack(|| {
        let lorebook = json!([lore_entry("entry", &"x".repeat(5 << 20))]);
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
fn ordered_rows_reuse_only_a_current_display_lease() {
    on_stack(|| {
        let mut page = Page::open(&json!({"index":1, "text":"Hi.", "lua":[listen("return value")]}));
        Arc::get_mut(&mut page.sessions.0).unwrap().conversations = Conversations::with_row_gap(Duration::from_secs(60));
        let row = |index| {
            let start = page.start(index, &json!("Hi."));
            let session = start["session"].as_u64().unwrap() as u32;
            let lease = page.lease().unwrap();
            page.sessions.cancel(session);
            lease
        };
        let first = row(1);
        assert_eq!(row(3), first, "the previous row already ended");
        page.store.lock().unwrap().release_all_revision_leases().unwrap();
        let second = row(1);
        assert_ne!(second, first);
        page.sessions.release_kept_records();
        wait_until("suspending releases the idle snapshot", || !page.store.lock().unwrap().has_revision_lease(&second));
        let third = row(3);
        page.sessions.reset_renderer_session();
        wait_until("reloading releases the idle snapshot", || !page.store.lock().unwrap().has_revision_lease(&third));

        row(1);
        page.store.lock().unwrap().commit(&WorkingSetCommit { expected_revision: page.revision,
            root_mutations: Some(vec![RootMutation::Set { key: "language".into(), value: json!("changed") }]), ..Default::default() }).unwrap();
        assert_eq!(page.start(3, &json!("Hi.")), json!({"declined":"display-stale"}));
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

// Throwaway probe of the review: ordered rows with a display listener, on the base and on the change.
#[test]
fn review_probe_display() {
    on_stack(|| {
        let mut out = String::new();
        let text = json!("Hi.");
        for (name, count, bytes, code) in [
            ("small chat", 5usize, 10usize, "return value .. '!'"),
            ("400 x 2 KB", 400, 2000, "return value .. '!'"),
            ("400 x 2 KB, reads getChat", 400, 2000, "local r = getChat(id, -1) return value .. '!'"),
            ("400 x 2 KB, reads getFullChat", 400, 2000, "local r = getFullChat(id) return value .. '!'"),
        ] {
            let messages: Vec<Value> = (0..count).map(|i| json!({"role":if i % 2 == 0 {"user"} else {"char"}, "data":format!("{i} {}", "word ".repeat(bytes / 5)), "chatId":format!("m{i}"), "time":i})).collect();
            let mut page = Page::open(&json!({"index":1, "text":"Hi.", "messages":messages, "lua":[listen(code)]}));
            for gap in [0u64, 60] {
                let (mut shows, mut lists) = (Vec::new(), Vec::new());
                for round in 0..14 {
                    let list = Instant::now();
                    for index in [1, 3, 1, 3, 1, 3, 1, 3, 1, 3] {
                        let start = Instant::now();
                        let shown = page.show(index, &text);
                        assert_eq!(shown.value["text"], "Hi.!");
                        if round >= 2 { shows.push(start.elapsed().as_secs_f64() * 1e3); }
                        if gap > 0 { std::thread::sleep(Duration::from_millis(gap)); }
                    }
                    if round >= 2 { lists.push(list.elapsed().as_secs_f64() * 1e3); }
                }
                shows.sort_by(f64::total_cmp); lists.sort_by(f64::total_cmp);
                out += &format!("{name}\tgap {gap}\trow {:.3} p95 {:.3} min {:.3}\tten rows {:.3}\n", shows[shows.len() / 2], shows[shows.len() * 95 / 100], shows[0], lists[lists.len() / 2]);
            }
            let revision = page.revision;
            let mut store = page.store.lock().unwrap();
            let (mut opened, mut closed) = (Vec::new(), Vec::new());
            for _ in 0..60 {
                let start = Instant::now();
                let lease = store.acquire_revision(revision).unwrap().lease;
                opened.push(start.elapsed().as_secs_f64() * 1e3);
                let start = Instant::now();
                store.release_revision(&lease).unwrap();
                closed.push(start.elapsed().as_secs_f64() * 1e3);
            }
            opened.sort_by(f64::total_cmp); closed.sort_by(f64::total_cmp);
            out += &format!("{name}\tacquire {:.3} release {:.3}\n", opened[30], closed[30]);
        }
        let dir = std::path::PathBuf::from(std::env::var("PROBE_OUT").unwrap_or_else(|_| ".".into()));
        std::fs::write(dir.join(format!("{}-display.tsv", std::env::var("PROBE_NAME").unwrap_or_else(|_| "x".into()))), out).unwrap();
    });
}

// Throwaway: the same build with and without the lease between two rows, by turns, and whether a lease was really used again.
#[test]
fn review_lease_pair() {
    on_stack(|| {
        let text = json!("Hi.");
        println!("REVIEW-LEASE");
        for (name, count, code) in [("5 rows", 5usize, "return value .. '!'"), ("400 rows, getChat", 400, "local r = getChat(id, -1) return value .. '!'")] {
            let messages: Vec<Value> = (0..count).map(|i| json!({"role":if i % 2 == 0 {"user"} else {"char"}, "data":format!("{i} {}", "word ".repeat(400)), "chatId":format!("m{i}")})).collect();
            let mut pages: Vec<Page> = [0u64, 32].into_iter().map(|gap| {
                let mut page = Page::open(&json!({"index":1, "text":"Hi.", "messages":messages, "lua":[listen(code)]}));
                Arc::get_mut(&mut page.sessions.0).unwrap().conversations = Conversations::with_row_gap(Duration::from_millis(gap));
                page
            }).collect();
            // Each row ends before the next one starts, or two rows overlap. A row that is not ended keeps the conversation open for all later ones.
            for (overlap, pause) in [(false, 0u64), (false, 4), (false, 16), (false, 45), (true, 0)] {
                let mut times = [Vec::new(), Vec::new()];
                let mut lists = [Vec::new(), Vec::new()];
                let mut leases = [std::collections::BTreeSet::new(), std::collections::BTreeSet::new()];
                let mut rows = [0usize; 2];
                for round in 0..32 {
                    for turn in 0..2 {
                        let arm = (turn + round) % 2;
                        let page = &mut pages[arm];
                        let mut open = std::collections::VecDeque::new();
                        let mut list = 0.0;
                        for index in [1, 3, 1, 3, 1, 3, 1, 3, 1, 3] {
                            let start = Instant::now();
                            let shown = page.show(index, &text);
                            let mut took = start.elapsed().as_secs_f64() * 1e3;
                            assert_eq!(shown.value["text"], "Hi.!");
                            leases[arm].insert(page.lease().unwrap());
                            rows[arm] += 1;
                            open.push_back(shown.session);
                            let start = Instant::now();
                            while open.len() > usize::from(overlap) { page.sessions.cancel(open.pop_front().unwrap()); }
                            took += start.elapsed().as_secs_f64() * 1e3;
                            list += took;
                            if round >= 2 { times[arm].push(took); }
                            if pause > 0 { std::thread::sleep(Duration::from_millis(pause)); }
                        }
                        for session in open { page.sessions.cancel(session); }
                        if round >= 2 { lists[arm].push(list); }
                        std::thread::sleep(Duration::from_millis(60));
                    }
                }
                for arm in 0..2 {
                    times[arm].sort_by(f64::total_cmp); lists[arm].sort_by(f64::total_cmp);
                    let t = &times[arm];
                    println!("{name}\toverlap {overlap} pause {pause}\t{}\trow {:.3} p95 {:.3} min {:.3}\tten rows {:.2}\trows {} leases {}", ["no reuse", "reuse"][arm], t[t.len() / 2], t[t.len() * 95 / 100], t[0], lists[arm][lists[arm].len() / 2], rows[arm], leases[arm].len());
                }
            }
            let revision = pages[0].revision;
            let mut store = pages[0].store.lock().unwrap();
            for held in [false, true] {
                let other = held.then(|| store.acquire_revision(revision).unwrap().lease);
                let (mut opened, mut closed) = (Vec::new(), Vec::new());
                for _ in 0..80 {
                    let start = Instant::now();
                    let lease = store.acquire_revision(revision).unwrap().lease;
                    opened.push(start.elapsed().as_secs_f64() * 1e3);
                    let start = Instant::now();
                    store.release_revision(&lease).unwrap();
                    closed.push(start.elapsed().as_secs_f64() * 1e3);
                }
                opened.sort_by(f64::total_cmp); closed.sort_by(f64::total_cmp);
                println!("{name}\tother lease held {held}\tacquire {:.3} release {:.3}", opened[40], closed[40]);
                if let Some(other) = other { store.release_revision(&other).unwrap(); }
            }
        }
        println!("REVIEW-LEASE-END");
    });
}

// Throwaway: what a row says it read, for every way its text can depend on a variable. `changes` shows that it does.
#[test]
fn review_reads() {
    on_stack(|| {
        let regex = |output: &str, flag: &str| json!([{"comment":"", "in":"Hi", "out":output, "type":"editdisplay", "ableFlag":!flag.is_empty(), "flag":flag}]);
        let cases: Vec<(&str, Value)> = vec![
            ("text getvar", json!({"text":"Hi {{getvar::mood}}"})),
            ("text nested name", json!({"text":"Hi {{getvar::{{getvar::which}}}}", "vars":{"$which":"mood"}})),
            ("text built name", json!({"text":"Hi {{getvar::mo{{lower::OD}}}}"})),
            ("text when", json!({"text":"Hi {{#when::mood::vis::dim}}yes{{/}}"})),
            ("text when tis", json!({"text":"Hi {{#when::mood::tis::1}}yes{{/}}"})),
            ("text if", json!({"text":"Hi {{#if {{equal::{{getvar::mood}}::dim}}}}yes{{/if}}"})),
            ("text calc", json!({"text":"Hi {{calc::$mood + 1}}", "vars":{"$mood":"4"}, "next":"5"})),
            ("text personality", json!({"text":"Hi {{personality}}", "character":{"personality":"p {{getvar::mood}}"}})),
            ("text description", json!({"text":"Hi {{description}}", "character":{"desc":"p {{getvar::mood}}"}})),
            ("text persona", json!({"text":"Hi {{persona}}", "root":{"personas":[{"id":"persona-a","name":"Rin","personaPrompt":"p {{getvar::mood}}","note":"","icon":""}]}})),
            ("text greeting", json!({"text":"Hi {{firstmsg}}", "character":{"firstMessage":"p {{getvar::mood}}"}})),
            ("text function", json!({"text":"{{#func f}}{{getvar::mood}}{{/func}}Hi {{call::f}}"})),
            ("text each", json!({"text":"Hi {{#each {{getvar::list}} as x}}{{slot::x}}{{/each}}", "vars":{"$list":"[\"a\"]"}, "key":"$list", "next":"[\"b\"]"})),
            ("text dict", json!({"text":"Hi {{dictelement::{{getvar::list}}::a}}", "vars":{"$list":"{\"a\":\"1\"}"}, "key":"$list", "next":"{\"a\":\"2\"}"})),
            ("text default", json!({"text":"Hi {{getvar::color}}", "key":"$color", "next":"red"})),
            ("text button", json!({"text":"Hi {{button::{{getvar::mood}}::go}}"})),
            ("text previous row", json!({"text":"Hi {{previouschatlog::0}}"})),
            ("regex out", json!({"text":"Hi", "character":{"customscript":regex("Hey {{getvar::mood}}", "")}})),
            ("regex out nested", json!({"text":"Hi", "vars":{"$which":"mood"}, "character":{"customscript":regex("Hey {{getvar::{{getvar::which}}}}", "")}})),
            ("regex cbs in", json!({"text":"Hi dim", "next":"none", "character":{"customscript":[{"comment":"","in":"{{getvar::mood}}","out":"X","type":"editdisplay","ableFlag":true,"flag":"g<cbs>"}]}})),
            ("regex capture", json!({"text":"Hi mood", "character":{"customscript":[{"comment":"","in":"Hi (\\w+)","out":"{{getvar::$1}}","type":"editdisplay","ableFlag":false,"flag":""}]}})),
            ("lua direct", json!({"text":"Hi", "lua":[listen("return value .. getChatVar(id, 'mood')")]})),
            ("lua other function", json!({"text":"Hi", "lua":[format!("local function f(i) local g = getChatVar return g(i, 'mo' .. 'od') end {}", listen("return value .. f(id)"))]})),
            ("lua state", json!({"text":"Hi", "vars":{"$__s":"{\"a\":1}"}, "key":"$__s", "next":"{\"a\":2}", "lua":[listen("return value .. getState(id, 's').a")]})),
            ("lua returns cbs", json!({"text":"Hi", "lua":[listen("return value .. '{{getvar::mood}}'")]})),
            ("lua pcall error", json!({"text":"Hi", "lua":[listen("local ok = pcall(function() local v = getChatVar(id, 'mood') if v == 'dim' then error('x') end end) return value .. tostring(ok)")]})),
            ("lua persona", json!({"text":"Hi", "root":{"personas":[{"id":"persona-a","name":"Rin","personaPrompt":"p {{getvar::mood}}","note":"","icon":""}]}, "lua":[listen("return value .. getPersonaDescription(id)")]})),
            ("lua lore", json!({"text":"Hi", "character":{"globalLore":[{"key":"","comment":"book","content":"p {{getvar::mood}}","mode":"normal","insertorder":1,"alwaysActive":true,"secondkey":"","selective":false}]}, "lua":[listen("local l = getLoreBooks(id, 'book') return value .. (l[1] and l[1].content or 'none')")]})),
            ("lua note", json!({"text":"Hi", "conversation":{"note":"n {{getvar::mood}}"}, "lua":[listen("return value .. getAuthorsNote(id)")]})),
            ("lua global var", json!({"text":"Hi", "lua":[listen("return value .. getGlobalVar(id, 'shared')")]})),
            ("display trigger", json!({"text":"Hi", "character":{"triggerscript":[{"comment":"","type":"display","conditions":[{"type":"var","var":"mood","value":"dim","operator":"="}],"effect":[{"type":"v2SetDisplayState","value":"seen","valueType":"value","indent":0}]}]}})),
        ];
        let mut out = String::new();
        for (name, case) in cases {
            let mut state = json!({"$mood":"dim", "$which":"mood"});
            for (key, value) in case["vars"].as_object().into_iter().flatten() { state[key] = value.clone(); }
            let conversation = merge(&json!({"scriptstate":state}), &case["conversation"]);
            let full = json!({"index":1, "text":case["text"], "lua":case.get("lua").cloned().unwrap_or(json!([])), "conversation":conversation,
                "character":case.get("character").cloned().unwrap_or(json!({})), "root":case.get("root").cloned().unwrap_or(json!({}))});
            let mut page = Page::open(&full);
            page.state = state.as_object().unwrap().clone();
            let text = case["text"].clone();
            let mut show = |page: &mut Page| {
                let start = page.start(1, &text);
                if start["step"]["kind"] != "scripts" { return start; }
                page.show(1, &text).value
            };
            let first = show(&mut page);
            let key = case["key"].as_str().unwrap_or("$mood").to_owned();
            page.state.insert(key.clone(), case.get("next").cloned().unwrap_or(json!("glad")));
            let second = show(&mut page);
            let reads = first["reads"].to_string();
            let named = first["untracked"] == true || first["reads"].as_array().is_some_and(|reads| reads.iter().any(|read| read.as_str() == Some(&key[1..])));
            let changes = first["text"] != second["text"];
            out += &format!("{}\t{name}\tchanges {changes}\treads {reads}\tuntracked {}\t{} -> {}\n", if changes && !named { "MISSED" } else { "ok" }, first["untracked"],
                first["text"].to_string().chars().take(70).collect::<String>(), second["text"].to_string().chars().take(70).collect::<String>());
        }
        println!("REVIEW-READS\n{out}REVIEW-READS-END");
    });
}
