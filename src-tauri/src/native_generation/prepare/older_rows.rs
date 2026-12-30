//! The messages before a send's context that its own lorebook, triggers, scripts and texts read.

use super::*;

/// CBS functions that return messages by index or as a list, without the separators a name can hold.
const CBS_ROWS: &[&str] = &["history", "messages", "userhistory", "usermessages", "charhistory", "charmessages", "previouschatlog",
    "previouscharchat", "previoususerchat", "lastcharmessage", "lastusermessage", "messageunixtimearray", "messageidleduration"];
/// Trigger effects that read or edit messages by index.
const TRIGGER_ROWS: &[&str] = &["cutchat", "modifychat", "v2CutChat", "v2ModifyChat", "v2GetMessageAtIndex",
    "v2GetLastUserMessage", "v2GetLastCharMessage", "command", "v2Command"];

pub(crate) struct OlderRows {
    /// The index of the oldest message a record can name, or the message count when none names one.
    pub start: usize,
    /// Whether a script would lose access to rows when the complete read does not fit.
    pub lua: bool,
    pub defer_lua: bool,
}

/// `snapshot` holds the newest messages. A name counts wherever a record holds it, also in a module or a text the send
/// leaves out.
pub(crate) fn older_rows(snapshot: &PreparationSnapshot, total: usize, prompt: bool) -> Result<OlderRows, PreparationError> {
    let (budget, evaluation) = evaluation(snapshot)?;
    let lore = lore::capture(&evaluation.input, &evaluation.modules, &budget).and_then(|lore| lore.start(total, &budget))
        .map_err(|error| preparation_error(error, &TokenizerFailure::default()))?;
    // Per-message processing can produce writes, even on rows later cut from the prompt.
    // The input stage never runs editprocess.
    let has_process = || {
        if snapshot.host.as_ref().is_some_and(|host| host.has_edit_process()) { return true; }
        let Ok(db) = effective_settings(snapshot) else { return true };
        let Ok(base) = scripts::edit_process_scripts(snapshot, &db) else { return true };
        !base.is_empty() || !scripts::with_modules(snapshot, &[], &evaluation.modules, "editprocess", &budget)
            .is_ok_and(|rules| rules.is_empty())
    };
    use lua_admission::HistoryAccess;
    let access = lua_admission::history_access(&snapshot.history.character, evaluation.lua(), evaluation.module_manual_targets.as_slice(), false);
    let macros = snapshot.history.messages.iter().any(|row| row["data"].as_str().is_some_and(|text|
        cbs_rows(text) || access == HistoryAccess::Read && prompt && has_message_cbs(text)));
    let records = [&snapshot.root, &snapshot.preset, &snapshot.history.character, &snapshot.history.conversation];
    let start = if access == HistoryAccess::Complete || macros || access == HistoryAccess::Read && prompt && has_process() { 0 } else {
        records.into_iter().fold(lore, |start, record| start.min(named(record, total)))
    };
    Ok(OlderRows { start, lua: matches!(access, HistoryAccess::Complete | HistoryAccess::Read), defer_lua: access == HistoryAccess::Read })
}

/// A press skips the prompt's record scan. Only Lua readers can follow a changing prefix across a dialog.
pub(in crate::native_generation) fn can_defer_interaction_history(snapshot: &PreparationSnapshot, action: &super::super::interaction::Action) -> bool {
    use super::super::interaction::Action;
    use lua_admission::HistoryAccess;
    use risunest_records::root::is_text;

    let Ok((budget, mut evaluation)) = evaluation(snapshot) else { return false };
    if let Action::Trigger { name, .. } = action {
        let Ok(entry) = Text::from_str(name, &budget) else { return false };
        if evaluation.module_manual_targets.push(entry).is_err() { return false; }
    }
    let access = lua_admission::history_access(&snapshot.history.character, evaluation.lua(), evaluation.module_manual_targets.as_slice(), true);
    if !matches!(access, HistoryAccess::None | HistoryAccess::Read) { return false; }
    let Ok(input) = super::super::trigger_input(&evaluation.input, &evaluation.modules, &budget) else { return false };
    let handlers = matches!(action, Action::Button { .. } | Action::Form { .. });
    let mut found = false;
    for trigger in input.lists.iter().flat_map(|list| list.triggers.stored_list()) {
        // Buttons and forms call only the leading Lua effect and ignore the trigger's conditions.
        if !handlers && !trigger.get(b"conditions", &budget).is_ok_and(|list| list.is_none_or(|value| value.stored_list().is_empty())) {
            return false;
        }
        let Ok(Some(effects)) = trigger.get(b"effect", &budget) else { return false };
        for effect in effects.stored_list() {
            let lua = effect.get(b"type", &budget).is_ok_and(|kind| is_text(kind, "triggerlua"));
            if handlers { if lua { return true; } break; }
            if !lua { return false; }
            found = true;
        }
    }
    found
}

