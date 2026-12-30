//! Decoded properties of the message pages in one conversation. No message bodies or read leases are retained.

use super::{Connection, StoreError, StoreResult, Value, invalid, partial_rows::read_row, query, MAX_HISTORY_BYTES};
use crate::{native_generation::prepare::has_message_cbs, persistent_store::message_pages::load_pages};
use risunest_external_storage_format::message_pages::{MessageManifest, PageBoundary};
use risunest_memory::hypa_v3::{EffectiveMemos, HistoryWindowMemos};
use rusqlite::{params, OptionalExtension};
use std::{collections::HashSet, ops::Range, sync::{Arc, Mutex, PoisonError}};

// A miss or an oversized index takes the normal uncached path. Keep the number of pages, rows and
// ID bytes bounded separately, including for chats made up of very small or unusually large rows.
const MAX_PAGES: usize = 4096;
const MAX_ROWS: usize = 65_536;
const MAX_ID_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct Cache(Mutex<Option<Snapshot>>);

#[derive(Clone)]
pub(crate) struct Snapshot(Arc<View>);

struct View {
    generation: String,
    character_id: String,
    conversation_id: String,
    pages: Vec<Arc<Page>>,
}

struct Page {
    boundary: PageBoundary,
    rows: Vec<Row>,
    span: Span,
    id_bytes: usize,
    data_bytes: usize,
}

struct Row {
    id: Option<String>,
    state: State,
    parse_identity: bool,
    plain_body: bool,
    parser_inert: bool,
}

#[derive(Clone, Copy)]
enum State { Enabled, Disabled, Reset }

#[derive(Clone, Copy)]
pub(crate) struct Span {
    pub(crate) end: usize,
    pub(crate) enabled: usize,
    pub(crate) last_reset: Option<usize>,
    pub(crate) parse_identity: bool,
    pub(crate) plain_body: bool,
}

impl Span {
    fn empty(start: usize) -> Self {
        Self { end: start, enabled: 0, last_reset: None, parse_identity: true, plain_body: true }
    }

    fn push(&mut self, row: &Row) {
        match row.state {
            State::Reset => { self.last_reset = Some(self.end); self.enabled = 0; }
            State::Disabled => {}
            State::Enabled => {
                self.enabled += 1;
                self.plain_body &= row.plain_body;
            }
        }
        self.parse_identity &= row.parse_identity;
        self.end += 1;
    }
}

fn state(row: &Value) -> State {
    match row.get("disabled") {
        Some(Value::String(marker)) if marker == "allBefore" => State::Reset,
        Some(Value::Bool(true)) => State::Disabled,
        _ => State::Enabled,
    }
}

pub(crate) fn row_span(row: &Value, index: usize) -> Span {
    let state = state(row);
    let text = row["data"].as_str();
    let id = row["chatId"].as_str().is_some_and(|s| !s.is_empty());
    let parse_identity = id && text.is_some_and(|s| !has_message_cbs(s));
    let plain = parse_identity && matches!(row["role"].as_str(), Some("char" | "user"))
        && text.is_some_and(|s| s.len() < MAX_HISTORY_BYTES && !s.contains('<') && !s.contains("}}"));
    Span { end: index + 1, enabled: usize::from(matches!(state, State::Enabled)),
        last_reset: matches!(state, State::Reset).then_some(index), parse_identity,
        plain_body: !matches!(state, State::Enabled) || plain }
}

