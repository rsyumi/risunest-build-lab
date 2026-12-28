use super::*;
use super::tests::wait_for_content_job;
use serde_json::json;
use tempfile::TempDir;

fn import(state: &NativeFileJobState, source: &Path) -> JobStatus {
    let started = state.spawn(NativeFileJobTask::ImportTranslatorPreset {
        display_name: source.file_name().unwrap().to_string_lossy().into_owned(),
        opened_source: Some(open_regular_file_no_follow(source).unwrap()),
        source: JobSource::DesktopPath { path: source.to_string_lossy().into_owned() },
    }, false).unwrap();
    wait_for_content_job(state, &started.job_id)
}

#[test]
fn translator_jobs_round_trip_selected_preset() {
    let directory = TempDir::new().unwrap();
    let state = NativeFileJobState::initialize(directory.path().join("native-file-jobs"));
    let source = directory.path().join("sample.risutl");
    let preset = json!({"name": "Sample", "prompt": "Hello 🌍", "maxResponse": 1024});
    for destination in [Some(source.clone()), None] {
        let started = state.spawn(NativeFileJobTask::ExportTranslatorPreset {
            destination: destination.clone(), preset: preset.clone(),
        }, true).unwrap();
        let status = wait_for_content_job(&state, &started.job_id);
        assert_eq!(status.state, JobState::Succeeded, "{status:?}");
        let result = status.result.unwrap();
        assert_eq!(result.handoff_path.is_some(), destination.is_none());
        assert!(state.forget(&started.job_id).unwrap());
        let source = destination.unwrap_or_else(|| PathBuf::from(result.handoff_path.as_ref().unwrap()));
        assert_eq!(source.extension().unwrap(), "risutl");
        assert_eq!(std::fs::metadata(&source).unwrap().len(), result.source_bytes);

        let imported = import(&state, &source);
        assert_eq!(imported.state, JobState::Succeeded, "{imported:?}");
        assert!(!serde_json::to_string(&imported).unwrap().contains("Hello"));
        assert_eq!(state.translator_preset(&imported.job_id).unwrap(), preset);
        assert!(state.translator_preset(&imported.job_id).is_err());
        assert!(state.forget(&imported.job_id).unwrap());
        if result.handoff_path.is_some() {
            assert!(cleanup_preset_handoff_path(&state.root, &source).unwrap());
            assert!(!source.exists());
        }
    }
}

#[test]
fn translator_import_rejects_invalid_container() {
    let directory = TempDir::new().unwrap();
    let state = NativeFileJobState::initialize(directory.path().join("native-file-jobs"));
    let source = directory.path().join("plain.risutl");
    std::fs::write(&source, br#"{"name":"Sample","prompt":"Hello","maxResponse":1024}"#).unwrap();
    let status = import(&state, &source);
    assert_eq!(status.state, JobState::Failed, "{status:?}");
    assert_eq!(status.error.unwrap().code, "invalid-input");
    assert!(state.translator_preset(&status.job_id).is_err());
    assert!(state.forget(&status.job_id).unwrap());
}
