//! Which texts read or evaluate messages by CBS.

use super::*;

pub(crate) fn has_message_cbs(text: &str) -> bool {
    text.contains("{{") || text.contains("{#") || text.match_indices('<').any(|(at, _)| {
        let tag = &text.as_bytes()[at..];
        tag.get(..5).is_some_and(|name| name.eq_ignore_ascii_case(b"<bot>"))
            || tag.get(..6).is_some_and(|name| name.eq_ignore_ascii_case(b"<char>") || name.eq_ignore_ascii_case(b"<user>"))
    })
}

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
