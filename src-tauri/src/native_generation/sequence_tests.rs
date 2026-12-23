//! Random sends beside random writes, triggers, stops and restarts.

use super::*;
use crate::native_generation::{inputs::SendMode, interaction::{tests::press, InteractionReply}};
use futures::FutureExt;
use std::{collections::{BTreeMap, BTreeSet}, path::Path, time::{Duration, Instant}};

struct Dice(u64);
impl Dice {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }
    fn below(&mut self, count: usize) -> usize { (self.next() % count as u64) as usize }
    fn one_in(&mut self, count: usize) -> bool { self.below(count) == 0 }
    fn index(&mut self) -> i64 { self.below(8) as i64 - 2 }
}

// What a script of the card does to the messages.
#[derive(Clone, Debug, PartialEq)]
enum Fx { Cut(i64, i64), Edit(i64), Add, Insert(i64), Remove(i64), Reorder, Rebuild, Var, EditOwn, RemoveOwn }

impl Fx {
    fn roll(dice: &mut Dice) -> Self {
        match dice.below(12) {
            9 | 10 => Fx::EditOwn, 11 => Fx::RemoveOwn, 0 => Fx::Cut(dice.below(4) as i64, dice.below(7) as i64), 1 => Fx::Edit(dice.index()), 2 | 3 => Fx::Add, 4 => Fx::Insert(dice.index()),
            5 => Fx::Remove(dice.index()), 6 => Fx::Reorder, 7 => if dice.one_in(3) { Fx::Rebuild } else { Fx::Add }, _ => Fx::Var,
        }
    }
    fn some(dice: &mut Dice, chance: usize) -> Vec<Self> {
        if !dice.one_in(chance) { return Vec::new(); }
        (0..1 + dice.below(3)).map(|_| Self::roll(dice)).collect()
    }
    fn removes(&self) -> bool { matches!(self, Fx::Cut(..) | Fx::Remove(_) | Fx::Reorder | Fx::Rebuild) }
    fn changes(&self) -> bool { self.removes() || matches!(self, Fx::Edit(_)) || self.by_text() }
    // Only a first message of the chat, found by its text.
    fn by_text(&self) -> bool { matches!(self, Fx::EditOwn | Fx::RemoveOwn) }
    fn v2(&self) -> Value {
        match self {
            Fx::Cut(start, end) => json!({"type":"v2CutChat","start":start.to_string(),"startType":"value","end":end.to_string(),"endType":"value","indent":0}),
            Fx::Remove(at) => json!({"type":"v2CutChat","start":(at.max(&0) + 1).to_string(),"startType":"value","end":"99","endType":"value","indent":0}),
            Fx::Rebuild => json!({"type":"v2CutChat","start":"50","startType":"value","end":"99","endType":"value","indent":0}),
            Fx::Edit(at) => json!({"type":"v2ModifyChat","index":at.max(&0).to_string(),"indexType":"value","value":"T-EDIT","valueType":"value","indent":0}),
            Fx::Add | Fx::Insert(_) | Fx::Reorder => json!({"type":"v2Impersonate","role":"user","value":"T-ROW","valueType":"value","indent":0}),
            Fx::Var | Fx::EditOwn | Fx::RemoveOwn => json!({"type":"v2SetVar","var":"t","operator":"=","value":"1","valueType":"value","indent":0}),
        }
    }
    fn lua(&self) -> String {
        match self {
            Fx::Cut(start, end) => format!("cutChat(id, {start}, {end})"), Fx::Edit(at) => format!("setChat(id, {at}, 'T-EDIT')"),
            Fx::Add => "addChat(id, 'user', 'T-ROW')".into(), Fx::Insert(at) => format!("insertChat(id, {at}, 'user', 'T-ROW')"),
            Fx::Remove(at) => format!("removeChat(id, {at})"),
            Fx::Reorder => "do local c = getFullChat(id) if #c > 1 then setFullChat(id, { c[#c], { role = 'user', data = 'T-ROW' }, c[1] }) end end".into(),
            Fx::Rebuild => "setFullChat(id, { { role = 'user', data = 'T-ROW' } })".into(), Fx::Var => "setChatVar(id, 't', '1')".into(),
            Fx::EditOwn | Fx::RemoveOwn => format!("for i, m in ipairs(getFullChat(id)) do if string.match(m.data, '^M%d') then {} break end end",
                if *self == Fx::EditOwn { "setChat(id, i - 1, 'T-EDIT')" } else { "removeChat(id, i - 1)" }),
        }
    }
}

// What another writer does.
#[derive(Clone, Debug, PartialEq)]
enum Write { Append, AppendBare, Insert(usize), Remove(usize, usize), Edit(usize), Swap(usize), Replace, Variable, Note, Memory, DeleteChat, OrderChats, Stop, Reconcile }

impl Write {
    fn roll(dice: &mut Dice) -> Self {
        match dice.below(24) {
            0..=3 => Write::Append, 4 => Write::AppendBare, 5..=7 => Write::Insert(dice.below(6)), 8..=10 => Write::Remove(dice.below(6), 1 + dice.below(2)),
            11..=13 => Write::Edit(dice.below(6)), 14 => Write::Swap(dice.below(5)), 15 => Write::Replace, 16 => Write::Variable, 17 => Write::Note,
            18 => Write::Memory, 19 => if dice.one_in(3) { Write::DeleteChat } else { Write::Edit(5) }, 20 => Write::OrderChats, 21 | 22 => Write::Stop, _ => Write::Reconcile,
        }
    }
    fn rows(&self) -> bool { !matches!(self, Write::Variable | Write::Note | Write::Memory | Write::OrderChats | Write::Stop | Write::Reconcile) }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Point { Before, Admission, Checkpoint, After }
#[derive(Clone, Copy, Debug, PartialEq)]
enum Crash { Start, Reserved, Lost }
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode { Send, Continue, Reroll }
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind { Text, Stream, Choices }

#[derive(Clone, Debug)]
struct Round { mode: Mode, answer: usize, writes: Vec<(usize, Point, Write)>, crashes: Vec<(usize, Crash)>, press: Vec<Fx> }

// The library refuses the commit of the reply, up to the segment `lift` or until the process ends.
#[derive(Clone, Debug)]
struct Refusal { lift: Option<usize>, next: Next }
// What the next process meets: a library that takes the reply, or one that refuses it again, until the process after it
// or until a later send of the same process.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Next { Takes, RefusesOnce, RefusesTwice, TakesLater }

#[derive(Clone, Debug)]
struct Scenario { rows: Vec<(bool, u8)>, kind: Kind, start: Vec<Fx>, output: Vec<Fx>, lua_start: Vec<Fx>, lua_output: Vec<Fx>, listen: Vec<Fx>, request: Vec<Fx>,
    rounds: Vec<Round>, later: Vec<Write>, other: bool, refuse: Option<Refusal> }

impl Scenario {
    fn roll(seed: u64) -> Self {
        let dice = &mut Dice(seed);
        let count = [0, 1, 1, 2, 3, 3, 4, 5][dice.below(8)];
        let rows = (0..count).map(|index| ((index + dice.below(8) / 7) % 2 == 0, match dice.below(12) { 0 | 1 => 0, 2 if index > 0 => 2, _ => 1 })).collect();
        let kind = [Kind::Text, Kind::Text, Kind::Stream, Kind::Stream, Kind::Choices][dice.below(5)];
        let rounds = (0..1 + dice.below(5) / 3).map(|round| Round {
            mode: match dice.below(6) { 0 | 1 => Mode::Continue, 2 if round == 0 => Mode::Reroll, _ => Mode::Send },
            answer: dice.below(9),
            writes: (0..dice.below(4)).map(|_| {
                let write = Write::roll(dice);
                let point = [Point::Before, Point::Before, Point::Admission, Point::Checkpoint, Point::After][dice.below(5)];
                let point = if matches!(write, Write::Stop | Write::Reconcile) && point != Point::After { Point::Before } else { point };
                (dice.below(15), point, write)
            }).collect(),
            crashes: (0..dice.below(3)).map(|_| (dice.below(15), [Crash::Start, Crash::Reserved, Crash::Lost][dice.below(3)])).collect(),
            press: if dice.one_in(5) { Fx::some(dice, 1) } else { Vec::new() },
        }).collect();
        Scenario { rows, kind, start: Fx::some(dice, 7), output: Fx::some(dice, 4), lua_start: Fx::some(dice, 8), lua_output: Fx::some(dice, 4),
            listen: Fx::some(dice, 6), request: Fx::some(dice, 10), rounds, later: (0..dice.below(3)).map(|_| Write::roll(dice)).filter(|write| *write != Write::Stop).collect(),
            other: dice.one_in(5), refuse: None }
    }

