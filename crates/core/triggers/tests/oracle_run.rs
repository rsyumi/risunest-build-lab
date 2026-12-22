//! Replays `tests/fixtures/rust-core/triggers/run.*.json`, recorded from the real `runTrigger` by
//! `benchmarks/rust-core-oracles/triggers.oracle.test.ts`.
//!
//! CBS runs through `risunest-cbs-experimental` over the case's database, regular expressions through
//! `risunest-regex::engine::JsPatternEngine`, and the `v2Tokenize` and system prompt token counts through the tokenizer
//! crate's plugin counter, the harness answering `Math.ceil(length / 4)` tokens as the oracle's `tokenizerFunc` does.
//! A `v2RunLLM` request gets the case's next scripted `llm` reply, as the oracle's `requestChatData` returns it, and
//! `v2CheckSimilarity` searches through [`ReversedSimilarity`], as the oracle's `HypaProcesser` answers; both must
//! match the calls TS made. The reversed search proves only the trigger's side (the split, the documents and query,
//! the join and the outputVar), not ranking or the embedding and cache flow. A case that scripts its Lua calls (`lua`)
//! runs with Lua, and each `triggerlua` request gets what the oracle's `runScripted` does for that call ([`lua_reply`]);
//! the calls, with what each read, must match the ones TS made. CBS and the effects draw `Math.random()`
//! from one tape. A case marked `native: "unsupported-<name>"` must be
//! declined with that name, and the runner's `admit` must give that decline before any host request or effect unless the
//! case is also marked `admitted`, a decline the run meets while running, which may follow plugin tokenizer counts.
//! Every other case passes admission. A case's `earlier` writes, which the oracle commits through the session, and its
//! `earlierEdits`, chat edits as an earlier Lua run leaves them in the stored chat, reach the runner through
//! `TriggerRunner::apply` after admission, as the prompt machine's `absorb` hands over what earlier stages changed:
//! the runner's CBS processor and its input both take them. The record writes the run delivers, stored in the case's
//! records, must give the records the oracle read from the database after the run ([`records`]).
//!
//! The input is built as the route owner builds it ([`owner_input`]): the modules come from the effective
//! `moduleIntergration` and the template variables from the effective `templateDefaultVariables`, which a case with a
//! preset stores differently in its root mirrors. The run maps case with Rust's tables, so no case maps text whose
//! mapping differs between those and the tables of the runtime that recorded the expected file.

mod support;

use risunest_ir::chat::MessageRole;
use risunest_ir::json::parse_json;
use risunest_ir::provider::{FailureCategory, OutputShape, ProviderFailure, ProviderOutput};
use risunest_ir::stage::{
    Effect, HostReply, HostRequest, LuaDeadline, LuaReply, LuaTrigger, LuaView, MessageEdit, PageCall, StageError, TriggerMode,
    TriggerRunner,
};
use risunest_ir::text::Text;
use risunest_ir::value::Value;
use risunest_records::edits::{window_at_index, window_slice, window_splice_index};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use support::*;

#[derive(Deserialize)]
struct ExpectedFile {
    schema: u32,
    #[serde(rename = "fixtureSha256")]
    fixture_sha256: String,
    node: String,
    unicode: String,
    cases: Vec<ExpectedCase>,
}

#[derive(Deserialize)]
struct ExpectedCase { id: String, result: Recorded }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recorded {
    returned: String,
    #[serde(rename = "systemPrompt")]
    system_prompt: Option<SystemPrompt>,
    tokens: Option<u32>,
    #[serde(rename = "stopSending")]
    stop_sending: Option<bool>,
    #[serde(rename = "sendAIprompt")]
    send_ai_prompt: Option<bool>,
    writes: Vec<(String, serde_json::Value)>,
    /// `[role, data, chatId or "new"]` per message; a declined case can hold a role that is not a string.
    messages: serde_json::Value,
    note: serde_json::Value,
    scriptstate: Vec<(String, serde_json::Value)>,
    #[serde(rename = "triggerId")]
    trigger_id: Option<String>,
    random: usize,
    /// The values TS hands its tokenizer; a declined case can hand it one that is not a string.
    tokenizer: Vec<serde_json::Value>,
    console: Vec<Vec<String>>,
    hosts: Vec<serde_json::Value>,
    #[serde(default)]
    error: Option<Thrown>,
    /// The records the record effects write, as the database holds them after the run, when the run changed them.
    #[serde(default)]
    records: Option<serde_json::Value>,
}

/// The prompt builder reads these three; a v1 effect's other location lands on a key nothing reads.
#[derive(Deserialize, Debug, PartialEq)]
struct SystemPrompt { start: String, historyend: String, promptend: String }

#[derive(Deserialize)]
struct Thrown { name: String, message: String }

