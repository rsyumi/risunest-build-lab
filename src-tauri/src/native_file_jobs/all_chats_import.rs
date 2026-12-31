use super::error::{cancelled, io_error, job_error};
use super::restore::{pocket_features, RESTORE_RECORD_BYTES};
use super::{
    native_store_error, JobControl, JobKind, JobPhase, JobProgress, JobResultSummary, JobStage, JobState,
    NativeFileJobState, NativeJobError, OpenedJobSource, SourceFingerprintKind,
};
use crate::persistent_store::{
    all_chats_import::StagedChats, commands::PersistentStoreState, StoreError, StoreResult,
};
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::{json, value::RawValue, Map, Value};
use crate::import_export_jobs::MAX_CONTENT_METADATA_BYTES;
use risunest_regex::replacement::{substitute_str, tokenize, Token};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
    time::Duration,
};
use tauri::{AppHandle, Manager, State};

pub(super) const COMPATIBILITY: &str = "all-chats-compatibility";
const IO_BYTES: usize = 64 * 1024;
const MAX_CHUNK: usize = 1024 * 1024;
const PAGE_ROWS: usize = 128;
const PAGE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TavernNames {
    user_name: String,
    character_name: String,
}

pub(super) fn run<R: tauri::Runtime>(
    mut source: OpenedJobSource,
    jsonl: Option<&TavernNames>,
    expected_revision: i64,
    expected_generation: &str,
    character_id: &str,
    renderer_epoch: u64,
    app: &AppHandle<R>,
    directory: &Path,
    job: &JobControl,
) -> Result<JobResultSummary, NativeJobError> {
    let store_state = app.state::<PersistentStoreState>();
    let check = || {
        if job.is_cancel_requested() {
            return Err(cancelled("All chats import cancelled"));
        }
        if store_state.renderer_dispatch_epoch().map_err(native_store_error)? != renderer_epoch {
            return Err(NativeJobError::new("revision-conflict", "The library changed during chat import"));
        }
        Ok(())
    };
    check()?;
    job.start(JobPhase::ReadingSource).map_err(|error| phase_error(&check, error))?;
    let source_bytes = source.total_bytes;
    job.set_progress(JobProgress { total_bytes: Some(source_bytes), ..Default::default() })
        .map_err(|error| phase_error(&check, error))?;
    let progress = |completed_bytes| {
        job.set_progress(JobProgress { completed_bytes, total_bytes: Some(source_bytes), ..Default::default() })
            .map_err(|error| phase_error(&check, error))
    };
    let staging = || job.set_phase(JobPhase::StagingDatabase).map_err(|error| phase_error(&check, error));
    let (stage, digest) = if let Some(names) = jsonl {
        let mut staged = StagedChats::new(directory).map_err(native_store_error)?;
        let ((), digest) = inspect_source(&mut source, &check, progress,
            |reader| stage_tavern(reader, &mut staged, job, names, MAX_CONTENT_METADATA_BYTES, &check))?;
        staging()?;
        (Some(staged), digest)
    } else {
        let (canonical, digest) = inspect_source(&mut source, &check, progress, |reader| classify(reader))?;
        staging()?;
        let stage = if let Some(layout) = canonical {
            let mut staged = StagedChats::new(directory).map_err(native_store_error)?;
            let (native, staged_digest) = inspect_source(&mut source, &check, |_| Ok(()),
                |reader| stage_canonical_chats(reader, &mut staged, layout))?;
            require_same_source(digest, staged_digest)?;
            native.then_some(staged)
        } else {
            None
        };
        (stage, digest)
    };
    let compatible = stage.is_none();
    let revision = if let Some(staged) = stage {
        let expected_revision = wait_for_finalization(job, &check)?;
        let admitted = store_state.admit_renderer_operation_dispatched_at(renderer_epoch).map_err(native_store_error)?;
        let mut store = store_state.open_admitted_native_job_store(&admitted).map_err(native_store_error)?;
        let check_store = || check().map_err(|error| StoreError::Validation { message: error.message });
        store.import_all_chats(
            &staged, character_id, expected_revision, expected_generation, &digest, check_store,
            || -> StoreResult<()> {
                check_store()?;
                job.set_phase(JobPhase::ActivatingDatabase)
                    .map_err(|message| StoreError::Validation { message })
            },
        ).map_err(|error| check().err().unwrap_or_else(|| native_store_error(error)))?.revision
    } else {
        // Freeze the exact, already-opened source bytes for the renderer's compatibility reader.
        let mut snapshot = tempfile::tempfile_in(directory).map_err(io_error)?;
        let (_, copied_digest) = inspect_source(&mut source, &check, |_| Ok(()), |mut reader| {
            io::copy(&mut reader, &mut snapshot).map_err(io_error)
        })?;
        require_same_source(digest, copied_digest)?;
        snapshot.flush().map_err(io_error)?;
        let _admitted = store_state.admit_renderer_operation_dispatched_at(renderer_epoch).map_err(native_store_error)?;
        check()?;
        job.set_phase(JobPhase::ActivatingDatabase).map_err(|error| phase_error(&check, error))?;
        job.wait_state.lock().map_err(|_| job_error("native job mutex poisoned"))?
            .all_chats_source = Some(snapshot);
        expected_revision
    };
    Ok(JobResultSummary {
        revision,
        source_bytes,
        source_sha256: hex::encode(digest),
        source_fingerprint_kind: SourceFingerprintKind::WholeFileSha256,
        character_count: u64::from(!compatible),
        preset_count: 0,
        warning_codes: if compatible { vec![COMPATIBILITY.to_owned()] } else { vec![] },
        handoff_path: None,
        publication: None,
        export_exclusions: None,
    })
}

fn tavern_too_large() -> NativeJobError {
    NativeJobError::too_large("chat", "Chat import line or message exceeds the metadata limit")
}

struct TavernPlaceholder {
    pattern: regex::Regex,
    replacement: Vec<Token>,
}

