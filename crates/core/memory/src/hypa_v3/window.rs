use crate::hypa_v2::key::{Key, KeyIndex};
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, Value};

/// Ordered IDs of enabled messages after the newest `allBefore` marker. The caller feeds
/// metadata in absolute row order and skips disabled rows and non-string IDs.
#[derive(Default)]
pub struct HistoryWindowMemos {
    floor: usize,
    marked: bool,
    memos: Vec<String>,
    indices: Vec<usize>,
}

pub struct HistoryWindowPlan {
    pub effective_memos: Vec<String>,
    pub greeting: bool,
    /// The absolute row to include, or no extension when no summarized message exists any more.
    pub extend_to: Option<usize>,
}

impl HistoryWindowMemos {
    pub fn reset(&mut self, index: usize) {
        self.floor = index;
        self.marked = true;
        self.memos.clear();
        self.indices.clear();
    }

    pub fn push(&mut self, index: usize, memo: String) {
        if !memo.is_empty() {
            self.memos.push(memo);
            self.indices.push(index);
        }
    }

    pub fn into_effective_memos(self) -> Vec<String> { self.memos }

    /// Whether the whole conversation's prompt starts with the greeting. A marker leaves it out.
    pub fn greeting(&self) -> bool { !self.marked }

    /// `planHistoryWindowHypaV3` over stored metadata and the raw `hypaV3Data` value.
    pub fn plan(self, hypa_v3_data: Option<&Value>, preserve_orphaned: bool, budget: &Budget)
        -> Result<HistoryWindowPlan, StageError>
    {
        let summaries = match hypa_v3_data {
            Some(data) => data.get(b"summaries", budget)?.and_then(Value::array).unwrap_or(&[]),
            None => &[],
        };
        let extend_to = self.boundary(summaries, preserve_orphaned, Some(self.floor), budget)?;
        Ok(HistoryWindowPlan { greeting: self.greeting(), effective_memos: self.memos, extend_to })
    }

    /// First absolute body row and its preceding summary memo. Only enabled rows count toward
    /// the query tail. Unlike a requested window, this route needs a real surviving boundary.
    /// The caller excludes `allBefore` so the prompt always includes the greeting.
    pub fn summary_boundary(&self, data: &Value, preserve_orphaned: bool, minimum_tail: f64, budget: &Budget)
        -> Result<Option<(usize, &str)>, StageError>
    {
        let summaries = data.get(b"summaries", budget)?.and_then(Value::array).unwrap_or(&[]);
        let Some(last) = self.boundary(summaries, preserve_orphaned, None, budget)? else { return Ok(None) };
        let Ok(position) = self.indices.binary_search(&last) else { return Ok(None) };
        if ((self.memos.len() - position - 1) as f64) < minimum_tail { return Ok(None); }
        Ok(last.checked_add(1).map(|start| (start, self.memos[position].as_str())))
    }

    /// The latest summarized message that still exists, or `fallback` when no summary names a message.
    fn boundary(&self, summaries: &[Value], preserve_orphaned: bool, fallback: Option<usize>, budget: &Budget)
        -> Result<Option<usize>, StageError>
    {
        if summaries.is_empty() { return Ok(fallback); }
        let mut positions = KeyIndex::new();
        for (memo, &index) in self.memos.iter().zip(&self.indices) {
            positions.first(Key::from_str(memo, budget)?, index, budget)?;
        }
        let mut boundary = None;
        let mut named = false;
        for (index, summary) in summaries.iter().enumerate() {
            let Some(stored) = summary.get(b"chatMemos", budget)?.and_then(Value::array) else { return Ok(fallback) };
            // The greeting's undefined memo serializes as null. It survives cleanup where the
            // prompt has a greeting, but only a stored message can locate the start of the tail.
            let memos = match stored {
                [Value::Null, rest @ ..] if fallback.is_none() && index == 0 => rest,
                _ => stored,
            };
            if fallback.is_none() && (memos.len() < stored.len() && memos.is_empty() || !matches!(summary.get(b"text", budget)?, Some(Value::Text(_)))) {
                return Ok(None);
            }
            let mut survives = true;
            let mut last = boundary;
            let mut seen = KeyIndex::new();
            for memo in memos {
                if matches!(memo, Value::Null) && fallback.is_some() {
                    survives &= self.greeting();
                    last = if self.greeting() { fallback } else { last.or(fallback) };
                    continue;
                }
                let Value::Text(text) = memo else { return Ok(fallback) };
                let key = Key::text(text, budget)?;
                let position = positions.get(&key, budget)?;
                // The memory stage deduplicates each set and can also match prelude memos during cleanup.
                if fallback.is_none() && (text.len_units() == 0 || seen.first(key, 0, budget)?.is_some()
                    || text.equals_ascii(b"NewChat") || text.equals_ascii(b"NewChatExample")) {
                    return Ok(None);
                }
                survives &= position.is_some();
                last = position.or(last);
            }
            if preserve_orphaned || survives {
                boundary = last;
                named |= !memos.is_empty();
            }
        }
        Ok(if named { boundary } else { fallback })
    }
}