    fn refused(seed: u64) -> Self {
        let mut scenario = Self::roll(seed);
        let dice = &mut Dice(!seed);
        scenario.rounds.truncate(1);
        let round = &mut scenario.rounds[0];
        round.press.clear();
        round.answer = round.answer.max(2);
        if dice.one_in(3) { round.mode = Mode::Reroll; }
        scenario.other = false;
        scenario.refuse = Some(Refusal { lift: dice.one_in(2).then(|| 5 + dice.below(12)), next: [Next::Takes, Next::RefusesOnce, Next::RefusesTwice, Next::TakesLater][dice.below(4)] });
        scenario
    }

    fn effects(&self) -> impl Iterator<Item = &Fx> {
        [&self.start, &self.output, &self.lua_start, &self.lua_output, &self.listen, &self.request].into_iter().flatten()
            .chain(self.rounds.iter().flat_map(|round| &round.press))
    }

    fn case(&self) -> Value {
        let v2 = |effects: &[Fx]| Value::Array(effects.iter().map(Fx::v2).collect());
        let lua = |effects: &[Fx]| effects.iter().map(Fx::lua).collect::<Vec<_>>().join("\n");
        let mut code = String::new();
        if !self.lua_start.is_empty() { code += &format!("onStart = async(function(id)\n{}\nend)\n", lua(&self.lua_start)); }
        if !self.lua_output.is_empty() { code += &format!("onOutput = async(function(id)\n{}\nend)\n", lua(&self.lua_output)); }
        if !self.listen.is_empty() { code += &format!("listenEdit('editOutput', function(id, value)\n{}\nreturn value\nend)\n", lua(&self.listen)); }
        if !self.request.is_empty() { code += &format!("listenEdit('editRequest', function(id, value)\n{}\nreturn value\nend)\n", lua(&self.request)); }
        let mut triggers = Vec::new();
        if !code.is_empty() { triggers.push(json!({"comment":"","type":"manual","conditions":[],"effect":[{"type":"triggerlua","code":code}]})); }
        if !self.start.is_empty() { triggers.push(json!({"comment":"","type":"start","conditions":[],"effect":v2(&self.start)})); }
        if !self.output.is_empty() { triggers.push(json!({"comment":"","type":"output","conditions":[],"effect":v2(&self.output)})); }
        for (index, round) in self.rounds.iter().enumerate() {
            if !round.press.is_empty() { triggers.push(json!({"comment":format!("Button {index}"),"type":"manual","conditions":[],"effect":v2(&round.press)})); }
        }
        let streaming = self.kind == Kind::Stream;
        let mut root = json!({"useStreaming":streaming});
        let mut preset = json!({"useStreaming":streaming});
        if self.kind == Kind::Choices {
            root["genTime"] = json!(2);
            root["openAIKey"] = json!("synthetic-key");
            preset["aiModel"] = json!("gpt-5.4");
        }
        let messages: Vec<_> = self.rows.iter().enumerate().map(|(index, (user, id))| {
            let mut row = json!({"role":if *user { "user" } else { "char" },"data":format!("M{index}"),"time":100 * (index + 1),
                "imported":{"index":index},"promptInfo":{"promptName":"Synthetic prompt","promptToggles":[],"promptText":[]}});
            match id { 0 => {} 2 => row["chatId"] = json!("m0"), _ => row["chatId"] = json!(format!("m{index}")) }
            row
        }).collect();
        json!({"second":true,"root":root,"preset":preset,"character":{"triggerscript":triggers},"messages":messages})
    }

    fn answer(&self, round: usize) -> Reply {
        let text = |tail: &str| format!(" Reply-{round} {tail}");
        match (self.kind, self.rounds[round].answer) {
            (_, 0) => Reply::Respond { status: "400 Bad Request", body: b"{\"error\":\"synthetic\"}".to_vec() },
            (Kind::Text, 1) => reply("\"\"", None),
            (Kind::Text, _) => reply(&json!(text("done.")).to_string(), None),
            (Kind::Stream, answer) => {
                let mut chunks = vec![text(""), "goes ".into(), "on.".into()];
                chunks.truncate(1 + answer % 3);
                if answer == 1 { chunks = vec![String::new()]; }
                let count = chunks.len();
                Reply::Stream(chunks.into_iter().enumerate().map(|(index, text)| (stream_line(&json!({"message":{"content":text},"done":index + 1 == count})), None)).collect())
            }
            (Kind::Choices, answer) => {
                let texts = if answer == 1 { vec![] } else { vec![text("a."), text("b.")] };
                let choices: Vec<_> = texts.iter().enumerate().map(|(index, text)|
                    json!({"index":index,"message":{"role":"assistant","content":text},"finish_reason":"stop"})).collect();
                Reply::Respond { status: "200 OK", body: json!({"choices":choices}).to_string().into_bytes() }
            }
        }
    }
}

// What the other writers have stored, by the words of the messages. Every word is used once.
#[derive(Clone, Default)]
struct Facts { count: usize, alive: BTreeSet<String>, dead: BTreeSet<String>, variables: BTreeSet<String>, fields: BTreeMap<String, Value>, note: bool, reply_touched: bool, rows_touched: bool, deleted: bool, stopped: bool, refused: Vec<String>, log: Vec<String> }

type Shared = Arc<Mutex<Facts>>;

fn words(row: &Value) -> Vec<String> {
    row["data"].as_str().unwrap_or_default().split_whitespace()
        .filter(|word| word.len() > 1 && matches!(word.as_bytes()[0], b'M' | b'F' | b'E') && word[1..].bytes().all(|byte| byte.is_ascii_digit()))
        .map(str::to_owned).collect()
}

fn chat(store: &PersistentStore) -> Option<Value> { store.read_conversation("character", "conversation", None).unwrap().map(|chat| chat.value) }

fn unit(field: &str, value: Value) -> lww::UnitMutation {
    lww::UnitMutation::Set { key: UnitKey::new(&["conversation", "character", "conversation", field]).unwrap(), value }
}

fn splice(start: usize, delete_count: usize, messages: Vec<Value>) -> ConversationMutation {
    ConversationMutation::ReplaceRange { character_id: "character".into(), conversation_id: "conversation".into(), start: start as i64,
        delete_count: delete_count as i64, messages, conversation: None, configured_index: None, patch: None }
}

impl Facts {
    fn word(&mut self, kind: char) -> String { self.count += 1; format!("{kind}{}", self.count) }
    fn gone(&mut self, row: &Value) {
        if row["data"].as_str().is_some_and(|text| text.contains("Reply-")) || row.get("generationInfo").is_some() { self.reply_touched = true; }
        for word in words(row) { self.alive.remove(&word); self.dead.insert(word); }
    }

