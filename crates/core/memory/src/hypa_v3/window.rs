use crate::hypa_v2::key::{Key, KeyIndex};
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, Value};

/// Ordered IDs of enabled messages after the newest `allBefore` marker. The caller feeds
/// metadata in absolute row order and skips disabled rows and non-string IDs.
#[derive(Default)]
pub struct HistoryWindowMemos {
    floor: usize,
    memos: Vec<String>,
    indices: Vec<usize>,
}

pub struct HistoryWindowPlan {
    pub effective_memos: Vec<String>,
    /// The absolute row to include, or no extension when a preserved boundary is missing.
    pub extend_to: Option<usize>,
}

impl HistoryWindowMemos {
    pub fn reset(&mut self, index: usize) {
        self.floor = index;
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

    /// `planHistoryWindowHypaV3` over stored metadata and the raw `hypaV3Data` value.
    pub fn plan(self, hypa_v3_data: Option<&Value>, preserve_orphaned: bool, budget: &Budget)
        -> Result<HistoryWindowPlan, StageError>
    {
        let summaries = match hypa_v3_data {
            Some(data) => data.get(b"summaries", budget)?.and_then(Value::array).unwrap_or(&[]),
            None => &[],
        };
        let extend_to = self.boundary(summaries, preserve_orphaned, budget)?;
        Ok(HistoryWindowPlan { effective_memos: self.memos, extend_to })
    }

    fn boundary(&self, summaries: &[Value], preserve_orphaned: bool, budget: &Budget) -> Result<Option<usize>, StageError> {
        let floor = Some(self.floor);
        if summaries.is_empty() { return Ok(floor); }

        let mut positions = KeyIndex::new();
        for (memo, &index) in self.memos.iter().zip(&self.indices) {
            positions.first(Key::from_str(memo, budget)?, index, budget)?;
        }
        let mut boundary = floor;
        for summary in summaries {
            let Some(memos) = summary.get(b"chatMemos", budget)?.and_then(Value::array) else { return Ok(floor) };
            let mut survives = true;
            let mut last = floor;
            for memo in memos {
                let Value::Text(text) = memo else { return Ok(floor) };
                last = positions.get(&Key::text(text, budget)?, budget)?;
                survives &= last.is_some();
            }
            if preserve_orphaned || survives { boundary = last; }
        }
        Ok(boundary)
    }
}