/// The expected file with each isolated surrogate escape written as the text `\u{xxxx}`, as `string` spells one;
/// `serde_json` strings hold no isolated surrogate.
fn isolated_surrogates(json: &str) -> String {
    let bytes = json.as_bytes();
    let unit = |at: usize| json.get(at..at + 4).and_then(|hex| u16::from_str_radix(hex, 16).ok());
    let high = |unit: u16| (0xd800..0xdc00).contains(&unit);
    let low = |unit: u16| (0xdc00..0xe000).contains(&unit);
    let mut out = String::with_capacity(json.len());
    let mut at = 0;
    while at < json.len() {
        if bytes[at] != b'\\' {
            let character = json[at..].chars().next().unwrap();
            out.push(character);
            at += character.len_utf8();
            continue;
        }
        if bytes[at + 1] != b'u' {
            out.push_str(&json[at..at + 2]);
            at += 2;
            continue;
        }
        let first = unit(at + 2).unwrap();
        if high(first) && json.get(at + 6..at + 8) == Some("\\u") && unit(at + 8).is_some_and(low) {
            out.push_str(&json[at..at + 12]);
            at += 12;
        } else if high(first) || low(first) {
            out.push_str(&format!("\\\\u{{{first:04x}}}"));
            at += 6;
        } else {
            out.push_str(&json[at..at + 6]);
            at += 6;
        }
    }
    out
}

fn json(value: &Value, budget: &risunest_ir::budget::Budget) -> serde_json::Value {
    let mut text = String::new();
    write_json(value, &mut text, budget);
    serde_json::from_str(&isolated_surrogates(&text)).unwrap()
}

/// The host answer to a scripted `llm` reply: `success` the text, `streaming` the stream as the owner collects it (its
/// last chunk), `multiline` the role and text of each pair, `fail` a provider failure with the `result` TS shows, and
/// `throw` what `requestChatData` throws.
fn llm_reply(reply: &Value, budget: &risunest_ir::budget::Budget) -> HostReply {
    let kind = text_field(reply, "type", budget).unwrap();
    let text = |value: &str| Text::from_str(value, budget).unwrap();
    let output = |texts: Vec<Text>, shape: OutputShape| HostReply::Llm(Ok(ProviderOutput { texts, shape, thoughts: Vec::new(),
        tool_calls: Vec::new(), usage: None, finish: None }));
    match kind.as_str() {
        "success" => output(vec![text(&text_field(reply, "result", budget).unwrap())], OutputShape::Text),
        "streaming" => {
            let chunks = field(reply, "chunks", budget).and_then(Value::array).unwrap();
            let last = chunks.last().map_or_else(|| text(""), |chunk| if let Value::Text(chunk) = chunk { chunk.copy(budget).unwrap() } else { panic!("chunk") });
            output(vec![last], OutputShape::Streamed)
        }
        "multiline" => {
            let (roles, texts) = field(reply, "result", budget).and_then(Value::array).unwrap().iter().map(|entry| match entry.array() {
                Some([Value::Text(role), Value::Text(data)]) => (if string(role) == "user" { MessageRole::User } else { MessageRole::Char },
                    data.copy(budget).unwrap()),
                _ => panic!("multiline"),
            }).unzip();
            output(texts, OutputShape::Multiline(roles))
        }
        "fail" => HostReply::Llm(Err(ProviderFailure { category: FailureCategory::Http, stage: None, http_status: Some(500),
            sdk_message: Some(text(&text_field(reply, "result", budget).unwrap())), body_failure: None })),
        "throw" => HostReply::Failed { message: text(&text_field(reply, "message", budget).unwrap()) },
        other => panic!("llm reply {other}"),
    }
}

/// `access.getVariable(key)` after `written`: the latest write other than `undefined`, else the stored value as a string,
/// else the character's then the template's default, else `'null'`.
fn chat_variable(key: &str, written: &[&Effect], database: &Value, budget: &risunest_ir::budget::Budget) -> serde_json::Value {
    let latest = written.iter().rev().find_map(|effect| match effect {
        Effect::ChatVariable { name, value } if string(name) == key && !matches!(value, Value::Undefined) => Some(json(value, budget)),
        _ => None,
    });
    if let Some(value) = latest { return value; }
    let character = character(database, budget);
    let stored = field(conversation(character, budget), "scriptstate", budget).and_then(|state| field(state, &format!("${key}"), budget));
    if let Some(value) = stored.filter(|value| !matches!(value, Value::Undefined | Value::Null)) {
        return string(&value.to_text(budget).unwrap()).into();
    }
    for template in [text_field(character, "defaultVariables", budget), text_field(database, "templateDefaultVariables", budget)].into_iter().flatten() {
        for line in template.split('\n') {
            let mut parts = line.split('=');
            let (name, value) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            if name == key && !value.is_empty() { return value.into(); }
        }
    }
    "null".into()
}