    // One stored change, tried again when another commit was first.
    fn write(&mut self, store: &mut PersistentStore, write: &Write) {
        for attempt in 0.. {
            let mut next = self.clone();
            let revision = store.revision().unwrap();
            let Some(stored) = chat(store) else { return };
            let rows = stored["message"].as_array().unwrap().clone();
            let row = |facts: &mut Facts, id: bool| {
                let word = facts.word('F');
                facts.alive.insert(word.clone());
                let mut row = json!({"role":"user","data":word});
                if id { row["chatId"] = json!(uuid::Uuid::new_v4().to_string()); }
                row
            };
            let mut commit = WorkingSetCommit { expected_revision: revision, ..Default::default() };
            if write.rows() { next.rows_touched = true; }
            match write {
                Write::Append | Write::AppendBare => commit.conversations = Some(vec![splice(rows.len(), 0, vec![row(&mut next, *write == Write::Append)])]),
                Write::Insert(at) => commit.conversations = Some(vec![splice(at % (rows.len() + 1), 0, vec![row(&mut next, true)])]),
                Write::Remove(at, count) => {
                    if rows.is_empty() { return; }
                    let at = at % rows.len();
                    let end = (at + count).min(rows.len());
                    for row in &rows[at..end] { next.gone(row); }
                    commit.conversations = Some(vec![splice(at, end - at, Vec::new())]);
                }
                Write::Edit(at) => {
                    if rows.is_empty() { return; }
                    let at = at % rows.len();
                    let mut row = rows[at].clone();
                    next.gone(&row);
                    let word = next.word('E');
                    next.alive.insert(word.clone());
                    next.fields.insert(word.clone(), row["imported"].clone());
                    row["data"] = json!(word);
                    commit.conversations = Some(vec![splice(at, 1, vec![row])]);
                }
                Write::Swap(at) => {
                    if rows.len() < 2 { return; }
                    let at = at % (rows.len() - 1);
                    commit.conversations = Some(vec![splice(at, 2, vec![rows[at + 1].clone(), rows[at].clone()])]);
                }
                Write::Replace => {
                    for row in &rows { next.gone(row); }
                    let new = vec![row(&mut next, true), row(&mut next, true)];
                    commit.conversations = Some(vec![splice(0, rows.len(), new)]);
                }
                Write::Variable => {
                    let word = next.word('v');
                    let mut state = stored["scriptstate"].clone();
                    state[format!("${word}")] = json!("yes");
                    next.variables.insert(format!("${word}"));
                    commit.unit_mutations = Some(vec![unit("scriptstate", state)]);
                }
                Write::Note => { next.note = true; commit.unit_mutations = Some(vec![unit("note", json!("F-NOTE"))]); }
                Write::Memory => commit.unit_mutations = Some(vec![unit("hypaV3Data", json!({"summaries":[]}))]),
                Write::DeleteChat => {
                    next.deleted = true;
                    commit.conversations = Some(vec![ConversationMutation::Delete { character_id: "character".into(), conversation_id: "conversation".into() }]);
                }
                Write::OrderChats => commit.conversations = Some(vec![ConversationMutation::Reorder { character_id: "character".into(),
                    conversation_ids: vec!["other".into(), "conversation".into()] }]),
                Write::Stop | Write::Reconcile => unreachable!(),
            }
            match store.commit(&commit) {
                Ok(_) => { next.log.push(format!("{write:?}")); *self = next; return; }
                Err(StoreError::RevisionConflict { .. }) if attempt < 5 => {}
                Err(error) => { self.refused.push(format!("{write:?}: {error:?}")); return; }
            }
        }
    }
}

fn act(store: &Mutex<PersistentStore>, facts: &Mutex<Facts>, ticket: &Ticket, write: &Write) {
    let mut store = store.lock().unwrap_or_else(|error| error.into_inner());
    let mut facts = facts.lock().unwrap_or_else(|error| error.into_inner());
    match write {
        Write::Stop => {
            facts.stopped = true;
            if let Err(error) = service::cancel_generation(&mut store, ticket) { facts.log.push(format!("stop refused {error:?}")); }
        }
        Write::Reconcile => {
            if let Err(error) = store.generation_reconcile_orphans() { facts.refused.push(format!("reconcile beside a live send: {error:?}")); }
            let _ = service::owner_status(&store, ticket);
        }
        write => facts.write(&mut store, write),
    }
}

fn copy_files(from: &Path, to: &Path, keep: &dyn Fn(&str) -> bool) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().unwrap().is_dir() { copy_files(&entry.path(), &to.join(&name), keep); continue; }
        if name.ends_with("-shm") || !keep(&name) { continue; }
        let _ = std::fs::copy(entry.path(), to.join(&name));
    }
}

struct Closed { label: String, directory: tempfile::TempDir, facts: Facts, round: usize }

pub(super) struct Steps { before: Vec<Step>, admission: Option<Step>, checkpoint: Option<Step>, reserved: Option<Step>, after: Vec<Step> }
type Step = Box<dyn FnOnce() + Send>;

impl Steps {
    pub(super) fn run(self, work: impl FnOnce()) {
        for step in self.before { step(); }
        lww::AFTER_INTENT_RESERVED.with(|hook| *hook.borrow_mut() = self.reserved.map(|step| step as Box<dyn FnOnce()>));
        // The commit of the step itself must not take the hook of the send's commit.
        let apart = |step: Step| move || {
            let kept = lww::AFTER_INTENT_RESERVED.with(|hook| hook.borrow_mut().take());
            let admission = lww::BEFORE_COMMIT_ADMISSION.with(|hook| hook.borrow_mut().take());
            step();
            lww::BEFORE_COMMIT_ADMISSION.with(|hook| *hook.borrow_mut() = admission);
            lww::AFTER_INTENT_RESERVED.with(|hook| *hook.borrow_mut() = kept);
        };
        if let Some(step) = self.admission { let step = apart(step); lww::BEFORE_COMMIT_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move |_| step()))); }
        if let Some(step) = self.checkpoint { let step = apart(step); generation::BEFORE_CHECKPOINT_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(step))); }
        work();
        lww::BEFORE_COMMIT_ADMISSION.with(|hook| hook.borrow_mut().take());
        generation::BEFORE_CHECKPOINT_COMMIT.with(|hook| hook.borrow_mut().take());
        lww::AFTER_INTENT_RESERVED.with(|hook| hook.borrow_mut().take());
        for step in self.after { step(); }
    }
}

const SEGMENTS: usize = 40;

