use super::cbs::{TextCbsReply, TextCbsRequest};
use super::lore::{TextLoreReply, TextLoreRequest};
use super::markdown::TextMarkdownRequest;
use super::scripts::{TextScriptsReply, TextScriptsRequest};
use super::tests::on_stack;
use super::*;
use crate::persistent_store::generation::preparation_tests::stored;
use crate::render_display_cbs::history::{shared, StoreAccess};
use risunest_ir::rng::{Rng, Tape};
use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value as Json};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};

const CASES: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/text/service.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../../tests/fixtures/rust-core/text/service.expected.json");

/// Where a case's records are: in the store, or base records in the store with the case's own sent as unsaved values.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Records { Stored, Unsaved }

struct Draw { tape: Tape, count: Arc<AtomicU64> }

impl Rng for Draw {
    fn random(&mut self) -> Result<f64, risunest_ir::Error> {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.tape.random()
    }
}

// `{...base, ...fields}`.
fn merged(base: &Json, fields: Option<&Json>) -> Json {
    let mut out = base.clone();
    if let (Some(object), Some(Json::Object(fields))) = (out.as_object_mut(), fields) { object.extend(fields.clone()); }
    out
}

fn database(file: &Json, case: &Json) -> Json {
    let base = &file["base"];
    let record = |name: &str| merged(&base[name], case.get(name));
    let mut conversation = record("conversation");
    conversation["message"] = case.get("messages").unwrap_or(&base["messages"]).clone();
    let mut character = record("character");
    character["chats"] = json!([conversation]);
    let mut root = record("root");
    root["botPresets"] = json!([record("preset")]);
    root["characters"] = json!([character]);
    root
}

/// A reply and an expected value, where 2 and 2.0 are the same number.
fn same(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::Number(a), Json::Number(b)) => a.as_f64() == b.as_f64(),
        (Json::Array(a), Json::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b)),
        (Json::Object(a), Json::Object(b)) => a.len() == b.len() && a.iter().all(|(key, a)| b.get(key).is_some_and(|b| same(a, b))),
        (a, b) => a == b,
    }
}

struct Replay<'a> { store: StoreAccess, case: &'a Json, expected: &'a Json, request: Json, draws: Arc<AtomicU64> }

impl Replay<'_> {
    fn call<Q: DeserializeOwned, T>(&mut self, run: impl Fn(&StoreAccess, &Q, Draw, &Budget) -> Result<T, DisplayReadError>)
        -> Result<T, String> {
        let request: Q = serde_json::from_value(self.request.clone()).map_err(|error| error.to_string())?;
        let values: Vec<f64> = self.case.get("random").and_then(Json::as_array).into_iter().flatten().filter_map(Json::as_f64).collect();
        let (store, count) = (&self.store, &self.draws);
        attempt(true, |budget| run(store, &request, Draw { tape: Tape::new(values.clone()), count: count.clone() }, budget))
            .map_err(|error| format!("{error:?}"))
    }

    fn cbs(&mut self) -> Result<Json, String> {
        let evaluate = |store: &StoreAccess, request: &TextCbsRequest, rng, budget: &Budget| cbs::evaluate(store, request, rng, budget);
        let mut reply = self.call(evaluate)?;
        if let Some(times) = self.expected.get("messageTimes") {
            let TextCbsReply::MessageTimes { message_times } = &reply else { return Err(format!("no message times: {reply:?}")) };
            let asked: Vec<Json> = message_times.iter().map(|(position, time)| json!([position, time])).collect();
            let wanted: Vec<Json> = times.as_array().unwrap().iter().map(|time| json!([time[0], time[1]["timestamp"]])).collect();
            if !same(&json!(asked), &json!(wanted)) { return Err(format!("message times {asked:?} != {wanted:?}")); }
            for time in times.as_array().unwrap() {
                self.request["texts"][time[0].as_u64().unwrap() as usize]["messageTime"] = time[1].clone();
            }
            self.draws.store(0, Ordering::Relaxed);
            reply = self.call(evaluate)?;
        }
        let TextCbsReply::Texts { texts, .. } = reply else { return Err(format!("{reply:?}")) };
        let texts: Vec<Json> = texts.iter().map(|text| json!({"text": text.text, "writes": text.writes})).collect();
        let mut result = json!({"texts": texts});
        if let Some(times) = self.expected.get("messageTimes") { result["messageTimes"] = times.clone(); }
        Ok(result)
    }

    fn scripts(&mut self, messages: &Json) -> Result<Json, String> {
        let reply = self.call(|store, request: &TextScriptsRequest, rng, budget| scripts::run(store, request, rng, budget))?;
        let TextScriptsReply::Text { text, edits, emotions, skipped: false, .. } = reply else { return Err(format!("{reply:?}")) };
        let mut rows = messages.clone();
        for (index, data) in edits { rows[index]["data"] = json!(data); }
        let edited: Vec<Json> = rows.as_array().unwrap().iter().zip(messages.as_array().unwrap()).enumerate()
            .filter(|(_, (row, stored))| row["data"] != stored["data"]).map(|(index, (row, _))| json!([index, row["data"]])).collect();
        Ok(json!({"text": text, "edited": edited, "emotions": emotions}))
    }

    fn display(&mut self) -> Result<Json, String> {
        let reply = self.call(|store, request: &TextScriptsRequest, rng, budget| scripts::run(store, request, rng, budget))?;
        match reply {
            TextScriptsReply::Text { text, edits, emotions, skipped: false, .. } if edits.is_empty() && emotions.is_empty() => Ok(json!({"text": text})),
            reply => Err(format!("{reply:?}")),
        }
    }

    fn lore(&mut self, scriptstate: &Json) -> Result<Json, String> {
        let run = |store: &StoreAccess, request: &TextLoreRequest, rng, budget: &Budget| lore::run(store, request, rng, budget);
        let mut reply = self.call(run)?;
        if let TextLoreReply::Count { revision, count, draws } = &reply {
            let tokens: Vec<usize> = count.iter().map(|text| match text {
                WireText::Text(text) => text.encode_utf16().count().div_ceil(4),
                WireText::Units { u } => u.len().div_ceil(4),
            }).collect();
            self.request["target"]["revision"] = json!(revision);
            self.request["counted"] = json!({"tokens": tokens, "draws": draws});
            reply = self.call(run)?;
        }
        let TextLoreReply::Lore { actives, match_log, writes, .. } = reply else { return Err(format!("{reply:?}")) };
        let mut written = Map::new();
        for (name, value) in writes {
            let WireText::Text(name) = name else { return Err(format!("{name:?}")) };
            let value = json!(value);
            if scriptstate.get(format!("${name}")) != Some(&value) { written.insert(format!("${name}"), value); }
        }
        Ok(json!({"actives": actives, "matchLog": match_log, "written": written}))
    }

    fn markdown(&mut self) -> Result<Json, String> {
        let count = self.request["texts"].as_array().unwrap().len();
        let mut html = Vec::new();
        for _ in 0..3 {
            html.clear();
            let replies = self.call(|_, request: &TextMarkdownRequest, _, budget| Ok(markdown::render(request, budget)?))?;
            for (position, reply) in replies.iter().enumerate() {
                let reply = serde_json::to_value(reply).unwrap();
                let (asked, wanted, name) = match reply["kind"].as_str().unwrap() {
                    "html" => { html.push(reply["html"].clone()); continue; }
                    "math" => (reply["tex"].clone(), self.case["tex"][position].clone(), "math"),
                    _ => {
                        let blocks: Vec<Json> = reply["blocks"].as_array().unwrap().iter().map(|block| json!([block["language"], block["code"]])).collect();
                        (json!(blocks), self.case["code"][position].clone(), "highlights")
                    }
                };
                if asked != wanted { return Err(format!("{name} {asked} != {wanted}")); }
                self.request["texts"][position][name] = self.expected[name][position].clone();
            }
            if html.len() == count { break; }
        }
        Ok(json!({"html": html, "math": self.expected["math"], "highlights": self.expected["highlights"]}))
    }
}

