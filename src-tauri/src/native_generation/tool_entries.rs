//! The tool entries of a send: the selected modules' `mcp.url` values for which `initializeMCPs`
//! (`src/ts/process/mcp/mcp.ts`) starts a client, classified from the stored records before any effect. An entry kind
//! without a native executor refuses the send under its own name, so TypeScript lists and runs it.

use super::inputs::{unsupported, PreparationError, PreparationSnapshot};
use risunest_ir::json::parse_json_text;
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, Text, Value};
use risunest_providers::catalog;
use risunest_records::modules::SelectedModules;

/// The `internal:` clients `initializeMCPs` creates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Internal { Fs, RisuAi, AiAccess, GoogleSearch, GraphMem, Dice }

/// What `initializeMCPs` makes of one selected entry it does not skip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Kind {
    /// `MCPClient` over HTTP at `url`: the entry itself, or the `url` of `stdio:` JSON, starting with `https://` or `http://`.
    Remote { url: String },
    /// `stdio:` JSON with a truthy `command` and `args`: a spawned process on desktop, `mcpDesktopOnly` elsewhere.
    StdioCommand,
    /// Other `stdio:` text, which fails the send with `Failed to initialize stdio MCP`.
    StdioInvalid,
    /// A `plugin:` id the page registered.
    Plugin,
    Internal(Internal),
    /// An `internal:` name with no client: `checkHandshake` of `undefined` throws and fails the send.
    UnknownInternal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    /// The stored `mcp.url`, the key `MCPs` holds the client under.
    pub(super) key: String,
    pub(super) kind: Kind,
}

/// The call-only entries `initializeMCPs` adds to every selection that lacks them.
const CALL_ONLY: [&str; 1] = ["internal:risuai"];

/// What `initializeMCPs` works from: every selected `mcp.url` with the call-only entries it adds, which the MCP owner
/// orders, and the entries it keeps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ToolSelection {
    pub(super) selected: Vec<String>,
    pub(super) call_only: Vec<String>,
    pub(super) entries: Vec<Entry>,
}

/// `getModuleMcps()` with the call-only entries `initializeMCPs` adds, and the entries it keeps.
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
    for entry in CALL_ONLY {
        if !selected.iter().any(|key| key == entry) {
            selected.push(entry.to_owned());
            call_only.push(entry.to_owned());
        }
    }
    Ok(ToolSelection { selected, call_only, entries: entries(modules, registered, budget)? })
}

/// The entries `initializeMCPs` keeps from the selection, in selection order and each key once, as `MCPs` holds them.
/// `registered` is the plugin MCP ids of the participation report; without a report every `plugin:` entry counts as
/// registered. The call-only `internal:risuai` that `initializeMCPs` adds when no module selects it is not listed.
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

// `None` for an entry `initializeMCPs` skips with no effect.
fn classify(url: &Text, key: &str, registered: Option<&[String]>, budget: &Budget) -> Result<Option<Kind>, StageError> {
    if starts_with(url, "internal:") {
        let internal = match key {
            "internal:fs" => Internal::Fs,
            "internal:risuai" => Internal::RisuAi,
            "internal:aiaccess" => Internal::AiAccess,
            "internal:googlesearch" => Internal::GoogleSearch,
            "internal:graphmem" => Internal::GraphMem,
            "internal:dice" => Internal::Dice,
            _ => return Ok(Some(Kind::UnknownInternal)),
        };
        return Ok(Some(Kind::Internal(internal)));
    }
    if starts_with(url, "plugin:") {
        // An id the page has not registered is skipped.
        let known = registered.is_none_or(|ids| ids.iter().any(|id| id == key));
        return Ok(known.then_some(Kind::Plugin));
    }
    let client = if starts_with(url, "stdio:") {
        // Every error inside this `try` is thrown again and fails the send. JSON past the parser's limits stays there too.
        let json = url.slice("stdio:".len(), url.len_units(), budget)?;
        let data = match parse_json_text(&json, budget) {
            Ok(Value::Null) | Err(risunest_ir::Error::Syntax { .. } | risunest_ir::Error::Limit(_)) => return Ok(Some(Kind::StdioInvalid)),
            Ok(data) => data,
            Err(error) => return Err(error.into()),
        };
        let truthy = |name: &[u8]| data.get(name, budget).map(|value| value.is_some_and(Value::truthy));
        let command = truthy(b"command")? && truthy(b"args")?;
        match data.get(b"url", budget)? {
            Some(Value::Text(url)) if url.len_units() != 0 => url.copy(budget)?,
            // `mcpUrl.startsWith` throws inside the client's `try`, which logs the error and skips the entry.
            Some(url) if url.truthy() => return Ok(None),
            _ if command => return Ok(Some(Kind::StdioCommand)),
            _ => return Ok(Some(Kind::StdioInvalid)),
        }
    } else {
        url.copy(budget)?
    };
    // Any other URL is logged as `Invalid MCP URL` and skipped.
    Ok((starts_with(&client, "https://") || starts_with(&client, "http://"))
        .then(|| Kind::Remote { url: String::from_utf16_lossy(&client.units().collect::<Vec<_>>()) }))
}

