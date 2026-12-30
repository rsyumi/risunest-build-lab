//! A stage's view of stored messages. Positions are absolute, including any hidden prefix.

use crate::edits::{edit_message, role_text, window_at_index, window_slice, window_splice_index};
use crate::root::{copy, copy_at};
use risunest_ir::history::{HistoryMask, HistoryRef, HistorySource, HistorySpan, Projection};
use risunest_ir::stage::{MessageEdit, StageError};
use risunest_ir::{Budget, Charge, OwnedVec, Text, Value};
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

fn invalid() -> StageError { StageError::Invalid("history-range".into()) }

fn mask(omit: &mut HistoryMask, name: &Text) {
    if name.equals_ascii(b"data") { omit.data = true; }
    if name.equals_ascii(b"role") { omit.role = true; }
    if name.equals_ascii(b"chatId") { omit.chat_id = true; }
}

fn property(omit: HistoryMask, name: &Text, value: &Value, b: &Budget) -> Result<Value, StageError> {
    if (omit.data && name.equals_ascii(b"data")) || (omit.role && name.equals_ascii(b"role"))
        || (omit.chat_id && name.equals_ascii(b"chatId")) {
        Ok(Value::Undefined)
    } else { copy_at(value, 1, b) }
}

fn masked(row: &Value, omit: HistoryMask, b: &Budget) -> Result<Value, StageError> {
    let Some(fields) = row.object().filter(|_| omit != HistoryMask::default()) else { return copy(row, b) };
    b.work(1)?;
    let mut values = OwnedVec::new(b)?;
    for (key, value) in fields {
        values.push((key.copy(b)?, property(omit, key, value, b)?))?;
    }
    Ok(Value::Object(values))
}

fn project(row: &Value, projection: Projection, omit: HistoryMask, b: &Budget) -> Result<Value, StageError> {
    match projection {
        Projection::Field(name) => copy(row.get(name.as_bytes(), b)?.unwrap_or(&Value::Undefined), b),
        _ => masked(row, omit, b),
    }
}

/// For an owner that already has the complete array of visible messages, including extra fields.
pub fn stored(messages: Value, floor: usize) -> HistoryRef { Arc::new(Stored { messages, floor }) }

struct Stored { messages: Value, floor: usize }
impl Stored {
    fn at(&self, index: usize) -> Result<&Value, StageError> {
        self.messages.stored_list().get(index.checked_sub(self.floor).ok_or_else(invalid)?).ok_or_else(invalid)
    }
}
impl fmt::Debug for Stored {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stored").field("visible", &(self.floor..self.len())).finish()
    }
}
impl HistorySource for Stored {
    fn floor(&self) -> usize { self.floor }
    fn len(&self) -> usize { self.floor + self.messages.stored_list().len() }
    fn read(&self, index: usize, projection: Projection, b: &Budget) -> Result<Value, StageError> {
        self.read_masked(index, projection, HistoryMask::default(), b)
    }
    fn read_masked(&self, index: usize, projection: Projection, omit: HistoryMask, b: &Budget) -> Result<Value, StageError> {
        project(self.at(index)?, projection, omit, b)
    }
    fn is_record(&self, index: usize, b: &Budget) -> Result<bool, StageError> {
        b.work(1)?;
        Ok(self.at(index)?.object().is_some())
    }
}

/// The visible result in logical order. Gaps between original positions are deletions.
pub enum Piece<'a> {
    Original(Range<usize>),
    Changed { origin: usize, fields: &'a Value },
    Inserted(&'a Value),
}

struct Row {
    origin: Option<usize>,
    // Only edited properties on a stored row. Inserted rows carry the whole value.
    value: Value,
    _charge: Charge,
}

#[derive(Clone)]
enum Part { Original(Range<usize>), Row(Arc<Row>) }

impl Part {
    fn row(origin: Option<usize>, value: Value, b: &Budget) -> Result<Self, StageError> {
        let charge = b.reserve_owned(std::mem::size_of::<Row>() + 2 * std::mem::size_of::<usize>())?;
        Ok(Self::Row(Arc::new(Row { origin, value, _charge: charge })))
    }

    fn piece(&self) -> Piece<'_> {
        match self {
            Self::Original(range) => Piece::Original(range.clone()),
            Self::Row(row) => match row.origin {
                Some(origin) => Piece::Changed { origin, fields: &row.value },
                None => Piece::Inserted(&row.value),
            },
        }
    }
}

