// A synchronous ir::stage::TextProcessor over the template engine. The caller captures the reads
// risuChatParser makes outside its input in a Snapshot. Registrations the snapshot cannot serve are declined.
//
// Each process() is one risuChatParser(text, arg) call on a fresh arg object. The Snapshot gives its consistantChar and
// tokenizeAccurate, the TextContext its chatID, role, runVar, rmVar, visualize and cbsConditions, and the CallArgs its
// historyAccess, currentTime and triggerId.
// `Date.now()` reads the processor's clock.
use super::{host, units, Units};
use rcbs::{JsStr, JsString};
use risunest_ir::clock::{Clock, LocalDate, System};
use risunest_ir::history::HistoryRef;
use risunest_ir::rng::Rng;
use risunest_ir::stage::{Chara, Effect, ScopedTextProcessor, StageError, TextContext, TextOutput, TextProcessor, TextScope};
use risunest_ir::{Budget as StageBudget, Text, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The values `risuChatParser` reads outside its input, captured before evaluation.
#[derive(Debug, Default)]
pub struct Snapshot {
    /// What `{{user}}` returns: `getUserName()`, or `username` when the caller sets `consistantChar`.
    pub user: Units,
    pub source: Source,
    /// `arg.consistantChar`: `{{user}}` reads `username` and `{{char}}` reads `botname`.
    pub consistant_char: bool,
    /// `arg.tokenizeAccurate`: `{{random}}` with choices takes the first one, still drawing `Math.random`, and
    /// `{{char}}` reads `bot` when no character is selected.
    pub tokenize_accurate: bool,
    /// Registry ids of the registrations whose host state the caller does not capture: a call to one declines as
    /// `declined:<id>` before its callback runs.
    pub declined: Vec<&'static str>,
}

/// What the registrations and the variables read.
#[derive(Debug)]
pub enum Source {
    Database(Box<Database>),
}
impl Default for Source {
    fn default() -> Self { Source::Database(Box::default()) }
}

/// `DBState.db` as the host registrations read it for `selectedCharID`.
#[derive(Debug, Default)]
pub struct Database {
    /// `db.characters[selectedCharID]`, or None when that index holds no character.
    pub character: Option<Character>,
    /// `getPersonaPrompt()`: the prompt of the persona the chat binds, else `db.personaPrompt`.
    pub persona_prompt: Units,
    /// `db.mainPrompt`, `db.jailbreak` and `db.globalNote`; None is undefined.
    pub main_prompt: Option<Units>,
    pub jailbreak: Option<Units>,
    pub global_note: Option<Units>,
    /// The `defaultText` of each `authornote` entry of `db.promptTemplate`, in template order.
    pub author_notes: Vec<Units>,
    /// `db.templateDefaultVariables`: `key=value` lines read after the character's own.
    pub template_default_variables: Units,
    /// `db.globalChatVariables`.
    pub global_variables: HashMap<Units, Units>,
    /// The `toggle_` variables that read `0` where `global_variables` and the chat hold none.
    pub zero_toggles: Arc<HashSet<Units>>,
    /// `db.aiModel` and `db.subModel`; None is undefined.
    pub model: Option<Units>,
    pub sub_model: Option<Units>,
    pub jailbreak_toggle: bool,
    pub max_context: f64,
    /// `CurrentTriggerIdStore`; None is null.
    pub trigger_id: Option<Units>,
    /// `window.innerWidth` and `window.innerHeight`.
    pub viewport: (u32, u32),
    /// `getModules()`, or `arg.modules` when the caller sets it: the conversation's modules in selection order.
    pub modules: Vec<Module>,
    /// `getModuleLorebooks()`, or `arg.moduleLorebooks`: the lorebooks of those modules in module order.
    pub module_lorebooks: Vec<AssetEntries>,
    /// `getModelInfo(db.aiModel)`, the model record as an object; None declines the registrations that read it.
    pub model_info: Option<Value>,
    /// `db.language`; None is undefined.
    pub language: Option<Units>,
    pub platform: Platform,
    /// Date's local time and the default locale's formats; None declines the registrations that read them.
    pub local_time: Option<LocalTime>,
}

/// An entry of `getModules()`.
#[derive(Debug)]
pub struct Module {
    /// `namespace`; `Value::Undefined` when unset.
    pub namespace: Value,
    /// `assets`, each entry `[name, path, ext]`; None is undefined.
    pub assets: Option<AssetEntries>,
}

/// The entries of an asset list or a lorebook.
#[derive(Debug)]
pub enum AssetEntries {
    Loaded(Vec<Value>),
    /// Entries that stay outside the snapshot until a registration lists them.
    Stored(Arc<dyn AssetReader>),
}

impl Default for AssetEntries {
    fn default() -> Self { Self::Loaded(Vec::new()) }
}

/// Reads an asset list or a lorebook outside the snapshot.
pub trait AssetReader: std::fmt::Debug + Send + Sync {
    /// Passes the entries to `visit` in stored order until it returns false.
    fn read(&self, visit: &mut dyn FnMut(&Value) -> bool) -> Result<(), StageError>;
}

/// What `{{metadata}}` reports about the running app. The parser registers `isMobile` as false.
#[derive(Debug, Default)]
pub struct Platform {
    /// `isTauri` of src/ts/platform.ts.
    pub tauri: bool,
    /// `appVer`.
    pub app_version: Units,
    /// `navigator.language`.
    pub browser_language: Units,
}

/// Date's local time zone and the default locale's `toLocaleTimeString()` and `toLocaleDateString()`.
#[derive(Debug, Default, Clone)]
pub struct LocalTime {
    pub zone: TimeZone,
    /// None when the format reads more than the local fields; `{{messagetime}}` then declines.
    pub time_format: Option<LocalePattern>,
    /// None likewise for `{{messagedate}}`.
    pub date_format: Option<LocalePattern>,
}

/// The offsets Date's local getters add to an instant: each `(start, offset)` holds from its start until the next
/// one, in milliseconds, up to `end`. An instant outside `[transitions[0].0, end)` declines.
#[derive(Debug, Default, Clone)]
pub struct TimeZone {
    pub transitions: Vec<(f64, f64)>,
    pub end: f64,
}

/// A locale string filled from the local fields of a Date.
#[derive(Debug, Default, Clone)]
pub struct LocalePattern {
    pub parts: Vec<LocalePart>,
    /// The hour text for each local hour 0 to 23, and the day period text likewise.
    pub hours: Vec<Units>,
    pub day_periods: Vec<Units>,
}

#[derive(Debug, Clone)]
pub enum LocalePart {
    Literal(Units),
    /// The four-digit year.
    Year,
    /// The month 1 to 12, with a leading zero below 10 when `two_digit`.
    Month { two_digit: bool },
    Day { two_digit: bool },
    /// `hours[hour]`.
    Hour,
    Minute { two_digit: bool },
    Second { two_digit: bool },
    /// `day_periods[hour]`.
    DayPeriod,
}

/// The risuChatParser arg fields of one call beyond those of the TextContext.
#[derive(Debug, Default)]
pub struct CallArgs {
    /// `historyAccess`: the prepared history the call reads in place of the loaded conversation.
    pub history_access: Option<HistoryAccess>,
    /// `currentTime`: read in place of `Date.now()`; once set, `{{trigger_id}}` reads `trigger_id`.
    pub current_time: Option<f64>,
    /// `triggerId`; None is undefined or null.
    pub trigger_id: Option<Units>,
}

/// A `createCbsHistoryAccess` input: rows outside the prepared ones throw `CbsHistoryAccessError` out of the
/// parse, which declines as `history-unprepared`.
#[derive(Debug, Default)]
pub struct HistoryAccess {
    /// The complete conversation, of which a parse reads each message when it names one. It needs no prepared rows.
    pub source: Option<HistoryRef>,
    pub length: usize,
    /// `rows`: absolute index and message.
    pub rows: Vec<(usize, Value)>,
    /// `complete`: every message, when prepared.
    pub complete: Option<HistoryRows>,
    /// `searches`: the messages `previous(role, before, count)` returns.
    pub searches: Vec<HistorySearch>,
}

impl HistoryAccess {
    pub fn reading(source: HistoryRef) -> Self { Self { length: source.len(), source: Some(source), ..Self::default() } }
}

/// Messages in the form the registrations read. Collecting them one at a time keeps a long history from being held twice.
#[derive(Default)]
pub struct HistoryRows(pub(super) Vec<Arc<host::Row>>);
impl HistoryRows {
    pub fn push(&mut self, message: &Value) { self.0.push(host::row(message)); }
}
impl<'a> FromIterator<&'a Value> for HistoryRows {
    fn from_iter<I: IntoIterator<Item = &'a Value>>(messages: I) -> Self { Self(messages.into_iter().map(host::row).collect()) }
}
impl std::fmt::Debug for HistoryRows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "HistoryRows({})", self.0.len()) }
}

/// What a parse reads of a [`HistoryAccess`]: the message count, every message, or messages by absolute index. A search
/// back from a message reads up to the one it finds in a [`HistoryAccess::source`], else everything before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryRead { Count, All, Rows(std::ops::Range<usize>) }

#[derive(Debug)]
pub struct HistorySearch {
    pub role: Units,
    pub before: i64,
    pub count: i64,
    pub rows: Vec<Value>,
}

/// A character with its open conversation.
#[derive(Debug, Default)]
pub struct Character {
    /// `chaId`.
    pub id: Units,
    pub name: Units,
    pub nickname: Units,
    /// `personality`, `desc`, `scenario` and `exampleMessage`; None is undefined.
    pub personality: Option<Units>,
    pub description: Option<Units>,
    pub scenario: Option<Units>,
    pub example_message: Option<Units>,
    /// `firstMessage`; None is undefined.
    pub first_message: Option<Units>,
    pub alternate_greetings: Vec<Units>,
    /// `defaultVariables`: `key=value` lines.
    pub default_variables: Units,
    /// `globalLore ?? []`, of `arg.chara` when the caller sets a character there.
    pub global_lore: AssetEntries,
    /// `emotionImages` and `additionalAssets`, each entry `[name, path, ...]`; None is undefined.
    pub emotion_images: Option<AssetEntries>,
    pub additional_assets: Option<AssetEntries>,
    /// `prebuiltAssetCommand`, as its truthiness.
    pub prebuilt_asset_command: bool,
    /// `prebuiltAssetExclude`; None is undefined or null.
    pub prebuilt_asset_exclude: Option<Vec<Value>>,
    /// The conversation the history registrations read: `chats[chatPage]`, or while a send builds from a history
    /// window without a history access, the window's chat that `resolveHistoryWindowChat` returns.
    pub chat: Chat,
}

/// A conversation with complete history or a loaded suffix.
#[derive(Debug, Default)]
pub struct Chat {
    /// `id`; None is undefined.
    pub id: Option<Units>,
    /// `fmIndex`: -1 for `firstMessage`, else the alternate greeting it selects.
    pub first_message_index: f64,
    /// The effective author note; None is undefined.
    pub note: Option<Value>,
    /// `scriptstate['$' + key]` read as text for every key whose stored value is neither null nor undefined.
    pub variables: HashMap<Units, Units>,
    /// Keys whose stored value reads as empty text, for a caller that leaves them out of `variables`.
    pub unreadable_variables: HashSet<Units>,
    /// `GLGlobalVariables`.
    pub local_variables: HashMap<Units, Units>,
    /// `message`, each row an object in its stored property order. A row that is not an object reads as one without
    /// fields, and its `role` and `data` read as text where a registration reads them as text.
    pub messages: Vec<Value>,
    /// The logical message list, including any edits captured before this processor was created.
    pub history_source: Option<HistoryRef>,
    /// `localLore ?? []`.
    pub local_lore: AssetEntries,
    /// `getHistoryWindowStart(chat)`: the absolute index of `messages[0]`; None for a chat without a window.
    pub window_start: Option<usize>,
}

