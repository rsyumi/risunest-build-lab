// The records a parse reads: the selected character with its loaded conversation or the call's prepared history access,
// the prompt texts and settings, lorebooks, modules, assets and model metadata, the clock in the captured local time and
// the variables, with the edits a run makes of them.
use super::json::{js_string, json_object, json_string, Json};
use super::local_time::{self, time_clip};
use super::processor::{AssetEntries, AssetReader, CallArgs, Database, HistoryRead, LocalTime, Platform};
use super::{number_string, units, Units};
use risunest_ir::clock::{Clock, LocalDate};
use risunest_ir::chat::MessageRole;
use risunest_ir::num::units_to_number;
use risunest_ir::stage::{MessageEdit, StageError};
use risunest_ir::{Budget as StageBudget, Charge, Text, Value};
use risunest_records::edits::{window_at_index, window_slice, window_splice_index};
use risunest_records::history::History;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

mod run;
pub(super) use run::{render, ChatVar, Mode, Scope};

// A message row as JSON.stringify writes it. `role` is the stored role read as text, None for a nullish one; `data`
// is the stored value, which a trigger or Lua edit need not make a string, `Json::Null` for a nullish one.
pub(super) struct Row {
    role: Option<Units>,
    data: Json,
    // `time` read as a number.
    time: Option<f64>,
    fields: Vec<(Units, Json)>,
    writable: bool,
    _held: Option<Charge>,
}

// An asset list: its converted entries, or what reads them.
enum Assets {
    Loaded(Vec<Json>),
    Stored(Arc<dyn AssetReader>),
}
impl From<AssetEntries> for Assets {
    fn from(entries: AssetEntries) -> Self {
        match entries {
            AssetEntries::Loaded(values) => Self::Loaded(values.iter().map(json).collect()),
            AssetEntries::Stored(reader) => Self::Stored(reader),
        }
    }
}

// A lorebook: its converted entries, of which None is undefined, or what reads them.
enum Lore {
    Loaded(Vec<Option<Json>>),
    Stored(Arc<dyn AssetReader>),
}
impl From<AssetEntries> for Lore {
    fn from(entries: AssetEntries) -> Self {
        match entries {
            AssetEntries::Loaded(values) => Self::Loaded(values.iter().map(defined).collect()),
            AssetEntries::Stored(reader) => Self::Stored(reader),
        }
    }
}

struct Character {
    name: Units,
    nickname: Units,
    personality: Option<Units>,
    description: Option<Units>,
    scenario: Option<Units>,
    example_message: Option<Units>,
    first_message: Option<Units>,
    alternate_greetings: Vec<Units>,
    first_message_index: f64,
    // `chat.note` as `authornote` reads it; see `note_text`.
    note: Units,
    // chaId + (chat.id ?? ''), the pickHashRand word.
    hash_word: Units,
    rows: Vec<Arc<Row>>,
    window_start: Option<usize>,
    global_lore: Lore,
    local_lore: Lore,
    emotion_images: Option<Assets>,
    additional_assets: Option<Assets>,
    prebuilt_asset_command: bool,
    prebuilt_asset_exclude: Option<Vec<Option<Json>>>,
}

struct Module {
    // None is undefined.
    namespace: Option<Json>,
    assets: Option<Assets>,
}

struct Data {
    character: Option<Character>,
    persona_prompt: Units,
    main_prompt: Option<Units>,
    jailbreak: Option<Units>,
    global_note: Option<Units>,
    author_notes: Vec<Units>,
    model: Option<Units>,
    sub_model: Option<Units>,
    zero_toggles: Arc<HashSet<Units>>,
    jailbreak_toggle: bool,
    max_context: f64,
    trigger_id: Option<Units>,
    viewport: (u32, u32),
    modules: Vec<Module>,
    module_lorebooks: Vec<Lore>,
    model_info: Option<Value>,
    language: Option<Units>,
    platform: Platform,
    local_time: Option<LocalTime>,
}

// createCbsHistoryAccess over rows converted like the loaded ones, or over a `source` that needs none of them.
struct Access {
    source: Option<Arc<History>>,
    length: usize,
    absolute: bool,
    rows: HashMap<usize, Arc<Row>>,
    complete: Option<Vec<Arc<Row>>>,
    searches: HashMap<(Units, i64, i64), Vec<Arc<Row>>>,
    observer: Option<HistoryObserver>,
    _held: Option<Charge>,
}
impl Access {
    fn note(&self, read: HistoryRead) {
        if let Some(observe) = &self.observer { observe(read); }
    }
}

pub(super) type HistoryObserver = Arc<dyn Fn(HistoryRead) + Send + Sync>;

// The CallArgs of the current call.
#[derive(Default)]
struct Invocation {
    access: Option<Arc<Access>>,
    current_time: Option<f64>,
    trigger_id: Option<Units>,
    _held: Option<Charge>,
}

struct Note {
    text: Units,
    _held: Charge,
}

// A trigger's writes of its character copy and of the persona prompt, read in place of the captured values.
#[derive(Clone, Default)]
struct Written {
    // `desc`; the inner None is undefined.
    description: Option<Arc<(Option<Units>, Charge)>>,
    // `globalLore`, listed before the chat's lore.
    global_lore: Option<Arc<(Vec<Option<Json>>, Charge)>>,
    persona_prompt: Option<Arc<(Units, Charge)>>,
    // Lua's `setName` and `setCharacterFirstMessage` of the stored character, and `upsertLocalLoreBook` of the chat.
    name: Option<Arc<(Units, Charge)>>,
    first_message: Option<Arc<(Units, Charge)>>,
    local_lore: Option<Arc<(Vec<Option<Json>>, Charge)>>,
}

