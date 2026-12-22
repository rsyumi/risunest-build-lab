//! Card and selected-module Lua triggers and edit listeners for input and Send:
//! the static screen that runs before reservation and the owned run's answers through the process's Lua workers.

use super::{host_port::{self, DialogReply, HostPort}, inputs::{array, truth, unsupported, PreparationError, PreparationSnapshot},
    ollama_decode::Cancellation, ollama_transport::TransportLimits, operation::StoredHistory, owner::OutputLua,
    lua_models::{self, ModelHost, Models}, redraw::RedrawSink};
use crate::persistent_store::commands::hypa::native_cache::NativeCache;
use futures::{executor::block_on, future::LocalBoxFuture, FutureExt};
use crate::native_script::lua_thread::{history_projection, ConversationSnapshot, Deadlines, Gate, HostAnswer, HostCall, LuaFailure, LuaJob,
    LuaResponse, LuaThread, LuaThreadConfig, NestedCall, RequestListenerNoticeSink, CALL_QUEUE, HOST_API, MODULES, OWNER_API, RECORD_WRITE_API, REDRAW_API,
    WRAPPER};
use crate::persistent_store::script_access::owned_value_bytes;
use risunest_ir::stage::{Effect, HostReply, HostRequest, LuaMode, LuaTrigger, LuaView, PageCall, ScriptMode, StageError, TriggerMode, TriggerRequest};
use risunest_ir::{Budget, Charge, Error as IrError, Text, Value as Ir};
use risunest_native_lua_experimental::Limits;
use risunest_triggers::{input::TriggerInput, runner::{self, LuaSource}};
use serde_json::Value;
use std::{borrow::Cow, collections::{HashMap, VecDeque}, mem::size_of, sync::{mpsc::{self, RecvTimeoutError}, Arc, Mutex, OnceLock, PoisonError},
    ops::Range, time::{Duration, Instant}};

/// `scriptingEngineCacheEntries` of the default runtime profile (`src/ts/runtimePerformanceProfile.ts:35`).
const ENGINE_CACHE: usize = 16;
/// Names that reach globals without spelling them, so a source using them could call or define what the screen looks for.
const DYNAMIC: [&str; 8] = ["_G", "_ENV", "load", "loadstring", "rawget", "rawset", "getfenv", "setfenv"];
/// The Wasmoon profile the host runs before every engine's code, which declines parts of the standard library.
const PRELUDE: &str = include_str!("../../../crates/native-lua-experimental/src/wasmoon_prelude.lua");
/// Estimate per decoded row beside its strings, for its table and copies or intermediate tables in the round trip.
const ROW_BYTES: usize = 512;
/// What `json.lua` holds for one escape while it decodes a string: two parts and a substring.
const ESCAPE_BYTES: usize = 96;
/// How often the owned run's wait for the Lua thread looks for a hard stop of its send.
const POLL: Duration = Duration::from_millis(20);
/// The searches, requests and counts one Lua job runs at once. Later ones wait in the order the script made them.
const MAX_RUNNING: usize = 32;

fn lua_host(name: &str) -> PreparationError { PreparationError::Unsupported(format!("lua-host:{name}")) }

fn lua_std(name: &str) -> PreparationError { PreparationError::Unsupported(format!("lua-std:{name}")) }

/// The standard-library names the static screen declines as `lua-std:<name>`. The prelude declines the tables and
/// functions it marks as unsupported, while `string.dump` raises an ordinary Lua error if called at run time.
fn std_names() -> &'static [&'static str] {
    static NAMES: OnceLock<Vec<&'static str>> = OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names = Vec::new();
        for pattern in ["unsupported('", "decline('lua-std:"] {
            for (at, _) in PRELUDE.match_indices(pattern) {
                let name = PRELUDE[at + pattern.len()..].split('\'').next().unwrap_or_default();
                if !name.is_empty() && !names.contains(&name) { names.push(name); }
            }
        }
        names.push("string.dump");
        names
    })
}

/// The argument of a call written with at most one plain string literal: `()`, `('x')`, `("x")`, `'x'` or `"x"`.
fn argument(rest: &str) -> Option<Option<&str>> {
    fn literal(text: &str) -> Option<(&str, &str)> {
        let quote = text.chars().next().filter(|quote| matches!(quote, '"' | '\''))?;
        let (value, rest) = text[1..].split_once(quote)?;
        (!value.contains('\\')).then_some((value, rest))
    }
    let rest = rest.trim_start();
    match rest.strip_prefix('(').map(str::trim_start) {
        Some(inner) if inner.starts_with(')') => Some(None),
        Some(inner) => {
            let (value, after) = literal(inner)?;
            after.trim_start().starts_with(')').then_some(Some(value))
        }
        None => literal(rest).map(|(value, _)| Some(value)),
    }
}

/// The standard-library name a use of `word` reaches, `rest` being the source after it, unless the use is a call the
/// prelude serves: a full collection (`collectgarbage()`, `collectgarbage('collect')`) or `require` of a module the host
/// mounts.
fn std_use(word: &str, rest: &str) -> Option<&'static str> {
    let name = *std_names().iter().find(|name| name.rsplit('.').next() == Some(word))?;
    let served = match name {
        "collectgarbage" => matches!(argument(rest), Some(None | Some("collect"))),
        "require" => matches!(argument(rest), Some(Some(module)) if MODULES.iter().any(|(mounted, _)| *mounted == module)),
        _ => false,
    };
    (!served).then_some(name)
}

/// Whether a call of a host name under `gate` runs on the route: a start trigger holds a `ScriptingSafeIds` key, and a
/// `ScriptingLowLevelIds` key only with low-level access.
fn route_serves(gate: Gate, low_level: bool) -> bool {
    match gate {
        // `Stop` sets the stop of a call with the trigger's key; `Log` raises where `JSON.parse` throws.
        Gate::Served | Gate::Stop | Gate::Log | Gate::Record => true,
        // Without a low-level key the host refuses each call as TS does.
        Gate::LowLevel => !low_level,
        Gate::Always | Gate::Safe | Gate::ParsedPrompt => false,
    }
}

// Lua identifiers, with their byte offsets; words inside strings and comments count too.
fn identifiers(source: &str) -> impl Iterator<Item = (usize, &str)> {
    let word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let bytes = source.as_bytes();
    let mut index = 0;
    std::iter::from_fn(move || {
        while index < bytes.len() && !word(bytes[index]) { index += 1; }
        if index == bytes.len() { return None; }
        let start = index;
        while index < bytes.len() && word(bytes[index]) { index += 1; }
        Some((start, &source[start..index]))
    })
}

fn long_literal_len(source: &[u8]) -> Option<usize> {
    let after_bracket = source.strip_prefix(b"[")?;
    let equals = after_bracket.iter().take_while(|&&byte| byte == b'=').count();
    if after_bracket.get(equals) != Some(&b'[') { return None; }
    for (index, &byte) in source.iter().enumerate().skip(equals + 2) {
        if byte != b']' { continue; }
        let closing = &source[index + 1..];
        if closing.get(equals) == Some(&b']') && closing[..equals].iter().all(|&byte| byte == b'=') {
            return Some(index + equals + 2);
        }
    }
    Some(source.len())
}

fn short_literal_len(source: &[u8], quote: u8) -> usize {
    let mut index = 1;
    while let Some(&byte) = source.get(index) {
        index += 1;
        if byte == quote { return index; }
        if byte == b'\\' { index += 1; }
    }
    source.len()
}

// Literal and comment words can be retained by mode and member checks, but they are not direct host references.
fn non_code_ranges(source: &[u8]) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut index = 0;
    std::iter::from_fn(move || {
        while let Some(&byte) = source.get(index) {
            let rest = &source[index..];
            let length = match byte {
                b'\'' | b'"' => Some(short_literal_len(rest, byte)),
                b'[' => long_literal_len(rest),
                b'-' => rest.strip_prefix(b"--").map(|comment| 2 + long_literal_len(comment)
                    .unwrap_or_else(|| comment.iter().position(|&byte| matches!(byte, b'\r' | b'\n')).unwrap_or(comment.len()))),
                _ => None,
            };
            if let Some(length) = length {
                let start = index;
                index += length;
                return Some(start..index);
            }
            index += 1;
        }
        None
    })
}

// Each function the prelude defines by name (`function NAME(`), with the words of its text up to the next definition.
fn helpers(prelude: &'static str) -> Vec<(&'static str, Vec<&'static str>)> {
    let mut helpers: Vec<(&'static str, Vec<&'static str>)> = Vec::new();
    let mut words = identifiers(prelude).peekable();
    while let Some((at, word)) = words.next() {
        let defined = (word == "function").then(|| {
            let rest = prelude[at + word.len()..].trim_start();
            let name = rest.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).next().filter(|name| !name.is_empty())?;
            rest[name.len()..].trim_start().starts_with('(').then_some(name)
        }).flatten();
        match (defined, helpers.last_mut()) {
            (Some(name), _) => { words.next(); helpers.push((name, Vec::new())); }
            (None, Some((_, body))) => body.push(word),
            (None, None) => {}
        }
    }
    helpers
}

/// The names a source may not use, each with the host name its decline carries: every host name the route does not
/// serve, and every prelude helper that reaches one.
struct Profile { declined: HashMap<&'static str, &'static str> }

fn profile(low_level: bool, route: &Route) -> &'static Profile {
    static SEND: OnceLock<[Profile; 2]> = OnceLock::new();
    static INPUT: OnceLock<[Profile; 2]> = OnceLock::new();
    static PRESS: OnceLock<[Profile; 2]> = OnceLock::new();
    let (profiles, interactions) = match route {
        Route::Input => (&INPUT, false),
        Route::Send { .. } => (&SEND, true),
        Route::Press => (&PRESS, true),
    };
    let build = |low_level: bool| {
        let mut declined: HashMap<&'static str, &'static str> = HOST_API.iter()
            .filter(|(name, _, gate)| {
                let owner = *name == "sleep" || REDRAW_API.contains(name) || (interactions && OWNER_API.contains(name));
                !(route_serves(*gate, low_level) || owner)
            })
            .map(|(name, ..)| (*name, *name)).collect();
        let helpers = helpers(WRAPPER);
        loop {
            let reached: Vec<_> = helpers.iter().filter(|(helper, _)| !declined.contains_key(helper))
                .filter_map(|(helper, body)| body.iter().find_map(|word| declined.get(word)).map(|host| (*helper, *host))).collect();
            if reached.is_empty() { break; }
            declined.extend(reached);
        }
        Profile { declined }
    };
    &profiles.get_or_init(|| [build(false), build(true)])[usize::from(low_level)]
}

// The plain string argument of a direct `listenEdit` call and its byte offset within `call`.
fn listener(call: &str) -> Option<(&str, usize)> {
    let rest = call.trim_start().strip_prefix('(')?.trim_start();
    let quote = rest.chars().next().filter(|quote| matches!(quote, '"' | '\''))?;
    let offset = call.len() - rest.len() + quote.len_utf8();
    let (name, rest) = rest[1..].split_once(quote)?;
    rest.trim_start().starts_with(',').then_some((name, offset))
}

fn screen_code(code: &str, low_level: bool, output_trigger: bool, restrict_records: bool) -> Result<(), PreparationError> {
    screen_source(code, low_level, Route::Send { output_trigger, restrict_records })
}

enum Route { Input, Send { output_trigger: bool, restrict_records: bool }, Press }

fn screen_source(code: &str, low_level: bool, route: Route) -> Result<(), PreparationError> {
    // The host compiles the prelude and the code under its source limit, which TS does not have.
    if code.len() > Limits::default().source_bytes { return Err(lua_host("source-bytes")); }
    let profile = profile(low_level, &route);
    let restrict_records = matches!(route, Route::Send { restrict_records: true, .. });
    let mut listener_literal = None;
    let mut non_code = non_code_ranges(code.as_bytes()).peekable();
    for (at, word) in identifiers(code) {
        if listener_literal == Some(at) { continue; }
        let rest = &code[at + word.len()..];
        match word {
            "listenEdit" => match listener(rest) {
                Some(("editRequest" | "editOutput", offset)) => listener_literal = Some(at + word.len() + offset),
                Some(("editDisplay" | "editInput", _)) => {},
                _ => return Err(unsupported("lua-edit-request")),
            },
            // Only a direct registration consumes a mode literal. Direct wrapper calls and mutations of
            // listener lists still decline.
            "editRequest" | "editRequestFuncs" | "callListenMain" => return Err(unsupported("lua-edit-request")),
            // Only the admitted output trigger and direct listener registrations may name output entry points.
            "editOutput" | "editOutputFuncs" => return Err(unsupported("lua-output")),
            "onOutput" if matches!(route, Route::Send { output_trigger: false, .. }) => return Err(unsupported("lua-output")),
            word if DYNAMIC.contains(&word) => return Err(lua_host(word)),
            word => {
                let record = (restrict_records && RECORD_WRITE_API.iter().any(|(name, _)| *name == word)).then_some(word);
                if let Some(host) = profile.declined.get(word).copied().or(record) {
                    while non_code.peek().is_some_and(|range| range.end <= at) { non_code.next(); }
                    if !non_code.peek().is_some_and(|range| range.contains(&at)) { return Err(lua_host(host)); }
                }
                // The prelude declines these when they run, after the send is reserved.
                if let Some(name) = std_use(word, rest) { return Err(lua_std(name)); }
            }
        }
    }
    Ok(())
}

/// The screen of every `triggerlua` source of the character's triggers, before reservation. The route serves the start
/// run (`onStart`, and manual names through `runtrigger`) and direct request or output registrations. A source that uses
/// a host name or prelude helper outside the route profile or an ambiguous registration declines by name.
/// A trigger led by `triggerlua` runs in every mode (`canRunTrigger`, `triggers.ts:1180-1183`), so its source decides
/// whether the output run does anything; TS's request run skips `triggerlua` (`requestAllowList`, `triggers.ts:1496`).
/// Beside a Lua source, the name a `runtrigger` or `v2RunTrigger` passes is the global its nested run's Lua calls (the
/// prelude's `handle` reads `_ENV[name]`), so it is screened as a use.
pub(super) fn screen(character: &Value) -> Result<(), PreparationError> {
    let low_level = truth(&character["lowLevelAccess"]);
    let output_trigger = has_output_trigger(character);
    for code in lua_sources(character) { screen_code(&code, low_level, output_trigger, false)?; }
    if has_lua(character) { screen_manual_targets(character, low_level)?; }
    Ok(())
}

