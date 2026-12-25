// The host registrations of src/ts/cbs.ts over a captured database: the selected character with its loaded
// conversation or the call's prepared history access, the prompt texts and settings, lorebooks, modules, assets
// and model metadata, the clock in the captured local time, chat variable writes and hash picks. Without a
// database the matcher declines every entry here, so a caller that captured only variable reads falls back as before.
use super::families::{self, Call, ChatVar, Out};
use super::local_time::{self, time_clip};
use super::parser;
use super::processor::{AssetEntries, AssetReader, CallArgs, Database, HistoryRead, LocalTime, Platform};
use super::{array_ops, json_string, number_string, pick_hash_rand, scalar, split, to_string, units, Context, Json, Units};
use risunest_ir::clock::{Clock, LocalDate};
use risunest_ir::chat::MessageRole;
use risunest_ir::stage::{MessageEdit, StageError};
use risunest_ir::{Budget as StageBudget, Charge, Text, Value};
use risunest_records::edits::{window_at_index, window_slice, window_splice_index};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

mod run;
pub(super) use run::{render, Mode};

// A message row as JSON.stringify writes it. `role` is the stored role read as text, None for a nullish one; `data`
// is the stored value, which a trigger or Lua edit need not make a string, `Json::Null` for a nullish one.
pub(super) struct Row {
    role: Option<Units>,
    data: Json,
    // `${time ?? 0}` of the time read as a number.
    time: Units,
    // `time`; None is undefined.
    time_value: Option<Json>,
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
    // chat.message.length.
    count: usize,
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

// createCbsHistoryAccess over rows converted like the loaded ones.
struct Access {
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
    projected_chat_id: Option<i64>,
    history_offset: Option<i64>,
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

// One setChatVar call: the value, None for undefined, and the stored value it replaced.
#[derive(Clone)]
pub(super) struct Write {
    pub key: Units,
    pub value: Option<Units>,
    previous: Option<Units>,
    // Whether the write replaced a value getChatVar could not read.
    unreadable: bool,
}

#[derive(Clone)]
pub struct Host {
    data: Arc<Data>,
    pub(super) flags: Flags,
    writes: Vec<Write>,
    clock: Arc<dyn Clock + Send + Sync>,
    call: Arc<Invocation>,
    history: Option<Arc<Access>>,
    note: Option<Arc<Note>>,
    written: Written,
    pub(super) variable_observer: Option<Arc<dyn Fn(Option<&[u16]>) + Send + Sync>>,
    pub(super) history_observer: Option<HistoryObserver>,
    pub(super) message_locale: Option<(f64, Units, Units)>,
}
impl Host {
    pub fn has_character(&self) -> bool {
        self.data.character.is_some()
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
    row_from_fields(json_fields(value.stored_fields()), value.object().is_some(), None, None)
}
fn row_from_fields(mut fields: Vec<(Units, Json)>, writable: bool, time: Option<Units>, held: Option<Charge>) -> Arc<Row> {
    // The store marks a message it read in part with such a name.
    fields.retain(|(name, _)| name.first() != Some(&0));
    let get = |name: &str| {
        let name = units(name);
        fields.iter().find(|(k, _)| *k == name).map(|(_, v)| v)
    };
    let role = stored_text(get("role"));
    let data = get("data").cloned().unwrap_or(Json::Null);
    let time_value = get("time").cloned();
    let time = time.unwrap_or_else(|| number_string(stored_number(time_value.as_ref()).unwrap_or(0.0)));
    Arc::new(Row { role, data, time, time_value, fields, writable, _held: held })
}

// The stored-value readers over `Json`, as `risunest_ir::Value` has them; None is undefined. A text read gives a
// number or boolean in its string form, an array or object as empty text, and None for a nullish value.
fn stored_text(value: Option<&Json>) -> Option<Units> {
    match value? {
        Json::Null => None,
        Json::Str(text) => Some(text.clone()),
        Json::Arr(_) | Json::Obj(_) => Some(Vec::new()),
        other => Some(to_string(other)),
    }
}
// A number read: text through ToNumber, a boolean as 1 or 0, and None for a nullish value, an array or an object.
fn stored_number(value: Option<&Json>) -> Option<f64> {
    match value? {
        Json::Num(n) => Some(*n),
        Json::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Json::Str(text) => Some(scalar::number(Some(text), None).unwrap_or(f64::NAN)),
        _ => None,
    }
}

// parseKeyValue: each line's text before the first '=' and up to the next one, kept when both are non-empty.
pub(super) fn parse_key_value(text: &[u16]) -> Vec<(Units, Units)> {
    split(text, &[10])
        .into_iter()
        .filter_map(|line| {
            let mut parts = line.split(|&c| c == 61);
            let (key, value) = (parts.next()?, parts.next()?);
            (!key.is_empty() && !value.is_empty()).then(|| (key.to_vec(), value.to_vec()))
        })
        .collect()
}

// The invocation context over `database`: chat variables are the stored values and the defaults getChatVar falls
// back to, and global reads take the chat's own value unless it is empty or 'null'.
pub(super) fn context(database: Database, user: Units, consistant_char: bool, clock: Arc<dyn Clock + Send + Sync>) -> Context {
    let Database {
        character, persona_prompt, main_prompt, jailbreak, global_note, author_notes, template_default_variables,
        mut global_variables, model, sub_model, jailbreak_toggle, max_context, trigger_id, viewport, modules,
        module_lorebooks, model_info, language, platform, local_time,
    } = database;
    let mut variables = HashMap::new();
    let mut unreadable = HashSet::new();
    let mut defaults = HashMap::new();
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
                count: c.chat.messages.len(),
                rows: c.chat.messages.iter().map(row).collect(),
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
        character, persona_prompt, main_prompt, jailbreak, global_note, author_notes, model, sub_model, jailbreak_toggle,
        max_context, trigger_id, viewport, modules, module_lorebooks: module_lorebooks.into_iter().map(Lore::from).collect(),
        model_info, language, platform, local_time,
    };
    let host = Host {
        data: Arc::new(data),
        flags: Flags { consistant_char, ..Flags::default() },
        writes: Vec::new(),
        clock,
        call: Arc::default(),
        history: None,
        note: None,
        written: Written::default(),
        variable_observer: None,
        history_observer: None,
        message_locale: None,
    };
    Context { variables, unreadable, defaults, globals: global_variables, user, host: Some(Box::new(host)), ..Context::default() }
}

// The arg fields of the following calls.
pub(super) fn set_call(host: &mut Host, call: CallArgs) {
    let CallArgs { projected_chat_id, history_offset, history_access, current_time, trigger_id } = call;
    let access = history_access.map(|h| {
        let rows = |values: &[Value]| -> Vec<Arc<Row>> { values.iter().map(row).collect() };
        let searches = h.searches.iter().map(|s| ((s.role.clone(), s.before, s.count), rows(&s.rows))).collect();
        let prepared = h.rows.iter().map(|(i, v)| (*i, row(v))).collect();
        Arc::new(Access { length: h.length, absolute: true, rows: prepared, complete: h.complete.map(|rows| rows.0), searches,
            observer: host.history_observer.clone(), _held: None })
    });
    if access.is_some() { host.history = None; }
    let access = access.or_else(|| host.history.clone());
    host.call = Arc::new(Invocation { projected_chat_id, history_offset, access, current_time, trigger_id, _held: None });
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
    let mut bytes = size_of::<Row>().saturating_add(2 * size_of::<usize>()).saturating_add(data_bytes)
        .saturating_add(role_bytes(row.role.as_ref(), budget)?).saturating_add(units_bytes(&row.time, budget)?);
    if let Some(value) = &row.time_value { bytes = bytes.saturating_add(json_bytes(value, budget)?); }
    let (index, held) = reserve_row_edit(&row.fields, key, bytes, budget)?;
    let data = json(data);
    let fields = edit_fields(&row.fields, index, key, &data)?;
    Ok(Arc::new(Row { role: row.role.clone(), data, time: row.time.clone(), time_value: row.time_value.clone(), fields,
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
    Ok(Arc::new(Row { role: Some(role), data, time: super::units("0"), time_value: None, fields, writable: true, _held: Some(held) }))
}

fn id_row(row: &Row, chat_id: &Text, budget: &StageBudget) -> Result<Arc<Row>, StageError> {
    let key = &[99, 104, 97, 116, 73, 100];
    let mut bytes = size_of::<Row>().saturating_add(2 * size_of::<usize>()).saturating_add(json_bytes(&row.data, budget)?)
        .saturating_add(role_bytes(row.role.as_ref(), budget)?).saturating_add(units_bytes(&row.time, budget)?)
        .saturating_add(unit_count_bytes(chat_id.len_units(), budget)?);
    if let Some(value) = &row.time_value { bytes = bytes.saturating_add(json_bytes(value, budget)?); }
    let (index, held) = reserve_row_edit(&row.fields, key, bytes, budget)?;
    let fields = edit_fields(&row.fields, index, key, &Json::Str(chat_id.units().collect()))?;
    Ok(Arc::new(Row { role: row.role.clone(), data: row.data.clone(), time: row.time.clone(), time_value: row.time_value.clone(),
        fields, writable: true, _held: Some(held) }))
}

fn role_row(row: &Row, role: MessageRole, budget: &StageBudget) -> Result<Arc<Row>, StageError> {
    let key = &[114, 111, 108, 101];
    let role = super::units(if role == MessageRole::User { "user" } else { "char" });
    let mut bytes = size_of::<Row>().saturating_add(2 * size_of::<usize>()).saturating_add(json_bytes(&row.data, budget)?)
        .saturating_add(units_bytes(&role, budget)?.saturating_mul(2)).saturating_add(units_bytes(&row.time, budget)?);
    if let Some(value) = &row.time_value { bytes = bytes.saturating_add(json_bytes(value, budget)?); }
    let (index, held) = reserve_row_edit(&row.fields, key, bytes, budget)?;
    let fields = edit_fields(&row.fields, index, key, &Json::Str(role.clone()))?;
    Ok(Arc::new(Row { role: Some(role), data: row.data.clone(), time: row.time.clone(), time_value: row.time_value.clone(), fields,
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
    let time = value.get(b"time", budget)?.filter(|value| !matches!(value, Value::Undefined));
    let time_text = number_string(time.map(|time| time.stored_number(budget)).transpose()?.flatten().unwrap_or(0.0));
    let mut bytes = size_of::<Row>().saturating_add(2 * size_of::<usize>())
        .saturating_add(value_fields_bytes(fields, budget)?).saturating_add(value_json_bytes(data, budget)?)
        .saturating_add(unit_count_bytes(role_len, budget)?).saturating_add(units_bytes(&time_text, budget)?);
    if let Some(value) = time { bytes = bytes.saturating_add(value_json_bytes(value, budget)?); }
    let held = budget.reserve_owned(bytes)?;
    Ok(row_from_fields(json_fields(fields), value.object().is_some(), Some(time_text), Some(held)))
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
    let access = Arc::new(Access { length: count, absolute: access.is_some_and(|access| access.absolute),
        rows: HashMap::new(), complete: Some(complete), searches: HashMap::new(), observer: host.history_observer.clone(), _held: Some(held) });
    let call = Arc::new(Invocation { projected_chat_id: host.call.projected_chat_id, history_offset: host.call.history_offset,
        access: Some(access.clone()), current_time: host.call.current_time, trigger_id: host.call.trigger_id.clone(), _held: Some(call_held) });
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

// The writes of the current call, in TS order.
pub(super) fn writes(context: &Context) -> &[Write] {
    context.host.as_deref().map_or(&[][..], |h| &h.writes[..])
}
// Ends a call: a kept call leaves its writes in the variables, a declined one restores the values they replaced.
pub(super) fn finish(context: &mut Context, keep: bool) {
    let Some(host) = context.host.as_deref_mut() else { return };
    for write in host.writes.drain(..).rev() {
        if keep {
            continue;
        }
        if write.unreadable {
            context.unreadable.insert(write.key.clone());
        }
        match write.previous {
            Some(value) => context.variables.insert(write.key, value),
            None => context.variables.remove(&write.key),
        };
    }
}

fn host<'c>(c: &'c Call) -> Result<&'c Host, String> {
    c.env.context.host.as_deref().ok_or_else(|| "unsupported-operator".into())
}
fn data(c: &Call) -> Result<Arc<Data>, String> {
    host(c).map(|h| h.data.clone())
}
fn invocation(c: &Call) -> Result<Arc<Invocation>, String> {
    host(c).map(|h| h.call.clone())
}
fn flags<'c>(c: &'c Call) -> Result<&'c Flags, String> {
    host(c).map(|h| &h.flags)
}
fn text(v: &[u16]) -> Result<Out, String> {
    Ok(Out::Text(v.to_vec()))
}
// risuChatParser(text, matcherArg).
fn reparse(c: &mut Call, text: Option<&[u16]>) -> Result<Out, String> {
    parser::reparse(c.env, c.matcher, text)
}
// chat.fmIndex === -1 ? firstMessage : alternateGreetings[fmIndex]; None is undefined. `written` is a Lua write of
// `firstMessage`.
fn greeting<'a>(c: &'a Character, written: Option<&'a Units>) -> Option<&'a Units> {
    let index = c.first_message_index;
    if index == -1.0 { return written.or(c.first_message.as_ref()); }
    if index >= 0.0 && index.fract() == 0.0 { return c.alternate_greetings.get(index as usize); }
    None
}
// The greeting the previous-message families fall back to, which reads the chat and throws without one.
fn greeting_or_preserve(character: Option<&Character>, written: Option<&Units>) -> Out {
    character.and_then(|character| greeting(character, written)).map_or(Out::Preserve, |g| Out::Text(g.clone()))
}
fn written_first_message(c: &mut Call) -> Result<Option<Arc<(Units, Charge)>>, String> {
    Ok(host(c)?.written.first_message.clone())
}

// --- the history a call reads ------------------------------------------------
//
// With a history access the rows, counts and searches come from it and an unprepared read declines as
// `history-unprepared`; otherwise they come from the loaded conversation, whose array starts at the window start.

// historyRow(chat, index): row(index) of the access, else chat?.message[index].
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
// historyRows(chat): all() of the access, else chat.message, which throws without a chat.
fn history_rows<'a>(access: Option<&'a Access>, character: Option<&'a Character>) -> Result<Option<&'a [Arc<Row>]>, String> {
    if let Some(access) = access { access.note(HistoryRead::All); }
    match (access, character) {
        (Some(access), _) => access.complete.as_deref().map(Some).ok_or_else(|| "history-unprepared".into()),
        (None, Some(character)) => Ok(Some(&character.rows)),
        (None, None) => Ok(None),
    }
}
// historyCount: the access length, else the window start plus the loaded length; None throws.
fn history_count(access: Option<&Access>, character: Option<&Character>) -> Option<f64> {
    if let Some(access) = access { access.note(HistoryRead::Count); }
    match (access, character) {
        (Some(access), _) if access.absolute => Some(access.length as f64),
        (Some(access), _) => Some(access.length as f64 + window_start(character) as f64),
        (None, Some(c)) => Some((c.window_start.unwrap_or(0) + c.count) as f64),
        (None, None) => None,
    }
}
// loadedHistoryCount: the access length, else the loaded length; None throws.
fn loaded_count(access: Option<&Access>, character: Option<&Character>) -> Option<usize> {
    if let Some(access) = access { access.note(HistoryRead::Count); }
    match (access, character) {
        (Some(access), _) => Some(access.length),
        (None, c) => c.map(|c| c.count),
    }
}
fn window_start(character: Option<&Character>) -> i64 {
    character.and_then(|c| c.window_start).unwrap_or(0) as i64
}
// historyChatID: the chat index with an access, else projectedChatID ?? chatID less the window start, -1 kept.
fn history_chat_id(c: &Call, call: &Invocation, character: Option<&Character>) -> i64 {
    let index = c.env.context.index;
    if call.access.as_deref().is_some_and(|access| access.absolute) {
        return index;
    }
    match call.projected_chat_id.unwrap_or(index) {
        -1 => -1,
        id => id - window_start(character),
    }
}
// previousHistoryRows(chat, role, before, count). Ok(None) is a TypeError from reading a row past the end.
fn previous_rows<'a>(
    c: &mut Call,
    access: Option<&'a Access>,
    character: Option<&'a Character>,
    role: &str,
    before: i64,
    count: i64,
) -> Result<Option<Vec<&'a Row>>, String> {
    let role = units(role);
    let mut found = Vec::new();
    let (rows, mut index) = match access {
        Some(access) => {
            if before <= 0 {
                return Ok(Some(found));
            }
            access.note(HistoryRead::Rows(0..before as usize));
            if let Some(prepared) = access.searches.get(&(role.clone(), before, count)) {
                return Ok(Some(prepared.iter().map(AsRef::as_ref).collect()));
            }
            let complete = access.complete.as_deref().ok_or("history-unprepared")?;
            (Some(complete), if access.absolute { before.min(access.length as i64) - 1 } else { before.saturating_sub(1) })
        }
        None => (character.map(|c| &c.rows[..]), before.saturating_sub(1)),
    };
    while index >= 0 && (found.len() as i64) < count {
        c.env.budget.tick()?;
        let Some(row) = rows.and_then(|rows| usize::try_from(index).ok().and_then(|i| rows.get(i))) else { return Ok(None) };
        if row.role.as_ref() == Some(&role) {
            found.push(row.as_ref());
        }
        index -= 1;
    }
    Ok(Some(found))
}

// A message time read as a number; None where `!message.time` reads it missing.
fn message_time(row: &Row) -> Option<f64> {
    stored_number(row.time_value.as_ref()).filter(|n| *n != 0.0 && !n.is_nan())
}
const OLDER: &str = "[Cannot get time, message was sent in older version]";

// `data` returned as the callback result (parser.svelte.ts:2160-2172), read as text: a nullish value keeps the tag.
fn stored_data(data: &Json) -> Out {
    stored_text(Some(data)).map_or(Out::Preserve, Out::Text)
}

enum RowElement<'a> {
    Text(Units),
    Object(&'a [(Units, Json)], Units),
}

// Stream both JSON layers into the result. A reparsed row may itself contain a history array.
fn row_array<'a>(
    c: &mut Call,
    first: Option<RowElement<'_>>,
    rows: &[&'a Row],
    mut item: impl FnMut(&mut Call, &'a Row) -> Result<Option<RowElement<'a>>, String>,
) -> Result<Out, String> {
    let limit = c.env.budget.max_output;
    if limit < 2 {
        return Err("output-limit".into());
    }
    let data_key = units("data");
    let mut out = vec![91];
    let mut append = |value: RowElement<'_>| -> Result<(), String> {
        let comma = out.len() > 1;
        let mut put = |unit| -> Result<(), String> {
            // makeArray replaces each non-overlapping :: before quoting the element.
            if unit == 58 && out.last() == Some(&58) {
                out.pop();
                let pair = r"\\u003A\\u003A";
                if pair.len() > limit - 1 - out.len() {
                    return Err("output-limit".into());
                }
                out.extend(pair.encode_utf16());
            } else {
                if out.len() >= limit - 1 {
                    return Err("output-limit".into());
                }
                out.push(unit);
            }
            Ok(())
        };
        if comma {
            put(44)?;
        }
        match value {
            RowElement::Text(text) => super::write_quoted(&mut put, &text),
            RowElement::Object(fields, data) => {
                put(34)?;
                // The inner JSON already escaped controls and isolated surrogates.
                super::write_object(&mut |unit| {
                    if matches!(unit, 34 | 92) {
                        put(92)?;
                    }
                    put(unit)
                }, fields, Some((&data_key, &Json::Str(data))))?;
                put(34)
            }
        }
    };
    if let Some(first) = first {
        append(first)?;
    }
    for row in rows {
        c.env.budget.tick()?;
        let Some(value) = item(c, row)? else { return Ok(Out::Preserve) };
        append(value)?;
    }
    out.push(93);
    Ok(Out::Text(out))
}
fn parsed_row<'a>(c: &mut Call, row: &'a Row) -> Result<Option<RowElement<'a>>, String> {
    let converted;
    let data = match &row.data {
        Json::Str(text) => text,
        value => { converted = data_text(value); &converted }
    };
    Ok(match reparse(c, Some(data))? {
        Out::Text(data) => Some(RowElement::Object(&row.fields, data)),
        _ => None,
    })
}
pub(super) fn char_(c: &mut Call) -> Result<Out, String> {
    if flags(c)?.consistant_char {
        return text(&units("botname"));
    }
    let data = data(c)?;
    let written = host(c)?.written.name.clone();
    let named = flags(c)?.chara_name.clone();
    Ok(match &data.character {
        Some(character) if character.nickname.is_empty() => Out::Text(written.map_or_else(|| character.name.clone(), |name| name.0.clone())),
        Some(character) => Out::Text(character.nickname.clone()),
        None if named.is_some() => Out::Text(named.unwrap_or_default()),
        // tokenizeAccurate makes the arg's chara 'bot' when no character is selected.
        None if c.env.options.tokenize_accurate => Out::Text(units("bot")),
        None => Out::Preserve,
    })
}
// The arg's triggerId once it sets currentTime, else CurrentTriggerIdStore.
pub(super) fn trigger_id(c: &mut Call) -> Result<Out, String> {
    if let Some(scope) = c.env.scope.as_deref() {
        return Ok(Out::Text(scope.trigger_id().unwrap_or_else(|| units("null"))));
    }
    let call = invocation(c)?;
    let id = if call.current_time.is_some() { call.trigger_id.clone() } else { data(c)?.trigger_id.clone() };
    Ok(Out::Text(id.unwrap_or_else(|| units("null"))))
}
pub(super) fn previouscharchat(c: &mut Call) -> Result<Out, String> {
    let (data, call, first) = (data(c)?, invocation(c)?, written_first_message(c)?);
    let (character, access) = (data.character.as_ref(), call.access.as_deref());
    let current = history_chat_id(c, &call, character);
    let before = match current {
        -1 => match loaded_count(access, character) {
            Some(count) => count as i64,
            None => return Ok(Out::Preserve),
        },
        index => index,
    };
    Ok(match previous_rows(c, access, character, "char", before, 1)? {
        None => Out::Preserve,
        Some(found) => match found.first() {
            Some(row) => stored_data(&row.data),
            None => greeting_or_preserve(character, first.as_ref().map(|first| &first.0)),
        },
    })
}
pub(super) fn previoususerchat(c: &mut Call) -> Result<Out, String> {
    let (data, call, first) = (data(c)?, invocation(c)?, written_first_message(c)?);
    let (character, access) = (data.character.as_ref(), call.access.as_deref());
    let chat_id = history_chat_id(c, &call, character);
    if chat_id == -1 {
        return text(&[]);
    }
    Ok(match previous_rows(c, access, character, "user", chat_id, 1)? {
        None => Out::Preserve,
        Some(found) => match found.first() {
            Some(row) => stored_data(&row.data),
            None => greeting_or_preserve(character, first.as_ref().map(|first| &first.0)),
        },
    })
}
fn character_text(c: &mut Call, field: fn(&Character) -> Option<&Units>) -> Result<Out, String> {
    let data = data(c)?;
    let Some(character) = &data.character else { return Ok(Out::Preserve) };
    reparse(c, field(character).map(Vec::as_slice))
}
pub(super) fn personality(c: &mut Call) -> Result<Out, String> {
    character_text(c, |c| c.personality.as_ref())
}
pub(super) fn description(c: &mut Call) -> Result<Out, String> {
    if let Some(written) = host(c)?.written.description.clone() {
        return reparse(c, written.0.as_deref());
    }
    character_text(c, |c| c.description.as_ref())
}
pub(super) fn scenario(c: &mut Call) -> Result<Out, String> {
    character_text(c, |c| c.scenario.as_ref())
}
pub(super) fn exampledialogue(c: &mut Call) -> Result<Out, String> {
    character_text(c, |c| c.example_message.as_ref())
}
pub(super) fn persona(c: &mut Call) -> Result<Out, String> {
    if let Some(written) = host(c)?.written.persona_prompt.clone() {
        return reparse(c, Some(&written.0));
    }
    let data = data(c)?;
    reparse(c, Some(&data.persona_prompt))
}
pub(super) fn mainprompt(c: &mut Call) -> Result<Out, String> {
    let data = data(c)?;
    reparse(c, data.main_prompt.as_deref())
}
pub(super) fn jb(c: &mut Call) -> Result<Out, String> {
    let data = data(c)?;
    reparse(c, data.jailbreak.as_deref())
}
pub(super) fn globalnote(c: &mut Call) -> Result<Out, String> {
    let data = data(c)?;
    reparse(c, data.global_note.as_deref())
}
pub(super) fn authornote(c: &mut Call) -> Result<Out, String> {
    let data = data(c)?;
    let applied = host(c)?.note.clone();
    let note = match applied.as_deref() {
        Some(note) => Some(&note.text),
        None => data.character.as_ref().map(|c| &c.note),
    };
    if let Some(note) = note.filter(|note| !note.is_empty()) {
        return reparse(c, Some(note));
    }
    match data.author_notes.iter().find(|t| !t.is_empty()) {
        Some(note) => reparse(c, Some(note)),
        None => text(&[]),
    }
}
fn history_by_role(c: &mut Call, role: &str) -> Result<Out, String> {
    let (data, call) = (data(c)?, invocation(c)?);
    let Some(all) = history_rows(call.access.as_deref(), data.character.as_ref())? else { return Ok(Out::Preserve) };
    let role = units(role);
    let selected: Vec<&Row> = all.iter().filter(|r| r.role.as_ref() == Some(&role)).map(AsRef::as_ref).collect();
    row_array(c, None, &selected, parsed_row)
}
pub(super) fn userhistory(c: &mut Call) -> Result<Out, String> {
    history_by_role(c, "user")
}
pub(super) fn charhistory(c: &mut Call) -> Result<Out, String> {
    history_by_role(c, "char")
}
pub(super) fn firstmsgindex(c: &mut Call) -> Result<Out, String> {
    let data = data(c)?;
    Ok(data.character.as_ref().map_or(Out::Preserve, |c| Out::Text(number_string(c.first_message_index))))
}
pub(super) fn messageunixtimearray(c: &mut Call) -> Result<Out, String> {
    let (data, call) = (data(c)?, invocation(c)?);
    let Some(all) = history_rows(call.access.as_deref(), data.character.as_ref())? else { return Ok(Out::Preserve) };
    let all: Vec<&Row> = all.iter().map(AsRef::as_ref).collect();
    row_array(c, None, &all, |_, row| Ok(Some(RowElement::Text(row.time.clone()))))
}
pub(super) fn model(c: &mut Call) -> Result<Out, String> {
    Ok(data(c)?.model.clone().map_or(Out::Preserve, Out::Text))
}
pub(super) fn axmodel(c: &mut Call) -> Result<Out, String> {
    Ok(data(c)?.sub_model.clone().map_or(Out::Preserve, Out::Text))
}
pub(super) fn role(c: &mut Call) -> Result<Out, String> {
    let flags = flags(c)?.clone();
    if let Some(role) = flags.chat_role.filter(|r| !r.is_empty()) {
        return Ok(Out::Text(role));
    }
    if flags.first_message {
        return text(&units("char"));
    }
    if c.env.context.index != -1 {
        let (data, call) = (data(c)?, invocation(c)?);
        let character = data.character.as_ref();
        let index = history_chat_id(c, &call, character) as f64;
        // The role is the callback result, so a nullish one keeps the tag.
        return Ok(history_row(call.access.as_deref(), character, index)?.and_then(|row| row.role.clone()).map_or(Out::Preserve, Out::Text));
    }
    Ok(Out::Text(flags.role.unwrap_or_else(|| units("null"))))
}
pub(super) fn isfirstmsg(c: &mut Call) -> Result<Out, String> {
    text(&units(if flags(c)?.first_message { "1" } else { "0" }))
}
pub(super) fn jbtoggled(c: &mut Call) -> Result<Out, String> {
    text(&units(if data(c)?.jailbreak_toggle { "1" } else { "0" }))
}
pub(super) fn maxcontext(c: &mut Call) -> Result<Out, String> {
    Ok(Out::Text(number_string(data(c)?.max_context)))
}
pub(super) fn lastmessage(c: &mut Call) -> Result<Out, String> {
    let (data, call) = (data(c)?, invocation(c)?);
    let Some(character) = &data.character else { return text(&[]) };
    let access = call.access.as_deref();
    let last = loaded_count(access, Some(character)).unwrap_or(0) as f64 - 1.0;
    match history_row(access, Some(character), last)? {
        Some(row) => Ok(stored_data(&row.data)),
        None => Ok(Out::Preserve),
    }
}
pub(super) fn lastmessageid(c: &mut Call) -> Result<Out, String> {
    let (data, call) = (data(c)?, invocation(c)?);
    let Some(character) = &data.character else { return text(&[]) };
    let count = history_count(call.access.as_deref(), Some(character)).unwrap_or(0.0);
    Ok(Out::Text(number_string(count - 1.0)))
}

// --- chat variable writes ----------------------------------------------------

// rmVar answers '' and a call without runVar keeps the macro.
fn write_gate(c: &Call) -> Result<Option<Out>, String> {
    let flags = flags(c)?;
    Ok(if flags.rm_var {
        Some(Out::Text(Vec::new()))
    } else if !flags.run_var {
        Some(Out::Preserve)
    } else {
        None
    })
}
// setChatVar(key, value) on the selected chat, which throws when no character is selected; `'$' + undefined`
// stores under 'undefined'.
fn set_chat_var(c: &mut Call, key: Option<&Units>, value: Option<&Units>) -> Result<Out, String> {
    if let Some(scope) = c.env.scope.as_deref_mut() {
        scope.set(key.map(Vec::as_slice), value.map(Vec::as_slice))?;
        return text(&[]);
    }
    let context = &mut *c.env.context;
    let host = context.host.as_deref_mut().ok_or("unsupported-operator")?;
    if !host.has_character() {
        return Ok(Out::Preserve);
    }
    let key = key.cloned().unwrap_or_else(|| units("undefined"));
    let value = value.cloned();
    let previous = match &value {
        Some(value) => context.variables.insert(key.clone(), value.clone()),
        None => context.variables.remove(&key),
    };
    let unreadable = context.unreadable.remove(&key);
    host.writes.push(Write { key, value, previous, unreadable });
    text(&[])
}
pub(super) fn setvar(c: &mut Call) -> Result<Out, String> {
    if let Some(out) = write_gate(c)? {
        return Ok(out);
    }
    set_chat_var(c, c.args.first(), c.args.get(1))
}
pub(super) fn addvar(c: &mut Call) -> Result<Out, String> {
    if let Some(out) = write_gate(c)? {
        return Ok(out);
    }
    let current = match c.env.chat_var(c.args.first().map(Vec::as_slice))? {
        ChatVar::Text(current) => scalar::number(Some(&current), Some(c.env.budget))?,
        // `Number(value)` throws inside the matcher's `try`, which keeps the tag.
        ChatVar::Other { .. } => match c.env.chat_var_number(c.args.first().map(Vec::as_slice))? {
            Some(number) => number,
            None => return Ok(Out::Preserve),
        },
    };
    let sum = current + c.number(1)?;
    set_chat_var(c, c.args.first(), Some(&number_string(sum)))
}
pub(super) fn setdefaultvar(c: &mut Call) -> Result<Out, String> {
    if let Some(out) = write_gate(c)? {
        return Ok(out);
    }
    // `!currentValue || currentValue === 'null'`.
    let unset = match c.env.chat_var(c.args.first().map(Vec::as_slice))? {
        ChatVar::Text(current) => current.is_empty() || current == units("null"),
        ChatVar::Other { truthy, .. } => !truthy,
    };
    if unset {
        return set_chat_var(c, c.args.first(), c.args.get(1));
    }
    text(&[])
}
// historyRow(chat, projectedHistoryIndex(Number(arg)))?.data ?? 'Out of range'.
pub(super) fn previouschatlog(c: &mut Call) -> Result<Out, String> {
    let (data, call) = (data(c)?, invocation(c)?);
    let index = c.number(0)?;
    let (character, access) = (data.character.as_ref(), call.access.as_deref());
    let projected = if access.is_some_and(|access| access.absolute) { index }
        else { index - call.history_offset.unwrap_or(0) as f64 - window_start(character) as f64 };
    match history_row(access, character, projected)? {
        Some(row) if !matches!(row.data, Json::Null) => Ok(stored_data(&row.data)),
        _ => Ok(Out::Text(units("Out of range"))),
    }
}
pub(super) fn history(c: &mut Call) -> Result<Out, String> {
    let (data, call) = (data(c)?, invocation(c)?);
    let (character, access) = (data.character.as_ref(), call.access.as_deref());
    if c.args.is_empty() {
        let Some(character) = character else { return Ok(Out::Preserve) };
        let Some(all) = history_rows(access, Some(character))? else { return Ok(Out::Preserve) };
        let all: Vec<&Row> = all.iter().map(AsRef::as_ref).collect();
        // A window that starts after the first message leaves the greeting out.
        if character.window_start.unwrap_or(0) > 0 {
            return row_array(c, None, &all, parsed_row);
        }
        let written = written_first_message(c)?;
        let Out::Text(first) = reparse(c, greeting(character, written.as_ref().map(|first| &first.0)).map(Vec::as_slice))?
            else { return Ok(Out::Preserve) };
        let fields = [(units("role"), Json::Str(units("char"))), (units("data"), Json::Null)];
        return row_array(c, Some(RowElement::Object(&fields, first)), &all, parsed_row);
    }
    let Some(all) = history_rows(access, character)? else { return Ok(Out::Preserve) };
    let all: Vec<&Row> = all.iter().map(AsRef::as_ref).collect();
    let with_role = c.args.iter().any(|a| *a == units("role"));
    row_array(c, None, &all, |_, row| {
        let data = data_text(&row.data);
        let role = row.role.as_deref().unwrap_or_default();
        Ok(Some(RowElement::Text(if with_role { [role, &units(": "), &data].concat() } else { data })))
    })
}
// A message's data read as text; a nullish value is empty.
fn data_text(data: &Json) -> Units {
    stored_text(Some(data)).unwrap_or_default()
}

// --- clock and message times -------------------------------------------------

fn local(data: &Data) -> Result<&LocalTime, String> {
    data.local_time.as_ref().ok_or_else(|| "local-time".into())
}
// new Date(currentTime ?? Date.now()).
fn now(c: &Call, call: &Invocation) -> Result<f64, String> {
    let clock = &host(c)?.clock;
    Ok(time_clip(call.current_time.unwrap_or_else(|| clock.now_ms())))
}
// ${hours}:${minutes}:${seconds} or ${year}-${month + 1}-${date}, NaN for an invalid Date.
fn field_text(values: [f64; 3]) -> Units {
    let [a, b, c] = values.map(number_string);
    [a, units(":"), b, units(":"), c].concat()
}
fn date_text(values: [f64; 3]) -> Units {
    let [a, b, c] = values.map(number_string);
    [a, units("-"), b, units("-"), c].concat()
}
fn message_text(c: &mut Call, date: bool) -> Result<Out, String> {
    if c.env.options.tokenize_accurate {
        return text(&units("00:00:00"));
    }
    if c.env.context.index == -1 {
        return text(&units("[Cannot get time]"));
    }
    let (data, call) = (data(c)?, invocation(c)?);
    let character = data.character.as_ref();
    let index = history_chat_id(c, &call, character) as f64;
    let Some(row) = history_row(call.access.as_deref(), character, index)? else { return Ok(Out::Preserve) };
    let Some(time) = message_time(row) else { return text(&units(OLDER)) };
    if let Some((timestamp, date_text, time_text)) = &host(c)?.message_locale {
        if *timestamp == time { return text(if date { date_text } else { time_text }); }
    }
    let local = local(&data)?;
    let pattern = if date { local.date_format.as_ref() } else { local.time_format.as_ref() };
    local_time::locale_string(&local.zone, pattern, time).map(Out::Text)
}
pub(super) fn messagetime(c: &mut Call) -> Result<Out, String> {
    message_text(c, false)
}
pub(super) fn messagedate(c: &mut Call) -> Result<Out, String> {
    message_text(c, true)
}
pub(super) fn unixtime(c: &mut Call) -> Result<Out, String> {
    let call = invocation(c)?;
    Ok(Out::Text(local_time::to_fixed0(now(c, &call)? / 1000.0)))
}
pub(super) fn isotime(c: &mut Call) -> Result<Out, String> {
    let call = invocation(c)?;
    let f = local_time::utc_fields(now(c, &call)?);
    Ok(Out::Text(field_text(f.map_or([f64::NAN; 3], |f| [f.hours, f.minutes, f.seconds]))))
}
pub(super) fn isodate(c: &mut Call) -> Result<Out, String> {
    let call = invocation(c)?;
    let f = local_time::utc_fields(now(c, &call)?);
    Ok(Out::Text(date_text(f.map_or([f64::NAN; 3], |f| [f.year, f.month + 1.0, f.day]))))
}
// dateTimeFormat(args[0], t || currentTime) with t the second argument in seconds; a zero time reads Date.now().
fn date_time_format(c: &mut Call) -> Result<Out, String> {
    let (data, call) = (data(c)?, invocation(c)?);
    let mut seconds = 0.0;
    if c.args.get(1).is_some_and(|a| !a.is_empty()) {
        seconds = c.number(1)? / 1000.0;
        if seconds.is_nan() {
            seconds = 0.0;
        }
    }
    let time = if seconds != 0.0 { Some(seconds) } else { call.current_time };
    let clock = &host(c)?.clock;
    let instant = time_clip(match time {
        Some(t) if t != 0.0 => t,
        _ => clock.now_ms(),
    });
    let local = local(&data)?;
    let format = c.args.first().map_or(&[][..], Vec::as_slice);
    Ok(local_time::date_time_format(&local.zone, format, instant)?.map_or(Out::Preserve, Out::Text))
}
// The second time registration; the first, which it shadows, is its argument-free form.
pub(super) fn time(c: &mut Call) -> Result<Out, String> {
    if !c.args.is_empty() {
        return date_time_format(c);
    }
    let (data, call) = (data(c)?, invocation(c)?);
    let f = local_time::local_fields(&local(&data)?.zone, now(c, &call)?)?;
    Ok(Out::Text(field_text(f.map_or([f64::NAN; 3], |f| [f.hours, f.minutes, f.seconds]))))
}
pub(super) fn date(c: &mut Call) -> Result<Out, String> {
    if !c.args.is_empty() {
        return date_time_format(c);
    }
    let (data, call) = (data(c)?, invocation(c)?);
    let f = local_time::local_fields(&local(&data)?.zone, now(c, &call)?)?;
    Ok(Out::Text(date_text(f.map_or([f64::NAN; 3], |f| [f.year, f.month + 1.0, f.day]))))
}
pub(super) fn messageidleduration(c: &mut Call) -> Result<Out, String> {
    if c.env.options.tokenize_accurate {
        return text(&units("00:00:00"));
    }
    if c.env.context.index == -1 {
        return text(&units("[Cannot get time]"));
    }
    let (data, call) = (data(c)?, invocation(c)?);
    let (character, access) = (data.character.as_ref(), call.access.as_deref());
    let before = history_chat_id(c, &call, character).saturating_add(1);
    let Some(found) = previous_rows(c, access, character, "user", before, 2)? else { return Ok(Out::Preserve) };
    let Some(message) = found.first() else { return text(&units("[No user message found]")) };
    let Some(previous) = found.get(1) else { return text(&units("[No previous user message found]")) };
    match (message_time(message), message_time(previous)) {
        (None, _) => text(&units(OLDER)),
        (_, None) => text(&units("[Cannot get time, previous message was sent in older version]")),
        (Some(a), Some(b)) => Ok(Out::Text(local_time::duration(a - b))),
    }
}
pub(super) fn idleduration(c: &mut Call) -> Result<Out, String> {
    if c.env.options.tokenize_accurate {
        return text(&units("00:00:00"));
    }
    let (data, call) = (data(c)?, invocation(c)?);
    let (character, access) = (data.character.as_ref(), call.access.as_deref());
    let Some(length) = loaded_count(access, character) else { return Ok(Out::Preserve) };
    if length == 0 {
        return text(&units("00:00:00"));
    }
    let Some(last) = history_row(access, character, length as f64 - 1.0)? else { return Ok(Out::Preserve) };
    match message_time(last) {
        None => text(&units(OLDER)),
        Some(time) => Ok(Out::Text(local_time::duration(now(c, &call)? - time))),
    }
}

// --- lorebooks, modules, assets and metadata ---------------------------------

// makeArray(values), bounded by the output limit.
fn json_array(c: &mut Call, values: Vec<Json>) -> Result<Out, String> {
    let out = array_ops::make_array(values);
    if out.len() > c.env.budget.max_output {
        return Err("output-limit".into());
    }
    Ok(Out::Text(out))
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
// makeArray(entries.filter(shown).map(f => f[0])), undefined names written as null.
fn names(c: &mut Call, entries: &Assets, shown: impl Fn(&Json) -> Result<bool, ()>) -> Result<Out, String> {
    let mut values = Vec::new();
    let mut take = |entry: &Json| -> Result<(), ()> {
        if shown(entry)? { values.push(element(entry, 0)?.unwrap_or(Json::Null)); }
        Ok(())
    };
    // The outer error ends the evaluation and the inner one is a TypeError.
    let mut taken = Ok(Ok(()));
    match entries {
        Assets::Loaded(entries) => {
            for entry in entries {
                c.env.budget.tick()?;
                if take(entry).is_err() { return Ok(Out::Preserve); }
            }
        }
        Assets::Stored(reader) => reader.read(&mut |entry| {
            taken = c.env.budget.tick().map(|()| take(&json(entry)));
            matches!(taken, Ok(Ok(())))
        }).map_err(reason)?,
    }
    match taken? {
        Ok(()) => json_array(c, values),
        Err(()) => Ok(Out::Preserve),
    }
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
// The character's lore, then the chat's, then the modules', each JSON.stringify'd; no selected character throws.
pub(super) fn lorebook(c: &mut Call) -> Result<Out, String> {
    let data = data(c)?;
    let Some(character) = &data.character else { return Ok(Out::Preserve) };
    let written = host(c)?.written.global_lore.clone();
    let written_local = host(c)?.written.local_lore.clone();
    let limit = c.env.budget.max_output;
    let (mut values, mut units) = (Vec::new(), 0usize);
    let mut add = |entry: Option<&Json>| -> Result<(), String> {
        c.env.budget.tick()?;
        let text = entry.map(json_string);
        // The array holds at least the text of every entry.
        units = units.saturating_add(text.as_ref().map_or(0, Vec::len));
        if units > limit { return Err("output-limit".into()); }
        values.push(text.map_or(Json::Null, Json::Str));
        Ok(())
    };
    let mut list = |lore: &Lore, written: Option<&[Option<Json>]>| -> Result<(), String> {
        match (lore, written) {
            (_, Some(entries)) => entries.iter().try_for_each(|entry| add(entry.as_ref())),
            (Lore::Loaded(entries), None) => entries.iter().try_for_each(|entry| add(entry.as_ref())),
            (Lore::Stored(reader), None) => {
                let mut added = Ok(());
                reader.read(&mut |entry| {
                    added = add(defined(entry).as_ref());
                    added.is_ok()
                }).map_err(reason)?;
                added
            }
        }
    };
    list(&character.global_lore, written.as_ref().map(|written| &written.0[..]))?;
    list(&character.local_lore, written_local.as_ref().map(|written| &written.0[..]))?;
    for lorebook in &data.module_lorebooks { list(lorebook, None)?; }
    json_array(c, values)
}
pub(super) fn moduleenabled(c: &mut Call) -> Result<Out, String> {
    let data = data(c)?;
    let found = data.modules.iter().any(|m| namespace_is(m, c.args.first()));
    text(&units(if found { "1" } else { "0" }))
}
pub(super) fn moduleassetlist(c: &mut Call) -> Result<Out, String> {
    let data = data(c)?;
    let Some(module) = data.modules.iter().find(|m| namespace_is(m, c.args.first())) else { return text(&[]) };
    match &module.assets {
        Some(assets) => names(c, assets, |_| Ok(true)),
        None => Ok(Out::Preserve),
    }
}
// makeArray of the entry names: '' without a selected character, and makeArray(undefined) throws.
fn character_names(c: &mut Call, list: fn(&Character) -> Option<&Assets>) -> Result<Out, String> {
    let data = data(c)?;
    let Some(character) = &data.character else { return text(&[]) };
    match list(character) {
        Some(entries) => names(c, entries, |_| Ok(true)),
        None => Ok(Out::Preserve),
    }
}
pub(super) fn emotionlist(c: &mut Call) -> Result<Out, String> {
    character_names(c, |c| c.emotion_images.as_ref())
}
pub(super) fn assetlist(c: &mut Call) -> Result<Out, String> {
    character_names(c, |c| c.additional_assets.as_ref())
}
// The additional asset names whose path prebuiltAssetExclude does not list, or [] without prebuiltAssetCommand.
pub(super) fn chardisplayasset(c: &mut Call) -> Result<Out, String> {
    let data = data(c)?;
    let Some(character) = &data.character else { return Ok(Out::Preserve) };
    if !character.prebuilt_asset_command {
        return text(&units("[]"));
    }
    let excludes = character.prebuilt_asset_exclude.as_deref().unwrap_or_default();
    names(c, character.additional_assets.as_ref().unwrap_or(&Assets::Loaded(Vec::new())), |entry| {
        let path = element(entry, 1)?;
        Ok(!excludes.iter().any(|e| same_value_zero(e, &path)))
    })
}
fn member<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    let Value::Object(fields) = value else { return None };
    fields.as_slice().iter().find(|(k, _)| k.equals_ascii(key.as_bytes())).map(|(_, v)| v)
        .filter(|v| !matches!(v, Value::Undefined))
}

fn model_metadata(info: Option<&Value>, key: &str) -> Result<Option<Out>, String> {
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
    Ok(Some(match value {
        None => Out::Preserve,
        Some(Value::Text(name)) => Out::Text(name.units().collect()),
        Some(v @ (Value::Number(_) | Value::Bool(_))) if stringify => Out::Text(to_string(&json(v))),
        Some(Value::Bool(false)) => Out::Preserve,
        Some(Value::Number(n)) if *n == 0.0 || n.is_nan() => Out::Preserve,
        Some(v) => Out::Text(stored_text(Some(&json(v))).unwrap_or_default()),
    }))
}
// Anthropic and AnthropicLegacy models report the hasPrefill flag; other models a 'claude' id.
pub(super) fn prefillsupported(c: &mut Call) -> Result<Out, String> {
    let data = data(c)?;
    let info = data.model_info.as_ref().ok_or("model-info")?;
    let bit = |v: bool| text(&units(if v { "1" } else { "0" }));
    if matches!(member(info, "format"), Some(Value::Number(n)) if *n == 2.0 || *n == 3.0) {
        return match member(info, "flags") {
            None | Some(Value::Null) => Ok(Out::Preserve),
            Some(Value::Array(flags)) => bit(flags.as_slice().iter().any(|f| matches!(f, Value::Number(n) if *n == 4.0))),
            Some(_) => bit(false),
        };
    }
    match &data.model {
        Some(model) => bit(model.starts_with(&units("claude"))),
        None => Ok(Out::Preserve),
    }
}
impl Platform {
    fn metadata(&self, key: &str, language: &Option<Units>, max_context: f64) -> Option<Units> {
        Some(match key {
            "mobile" | "node" => units("0"),
            "local" => units(if self.tauri { "1" } else { "0" }),
            "version" => self.app_version.clone(),
            "majorversion" | "majorver" | "major" => self.app_version.split(|&u| u == 46).next()?.to_vec(),
            "language" | "locale" | "lang" => language.clone()?,
            "browserlanguage" | "browserlocale" | "browserlang" => self.browser_language.clone(),
            "imateapot" => units("\u{1fad6}"),
            "risutype" => units(if self.tauri { "local" } else { "web" }),
            "maxcontext" => number_string(max_context),
            _ => return None,
        })
    }
}

pub(super) fn metadata(c: &mut Call) -> Result<Out, String> {
    let data = data(c)?;
    let Some(key) = c.args.first() else { return Ok(Out::Preserve) };
    let lowered = String::from_utf16_lossy(&super::text::lower(key));
    if let Some(value) = data.platform.metadata(&lowered, &data.language, data.max_context) {
        return Ok(Out::Text(value));
    }
    if let Some(value) = model_metadata(data.model_info.as_ref(), &lowered)? {
        return Ok(value);
    }
    Ok(match lowered.as_str() {
        "language" | "locale" | "lang" => Out::Preserve,
        _ => Out::Text([&units("Error: ")[..], key, &units(" is not a valid metadata key.")].concat()),
    })
}

// --- hash picks, display and declare -----------------------------------------

// pickHashRand(historyCount + offset, chaId + (chat.id ?? '')).
fn hash_rand(c: &mut Call, data: &Data, call: &Invocation, offset: f64) -> Result<Option<f64>, String> {
    let Some(character) = &data.character else { return Ok(None) };
    let count = history_count(call.access.as_deref(), Some(character)).unwrap_or(0.0);
    pick_hash_rand(count + offset, &character.hash_word, c.env.budget).map(Some)
}
pub(super) fn pick(c: &mut Call) -> Result<Out, String> {
    let (data, call) = (data(c)?, invocation(c)?);
    match hash_rand(c, &data, &call, 0.0)? {
        Some(rand) => families::pick_from(c, rand),
        None => Ok(Out::Preserve),
    }
}
pub(super) fn rollp(c: &mut Call) -> Result<Out, String> {
    let (count, sides) = match families::dice_notation(c)? {
        Ok(notation) => notation,
        Err(out) => return Ok(out),
    };
    if count > 1_000_000.0 {
        return Err("budget".into());
    }
    let (data, call) = (data(c)?, invocation(c)?);
    let (mut total, mut i) = (0.0, 0.0);
    while i < count {
        c.env.budget.tick()?;
        let Some(rand) = hash_rand(c, &data, &call, i * 15.0)? else { return Ok(Out::Preserve) };
        total += (rand * sides).floor() + 1.0;
        i += 1.0;
    }
    Ok(Out::Text(number_string(total)))
}
pub(super) fn screenwidth(c: &mut Call) -> Result<Out, String> {
    text(&units(&data(c)?.viewport.0.to_string()))
}
pub(super) fn screenheight(c: &mut Call) -> Result<Out, String> {
    text(&units(&data(c)?.viewport.1.to_string()))
}
// matcherArg.var is null, so the write throws.
pub(super) fn declare(_: &mut Call) -> Result<Out, String> {
    Ok(Out::Preserve)
}

#[cfg(test)]
mod tests {
    use super::super::{json_parse, units, Json, Units};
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
