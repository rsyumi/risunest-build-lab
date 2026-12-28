//! The tool entries of a send: the selected modules' `mcp.url` values that `connectMCPs`
//! (`src/ts/process/mcp/mcp.ts`) tries to use, classified from the stored records before any effect.

use super::cbs::HostCapture;
use super::inputs::{array, budget_error, effective_settings, PreparationError, PreparationSnapshot};
use super::prepare::{ir_value, AdmissionStage, PREPARATION_LIMITS};
use super::profile::{Profile, SendTarget};
use risunest_ir::json::parse_json_text;
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, Text, Value};
use risunest_records::modules::{ModuleSources, SelectedModules};
use std::sync::{atomic::AtomicBool, Arc};

/// The kinds of native requests that each have a switch for the tools of the modules. The page has the switches of the
/// requests it makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolUse { Chat, Script, Memory, Emotion }

impl ToolUse {
    /// The stored switch, or its value in a library without one (`src/ts/process/mcp/toolUse.ts`).
    pub(super) fn enabled(self, root: &serde_json::Value) -> bool {
        let (key, default) = match self {
            Self::Chat => ("risunestMcpChat", true),
            Self::Script => ("risunestMcpScript", true),
            Self::Memory => ("risunestMcpMemory", false),
            Self::Emotion => ("risunestMcpEmotion", false),
        };
        root[key].as_bool().unwrap_or(default)
    }
}

/// The `internal:` clients `createInternalMCP` creates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Internal { Fs, RisuAi, AiAccess, GoogleSearch, GraphMem, Dice }

/// What `connectMCPs` makes of one selected entry it does not skip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Kind {
    /// `MCPClient` over HTTP at `url`: the entry itself, or the `url` of `stdio:` JSON, starting with `https://` or `http://`.
    Remote { url: String },
    /// `stdio:` JSON with a truthy `command` and `args`: a spawned process on desktop, `mcpDesktopOnly` elsewhere.
    StdioCommand,
    /// Text no client can use, with `String(error)` of what `openMCP` throws. The send goes on without it.
    Unusable(&'static str),
    /// A `plugin:` id the page registered.
    Plugin,
    Internal(Internal),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    /// The stored `mcp.url`, the key `MCPs` holds the client under.
    pub(super) key: String,
    pub(super) kind: Kind,
}

/// Call-only unless a module explicitly selects it.
pub(super) const RISU_ACCESS: &str = "internal:risuai";

/// What `connectMCPs` works from: every selected `mcp.url` with the call-only entries it adds, whose clients the MCP
/// owner keeps, and the entries it uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ToolSelection {
    pub(super) selected: Vec<String>,
    pub(super) call_only: Vec<String>,
    pub(super) entries: Vec<Entry>,
}

impl ToolSelection {
    pub(super) fn has_page(&self) -> bool {
        self.entries.iter().any(|entry| matches!(entry.kind, Kind::Plugin | Kind::Internal(Internal::Fs | Internal::AiAccess | Internal::RisuAi)))
    }

    pub(super) fn has_graphmem(&self) -> bool {
        self.entries.iter().any(|entry| matches!(entry.kind, Kind::Internal(Internal::GraphMem)))
    }

    /// Whether the page has to serve the MCP owner's requests, the notice of an entry the send goes without included.
    pub(super) fn needs_mcp_page(&self) -> bool {
        self.entries.iter().any(|entry| !matches!(entry.kind, Kind::Internal(Internal::Dice | Internal::GraphMem)) && !self.call_only.contains(&entry.key))
    }
}

/// `getModuleMcps()` with the call-only entries `connectMCPs` adds, and the entries it uses.
pub(super) fn selection(modules: &SelectedModules, registered: Option<&[String]>, budget: &Budget) -> Result<ToolSelection, StageError> {
    let mut selected: Vec<String> = Vec::new();
    for module in modules.records() {
        budget.work(1)?;
        let Some(mcp) = module.get(b"mcp", budget)? else { continue };
        let Some(Value::Text(url)) = mcp.get(b"url", budget)? else { continue };
        if url.len_units() == 0 { continue; }
        budget.work(url.len_units())?;
        let key = String::from_utf16_lossy(&url.units().collect::<Vec<_>>());
        if !selected.contains(&key) { selected.push(key); }
    }
    let mut call_only = Vec::new();
    if !selected.iter().any(|key| key == RISU_ACCESS) {
        selected.push(RISU_ACCESS.to_owned());
        call_only.push(RISU_ACCESS.to_owned());
    }
    Ok(ToolSelection { selected, call_only, entries: entries(modules, registered, budget)? })
}