fn screen_manual_targets(character: &Value, low_level: bool) -> Result<(), PreparationError> {
    for trigger in array(&character["triggerscript"]) {
        for effect in array(&trigger["effect"]) {
            match effect["type"].as_str() {
                // A nullish name calls `manual`, and any other value that is not a string is the runner's decline.
                Some("runtrigger") => if let Some(name) = effect["value"].as_str() { screen_code(name, low_level, false, false)?; },
                Some("v2RunTrigger") => if let Some(name) = effect["target"].as_str() { screen_code(name, low_level, false, false)?; },
                _ => {}
            }
        }
    }
    Ok(())
}

// The names that reach one of `hosts`: the host names and each prelude helper whose text reaches one.
fn reaching(hosts: &[&'static str]) -> Vec<&'static str> {
    let mut names = hosts.to_vec();
    let helpers = helpers(WRAPPER);
    loop {
        let reached: Vec<_> = helpers.iter().filter(|(helper, body)| !names.contains(helper) && body.iter().any(|word| names.contains(word)))
            .map(|(helper, _)| *helper).collect();
        if reached.is_empty() { return names; }
        names.extend(reached);
    }
}

/// Before reservation: a source that names a reader of the whole history (`getFullChat`, `getRecentChats`) or its
/// writer (`setFullChat`) on a stored history the host cannot pass declines as `lua-host:history-limit`, where the owned
/// run would fail the send. The history is what `getFullChat` projects, under the host's value limits; a reader's
/// decoding also fits in half the Lua heap, and a writer's text in a sixteenth of the argument byte limit, which charges
/// eight bytes per byte. A history the run itself grows is not counted.
pub(super) fn screen_history(history: &StoredHistory) -> Result<(), PreparationError> {
    history_fits(&history.character, &[], history, Limits::default())
}

fn history_fits(character: &Value, modules: &[&str], history: &StoredHistory, limits: Limits) -> Result<(), PreparationError> {
    // Beside a Lua source, the name a `runtrigger` or `v2RunTrigger` passes is a global its nested run calls.
    let lua = !modules.is_empty() || has_lua(character);
    let names = array(&character["triggerscript"]).iter().flat_map(|trigger| array(&trigger["effect"]))
        .filter_map(|effect| match effect["type"].as_str() {
            Some("runtrigger") if lua => effect["value"].as_str(),
            Some("v2RunTrigger") if lua => effect["target"].as_str(),
            _ => None,
        }).map(Cow::Borrowed);
    sources_fit(lua_sources(character).chain(modules.iter().copied().map(Cow::Borrowed)).chain(names), history, limits)
}

fn sources_fit<'a>(sources: impl Iterator<Item = Cow<'a, str>>, history: &StoredHistory, limits: Limits) -> Result<(), PreparationError> {
    static NAMES: OnceLock<(Vec<&'static str>, Vec<&'static str>)> = OnceLock::new();
    let (readers, writers) = NAMES.get_or_init(|| (reaching(&["getFullChatMain", "getRecentChatsMain"]), reaching(&["setFullChatMain"])));
    let (mut reads, mut writes) = (false, false);
    for code in sources {
        for (_, word) in identifiers(&code) {
            reads |= readers.iter().any(|name| *name == word);
            writes |= writers.iter().any(|name| *name == word);
        }
    }
    if !reads && !writes { return Ok(()); }
    let fits = history_projection(history, limits.values).is_some_and(|(bytes, escapes)| {
        let decoded = bytes.saturating_mul(2).saturating_add(history.messages.len().saturating_mul(ROW_BYTES))
            .saturating_add(escapes.saturating_mul(ESCAPE_BYTES));
        (!reads || decoded <= limits.memory_bytes / 2) && (!writes || bytes <= limits.values.utf8_bytes / 16)
    });
    if fits { Ok(()) } else { Err(lua_host("history-limit")) }
}

/// A manual entry can invoke a host global in any selected script. Only triggers with the low-level
/// key can load active lore, generate an image, ask a model, request a URL or search. Edit listeners can open dialogs and fetch avatar images.
#[derive(Default)]
pub(super) struct Interactions {
    pub page: Option<&'static str>,
    pub similarity: bool,
    pub request: bool,
    pub tokens: bool,
    pub models: Models,
}

enum TokenScope { All, Preview, Response }

impl Interactions {
    fn scan(&mut self, source: &str, low_level: bool, scope: TokenScope) {
        // Only a handler in this script gets a key for counting. It can use helpers anywhere in the script.
        let mut trigger = matches!(scope, TokenScope::All);
        let mut edit = false;
        let mut tokens = false;
        let mut lore = false;
        let mut ranges = non_code_ranges(source.as_bytes()).peekable();
        for (at, word) in identifiers(source) {
            while ranges.peek().is_some_and(|range| range.end <= at) { ranges.next(); }
            if ranges.peek().is_some_and(|range| range.contains(&at)) { continue; }
            match word {
                "listenEdit" if !trigger => edit |= output_listener(&source[at + word.len()..]),
                "onOutput" if matches!(scope, TokenScope::Response) => trigger = true,
                "getTokens" => tokens = true,
                "loadLoreBooks" | "loadLoreBooksMain" if low_level => lore = true,
                "similarity" if low_level => self.similarity = true,
                "request" if low_level => self.request = true,
                "LLM" | "LLMMain" | "simpleLLM" if low_level => self.models.chat(source),
                "axLLM" | "axLLMMain" if low_level => self.models.auxiliary(source),
                "generateImage" if low_level => { self.page.get_or_insert("generateImage"); }
                "getCharacterImage" | "getCharacterImageMain" => { self.page.get_or_insert("getCharacterImageMain"); }
                "getPersonaImage" | "getPersonaImageMain" => { self.page.get_or_insert("getPersonaImageMain"); }
                "alertNormal" | "alertError" | "alertInput" | "alertSelect" | "alertConfirm" =>
                    if self.page.is_none() { self.page = OWNER_API.iter().copied().find(|name| *name == word); },
                _ => {}
            }
        }
        self.tokens |= (trigger || edit) && tokens || trigger && lore;
    }
}

pub(super) fn interactions(character: &Value, modules: &[(Text, bool)], targets: &[Text]) -> Interactions {
    let mut needs = Interactions::default();
    let card = has_lua(character);
    if !card && modules.is_empty() { return needs; }
    let low_level = card && truth(&character["lowLevelAccess"]);
    for code in lua_sources(character) { needs.scan(&code, low_level, TokenScope::All); }
    for (code, low) in modules { needs.scan(&source_text(code), *low, TokenScope::All); }
    let manual_low = low_level || modules.iter().any(|(_, low)| *low);
    for name in targets { needs.scan(&source_text(name), manual_low, TokenScope::All); }
    for effect in array(&character["triggerscript"]).iter().flat_map(|trigger| array(&trigger["effect"])) {
        let name = match effect["type"].as_str() {
            Some("runtrigger") => effect["value"].as_str(),
            Some("v2RunTrigger") => effect["target"].as_str(),
            _ => None,
        };
        if let Some(name) = name { needs.scan(name, manual_low, TokenScope::All); }
    }
    needs
}

/// Edit batches visit the card's first-effect scripts and selected modules with the safe key.
pub(super) fn edit_interactions(character: &Value, modules: &[(Text, bool)]) -> Interactions {
    let mut needs = Interactions::default();
    for code in edit_effects(character).map(code_text) { needs.scan(&code, false, TokenScope::Preview); }
    for (code, _) in modules { needs.scan(&source_text(code), false, TokenScope::Preview); }
    needs
}

/// Recheck only the batches that run after a reply.
pub(super) fn output_interactions(character: &Value, modules: &[(Text, bool)]) -> Interactions {
    let mut needs = Interactions::default();
    if !modules.is_empty() || has_output_trigger(character) {
        let low_level = truth(&character["lowLevelAccess"]);
        for code in output_effects(character).map(code_text) { needs.scan(&code, low_level, TokenScope::Response); }
        for (code, low) in modules { needs.scan(&source_text(code), *low, TokenScope::Response); }
    } else if has_output_listener(character) {
        return edit_interactions(character, modules);
    }
    needs
}

/// The record fields the card's Lua can write: each of the five writers a source or a `runtrigger` name beside one names,
/// directly or through a prelude helper. A name inside a string or comment counts too.
pub(super) fn record_writes(character: &Value) -> Vec<&'static str> {
    if !has_lua(character) { return Vec::new(); }
    let targets = array(&character["triggerscript"]).iter().flat_map(|trigger| array(&trigger["effect"]))
        .filter_map(|effect| match effect["type"].as_str() {
            Some("runtrigger") => effect["value"].as_str(),
            Some("v2RunTrigger") => effect["target"].as_str(),
            _ => None,
        }).map(Cow::Borrowed);
    named_record_writes(lua_sources(character).chain(targets))
}

/// Only card handlers and listeners can write records after dispatch. Manual calls are not in the output profile.
pub(super) fn output_record_writes(character: &Value) -> Vec<&'static str> {
    if !has_output_trigger(character) && !has_output_listener(character) { return Vec::new(); }
    let handlers = output_effects(character).map(code_text).filter(|code| identifiers(code).any(|(_, word)| word == "onOutput"));
    let listeners = edit_effects(character).map(code_text).filter(|code| declares_output_listener(code));
    named_record_writes(handlers.chain(listeners))
}

fn named_record_writes<'a>(sources: impl Iterator<Item = Cow<'a, str>>) -> Vec<&'static str> {
    static NAMES: OnceLock<Vec<(Vec<&'static str>, &'static str)>> = OnceLock::new();
    let names = NAMES.get_or_init(|| RECORD_WRITE_API.iter().map(|(name, field)| (reaching(&[*name]), *field)).collect());
    let mut fields = Vec::new();
    for code in sources {
        for (_, word) in identifiers(&code) {
            for (reaching, field) in names {
                if reaching.iter().any(|name| *name == word) && !fields.contains(field) { fields.push(*field); }
            }
        }
    }
    fields
}

/// Before reservation: a send whose triggers hold Lua needs the process's Lua thread, which runs the start trigger's Lua
/// and the `editRequest` batch. When the thread could not start, TS runs the send.
pub(super) fn require_thread(character: &Value, module_lua: bool) -> Result<(), PreparationError> {
    let needs_lua = module_lua || has_lua(character);
    #[cfg(test)]
    if WITHOUT_THREAD.with(std::cell::Cell::get) { return thread_on(&Mutex::new(None), needs_lua); }
    thread_on(registry(), needs_lua)
}

// Set by a test that admits a send on its own thread as a process whose Lua thread could not start.
#[cfg(test)]
thread_local! { pub(crate) static WITHOUT_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

fn thread_on(thread: &Mutex<Option<LuaThread>>, needs_lua: bool) -> Result<(), PreparationError> {
    let running = thread.lock().unwrap_or_else(PoisonError::into_inner).is_some();
    if running || !needs_lua { Ok(()) } else { Err(lua_host("thread")) }
}

fn output_listener(call: &str) -> bool {
    matches!(listener(call), Some(("editOutput", _)))
}

fn declares_output_listener(code: &str) -> bool {
    identifiers(code).any(|(at, word)| word == "listenEdit" && output_listener(&code[at + word.len()..]))
}

pub(super) fn has_output_listener(character: &Value) -> bool {
    edit_effects(character).map(code_text).any(|code| declares_output_listener(&code))
}

pub(super) fn has_output_trigger(character: &Value) -> bool {
    output_effects(character).map(code_text).any(|code| identifiers(&code).any(|(_, word)| word == "onOutput"))
}

fn structural(code: &str) -> bool {
    static NAMES: OnceLock<Vec<&'static str>> = OnceLock::new();
    let names = NAMES.get_or_init(|| reaching(&["setChatRole", "cutChat", "addChat", "removeChat", "insertChat", "setFullChatMain"]));
    identifiers(code).any(|(_, word)| names.contains(&word))
}

fn source_text(code: &Text) -> Cow<'_, str> {
    code.as_unicode().map_or_else(|| Cow::Owned(String::from_utf16_lossy(&code.units().collect::<Vec<_>>())), Cow::Borrowed)
}

/// Screen the selected input program before running any effects. Only first-effect scripts join the edit batch.
pub(crate) fn screen_input(snapshot: &PreparationSnapshot, triggers: &TriggerInput, request: &TriggerRequest, budget: &Budget)
    -> Result<Option<Vec<(Text, bool)>>, StageError> {
    let sources = runner::lua_sources(triggers, request, budget)?;
    if !sources.iter().any(|source| matches!(source, LuaSource::Script { .. })) { return Ok(None); }
    let privileged = sources.iter().any(|source| matches!(source, LuaSource::Script { low_level: true, .. }));
    let failure = |error| match error {
        PreparationError::Unsupported(name) => StageError::Unsupported(name.into()),
        _ => StageError::Invalid("lua-admission".into()),
    };
    let mut codes = Vec::with_capacity(sources.len());
    for source in &sources {
        let (text, low_level) = match source {
            LuaSource::Script { code, low_level, .. } => (source_text(code), *low_level),
            LuaSource::Manual(entry) => (source_text(entry), privileged),
        };
        screen_source(&text, low_level, Route::Input).map_err(failure)?;
        codes.push(text);
    }
    sources_fit(codes.into_iter(), &snapshot.history, Limits::default()).map_err(failure)?;
    require_thread(&snapshot.history.character, true).map_err(failure)?;
    Ok(Some(sources.into_iter().filter_map(|source| match source {
        LuaSource::Script { code, low_level, first: true } => Some((code, low_level)),
        _ => None,
    }).collect()))
}