fn plan(scenario: &Scenario, number: usize, directory: &Path, store: &Arc<Mutex<PersistentStore>>, facts: &Shared, ticket: &Ticket, copies: &Arc<Mutex<Vec<Closed>>>) -> Vec<Option<Fault>> {
    let round = &scenario.rounds[number];
    (0..SEGMENTS).map(|segment| {
        let step = |write: &Write| -> Step {
            let (store, facts, ticket, write) = (store.clone(), facts.clone(), ticket.clone(), write.clone());
            Box::new(move || act(&store, &facts, &ticket, &write))
        };
        let writes = |point: Point| round.writes.iter().filter(move |(at, when, _)| *at == segment && *when == point).map(|(_, _, write)| step(write)).collect::<Vec<_>>();
        let crash = |kind: Crash| round.crashes.iter().any(|(at, crash)| *at == segment && *crash == kind);
        let mut steps = Steps { before: writes(Point::Before), admission: writes(Point::Admission).pop(), checkpoint: writes(Point::Checkpoint).pop(), reserved: None, after: Vec::new() };
        if scenario.refuse.as_ref().is_some_and(|refuse| refuse.lift == Some(segment)) {
            let directory = directory.to_owned();
            steps.before.push(Box::new(move || refuse_replies(&directory, false)));
        }
        let copy = |label: String| {
            let (directory, facts, copies) = (directory.to_owned(), facts.clone(), copies.clone());
            move || {
                let to = tempfile::tempdir().unwrap();
                copy_files(&directory, to.path(), &|_| true);
                let facts = facts.lock().unwrap_or_else(|error| error.into_inner()).clone();
                copies.lock().unwrap().push(Closed { label, directory: to, facts, round: number });
            }
        };
        if crash(Crash::Start) { steps.before.push(Box::new(copy(format!("start of segment {segment}")))); }
        if crash(Crash::Reserved) || crash(Crash::Lost) {
            let device: Arc<Mutex<Option<(tempfile::TempDir, i64)>>> = Arc::default();
            let reserved = crash(Crash::Reserved).then(|| copy(format!("write reserved in segment {segment}")));
            let lost = crash(Crash::Lost);
            let (from, store_at, slot) = (directory.to_owned(), store.clone(), device.clone());
            steps.reserved = Some(Box::new(move || {
                if let Some(copy) = reserved { copy(); }
                if lost {
                    let to = tempfile::tempdir().unwrap();
                    copy_files(&from, to.path(), &|name| name.starts_with("device.sqlite"));
                    let revision = store_at.lock().unwrap_or_else(|error| error.into_inner()).revision().unwrap();
                    *slot.lock().unwrap() = Some((to, revision));
                }
            }));
            if lost {
                let (from, store_at, facts, copies) = (directory.to_owned(), store.clone(), facts.clone(), copies.clone());
                steps.after.push(Box::new(move || {
                    let Some((to, revision)) = device.lock().unwrap().take() else { return };
                    // Only the one commit whose answer the process never saw.
                    if store_at.lock().unwrap_or_else(|error| error.into_inner()).revision().unwrap() != revision + 1 { return; }
                    copy_files(&from, to.path(), &|name| !name.starts_with("device.sqlite"));
                    let facts = facts.lock().unwrap_or_else(|error| error.into_inner()).clone();
                    copies.lock().unwrap().push(Closed { label: format!("write of segment {segment} stored, its answer lost"), directory: to, facts, round: number });
                }));
            }
        }
        steps.after.extend(writes(Point::After));
        Some(Fault::Steps(steps))
    }).collect()
}

static ENDS: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());

fn count_end(name: String) { *ENDS.lock().unwrap().entry(name).or_default() += 1; }

fn records(store: &PersistentStore) -> Value { serde_json::from_str::<Value>(&journal(store)).unwrap()["journal"]["records"].take() }

// Every process that sent a request here has ended.
fn restart_all(store: &PersistentStore) {
    let mut stored: Value = serde_json::from_str(&journal(store)).unwrap();
    let session = uuid::Uuid::new_v4().to_string();
    for record in stored["journal"]["records"].as_object_mut().unwrap().values_mut() {
        if record["session"].is_string() { record["session"] = json!(session); }
    }
    store.device_store().unwrap().connection().execute("UPDATE device_settings SET value=?1 WHERE key=?2", [stored.to_string().as_str(), JOURNAL_KEY]).unwrap();
}

// The page removes what is left of a reroll that did not become a candidate.
fn drop_reroll(store: &mut PersistentStore) {
    if chat(store).is_none_or(|chat| chat["rerollRecovery"].is_null()) { return; }
    let key = UnitKey::new(&["conversation", "character", "conversation", "rerollRecovery"]).unwrap();
    store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![lww::UnitMutation::Delete { key }]), ..Default::default() }).unwrap();
}

fn check_messages(scenario: &Scenario, store: &PersistentStore, facts: &Facts, at: &str, problems: &mut Vec<String>) {
    let Some(stored) = chat(store) else {
        if !facts.deleted { problems.push(format!("the chat is gone | {at}")); }
        return;
    };
    if facts.deleted { problems.push(format!("a deleted chat is back | {at}")); return; }
    let rows = stored["message"].as_array().unwrap();
    let shown: Vec<_> = rows.iter().map(|row| row["data"].as_str().unwrap_or("?")).collect();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for word in rows.iter().flat_map(words) { *seen.entry(word).or_default() += 1; }
    // A script that writes the whole list back cannot tell two messages with one ID apart.
    let rebuilds = scenario.effects().any(|fx| *fx == Fx::Reorder) && scenario.rows.iter().any(|(_, id)| *id == 2);
    for word in facts.dead.iter().filter(|word| !rebuilds || !word.starts_with('M')) { if seen.contains_key(word) { problems.push(format!("a removed text is back | {at}: {word} in {shown:?}")); } }
    let left = scenario.effects().all(|fx| !fx.changes() || fx.by_text());
    for row in rows {
        for word in words(row) {
            let own = match word.strip_prefix('M').and_then(|index| index.parse::<usize>().ok()) {
                Some(index) => json!({"index":index}), None => facts.fields.get(&word).cloned().unwrap_or(Value::Null),
            };
            if row["imported"] == own || row.get("generationInfo").is_some() { continue; }
            if !row["imported"].is_null() { problems.push(format!("a message has the fields of another one | {at}: {word} has {} in {shown:?}", row["imported"])); }
            else if left { problems.push(format!("a message lost its other fields | {at}: {word} in {shown:?}")); }
        }
        if row.as_object().is_some_and(|row| row.keys().any(|field| field.starts_with('\0'))) { problems.push(format!("a message is stored in part | {at}: {shown:?}")); }
    }
    for (word, count) in &seen { if *count > 1 { problems.push(format!("a message is there twice | {at}: {word} in {shown:?}")); } }
    if !scenario.effects().any(Fx::changes) {
        for word in &facts.alive { if !seen.contains_key(word) { problems.push(format!("a message is lost | {at}: {word} not in {shown:?}")); } }
    }
    if left {
        for word in facts.alive.iter().filter(|word| word.starts_with('F')) {
            if !seen.contains_key(word) { problems.push(format!("a message of another writer is lost beside a script that leaves it | {at}: {word} not in {shown:?}")); }
        }
    }
    let mut ids: BTreeMap<&str, usize> = BTreeMap::new();
    for id in rows.iter().filter_map(|row| row["chatId"].as_str()) { *ids.entry(id).or_default() += 1; }
    if ids.iter().any(|(id, count)| *count > 1 && *id != "m0") { problems.push(format!("an ID is there twice | {at}: {shown:?}")); }
    for round in 0..scenario.rounds.len() {
        let count = shown.iter().filter(|text| text.contains(&format!("Reply-{round}"))).count();
        if count > 1 { problems.push(format!("a reply is there twice | {at}: {shown:?}")); }
    }
    for name in &facts.variables { if stored["scriptstate"][name] != "yes" { problems.push(format!("a variable is lost | {at}: {name}")); } }
    if facts.note && stored["note"] != "F-NOTE" { problems.push(format!("a note is lost | {at}: {}", stored["note"])); }
}