/// What the oracle's `runScripted` does for one scripted Lua `call`, as the owner answers the request: `get` reads this
/// call's own writes, then the locals the view lists, then the chat variables after `written`; `set` writes a chat
/// variable and `setChat` a message, `stopChat` and a `false` return stop the send, `error` ends the handler with what it
/// did before, and `init` fails the call. The second value is the reads, as the oracle records them.
fn lua_reply(call: &Value, view: &LuaView, written: &[&Effect], database: &Value, budget: &risunest_ir::budget::Budget) -> (HostReply, serde_json::Value) {
    let text = |value: &Value| match value { Value::Text(text) => string(text), other => panic!("not a string: {other:?}") };
    if let Some(init) = text_field(call, "init", budget) {
        return (HostReply::Failed { message: Text::from_str(&init, budget).unwrap() }, serde_json::json!([]));
    }
    let (mut effects, mut own, mut reads, mut stop, mut failed) = (Vec::new(), Vec::<(String, serde_json::Value)>::new(), Vec::new(), false, false);
    if let Some(record) = field(call, "character", budget) {
        for key in ["name", "desc"] {
            let value = text_field(record, key, budget).expect("a Lua character write is text");
            effects.push(Effect::CharacterField { field: Text::from_str(key, budget).unwrap(), value: Text::from_str(&value, budget).unwrap() });
        }
    }
    for op in field(call, "ops", budget).and_then(Value::array).unwrap_or(&[]) {
        let op = op.array().expect("an op is an array");
        match text(&op[0]).as_str() {
            "error" => { failed = true; break; }
            "get" => {
                let key = text(&op[1]);
                let value = own.iter().rev().find(|(name, _)| *name == key).map(|(_, value)| value.clone())
                    .or_else(|| view.locals.iter().find(|(name, _)| string(name) == key).map(|(_, value)| json(value, budget)))
                    .unwrap_or_else(|| chat_variable(&key, written, database, budget));
                reads.push(serde_json::json!([key, value]));
            }
            "set" => {
                let (key, value) = (text(&op[1]), copy(&op[2], budget));
                own.push((key.clone(), json(&value, budget)));
                effects.push(Effect::ChatVariable { name: Text::from_str(&key, budget).unwrap(), value });
            }
            "setChat" => {
                let Value::Number(index) = op[1] else { panic!("a setChat index is a number") };
                effects.push(Effect::Message(MessageEdit::SetData { index, data: copy(&op[2], budget) }));
            }
            "stopChat" => stop = true,
            other => panic!("lua op {other}"),
        }
    }
    let returned = field(call, "returns", budget).filter(|_| !failed);
    if matches!(returned, Some(Value::Bool(false))) { stop = true; }
    let value = returned.map_or(Value::Undefined, |value| copy(value, budget));
    (HostReply::Lua(LuaReply { value, effects, stop_sending: stop }), serde_json::Value::Array(reads))
}

/// A request as the oracle records the call: `['llm', model, formated, the other requestChatData arguments]`,
/// `['similarity', the added texts, the query]` from the embedding request `ReversedSimilarity` makes,
/// `['lua', code, mode, lowLevelAccess, userStarted, the reads]` with the next of `reads`, the `alert*` function and its
/// arguments for a page call, and `['sleep', ms]`.
fn host_call(host: &HostRequest, reads: &mut std::vec::IntoIter<serde_json::Value>, budget: &risunest_ir::budget::Budget) -> serde_json::Value {
    let text = |text: &Text| serde_json::Value::String(string(text));
    match host {
        HostRequest::Lua { trigger: LuaTrigger::Effect { call, .. }, .. } => serde_json::json!(["lua", string(&call.code), string(&call.entry),
            call.low_level, call.deadline == LuaDeadline::UserStarted, reads.next().expect("the reads of each Lua call")]),
        HostRequest::Llm(request) => {
            let messages = request.messages.iter().map(|message| json(&message.to_value(budget).unwrap(), budget)).collect();
            serde_json::json!(["llm", string(&request.mode), serde_json::Value::Array(messages), json(&request.options, budget)])
        }
        HostRequest::Embed(request) => {
            let (query, documents) = request.texts.split_last().unwrap();
            serde_json::json!(["similarity", documents.iter().map(text).collect::<Vec<_>>(), text(query)])
        }
        HostRequest::Page(PageCall::Image { prompt, negative, orientation, .. }) =>
            serde_json::json!(["image", string(prompt), string(negative), orientation.as_ref().map(string)]),
        HostRequest::Page(PageCall::Normal(value)) => serde_json::json!(["alert", recorded(value, budget)]),
        HostRequest::Page(PageCall::Error(value)) => serde_json::json!(["alertError", recorded(value, budget)]),
        HostRequest::Page(PageCall::Input(value)) => serde_json::json!(["alertInput", recorded(value, budget)]),
        HostRequest::Page(PageCall::Select { options, display }) => {
            let options: Vec<_> = options.iter().map(|option| recorded(option, budget)).collect();
            match display {
                Value::Undefined => serde_json::json!(["alertSelect", options]),
                display => serde_json::json!(["alertSelect", options, recorded(display, budget)]),
            }
        }
        HostRequest::Wait { milliseconds } => serde_json::json!(["sleep", milliseconds]),
        other => panic!("unexpected host request {other:?}"),
    }
}