/// The entries `connectMCPs` uses from the selection, in selection order and each key once.
/// `registered` is the plugin MCP ids of the participation report; without a report every `plugin:` entry counts as
/// registered. The call-only `internal:risuai` that `connectMCPs` adds when no module selects it is not listed.
pub(super) fn entries(modules: &SelectedModules, registered: Option<&[String]>, budget: &Budget) -> Result<Vec<Entry>, StageError> {
    let mut entries: Vec<Entry> = Vec::new();
    for module in modules.records() {
        budget.work(1)?;
        // `getModuleMcps`: a truthy `v.mcp?.url`. A stored URL that is not text names no server.
        let Some(mcp) = module.get(b"mcp", budget)? else { continue };
        let Some(Value::Text(url)) = mcp.get(b"url", budget)? else { continue };
        if url.len_units() == 0 { continue; }
        budget.work(url.len_units())?;
        let key = String::from_utf16_lossy(&url.units().collect::<Vec<_>>());
        if entries.iter().any(|entry| entry.key == key) { continue; }
        if let Some(kind) = classify(url, &key, registered, budget)? { entries.push(Entry { key, kind }); }
    }
    Ok(entries)
}

fn starts_with(text: &Text, prefix: &str) -> bool {
    let mut units = text.units();
    prefix.bytes().all(|byte| units.next() == Some(u16::from(byte)))
}

const NOT_HTTP: &str = "Error: Invalid MCP URL";

// `None` for an entry `connectMCPs` skips with no effect.
fn classify(url: &Text, key: &str, registered: Option<&[String]>, budget: &Budget) -> Result<Option<Kind>, StageError> {
    if starts_with(url, "internal:") {
        let internal = match key {
            "internal:fs" => Internal::Fs,
            RISU_ACCESS => Internal::RisuAi,
            "internal:aiaccess" => Internal::AiAccess,
            "internal:googlesearch" => Internal::GoogleSearch,
            "internal:graphmem" => Internal::GraphMem,
            "internal:dice" => Internal::Dice,
            // `createInternalMCP` knows no other name.
            _ => return Ok(None),
        };
        return Ok(Some(Kind::Internal(internal)));
    }
    if starts_with(url, "plugin:") {
        // An id the page has not registered is skipped.
        let known = registered.is_none_or(|ids| ids.iter().any(|id| id == key));
        return Ok(known.then_some(Kind::Plugin));
    }
    let client = if starts_with(url, "stdio:") {
        // `parseStdioEntry`. JSON past the parser's limits counts as invalid too.
        let json = url.slice("stdio:".len(), url.len_units(), budget)?;
        let data = match parse_json_text(&json, budget) {
            Ok(data @ (Value::Object(_) | Value::Array(_))) => data,
            Ok(_) | Err(risunest_ir::Error::Syntax { .. } | risunest_ir::Error::Limit(_)) =>
                return Ok(Some(Kind::Unusable("Error: Failed to initialize stdio MCP: Error: Invalid MCP JSON"))),
            Err(error) => return Err(error.into()),
        };
        let truthy = |name: &[u8]| data.get(name, budget).map(|value| value.is_some_and(Value::truthy));
        let command = truthy(b"command")? && truthy(b"args")?;
        match data.get(b"url", budget)? {
            Some(Value::Text(url)) if url.len_units() != 0 => url.copy(budget)?,
            // `connectRemoteMCP` reads the URL as text.
            Some(url) if url.truthy() => return Ok(Some(Kind::Unusable("TypeError: url.startsWith is not a function"))),
            _ if command => return Ok(Some(Kind::StdioCommand)),
            _ => return Ok(Some(Kind::Unusable("Error: Failed to initialize stdio MCP: Error: MCP JSON does not contain a valid URL"))),
        }
    } else {
        url.copy(budget)?
    };
    let http = starts_with(&client, "https://") || starts_with(&client, "http://");
    Ok(Some(if http { Kind::Remote { url: String::from_utf16_lossy(&client.units().collect::<Vec<_>>()) } } else { Kind::Unusable(NOT_HTTP) }))
}

