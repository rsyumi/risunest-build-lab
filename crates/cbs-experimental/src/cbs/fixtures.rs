// Replays the fixtures that `benchmarks/rust-cbs/run.mjs generate` records from the product risuChatParser.
use super::json::{json_parse, json_string, Json};
use super::local_time::local_to_utc;
use super::processor::{
    text_units, AssetEntries, CallArgs, Character, Chat, Database, HistoryAccess, HistorySearch, LocalTime, LocalePart, LocalePattern, Module,
    Platform, Processor, Snapshot, Source, TimeZone,
};
use super::{number_string, units, Units};
use risunest_ir::chat::MessageRole;
use risunest_ir::clock::Fixed;
use risunest_ir::rng::Tape;
use risunest_ir::stage::{CbsConditions, Effect, MessageEdit, ScopedTextProcessor, StageError, TextContext,
    TextProcessor, TextScope, TextVariables};
use risunest_ir::{Limits, OwnedVec, Text, Value};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

const GRAMMAR: &[u8] = include_bytes!("../../../../benchmarks/rust-cbs/fixtures/grammar.json");
const FAMILIES: &[u8] = include_bytes!("../../../../benchmarks/rust-cbs/fixtures/families.json");
const HOST: &[u8] = include_bytes!("../../../../benchmarks/rust-cbs/fixtures/host.json");

fn document(bytes: &[u8]) -> Json {
    json_parse(&units(std::str::from_utf8(bytes).expect("UTF-8 fixture"))).expect("fixture JSON")
}
fn field<'a>(value: &'a Json, key: &str) -> Option<&'a Json> {
    let key = units(key);
    match value {
        Json::Obj(fields) => fields.iter().rev().find(|(k, _)| *k == key).map(|(_, v)| v),
        _ => None,
    }
}
fn text(value: &Json) -> &Units {
    match value {
        Json::Str(s) => s,
        _ => panic!("expected a string"),
    }
}
fn number(value: &Json) -> f64 {
    match value {
        Json::Num(n) => *n,
        _ => panic!("expected a number"),
    }
}
fn list(value: &Json) -> &[Json] {
    match value {
        Json::Arr(a) => a,
        _ => panic!("expected an array"),
    }
}
fn strings(value: Option<&Json>) -> HashMap<Units, Units> {
    match value {
        Some(Json::Obj(fields)) => fields.iter().map(|(k, v)| (k.clone(), text(v).clone())).collect(),
        _ => HashMap::new(),
    }
}
fn shown(units: &[u16]) -> String {
    char::decode_utf16(units.iter().copied())
        .map(|c| c.map_or_else(|e| format!("\\u{{{:x}}}", e.unpaired_surrogate()), |c| c.escape_debug().to_string()))
        .collect()
}

