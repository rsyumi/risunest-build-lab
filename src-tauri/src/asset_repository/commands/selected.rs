use super::{
    repository_root, CasJobKind, CasJobOwner, CasJobSessions, CasObjectRole, CasUpload, DurableCasJob,
    DurableCasJobState, OwnedPayloadUpload, PayloadCas, PersistentStoreState, PreparedPayload,
    CAS_UPLOAD_CHUNK_BYTES,
};
use crate::native_file_jobs::open_intake_path;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
use tauri::{Manager, Runtime, Webview};

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SelectedPayload {
    prepared: PreparedPayload,
    image_ext: Option<&'static str>,
}

#[tauri::command(async)]
pub(crate) async fn asset_cas_job_prepare_selected(
    webview: Webview,
    session_id: String,
    document: String,
    path: String,
    name: String,
    bytes: Option<u64>,
    image: bool,
) -> Result<SelectedPayload, String> { let _command = risunest_ir::wait_span!("cmd:asset_cas_job_prepare_selected");
    crate::native_log::logged("asset_cas_job_prepare_selected", async move {
        tauri::async_runtime::spawn_blocking(move || {
            prepare_selected(&webview, &session_id, &document, &path, &name, bytes, image)
        })
        .await
        .map_err(|error| format!("failed to join selected asset preparation: {error}"))?
    }.await)
}

fn direct_job<'a>(
    jobs: &'a mut CasJobSessions,
    store: &PersistentStoreState,
    session_id: &str,
    document: &str,
) -> Result<&'a mut DurableCasJob, String> {
    store.refuse_replaced_document(Some(document)).map_err(|error| error.to_string())?;
    let invalid = || "Selected asset requires an active direct CAS job for this document".to_owned();
    if jobs.owners.get(session_id).map(String::as_str) != Some(document) {
        return Err(invalid());
    }
    jobs.get_mut(session_id).filter(|job| {
        job.kind() == CasJobKind::DirectAssetOrInlayWrite && job.owner() == &CasJobOwner::page_write(session_id)
            && !job.is_sealed() && !job.is_released()
    }).ok_or_else(invalid)
}

fn prepare_selected<R: Runtime>(
    webview: &Webview<R>,
    session_id: &str,
    document: &str,
    path: &str,
    name: &str,
    bytes: Option<u64>,
    image: bool,
) -> Result<SelectedPayload, String> {
    let store = webview.state::<PersistentStoreState>();
    let _operation = store.admit_renderer_operation().map_err(|error| error.to_string())?;
    let cancelled = Arc::new(AtomicBool::new(false));
    store.cancel_on_renderer_maintenance(&cancelled).map_err(|error| error.to_string())?;
    let state = webview.state::<DurableCasJobState>();
    let mut source = open_intake_path(webview, path)
        .map_err(|error| format!("selected-file-read: {}", error.message))?;
    if bytes.is_some_and(|expected| expected != source.total_bytes) {
        return Err(SIZE_CHANGED.to_owned());
    }
    let cas = PayloadCas::new(repository_root(webview.app_handle())?).map_err(|error| error.to_string())?;
    let upload_id = uuid::Uuid::new_v4().to_string();
    // Use the page's upload quota and cancellation path without holding the job lock over source I/O.
    let upload = {
        let mut uploads = state.uploads.lock().map_err(|error| error.to_string())?;
        let mut jobs = state.jobs.lock().map_err(|error| error.to_string())?;
        direct_job(&mut jobs, &store, session_id, document)?;
        uploads.open_owned(&cas, upload_id.clone(), session_id.to_owned(), Some(document.to_owned()),
            CasObjectRole::DirectObject, source.total_bytes, CAS_UPLOAD_CHUNK_BYTES, None)
            .map_err(|error| error.to_string())?;
        uploads.get(&upload_id).map_err(|error| error.to_string())?
    };
    let staged = stream_selected(&mut source.file, &upload, &cancelled);
    state.uploads.lock().map_err(|error| error.to_string())?.cancel(&upload_id);
    let file = staged?;
    let image_ext = selected_image_ext(&mut file.reader(), file.byte_size(), name, image)?;
    let mut jobs = state.jobs.lock().map_err(|error| error.to_string())?;
    let job = direct_job(&mut jobs, &store, session_id, document)?;
    if cancelled.load(Ordering::Acquire) {
        return Err("Selected asset import cancelled".to_owned());
    }
    let prepared = job.prepare_owned_upload(&cas, file, CasObjectRole::DirectObject)
        .map_err(|error| error.to_string())?;
    Ok(SelectedPayload { prepared, image_ext })
}

const SIZE_CHANGED: &str = "selected-file-read: Selected file size changed";

fn stream_selected(
    source: &mut impl Read,
    upload: &CasUpload,
    cancelled: &AtomicBool,
) -> Result<OwnedPayloadUpload, String> {
    let mut buffer = [0; CAS_UPLOAD_CHUNK_BYTES];
    let mut offset = 0;
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err("Selected asset import cancelled".to_owned());
        }
        let read = source.read(&mut buffer).map_err(|error| format!("selected-file-read: {error}"))?;
        if read as u64 > upload.total_bytes - offset || (read == 0 && offset != upload.total_bytes) {
            return Err(SIZE_CHANGED.to_owned());
        }
        if read == 0 {
            return upload.take_complete().map_err(|error| error.to_string());
        }
        offset = upload.append(offset, &buffer[..read]).map_err(|error| error.to_string())?;
    }
}

