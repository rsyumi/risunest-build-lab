//! The messages before a send's context that its own lorebook, triggers, scripts and texts read.

use super::*;

/// CBS functions that return messages by index or as a list, without the separators a name can hold.
const CBS_ROWS: [&str; 7] = ["history", "messages", "userhistory", "usermessages", "charhistory", "charmessages", "previouschatlog"];
/// Trigger effects that read or edit messages by index.
const TRIGGER_ROWS: [&str; 5] = ["cutchat", "modifychat", "v2CutChat", "v2ModifyChat", "v2GetMessageAtIndex"];

pub(crate) struct OlderRows {
    /// The index of the oldest message a record can name, or the message count when none names one.
    pub start: usize,
    /// Whether a Lua script reads or edits messages.
    pub lua: bool,
}

/// `snapshot` holds the newest messages. A name counts wherever a record holds it, also in a module or a text the send
/// leaves out.
pub(crate) fn older_rows(snapshot: &PreparationSnapshot, total: usize) -> Result<OlderRows, PreparationError> {
    let (budget, evaluation) = evaluation(snapshot)?;
    let lore = lore::capture(&evaluation.input, &evaluation.modules, &budget).and_then(|lore| lore.start(total, &budget))
        .map_err(|error| preparation_error(error, &TokenizerFailure::default()))?;
    let lua = lua_admission::reads_rows(&snapshot.history.character, evaluation.lua(), evaluation.module_manual_targets.as_slice());
    let macros = snapshot.history.messages.iter().any(|row| row["data"].as_str().is_some_and(cbs_rows));
    let records = [&snapshot.root, &snapshot.preset, &snapshot.history.character, &snapshot.history.conversation];
    let start = if lua || macros { 0 } else { records.into_iter().fold(lore, |start, record| start.min(named(record, total))) };
    Ok(OlderRows { start, lua })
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

/// Whether `text` names a CBS function that returns messages by index or as a list.
pub(crate) fn cbs_rows(text: &str) -> bool {
    text.match_indices("{{").any(|(at, _)| {
        let name: String = text[at..].trim_start_matches('{').chars().take_while(|c| !matches!(c, ':' | '{' | '}'))
            .filter(|c| !c.is_whitespace() && !matches!(c, '_' | '-')).map(|c| c.to_ascii_lowercase()).take(16).collect();
        CBS_ROWS.contains(&name.as_str())
    })
}