/// Screen the scripts a press can run and the global names it calls in them, before anything runs. `name` is the
/// global a manual trigger's scripts call. The answer is what the scripts need of their owner.
pub(super) fn screen_press(snapshot: &PreparationSnapshot, sources: &[LuaSource], name: Option<&Text>) -> Result<Interactions, PreparationError> {
    let mut needs = Interactions::default();
    if !sources.iter().any(|source| matches!(source, LuaSource::Script { .. })) { return Ok(needs); }
    let privileged = sources.iter().any(|source| matches!(source, LuaSource::Script { low_level: true, .. }));
    let codes = sources.iter().map(|source| match source {
        LuaSource::Script { code, low_level, .. } => (source_text(code), *low_level),
        LuaSource::Manual(entry) => (source_text(entry), privileged),
    }).chain(name.map(|name| (source_text(name), privileged))).collect::<Vec<_>>();
    for (code, low_level) in &codes {
        screen_source(code, *low_level, Route::Press)?;
        needs.scan(code, *low_level, TokenScope::All);
    }
    sources_fit(codes.into_iter().map(|(code, _)| code), &snapshot.history, Limits::default())?;
    require_thread(&snapshot.history.character, true)?;
    Ok(needs)
}

pub(super) fn screen_selected_modules(history: &StoredHistory, modules: &[(Text, bool)], ordinary: bool, live_display: bool)
    -> Result<(), PreparationError> {
    if modules.is_empty() { return Ok(()); }
    let mut codes = Vec::with_capacity(modules.len());
    for (code, low_level) in modules {
        let code = source_text(code);
        // The terminal runner can call onOutput with the module's permission. Edit batches still use the restricted key.
        screen_code(&code, *low_level, true, true)?;
        for (at, name) in identifiers(&code) {
            match name {
                // Ordinary Send receives the already processed input. Only the input stage runs these callbacks.
                "listenEdit" => match listener(&code[at + name.len()..]) {
                    Some(("editInput", _)) if !ordinary => return Err(unsupported("modules")),
                    Some(("editDisplay", _)) if live_display => return Err(unsupported("lua-display")),
                    _ => {}
                },
                "onInput" if !ordinary => return Err(unsupported("modules")),
                "editDisplayFuncs" | "editInputFuncs" => return Err(unsupported("modules")),
                _ => {}
            }
        }
        // Response Lua cannot change the structure of the history.
        if structural(&code) { return Err(unsupported("lua-output")); }
        codes.push(code);
    }
    // With any Lua module, both edit batches visit the card's first-effect scripts too.
    let character = &history.character;
    let output_trigger = has_output_trigger(character);
    for code in edit_effects(character).map(code_text) {
        if structural(&code) { return Err(unsupported("lua-output")); }
        screen_code(&code, false, output_trigger, false)?;
    }
    screen_manual_targets(character, modules.iter().any(|(_, low_level)| *low_level))?;
    let codes: Vec<&str> = codes.iter().map(|code| code.as_ref()).collect();
    history_fits(character, &codes, history, Limits::default())
}

pub(super) fn screen_module_manual_targets(history: &StoredHistory, modules: &[(Text, bool)], targets: &[Text])
    -> Result<(), PreparationError> {
    if targets.is_empty() { return Ok(()); }
    let character = &history.character;
    let card_lua = has_lua(character);
    if modules.is_empty() && !card_lua { return Ok(()); }
    let low_level = (card_lua && truth(&character["lowLevelAccess"])) || modules.iter().any(|(_, low_level)| *low_level);
    let targets: Vec<_> = targets.iter().map(source_text).collect();
    for name in &targets { screen_code(name, low_level, false, false)?; }
    let names: Vec<&str> = targets.iter().map(|name| name.as_ref()).collect();
    history_fits(character, &names, history, Limits::default())
}

/// The terminal trigger runs once after parsing. Stream listeners can also run on previews.
pub(super) fn screen_output(character: &Value, streaming: bool) -> Result<(), PreparationError> {
    let output_trigger = has_output_trigger(character);
    for code in lua_sources(character) {
        let mut output_literal = None;
        for (at, word) in identifiers(&code) {
            if output_literal == Some(at) { continue; }
            let output = match word {
                "editOutput" | "editOutputFuncs" | "callListenMain" => true,
                "onOutput" => !output_trigger,
                "listenEdit" => match listener(&code[at + word.len()..]) {
                    Some(("editOutput", offset)) => {
                        output_literal = Some(at + word.len() + offset);
                        false
                    }
                    Some(("editRequest" | "editDisplay" | "editInput", _)) => false,
                    _ => true,
                },
                word => DYNAMIC.contains(&word),
            };
            if output { return Err(unsupported("lua-output")); }
        }
    }
    if output_trigger {
        for code in output_effects(character).map(code_text) {
            if structural(&code) { return Err(unsupported("lua-output")); }
            screen_code(&code, truth(&character["lowLevelAccess"]), true, false)?;
        }
    }
    if has_output_listener(character) {
        for code in edit_effects(character).map(code_text) {
            if structural(&code) { return Err(unsupported("lua-output")); }
            // The batch initializes each card script, using the listener profile even for cards without a callback.
            // Stream previews publish row and variable edits only.
            screen_code(&code, false, output_trigger, streaming && declares_output_listener(&code))?;
        }
    }
    Ok(())
}

fn lua_sources(character: &Value) -> impl Iterator<Item = Cow<'_, str>> {
    array(&character["triggerscript"]).iter().flat_map(|trigger| array(&trigger["effect"]))
        .filter(|effect| effect["type"] == "triggerlua").map(code_text)
}

fn output_effects(character: &Value) -> impl Iterator<Item = &Value> {
    array(&character["triggerscript"]).iter().filter_map(|trigger| {
        let effects = array(&trigger["effect"]);
        (trigger["type"] == "output" || effects.first().is_some_and(|effect| effect["type"] == "triggerlua"))
            .then_some(effects)
    }).flatten().filter(|effect| effect["type"] == "triggerlua")
}

/// A `triggerlua` code as the route runs it, by the rule for a malformed stored value: a primitive in its string form,
/// an object or array as empty text. The stored value is left as it is.
fn code_text(effect: &Value) -> Cow<'_, str> {
    match effect.get("code") {
        Some(Value::String(code)) => Cow::Borrowed(code),
        None => Cow::Borrowed("undefined"),
        Some(Value::Null) => Cow::Borrowed("null"),
        Some(Value::Bool(value)) => Cow::Borrowed(if *value { "true" } else { "false" }),
        Some(Value::Number(number)) => Cow::Owned(number.as_f64().map_or_else(String::new, |number| ryu_js::Buffer::new().format(number).to_owned())),
        Some(Value::Array(_) | Value::Object(_)) => Cow::Borrowed(""),
    }
}

/// Whether a trigger effect is `triggerlua`, whatever its code holds.
pub(crate) fn has_lua(character: &Value) -> bool {
    array(&character["triggerscript"]).iter().flat_map(|trigger| array(&trigger["effect"])).any(|effect| effect["type"] == "triggerlua")
}

/// Lua effects the edit batch runs before the selected modules.
fn edit_effects(character: &Value) -> impl Iterator<Item = &Value> {
    array(&character["triggerscript"]).iter().filter_map(|trigger| array(&trigger["effect"]).first())
        .filter(|effect| effect["type"] == "triggerlua")
}

// The declaration screen uses the same conservative source identifiers as the other Lua listener guards.
pub(super) fn screen_live_display(character: &Value) -> Result<(), PreparationError> {
    for code in edit_effects(character).map(code_text) {
        if identifiers(&code).any(|(at, word)| word == "editDisplayFuncs"
            || word == "listenEdit" && matches!(listener(&code[at + word.len()..]), Some(("editDisplay", _)))) {
            return Err(unsupported("lua-display"));
        }
    }
    Ok(())
}

pub(super) fn edit_triggers(character: &Value) -> Vec<String> {
    edit_effects(character).map(|effect| code_text(effect).into_owned()).collect()
}

/// The records shared by a stage's Lua jobs. Stream previews keep record writes disabled.
#[derive(Default)]
pub(crate) struct LuaRecords {
    cached: Option<(Arc<ConversationSnapshot>, Charge)>,
    record_writes: bool,
    /// The user started the calls, so what they wrote is handed over before each wait.
    press: bool,
    failed_records: Option<Vec<Effect>>,
    seed: Option<super::cbs::LuaSeed>,
}

impl LuaRecords {
    pub(crate) fn preparation() -> Self { Self { record_writes: true, ..Self::default() } }

    pub(super) fn press() -> Self { Self { press: true, ..Self::preparation() } }

    pub(super) fn buffered_output() -> Self { Self { failed_records: Some(Vec::new()), ..Self::preparation() } }

    pub(super) fn failed_records(self) -> Vec<Effect> { self.failed_records.unwrap_or_default() }

    pub(crate) fn set_seed(&mut self, seed: super::cbs::LuaSeed) {
        debug_assert!(self.cached.is_none());
        self.seed = Some(seed);
    }

    fn base(&self, snapshot: &PreparationSnapshot, record_bytes: usize, budget: &Budget) -> Result<(ConversationSnapshot, Charge), StageError> {
        let history = &snapshot.history;
        let mut bytes = record_bytes.saturating_add(owned_value_bytes(&snapshot.root)).saturating_add(size_of::<ConversationSnapshot>());
        if let Some(seed) = &self.seed {
            bytes = bytes.saturating_add(seed.template_default_variables.len())
                .saturating_add(seed.username.len()).saturating_add(seed.persona_prompt.len());
        }
        let charge = budget.reserve_owned(bytes)?;
        let mut records = ConversationSnapshot { history_start: history.offset(),
            root: snapshot.root.clone(), ..ConversationSnapshot::default() };
        if let Some(seed) = &self.seed {
            // Only the Lua copy gets the effective mirrors. Commit guards still use the stored root.
            records.root["templateDefaultVariables"] = Value::String(seed.template_default_variables.to_string());
            records.root["username"] = Value::String(seed.username.to_string());
            records.root["personaPrompt"] = Value::String(seed.persona_prompt.to_string());
            records.root["maxContext"] = Value::from(seed.max_context);
            records.module_lore = seed.module_lore.clone();
            records.lore_rng = seed.lore_rng.clone();
        }
        Ok((records, charge))
    }

    /// Later choices read the first answer with its actual ID and time, including a continued tail.
    pub(super) fn rebase_listener(&mut self, conversation: &Ir, fields: &[&Effect], budget: &Budget) -> Result<(), StageError> {
        let invalid = || StageError::Invalid(Cow::Borrowed("lua-output-records"));
        self.cached = None;
        let messages = conversation.get(b"message", budget)?.ok_or_else(invalid)?;
        self.seed.as_mut().ok_or_else(invalid)?.set_history(risunest_ir::chat::copy_value(messages, 0, budget)?, fields, budget)
    }

    /// A fixed history with the latest raw variables followed by the listener or trigger's draft.
    pub(super) fn prepare_output(&mut self, snapshot: &PreparationSnapshot, character: &Ir, conversation: &Ir, view: &mut LuaView,
        budget: &Budget) -> Result<(), StageError> {
        if let Some(state) = conversation.get(b"scriptstate", budget)? {
            let state = risunest_ir::chat::copy_value(state, 0, budget)?;
            let key = Text::from_str("scriptstate", budget)?;
            view.effects.insert(0, Effect::ChatField { field: key, value: state });
        }
        if self.cached.is_some() { return Ok(()); }
        let bytes = output_record_bytes(conversation, budget)?.saturating_add(output_record_bytes(character, budget)?);
        let (mut records, charge) = self.base(snapshot, bytes, budget)?;
        let invalid = || StageError::Invalid(Cow::Borrowed("lua-output-records"));
        let Some(Value::Object(mut conversation)) = super::preparation_effects::stored(conversation) else { return Err(invalid()) };
        let Some(Value::Array(messages)) = conversation.shift_remove("message") else { return Err(invalid()) };
        conversation.shift_remove("scriptstate");
        records.character = super::preparation_effects::stored(character).ok_or_else(invalid)?;
        records.conversation = Value::Object(conversation);
        records.messages = messages;
        self.cached = Some((Arc::new(records), charge));
        Ok(())
    }

    pub(super) fn stream(snapshot: &PreparationSnapshot, seed: super::cbs::LuaSeed, slot: Option<Value>, budget: &Budget)
        -> Result<Self, StageError> {
        let mut records = Self { seed: Some(seed), ..Self::default() };
        records.capture(snapshot, slot, budget)?;
        Ok(records)
    }

    fn get(&mut self, snapshot: &PreparationSnapshot, budget: &Budget) -> Result<Arc<ConversationSnapshot>, StageError> {
        if let Some((records, _)) = &self.cached { return Ok(records.clone()); }
        self.capture(snapshot, None, budget)
    }

    fn capture(&mut self, snapshot: &PreparationSnapshot, slot: Option<Value>, budget: &Budget)
        -> Result<Arc<ConversationSnapshot>, StageError> {
        let history = &snapshot.history;
        let mut bytes = history.messages.iter().chain(&slot).map(owned_value_bytes)
            .fold(owned_value_bytes(&history.conversation), usize::saturating_add);
        let default_greeting = history.conversation.is_object() && history.conversation["fmIndex"].is_null();
        if default_greeting {
            bytes = bytes.saturating_add(owned_value_bytes(&history.character["firstMsgIndex"]))
                .saturating_add(size_of::<String>() + "fmIndex".len() + 8 * size_of::<usize>());
        }
        let (mut records, charge) = self.base(snapshot, bytes.saturating_add(owned_value_bytes(&history.character)), budget)?;
        records.character = history.character.clone();
        records.conversation = history.conversation.clone();
        if default_greeting {
            records.conversation["fmIndex"] = super::prepare::greeting_index(snapshot);
        }
        records.messages = history.messages.iter().cloned().chain(slot).collect();
        let records = Arc::new(records);
        self.cached = Some((records.clone(), charge));
        Ok(records)
    }
}

fn output_record_bytes(value: &Ir, budget: &Budget) -> Result<usize, StageError> {
    // saved_text clones UTF-8 directly. Only the lossy path also collects UTF-16 units.
    fn saved_bytes(text: &Text) -> usize {
        text.as_unicode().map_or_else(|| text.len_units().saturating_mul(5), str::len)
    }

    budget.work(1)?;
    let mut bytes = size_of::<Value>();
    match value {
        Ir::Text(text) => bytes = bytes.saturating_add(saved_bytes(text)),
        Ir::Array(items) => for item in items.as_slice() {
            bytes = bytes.saturating_add(output_record_bytes(item, budget)?);
        },
        Ir::Object(entries) => for (key, item) in entries.as_slice() {
            bytes = bytes.saturating_add(size_of::<String>() + 8 * size_of::<usize>())
                .saturating_add(saved_bytes(key))
                .saturating_add(output_record_bytes(item, budget)?);
        },
        _ => {}
    }
    Ok(bytes)
}