// A completed send has its reply in the chat, unless another writer took it away.
fn check_reply(scenario: &Scenario, store: &PersistentStore, facts: &Facts, ticket: &Ticket, round: usize, at: &str, problems: &mut Vec<String>) {
    if scenario.rounds[round].answer < 2 || facts.reply_touched || facts.deleted { return; }
    let Some(stored) = chat(store) else { return };
    let records = records(store);
    let id = &records[ticket.sequence.0.to_string()]["message_id"];
    let rows: Vec<_> = stored["message"].as_array().unwrap().iter()
        .filter(|row| row["data"].as_str().is_some_and(|text| text.contains(&format!("Reply-{round}")) || text.contains("T-EDIT"))).collect();
    let there = if scenario.rounds[round].mode == Mode::Continue { !rows.is_empty() } else { rows.iter().filter(|row| row["chatId"] == *id
        // A stored candidate has the ID that all candidates of the reply share.
        || scenario.rounds[round].mode == Mode::Reroll && row["responseVariants"]["groupId"] == row["chatId"]).count() == 1 };
    if !there { problems.push(format!("a completed send has no reply | {at}: {:?}", stored["message"].as_array().unwrap().iter().map(|row| row["data"].as_str().unwrap_or("?")).collect::<Vec<_>>())); }
}

// Nothing of the ended send is open, and both chats can send.
async fn check_sends(harness: &mut Harness, facts: &Facts, at: &str, both: bool, problems: &mut Vec<String>) {
    for (sequence, record) in records(&harness.store).as_object().unwrap() {
        if !both && (record["target"]["conversationId"] == "other" || record["target"]["conversation_id"] == "other") { continue; }
        if !record["attempt"].is_null() { problems.push(format!("a write of an ended send stays open | {at}: {sequence} {}", record["attempt"])); }
        if record["phase"] == "Running" || record["phase"] == "running" { problems.push(format!("an ended send still runs | {at}: {sequence}")); }
    }
    drop_reroll(&mut harness.store);
    for name in ["conversation", "other"] {
        if name == "conversation" && facts.deleted || name == "other" && !both { continue; }
        can_send(harness, name, at, problems).await;
    }
}

async fn can_send(harness: &mut Harness, name: &str, at: &str, problems: &mut Vec<String>) {
    harness.intent.mode = SendMode::default();
    {
        harness.intent.target.conversation_id = name.into();
        harness.intent.target.expected_revision = harness.store.revision().unwrap();
        let ticket = match service::reserve_ollama(&mut harness.store, &harness.intent) {
            Ok(ticket) => ticket, Err(error) => { problems.push(format!("the next send is refused in {name} | {at}: {error:?}")); return; }
        };
        match tokio::time::timeout(Duration::from_secs(20), harness.prepare(&ticket)).await {
            Err(_) => problems.push(format!("the next send never prepares in {name} | {at}")),
            Ok(Ok(ReadyPreparation::Ready(_))) => {}
            Ok(Ok(other)) => problems.push(format!("the next send does not start in {name} | {at}: {other:?}")),
            Ok(Err(error)) => problems.push(format!("the next send fails in {name} | {at}: {error:?}")),
        }
    }
}

async fn check_copy(scenario: &Scenario, copy: Closed, ticket: &Ticket, intent: &OllamaIntent, reroll: bool, early: bool, problems: &mut Vec<String>) {
    let at = format!("app closed at the {}", copy.label);
    let mut facts = copy.facts;
    let mut store = PersistentStore::open(copy.directory.path()).unwrap();
    restart_all(&store);
    if let Err(error) = store.generation_reset_undecodable_journal() { problems.push(format!("the journal is refused at the start | {at}: {error:?}")); }
    if let Err(error) = store.generation_drop_unresolvable_attempts() { problems.push(format!("an open write is refused at the start | {at}: {error:?}")); }
    let later = |store: &mut PersistentStore, facts: &mut Facts| for write in &scenario.later { if *write != Write::Reconcile { facts.write(store, write); } };
    if early { later(&mut store, &mut facts); }
    let proven = || -> Option<i64> {
        let request: Option<String> = records(&store)[ticket.sequence.0.to_string()]["attempt"]["request_id"].as_str().map(str::to_owned);
        rusqlite::Connection::open(copy.directory.path().join("persistent/persistent.sqlite")).unwrap().query_row("SELECT revision FROM lww_requests WHERE request_id=?1", [request?], |row| row.get(0)).ok()
    };
    let proven = proven();
    let mut ended = false;
    match store.generation_recover(ticket) {
        Ok(status) => {
            ended = status.phase.terminal();
            count_end(format!("recovered {:?}", status.phase));
            let kept = records(&store)[ticket.sequence.0.to_string()]["committed_revision"].as_i64();
            if proven.is_some() && kept < proven { problems.push(format!("a proven commit loses its revision | {at}: {kept:?} after {proven:?}")); }
            if status.phase == Phase::Completed { check_reply(scenario, &store, &facts, ticket, copy.round, &at, problems); }
        }
        Err(error) => problems.push(format!("the send cannot be recovered | {at}: {error:?}")),
    }
    // The page asks for a reroll only once its send has ended.
    if reroll && ended {
        if let Err(error) = store.generation_finish_reroll(ticket, generation::RerollAction::Recover, "next") { problems.push(format!("the reroll cannot be recovered | {at}: {error:?}")); }
    }
    if !early { later(&mut store, &mut facts); }
    if let Err(error) = store.generation_reconcile_orphans() { problems.push(format!("ended sends cannot be settled | {at}: {error:?}")); }
    for refused in &facts.refused { problems.push(format!("a write is refused | {at}: {refused}")); }
    check_messages(scenario, &store, &facts, &at, problems);
    let access = Arc::new(TestAccess { store: Mutex::new(store.open_native_job_store().unwrap()), faults: Mutex::new(VecDeque::new()), cache_opens: Arc::default() });
    let mut harness = Harness { directory: copy.directory, store, intent: intent.clone(), access, host: OwnerHost::new(USER_AGENT).unwrap(), message_count: 0 };
    check_sends(&mut harness, &facts, &at, true, problems).await;
}

fn refuse_replies(directory: &Path, refuse: bool) {
    let library = rusqlite::Connection::open(directory.join("persistent/persistent.sqlite")).unwrap();
    library.busy_timeout(Duration::from_secs(5)).unwrap();
    for event in ["INSERT", "UPDATE"] {
        library.execute_batch(&if refuse {
            format!("CREATE TRIGGER IF NOT EXISTS synthetic_refused_{event} BEFORE {event} ON messages WHEN instr(NEW.value,'Reply-')>0 BEGIN SELECT RAISE(ABORT,'synthetic refusal'); END;")
        } else { format!("DROP TRIGGER IF EXISTS synthetic_refused_{event};") }).unwrap();
    }
}

