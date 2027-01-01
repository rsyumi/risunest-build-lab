//! The sans-IO `LoreSelector`.
//!
//! [`LoreSelection`] ports `loadLoreBookV3Prompt` (`src/ts/process/lorebook.svelte.ts:79`). Entries are the
//! character lore, then the chat lore, then the module lorebooks. Each pass parses the decorators of every entry that
//! is not active yet (so `@@probability` draws again and chat variables are read again), searches its keys, and
//! activates it; a recursive activation adds its content to the scanned text and schedules another pass.
//!
//! By default selection plans every pass first: it evaluates, CBS-parses and activates the entries in TS order
//! without a host request, since nothing there reads a token count (only the budget in `finish` does). A decline is found while
//! planning, so it returns before any host request or effect. The token counts then run in the same order and are
//! the one host yield point. Each entry's writes are released where TS makes them: its CBS writes before its count,
//! its `@@keep_activate_after_match` and `@@dont_activate_after_match` writes after it. Where TS throws, selection
//! fails after the counts TS makes first and keeps the writes made before it ([`LoreSelection::take_effects`]).
//! [`LorePolicy::Owned`] instead completes each entry's count and writes before evaluating later work, retaining
//! its completed prefix even when a later capability is unsupported.

use crate::decorators::{self, parse_int};
use crate::entry::{stored_text, LoreEntry, LoreId};
use crate::matching::{parse_search_keys, regex_literal, split_keys, Normalized, RecursiveIndex, RecursiveView, SearchKey, BLOCK};
use crate::ordering::{replace_first, sort_descending};
use crate::scan::{slice_start, BaseRow, LoreMessage};
use risunest_ir::budget::{Budget, OwnedVec};
use risunest_ir::chat::Role;
use risunest_ir::history::{HistoryRef, Projection};
use risunest_ir::rng::Rng;
use risunest_ir::stage::{
    Effect, HostReply, InjectOperation, LoreFragment, LoreInject, LoreMatch, LoreOutput, LoreSelector, MessageEdit, Pattern, PatternEngine,
    StageError, Step, TextContext, TextProcessor, TokenCounter, TokenInput,
};
use risunest_ir::text::Text;
use risunest_ir::value::Value;
use risunest_records::history::History;
use risunest_records::modules::{module_lorebooks, select_conversation_modules, strict_equals, ModuleSources, SelectedModules};
use std::borrow::Cow;
use std::collections::{hash_map::Entry, HashMap};
use std::sync::Arc;

/// The lore settings of the character, falling back to the root settings.
#[derive(Debug, Clone, Copy)]
pub struct LoreSettings {
    /// `loreSettings.scanDepth ?? loreBookDepth`.
    pub scan_depth: f64,
    /// `loreSettings.tokenBudget ?? loreBookToken`.
    pub token_budget: f64,
    /// `loreSettings.fullWordMatching ?? false`.
    pub full_word_matching: bool,
    /// `loreSettings.recursiveScanning ?? true`.
    pub recursive_scanning: bool,
}

/// The chat variables `getChatVar` reads: `scriptstate`, then the character's and the template's default variables.
#[derive(Debug, Default)]
pub struct ChatVariables {
    /// `scriptstate['$' + name]` by `name`; `None` for an undefined or null value.
    pub state: Vec<(Text, Option<Text>)>,
    /// `parseKeyValue(character.defaultVariables)` followed by `parseKeyValue(templateDefaultVariables)`.
    pub defaults: Vec<(Text, Text)>,
}

impl ChatVariables {
    /// `getChatVar(name)`.
    pub fn get(&self, name: &Text, budget: &Budget) -> Result<Text, StageError> {
        budget.work(self.state.len().saturating_add(self.defaults.len()))?;
        if let Some((_, Some(value))) = self.state.iter().find(|(key, _)| key == name) { return Ok(value.copy(budget)?); }
        match self.defaults.iter().find(|(key, _)| key == name) {
            Some((_, value)) => Ok(value.copy(budget)?),
            None => Ok(Text::from_str("null", budget)?),
        }
    }
    fn set(&mut self, name: &Text, value: Option<&Text>, budget: &Budget) -> Result<(), StageError> {
        budget.work(self.state.len())?;
        match self.state.iter_mut().find(|(key, _)| key == name) {
            Some((_, slot)) => *slot = value.map(|value| value.copy(budget)).transpose()?,
            None => self.state.push((name.copy(budget)?, value.map(|value| value.copy(budget)).transpose()?)),
        }
        Ok(())
    }
}

/// `chaId` and name of the characters a message can name as its speaker.
#[derive(Debug)]
struct Speakers(OwnedVec<(Value, Option<Text>)>);

impl Speakers {
    /// Reads a stored row, with its speaker when `named`.
    fn message(&self, row: &Value, character: &Text, named: bool, budget: &Budget) -> Result<LoreMessage, StageError> {
        let role = get(row, "role", budget)?;
        let user = matches!(role, Value::Text(role) if role.equals_ascii(b"user"));
        let data = stored_text(get(row, "data", budget)?, budget)?;
        if !named { return Ok(LoreMessage { user, data, name: Text::from_str("", budget)? }); }
        let name = get(row, "name", budget)?;
        let saying = get(row, "saying", budget)?;
        let name = if !nullish(name) {
            stored_text(name, budget)?
        } else if !saying.truthy() {
            character.copy(budget)?
        } else {
            let mut found = None;
            for (id, name) in self.0.as_slice() {
                budget.work(1)?;
                if strict_equals(id, saying) {
                    found = Some(name.as_ref().unwrap_or(character));
                    break;
                }
            }
            match found {
                Some(name) => name.copy(budget)?,
                None => Text::from_str("Unknown Character", budget)?,
            }
        };
        Ok(LoreMessage { user, data, name })
    }
}

/// Everything `loadLoreBookV3Prompt` reads, captured before selection.
#[derive(Debug)]
pub struct LoreInput {
    /// Character lore, chat lore, then module lorebooks.
    pub entries: OwnedVec<LoreEntry>,
    /// The loaded conversation suffix, oldest first.
    pub messages: Vec<LoreMessage>,
    history: Option<History>,
    character_name: Text,
    speakers: Speakers,
    /// Absolute index of the first loaded row, zero for complete history.
    pub history_start: usize,
    /// `` `${DBState.db.username}` ``.
    pub username: Text,
    /// The stored greeting index plus one.
    pub greeting: f64,
    pub variables: ChatVariables,
    pub settings: LoreSettings,
    /// How many of `entries` come from the character's `globalLore` and then from the chat's `localLore`.
    pub record_entries: [usize; 2],
}

