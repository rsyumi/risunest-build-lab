//! Scan text, scan depth and recursion.
//!
//! An entry scans the latest `scanDepth` messages (`getSliceStart`, `src/ts/process/lorebook.svelte.ts:162`) and,
//! unless `@@no_recursive_search` is set, the content of every recursively activated entry so far. Matching reads
//! each message's `data`; the `\x01{{name}}:data\x01` prompt built with `DBState.db.username` or the speaker's name
//! (`:198-211`) only reaches the match log.

use crate::matching::MessageView;
use risunest_ir::budget::{Budget, OwnedVec};
use risunest_ir::stage::StageError;
use risunest_ir::text::Text;

/// One conversation message as the lorebook scans it.
#[derive(Debug)]
pub struct LoreMessage {
    /// `role === 'user'`.
    pub user: bool,
    /// The message data normalized as stored text.
    pub data: Text,
    /// The speaker in a non-user message's prompt: `name ?? <saying character>.name ?? character name`.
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
    pub(crate) fn view(&self, index: usize, username: &Text, budget: &Budget) -> Result<MessageView, StageError> {
        let (source, speaker) = if self.user { ("user", username) } else { ("char", &self.name) };
        let source = Text::from_str(&format!("message {index} by {source}"), budget)?;
        let mut prompt = Text::from_str("\u{1}{{", budget)?;
        prompt.append(speaker)?;
        prompt.append(&Text::from_str("}}:", budget)?)?;
        prompt.append(&self.data)?;
        prompt.append(&Text::from_str("\u{1}", budget)?)?;
        MessageView::new(source, prompt, self.data.copy(budget)?, budget)
    }
}

// Reuse the usual short scans across keys and passes. Different slice starts
// have different source numbers. Deep scans and oversized rows stream instead.
const CACHE_ROWS: usize = 128;
const CACHE_UNITS: usize = 128 * 1024;

#[derive(Default)]
pub(crate) struct BaseViews {
    windows: Vec<(usize, OwnedVec<MessageView>)>,
    rows: usize,
    units: usize,
}

impl BaseViews {
    pub(crate) fn search(&mut self, range: std::ops::Range<usize>, budget: &Budget,
        mut read: impl FnMut(usize, usize) -> Result<MessageView, StageError>,
        mut matches: impl FnMut(&MessageView) -> Result<bool, StageError>) -> Result<bool, StageError> {
        let mut window = if !range.is_empty() && range.len() <= CACHE_ROWS {
            let start = range.start;
            let i = match self.windows.iter().position(|(cached, _)| *cached == start) {
                Some(i) => i,
                None => {
                    self.windows.push((start, OwnedVec::new(budget)?));
                    self.windows.len() - 1
                }
            };
            Some(&mut self.windows[i].1)
        } else { None };
        // Leave room for prompt copies, normalized buffers, word offsets and the next row.
        let unit_limit = CACHE_UNITS.min(budget.limits().max_owned_bytes / 64);
        for (offset, index) in range.enumerate() {
            budget.work(1)?;
            if let Some(view) = window.as_ref().and_then(|views| views.as_slice().get(offset)) {
                if matches(view)? { return Ok(true); }
                continue;
            }
            let view = read(index, offset)?;
            let found = matches(&view)?;
            if let Some(views) = &mut window {
                let units = view.prompt.len_units();
                if self.rows < CACHE_ROWS && units <= unit_limit.saturating_sub(self.units) {
                    use risunest_ir::budget::Error;
                    match views.push(view) {
                        Ok(()) => {
                            self.rows += 1;
                            self.units += units;
                        }
                        Err(Error::Limit("owned-bytes") | Error::Allocation) => window = None,
                        Err(error) => return Err(error.into()),
                    }
                } else {
                    // Only a contiguous prefix may be indexed by offset.
                    window = None;
                }
            }
            if found { return Ok(true); }
        }
        Ok(false)
    }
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