/// A value as the TS record writes it: `undefined` is null there.
fn recorded(value: &Value, budget: &risunest_ir::budget::Budget) -> serde_json::Value {
    match value { Value::Undefined => serde_json::Value::Null, other => json(other, budget) }
}

/// The conversation after the delivered effects: messages with known ids or `new`, the note and the scriptstate entries.
struct Conversation {
    messages: Vec<(serde_json::Value, serde_json::Value, String)>,
    note: serde_json::Value,
    scriptstate: Vec<(String, serde_json::Value)>,
    writes: Vec<(String, serde_json::Value)>,
}

/// The `earlier` writes, then the `earlierEdits`, of a case as the effects an earlier stage returns.
fn earlier_writes(case: &Value, budget: &risunest_ir::budget::Budget) -> Vec<Effect> {
    let mut effects: Vec<Effect> = field(case, "earlier", budget).and_then(Value::array).unwrap_or(&[]).iter().map(|pair| {
        let pair = pair.array().expect("an earlier write is [key, value]");
        let Value::Text(name) = &pair[0] else { panic!("an earlier key is a string") };
        Effect::ChatVariable { name: name.copy(budget).unwrap(), value: copy(&pair[1], budget) }
    }).collect();
    let number = |value: &Value| match value { Value::Number(number) => *number, other => panic!("an edit index is a number, not {other:?}") };
    let text = |value: &Value| match value { Value::Text(text) => text.copy(budget).unwrap(), other => panic!("not a string: {other:?}") };
    let role = |value: &Value| if string(&text(value)) == "user" { MessageRole::User } else { MessageRole::Char };
    for edit in field(case, "earlierEdits", budget).and_then(Value::array).unwrap_or(&[]) {
        let [(kind, arguments)] = edit.object().expect("an edit is an object") else { panic!("an edit has one key") };
        let list = || arguments.array().expect("edit arguments");
        effects.push(Effect::Message(match string(kind).as_str() {
            "remove" => MessageEdit::Remove { index: number(arguments) },
            "insert" => MessageEdit::Insert { index: number(&list()[0]), role: role(&list()[1]), data: copy(&list()[2], budget),
                chat_id: text(&list()[3]) },
            "setRole" => MessageEdit::SetRole { index: number(&list()[0]), role: role(&list()[1]) },
            "replace" => MessageEdit::Replace { messages: copy(arguments, budget) },
            other => panic!("earlier edit {other}"),
        }));
    }
    effects
}

/// A message id as the oracle accepts a new one: a version 4 UUID.
fn uuid(id: &str) -> bool {
    id.len() == 36 && id.chars().enumerate().all(|(at, character)| match at {
        8 | 13 | 18 | 23 => character == '-',
        14 => character == '4',
        19 => "89ab".contains(character),
        _ => character.is_ascii_hexdigit() && !character.is_ascii_uppercase(),
    })
}