fn selection_error(error: StageError) -> PreparationError {
    match error {
        StageError::Limit(name) => PreparationError::Invalid(format!("limit:{name}")),
        StageError::Cancelled => PreparationError::Invalid("cancelled".into()),
        _ => PreparationError::Invalid("tool-entries".into()),
    }
}

fn registered(host: Option<&HostCapture>) -> Option<&[String]> {
    host.and_then(|host| host.plugins.as_ref()).map(|report| report.mcp_ids.as_slice())
}

/// The tools of a request beside the chat reply, with `db` the effective settings. It adds no call-only entry.
pub(super) fn auxiliary(snapshot: &PreparationSnapshot, db: &serde_json::Value, host: Option<&HostCapture>)
    -> Result<ToolSelection, PreparationError> {
    use serde_json::{json, Value as Json};
    let (modules, personas) = (array(&snapshot.root["modules"]), array(&snapshot.root["personas"]));
    if !modules.iter().chain(personas.iter().map(|persona| &persona["embeddedModule"])).any(|module| module["mcp"].is_object()) {
        return Ok(ToolSelection::default());
    }
    // Only what selects a module and names its server, not the contents of every stored module.
    let pick = |value: &Json, names: &[&str]| match value.as_object() {
        Some(record) => Json::Object(names.iter().filter_map(|name| Some(((*name).to_owned(), record.get(*name)?.clone()))).collect()),
        None => Json::Null,
    };
    let module = |module: &Json| pick(module, &["id", "namespace", "mcp"]);
    let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).map_err(budget_error)?;
    let stored = |value: Json| ir_value(&value, 0, &budget).map_err(budget_error);
    let root = stored(json!({
        "enabledModules": snapshot.root["enabledModules"], "modules": modules.iter().map(module).collect::<Vec<_>>(),
        "personas": personas.iter().map(|persona| {
            let mut record = pick(persona, &["id"]);
            if persona["embeddedModule"].is_object() { record["embeddedModule"] = module(&persona["embeddedModule"]); }
            record
        }).collect::<Vec<_>>(),
    }))?;
    let character = stored(pick(&snapshot.history.character, &["modules"]))?;
    let conversation = stored(pick(&snapshot.history.conversation, &["modules", "bindedPersona"]))?;
    let integration = stored(db["moduleIntergration"].clone())?;
    let sources = ModuleSources::for_conversation(&root, &character, &conversation, &budget).map_err(budget_error)?;
    let modules = SelectedModules::capture(&sources, Some(&integration), &budget).map_err(selection_error)?;
    selection(&modules, registered(host), &budget).map_err(selection_error)
}

/// Whether the requests of `tool_use` offer a tool in the conversation of `snapshot`.
pub(super) fn offered(tool_use: ToolUse, snapshot: &PreparationSnapshot) -> bool {
    tool_use.enabled(&snapshot.root) && effective_settings(snapshot).and_then(|db| auxiliary(snapshot, &db, snapshot.host.as_ref()))
        .is_ok_and(|tools| !tools.entries.is_empty())
}

/// Whether a request beside the chat reply has the page serve the MCP owner's requests.
pub(super) fn auxiliary_needs_mcp_page(snapshot: &PreparationSnapshot, db: &serde_json::Value) -> bool {
    [ToolUse::Script, ToolUse::Memory, ToolUse::Emotion].into_iter().any(|tool_use| tool_use.enabled(&snapshot.root))
        && auxiliary(snapshot, db, snapshot.host.as_ref()).is_ok_and(|tools| tools.needs_mcp_page())
}