#[derive(Clone)]
struct Run { end: usize, part: Part }

impl Run {
    fn start(&self) -> usize {
        self.end - match &self.part { Part::Original(range) => range.len(), Part::Row(_) => 1 }
    }

    fn slice(&self, keep: Range<usize>) -> Part {
        match &self.part {
            Part::Original(range) => {
                let origin = range.start + (keep.start - self.start());
                Part::Original(origin..origin + keep.len())
            }
            Part::Row(row) => Part::Row(row.clone()),
        }
    }
}

/// An untouched view needs no index. After edits the index has one entry per changed row or
/// contiguous original range. Forks share the index and the immutable row values until a write.
pub struct History {
    source: HistoryRef,
    runs: Option<Arc<OwnedVec<Run>>>,
    replacement: bool,
}

impl fmt::Debug for History {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("History").field("visible", &(self.floor()..self.len())).field("replacement", &self.replacement).finish()
    }
}

impl History {
    pub fn new(source: HistoryRef) -> Self { Self { source, runs: None, replacement: false } }

    pub fn fork(&self, b: &Budget) -> Result<Self, StageError> {
        b.work(1)?;
        Ok(Self { source: self.source.clone(), runs: self.runs.clone(), replacement: self.replacement })
    }

    pub fn as_source(&self, b: &Budget) -> Result<HistoryRef, StageError> {
        if self.runs.is_none() { b.check()?; return Ok(self.source.clone()); }
        Ok(Arc::new(self.fork(b)?))
    }

    pub fn base_count(&self) -> usize { self.source.len() }
    pub fn is_replacement(&self) -> bool { self.replacement }
    pub fn floor(&self) -> usize { self.source.floor() }
    pub fn len(&self) -> usize {
        match &self.runs {
            None => self.source.len(),
            Some(runs) => runs.as_slice().last().map_or(self.floor(), |run| run.end),
        }
    }
    pub fn is_empty(&self) -> bool { self.len() == self.floor() }

