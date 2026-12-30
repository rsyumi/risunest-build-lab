use super::error::{cancelled, invalid_input, io_error};
use super::{
    all_chats_import, job_transition, native_store_error, JobControl, JobPhase, JobProgress,
    JobResultSummary, NativeJobError, OpenedJobSource, SourceFingerprintKind,
};
use crate::asset_repository::{
    job_pins::{CasJobKind, CasJobOwner, CasObjectRole, CasReleaseOutcome, DurableCasJob},
    PayloadCas,
};
use crate::import_export_jobs::classifier::{preflight_zip, ArchiveView};
use crate::persistent_store::{
    commands::PersistentStoreState, device_store::now_ms, AssetAlias, AssetOwnerLocator,
    PersistentStore, WorkingSetCommit,
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};
use tauri::{AppHandle, Manager};
use uuid::Uuid;
use zip::{CompressionMethod, ZipArchive};

#[cfg(test)]
mod tests;

fn conflict() -> NativeJobError {
    NativeJobError::new("revision-conflict", "The VITS model destination changed during import")
}

fn destination(
    store: &PersistentStore, character_id: &str, generation: &str, revision: i64,
) -> Result<Value, NativeJobError> {
    if store.library_identity().map_err(native_store_error)? != generation {
        return Err(conflict());
    }
    let target = store.read_character(character_id, None).map_err(native_store_error)?
        .filter(|row| row.value.get("chaId").and_then(Value::as_str) == Some(character_id))
        .ok_or_else(|| NativeJobError::new("invalid-destination", "VITS model destination is unavailable"))?;
    if target.revision != revision {
        return Err(conflict());
    }
    Ok(target.value)
}

fn limit() -> NativeJobError {
    NativeJobError::new("native-limit", "VITS model exceeds archive limits")
}

// ZIP metadata and payloads are read by seeking. Freeze exactly the bytes covered by the
// receipt before opening the archive, even if the selected file is modified in place.
fn snapshot(
    mut source: OpenedJobSource, directory: &Path, job: &JobControl,
    check: &impl Fn() -> Result<(), NativeJobError>,
) -> Result<(File, String), NativeJobError> {
    let mut file = tempfile::tempfile_in(directory).map_err(io_error)?;
    let mut hash = Sha256::new();
    let mut completed_bytes = 0;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        check()?;
        let size = source.file.read(&mut buffer).map_err(io_error)?;
        if size == 0 { break; }
        completed_bytes += size as u64;
        if completed_bytes > source.total_bytes {
            return Err(super::invalid_source_error("VITS model source grew while reading"));
        }
        file.write_all(&buffer[..size]).map_err(io_error)?;
        hash.update(&buffer[..size]);
        job_transition(job, job.set_progress(JobProgress {
            completed_bytes, ..Default::default()
        }))?;
    }
    if completed_bytes != source.total_bytes {
        return Err(super::invalid_source_error("VITS model source length changed"));
    }
    Ok((file, hex::encode(hash.finalize())))
}

struct CheckedReader<'a, R, F> {
    inner: R,
    check: &'a F,
}

impl<R: Read, F: Fn() -> Result<(), NativeJobError>> Read for CheckedReader<'_, R, F> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        (self.check)().map_err(|error| io::Error::other(error.message))?;
        self.inner.read(buffer)
    }
}

impl<R: Seek, F> Seek for CheckedReader<'_, R, F> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> { self.inner.seek(position) }
}