fn apply(chat: &Value, history_start: usize, earlier: &[Effect], effects: &[Effect], budget: &risunest_ir::budget::Budget) -> Result<Conversation, String> {
    // A role is kept as stored, as the recording holds it.
    let row = |row: &Value| (field(row, "role", budget).map_or(serde_json::Value::Null, |role| recorded(role, budget)),
        recorded(field(row, "data", budget).unwrap(), budget), text_field(row, "chatId", budget).unwrap());
    let mut messages: Vec<(serde_json::Value, serde_json::Value, String)> =
        field(chat, "message", budget).and_then(Value::array).unwrap().iter().map(&row).collect();
    let known: Vec<String> = messages.iter().map(|(_, _, id)| id.clone()).collect();
    let mut note = field(chat, "note", budget).map_or(serde_json::Value::Null, |note| json(note, budget));
    let mut scriptstate: Vec<(String, serde_json::Value)> = field(chat, "scriptstate", budget).and_then(Value::object).unwrap_or(&[]).iter()
        .map(|(key, value)| (string(key), json(value, budget))).collect();
    let mut writes = Vec::new();
    for (at, effect) in earlier.iter().chain(effects).enumerate() {
        match effect {
            Effect::ChatVariable { name, value } => {
                let value = recorded(value, budget);
                let key = format!("${}", string(name));
                // The earlier writes are stored before the run, which records only its own.
                if at >= earlier.len() { writes.push((string(name), value.clone())); }
                match scriptstate.iter_mut().find(|(existing, _)| *existing == key) {
                    Some((_, slot)) => *slot = value,
                    None => scriptstate.push((key, value)),
                }
            }
            Effect::ChatField { field, value } if field.equals_ascii(b"note") => note = json(value, budget),
            Effect::Message(MessageEdit::SetData { index, data }) => {
                if index.fract() != 0.0 || *index < 0.0 { return Err(format!("SetData at {index}")); }
                let Some(message) = (*index as usize).checked_sub(history_start).and_then(|at| messages.get_mut(at)) else { return Err(format!("SetData past the end at {index}")) };
                message.1 = recorded(data, budget);
            }
            Effect::Message(MessageEdit::Cut { start, end }) => {
                messages = messages[window_slice(*start, *end, history_start, messages.len())].to_vec();
            }
            Effect::Message(MessageEdit::Append { role, data, chat_id }) => {
                let id = string(chat_id);
                if !uuid(&id) || known.contains(&id) { return Err(format!("appended message id {id}")); }
                let role = match role { MessageRole::User => "user", MessageRole::Char => "char" };
                messages.push((role.into(), recorded(data, budget), id));
            }
            // The Lua edits of `earlierEdits`: `splice` starts, the `at` rule and an assigned array.
            Effect::Message(MessageEdit::Remove { index }) => {
                if let Some(at) = window_splice_index(*index, history_start, messages.len()).filter(|&at| at < messages.len()) {
                    messages.remove(at);
                }
            }
            Effect::Message(MessageEdit::Insert { index, role, data, chat_id }) => {
                let id = string(chat_id);
                if !uuid(&id) || known.contains(&id) { return Err(format!("inserted message id {id}")); }
                let role = match role { MessageRole::User => "user", MessageRole::Char => "char" };
                if let Some(at) = window_splice_index(*index, history_start, messages.len()) {
                    messages.insert(at, (role.into(), recorded(data, budget), id));
                }
            }
            Effect::Message(MessageEdit::SetRole { index, role }) => {
                if let Some(at) = window_at_index(*index, history_start, messages.len()) {
                    messages[at].0 = match role { MessageRole::User => "user", MessageRole::Char => "char" }.into();
                }
            }
            Effect::Message(MessageEdit::Replace { messages: replaced }) => {
                messages = replaced.array().expect("a replaced array").iter().map(&row).collect();
            }
            // The stored records, which `records` folds.
            Effect::CharacterField { .. } | Effect::CharacterValue { .. } | Effect::PersonaPrompt { .. } => {}
            other => return Err(format!("unexpected effect {other:?}")),
        }
    }
    let messages = messages.into_iter().map(|(role, data, id)| {
        let id = if known.contains(&id) { id } else { "new".into() };
        (role, data, id)
    }).collect();
    Ok(Conversation { messages, note, scriptstate, writes })
}

/// The records as the oracle's `records()` reads them, including the character name for Lua character writes.
fn records(database: &Value, effects: &[Effect], budget: &risunest_ir::budget::Budget) -> serde_json::Value {
    let stored = |value: &Value| risunest_ir::json::stringify(value, budget).unwrap()
        .map(|text| serde_json::from_str::<serde_json::Value>(&isolated_surrogates(&string(&text))).unwrap());
    let mut fields = serde_json::Map::new();
    let set = |fields: &mut serde_json::Map<String, serde_json::Value>, key: &str, value: Option<&Value>| match value.and_then(stored) {
        Some(value) => { fields.insert(key.into(), value); }
        None => { fields.remove(key); }
    };
    let record = character(database, budget);
    for key in ["globalLore", "desc", "replaceGlobalNote"] { set(&mut fields, key, field(record, key, budget)); }
    set(&mut fields, "personaPrompt", field(database, "personaPrompt", budget));
    let selected = match (field(database, "personas", budget).and_then(Value::array), field(database, "selectedPersona", budget)) {
        (Some(personas), Some(Value::Number(index))) if index.fract() == 0.0 && *index >= 0.0 => personas.get(*index as usize),
        _ => None,
    };
    set(&mut fields, "persona", selected.and_then(|persona| field(persona, "personaPrompt", budget)));
    for effect in effects {
        match effect {
            Effect::CharacterField { field, value } => { fields.insert(string(field), string(value).into()); }
            Effect::CharacterValue { field, value } => set(&mut fields, &string(field), Some(value)),
            Effect::PersonaPrompt { value } => {
                set(&mut fields, "personaPrompt", Some(value));
                set(&mut fields, "persona", Some(value));
            }
            _ => {}
        }
    }
    serde_json::Value::Object(fields)
}

