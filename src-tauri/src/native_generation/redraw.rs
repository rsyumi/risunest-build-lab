//! What the scripts of a run ask the page to draw again.
use risunest_ir as ir;
use risunest_triggers::runner::RefreshSink;
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;

/// Takes the message index `reloadChat` or `v2UpdateChatAt` names, or none for every message.
pub(crate) type RedrawSink = Arc<dyn Fn(Option<Value>) + Send + Sync>;

/// A run that names more messages than this draws every one.
const MAX_ROWS: usize = 64;
/// No index of a message is longer.
const MAX_INDEX_BYTES: usize = 32;

/// The requests of a run, for a page that applies those it has not seen.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Redraws {
    /// Every request, repeated ones too.
    pub(crate) count: u32,
    /// The latest request comes last, and each message is named once.
    pub(crate) rows: Vec<Option<Value>>,
}

impl Redraws {
    pub(crate) fn push(&mut self, row: Option<Value>) {
        if matches!(&row, Some(Value::String(index)) if index.len() > MAX_INDEX_BYTES) { return; }
        self.count = self.count.saturating_add(1);
        self.rows.retain(|kept| *kept != row);
        let row = if self.rows.len() < MAX_ROWS { row } else { self.rows.clear(); None };
        self.rows.push(row);
    }

    pub(crate) fn is_empty(&self) -> bool { self.rows.is_empty() }
}

/// The request of a trigger effect. A value that cannot name a message asks for nothing.
pub(crate) fn trigger_row(row: Option<&ir::Value>) -> Option<Option<Value>> {
    let Some(index) = row else { return Some(None) };
    super::preparation_effects::stored(index).filter(|index| !index.is_null()).map(Some)
}

/// Passes the requests of trigger effects on to `sink`.
pub(super) fn from_triggers(sink: RedrawSink) -> RefreshSink {
    Arc::new(move |row| if let Some(row) = trigger_row(row) { sink(row); })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // What a page that has seen `seen` requests draws.
    fn unseen(redraws: &Redraws, seen: u32) -> &[Option<Value>] {
        &redraws.rows[redraws.rows.len().saturating_sub((redraws.count - seen) as usize)..]
    }

    #[test]
    fn a_page_that_saw_earlier_requests_draws_every_later_one() {
        let mut redraws = Redraws::default();
        for row in [Some(json!(1)), None, Some(json!("2"))] { redraws.push(row); }
        let seen = redraws.count;
        redraws.push(Some(json!(1)));
        assert_eq!(unseen(&redraws, seen), [Some(json!(1))]);
        assert_eq!(unseen(&redraws, 0), [None, Some(json!("2")), Some(json!(1))]);
        redraws.push(Some(json!("9".repeat(33))));
        assert_eq!(redraws.count, seen + 1);
        for index in 0..100 { redraws.push(Some(json!(index))); }
        assert!(redraws.rows.len() <= MAX_ROWS && unseen(&redraws, seen + 1).contains(&None));
    }
}