    pub fn changes(&self) -> impl Iterator<Item = Piece<'_>> {
        let base = (self.runs.is_none() && !self.is_empty()).then(|| Piece::Original(self.floor()..self.base_count()));
        base.into_iter().chain(self.runs.iter().flat_map(|runs| runs.as_slice()).map(|run| run.part.piece()))
    }

    // Return the part starting at this position, clipped to the remaining rows of the run.
    fn at(&self, index: usize) -> Option<Piece<'_>> {
        if index < self.floor() || index >= self.len() { return None; }
        let Some(runs) = &self.runs else { return Some(Piece::Original(index..self.base_count())) };
        let runs = runs.as_slice();
        let run = &runs[runs.partition_point(|run| run.end <= index)];
        Some(match &run.part {
            Part::Original(range) => Piece::Original(range.end - (run.end - index)..range.end),
            part => part.piece(),
        })
    }

    pub fn origin(&self, index: usize) -> Option<usize> {
        match self.at(index)? {
            Piece::Original(range) => Some(range.start),
            Piece::Changed { origin, .. } => Some(origin),
            Piece::Inserted(_) => None,
        }
    }

    pub fn original(&self, index: usize, projection: Projection, b: &Budget) -> Result<Value, StageError> {
        if !(self.floor()..self.base_count()).contains(&index) { return Err(invalid()); }
        self.source.read(index, projection, b)
    }

    pub fn row(&self, index: usize, projection: Projection, b: &Budget) -> Result<Value, StageError> {
        self.projected(index, projection, HistoryMask::default(), b)
    }

    fn projected(&self, index: usize, projection: Projection, omit: HistoryMask, b: &Budget) -> Result<Value, StageError> {
        b.work(1)?;
        match self.at(index).ok_or_else(invalid)? {
            Piece::Original(range) if omit != HistoryMask::default() => self.source.read_masked(range.start, projection, omit, b),
            Piece::Original(range) => self.source.read(range.start, projection, b),
            Piece::Inserted(row) => project(row, projection, omit, b),
            Piece::Changed { origin, fields } => {
                if let Projection::Field(name) = projection {
                    return match fields.get(name.as_bytes(), b)? {
                        Some(value) => copy(value, b),
                        None => self.source.read(origin, projection, b),
                    };
                }
                let mut inherited = omit;
                for (name, _) in fields.stored_fields() { mask(&mut inherited, name); }
                let mut row = self.source.read_masked(origin, projection, inherited, b)?;
                for (name, value) in fields.stored_fields() {
                    row.define(name.copy(b)?, property(omit, name, value, b)?, b)?;
                }
                Ok(row)
            }
        }
    }

    pub fn span(&self, range: Range<usize>, b: &Budget) -> Result<HistorySpan, StageError> {
        if range.is_empty() || range.end > self.len() { return Err(invalid()); }
        b.work(1)?;
        let Piece::Original(base) = self.at(range.start).ok_or_else(invalid)? else {
            let disabled = self.row(range.start, Projection::Field("disabled"), b)?;
            return Ok(HistorySpan::single(range.start, &disabled));
        };
        let limit = base.start + base.len().min(range.len());
        let mut span = self.source.span(base.start..limit, b)?;
        if span.end <= base.start || span.end > limit || span.last_reset.is_some_and(|i| !(base.start..span.end).contains(&i)) {
            return Err(invalid());
        }
        span.end = range.start + (span.end - base.start);
        span.last_reset = span.last_reset.map(|i| range.start + (i - base.start));
        Ok(span)
    }
}

impl HistorySource for History {
    fn len(&self) -> usize { self.len() }
    fn floor(&self) -> usize { self.floor() }
    fn read(&self, index: usize, projection: Projection, b: &Budget) -> Result<Value, StageError> {
        self.row(index, projection, b)
    }
    fn read_masked(&self, index: usize, projection: Projection, omit: HistoryMask, b: &Budget) -> Result<Value, StageError> {
        self.projected(index, projection, omit, b)
    }
    fn span(&self, range: Range<usize>, b: &Budget) -> Result<HistorySpan, StageError> { self.span(range, b) }
    fn is_record(&self, index: usize, b: &Budget) -> Result<bool, StageError> {
        b.work(1)?;
        match self.at(index).ok_or_else(invalid)? {
            Piece::Original(range) => self.source.is_record(range.start, b),
            Piece::Changed { .. } => Ok(true),
            Piece::Inserted(row) => Ok(row.object().is_some()),
        }
    }
}

impl History {
    fn runs_mut(&mut self, b: &Budget) -> Result<&mut OwnedVec<Run>, StageError> {
        if self.runs.as_mut().and_then(Arc::get_mut).is_none() {
            let mut next = OwnedVec::new(b)?;
            if let Some(runs) = &self.runs {
                for run in runs.as_slice() {
                    b.work(1)?;
                    next.push(run.clone())?;
                }
            } else if !self.is_empty() {
                next.push(Run { end: self.len(), part: Part::Original(self.floor()..self.len()) })?;
            }
            self.runs = Some(Arc::new(next));
        }
        Ok(self.runs.as_mut().and_then(Arc::get_mut).expect("exclusive index"))
    }

