use super::error::{cancelled, io_error, job_error};
use super::{
    native_store_error, JobControl, JobKind, JobPhase, JobProgress, JobResultSummary, JobStage, JobState,
    NativeFileJobState, NativeJobError, OpenedJobSource, SourceFingerprintKind,
};
use crate::persistent_store::{
    all_chats_import::StagedChats, commands::PersistentStoreState, StoreError, StoreResult,
};
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
    time::Duration,
};
use tauri::{AppHandle, Manager, State};

pub(super) const COMPATIBILITY: &str = "all-chats-compatibility";
const IO_BYTES: usize = 64 * 1024;
const MAX_CHUNK: usize = 1024 * 1024;
const PAGE_ROWS: usize = 128;
const PAGE_BYTES: usize = 1024 * 1024;

pub(super) fn run<R: tauri::Runtime>(
    mut source: OpenedJobSource,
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
    let (canonical, digest) = inspect_source(&mut source, &check, |completed_bytes| {
        job.set_progress(JobProgress { completed_bytes, total_bytes: Some(source_bytes), ..Default::default() })
            .map_err(|error| phase_error(&check, error))
    }, classify)?;
    job.set_phase(JobPhase::StagingDatabase).map_err(|error| phase_error(&check, error))?;

    let stage = if let Some(layout) = canonical {
        let mut staged = StagedChats::new(directory).map_err(native_store_error)?;
        let (native, staged_digest) = inspect_source(&mut source, &check, |_| Ok(()),
            |reader| stage_canonical_chats(reader, &mut staged, layout))?;
        require_same_source(digest, staged_digest)?;
        native.then_some(staged)
    } else {
        None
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

fn wait_for_finalization(
    job: &JobControl, check: &impl Fn() -> Result<(), NativeJobError>,
) -> Result<i64, NativeJobError> {
    {
        let mut status = job.status.lock().map_err(|_| job_error("native job mutex poisoned"))?;
        check()?;
        if status.kind != JobKind::ImportAllChats || status.state != JobState::Running ||
            status.phase != JobPhase::StagingDatabase {
            return Err(job_error("chat import cannot await activation"));
        }
        status.state = JobState::WaitingForInput;
        status.phase = JobPhase::AwaitingActivation;
        status.detail = Some(super::activation_detail(status.detail.as_ref(), JobStage::AwaitingActivation));
    }
    let mut wait = job.wait_state.lock().map_err(|_| job_error("native job mutex poisoned"))?;
    loop {
        check()?;
        if wait.restore_finalized {
            return wait.activation_expected_revision.ok_or_else(|| job_error("chat revision is unavailable"));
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
    inspect: impl FnOnce(&mut dyn Read) -> Result<T, NativeJobError>,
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
    error: Option<StoreError>,
    compatible: bool,
}

impl ImportStage<'_> {
    fn persist<E: de::Error>(&mut self, write: impl FnOnce(&mut StagedChats) -> StoreResult<()>) -> Result<(), E> {
        write(self.stage).map_err(|error| {
            self.error = Some(error);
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

fn stage_canonical_chats(mut reader: impl Read, stage: &mut StagedChats, layout: ChatLayout) -> Result<bool, NativeJobError> {
    let mut state = ImportStage { stage, error: None, compatible: false };
    let body = {
        let mut deserializer = serde_json::Deserializer::from_reader(&mut reader);
        let body = Envelope(&mut state, layout).deserialize(&mut deserializer);
        if body.is_ok() {
            deserializer.end().map_err(invalid_json)?;
        }
        body
    };
    if let Some(error) = state.error { return Err(native_store_error(error)); }
    if layout == ChatLayout::Single && body.as_ref().is_err_and(|error| !error.is_io()) {
        // Classification checked the JSON syntax. Let the existing importer handle values outside
        // the native writer's output after the worker verifies the complete source fingerprint.
        io::copy(&mut reader, &mut io::sink()).map_err(io_error)?;
        return Ok(false);
    }
    body.map_err(invalid_json)?;
    Ok(!state.compatible)
}

struct Envelope<'a, 'b>(&'a mut ImportStage<'b>, ChatLayout);
struct Chats<'a, 'b>(&'a mut ImportStage<'b>, ChatLayout);
struct Chat<'a, 'b>(&'a mut ImportStage<'b>);
struct Messages<'a, 'b>(&'a mut ImportStage<'b>);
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
                    map.next_value_seed(Chats(self.0, self.1))?;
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
        match self.1 {
            ChatLayout::Collection => while seq.next_element_seed(Chat(self.0))?.is_some() {},
            ChatLayout::Single => {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                self.0.compatible = true;
            }
        }
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        if self.1 == ChatLayout::Single {
            return Chat(self.0).visit_map(map);
        }
        // Older producers can wrap a single chat in an all-chats v2 envelope.
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        self.0.compatible = true;
        Ok(())
    }
}

impl<'de> Visitor<'de> for Chat<'_, '_> {
    type Value = ();
    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result { out.write_str("a chat object") }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        self.0.persist(|stage| stage.begin_chat())?;
        let mut detail = Map::new();
        let mut messages = false;
        while let Some(field) = map.next_key::<String>()? {
            if field == "message" {
                if messages { return Err(de::Error::duplicate_field("message")); }
                messages = true;
                map.next_value_seed(Messages(self.0))?;
            } else {
                detail.insert(field, map.next_value()?);
            }
        }
        if !messages { return Err(de::Error::missing_field("message")); }
        if !detail.get("name").is_some_and(Value::is_string) {
            return Err(de::Error::custom("Chat requires a name"));
        }
        self.0.compatible |= detail.contains_key("bindedBotPreset")
            || ["bindedPersona", "promptPresetId"].iter()
                .any(|key| detail.get(*key).is_some_and(|value| !value.is_string()))
            || detail.get("savedToggleValues").is_some_and(|value| value.as_object().is_none_or(|values|
                values.iter().any(|(key, value)| !key.starts_with("toggle_") || !value.is_string())));
        self.0.persist(|stage| stage.finish_chat(Value::Object(detail)))
    }
}

impl<'de> Visitor<'de> for Messages<'_, '_> {
    type Value = ();
    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result { out.write_str("a chat message array") }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let mut page = Vec::with_capacity(PAGE_ROWS);
        let mut page_bytes = 0usize;
        while let Some(message) = seq.next_element::<Box<serde_json::value::RawValue>>()? {
            let bytes = message.get().len();
            if !page.is_empty() && (page.len() == PAGE_ROWS || page_bytes.saturating_add(bytes) > PAGE_BYTES) {
                self.0.persist(|stage| stage.push_messages(&page))?;
                page.clear();
                page_bytes = 0;
            }
            let message: Map<String, Value> = serde_json::from_str(message.get()).map_err(de::Error::custom)?;
            self.0.compatible |= message.get("swipes").is_some_and(Value::is_array)
                && !message.contains_key("responseVariants");
            page.push(Value::Object(message));
            page_bytes = page_bytes.saturating_add(bytes);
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
) -> Result<tauri::ipc::Response, NativeJobError> {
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
            &br#"{"type":"risuChat","ver":2,"data":[{"name":"External array","message":[]}]}"#[..],
            &br#"{"type":"risuChat","ver":2,"data":{"name":"External swipes","message":[{"swipes":["synthetic"]}]}}"#[..],
            &br#"{"type":"risuChat","ver":2,"data":{"name":"External falsy folders","message":[]},"folders":false}"#[..],
            &br#"{"type":"risuChat","ver":2,"data":{"name":"External UTF-16 note","note":"\ud800","message":[]}}"#[..],
            &br#"{"type":"risuChat","ver":2,"data":{"name":"External numeric extension","extension":1e400,"message":[]}}"#[..],
        ] {
            let job = state.registry.create(JobKind::ImportAllChats).unwrap();
            fs::write(&path, bytes).unwrap();
            let source = super::super::open_regular_file_no_follow(&path).unwrap();
            let owned = super::super::create_owned_directory(&state.root.join("jobs"), &job.id()).unwrap();
            let result = run(source, 0, "target-generation", "target", epoch, app.handle(), &owned, &job).unwrap();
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
        assert!(!stage_canonical_all_chats(&external[..], &mut stage).unwrap());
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

        for (bytes, expected_error) in [
            (&valid, "cancelled"), (&valid, "revision-conflict"), (&malformed_tail, "invalid-input"),
        ] {
            fs::write(&path, bytes).unwrap();
            let source = super::super::open_regular_file_no_follow(&path).unwrap();
            let job = state.registry.create(JobKind::ImportAllChats).unwrap();
            let owned = super::super::create_owned_directory(&state.root.join("jobs"), &job.id()).unwrap();
            let result = thread::scope(|scope| {
                let worker = scope.spawn(|| run(source, revision, &generation, "target", epoch, app_handle, &owned, &job));
                let deadline = Instant::now() + Duration::from_secs(5);
                while job.status().state != JobState::WaitingForInput
                    && !worker.is_finished() && Instant::now() < deadline {
                    thread::yield_now();
                }
                let ready = job.status().state == JobState::WaitingForInput;
                if expected_error == "invalid-input" {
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
        assert_eq!(registry.cancel_all_chats_start(&id).unwrap(), CancelOutcome::Missing);
        assert!(registry.create_with_id(id.clone(), JobKind::ImportAllChats, Some(0), vec![], false).is_err());
        assert!(registry.lookup(&id).unwrap().is_none());
    }
}
