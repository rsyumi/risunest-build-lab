//! Snapshot reads and ordered, prepared prompt rows. Hosts own the storage.

use crate::chat::{PromptMessage, Role};
use crate::stage::{StageError, SubRequest};
use crate::{Budget, Text, Value};
use std::fmt::Debug;
use std::ops::Range;
use std::sync::Arc;

pub type HistoryRef = Arc<dyn HistorySource>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Projection {
    /// Just the value of this property, or undefined when absent.
    Field(&'static str),
    Prompt,
    Full,
}

/// Properties replaced by a later edit. Keep their slots in object order without loading old values.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HistoryMask {
    pub role: bool,
    pub data: bool,
    pub chat_id: bool,
}

/// A nonempty prefix of a requested range, with an exclusive end and absolute reset position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistorySpan {
    pub end: usize,
    /// Enabled rows after the last reset in this span, or in the entire span if it has none.
    pub enabled: usize,
    pub last_reset: Option<usize>,
    /// All rows in this span are known to pass parsing unchanged.
    pub parse_identity: bool,
    /// Every enabled row, including those before a reset, is known to have a nonempty text ID and a body that reaches
    /// the prompt as stored: no macro, tag, inlay or special token.
    pub plain_body: bool,
}

impl HistorySpan {
    pub fn single(index: usize, disabled: &Value) -> Self {
        let reset = matches!(disabled, Value::Text(text) if text.equals_ascii(b"allBefore"));
        Self {
            end: index + 1,
            enabled: usize::from(!reset && !matches!(disabled, Value::Bool(true))),
            last_reset: reset.then_some(index),
            parse_identity: false,
            plain_body: false,
        }
    }
}

/// One immutable revision. Indices and length include any prefix hidden by explicit skip.
/// Reads inside `floor()..len()` must succeed or propagate the actual failure. Redact content in Debug.
pub trait HistorySource: Send + Sync + Debug {
    fn len(&self) -> usize;
    fn floor(&self) -> usize { 0 }
    fn is_empty(&self) -> bool { self.len() == self.floor() }
    fn read(&self, index: usize, projection: Projection, b: &Budget) -> Result<Value, StageError>;
    /// A Prompt or Full read whose masked fields will be overwritten by the caller.
    fn read_masked(&self, index: usize, projection: Projection, _omit: HistoryMask, b: &Budget) -> Result<Value, StageError> {
        self.read(index, projection, b)
    }
    /// Whether an in-range row accepts field edits. Storage can test this without loading the body.
    fn is_record(&self, index: usize, b: &Budget) -> Result<bool, StageError> {
        Ok(self.read(index, Projection::Prompt, b)?.object().is_some())
    }
    fn span(&self, range: Range<usize>, b: &Budget) -> Result<HistorySpan, StageError> {
        if range.is_empty() || range.start < self.floor() || range.end > self.len() {
            return Err(StageError::Invalid("history-range".into()));
        }
        let disabled = self.read(range.start, Projection::Field("disabled"), b)?;
        Ok(HistorySpan::single(range.start, &disabled))
    }
}

pub struct PreparedMeta {
    pub role: Role,
    pub memo: Option<Text>,
    pub raw_memo: Option<Value>,
    /// Present only for an already charged, reusable count of this exact token input.
    pub first_count: Option<u32>,
}

pub trait PreparedWriter: Send {
    fn append(&mut self, row: PromptMessage, raw: Option<Value>, first_count: Option<u32>, b: &Budget) -> Result<(), StageError>;
    fn finish(self: Box<Self>, b: &Budget) -> Result<Arc<dyn PreparedHistory>, StageError>;
}

/// Prepared positions include the prompt prelude. Implementations redact row contents in Debug.
pub trait PreparedHistory: Send + Sync + Debug {
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool { self.len() == 0 }
    fn meta(&self, i: usize, b: &Budget) -> Result<PreparedMeta, StageError>;
    fn row(&self, i: usize, b: &Budget) -> Result<PromptMessage, StageError>;
    fn batch(&self, _b: &Budget) -> Result<Box<dyn PreparedBatchWriter>, StageError> {
        Err(StageError::Invalid("memory-prepared-batch".into()))
    }
}

pub trait PreparedBatchWriter: Send {
    fn push(&mut self, request: SubRequest, b: &Budget) -> Result<(), StageError>;
    fn finish(self: Box<Self>, b: &Budget) -> Result<Box<dyn PreparedBatch>, StageError>;
}

/// All requests have passed preparation before the host can take the first one.
pub trait PreparedBatch: Send + Debug {
    fn remaining(&self) -> usize;
    fn take_next(&mut self, b: &Budget) -> Result<SubRequest, StageError>;
}
