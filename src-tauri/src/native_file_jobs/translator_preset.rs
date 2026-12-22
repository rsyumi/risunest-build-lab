use super::card_mapping::{MAPPING_LIMITS, MAPPING_STACK_BYTES, MAX_MAPPED_CARD_BYTES};
use super::error::{cancelled, destination_error_with, invalid_input, io_error, job_error};
use super::{invalid_source_error, preset_codec, JobControl, JobKind, JobPhase, JobProgress,
    JobResultSummary, JobState, NativeFileJobState, NativeJobError, OpenedJobSource, SourceFingerprintKind};
use crate::persistent_store::export::destination;
use risunest_ir::{json, stage::StageError, Budget};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{fs::OpenOptions, io::{Read, Write}, path::Path};
use uuid::Uuid;

const CANCELLED: &str = "Translator preset operation cancelled";
const INVALID: &str = "Invalid translator preset file.";

fn control_error(job: &JobControl, error: String) -> NativeJobError {
    if job.is_cancel_requested() { cancelled(CANCELLED) } else { job_error(error) }
}

fn map_preset<T: Send>(
    job: &JobControl,
    transform: impl FnOnce(&Budget) -> Result<T, StageError> + Send,
) -> Result<T, NativeJobError> {
    std::thread::scope(|scope| {
        std::thread::Builder::new().name("translator-preset".into()).stack_size(MAPPING_STACK_BYTES)
            .spawn_scoped(scope, || transform(&Budget::new(MAPPING_LIMITS, job.cancellation_flag())?))
            .map_err(io_error)?.join().map_err(|_| job_error("Translator preset worker failed"))?
            .map_err(|error| match error {
                StageError::Cancelled => cancelled(CANCELLED),
                StageError::Limit(_) => invalid_input("Translator preset exceeds the size limit"),
                _ => invalid_input(INVALID),
            })
    })
}

pub(super) fn import(mut source: OpenedJobSource, job: &JobControl) -> Result<JobResultSummary, NativeJobError> {
    job.start(JobPhase::ReadingSource).map_err(|error| control_error(job, error))?;
    let total = source.total_bytes;
    if total > preset_codec::MAX_SOURCE_BYTES as u64 {
        return Err(invalid_input("Translator preset exceeds the size limit"));
    }
    let mut bytes = Vec::with_capacity(total as usize);
    let mut buffer = vec![0; 64 * 1024];
    let mut digest = Sha256::new();
    loop {
        if job.is_cancel_requested() { return Err(cancelled(CANCELLED)); }
        let read = source.file.read(&mut buffer).map_err(io_error)?;
        if read == 0 { break; }
        if bytes.len() + read > total as usize { return Err(invalid_source_error("Translator preset length changed")); }
        bytes.extend_from_slice(&buffer[..read]);
        digest.update(&buffer[..read]);
        job.set_progress(JobProgress { completed_bytes: bytes.len() as u64, total_bytes: Some(total),
            completed_items: 0, total_items: Some(1) }).map_err(|error| control_error(job, error))?;
    }
    if bytes.len() != total as usize { return Err(invalid_source_error("Translator preset length changed")); }
    let preset = map_preset(job, |budget| {
        let decoded = preset_codec::decode_translator(&bytes, budget, &|| job.is_cancel_requested())?;
        let text = json::stringify(&decoded, budget)?.ok_or_else(|| StageError::Invalid("translatorPreset".into()))?;
        let text = text.as_unicode().ok_or_else(|| StageError::Invalid("translatorPreset".into()))?;
        if text.len() > MAX_MAPPED_CARD_BYTES { return Err(StageError::Limit("translatorPresetBytes".into())); }
        serde_json::from_str(text).map_err(|_| StageError::Invalid("translatorPreset".into()))
    })?;
    drop(bytes);
    // Keep the body out of list/status and settle cancellation before the result becomes available.
    let mut status = job.status.lock().map_err(|_| job_error("Native job status mutex poisoned"))?;
    if job.is_cancel_requested() { return Err(cancelled(CANCELLED)); }
    job.wait_state.lock().map_err(|_| job_error("Native job wait mutex poisoned"))?.translator_preset = Some(preset);
    status.phase = JobPhase::FinalizingExport;
    Ok(JobResultSummary { revision: 0, source_bytes: total, source_sha256: hex::encode(digest.finalize()),
        source_fingerprint_kind: SourceFingerprintKind::WholeFileSha256, character_count: 0, preset_count: 1,
        warning_codes: vec![], handoff_path: None, publication: None, export_exclusions: None })
}