impl TavernPlaceholder {
    fn new(pattern: &str, name: &str) -> Self {
        let pattern = regex::Regex::new(pattern).expect("fixed chat placeholder pattern");
        let replacement = tokenize(&name.encode_utf16().collect::<Vec<_>>(), pattern.captures_len() - 1, false);
        Self { pattern, replacement }
    }

    fn apply(&self, text: String, limit: usize,
        check: &impl Fn() -> Result<(), NativeJobError>) -> Result<String, NativeJobError> {
        let mut out = String::new();
        let mut end = 0;
        for captures in self.pattern.captures_iter(&text) {
            check()?;
            let matched = captures.get(0).unwrap();
            let groups: Vec<_> = captures.iter().map(|group| group.map(|m| m.range())).collect();
            // A replacement containing a prefix or suffix token can amplify a small input quadratically.
            let mut bytes = out.len() + matched.start() - end;
            for token in &self.replacement {
                bytes += match token {
                    Token::Literal(units) => char::decode_utf16(units.iter().copied())
                        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER).len_utf8()).sum(),
                    Token::Match => matched.len(),
                    Token::Prefix => matched.start(),
                    Token::Suffix => text.len() - matched.end(),
                    Token::Capture(index) => captures.get(*index).map_or(0, |m| m.len()),
                    Token::Named(_) => 0,
                };
                if bytes > limit { return Err(tavern_too_large()); }
            }
            out.push_str(&text[end..matched.start()]);
            substitute_str(&self.replacement, &text, &groups, &mut out);
            end = matched.end();
        }
        if end == 0 { return Ok(text); }
        if out.len() + text.len() - end > limit { return Err(tavern_too_large()); }
        out.push_str(&text[end..]);
        Ok(out)
    }
}

#[derive(Deserialize)]
struct TavernRow<'a> {
    #[serde(default, borrow)]
    mes: Option<&'a RawValue>,
    #[serde(default, borrow)]
    is_user: Option<&'a RawValue>,
}

fn tavern_truthy(value: &RawValue) -> bool {
    match value.get() {
        "null" | "false" | "\"\"" => false,
        raw => raw.parse::<f64>() != Ok(0.0),
    }
}

fn stage_tavern(
    reader: &mut dyn BufRead, staged: &mut StagedChats, job: &JobControl, names: &TavernNames, limit: usize,
    check: &impl Fn() -> Result<(), NativeJobError>,
) -> Result<(), NativeJobError> {
    let user = TavernPlaceholder::new(r"<([Uu]ser)>|\{\{([Uu]ser)\}\}", &names.user_name);
    let character = TavernPlaceholder::new(
        r"((\{\{)|<)([Cc]har)(=[^\r\n\u{2028}\u{2029}]+)?((\}\})|>)", &names.character_name);
    staged.begin_single_chat(job.id()).map_err(native_store_error)?;
    let mut page = Vec::with_capacity(PAGE_ROWS);
    let mut page_bytes = 0;
    let mut line = Vec::new();
    for number in 1u64.. {
        check()?;
        line.clear();
        let mut limited = (&mut *reader).take(limit as u64 + 1);
        let read = limited.read_until(b'\n', &mut line).map_err(io_error)?;
        if read == 0 && number != 1 { break; }
        if line.last() == Some(&b'\n') { line.pop(); }
        if line.len() > limit { return Err(tavern_too_large()); }
        let invalid = || NativeJobError::new("invalid-input", format!("Invalid chat import JSONL at line {number}"));
        let text = String::from_utf8_lossy(&line);
        if text.len() > limit { return Err(tavern_too_large()); }
        // The first record is always metadata. Other records need only a truthy mes, not a name.
        if number == 1 || !text.trim_start().starts_with('{') {
            let raw: &RawValue = serde_json::from_str(&text).map_err(|_| invalid())?;
            if raw.get() == "null" { return Err(invalid()); }
            continue;
        }
        let row: TavernRow = serde_json::from_str(&text).map_err(|_| invalid())?;
        let Some(message) = row.mes.filter(|value| tavern_truthy(value)) else { continue };
        let message = match serde_json::from_str::<String>(message.get()) {
            Ok(text) => text,
            // JSON permits escaped isolated UTF-16 units. Replace them at the native save boundary.
            Err(_) if message.get().starts_with('"') => {
                let budget = risunest_ir::Budget::new(super::card_mapping::MAPPING_LIMITS, job.cancellation_flag())
                    .map_err(|_| invalid())?;
                let decoded = risunest_ir::json::parse_json(message.get(), &budget)
                    .map_err(|_| check().err().unwrap_or_else(invalid))?;
                let risunest_ir::Value::Text(text) = decoded else { return Err(invalid()) };
                char::decode_utf16(text.units()).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
            }
            Err(_) => return Err(invalid()),
        };
        let data = character.apply(user.apply(message, limit, check)?, limit, check)?;
        if !page.is_empty() && (page.len() == PAGE_ROWS || page_bytes + data.len() > PAGE_BYTES) {
            staged.push_messages(&page).map_err(native_store_error)?;
            page.clear();
            page_bytes = 0;
        }
        page_bytes += data.len();
        let role = if row.is_user.is_some_and(tavern_truthy) { "user" } else { "char" };
        let mut message = json!({ "role": role, "chatId": uuid::Uuid::new_v4().to_string() });
        message["data"] = Value::String(data);
        page.push(message);
    }
    if page.is_empty() { return Err(NativeJobError::new("no-data", "No chat messages to import")); }
    staged.push_messages(&page).map_err(native_store_error)?;
    staged.finish_chat(json!({
        "name": "Imported Chat", "note": "", "localLore": [], "fmIndex": -1, "folderId": null
    })).map_err(native_store_error)
}