fn mode(name: &str) -> TriggerMode {
    match name {
        "start" => TriggerMode::Start,
        "output" => TriggerMode::Output,
        "input" => TriggerMode::Input,
        "manual" => TriggerMode::Manual,
        "display" => TriggerMode::Display,
        "request" => TriggerMode::Request,
        other => panic!("mode {other}"),
    }
}

#[test]
fn replays_the_typescript_trigger_oracle() {
    let expected: ExpectedFile = serde_json::from_str(&isolated_surrogates(std::str::from_utf8(EXPECTED).unwrap())).unwrap();
    let digest: String = Sha256::digest(CASES).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(expected.fixture_sha256, digest, "the expected file was recorded from other cases");
    assert_eq!(expected.schema, 1);
    assert!(!CASES.contains(&b'\r'));

    let file_budget = budget();
    let file = parse_json(std::str::from_utf8(CASES).unwrap(), &file_budget).unwrap();
    let base = field(&file, "base", &file_budget).unwrap();
    let cases = field(&file, "cases", &file_budget).and_then(Value::array).unwrap();
    assert_eq!(cases.len(), expected.cases.len());

    let mut mismatches = Vec::new();
    let (mut compared, mut failures, mut nulls, mut tokenized) = (0, 0, 0, 0);
    let mut declined = std::collections::BTreeMap::<String, usize>::new();
    let (mut in_admission, mut while_running) = (0, std::collections::BTreeMap::<String, usize>::new());
    for (case, recorded) in cases.iter().zip(&expected.cases) {
        let budget = case_budget();
        let id = text_field(case, "id", &budget).unwrap();
        assert_eq!(id, recorded.id);
        let result = &recorded.result;
        let mut differ = |what: &str, detail: String| mismatches.push(format!("{id}: {what}: {detail}"));
        let native = text_field(case, "native", &budget);
        let random: Vec<f64> = field(case, "random", &budget).and_then(Value::array).unwrap_or(&[]).iter()
            .map(|value| if let Value::Number(value) = value { *value } else { panic!("tape values are numbers") }).collect();
        let database = parse_json(&database_text(base, case, &budget), &budget).unwrap();
        let character = character(&database, &budget);
        let chat = conversation(character, &budget);
        let (root, mut input) = owner_input(&database, &budget);
        let history_start = match field(case, "historyStart", &budget) {
            Some(Value::Number(start)) => *start as usize,
            _ => 0,
        };
        input.history_start = history_start;
        let previous = text_field(case, "previousTriggerId", &budget);
        input.previous_trigger_id = previous.as_deref().map(|id| risunest_ir::text::Text::from_str(id, &budget).unwrap());
        let mode_name = text_field(case, "mode", &budget).unwrap();
        let manual = text_field(case, "manualName", &budget);
        let trigger_id = text_field(case, "triggerId", &budget);
        let request = request(mode(&mode_name), manual.as_deref(), trigger_id.as_deref(), &budget);
        let tape = SharedTape::new(random);
        let lua = field(case, "lua", &budget).and_then(Value::array);
        let mut run = runner(&root, input, &tape, &budget);
        if matches!(field(case, "bufferedOutput", &budget), Some(Value::Bool(true))) { run = run.for_buffered_output(history_start == 0); }
        if lua.is_some() { run = run.with_lua(); }
        // The prompt machine asks the runner it holds, whose counter and similarity search decide what it declines.
        let admission = run.admit(&request, &budget);
        let running = match field(case, "admitted", &budget) {
            None => false,
            Some(Value::Bool(true)) if native.is_some() => true,
            Some(other) => panic!("{id}: `admitted` is true beside a `native` decline, not {other:?}"),
        };
        match (&admission, native.as_deref().filter(|_| !running).map(|native| native.trim_start_matches("unsupported-"))) {
            (Ok(()), None) => {}
            (Err(StageError::Unsupported(name)), Some(expected)) if name == expected => in_admission += 1,
            (admission, expected) => differ("admission", format!("expected the decline {expected:?}, got {admission:?}")),
        }
        let earlier = earlier_writes(case, &budget);
        for effect in &earlier {
            if let Err(error) = run.apply(effect, &budget) { differ("earlier", format!("apply failed with {error:?}")); }
        }
        let script = field(case, "llm", &budget).and_then(Value::array).unwrap_or(&[]);
        let mut replies = script.iter();
        let (mut calls, mut lua_reads) = (lua.unwrap_or(&[]).iter(), Vec::new());
        // Each dialog takes the case's next scripted answer; a notice and a wait answer once made.
        let mut images = field(case, "images", &budget).and_then(Value::array).unwrap_or(&[]).iter();
        // A statically declined command may ask for input on the TypeScript route only.
        let mut dialogs = field(case, "dialog", &budget).filter(|_| native.is_none() || running)
            .and_then(Value::array).unwrap_or(&[]).iter();
        let driven = drive_with(&mut run, request, &mut |host: &HostRequest, delivered: &[Effect]| match host {
            HostRequest::Page(PageCall::Image { v2, .. }) => {
                let answer = match images.next() {
                    Some(Value::Text(key)) => format!("{{{{inlay::{}}}}}", string(key)),
                    Some(Value::Bool(false)) if *v2 => "null".to_owned(),
                    Some(Value::Bool(false)) => "Error: Image generation failed".to_owned(),
                    other => panic!("{id}: invalid image tape {other:?}"),
                };
                HostReply::Value(Value::Text(Text::from_str(&answer, &budget).unwrap()))
            }
            HostRequest::Page(PageCall::Input(_) | PageCall::Select { .. }) => match dialogs.next() {
                Some(Value::Text(answer)) => HostReply::Value(Value::Text(answer.copy(&budget).unwrap())),
                Some(other) => panic!("{id}: a dialog answer is text, not {other:?}"),
                None => HostReply::Failed { message: Text::from_str("dialog-script exhausted", &budget).unwrap() },
            },
            HostRequest::Page(_) | HostRequest::Wait { .. } => HostReply::Value(Value::Undefined),
            HostRequest::Llm(_) => replies.next().map_or_else(|| HostReply::Failed { message: Text::from_str("llm-script exhausted", &budget).unwrap() },
                |reply| llm_reply(reply, &budget)),
            HostRequest::Lua { view, .. } => {
                let Some(call) = calls.next() else { return HostReply::Failed { message: Text::from_str("lua-script exhausted", &budget).unwrap() } };
                let written: Vec<&Effect> = earlier.iter().chain(delivered).collect();
                let (reply, reads) = lua_reply(call, view, &written, &database, &budget);
                lua_reads.push(reads);
                reply
            }
            other => panic!("{id}: unexpected host request {other:?}"),
        }, &budget);
        if calls.next().is_some() { differ("lua", "a scripted Lua call was not made".into()); }
        assert!(images.next().is_none(), "{id}: unused image answer");
        if dialogs.next().is_some() { differ("dialog", "a scripted dialog answer was not used".into()); }

        if let Some(native) = &native {
            let name = native.strip_prefix("unsupported-").expect("native names a decline");
            *declined.entry(name.to_string()).or_insert(0) += 1;
            if running { *while_running.entry(name.to_string()).or_insert(0) += 1; }
            if !matches!(&driven.result, Err(StageError::Unsupported(declined)) if declined == name) {
                differ("native", format!("expected Unsupported({name}), got {:?}", driven.result.as_ref().map(|output| output.effects.len())));
            }
            // A decline while running may follow `v2Tokenize` counts, which TS makes again without a visible effect; the
            // owner drops what it took before them. Admission declines before any.
            if !running && (!driven.hosts.is_empty() || !driven.tokenizer.is_empty() || !driven.effects.is_empty()) {
                differ("native", format!("declined after {} host requests, {} token counts and {} effects",
                    driven.hosts.len(), driven.tokenizer.len(), driven.effects.len()));
            }
            if driven.after_error != 0 { differ("native", format!("{} effects after the decline", driven.after_error)); }
            continue;
        }
        let mut reads = lua_reads.into_iter();
        let hosts: Vec<serde_json::Value> = driven.hosts.iter().map(|host| host_call(host, &mut reads, &budget)).collect();
        if hosts != result.hosts { differ("hosts", format!("ts {:?}\n rust {hosts:?}", result.hosts)); }
        if tape.consumed() != result.random { differ("random", format!("ts {} rust {}", result.random, tape.consumed())); }
        let tokenizer: Vec<serde_json::Value> = driven.tokenizer.iter().cloned().map(serde_json::Value::String).collect();
        if tokenizer != result.tokenizer { differ("tokenizer", format!("ts {:?}\n rust {:?}", result.tokenizer, driven.tokenizer)); }
        if !driven.tokenizer.is_empty() { tokenized += 1; }
        let console: Vec<Vec<String>> = driven.console.iter().map(|line| vec![line.clone()]).collect();
        if console != result.console { differ("console", format!("ts {:?} rust {console:?}", result.console)); }
        let trigger_id = match (&driven.result, &result.error) {
            (Ok(output), _) => output.current_trigger_id.as_ref().map(string),
            // The owner keeps its previous ID after a failed invocation.
            (Err(_), _) => previous.clone(),
        };
        if trigger_id != result.trigger_id { differ("triggerId", format!("ts {:?} rust {trigger_id:?}", result.trigger_id)); }
        match apply(chat, history_start, &earlier, &driven.effects, &budget) {
            Ok(after) => {
                // The recorder does not see the writes of a trigger that a command calls. `scriptstate` holds what they left.
                if after.writes != result.writes && id != "command-computed-trigger-name" {
                    differ("writes", format!("ts {:?}\n rust {:?}", result.writes, after.writes));
                }
                let messages = serde_json::to_value(&after.messages).unwrap();
                if messages != result.messages { differ("messages", format!("ts {}\n rust {messages}", result.messages)); }
                if after.note != result.note { differ("note", format!("ts {:?} rust {:?}", result.note, after.note)); }
                if after.scriptstate != result.scriptstate {
                    differ("scriptstate", format!("ts {:?}\n rust {:?}", result.scriptstate, after.scriptstate));
                }
            }
            Err(error) => differ("effects", error),
        }
        let stored = records(&database, &driven.effects, &budget);
        let expected_records = result.records.clone().unwrap_or_else(|| records(&database, &[], &budget));
        if stored != expected_records { differ("records", format!("ts {expected_records}\n rust {stored}")); }
        match (&driven.result, &result.error) {
            (Ok(output), None) => {
                let system = SystemPrompt { start: string(&output.system_prompt_start), historyend: string(&output.system_prompt_history_end),
                    promptend: string(&output.system_prompt_end) };
                match result.returned.as_str() {
                    "result" => {
                        if Some(&system) != result.system_prompt.as_ref() {
                            differ("systemPrompt", format!("ts {:?} rust {system:?}", result.system_prompt));
                        }
                        if Some(output.tokens) != result.tokens { differ("tokens", format!("ts {:?} rust {}", result.tokens, output.tokens)); }
                        if Some(output.stop_sending) != result.stop_sending {
                            differ("stopSending", format!("ts {:?} rust {}", result.stop_sending, output.stop_sending));
                        }
                        if Some(output.send_ai_prompt) != result.send_ai_prompt {
                            differ("sendAIprompt", format!("ts {:?} rust {}", result.send_ai_prompt, output.send_ai_prompt));
                        }
                    }
                    "null" => {
                        nulls += 1;
                        let empty = SystemPrompt { start: String::new(), historyend: String::new(), promptend: String::new() };
                        if system != empty || output.tokens != 0 || output.stop_sending || output.send_ai_prompt {
                            differ("returned", "TS returned null but the run produced output".into());
                        }
                    }
                    // The run ended early.
                    "undefined" => {
                        let empty = SystemPrompt { start: String::new(), historyend: String::new(), promptend: String::new() };
                        if system != empty || output.stop_sending || output.send_ai_prompt {
                            differ("returned", "TS returned undefined but the run asks for something".into());
                        }
                    }
                    other => differ("returned", format!("ts returned {other}, rust finished")),
                }
                compared += 1;
            }
            (Err(error), Some(thrown)) => {
                let same = match error {
                    StageError::Invalid(_) => thrown.name == "SyntaxError" || thrown.name == "TypeError",
                    StageError::Limit(name) => name == "rng-tape" && thrown.message == "rng-tape exhausted",
                    // A host call that threw, as the scripted `requestChatData` throws an `Error`.
                    StageError::Host(message) => thrown.name == "Error" && thrown.message == String::from_utf16_lossy(message),
                    _ => false,
                };
                if !same { differ("error", format!("ts {}: {} rust {error:?}", thrown.name, thrown.message)); }
                compared += 1;
                failures += 1;
            }
            (Ok(_), Some(thrown)) => differ("error", format!("ts threw {}: {}, rust finished", thrown.name, thrown.message)),
            (Err(error), None) => differ("error", format!("rust failed with {error:?}")),
        }
    }
    println!("trigger oracle: {compared} compared ({failures} errors, {nulls} without triggers, {tokenized} with token requests), \
        declined {declined:?} ({in_admission} in admission, while running {while_running:?}); {} mismatches", mismatches.len());
    assert!(in_admission > 0 && !while_running.is_empty(), "admission declined {in_admission}, the runs {while_running:?}");
    assert!(compared >= 170, "only {compared} cases compared");
    assert!(failures >= 3 && tokenized >= 3, "{failures} errors and {tokenized} token cases compared");
    assert!(mismatches.is_empty(), "{} mismatches against Node {} (Unicode {}):\n{}", mismatches.len(), expected.node, expected.unicode,
        mismatches.join("\n"));
}