// The matcherArg fields a process() call sets.
#[derive(Clone, Default)]
pub(super) struct Flags {
    pub consistant_char: bool,
    pub run_var: bool,
    pub rm_var: bool,
    pub first_message: bool,
    pub role: Option<Units>,
    pub chat_role: Option<Units>,
    // `chara: name`.
    pub chara_name: Option<Units>,
}

// What a call wrote under one name with setChatVar. Its last value is in `variables`, where a missing one is undefined.
#[derive(Clone)]
struct Write {
    // The place of the first write among the names, which is where `scriptstate` lists a new one.
    order: usize,
    // The stored value before the call, and whether getChatVar could read it.
    previous: Option<Units>,
    unreadable: bool,
    _held: Arc<Charge>,
}

#[derive(Clone)]
pub(super) struct Host {
    data: Arc<Data>,
    pub(super) variables: HashMap<Units, Units>,
    // Keys whose stored value reads as empty text.
    pub(super) unreadable: HashSet<Units>,
    defaults: HashMap<Units, Units>,
    pub(super) globals: HashMap<Units, Units>,
    pub(super) user: Units,
    // The chat index of the call.
    pub(super) index: i64,
    pub(super) draws: usize,
    pub(super) declined: Vec<&'static str>,
    pub(super) flags: Flags,
    writes: HashMap<Units, Write>,
    clock: Arc<dyn Clock + Send + Sync>,
    call: Arc<Invocation>,
    history: Option<Arc<Access>>,
    pub(super) logical: Option<Arc<History>>,
    note: Option<Arc<Note>>,
    written: Written,
    pub(super) variable_observer: Option<Arc<dyn Fn(Option<&[u16]>) + Send + Sync>>,
    pub(super) history_observer: Option<HistoryObserver>,
    pub(super) message_locale: Option<(f64, Units, Units)>,
}
impl Host {
    fn has_character(&self) -> bool {
        self.data.character.is_some()
    }
    // The conversation whose messages are read when a parse names them.
    fn logical(&self) -> Option<&Arc<History>> {
        self.call.access.as_ref().and_then(|access| access.source.as_ref()).or(self.logical.as_ref())
    }
    // getChatVar(key): the stored value, else the first default naming the key. No selected character reads none.
    fn chat_var(&self, key: &[u16]) -> Option<&[u16]> {
        if !self.has_character() { return None; }
        if let Some(observe) = &self.variable_observer { observe(Some(key)); }
        // A stored value whose JS toString() throws reads as empty text.
        if self.unreadable.contains(key) { return Some(&[]); }
        self.variables.get(key).or_else(|| self.defaults.get(key)).map(Vec::as_slice)
    }
    // getGlobalChatVar(key): the stored value, else what the toggle definitions give a switch or a select.
    fn global_var(&self, key: &[u16]) -> Option<&[u16]> {
        const ZERO: &[u16] = &[0x30];
        self.globals.get(key).map(Vec::as_slice).or_else(|| self.data.zero_toggles.contains(key).then_some(ZERO))
    }
}

impl Clock for Host {
    fn now_ms(&self) -> f64 { self.clock.now_ms() }
}

impl LocalDate for Host {
    fn offset(&self, instant: f64) -> Option<f64> {
        self.data.local_time.as_ref().and_then(|local| local_time::nearest_offset(&local.zone, instant))
    }
    fn instant(&self, local: f64) -> Option<f64> {
        local_time::local_to_utc(&self.data.local_time.as_ref()?.zone, local).ok().map(time_clip)
    }
}

// Own properties in stored order; JSON.stringify leaves out undefined members and writes undefined elements as null.
fn json(value: &Value) -> Json {
    match value {
        Value::Undefined | Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Number(n) => Json::Num(*n),
        Value::Text(t) => Json::Str(t.units().collect()),
        Value::Array(values) => Json::Arr(values.as_slice().iter().map(json).collect()),
        Value::Object(fields) => Json::Obj(json_fields(fields.as_slice())),
    }
}
fn json_fields(fields: &[(Text, Value)]) -> Vec<(Units, Json)> {
    let mut output = Vec::with_capacity(fields.len());
    output.extend(fields.iter().filter(|(_, v)| !matches!(v, Value::Undefined)).map(|(k, v)| (k.units().collect(), json(v))));
    output
}
// `json`, with undefined kept apart from null.
fn defined(value: &Value) -> Option<Json> {
    (!matches!(value, Value::Undefined)).then(|| json(value))
}
// A stored message: a row that is not an object reads as one without fields.
pub(super) fn row(value: &Value) -> Arc<Row> {
    row_from_fields(json_fields(value.stored_fields()), value.object().is_some(), None)
}
fn row_from_fields(mut fields: Vec<(Units, Json)>, writable: bool, held: Option<Charge>) -> Arc<Row> {
    // The store marks a message it read in part with such a name.
    fields.retain(|(name, _)| name.first() != Some(&0));
    let get = |name: &str| {
        let name = units(name);
        fields.iter().find(|(k, _)| *k == name).map(|(_, v)| v)
    };
    let role = stored_text(get("role"));
    let data = get("data").cloned().unwrap_or(Json::Null);
    let time = stored_number(get("time"));
    Arc::new(Row { role, data, time, fields, writable, _held: held })
}