fn replay(file: &Json, case: &Json, recorded: &Json, base: &Json, records: Records) -> Result<(), String> {
    let own = database(file, case);
    // The client sends edited `modules` for lore only, so those of another case are in the store either way.
    let modules = case.get("root").and_then(|root| root.get("modules")).filter(|_| case["kind"] != "lore")
        .map_or(json!({}), |modules| json!({"root": {"modules": modules}}));
    let (_directory, store, _) = stored(&if records == Records::Stored { own.clone() } else { database(file, &modules) });
    let mut request = recorded["request"].clone();
    if let (Records::Unsaved, Some(sent)) = (records, recorded.get("unsaved")) {
        let mut unsaved = Map::new();
        for (part, fields) in sent.as_object().unwrap() { unsaved.insert(part.clone(), merged(&base[part], Some(fields))); }
        // The oracle has no open conversation session, whose edits the client sends.
        if let (Some(messages), true) = (case.get("messages"), sent.get("conversation").is_some()) {
            unsaved.insert("messages".into(), json!([{"start": 0, "deleteCount": null, "messages": messages}]));
        }
        request["target"]["unsaved"] = json!(Json::Object(unsaved).to_string());
    }
    let expected = &recorded["result"];
    let mut replay = Replay { store: shared(store).1, case, expected, request, draws: Arc::default() };
    let conversation = &own["characters"][0]["chats"][0];
    let result = match case["kind"].as_str().unwrap() {
        "cbs" => replay.cbs(),
        "scripts" => replay.scripts(&conversation["message"]),
        "display" => replay.display(),
        "lore" => replay.lore(&conversation["scriptstate"]),
        _ => replay.markdown(),
    }?;
    if !same(&result, expected) { return Err(format!("{result}\n    != {expected}")); }
    let draws = replay.draws.load(Ordering::Relaxed);
    if recorded["draws"].as_u64() != Some(draws) { return Err(format!("draws {draws} != {}", recorded["draws"])); }
    Ok(())
}

/// Every case the TS oracle recorded, with the request the client sends: once with the case's records in the store, and
/// once with them only in the request.
#[test]
fn text_service_replays_the_typescript_engine() {
    on_stack(|| {
        let expected: Json = serde_json::from_slice(EXPECTED).unwrap();
        assert_eq!(expected["fixtureSha256"].as_str(), Some(hex::encode(Sha256::digest(CASES)).as_str()), "the expected file is stale");
        let file: Json = serde_json::from_slice(CASES).unwrap();
        let (cases, results) = (file["cases"].as_array().unwrap(), expected["cases"].as_array().unwrap());
        assert_eq!(cases.len(), results.len());
        let base = &results[0]["result"]["unsaved"];
        let mut mismatches = Vec::new();
        for (case, recorded) in cases.iter().zip(results) {
            assert_eq!(case["id"], recorded["id"]);
            for records in [Records::Stored, Records::Unsaved] {
                if let Err(error) = replay(&file, case, &recorded["result"], base, records) {
                    mismatches.push(format!("{} {records:?}: {error}", case["id"]));
                }
            }
        }
        assert!(mismatches.is_empty(), "{} of {} replays differ:\n{}", mismatches.len(), cases.len() * 2, mismatches.join("\n"));
    });
}