fn registry() -> &'static Mutex<Option<LuaThread>> {
    static THREAD: OnceLock<Mutex<Option<LuaThread>>> = OnceLock::new();
    THREAD.get_or_init(|| Mutex::new(None))
}

/// A Lua host with the runtime limits, TS's deadlines and TS's default engine cache size.
fn spawn() -> std::io::Result<LuaThread> {
    LuaThread::spawn(LuaThreadConfig { limits: Limits::default(), deadlines: Deadlines::default(), capacity: ENGINE_CACHE })
}

/// Starts the process's Lua host once; a later call keeps the running one. When it cannot start, a send whose
/// triggers hold Lua declines as `lua-host:thread`.
pub(super) fn start() {
    let mut thread = registry().lock().unwrap_or_else(PoisonError::into_inner);
    if thread.is_none() { *thread = spawn().ok(); }
}

/// Stops the process's Lua workers on exit, cancelling active and queued calls.
pub(crate) fn shutdown() {
    let thread = registry().lock().unwrap_or_else(PoisonError::into_inner).take();
    // The owner may still be waiting for a page to acknowledge its first delivery.
    super::commands::shutdown_host_ports();
    super::interaction::reset();
    if let Some(mut thread) = thread { thread.shutdown(); }
}

// A failure of the host is the send's, under the host's own label (`lua-host-<gate>:<name>`, `lua-std:<name>`,
// `lua-memory`, `lua-edit-cancelled`, `lua-host-panic`, ...); a reason that is not a label is `lua-host`.
fn host_failure(reason: String) -> HostReply {
    let label = reason.starts_with("lua-") && reason.len() <= 128 && reason.bytes().all(|byte| byte.is_ascii_graphic());
    HostReply::Unsupported(if label { Cow::Owned(reason) } else { Cow::Borrowed("lua-host") })
}

fn reply(response: LuaResponse, records: &mut LuaRecords) -> HostReply {
    match response {
        Ok(HostReply::Unsupported(name)) => host_failure(name.into_owned()),
        Ok(reply) => reply,
        Err(LuaFailure { reason, mut effects }) => {
            if let Some(failed) = &mut records.failed_records {
                if reason != "lua-edit-cancelled" {
                    effects.retain(|effect| match effect {
                        Effect::CharacterField { .. } => true,
                        Effect::ChatField { field, .. } => field.equals_ascii(b"localLore"),
                        _ => false,
                    });
                    *failed = effects;
                }
            }
            host_failure(reason)
        }
    }
}

type Pending<'a> = LocalBoxFuture<'a, Result<HostAnswer, StageError>>;
pub(super) type LuaRequest = Arc<dyn Fn(Option<String>) -> futures::future::BoxFuture<'static, String> + Send + Sync>;

struct PendingCall<'a> {
    operation: Pending<'a>,
    answer: mpsc::Sender<HostAnswer>,
    handler: std::sync::Weak<()>,
    /// Whether the page answers it, which it does for one call at a time.
    page: bool,
    started: bool,
}

pub(super) enum Served<'a> {
    Now(HostAnswer),
    At(Instant, HostAnswer),
    Dialog(DialogReply<'a>, Option<&'a OutputLua<'a>>),
    Pending(Pending<'a>),
    /// A pending answer that uses the page's port.
    PagePending(Pending<'a>),
    Failed(StageError),
}

pub(super) struct Services<'a> {
    pub snapshot: &'a PreparationSnapshot,
    pub budget: &'a Budget,
    pub cancel: &'a Cancellation,
    pub request: Option<&'a LuaRequest>,
    pub page: Option<&'a HostPort>,
    pub embedding: Option<&'a HostPort>,
    pub cache: Option<&'a NativeCache>,
    pub transport: TransportLimits,
    /// None where nothing the script changes is stored, so there is nothing to draw again.
    pub redraw: Option<&'a RedrawSink>,
    pub models: Option<ModelHost<'a>>,
}

fn page_reply(answer: host_port::HostAnswer) -> Result<HostAnswer, StageError> {
    use host_port::HostAnswer as Reply;
    Ok(HostAnswer::Page(match answer {
        Reply::Unchanged => HostReply::Value(Ir::Undefined),
        Reply::Value(value) => HostReply::Value(value),
        Reply::Failed { message } => HostReply::Failed { message },
        Reply::Cancelled | Reply::Lost => return Err(StageError::Cancelled),
        Reply::Limit => return Err(StageError::Limit("page-call".into())),
        _ => return Err(StageError::Invalid("page-call-result".into())),
    }))
}

impl<'a> Services<'a> {
    pub(super) fn serve(&self, call: HostCall) -> Served<'a> {
        self.serve_until(call, None)
    }

    pub(super) fn serve_until(&self, call: HostCall, output_trigger: Option<&'a OutputLua<'a>>) -> Served<'a> {
        let page = match call {
            HostCall::Page(page) => page,
            HostCall::Sleep { .. } => return serve_timers(call),
            HostCall::OutputWait(..) => return Served::Failed(StageError::Invalid("lua-output-wait".into())),
            HostCall::Redraw(row) => {
                if let Some(redraw) = self.redraw { redraw(row); }
                return Served::Now(HostAnswer::Elapsed);
            }
            HostCall::Tokens(text) => return Served::Pending(Box::pin(super::lua_tokens::count(
                self.snapshot, text, self.budget, self.cancel, self.transport))),
            HostCall::Request(url) => {
                let Some(request) = self.request else { return Served::Failed(StageError::Unsupported("lua-host:request".into())); };
                let (budget, cancel) = (self.budget, self.cancel);
                // Count even an unawaited call. The exchange starts only while the handler is live.
                let mut response = request(url.map(|text| source_text(&text).into_owned()));
                return Served::Pending(Box::pin(std::future::poll_fn(move |cx| {
                    if cancel.is_cancelled() || output_trigger.is_some_and(OutputLua::stop_requested) {
                        return std::task::Poll::Ready(Err(StageError::Cancelled));
                    }
                    response.as_mut().poll(cx).map(|body| Ok(HostAnswer::Request(Text::from_str(&body, budget)?)))
                })));
            }
            HostCall::Model(call) => {
                let Some(host) = self.models else { return Served::Failed(StageError::Unsupported("lua-host:LLMMain".into())); };
                return lua_models::serve(*call, self.snapshot, host, self.budget, self.transport, self.cancel, output_trigger);
            }
            HostCall::Similarity { source, values } => {
                let (snapshot, cache, transport, port) = (self.snapshot, self.cache.cloned(), self.transport, self.embedding);
                return Served::Pending(Box::pin(async move {
                    // Dropping an unfinished HTTP exchange cancels its operation. Keep that cancellation
                    // local to the search when its Lua handler exits without awaiting the promise.
                    let operation = super::preparation_owner::admit(Arc::new(()))
                        .map_err(|_| StageError::Limit("lua-similarity".into()))?;
                    super::trigger_similarity::lua(snapshot, source, values, &operation, cache, transport, port).await
                }));
            }
        };
        if output_trigger.is_some_and(OutputLua::stop_requested) { return Served::Failed(StageError::Cancelled); }
        let Some(port) = self.page else { return Served::Failed(StageError::Cancelled); };
        let reply = if matches!(page, PageCall::Input(_) | PageCall::Select { .. } | PageCall::Confirm(_)) {
            match block_on(port.open_dialog(page, self.cancel, self.budget)) {
                Ok(dialog) => return Served::Dialog(dialog, output_trigger),
                Err(error) => error,
            }
        } else {
            let call = host_port::HostCall::page(page, Some(&self.snapshot.history.character), self.budget);
            match call {
                Ok(call) => block_on(port.call(call, self.cancel, self.budget)),
                Err(error) => return Served::Failed(error.into()),
            }
        };
        match page_reply(reply) {
            Ok(reply) => Served::Now(reply),
            Err(error) => Served::Failed(error),
        }
    }
}

/// The owner's answer to a call the running Lua makes when nothing else serves it: a `sleep` timer, due when its
/// `setTimeout` would run.
pub(super) fn serve_timers(call: HostCall) -> Served<'static> {
    match call {
        HostCall::Page(_) | HostCall::Similarity { .. } | HostCall::Tokens(_) | HostCall::Request(_) | HostCall::Model(_) | HostCall::OutputWait(..) =>
            Served::Failed(StageError::Cancelled),
        HostCall::Redraw(_) => Served::Now(HostAnswer::Elapsed),
        HostCall::Sleep { due } if due <= Instant::now() => Served::Now(HostAnswer::Elapsed),
        HostCall::Sleep { due } => Served::At(due, HostAnswer::Elapsed),
    }
}

/// One Lua request of the owned run, and whether Lua ran for it. A trigger call and the `editRequest` batch go to the
/// process's Lua host, and the calling thread blocks until they return: a user stop is checked then, as TS lets a
/// running call finish, while a hard stop of the send ends the wait. The call runs under the send's `budget`, so after a
/// hard stop it ends at its next charge or check of that budget, a call still queued then ends without running, and
/// process shutdown cancels it through the host. While the call runs, the calling thread answers the calls it makes
/// of the owner through `serve`. Only a promise the script awaits can hold the handler open.
pub(super) fn answer<'a>(request: HostRequest, snapshot: &PreparationSnapshot, records: &mut LuaRecords, modules: &[(Text, bool)], budget: &Budget,
    request_listener_notice: Option<RequestListenerNoticeSink>, serve: &mut dyn FnMut(HostCall) -> Served<'a>)
    -> Result<(HostReply, bool), StageError> {
    let notice = request_listener_notice.filter(|_| !matches!(request, HostRequest::Lua { mode: LuaMode::Trigger(TriggerMode::Manual), .. }));
    answer_on(registry(), request, snapshot, records, modules, budget, notice, true, serve)
}

pub(crate) fn answer_input(request: HostRequest, snapshot: &PreparationSnapshot, records: &mut LuaRecords,
    listeners: &[(Text, bool)], budget: &Budget, notice: RequestListenerNoticeSink, redraw: &RedrawSink) -> Result<HostReply, StageError> {
    answer_on(registry(), request, snapshot, records, listeners, budget, Some(notice), false, &mut |call| {
        if let HostCall::Redraw(row) = call { redraw(row); return Served::Now(HostAnswer::Elapsed); }
        serve_timers(call)
    }).map(|(reply, _)| reply)
}

/// The call of a trigger, button or form the user started, whose timeout `notice` reports.
pub(super) fn answer_press<'a>(request: HostRequest, snapshot: &PreparationSnapshot, records: &mut LuaRecords, budget: &Budget,
    notice: RequestListenerNoticeSink, serve: &mut dyn FnMut(HostCall) -> Served<'a>) -> Result<HostReply, StageError> {
    answer_on(registry(), request, snapshot, records, &[], budget, Some(notice), true, serve).map(|(reply, _)| reply)
}

