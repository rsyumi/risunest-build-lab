use super::error::{cancelled, destination_error_with, invalid_input, io_error, job_error};
use super::{download_handoff, invalid_source_error, open_regular_file_no_follow,
    owned_handoff_file, JobControl, JobPhase, JobResultSummary, NativeJobError, SourceFingerprintKind};
use crate::persistent_store::export::destination;
use serde::{de::IgnoredAny, Deserialize};
use std::{fs::OpenOptions, io::{self, BufReader, Read, Write}, path::Path};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum EditorFormat { Lorebook, Regex, Trigger }

const CANCELLED: &str = "Editor export cancelled";

// Validate and copy the same bytes. IgnoredAny skips rows without materializing
// strings or rewriting escaped UTF-16, even across buffer boundaries.
struct Draft<'a> {
    input: &'a mut dyn Read,
    output: &'a mut dyn Write,
    job: &'a JobControl,
    remaining: u64,
    first: Option<u8>,
}

impl Read for Draft<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.job.is_cancel_requested() { return Err(io::Error::other(CANCELLED)); }
        let size = self.input.read(buffer)?;
        if size as u64 > self.remaining || (size == 0 && self.remaining != 0) {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Editor data length changed"));
        }
        self.remaining -= size as u64;
        let chunk = &buffer[..size];
        if self.first.is_none() {
            self.first = chunk.iter().copied().find(|byte| !byte.is_ascii_whitespace());
        }
        self.output.write_all(chunk)?;
        Ok(size)
    }
}

pub(super) fn write_editor_json(
    format: EditorFormat,
    input: &mut impl Read,
    total_bytes: u64,
    output: &mut impl Write,
    job: &JobControl,
    chunk_size: usize,
) -> Result<(), NativeJobError> {
    let (prefix, suffix) = match format {
        EditorFormat::Lorebook => (r#"{"type":"risu","ver":1,"data":"#, "}"),
        EditorFormat::Regex => (r#"{"type":"regex","data":"#, "}"),
        EditorFormat::Trigger => ("", ""),
    };
    if job.is_cancel_requested() { return Err(cancelled(CANCELLED)); }
    output.write_all(prefix.as_bytes()).map_err(io_error)?;
    let mut draft = Draft { input, output, job, remaining: total_bytes, first: None };
    let parsed = serde_json::from_reader::<_, IgnoredAny>(BufReader::with_capacity(chunk_size, &mut draft));
    if job.is_cancel_requested() { return Err(cancelled(CANCELLED)); }
    if let Err(error) = parsed {
        return Err(match error.io_error_kind() {
            Some(io::ErrorKind::UnexpectedEof) => invalid_source_error("Editor data length changed"),
            Some(_) => io_error(error.into()),
            None => invalid_input("Editor data is not valid JSON"),
        });
    }
    if draft.first != Some(b'[') { return Err(invalid_input("Editor data must be a JSON array")); }
    output.write_all(suffix.as_bytes()).map_err(io_error)?;
    let written = total_bytes + (prefix.len() + suffix.len()) as u64;
    job.set_export_bytes(written, Some(written)).map_err(|error| {
        if job.is_cancel_requested() { cancelled(CANCELLED) } else { job_error(error) }
    })
}

pub(super) fn export(
    format: EditorFormat,
    source_path: &Path,
    directory: &Path,
    root: &Path,
    destination_path: Option<&Path>,
    job: &JobControl,
) -> Result<JobResultSummary, NativeJobError> {
    if job.is_cancel_requested() { return Err(cancelled(CANCELLED)); }
    let control_error = |error: String| {
        if job.is_cancel_requested() { cancelled(CANCELLED) } else { job_error(error) }
    };
    job.start(JobPhase::WritingExport).map_err(control_error)?;
    if !owned_handoff_file(root, source_path, download_handoff::PREFIX, download_handoff::SUFFIX,
        "editor data", "invalid-source")? {
        return Err(invalid_source_error("Editor data is unavailable"));
    }
    let source = directory.join("editor.json");
    {
        let mut input = open_regular_file_no_follow(source_path)?;
        let mut output = OpenOptions::new().write(true).create_new(true).open(&source).map_err(io_error)?;
        write_editor_json(format, &mut input.file, input.total_bytes, &mut output, job, 64 * 1024)?;
        output.sync_all().map_err(io_error)?;
    }
    if job.is_cancel_requested() { return Err(cancelled(CANCELLED)); }
    job.set_phase(JobPhase::PublishingDestination).map_err(control_error)?;
    let handoffs = root.join("handoffs");
    let (parent, target, handoff_path) = match destination_path {
        Some(path) => {
            let parent = path.parent().ok_or_else(|| NativeJobError::new(
                "invalid-destination", "Editor export destination directory is unavailable"))?;
            if parent.canonicalize().map_err(io_error)? == handoffs.canonicalize().map_err(io_error)? {
                return Err(NativeJobError::new("invalid-destination", "Editor export destination is reserved"));
            }
            (parent, path.to_owned(), None)
        }
        None => {
            let path = handoffs.join(format!("{}{}{}", download_handoff::PREFIX, Uuid::new_v4(), download_handoff::SUFFIX));
            (handoffs.as_path(), path.clone(), Some(path.to_string_lossy().into_owned()))
        }
    };
    let published = destination::write_editor_destination_controlled(
        directory, &source, parent, &target,
        || job.is_cancel_requested(),
        |_| {},
        || job.commit_export_publication().map_err(|_| destination::DestinationWriteError::Cancelled),
    ).map_err(|error| destination_error_with(error,
        "Editor export source is invalid", "Editor export destination is invalid", CANCELLED))?;
    Ok(JobResultSummary {
        revision: 0,
        source_bytes: published.bytes,
        source_sha256: published.sha256,
        source_fingerprint_kind: SourceFingerprintKind::WholeFileSha256,
        character_count: 0,
        preset_count: 0,
        warning_codes: vec![],
        handoff_path,
        publication: None,
        export_exclusions: None,
    })
}