// The commit of the reply was refused. No other chat waits for it, and once the library takes it, nothing is missing.
async fn check_refused(scenario: &Scenario, closed: Closed, intent: &OllamaIntent, ticket: &Ticket, end: Option<&str>, reroll: bool, next: Next, problems: &mut Vec<String>) {
    let mut facts = closed.facts;
    let mut directory = Some(closed.directory);
    let starts = match next { Next::Takes | Next::TakesLater => 1, Next::RefusesOnce => 2, Next::RefusesTwice => 3 };
    for process in 1..=starts {
        let mut holds = process < starts || next == Next::TakesLater;
        let mut at = format!("{}, process {process} after the refused reply{}", closed.label, if holds { ", refused again" } else { "" });
        let kept = directory.take().unwrap();
        refuse_replies(kept.path(), holds);
        let mut store = PersistentStore::open(kept.path()).unwrap();
        restart_all(&store);
        if let Err(error) = store.generation_reset_undecodable_journal() { problems.push(format!("the journal is refused at the start | {at}: {error:?}")); }
        if let Err(error) = store.generation_drop_unresolvable_attempts() { problems.push(format!("an open write is refused at the start | {at}: {error:?}")); }
        if process == 1 { for write in &scenario.later { if *write != Write::Reconcile { facts.write(&mut store, write); } } }
        for refused in std::mem::take(&mut facts.refused) {
            if !holds || !refused.contains("synthetic refusal") { problems.push(format!("a write is refused | {at}: {refused}")); continue; }
            // The library refuses every change of a row with the reply here, also that of another writer, until it is set aside.
            for _ in 0..3 { let _ = store.lww_recover_intents(); }
        }
        let mut recovered = store.generation_recover(ticket);
        if let Err(error) = store.generation_reconcile_orphans() { problems.push(format!("ended sends cannot be settled | {at}: {error:?}")); }
        let access = Arc::new(TestAccess { store: Mutex::new(store.open_native_job_store().unwrap()), faults: Mutex::new(VecDeque::new()), cache_opens: Arc::default() });
        let mut harness = Harness { directory: kept, store, intent: intent.clone(), access, host: OwnerHost::new(USER_AGENT).unwrap(), message_count: 0 };
        can_send(&mut harness, "other", &at, problems).await;
        if holds && recovered.is_err() {
            // What the person meets who sends in the waiting chat.
            let mut own = Vec::new();
            can_send(&mut harness, "conversation", "", &mut own).await;
            count_end(format!("the waiting chat, process {process}: {}", own.first().map_or("sends".into(), |text| text.chars().take(150).collect::<String>())));
        }
        if holds && next == Next::TakesLater {
            check_messages(scenario, &harness.store, &facts, &at, problems);
            refuse_replies(harness.directory.path(), false);
            holds = false;
            at += ", then taken";
            // The next send of the chat looks at every earlier one first.
            if let Err(error) = harness.store.generation_reconcile_orphans() { problems.push(format!("ended sends cannot be settled | {at}: {error:?}")); }
            recovered = harness.store.generation_recover(ticket);
        }
        count_end(format!("refused{} {} {next:?}, process {process}: {}", if scenario.effects().any(Fx::changes) { " with scripts" } else { "" }, end.unwrap_or("closed"),
            match &recovered { Ok(status) => format!("{:?}", status.phase), Err(error) => format!("{error:?}").chars().take(90).collect() }));
        check_messages(scenario, &harness.store, &facts, &at, problems);
        if !holds {
            let status = match recovered {
                Ok(status) => status,
                Err(error) => { problems.push(format!("the send cannot be recovered | {at}: {error:?}")); return; }
            };
            if status.phase == Phase::Completed { check_reply(scenario, &harness.store, &facts, ticket, 0, &at, problems); }
            let removes = scenario.later.iter().any(|write| matches!(write, Write::Remove(..) | Write::Replace));
            if end == Some("unsettled") && !scenario.effects().any(Fx::changes) && !(reroll && removes) && !facts.reply_touched && !facts.deleted && status.phase != Phase::Stale {
                let rows = chat(&harness.store).unwrap()["message"].as_array().unwrap().iter()
                    .filter(|row| row["data"].as_str().is_some_and(|text| text.contains("Reply-0"))).count();
                if rows != 1 { problems.push(format!("a received reply is not stored | {at}: {rows} rows, {:?}", status.phase)); }
            }
            if reroll && removes && end == Some("unsettled") {
                let rows = chat(&harness.store).map_or(Value::Null, |chat| chat["message"].as_array().unwrap().iter().map(|row| row["data"].clone()).collect());
                count_end(format!("given-up reroll beside a removal: {:?}, reply {}", status.phase, if rows.to_string().contains("Reply-0") { "stored" } else { "not stored" }));
            }
            if reroll && status.phase.terminal() {
                if let Err(error) = harness.store.generation_finish_reroll(ticket, generation::RerollAction::Recover, "next") { problems.push(format!("the reroll cannot be recovered | {at}: {error:?}")); }
                check_messages(scenario, &harness.store, &facts, &at, problems);
            }
            if status.phase != Phase::Reserved { check_sends(&mut harness, &facts, &at, false, problems).await; }
        }
        directory = Some(harness.directory);
    }
}