// The stored-value readers over `Json`, as `risunest_ir::Value` has them; None is undefined. A text read gives a
// number or boolean in its string form, an array or object as empty text, and None for a nullish value.
fn stored_text(value: Option<&Json>) -> Option<Units> {
    match value? {
        Json::Null => None,
        Json::Str(text) => Some(text.clone()),
        Json::Arr(_) | Json::Obj(_) => Some(Vec::new()),
        Json::Bool(value) => Some(units(if *value { "true" } else { "false" })),
        Json::Num(value) => Some(number_string(*value)),
    }
}
// A number read: text through ToNumber, a boolean as 1 or 0, and None for a nullish value, an array or an object.
fn stored_number(value: Option<&Json>) -> Option<f64> {
    match value? {
        Json::Num(n) => Some(*n),
        Json::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Json::Str(text) => Some(units_to_number(text)),
        _ => None,
    }
}

// parseKeyValue: each line's text before the first '=' and up to the next one, kept when both are non-empty.
fn parse_key_value(text: &[u16]) -> Vec<(Units, Units)> {
    text.split(|&c| c == 10)
        .filter_map(|line| {
            let mut parts = line.split(|&c| c == 61);
            let (key, value) = (parts.next()?, parts.next()?);
            (!key.is_empty() && !value.is_empty()).then(|| (key.to_vec(), value.to_vec()))
        })
        .collect()
}

// Chat variables are the stored values and the defaults getChatVar falls back to, and global reads take the chat's own
// value unless it is empty or 'null'.
pub(super) fn host(database: Database, user: Units, consistant_char: bool, declined: Vec<&'static str>, clock: Arc<dyn Clock + Send + Sync>) -> Host {
    let Database {
        character, persona_prompt, main_prompt, jailbreak, global_note, author_notes, template_default_variables,
        mut global_variables, zero_toggles, model, sub_model, jailbreak_toggle, max_context, trigger_id, viewport, modules,
        module_lorebooks, model_info, language, platform, local_time,
    } = database;
    let mut variables = HashMap::new();
    let mut unreadable = HashSet::new();
    let mut defaults = HashMap::new();
    let mut logical = None;
    let character = match character {
        None => None,
        Some(c) => {
            for (key, value) in c.chat.local_variables {
                if !value.is_empty() && value != units("null") {
                    global_variables.insert(key, value);
                }
            }
            for (key, value) in parse_key_value(&c.default_variables).into_iter().chain(parse_key_value(&template_default_variables)) {
                defaults.entry(key).or_insert(value);
            }
            variables = c.chat.variables;
            logical = c.chat.history_source.map(|source| Arc::new(History::new(source)));
            unreadable = c.chat.unreadable_variables;
            let mut hash_word = c.id;
            hash_word.extend(c.chat.id.unwrap_or_default());
            Some(Character {
                name: c.name,
                nickname: c.nickname,
                personality: c.personality,
                description: c.description,
                scenario: c.scenario,
                example_message: c.example_message,
                first_message: c.first_message,
                alternate_greetings: c.alternate_greetings,
                first_message_index: c.chat.first_message_index,
                note: note_text(c.chat.note.as_ref()),
                hash_word,
                rows: if logical.is_some() { Vec::new() } else { c.chat.messages.iter().map(row).collect() },
                window_start: c.chat.window_start,
                global_lore: c.global_lore.into(),
                local_lore: c.chat.local_lore.into(),
                emotion_images: c.emotion_images.map(Assets::from),
                additional_assets: c.additional_assets.map(Assets::from),
                prebuilt_asset_command: c.prebuilt_asset_command,
                prebuilt_asset_exclude: c.prebuilt_asset_exclude.map(|values| values.iter().map(defined).collect()),
            })
        }
    };
    let modules = modules
        .into_iter()
        .map(|m| Module { namespace: defined(&m.namespace), assets: m.assets.map(Assets::from) })
        .collect();
    let data = Data {
        character, persona_prompt, main_prompt, jailbreak, global_note, author_notes, model, sub_model, zero_toggles, jailbreak_toggle,
        max_context, trigger_id, viewport, modules, module_lorebooks: module_lorebooks.into_iter().map(Lore::from).collect(),
        model_info, language, platform, local_time,
    };
    Host {
        data: Arc::new(data),
        variables,
        unreadable,
        defaults,
        globals: global_variables,
        user,
        index: 0,
        draws: 0,
        declined,
        flags: Flags { consistant_char, ..Flags::default() },
        writes: HashMap::new(),
        clock,
        call: Arc::default(),
        history: None,
        logical,
        note: None,
        written: Written::default(),
        variable_observer: None,
        history_observer: None,
        message_locale: None,
    }
}

// The arg fields of the following calls.
pub(super) fn set_call(host: &mut Host, call: CallArgs) {
    let CallArgs { history_access, current_time, trigger_id } = call;
    let access = history_access.map(|h| {
        let rows = |values: &[Value]| -> Vec<Arc<Row>> { values.iter().map(row).collect() };
        let searches = h.searches.iter().map(|s| ((s.role.clone(), s.before, s.count), rows(&s.rows))).collect();
        let prepared = h.rows.iter().map(|(i, v)| (*i, row(v))).collect();
        Arc::new(Access { source: h.source.map(|source| Arc::new(History::new(source))), length: h.length, absolute: true, rows: prepared,
            complete: h.complete.map(|rows| rows.0), searches, observer: host.history_observer.clone(), _held: None })
    });
    if access.is_some() { host.history = None; }
    let access = access.or_else(|| host.history.clone());
    host.call = Arc::new(Invocation { access, current_time, trigger_id, _held: None });
}

