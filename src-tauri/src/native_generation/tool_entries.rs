//! The tool entries of a send: the selected modules' `mcp.url` values that `connectMCPs`
//! (`src/ts/process/mcp/mcp.ts`) tries to use, classified from the stored records before any effect. An entry kind
//! without a native executor refuses the send under its own name, so TypeScript lists and runs it.

use super::inputs::{unsupported, PreparationError, PreparationSnapshot};
use super::profile::{Profile, SendTarget};
use risunest_ir::json::parse_json_text;
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, Text, Value};
use risunest_records::modules::SelectedModules;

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
        // `getModuleMcps`: a truthy `v.mcp?.url`. The module admission refuses a truthy URL that is not text.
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

/// Refuses a send whose selection holds an entry of a kind without a native executor, under the kind's name; returns
/// the selection the send's tool owner starts from.
pub(super) fn admit(snapshot: &PreparationSnapshot, modules: &SelectedModules, targets: &[SendTarget<'_>], preview: bool, budget: &Budget)
    -> Result<ToolSelection, PreparationError> {
    let registered = snapshot.host.as_ref().and_then(|host| host.plugins.as_ref()).map(|report| report.mcp_ids.as_slice());
    let mut selection = selection(modules, registered, budget).map_err(|error| match error {
        StageError::Limit(name) => PreparationError::Invalid(format!("limit:{name}")),
        StageError::Cancelled => PreparationError::Invalid("cancelled".into()),
        _ => PreparationError::Invalid("tool-entries".into()),
    })?;
    // Bedrock sends still list selected clients before dispatch. Its previews need no tool data.
    let bedrock_only = snapshot.is_bedrock_claude();
    let page = snapshot.host.as_ref().is_some_and(|host| host.page_calls);
    if preview && bedrock_only {
        selection.entries.clear();
    } else {
        admit_entries(&selection.entries, page, registered.is_some(),
            super::memory::graphmem_supported(&snapshot.root, page))?;
    }
    if !bedrock_only {
        // Bedrock skips the offer. Every target that can receive the selected tools must support their loop.
        let can_offer = |target: &SendTarget<'_>| match target.profile.transport(&snapshot.root) {
            Profile::OpenAiCompatible | Profile::Gemini => true,
            Profile::Anthropic => !target.streaming,
            _ => false,
        };
        // An entry that offers no tool needs no loop.
        if selection.entries.iter().any(|entry| !matches!(entry.kind, Kind::Unusable(_))) && (preview || !targets.iter().filter(|target| !target.blocked_plugin).all(can_offer)) {
            return Err(unsupported("tools.loop"));
        }
        // Claude can request an unadvertised name even when no module selected a client.
        if !preview && page && !selection.call_only.is_empty() && (!selection.entries.is_empty()
            || targets.iter().any(|target| !target.streaming && !target.is_bedrock_claude()
                && target.profile.transport(&snapshot.root) == Profile::Anthropic)) {
            selection.entries.push(Entry { key: RISU_ACCESS.to_owned(), kind: Kind::Internal(Internal::RisuAi) });
        }
    }
    Ok(selection)
}

fn admit_entries(entries: &[Entry], page: bool, reported: bool, graphmem_supported: bool) -> Result<(), PreparationError> {
    for entry in entries {
        let refusal = match entry.kind {
            Kind::Remote { .. } | Kind::StdioCommand | Kind::Unusable(_) | Kind::Internal(Internal::Dice) => None,
            Kind::Plugin if page && reported => None,
            Kind::Internal(Internal::Fs | Internal::RisuAi | Internal::AiAccess) if page => None,
            Kind::Plugin => Some(unsupported("tools.plugin")),
            Kind::Internal(Internal::Fs) => Some(unsupported("tools.fs")),
            Kind::Internal(Internal::RisuAi) => Some(unsupported("tools.risuai")),
            Kind::Internal(Internal::AiAccess) => Some(unsupported("tools.aiaccess")),
            Kind::Internal(Internal::GoogleSearch) => None,
            Kind::Internal(Internal::GraphMem) if graphmem_supported => None,
            Kind::Internal(Internal::GraphMem) => Some(unsupported("tools.graphmem")),
        };
        if let Some(refusal) = refusal { return Err(refusal); }
    }
    Ok(())
}

/// Only Responses requests use the `search` setting from `modelTools`.
pub(super) fn admit_model_tools(db: &serde_json::Value) -> Result<(), PreparationError> {
    // `db.modelTools.includes('search')` after `newPres.modelTools ?? []`: text matches a substring, and a value without
    // `includes` throws.
    let search = match &db["modelTools"] {
        serde_json::Value::Null => false,
        serde_json::Value::Array(tools) => tools.iter().any(|tool| tool == "search"),
        serde_json::Value::String(tools) => tools.contains("search"),
        _ => true,
    };
    if search { return Err(unsupported("tools")); }
    Ok(())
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

    fn refusal(urls: &[serde_json::Value], registered: Option<&[String]>) -> Option<String> {
        let budget = budget();
        let entries = entries(&selection(modules(urls), &budget), registered, &budget).unwrap();
        admit_entries(&entries, true, registered.is_some(), true).err().map(|error| match error {
            PreparationError::Unsupported(name) => name,
            error => panic!("{error:?}"),
        })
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
            assert_eq!(refusal(&[json!(url)], registered), None, "{url}");
        }
        // Without a report a `plugin:` entry may be registered.
        assert_eq!(refusal(&[json!("plugin:other")], None).as_deref(), Some("tools.plugin"));
        // Falsy URLs are filtered out.
        for url in [json!(null), json!(0), json!(false)] {
            assert_eq!(refusal(&[url.clone()], registered), None, "{url}");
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
        assert_eq!(admit_entries(&found, true, true, true), Ok(()));
        // `v.mcp?.url` of an `mcp` that is no object is undefined.
        let text_mcp = selection(json!([{"id": "s", "mcp": "internal:dice"}]), &budget);
        assert!(entries(&text_mcp, Some(&[]), &budget).unwrap().is_empty());
    }
}