fn stage(
    file: File, source_bytes: u64, threshold: u64, job: &JobControl,
    cas: &PayloadCas, session: &mut DurableCasJob, check: &impl Fn() -> Result<(), NativeJobError>,
) -> Result<(Map<String, Value>, Vec<AssetAlias>), NativeJobError> {
    let limits = super::charx::CharXLimits::default();
    let mut reader = CheckedReader { inner: file, check };
    let invalid = || invalid_input("Invalid VITS model ZIP archive");
    let header = preflight_zip(&mut reader, limits.max_entries, limits.max_directory_bytes,
        &|| job.is_cancel_requested()).map_err(|_| invalid())?.ok_or_else(invalid)?;
    if header.archive_start != 0 || header.archive_end != source_bytes { return Err(invalid()); }
    let view = ArchiveView::new(&mut reader, 0, source_bytes).map_err(|_| invalid())?;
    let mut archive = ZipArchive::new(view).map_err(|_| invalid())?;
    if archive.offset() != 0 || archive.len() != header.entry_count { return Err(invalid()); }

    // As in the page reader, overwrite duplicate raw keys before stripping the leading slash.
    let mut entries = HashMap::new();
    let mut compressed = 0u64;
    let mut metadata_bytes = 0u64;
    for index in 0..archive.len() {
        check()?;
        let entry = archive.by_index_raw(index).map_err(|_| invalid())?;
        compressed = compressed.checked_add(entry.compressed_size()).ok_or_else(invalid)?;
        if compressed > header.directory_start
            || entry.data_start().saturating_add(entry.compressed_size()) > header.directory_start
        {
            return Err(invalid());
        }
        // Non-UTF8 ZIP names were read as one character per byte by fflate.
        let name = if entry.name_raw() == entry.name().as_bytes() {
            entry.name().to_owned()
        } else {
            entry.name_raw().iter().copied().map(char::from).collect()
        };
        if entry.compressed_size() >= threshold && !name.ends_with(".onnx") && !name.contains(".git") {
            continue;
        }
        if !matches!(entry.compression(), CompressionMethod::Stored | CompressionMethod::Deflated) {
            return Err(invalid());
        }
        metadata_bytes += name.len() as u64 + 80;
        if metadata_bytes > limits.max_metadata_bytes { return Err(limit()); }
        entries.entry(name).or_insert((index, index)).1 = index;
    }

    let mut entries: Vec<_> = entries.into_iter().collect();
    entries.sort_unstable_by_key(|(_, (first, _))| *first);
    let mut files = Map::new();
    let mut aliases = HashMap::new();
    let mut total = 0u64;
    let total_items = entries.len() as u64;
    for (position, (name, (_, index))) in entries.into_iter().enumerate() {
        check()?;
        let entry = archive.by_index(index).map_err(|_| invalid())?;
        let size = entry.size();
        // ONNX weights commonly exceed the per-image CharX limit. Apply the full archive
        // budget and also bound the actual expanded stream if the declared size is false.
        total = total.checked_add(size).ok_or_else(limit)?;
        if total > limits.max_total_decoded_bytes
            || size > entry.compressed_size().saturating_mul(limits.max_compression_ratio)
        {
            return Err(limit());
        }
        let mut payload = CheckedReader { inner: entry.take(size + 1), check };
        let object = session.prepare_reader(cas, &mut payload, CasObjectRole::DirectObject)
            .map_err(io_error)?;
        if object.byte_size != size { return Err(invalid()); }
        let key = format!("assets/{}.png", object.content_hash);
        let url = name.strip_prefix('/').unwrap_or(&name);
        files.insert(url.to_owned(), Value::String(key.clone()));
        aliases.entry(key.clone()).or_insert_with(|| AssetAlias {
            key, name: format!("{}.png", object.content_hash), object_hash: Some(object.content_hash),
            kind: "asset".to_owned(), size: size as i64, ext: "png".to_owned(), mime: String::new(),
            inlay_type: None, width: None, height: None, metadata: json!({}),
        });
        job_transition(job, job.set_progress(JobProgress {
            completed_bytes: source_bytes, total_bytes: None,
            completed_items: position as u64 + 1, total_items: Some(total_items),
        }))?;
    }
    Ok((files, aliases.into_values().collect()))
}