pub(super) fn wait_for_finalization(
    job: &JobControl, check: &impl Fn() -> Result<(), NativeJobError>,
) -> Result<i64, NativeJobError> {
    {
        let mut status = job.status.lock().map_err(|_| job_error("native job mutex poisoned"))?;
        check()?;
        if !status.kind.is_renderer_import() || status.state != JobState::Running ||
            status.phase != JobPhase::StagingDatabase {
            return Err(job_error("import cannot await activation"));
        }
        status.state = JobState::WaitingForInput;
        status.phase = JobPhase::AwaitingActivation;
        status.detail = Some(super::activation_detail(status.detail.as_ref(), JobStage::AwaitingActivation));
    }
    let mut wait = job.wait_state.lock().map_err(|_| job_error("native job mutex poisoned"))?;
    loop {
        check()?;
        if wait.restore_finalized {
            return wait.activation_expected_revision.ok_or_else(|| job_error("import revision is unavailable"));
        }
        // A renderer reload can discard the requester without sending a cancel command.
        (wait, _) = job.wait_changed.wait_timeout(wait, Duration::from_millis(100))
            .map_err(|_| job_error("native job mutex poisoned"))?;
    }
}

fn phase_error(check: &impl Fn() -> Result<(), NativeJobError>, error: String) -> NativeJobError {
    check().err().unwrap_or_else(|| job_error(error))
}

fn require_same_source(first: [u8; 32], second: [u8; 32]) -> Result<(), NativeJobError> {
    if first != second {
        return Err(NativeJobError::new("invalid-source", "Chat source changed while reading"));
    }
    Ok(())
}

fn inspect_source<T>(
    source: &mut OpenedJobSource,
    check: &impl Fn() -> Result<(), NativeJobError>,
    progress: impl Fn(u64) -> Result<(), NativeJobError>,
    inspect: impl FnOnce(&mut dyn BufRead) -> Result<T, NativeJobError>,
) -> Result<(T, [u8; 32]), NativeJobError> {
    check()?;
    source.file.seek(SeekFrom::Start(0)).map_err(io_error)?;
    let mut digest = Sha256::new();
    let mut length = 0u64;
    let mut source_error = None;
    let mut keyed_read = |buffer: &mut [u8]| {
        let result = (|| {
            check()?;
            let size = source.file.read(buffer).map_err(io_error)?;
            length = length.checked_add(size as u64)
                .ok_or_else(|| NativeJobError::new("invalid-source", "Chat source length overflow"))?;
            if length > source.total_bytes {
                return Err(NativeJobError::new("invalid-source", "Chat source length changed"));
            }
            digest.update(&buffer[..size]);
            if size != 0 {
                progress(length)?;
            }
            Ok(size)
        })();
        result.map_err(|error| {
            source_error = Some(error);
            io::Error::other("Chat source read failed")
        })
    };
    struct ObservedRead<F>(F);
    impl<F: FnMut(&mut [u8]) -> io::Result<usize>> Read for ObservedRead<F> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> { (self.0)(buffer) }
    }
    let outcome = inspect(&mut BufReader::with_capacity(IO_BYTES, ObservedRead(&mut keyed_read)));
    if let Some(error) = source_error { return Err(error); }
    let value = outcome?;
    if length != source.total_bytes {
        return Err(NativeJobError::new("invalid-source", "Chat source length changed"));
    }
    Ok((value, digest.finalize().into()))
}

fn invalid_json(error: serde_json::Error) -> NativeJobError {
    NativeJobError::new("invalid-input", format!(
        "Invalid chat import JSON at line {}, column {}", error.line(), error.column()))
}

#[derive(Deserialize)]
struct Header {
    #[serde(rename = "type", default)]
    kind: Value,
    #[serde(default)]
    ver: Value,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ChatLayout {
    Collection,
    Single,
}

fn classify(reader: &mut dyn Read) -> Result<Option<ChatLayout>, NativeJobError> {
    let header: Header = serde_json::from_reader(reader).map_err(invalid_json)?;
    Ok(match (header.kind.as_str(), header.ver.as_f64()) {
        (Some("risuAllChats"), Some(2.0)) => Some(ChatLayout::Collection),
        (Some("risuChat"), Some(2.0)) => Some(ChatLayout::Single),
        _ => None,
    })
}

struct ImportStage<'a> {
    stage: &'a mut StagedChats,
    error: Option<NativeJobError>,
    fallback_on_error: bool,
    record_limit: u64,
}

impl ImportStage<'_> {
    fn persist<T, E: de::Error>(&mut self, write: impl FnOnce(&mut StagedChats) -> StoreResult<T>) -> Result<T, E> {
        write(self.stage).map_err(|error| {
            self.error = Some(native_store_error(error));
            E::custom("Could not stage chat import")
        })
    }
}

#[cfg(test)]
pub(crate) fn stage_canonical_all_chats(reader: impl Read, stage: &mut StagedChats) -> Result<bool, NativeJobError> {
    stage_canonical_chats(reader, stage, ChatLayout::Collection)
}

#[cfg(test)]
pub(crate) fn stage_canonical_single_chat(reader: impl Read, stage: &mut StagedChats) -> Result<bool, NativeJobError> {
    stage_canonical_chats(reader, stage, ChatLayout::Single)
}

fn stage_canonical_chats(reader: impl Read, stage: &mut StagedChats, layout: ChatLayout) -> Result<bool, NativeJobError> {
    stage_canonical_chats_with_limit(reader, stage, layout, RESTORE_RECORD_BYTES)
}

fn stage_canonical_chats_with_limit(
    mut reader: impl Read, stage: &mut StagedChats, layout: ChatLayout, record_limit: u64,
) -> Result<bool, NativeJobError> {
    let mut state = ImportStage { stage, error: None, fallback_on_error: layout == ChatLayout::Single, record_limit };
    let body = {
        let mut deserializer = serde_json::Deserializer::from_reader(&mut reader);
        let body = Envelope(&mut state).deserialize(&mut deserializer);
        if body.is_ok() {
            deserializer.end().map_err(invalid_json)?;
        }
        body
    };
    if let Some(error) = state.error { return Err(error); }
    if state.fallback_on_error && body.as_ref().is_err_and(|error| !error.is_io()) {
        // Classification checked the JSON syntax. Let the existing importer handle values outside
        // the native writer's output after the worker verifies the complete source fingerprint.
        io::copy(&mut reader, &mut io::sink()).map_err(io_error)?;
        return Ok(false);
    }
    body.map_err(invalid_json)?;
    Ok(true)
}