#[allow(clippy::too_many_arguments)]
fn answer_on<'a>(thread: &Mutex<Option<LuaThread>>, request: HostRequest, snapshot: &PreparationSnapshot, records: &mut LuaRecords,
    modules: &[(Text, bool)], budget: &Budget, request_listener_notice: Option<RequestListenerNoticeSink>,
    interactions: bool, serve: &mut dyn FnMut(HostCall) -> Served<'a>) -> Result<(HostReply, bool), StageError> {
    let character = &snapshot.history.character;
    let triggers = match &request {
        // `runLuaEditTrigger(char, 'editRequest', formated)` passes the prompt through `json.lua` in the engine of each
        // trigger led by `triggerlua`, with no listener too (`callListenMain`): a lone surrogate comes back as U+FFFD,
        // and the card's code may have replaced what that round trip calls.
        HostRequest::Lua { mode: LuaMode::EditRequest | LuaMode::Script(ScriptMode::EditOutput), .. } => {
            let mut codes = edit_triggers(character);
            codes.extend(modules.iter().map(|(code, _)| source_text(code).into_owned()));
            codes
        }
        // Input admission already gathered both the card and module listeners in order.
        HostRequest::Lua { mode: LuaMode::Script(ScriptMode::EditInput), .. } =>
            modules.iter().map(|(code, _)| source_text(code).into_owned()).collect(),
        HostRequest::Lua { trigger: LuaTrigger::Effect { .. }, mode: LuaMode::Trigger(_), .. } => Vec::new(),
        request => return Ok((HostReply::Unsupported(Cow::Borrowed(super::prepare::host_refusal(request))), false)),
    };
    let owner = character["chaId"].as_str().unwrap_or_default().to_owned();
    let (calls, nested) = mpsc::sync_channel(CALL_QUEUE);
    let conversation = records.get(snapshot, budget)?;
    let processor = if let (Some(seed), HostRequest::Lua { view, .. }) = (&records.seed, &request) {
        let mut processor = seed.processor();
        crate::native_script::apply_cbs_view(processor.as_mut(), view, budget, &conversation)?;
        Some(processor)
    } else { None };
    let listener_waits = records.record_writes && matches!(&request, HostRequest::Lua { mode: LuaMode::Script(ScriptMode::EditOutput), .. });
    let output_waits = listener_waits || records.press || matches!(&request, HostRequest::Lua { mode: LuaMode::Trigger(TriggerMode::Output), .. });
    let job = LuaJob { request, owner, triggers, snapshot: conversation, processor, budget: budget.clone(), request_listener_notice, output_waits,
        record_writes: records.record_writes, interactions, calls: Some(calls) };
    let submitted = thread.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map(|thread| thread.submit(job));
    let Some(Ok(response)) = submitted else { return Ok((host_failure(String::new()), false)) };
    // Drain deliveries before taking the result. The closed job channel drops any unawaited
    // replies, even when the page still has the question open.
    let mut due: Option<(Instant, HostAnswer, mpsc::Sender<HostAnswer>)> = None;
    let mut dialogs: Vec<(DialogReply<'_>, Option<&OutputLua<'_>>, mpsc::Sender<HostAnswer>)> = Vec::new();
    let local_search = super::memory::local_model(&snapshot.root).is_some();
    let mut pending = Vec::<PendingCall<'_>>::new();
    // Calls for the page that came while it still had to answer one in `pending`.
    let mut held = VecDeque::<NestedCall>::new();
    loop {
        if matches!(budget.check(), Err(IrError::Cancelled)) { return Ok((HostReply::Cancelled, false)); }
        for index in (0..dialogs.len()).rev() {
            if let Some(reply) = dialogs[index].0.try_answer() {
                let (_, output_trigger, answer) = dialogs.swap_remove(index);
                // Let the page finish an open question on Stop, but do not resume the output trigger.
                if output_trigger.is_some_and(OutputLua::stop_requested) { return Err(StageError::Cancelled); }
                let _ = answer.send(page_reply(reply)?);
            }
        }
        // Poll counts and remote requests independently, even when an earlier promise has not been awaited.
        pending.retain(|call| call.handler.strong_count() != 0);
        let mut page_busy = pending.iter().any(|call| call.page && call.started);
        let mut running = 0;
        let mut index = 0;
        while index < pending.len() && running < MAX_RUNNING {
            let call = &mut pending[index];
            if !call.page || call.started || (!page_busy && held.is_empty()) {
                call.started = true;
                page_busy |= call.page;
                if let Some(reply) = call.operation.as_mut().now_or_never() {
                    let call = pending.remove(index);
                    if call.page { page_busy = false; }
                    if call.handler.strong_count() != 0 { let _ = call.answer.send(reply?); }
                    continue;
                }
                running += 1;
            }
            index += 1;
        }
        if due.as_ref().is_some_and(|(at, ..)| Instant::now() >= *at) {
            let (_, value, answer) = due.take().unwrap();
            let _ = answer.send(value);
        }
        let wait = due.as_ref().map_or(POLL, |(at, ..)| at.saturating_duration_since(Instant::now()).min(POLL));
        let next = if page_busy { None } else { held.pop_front() };
        match next.map_or_else(|| nested.recv_timeout(wait), Ok) {
            Ok(NestedCall { call, answer, handler }) => {
                // A new listener may have started while the owner was waiting on this batch's channel.
                pending.retain(|call| call.handler.strong_count() != 0);
                let operation = match &call { HostCall::OutputWait(Some(inner), _) => inner.as_ref(), _ => &call };
                let search = matches!(operation, HostCall::Similarity { .. });
                let request = matches!(operation, HostCall::Request(_));
                if page_busy && matches!(operation, HostCall::Page(_)) {
                    // What the script wrote before the call does not wait for the page.
                    let call = match call {
                        HostCall::OutputWait(Some(inner), effects) => {
                            if let Served::Failed(error) = serve(HostCall::OutputWait(None, effects)) { return Err(error); }
                            *inner
                        }
                        call => call,
                    };
                    held.push_back(NestedCall { call, answer, handler });
                    continue;
                }
                let skip = (search || matches!(operation, HostCall::Tokens(_) | HostCall::Model(_))) && handler.strong_count() == 0;
                let call = match call {
                    // A detached operation can expire before the next listener waits. Preserve its preceding character writes.
                    HostCall::OutputWait(_, effects) if listener_waits && skip => HostCall::OutputWait(None, effects),
                    _ if skip => continue,
                    HostCall::OutputWait(Some(inner), _) if !listener_waits && request && handler.strong_count() == 0 => *inner,
                    call => call,
                };
                match serve(call) {
                    Served::Now(value) => { let _ = answer.send(value); }
                    Served::Failed(error) => return Err(error),
                    Served::At(at, value) => due = Some((at, value, answer)),
                    Served::Dialog(dialog, output_trigger) => dialogs.push((dialog, output_trigger, answer)),
                    Served::Pending(operation) =>
                        pending.push(PendingCall { operation, answer, handler, page: search && local_search, started: false }),
                    Served::PagePending(operation) => pending.push(PendingCall { operation, answer, handler, page: true, started: false }),
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) if held.is_empty() => break,
            // The script has ended with a notice still to show.
            Err(RecvTimeoutError::Disconnected) => pending.clear(),
        }
    }
    loop {
        match response.recv_timeout(POLL) {
            Ok(response) => return Ok((reply(response, records), true)),
            Err(RecvTimeoutError::Timeout) if matches!(budget.check(), Err(IrError::Cancelled)) => return Ok((HostReply::Cancelled, false)),
            Err(RecvTimeoutError::Timeout) => {}
            // A closed channel is a thread that stopped without answering: the process is exiting.
            Err(RecvTimeoutError::Disconnected) => return Ok((HostReply::Cancelled, true)),
        }
    }
}