fn unsupported(name: &'static str) -> StageError { StageError::Unsupported(name.into()) }
// A stage error as an evaluation reason, which the processor reads back as the same error.
fn reason(error: StageError) -> String {
    match error {
        StageError::Cancelled => "cancelled".into(),
        StageError::Limit(name) => format!("limit:{name}"),
        StageError::Invalid(name) => format!("invalid:{name}"),
        StageError::Unsupported(name) => name.into_owned(),
        other => format!("invalid:{other:?}"),
    }
}

fn units_bytes(value: &[u16], budget: &StageBudget) -> Result<usize, StageError> {
    unit_count_bytes(value.len(), budget)
}
fn unit_count_bytes(len: usize, budget: &StageBudget) -> Result<usize, StageError> {
    budget.work(len.saturating_add(1))?;
    Ok(len.saturating_mul(size_of::<u16>()))
}
fn json_bytes(value: &Json, budget: &StageBudget) -> Result<usize, StageError> {
    budget.work(1)?;
    Ok(match value {
        Json::Str(value) => units_bytes(value, budget)?,
        Json::Arr(values) => {
            let mut bytes = values.len().saturating_mul(size_of::<Json>());
            for value in values { bytes = bytes.saturating_add(json_bytes(value, budget)?); }
            bytes
        }
        Json::Obj(fields) => {
            let mut bytes = fields.len().saturating_mul(size_of::<(Units, Json)>());
            for (key, value) in fields {
                bytes = bytes.saturating_add(units_bytes(key, budget)?).saturating_add(json_bytes(value, budget)?);
            }
            bytes
        }
        _ => 0,
    })
}

// The UTF-16 JSON copies of a borrowed stage value, sized before conversion.
fn value_json_bytes(value: &Value, budget: &StageBudget) -> Result<usize, StageError> {
    budget.work(1)?;
    Ok(match value {
        Value::Text(text) => unit_count_bytes(text.len_units(), budget)?,
        Value::Array(values) => {
            let values = values.as_slice();
            let mut bytes = values.len().saturating_mul(size_of::<Json>());
            for value in values { bytes = bytes.saturating_add(value_json_bytes(value, budget)?); }
            bytes
        }
        Value::Object(fields) => value_fields_bytes(fields.as_slice(), budget)?,
        _ => 0,
    })
}
fn value_fields_bytes(fields: &[(Text, Value)], budget: &StageBudget) -> Result<usize, StageError> {
    budget.work(fields.len())?;
    let mut bytes = fields.len().saturating_mul(size_of::<(Units, Json)>());
    for (key, value) in fields {
        if matches!(value, Value::Undefined) { continue; }
        bytes = bytes.saturating_add(unit_count_bytes(key.len_units(), budget)?).saturating_add(value_json_bytes(value, budget)?);
    }
    Ok(bytes)
}

fn role_bytes(role: Option<&Units>, budget: &StageBudget) -> Result<usize, StageError> {
    role.map_or(Ok(0), |role| units_bytes(role, budget))
}

// An assignment keeps an existing property's position and appends a missing one.
fn reserve_row_edit(
    fields: &[(Units, Json)], key: &[u16], mut bytes: usize, budget: &StageBudget,
) -> Result<(usize, Charge), StageError> {
    let mut index = fields.len();
    for (i, (name, stored)) in fields.iter().enumerate() {
        bytes = bytes.saturating_add(units_bytes(name, budget)?);
        if name.as_slice() == key {
            index = i;
        } else {
            bytes = bytes.saturating_add(json_bytes(stored, budget)?);
        }
    }
    if index == fields.len() { bytes = bytes.saturating_add(units_bytes(key, budget)?); }
    let count = fields.len().saturating_add(usize::from(index == fields.len()));
    Ok((index, budget.reserve_owned(bytes.saturating_add(count.saturating_mul(size_of::<(Units, Json)>())))?))
}
fn edit_fields(fields: &[(Units, Json)], index: usize, key: &[u16], value: &Json) -> Result<Vec<(Units, Json)>, StageError> {
    let missing = index == fields.len();
    let mut updated = Vec::new();
    updated.try_reserve_exact(fields.len().saturating_add(usize::from(missing)))
        .map_err(|_| StageError::Limit("allocation".into()))?;
    updated.extend(fields.iter().enumerate().map(|(i, (name, stored))| {
        (name.clone(), if i == index { value.clone() } else { stored.clone() })
    }));
    if missing { updated.push((key.to_vec(), value.clone())); }
    Ok(updated)
}

fn edited_row(row: &Row, data: &Value, budget: &StageBudget) -> Result<Arc<Row>, StageError> {
    let key = &[100, 97, 116, 97];
    // `message.data = undefined` reads as a nullish data value.
    let data_bytes = value_json_bytes(data, budget)?.saturating_mul(2);
    let bytes = size_of::<Row>().saturating_add(2 * size_of::<usize>()).saturating_add(data_bytes)
        .saturating_add(role_bytes(row.role.as_ref(), budget)?);
    let (index, held) = reserve_row_edit(&row.fields, key, bytes, budget)?;
    let data = json(data);
    let fields = edit_fields(&row.fields, index, key, &data)?;
    Ok(Arc::new(Row { role: row.role.clone(), data, time: row.time, fields,
        writable: true, _held: Some(held) }))
}

fn appended_row(role: MessageRole, data: &Value, chat_id: &Text, budget: &StageBudget) -> Result<Arc<Row>, StageError> {
    let role = if role == MessageRole::User { "user" } else { "char" };
    let units = role.len().saturating_mul(2).saturating_add(chat_id.len_units()).saturating_add(4 + 4 + 6 + 1);
    budget.work(units)?;
    // The row and its `data` field each hold a copy.
    let data_bytes = value_json_bytes(data, budget)?.saturating_mul(2);
    let held = budget.reserve_owned(size_of::<Row>().saturating_add(2 * size_of::<usize>())
        .saturating_add(3 * size_of::<(Units, Json)>()).saturating_add(units.saturating_mul(size_of::<u16>()))
        .saturating_add(data_bytes))?;
    let (role, chat_id, data) = (super::units(role), chat_id.units().collect(), json(data));
    let fields = vec![(super::units("role"), Json::Str(role.clone())), (super::units("data"), data.clone()),
        (super::units("chatId"), Json::Str(chat_id))];
    Ok(Arc::new(Row { role: Some(role), data, time: None, fields, writable: true, _held: Some(held) }))
}

fn id_row(row: &Row, chat_id: &Text, budget: &StageBudget) -> Result<Arc<Row>, StageError> {
    let key = &[99, 104, 97, 116, 73, 100];
    let bytes = size_of::<Row>().saturating_add(2 * size_of::<usize>()).saturating_add(json_bytes(&row.data, budget)?)
        .saturating_add(role_bytes(row.role.as_ref(), budget)?).saturating_add(unit_count_bytes(chat_id.len_units(), budget)?);
    let (index, held) = reserve_row_edit(&row.fields, key, bytes, budget)?;
    let fields = edit_fields(&row.fields, index, key, &Json::Str(chat_id.units().collect()))?;
    Ok(Arc::new(Row { role: row.role.clone(), data: row.data.clone(), time: row.time,
        fields, writable: true, _held: Some(held) }))
}

fn role_row(row: &Row, role: MessageRole, budget: &StageBudget) -> Result<Arc<Row>, StageError> {
    let key = &[114, 111, 108, 101];
    let role = super::units(if role == MessageRole::User { "user" } else { "char" });
    let bytes = size_of::<Row>().saturating_add(2 * size_of::<usize>()).saturating_add(json_bytes(&row.data, budget)?)
        .saturating_add(units_bytes(&role, budget)?.saturating_mul(2));
    let (index, held) = reserve_row_edit(&row.fields, key, bytes, budget)?;
    let fields = edit_fields(&row.fields, index, key, &Json::Str(role.clone()))?;
    Ok(Arc::new(Row { role: Some(role), data: row.data.clone(), time: row.time, fields,
        writable: true, _held: Some(held) }))
}

// A message of an assigned array as `row` reads a loaded one, charged.
fn assigned_row(value: &Value, budget: &StageBudget) -> Result<Arc<Row>, StageError> {
    let fields = value.stored_fields();
    let data = value.get(b"data", budget)?.unwrap_or(&Value::Null);
    let role = value.get(b"role", budget)?;
    let role_len = match role {
        Some(Value::Text(text)) => text.len_units(),
        _ => note_text(role).len(),
    };
    let bytes = size_of::<Row>().saturating_add(2 * size_of::<usize>())
        .saturating_add(value_fields_bytes(fields, budget)?).saturating_add(value_json_bytes(data, budget)?)
        .saturating_add(unit_count_bytes(role_len, budget)?);
    let held = budget.reserve_owned(bytes)?;
    Ok(row_from_fields(json_fields(fields), value.object().is_some(), Some(held)))
}

// The edited view owns its complete row list with no prepared overrides or search results. When no snapshot shares
// it, a field edit can replace one row without copying the list again. `history` keeps the view across set_call.
fn set_edited_row(host: &mut Host, index: f64, update: impl FnOnce(&Row) -> Result<Arc<Row>, StageError>)
    -> Result<bool, StageError> {
    let Some(call) = Arc::get_mut(&mut host.call) else { return Ok(false) };
    let Some(access) = call.access.as_mut().filter(|access|
        host.history.as_ref().is_some_and(|history| Arc::ptr_eq(access, history))) else { return Ok(false) };
    host.history = None;
    let result = (|| {
        let Some(view) = Arc::get_mut(access) else { return Ok(false) };
        let start = if view.absolute { 0 } else { host.data.character.as_ref().and_then(|c| c.window_start).unwrap_or_default() };
        let rows = view.complete.as_mut().expect("complete edited history");
        if let Some(at) = window_at_index(index, start, rows.len()).filter(|&at| rows[at].writable) {
            rows[at] = update(&rows[at])?;
        }
        Ok(true)
    })();
    host.history = Some(access.clone());
    result
}

// Message rows are shared until one changes. The first edit copies the pointer array and drops captured searches.
// An assigned value that is not an array leaves an empty history.
pub(super) fn apply_message(host: &mut Host, edit: &MessageEdit, budget: &StageBudget) -> Result<(), StageError> {
    budget.check()?;
    if let Some(history) = &mut host.logical {
        if let Some(unique) = Arc::get_mut(history) { return unique.apply(edit, budget); }
        let mut fork = history.fork(budget)?;
        fork.apply(edit, budget)?;
        *history = Arc::new(fork);
        return Ok(());
    }
    if let MessageEdit::SetData { index, data } = edit {
        if set_edited_row(host, *index, |row| edited_row(row, data, budget))? { return Ok(()); }
    } else if let MessageEdit::SetId { index, chat_id } = edit {
        if set_edited_row(host, *index, |row| id_row(row, chat_id, budget))? { return Ok(()); }
    }
    let character = host.data.character.as_ref().ok_or_else(|| unsupported("character"))?;
    let access = host.call.access.as_deref();
    let source = match access {
        Some(access) => {
            let complete = access.complete.as_deref().ok_or_else(|| unsupported("history-unprepared"))?;
            if complete.len() != access.length { return Err(unsupported("history-unprepared")); }
            complete
        }
        None => &character.rows,
    };
    let length = source.len();
    let window_start = if access.is_some_and(|access| access.absolute) { 0 } else { character.window_start.unwrap_or(0) };
    let get = |i| access.and_then(|access| access.rows.get(&i)).unwrap_or(&source[i]);
    // The rows `start..end` keep, with `replacement` in place of one, `removed` left out and `inserted` before the row at
    // its index (after the last at `end`); or the `assigned` array instead.
    let (start, end, replacement, removed, mut inserted, assigned) = match edit {
        MessageEdit::SetData { index, data } => {
            let Some(index) = window_at_index(*index, window_start, length).filter(|&index| get(index).writable) else { return Ok(()) };
            (0, length, Some((index, edited_row(get(index), data, budget)?)), None, None, None)
        }
        MessageEdit::SetId { index, chat_id } => {
            let Some(index) = window_at_index(*index, window_start, length).filter(|&index| get(index).writable) else { return Ok(()) };
            (0, length, Some((index, id_row(get(index), chat_id, budget)?)), None, None, None)
        }
        MessageEdit::SetRole { index, role } => {
            let Some(index) = window_at_index(*index, window_start, length).filter(|&index| get(index).writable) else { return Ok(()) };
            (0, length, Some((index, role_row(get(index), *role, budget)?)), None, None, None)
        }
        MessageEdit::Cut { start, end } => {
            let keep = window_slice(*start, *end, window_start, length);
            (keep.start, keep.end, None, None, None, None)
        }
        // `splice(index, 1)` and `splice(index, 0, message)`.
        MessageEdit::Remove { index } => {
            let Some(at) = window_splice_index(*index, window_start, length).filter(|&at| at < length) else { return Ok(()) };
            (0, length, None, Some(at), None, None)
        }
        MessageEdit::Append { role, data, chat_id } =>
            (0, length, None, None, Some((length, appended_row(*role, data, chat_id, budget)?)), None),
        MessageEdit::Insert { index, role, data, chat_id } => {
            let Some(at) = window_splice_index(*index, window_start, length) else { return Ok(()) };
            (0, length, None, None, Some((at, appended_row(*role, data, chat_id, budget)?)), None)
        }
        MessageEdit::Replace { messages } => (0, 0, None, None, None, Some(match messages {
            Value::Array(values) => values.as_slice(),
            _ => &[],
        })),
        _ => return Err(unsupported("message-effect")),
    };
    let count = assigned.map_or(end - start + usize::from(inserted.is_some()) - usize::from(removed.is_some()), <[Value]>::len);
    budget.work(count)?;
    let held = budget.reserve_owned(size_of::<Access>().saturating_add(2 * size_of::<usize>())
        .saturating_add(count.saturating_mul(size_of::<Arc<Row>>())))?;
    let id_bytes = host.call.trigger_id.as_deref().map(|id| units_bytes(id, budget)).transpose()?.unwrap_or(0);
    let call_held = budget.reserve_owned(size_of::<Invocation>().saturating_add(2 * size_of::<usize>()).saturating_add(id_bytes))?;
    let mut complete = Vec::new();
    complete.try_reserve_exact(count).map_err(|_| StageError::Limit("allocation".into()))?;
    for value in assigned.unwrap_or(&[]) {
        complete.push(assigned_row(value, budget)?);
    }
    for i in start..end {
        if inserted.as_ref().is_some_and(|(at, _)| *at == i) { complete.push(inserted.take().expect("inserted").1); }
        if removed != Some(i) { complete.push(get(i).clone()); }
    }
    if let Some((index, row)) = replacement { complete[index] = row; }
    if let Some((_, row)) = inserted { complete.push(row); }
    let access = Arc::new(Access { source: None, length: count, absolute: access.is_some_and(|access| access.absolute),
        rows: HashMap::new(), complete: Some(complete), searches: HashMap::new(), observer: host.history_observer.clone(), _held: Some(held) });
    let call = Arc::new(Invocation { access: Some(access.clone()), current_time: host.call.current_time,
        trigger_id: host.call.trigger_id.clone(), _held: Some(call_held) });
    host.history = Some(access);
    host.call = call;
    Ok(())
}

/// A written note is the chat's own, whatever preset the chat read before.
pub(super) fn apply_note(host: &mut Host, value: &Value, budget: &StageBudget) -> Result<(), StageError> {
    if host.data.character.is_none() { return Err(unsupported("character")); }
    let reserve = |len: usize| budget.reserve_owned(size_of::<Note>().saturating_add(2 * size_of::<usize>())
        .saturating_add(len.saturating_mul(size_of::<u16>())));
    let (text, held) = match value {
        Value::Text(text) => {
            budget.work(text.len_units())?;
            let held = reserve(text.len_units())?;
            (text.units().collect(), held)
        }
        _ => {
            budget.work(1)?;
            let text = note_text(Some(value));
            let held = reserve(text.len())?;
            (text, held)
        }
    };
    host.note = Some(Arc::new(Note { text, _held: held }));
    Ok(())
}

// A trigger's write of `desc` (`description`) or `globalLore` of its character copy, which `{{description}}` and
// `{{lorebook}}` read from then on.
pub(super) fn apply_character_value(host: &mut Host, description: bool, value: &Value, budget: &StageBudget) -> Result<(), StageError> {
    if host.data.character.is_none() { return Err(unsupported("character")); }
    let overhead = size_of::<Charge>().saturating_add(2 * size_of::<usize>());
    if description {
        let text = written_text(value);
        budget.work(1)?;
        let len = text.as_ref().map_or(0, Vec::len);
        let held = budget.reserve_owned(overhead.saturating_add(size_of::<Option<Units>>()).saturating_add(unit_count_bytes(len, budget)?))?;
        host.written.description = Some(Arc::new((text, held)));
        return Ok(());
    }
    let entries = value.stored_list();
    let mut bytes = overhead.saturating_add(entries.len().saturating_mul(size_of::<Option<Json>>()));
    for entry in entries { bytes = bytes.saturating_add(value_json_bytes(entry, budget)?); }
    let held = budget.reserve_owned(bytes)?;
    host.written.global_lore = Some(Arc::new((entries.iter().map(defined).collect(), held)));
    Ok(())
}

// `v2SetPersonaDesc` where `getPersonaPrompt()` reads the prompt it stores.
pub(super) fn apply_persona_prompt(host: &mut Host, value: &Value, budget: &StageBudget) -> Result<(), StageError> {
    let text = written_text(value).unwrap_or_default();
    budget.work(1)?;
    let held = budget.reserve_owned(size_of::<Charge>().saturating_add(2 * size_of::<usize>())
        .saturating_add(unit_count_bytes(text.len(), budget)?))?;
    host.written.persona_prompt = Some(Arc::new((text, held)));
    Ok(())
}

// A Lua write of the stored character's `name` or `firstMessage`, which `{{char}}` and the greeting read from then on.
pub(super) fn apply_character_text(host: &mut Host, name: bool, value: &[u16], budget: &StageBudget) -> Result<(), StageError> {
    if host.data.character.is_none() { return Err(unsupported("character")); }
    budget.work(1)?;
    let held = budget.reserve_owned(size_of::<Charge>().saturating_add(2 * size_of::<usize>())
        .saturating_add(unit_count_bytes(value.len(), budget)?))?;
    let written = Some(Arc::new((value.to_vec(), held)));
    if name { host.written.name = written; } else { host.written.first_message = written; }
    Ok(())
}

// `upsertLocalLoreBook`'s `localLore` of the chat, which `{{lorebook}}` lists after the character's lore.
pub(super) fn apply_local_lore(host: &mut Host, value: &Value, budget: &StageBudget) -> Result<(), StageError> {
    if host.data.character.is_none() { return Err(unsupported("character")); }
    let entries = value.stored_list();
    let mut bytes = size_of::<Charge>().saturating_add(2 * size_of::<usize>()).saturating_add(entries.len().saturating_mul(size_of::<Option<Json>>()));
    for entry in entries { bytes = bytes.saturating_add(value_json_bytes(entry, budget)?); }
    let held = budget.reserve_owned(bytes)?;
    host.written.local_lore = Some(Arc::new((entries.iter().map(defined).collect(), held)));
    Ok(())
}

// A written value as text: a primitive in its string form, an array or object as empty text, None for a nullish one.
fn written_text(value: &Value) -> Option<Units> {
    match value {
        Value::Undefined | Value::Null => None,
        Value::Array(_) | Value::Object(_) => Some(Vec::new()),
        other => Some(note_text(Some(other))),
    }
}

// A note as `authornote` reads it: the stored note read as text, and a nullish one as an empty note.
fn note_text(value: Option<&Value>) -> Units {
    match value {
        Some(Value::Text(text)) => text.units().collect(),
        Some(Value::Bool(value)) => units(if *value { "true" } else { "false" }),
        Some(Value::Number(value)) => number_string(*value),
        _ => Vec::new(),
    }
}

// Stores a value as setChatVar does, None for undefined, and keeps what the call replaced.
fn write(host: &mut Host, key: Units, value: Option<Units>, budget: &StageBudget) -> Result<(), StageError> {
    let units = key.len().saturating_add(value.as_ref().map_or(0, Vec::len));
    let held = Arc::new(budget.reserve_owned(units.saturating_mul(size_of::<u16>()))?);
    let previous = match value {
        Some(value) => host.variables.insert(key.clone(), value),
        None => host.variables.remove(&key),
    };
    let unreadable = host.unreadable.remove(&key);
    let order = host.writes.len();
    host.writes.entry(key).and_modify(|write| write._held = held.clone())
        .or_insert(Write { order, previous, unreadable, _held: held });
    Ok(())
}
// The names the current call wrote with their last values, in the order of their first writes.
pub(super) fn writes(host: &Host) -> Vec<(&Units, Option<&Units>)> {
    let mut writes: Vec<_> = host.writes.iter().collect();
    writes.sort_by_key(|(_, write)| write.order);
    writes.into_iter().map(|(key, _)| (key, host.variables.get(key))).collect()
}
// Ends a call: a kept call leaves its writes in the variables, a declined one restores the values they replaced.
pub(super) fn finish(host: &mut Host, keep: bool) {
    let writes = std::mem::take(&mut host.writes);
    if keep { return; }
    for (key, write) in writes {
        if write.unreadable { host.unreadable.insert(key.clone()); }
        match write.previous {
            Some(value) => host.variables.insert(key, value),
            None => host.variables.remove(&key),
        };
    }
}

// chat.fmIndex === -1 ? firstMessage : alternateGreetings[fmIndex]; None is undefined. `written` is a Lua write of
// `firstMessage`.
fn greeting<'a>(c: &'a Character, written: Option<&'a Units>) -> Option<&'a Units> {
    let index = c.first_message_index;
    if index == -1.0 { return written.or(c.first_message.as_ref()); }
    if index >= 0.0 && index.fract() == 0.0 { return c.alternate_greetings.get(index as usize); }
    None
}

// historyRow(chat, index): the access row, else the loaded one. An access row that was not prepared declines as
// `history-unprepared`.
fn history_row<'a>(access: Option<&'a Access>, character: Option<&'a Character>, index: f64) -> Result<Option<&'a Row>, String> {
    let integral = index.fract() == 0.0 && index >= 0.0;
    if let Some(access) = access {
        if !integral {
            return Ok(None);
        }
        let i = index as usize;
        access.note(HistoryRead::Rows(i..i.saturating_add(1)));
        if index >= access.length as f64 {
            return Ok(None);
        }
        return match access.rows.get(&i).or_else(|| access.complete.as_ref().and_then(|c| c.get(i))) {
            Some(row) => Ok(Some(row)),
            None => Err("history-unprepared".into()),
        };
    }
    let Some(character) = character else { return Ok(None) };
    let rows = &character.rows;
    // A property key of -0 is "0", and any other index outside the array reads undefined.
    Ok(if integral && index < rows.len() as f64 { Some(&rows[index as usize]) } else { None })
}
fn window_start(character: Option<&Character>) -> usize {
    character.and_then(|c| c.window_start).unwrap_or(0)
}

// f[i] of an asset entry; Err is the TypeError of indexing null.
fn element(entry: &Json, i: usize) -> Result<Option<Json>, ()> {
    Ok(match entry {
        Json::Null => return Err(()),
        Json::Arr(values) => values.get(i).cloned(),
        Json::Str(text) => text.get(i).map(|&unit| Json::Str(vec![unit])),
        Json::Obj(fields) => {
            let key = units(&i.to_string());
            fields.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone())
        }
        Json::Num(_) | Json::Bool(_) => None,
    })
}
// SameValueZero over JSON values; distinct arrays and objects never match.
fn same_value_zero(a: &Option<Json>, b: &Option<Json>) -> bool {
    match (a, b) {
        (None, None) | (Some(Json::Null), Some(Json::Null)) => true,
        (Some(Json::Bool(x)), Some(Json::Bool(y))) => x == y,
        (Some(Json::Num(x)), Some(Json::Num(y))) => x == y || (x.is_nan() && y.is_nan()),
        (Some(Json::Str(x)), Some(Json::Str(y))) => x == y,
        _ => false,
    }
}
// `module.namespace === args[0]`.
fn namespace_is(module: &Module, arg: Option<&Units>) -> bool {
    match (&module.namespace, arg) {
        (None, None) => true,
        (Some(Json::Str(namespace)), Some(arg)) => namespace == arg,
        _ => false,
    }
}
fn member<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    let Value::Object(fields) = value else { return None };
    fields.as_slice().iter().find(|(k, _)| k.equals_ascii(key.as_bytes())).map(|(_, v)| v)
        .filter(|v| !matches!(v, Value::Undefined))
}