impl NativeFileJobState {
    pub(super) fn translator_preset(&self, id: &str) -> Result<Value, NativeJobError> {
        let _operation = self.admit_cleanup_operation()?;
        let unavailable = || NativeJobError::new("invalid-state", "Translator preset is unavailable");
        let job = self.registry.lookup(id).map_err(job_error)?.ok_or_else(unavailable)?;
        let status = job.status_summary();
        if status.kind != JobKind::ImportTranslatorPreset || status.state != JobState::Succeeded {
            return Err(unavailable());
        }
        let mut wait = job.wait_state.lock().map_err(|_| job_error("Native job wait mutex poisoned"))?;
        wait.translator_preset.take().ok_or_else(unavailable)
    }
}

pub(super) fn export(preset: Value, directory: &Path, handoffs: &Path, destination_path: Option<&Path>,
    job: &JobControl) -> Result<JobResultSummary, NativeJobError> {
    let control = |error| control_error(job, error);
    job.start(JobPhase::WritingExport).map_err(control)?;
    let bytes = map_preset(job, move |budget| {
        super::restore::retained_json_bytes::<serde_json::Error>(&preset, MAX_MAPPED_CARD_BYTES as u64)
            .map_err(|_| StageError::Limit("translatorPresetBytes".into()))?;
        budget.check()?;
        let text = serde_json::to_string(&preset).map_err(|_| StageError::Invalid("translatorPreset".into()))?;
        drop(preset);
        let value = json::parse_json(&text, budget)?;
        drop(text);
        preset_codec::encode_translator(&value, budget, &|| job.is_cancel_requested())
    })?;
    let source = directory.join("preset.risutl");
    {
        let mut output = OpenOptions::new().create_new(true).write(true).open(&source).map_err(io_error)?;
        for chunk in bytes.chunks(64 * 1024) {
            if job.is_cancel_requested() { return Err(cancelled(CANCELLED)); }
            output.write_all(chunk).map_err(io_error)?;
        }
        output.sync_all().map_err(io_error)?;
    }
    job.set_export_bytes(bytes.len() as u64, Some(bytes.len() as u64)).map_err(control)?;
    drop(bytes);
    job.set_phase(JobPhase::PublishingDestination).map_err(control)?;
    let (root, target, handoff_path) = match destination_path {
        Some(path) => {
            let parent = path.parent().ok_or_else(|| NativeJobError::new("invalid-destination", "Invalid translator preset destination"))?;
            if parent.canonicalize().map_err(io_error)? == handoffs.canonicalize().map_err(io_error)? {
                return Err(NativeJobError::new("invalid-destination", "Translator preset destination is reserved"));
            }
            (parent, path.to_owned(), None)
        }
        None => {
            let path = handoffs.join(format!("preset-{}.risutl", Uuid::new_v4()));
            (handoffs, path.clone(), Some(path.to_string_lossy().into_owned()))
        }
    };
    let published = destination::write_preset_destination_controlled(directory, &source, root, &target,
        || job.is_cancel_requested(), |_| {},
        || job.commit_export_publication().map_err(|_| destination::DestinationWriteError::Cancelled),
    ).map_err(|error| destination_error_with(error, "Invalid translator preset source",
        "Invalid translator preset destination", CANCELLED))?;
    Ok(JobResultSummary { revision: 0, source_bytes: published.bytes, source_sha256: published.sha256,
        source_fingerprint_kind: SourceFingerprintKind::WholeFileSha256, character_count: 0, preset_count: 1,
        warning_codes: vec![], handoff_path, publication: None, export_exclusions: None })
}
