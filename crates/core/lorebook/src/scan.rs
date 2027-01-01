//! Scan text, scan depth and recursion.
//!
//! An entry scans the latest `scanDepth` messages (`getSliceStart`, `src/ts/process/lorebook.svelte.ts:162`) and,
//! unless `@@no_recursive_search` is set, the content of every recursively activated entry so far. Matching reads
//! each message's `data`; the `\x01{{name}}:data\x01` prompt built with `DBState.db.username` or the speaker's name
//! (`:198-211`) only reaches the match log.

use crate::matching::{normalize, Normalized};
use risunest_ir::budget::Budget;
use risunest_ir::stage::StageError;
use risunest_ir::text::Text;

/// One conversation message as the lorebook scans it.
#[derive(Debug)]
pub struct LoreMessage {
    /// `role === 'user'`.
    pub user: bool,
    /// The message data normalized as stored text.
    pub data: Text,
    /// The speaker in a non-user message's prompt: `name ?? <saying character>.name ?? character name`. Only a match
    /// log reads it.
    pub name: Text,
}

/// `getSliceStart(length, searchDepth)`: the index `slice(length - searchDepth)` starts at.
pub fn slice_start(length: usize, depth: f64) -> usize {
    let length_f = length as f64;
    let requested = length_f - depth;
    if requested.is_nan() { return 0; }
    let integer = if requested < 0.0 { requested.ceil() } else { requested.floor() };
    if integer < 0.0 { return (length_f + integer).max(0.0) as usize; }
    integer.min(length_f) as usize
}

impl LoreMessage {
    /// The source and the prompt that the match log shows, numbered from the start of the scan.
    pub(crate) fn log(&self, index: usize, username: &Text, normalized: bool, budget: &Budget) -> Result<(Text, Text), StageError> {
        let (source, speaker) = if self.user { ("user", username) } else { ("char", &self.name) };
        let source = Text::from_str(&format!("message {index} by {source}"), budget)?;
        let mut prompt = Text::from_str("\u{1}{{", budget)?;
        prompt.append(speaker)?;
        prompt.append(&Text::from_str("}}:", budget)?)?;
        prompt.append(&self.data)?;
        prompt.append(&Text::from_str("\u{1}", budget)?)?;
        if normalized { prompt = Text::from_units(&normalize(&prompt.units().collect::<Vec<_>>(), budget)?, budget)?; }
        Ok((source, prompt))
    }
}

/// A message prepared once for every key, entry, depth and pass that scans it.
pub(crate) struct BaseRow {
    /// `None` when the message is one of the loaded ones, or when neither a regex key nor a match log reads it.
    pub message: Option<LoreMessage>,
    pub normalized: Normalized,
}

#[cfg(test)]
mod tests {
    use super::slice_start;

    #[test]
    fn the_slice_start_follows_array_slice_of_length_minus_depth() {
        assert_eq!(slice_start(10, 3.0), 7);
        assert_eq!(slice_start(10, 30.0), 0);
        assert_eq!(slice_start(10, 0.0), 10);
        assert_eq!(slice_start(10, -2.0), 10);
        assert_eq!(slice_start(10, 2.5), 7);
        assert_eq!(slice_start(10, 10.5), 0);
        assert_eq!(slice_start(10, f64::NAN), 0);
        assert_eq!(slice_start(10, f64::INFINITY), 0);
        assert_eq!(slice_start(10, f64::NEG_INFINITY), 10);
    }
}