async fn play(scenario: &Scenario) -> Vec<String> {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let mut problems = Vec::new();
    let releases: Vec<_> = scenario.rounds.iter().map(|round| (!round.press.is_empty()).then(|| Arc::new(Notify::new()))).collect();
    // The request names no round, so each round has a server of its own.
    let first = serve(Vec::new()).await;
    let mut harness = output_harness(&first.origin, &scenario.case());
    let facts: Shared = Arc::default();
    facts.lock().unwrap().alive = (0..scenario.rows.len()).map(|index| format!("M{index}")).collect();
    let writer = Arc::new(Mutex::new(harness.store.open_native_job_store().unwrap()));
    let held = if scenario.other { Some(harness.ready_in("other", RegistryLimits::PRODUCTION).await) } else { None };
    for (index, round) in scenario.rounds.iter().enumerate() {
        let Some(stored) = chat(&harness.store) else { break };
        let rows = stored["message"].as_array().unwrap().clone();
        let at = format!("round {index} {:?}", round.mode);
        let answer = match &releases[index] { Some(release) => gated(release, scenario.answer(index)), None => scenario.answer(index) };
        let mut answers = vec![answer];
        answers.extend((0..4).map(|_| scenario.answer(index)));
        let server = serve(answers).await;
        harness.commit(WorkingSetCommit { unit_mutations: Some(vec![lww::UnitMutation::Set { key: UnitKey::new(&["root", "ollamaURL"]).unwrap(), value: json!(server.origin) }]), ..Default::default() });
        harness.intent.mode = if round.mode == Mode::Continue && !rows.is_empty() { SendMode::Continue { used_continue_tokens: 0 } } else { SendMode::default() };
        let reroll = round.mode == Mode::Reroll && rows.last().is_some_and(|row| row["role"] == "char");
        if reroll {
            let last = rows.last().unwrap();
            let mut facts = facts.lock().unwrap();
            for word in words(last) { facts.alive.remove(&word); }
            let mut recovery = json!({"attemptId":"synthetic-reroll","phase":"generating","startIndex":rows.len() - 1,"original":[last],"responseCount":1,"outputs":{}});
            if let Some(anchor) = rows.len().checked_sub(2).and_then(|at| rows[at].get("chatId")) { recovery["anchorId"] = anchor.clone(); }
            harness.commit(WorkingSetCommit { conversations: Some(vec![splice(rows.len() - 1, 1, Vec::new())]), unit_mutations: Some(vec![unit("rerollRecovery", recovery)]), ..Default::default() });
        }
        harness.intent.target.conversation_id = "conversation".into();
        harness.intent.target.expected_revision = harness.store.revision().unwrap();
        let ticket = match service::reserve_ollama(&mut harness.store, &harness.intent) {
            Ok(ticket) => ticket, Err(error) => { problems.push(format!("the send is refused | {at}: {error:?}")); break; }
        };
        if reroll { harness.store.generation_bind_reroll(&ticket, "live").unwrap(); }
        let copies: Arc<Mutex<Vec<Closed>>> = Arc::default();
        harness.faults(plan(scenario, index, harness.directory.path(), &writer, &facts, &ticket, &copies));
        let started = facts.lock().unwrap().clone();
        if scenario.refuse.is_some() { refuse_replies(harness.directory.path(), true); }
        let mut end = String::new();
        match tokio::time::timeout(Duration::from_secs(20), harness.prepare(&ticket)).await {
            Err(_) => problems.push(format!("the send never prepares | {at}")),
            Ok(Err(error)) => {
                let facts = facts.lock().unwrap();
                end = "refused".into();
                if !facts.deleted && !facts.stopped { problems.push(format!("the preparation fails | {at}: {error:?}")); }
            }
            Ok(Ok(ReadyPreparation::Existing(status))) => end = format!("{:?} before the request", status.phase),
            Ok(Ok(ReadyPreparation::Failed { error, status })) => {
                end = format!("{:?} before the request", status.phase);
                if !facts.lock().unwrap().deleted && !format!("{error:?}").contains("continue-empty-conversation") { problems.push(format!("the preparation has an error | {at}: {error:?}")); }
            }
            Ok(Ok(ReadyPreparation::Ready(mut ready))) => {
                if scenario.kind == Kind::Choices { ready.set_openai_direct_test_url(format!("{}/v1/chat/completions", server.origin)); }
                let mut task = harness.execute(ready);
                if let Some(release) = &releases[index] {
                    let since = Instant::now();
                    while server.requests().is_empty() && !task.is_finished() && since.elapsed() < Duration::from_secs(20) { tokio::time::sleep(Duration::from_millis(3)).await; }
                    if !server.requests().is_empty() && chat(&harness.store).is_some() {
                        let reply = press(&mut harness.store, &format!("Button {index}")).await;
                        let ran = matches!(&reply, InteractionReply::Committed { end: Some(end), .. } | InteractionReply::Done { end } if end.ran && end.failed.is_none() && end.error.is_none());
                        let facts = facts.lock().unwrap();
                        if !ran && !facts.deleted { problems.push(format!("a button is refused | {at}: {reply:?}")); }
                    }
                    release.notify_one();
                }
                match tokio::time::timeout(Duration::from_secs(20), &mut task).await {
                    Err(_) => { task.abort(); problems.push(format!("the send never ends | {at}")); return problems; }
                    Ok(Err(error)) => problems.push(format!("the send panics | {at}: {error}")),
                    Ok(Ok(execution)) => match &execution.result {
                        Ok(status) => end = format!("{:?}", status.phase),
                        Err(_) if scenario.refuse.is_some() => end = "unsettled".into(),
                        Err(error) => problems.push(format!("the send ends without a result | {at}: {error:?} {:?}", execution.diagnostic)),
                    },
                }
            }
        }
        harness.faults(Vec::new());
        let now = facts.lock().unwrap().clone();
        for refused in &now.refused { problems.push(format!("a write is refused | {at}: {refused}")); }
        facts.lock().unwrap().refused.clear();
        if let Some(refuse) = &scenario.refuse {
            can_send(&mut harness, "other", "in the process with the refused reply", &mut problems).await;
            check_messages(scenario, &harness.store, &now, "in the process with the refused reply", &mut problems);
            for copy in std::mem::take(&mut *copies.lock().unwrap()) {
                check_refused(scenario, copy, &harness.intent, &ticket, None, reroll, refuse.next, &mut problems).await;
            }
            let directory = tempfile::tempdir().unwrap();
            copy_files(harness.directory.path(), directory.path(), &|_| true);
            let closed = Closed { label: format!("ended {end}"), directory, facts: now, round: 0 };
            check_refused(scenario, closed, &harness.intent, &ticket, Some(&end), reroll, refuse.next, &mut problems).await;
            return problems;
        }
        let touched: Vec<_> = now.log[started.log.len()..].to_vec();
        if reroll {
            let action = if end == "Completed" { generation::RerollAction::Commit } else { generation::RerollAction::Release };
            match harness.store.generation_finish_reroll(&ticket, action, "live") {
                Ok(done) => count_end(format!("reroll {end} {}", format!("{done:?}").split(|at: char| !at.is_alphanumeric()).next().unwrap())),
                Err(error) => problems.push(format!("the reroll cannot be finished | {at}: {error:?}")),
            }
        }
        let calm = !scenario.effects().any(Fx::changes);
        let quiet = round.press.is_empty() && !round.writes.iter().any(|(.., write)| write.rows());
        if calm && quiet && end.starts_with("Stale") { problems.push(format!("the send loses its place without a reason | {at}: {end} beside {touched:?}")); }
        if calm && end.starts_with("Stale") && round.mode == Mode::Send && !now.deleted && !now.reply_touched { problems.push(format!("a plain send loses its place | {at}: {end} beside {touched:?}")); }
        if calm && !now.reply_touched && !now.deleted && end == "Completed" && scenario.rounds[index].answer > 1 {
            let count = chat(&harness.store).map_or(0, |chat| chat["message"].as_array().unwrap().iter().filter(|row| row["data"].as_str().unwrap_or("").contains(&format!("Reply-{index}"))).count());
            if count != 1 { problems.push(format!("a paid reply is not there | {at}: {count} beside {touched:?}")); }
        }
        if end == "Completed" { check_reply(scenario, &harness.store, &now, &ticket, index, &at, &mut problems); }
        if end.starts_with("Cancelled") && !now.stopped { problems.push(format!("a send is cancelled that nobody stopped | {at}")); }
        count_end(format!("{:?} {:?} {end}{}", round.mode, scenario.kind, if calm { "" } else { " with scripts" }));
        check_messages(scenario, &harness.store, &now, &at, &mut problems);
        for (index, copy) in std::mem::take(&mut *copies.lock().unwrap()).into_iter().enumerate() {
            check_copy(scenario, copy, &ticket, &harness.intent, reroll, index % 2 == 0, &mut problems).await;
        }
        drop_reroll(&mut harness.store);
        if !problems.is_empty() { break; }
    }
    if problems.is_empty() {
        let now = facts.lock().unwrap().clone();
        check_sends(&mut harness, &now, "after the send", held.is_none(), &mut problems).await;
        restart_all(&harness.store);
        if let Err(error) = harness.store.generation_reconcile_orphans() { problems.push(format!("ended sends cannot be settled | after a restart: {error:?}")); }
        check_sends(&mut harness, &now, "after a restart", true, &mut problems).await;
    }
    problems
}

