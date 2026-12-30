use super::prepare::PREPARATION_LIMITS;
use crate::trust_boundary::is_link_like;
use risunest_ir::budget::Charge;
use risunest_ir::chat::{copy_value, Multimodal, MultimodalData, MultimodalKind, PromptMessage, Role};
use risunest_ir::history::{PreparedBatch, PreparedBatchWriter, PreparedHistory, PreparedMeta, PreparedWriter};
use risunest_ir::stage::{StageError, SubRequest};
use risunest_ir::{Budget, OwnedVec, Text, Value};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::mem::size_of;
use std::path::{Component, Path, PathBuf};
use std::sync::{atomic::{AtomicUsize, Ordering}, Arc, Mutex};

const RESIDENT_BYTES: usize = 4 << 20;
const CHUNK: usize = 32 << 10;
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

fn unavailable() -> StageError { StageError::Invalid("prepared-history-storage".into()) }
fn too_large() -> StageError { StageError::Limit("prepared-history-bytes".into()) }
fn io_failure(_: io::Error) -> StageError { unavailable() }

fn private_file(root: &Path) -> Result<(File, tempfile::TempDir), StageError> {
    if !root.is_absolute() || root.components().any(|p| p == Component::ParentDir) {
        return Err(unavailable());
    }
    for path in root.ancestors() {
        let metadata = fs::symlink_metadata(path).map_err(io_failure)?;
        if !metadata.is_dir() || is_link_like(&metadata) { return Err(unavailable()); }
    }
    let builder = &mut tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let directory = builder.tempdir_in(root).map_err(io_failure)?;
    let meta = fs::symlink_metadata(directory.path()).map_err(io_failure)?;
    if !meta.is_dir() || is_link_like(&meta)
        || directory.path().canonicalize().map_err(io_failure)?.parent() != Some(root.canonicalize().map_err(io_failure)?.as_path())
    {
        return Err(unavailable());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 { return Err(unavailable()); }
    }
    // tempfile opens exclusively with delete-on-close on Windows. Its Unix fallback
    // can return a handle even if unlink failed, so verify before writing anything.
    let file = tempfile::tempfile_in(directory.path()).map_err(io_failure)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file.metadata().map_err(io_failure)?.nlink() != 0 { return Err(unavailable()); }
    }
    Ok((file, directory))
}

// The prepared input and its waiting batches share one operation allowance.
// Concurrent operations also share the same ceiling, including resident data.
#[derive(Default)]
struct Quota {
    operation: Arc<AtomicUsize>,
    bytes: usize,
}

impl Quota {
    fn claim(&mut self, bytes: usize, b: &Budget) -> Result<(), StageError> {
        b.check()?;
        if bytes == 0 { return Ok(()); }
        let add = |counter: &AtomicUsize, max: usize| {
            counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(bytes).filter(|&v| v <= max))
        };
        add(&LIVE_BYTES, PREPARATION_LIMITS.max_owned_bytes).map_err(|_| too_large())?;
        if add(&self.operation, b.limits().max_owned_bytes).is_err() {
            LIVE_BYTES.fetch_sub(bytes, Ordering::Relaxed);
            return Err(too_large());
        }
        self.bytes += bytes;
        Ok(())
    }

    // OwnedVec reserves power-of-two capacities. It charges the stage budget
    // itself, while this account includes that capacity in the aggregate bound.
    fn grow<T>(&mut self, old: usize, new: usize, b: &Budget) -> Result<(), StageError> {
        let capacity = |n: usize| if n == 0 { Ok(0) } else { n.checked_next_power_of_two().ok_or_else(too_large) };
        let bytes = (capacity(new)? - capacity(old)?).checked_mul(size_of::<T>()).ok_or_else(too_large)?;
        self.claim(bytes, b)
    }
}