/// Refuses a send whose selection holds an entry of a kind without a native executor, under the kind's name; returns
/// the selection the send's tool owner starts from.
pub(super) fn admit(snapshot: &PreparationSnapshot, modules: &SelectedModules, budget: &Budget) -> Result<ToolSelection, PreparationError> {
    let registered = snapshot.host.as_ref().and_then(|host| host.plugins.as_ref()).map(|report| report.mcp_ids.as_slice());
    let selection = selection(modules, registered, budget).map_err(|error| match error {
        StageError::Limit(name) => PreparationError::Invalid(format!("limit:{name}")),
        StageError::Cancelled => PreparationError::Invalid("cancelled".into()),
        _ => PreparationError::Invalid("tool-entries".into()),
    })?;
    admit_entries(&selection.entries, cfg!(mobile))?;
    Ok(selection)
}

fn admit_entries(entries: &[Entry], mobile: bool) -> Result<(), PreparationError> {
    for entry in entries {
        let refusal = match entry.kind {
            Kind::Remote { .. } => Some(unsupported("tools.remote")),
            // `mcpDesktopOnly` fails the TypeScript send on Android and iOS, which keeps this refusal there.
            Kind::StdioCommand if mobile => Some(unsupported("tools.stdio")),
            Kind::StdioCommand => Some(unsupported("tools.stdio")),
            Kind::StdioInvalid => Some(unsupported("tools.stdio")),
            Kind::Plugin => Some(unsupported("tools.plugin")),
            Kind::Internal(Internal::Fs) => Some(unsupported("tools.fs")),
            Kind::Internal(Internal::RisuAi) => Some(unsupported("tools.risuai")),
            Kind::Internal(Internal::AiAccess) => Some(unsupported("tools.aiaccess")),
            Kind::Internal(Internal::GoogleSearch) => Some(unsupported("tools.googlesearch")),
            Kind::Internal(Internal::GraphMem) => Some(unsupported("tools.graphmem")),
            Kind::Internal(Internal::Dice) => Some(unsupported("tools.dice")),
            Kind::UnknownInternal => Some(unsupported("tools.internal")),
        };
        if let Some(refusal) = refusal { return Err(refusal); }
    }
    Ok(())
}

