use super::run;
use super::super::{
    create_owned_directory, open_regular_file_no_follow, FinalizeOutcome, JobKind, JobState,
    NativeFileJobState,
};
use crate::asset_repository::{job_pins::collect_durable_cas_job_roots_read_only, PayloadCas};
use crate::persistent_store::{commands::PersistentStoreState, PersistentStore, WorkingSetCommit};
use crate::test_app::mock_app;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{fs, io::{Cursor, Write}, thread, time::{Duration, Instant}};
use tauri::Manager;
use zip::{write::FileOptions, CompressionMethod, ZipWriter};

const LIMIT: usize = 64;
const MODEL: &[u8] = &[11; LIMIT];
const CONFIG: &[u8] = &[22; LIMIT * 2];
const GIT: &[u8] = &[33; LIMIT];

fn archive() -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let stored = FileOptions::default().compression_method(CompressionMethod::Stored);
    zip.add_directory("onnx/", stored).unwrap();
    let entries: [(&str, &[u8]); 6] = [
        ("/onnx/model.onnx", MODEL),
        ("//vocab.json", b"old"),
        ("/vocab.json", b"superseded"),
        ("vocab.json", b"current"),
        ("../voice.gitattributes", GIT),
        ("unused.bin", &[44; LIMIT]),
    ];
    for (name, bytes) in entries {
        zip.start_file(name, stored).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.start_file("config.json", stored.compression_method(CompressionMethod::Deflated)).unwrap();
    zip.write_all(CONFIG).unwrap();
    zip.finish().unwrap().into_inner()
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Action { Publish, Cancel, Conflict, Replaced, ChangedLength, Malformed }

fn import(action: Action) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let state = NativeFileJobState::initialize(root.join("native-jobs"));
    let mut store = PersistentStore::open(root).unwrap();
    let stage = store.replace_begin().unwrap().staging_id;
    store.replace_put_root(&stage, &json!({"username":"Synthetic"})).unwrap();
    store.replace_add_characters(&stage, &[
        json!({"type":"character","chaId":"other","name":"Unrelated","chats":[]}),
        json!({"type":"character","chaId":"target","name":"Selected","ttsMode":"vits",
            "vits":{"name":"Previous.zip","id":"original","files":{}},
            "chatPage":0,"chats":[{"id":"chat","name":"Existing","message":[]}]}),
    ]).unwrap();
    let revision = store.replace_commit(&stage, Some(0)).unwrap().revision;
    let mut expected = store.materialize(None).unwrap();
    let generation = store.library_identity().unwrap();
    let mut writer = PersistentStore::open(root).unwrap();
    let mut expected_revision = revision;
    let mut replacement = store.read_character("target", None).unwrap().unwrap().value;
    if action == Action::Replaced {
        replacement["vits"] = json!({"name":"Concurrent.zip","id":"newer","files":{}});
        expected["characters"][1]["vits"] = replacement["vits"].clone();
    }
    let app = mock_app();
    app.manage(PersistentStoreState::with_test_store(store));
    let epoch = app.state::<PersistentStoreState>().renderer_dispatch_epoch().unwrap();
    let path = root.join("selected.zip");
    let mut bytes = archive();
    if action == Action::Malformed { bytes.truncate(bytes.len() - 22); }
    fs::write(&path, &bytes).unwrap();
    let mut source = open_regular_file_no_follow(&path).unwrap();
    if action == Action::ChangedLength { source.total_bytes += 1; }
    let job = state.registry.create(JobKind::ImportVitsModel).unwrap();
    let owned = create_owned_directory(&state.root.join("jobs"), &job.id()).unwrap();
    let handle = app.handle();
    let result = thread::scope(|scope| {
        let worker = scope.spawn(|| run(source, "Voice.zip", revision, &generation, "target",
            epoch, handle, &owned, &job, LIMIT as u64));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !worker.is_finished() && job.status().state != JobState::WaitingForInput
            && Instant::now() < deadline {
            thread::yield_now();
        }
        let ready = job.status().state == JobState::WaitingForInput;
        let invalid = matches!(action, Action::ChangedLength | Action::Malformed);
        let grant = match action {
            Action::Conflict => revision - 1,
            Action::Replaced if ready => {
                let saved = writer.commit(&WorkingSetCommit {
                    expected_revision: revision, character: Some(replacement), ..Default::default()
                });
                if saved.is_err() { let _ = job.request_cancel(); }
                expected_revision = saved.unwrap().revision;
                expected_revision
            }
            _ => revision,
        };
        let granted = ready && !invalid && action != Action::Cancel
            && job.request_finalize(Some(grant)) == Ok(FinalizeOutcome::Requested);
        if !granted && !worker.is_finished() { let _ = job.request_cancel(); }
        let result = worker.join().unwrap();
        assert_eq!(ready, !invalid, "{action:?}: {result:?}");
        assert_eq!(granted, ready && action != Action::Cancel);
        result
    });
    drop(writer);
    drop(app);
    let reopened = PersistentStore::open(root).unwrap();
    let actual = reopened.materialize(None).unwrap();
    let pins = collect_durable_cas_job_roots_read_only(root);
    assert!(pins.object_hashes.is_empty() && pins.blockers.is_empty());
    if action != Action::Publish {
        assert_eq!(result.as_ref().err().map(|error| error.code.as_str()), Some(match action {
            Action::Cancel => "cancelled",
            Action::Conflict | Action::Replaced => "revision-conflict",
            Action::ChangedLength => "invalid-source",
            Action::Malformed => "invalid-input",
            Action::Publish => unreachable!(),
        }), "{action:?}");
        assert_eq!(reopened.revision().unwrap(), expected_revision);
        assert_eq!(actual, expected);
        assert!(reopened.list_asset_aliases(None).unwrap().value.is_empty());
        return;
    }

    let summary = result.unwrap();
    assert_eq!(summary.source_sha256, hex::encode(Sha256::digest(&bytes)));
    assert_eq!(summary.revision, revision + 1);
    assert_eq!(reopened.revision().unwrap(), summary.revision);
    let id = actual["characters"][1]["vits"]["id"].as_str().unwrap();
    let uuid = uuid::Uuid::parse_str(id).unwrap();
    assert_eq!(uuid.get_version_num(), 4);
    assert_eq!(id, uuid.simple().to_string());
    let mut files = json!({});
    let cas = PayloadCas::new(root).unwrap();
    let included: [(&str, &[u8]); 6] = [
        ("onnx/model.onnx", MODEL), ("onnx/", b""), ("/vocab.json", b"old"),
        ("vocab.json", b"current"), ("../voice.gitattributes", GIT), ("config.json", CONFIG),
    ];
    for (name, contents) in included {
        let hash = hex::encode(Sha256::digest(contents));
        let key = format!("assets/{hash}.png");
        let alias = reopened.read_asset_alias("asset", &key, None).unwrap().unwrap().value;
        assert_eq!(alias.object_hash.as_ref(), Some(&hash));
        assert_eq!(alias.name, format!("{hash}.png"));
        assert_eq!(alias.ext, "png");
        assert_eq!(alias.mime, "");
        assert_eq!(alias.size, contents.len() as i64);
        assert_eq!(cas.read_object(&hash).unwrap().unwrap(), contents);
        files[name] = json!(key);
    }
    expected["characters"][1]["vits"] = json!({"name":"Voice.zip","id":id,"files":files});
    assert_eq!(actual, expected);
    let excluded = format!("assets/{}.png", hex::encode(Sha256::digest([44; LIMIT])));
    assert!(reopened.read_asset_alias("asset", &excluded, None).unwrap().is_none());
}

#[test]
fn vits_model_and_aliases_survive_reopen() {
    import(Action::Publish);
}

#[test]
fn vits_invalid_source_keeps_previous_model() {
    import(Action::ChangedLength);
    import(Action::Malformed);
}

#[test]
fn vits_conflict_and_cancel_discard_prepared_files() {
    import(Action::Conflict);
    import(Action::Replaced);
    import(Action::Cancel);
}