impl Drop for Quota {
    fn drop(&mut self) {
        self.operation.fetch_sub(self.bytes, Ordering::Relaxed);
        LIVE_BYTES.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Handle { start: usize, len: usize }

impl Handle {
    pub(crate) fn slice(self, start: usize, len: usize) -> Option<Handle> {
        if start.checked_add(len)? > self.len { return None; }
        Some(Handle { start: self.start.checked_add(start)?, len })
    }
}

pub(crate) struct Scratch {
    root: PathBuf,
    resident_limit: usize,
    resident: Option<OwnedVec<u8>>,
    spill: Option<(BufWriter<File>, Charge, tempfile::TempDir)>,
    length: usize,
    sealed: bool,
    failed: bool,
    quota: Quota,
}

impl Scratch {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self {
            root, resident_limit: RESIDENT_BYTES, resident: None, spill: None,
            length: 0, sealed: false, failed: false, quota: Quota::default(),
        }
    }

    fn sibling(&self) -> Self {
        let mut next = Self::new(self.root.clone());
        next.quota.operation = self.quota.operation.clone();
        next.resident_limit = self.resident_limit;
        next
    }

    pub(crate) fn append(&mut self, bytes: &[u8], b: &Budget) -> Result<Handle, StageError> {
        if self.sealed || self.failed { return Err(unavailable()); }
        self.failed = true;
        let start = self.length;
        let end = start.checked_add(bytes.len()).ok_or_else(too_large)?;
        if self.spill.is_none() && end <= self.resident_limit {
            self.quota.grow::<u8>(start, end, b)?;
            if self.resident.is_none() { self.resident = Some(OwnedVec::new(b)?); }
            let buffer = self.resident.as_mut().ok_or_else(unavailable)?;
            for chunk in bytes.chunks(CHUNK) { buffer.extend(chunk)?; }
        } else {
            self.quota.claim(bytes.len(), b)?;
            if self.spill.is_none() {
                self.quota.claim(CHUNK, b)?;
                let charge = b.reserve_owned(CHUNK)?;
                let (file, directory) = private_file(&self.root)?;
                self.spill = Some((BufWriter::with_capacity(CHUNK, file), charge, directory));
            }
            let (writer, ..) = self.spill.as_mut().ok_or_else(unavailable)?;
            for chunk in bytes.chunks(CHUNK) {
                b.work(chunk.len())?;
                writer.write_all(chunk).map_err(io_failure)?;
            }
        }
        self.length = end;
        self.failed = false;
        Ok(Handle { start, len: bytes.len() })
    }

    pub(crate) fn finish(&mut self, b: &Budget) -> Result<(), StageError> {
        b.check()?;
        if self.failed || self.sealed { return Err(unavailable()); }
        self.failed = true;
        if let Some((writer, ..)) = &mut self.spill { writer.flush().map_err(io_failure)?; }
        b.check()?;
        self.failed = false;
        self.sealed = true;
        Ok(())
    }

    pub(crate) fn read(&mut self, handle: Handle, b: &Budget) -> Result<(Vec<u8>, Charge), StageError> {
        b.work(handle.len)?;
        self.bytes(handle, b)
    }

    fn bytes(&mut self, handle: Handle, b: &Budget) -> Result<(Vec<u8>, Charge), StageError> {
        let end = handle.start.checked_add(handle.len).ok_or_else(unavailable)?;
        if !self.sealed || end > self.length { return Err(unavailable()); }
        let charge = b.reserve_owned(handle.len)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(handle.len).map_err(|_| too_large())?;
        let resident = self.resident.as_ref().map_or(&[][..], OwnedVec::as_slice);
        if handle.start < resident.len() {
            for chunk in resident[handle.start..end.min(resident.len())].chunks(CHUNK) {
                b.check()?;
                bytes.extend_from_slice(chunk);
            }
        }
        if bytes.len() < handle.len {
            let (writer, ..) = self.spill.as_mut().ok_or_else(unavailable)?;
            let file = writer.get_mut();
            let start = handle.start.saturating_sub(resident.len()) as u64;
            file.seek(SeekFrom::Start(start)).map_err(io_failure)?;
            while bytes.len() < handle.len {
                b.check()?;
                let offset = bytes.len();
                bytes.resize((offset + CHUNK).min(handle.len), 0);
                file.read_exact(&mut bytes[offset..]).map_err(io_failure)?;
            }
        }
        b.check()?;
        Ok((bytes, charge))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Only finish publishes the buffer. Don't retry a failed flush on drop.
        if let Some((writer, _charge, _directory)) = self.spill.take() { drop(writer.into_parts()); }
    }
}

// Values such as request options, extra properties and non-text memos stay in
// their native representation. Their IR allocations already have stage charges.
impl Quota {
    fn text(&mut self, text: &Text, b: &Budget) -> Result<(), StageError> {
        let bytes = text.as_unicode().map_or_else(|| text.len_units().saturating_mul(2), str::len);
        self.claim(bytes, b)
    }