async fn seen(scenario: &Scenario) -> Vec<String> {
    match std::panic::AssertUnwindSafe(tokio::time::timeout(Duration::from_secs(150), play(scenario))).catch_unwind().await {
        Ok(Ok(problems)) => problems,
        Ok(Err(_)) => vec!["the whole sequence hangs | ".into()],
        Err(panic) => vec![format!("panic {} | ", panic.downcast_ref::<String>().cloned().or_else(|| panic.downcast_ref::<&str>().map(|text| text.to_string())).unwrap_or_default().chars().take(160).collect::<String>())],
    }
}

fn name(problem: &str) -> String { problem.split(" | ").next().unwrap().into() }

fn without<T>(all: &mut Vec<Scenario>, from: &Scenario, get: impl Fn(&mut Scenario) -> &mut Vec<T>) {
    let count = get(&mut from.clone()).len();
    for at in 0..count { let mut next = from.clone(); get(&mut next).remove(at); all.push(next); }
}

// The sequence without each part that is not needed for the same problem.
fn smaller(scenario: &Scenario) -> Vec<Scenario> {
    let mut all = Vec::new();
    if scenario.rounds.len() > 1 { without(&mut all, scenario, |s| &mut s.rounds); }
    if scenario.other { let mut next = scenario.clone(); next.other = false; all.push(next); }
    if let Some(refuse) = &scenario.refuse {
        if refuse.lift.is_some() { let mut next = scenario.clone(); next.refuse.as_mut().unwrap().lift = None; all.push(next); }
        if refuse.next != Next::Takes { let mut next = scenario.clone(); next.refuse.as_mut().unwrap().next = Next::Takes; all.push(next); }
    }
    without(&mut all, scenario, |s| &mut s.later);
    without(&mut all, scenario, |s| &mut s.start);
    without(&mut all, scenario, |s| &mut s.output);
    without(&mut all, scenario, |s| &mut s.lua_start);
    without(&mut all, scenario, |s| &mut s.lua_output);
    without(&mut all, scenario, |s| &mut s.listen);
    without(&mut all, scenario, |s| &mut s.request);
    for round in 0..scenario.rounds.len() {
        without(&mut all, scenario, |s| &mut s.rounds[round].writes);
        without(&mut all, scenario, |s| &mut s.rounds[round].crashes);
        without(&mut all, scenario, |s| &mut s.rounds[round].press);
        if scenario.rounds[round].mode != Mode::Send { let mut next = scenario.clone(); next.rounds[round].mode = Mode::Send; all.push(next); }
    }
    without(&mut all, scenario, |s| &mut s.rows);
    if scenario.kind != Kind::Text { let mut next = scenario.clone(); next.kind = Kind::Text; all.push(next); }
    all
}

static KNOWN: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());

async fn sequences(lane: u64, roll: fn(u64) -> Scenario) {
    let number = |name: &str, or: u64| std::env::var(name).ok().and_then(|text| text.parse().ok()).unwrap_or(or);
    let (seconds, base) = (number("SEQUENCE_SECONDS", 60), number("SEQUENCE_SEED", 1));
    let since = Instant::now();
    let mut played = 0;
    while since.elapsed() < Duration::from_secs(seconds) {
        let seed = base * 1_000_000 + lane * 100_000 + played;
        played += 1;
        let scenario = roll(seed);
        let problems = seen(&scenario).await;
        let Some(first) = problems.first() else { continue };
        let mut kind = name(first);
        let kinds: BTreeSet<String> = problems.iter().map(|problem| name(problem)).collect();
        let mut show = false;
        {
            let mut known = KNOWN.lock().unwrap();
            for each in kinds {
                let count = known.entry(each.clone()).or_default();
                *count += 1;
                if *count <= 6 && !show { show = true; kind = each; }
            }
        }
        println!("SEQ ALL {seed}: {}", problems.iter().map(|text| text.chars().take(260).collect::<String>()).collect::<Vec<_>>().join(" ## "));
        if !show { continue; }
        let mut small = scenario;
        let mut shown = problems;
        let shrinking = Instant::now();
        'smaller: while shrinking.elapsed() < Duration::from_secs(120) {
            for next in smaller(&small) {
                if shrinking.elapsed() > Duration::from_secs(120) { break 'smaller; }
                let problems = seen(&next).await;
                if problems.iter().any(|problem| name(problem) == kind) { small = next; shown = problems; continue 'smaller; }
            }
            break;
        }
        println!("SEQ PROBLEM {kind}\n  seed {seed}\n  {small:?}\n  {}", shown.iter().map(|text| text.chars().take(700).collect::<String>()).collect::<Vec<_>>().join("\n  "));
    }
    println!("SEQ PLAYED lane {lane}: {played}");
    println!("SEQ ENDS {:#?}", ENDS.lock().unwrap());
    println!("SEQ KNOWN {:#?}", KNOWN.lock().unwrap());
}

// A send that hangs must not hold up the end of the test.
fn lane(lane: u64, roll: fn(u64) -> Scenario) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(sequences(lane, roll));
    runtime.shutdown_background();
}

// The same sequences without the one step that explains what they end with.
#[test]
fn explained() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let row = |user: bool, id: usize| (user, id);
        let round = |mode: Mode, answer: usize| Round { mode, answer, writes: Vec::new(), crashes: Vec::new(), press: Vec::new() };
        let base = Scenario { rows: vec![row(true, 1), row(false, 1), row(true, 1)], kind: Kind::Choices, start: Vec::new(), output: Vec::new(), lua_start: Vec::new(), lua_output: Vec::new(),
            listen: vec![Fx::Cut(1, 3), Fx::Reorder], request: Vec::new(), rounds: vec![round(Mode::Send, 7)], later: Vec::new(), other: false, refuse: None };
        for segment in 0..15 { for point in [Point::Before, Point::Admission, Point::Checkpoint] {
            let mut next = base.clone();
            next.rounds[0].writes = vec![(segment, point, Write::Remove(5, 2))];
            for problem in seen(&next).await { println!("SEQ PROBLEM explained own IDs, {segment} {point:?}: {problem}"); }
        } }
        for later in [Vec::new(), vec![Write::Append], vec![Write::Insert(0)], vec![Write::Remove(0, 2)]] {
            let mut next = base.clone();
            next.rows.truncate(2);
            next.kind = Kind::Stream;
            next.listen = vec![Fx::Add];
            next.rounds = vec![round(Mode::Reroll, 2)];
            next.refuse = Some(Refusal { lift: None, next: Next::Takes });
            next.later = later;
            let problems = seen(&next).await;
            println!("SEQ EXPLAINED {:?}: {problems:?}", next.later);
            next.listen.clear();
            let problems = seen(&next).await;
            println!("SEQ EXPLAINED {:?} without the listener: {problems:?}", next.later);
        }
        println!("SEQ EXPLAINED {:#?}", ENDS.lock().unwrap());
    });
    runtime.shutdown_background();
}

#[test]
fn sequences_a() { lane(1, Scenario::roll); }
#[test]
fn sequences_b() { lane(2, Scenario::roll); }
#[test]
fn sequences_c() { lane(3, Scenario::roll); }
#[test]
fn sequences_d() { lane(4, Scenario::roll); }
#[test]
fn refused_a() { lane(5, Scenario::refused); }
#[test]
fn refused_b() { lane(6, Scenario::refused); }