fn read_page(db: &Connection, generation: &str, character: &str, conversation: &str, boundary: PageBoundary,
    id_budget: usize) -> StoreResult<Option<Page>> {
    let count = boundary.page.message_count as usize;
    let start = boundary.start;
    let mut page = Page { boundary, rows: Vec::with_capacity(count), span: Span::empty(start), id_bytes: 0, data_bytes: 0 };
    query::visit_messages::<StoreError>(db, generation, character, conversation, start as i64..(start + count) as i64,
        false, |index, text| {
            if index as usize != page.span.end { return Err(invalid("history-gap")); }
            // Preserve the old metadata reader for irregular projections and very large single rows.
            if text.len() > MAX_HISTORY_BYTES { return Ok(false); }
            let Ok(mut message) = read_row(text, index) else { return Ok(false) };
            let Some(data) = message["data"].as_str() else { return Ok(false) };
            if !matches!(message["role"], Value::String(_) | Value::Null)
                || data.len() > (MAX_HISTORY_BYTES - 2) / 6 || data.contains('\0') { return Ok(false); }
            let span = row_span(&message, index as usize);
            let parser_inert = span.parse_identity && !data.contains("}}")
                && !data.contains("<Thoughts>") && !data.contains("</Thoughts>");
            let state = state(&message);
            page.data_bytes += data.len();
            let id = match message["chatId"].take() {
                Value::String(id) => Some(id),
                Value::Null => None,
                _ => return Ok(false),
            };
            page.id_bytes += id.as_ref().map_or(0, String::capacity);
            if page.id_bytes > id_budget { return Ok(false); }
            let row = Row { id, state, parse_identity: span.parse_identity, plain_body: span.plain_body, parser_inert };
            page.span.push(&row);
            page.rows.push(row);
            Ok(true)
        })?;
    Ok((page.rows.len() == count).then_some(page))
}

/// Projection and indexing are transactional. Check the complete ordered index on the same lease as
/// the messages. An absent or incomplete index is a miss, never a reason to build one on a read.
fn boundaries(db: &Connection, generation: &str, character: &str, conversation: &str, total: usize)
    -> StoreResult<Option<Vec<PageBoundary>>> {
    if total == 0 || total > MAX_ROWS { return Ok(None); }
    let body: Option<Vec<u8>> = db.query_row(
        "SELECT body FROM message_page_manifests WHERE generation=?1 AND character_id=?2 AND conversation_id=?3
         AND length(body)<=?4 AND (SELECT count(*) FROM message_page_indexes
            WHERE generation=?1 AND character_id=?2 AND conversation_id=?3)<=?5",
        params![generation, character, conversation, MAX_PAGES as i64 * 256, MAX_PAGES as i64], |row| row.get(0)).optional()?;
    let Some(body) = body else { return Ok(None) };
    let Ok(manifest) = serde_json::from_slice::<MessageManifest>(&body) else { return Ok(None) };
    if manifest.message_count.0 != total as u64 || manifest.pages.len() > MAX_PAGES || manifest.validate().is_err() {
        return Ok(None);
    }
    let pages = load_pages(db, generation, character, conversation)?;
    if pages.len() != manifest.pages.len() { return Ok(None); }
    let mut start = 0;
    for (indexed, expected) in pages.iter().zip(manifest.pages) {
        if indexed.start != start || indexed.page != expected { return Ok(None); }
        start += expected.message_count as usize;
    }
    Ok(Some(pages))
}

impl Cache {
    fn previous(&self, generation: &str, character: &str, conversation: &str) -> Option<Snapshot> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).as_ref().filter(|snapshot| {
            let view = &snapshot.0;
            view.generation == generation && view.character_id == character && view.conversation_id == conversation
        }).cloned()
    }

    /// UTF-8 text alone is a lower bound on both the stored and projected JSON. Never infer an exact
    /// serialized length from canonical identity, and never scan a cold chat just to test the bound.
    pub(super) fn exceeds(&self, db: &Connection, generation: &str, character: &str, conversation: &str,
        count: usize, max_bytes: usize) -> StoreResult<bool> {
        let Some(old) = self.previous(generation, character, conversation) else { return Ok(false) };
        let Some(pages) = boundaries(db, generation, character, conversation, count)? else { return Ok(false) };
        let mut lower = 0usize;
        for (cached, current) in old.0.pages.iter().zip(pages) {
            if cached.boundary == current {
                lower = lower.saturating_add(cached.data_bytes);
                if lower > max_bytes { return Ok(true); }
            }
        }
        Ok(false)
    }

    pub(crate) fn load(&self, db: &Connection, generation: &str, character: &str, conversation: &str,
        count: usize) -> StoreResult<Option<Snapshot>> {
        let Some(index) = boundaries(db, generation, character, conversation, count)? else { return Ok(None) };
        let old = self.previous(generation, character, conversation);
        let previous = old.as_ref().map_or(&[][..], |old| old.0.pages.as_slice());
        if previous.iter().map(|page| &page.boundary).eq(&index) { return Ok(old); }
        let mut pages = Vec::with_capacity(index.len());
        let mut remaining = MAX_ID_BYTES;
        for (i, boundary) in index.into_iter().enumerate() {
            let page = match previous.get(i).filter(|page| page.boundary == boundary) {
                Some(page) => Arc::clone(page),
                None => {
                    let Some(page) = read_page(db, generation, character, conversation, boundary, remaining)?
                        else { return Ok(None) };
                    Arc::new(page)
                }
            };
            let Some(next) = remaining.checked_sub(page.id_bytes) else { return Ok(None) };
            remaining = next;
            pages.push(page);
        }
        let snapshot = Snapshot(Arc::new(View { generation: generation.to_owned(), character_id: character.to_owned(),
            conversation_id: conversation.to_owned(), pages }));
        let displaced = self.0.lock().unwrap_or_else(PoisonError::into_inner).replace(snapshot.clone());
        drop(displaced);
        Ok(Some(snapshot))
    }
}