// None keeps the tag.
fn model_metadata(info: Option<&Value>, key: &str) -> Result<Option<Units>, String> {
    let (keys, stringify): (&[&str], bool) = match key {
        "modelshortname" => (&["shortName", "name", "id"], false),
        "modelname" => (&["name", "id"], false),
        "modelinternalid" => (&["internalID", "id"], false),
        "modelformat" => (&["format"], true),
        "modelprovider" => (&["provider"], true),
        "modeltokenizer" => (&["tokenizer"], true),
        _ => return Ok(None),
    };
    let info = info.ok_or("model-info")?;
    let value = keys.iter().find_map(|k| member(info, k).filter(|v| !matches!(v, Value::Null)));
    Ok(match value {
        Some(Value::Bool(false)) if !stringify => None,
        Some(Value::Number(n)) if !stringify && (*n == 0.0 || n.is_nan()) => None,
        value => value.map(|value| stored_text(Some(&json(value))).unwrap_or_default()),
    })
}

#[cfg(test)]
mod tests {
    use super::super::json::{json_parse, Json};
    use super::super::{units, Units};
    use super::{stored_number, stored_text};

    // The stored-value reader table the `risunest-ir` readers run as well.
    const STORED_CASES: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures/rust-core/stored-values/cases.json"));