static UNDEFINED: Value = Value::Undefined;

fn get<'a>(value: &'a Value, key: &str, budget: &Budget) -> Result<&'a Value, StageError> {
    Ok(value.get(key.as_bytes(), budget)?.unwrap_or(&UNDEFINED))
}
fn nullish(value: &Value) -> bool { matches!(value, Value::Undefined | Value::Null) }
fn invalid(field: &'static str) -> StageError { StageError::Invalid(Cow::Borrowed(field)) }

impl LoreInput {
    fn total_messages(&self) -> usize {
        self.history.as_ref().map_or_else(|| self.history_start + self.messages.len(), History::len)
    }

    /// Reads the messages of `source` from its visible floor on, instead of the ones loaded with the records.
    pub fn observe_history(&mut self, source: HistoryRef) {
        self.history_start = source.floor();
        self.messages = Vec::new();
        self.history = Some(History::new(source));
    }

    fn message<'a>(&'a self, index: usize, loaded: &'a Option<LoreMessage>) -> Option<&'a LoreMessage> {
        loaded.as_ref().or_else(|| self.messages.get(index - self.history_start))
    }

    /// Prepares one row for literal keys. It keeps the message itself for `regex` keys and for a match log, which
    /// `logged` asks for.
    fn base_row(&self, index: usize, regex: bool, logged: bool, budget: &Budget) -> Result<BaseRow, StageError> {
        let message = match &self.history {
            Some(history) => Some(self.speakers.message(&history.row(index, Projection::Prompt, budget)?, &self.character_name, logged, budget)?),
            None => None,
        };
        let data = &self.message(index, &message).ok_or_else(|| invalid("lore-row"))?.data;
        Ok(BaseRow { normalized: Normalized::new(&data.units().collect::<Vec<_>>(), budget)?, message: message.filter(|_| regex || logged) })
    }

    /// Reads the selected conversation of `root.characters[character]` from a stored database.
    pub fn from_database(root: &Value, character: usize, budget: &Budget) -> Result<Self, StageError> {
        let character = get(root, "characters", budget)?.array().and_then(|characters| characters.get(character))
            .ok_or_else(|| invalid("character"))?;
        let page = get(character, "chatPage", budget)?;
        let chats = get(character, "chats", budget)?.array().ok_or_else(|| invalid("chats"))?;
        let conversation = match page {
            Value::Number(page) if page.fract() == 0.0 && *page >= 0.0 => chats.get(*page as usize),
            _ => None,
        }.ok_or_else(|| invalid("chatPage"))?;
        Self::from_records(root, character, conversation, budget)
    }

    /// Reads one conversation from its stored root, character and conversation records. `root.characters`, when
    /// present, names the speakers of `saying` messages in a match log.
    pub fn from_records(root: &Value, character: &Value, conversation: &Value, budget: &Budget) -> Result<Self, StageError> {
        let (entries, counts) = Self::character_entries(character, conversation, budget)?;
        let sources = ModuleSources::for_conversation(root, character, conversation, budget)?;
        let modules = select_conversation_modules(&sources, budget)?;
        Self::from_records_with_selected(root, character, conversation, entries, &modules, budget)
            .map(|input| Self { record_entries: counts, ..input })
    }

    /// Uses the same captured module records as the caller's other preparation stages.
    pub fn from_records_with_modules(root: &Value, character: &Value, conversation: &Value, modules: &SelectedModules, budget: &Budget) -> Result<Self, StageError> {
        let (entries, counts) = Self::character_entries(character, conversation, budget)?;
        let modules: Vec<&Value> = modules.records().iter().collect();
        Self::from_records_with_selected(root, character, conversation, entries, &modules, budget)
            .map(|input| Self { record_entries: counts, ..input })
    }

    fn character_entries(character: &Value, conversation: &Value, budget: &Budget) -> Result<(OwnedVec<LoreEntry>, [usize; 2]), StageError> {
        let mut entries = OwnedVec::new(budget)?;
        let mut counts = [0; 2];
        for (list, count) in [get(character, "globalLore", budget)?, get(conversation, "localLore", budget)?].into_iter().zip(&mut counts) {
            for value in list.stored_list() {
                entries.push(LoreEntry::from_value(value, budget)?)?;
            }
            *count = list.stored_list().len();
        }
        Ok((entries, counts))
    }

    /// The entries with the character's `globalLore` (`list` 0) or the chat's `localLore` (`list` 1) replaced by
    /// `value`, which a start trigger or Lua call wrote before selection.
    fn replace_record_entries(&mut self, list: usize, value: &Value, budget: &Budget) -> Result<(), StageError> {
        let start = if list == 0 { 0 } else { self.record_entries[0] };
        let end = start + self.record_entries[list];
        let mut entries = OwnedVec::new(budget)?;
        let moved = |entries: &mut OwnedVec<LoreEntry>, slot: &mut LoreEntry| -> Result<(), StageError> {
            entries.push(std::mem::replace(slot, LoreEntry::from_value(&UNDEFINED, budget)?))?;
            Ok(())
        };
        for slot in &mut self.entries.as_mut_slice()[..start] { moved(&mut entries, slot)?; }
        for value in value.stored_list() { entries.push(LoreEntry::from_value(value, budget)?)?; }
        for slot in &mut self.entries.as_mut_slice()[end..] { moved(&mut entries, slot)?; }
        self.entries = entries;
        self.record_entries[list] = value.stored_list().len();
        Ok(())
    }

    fn from_records_with_selected(root: &Value, character: &Value, conversation: &Value, mut entries: OwnedVec<LoreEntry>, modules: &[&Value], budget: &Budget) -> Result<Self, StageError> {
        for value in module_lorebooks(modules, budget)? {
            entries.push(LoreEntry::from_value(value, budget)?)?;
        }

        let lore_settings = get(character, "loreSettings", budget)?;
        let full_word = get(lore_settings, "fullWordMatching", budget)?;
        let recursive = get(lore_settings, "recursiveScanning", budget)?;
        let settings = LoreSettings {
            scan_depth: numeric_setting(lore_settings, root, "scanDepth", "loreBookDepth", 5.0, budget)?,
            token_budget: numeric_setting(lore_settings, root, "tokenBudget", "loreBookToken", 800.0, budget)?,
            full_word_matching: full_word.truthy(),
            recursive_scanning: nullish(recursive) || recursive.truthy(),
        };

        let character_name = stored_text(get(character, "name", budget)?, budget)?;
        let mut speakers = OwnedVec::new(budget)?;
        for other in get(root, "characters", budget)?.stored_list() {
            budget.work(1)?;
            let id = get(other, "chaId", budget)?;
            // A separately stored object cannot be strictly equal to a message's saying.
            if !id.truthy() || matches!(id, Value::Object(_) | Value::Array(_)) { continue; }
            let name = get(other, "name", budget)?;
            let name = if nullish(name) { None } else { Some(stored_text(name, budget)?) };
            speakers.push((risunest_records::root::copy(id, budget)?, name))?;
        }
        let speakers = Speakers(speakers);
        let mut messages = Vec::new();
        for message in get(conversation, "message", budget)?.stored_list() {
            budget.work(1)?;
            messages.push(speakers.message(message, &character_name, true, budget)?);
        }

        // A chat without a greeting of its own shows the character's.
        let greeting = match get(conversation, "fmIndex", budget)? { index if nullish(index) => get(character, "firstMsgIndex", budget)?, index => index };
        let greeting = greeting.stored_number(budget)?.unwrap_or(-1.0) + 1.0;
        let mut variables = ChatVariables::default();
        for (key, value) in get(conversation, "scriptstate", budget)?.stored_fields() {
            budget.work(1)?;
            let units: Vec<u16> = key.units().collect();
            if units.first() != Some(&(b'$' as u16)) { continue; }
            variables.state.push((Text::from_units(&units[1..], budget)?, value.stored_text(budget)?));
        }
        for template in [get(character, "defaultVariables", budget)?, get(root, "templateDefaultVariables", budget)?] {
            parse_key_value(template, &mut variables.defaults, budget)?;
        }

        Ok(Self {
            entries, messages, history_start: 0, username: stored_text(get(root, "username", budget)?, budget)?, greeting, variables, settings,
            history: None, character_name, speakers, record_entries: [0; 2],
        })
    }
}

/// A character override falls back to the root setting and then the database load default.
fn numeric_setting(settings: &Value, root: &Value, name: &str, root_name: &str, default: f64, budget: &Budget) -> Result<f64, StageError> {
    if let Some(value) = get(settings, name, budget)?.stored_number(budget)? {
        return Ok(value);
    }
    Ok(get(root, root_name, budget)?.stored_number(budget)?.unwrap_or(default))
}

/// `parseKeyValue(template)` (`src/ts/util.ts:939`): `key=value` lines whose key and value are both nonempty; only
/// the text between the first and second `=` is the value.
fn parse_key_value(template: &Value, output: &mut Vec<(Text, Text)>, budget: &Budget) -> Result<(), StageError> {
    let Value::Text(template) = template else { return Ok(()) };
    let units: Vec<u16> = template.units().collect();
    budget.work(units.len())?;
    for line in units.split(|unit| *unit == b'\n' as u16) {
        let mut parts = line.split(|unit| *unit == b'=' as u16);
        let key = parts.next().unwrap_or(&[]);
        let value = parts.next().unwrap_or(&[]);
        if !key.is_empty() && !value.is_empty() { output.push((Text::from_units(key, budget)?, Text::from_units(value, budget)?)); }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Force { None, Activate, Deactivate }

struct Inject { operation: InjectOperation, location: Vec<u16>, param: Vec<u16>, lore: bool }

struct Active {
    depth: f64,
    position: Text,
    prompt: OwnedVec<u16>,
    role: Role,
    order: f64,
    tokens: u32,
    priority: f64,
    source: Text,
    inject: Option<Inject>,
}

struct Query { keys: Arc<[SearchKey]>, negative: bool, all: bool }

/// An entry the pass in progress activates.
struct Pending {
    index: usize,
    active: Active,
    keep: bool,
    dont: bool,
    recursive: Option<bool>,
}

/// The token count of an activated entry and the writes on either side of it.
struct Planned {
    index: usize,
    /// The CBS output, until it is counted.
    text: Option<Text>,
    before: Vec<Effect>,
    after: Vec<Effect>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase { Ready, Counting, Finished }

/// Whether selection can be discarded and repeated by a compatibility implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LorePolicy { FallbackAllowed, Owned }

/// The operation that returned selection's terminal error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LorePhase { Evaluate, Content, Count, Keep, Dont, Recursive, Finish }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoreFailureSite { pub entry: Option<usize>, pub phase: LorePhase }

/// `loadLoreBookV3Prompt` over a [`LoreInput`], with CBS, token counting, regex keys and `Math.random()` supplied
/// by the caller's stages.
pub struct LoreSelection<P, C, E, R> {
    input: LoreInput,
    processor: P,
    counter: C,
    patterns: E,
    rng: R,
    phase: Phase,
    policy: LorePolicy,
    current_site: LoreFailureSite,
    failure_site: Option<LoreFailureSite>,
    pending: Option<(Pending, Text)>,
    started: bool,
    /// The entry the pass in progress looks at next.
    index: usize,
    /// `matching`: a recursive activation in this pass asks for another one.
    again: bool,
    activated: Vec<bool>,
    actives: Vec<Active>,
    recursive_views: Vec<RecursiveView>,
    recursive_index: RecursiveIndex,
    base_rows: HashMap<usize, BaseRow>,
    regexes: Vec<(Vec<u16>, Option<Box<dyn Pattern + Send>>)>,
    primary_keys: Vec<Option<Arc<[SearchKey]>>>,
    secondary_keys: Vec<Option<Arc<[SearchKey]>>>,
    /// Whether `match_log` is kept.
    logged: bool,
    match_log: Vec<LoreMatch>,
    /// Whether an entry has regex keys, which read a text as written.
    regex_keys: bool,
    effects: Vec<Effect>,
    /// One per entry of `actives`.
    planned: Vec<Planned>,
    counted: usize,
    /// Where planning stopped on an error other than a decline, which follows the planned counts.
    failure: Option<(StageError, LoreFailureSite)>,
    /// A token count TS could not repeat has gone to the host (`risunest_ir::stage::HostKind::commits`): a Google
    /// Cloud `countTokens` request, not a plugin tokenizer count.
    committed: bool,
}

impl<P, C, E, R> LoreSelection<P, C, E, R>
where P: TextProcessor, C: TokenCounter, E: PatternEngine, R: Rng {
    pub fn new(input: LoreInput, processor: P, counter: C, patterns: E, rng: R) -> Self {
        Self::with_policy(input, processor, counter, patterns, rng, LorePolicy::FallbackAllowed)
    }

    pub fn with_policy(input: LoreInput, processor: P, counter: C, patterns: E, rng: R, policy: LorePolicy) -> Self {
        Self {
            input, processor, counter, patterns, rng, phase: Phase::Ready, policy,
            current_site: LoreFailureSite { entry: None, phase: LorePhase::Evaluate }, failure_site: None, pending: None,
            started: false, index: 0, again: false,
            activated: Vec::new(), actives: Vec::new(), recursive_views: Vec::new(), recursive_index: RecursiveIndex::default(),
            base_rows: HashMap::new(), regexes: Vec::new(), primary_keys: Vec::new(), secondary_keys: Vec::new(),
            logged: false, match_log: Vec::new(), regex_keys: false, effects: Vec::new(), planned: Vec::new(), counted: 0,
            failure: None, committed: false,
        }
    }

    /// Keeps `matchLog`, a copy of the whole scanned text for each match. Without it the log stays empty, and an
    /// exclude-all search stops at the first pair that does not match.
    pub fn with_match_log(self) -> Self { Self { logged: true, ..self } }

    /// The first terminal error site, retained after draining; suspended work has no terminal site.
    pub fn failure_site(&self) -> Option<LoreFailureSite> { self.failure_site }

    fn at(&mut self, phase: LorePhase, entry: Option<usize>) { self.current_site = LoreFailureSite { entry, phase }; }

    /// `matchLog` before completion or after an error. A finished selection moves it into [`LoreOutput::match_log`].
    pub fn match_log(&self) -> &[LoreMatch] { &self.match_log }

    /// The chat variable writes made so far and not yet returned. TS writes each one to the store as it happens, so
    /// after `select` or `resume` returns an error these are the writes TS made before it threw: an owner that does
    /// not fall back to TS applies them, then surfaces the error. A fallback-allowed decline returns none, since
    /// the owner then runs TS, which has made none of them yet. After completion they are in [`LoreOutput::effects`] instead
    /// and this is empty.
    pub fn take_effects(&mut self) -> Vec<Effect> { std::mem::take(&mut self.effects) }

    /// Returns the stages, so an owner can keep using them after selection. After an error, a decline included, the
    /// processor has already been given (`apply`) the completed keep/dont writes. Fallback-allowed planning can
    /// also have applied speculative writes that reached no store and that TS never makes
    /// because it throws first: an owner discards it after an error.
    pub fn into_parts(self) -> (P, C, E, R) { (self.processor, self.counter, self.patterns, self.rng) }

    /// Every pass up to the token counts, which nothing here reads.
    fn plan(&mut self, budget: &Budget) -> Result<(), StageError> {
        loop {
            self.at(LorePhase::Evaluate, (self.index < self.input.entries.as_slice().len()).then_some(self.index));
            budget.work(1)?;
            if self.index >= self.input.entries.as_slice().len() {
                if !self.again { return Ok(()); }
                self.again = false;
                self.index = 0;
                continue;
            }
            let Some(pending) = self.evaluate(self.index, budget)? else {
                self.index += 1;
                continue;
            };
            // `tokenize(risuChatParser(content, {chara: char}))`; the parse runs without `runVar`.
            self.at(LorePhase::Content, Some(pending.index));
            let content = Text::from_units(pending.active.prompt.as_slice(), budget)?;
            let output = self.processor.process(&content, &TextContext::default(), budget)?;
            for effect in &output.effects { Self::observe(&mut self.input.variables, effect, budget)?; }
            let index = pending.index;
            self.activate(pending, Planned { index, text: Some(output.text), before: output.effects, after: Vec::new() }, budget)?;
        }
    }

    /// The counts in activation order, then the error planning stopped at or the output.
    fn count(&mut self, budget: &Budget) -> Result<Step<LoreOutput>, StageError> {
        while self.counted < self.planned.len() {
            self.at(LorePhase::Count, Some(self.planned[self.counted].index));
            let planned = &mut self.planned[self.counted];
            self.effects.append(&mut planned.before);
            let text = planned.text.as_ref().ok_or_else(|| invalid("count"))?;
            let step = self.counter.count(TokenInput::Text(text), budget)?;
            match step {
                Step::NeedsHost(request) => {
                    self.committed |= request.kind().commits();
                    self.phase = Phase::Counting;
                    return Ok(Step::NeedsHost(request));
                }
                Step::Done(tokens) => self.record_count(tokens),
            }
        }
        if let Some((error, site)) = self.failure.take() { self.current_site = site; return Err(error); }
        self.at(LorePhase::Finish, None);
        self.finish(budget).map(Step::Done)
    }

    fn record_count(&mut self, tokens: u32) {
        let planned = &mut self.planned[self.counted];
        planned.text = None;
        self.actives[self.counted].tokens = tokens;
        self.effects.append(&mut planned.after);
        self.counted += 1;
    }

    /// An error once planning is done. Until a request that commits a decline stays one and returns no writes; after
    /// it, falling back to TS would repeat the request, so the decline fails selection under its name.
    fn settle(&mut self, error: StageError) -> StageError {
        self.phase = Phase::Finished;
        self.release_history();
        self.failure_site.get_or_insert(self.current_site);
        if self.policy == LorePolicy::Owned { return error; }
        match error {
            StageError::Unsupported(name) if !self.committed => {
                self.effects.clear();
                StageError::Unsupported(name)
            }
            StageError::Unsupported(name) => StageError::Invalid(name),
            error => error,
        }
    }

    /// A write made by the CBS evaluation, kept for later `getChatVar` reads.
    fn observe(variables: &mut ChatVariables, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        if let Effect::ChatVariable { name, value } = effect {
            let value = value.stored_text(budget)?;
            variables.set(name, value.as_ref(), budget)?;
        }
        Ok(())
    }

    fn variable_effect(&mut self, prefix: &str, index: usize, budget: &Budget) -> Result<Effect, StageError> {
        let mut name = Text::from_str(prefix, budget)?;
        name.append(&self.input.entries.as_slice()[index].variable_suffix(budget)?)?;
        let value = Text::from_str("true", budget)?;
        self.input.variables.set(&name, Some(&value), budget)?;
        Ok(Effect::ChatVariable { name, value: Value::Text(value) })
    }

    fn write_variable(&mut self, prefix: &str, index: usize, budget: &Budget) -> Result<Effect, StageError> {
        let effect = self.variable_effect(prefix, index, budget)?;
        self.processor.apply(&effect, budget)?;
        Ok(effect)
    }

    fn write_owned(&mut self, prefix: &str, index: usize, budget: &Budget) -> Result<(), StageError> {
        let effect = self.variable_effect(prefix, index, budget)?;
        self.effects.push(effect);
        self.processor.apply(self.effects.last().expect("completed variable"), budget)
    }

    /// The content of an activated entry as later searches read it.
    fn recursive_view(&self, active: &Active, budget: &Budget) -> Result<RecursiveView, StageError> {
        let content = active.prompt.as_slice();
        let source = if self.logged {
            let mut source = Text::from_str("lorebook ", budget)?;
            source.append(&active.source)?;
            Some(source)
        } else { None };
        Ok(RecursiveView {
            normalized: Normalized::new(content, budget)?, source,
            content: if self.regex_keys { Some(Text::from_units(content, budget)?) } else { None },
        })
    }

    fn activate(&mut self, pending: Pending, mut planned: Planned, budget: &Budget) -> Result<(), StageError> {
        let Pending { index, active, keep, dont, recursive } = pending;
        self.at(LorePhase::Recursive, Some(index));
        let view = if recursive.unwrap_or(self.input.settings.recursive_scanning) { Some(self.recursive_view(&active, budget)?) } else { None };
        if keep { self.at(LorePhase::Keep, Some(index)); planned.after.push(self.write_variable("__internal_ka_", index, budget)?); }
        if dont { self.at(LorePhase::Dont, Some(index)); planned.after.push(self.write_variable("__internal_da_", index, budget)?); }
        self.actives.push(active);
        self.planned.push(planned);
        self.activated[index] = true;
        if let Some(view) = view {
            self.again = true;
            self.recursive_views.push(view);
        }
        self.index = index + 1;
        Ok(())
    }

    fn run_owned(&mut self, budget: &Budget) -> Result<Step<LoreOutput>, StageError> {
        loop {
            self.at(LorePhase::Evaluate, (self.index < self.input.entries.as_slice().len()).then_some(self.index));
            budget.work(1)?;
            if self.index >= self.input.entries.as_slice().len() {
                if !self.again {
                    self.at(LorePhase::Finish, None);
                    return self.finish(budget).map(Step::Done);
                }
                self.again = false;
                self.index = 0;
                continue;
            }
            let Some(pending) = self.evaluate(self.index, budget)? else {
                self.index += 1;
                continue;
            };
            self.at(LorePhase::Content, Some(pending.index));
            let content = Text::from_units(pending.active.prompt.as_slice(), budget)?;
            let output = self.processor.process(&content, &TextContext::default(), budget)?;
            let first = self.effects.len();
            self.effects.extend(output.effects);
            for effect in &self.effects[first..] { Self::observe(&mut self.input.variables, effect, budget)?; }
            self.at(LorePhase::Count, Some(pending.index));
            self.pending = Some((pending, output.text));
            let text = &self.pending.as_ref().expect("pending count").1;
            match self.counter.count(TokenInput::Text(text), budget)? {
                Step::NeedsHost(request) => {
                    self.committed |= request.kind().commits();
                    self.phase = Phase::Counting;
                    return Ok(Step::NeedsHost(request));
                }
                Step::Done(tokens) => self.complete_owned(tokens, budget)?,
            }
        }
    }

    fn complete_owned(&mut self, tokens: u32, budget: &Budget) -> Result<(), StageError> {
        let (pending, _) = self.pending.take().ok_or_else(|| invalid("count"))?;
        let Pending { index, mut active, keep, dont, recursive } = pending;
        active.tokens = tokens;
        if keep { self.at(LorePhase::Keep, Some(index)); self.write_owned("__internal_ka_", index, budget)?; }
        if dont { self.at(LorePhase::Dont, Some(index)); self.write_owned("__internal_da_", index, budget)?; }
        self.at(LorePhase::Recursive, Some(index));
        let view = if recursive.unwrap_or(self.input.settings.recursive_scanning) { Some(self.recursive_view(&active, budget)?) } else { None };
        self.actives.push(active);
        self.activated[index] = true;
        if let Some(view) = view { self.again = true; self.recursive_views.push(view); }
        self.index = index + 1;
        Ok(())
    }

    /// One iteration of the entry loop up to the token count: `None` when the entry stays inactive.
    fn evaluate(&mut self, i: usize, budget: &Budget) -> Result<Option<Pending>, StageError> {
        if self.activated[i] { return Ok(None); }
        let chat_length = self.input.total_messages() as f64 + 1.0;
        let entries = self.input.entries.as_mut_slice();
        if !entries[i].always_active && !entries[i].has_key() { return Ok(None); }
        let mut activated = true;
        if entries[i].is_child() {
            activated = false;
            let parent = (0..i).find(|j| entries[*j].id.strict_equals(&entries[i].id));
            // Each entry looked at compares its id, a string one unit by unit.
            let id_units = match &entries[i].id { LoreId::Text(id) => id.len_units(), _ => 0 };
            budget.work(parent.map_or(i, |j| j + 1).saturating_mul(id_units.saturating_add(1)))?;
            if let Some(j) = parent {
                if !self.activated[j] {
                    let comment = entries[j].comment.copy(budget)?;
                    let content = entries[j].content.copy(budget)?;
                    let entry = &mut entries[i];
                    entry.comment = comment;
                    entry.content = content;
                    entry.always_active = true;
                    activated = true;
                }
            }
        }

        let settings = self.input.settings;
        let mut keep = false;
        let mut dont = false;
        let mut position = Vec::<u16>::new();
        let mut inject: Option<Inject> = None;
        let mut depth = 0.0;
        let mut scan_depth = settings.scan_depth;
        let order = entries[i].insertorder;
        let mut priority = order;
        let mut force = Force::None;
        let mut role = Role::System;
        let mut queries: Vec<Query> = Vec::new();
        let mut full_word = settings.full_word_matching;
        let mut dont_search_recursive = false;
        let mut item_recursive: Option<bool> = None;

        let entry = &entries[i];
        let variables = &self.input.variables;
        let greeting = self.input.greeting;
        let rng = &mut self.rng;
        let content = decorators::parse(&entry.content, budget, |name, args| {
            let first = args.first();
            let arg_is = |values: &[&str]| first.and_then(Text::as_unicode).is_some_and(|arg| values.contains(&arg));
            let joined = || -> Vec<u16> {
                let mut joined = Vec::new();
                for (index, arg) in args.iter().enumerate() {
                    if index != 0 { joined.push(b' ' as u16); }
                    joined.extend(arg.units());
                }
                joined
            };
            let name = String::from_utf16(name).unwrap_or_default();
            Ok(match name.as_str() {
                "end" => { position = "depth".encode_utf16().collect(); depth = 0.0; true }
                "activate_only_after" => {
                    let int = parse_int(first);
                    if int.is_nan() { return Ok(false); }
                    if chat_length < int { activated = false; }
                    true
                }
                "activate_only_every" => {
                    let int = parse_int(first);
                    if int.is_nan() { return Ok(false); }
                    if chat_length % int != 0.0 { activated = false; }
                    true
                }
                "keep_activate_after_match" | "dont_activate_after_match" => {
                    let keep_name = name == "keep_activate_after_match";
                    let mut variable = Text::from_str(if keep_name { "__internal_ka_" } else { "__internal_da_" }, budget)?;
                    variable.append(&entry.variable_suffix(budget)?)?;
                    if variables.get(&variable, budget)?.equals_ascii(b"true") {
                        force = if keep_name { Force::Activate } else { Force::Deactivate };
                    } else if keep_name { keep = true; } else { dont = true; }
                    false
                }
                "depth" | "reverse_depth" => {
                    let int = parse_int(first);
                    if int.is_nan() { return Ok(false); }
                    depth = int;
                    position = name.encode_utf16().collect();
                    true
                }
                "role" => match first.and_then(Text::as_unicode) {
                    Some("user") => { role = Role::User; true }
                    Some("assistant") => { role = Role::Assistant; true }
                    Some("system") => { role = Role::System; true }
                    _ => false,
                },
                "scan_depth" => { scan_depth = parse_int(first); true }
                "is_greeting" => {
                    let int = parse_int(first);
                    if int.is_nan() { return Ok(false); }
                    if greeting != int { activated = false; }
                    true
                }
                "position" => {
                    // `arg[0].startsWith` throws on a missing argument.
                    let Some(first) = first else { return Err(invalid("lore-position-argument")) };
                    let units: Vec<u16> = first.units().collect();
                    if units.starts_with(&[b'p' as u16, b't' as u16, b'_' as u16])
                        || arg_is(&["after_desc", "before_desc", "personality", "scenario"]) {
                        position = units;
                        true
                    } else { false }
                }
                "inject_lore" | "inject_at" => {
                    let lore = name == "inject_lore";
                    let inject = inject.get_or_insert_with(|| Inject { operation: InjectOperation::Append, location: Vec::new(), param: Vec::new(), lore });
                    inject.location = joined();
                    inject.lore = lore;
                    true
                }
                "inject_replace" | "inject_prepend" => {
                    let operation = if name == "inject_replace" { InjectOperation::Replace } else { InjectOperation::Prepend };
                    let inject = inject.get_or_insert_with(|| Inject { operation, location: Vec::new(), param: Vec::new(), lore: false });
                    inject.operation = operation;
                    inject.param = joined();
                    true
                }
                "ignore_on_max_context" => { priority = -1000.0; true }
                "additional_keys" | "exclude_keys" | "exclude_keys_all" => {
                    let keys: Vec<Vec<u16>> = args.iter().map(|arg| arg.units().collect()).collect();
                    queries.push(Query {
                        keys: parse_search_keys(&keys, budget)?.into(),
                        negative: name != "additional_keys",
                        all: name == "exclude_keys_all",
                    });
                    true
                }
                "match_full_word" => { full_word = true; true }
                "match_partial_word" => { full_word = false; true }
                "activate" => { force = Force::Activate; true }
                "dont_activate" => { force = Force::Deactivate; true }
                "disable_ui_prompt" => arg_is(&["post_history_instructions", "system_prompt"]),
                "probability" => {
                    if rng.random()? * 100.0 > parse_int(first) { activated = false; }
                    true
                }
                "priority" => { priority = parse_int(first); true }
                "unrecursive" => { item_recursive = Some(false); true }
                "recursive" => { item_recursive = Some(true); true }
                "no_recursive_search" => { dont_search_recursive = true; true }
                // `instruct_depth`, `reverse_instruct_depth`, `instruct_scan_depth`, `is_user_icon` and unknown names.
                _ => false,
            })
        })?;

        let always_active = self.input.entries.as_slice()[i].always_active;
        if activated && force == Force::None && !always_active {
            queries.push(Query { keys: self.search_keys(i, false, budget)?, negative: false, all: false });
            let entry = &self.input.entries.as_slice()[i];
            if entry.has_secondkey() && entry.selective {
                queries.push(Query { keys: self.search_keys(i, true, budget)?, negative: false, all: false });
            }
            let regex = self.input.entries.as_slice()[i].use_regex;
            for query in &queries {
                let result = self.search(&query.keys, scan_depth, regex, full_word, query.all, dont_search_recursive, budget)?;
                if result == query.negative { activated = false; break; }
            }
        }
        match force {
            Force::Activate => activated = true,
            Force::Deactivate => activated = false,
            Force::None => {}
        }
        if !activated { return Ok(None); }

        let entry = &self.input.entries.as_slice()[i];
        // `comment || `lorebook ${i}``.
        let source = if entry.comment.len_units() == 0 {
            Text::from_str(&format!("lorebook {i}"), budget)?
        } else {
            entry.comment.copy(budget)?
        };
        let mut prompt = OwnedVec::new(budget)?;
        prompt.extend(&content.units().collect::<Vec<_>>())?;
        Ok(Some(Pending {
            index: i,
            active: Active { depth, position: Text::from_units(&position, budget)?, prompt, role, order, tokens: 0, priority, source, inject },
            keep, dont, recursive: item_recursive,
        }))
    }

    /// `getPrimarySearchKeys(i)` or `getSecondarySearchKeys(i)`.
    fn search_keys(&mut self, i: usize, secondary: bool, budget: &Budget) -> Result<Arc<[SearchKey]>, StageError> {
        let cache = if secondary { &mut self.secondary_keys } else { &mut self.primary_keys };
        if cache[i].is_none() {
            let entry = &self.input.entries.as_slice()[i];
            let key = if secondary { &entry.secondkey } else { &entry.key };
            cache[i] = Some(parse_search_keys(&split_keys(key, budget)?, budget)?.into());
        }
        Ok(Arc::clone(cache[i].as_ref().expect("cached keys")))
    }

    /// `getRegex(raw)`: the compiled `/source/flags` key, `None` when it is not one or JS rejects it.
    fn regex(&mut self, raw: &[u16], budget: &Budget) -> Result<Option<usize>, StageError> {
        if let Some(index) = self.regexes.iter().position(|(key, _)| key == raw) {
            return Ok(self.regexes[index].1.as_ref().map(|_| index));
        }
        let compiled = match regex_literal(raw) {
            None => None,
            Some((source, flags)) => {
                match self.patterns.compile(&Text::from_units(source, budget)?, &Text::from_units(flags, budget)?, budget) {
                    Ok(pattern) => Some(pattern),
                    // The `SyntaxError` `new RegExp` throws. A pattern the engine cannot run declines instead.
                    Err(StageError::Invalid(name)) if name == "regex-syntax" => None,
                    Err(error) => return Err(error),
                }
            }
        };
        let found = compiled.is_some();
        self.regexes.push((raw.to_vec(), compiled));
        Ok(found.then_some(self.regexes.len() - 1))
    }

    /// `searchMatch`.
    #[allow(clippy::too_many_arguments)]
    fn search(&mut self, keys: &[SearchKey], scan_depth: f64, regex: bool, full_word: bool, all: bool, dont_search_recursive: bool,
        budget: &Budget) -> Result<bool, StageError> {
        if keys.is_empty() { return Ok(!regex && all); }
        let mut patterns = Vec::new();
        if regex {
            for key in keys {
                match self.regex(&key.raw, budget)? {
                    Some(index) => patterns.push(index),
                    None => return Ok(false),
                }
            }
        }
        // A regex search stops at the first match, exclude-all at the first miss. Its log has every matching pair, also
        // those after a miss.
        let all = all && !regex;
        let logged = self.logged;
        let mut all_matched = true;
        // The result once a text decides it.
        let mut decide = |data: Option<&Text>, normalized: &Normalized, log: &dyn Fn() -> Result<(Text, Text), StageError>| -> Result<Option<bool>, StageError> {
            for (at, key) in keys.iter().enumerate() {
                budget.work(1)?;
                let hit = if regex {
                    let pattern = self.regexes[patterns[at]].1.as_ref().expect("compiled regex");
                    pattern.exec(data.expect("the text of a regex key"), 0, budget)?.is_some()
                } else {
                    normalized.has(key, full_word, budget)?
                };
                if hit {
                    if logged {
                        let (source, prompt) = log()?;
                        self.match_log.push(LoreMatch { prompt, source, activated: Text::from_units(&key.raw, budget)? });
                    }
                    if !all { return Ok(Some(true)); }
                } else {
                    if all && !logged { return Ok(Some(false)); }
                    all_matched = false;
                }
            }
            Ok(None)
        };
        let input = &self.input;
        let total = input.total_messages();
        let start = slice_start(total, scan_depth).max(input.history_start);
        // A quarter of the stage's memory stays free for the rest of the selection. Rows past it are read by each search.
        let room = budget.limits().max_owned_bytes / 4 * 3;
        for (offset, index) in (start..total).enumerate() {
            budget.work(1)?;
            let streamed;
            let row = match self.base_rows.entry(index) {
                Entry::Occupied(row) => &*row.into_mut(),
                Entry::Vacant(slot) => {
                    let row = input.base_row(index, self.regex_keys, logged, budget)?;
                    if budget.owned_bytes() <= room { &*slot.insert(row) } else { streamed = row; &streamed }
                }
            };
            let message = input.message(index, &row.message);
            let log = || message.expect("the message of a match log").log(offset, &input.username, !regex, budget);
            if let Some(found) = decide(message.map(|message| &message.data), &row.normalized, &log)? { return Ok(found); }
        }
        let recursive: &[RecursiveView] = if dont_search_recursive { &[] } else { &self.recursive_views };
        for (i, views) in recursive.chunks(BLOCK).enumerate() {
            let mut candidates = if all || regex { u64::MAX } else { self.recursive_index.candidates(i, views, keys, budget)? };
            candidates &= u64::MAX >> (BLOCK - views.len());
            while candidates != 0 {
                let view = &views[candidates.trailing_zeros() as usize];
                let log = || Ok((view.source.as_ref().expect("the source of a match log").copy(budget)?,
                    match &view.content { Some(content) if regex => content.copy(budget)?, _ => Text::from_units(view.normalized.units(), budget)? }));
                if let Some(found) = decide(view.content.as_ref(), &view.normalized, &log)? { return Ok(found); }
                candidates &= candidates - 1;
            }
        }
        Ok(all && all_matched)
    }

    fn release_history(&mut self) {
        self.input.history = None;
        self.base_rows = HashMap::new();
    }

    /// Priority sort, token budget, order sort, `@@inject_lore` and the final reverse.
    fn finish(&mut self, budget: &Budget) -> Result<LoreOutput, StageError> {
        self.phase = Phase::Finished;
        self.release_history();
        self.recursive_index = RecursiveIndex::default();
        self.recursive_views.clear();
        let mut actives: Vec<Option<Active>> = std::mem::take(&mut self.actives).into_iter().map(Some).collect();
        let priorities: Vec<f64> = actives.iter().map(|active| active.as_ref().map_or(0.0, |active| active.priority)).collect();
        let orders: Vec<f64> = actives.iter().map(|active| active.as_ref().map_or(0.0, |active| active.order)).collect();
        let tokens: Vec<f64> = actives.iter().map(|active| active.as_ref().map_or(0.0, |active| active.tokens as f64)).collect();
        let mut sorted: Vec<usize> = (0..actives.len()).collect();
        sort_descending(&mut sorted, &|index| priorities[index], budget)?;
        let mut used = 0.0;
        let mut kept: Vec<usize> = sorted.into_iter().filter(|index| {
            if used + tokens[*index] <= self.input.settings.token_budget { used += tokens[*index]; true } else { false }
        }).collect();
        sort_descending(&mut kept, &|index| orders[index], budget)?;
        let is_lore = |active: &Option<Active>| active.as_ref().and_then(|active| active.inject.as_ref()).is_some_and(|inject| inject.lore);
        let injections: Vec<usize> = kept.iter().copied().filter(|index| is_lore(&actives[*index])).collect();
        let mut remaining: Vec<usize> = kept.into_iter().filter(|index| !is_lore(&actives[*index])).collect();
        for lore in injections {
            let lore = actives[lore].take().expect("injected lore");
            let inject = lore.inject.as_ref().expect("inject");
            // Each candidate compares its source with the location.
            budget.work(remaining.len().saturating_add(1).saturating_mul(inject.location.len().saturating_add(1)))?;
            let Some(target) = remaining.iter().copied().find(|index| {
                actives[*index].as_ref().is_some_and(|active| active.source.units().eq(inject.location.iter().copied()))
            }) else { continue };
            let target = actives[target].as_mut().expect("target lore");
            // Prepending and replacing copy the target, and the copy is charged, so many injections into one long
            // target stop at the work limit.
            match inject.operation {
                InjectOperation::Append => {
                    target.prompt.push(b' ' as u16)?;
                    target.prompt.extend(lore.prompt.as_slice())?;
                }
                InjectOperation::Prepend => {
                    let mut prompt = OwnedVec::new(budget)?;
                    prompt.extend(lore.prompt.as_slice())?;
                    prompt.push(b' ' as u16)?;
                    prompt.extend(target.prompt.as_slice())?;
                    target.prompt = prompt;
                }
                InjectOperation::Replace => {
                    target.prompt = replace_first(target.prompt.as_slice(), &inject.param, lore.prompt.as_slice(), budget)?;
                }
            }
        }
        remaining.reverse();
        let mut fragments = Vec::with_capacity(remaining.len());
        for index in remaining {
            let active = actives[index].take().expect("active lore");
            let inject = match active.inject {
                Some(inject) => Some(LoreInject {
                    operation: inject.operation, location: Text::from_units(&inject.location, budget)?,
                    param: Text::from_units(&inject.param, budget)?, lore: inject.lore,
                }),
                None => None,
            };
            fragments.push(LoreFragment {
                position: active.position, prompt: Text::from_units(active.prompt.as_slice(), budget)?, role: active.role,
                depth: active.depth, order: active.order, priority: active.priority, tokens: active.tokens,
                source: active.source, inject,
            });
        }
        Ok(LoreOutput { fragments, effects: std::mem::take(&mut self.effects), match_log: std::mem::take(&mut self.match_log) })
    }
}

impl<P, C, E, R> LoreSelector for LoreSelection<P, C, E, R>
where P: TextProcessor, C: TokenCounter, E: PatternEngine, R: Rng {
    fn apply_preparation_effect(&mut self, effect: &Effect, budget: &Budget) -> Result<(), StageError> {
        if self.started { return Err(invalid("lore-apply")); }
        match effect {
            Effect::ObservedHistory { source } => {
                self.input.observe_history(source.clone());
                return Ok(());
            }
            Effect::Message(edit) => {
                if let Some(history) = &mut self.input.history { return history.apply(edit, budget); }
                if let MessageEdit::SetData { index, data } = edit {
                    let messages = &mut self.input.messages;
                    if let Some(at) = risunest_records::edits::window_at_index(*index, self.input.history_start, messages.len()) {
                        messages[at].data = stored_text(data, budget)?;
                    }
                }
                return Ok(());
            }
            Effect::CharacterValue { field, value } if field.equals_ascii(b"globalLore") => return self.input.replace_record_entries(0, value, budget),
            Effect::ChatField { field, value } if field.equals_ascii(b"localLore") => return self.input.replace_record_entries(1, value, budget),
            _ => {}
        }
        Self::observe(&mut self.input.variables, effect, budget)
    }

    fn take_effects(&mut self) -> Vec<Effect> { LoreSelection::take_effects(self) }

    fn select(&mut self, budget: &Budget) -> Result<Step<LoreOutput>, StageError> {
        if self.started { return Err(invalid("select")); }
        self.started = true;
        // A preparation effect may have replaced either list since capture.
        let count = self.input.entries.as_slice().len();
        self.activated.resize(count, false);
        self.primary_keys.resize(count, None);
        self.secondary_keys.resize(count, None);
        self.regex_keys = self.input.entries.as_slice().iter().any(|entry| entry.use_regex);
        if self.policy == LorePolicy::Owned { return self.run_owned(budget).map_err(|error| self.settle(error)); }
        match self.plan(budget) {
            Ok(()) => {}
            Err(StageError::Unsupported(name)) => {
                return Err(self.settle(StageError::Unsupported(name)));
            }
            Err(error) => self.failure = Some((error, self.current_site)),
        }
        self.release_history();
        self.count(budget).map_err(|error| self.settle(error))
    }

    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<LoreOutput>, StageError> {
        if self.phase != Phase::Counting { return Err(invalid("resume")); }
        let step = match self.counter.resume(reply, budget) {
            Ok(Step::NeedsHost(request)) => Ok(Step::NeedsHost(request)),
            Ok(Step::Done(tokens)) => {
                self.phase = Phase::Ready;
                if self.policy == LorePolicy::Owned {
                    self.complete_owned(tokens, budget).and_then(|()| self.run_owned(budget))
                } else {
                    self.record_count(tokens);
                    self.count(budget)
                }
            }
            Err(error) => Err(error),
        };
        step.map_err(|error| self.settle(error))
    }
}