    fn value(&mut self, value: &Value, depth: usize, b: &Budget) -> Result<(), StageError> {
        if depth > b.limits().max_depth { return Err(StageError::Limit("json-depth".into())); }
        b.work(1)?;
        match value {
            Value::Text(text) => self.text(text, b)?,
            Value::Array(items) => {
                self.grow::<Value>(0, items.as_slice().len(), b)?;
                for item in items.as_slice() { self.value(item, depth + 1, b)?; }
            }
            Value::Object(items) => {
                self.grow::<(Text, Value)>(0, items.as_slice().len(), b)?;
                for (key, value) in items.as_slice() {
                    self.text(key, b)?;
                    self.value(value, depth + 1, b)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

enum StoredText {
    Utf8 { bytes: Handle, units: usize },
    File(Handle),
    Units(Handle),
}

impl Scratch {
    fn push<T>(&mut self, rows: &mut OwnedVec<T>, b: &Budget,
        prepare: impl FnOnce(&mut Self) -> Result<T, StageError>) -> Result<(), StageError>
    {
        if self.failed || self.sealed { return Err(unavailable()); }
        let len = rows.as_slice().len();
        let result = self.quota.grow::<T>(len, len + 1, b)
            .and_then(|()| prepare(self))
            .and_then(|row| rows.push(row).map_err(StageError::from));
        self.failed = result.is_err();
        result
    }

    fn store(&mut self, text: Text, b: &Budget) -> Result<StoredText, StageError> {
        if let Some(s) = text.as_unicode() {
            let bytes = self.append(s.as_bytes(), b)?;
            let units = text.len_units();
            return Ok(if units > b.limits().max_text_units {
                StoredText::File(bytes)
            } else {
                StoredText::Utf8 { bytes, units }
            });
        }
        let start = self.length;
        let mut buffer = [0u8; 4096];
        let mut units = text.units();
        while units.len() > 0 {
            let count = units.len().min(buffer.len() / 2);
            let bytes = &mut buffer[..count * 2];
            for (dst, unit) in bytes.chunks_exact_mut(2).zip(&mut units) {
                dst.copy_from_slice(&unit.to_le_bytes());
            }
            self.append(bytes, b)?;
        }
        Ok(StoredText::Units(Handle { start, len: self.length - start }))
    }

    fn load(&mut self, data: &StoredText, b: &Budget) -> Result<Text, StageError> {
        match data {
            StoredText::Utf8 { units, .. } if *units > b.limits().max_text_units => {
                Err(StageError::Limit("text-units".into()))
            }
            StoredText::Utf8 { bytes: handle, .. } | StoredText::File(handle) => {
                let (bytes, charge) = self.bytes(*handle, b)?;
                let string = String::from_utf8(bytes).map_err(|_| unavailable())?;
                // Adopt exactly the original Text, including already admitted file data.
                drop(charge);
                Ok(Text::from_file(string, b)?)
            }
            StoredText::Units(handle) => {
                if handle.len / 2 > b.limits().max_text_units { return Err(StageError::Limit("text-units".into())); }
                let (bytes, _charge) = self.bytes(*handle, b)?;
                let mut units = OwnedVec::new(b)?;
                for pair in bytes.chunks_exact(2) { units.push(u16::from_le_bytes([pair[0], pair[1]]))?; }
                Ok(Text::from_units(units.as_slice(), b)?)
            }
        }
    }

    fn store_items<T, U>(&mut self, values: Vec<T>, b: &Budget,
        store: impl Fn(&mut Self, T, &Budget) -> Result<U, StageError>) -> Result<OwnedVec<U>, StageError>
    {
        self.quota.grow::<U>(0, values.len(), b)?;
        let mut entries = OwnedVec::new(b)?;
        for value in values { entries.push(store(self, value, b)?)?; }
        Ok(entries)
    }

    fn properties(&mut self, properties: Vec<(Text, Value)>, b: &Budget) -> Result<Properties, StageError> {
        self.store_items(properties, b, |s, (key, value), b| {
            s.quota.text(&key, b)?;
            s.quota.value(&value, 0, b)?;
            Ok((key, value))
        })
    }

    fn media(&mut self, item: Multimodal, b: &Budget) -> Result<Media, StageError> {
        let Multimodal { kind, data: MultimodalData::Inline(data), width, height, extra } = item;
        Ok(Media { kind, data: self.store(data, b)?, width, height, extra: self.properties(extra, b)? })
    }

    fn message(&mut self, row: PromptMessage, b: &Budget) -> Result<Message, StageError> {
        let PromptMessage { role, content, memo, name, removable, attr, multimodals, thoughts, cache_point, extra } = row;
        if let Some(memo) = &memo { self.quota.text(memo, b)?; }
        Ok(Message {
            role, content: self.store(content, b)?, memo,
            name: name.map(|name| self.store(name, b)).transpose()?, removable,
            attr: attr.map(|values| self.store_items(values, b, Self::store)).transpose()?,
            multimodals: multimodals.map(|values| self.store_items(values, b, Self::media)).transpose()?,
            thoughts: thoughts.map(|values| self.store_items(values, b, Self::store)).transpose()?,
            cache_point, extra: self.properties(extra, b)?,
        })
    }
}

type Properties = OwnedVec<(Text, Value)>;

struct Media {
    kind: MultimodalKind,
    data: StoredText,
    width: Option<f64>,
    height: Option<f64>,
    extra: Properties,
}

struct Message {
    role: Role,
    content: StoredText,
    memo: Option<Text>,
    name: Option<StoredText>,
    removable: Option<bool>,
    attr: Option<OwnedVec<StoredText>>,
    multimodals: Option<OwnedVec<Media>>,
    thoughts: Option<OwnedVec<StoredText>>,
    cache_point: Option<bool>,
    extra: Properties,
}

fn collect<T, U>(items: &OwnedVec<T>, b: &Budget, mut load: impl FnMut(&T) -> Result<U, StageError>) -> Result<Vec<U>, StageError> {
    let count = items.as_slice().len();
    let _charge = b.reserve_owned(count.checked_mul(size_of::<U>()).ok_or_else(too_large)?)?;
    let mut result = Vec::new();
    result.try_reserve_exact(count).map_err(|_| too_large())?;
    for value in items.as_slice() { result.push(load(value)?); }
    Ok(result)
}

fn copy_properties(items: &Properties, b: &Budget) -> Result<Vec<(Text, Value)>, StageError> {
    collect(items, b, |(key, value)| Ok((key.copy(b)?, copy_value(value, 0, b)?)))
}

impl Message {
    fn read(&self, s: &mut Scratch, b: &Budget) -> Result<PromptMessage, StageError> {
        Ok(PromptMessage {
            role: self.role,
            content: s.load(&self.content, b)?,
            memo: self.memo.as_ref().map(|v| v.copy(b)).transpose()?,
            name: self.name.as_ref().map(|v| s.load(v, b)).transpose()?,
            removable: self.removable,
            attr: self.attr.as_ref().map(|items| collect(items, b, |item| s.load(item, b))).transpose()?,
            multimodals: self.multimodals.as_ref().map(|items| collect(items, b, |item| Ok(Multimodal {
                kind: item.kind,
                data: MultimodalData::Inline(s.load(&item.data, b)?),
                width: item.width, height: item.height,
                extra: copy_properties(&item.extra, b)?,
            }))).transpose()?,
            thoughts: self.thoughts.as_ref().map(|items| collect(items, b, |item| s.load(item, b))).transpose()?,
            cache_point: self.cache_point,
            extra: copy_properties(&self.extra, b)?,
        })
    }
}

struct Row {
    message: Message,
    raw_memo: Option<Value>,
    first_count: Option<u32>,
}

struct Writer {
    store: Scratch,
    rows: OwnedVec<Row>,
}

#[derive(Clone)]
pub(crate) struct ScratchRoot(Arc<Path>);

impl fmt::Debug for ScratchRoot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("ScratchRoot") }
}

impl ScratchRoot {
    pub(crate) fn new(root: &Path) -> Self { Self(root.into()) }

    pub(super) fn writer(&self, b: &Budget) -> Result<Box<dyn PreparedWriter>, StageError> {
        Ok(Box::new(Writer { store: Scratch::new(self.0.to_path_buf()), rows: OwnedVec::new(b)? }))
    }
}

impl PreparedWriter for Writer {
    fn append(&mut self, row: PromptMessage, raw_memo: Option<Value>, first_count: Option<u32>, b: &Budget) -> Result<(), StageError> {
        self.store.push(&mut self.rows, b, |s| {
            if let Some(raw) = &raw_memo { s.quota.value(raw, 0, b)?; }
            Ok(Row { message: s.message(row, b)?, raw_memo, first_count })
        })
    }

    fn finish(self: Box<Self>, b: &Budget) -> Result<Arc<dyn PreparedHistory>, StageError> {
        let Self { mut store, rows } = *self;
        store.finish(b)?;
        Ok(Arc::new(History { rows, store: Mutex::new(store) }))
    }
}

struct History {
    rows: OwnedVec<Row>,
    store: Mutex<Scratch>,
}

impl fmt::Debug for History {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedHistory").field("rows", &self.len()).finish()
    }
}

impl PreparedHistory for History {
    fn len(&self) -> usize { self.rows.as_slice().len() }

    fn meta(&self, i: usize, b: &Budget) -> Result<PreparedMeta, StageError> {
        b.check()?;
        let row = self.rows.as_slice().get(i).ok_or_else(unavailable)?;
        Ok(PreparedMeta {
            role: row.message.role,
            memo: row.message.memo.as_ref().map(|v| v.copy(b)).transpose()?,
            raw_memo: row.raw_memo.as_ref().map(|v| copy_value(v, 0, b)).transpose()?,
            first_count: row.first_count,
        })
    }

    fn row(&self, i: usize, b: &Budget) -> Result<PromptMessage, StageError> {
        b.check()?;
        let row = self.rows.as_slice().get(i).ok_or_else(unavailable)?;
        let mut store = self.store.lock().map_err(|_| unavailable())?;
        row.message.read(&mut store, b)
    }

    fn batch(&self, b: &Budget) -> Result<Box<dyn PreparedBatchWriter>, StageError> {
        let store = self.store.lock().map_err(|_| unavailable())?.sibling();
        Ok(Box::new(Batch { store, requests: OwnedVec::new(b)?, next: 0 }))
    }
}

struct Request {
    mode: Text,
    messages: OwnedVec<Message>,
    options: Value,
    collect_plugin_stream: bool,
}

struct Batch {
    store: Scratch,
    requests: OwnedVec<Request>,
    next: usize,
}

impl fmt::Debug for Batch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedBatch").field("remaining", &self.remaining()).finish()
    }
}

impl PreparedBatchWriter for Batch {
    fn push(&mut self, request: SubRequest, b: &Budget) -> Result<(), StageError> {
        let SubRequest { mode, messages, options, collect_plugin_stream } = request;
        self.store.push(&mut self.requests, b, |s| {
            s.quota.text(&mode, b)?;
            s.quota.value(&options, 0, b)?;
            let messages = s.store_items(messages, b, Scratch::message)?;
            Ok(Request { mode, messages, options, collect_plugin_stream })
        })
    }