    // Split only the run containing the write. Assigning IDs in order keeps extending the index
    // at the end, without rebuilding it for every message.
    fn put(&mut self, index: usize, part: Part, insert: bool, b: &Budget) -> Result<(), StageError> {
        let len = self.len();
        if insert && len == usize::MAX { return Err(invalid()); }
        let runs = self.runs_mut(b)?;
        let row = Run { end: index + 1, part };
        if index == len { return Ok(runs.push(row)?); }
        let at = runs.as_slice().partition_point(|run| run.end <= index);
        let old = runs.as_slice()[at].clone();
        let before = old.start() < index;
        let right = index + usize::from(!insert);
        let after = right < old.end;
        let extra = usize::from(before) + usize::from(after);
        let count = runs.as_slice().len();
        if extra != 0 || insert { b.work(count - at)?; }
        for _ in 0..extra {
            if let Err(error) = runs.push(old.clone()) {
                runs.truncate(count);
                return Err(error.into());
            }
        }
        let runs = &mut runs.as_mut_slice()[at..];
        if extra != 0 { runs.rotate_right(extra); }
        if before { runs[0] = Run { end: index, part: old.slice(old.start()..index) }; }
        runs[usize::from(before)] = row;
        if after { runs[extra] = Run { end: old.end + usize::from(insert), part: old.slice(right..old.end) }; }
        if insert {
            for run in &mut runs[extra + 1..] { run.end += 1; }
        }
        Ok(())
    }

    fn keep(&mut self, ranges: &[Range<usize>], b: &Budget) -> Result<(), StageError> {
        let mut end = self.floor();
        let mut next = OwnedVec::<Run>::new(b)?;
        let base = Run { end: self.base_count(), part: Part::Original(self.floor()..self.base_count()) };
        let runs = self.runs.as_ref().map_or(std::slice::from_ref(&base), |runs| runs.as_slice());
        for range in ranges {
            let start = runs.partition_point(|run| run.end <= range.start);
            for run in &runs[start..] {
                b.work(1)?;
                let clip = run.start().max(range.start)..run.end.min(range.end);
                if clip.is_empty() { break; }
                end += clip.len();
                let part = run.slice(clip);
                if let (Some(last), Part::Original(range)) = (next.as_mut_slice().last_mut(), &part) {
                    if let Part::Original(old) = &mut last.part {
                        if old.end == range.start {
                            old.end = range.end;
                            last.end = end;
                            continue;
                        }
                    }
                }
                next.push(Run { end, part })?;
            }
        }
        self.runs = Some(Arc::new(next));
        Ok(())
    }

    fn set(&mut self, index: f64, key: &str, value: impl FnOnce() -> Result<Value, StageError>, b: &Budget)
        -> Result<(), StageError> {
        let Some(at) = window_at_index(index, self.floor(), self.len() - self.floor()) else { return Ok(()) };
        let at = self.floor() + at;
        if !self.is_record(at, b)? { return Ok(()); }
        let key = Text::from_str(key, b)?;
        let mut omit = HistoryMask::default();
        mask(&mut omit, &key);
        let (origin, mut fields) = match self.at(at).ok_or_else(invalid)? {
            Piece::Original(range) => (Some(range.start), Value::Object(OwnedVec::new(b)?)),
            Piece::Changed { origin, fields } => (Some(origin), masked(fields, omit, b)?),
            Piece::Inserted(row) => (None, masked(row, omit, b)?),
        };
        fields.define(key, value()?, b)?;
        self.put(at, Part::row(origin, fields, b)?, false, b)
    }

    /// Append the exact response record, including its owner and timestamp.
    pub fn append_row(&mut self, row: Value, b: &Budget) -> Result<(), StageError> {
        b.work(1)?;
        self.put(self.len(), Part::row(None, row, b)?, true, b)
    }

    /// Substitute a complete record. The old position leaves the original sequence.
    pub fn set_row(&mut self, index: usize, row: Value, b: &Budget) -> Result<(), StageError> {
        if !(self.floor()..self.len()).contains(&index) { return Err(invalid()); }
        b.work(1)?;
        self.put(index, Part::row(None, row, b)?, false, b)
    }