/// `modelTools` reaches a request only through `buildResponsesBody` (`responses.ts`), which adds the `search` tool. The
/// native Responses route is the stock direct one, whose model the catalog describes with `OpenAIResponseAPI`.
pub(super) fn admit_model_tools(db: &serde_json::Value) -> Result<(), PreparationError> {
    if !db["aiModel"].as_str().is_some_and(catalog::is_direct_openai_responses) { return Ok(()); }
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

    fn refusal(urls: &[serde_json::Value], registered: Option<&[String]>, mobile: bool) -> Option<String> {
        let budget = budget();
        let entries = entries(&selection(modules(urls), &budget), registered, &budget).unwrap();
        admit_entries(&entries, mobile).err().map(|error| match error {
            PreparationError::Unsupported(name) => name,
            error => panic!("{error:?}"),
        })
    }

    // Every form of `mcp.url`, with the name the send refuses under for what `initializeMCPs` does with it, on desktop
    // and on Android or iOS.
    #[test]
    fn each_entry_form_refuses_under_the_kind_typescript_starts_for_it() {
        // The report as the page sends it, so the field name is pinned on both sides.
        let report: PluginCapture = serde_json::from_value(json!({"settled": true, "editProcess": 0, "editOutput": 0,
            "editDisplay": 0, "replacerBeforeRequest": 0, "replacerAfterRequest": 0, "chatOutput": 0, "bodyIntercepters": 0,
            "mcpIds": ["plugin:registered"]})).unwrap();
        let registered = Some(report.mcp_ids.as_slice());
        let cases: &[(&str, Option<&str>, Option<&str>)] = &[
            ("https://mcp.example.invalid/mcp", Some("tools.remote"), Some("tools.remote")),
            ("http://127.0.0.1:9/mcp", Some("tools.remote"), Some("tools.remote")),
            // An empty URL is filtered out; any other prefix fails `Invalid MCP URL`, which is logged and skipped.
            ("", None, None),
            ("ftp://mcp.example.invalid", None, None),
            ("HTTPS://mcp.example.invalid", None, None),
            (" https://mcp.example.invalid", None, None),
            ("https:/mcp.example.invalid", None, None),
            ("stdio:{\"url\":\"https://mcp.example.invalid\"}", Some("tools.remote"), Some("tools.remote")),
            // A truthy `url` wins over a command; one that is no HTTP URL is skipped.
            ("stdio:{\"url\":\"http://mcp.example.invalid\",\"command\":\"node\",\"args\":[]}", Some("tools.remote"), Some("tools.remote")),
            ("stdio:{\"url\":\"ws://mcp.example.invalid\",\"command\":\"node\",\"args\":[]}", None, None),
            ("stdio:{\"url\":5,\"command\":\"node\",\"args\":[]}", None, None),
            ("stdio:{\"url\":{}}", None, None),
            ("stdio:{\"url\":\"\",\"command\":\"node\",\"args\":[\"server.js\"]}", Some("tools.stdio"), Some("tools.stdio")),
            ("stdio:{\"command\":\"node\",\"args\":[]}", Some("tools.stdio"), Some("tools.stdio")),
            ("stdio:{\"command\":\"node\",\"args\":\"server.js\",\"env\":{\"A\":\"1\"}}", Some("tools.stdio"), Some("tools.stdio")),
            // `MCP JSON does not contain a valid URL`, a parse error and `null.url` fail the send.
            ("stdio:{\"command\":\"node\"}", Some("tools.stdio"), Some("tools.stdio")),
            ("stdio:{\"command\":\"node\",\"args\":\"\"}", Some("tools.stdio"), Some("tools.stdio")),
            ("stdio:{}", Some("tools.stdio"), Some("tools.stdio")),
            ("stdio:[]", Some("tools.stdio"), Some("tools.stdio")),
            ("stdio:5", Some("tools.stdio"), Some("tools.stdio")),
            ("stdio:null", Some("tools.stdio"), Some("tools.stdio")),
            ("stdio:not json", Some("tools.stdio"), Some("tools.stdio")),
            ("internal:fs", Some("tools.fs"), Some("tools.fs")),
            ("internal:risuai", Some("tools.risuai"), Some("tools.risuai")),
            ("internal:aiaccess", Some("tools.aiaccess"), Some("tools.aiaccess")),
            ("internal:googlesearch", Some("tools.googlesearch"), Some("tools.googlesearch")),
            ("internal:graphmem", Some("tools.graphmem"), Some("tools.graphmem")),
            ("internal:dice", Some("tools.dice"), Some("tools.dice")),
            ("internal:Dice", Some("tools.internal"), Some("tools.internal")),
            ("internal:", Some("tools.internal"), Some("tools.internal")),
            ("plugin:registered", Some("tools.plugin"), Some("tools.plugin")),
            ("plugin:other", None, None),
        ];
        for (url, desktop, mobile) in cases {
            for (platform, expected) in [(false, desktop), (true, mobile)] {
                assert_eq!(refusal(&[json!(url)], registered, platform).as_deref(), *expected, "{url} mobile={platform}");
            }
        }
        // Without a report a `plugin:` entry may be registered.
        assert_eq!(refusal(&[json!("plugin:other")], None, false).as_deref(), Some("tools.plugin"));
        // Falsy URLs are filtered out.
        for url in [json!(null), json!(0), json!(false)] {
            assert_eq!(refusal(&[url.clone()], registered, false), None, "{url}");
        }
    }

    // The entries keep the selection order and each key once, without the skipped ones; the first refuses.
    #[test]
    fn entries_follow_the_selection_and_leave_out_what_typescript_skips() {
        let budget = budget();
        let urls = ["plugin:other", "ftp://skipped", "internal:dice", "https://mcp.example.invalid", "internal:dice",
            "stdio:{\"url\":\"https://stdio.example.invalid\"}"];
        let selected = selection(modules(&urls.map(serde_json::Value::from)), &budget);
        let found = entries(&selected, Some(&[]), &budget).unwrap();
        assert_eq!(found, [
            Entry { key: "internal:dice".into(), kind: Kind::Internal(Internal::Dice) },
            Entry { key: "https://mcp.example.invalid".into(), kind: Kind::Remote { url: "https://mcp.example.invalid".into() } },
            Entry { key: urls[5].into(), kind: Kind::Remote { url: "https://stdio.example.invalid".into() } },
        ]);
        assert_eq!(admit_entries(&found, false), Err(unsupported("tools.dice")));
        assert_eq!(refusal(&[json!("plugin:other"), json!("ftp://skipped"), json!("")], Some(&[]), false), None);
        // `v.mcp?.url` of an `mcp` that is no object is undefined.
        let text_mcp = selection(json!([{"id": "s", "mcp": "internal:dice"}]), &budget);
        assert!(entries(&text_mcp, Some(&[]), &budget).unwrap().is_empty());
    }
}