    fn finish(mut self: Box<Self>, b: &Budget) -> Result<Box<dyn PreparedBatch>, StageError> {
        self.store.finish(b)?;
        Ok(self)
    }
}

impl PreparedBatch for Batch {
    fn remaining(&self) -> usize { self.requests.as_slice().len() - self.next }

    fn take_next(&mut self, b: &Budget) -> Result<SubRequest, StageError> {
        b.check()?;
        let request = self.requests.as_slice().get(self.next).ok_or_else(unavailable)?;
        let result = SubRequest {
            mode: request.mode.copy(b)?,
            messages: collect(&request.messages, b, |m| m.read(&mut self.store, b))?,
            options: copy_value(&request.options, 0, b)?,
            collect_plugin_stream: request.collect_plugin_stream,
        };
        self.next += 1;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn budget() -> Budget { Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap() }

    #[test]
    fn resident_and_spilled_ranges_are_exact_private_and_scoped() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let b = budget();
        let mut store = Scratch::new(root.clone());
        store.resident_limit = 3;
        let head = store.append(b"one", &b).unwrap();
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        let tail = vec![42; CHUNK + 1];
        let body = store.append(&tail, &b).unwrap();
        let last = store.append(b"three", &b).unwrap();
        store.finish(&b).unwrap();
        let directory = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        assert!(crate::app_paths::is_data_root_entry(directory.file_name().unwrap()));
        #[cfg(unix)]
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
        #[cfg(windows)]
        {
            let file = fs::read_dir(&directory).unwrap().next().unwrap().unwrap();
            assert!(File::open(file.path()).is_err());
        }
        assert_eq!(store.read(last, &b).unwrap().0, b"three");
        assert_eq!(store.read(head, &b).unwrap().0, b"one");
        assert_eq!(store.read(body, &b).unwrap().0, tail);
        assert_eq!(store.read(last.slice(1, 2).unwrap(), &b).unwrap().0, b"hr");
        assert!(last.slice(2, 4).is_none() && last.slice(usize::MAX, 2).is_none());
        drop(store);
        assert_eq!(b.owned_bytes(), Budget::context_bytes());
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    }