/// The UTF-16 units of `text`, through the UTF-8 fast path when the text has one.
pub fn text_units(text: &Text) -> Units {
    match text.as_unicode() {
        Some(value) => value.encode_utf16().collect(),
        None => text.units().collect(),
    }
}

/// `units` as a stage `Text`, stored as UTF-8 unless it holds an isolated surrogate.
pub fn units_text(units: &[u16], budget: &StageBudget) -> Result<Text, risunest_ir::Error> {
    match String::from_utf16(units) {
        Ok(value) => Text::from_str(&value, budget),
        Err(_) => Text::from_units(units, budget),
    }
}

/// Evaluates CBS natively against a [`Snapshot`], drawing `Math.random` from `rng`. Every registration the snapshot
/// cannot serve is `StageError::Unsupported` with the engine's reason, and the caller runs the product parser
/// instead; a declined call keeps none of its writes. `setChatVar` calls come back as one effect for each variable, with
/// its last value, in the order of the first writes.
#[derive(Clone)]
pub struct Processor<R> {
    host: host::Host,
    tokenize_accurate: bool,
    rng: R,
}

impl<R: Rng + Send> Processor<R> {
    pub fn new(snapshot: Snapshot, rng: R) -> Self {
        Self::with_clock(snapshot, rng, Arc::new(System))
    }
    /// [`Processor::new`] with `Date.now()` read from `clock`.
    pub fn with_clock(snapshot: Snapshot, rng: R, clock: Arc<dyn Clock + Send + Sync>) -> Self {
        let Snapshot { user, source, consistant_char, tokenize_accurate, declined } = snapshot;
        let user = if consistant_char { units("username") } else { user };
        let Source::Database(database) = source;
        Self { host: host::host(*database, user, consistant_char, declined, clock), tokenize_accurate, rng }
    }
    /// The page can supply the current row's exact localized strings, including dates outside the zone capture.
    pub fn set_message_locale(&mut self, timestamp: f64, date: Units, time: Units) {
        self.host.message_locale = Some((timestamp, date, time));
    }

    /// Observe chat variable keys, including missing ones. A global variable has no chat key.
    pub fn observe_variables(&mut self, observe: impl Fn(Option<&[u16]>) + Send + Sync + 'static) {
        self.host.variable_observer = Some(Arc::new(observe));
    }

    /// Observe the reads of every history access set after this, whether or not its rows were prepared.
    pub fn observe_history(&mut self, observe: impl Fn(HistoryRead) + Send + Sync + 'static) {
        self.host.history_observer = Some(Arc::new(observe));
    }

    pub fn rng(&self) -> &R {
        &self.rng
    }
    /// `Math.random` calls the processor has made.
    pub fn draws(&self) -> usize {
        self.host.draws
    }
    /// The [`CallArgs`] of every following call.
    pub fn set_call(&mut self, call: CallArgs) { host::set_call(&mut self.host, call); }

    pub fn history_source(&self, budget: &StageBudget) -> Result<Option<HistoryRef>, StageError> {
        self.host.logical.as_ref().map(|history| history.as_source(budget)).transpose()
    }
}

// The engine's reason as a stage error: limits and cancellation keep their meaning, every other reason is a decline.
pub(super) fn stage_error(reason: String) -> StageError {
    match reason.as_str() {
        "cancelled" => StageError::Cancelled,
        "budget" => StageError::Limit(Cow::Borrowed("work")),
        "output-limit" => StageError::Limit(Cow::Borrowed("text-units")),
        _ => match (reason.strip_prefix("limit:"), reason.strip_prefix("invalid:")) {
            (Some(name), _) => StageError::Limit(Cow::Owned(name.to_owned())),
            (_, Some(name)) => StageError::Invalid(Cow::Owned(name.to_owned())),
            _ => StageError::Unsupported(Cow::Owned(reason)),
        },
    }
}

struct ScopeBridge<'scope, 'budget> {
    scope: TextScope<'scope>,
    budget: &'budget StageBudget,
    failure: Option<StageError>,
}
impl ScopeBridge<'_, '_> {
    fn result<T>(&mut self, result: Result<T, StageError>) -> Result<T, String> {
        result.map_err(|error| {
            self.failure = Some(error);
            "scoped-variable".to_owned()
        })
    }
}
// `Number(value)`: an array or object converts through its string form, and `None` is a conversion that throws.
fn js_number(value: &Value, budget: &StageBudget) -> Result<Option<f64>, StageError> {
    Ok(Some(match value {
        Value::Undefined => f64::NAN,
        Value::Null => 0.0,
        Value::Bool(value) => f64::from(u8::from(*value)),
        Value::Number(value) => *value,
        other => match other.to_text(budget) {
            Ok(text) => risunest_ir::num::to_number(&text, budget)?,
            Err(risunest_ir::Error::Type { .. }) => return Ok(None),
            Err(error) => return Err(error.into()),
        },
    }))
}
impl host::Scope for ScopeBridge<'_, '_> {
    fn get(&mut self, key: &[u16]) -> Result<host::ChatVar, String> {
        let result = (|| {
            let key = units_text(key, self.budget)?;
            Ok(match self.scope.variables.get_value(Some(&key), self.budget)? {
                Value::Text(text) => host::ChatVar::Text(text_units(&text)),
                other => {
                    let holds_var = matches!(other, Value::Object(_))
                        && other.get(b"var", self.budget)?.is_some_and(|v| !matches!(v, Value::Undefined | Value::Null));
                    host::ChatVar::Other { truthy: other.truthy(), holds_var }
                }
            })
        })();
        self.result(result)
    }
    fn number(&mut self, key: &[u16]) -> Result<Option<f64>, String> {
        let result = (|| {
            let key = units_text(key, self.budget)?;
            js_number(&self.scope.variables.get_value(Some(&key), self.budget)?, self.budget)
        })();
        self.result(result)
    }
    fn text(&mut self, key: &[u16]) -> Result<Option<Units>, String> {
        let result = (|| {
            let key = units_text(key, self.budget)?;
            match self.scope.variables.get_value(Some(&key), self.budget)?.to_text(self.budget) {
                Ok(text) => Ok(Some(text_units(&text))),
                Err(risunest_ir::Error::Type { .. }) => Ok(None),
                Err(error) => Err(error.into()),
            }
        })();
        self.result(result)
    }
    fn set(&mut self, key: &[u16], value: Option<&[u16]>) -> Result<(), String> {
        let result = (|| {
            let key = units_text(key, self.budget)?;
            let value = value.map(|value| units_text(value, self.budget)).transpose()?;
            self.scope.variables.set(Some(&key), value.as_ref(), self.budget)
        })();
        self.result(result)
    }
    fn trigger_id(&self) -> Option<Units> { self.scope.trigger_id.map(text_units) }
}

impl<R: Rng + Send> Processor<R> {
    fn process_bound(&mut self, input: &Text, context: &TextContext, budget: &StageBudget, scope: Option<&mut dyn host::Scope>)
        -> Result<TextOutput, StageError> {
        budget.check()?;
        self.host.index = context.chat_index;
        self.host.flags = host::Flags {
            run_var: context.run_var,
            rm_var: context.rm_var,
            first_message: context.conditions.first_message == Some(true),
            role: context.role.as_ref().map(text_units),
            chat_role: context.conditions.chat_role.as_ref().map(text_units),
            chara_name: match &context.chara {
                Chara::Name(name) if name.len_units() != 0 => Some(text_units(name)),
                _ => None,
            },
            ..std::mem::take(&mut self.host.flags)
        };
        let converted;
        let source = match input.as_unicode() {
            Some(text) => JsStr::from_str(text),
            None => {
                converted = JsString::from_utf16(&text_units(input));
                &converted
            }
        };
        let mode = host::Mode { visualize: context.visualize, tokenize_accurate: self.tokenize_accurate };
        let output = host::render(&mut self.host, source, mode, &mut self.rng, scope, budget).and_then(|output| {
            let text = rendered_text(&output, budget)?;
            let mut effects = Vec::new();
            for (name, value) in host::writes(&self.host) {
                let value = match value {
                    Some(value) => Value::Text(units_text(value, budget)?),
                    None => Value::Undefined,
                };
                effects.push(Effect::ChatVariable { name: units_text(name, budget)?, value });
            }
            Ok(TextOutput { text, effects })
        });
        host::finish(&mut self.host, output.is_ok());
        output
    }
}

fn rendered_text(output: &JsStr, budget: &StageBudget) -> Result<Text, risunest_ir::Error> {
    match output.as_str() {
        Some(text) => Text::from_str(text, budget),
        None => Text::from_units(&output.to_utf16(), budget),
    }
}

/// Direct arithmetic over the processor's snapshot, without parsing the expression as CBS again.
pub trait Calculator {
    /// `None` is the undefined result whose `toString()` throws.
    fn calc_string(&mut self, expression: &[u16], budget: &StageBudget) -> Result<Option<Text>, StageError>;
}

impl<R: Rng + Send> Calculator for Processor<R> {
    fn calc_string(&mut self, expression: &[u16], budget: &StageBudget) -> Result<Option<Text>, StageError> {
        // The expression as a text the engine inserts and does not parse. A result without `toString()` keeps the tag.
        let user = std::mem::replace(&mut self.host.user, expression.to_vec());
        let mode = host::Mode { visualize: false, tokenize_accurate: false };
        let output = host::render(&mut self.host, JsStr::from_str("{{? {{user}}}}"), mode, &mut self.rng, None, budget);
        self.host.user = user;
        let output = output?;
        Ok(if output.as_bytes().starts_with(b"{{? ") { None } else { Some(rendered_text(&output, budget)?) })
    }
}

impl<R: Rng + Send> ScopedTextProcessor for Processor<R> {
    fn process_scoped(&mut self, input: &Text, context: &TextContext, scope: TextScope<'_>, budget: &StageBudget)
        -> Result<Text, StageError> {
        let mut bridge = ScopeBridge { scope, budget, failure: None };
        let result = self.process_bound(input, context, budget, Some(&mut bridge));
        match bridge.failure {
            Some(error) => Err(error),
            None => result.map(|output| output.text),
        }
    }

    fn local_date(&self) -> Option<&dyn LocalDate> { Some(&self.host) }
}

impl<R: Rng + Send> TextProcessor for Processor<R> {
    fn process(&mut self, input: &Text, context: &TextContext, budget: &StageBudget) -> Result<TextOutput, StageError> {
        self.process_bound(input, context, budget, None)
    }