/// The test chain's Lua thread, built as the process's is but never registered, so only the app's setup registers one.
#[cfg(test)]
pub(super) fn answer_in_test(request: HostRequest, snapshot: &PreparationSnapshot, records: &mut LuaRecords, modules: &[(Text, bool)], budget: &Budget)
    -> Result<(HostReply, bool), StageError> {
    static THREAD: OnceLock<Mutex<Option<LuaThread>>> = OnceLock::new();
    answer_on(THREAD.get_or_init(|| Mutex::new(spawn().ok())), request, snapshot, records, modules, budget, None, true,
        &mut |call| match call {
            HostCall::Tokens(text) => Served::Now(super::lua_tokens::count_local(snapshot, &text, budget)),
            call => serve_timers(call),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistent_store::generation::preparation_tests::{database, stored};
    use risunest_ir::stage::{LuaCall, LuaDeadline, LuaView, TriggerMode};
    use risunest_ir::Text;
    use serde_json::json;
    use std::sync::atomic::AtomicBool;

    fn screened(code: &str, low_level: bool) -> Result<(), PreparationError> {
        screen(&json!({"lowLevelAccess": low_level, "triggerscript": [
            {"comment": "", "type": "start", "conditions": [], "effect": [{"type": "triggerlua", "code": code}]}]}))
    }

    fn declined(name: &str) -> Result<(), PreparationError> { Err(PreparationError::Unsupported(name.into())) }

    // Each family of names the screen declines, every name of the closed ones, and what it lets through.
    #[test]
    fn the_screen_declines_each_unserved_use_by_name() {
        let library = ["os", "io", "debug", "package", "dofile", "loadfile", "collectgarbage", "require", "string.dump"];
        assert_eq!(std_names(), &library[..]);
        for (code, name) in [("os.time()", "os"), ("io.write('x')", "io"), ("debug.traceback()", "debug"), ("package.path = ''", "package"),
            ("dofile('x.lua')", "dofile"), ("loadfile('x.lua')", "loadfile"), ("string.dump(print)", "string.dump"),
            ("('x'):dump()", "string.dump"), ("collectgarbage('count')", "collectgarbage"), ("local gc = collectgarbage", "collectgarbage"),
            ("require('socket')", "require"), ("local load_module = require", "require")] {
            assert_eq!(screened(&format!("function onStart(id) {code} end"), false), Err(lua_std(name)), "{code}");
        }
        for name in ["_G", "_ENV", "load", "loadstring", "rawget", "rawset", "getfenv", "setfenv"] {
            assert_eq!(screened(&format!("local value = {name}"), false), declined(&format!("lua-host:{name}")), "{name}");
        }
        for (code, low_level, expected) in [
            ("function onStart(id) setChatVar(id, 'a', getChatVar(id, 'b')) stopChat(id) log(getFullChat(id)) end", false, Ok(())),
            ("listenEdit('editRequest', function(id, value) return value end) listenEdit ( \"editRequest\", function() end )", false, Ok(())),
            ("listenEdit('editDisplay', function(id, value) return value end)", false, Ok(())),
            ("listenEdit(\"editInput\", function(id, value) return value end)", false, Ok(())),
            // A full collection and the mounted `json` module are what the prelude serves.
            ("collectgarbage() collectgarbage('collect') collectgarbage \"collect\"", false, Ok(())),
            ("local json = require('json') local decoded = require \"json\".decode('[]')", false, Ok(())),
            // Without a low-level key the host refuses a low-level call as TS does.
            ("onStart = async(function(id) loadLoreBooksMain(id):await() end)", false, Ok(())),
            ("function onStart(id) request(id, 'https://example.invalid') end", false, Ok(())),
            // TS's request run skips `triggerlua`, so neither the name nor low-level access declines by itself.
            ("function request(id) end", false, Ok(())),
            ("function onStart(id) end", true, Ok(())),
            ("local mode = 'editRequest'", false, declined("lua-edit-request")),
            ("listenEdit('editRequest', function(id, value) return value end) local mode = 'editRequest'", false, declined("lua-edit-request")),
            ("listenEdit('edit' .. 'Request', function(id, value) return value end)", false, declined("lua-edit-request")),
            ("listenEdit('editInput' and ('edit' .. 'Request'), function(id, value) return value end)", false, declined("lua-edit-request")),
            ("editRequestFuncs[1] = function(id, value) return value end", false, declined("lua-edit-request")),
            ("callListenMain = nil", false, declined("lua-edit-request")),
            ("function onOutput(id) end", false, Ok(())),
            ("listenEdit('editOutput', function(id, value) return value .. hash(id, getBackgroundEmbedding(id)):await() end)", false, Ok(())),
            ("listenEdit('editRequest', function(id, value) return value end) listenEdit('editOutput', function() end)", false, Ok(())),
            ("local kind = 'editOutput'", false, declined("lua-output")),
            ("editOutputFuncs[1] = function(id, value) return value end", false, declined("lua-output")),
            ("onStart = async(function(id) getTokens(id, 'text'):await() end)", false, Ok(())),
            ("listenEdit('editRequest', function(id, value) getTokens(id, 'x'):await() return value end)", false, Ok(())),
            ("function onStart(id) cbs('{{user}}') end", false, Ok(())),
            ("function onStart(id) getPersonaDescription(id) end", false, Ok(())),
            ("function onStart(id) getLoreBooksMain(id, 'key') end", true, Ok(())),
            ("function onStart(id) getLoreBooks(id, 'key') end", false, Ok(())),
            ("function onStart(id) LLM(id, {}) axLLM(id, {}) simpleLLM(id, '') end", true, Ok(())),
            ("onStart = async(function(id) loadLoreBooksMain(id):await() end)", true, Ok(())),
            ("function onStart(id) return loadLoreBooks(id) end", true, Ok(())),
            ("function onStart(id) request(id, 'https://example.invalid') end", true, Ok(())),
            (r#"listenEdit("editRequest", function(id, value) value[1].content = value[1].content .. " [selected module request]" return value end)"#,
                true, Ok(())),
            (r#"local invoke = _G["request"]"#, true, declined("lua-host:_G")),
            (r#"local dump = string["dump"]"#, true, Err(lua_std("string.dump"))),
            ("_G['on' .. 'Output'] = function(id) end", false, declined("lua-host:_G")),
            // Card scripts may share writers across preparation and buffered output.
            ("function onStart(id) setName(id, 'n') upsertLocalLoreBook(id, 'c', 'x', {}) end", false, Ok(())),
            ("function onOutput(id) end function onStart(id) setDescription(id, 'd') end", false, Ok(())),
            ("listenEdit('editOutput', function(id, value) return value end) local write = setBackgroundEmbedding", false, Ok(())),
        ] {
            assert_eq!(screened(code, low_level), expected, "{code}");
        }
        // Input has no network service. A real call still declines there, unlike references in strings or comments.
        for (code, expected) in [
            (r#"local label = 'request'; local escaped = "label \" request"; local detail = [=[ request ]==] text ]=]"#, Ok(())),
            ("-- request\r\n--[=[ request \n more ]=]\nlocal value = 'text'", Ok(())),
            (r#"local escaped = "label \" request"; local invoke = request"#, declined("lua-host:request")),
            ("-- request\rlocal invoke = request", declined("lua-host:request")),
            ("--[=[ request \n more ]=]\nlocal detail = [[request]]\nlocal invoke = request", declined("lua-host:request")),
        ] {
            assert_eq!(screen_source(code, true, Route::Input), expected, "{code}");
        }
        assert_eq!(screened(&"-".repeat(Limits::default().source_bytes + 1), false), declined("lua-host:source-bytes"));
        // Beside a Lua source, the name a `runtrigger` or `v2RunTrigger` passes is the global its nested run's Lua calls.
        let beside_lua = |effect: &Value| json!({"triggerscript": [
            {"type": "start", "effect": [{"type": "triggerlua", "code": "function luaManual(id) end"}]},
            {"type": "start", "effect": [effect]}]});
        for (effect, expected) in [
            (json!({"type": "runtrigger", "value": "luaManual"}), Ok(())),
            (json!({"type": "runtrigger", "value": null}), Ok(())),
            (json!({"type": "runtrigger", "value": "cbs"}), Ok(())),
            (json!({"type": "runtrigger", "value": "alertNormal"}), Ok(())),
            (json!({"type": "v2RunTrigger", "target": "reloadDisplay"}), Ok(())),
            (json!({"type": "v2RunTrigger", "target": "LLMMain"}), Ok(())),
            (json!({"type": "v2RunTrigger", "target": "getLoreBooks"}), Ok(())),
            (json!({"type": "runtrigger", "value": "collectgarbage"}), Err(lua_std("collectgarbage"))),
            (json!({"type": "runtrigger", "value": "load"}), declined("lua-host:load")),
            (json!({"type": "runtrigger", "value": "editRequest"}), declined("lua-edit-request")),
            (json!({"type": "v2RunTrigger", "target": "output"}), Ok(())),
        ] {
            assert_eq!(screen(&beside_lua(&effect)), expected, "{effect}");
        }
        let alone = json!({"triggerscript": [{"type": "start", "effect": [{"type": "runtrigger", "value": "LLMMain"}]}]});
        assert_eq!(screen(&alone), Ok(()));
        // A code that is not text is screened, and the `editRequest` batch runs it, in its string form, or as empty text
        // for an object or array.
        let codes = [json!("function onStart(id) end"), json!(null), json!(1.5), json!(true), json!({"a": 1}), json!([1])];
        let unwritten = json!({"triggerscript": codes.iter().map(|code| json!({"type": "manual", "effect": [{"type": "triggerlua", "code": code}]}))
            .chain([json!({"type": "manual", "effect": [{"type": "triggerlua"}]})]).collect::<Vec<_>>()});
        assert_eq!(screen(&unwritten), Ok(()));
        assert_eq!(edit_triggers(&unwritten), ["function onStart(id) end", "null", "1.5", "true", "", "", "undefined"]);
        // The response side declines only what TS runs after the response.
        let character = |code: &str| json!({"triggerscript": [{"type": "start", "effect": [{"type": "triggerlua", "code": code}]}]});
        for (code, expected) in [
            ("function onStart(id) cbs('{{user}}') end", Ok(())),
            ("listenEdit('editRequest', function(id, value) return value end)", Ok(())),
            ("listenEdit('editDisplay', function(id, value) return value end)", Ok(())),
            ("function onOutput(id) setChat(id, 0, 'replacement') return false end", Ok(())),
            ("function onOutput(id) setDescription(id, 'd') end", Ok(())),
            ("function onOutput(id) setChatRole(id, 0, 'user') end", declined("lua-output")),
            ("function onOutput(id) setFullChat(id, {}) end", declined("lua-output")),
            ("listenEdit(kind, function(id, value) return value end)", declined("lua-output")),
            ("editOutputFuncs[1] = function(id, value) return value end", declined("lua-output")),
            ("rawset(_G, 'onOutput', print)", declined("lua-output")),
            ("listenEdit('editOutput', function(id, value) setFullChat(id, {}) end)", declined("lua-output")),
            ("listenEdit('editOutput', function(id, value) setChatRole(id, 0, 'user') end)", declined("lua-output")),
        ] {
            let card = character(code);
            assert_eq!(screen_output(&card, false), expected, "{code}");
            assert_eq!(screen_output(&card, true), expected, "{code}");
        }
        let writer = character("listenEdit('editOutput', function(id, value) setBackgroundEmbedding(id, value) return value end)");
        assert_eq!(screen_output(&writer, false), Ok(()));
        assert_eq!(screen_output(&writer, true), declined("lua-host:setBackgroundEmbedding"));
        for handler in ["", "function onOutput(id) setChatVar(id, 'seen', 'yes') end"] {
            let card = character(&format!("{handler} listenEdit('editOutput', function(id, value) setChat(id, 0, value) return value end)"));
            assert_eq!(screen_output(&card, false), Ok(()), "{handler}");
            assert_eq!(screen_output(&card, true), Ok(()), "{handler}");
        }
    }

    fn call(code: &str, low_level: bool, budget: &Budget) -> HostRequest {
        let call = LuaCall { code: Text::from_str(code, budget).unwrap(), entry: Text::from_str("start", budget).unwrap(), low_level,
            deadline: LuaDeadline::Listener };
        HostRequest::Lua { trigger: LuaTrigger::Effect { trigger: 0, effect: 0, call }, mode: LuaMode::Trigger(TriggerMode::Start),
            payload: Ir::Undefined, view: LuaView::default() }
    }

    fn seed(records: &mut LuaRecords, snapshot: &PreparationSnapshot, budget: &Budget) {
        let input = super::super::prepare::prompt_input(snapshot, budget).unwrap();
        let evaluation = super::super::modules::Evaluation::capture(input, budget).unwrap();
        let entropy = super::super::rng::RunEntropy::new(&super::super::cbs::Draws::Fresh);
        records.set_seed(super::super::cbs::LuaSeed::capture(&evaluation.input, &evaluation.modules,
            entropy.rng, entropy.clock, snapshot.host.as_ref(), budget).unwrap());
    }

    // The page answers one call at a time.
    #[test]
    fn a_page_call_waits_while_the_page_answers_a_model_call() {
        use risunest_native_lua_experimental::HostValue;
        use std::{cell::RefCell, task::Poll};

        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap();
        let mut records = LuaRecords::preparation();
        seed(&mut records, &snapshot, &budget);
        let order = RefCell::new(Vec::new());
        let code = "onStart = async(function(id)
            local model = simpleLLM(id, 'Hi.')
            local image = getCharacterImageMain(id)
            model:await() image:await()
        end)";
        let (reply, ran) = answer_on(&Mutex::new(spawn().ok()), call(code, true, &budget), &snapshot, &mut records, &[], &budget, None, true,
            &mut |call| match call {
                HostCall::Model(_) => {
                    order.borrow_mut().push("model");
                    let (order, mut polls) = (&order, 0);
                    Served::PagePending(Box::pin(std::future::poll_fn(move |_| {
                        polls += 1;
                        if polls < 3 { return Poll::Pending; }
                        order.borrow_mut().push("answer");
                        Poll::Ready(Ok(HostAnswer::ModelObject { success: true, result: HostValue::Text(Vec::new()) }))
                    })))
                }
                HostCall::Page(_) => {
                    order.borrow_mut().push("image");
                    Served::Now(HostAnswer::Page(HostReply::Value(Ir::Text(Text::from_str("", &budget).unwrap()))))
                }
                call => serve_timers(call),
            }).unwrap();
        assert!(ran && matches!(reply, HostReply::Lua(_)), "{reply:?}");
        assert_eq!(*order.borrow(), ["model", "answer", "image"]);
    }

    // Compare the screen with the host's decisions for each permission key and check errors that stay inside the handler.
    #[test]
    fn the_screen_serves_what_the_host_serves() {
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::new(std::sync::atomic::AtomicBool::new(false))).unwrap();
        let mut records = LuaRecords::preparation();
        seed(&mut records, &snapshot, &budget);
        let cancel = Cancellation::new();
        let app = crate::test_app::mock_app();
        let host = super::super::owner::OwnerHost::new("Synthetic").unwrap().with_lua_request(app.handle().clone());
        let services = Services { snapshot: &snapshot, budget: &budget, cancel: &cancel, request: host.lua_request.as_ref(),
            page: None, embedding: None, cache: None,
            transport: super::super::owner::OwnerLimits::production().transport, redraw: None, models: None };
        let mut served = [0; 2];
        for low_level in [false, true] {
            let thread = Mutex::new(spawn().ok());
            for (name, _, gate) in HOST_API {
                // `logMain` and the prompt helpers raise on what `JSON.parse` throws on.
                let arguments = match gate {
                    Gate::LowLevel if name == "generateImage" => "id, 'sky', '', {orientation='square'}",
                    Gate::LowLevel if name == "similarity" => "id, 'query', {'text'}",
                    Gate::LowLevel if name == "request" => "id, 'invalid'",
                    Gate::Safe if name == "alertSelect" => "id, {'choice'}",
                    Gate::Safe if name == "getTokens" => "id, 'text'",
                    Gate::Served if name == "hash" => "id, 'text'",
                    Gate::Served if name == "cbs" => "'{{user}}'",
                    Gate::Served if name == "getLoreBooksMain" => "id, 'key'",
                    Gate::Log => "'1'", Gate::ParsedPrompt => "id, '{'", _ => "id" };
                let code = format!("function onStart(id) {name}({arguments}) end");
                let (reply, ran) = answer_on(&thread, call(&code, low_level, &budget), &snapshot, &mut records, &[], &budget, None,
                    true, &mut |call| match call {
                        HostCall::Page(PageCall::GetMainImage { .. }) =>
                            Served::Now(HostAnswer::Page(HostReply::Value(Ir::Text(Text::from_str("", &budget).unwrap())))),
                        HostCall::Page(_) => Served::Now(HostAnswer::Page(HostReply::Value(Ir::Undefined))),
                        HostCall::Similarity { .. } => Served::Now(HostAnswer::Similarity(HostReply::Value(Ir::Undefined))),
                        _ => services.serve(call),
                    }).unwrap();
                assert!(ran, "{name}");
                if matches!(name, "cbs" | "getPersonaDescription" | "getLoreBooksMain" | "loadLoreBooksMain") {
                    assert!(matches!(&reply, HostReply::Lua(_)), "{name} low_level={low_level}: {reply:?}");
                }
                let host = format!("lua-host:{name}");
                let refused = matches!(&reply, HostReply::Unsupported(refused) if *refused == host);
                match profile(low_level, &Route::Send { output_trigger: false, restrict_records: false }).declined.get(name) {
                    None => {
                        served[usize::from(low_level)] += 1;
                        assert!(!refused, "{name} low_level={low_level}: {reply:?}");
                    }
                    Some(declined) => {
                        assert_eq!(*declined, name);
                        assert!(refused, "{name} low_level={low_level}: {reply:?}");
                    }
                }
            }
        }
        assert_eq!(served, [HOST_API.len(); 2]);
        // These restricted operations decline at run time and fail the send by name.
        for (code, name) in [("os.time()", "lua-std:os.time"), ("dofile('x.lua')", "lua-std:dofile"),
            ("collectgarbage('count')", "lua-std:collectgarbage"), ("require('socket')", "lua-std:require")] {
            let (reply, _) = answer_in_test(call(&format!("function onStart(id) {code} end"), false, &budget), &snapshot, &mut records,
                &[], &budget).unwrap();
            assert!(matches!(&reply, HostReply::Unsupported(refused) if refused == name), "{code}: {reply:?}");
        }
        // An unavailable dump or a log argument that cannot be parsed raises inside the handler, which logs the error.
        for code in ["string.dump(print)", "logMain('{')", "logMain(0/0)", "logMain()"] {
            let (reply, _) = answer_in_test(call(&format!("function onStart(id) {code} end"), false, &budget), &snapshot, &mut records,
                &[], &budget).unwrap();
            assert!(matches!(&reply, HostReply::Lua(_)), "{code}: {reply:?}");
        }
    }

    // The record fields the card's Lua names a writer for, through a prelude helper or a `runtrigger` name too, which the
    // reservation's guard holds.
    #[test]
    fn the_record_writes_of_card_lua_are_the_writers_its_sources_name() {
        let card = |effects: Value| json!({"triggerscript": [{"type": "start", "effect": effects}]});
        let lua = |code: &str| json!({"type": "triggerlua", "code": code});
        assert_eq!(record_writes(&card(json!([lua("function onStart(id) setChatVar(id, 'a', 'b') end")]))), Vec::<&str>::new());
        assert_eq!(record_writes(&card(json!([lua("function onStart(id) upsertLocalLoreBook(id, 'c', 'x', {}) setName(id, 'n') setName(id, 'm') end"),
            lua("-- setCharacterFirstMessage")]))), ["localLore", "name", "firstMessage"]);
        assert_eq!(record_writes(&card(json!([lua("function onStart(id) end"), {"type": "runtrigger", "value": "setDescription"},
            {"type": "v2RunTrigger", "target": "setBackgroundEmbedding"}]))), ["desc", "backgroundHTML"]);
        let mixed = json!({"triggerscript": [
            {"type": "start", "effect": [lua("function onStart(id) setName(id, 'n') end")]},
            {"type": "manual", "effect": [lua("function onOutput(id) setDescription(id, 'd') end")]},
            {"type": "manual", "effect": [lua("listenEdit('editOutput', function(id, value) upsertLocalLoreBook(id, 'x', value, {}) return value end)")]}
        ]});
        assert_eq!(output_record_writes(&mixed), ["desc", "localLore"]);
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap();
        let module = Text::from_str("function onOutput(id) setDescription(id, 'd') end", &budget).unwrap();
        let history = StoredHistory { revision: 0, character: mixed, conversation: json!({}), messages: vec![], window: None };
        assert_eq!(screen_selected_modules(&history, &[(module, false)], true, false), declined("lua-host:setDescription"));
        // A `runtrigger` name calls a Lua global only beside a Lua source.
        assert_eq!(record_writes(&card(json!([{"type": "runtrigger", "value": "setDescription"}]))), Vec::<&str>::new());
    }

    #[test]
    fn rebased_listener_history_fits_by_utf8_bytes() {
        use super::super::prepare::PREPARATION_LIMITS;

        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap();
        let input = super::super::prepare::prompt_input(&snapshot, &budget).unwrap();
        let evaluation = super::super::modules::Evaluation::capture(input, &budget).unwrap();
        let mut records = LuaRecords::default();
        seed(&mut records, &snapshot, &budget);

        // After the CBS history is retained, leave 16 KiB for the chat alongside the root and card.
        let room = 16 * 1024 + owned_value_bytes(&snapshot.root) + owned_value_bytes(&snapshot.history.character);
        let mut read = |data: &str| {
            let chat = json!({"message": [{"role": "char", "data": data, "time": 123}]});
            let conversation = risunest_ir::parse_json(&chat.to_string(), &budget).unwrap();
            records.rebase_listener(&conversation, &[], &budget).unwrap();
            let _held = budget.reserve_owned(PREPARATION_LIMITS.max_owned_bytes - budget.owned_bytes() - room).unwrap();
            records.prepare_output(&snapshot, &evaluation.input.character, &conversation, &mut LuaView::default(), &budget)?;
            records.get(&snapshot, &budget)
        };
        let ascii = "a".repeat(8192);
        assert_eq!(read(&ascii).unwrap().messages[0]["data"], ascii);
        assert!(matches!(read(&"가".repeat(8192)), Err(StageError::Limit(name)) if name == "owned-bytes"));
    }

    // A source that reads or writes the whole history declines on a stored history past the host's limits, each bound at
    // its edge: the projection's nodes, the reader's decoding in half the Lua heap, and the writer's text in a sixteenth
    // of the argument byte limit. A source that names none of them is not bounded.
    #[test]
    fn a_whole_history_reader_or_writer_declines_past_the_host_limits() {
        use risunest_native_lua_experimental::ValueLimits;
        let card = |code: &str| json!({"triggerscript": [{"type": "start", "effect": [{"type": "triggerlua", "code": code}]}]});
        let rows = |count: usize, data: &str| StoredHistory { revision: 0, character: json!({}), conversation: json!({}), window: None,
            messages: (0..count).map(|_| json!({"role": "user", "data": data, "chatId": null})).collect() };
        let limits = |nodes: usize, memory_bytes: usize, utf8_bytes: usize| Limits { memory_bytes,
            values: ValueLimits { nodes, utf8_bytes, ..Limits::default().values }, ..Limits::default() };
        let past = || declined("lua-host:history-limit");
        // A row is nine nodes with the `chatId` the send gives it, and the list one more.
        let nodes = limits(1 + 9 * 3, 1 << 30, 1 << 30);
        for code in ["log(getFullChat(id))", "getRecentChats(id, 1)", "getFullChatMain(id)", "setFullChat(id, {})", "setFullChatMain(id, '[]')"] {
            assert_eq!(history_fits(&card(code), &[], &rows(3, "m"), nodes), Ok(()), "{code}");
            assert_eq!(history_fits(&card(code), &[], &rows(4, "m"), nodes), past(), "{code}");
        }
        assert_eq!(history_fits(&card("getChat(id, 0) setChat(id, 0, 'x')"), &[], &rows(4, "m"), nodes), Ok(()));
        let beside = json!({"triggerscript": [{"type": "start", "effect": [{"type": "triggerlua", "code": "function luaManual(id) end"}]},
            {"type": "start", "effect": [{"type": "runtrigger", "value": "getFullChat"}]}]});
        assert_eq!(history_fits(&beside, &[], &rows(4, "m"), nodes), past());
        assert_eq!(history_fits(&json!({}), &["getFullChat(id)"], &rows(4, "m"), nodes), past());
        // Two escapes in one string, which `json.lua` decodes through parts.
        let history = rows(2, "a\nb\"c");
        let (bytes, escapes) = history_projection(&history, ValueLimits::default()).unwrap();
        assert_eq!(escapes, 2);
        let heap = 2 * (2 * bytes + 2 * ROW_BYTES + 2 * ESCAPE_BYTES);
        assert_eq!(history_fits(&card("getFullChat(id)"), &[], &history, limits(1 << 20, heap, 1 << 30)), Ok(()));
        assert_eq!(history_fits(&card("getFullChat(id)"), &[], &history, limits(1 << 20, heap - 2, 1 << 30)), past());
        assert_eq!(history_fits(&card("setFullChat(id, {})"), &[], &history, limits(1 << 20, heap - 2, 1 << 30)), Ok(()));
        assert_eq!(history_fits(&card("setFullChat(id, {})"), &[], &history, limits(1 << 20, 1 << 30, 16 * bytes)), Ok(()));
        assert_eq!(history_fits(&card("setFullChat(id, {})"), &[], &history, limits(1 << 20, 1 << 30, 16 * bytes - 1)), past());
        // A row the read cannot coerce fails inside the handler, as in TS.
        assert_eq!(history_fits(&card("getFullChat(id)"), &[], &StoredHistory { messages: vec![Value::Null], ..history }, nodes), Ok(()));
    }

    // Static admission does not compile Lua. The owned run compiles empty code for containers and null,
    // and attempts to compile the string forms of numbers and booleans.
    #[test]
    fn start_lua_admits_and_normalizes_stored_non_text_code() {
        use super::super::prepare::{admit_ollama, prepare_ollama_owned, PreparedSend};
        super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
        for (code, sends) in [(Value::Null, true), (json!({"a": 1}), true), (json!([1]), true),
            (json!(1), false), (json!(true), false)] {
            let card = json!({"character": {"triggerscript": [{"comment": "", "type": "start", "conditions": [],
                "effect": [{"type": "triggerlua", "code": code}]}]}});
            let (_directory, mut store, intent) = stored(&database(&card));
            let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
            assert_eq!(admit_ollama(&snapshot).map(|_| ()), Ok(()), "{code}");
            let attempt = prepare_ollama_owned(&snapshot);
            match attempt.result {
                Ok(PreparedSend::Turn(turn)) if sends => {
                    assert!(turn.messages.iter().any(|message| message.role == "user" && message.content == "Second question."),
                        "{code}: {:?}", turn.messages);
                }
                Err(PreparationError::Invalid(name)) if !sends && name == "trigger-error" => {}
                other => panic!("{code}: {other:?}"),
            }
            assert!(attempt.variables.assignments.is_empty(), "{code}: {:?}", attempt.variables);
            let character = store.read_character("character", None).unwrap().unwrap().value;
            assert_eq!(character["triggerscript"][0]["effect"][0]["code"], code);
        }
    }

    #[test]
    fn avatar_reads_require_a_page_at_reservation_and_after_script_adoption() {
        use super::super::{cbs::HostCapture, prepare::{admit_ollama, admit_output_hosts, admit_response}};
        super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
        let (_directory, mut store, mut intent) = stored(&database(&json!({})));
        let mut current = store.generation_preparation_snapshot(&intent).unwrap();
        let mut host = HostCapture::new(vec![(0, 0)], 8_640_000_000_000_000);
        host.page_calls = true;
        intent.host = Some(host);
        let issued = store.generation_preparation_snapshot(&intent).unwrap();
        assert!(!admit_ollama(&issued).unwrap().page_calls);

        current.history.character["lowLevelAccess"] = json!(false);
        for (call, host) in [
            ("getCharacterImage(id)", "getCharacterImageMain"),
            ("getPersonaImage(id)", "getPersonaImageMain"),
            ("getCharacterImageMain(id):await()", "getCharacterImageMain"),
            ("getPersonaImageMain(id):await()", "getPersonaImageMain"),
        ] {
            let code = format!("listenEdit('editOutput', function(id, text) return text .. {call} end)");
            current.history.character["triggerscript"] = json!([{"type":"manual","comment":"","conditions":[],
                "effect":[{"type":"triggerlua","code":code}]}]);
            current.host = None;
            let reason = format!("lua-host:{host}");
            assert_eq!(admit_ollama(&current).map(|_| ()), declined(&reason), "{call}");
            current.host = issued.host.clone();
            assert!(admit_ollama(&current).unwrap().page_calls, "{call}");
            let (evaluation, trigger_page) = admit_response(&current, &issued).unwrap();
            assert!(matches!(admit_output_hosts(&current, &evaluation, trigger_page, false, false, false),
                Err(StageError::Unsupported(name)) if name.as_ref() == reason), "{call}");
            admit_output_hosts(&current, &evaluation, trigger_page, true, false, false).unwrap();
        }
    }

    #[test]
    fn selected_module_input_callbacks_are_admitted_only_for_ordinary_send() {
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap();
        let history = StoredHistory { revision: 0, character: json!({}), conversation: json!({}), messages: vec![], window: None };
        let check = |code: &str, ordinary| {
            let modules = [(Text::from_str(code, &budget).unwrap(), false)];
            screen_selected_modules(&history, &modules, ordinary, false)
        };
        for code in [
            "function onInput(id) setChatVar(id, 'input', 'seen') end function onOutput(id) end",
            "listenEdit('editInput', function(id, s) return s .. '!' end) listenEdit('editRequest', function(id, r) return r end)",
        ] {
            assert_eq!(check(code, true), Ok(()), "{code}");
            assert_eq!(check(code, false), declined("modules"), "{code}");
        }
        for (code, refusal) in [
            ("editDisplayFuncs[1] = function(id, s) return s end", "modules"),
            ("editInputFuncs[1] = function(id, s) return s end", "modules"),
            ("listenEdit('edit' .. 'Input', function(id, s) return s end)", "lua-edit-request"),
            ("function onInput(id) removeChat(id, 0) end", "lua-output"),
        ] {
            assert_eq!(check(code, true), declined(refusal), "{code}");
        }
    }

    #[test]
    fn input_screens_reachable_lua_with_the_owning_permissions() {
        use risunest_ir::{json::parse_json, stage::TriggerCbsVariables};
        use risunest_triggers::input::TriggerList;

        super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap();
        let request = TriggerRequest { mode: TriggerMode::Input, display: None, manual_name: None, display_mode: false,
            temp_vars: None, trigger_id: None, cbs_variables: TriggerCbsVariables::TriggerScope };
        let empty = parse_json("{}", &budget).unwrap();
        let card = parse_json(&json!({"triggerscript": [
            {"type": "output", "effect": [{"type": "v2Header"}, {"type": "triggerlua", "code": "LLMMain()"}]},
            {"type": "input", "effect": [{"type": "v2RunTrigger", "target": "nested"}]},
            {"type": "manual", "effect": [{"type": "triggerlua", "code":
                "function onInput(id) setName(id, 'seen') end listenEdit('editOutput', function(id, s) return s end)"}]},
        ]}).to_string(), &budget).unwrap();
        let check = |low_level, name: &str, code: &str| {
            let mut triggers = TriggerInput::from_card_records(&empty, &card, &empty, &budget).unwrap();
            triggers.lists.push(TriggerList { low_level, triggers: parse_json(&json!([
                {"type": "manual", "comment": name, "effect": [{"type": "v2Header"}, {"type": "triggerlua", "code": code}]},
                {"type": "manual", "effect": [{"type": "triggerlua", "code": "listenEdit('editInput', function(id,s) return s end)"}]},
            ]).to_string(), &budget).unwrap() });
            screen_input(&snapshot, &triggers, &request, &budget)
        };
        let image = "function nested(id) generateImage(id, 'sample', '') end";
        for host in ["alertNormal", "alertError", "alertInput", "alertSelect", "alertConfirm", "getTokens"] {
            let code = format!("function nested(id) {host}(id, 'sample') end");
            assert!(matches!(check(false, "nested", &code), Err(StageError::Unsupported(name)) if name.as_ref() == format!("lua-host:{host}")));
        }
        for helper in ["getCharacterImage", "getPersonaImage"] {
            let code = format!("function nested(id) return {helper}(id) end");
            assert!(matches!(check(true, "nested", &code),
                Err(StageError::Unsupported(name)) if name.as_ref() == format!("lua-host:{helper}Main")));
        }
        let search = "function nested(id) similarity(id, 'sample', {'text'}) end";
        let get = "function nested(id) request(id, 'sample') end";
        assert!(matches!(check(true, "nested", get), Err(StageError::Unsupported(name)) if name == "lua-host:request"));
        assert!(check(false, "nested", get).is_ok());
        assert!(matches!(check(true, "nested", search), Err(StageError::Unsupported(name)) if name == "lua-host:similarity"));
        assert!(check(false, "nested", search).is_ok());
        assert!(check(true, "nested", "function nested(id) sleep(id, 1):await() end").is_ok());
        assert!(matches!(check(true, "nested", image), Err(StageError::Unsupported(name)) if name == "lua-host:generateImage"));
        assert!(check(false, "nested", "function nested(id) return cbs(getPersonaDescription(id)), getLoreBooks(id, 'key') end").is_ok());
        for host in ["loadLoreBooksMain", "loadLoreBooks"] {
            let code = format!("function nested(id) {host}(id) end");
            assert!(matches!(check(true, "nested", &code),
                Err(StageError::Unsupported(name)) if name == "lua-host:loadLoreBooksMain"), "{host}");
            assert!(check(false, "nested", &code).is_ok(), "{host}");
        }
        assert!(check(true, "unused", image).is_ok());
        // A denied low-level call stays inside Lua. A non-leading effect never joins the edit batch.
        assert_eq!(check(false, "nested", image).unwrap().unwrap().len(), 2);
    }

    #[test]
    fn only_privileged_lore_triggers_need_the_refreshed_tokenizer() {
        use super::super::prepare;

        super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let issued = store.generation_preparation_snapshot(&intent).unwrap();
        let mut current = store.generation_preparation_snapshot(&intent).unwrap();
        current.preset["aiModel"] = json!("custom");
        current.preset["currentPluginProvider"] = json!("uncaptured");
        for (low_level, code, needs_counter) in [
            (true, "function onOutput(id) loadLoreBooksMain(id, 1):await() end", true),
            (true, "function onOutput(id) loadLoreBooks(id) end", true),
            (false, "function onOutput(id) loadLoreBooksMain(id, 1):await() end", false),
            (true, "listenEdit('editOutput', function(id, s) loadLoreBooksMain(id):await() return s end)", false),
            (true, "listenEdit('editOutput', function(id, s) return s end) function onOutput(id) loadLoreBooks(id) end", true),
        ] {
            current.history.character["lowLevelAccess"] = json!(low_level);
            current.history.character["triggerscript"] = json!([{"type":"output","comment":"","conditions":[],
                "effect":[{"type":"triggerlua","code":code}]}]);
            let preview = prepare::admit_stream_preview(&current, &issued, true, false, false, false);
            assert_eq!(preview.map(|_| ()), Ok(()), "preview: {code}");
            let (evaluation, trigger_page) = prepare::admit_response(&current, &issued).unwrap();
            let result = prepare::admit_output_hosts(&current, &evaluation, trigger_page, false, false, false);
            let expected = if needs_counter { Err(StageError::Unsupported("tokenizer".into())) } else { Ok(()) };
            assert_eq!(result, expected, "low_level={low_level}: {code}");
        }
    }

    // Before reservation, a send whose triggers hold Lua declines when the process has no Lua thread.
    #[test]
    fn a_send_with_lua_declines_without_the_thread() {
        let lua = json!({"triggerscript": [{"comment": "", "type": "start", "conditions": [],
            "effect": [{"type": "triggerlua", "code": "function onStart(id) end"}]}]});
        let none = Mutex::new(None);
        assert_eq!(thread_on(&none, has_lua(&lua)), declined("lua-host:thread"));
        let unwritten = json!({"triggerscript": [{"type": "start", "effect": [{"type": "triggerlua", "code": null}]}]});
        assert_eq!(thread_on(&none, has_lua(&unwritten)), declined("lua-host:thread"));
        assert_eq!(thread_on(&none, has_lua(&json!({"triggerscript": [{"type": "start", "effect": [{"type": "v2StopTrigger"}]}]}))), Ok(()));
        assert_eq!(thread_on(&Mutex::new(spawn().ok()), has_lua(&lua)), Ok(()));
        // The admission asks for the thread before it reserves the send.
        let (_directory, mut store, intent) = stored(&database(&json!({"character": lua})));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        WITHOUT_THREAD.set(true);
        let admitted = super::super::prepare::admit_ollama(&snapshot).map(|_| ());
        WITHOUT_THREAD.set(false);
        assert_eq!(admitted, declined("lua-host:thread"));
    }

    // The call's request and records are taken here, so a stop after this returns finds the call queued.
    fn queued(thread: &Arc<Mutex<Option<LuaThread>>>, snapshot: &Arc<PreparationSnapshot>, code: &str, stop: &Arc<AtomicBool>)
        -> std::thread::JoinHandle<(HostReply, bool)> {
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, stop.clone()).unwrap();
        let request = call(code, false, &budget);
        let mut records = LuaRecords::default();
        records.get(snapshot, &budget).unwrap();
        let (thread, snapshot) = (thread.clone(), snapshot.clone());
        std::thread::spawn(move || answer_on(&thread, request, &snapshot, &mut records, &[], &budget, None, false, &mut serve_timers).unwrap())
    }

    // A hard stop of a send ends its wait for a call queued behind another send's, and the thread ends that call without
    // running its chunk once it reaches it; the running call is not interrupted. A user stop leaves the budget alone, so
    // its wait goes on until the call returns.
    #[test]
    fn a_hard_stop_ends_the_wait_for_a_queued_call() {
        use crate::native_script::lua_thread::{test_hold, TEST_HOLD};
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let mut snapshot = |name: &str| {
            let mut snapshot = store.generation_preparation_snapshot(&intent).unwrap();
            snapshot.history.conversation["scriptstate"] = json!({"$hold": name});
            Arc::new(snapshot)
        };
        let code = format!("function onStart(id) {TEST_HOLD}(getChatVar(id, 'hold')) end");
        let thread = Arc::new(Mutex::new(spawn().ok()));
        let hold = |name: &str| {
            let (entered, running) = tokio::sync::oneshot::channel();
            let (release, held) = std::sync::mpsc::channel::<()>();
            test_hold(name, entered, held);
            (running, release)
        };
        let (running, first_release) = hold("queued-first");
        let first = queued(&thread, &snapshot("queued-first"), &code, &Arc::default());
        running.blocking_recv().unwrap();
        let (mut second_running, second_release) = hold("queued-second");
        let stop = Arc::new(AtomicBool::new(false));
        let second = queued(&thread, &snapshot("queued-second"), &code, &stop);
        stop.store(true, std::sync::atomic::Ordering::Release);
        let (reply, ran) = second.join().unwrap();
        assert!(matches!(reply, HostReply::Cancelled) && !ran, "{reply:?}");
        assert!(!first.is_finished(), "the running call ended");
        // From here a queued call that ran would pass its hold.
        drop(second_release);
        drop(first_release);
        let (reply, ran) = first.join().unwrap();
        assert!(matches!(reply, HostReply::Lua(_)) && ran, "{reply:?}");
        // The same engine answers in order, so this answer follows the queued call's end.
        let (reply, _) = queued(&thread, &snapshot("queued-third"), &code, &Arc::default()).join().unwrap();
        assert!(matches!(reply, HostReply::Lua(_)), "{reply:?}");
        assert!(second_running.try_recv().is_err(), "the queued call ran after its send's hard stop");
    }

    // A call whose owner answers the calls its Lua makes through `serve`.
    fn served(thread: &Arc<Mutex<Option<LuaThread>>>, snapshot: &Arc<PreparationSnapshot>, code: &str, stop: &Arc<AtomicBool>,
        mut serve: impl FnMut(HostCall) -> Served<'static> + Send + 'static) -> std::thread::JoinHandle<(HostReply, bool)> {
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, stop.clone()).unwrap();
        let request = call(code, false, &budget);
        let mut records = LuaRecords::default();
        records.get(snapshot, &budget).unwrap();
        let (thread, snapshot) = (thread.clone(), snapshot.clone());
        std::thread::spawn(move || answer_on(&thread, request, &snapshot, &mut records, &[], &budget, None, false, &mut serve).unwrap())
    }

    // The chat variables a reply wrote, in order.
    fn variables(reply: &HostReply) -> Vec<(String, String)> {
        let HostReply::Lua(reply) = reply else { panic!("{reply:?}") };
        reply.effects.iter().filter_map(|effect| match effect {
            Effect::ChatVariable { name, value: Ir::Text(value) } => Some((name.as_unicode()?.to_owned(), value.as_unicode()?.to_owned())),
            _ => None,
        }).collect()
    }

    fn written(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect()
    }

    // An awaited `sleep` longer than the listener deadline does not time out the handler: the deadline stops while the
    // owner holds the timer, and still bounds the handler's own work after the wait.
    #[test]
    fn a_wait_for_the_owner_pauses_the_handler_deadline() {
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let snapshot = Arc::new(store.generation_preparation_snapshot(&intent).unwrap());
        let thread = Arc::new(Mutex::new(LuaThread::spawn(LuaThreadConfig { limits: Limits::default(),
            deadlines: Deadlines { listener: Duration::from_millis(250), ..Deadlines::default() }, capacity: ENGINE_CACHE }).ok()));
        let started = Instant::now();
        let code = "onStart = async(function(id) sleep(id, 400):await() setChatVar(id, 'slept', 'yes') end)";
        let (reply, ran) = served(&thread, &snapshot, code, &Arc::default(), serve_timers).join().unwrap();
        assert!(ran && started.elapsed() >= Duration::from_millis(400), "{reply:?}");
        assert_eq!(variables(&reply), written(&[("slept", "yes")]));
        let code = "onStart = async(function(id) sleep(id, 400):await() setChatVar(id, 'woke', 'yes') \
            for index = 1, 1e9 do end setChatVar(id, 'spun', 'yes') end)";
        let (reply, _) = served(&thread, &snapshot, code, &Arc::default(), serve_timers).join().unwrap();
        assert_eq!(variables(&reply), written(&[("woke", "yes")]));
    }

    // A script can start many counts before it awaits one, and show notices faster than the page takes them.
    #[test]
    fn a_script_starts_more_calls_than_the_owner_runs_at_once() {
        use std::{cell::Cell, rc::Rc, task::Poll};
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::default()).unwrap();
        let code = "onStart = async(function(id)
            for index = 1, 600 do alertNormal(id, 'notice') end
            local counts, total = {}, 0
            for index = 1, 100 do counts[index] = getTokens(id, 'text') end
            for index = 1, 100 do total = total + counts[index]:await() end
            setChatVar(id, 'total', tostring(total)) end)";
        let mut notices = 0;
        let (running, most) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let (reply, _) = answer_on(&Mutex::new(spawn().ok()), call(code, false, &budget), &snapshot, &mut LuaRecords::default(), &[],
            &budget, None, true, &mut |call| match call {
                HostCall::Page(PageCall::Normal(_)) => {
                    // The page takes the first notice late, so the others fill the queue.
                    if notices == 0 { std::thread::sleep(Duration::from_millis(50)); }
                    notices += 1;
                    Served::Now(HostAnswer::Page(HostReply::Value(Ir::Undefined)))
                }
                HostCall::Tokens(_) => {
                    let (running, most) = (running.clone(), most.clone());
                    Served::Pending(Box::pin(async move {
                        running.set(running.get() + 1);
                        most.set(most.get().max(running.get()));
                        let done = Instant::now() + Duration::from_millis(50);
                        std::future::poll_fn(|_| if Instant::now() < done { Poll::Pending } else { Poll::Ready(()) }).await;
                        running.set(running.get() - 1);
                        Ok(HostAnswer::Tokens(1))
                    }))
                }
                call => serve_timers(call),
            }).unwrap();
        assert_eq!(variables(&reply), written(&[("total", "100")]));
        assert_eq!(notices, 600);
        assert!(most.get() <= MAX_RUNNING, "{}", most.get());
    }

    // A hard stop of the send while its Lua waits for the owner ends the owner's wait and the call; the next call runs
    // without waiting for the timer. The thread ends the call itself, also while the owner still holds the timer.
    #[test]
    fn a_hard_stop_during_a_wait_for_the_owner_ends_the_call() {
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let snapshot = Arc::new(store.generation_preparation_snapshot(&intent).unwrap());
        let thread = Arc::new(Mutex::new(spawn().ok()));
        let (asked, waiting) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let code = "onStart = async(function(id) sleep(id, 20000):await() setChatVar(id, 'slept', 'yes') end)";
        let sleeping = served(&thread, &snapshot, code, &stop, move |call| { let _ = asked.send(()); serve_timers(call) });
        waiting.recv_timeout(Duration::from_secs(30)).unwrap();
        let stopped = Instant::now();
        stop.store(true, std::sync::atomic::Ordering::Release);
        let (reply, _) = sleeping.join().unwrap();
        assert!(matches!(reply, HostReply::Cancelled), "{reply:?}");
        let next = "function onStart(id) setChatVar(id, 'next', 'ran') end";
        let (reply, _) = served(&thread, &snapshot, next, &Arc::default(), serve_timers).join().unwrap();
        assert_eq!(variables(&reply), written(&[("next", "ran")]));
        assert!(stopped.elapsed() < Duration::from_secs(10), "{:?}", stopped.elapsed());
        let stop = Arc::new(AtomicBool::new(false));
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, stop.clone()).unwrap();
        let (calls, nested) = mpsc::sync_channel(CALL_QUEUE);
        let job = LuaJob { request: call(code, false, &budget), owner: "character".into(), triggers: Vec::new(),
            snapshot: LuaRecords::default().get(&snapshot, &budget).unwrap(), processor: None, budget: budget.clone(),
            request_listener_notice: None, record_writes: false, interactions: false, output_waits: false, calls: Some(calls) };
        let response = thread.lock().unwrap().as_ref().unwrap().submit(job).ok().unwrap();
        let held = nested.recv_timeout(Duration::from_secs(30)).unwrap();
        stop.store(true, std::sync::atomic::Ordering::Release);
        let reply = response.recv_timeout(Duration::from_secs(10)).expect("the thread kept waiting for the owner");
        assert!(matches!(reply, Ok(HostReply::Cancelled)), "{reply:?}");
        drop(held);
    }

    // A second call to the same engine runs once its wait has ended.
    #[test]
    fn a_call_queued_behind_a_wait_runs_after_it() {
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let snapshot = Arc::new(store.generation_preparation_snapshot(&intent).unwrap());
        let thread = Arc::new(Mutex::new(spawn().ok()));
        let (asked, waiting) = mpsc::channel();
        let code = "onStart = async(function(id)
            if not woke then sleep(id, 300):await() woke = true setChatVar(id, 'first', 'woke')
            else setChatVar(id, 'second', 'ran') end end)";
        let first = served(&thread, &snapshot, code, &Arc::default(), move |call| { let _ = asked.send(Instant::now()); serve_timers(call) });
        let asked_at = waiting.recv_timeout(Duration::from_secs(30)).unwrap();
        let (reply, _) = served(&thread, &snapshot, code, &Arc::default(), serve_timers).join().unwrap();
        assert!(asked_at.elapsed() >= Duration::from_millis(250), "{:?}", asked_at.elapsed());
        assert_eq!(variables(&reply), written(&[("second", "ran")]));
        let (reply, _) = first.join().unwrap();
        assert_eq!(variables(&reply), written(&[("first", "woke")]));
    }

    #[test]
    fn a_second_character_runs_the_same_script_while_the_first_sleeps() {
        super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
        let (_directory, mut store, intent) = stored(&database(&json!({})));
        let mut snapshot = |id: &str| {
            let mut snapshot = store.generation_preparation_snapshot(&intent).unwrap();
            snapshot.history.character["chaId"] = json!(id);
            snapshot.history.conversation["scriptstate"] = json!({"$owner": id});
            snapshot
        };
        let (first, second) = (snapshot("sleeping-character"), snapshot("sending-character"));
        let code = "onStart = async(function(id)
            if getChatVar(id, 'owner') == 'sleeping-character' then sleep(id, 600000):await() end
            setChatVar(id, 'sent', getChatVar(id, 'owner')) end)";
        let stop = Arc::new(AtomicBool::new(false));
        let first_stop = stop.clone();
        let (asked, waiting) = mpsc::channel();
        let sleeping = std::thread::spawn(move || {
            let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, first_stop).unwrap();
            answer(call(code, false, &budget), &first, &mut LuaRecords::default(), &[], &budget, None,
                &mut |call| { let _ = asked.send(()); serve_timers(call) }).unwrap()
        });
        waiting.recv_timeout(Duration::from_secs(30)).unwrap();
        let (done, result) = mpsc::channel();
        let sending = std::thread::spawn(move || {
            let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::default()).unwrap();
            let _ = done.send(answer(call(code, false, &budget), &second, &mut LuaRecords::default(), &[], &budget, None,
                &mut serve_timers).unwrap());
        });
        let sent = result.recv_timeout(Duration::from_secs(10));
        stop.store(true, std::sync::atomic::Ordering::Release);
        assert!(matches!(sleeping.join().unwrap(), (HostReply::Cancelled, _)));
        sending.join().unwrap();
        let (reply, ran) = sent.expect("a sleeping character held another character's send");
        assert!(ran);
        assert_eq!(variables(&reply), written(&[("sent", "sending-character")]));
    }

    // The app's generation setup starts the process's Lua thread, and the owned preparation of a send answers its start
    // trigger's Lua there.
    #[tokio::test]
    async fn the_generation_setup_starts_the_thread_the_owned_run_uses() {
        // The process keeps the first navigator value, so this is the one the command tests send.
        super::super::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
        let card = json!({"character": {"triggerscript": [{"comment": "", "type": "start", "conditions": [], "effect": [
            {"type": "triggerlua", "code": "function onStart(id)\n  setChatVar(id, \"luaRan\", getChatVar(id, \"seed\") .. \">yes\")\nend\n"}]}]},
            "conversation": {"scriptstate": {"$seed": "stored"}}});
        let (_directory, mut store, intent) = stored(&database(&card));
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let operation = super::super::preparation_owner::admit(Arc::new(())).unwrap();
        let resources = super::super::preparation_owner::Resources::no_memory(operation,
            super::super::owner::OwnerLimits::production().transport).unwrap();
        let (value, _retention) = super::super::preparation_owner::prepare(snapshot, resources).await.into_parts();
        let super::super::preparation_owner::CompletionValue::Prepared { attempt, .. } = value else { panic!("the owned run failed") };
        assert!(attempt.result.is_ok(), "{:?}", attempt.result);
        assert_eq!(attempt.variables.assignments, vec![("luaRan".to_owned(), json!("stored>yes"))]);
    }
}