    #[test]
    fn occupied_space_counts_across_waiting_batches_and_is_released() {
        let mut limits = PREPARATION_LIMITS;
        limits.max_owned_bytes = CHUNK + Budget::context_bytes() + 7;
        let b = Budget::new(limits, Arc::default()).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let mut history = Scratch::new(temp.path().canonicalize().unwrap());
        history.resident_limit = 0;
        history.append(&vec![0; Budget::context_bytes() + 6], &b).unwrap();
        history.finish(&b).unwrap();
        let mut waiting = history.sibling();
        waiting.resident_limit = 4;
        assert!(matches!(waiting.append(b"body", &b), Err(StageError::Limit(_))));
        drop(history);
        let mut next = waiting.sibling();
        let body = next.append(b"body", &b).unwrap();
        next.finish(&b).unwrap();
        assert_eq!(next.read(body, &b).unwrap().0, b"body");
    }

    #[test]
    fn a_late_metadata_limit_rejects_the_whole_prepared_sequence() {
        let mut limits = PREPARATION_LIMITS;
        limits.max_owned_bytes = Budget::context_bytes() + size_of::<Row>() * 2;
        let b = Budget::new(limits, Arc::default()).unwrap();
        let mut writer = ScratchRoot::new(Path::new("")).writer(&b).unwrap();
        let row = || PromptMessage::new(Role::User, text("test", &b));
        writer.append(row(), None, Some(1), &b).unwrap();
        assert!(matches!(writer.append(row(), None, Some(1), &b), Err(StageError::Limit(_))));
        assert!(writer.finish(&b).is_err());
    }