    // setChatVar stores the value; a later getChatVar reads its string, or the default once it is null or undefined.
    fn apply(&mut self, effect: &Effect, budget: &StageBudget) -> Result<(), StageError> {
        match effect {
            Effect::ChatVariable { name, value } => {
                let key = text_units(name);
                self.host.unreadable.remove(&key);
                match value {
                    Value::Undefined | Value::Null => {
                        self.host.variables.remove(&key);
                    }
                    other => {
                        let text = other.to_text(budget)?;
                        self.host.variables.insert(key, text_units(&text));
                    }
                }
                Ok(())
            }
            Effect::ChatField { field, value } if field.equals_ascii(b"note") => {
                host::apply_note(&mut self.host, value, budget)
            }
            // These stored memory fields are not CBS input.
            Effect::ChatField { field, .. } if [b"lastMemory".as_slice(), b"supaMemoryData", b"hypaV3Data", b"hypaV2Data"]
                .iter().any(|name| field.equals_ascii(name)) => Ok(()),
            Effect::Message(edit) => {
                host::apply_message(&mut self.host, edit, budget)
            }
            Effect::ObservedHistory { source } => {
                budget.check()?;
                self.host.logical = Some(Arc::new(risunest_records::history::History::new(source.clone())));
                Ok(())
            }
            Effect::CharacterValue { field, value } if field.equals_ascii(b"desc") || field.equals_ascii(b"globalLore") => {
                host::apply_character_value(&mut self.host, field.equals_ascii(b"desc"), value, budget)
            }
            // No registration reads the character's global note replacement.
            Effect::CharacterValue { field, .. } if field.equals_ascii(b"replaceGlobalNote") => Ok(()),
            // Lua's character setters write the stored character, which a later parse reads.
            Effect::CharacterField { field, value } if field.equals_ascii(b"desc") => {
                host::apply_character_value(&mut self.host, true, &Value::Text(value.copy(budget)?), budget)
            }
            Effect::CharacterField { field, value } if field.equals_ascii(b"name") || field.equals_ascii(b"firstMessage") => {
                host::apply_character_text(&mut self.host, field.equals_ascii(b"name"), &text_units(value), budget)
            }
            // No registration reads the background embedding.
            Effect::CharacterField { field, .. } if field.equals_ascii(b"backgroundHTML") => Ok(()),
            Effect::ChatField { field, value } if field.equals_ascii(b"localLore") => {
                host::apply_local_lore(&mut self.host, value, budget)
            }
            Effect::PersonaPrompt { value } => {
                host::apply_persona_prompt(&mut self.host, value, budget)
            }
            // Global reads take the chat's own value unless it is empty or 'null'.
            Effect::GlobalVariables { shared, own } => {
                let mut globals = HashMap::new();
                for (values, local) in [(shared, false), (own, true)] {
                    for (key, value) in values.stored_fields() {
                        budget.work(key.len_units().saturating_add(1))?;
                        let Some(value) = value.stored_text(budget)?.as_ref().map(text_units) else { continue };
                        if !local || !value.is_empty() && value != units("null") { globals.insert(text_units(key), value); }
                    }
                }
                self.host.globals = globals;
                Ok(())
            }
            _ => Err(StageError::Unsupported(Cow::Borrowed("effect"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::chat::MessageRole;
    use risunest_ir::history::{HistorySource, Projection};
    use risunest_ir::rng::Tape;
    use risunest_ir::stage::{MessageEdit, TextVariables};
    use risunest_ir::OwnedVec;
    use risunest_ir::Limits;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn limits() -> Limits {
        Limits { max_owned_bytes: 1 << 26, max_json_bytes: 1 << 20, max_text_units: 1 << 20, max_values: 1 << 16, max_depth: 64, max_work: 1 << 24 }
    }
    fn budget(limits: Limits) -> (StageBudget, Arc<AtomicBool>) {
        let cancel = Arc::new(AtomicBool::new(false));
        (StageBudget::new(limits, cancel.clone()).unwrap(), cancel)
    }
    fn units(s: &str) -> Units {
        s.encode_utf16().collect()
    }
    fn lossy(text: &Text) -> String { String::from_utf16_lossy(&text_units(text)) }
    fn pairs(pairs: &[(&str, &str)]) -> HashMap<Units, Units> {
        pairs.iter().map(|(k, v)| (units(k), units(v))).collect()
    }
    fn snapshot() -> Snapshot {
        let chat = Chat { variables: pairs(&[("score", "7"), ("name", "equal")]), ..Chat::default() };
        let character = Character { default_variables: units("score=1"), chat, ..Character::default() };
        let database = Database { character: Some(character), global_variables: pairs(&[("toggle_demo", "1")]),
            zero_toggles: Arc::new(["toggle_demo", "toggle_unset"].map(units).into()), ..Database::default() };
        Snapshot { user: units("Synthetic"), source: Source::Database(Box::new(database)), ..Snapshot::default() }
    }
    // The input comes from its own budget so that `budget` bounds only the evaluation and its output.
    fn process(p: &mut Processor<Tape>, text: &str, context: &TextContext, budget: &StageBudget) -> Result<String, StageError> {
        let input = Text::from_str(text, &self::budget(limits()).0).unwrap();
        let output = p.process(&input, context, budget)?;
        assert!(output.effects.is_empty());
        Ok(String::from_utf16(&text_units(&output.text)).unwrap())
    }

    #[test]
    fn reads_the_snapshot_and_the_injected_random_source() {
        let (b, _) = budget(limits());
        let mut p = Processor::new(snapshot(), Tape::new(vec![0.75, 0.1]));
        let context = TextContext { chat_index: 4, ..TextContext::default() };
        let text = "{{user}}/{{chatindex}}/{{getvar::score}}/{{getvar::missing}}/{{#when::toggle::demo}}on{{/when}}/{{random::a::b}}/{{random::a::b}}";
        assert_eq!(process(&mut p, text, &context, &b).unwrap(), "Synthetic/4/7/null/on/b/a");
        assert_eq!((p.draws(), p.rng().consumed()), (2, 2));
        assert_eq!(process(&mut p, "{{random}}", &context, &b), Err(StageError::Limit("rng-tape".into())));
        // A toggle without a value reads what its definition gives.
        let text = "{{getglobalvar::toggle_demo}}/{{getglobalvar::toggle_unset}}/{{getglobalvar::toggle_text}}/{{calc::@toggle_unset+1}}";
        assert_eq!(process(&mut p, text, &context, &b).unwrap(), "1/0/null/1");
    }

    #[test]
    fn applied_writes_feed_later_reads() {
        let (b, _) = budget(limits());
        let mut p = Processor::new(snapshot(), Tape::new(Vec::new()));
        let context = TextContext::default();
        let set = |name: &str, value: Value| Effect::ChatVariable { name: Text::from_str(name, &b).unwrap(), value };
        p.apply(&set("score", Value::Text(Text::from_str("9", &b).unwrap())), &b).unwrap();
        p.apply(&set("fresh", Value::Number(1.5)), &b).unwrap();
        assert_eq!(process(&mut p, "{{getvar::score}}/{{getvar::fresh}}", &context, &b).unwrap(), "9/1.5");
        p.apply(&set("score", Value::Undefined), &b).unwrap();
        p.apply(&set("fresh", Value::Null), &b).unwrap();
        assert_eq!(process(&mut p, "{{getvar::score}}/{{getvar::fresh}}", &context, &b).unwrap(), "1/null");
    }

    #[test]
    fn case_mapping_follows_the_root_locale() {
        let (b, _) = budget(limits());
        let mut p = Processor::new(snapshot(), Tape::new(Vec::new()));
        let context = TextContext::default();
        // Root mapping handles I, Unicode 17 capitalization, and final sigma context.
        for (text, expected) in [("{{lower::I}}", "i"), ("{{LOWER::I}}", "i"), ("{{upper::abc}}", "ABC"), ("{{capitalize::hello}}", "Hello"),
            ("{{upper::\u{10d0}}}", "\u{1c90}"), ("{{lower::\u{c9}\u{3a3}}}", "\u{e9}\u{3c2}"), ("{{capitalize::\u{10d0}a}}", "\u{1c90}a"),
            ("{{capitalize::h\u{10d0}}}", "H\u{10d0}"), ("{{capitalize::\u{a7d3}}}", "\u{a7d2}"), ("{{upper::a\u{a7d3}}}", "A\u{a7d2}"),
            ("{{lower::\u{391}\u{1acf}\u{3a3}}}", "\u{3b1}\u{1acf}\u{3c2}")] {
            assert_eq!(process(&mut p, text, &context, &b).unwrap(), expected, "{text}");
        }
    }

    fn database() -> Snapshot {
        let chat = Chat { variables: pairs(&[("mood", "calm")]), ..Chat::default() };
        let character = Character { id: units("syn"), name: units("Aster"), default_variables: units("level=1"), chat, ..Character::default() };
        let database = Database { character: Some(character), ..Database::default() };
        Snapshot { user: units("Mina"), source: Source::Database(Box::new(database)), ..Snapshot::default() }
    }

    #[test]
    fn database_writes_return_as_effects_and_a_declined_call_keeps_none() {
        let (b, _) = budget(limits());
        let input = |text: &str| Text::from_str(text, &b).unwrap();
        let run = TextContext { run_var: true, ..TextContext::default() };
        let mut p = Processor::new(Snapshot { declined: vec!["screenwidth"], ..database() }, Tape::new(Vec::new()));
        let output = p.process(&input("{{setvar::mood::glad}}{{addvar::level::2}}{{setvar::mood::sad}}{{getvar::mood}}{{getvar::level}}"), &run, &b).unwrap();
        assert_eq!(output.text.as_unicode(), Some("sad3"));
        let effects: Vec<(String, String)> = output
            .effects
            .iter()
            .map(|effect| match effect {
                Effect::ChatVariable { name, value: Value::Text(value) } => (name.as_unicode().unwrap().to_owned(), value.as_unicode().unwrap().to_owned()),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(effects, [("mood".to_owned(), "sad".to_owned()), ("level".to_owned(), "3".to_owned())]);
        let declined = p.process(&input("{{setvar::mood::lost}}{{setvar::mood::gone}}{{screenwidth}}"), &run, &b);
        assert_eq!(declined.unwrap_err(), StageError::Unsupported("declined:screenwidth".into()));
        let output = p.process(&input("{{getvar::mood}}{{getvar::level}}"), &TextContext::default(), &b).unwrap();
        assert_eq!((output.text.as_unicode(), output.effects.len()), (Some("sad3"), 0));
    }

    #[test]
    fn declined_calls_spend_their_work_and_cannot_repeat_past_the_limit() {
        let (input_budget, _) = budget(limits());
        let input = Text::from_str("{{screenwidth}}", &input_budget).unwrap();
        let (small, _) = budget(Limits { max_work: 64, ..limits() });
        let mut p = Processor::new(Snapshot { declined: vec!["screenwidth"], ..database() }, Tape::new(Vec::new()));
        let context = TextContext::default();
        assert_eq!(p.process(&input, &context, &small).unwrap_err(), StageError::Unsupported("declined:screenwidth".into()));
        let exhausted = (0..64).map(|_| p.process(&input, &context, &small).unwrap_err())
            .find(|error| *error == StageError::Limit("work".into()));
        assert_eq!(exhausted, Some(StageError::Limit("work".into())));
        assert_eq!(small.work(1), Err(risunest_ir::Error::Limit("work")));

        // Enough preceding input to reach a full batch before the failed registration.
        let long = Text::from_str(&format!("{}{{{{screenwidth}}}}", "{{user}}".repeat(512)), &input_budget).unwrap();
        let (small, _) = budget(Limits { max_work: 64, ..limits() });
        assert_eq!(p.process(&long, &context, &small).unwrap_err(), StageError::Limit("work".into()));
        assert_eq!(small.work(1), Err(risunest_ir::Error::Limit("work")));
    }

    #[test]
    fn a_variable_getchatvar_cannot_read_reads_as_empty_text_until_a_kept_write_replaces_it() {
        let (b, _) = budget(limits());
        let input = |text: &str| Text::from_str(text, &b).unwrap();
        let run = TextContext { run_var: true, ..TextContext::default() };
        let unreadable = || {
            let mut snapshot = Snapshot { declined: vec!["screenwidth"], ..database() };
            let Source::Database(database) = &mut snapshot.source;
            database.character.as_mut().unwrap().chat.unreadable_variables = [units("odd")].into_iter().collect();
            snapshot
        };
        // The stored value is an object, which reads as empty text: no default applies to it.
        for (text, expected) in [("[{{getvar::odd}}]", "[]"), ("[{{#when::var::odd}}T{{/when}}]", "[]"),
            ("{{addvar::odd::1}}{{getvar::odd}}", "1"), ("{{setdefaultvar::odd::d}}{{getvar::odd}}", "d")] {
            let mut p = Processor::new(unreadable(), Tape::new(Vec::new()));
            assert_eq!(p.process(&input(text), &run, &b).unwrap().text.as_unicode(), Some(expected), "{text}");
        }
        let mut p = Processor::new(unreadable(), Tape::new(Vec::new()));
        assert_eq!(p.process(&input("{{getvar::mood}}{{getvar::level}}"), &run, &b).unwrap().text.as_unicode(), Some("calm1"));
        // A declined call restores the value it replaced, which reads as empty text again.
        let failed = p.process(&input("{{setvar::odd::v}}{{screenwidth}}"), &run, &b);
        assert_eq!(failed.unwrap_err(), StageError::Unsupported("declined:screenwidth".into()));
        assert_eq!(p.process(&input("[{{getvar::odd}}]"), &run, &b).unwrap().text.as_unicode(), Some("[]"));
        assert_eq!(p.process(&input("{{setvar::odd::v}}{{getvar::odd}}"), &run, &b).unwrap().text.as_unicode(), Some("v"));
        assert_eq!(p.process(&input("{{getvar::odd}}"), &run, &b).unwrap().text.as_unicode(), Some("v"));
        let mut applied = Processor::new(unreadable(), Tape::new(Vec::new()));
        applied.apply(&Effect::ChatVariable { name: input("odd"), value: Value::Text(input("w")) }, &b).unwrap();
        assert_eq!(applied.process(&input("{{getvar::odd}}"), &TextContext::default(), &b).unwrap().text.as_unicode(), Some("w"));
    }

    #[test]
    fn a_declined_registration_declines_by_id_under_every_key_and_keeps_no_writes() {
        let (b, _) = budget(limits());
        let input = |text: &str| Text::from_str(text, &b).unwrap();
        let run = TextContext { run_var: true, ..TextContext::default() };
        let mut source = database();
        let Source::Database(db) = &mut source.source;
        db.character.as_mut().unwrap().description = Some(units("{{screenwidth}}"));
        let mut p = Processor::new(Snapshot { declined: vec!["screenwidth"], ..source }, Tape::new(Vec::new()));
        for (text, id) in [("{{setvar::mood::lost}}{{screenwidth}}", "screenwidth"), ("{{description}}", "screenwidth")] {
            assert_eq!(p.process(&input(text), &run, &b).unwrap_err(), StageError::Unsupported(format!("declined:{id}").into()), "{text}");
        }
        let output = p.process(&input("{{getvar::mood}}/{{screenheight}}"), &TextContext::default(), &b).unwrap();
        assert_eq!((output.text.as_unicode(), output.effects.len()), (Some("calm/0"), 0));
    }

    struct Variables<'a> {
        base: &'a HashMap<Units, Units>,
        // Unwritten keys whose value is not a string, as JSON.
        raw: &'a [(&'a str, &'a str)],
        writes: OwnedVec<(Option<Text>, Option<Text>)>,
        failure: Option<StageError>,
    }
    impl<'a> Variables<'a> {
        fn new(base: &'a HashMap<Units, Units>, budget: &StageBudget) -> Self {
            Self { base, raw: &[], writes: OwnedVec::new(budget).unwrap(), failure: None }
        }
    }
    impl TextVariables for Variables<'_> {
        fn get_value(&mut self, key: Option<&Text>, budget: &StageBudget) -> Result<Value, StageError> {
            let name = key.map(text_units).unwrap_or_else(|| units("undefined"));
            let written = self.writes.as_slice().iter().any(|(key, _)| key.as_ref().map(text_units).as_ref() == Some(&name));
            match self.raw.iter().find(|(key, _)| units(key) == name) {
                Some((_, json)) if !written => Ok(risunest_ir::parse_json(json, budget)?),
                _ => self.get(key, budget).map(Value::Text),
            }
        }
        fn get(&mut self, key: Option<&Text>, budget: &StageBudget) -> Result<Text, StageError> {
            if let Some(error) = self.failure.take() { return Err(error); }
            let key = key.map(text_units).unwrap_or_else(|| units("undefined"));
            for (name, value) in self.writes.as_slice().iter().rev() {
                budget.work(1)?;
                if name.as_ref().map(text_units).unwrap_or_else(|| units("undefined")) == key {
                    return Ok(match value { Some(value) => value.copy(budget)?, None => Text::from_str("null", budget)? });
                }
            }
            Ok(units_text(self.base.get(&key).map(Vec::as_slice).unwrap_or(&units("null")), budget)?)
        }
        fn set(&mut self, key: Option<&Text>, value: Option<&Text>, budget: &StageBudget) -> Result<(), StageError> {
            if let Some(error) = self.failure.take() { return Err(error); }
            let key = key.map(|key| key.copy(budget)).transpose()?;
            let value = value.map(|value| value.copy(budget)).transpose()?;
            self.writes.push((key, value))?;
            Ok(())
        }
    }

    #[test]
    fn scoped_variables_reach_writers_conditions_functions_and_host_reparse() {
        let (b, _) = budget(limits());
        let mut source = database();
        let Source::Database(db) = &mut source.source;
        db.character.as_mut().unwrap().description = Some(units("D{{setvar::inside::yes}}{{getvar::mood}}/{{triggerid}}"));
        db.trigger_id = Some(units("outer"));
        let mut p = Processor::new(source, Tape::new(Vec::new()));
        let base = pairs(&[("mood", "bound"), ("level", "40")]);
        let mut vars = Variables::new(&base, &b);
        let id = Text::from_str("inner", &b).unwrap();
        let input = Text::from_str(concat!("{{setvar::mood::local}}{{addvar::level::2}}{{setdefaultvar::new::x}}",
            "{{#when::mood::vis::local}}Y{{:else}}N{{/when}}|{{getvar::level}}|{{calc::$level}}|{{description}}|",
            "{{#func f}}{{getvar::new}}/{{triggerid}}{{/func}}{{call::f}}"), &b).unwrap();
        let run = TextContext { run_var: true, ..TextContext::default() };
        let output = (&mut p as &mut dyn ScopedTextProcessor).process_scoped(&input, &run,
            TextScope { variables: &mut vars, trigger_id: Some(&id) }, &b).unwrap();
        assert_eq!(output.as_unicode(), Some("Y|42|42|Dlocal/inner|x/inner"));
        assert_eq!(vars.writes.as_slice().len(), 4);
        assert_eq!(base.get(&units("mood")), Some(&units("bound")));
        assert_eq!(process(&mut p, "{{getvar::mood}}|{{getvar::inside}}|{{triggerid}}", &TextContext::default(), &b).unwrap(), "calm|null|outer");
        let output = p.process_scoped(&Text::from_str("{{triggerid}}", &b).unwrap(), &run,
            TextScope { variables: &mut vars, trigger_id: None }, &b).unwrap();
        assert_eq!(output.as_unicode(), Some("null"));
        let empty = pairs(&[("mood", "")]);
        let mut vars = Variables::new(&empty, &b);
        let output = p.process_scoped(&Text::from_str("{{#when::var::mood}}stored{{:else}}empty{{/when}}", &b).unwrap(), &run,
            TextScope { variables: &mut vars, trigger_id: None }, &b).unwrap();
        assert_eq!(output.as_unicode(), Some("empty"));
    }

    // Each reader of `getChatVar` converts a value the scope keeps as written its own way.
    #[test]
    fn scoped_non_string_values_follow_each_reader() {
        let (b, _) = budget(limits());
        let base = pairs(&[]);
        let raw = [("one", "1"), ("zero", "0"), ("yes", "true"), ("no", "false"), ("pair", "[3,4]"), ("single", "[5]"), ("obj", r#"{"k":"v"}"#),
            ("forced", r#"{"text":"t","var":{"x":"1"}}"#), ("unforced", r#"{"text":"t","var":null}"#), ("odd", r#"{"toString":"x"}"#)];
        let mut p = Processor::new(database(), Tape::new(Vec::new()));
        let t = |s| Text::from_str(s, &b).unwrap();
        p.apply(&Effect::ChatField { field: t("note"), value: Value::Text(t("{{getvar::one}}")) }, &b).unwrap();
        let run = TextContext { run_var: true, ..TextContext::default() };
        let mut eval = |source: &str| {
            let mut vars = Variables { raw: &raw, ..Variables::new(&base, &b) };
            let output = p.process_scoped(&Text::from_str(source, &b).unwrap(), &run, TextScope { variables: &mut vars, trigger_id: None }, &b);
            let writes = vars.writes.as_slice().iter()
                .map(|(key, value)| format!("{}={}", key.as_ref().map_or(String::new(), lossy), value.as_ref().map_or(String::new(), lossy)))
                .collect::<Vec<_>>();
            (output.map(|text| lossy(&text)), writes.join(" "))
        };
        // `Number(value)`: an array through its string form, a boolean as 0 or 1.
        let (output, writes) = eval("{{addvar::one::1}}{{addvar::yes::1}}{{addvar::pair::1}}{{addvar::single::1}}{{addvar::obj::1}}");
        assert_eq!((output.unwrap().as_str(), writes.as_str()), ("", "one=2 yes=2 pair=NaN single=6 obj=NaN"));
        // Only `addvar` converts with `Number(value)`, which throws for an own `toString` inside the matcher's `try`.
        let (output, writes) = eval("{{addvar::odd::1}}{{setdefaultvar::odd::d}}{{setvar::after::1}}");
        assert_eq!((output.unwrap().as_str(), writes.as_str()), ("{{addvar::odd::1}}", "after=1"));
        // A calculation converts with `parseFloat(value)`, also where the texts of two variables meet.
        assert_eq!(eval("{{calc::$one}}|{{calc::$yes}}|{{calc::$pair}}|{{calc::$single}}|{{calc::$obj}}|{{? $single$pair}}").0.unwrap(), "1|0|3|5|0|53");
        // `!currentValue`.
        let (output, writes) = eval("{{setdefaultvar::zero::d}}{{setdefaultvar::no::d}}{{setdefaultvar::one::d}}{{setdefaultvar::pair::d}}");
        assert_eq!((output.unwrap().as_str(), writes.as_str()), ("", "zero=d no=d"));
        let (output, _) = eval(concat!("{{#when::var::one}}T{{:else}}F{{/when}}{{#when::one::vis::1}}T{{:else}}F{{/when}}",
            "{{#when::one::visnot::1}}T{{:else}}F{{/when}}[{{getvar::zero}}][{{getvar::no}}]"));
        assert_eq!(output.unwrap(), "FFT[{{getvar::zero}}][{{getvar::no}}]");
        assert_eq!(eval("{{getvar::one}}").0, Err(StageError::Invalid("matcher-result".into())));
        // The result is read as `{text, var}`: a `var` that holds a value declines, and a null one throws as well.
        assert_eq!(eval("{{getvar::forced}}").0, Err(StageError::Unsupported("matcher-result-var".into())));
        assert_eq!(eval("{{getvar::unforced}}").0, Err(StageError::Invalid("matcher-result".into())));
        // A callback that reparses runs inside the matcher's `try`, which keeps its tag for the same throw.
        let (output, writes) = eval("{{authornote}}{{setvar::after::1}}");
        assert_eq!((output.unwrap().as_str(), writes.as_str()), ("{{authornote}}", "after=1"));
    }

    #[test]
    fn scoped_arguments_and_write_flags_keep_undefined_and_utf16() {
        let (b, _) = budget(limits());
        let base = [(units("s"), vec![0xd800])].into_iter().collect();
        let mut vars = Variables::new(&base, &b);
        let mut p = Processor::new(database(), Tape::new(Vec::new()));
        let input = Text::from_str("{{setvar}}{{setvar::}}{{setvar::x}}{{getvar::s}}", &b).unwrap();
        let run = TextContext { run_var: true, ..TextContext::default() };
        let output = p.process_scoped(&input, &run, TextScope { variables: &mut vars, trigger_id: None }, &b).unwrap();
        assert_eq!(text_units(&output), [0xd800]);
        assert_eq!(vars.writes.as_slice()[0].0.as_ref().unwrap().as_unicode(), Some("undefined"));
        assert_eq!(vars.writes.as_slice()[1].0.as_ref().unwrap().as_unicode(), Some(""));
        assert!(vars.writes.as_slice().iter().all(|(_, value)| value.is_none()));
        for (run_var, rm_var, expected) in [(false, false, "{{setvar::x::value}}"), (true, true, "")] {
            let context = TextContext { run_var, rm_var, ..TextContext::default() };
            let input = Text::from_str("{{setvar::x::value}}", &b).unwrap();
            let output = p.process_scoped(&input, &context, TextScope { variables: &mut vars, trigger_id: None }, &b).unwrap();
            assert_eq!(output.as_unicode(), Some(expected));
        }
        assert_eq!(vars.writes.as_slice().len(), 3);
    }

    #[test]
    fn scoped_errors_keep_the_original_category_and_no_processor_writes() {
        let (b, _) = budget(limits());
        let base = pairs(&[]);
        let mut p = Processor::new(Snapshot { declined: vec!["screenwidth"], ..database() }, Tape::new(Vec::new()));
        let run = TextContext { run_var: true, ..TextContext::default() };
        for source in ["{{getvar::x}}", "{{#when::var::x}}yes{{/when}}", "{{setvar::x::v}}"] {
            for error in [StageError::Host(vec![0xd800]), StageError::Cancelled, StageError::Limit("scope".into()),
                StageError::Invalid("scope".into()), StageError::Unsupported("scope".into())] {
                let mut vars = Variables::new(&base, &b);
                vars.failure = Some(error.clone());
                let output = p.process_scoped(&Text::from_str(source, &b).unwrap(), &run,
                    TextScope { variables: &mut vars, trigger_id: None }, &b);
                assert_eq!(output.unwrap_err(), error);
                assert!(vars.writes.as_slice().is_empty());
            }
        }
        let mut vars = Variables::new(&base, &b);
        let result = p.process_scoped(&Text::from_str("{{setvar::mood::private}}{{screenwidth}}", &b).unwrap(), &run,
            TextScope { variables: &mut vars, trigger_id: None }, &b);
        assert_eq!(result.unwrap_err(), StageError::Unsupported("declined:screenwidth".into()));
        assert_eq!(vars.writes.as_slice().len(), 1);
        drop(vars); // The caller discards this failed invocation's private overlay.
        assert_eq!(process(&mut p, "{{getvar::mood}}", &TextContext::default(), &b).unwrap(), "calm");
    }

    fn history_snapshot(b: &StageBudget) -> Snapshot {
        let mut source = database();
        let Source::Database(db) = &mut source.source;
        db.author_notes = vec![units("fallback")];
        db.character.as_mut().unwrap().first_message = Some(units("greeting"));
        db.character.as_mut().unwrap().chat.first_message_index = -1.0;
        db.character.as_mut().unwrap().chat.messages = [
            r#"{"role":"user","data":"first","chatId":"old","extra":{"x":[1,true]}}"#,
            r#"{"role":"char","data":"second","time":1000}"#,
        ].into_iter().map(|s| risunest_ir::parse_json(s, b).unwrap()).collect();
        source
    }

    #[test]
    fn replays_typescript_cbs_windowed_history_edits() {
        let (b, _) = budget(limits());
        let cases = risunest_ir::parse_json(include_str!("../../../../tests/fixtures/rust-core/cbs/history-window.cases.json"), &b).unwrap();
        let expected = risunest_ir::parse_json(include_str!("../../../../tests/fixtures/rust-core/cbs/history-window.expected.json"), &b).unwrap();
        fn field<'a>(value: &'a Value, key: &str, budget: &StageBudget) -> &'a Value {
            value.get(key.as_bytes(), budget).unwrap().unwrap()
        }
        let text = |value: &Value| value.to_text(&b).unwrap();
        let number = |value: &Value| value.stored_number(&b).unwrap().unwrap();
        let cases = field(&cases, "cases", &b).stored_list();
        let expected = field(&expected, "cases", &b).stored_list();
        assert_eq!(cases.len(), expected.len());
        assert!(!cases.is_empty());
        for ((case, recorded), paged) in cases.iter().zip(expected).flat_map(|pair| [(pair, false), (pair, true)]) {
            let id = text(field(case, "id", &b));
            assert_eq!(id, text(field(recorded, "id", &b)));
            let mut source = history_snapshot(&b);
            let Source::Database(db) = &mut source.source;
            let character = db.character.as_mut().unwrap();
            character.id = text_units(&text(field(case, "characterId", &b)));
            character.first_message = Some(text_units(&text(field(case, "greeting", &b))));
            character.chat.id = Some(text_units(&text(field(case, "chatId", &b))));
            let start = number(field(case, "historyStart", &b)) as usize;
            let messages = field(case, "messages", &b);
            if paged {
                character.chat.history_source = Some(risunest_records::history::stored(risunest_records::root::copy(messages, &b).unwrap(), start));
            } else {
                character.chat.messages = messages.stored_list().iter().map(|row| risunest_records::root::copy(row, &b).unwrap()).collect();
                character.chat.window_start = Some(start);
            }

            let mut p = Processor::new(source, Tape::new(Vec::new()));
            let context = TextContext { chat_index: number(field(case, "chatIndex", &b)) as i64, ..TextContext::default() };
            let input = text(field(case, "source", &b));
            let input = input.as_unicode().unwrap();
            let mut outputs = vec![process(&mut p, input, &context, &b).unwrap()];
            for edit in field(case, "edits", &b).stored_list() {
                let index = || number(field(edit, "index", &b));
                let data = || Value::Text(text(field(edit, "data", &b)));
                let chat_id = || text(field(edit, "chatId", &b));
                let edit = match text(field(edit, "kind", &b)).as_unicode().unwrap() {
                    "setData" => MessageEdit::SetData { index: index(), data: data() },
                    "setRole" => MessageEdit::SetRole { index: index(), role: MessageRole::User },
                    "remove" => MessageEdit::Remove { index: index() },
                    "insert" => MessageEdit::Insert { index: index(), role: MessageRole::User, data: data(), chat_id: chat_id() },
                    "append" => MessageEdit::Append { role: MessageRole::Char, data: data(), chat_id: chat_id() },
                    "cut" => MessageEdit::Cut { start: number(field(edit, "start", &b)), end: Some(number(field(edit, "end", &b))) },
                    kind => panic!("unrecognized message edit {kind}"),
                };
                p.apply(&Effect::Message(edit), &b).unwrap();
                p.set_call(CallArgs::default());
                outputs.push(process(&mut p, input, &context, &b).unwrap());
            }
            let expected: Vec<_> = field(field(recorded, "result", &b), "outputs", &b).stored_list().iter()
                .map(|value| text(value).as_unicode().unwrap().to_owned()).collect();
            assert_eq!(outputs, expected, "{} paged={paged}", id.as_unicode().unwrap());
        }
    }

    #[test]
    fn logical_history_follows_edits_without_losing_the_original_fields_or_updating_other_processors() {
        let (b, _) = budget(limits());
        let mut source = history_snapshot(&b);
        let Source::Database(db) = &mut source.source;
        let chat = &mut db.character.as_mut().unwrap().chat;
        let rows = risunest_ir::parse_json(r#"[{"role":"user","data":"before","extra":7,"time":1},{"role":"char","data":"later"}]"#, &b).unwrap();
        chat.history_source = Some(risunest_records::history::stored(rows, 0));
        let mut p = Processor::new(source, Tape::new(Vec::new()));
        let mut frozen = p.clone();
        let data = Value::Text(Text::from_str("after", &b).unwrap());
        p.apply(&Effect::Message(MessageEdit::SetData { index: 0.0, data }), &b).unwrap();
        let context = TextContext { chat_index: 1, ..TextContext::default() };
        let text = "{{previous_user_chat}}|{{role}}|{{previous_chat_log::0}}|{{message_unixtime_array}}";
        assert_eq!(process(&mut frozen, text, &context, &b).unwrap(), r#"before|char|before|["1","0"]"#);
        let source = p.history_source(&b).unwrap().unwrap();
        frozen.apply(&Effect::ObservedHistory { source }, &b).unwrap();
        assert_eq!(process(&mut frozen, text, &context, &b).unwrap(), r#"after|char|after|["1","0"]"#);
        let list = process(&mut frozen, "{{userhistory}}", &context, &b).unwrap();
        let rows = risunest_ir::parse_json(&list, &b).unwrap();
        assert_eq!(rows.array().unwrap()[0].to_text(&b).unwrap().as_unicode(), Some(r#"{"role":"user","data":"after","extra":7,"time":1}"#));
    }

    #[test]
    fn logical_history_can_search_roles_and_times_past_a_body_that_will_not_fit() {
        let (setup, _) = budget(limits());
        let (b, _) = budget(Limits { max_text_units: 128, ..limits() });
        let rows = risunest_ir::parse_json(&format!(r#"[{{"role":"user","data":"older","time":1000}},
            {{"role":"char","data":"{}","time":2000}},{{"role":"user","data":"now","time":4000}}]"#, "x".repeat(256)), &setup).unwrap();
        let mut p = Processor::new(history_snapshot(&setup), Tape::new(Vec::new()));
        let source = risunest_records::history::stored(rows, 0);
        p.apply(&Effect::ObservedHistory { source }, &b).unwrap();
        let context = TextContext { chat_index: 2, ..TextContext::default() };
        let input = "{{previoususerchat}}|{{messageidleduration}}|{{messageunixtimearray}}";
        let expected = process(&mut p, input, &context, &setup).unwrap();
        assert!(expected.starts_with("older|"));
        assert_eq!(process(&mut p, input, &context, &b).unwrap(), expected);
        assert_eq!(process(&mut p, "{{history::role}}", &context, &b), Err(StageError::Limit("text-units".into())));
    }

    #[test]
    fn logical_history_propagates_read_failure_instead_of_returning_a_missing_value() {
        #[derive(Debug)]
        struct FailedRead;
        impl risunest_ir::history::HistorySource for FailedRead {
            fn len(&self) -> usize { 1 }
            fn read(&self, _: usize, _: risunest_ir::history::Projection, _: &StageBudget) -> Result<Value, StageError> {
                Err(StageError::Host(units("read failed")))
            }
        }
        let (b, _) = budget(limits());
        let mut p = Processor::new(history_snapshot(&b), Tape::new(vec![0.25]));
        p.apply(&Effect::ObservedHistory { source: Arc::new(FailedRead) }, &b).unwrap();
        let context = TextContext { run_var: true, chat_index: 1, ..TextContext::default() };
        assert_eq!(process(&mut p, "{{previous_chat_log::1}}", &context, &b).unwrap(), "Out of range");
        for input in ["{{setvar::x::y}}{{random::a::b}}{{previous_chat_log::0}}", "{{previoususerchat}}", "{{history::role}}"] {
            assert_eq!(process(&mut p, input, &context, &b), Err(StageError::Host(units("read failed"))));
        }
        assert_eq!(process(&mut p, "{{getvar::x}}", &context, &b).unwrap(), "null");
        assert_eq!(p.draws(), 1);
    }

    #[test]
    fn applied_history_and_note_changes_feed_later_cbs_reads() {
        let (b, _) = budget(limits());
        let mut p = Processor::new(history_snapshot(&b), Tape::new(Vec::new()));
        let t = |s| Text::from_str(s, &b).unwrap();
        p.apply(&Effect::Message(MessageEdit::SetData { index: -2.8, data: Value::Text(t("edited {{getvar::mood}}")) }), &b).unwrap();
        let history = process(&mut p, "{{history}}", &TextContext::default(), &b).unwrap();
        let history = risunest_ir::parse_json(&history, &b).unwrap();
        let rows = history.array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].to_text(&b).unwrap().as_unicode(),
            Some(r#"{"role":"user","data":"edited calm","chatId":"old","extra":{"x":[1,true]}}"#));
        p.apply(&Effect::Message(MessageEdit::Append { role: MessageRole::User, data: Value::Text(t("third")), chat_id: t("new") }), &b).unwrap();
        assert_eq!(process(&mut p, "{{lastmessageid}}|{{lastmessage}}", &TextContext::default(), &b).unwrap(), "2|third");
        p.apply(&Effect::Message(MessageEdit::Cut { start: 1.5, end: Some(-1.0) }), &b).unwrap();
        assert_eq!(process(&mut p, "{{lastmessageid}}|{{previouschatlog::0}}", &TextContext::default(), &b).unwrap(), "0|second");
        p.apply(&Effect::ChatField { field: t("note"), value: Value::Text(t("N{{getvar::mood}}")) }, &b).unwrap();
        assert_eq!(process(&mut p, "{{authornote}}", &TextContext::default(), &b).unwrap(), "Ncalm");
        p.apply(&Effect::ChatField { field: t("note"), value: Value::Text(t("")) }, &b).unwrap();
        assert_eq!(process(&mut p, "{{authornote}}", &TextContext::default(), &b).unwrap(), "fallback");
        // A note other than a string reads as text: a number or boolean in its string form, and an array, an object or
        // null as an empty note, which falls through.
        for (note, shown) in [("0", "0"), ("5", "5"), ("false", "false"), (r#"{"k":"v"}"#, "fallback"), ("[1]", "fallback"), ("null", "fallback")] {
            p.apply(&Effect::ChatField { field: t("note"), value: risunest_ir::parse_json(note, &b).unwrap() }, &b).unwrap();
            assert_eq!(process(&mut p, "{{authornote}}|{{getvar::mood}}", &TextContext::default(), &b).unwrap(), format!("{shown}|calm"), "{note}");
        }

        let messages = risunest_ir::parse_json(r#"[{"chatId":""}]"#, &b).unwrap();
        p.apply(&Effect::Message(MessageEdit::Replace { messages }), &b).unwrap();
        p.apply(&Effect::Message(MessageEdit::SetId { index: 0.0, chat_id: t("assigned") }), &b).unwrap();
        p.apply(&Effect::Message(MessageEdit::SetData { index: 0.0, data: Value::Text(t("edited {{getvar::mood}}")) }), &b).unwrap();
        let history = |p: &mut Processor<Tape>| {
            let output = process(p, "{{history}}", &TextContext::default(), &b).unwrap();
            let parsed = risunest_ir::parse_json(&output, &b).unwrap();
            parsed.array().unwrap()[1].to_text(&b).unwrap()
        };
        assert_eq!(history(&mut p).as_unicode(), Some(r#"{"chatId":"assigned","data":"edited calm"}"#));
        p.apply(&Effect::Message(MessageEdit::SetRole { index: 0.0, role: MessageRole::User }), &b).unwrap();
        assert_eq!(history(&mut p).as_unicode(), Some(r#"{"chatId":"assigned","data":"edited calm","role":"user"}"#));
    }

    #[test]
    fn history_field_writes_skip_nonobject_rows_before_later_reads() {
        let (b, _) = budget(limits());
        let rows = || risunest_ir::parse_json(r#"[7,null,{"role":"char","data":"old"}]"#, &b).unwrap();
        let t = |s| Text::from_str(s, &b).unwrap();
        for assigned in [false, true] {
            let mut source = history_snapshot(&b);
            if !assigned {
                let Source::Database(db) = &mut source.source;
                let Value::Array(rows) = rows() else { unreachable!() };
                db.character.as_mut().unwrap().chat.messages = rows.as_slice().iter()
                    .map(|row| risunest_records::root::copy(row, &b).unwrap()).collect();
            }
            let mut processor = Processor::new(source, Tape::new(Vec::new()));
            if assigned { processor.apply(&Effect::Message(MessageEdit::Replace { messages: rows() }), &b).unwrap(); }
            let read = |p: &mut Processor<Tape>| process(p, "{{history::role}}", &TextContext::default(), &b).unwrap();
            let unchanged = read(&mut processor);
            for effect in [
                MessageEdit::SetData { index: 0.0, data: Value::Text(t("ignored")) },
                MessageEdit::SetRole { index: 1.0, role: MessageRole::User },
            ] {
                processor.apply(&Effect::Message(effect), &b).unwrap();
                assert_eq!(read(&mut processor), unchanged);
            }
            for effect in [
                MessageEdit::SetData { index: 2.0, data: Value::Text(t("changed")) },
                MessageEdit::SetRole { index: 2.0, role: MessageRole::User },
            ] {
                processor.apply(&Effect::Message(effect), &b).unwrap();
            }
            let edited = risunest_ir::parse_json(&read(&mut processor), &b).unwrap();
            assert!(matches!(&edited.array().unwrap()[2], Value::Text(text) if text.equals_ascii(b"user: changed")));
        }
    }

    // Message data need not be a string: each reader that reads it as text gives a number or boolean in its string form,
    // an array or object as empty text, and a nullish value as the reader's default or the text `undefined`.
    #[test]
    fn message_data_other_than_a_string_reads_as_text() {
        let (b, _) = budget(limits());
        let json = |s: &str| risunest_ir::parse_json(s, &b).unwrap();
        let mut source = history_snapshot(&b);
        let Source::Database(db) = &mut source.source;
        db.character.as_mut().unwrap().chat.messages.push(json(r#"{"role":"char","data":[1,null,[2.5,true]]}"#));
        let mut p = Processor::new(source, Tape::new(Vec::new()));
        let eval = |p: &mut Processor<Tape>, s: &str| process(p, s, &TextContext::default(), &b);
        let roles = |last: &str| format!(r#"["user: first","char: second",{last}]"#);
        let readers = ["{{lastmessage}}", "{{previouschatlog::2}}", "{{previouscharchat}}"].join("|");
        assert_eq!(eval(&mut p, "{{history::role}}").unwrap(), roles(r#""char: ""#));
        assert_eq!(eval(&mut p, "{{history::x}}").unwrap(), r#"["first","second",""]"#);
        assert_eq!(eval(&mut p, "{{charhistory}}").unwrap(),
            r#"["{\"role\":\"char\",\"data\":\"second\",\"time\":1000}","{\"role\":\"char\",\"data\":\"\"}"]"#);
        assert_eq!(eval(&mut p, "{{userhistory}}").unwrap(),
            r#"["{\"role\":\"user\",\"data\":\"first\",\"chatId\":\"old\",\"extra\":{\"x\":[1,true]}}"]"#);
        let set = |p: &mut Processor<Tape>, data: &str| {
            p.apply(&Effect::Message(MessageEdit::SetData { index: 2.0, data: json(data) }), &b).unwrap();
        };
        for (data, text) in [("0", "0"), ("false", "false"), ("-1.5e-7", "-1.5e-7"), ("1e21", "1e+21"), ("true", "true"), ("[]", ""),
            (r#"{"text":"t","var":null}"#, ""), (r#"{"text":"t","var":{"x":"1"}}"#, ""), (r#"[1,[{"k":"v"}]]"#, "")] {
            set(&mut p, data);
            assert_eq!(eval(&mut p, &readers).unwrap(), [text; 3].join("|"), "{data}");
            assert_eq!(eval(&mut p, "{{history::role}}").unwrap(), roles(&format!(r#""char: {text}""#)), "{data}");
            assert_eq!(eval(&mut p, "{{history::x}}").unwrap(), format!(r#"["first","second","{text}"]"#), "{data}");
        }
        // The callbacks that return `data` keep the tag for null, except that `?? 'Out of range'` reads it.
        set(&mut p, "null");
        assert_eq!(eval(&mut p, &readers).unwrap(), "{{lastmessage}}|Out of range|{{previouscharchat}}");
        assert_eq!(eval(&mut p, "{{history::role}}").unwrap(), roles(r#""char: undefined""#));
        let t = |s| Text::from_str(s, &b).unwrap();
        let append = |data| Effect::Message(MessageEdit::Append { role: MessageRole::User, data, chat_id: t("new") });
        p.apply(&append(Value::Number(0.0)), &b).unwrap();
        let context = TextContext { chat_index: 4, ..TextContext::default() };
        assert_eq!(process(&mut p, "{{previoususerchat}}|{{lastmessage}}|{{previouschatlog::3}}", &context, &b).unwrap(), "0|0|0");
        p.apply(&Effect::Message(MessageEdit::Cut { start: 0.0, end: Some(3.0) }), &b).unwrap();
        p.apply(&append(Value::Bool(true)), &b).unwrap();
        assert_eq!(process(&mut p, "{{previoususerchat}}", &context, &b).unwrap(), "true");
        set(&mut p, "5");
        assert_eq!(eval(&mut p, "{{history::role}}").unwrap(), r#"["user: first","char: second","char: 5","user: true"]"#);
        // `data = undefined` reads as a nullish value.
        p.apply(&append(Value::Undefined), &b).unwrap();
        p.apply(&Effect::Message(MessageEdit::SetData { index: 0.0, data: Value::Undefined }), &b).unwrap();
        assert_eq!(eval(&mut p, "{{lastmessageid}}|{{previouschatlog::0}}|{{lastmessage}}").unwrap(), "4|Out of range|{{lastmessage}}");
        assert_eq!(eval(&mut p, "{{history::role}}").unwrap(), r#"["user: undefined","char: second","char: 5","user: true","user: undefined"]"#);
    }

    #[test]
    fn a_message_time_of_another_type_reads_as_a_number_and_is_listed_as_text() {
        // Text and booleans through ToNumber; an array or object, like a missing time, reads as `?? 0` does.
        let (b, _) = budget(limits());
        let mut source = history_snapshot(&b);
        let Source::Database(db) = &mut source.source;
        db.character.as_mut().unwrap().chat.messages = [
            r#"{"role":"user","data":"a","time":"2000"}"#,
            r#"{"role":"char","data":"b","time":true}"#,
            r#"{"role":"char","data":"c","time":"x"}"#,
            r#"{"role":"char","data":"d","time":[5]}"#,
            r#"{"role":"user","data":"e","time":"5000"}"#,
            r#"{"role":"char","data":"f","time":null}"#,
        ].into_iter().map(|s| risunest_ir::parse_json(s, &b).unwrap()).collect();
        let mut p = Processor::new(source, Tape::new(Vec::new()));
        let at = |chat_index| TextContext { chat_index, ..TextContext::default() };
        assert_eq!(process(&mut p, "{{messageunixtimearray}}", &at(-1), &b).unwrap(), r#"["2000","true","x","5","5000","0"]"#);
        assert_eq!(process(&mut p, "{{messageidleduration}}", &at(4), &b).unwrap(), "0:00:03");
    }

    #[test]
    fn a_search_from_past_the_end_starts_at_the_last_prepared_message() {
        let (b, _) = budget(limits());
        let mut p = Processor::new(history_snapshot(&b), Tape::new(Vec::new()));
        let context = TextContext { chat_index: 9, ..TextContext::default() };
        // The loaded chat has no message there, and the tag stays.
        for text in ["{{previoususerchat}}", "{{previouscharchat}}", "{{messageidleduration}}"] {
            assert_eq!(process(&mut p, text, &context, &b).unwrap(), text);
        }
        let rows = [r#"{"role":"user","data":"one","time":1000}"#, r#"{"role":"char","data":"two","time":2000}"#,
            r#"{"role":"user","data":"three","time":63000}"#].map(|s| risunest_ir::parse_json(s, &b).unwrap());
        p.set_call(CallArgs { history_access: Some(HistoryAccess { length: 3,
            complete: Some(rows.iter().collect()), rows: rows.into_iter().enumerate().collect(), ..HistoryAccess::default() }),
            ..CallArgs::default() });
        for (text, expected) in [("{{previoususerchat}}", "three"), ("{{previouscharchat}}", "two"), ("{{messageidleduration}}", "0:01:02")] {
            assert_eq!(process(&mut p, text, &context, &b).unwrap(), expected, "{text}");
        }
    }

    #[test]
    fn prepared_history_edits_drop_stale_rows_and_searches() {
        let (b, _) = budget(limits());
        let mut source = history_snapshot(&b);
        let Source::Database(db) = &mut source.source;
        db.character.as_mut().unwrap().chat.window_start = Some(8);
        let mut p = Processor::new(source, Tape::new(Vec::new()));
        let row = |s: &str| risunest_ir::parse_json(&format!(r#"{{"role":"user","data":"{s}"}}"#), &b).unwrap();
        p.set_call(CallArgs { history_access: Some(HistoryAccess { source: None, length: 1, rows: vec![(0, row("prepared"))],
            complete: Some([row("complete")].iter().collect()), searches: vec![HistorySearch { role: units("user"), before: 1, count: 1,
                rows: vec![row("stale")] }] }), ..CallArgs::default() });
        p.apply(&Effect::Message(MessageEdit::SetData { index: f64::NAN, data: Value::Text(Text::from_str("new", &b).unwrap()) }), &b).unwrap();
        let context = TextContext { chat_index: 1, ..TextContext::default() };
        assert_eq!(process(&mut p, "{{previoususerchat}}|{{previouschatlog::0}}", &context, &b).unwrap(), "new|new");
        p.set_call(CallArgs::default());
        assert_eq!(process(&mut p, "{{lastmessage}}", &context, &b).unwrap(), "new");
    }

    #[test]
    fn a_parse_reports_the_history_it_reads_even_when_it_was_not_prepared() {
        let (b, _) = budget(limits());
        let reads = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = reads.clone();
        let mut p = Processor::new(history_snapshot(&b), Tape::new(Vec::new()));
        p.observe_history(move |read| seen.lock().unwrap().push(read));
        let context = TextContext { chat_index: 4, ..TextContext::default() };
        for (text, expected) in [
            ("{{char}}", vec![]),
            ("{{previouschatlog::7}}", vec![HistoryRead::Rows(7..8)]),
            ("{{lastmessageid}}", vec![HistoryRead::Count]),
            ("{{previouscharchat}}", vec![HistoryRead::Rows(0..4)]),
            ("{{userhistory}}", vec![HistoryRead::All]),
        ] {
            p.set_call(CallArgs { history_access: Some(HistoryAccess { length: 10, ..HistoryAccess::default() }),
                ..CallArgs::default() });
            let _ = process(&mut p, text, &context, &b);
            assert_eq!(std::mem::take(&mut *reads.lock().unwrap()), expected, "{text}");
        }
    }

    #[test]
    fn a_parse_reads_from_a_history_source_only_what_it_names() {
        #[derive(Debug)]
        struct Rows(std::sync::Mutex<Vec<(usize, Projection)>>);
        impl HistorySource for Rows {
            fn len(&self) -> usize { 10 }
            fn read(&self, index: usize, projection: Projection, b: &StageBudget) -> Result<Value, StageError> {
                self.0.lock().unwrap().push((index, projection));
                let Projection::Field(name) = projection else { panic!("a whole message") };
                let text = if name != "role" { format!("text {index}") } else { if index == 2 { "char" } else { "user" }.into() };
                Ok(Value::Text(Text::from_str(&text, b)?))
            }
        }
        let (b, _) = budget(limits());
        let (notes, rows) = (Arc::new(std::sync::Mutex::new(Vec::new())), Arc::new(Rows(Default::default())));
        let seen = notes.clone();
        let mut p = Processor::new(history_snapshot(&b), Tape::new(Vec::new()));
        p.observe_history(move |read| seen.lock().unwrap().push(read));
        p.set_call(CallArgs { history_access: Some(HistoryAccess::reading(rows.clone())), ..CallArgs::default() });
        let (role, data) = (Projection::Field("role"), Projection::Field("data"));
        for (index, text, output, reads, noted) in [
            (5, "{{lastmessageid}}", "9", vec![], vec![HistoryRead::Count]),
            (5, "{{previouschatlog::7}}", "text 7", vec![(7, data)], vec![HistoryRead::Rows(7..8)]),
            (5, "{{previouschatlog::-1}}", "Out of range", vec![], vec![]),
            // It shows the message once there is one.
            (5, "{{previouschatlog::10}}", "Out of range", vec![], vec![HistoryRead::Rows(10..11)]),
            (5, "{{previouscharchat}}", "text 2", vec![(4, role), (3, role), (2, role), (2, data)],
                vec![HistoryRead::Rows(2..5), HistoryRead::Rows(2..3)]),
            (2, "{{previouscharchat}}", "greeting", vec![(1, role), (0, role)], vec![HistoryRead::Rows(0..2)]),
        ] {
            let context = TextContext { chat_index: index, ..TextContext::default() };
            assert_eq!(process(&mut p, text, &context, &b).unwrap(), output, "{text}");
            assert_eq!(std::mem::take(&mut *rows.0.lock().unwrap()), reads, "{text}");
            assert_eq!(std::mem::take(&mut *notes.lock().unwrap()), noted, "{text}");
        }
    }

    #[test]
    fn a_history_source_read_again_uses_up_no_budget() {
        #[derive(Debug)]
        struct Rows(String);
        impl HistorySource for Rows {
            fn len(&self) -> usize { 10 }
            fn read(&self, _: usize, projection: Projection, b: &StageBudget) -> Result<Value, StageError> {
                let row = risunest_ir::parse_json(&self.0, b)?;
                let Projection::Field(name) = projection else { return Ok(row) };
                Ok(match row.get(name.as_bytes(), b)? { Some(value) => risunest_records::root::copy(value, b)?, None => Value::Undefined })
            }
        }
        let (setup, _) = budget(limits());
        let rows = Rows(format!(r#"{{"role":"user","data":"{}","extra":[{}1]}}"#, "x".repeat(1000), "1,".repeat(100)));
        let mut p = Processor::new(history_snapshot(&setup), Tape::new(Vec::new()));
        p.set_call(CallArgs { history_access: Some(HistoryAccess::reading(Arc::new(rows))), ..CallArgs::default() });
        let (b, _) = budget(Limits { max_work: 1 << 16, max_values: 1 << 10, ..limits() });
        for _ in 0..12 {
            assert_eq!(process(&mut p, "{{arraylength::{{history}}}}", &TextContext::default(), &b).unwrap(), "11");
        }
    }

    #[test]
    fn repeated_text_edits_keep_the_snapshot_and_work_within_a_linear_budget() {
        let (setup, _) = budget(limits());
        let mut source = history_snapshot(&setup);
        let Source::Database(db) = &mut source.source;
        let chat = &mut db.character.as_mut().unwrap().chat;
        chat.window_start = Some(8);
        chat.messages = (0..256).map(|_| risunest_ir::parse_json(r#"{"role":"user","data":"original"}"#, &setup).unwrap()).collect();
        let mut processor = Processor::new(source, Tape::new(Vec::new()));
        let edit = |index, data| Effect::Message(MessageEdit::SetData { index, data: Value::Text(Text::from_str(data, &setup).unwrap()) });
        processor.apply(&edit(8.0, "snapshot"), &setup).unwrap();
        let snapshot = processor.host.clone();

        let (editing, _) = budget(Limits { max_work: 16_384, ..limits() });
        for index in 8..264 { processor.apply(&edit(f64::from(index), "changed"), &editing).unwrap(); }
        let context = TextContext::default();
        assert_eq!(process(&mut processor, "{{previouschatlog::8}}/{{lastmessage}}", &context, &setup).unwrap(), "changed/changed");
        processor.host = snapshot;
        assert_eq!(process(&mut processor, "{{previouschatlog::8}}/{{lastmessage}}", &context, &setup).unwrap(), "snapshot/original");
    }

    #[test]
    fn failed_or_unsupported_view_updates_leave_the_last_view_intact() {
        let (b, _) = budget(limits());
        let mut p = Processor::new(history_snapshot(&b), Tape::new(Vec::new()));
        let t = |s| Text::from_str(s, &b).unwrap();
        let (small, _) = budget(Limits { max_owned_bytes: StageBudget::context_bytes(), ..limits() });
        let edit = Effect::Message(MessageEdit::SetData { index: 0.0, data: Value::Text(t("replacement")) });
        assert_eq!(p.apply(&edit, &small), Err(StageError::Limit("owned-bytes".into())));
        assert_eq!(process(&mut p, "{{previouschatlog::0}}", &TextContext::default(), &b).unwrap(), "first");
        let replaced = |json: &str| Effect::Message(MessageEdit::Replace { messages: risunest_ir::parse_json(json, &b).unwrap() });
        p.set_call(CallArgs { history_access: Some(HistoryAccess { length: 2, ..HistoryAccess::default() }),
            ..CallArgs::default() });
        assert_eq!(p.apply(&edit, &b), Err(StageError::Unsupported("history-unprepared".into())));

        let mut source = history_snapshot(&b);
        let Source::Database(db) = &mut source.source;
        db.character.as_mut().unwrap().chat.window_start = Some(8);
        let mut windowed = Processor::new(source, Tape::new(Vec::new()));
        windowed.apply(&edit, &b).unwrap();
        assert_eq!(process(&mut windowed, "{{previouschatlog::8}}", &TextContext::default(), &b).unwrap(), "first");
        windowed.set_call(CallArgs { history_access: Some(HistoryAccess { length: 10, ..HistoryAccess::default() }), ..CallArgs::default() });
        assert_eq!(windowed.apply(&edit, &b), Err(StageError::Unsupported("history-unprepared".into())));

        let mut p = Processor::new(history_snapshot(&b), Tape::new(Vec::new()));
        p.set_call(CallArgs { trigger_id: Some(vec![65; 8192]), current_time: Some(0.0), ..CallArgs::default() });
        let cut = Effect::Message(MessageEdit::Cut { start: 0.0, end: Some(0.0) });
        // Cutting every row still copies the captured invocation ID; a refusal must keep both old views.
        for (limits, error) in [
            (Limits { max_owned_bytes: StageBudget::context_bytes() + 1024, ..limits() }, "owned-bytes"),
            (Limits { max_work: 16, ..limits() }, "work"),
        ] {
            let (small, _) = budget(limits);
            assert_eq!(p.apply(&cut, &small), Err(StageError::Limit(error.into())));
            assert_eq!(small.owned_bytes(), StageBudget::context_bytes());
            assert_eq!(process(&mut p, "{{previouschatlog::0}}|{{lastmessageid}}", &TextContext::default(), &b).unwrap(), "first|1");
        }
        p.apply(&cut, &b).unwrap();
        assert_eq!(process(&mut p, "{{lastmessageid}}", &TextContext::default(), &b).unwrap(), "-1");

        // An assigned value that is not an array is an empty history. An assigned message that is not a regular one reads
        // as a loaded one does: a role in its string form, and a row that is not an object as one without fields.
        let mut p = Processor::new(history_snapshot(&b), Tape::new(Vec::new()));
        p.apply(&replaced("{}"), &b).unwrap();
        assert_eq!(process(&mut p, "{{lastmessageid}}|{{previouschatlog::0}}", &TextContext::default(), &b).unwrap(), "-1|Out of range");
        p.apply(&replaced(r#"[{"role":5,"data":"x"},"loose",{"role":"user","data":"y"}]"#), &b).unwrap();
        assert_eq!(process(&mut p, "{{lastmessageid}}|{{previouschatlog::2}}|{{previouschatlog::1}}", &TextContext::default(), &b).unwrap(),
            "2|y|Out of range");
        assert_eq!(process(&mut p, "{{history::role}}", &TextContext::default(), &b).unwrap(), r#"["5: x","undefined: undefined","user: y"]"#);
        for (index, role) in [(0, "5"), (1, "{{role}}"), (2, "user")] {
            assert_eq!(process(&mut p, "{{role}}", &TextContext { chat_index: index, ..TextContext::default() }, &b).unwrap(), role);
        }
        p.apply(&cut, &b).unwrap();
        assert_eq!(process(&mut p, "{{lastmessageid}}", &TextContext::default(), &b).unwrap(), "-1");
    }

    #[derive(Debug, Default)]
    struct CountedAssets(std::sync::atomic::AtomicUsize);
    impl AssetReader for CountedAssets {
        fn read(&self, visit: &mut dyn FnMut(&Value) -> bool) -> Result<(), StageError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            let (b, _) = budget(limits());
            for i in 0..32 {
                if !visit(&risunest_ir::parse_json(&format!(r#"["asset{i}","path"]"#), &b)?) { break; }
            }
            Ok(())
        }
    }

    // A list function asks for the names one at a time, and a stored list must not be read once for each of them.
    #[test]
    fn an_asset_list_reads_the_stored_assets_once() {
        let (b, _) = budget(limits());
        for text in ["{{moduleassetlist::ns}}", "{{assetlist}}", "{{emotionlist}}"] {
            let assets = Arc::new(CountedAssets::default());
            let stored = || Some(AssetEntries::Stored(assets.clone()));
            let mut source = database();
            let Source::Database(db) = &mut source.source;
            db.modules = vec![Module { namespace: Value::Text(Text::from_str("ns", &b).unwrap()), assets: stored() }];
            let character = db.character.as_mut().unwrap();
            (character.additional_assets, character.emotion_images) = (stored(), stored());
            let mut p = Processor::new(source, Tape::new(Vec::new()));
            let names = (0..32).map(|i| format!(r#""asset{i}""#)).collect::<Vec<_>>().join(",");
            assert_eq!(process(&mut p, text, &TextContext::default(), &b).unwrap(), format!("[{names}]"), "{text}");
            assert_eq!(assets.0.load(Ordering::Relaxed), 1, "{text}");
        }
    }

    #[test]
    fn a_date_after_the_captured_years_has_the_offset_of_the_same_date_inside() {
        let (b, _) = budget(limits());
        let mut source = database();
        let Source::Database(db) = &mut source.source;
        let transitions = vec![(1.7e12, -5.0 * 3.6e6), (1_710_054_000_000.0, -4.0 * 3.6e6), (1_730_613_600_000.0, -5.0 * 3.6e6)];
        db.local_time = Some(LocalTime { zone: TimeZone { transitions, end: 1_735_700_000_000.0 }, time_format: None, date_format: None });
        let mut p = Processor::new(source, Tape::new(Vec::new()));
        p.set_call(CallArgs { current_time: Some(1_751_500_000_000.0), ..CallArgs::default() });
        assert_eq!(process(&mut p, "{{date::YYYY-MM-DD HH DDDD}}", &TextContext::default(), &b).unwrap(), "2025-07-02 19 183");
    }

    // Raises the cancellation while a template draws.
    struct Cancels(Arc<AtomicBool>);
    impl Rng for Cancels {
        fn random(&mut self) -> Result<f64, risunest_ir::Error> {
            self.0.store(true, Ordering::Relaxed);
            Ok(0.0)
        }
    }

    #[test]
    fn a_cancellation_stops_a_running_template() {
        let (b, cancel) = budget(limits());
        let input = Text::from_str(&format!("{{{{random}}}}{}", "{{setvar::after::1}}".repeat(4096)), &b).unwrap();
        let mut p = Processor::new(database(), Cancels(cancel.clone()));
        let run = TextContext { run_var: true, ..TextContext::default() };
        assert_eq!(p.process(&input, &run, &b).unwrap_err(), StageError::Cancelled);
        cancel.store(false, Ordering::Relaxed);
        assert_eq!(p.process(&Text::from_str("{{getvar::after}}", &b).unwrap(), &run, &b).unwrap().text.as_unicode(), Some("null"));
        // Loops that would run for minutes.
        let list = format!("[{}]", vec!["1"; 100].join(","));
        let (open, close) = (format!("{{{{#each {list} as x}}}}").repeat(5), "{{/each}}".repeat(5));
        let input = Text::from_str(&format!("{{{{random}}}}{open}{{{{comment::x}}}}{close}"), &b).unwrap();
        let start = std::time::Instant::now();
        assert_eq!(p.process(&input, &run, &b).unwrap_err(), StageError::Cancelled);
        assert!(start.elapsed().as_secs() < 10, "{:?}", start.elapsed());
    }

    #[test]
    fn a_cancellation_during_a_long_tag_stops_before_the_next_one() {
        let (b, cancel) = budget(limits());
        let mut p = Processor::new(database(), Tape::new(Vec::new()));
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = reads.clone();
        p.observe_variables(move |_| {
            counted.fetch_add(1, Ordering::Relaxed);
            cancel.store(true, Ordering::Relaxed);
        });
        assert_eq!(process(&mut p, &"{{hash::{{getvar::mood}}}}".repeat(8), &TextContext::default(), &b), Err(StageError::Cancelled));
        assert_eq!(reads.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_list_no_text_can_hold_keeps_its_tag() {
        let (b, _) = budget(limits());
        let mut p = Processor::new(database(), Tape::new(Vec::new()));
        for tag in ["{{range::[1,2,0]}}", "{{range::[1,2,-0]}}", "{{range::[0,9,-1]}}", "{{range::[0,1,1e-30]}}", "{{range::[1e20,2e20]}}",
            "{{range::[1e20,100000000000000100000,1]}}", "{{range::[-1e999,0]}}", "{{range::[0,99999999]}}",
            "{{arrayassert::[]::1767225600::x}}", "{{objectassert::[]::1767225600::x}}", "{{objectassert::[]::length::1767225600}}"] {
            assert_eq!(process(&mut p, &format!("{tag}{{{{user}}}}"), &TextContext::default(), &b).unwrap(), format!("{tag}Mina"));
        }
        for (tag, list) in [("{{range::[0,3]}}", r#"["0","1","2"]"#), ("{{range::[2,2,0]}}", "[]"), ("{{range::[5,2]}}", "[]"),
            ("{{range::[0,1,1e999]}}", r#"["0"]"#), ("{{range::[0,x,0]}}", "[]"), ("{{arrayassert::[1]::3::x}}", r#"[1,null,null,"x"]"#)] {
            assert_eq!(process(&mut p, tag, &TextContext::default(), &b).unwrap(), list, "{tag}");
        }
    }

    #[test]
    fn a_text_stops_growing_at_the_limit() {
        // Each would be a text of 300 GB.
        let (slots, long) = (300_000, "b".repeat(1_000_000));
        let (b, _) = budget(Limits { max_text_units: 1 << 23, max_work: 1 << 28, ..limits() });
        let mut p = Processor::new(database(), Tape::new(Vec::new()));
        for source in [
            format!("{{{{replace::{}::a::{long}}}}}", "a".repeat(slots)),
            format!("{{{{#each [\"{long}\"] as x}}}}{}{{{{/each}}}}", "{{slot::x}}".repeat(slots)),
            format!("{{{{#func f}}}}{}{{{{/func}}}}{{{{call::f::{long}}}}}", "{{arg::1}}".repeat(slots)),
        ] {
            let input = Text::from_str(&source, &b).unwrap();
            assert_eq!(p.process(&input, &TextContext::default(), &b).unwrap_err(), StageError::Limit("text-units".into()), "{}", &source[..12]);
        }
        // Texts inserted one after another stop before the last one is read.
        let mut p = Processor::new(database(), Tape::new(Vec::new()));
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = reads.clone();
        p.observe_variables(move |_| { counted.fetch_add(1, Ordering::Relaxed); });
        p.apply(&Effect::ChatVariable { name: Text::from_str("long", &b).unwrap(), value: Value::Text(Text::from_str(&"b".repeat(1000), &b).unwrap()) }, &b).unwrap();
        let (narrow, _) = budget(Limits { max_text_units: 10_000, ..limits() });
        assert_eq!(process(&mut p, &"{{getvar::long}}".repeat(500), &TextContext::default(), &narrow), Err(StageError::Limit("text-units".into())));
        assert!(reads.load(Ordering::Relaxed) < 100, "{}", reads.load(Ordering::Relaxed));
    }

    #[test]
    fn stage_budget_bounds_work_text_and_cancellation() {
        let text = "{{length::abc}}".repeat(400);
        let (b, _) = budget(limits());
        let mut p = Processor::new(snapshot(), Tape::new(Vec::new()));
        assert_eq!(process(&mut p, &text, &TextContext::default(), &b).unwrap(), "3".repeat(400));
        let (small, _) = budget(Limits { max_work: 600, ..limits() });
        assert_eq!(process(&mut p, &text, &TextContext::default(), &small), Err(StageError::Limit("work".into())));
        let (narrow, _) = budget(Limits { max_text_units: 35, ..limits() });
        assert_eq!(process(&mut p, "{{replace::aaaa::a::aaaaaaaa}}", &TextContext::default(), &narrow).unwrap(), "a".repeat(32));
        assert_eq!(process(&mut p, "{{replace::aaaa::a::aaaaaaaaa}}", &TextContext::default(), &narrow), Err(StageError::Limit("text-units".into())));
        let (cancelled, cancel) = budget(limits());
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(process(&mut p, "plain", &TextContext::default(), &cancelled), Err(StageError::Cancelled));
    }

    #[test]
    fn arg_fields_follow_the_product_parser() {
        let (b, _) = budget(limits());
        let context = TextContext::default();
        let mut p = Processor::new(Snapshot { consistant_char: true, tokenize_accurate: true, ..snapshot() }, Tape::new(vec![0.9, 0.9, 0.9]));
        assert_eq!(process(&mut p, "{{user}}/{{random::a::b}}/{{random::x,y}}/{{random::[1,2]}}", &context, &b).unwrap(), "username/a/x/1");
        assert_eq!(p.rng().consumed(), 3);

        // Each call has its own arg object, which keeps no #func definition for the next one.
        let mut p = Processor::new(snapshot(), Tape::new(Vec::new()));
        assert_eq!(process(&mut p, "{{#func f}}[{{arg::1}}]{{/func}}{{call::f::x}}", &context, &b).unwrap(), "[x]");
        assert_eq!(process(&mut p, "{{call::f::y}}", &context, &b).unwrap(), "{{call::f::y}}");
    }

    #[test]
    fn isolated_surrogates_round_trip_through_text() {
        let (b, _) = budget(limits());
        let mut source = snapshot();
        let Source::Database(db) = &mut source.source;
        db.character.as_mut().unwrap().chat.variables.insert(units("s"), vec![0xd800]);
        let mut p = Processor::new(source, Tape::new(Vec::new()));
        let output = p.process(&Text::from_str("{{getvar::s}}x", &b).unwrap(), &TextContext::default(), &b).unwrap();
        assert!(output.text.as_unicode().is_none());
        assert_eq!(text_units(&output.text), vec![0xd800, 120]);
        let output = p.process(&Text::from_str("{{reverse::ab}}", &b).unwrap(), &TextContext::default(), &b).unwrap();
        assert_eq!(output.text.as_unicode(), Some("ba"));
    }
}