fn named(value: &Value, total: usize) -> usize {
    match value {
        Value::String(text) if cbs_rows(text) => 0,
        Value::Array(values) => oldest(values.iter(), total),
        Value::Object(fields) => {
            let own = match fields.get("type").and_then(Value::as_str) {
                Some(kind) if TRIGGER_ROWS.contains(&kind) => 0,
                Some("exists") => searched(&value["depth"], total),
                Some("v2QuickSearchChat") if value["depthType"] == "value" => searched(&value["depth"], total),
                Some("v2QuickSearchChat") => 0,
                _ => total,
            };
            own.min(oldest(fields.values(), total))
        }
        _ => total,
    }
}

fn oldest<'a>(values: impl Iterator<Item = &'a Value>, total: usize) -> usize {
    values.map(|value| named(value, total)).min().unwrap_or(total)
}

// Where `slice(0 - depth)` starts. Zero, a negative depth and one that only a run can tell read as the whole
// conversation.
fn searched(depth: &Value, total: usize) -> usize {
    match depth.as_f64().or_else(|| depth.as_str()?.trim().parse().ok()) {
        Some(depth) if depth >= 1.0 => total.saturating_sub(depth as usize),
        _ => 0,
    }
}

pub(crate) fn has_message_cbs(text: &str) -> bool {
    text.contains("{{") || text.contains("{#") || text.match_indices('<').any(|(at, _)| {
        let tag = &text.as_bytes()[at..];
        tag.get(..5).is_some_and(|name| name.eq_ignore_ascii_case(b"<bot>"))
            || tag.get(..6).is_some_and(|name| name.eq_ignore_ascii_case(b"<char>") || name.eq_ignore_ascii_case(b"<user>"))
    })
}

/// Whether `text` names a CBS function that returns messages by index or as a list.
pub(crate) fn cbs_rows(text: &str) -> bool { cbs_names(text).any(|(name, _)| CBS_ROWS.contains(&name.as_str())) }

/// Whether `text` names a CBS function that lists the messages with every stored field.
pub(crate) fn cbs_stored_rows(text: &str) -> bool {
    cbs_names(text).any(|(name, argument)| match name.as_str() {
        "history" | "messages" => !argument,
        "userhistory" | "usermessages" | "charhistory" | "charmessages" => true,
        _ => false,
    })
}

/// Whether a text of `records` does.
pub(crate) fn names_stored_rows<'a>(records: impl IntoIterator<Item = &'a Value>) -> bool {
    records.into_iter().any(|value| match value {
        Value::String(text) => cbs_stored_rows(text),
        Value::Array(values) => names_stored_rows(values),
        Value::Object(fields) => names_stored_rows(fields.values()),
        _ => false,
    })
}

// Each name after `{{`, and whether an argument follows it.
fn cbs_names(text: &str) -> impl Iterator<Item = (String, bool)> + '_ {
    text.match_indices("{{").map(|(at, _)| {
        let call = text[at..].trim_start_matches('{');
        let end = call.find([':', '{', '}']).unwrap_or(call.len());
        let name = call[..end].chars().filter(|c| !c.is_whitespace() && !matches!(c, '_' | '-')).map(|c| c.to_ascii_lowercase()).take(21).collect();
        (name, call[end..].starts_with(':'))
    })
}