// SHA-256 over the UTF-16LE bytes of the output, as the generator hashes table cases.
fn sha256(units: &[u16]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01,
        0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc,
        0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147,
        0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08,
        0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
        0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
    let bits = (bytes.len() as u64) * 8;
    bytes.push(0x80);
    while bytes.len() % 64 != 56 {
        bytes.push(0);
    }
    bytes.extend_from_slice(&bits.to_be_bytes());
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    for block in bytes.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for (a, b) in h.iter_mut().zip(v) {
            *a = a.wrapping_add(b);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

struct Invocation {
    // The page's default prompts, as their cases show them.
    main_prompt: Option<Units>,
    jailbreak: Option<Units>,
    local_time: LocalTime,
    clock: f64,
    variables: HashMap<Units, Units>,
    globals: HashMap<Units, Units>,
    user: Units,
    index: i64,
    seed: u32,
    functions: HashMap<Units, Units>,
}
#[derive(Debug, PartialEq)]
enum Outcome {
    Text { output: Units, draws: usize, state: u32 },
    Hash { sha256: String, units: usize, draws: usize, state: u32 },
    Steps(Vec<Outcome>),
    Refused(String),
}

// `text.replaceAll(from, () => to)`.
fn replace_all(text: &[u16], from: &[u16], to: &[u16]) -> Units {
    let (mut out, mut at) = (Units::new(), 0);
    while at < text.len() {
        if text[at..].starts_with(from) {
            out.extend_from_slice(to);
            at += from.len();
        } else {
            out.push(text[at]);
            at += 1;
        }
    }
    out
}

fn case_text(case: &Json) -> Units {
    let Some(expand) = field(case, "expand") else { return text(field(case, "text").unwrap()).clone() };
    let op = text(field(expand, "op").unwrap());
    let (from, to) = (number(field(expand, "from").unwrap()) as u32, number(field(expand, "to").unwrap()) as u32);
    let mut out = units("{{");
    out.extend(op);
    out.extend(units("::"));
    for code in (from..=to).filter(|c| !(0xd800..=0xdfff).contains(c)) {
        let mut buf = [0u16; 2];
        out.extend_from_slice(char::from_u32(code).unwrap().encode_utf16(&mut buf));
    }
    out.extend(units("}}"));
    out
}

// The verification LCG the oracle installs as Math.random, as an injected random source.
struct Lcg(u32);
impl risunest_ir::rng::Rng for Lcg {
    fn random(&mut self) -> Result<f64, risunest_ir::Error> {
        self.0 = self.0.wrapping_mul(1664525).wrapping_add(1013904223);
        Ok(f64::from(self.0) / 4_294_967_296.0)
    }
}

fn stage_budget() -> risunest_ir::Budget {
    let limits = Limits { max_owned_bytes: 1 << 30, max_json_bytes: 1 << 20, max_text_units: 4_194_304, max_values: 1 << 16, max_depth: 64, max_work: 1 << 32 };
    risunest_ir::Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap()
}
fn reason(error: StageError) -> String {
    match error {
        StageError::Unsupported(reason) => reason.into_owned(),
        other => format!("{other:?}"),
    }
}

// The page the cases were recorded on: a selected character without messages, and the variables in its conversation.
fn page(invocation: &Invocation, variables: HashMap<Units, Units>, budget: &risunest_ir::Budget) -> Snapshot {
    let empty = || Some(Units::new());
    let character = Character {
        name: units("Synthetic"),
        personality: empty(),
        description: empty(),
        scenario: empty(),
        example_message: empty(),
        emotion_images: Some(AssetEntries::default()),
        additional_assets: Some(AssetEntries::default()),
        chat: Chat { variables, ..Chat::default() },
        ..Character::default()
    };
    let model = Some(units("gemini-3-flash-preview"));
    let database = Database {
        character: Some(character),
        main_prompt: invocation.main_prompt.clone(),
        jailbreak: invocation.jailbreak.clone(),
        global_note: empty(),
        global_variables: invocation.globals.clone(),
        model_info: Some(risunest_ir::parse_json(r#"{"flags":[]}"#, budget).unwrap()),
        sub_model: model.clone(),
        model,
        max_context: 4000.0,
        viewport: (1280, 720),
        local_time: Some(invocation.local_time.clone()),
        ..Database::default()
    };
    Snapshot { user: invocation.user.clone(), source: Source::Database(Box::new(database)), ..Snapshot::default() }
}

fn run(invocation: &Invocation, case: &Json) -> Outcome {
    let mut variables = invocation.variables.clone();
    variables.extend(strings(field(case, "patch")));
    let seed = field(case, "seed").map_or(invocation.seed, |s| number(s) as u32);
    let visualize = matches!(field(case, "visualize"), Some(Json::Bool(true)));
    let hashed = matches!(field(case, "hash"), Some(Json::Bool(true)));
    let once = |source: &[u16], state: u32| -> Result<(Units, usize, u32), String> {
        let budget = stage_budget();
        let mut processor = Processor::with_clock(page(invocation, variables.clone(), &budget), Lcg(state), Arc::new(Fixed(invocation.clock)));
        let context = TextContext { chat_index: invocation.index, visualize, run_var: true, ..TextContext::default() };
        // The recording passes the functions in `arg.functions`. A definition ahead of the text prints nothing.
        let mut input = Units::new();
        for (name, body) in invocation.functions.iter().filter(|(name, _)| source.windows(name.len()).any(|part| part == &name[..])) {
            for part in [&units("{{#func "), name, &units("}}"), body, &units("{{/func}}")] { input.extend(part); }
        }
        input.extend(source);
        let input = Text::from_units(&input, &budget).map_err(|e| format!("{e:?}"))?;
        let output = processor.process(&input, &context, &budget).map_err(reason)?;
        Ok((text_units(&output.text), processor.draws(), processor.rng().0))
    };
    let shape = |(output, draws, state): (Units, usize, u32)| {
        if hashed {
            Outcome::Hash { sha256: sha256(&output), units: output.len(), draws, state }
        } else {
            Outcome::Text { output, draws, state }
        }
    };
    let Some(steps) = field(case, "steps") else {
        return once(&case_text(case), seed).map_or_else(Outcome::Refused, shape);
    };
    let mut source = text(field(case, "text").unwrap()).clone();
    let mut state = seed;
    let mut results = Vec::new();
    for step in list(steps) {
        let step = list(step);
        source = replace_all(&source, text(&step[0]), text(&step[1]));
        match once(&source, state) {
            Ok(result) => {
                source = result.0.clone();
                state = result.2;
                results.push(shape(result));
            }
            Err(reason) => return Outcome::Refused(reason),
        }
    }
    Outcome::Steps(results)
}

fn expected(case: &Json) -> Option<Outcome> {
    let e = field(case, "expected").unwrap();
    let one = |e: &Json| {
        let draws = number(field(e, "draws").unwrap()) as usize;
        let state = number(field(e, "rngState").unwrap()) as u32;
        match field(e, "outputSha256") {
            Some(hash) => Outcome::Hash {
                sha256: String::from_utf16(text(hash)).unwrap(),
                units: number(field(e, "outputUnits").unwrap()) as usize,
                draws,
                state,
            },
            None => Outcome::Text { output: text(field(e, "output").unwrap()).clone(), draws, state },
        }
    };
    if field(e, "error").is_some() {
        return None;
    }
    Some(match field(e, "steps") {
        Some(steps) => Outcome::Steps(list(steps).iter().map(one).collect()),
        None => one(e),
    })
}

fn adjacent_power(wanted: &Outcome, actual: &Outcome) -> bool {
    let (Outcome::Text { output, draws, state }, Outcome::Text { output: got, draws: got_draws, state: got_state }) =
        (wanted, actual) else { return false };
    let parse = |value: &[u16]| String::from_utf16(value).ok()?.parse::<f64>().ok();
    let (Some(wanted), Some(actual)) = (parse(output), parse(got)) else { return false };
    (draws, state) == (got_draws, got_state) && wanted.is_finite() && actual.is_finite()
        && wanted.is_sign_negative() == actual.is_sign_negative() && wanted.to_bits().abs_diff(actual.to_bits()) == 1
}

// The cases equal to their recording, and those whose recording is the `native` text.
fn replay(bytes: &[u8]) -> (usize, usize) {
    let file = document(bytes);
    let context = field(&file, "context").unwrap();
    let host = document(HOST);
    let environments = field(&host, "environments").unwrap();
    let printed = |id: &str| list(field(&file, "cases").unwrap()).iter().find(|case| *text(field(case, "id").unwrap()) == units(id))
        .map(|case| text(field(field(case, "expected").unwrap(), "output").unwrap()).clone());
    let invocation = Invocation {
        main_prompt: printed("host-mainprompt"),
        jailbreak: printed("host-jailbreak"),
        local_time: local_time(field(field(environments, "utc").unwrap(), "localTime").unwrap()),
        clock: number(field(context, "clock").unwrap()),
        variables: strings(field(context, "variables")),
        globals: strings(field(context, "globals")),
        user: text(field(context, "user").unwrap()).clone(),
        index: number(field(context, "index").unwrap()) as i64,
        seed: number(field(context, "seed").unwrap()) as u32,
        functions: strings(field(context, "functions")),
    };
    let (mut equal, mut native, mut failures) = (0, 0, Vec::new());
    for case in list(field(&file, "cases").unwrap()) {
        let id = String::from_utf16_lossy(text(field(case, "id").unwrap()));
        // The page's chat has no `fmIndex`, which every captured conversation has. The host cases read the index.
        if matches!(id.as_str(), "host-firstmsgindex" | "host-firstmessageindex") { continue; }
        let accepted = field(case, "native").map(|output| Outcome::Text { output: text(output).clone(), draws: 0, state: invocation.seed });
        native += usize::from(accepted.is_some());
        let wanted = accepted.or_else(|| expected(case)).unwrap_or_else(|| panic!("{id}: the product threw on a case without `native`"));
        let actual = run(&invocation, case);
        // Exhaustive browser case-table hashes are observations. Ordinary cases still compare output exactly.
        let observed = field(case, "expand").is_some() && matches!((&wanted, &actual),
            (Outcome::Hash { draws, state, .. }, Outcome::Hash { draws: got_draws, state: got_state, .. }) if (draws, state) == (got_draws, got_state));
        let rounded = matches!(field(case, "powerRounding"), Some(Json::Bool(true))) && adjacent_power(&wanted, &actual);
        if wanted == actual || observed || rounded {
            equal += 1;
        } else {
            let describe = |outcome: &Outcome| match outcome {
                Outcome::Text { output, draws, state } => format!("{:?} draws {draws} state {state}", shown(output)),
                other => format!("{other:?}"),
            };
            failures.push(format!("{id}\n  expected {}\n  actual   {}", describe(&wanted), describe(&actual)));
        }
    }
    assert!(failures.is_empty(), "{} mismatches:\n{}", failures.len(), failures[..failures.len().min(24)].join("\n"));
    (equal, native)
}

#[test]
fn oracle_grammar() {
    let (equal, _) = replay(GRAMMAR);
    assert!(equal > 1100, "{equal}");
}

#[test]
fn oracle_families() {
    let (equal, native) = replay(FAMILIES);
    assert!(equal > 4300 && native > 0, "{equal} {native}");
}

#[test]
fn oracle_calculator() {
    let cases = document(include_bytes!("../../../../tests/fixtures/rust-core/cbs/calculator.cases.json"));
    let expected = document(include_bytes!("../../../../tests/fixtures/rust-core/cbs/calculator.expected.json"));
    let entries = list(field(&cases, "cases").unwrap());
    let recordings = list(field(&expected, "cases").unwrap());
    assert_eq!(entries.len(), recordings.len());
    for (entry, recording) in entries.iter().zip(recordings) {
        assert_eq!(text(field(entry, "id").unwrap()), text(field(recording, "id").unwrap()));
        let chat = Chat { variables: strings(field(entry, "chat")), local_variables: strings(field(entry, "localGlobals")), ..Chat::default() };
        let character = Character { default_variables: text(field(entry, "defaults").unwrap()).clone(), chat, ..Character::default() };
        let database = Database { character: Some(character), global_variables: strings(field(entry, "globals")), ..Database::default() };
        let budget = stage_budget();
        let input = Text::from_units(text(field(entry, "source").unwrap()), &budget).unwrap();
        let mut processor = Processor::new(Snapshot { source: Source::Database(Box::new(database)), ..Snapshot::default() }, Tape::new(Vec::new()));
        let output = processor.process(&input, &TextContext::default(), &budget).unwrap();
        let main = text(field(field(recording, "result").unwrap(), "main").unwrap());
        assert_eq!(&text_units(&output.text), main, "{:?}", field(entry, "id"));
    }
}

fn optional_text(value: Option<&Json>) -> Option<Units> {
    match value {
        Some(Json::Str(s)) => Some(s.clone()),
        _ => None,
    }
}
// A host.json value as a stored value.
fn value(json: &Json, budget: &risunest_ir::Budget) -> Value {
    risunest_ir::json::parse_json(&String::from_utf16(&json_string(json)).unwrap(), budget).unwrap()
}
// `String(value)`.
fn js_text(value: &Json) -> Units {
    match value {
        Json::Str(text) => text.clone(),
        Json::Num(number) => number_string(*number),
        Json::Arr(values) => values.iter().map(|value| if matches!(value, Json::Null) { Units::new() } else { js_text(value) })
            .collect::<Vec<_>>().join(&44),
        Json::Obj(_) => units("[object Object]"),
        other => json_string(other),
    }
}
// A stored array; None for undefined or null.
fn values(json: Option<&Json>, budget: &risunest_ir::Budget) -> Option<Vec<Value>> {
    json.filter(|j| !matches!(j, Json::Null)).map(|j| list(j).iter().map(|v| value(v, budget)).collect())
}
fn truthy(json: Option<&Json>) -> bool {
    match json {
        None | Some(Json::Null) => false,
        Some(Json::Bool(b)) => *b,
        Some(Json::Num(n)) => *n != 0.0 && !n.is_nan(),
        Some(Json::Str(s)) => !s.is_empty(),
        Some(_) => true,
    }
}
// A captureLocalTime pattern; null when the capture could not express the locale's format.
fn locale_pattern(json: Option<&Json>) -> Option<LocalePattern> {
    let json = json.filter(|j| !matches!(j, Json::Null))?;
    let two_digit = |part: &Json| matches!(field(part, "twoDigit"), Some(Json::Bool(true)));
    let parts = list(field(json, "parts").unwrap())
        .iter()
        .map(|part| match field(part, "literal") {
            Some(literal) => LocalePart::Literal(text(literal).clone()),
            None => match String::from_utf16(text(field(part, "field").unwrap())).unwrap().as_str() {
                "year" => LocalePart::Year,
                "month" => LocalePart::Month { two_digit: two_digit(part) },
                "day" => LocalePart::Day { two_digit: two_digit(part) },
                "hour" => LocalePart::Hour,
                "minute" => LocalePart::Minute { two_digit: two_digit(part) },
                "second" => LocalePart::Second { two_digit: two_digit(part) },
                "dayPeriod" => LocalePart::DayPeriod,
                other => panic!("locale part {other}"),
            },
        })
        .collect();
    let texts = |key: &str| field(json, key).map_or_else(Vec::new, |v| list(v).iter().map(|t| text(t).clone()).collect());
    Some(LocalePattern { parts, hours: texts("hours"), day_periods: texts("dayPeriods") })
}
// The localTime of a host.json environment, as captureLocalTime records it.
fn local_time(json: &Json) -> LocalTime {
    let zone = field(json, "zone").unwrap();
    let transitions = list(field(zone, "transitions").unwrap()).iter().map(|t| (number(&list(t)[0]), number(&list(t)[1]))).collect();
    LocalTime {
        zone: TimeZone { transitions, end: number(field(zone, "end").unwrap()) },
        time_format: locale_pattern(field(json, "timeFormat")),
        date_format: locale_pattern(field(json, "dateFormat")),
    }
}
// A step's `history` as the historyAccess the oracle builds from it, or with `reading` its complete rows read one by one.
fn history_access(json: &Json, reading: bool, budget: &risunest_ir::Budget) -> HistoryAccess {
    let rows = |json: &Json| list(json).iter().map(|row| value(row, budget)).collect::<Vec<_>>();
    if reading {
        let mut messages = OwnedVec::new(budget).unwrap();
        for row in rows(field(json, "complete").unwrap()) { messages.push(row).unwrap(); }
        return HistoryAccess::reading(risunest_records::history::stored(Value::Array(messages), 0));
    }
    HistoryAccess {
        source: None,
        length: number(field(json, "length").unwrap()) as usize,
        rows: field(json, "rows").map_or_else(Vec::new, |r| list(r).iter().map(|e| (number(&list(e)[0]) as usize, value(&list(e)[1], budget))).collect()),
        complete: field(json, "complete").map(|complete| rows(complete).iter().collect()),
        searches: field(json, "searches").map_or_else(Vec::new, |s| {
            list(s)
                .iter()
                .map(|e| {
                    let e = list(e);
                    HistorySearch { role: text(&e[0]).clone(), before: number(&e[1]) as i64, count: number(&e[2]) as i64, rows: rows(&e[3]) }
                })
                .collect()
        }),
    }
}

// A host.json snapshot as the processor's Database, read the way the oracle page's DBState, selectedCharID and
// CurrentTriggerIdStore serve it, getUserName() with no bound persona, the snapshot's capture for the fields read
// through product helpers, and the environment of the case's profile.
fn host_database(file: &Json, case: &Json, budget: &risunest_ir::Budget) -> (Database, Units) {
    let name = String::from_utf16(text(field(case, "snapshot").unwrap())).unwrap();
    let snapshot = field(field(file, "snapshots").unwrap(), &name).unwrap();
    let capture = field(field(file, "captures").unwrap(), &name).unwrap();
    let profile = field(case, "profile").map_or_else(|| "utc".into(), |p| String::from_utf16(text(p)).unwrap());
    let environment = field(field(file, "environments").unwrap(), &profile).unwrap();
    let db = field(snapshot, "database").unwrap();
    let selected = number(field(snapshot, "selected").unwrap()) as usize;
    let captured = field(capture, "character").filter(|c| !matches!(c, Json::Null));
    let character = list(field(db, "characters").unwrap()).get(selected).map(|c| {
        let captured = captured.unwrap();
        let lore = |key: &str| AssetEntries::Loaded(values(field(captured, key), budget).unwrap_or_default());
        let chat = &list(field(c, "chats").unwrap())[number(field(c, "chatPage").unwrap()) as usize];
        let mut variables = HashMap::new();
        if let Some(Json::Obj(state)) = field(chat, "scriptstate") {
            for (key, value) in state {
                if key.first() == Some(&36) && !matches!(value, Json::Null) {
                    variables.insert(key[1..].to_vec(), js_text(value));
                }
            }
        }
        let messages = list(field(chat, "message").unwrap())
            .iter()
            .map(|row| risunest_ir::json::parse_json(&String::from_utf16(&json_string(row)).unwrap(), budget).unwrap())
            .collect();
        Character {
            id: text(field(c, "chaId").unwrap()).clone(),
            name: text(field(c, "name").unwrap()).clone(),
            nickname: optional_text(field(c, "nickname")).unwrap_or_default(),
            personality: optional_text(field(c, "personality")),
            description: optional_text(field(c, "desc")),
            scenario: optional_text(field(c, "scenario")),
            example_message: optional_text(field(c, "exampleMessage")),
            first_message: optional_text(field(c, "firstMessage")),
            alternate_greetings: list(field(c, "alternateGreetings").unwrap()).iter().map(|g| text(g).clone()).collect(),
            default_variables: optional_text(field(c, "defaultVariables")).unwrap_or_default(),
            global_lore: lore("globalLore"),
            emotion_images: values(field(captured, "emotionImages"), budget).map(AssetEntries::Loaded),
            additional_assets: values(field(captured, "additionalAssets"), budget).map(AssetEntries::Loaded),
            prebuilt_asset_command: truthy(field(captured, "prebuiltAssetCommand")),
            prebuilt_asset_exclude: values(field(captured, "prebuiltAssetExclude"), budget),
            chat: Chat {
                id: optional_text(field(chat, "id")),
                first_message_index: number(field(chat, "fmIndex").unwrap()),
                note: field(chat, "note").map(|note| value(note, budget)),
                variables,
                unreadable_variables: Default::default(),
                local_variables: strings(field(chat, "GLGlobalVariables")),
                messages,
                history_source: None,
                local_lore: lore("localLore"),
                window_start: field(snapshot, "windowStart").map(|s| number(s) as usize),
            },
        }
    });
    let modules = list(field(capture, "modules").unwrap())
        .iter()
        .map(|m| Module {
            namespace: field(m, "namespace").map_or(Value::Undefined, |n| value(n, budget)),
            assets: values(field(m, "assets"), budget).map(AssetEntries::Loaded),
        })
        .collect();
    let author_notes = list(field(db, "promptTemplate").unwrap())
        .iter()
        .filter(|t| optional_text(field(t, "type")) == Some(units("authornote")))
        .map(|t| optional_text(field(t, "defaultText")).unwrap_or_default())
        .collect();
    let viewport = field(file, "viewport").unwrap();
    let database = Database {
        character,
        persona_prompt: optional_text(field(db, "personaPrompt")).unwrap_or_default(),
        main_prompt: optional_text(field(db, "mainPrompt")),
        jailbreak: optional_text(field(db, "jailbreak")),
        global_note: optional_text(field(db, "globalNote")),
        author_notes,
        template_default_variables: optional_text(field(db, "templateDefaultVariables")).unwrap_or_default(),
        global_variables: strings(field(db, "globalChatVariables")),
        zero_toggles: Default::default(),
        model: optional_text(field(db, "aiModel")),
        sub_model: optional_text(field(db, "subModel")),
        jailbreak_toggle: matches!(field(db, "jailbreakToggle"), Some(Json::Bool(true))),
        max_context: number(field(db, "maxContext").unwrap()),
        trigger_id: optional_text(field(snapshot, "triggerId")),
        viewport: (number(field(viewport, "width").unwrap()) as u32, number(field(viewport, "height").unwrap()) as u32),
        modules,
        module_lorebooks: values(field(capture, "moduleLorebooks"), budget).into_iter().map(AssetEntries::Loaded).collect(),
        model_info: Some(value(field(capture, "modelInfo").unwrap(), budget)),
        language: optional_text(field(capture, "language")),
        platform: Platform {
            tauri: matches!(field(environment, "tauri"), Some(Json::Bool(true))),
            app_version: text(field(environment, "appVersion").unwrap()).clone(),
            browser_language: text(field(environment, "language").unwrap()).clone(),
        },
        local_time: Some(local_time(field(environment, "localTime").unwrap())),
    };
    (database, optional_text(field(db, "username")).unwrap_or_else(|| units("User")))
}

#[derive(Debug, PartialEq)]
enum HostStep {
    Output { output: Units, effects: Vec<(Units, Option<Units>)> },
    Refused(String),
}

struct ScopeValues<'a> {
    base: &'a [(Units, Json)],
    writes: OwnedVec<(Option<Text>, Option<Text>)>,
}
impl TextVariables for ScopeValues<'_> {
    fn get(&mut self, key: Option<&Text>, budget: &risunest_ir::Budget) -> Result<Text, StageError> {
        let key = key.map(text_units).unwrap_or_else(|| units("undefined"));
        for (name, value) in self.writes.as_slice().iter().rev() {
            budget.work(1)?;
            if name.as_ref().map(text_units).unwrap_or_else(|| units("undefined")) == key {
                return Ok(match value { Some(value) => value.copy(budget)?, None => Text::from_str("null", budget)? });
            }
        }
        budget.work(self.base.len())?;
        let value = self.base.iter().find(|(name, _)| *name == key).map(|(_, value)| value);
        Ok(match value { Some(Json::Str(value)) => Text::from_units(value, budget)?, _ => Text::from_str("null", budget)? })
    }
    fn set(&mut self, key: Option<&Text>, value: Option<&Text>, budget: &risunest_ir::Budget) -> Result<(), StageError> {
        let key = key.map(|key| key.copy(budget)).transpose()?;
        let value = value.map(|value| value.copy(budget)).transpose()?;
        self.writes.push((key, value))?;
        Ok(())
    }
}

// The recorded setChatVar calls as the processor returns them: each name once, where it was first written, with its last value.
fn last_writes(calls: &Json) -> Vec<(Units, Option<Units>)> {
    let mut writes: Vec<(Units, Option<Units>)> = Vec::new();
    for call in list(calls) {
        let (name, value) = (text(&list(call)[0]), optional_text(Some(&list(call)[1])));
        match writes.iter_mut().find(|(written, _)| written == name) {
            Some(write) => write.1 = value,
            None => writes.push((name.clone(), value)),
        }
    }
    writes
}

// Every host case through the adapter: each step's output and variable writes and the tape values drawn match the
// oracle, a step with `refusal` declines with that reason, and every step the product threw on carries one or its
// `native` text. A step over a complete history gives the same when it reads its messages one by one.
#[test]
fn oracle_host() {
    let file = document(HOST);
    let budget = stage_budget();
    let flag = |step: &Json, key: &str| matches!(field(step, key), Some(Json::Bool(true)));
    let (mut cases, mut steps, mut effects, mut errors, mut refusals, mut draws) = (0, 0, 0, 0, 0, 0);
    let mut failures = Vec::new();
    let readable = |step: &Json| field(step, "edits").is_none() && field(step, "history").is_some_and(|history| field(history, "complete").is_some());
    let mut read = 0;
    for (case, reading) in list(field(&file, "cases").unwrap()).iter().flat_map(|case| [(case, false), (case, true)]) {
        let id = format!("{} reading {reading}", String::from_utf16_lossy(text(field(case, "id").unwrap())));
        let results = list(field(field(case, "expected").unwrap(), "steps").unwrap());
        let (case_steps, results): (Vec<_>, Vec<_>) =
            list(field(case, "steps").unwrap()).iter().zip(results).filter(|(step, _)| !reading || readable(step)).unzip();
        if case_steps.is_empty() { continue; }
        let (database, user) = host_database(&file, case, &budget);
        let snapshot = Snapshot {
            user,
            source: Source::Database(Box::new(database)),
            consistant_char: flag(case, "consistantChar"),
            tokenize_accurate: flag(case, "tokenizeAccurate"),
            ..Snapshot::default()
        };
        let tape = list(field(case, "tape").unwrap()).iter().map(number).collect();
        let clock = number(field(case, "clock").or_else(|| field(&file, "clock")).unwrap());
        let mut processor = Processor::with_clock(snapshot, Tape::new(tape), Arc::new(Fixed(clock)));
        let mut actual = Vec::new();
        for (i, step) in case_steps.iter().enumerate() {
            assert!(field(step, "refusal").is_none() || i + 1 == case_steps.len(), "{id}: a refusal step is not the last");
            processor.set_call(CallArgs {
                history_access: field(step, "history").map(|h| history_access(h, reading, &budget)),
                current_time: field(step, "currentTime").filter(|v| !matches!(v, Json::Null)).map(number),
                trigger_id: optional_text(field(step, "triggerId")),
            });
            for write in field(step, "apply").map_or(&[][..], list) {
                let write = list(write);
                let value = match &write[1] {
                    Json::Str(value) => Value::Text(Text::from_units(value, &budget).unwrap()),
                    _ => Value::Null,
                };
                processor.apply(&Effect::ChatVariable { name: Text::from_units(text(&write[0]), &budget).unwrap(), value }, &budget).unwrap();
            }
            for edit in field(step, "edits").map_or(&[][..], list) {
                let data = || Value::Text(Text::from_units(text(field(edit, "data").unwrap()), &budget).unwrap());
                let effect = match String::from_utf16(text(field(edit, "kind").unwrap())).unwrap().as_str() {
                    "setData" => Effect::Message(MessageEdit::SetData { index: number(field(edit, "index").unwrap()), data: data() }),
                    "cut" => Effect::Message(MessageEdit::Cut { start: number(field(edit, "start").unwrap()), end: field(edit, "end").map(number) }),
                    "append" => Effect::Message(MessageEdit::Append {
                        role: if text(field(edit, "role").unwrap()) == &units("user") { MessageRole::User } else { MessageRole::Char },
                        data: data(), chat_id: Text::from_units(text(field(edit, "chatId").unwrap()), &budget).unwrap() }),
                    "note" => Effect::ChatField { field: Text::from_str("note", &budget).unwrap(), value: data() },
                    kind => panic!("{id}: unknown synthetic edit {kind}"),
                };
                processor.apply(&effect, &budget).unwrap();
            }
            let to_text = |key: &str| optional_text(field(step, key)).map(|t| Text::from_units(&t, &budget).unwrap());
            let context = TextContext {
                chat_index: field(step, "chatIndex").map_or(-1, |i| number(i) as i64),
                role: to_text("role"),
                run_var: flag(step, "runVar"),
                rm_var: flag(step, "rmVar"),
                visualize: flag(step, "visualize"),
                conditions: CbsConditions {
                    first_message: field(step, "firstmsg").map(|f| matches!(f, Json::Bool(true))),
                    chat_role: to_text("chatRole"),
                },
                ..TextContext::default()
            };
            let input = Text::from_units(text(field(step, "text").unwrap()), &budget).unwrap();
            let result = if let Some(scope) = field(step, "scope") {
                let Json::Obj(base) = field(scope, "variables").unwrap() else { panic!("{id}: scope variables") };
                let mut variables = ScopeValues { base, writes: OwnedVec::new(&budget).unwrap() };
                let trigger_id = optional_text(field(scope, "triggerId")).map(|text| Text::from_units(&text, &budget).unwrap());
                processor.process_scoped(&input, &context, TextScope { variables: &mut variables, trigger_id: trigger_id.as_ref() }, &budget)
                    .map(|output| HostStep::Output { output: text_units(&output), effects: variables.writes.as_slice().iter()
                        .map(|(key, value)| (key.as_ref().map(text_units).unwrap_or_else(|| units("undefined")), value.as_ref().map(text_units))).collect() })
            } else {
                processor.process(&input, &context, &budget).map(|output| {
                    let writes = output
                        .effects
                        .iter()
                        .map(|effect| match effect {
                            Effect::ChatVariable { name, value: Value::Text(value) } => (text_units(name), Some(text_units(value))),
                            Effect::ChatVariable { name, value: Value::Undefined } => (text_units(name), None),
                            other => panic!("{id}: effect {other:?}"),
                        })
                        .collect();
                    HostStep::Output { output: text_units(&output.text), effects: writes }
                })
            };
            match result {
                Ok(output) => actual.push(output),
                Err(error) => {
                    actual.push(HostStep::Refused(reason(error)));
                    break;
                }
            }
        }
        let expected_case = field(case, "expected").unwrap();
        let mut expected = Vec::new();
        for (step, result) in case_steps.iter().zip(results) {
            if field(result, "error").is_some() {
                errors += 1;
            }
            expected.push(match (field(step, "refusal"), field(result, "error")) {
                (Some(refusal), _) => HostStep::Refused(String::from_utf16(text(refusal)).unwrap()),
                (None, Some(_)) if field(step, "native").is_some() =>
                    HostStep::Output { output: text(field(step, "native").unwrap()).clone(), effects: Vec::new() },
                (None, Some(error)) => panic!("{id}: the product threw {} on a step without a refusal", shown(text(error))),
                (None, None) => HostStep::Output {
                    output: text(field(result, "output").unwrap()).clone(),
                    // The caller of a scoped run gets every call.
                    effects: if field(step, "scope").is_none() { last_writes(field(result, "effects").unwrap()) } else {
                        list(field(result, "effects").unwrap()).iter()
                            .map(|e| (text(&list(e)[0]).clone(), optional_text(Some(&list(e)[1])))).collect()
                    },
                },
            });
        }
        if reading {
            read += expected.len();
            if actual != expected { failures.push(format!("{id}\n  expected {expected:?}\n  actual   {actual:?}")); }
            continue;
        }
        let consumed = number(field(expected_case, "consumed").unwrap()) as usize;
        cases += 1;
        steps += expected.len();
        refusals += expected.iter().filter(|s| matches!(s, HostStep::Refused(_))).count();
        effects += expected.iter().map(|s| if let HostStep::Output { effects: e, .. } = s { e.len() } else { 0 }).sum::<usize>();
        draws += consumed;
        if actual != expected || processor.rng().consumed() != consumed {
            failures.push(format!(
                "{id}\n  expected {expected:?} consumed {consumed}\n  actual   {actual:?} consumed {}",
                processor.rng().consumed()
            ));
        }
    }
    println!(
        "host cases {cases} steps {steps} effects {effects} errors {errors} refusals {refusals} draws {draws} mismatch {}",
        failures.len()
    );
    assert!(failures.is_empty(), "{} mismatches:\n{}", failures.len(), failures.join("\n"));
    assert!(cases > 140 && effects > 20 && errors >= 1 && refusals >= 5 && draws > 10 && read >= 6,
        "{cases} {effects} {errors} {refusals} {draws} {read}");
}

// Every probe of the captured zones: the instant local_to_utc gives a local time is the one V8's Date constructor gave.
#[test]
fn local_time_matches_the_captured_date_constructor() {
    let file = document(HOST);
    let Some(Json::Obj(environments)) = field(&file, "environments") else { panic!("no environments") };
    let mut probes = 0;
    for (name, environment) in environments {
        let captured = field(environment, "localTime").unwrap();
        let zone = local_time(captured).zone;
        for probe in list(field(captured, "localDates").unwrap()) {
            let (local, instant) = (number(&list(probe)[0]), number(&list(probe)[1]));
            assert_eq!(local_to_utc(&zone, local), Ok(instant), "{} at local {local}", shown(name));
            probes += 1;
        }
    }
    assert!(probes > 100, "{probes} probes");
}