struct Envelope<'a, 'b>(&'a mut ImportStage<'b>);
struct Chats<'a, 'b>(&'a mut ImportStage<'b>);
struct Chat<'a, 'b>(&'a mut ImportStage<'b>);
struct Messages<'a, 'b>(&'a mut ImportStage<'b>, &'a str);
struct Folders<'a, 'b>(&'a mut ImportStage<'b>);

macro_rules! seed {
    ($type:ident, $deserialize:ident) => {
        impl<'de> DeserializeSeed<'de> for $type<'_, '_> {
            type Value = ();
            fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
                deserializer.$deserialize(self)
            }
        }
    };
}

seed!(Envelope, deserialize_map);
seed!(Chats, deserialize_any);
seed!(Chat, deserialize_map);
seed!(Messages, deserialize_seq);
seed!(Folders, deserialize_any);

impl<'de> Visitor<'de> for Envelope<'_, '_> {
    type Value = ();
    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result { out.write_str("a chat import envelope") }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut data = false;
        let mut folders = false;
        while let Some(field) = map.next_key::<String>()? {
            match field.as_str() {
                "data" if !data => {
                    data = true;
                    map.next_value_seed(Chats(self.0))?;
                }
                "folders" if !folders => {
                    folders = true;
                    map.next_value_seed(Folders(self.0))?;
                }
                "data" | "folders" => return Err(de::Error::custom("Duplicate chat import field")),
                _ => { map.next_value::<IgnoredAny>()?; }
            }
        }
        if !data { return Err(de::Error::missing_field("data")); }
        Ok(())
    }
}

impl<'de> Visitor<'de> for Chats<'_, '_> {
    type Value = ();
    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result { out.write_str("a chat object or array") }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element_seed(Chat(self.0))?.is_some() {}
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<(), A::Error> {
        // An unsupported single object in an all-chats envelope still uses the compatibility reader.
        let result = Chat(self.0).visit_map(map);
        self.0.fallback_on_error |= result.is_err();
        result
    }
}

impl<'de> Visitor<'de> for Chat<'_, '_> {
    type Value = ();
    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result { out.write_str("a chat object") }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let id = self.0.persist(|stage| stage.begin_chat())?;
        let mut detail = Map::new();
        let mut messages = false;
        while let Some(field) = map.next_key::<String>()? {
            if field == "message" {
                if messages { return Err(de::Error::duplicate_field("message")); }
                messages = true;
                map.next_value_seed(Messages(self.0, &id))?;
            } else if field == "id" {
                map.next_value::<IgnoredAny>()?;
            } else {
                detail.insert(field, map.next_value()?);
            }
        }
        if !messages { return Err(de::Error::missing_field("message")); }
        if !detail.get("name").is_some_and(Value::is_string) {
            return Err(de::Error::custom("Chat requires a name"));
        }
        let mut detail = Value::Object(detail);
        pocket_features::chat(&mut detail, &id, pocket_features::Origin::External);
        self.0.persist(|stage| stage.finish_chat(detail))
    }
}

impl<'de> Visitor<'de> for Messages<'_, '_> {
    type Value = ();
    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result { out.write_str("a chat message array") }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let mut page = Vec::with_capacity(PAGE_ROWS);
        let mut page_bytes = 2u64; // Array brackets.
        let mut index = 0usize;
        while let Some(fields) = seq.next_element::<Map<String, Value>>()? {
            let mut message = Value::Object(fields);
            let bytes = pocket_features::message_with_limit(&mut message, &format!("{}:response:{index}", self.1), self.0.record_limit)
                .map_err(|_| {
                    self.0.error = Some(NativeJobError::too_large("record", "Chat message exceeds the record limit"));
                    <A::Error as de::Error>::custom("Chat message exceeds the record limit")
                })?;
            if !page.is_empty() && (page.len() == PAGE_ROWS || page_bytes + 1 + bytes > PAGE_BYTES as u64) {
                self.0.persist(|stage| stage.push_messages(&page))?;
                page.clear();
                page_bytes = 2;
            }
            page_bytes += bytes + u64::from(!page.is_empty());
            page.push(message);
            index += 1;
        }
        if !page.is_empty() {
            self.0.persist(|stage| stage.push_messages(&page))?;
        }
        Ok(())
    }
}

impl<'de> Visitor<'de> for Folders<'_, '_> {
    type Value = ();
    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result { out.write_str("an array of chat folders") }
    fn visit_unit<E: de::Error>(self) -> Result<(), E> { Ok(()) }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while let Some(folder) = seq.next_element::<Map<String, Value>>()? {
            if !folder.get("id").is_some_and(Value::is_string) {
                return Err(de::Error::custom("Chat folder requires an ID"));
            }
            self.0.persist(|stage| stage.push_folder(Value::Object(folder)))?;
        }
        Ok(())
    }
}

#[tauri::command(async)]
pub(crate) fn native_file_job_all_chats_source(
    state: State<'_, NativeFileJobState>, job_id: String, offset: u64, length: usize,
) -> Result<tauri::ipc::Response, NativeJobError> { let _command = risunest_ir::wait_span!("cmd:native_file_job_all_chats_source");
    read_compatibility_source(&state, &job_id, offset, length).map(tauri::ipc::Response::new)
}