    fn member<'a>(value: &'a Json, key: &str) -> &'a Json {
        let Json::Obj(fields) = value else { panic!("{key} of a value that is not an object") };
        fields.iter().find(|(name, _)| *name == units(key)).map(|(_, value)| value).unwrap_or_else(|| panic!("no {key}"))
    }
    fn table_text(value: &Json) -> Option<&Units> {
        match value {
            Json::Null => None,
            Json::Str(text) => Some(text),
            _ => panic!("a table text is a string or null"),
        }
    }

    // `Json` has no undefined, so an absent input reads through `None`. This crate reads no stored list or object
    // through `Json`, so the table's list and object counts have no reader here.
    #[test]
    fn stored_value_readers_follow_the_shared_case_table() {
        let table = json_parse(&units(STORED_CASES)).unwrap();
        let Json::Arr(rows) = member(&table, "cases") else { panic!("cases is a list") };
        assert_eq!(rows.len(), 24);
        for row in rows {
            let input = table_text(member(row, "input"));
            let value = input.map(|json| json_parse(json).unwrap());
            let label = input.map_or("undefined".to_owned(), |json| String::from_utf16_lossy(json));
            assert_eq!(stored_text(value.as_ref()).as_ref(), table_text(member(row, "text")), "stored_text of {label}");
            let expected = match member(row, "number") {
                Json::Null => None,
                Json::Num(number) => Some(*number),
                Json::Str(name) if *name == units("NaN") => Some(f64::NAN),
                Json::Str(name) if *name == units("Infinity") => Some(f64::INFINITY),
                Json::Str(name) if *name == units("-Infinity") => Some(f64::NEG_INFINITY),
                _ => panic!("a table number is a number, a name or null"),
            };
            let number = stored_number(value.as_ref());
            let same = match (number, expected) { (Some(found), Some(expected)) if expected.is_nan() => found.is_nan(), (found, expected) => found == expected };
            assert!(same, "stored_number of {label}: {number:?}, expected {expected:?}");
        }
    }
}