pub(super) fn run<R: tauri::Runtime>(
    source: OpenedJobSource, display_name: &str, expected_revision: i64,
    expected_generation: &str, character_id: &str, renderer_epoch: u64,
    app: &AppHandle<R>, directory: &Path, job: &JobControl, threshold: u64,
) -> Result<JobResultSummary, NativeJobError> {
    let state = app.state::<PersistentStoreState>();
    let check = || {
        if job.is_cancel_requested() { return Err(cancelled("VITS model import cancelled")); }
        if state.renderer_dispatch_epoch().map_err(native_store_error)? != renderer_epoch {
            return Err(conflict());
        }
        Ok(())
    };
    check()?;
    job_transition(job, job.start(JobPhase::ReadingSource))?;
    let source_bytes = source.total_bytes;
    if source_bytes > super::charx::CharXLimits::default().max_total_decoded_bytes {
        return Err(limit());
    }
    let (repository, previous) = {
        let guard = state.admit_renderer_operation_dispatched_at(renderer_epoch).map_err(native_store_error)?;
        let store = state.open_admitted_native_job_store(&guard).map_err(native_store_error)?;
        let mut character = destination(&store, character_id, expected_generation, expected_revision)?;
        (store.repository_root().to_owned(), character["vits"].take())
    };
    let (file, source_sha256) = snapshot(source, directory, job, &check)?;
    job_transition(job, job.set_phase(JobPhase::StagingDatabase))?;
    let cas = PayloadCas::new(&repository).map_err(io_error)?;
    let mut session = DurableCasJob::begin(
        &repository, &job.id(), CasJobKind::DirectAssetOrInlayWrite,
        CasJobOwner::native_file_job(&job.id()), now_ms().map_err(native_store_error)?,
    ).map_err(io_error)?;
    let outcome = super::run_worker(|| {
        let (files, aliases) = stage(file, source_bytes, threshold, job, &cas, &mut session, &check)
            .map_err(|error| check().err().unwrap_or(error))?;
        let revision = all_chats_import::wait_for_finalization(job, &check)?;
        let guard = state.admit_renderer_operation_dispatched_at(renderer_epoch).map_err(native_store_error)?;
        let mut store = state.open_admitted_native_job_store(&guard).map_err(native_store_error)?;
        let mut character = destination(&store, character_id, expected_generation, revision)?;
        if character["vits"] != previous { return Err(conflict()); }
        let id = Uuid::new_v4().simple().to_string();
        character["vits"] = json!({ "name": display_name, "id": id });
        character["vits"]["files"] = Value::Object(files);
        let owner = AssetOwnerLocator::CharacterAdditionalAssets { character_id: character_id.to_owned() };
        let head = store.read_asset_owner_head(&owner, None).map_err(native_store_error)?;
        session.seal(&mut store, now_ms().map_err(native_store_error)?).map_err(io_error)?;
        check()?;
        job_transition(job, job.set_phase(JobPhase::ActivatingDatabase))?;
        let mut warning_codes = Vec::new();
        let revision = match store.commit_with_asset_aliases(&WorkingSetCommit {
            expected_revision: revision, character: Some(character),
            asset_owner_heads: head.map(|row| vec![row.value]), ..Default::default()
        }, &aliases) {
            Ok(committed) => committed.revision,
            Err(error) => {
                // A device intent can fail to close after the library transaction committed.
                // Only acknowledge the exact model we just generated, without replaying a write.
                let saved = store.read_character(character_id, None).ok().flatten()
                    .filter(|row| row.revision == revision.saturating_add(1)
                        && row.value["vits"]["id"].as_str() == Some(id.as_str()))
                    .ok_or_else(|| native_store_error(error))?;
                warning_codes.push("cleanup-failed".to_owned());
                saved.revision
            }
        };
        Ok(JobResultSummary {
            revision, source_bytes, source_sha256,
            source_fingerprint_kind: SourceFingerprintKind::WholeFileSha256,
            character_count: 1, preset_count: 0, warning_codes,
            handoff_path: None, publication: None, export_exclusions: None,
        })
    }, "VITS model import failed");
    let release = if outcome.is_ok() { CasReleaseOutcome::Committed } else { CasReleaseOutcome::Aborted };
    match (outcome, session.release(release)) {
        (Ok(mut result), Err(_)) => {
            if result.warning_codes.is_empty() { result.warning_codes.push("cleanup-failed".to_owned()); }
            Ok(result)
        }
        (Err(error), Err(cleanup)) => Err(NativeJobError::new("cleanup-failed",
            format!("{}; cleanup failed: {cleanup}", error.message))),
        (outcome, Ok(())) => outcome,
    }
}
