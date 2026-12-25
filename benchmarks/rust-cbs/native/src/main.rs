// Times the template engine as the app calls it. Reads the cases of `run.mjs measure` as JSON from the standard input and
// writes each case's output with the milliseconds of its runs.
use risunest_cbs_experimental::cbs::processor::{Character, Chat, Database, Processor, Snapshot, Source};
use risunest_cbs_experimental::cbs::Units;
use risunest_ir::rng::Tape;
use risunest_ir::stage::{TextContext, TextProcessor};
use risunest_ir::{json::stringify, parse_json, Budget, Limits, Value};
use std::io::Read;
use std::time::Instant;

fn field<'a>(value: &'a Value, key: &str, budget: &Budget) -> &'a Value {
    value.get(key.as_bytes(), budget).unwrap().unwrap_or_else(|| panic!("no {key}"))
}
fn units(value: &Value, budget: &Budget) -> Units { value.to_text(budget).unwrap().units().collect() }

fn processor(snapshot: &Value, budget: &Budget) -> Processor<Tape> {
    let database = field(snapshot, "database", budget);
    let card = &field(database, "characters", budget).stored_list()[0];
    let chat = &field(card, "chats", budget).stored_list()[0];
    let variables = field(chat, "scriptstate", budget).stored_fields().iter()
        .map(|(key, value)| (key.units().skip(1).collect(), units(value, budget))).collect();
    let json = |value: &Value| parse_json(stringify(value, budget).unwrap().unwrap().as_unicode().unwrap(), budget).unwrap();
    let messages = field(chat, "message", budget).stored_list().iter().map(json).collect();
    let character = Character {
        name: units(field(card, "name", budget), budget),
        chat: Chat { variables, messages, ..Chat::default() },
        ..Character::default()
    };
    let source = Source::Database(Box::new(Database { character: Some(character), ..Database::default() }));
    Processor::new(Snapshot { user: units(field(database, "username", budget), budget), source, ..Snapshot::default() }, Tape::new(Vec::new()))
}

fn main() {
    let limits = Limits {
        max_owned_bytes: 1 << 30, max_json_bytes: 1 << 28, max_text_units: 1 << 27, max_values: 1 << 24, max_depth: 64, max_work: usize::MAX,
    };
    let budget = Budget::new(limits, Default::default()).unwrap();
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap();
    let cases = parse_json(&input, &budget).unwrap();
    let mut results = Vec::new();
    for case in cases.stored_list() {
        let mut processor = processor(field(case, "snapshot", &budget), &budget);
        let text = field(case, "text", &budget).to_text(&budget).unwrap();
        let runs = field(case, "runs", &budget).stored_number(&budget).unwrap().unwrap() as usize;
        let (mut ms, mut output) = (Vec::new(), None);
        for _ in 0..runs {
            let start = Instant::now();
            let result = processor.process(&text, &TextContext::default(), &budget).unwrap();
            ms.push(start.elapsed().as_secs_f64() * 1000.0);
            output = Some(result.text);
        }
        let output = stringify(&Value::Text(output.expect("a run")), &budget).unwrap().unwrap();
        results.push(format!(r#"{{"ms":{ms:?},"output":{}}}"#, output.as_unicode().unwrap()));
    }
    println!("[{}]", results.join(","));
}