/// The selection the send's tool owner starts from. A send without tools keeps the clients of the selected servers.
pub(super) fn admit(snapshot: &PreparationSnapshot, modules: &SelectedModules, targets: &[SendTarget<'_>], stage: AdmissionStage, budget: &Budget)
    -> Result<ToolSelection, PreparationError> {
    let mut selection = selection(modules, registered(snapshot.host.as_ref()), budget).map_err(selection_error)?;
    if !ToolUse::Chat.enabled(&snapshot.root) { selection.entries.clear(); }
    if let AdmissionStage::Preview { body } = stage {
        // Only the request of a body preview shows tools, and only these transports write them. A later target is
        // reached when an earlier one answers with a blank or a failure.
        let shows_tools = |target: &SendTarget<'_>| match target.profile.transport(&snapshot.root) {
            Profile::OpenAiCompatible | Profile::Gemini => true,
            Profile::Anthropic => !target.is_bedrock_claude(),
            _ => false,
        };
        if !body || !targets.iter().any(shows_tools) { selection.entries.clear(); }
        return Ok(selection);
    }
    let page = snapshot.host.as_ref().is_some_and(|host| host.page_calls);
    // A Bedrock send lists the selected clients too, but answers no call.
    if !snapshot.is_bedrock_claude() {
        // The other transports list the tools and answer no call.
        let answers_calls = |target: &SendTarget<'_>| match target.profile.transport(&snapshot.root) {
            Profile::OpenAiCompatible | Profile::Gemini => !selection.entries.is_empty(),
            // Claude can request an unadvertised name even when no module selected a client.
            Profile::Anthropic => !target.streaming && !target.is_bedrock_claude(),
            _ => false,
        };
        if page && !selection.call_only.is_empty() && targets.iter().any(answers_calls) {
            selection.entries.push(Entry { key: RISU_ACCESS.to_owned(), kind: Kind::Internal(Internal::RisuAi) });
        }
    }
    Ok(selection)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_generation::{cbs::PluginCapture, prepare::PREPARATION_LIMITS};
    use risunest_records::modules::ModuleSources;
    use serde_json::json;
    use std::sync::{atomic::AtomicBool, Arc};

    fn budget() -> Budget { Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap() }

    // The modules of a root that enables every module it stores.
    fn selection(modules: serde_json::Value, budget: &Budget) -> SelectedModules {
        let ids: Vec<_> = modules.as_array().unwrap().iter().map(|module| module["id"].clone()).collect();
        let root = json!({"modules": modules, "enabledModules": ids});
        let root = risunest_ir::json::parse_json(&root.to_string(), budget).unwrap();
        let empty = Value::Object(risunest_ir::OwnedVec::new(budget).unwrap());
        let sources = ModuleSources::for_conversation(&root, &empty, &empty, budget).unwrap();
        SelectedModules::capture(&sources, None, budget).unwrap()
    }

    fn modules(urls: &[serde_json::Value]) -> serde_json::Value {
        urls.iter().enumerate().map(|(index, url)| json!({"id": format!("m{index}"), "mcp": {"url": url}})).collect()
    }

    // What `connectMCPs` does with every form of `mcp.url`.
    #[test]
    fn each_entry_form_checks_the_kind_typescript_starts_for_it() {
        // The report as the page sends it, so the field name is pinned on both sides.
        let report: PluginCapture = serde_json::from_value(json!({"settled": true, "editProcess": 0, "editOutput": 0,
            "replacerBeforeRequest": 0, "replacerAfterRequest": 0, "chatOutput": 0, "bodyIntercepters": 0,
            "mcpIds": ["plugin:registered"]})).unwrap();
        let registered = Some(report.mcp_ids.as_slice());
        let remote = |url: &str| Some(Kind::Remote { url: url.into() });
        let internal = |internal| Some(Kind::Internal(internal));
        let not_http = || Some(Kind::Unusable("Error: Invalid MCP URL"));
        let not_text = || Some(Kind::Unusable("TypeError: url.startsWith is not a function"));
        let not_json = || Some(Kind::Unusable("Error: Failed to initialize stdio MCP: Error: Invalid MCP JSON"));
        let no_url = || Some(Kind::Unusable("Error: Failed to initialize stdio MCP: Error: MCP JSON does not contain a valid URL"));
        for (url, kind) in [
            ("https://mcp.example.invalid/mcp", remote("https://mcp.example.invalid/mcp")),
            ("http://127.0.0.1:9/mcp", remote("http://127.0.0.1:9/mcp")),
            ("", None),
            ("ftp://mcp.example.invalid", not_http()),
            ("HTTPS://mcp.example.invalid", not_http()),
            (" https://mcp.example.invalid", not_http()),
            ("https:/mcp.example.invalid", not_http()),
            ("stdio:{\"url\":\"https://mcp.example.invalid\"}", remote("https://mcp.example.invalid")),
            // A truthy `url` wins over a command.
            ("stdio:{\"url\":\"http://mcp.example.invalid\",\"command\":\"node\",\"args\":[]}", remote("http://mcp.example.invalid")),
            ("stdio:{\"url\":\"ws://mcp.example.invalid\",\"command\":\"node\",\"args\":[]}", not_http()),
            ("stdio:{\"url\":5,\"command\":\"node\",\"args\":[]}", not_text()),
            ("stdio:{\"url\":{}}", not_text()),
            ("stdio:{\"url\":\"\",\"command\":\"node\",\"args\":[\"server.js\"]}", Some(Kind::StdioCommand)),
            ("stdio:{\"command\":\"node\",\"args\":[]}", Some(Kind::StdioCommand)),
            ("stdio:{\"command\":\"node\",\"args\":\"server.js\",\"env\":{\"A\":\"1\"}}", Some(Kind::StdioCommand)),
            ("stdio:{\"command\":\"node\"}", no_url()),
            ("stdio:{\"command\":\"node\",\"args\":\"\"}", no_url()),
            ("stdio:{}", no_url()),
            ("stdio:[]", no_url()),
            ("stdio:5", not_json()),
            ("stdio:null", not_json()),
            ("stdio:not json", not_json()),
            ("internal:fs", internal(Internal::Fs)),
            ("internal:risuai", internal(Internal::RisuAi)),
            ("internal:aiaccess", internal(Internal::AiAccess)),
            ("internal:googlesearch", internal(Internal::GoogleSearch)),
            ("internal:graphmem", internal(Internal::GraphMem)),
            ("internal:dice", internal(Internal::Dice)),
            ("internal:Dice", None),
            ("internal:", None),
            ("plugin:registered", Some(Kind::Plugin)),
            ("plugin:other", None),
        ] {
            let budget = budget();
            let found = entries(&selection(modules(&[json!(url)]), &budget), registered, &budget).unwrap();
            assert_eq!(found, kind.map(|kind| Entry { key: url.into(), kind }).into_iter().collect::<Vec<_>>(), "{url}");
        }
        // Falsy URLs are filtered out.
        for url in [json!(null), json!(0), json!(false)] {
            let budget = budget();
            assert_eq!(entries(&selection(modules(&[url]), &budget), registered, &budget).unwrap(), []);
        }
    }

    // The entries keep the selection order and each key once, without the skipped ones.
    #[test]
    fn entries_follow_the_selection_and_leave_out_what_typescript_skips() {
        let budget = budget();
        let urls = ["plugin:other", "internal:skipped", "internal:dice", "https://mcp.example.invalid", "internal:dice",
            "stdio:{\"url\":\"https://stdio.example.invalid\"}"];
        let selected = selection(modules(&urls.map(serde_json::Value::from)), &budget);
        let found = entries(&selected, Some(&[]), &budget).unwrap();
        assert_eq!(found, [
            Entry { key: "internal:dice".into(), kind: Kind::Internal(Internal::Dice) },
            Entry { key: "https://mcp.example.invalid".into(), kind: Kind::Remote { url: "https://mcp.example.invalid".into() } },
            Entry { key: urls[5].into(), kind: Kind::Remote { url: "https://stdio.example.invalid".into() } },
        ]);
        // `v.mcp?.url` of an `mcp` that is no object is undefined.
        let text_mcp = selection(json!([{"id": "s", "mcp": "internal:dice"}]), &budget);
        assert!(entries(&text_mcp, Some(&[]), &budget).unwrap().is_empty());
    }
}