    /// Same index rules as `edit_window_messages`. Each edit sees all preceding edits.
    pub fn apply(&mut self, edit: &MessageEdit, b: &Budget) -> Result<(), StageError> {
        b.work(1)?;
        let floor = self.floor();
        let len = self.len() - floor;
        match edit {
            MessageEdit::SetData { index, data } => self.set(*index, "data", || copy(data, b), b),
            MessageEdit::SetRole { index, role } => self.set(*index, "role", || Ok(Value::Text(role_text(*role, b)?)), b),
            MessageEdit::SetId { index, chat_id } => self.set(*index, "chatId", || Ok(Value::Text(chat_id.copy(b)?)), b),
            MessageEdit::Cut { start, end } => {
                let range = window_slice(*start, *end, floor, len);
                if range == (0..len) { return Ok(()); }
                self.keep(&[floor + range.start..floor + range.end], b)
            }
            MessageEdit::Remove { index } => {
                let Some(at) = window_splice_index(*index, floor, len).filter(|at| *at < len) else { return Ok(()) };
                self.keep(&[floor..floor + at, floor + at + 1..self.len()], b)
            }
            MessageEdit::Append { role, data, chat_id } | MessageEdit::Insert { role, data, chat_id, .. } => {
                let at = if let MessageEdit::Insert { index, .. } = edit {
                    let Some(at) = window_splice_index(*index, floor, len) else { return Ok(()) };
                    floor + at
                } else { self.len() };
                let row = edit_message(*role, data, chat_id, b)?;
                self.put(at, Part::row(None, row, b)?, true, b)
            }
            MessageEdit::Replace { messages } => {
                let mut runs = OwnedVec::new(b)?;
                for (i, row) in messages.stored_list().iter().enumerate() {
                    let end = floor.checked_add(i + 1).ok_or_else(invalid)?;
                    runs.push(Run { end, part: Part::row(None, copy(row, b)?, b)? })?;
                }
                self.runs = Some(Arc::new(runs));
                self.replacement = true;
                Ok(())
            }
            _ => Err(StageError::Invalid("message-edit".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edits::edit_window_messages;
    use risunest_ir::chat::MessageRole;
    use risunest_ir::{json::stringify, parse_json, Limits};
    use std::sync::atomic::AtomicBool;

    fn budget(text: usize) -> Budget {
        Budget::new(Limits { max_owned_bytes: 1 << 20, max_json_bytes: 1 << 16, max_text_units: text,
            max_values: 1 << 16, max_depth: 64, max_work: 1 << 20 }, Arc::new(AtomicBool::new(false))).unwrap()
    }

    #[test]
    fn mixed_edits_match_the_stored_array_at_each_step() {
        let b = &budget(1 << 16);
        let text = |s| Text::from_str(s, b).unwrap();
        let mut rows = parse_json(r#"[null,{"role":"char","chatId":"x","extra":true},{"chatId":"x","data":"old"},{"n":2}]"#, b).unwrap();
        let floor = 3;
        let mut history = History::new(stored(copy(&rows, b).unwrap(), floor));
        let edits = [
            MessageEdit::SetId { index: 2.0, chat_id: text("hidden") },
            MessageEdit::SetRole { index: 3.0, role: MessageRole::User },
            MessageEdit::SetData { index: 4.9, data: Value::Text(Text::from_units(&[0xd800], b).unwrap()) },
            MessageEdit::SetRole { index: -3.0, role: MessageRole::User },
            MessageEdit::SetId { index: -2.0, chat_id: text("other") },
            MessageEdit::Insert { index: 1.0, role: MessageRole::Char, data: Value::Null, chat_id: text("hidden") },
            MessageEdit::Insert { index: -2.0, role: MessageRole::Char, data: Value::Bool(true), chat_id: text("i") },
            MessageEdit::SetData { index: 5.0, data: Value::Undefined },
            MessageEdit::Remove { index: 3.0 },
            MessageEdit::Append { role: MessageRole::User, data: Value::Number(3.0), chat_id: text("a") },
            MessageEdit::Cut { start: 4.0, end: Some(-1.0) },
            MessageEdit::Replace { messages: parse_json(r#"[{"role":"user","extra":1},{"chatId":12}]"#, b).unwrap() },
            MessageEdit::SetData { index: -1.0, data: Value::Number(7.0) },
            MessageEdit::Cut { start: f64::NAN, end: Some(2.0) },
        ];
        for edit in edits {
            edit_window_messages(&mut rows, floor, &edit, b).unwrap();
            history.apply(&edit, b).unwrap();
            assert_eq!(history.len(), floor + rows.stored_list().len());
            for (i, expected) in rows.stored_list().iter().enumerate() {
                let actual = history.row(floor + i, Projection::Full, b).unwrap();
                assert_eq!(stringify(&actual, b).unwrap(), stringify(expected, b).unwrap(), "{edit:?} row {i}");
            }
        }
        assert!(history.is_replacement() && history.is_empty());
        assert_eq!(history.base_count(), 7);
    }

    #[test]
    fn narrow_edits_keep_immutable_snapshots_and_shift_original_positions() {
        let b = &budget(1 << 16);
        let small = &budget(16);
        let rows = parse_json(r#"[{},{"role":"char","data":"a long stored message","extra":42},{"disabled":"allBefore"},{"n":3}]"#, b).unwrap();
        let mut history = History::new(stored(rows, 0));
        assert!(matches!(history.row(1, Projection::Full, small), Err(StageError::Limit(_))));
        history.apply(&MessageEdit::SetRole { index: 1.0, role: MessageRole::User }, small).unwrap();
        let snapshot = history.as_source(small).unwrap();
        history.apply(&MessageEdit::Remove { index: 0.0 }, small).unwrap();
        history.apply(&MessageEdit::SetData { index: 0.0, data: Value::Undefined }, small).unwrap();
        assert!(matches!(history.row(0, Projection::Field("data"), small).unwrap(), Value::Undefined));
        assert!(matches!(snapshot.read(1, Projection::Field("data"), b).unwrap(), Value::Text(v) if v.equals_ascii(b"a long stored message")));
        assert!(matches!(history.row(0, Projection::Field("role"), small).unwrap(), Value::Text(v) if v.equals_ascii(b"user")));
        let edited = history.row(0, Projection::Full, small).unwrap();
        assert!(matches!(edited.get(b"extra", small).unwrap(), Some(Value::Number(42.0))));
        assert!(matches!(edited.get(b"data", small).unwrap(), Some(Value::Undefined)));
        let mut nested = History::new(snapshot);
        nested.apply(&MessageEdit::SetData { index: 1.0, data: Value::Number(1.0) }, small).unwrap();
        let row = nested.row(1, Projection::Prompt, small).unwrap();
        assert_eq!(stringify(&row, b).unwrap().unwrap().as_unicode(), Some(r#"{"role":"user","data":1,"extra":42}"#));
        assert_eq!(history.origin(2), Some(3));
        assert_eq!(history.span(1..3, small).unwrap().last_reset, Some(1));
        history.apply(&MessageEdit::Insert { index: 2.0, role: MessageRole::User, chat_id: Text::from_str("i", b).unwrap(),
            data: Value::Text(Text::from_str("long inserted body", b).unwrap()) }, b).unwrap();
        history.apply(&MessageEdit::SetData { index: 2.0, data: Value::Null }, small).unwrap();
        assert!(matches!(history.row(2, Projection::Field("data"), small).unwrap(), Value::Null));
        history.apply(&MessageEdit::Remove { index: 2.0 }, small).unwrap();
        let mut changes = history.changes();
        assert!(matches!(changes.next(), Some(Piece::Changed { origin: 1, fields }) if fields.stored_fields().len() == 2));
        assert!(matches!(changes.next(), Some(Piece::Original(range)) if range == (2..4)));
        assert!(changes.next().is_none());
        drop(changes);
        history.append_row(parse_json(r#"{"time":9,"saying":"reply"}"#, b).unwrap(), b).unwrap();
        history.set_row(3, parse_json(r#"{"time":11,"saying":"reply"}"#, b).unwrap(), b).unwrap();
        assert!(matches!(history.row(3, Projection::Field("time"), b).unwrap(), Value::Number(11.0)));
        assert_eq!(history.origin(3), None);
    }
}