fn read_compatibility_source(
    state: &NativeFileJobState, job_id: &str, offset: u64, length: usize,
) -> Result<Vec<u8>, NativeJobError> {
    let _operation = state.admit_cleanup_operation()?;
    let unavailable = || NativeJobError::new("invalid-state", "Chat compatibility source is unavailable");
    let job = state.registry.lookup(job_id).map_err(job_error)?.ok_or_else(unavailable)?;
    let status = job.status_summary();
    let result = status.result.filter(|result| result.warning_codes.iter().any(|code| code == COMPATIBILITY));
    if status.kind != JobKind::ImportAllChats || status.state != JobState::Succeeded {
        return Err(unavailable());
    }
    let expected = result.ok_or_else(unavailable)?.source_bytes;
    if length > MAX_CHUNK || offset.checked_add(length as u64).is_none_or(|end| end > expected) {
        return Err(NativeJobError::new("invalid-input", "Chat source range is invalid"));
    }
    let mut wait = job.wait_state.lock().map_err(|_| job_error("native job mutex poisoned"))?;
    let source: &mut File = wait.all_chats_source.as_mut().ok_or_else(unavailable)?;
    source.seek(SeekFrom::Start(offset)).map_err(io_error)?;
    let mut bytes = vec![0; length];
    source.read_exact(&mut bytes).map_err(io_error)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{persistent_store::PersistentStore, test_app::mock_app};
    use std::fs;

    #[test]
    fn classified_legacy_source_is_frozen_for_fallback_until_forget() {
        let directory = tempfile::tempdir().unwrap();
        let state = NativeFileJobState::initialize(directory.path().join("native-jobs"));
        let app = mock_app();
        app.manage(PersistentStoreState::with_test_store(PersistentStore::open(directory.path()).unwrap()));
        let epoch = app.state::<PersistentStoreState>().renderer_dispatch_epoch().unwrap();
        let path = directory.path().join("selected.json");
        for bytes in [
            &br#"{"type":"risuChat","ver":1,"data":{"name":"Legacy synthetic chat","message":[],"note":"","localLore":[]}}"#[..],
            &br#"{"type":"risuChat","ver":2,"data":[{"name":"External array","message":[]},{"message":[]}]}"#[..],
            &br#"{"type":"risuAllChats","ver":2,"data":{"name":"External object","message":false}}"#[..],
            &br#"{"type":"risuChat","ver":2,"data":{"name":"External falsy folders","message":[]},"folders":false}"#[..],
            &br#"{"type":"risuChat","ver":2,"data":{"name":"External UTF-16 note","note":"\ud800","message":[]}}"#[..],
            &br#"{"type":"risuChat","ver":2,"data":{"name":"External numeric extension","extension":1e400,"message":[]}}"#[..],
        ] {
            let job = state.registry.create(JobKind::ImportAllChats).unwrap();
            fs::write(&path, bytes).unwrap();
            let source = super::super::open_regular_file_no_follow(&path).unwrap();
            let owned = super::super::create_owned_directory(&state.root.join("jobs"), &job.id()).unwrap();
            let result = run(source, None, 0, "target-generation", "target", epoch, app.handle(), &owned, &job).unwrap();
            assert_eq!(result.warning_codes, [COMPATIBILITY]);
            assert_eq!(result.revision, 0);
            job.finish_success(result).unwrap();
            fs::write(&path, vec![b' '; bytes.len()]).unwrap();
            assert_eq!(read_compatibility_source(&state, &job.id(), 2, bytes.len() - 2).unwrap(), bytes[2..]);
            assert!(read_compatibility_source(&state, &job.id(), 0, MAX_CHUNK + 1).is_err());
            state.forget(&job.id()).unwrap();
            assert!(read_compatibility_source(&state, &job.id(), 0, 1).is_err());
            assert!(!owned.exists());
        }
    }

    #[test]
    fn canonical_v2_with_invalid_message_shape_cannot_fall_back() {
        let directory = tempfile::tempdir().unwrap();
        let bytes = br#"{"type":"risuAllChats","ver":2.0,"data":[{"name":"Synthetic","message":"invalid"}]}"#;
        assert_eq!(classify(&mut &bytes[..]).unwrap(), Some(ChatLayout::Collection));
        let mut stage = StagedChats::new(directory.path()).unwrap();
        let error = stage_canonical_all_chats(&bytes[..], &mut stage).unwrap_err();
        assert_eq!(error.code, "invalid-input");

        let external = br#"{"type":"risuAllChats","ver":2,"data":[{"name":"Synthetic","message":[{"swipes":["a","b"]}]}]}"#;
        let mut stage = StagedChats::new(directory.path()).unwrap();
        assert!(stage_canonical_all_chats(&external[..], &mut stage).unwrap());
    }

    #[test]
    fn single_chat_job_rejects_stale_cancelled_and_malformed_sources_without_publication() {
        use super::super::{CancelOutcome, FinalizeOutcome};
        use serde_json::json;
        use std::{thread, time::Instant};

        let directory = tempfile::tempdir().unwrap();
        let state = NativeFileJobState::initialize(directory.path().join("native-jobs"));
        let mut store = PersistentStore::open(directory.path()).unwrap();
        let stage = store.replace_begin().unwrap().staging_id;
        store.replace_put_root(&stage, &json!({"username":"Synthetic"})).unwrap();
        store.replace_add_characters(&stage, &[json!({
            "type":"character","chaId":"target","name":"Target","chatPage":0,
            "chats":[{"id":"active","name":"Keep selected","message":[]}]
        })]).unwrap();
        let revision = store.replace_commit(&stage, Some(0)).unwrap().revision;
        let before = store.materialize(None).unwrap();
        let generation = store.library_identity().unwrap();
        let app = mock_app();
        app.manage(PersistentStoreState::with_test_store(store));
        let app_handle = app.handle();
        let epoch = app.state::<PersistentStoreState>().renderer_dispatch_epoch().unwrap();

        let path = directory.path().join("exported-chat.json");
        let messages: Vec<_> = (0..PAGE_ROWS + 1).map(|index| json!({
            "role":"user","data":format!("Synthetic row {index}"),"chatId":format!("message-{index}"),
        })).collect();
        let valid = serde_json::to_vec(&json!({
            "type":"risuChat","ver":2.0,"data":{"id":"source","name":"Imported","message":messages}
        })).unwrap();
        let mut malformed_tail = valid.clone();
        malformed_tail.extend_from_slice(b" trailing");

        let names = Some(TavernNames { user_name: "User".into(), character_name: "Bot".into() });
        let jsonl = format!("{{}}\n{}", "{\"mes\":\"valid\"}\n".repeat(PAGE_ROWS + 1));
        let malformed_jsonl = format!("{jsonl}{{");
        for (bytes, names, expected_error) in [
            (valid.as_slice(), None, "cancelled"), (&valid, None, "revision-conflict"),
            (&malformed_tail, None, "invalid-input"),
            (jsonl.as_bytes(), names.as_ref(), "cancelled"),
            (jsonl.as_bytes(), names.as_ref(), "revision-conflict"),
            (malformed_jsonl.as_bytes(), names.as_ref(), "invalid-input"),
            (b"{}\n\n{}", names.as_ref(), "invalid-input"),
            (b"{}\n{\"mes\":true}", names.as_ref(), "invalid-input"),
            (b"{\"mes\":\"header only\"}\n{\"mes\":false}", names.as_ref(), "no-data"),
        ] {
            fs::write(&path, bytes).unwrap();
            let source = super::super::open_regular_file_no_follow(&path).unwrap();
            let job = state.registry.create(JobKind::ImportAllChats).unwrap();
            let owned = super::super::create_owned_directory(&state.root.join("jobs"), &job.id()).unwrap();
            let result = thread::scope(|scope| {
                let worker = scope.spawn(|| run(source, names, revision, &generation, "target", epoch, app_handle, &owned, &job));
                let deadline = Instant::now() + Duration::from_secs(5);
                while job.status().state != JobState::WaitingForInput
                    && !worker.is_finished() && Instant::now() < deadline {
                    thread::yield_now();
                }
                let ready = job.status().state == JobState::WaitingForInput;
                if matches!(expected_error, "invalid-input" | "no-data") {
                    if !worker.is_finished() { let _ = job.request_cancel(); }
                    let result = worker.join().unwrap();
                    assert!(!ready, "the malformed tail must fail before publication can be granted");
                    return result;
                }
                let action = if ready && expected_error == "revision-conflict" {
                    let granted = job.request_finalize(Some(revision - 1)).unwrap();
                    if granted != FinalizeOutcome::Requested { let _ = job.request_cancel(); }
                    granted == FinalizeOutcome::Requested
                } else {
                    job.request_cancel().unwrap() == CancelOutcome::Requested
                };
                let result = worker.join().unwrap();
                assert!(ready && action, "the single-chat file should await a publication grant");
                result
            });
            assert_eq!(result.as_ref().unwrap_err().code, expected_error);
            let remaining = fs::read_dir(&owned).unwrap()
                .map(|entry| entry.unwrap().file_name()).collect::<Vec<_>>();
            assert_eq!(remaining, [std::ffi::OsString::from("ownership.json")], "{expected_error}");
            super::super::cleanup_one_owned_directory(&state.root.join("jobs"), &owned, &job.id()).unwrap();
            assert!(!owned.exists(), "{expected_error}");
            super::super::finish_worker_outcome(&job, JobKind::ImportAllChats, result, vec![], Some(&state.root));
            let terminal = if expected_error == "cancelled" { JobState::Cancelled } else { JobState::Failed };
            assert_eq!(job.status().state, terminal);
            let store = PersistentStore::open(directory.path()).unwrap();
            assert_eq!(store.revision().unwrap(), revision);
            assert_eq!(store.materialize(None).unwrap(), before);
        }
    }

    #[test]
    fn jsonl_limits_one_record_and_its_expansion_before_reading_the_rest() {
        let directory = tempfile::tempdir().unwrap();
        let names = TavernNames { user_name: "P".repeat(20), character_name: "C".into() };
        let job = super::super::JobRegistry::default().create(JobKind::ImportAllChats).unwrap();
        let limit = 32;
        for row in [r#"{"mes":"abcdefghijklmnopqrstuvwxyz"}"#, r#"{"mes":"<user><user>"}"#] {
            let source = format!("{{}}\n{row}\n{{\"mes\":\"unread\"}}");
            let mut reader = source.as_bytes();
            let mut staged = StagedChats::new(directory.path()).unwrap();
            let error = stage_tavern(&mut reader, &mut staged, &job, &names,
                limit, &|| Ok(())).unwrap_err();
            assert_eq!(error.code, "payload-too-large");
            assert_eq!(reader, &source.as_bytes()[3 + (row.len() + 1).min(limit + 1)..]);
        }
    }

    #[test]
    fn jsonl_import_preserves_tavern_rows_and_previous_selection() {
        use super::super::FinalizeOutcome;
        use std::{collections::HashSet, thread, time::Instant};

        let directory = tempfile::tempdir().unwrap();
        let state = NativeFileJobState::initialize(directory.path().join("native-jobs"));
        let mut store = PersistentStore::open(directory.path()).unwrap();
        let stage = store.replace_begin().unwrap().staging_id;
        store.replace_put_root(&stage, &json!({"username":"Synthetic"})).unwrap();
        store.replace_add_characters(&stage, &[json!({
            "type":"character","chaId":"target","name":"Bot","chatPage":0,
            "chats":[{"id":"active","name":"Keep selected","message":[]}]
        })]).unwrap();
        let revision = store.replace_commit(&stage, Some(0)).unwrap().revision;
        let generation = store.library_identity().unwrap();
        let app = mock_app();
        app.manage(PersistentStoreState::with_test_store(store));
        let epoch = app.state::<PersistentStoreState>().renderer_dispatch_epoch().unwrap();
        let app_handle = app.handle();

        let names: TavernNames = serde_json::from_value(json!({
            "userName":"Persona {{char}}", "characterName":"Bot $$"
        })).unwrap();
        let mut lines = vec![
            json!({"mes":"header only"}), json!({"name":"skip"}), json!({"mes":""}),
            json!({"is_user":"false","mes":"{{User}} <user> <USER> {{Char}} <char=abc> 뒤 <char>"}),
            json!({"is_user":0,"mes":"<Char>\n{{char=one}}\n🦊","swipes":["ignored"]}),
        ];
        lines.extend((0..PAGE_ROWS).map(|index| json!({"mes":format!("row {index}")})));
        let mut bytes = lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\r\n");
        bytes.push_str("\r\n");
        bytes.push_str(r#"{"mes":"\ud800 <char> \ud83e\udd8a \udc00"}"#);
        bytes.push_str("\r\n");
        let path = directory.path().join("opaque-picker-path");
        fs::write(&path, &bytes).unwrap();
        let source = super::super::open_regular_file_no_follow(&path).unwrap();
        let job = state.registry.create(JobKind::ImportAllChats).unwrap();
        let owned = super::super::create_owned_directory(&state.root.join("jobs"), &job.id()).unwrap();
        let result = thread::scope(|scope| {
            let worker = scope.spawn(|| run(source, Some(&names), revision, &generation, "target", epoch, app_handle, &owned, &job));
            let deadline = Instant::now() + Duration::from_secs(5);
            while job.status().state != JobState::WaitingForInput && !worker.is_finished() && Instant::now() < deadline {
                thread::yield_now();
            }
            if job.status().state != JobState::WaitingForInput { let _ = job.request_cancel(); }
            else { assert_eq!(job.request_finalize(Some(revision)).unwrap(), FinalizeOutcome::Requested); }
            worker.join().unwrap().unwrap()
        });
        assert_eq!(result.revision, revision + 1);
        assert!(result.warning_codes.is_empty());
        assert_eq!(result.source_sha256, hex::encode(Sha256::digest(bytes.as_bytes())));
        job.finish_success(result).unwrap();
        let store = PersistentStore::open(directory.path()).unwrap();
        let saved = store.materialize(None).unwrap();
        let character = &saved["characters"][0];
        assert_eq!(character["chatPage"], 1);
        assert_eq!(character["chats"][1]["id"], "active");
        let mut chat = character["chats"][0].clone();
        let messages = chat.as_object_mut().unwrap().remove("message").unwrap();
        assert_eq!(chat, json!({
            "id":job.id(),"name":"Imported Chat","note":"","localLore":[],"fmIndex":-1,"folderId":null
        }));
        let rows = messages.as_array().unwrap();
        assert_eq!(rows.len(), PAGE_ROWS + 3);
        assert_eq!(rows[0]["role"], "user");
        assert_eq!(rows[0]["data"], "Persona Bot $ Persona Bot $ <USER> Bot $ Bot $");
        assert_eq!(rows[1]["role"], "char");
        assert_eq!(rows[1]["data"], "Bot $\nBot $\n🦊");
        assert_eq!(rows[PAGE_ROWS + 1]["data"], format!("row {}", PAGE_ROWS - 1));
        assert_eq!(rows.last().unwrap()["data"], "\u{fffd} Bot $ 🦊 \u{fffd}");
        let mut ids = HashSet::new();
        for row in rows {
            assert_eq!(row.as_object().unwrap().len(), 3);
            assert!(ids.insert(uuid::Uuid::parse_str(row["chatId"].as_str().unwrap()).unwrap()));
        }
    }

    #[test]
    fn cancellation_during_late_activation_prevents_authorized_chat_import() {
        use super::super::{CancelOutcome, FinalizeOutcome, JobRegistry};
        use std::{sync::mpsc, thread, time::Instant};

        let registry = JobRegistry::default();
        let job = registry.create(JobKind::ImportAllChats).unwrap();
        job.start(JobPhase::ReadingSource).unwrap();
        job.set_phase(JobPhase::StagingDatabase).unwrap();
        let (authorized, received) = mpsc::sync_channel(0);
        let (resume, resumed) = mpsc::sync_channel(0);
        thread::scope(|scope| {
            let job = &job;
            scope.spawn(move || {
                let check = || {
                    if job.is_cancel_requested() { Err(cancelled("synthetic cancellation")) } else { Ok(()) }
                };
                let revision = wait_for_finalization(&job, &check).unwrap();
                authorized.send(revision).unwrap();
                resumed.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(job.set_phase(JobPhase::ActivatingDatabase).is_err());
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while job.status().state != JobState::WaitingForInput {
                assert!(Instant::now() < deadline, "chat import did not await activation");
                thread::yield_now();
            }
            assert_eq!(job.request_finalize(Some(4)).unwrap(), FinalizeOutcome::Requested);
            assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), 4);
            assert_eq!(job.request_finalize(Some(5)).unwrap(), FinalizeOutcome::AlreadyRequested);
            assert_eq!(job.request_cancel().unwrap(), CancelOutcome::Requested);
            resume.send(()).unwrap();
        });
    }

    #[test]
    fn cancelling_unacknowledged_import_prevents_delayed_start() {
        use super::super::{CancelOutcome, JobRegistry};
        let registry = JobRegistry::default();
        let id = uuid::Uuid::new_v4().to_string();
        assert_eq!(registry.cancel_import_start(&id).unwrap(), CancelOutcome::Missing);
        assert!(registry.create_with_id(id.clone(), JobKind::ImportAllChats, Some(0), vec![], false).is_err());
        assert!(registry.lookup(&id).unwrap().is_none());
    }

    fn import_v2_and_reopen(envelope: Value) -> Value {
        use super::super::FinalizeOutcome;
        use serde_json::json;
        use std::{thread, time::Instant};

        let directory = tempfile::tempdir().unwrap();
        let state = NativeFileJobState::initialize(directory.path().join("native-jobs"));
        let mut store = PersistentStore::open(directory.path()).unwrap();
        let stage = store.replace_begin().unwrap().staging_id;
        store.replace_put_root(&stage, &json!({"username":"Synthetic"})).unwrap();
        store.replace_add_characters(&stage, &[json!({
            "type":"character","chaId":"target","name":"Target","chatPage":0,
            "chatFolders":[{"id":"shared","name":"Original"}],
            "chats":[{"id":"active","name":"Keep selected","message":[]}]
        })]).unwrap();
        let revision = store.replace_commit(&stage, Some(0)).unwrap().revision;
        let generation = store.library_identity().unwrap();
        let app = mock_app();
        app.manage(PersistentStoreState::with_test_store(store));
        let epoch = app.state::<PersistentStoreState>().renderer_dispatch_epoch().unwrap();
        let app_handle = app.handle();
        let path = directory.path().join("external.json");
        fs::write(&path, serde_json::to_vec(&envelope).unwrap()).unwrap();
        let source = super::super::open_regular_file_no_follow(&path).unwrap();
        let job = state.registry.create(JobKind::ImportAllChats).unwrap();
        let owned = super::super::create_owned_directory(&state.root.join("jobs"), &job.id()).unwrap();
        let result = thread::scope(|scope| {
            let worker = scope.spawn(|| run(source, None, revision, &generation, "target", epoch, app_handle, &owned, &job));
            let deadline = Instant::now() + Duration::from_secs(5);
            while job.status().state != JobState::WaitingForInput && !worker.is_finished() && Instant::now() < deadline {
                thread::yield_now();
            }
            let granted = job.status().state == JobState::WaitingForInput
                && job.request_finalize(Some(revision)).unwrap() == FinalizeOutcome::Requested;
            if !granted { let _ = job.request_cancel(); }
            let result = worker.join().unwrap().unwrap();
            assert!(granted, "a supported v2 import must wait for activation");
            result
        });
        assert_eq!(result.revision, revision + 1);
        assert!(result.warning_codes.is_empty());
        job.finish_success(result).unwrap();
        assert_eq!(read_compatibility_source(&state, &job.id(), 0, 1).unwrap_err().code, "invalid-state");
        drop(app);

        let reopened = PersistentStore::open(directory.path()).unwrap();
        assert_eq!(reopened.revision().unwrap(), revision + 1);
        let mut saved = reopened.materialize(None).unwrap();
        saved["characters"][0].take()
    }

    #[test]
    fn v2_chat_array_keys_swipes_to_the_imported_chat_across_pages() {
        use serde_json::json;

        let fixtures: Value = serde_json::from_str(include_str!(
            "../../../src/ts/drive/fixtures/pocket-features.json"
        )).unwrap();
        let swipe = &fixtures[0];
        let mut messages = vec![json!({"role":"user","data":"Question"}); PAGE_ROWS];
        messages.push(json!({"role":"char","swipes":["first","second"],"swipeId":1,"category":"scene"}));
        let saved = import_v2_and_reopen(json!({
            "type":"risuChat","ver":2,"folders":[{"id":"shared","name":"Incoming"}],
            "data":[
                {"id":"first","name":"Bound","message":[swipe["input"]],
                    "bindedBotPreset":"external","promptPresetId":"native-preset"},
                {"message":messages,"name":"Paged","folderId":"shared","id":"active"}
            ]
        }));
        assert_eq!(saved["chatPage"], 2);
        assert_eq!(saved["chats"][2]["id"], "active");
        assert_eq!(saved["chats"][0]["message"][0], swipe["expected"]);
        let chat = &saved["chats"][1];
        let id = chat["id"].as_str().unwrap();
        assert!(uuid::Uuid::parse_str(id).is_ok());
        assert_ne!(chat["id"], saved["chats"][0]["id"]);
        assert!(uuid::Uuid::parse_str(chat["folderId"].as_str().unwrap()).is_ok());
        assert_eq!(chat["folderId"], saved["chatFolders"][1]["id"]);
        let row = &chat["message"][PAGE_ROWS];
        let group = format!("{id}:response:{PAGE_ROWS}");
        assert_eq!(row["chatId"], group);
        assert_eq!(row["data"], "second");
        assert_eq!(row["responseVariants"], json!({
            "groupId":group, "selectedId":format!("{group}:1"),
            "candidates":[
                {"id":format!("{group}:0"),"messages":[{"role":"char","data":"first","category":"scene"}]},
                {"id":format!("{group}:1"),"messages":[{"role":"char","data":"second","category":"scene"}]}
            ]
        }));
        assert_eq!(saved["chats"][0]["promptPresetId"], "native-preset");
        assert!(saved["chats"][0].get("bindedBotPreset").is_none());
    }

    #[test]
    fn v2_all_chats_object_keeps_native_variants_and_normalizes_bindings() {
        use serde_json::json;

        let native = json!({
            "role":"char","chatId":"native","data":"edited","swipes":["old"],"swipeId":0,
            "responseVariants":{"groupId":"native","selectedId":"chosen","candidates":[
                {"id":"chosen","messages":[{"role":"char","data":"edited"}]}
            ]}
        });
        let saved = import_v2_and_reopen(json!({
            "type":"risuAllChats","ver":2,"data":{
                "name":"External","bindedBotPreset":"external-preset","bindedPersona":"persona",
                "savedToggleValues":{"toggle_scene":"on","unknown":"skip","toggle_invalid":false},
                "message":[native]
            }
        }));
        let chat = &saved["chats"][0];
        assert_eq!(chat["promptPresetId"], "external-preset");
        assert!(chat.get("bindedBotPreset").is_none());
        assert_eq!(chat["bindedPersona"], "persona");
        assert_eq!(chat["savedToggleValues"], json!({"toggle_scene":"on"}));
        assert_eq!(chat["message"][0], native);
    }

    #[test]
    fn v2_import_rejects_swipe_expansion_over_the_message_limit() {
        use serde_json::json;

        let directory = tempfile::tempdir().unwrap();
        let limit = 4096;
        for (kind, layout) in [("risuChat", ChatLayout::Single), ("risuAllChats", ChatLayout::Collection)] {
            let chat = json!({"name":"External","message":[{
                "role":"char","data":"answer","swipes":vec!["answer"; 20],"swipeId":0,
                "extension":"x".repeat(600)
            }]});
            let data = if layout == ChatLayout::Single { chat } else { json!([chat]) };
            let bytes = serde_json::to_vec(&json!({"type":kind,"ver":2,"data":data})).unwrap();
            assert!(bytes.len() < limit as usize);
            let mut stage = StagedChats::new(directory.path()).unwrap();
            let result = stage_canonical_chats_with_limit(&bytes[..], &mut stage, layout, limit);
            assert_eq!(result.err().map(|error| error.code).as_deref(), Some("payload-too-large"), "{kind}");
        }
    }
}