    #[test]
    fn cancelled_or_unavailable_storage_never_returns_a_partial_range() {
        let cancel = Arc::new(AtomicBool::new(false));
        let b = Budget::new(PREPARATION_LIMITS, cancel.clone()).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let mut store = Scratch::new(root.join("private-missing"));
        store.resident_limit = 3;
        store.append(b"one", &b).unwrap();
        let error = store.append(b"secret", &b).err().unwrap();
        assert!(matches!(error, StageError::Invalid(ref name) if name == "prepared-history-storage"));
        assert!(store.finish(&b).is_err());
        let mut store = Scratch::new(root);
        store.resident_limit = 0;
        let handle = store.append(b"message", &b).unwrap();
        store.finish(&b).unwrap();
        store.spill.as_ref().unwrap().0.get_ref().set_len(3).unwrap();
        assert!(store.read(handle, &b).is_err());
        cancel.store(true, Ordering::Relaxed);
        assert!(matches!(store.read(handle, &b), Err(StageError::Cancelled)));
    }

    #[test]
    fn flush_failure_prevents_publication() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let b = budget();
        let mut store = Scratch::new(root.clone());
        store.resident_limit = 0;
        let handle = store.append(b"unpublished", &b).unwrap();
        let read_only = root.join("read-only");
        File::create(&read_only).unwrap();
        *store.spill.as_mut().unwrap().0.get_mut() = File::open(read_only).unwrap();
        assert!(matches!(store.finish(&b), Err(StageError::Invalid(_))));
        assert!(store.read(handle, &b).is_err());
    }