/// `rows` holds the row and its place among the enabled ones, by ID and then in stored order.
pub(super) struct MemoIndex { snapshot: Snapshot, rows: Vec<(usize, usize)>, enabled: usize, greeting: bool }

impl std::fmt::Debug for MemoIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.debug_struct("MemoIndex").finish_non_exhaustive() }
}

impl EffectiveMemos for MemoIndex {
    fn first_enabled_position(&self, memo: &str) -> Option<(usize, usize)> {
        let at = self.rows.partition_point(|(row, _)| self.snapshot.id(*row) < Some(memo));
        self.rows.get(at).copied().filter(|(row, _)| self.snapshot.id(*row) == Some(memo))
    }
    fn enabled_count(&self) -> usize { self.enabled }
    fn greeting(&self) -> bool { self.greeting }
}

impl Snapshot {
    /// A missing or null ID still requires the source row if the caller distinguishes the two.
    pub(crate) fn id(&self, index: usize) -> Option<&str> {
        let i = self.0.pages.partition_point(|page| page.span.end <= index);
        let page = self.0.pages.get(i)?;
        page.rows.get(index - page.boundary.start)?.id.as_deref()
    }

    pub(crate) fn span(&self, range: Range<usize>) -> Option<Span> {
        if range.is_empty() { return None; }
        let i = self.0.pages.partition_point(|page| page.span.end <= range.start);
        let page = self.0.pages.get(i)?;
        let start = page.boundary.start;
        if range.start == start && range.end >= page.span.end { return Some(page.span); }
        let mut span = Span::empty(range.start);
        for row in &page.rows[range.start - start..range.end.min(page.span.end) - start] {
            span.push(row);
        }
        Some(span)
    }

    /// The enabled messages by their stored ID, for the summaries that name one.
    pub(super) fn memo_index(&self) -> MemoIndex {
        let (mut rows, mut enabled, mut greeting) = (Vec::new(), 0, true);
        for page in &self.0.pages {
            for (offset, row) in page.rows.iter().enumerate() {
                match row.state {
                    State::Reset => greeting = false,
                    State::Disabled => {}
                    State::Enabled => {
                        if row.id.as_ref().is_some_and(|id| !id.is_empty()) { rows.push((page.boundary.start + offset, enabled)); }
                        enabled += 1;
                    }
                }
            }
        }
        rows.sort_by(|a, b| self.id(a.0).cmp(&self.id(b.0)));
        MemoIndex { snapshot: self.clone(), rows, enabled, greeting }
    }

    pub(super) fn can_defer(&self, end: usize) -> bool {
        let mut start = 0;
        while start < end {
            let Some(span) = self.span(start..end) else { return false };
            if !span.parse_identity { return false; }
            start = span.end;
        }
        true
    }

    pub(super) fn memos(&self, check_boundary: bool) -> Option<HistoryWindowMemos> {
        let mut memos = HistoryWindowMemos::default();
        let mut ids = HashSet::new();
        for page in &self.0.pages {
            for (offset, row) in page.rows.iter().enumerate() {
                let index = page.boundary.start + offset;
                if check_boundary {
                    let id = row.id.as_deref()?;
                    if !row.parser_inert || id.is_empty() || id == "NewChat" || !ids.insert(id) { return None; }
                }
                match row.state {
                    State::Reset => {
                        if check_boundary { return None; }
                        memos.reset(index);
                    }
                    State::Disabled => {}
                    State::Enabled => if let Some(id) = &row.id { memos.push(index, id.clone()); },
                }
            }
        }
        Some(memos)
    }
}