// Match selectedImageFormat: a known signature wins over the name. Check container headers
// without decoding pixels, including JPEG metadata and ISO boxes beyond the first read.
fn selected_image_ext(
    reader: &mut (impl Read + Seek),
    size: u64,
    name: &str,
    image: bool,
) -> Result<Option<&'static str>, String> {
    let read_error = |error: io::Error| error.to_string();
    let mut reader = BufReader::new(reader);
    reader.rewind().map_err(read_error)?;
    let mut prefix = [0_u8; 33];
    let head = &mut prefix[..size.min(33) as usize];
    reader.read_exact(head).map_err(read_error)?;
    let format = if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(("png", png_header(head)))
    } else if head.starts_with(&[0xff, 0xd8, 0xff]) {
        Some(("jpg", jpeg_header(&mut reader, size).map_err(read_error)?))
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some(("gif", head.len() >= 13 && head[6..8] != [0, 0] && head[8..10] != [0, 0]))
    } else if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        Some(("webp", webp_header(head, size)))
    } else {
        avif_header(&mut reader, size).map_err(read_error)?.map(|valid| ("avif", valid))
    };
    if let Some((ext, valid)) = format {
        if !valid {
            return Err("damaged-image".to_owned());
        }
        return Ok(Some(ext));
    }
    if image || name.rsplit_once('.').is_some_and(|(_, ext)| matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "apng" | "jpg" | "jpeg" | "jfif" | "jpe" | "pjpeg" | "pjp" | "gif" | "webp" | "avif"
    )) {
        return Err("unsupported-image".to_owned());
    }
    Ok(None)
}

fn png_header(head: &[u8]) -> bool {
    head.len() >= 33 && &head[8..16] == b"\0\0\0\rIHDR"
        && head[16..20] != [0; 4] && head[20..24] != [0; 4]
        && matches!((head[25], head[24]), (0, 1 | 2 | 4 | 8 | 16) | (3, 1 | 2 | 4 | 8) | (2 | 4 | 6, 8 | 16))
        && head[26] == 0 && head[27] == 0 && head[28] <= 1
}

fn webp_header(head: &[u8], size: u64) -> bool {
    if head.len() < 20 { return false; }
    let riff = u32::from_le_bytes(head[4..8].try_into().unwrap()) as u64 + 8;
    let chunk = u32::from_le_bytes(head[16..20].try_into().unwrap()) as u64;
    riff <= size && chunk + chunk % 2 + 20 <= riff && match &head[12..16] {
        b"VP8 " => chunk >= 10,
        b"VP8L" => chunk >= 5,
        b"VP8X" => chunk == 10,
        _ => false,
    }
}

fn read_array<const N: usize>(reader: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn jpeg_header(reader: &mut BufReader<impl Read + Seek>, size: u64) -> io::Result<bool> {
    reader.seek(SeekFrom::Start(2))?;
    let mut remaining = size - 2;
    while remaining >= 4 {
        let [prefix, mut marker] = read_array(reader)?;
        if prefix != 0xff { return Ok(false); }
        remaining -= 2;
        while marker == 0xff && remaining > 2 {
            marker = read_array::<1>(reader)?[0];
            remaining -= 1;
        }
        if matches!(marker, 0xff | 0xda | 0xd9) { return Ok(false); }
        let length = u16::from_be_bytes(read_array(reader)?) as u64;
        if length < 2 || length > remaining { return Ok(false); }
        if (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
            if length < 8 { return Ok(false); }
            let frame = read_array::<5>(reader)?;
            return Ok(frame[1..3] != [0, 0] && frame[3..5] != [0, 0]);
        }
        reader.seek_relative((length - 2) as i64)?;
        remaining -= length;
    }
    Ok(false)
}

// None means no AVIF brand. A brand inside a truncated or malformed ftyp is damaged.
fn avif_header(reader: &mut BufReader<impl Read + Seek>, mut remaining: u64) -> io::Result<Option<bool>> {
    reader.rewind()?;
    while remaining >= 8 {
        let short = u32::from_be_bytes(read_array(reader)?);
        let kind = read_array::<4>(reader)?;
        let (size, header) = match short {
            0 => (remaining, 8),
            1 if remaining >= 16 => (u64::from_be_bytes(read_array(reader)?), 16),
            1 => return Ok(None),
            _ => (short as u64, 8),
        };
        if size < header || size > (1 << 53) - 1 { return Ok(None); }
        if &kind == b"ftyp" {
            let available = size.min(remaining) - header;
            for index in 0..available / 4 {
                let brand = read_array::<4>(reader)?;
                if index != 1 && matches!(&brand, b"avif" | b"avis") {
                    return Ok(Some(size <= remaining && available >= 8 && available % 4 == 0));
                }
            }
            return Ok(None);
        }
        if size > remaining { return Ok(None); }
        reader.seek_relative((size - header) as i64)?;
        remaining -= size;
    }
    Ok(None)
}

#[cfg(test)]
mod tests;