    fn text(value: &str, b: &Budget) -> Text { Text::from_str(value, b).unwrap() }

    #[test]
    fn prepared_rows_keep_exact_fields_through_overflow() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let mut limits = PREPARATION_LIMITS;
        limits.max_text_units = 6000;
        let b = Budget::new(limits, Arc::default()).unwrap();
        let mut store = Scratch::new(root.clone());
        store.resident_limit = 4096;
        let mut writer = Box::new(Writer { store, rows: OwnedVec::new(&b).unwrap() });
        let mut units = vec![0x61; 4099];
        units[2047] = 0xd800;
        units[4098] = 0xdc00;
        let mut row = PromptMessage::new(Role::Other, Text::from_units(&units, &b).unwrap());
        row.name = Some(text("", &b));
        row.memo = Some(text("private-memo", &b));
        row.removable = Some(false);
        row.cache_point = Some(true);
        row.attr = Some(Vec::new());
        row.thoughts = Some(vec![text("one", &b), text("둘", &b)]);
        row.extra = vec![(text("role", &b), Value::Text(text("custom", &b))), (text("absent", &b), Value::Undefined)];
        row.multimodals = Some(vec![Multimodal {
            kind: MultimodalKind::Signature,
            data: MultimodalData::Inline(Text::from_file("a".repeat(7000), &b).unwrap()),
            width: Some(-0.0),
            height: Some(f64::from_bits(0x7ff8_0000_0000_0001)),
            extra: vec![(text("extension", &b), Value::Null)],
        }]);
        writer.append(row, Some(Value::Bool(false)), Some(0), &b).unwrap();
        writer.append(PromptMessage::new(Role::System, text("tail", &b)), Some(Value::Undefined), None, &b).unwrap();
        let history = writer.finish(&b).unwrap();
        assert_eq!(history.len(), 2);
        assert!(!format!("{history:?}").contains("private-memo"));
        assert!(history.row(2, &b).is_err());
        let meta = history.meta(1, &b).unwrap();
        assert!(meta.first_count.is_none() && meta.memo.is_none() && matches!(meta.raw_memo, Some(Value::Undefined)));
        let meta = history.meta(0, &b).unwrap();
        assert!(matches!(meta.raw_memo, Some(Value::Bool(false))));
        assert_eq!(meta.first_count, Some(0));
        assert_eq!(meta.role, Role::Other);
        assert_eq!(meta.memo.unwrap().as_unicode(), Some("private-memo"));
        let row = history.row(0, &b).unwrap();
        assert_eq!(row.content.units().collect::<Vec<_>>(), units);
        assert_eq!(row.name.unwrap().as_unicode(), Some(""));
        assert_eq!(row.memo.unwrap().as_unicode(), Some("private-memo"));
        assert_eq!((row.removable, row.cache_point), (Some(false), Some(true)));
        assert!(row.attr.unwrap().is_empty());
        let thoughts = row.thoughts.unwrap();
        assert_eq!(thoughts.iter().map(Text::as_unicode).collect::<Vec<_>>(), [Some("one"), Some("둘")]);
        assert!(matches!(&row.extra[0].1, Value::Text(role) if role.as_unicode() == Some("custom")));
        assert_eq!(row.extra[1].0.as_unicode(), Some("absent"));
        assert!(matches!(row.extra[1].1, Value::Undefined));
        let media = row.multimodals.unwrap().pop().unwrap();
        assert_eq!(media.kind, MultimodalKind::Signature);
        assert_eq!(media.width.unwrap().to_bits(), (-0.0f64).to_bits());
        assert_eq!(media.height.unwrap().to_bits(), 0x7ff8_0000_0000_0001);
        assert!(matches!(media.extra[0].1, Value::Null));
        let MultimodalData::Inline(data) = media.data;
        assert_eq!(data.as_unicode().unwrap(), "a".repeat(7000));
    }

    #[test]
    fn metadata_does_not_read_or_charge_for_the_body() {
        let temp = tempfile::tempdir().unwrap();
        let b = budget();
        let mut store = Scratch::new(temp.path().canonicalize().unwrap());
        store.resident_limit = 0;
        let mut writer = Writer { store, rows: OwnedVec::new(&b).unwrap() };
        let mut row = PromptMessage::new(Role::User, text("body", &b));
        row.memo = Some(text("id", &b));
        writer.append(row, Some(Value::Number(-0.0)), Some(4), &b).unwrap();
        writer.store.finish(&b).unwrap();
        let history = History { store: Mutex::new(writer.store), rows: writer.rows };
        let mut limits = PREPARATION_LIMITS;
        limits.max_text_units = 3;
        let smaller = Budget::new(limits, Arc::default()).unwrap();
        assert!(matches!(history.row(0, &smaller), Err(StageError::Limit(ref name)) if name == "text-units"));
        history.store.lock().unwrap().spill.as_ref().unwrap().0.get_ref().set_len(0).unwrap();
        let meta = history.meta(0, &smaller).unwrap();
        assert_eq!(meta.memo.unwrap().as_unicode(), Some("id"));
        assert!(matches!(meta.raw_memo, Some(Value::Number(n)) if n.is_sign_negative()));
        assert!(history.row(0, &b).is_err());
    }

    #[test]
    fn small_requests_need_no_file_and_a_failed_take_does_not_advance() {
        let b = budget();
        let root = ScratchRoot::new(Path::new("private-root"));
        assert!(!format!("{root:?}").contains("private-root"));
        let writer = root.writer(&b).unwrap();
        let history = writer.finish(&b).unwrap();
        let mut batch = history.batch(&b).unwrap();
        for name in ["first", "second"] {
            let mut options = Value::Object(OwnedVec::new(&b).unwrap());
            options.define(text("optional", &b), Value::Undefined, &b).unwrap();
            let mut row = PromptMessage::new(Role::Assistant, text(name, &b));
            row.thoughts = Some(vec![text("private", &b)]);
            batch.push(SubRequest {
                mode: text("memory", &b), messages: vec![row], options, collect_plugin_stream: true,
            }, &b).unwrap();
        }
        let mut batch = batch.finish(&b).unwrap();
        drop(history);
        let mut limits = PREPARATION_LIMITS;
        limits.max_owned_bytes = Budget::context_bytes() + 2;
        let short = Budget::new(limits, Arc::default()).unwrap();
        assert!(matches!(batch.take_next(&short), Err(StageError::Limit(_))));
        assert_eq!(batch.remaining(), 2);
        assert!(!format!("{batch:?}").contains("private"));
        for name in ["first", "second"] {
            let request = batch.take_next(&b).unwrap();
            assert_eq!(request.mode.as_unicode(), Some("memory"));
            assert!(request.collect_plugin_stream);
            assert!(matches!(request.options.get(b"optional", &b).unwrap(), Some(Value::Undefined)));
            let row = &request.messages[0];
            assert_eq!(row.content.as_unicode(), Some(name));
            assert_eq!(row.thoughts.as_ref().unwrap()[0].as_unicode(), Some("private"));
        }
        assert_eq!(batch.remaining(), 0);
        assert!(batch.take_next(&b).is_err());
    }

    #[test]
    fn a_short_spilled_request_preserves_the_previous_take_and_waiting_count() {
        let temp = tempfile::tempdir().unwrap();
        let b = budget();
        let mut store = Scratch::new(temp.path().canonicalize().unwrap());
        store.resident_limit = 0;
        let mut batch = Batch { store, requests: OwnedVec::new(&b).unwrap(), next: 0 };
        for content in ["accepted", "missing"] {
            batch.push(SubRequest {
                mode: text("memory", &b),
                messages: vec![PromptMessage::new(Role::User, text(content, &b))],
                options: Value::Null, collect_plugin_stream: false,
            }, &b).unwrap();
        }
        batch.store.finish(&b).unwrap();
        let first = batch.take_next(&b).unwrap();
        batch.store.spill.as_ref().unwrap().0.get_ref().set_len(0).unwrap();
        assert!(matches!(batch.take_next(&b), Err(StageError::Invalid(_))));
        assert_eq!(batch.remaining(), 1);
        assert_eq!(first.messages[0].content.as_unicode(), Some("accepted"));
    }
}
