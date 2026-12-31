use super::{encode_inlay_image, EncodedInlayImage, InlayEncodeOptions, InlayImageMetadata};
use super::persona::{self, PersonaCard};
use crate::persistent_store::PersistentStoreState;
use crate::native_log::{logged, logged_without_detail};
use std::{
    borrow::Cow,
    collections::HashMap,
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::{Mutex, MutexGuard},
};
use tauri::{AppHandle, Manager};

pub(crate) const NATIVE_MEDIA_IPC_CHUNK_BYTES: usize = 64 * 1024;
pub(super) const MAX_NATIVE_MEDIA_TRANSFER_BYTES: u64 = 512 * 1024 * 1024;
const MAX_CONCURRENT_NATIVE_MEDIA_TRANSFERS: usize = 4;
const MAX_TOTAL_NATIVE_MEDIA_TRANSFER_BYTES: u64 = 1024 * 1024 * 1024;

enum EncodeRequest {
    Inlay { id: String, name: String, options: Option<InlayEncodeOptions> },
    CanvasWebp { width: u32, height: u32, quality: f32 },
    CanvasPng,
}

trait MediaRequest: Send + 'static {
    type Metadata: Send + 'static;

    fn label(&self) -> &'static str;
    fn encode(self, data: &[u8]) -> Result<EncodedInlayImage<'_, Self::Metadata>, String>;
}

impl MediaRequest for EncodeRequest {
    type Metadata = InlayImageMetadata;

    fn label(&self) -> &'static str {
        match self {
            Self::Inlay { .. } => "Inlay",
            Self::CanvasWebp { .. } => "canvas WebP",
            Self::CanvasPng => "canvas PNG",
        }
    }

    fn encode(self, data: &[u8]) -> Result<EncodedInlayImage<'_>, String> {
        match self {
            Self::Inlay { id, name, options } => encode_inlay_image(&id, data, &name, options),
            Self::CanvasWebp { width, height, quality } => super::canvas::encode_webp(data, width, height, quality),
            Self::CanvasPng => super::canvas::reencode_png(data),
        }
    }
}

struct PersonaPng {
    card_bytes: Option<usize>,
    default_icon: bool,
}

impl MediaRequest for PersonaPng {
    type Metadata = ();

    fn label(&self) -> &'static str {
        "persona PNG"
    }

    fn encode(self, data: &[u8]) -> Result<EncodedInlayImage<'_, ()>, String> {
        // Card JSON can itself span many chunks, so it travels in the bounded byte stream.
        let output = match self.card_bytes {
            Some(size @ 1..=persona::MAX_PERSONA_METADATA_BYTES) if size <= data.len() => {
                let (json, image) = data.split_at(size);
                if self.default_icon != image.is_empty() {
                    return Err("invalid persona PNG icon selection".to_owned());
                }
                let card: PersonaCard = serde_json::from_slice(json).map_err(|_| "invalid persona data")?;
                let icon = (!self.default_icon).then_some(image);
                persona::export_png(icon, &card)?
            }
            None if !self.default_icon => {
                let card = persona::import_png(data)?;
                let json = serde_json::to_vec(&card).map_err(|_| "cannot serialize persona data")?;
                if json.len() > persona::MAX_PERSONA_METADATA_BYTES {
                    return Err("persona data exceeds the maximum size".to_owned());
                }
                json
            }
            _ => return Err("invalid persona PNG request".to_owned()),
        };
        Ok(EncodedInlayImage { data: Cow::Owned(output), metadata: () })
    }
}

#[derive(serde::Serialize)]
pub(crate) struct NativeMediaInputOpened {
    capacity: usize,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EncodedInlayIpcResult<M = InlayImageMetadata> {
    data: Option<Vec<u8>>,
    output_id: Option<String>,
    output_size: u64,
    /// The renderer already holds these bytes, so none are sent back.
    source_kept: bool,
    metadata: M,
}

struct Uploading {
    generation: u64,
    owner: Option<String>,
    total_bytes: u64,
    received: u64,
    file: tempfile::NamedTempFile,
    capacity: usize,
    _receiver: Option<std::sync::Arc<crate::asset_byte_transport::AndroidReceiver>>,
}

struct Processing {
    generation: u64,
    owner: Option<String>,
    reserved_bytes: u64,
    cancelled: bool,
}

struct Download {
    generation: u64,
    owner: Option<String>,
    total_bytes: u64,
    sent: u64,
    file: tempfile::NamedTempFile,
}

enum Transfer {
    Uploading(Uploading),
    Processing(Processing),
    Download(Download),
}

impl Transfer {
    fn owner_mut(&mut self) -> &mut Option<String> {
        match self {
            Self::Uploading(upload) => &mut upload.owner,
            Self::Processing(processing) => &mut processing.owner,
            Self::Download(download) => &mut download.owner,
        }
    }

    fn reserved_bytes(&self) -> u64 {
        match self {
            Self::Uploading(upload) => upload.total_bytes,
            Self::Processing(processing) => processing.reserved_bytes,
            Self::Download(download) => download.total_bytes,
        }
    }
}

#[derive(Default)]
struct TransferPool {
    generation: u64,
    transfers: HashMap<String, Transfer>,
    reserved_bytes: u64,
}

struct ProcessingInput {
    id: String,
    generation: u64,
    total_bytes: u64,
    file: tempfile::NamedTempFile,
}

impl TransferPool {
    fn reserve(&self, bytes: u64) -> Result<u64, String> {
        if bytes > MAX_NATIVE_MEDIA_TRANSFER_BYTES {
            return Err("native media transfer exceeds the maximum size".to_owned());
        }
        self.reserved_bytes
            .checked_add(bytes)
            .filter(|total| *total <= MAX_TOTAL_NATIVE_MEDIA_TRANSFER_BYTES)
            .ok_or_else(|| "native media transfer quota is unavailable".to_owned())
    }

    #[cfg(test)]
    fn open(
        &mut self,
        id: String,
        total_bytes: u64,
        file: tempfile::NamedTempFile,
    ) -> Result<(), String> {
        self.open_with_capacity(id, total_bytes, file, NATIVE_MEDIA_IPC_CHUNK_BYTES, None)
    }

    fn open_with_capacity(
        &mut self, id: String, total_bytes: u64, file: tempfile::NamedTempFile, capacity: usize,
        receiver: Option<std::sync::Arc<crate::asset_byte_transport::AndroidReceiver>>,
    ) -> Result<(), String> {
        if uuid::Uuid::parse_str(&id).is_err() {
            return Err("invalid native media transfer ID".to_owned());
        }
        if total_bytes <= NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 {
            return Err("native media streamed input must exceed one IPC chunk".to_owned());
        }
        if self.transfers.len() >= MAX_CONCURRENT_NATIVE_MEDIA_TRANSFERS
            || self.transfers.contains_key(&id)
        {
            return Err("native media transfer capacity is unavailable".to_owned());
        }
        let reserved_bytes = self.reserve(total_bytes)?;
        self.transfers.insert(
            id,
            Transfer::Uploading(Uploading {
                generation: self.generation,
                owner: None,
                total_bytes,
                received: 0,
                file,
                capacity, _receiver: receiver,
            }),
        );
        self.reserved_bytes = reserved_bytes;
        Ok(())
    }

    fn append(&mut self, id: &str, offset: u64, chunk: &[u8]) -> Result<u64, String> {
        let Some(Transfer::Uploading(upload)) = self.transfers.get(id) else {
            return Err("native media input upload is unavailable".to_owned());
        };
        if offset != upload.received
            || chunk.is_empty()
            || chunk.len() > upload.capacity
        {
            return Err("invalid native media input chunk".to_owned());
        }
        let next = upload
            .received
            .checked_add(chunk.len() as u64)
            .filter(|next| *next <= upload.total_bytes)
            .ok_or_else(|| "native media input exceeds its declared length".to_owned())?;
        let write_result = match self.transfers.get_mut(id) {
            Some(Transfer::Uploading(upload)) => upload.file.write_all(chunk),
            _ => unreachable!("validated native media upload disappeared"),
        };
        if let Err(error) = write_result {
            self.cancel(id);
            return Err(format!("failed to append native media input: {error}"));
        }
        match self.transfers.get_mut(id) {
            Some(Transfer::Uploading(upload)) => upload.received = next,
            _ => unreachable!("written native media upload disappeared"),
        }
        Ok(next)
    }

    fn begin_uploaded_processing(&mut self, id: &str) -> Result<ProcessingInput, String> {
        if !matches!(self.transfers.get(id), Some(Transfer::Uploading(_))) {
            return Err("native media input upload is not ready to finish".to_owned());
        }
        let transfer = self
            .transfers
            .remove(id)
            .ok_or_else(|| "native media input upload is unavailable".to_owned())?;
        let Transfer::Uploading(mut upload) = transfer else {
            unreachable!()
        };
        if upload.received != upload.total_bytes {
            self.reserved_bytes -= upload.total_bytes;
            return Err("native media input upload is incomplete".to_owned());
        }
        if let Err(error) = upload.file.flush() {
            self.reserved_bytes -= upload.total_bytes;
            return Err(format!("failed to flush native media input: {error}"));
        }
        let generation = upload.generation;
        self.transfers.insert(
            id.to_owned(),
            Transfer::Processing(Processing {
                generation,
                owner: upload.owner,
                reserved_bytes: upload.total_bytes,
                cancelled: false,
            }),
        );
        Ok(ProcessingInput {
            id: id.to_owned(),
            generation,
            total_bytes: upload.total_bytes,
            file: upload.file,
        })
    }

    fn begin_direct_processing(&mut self, reserved_bytes: u64) -> Result<(String, u64), String> {
        if reserved_bytes > NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 {
            return Err("native media direct input exceeds one IPC chunk".to_owned());
        }
        if self.transfers.len() >= MAX_CONCURRENT_NATIVE_MEDIA_TRANSFERS {
            return Err("native media transfer capacity is unavailable".to_owned());
        }
        let total = self.reserve(reserved_bytes)?;
        let id = uuid::Uuid::new_v4().to_string();
        let generation = self.generation;
        self.transfers.insert(
            id.clone(),
            Transfer::Processing(Processing {
                generation,
                owner: None,
                reserved_bytes,
                cancelled: false,
            }),
        );
        self.reserved_bytes = total;
        Ok((id, generation))
    }

    fn complete_inline(&mut self, id: &str, generation: u64) -> Result<(), String> {
        let Some(Transfer::Processing(processing)) = self.transfers.get(id) else {
            return Err("native media processing was cancelled".to_owned());
        };
        if processing.cancelled
            || processing.generation != generation
            || generation != self.generation
        {
            self.finish_processing(id);
            return Err("native media renderer session changed during processing".to_owned());
        }
        self.finish_processing(id);
        Ok(())
    }

    fn reserve_encoded_output(
        &mut self,
        id: &str,
        generation: u64,
        total_bytes: u64,
    ) -> Result<(), String> {
        let Some(Transfer::Processing(processing)) = self.transfers.get(id) else {
            return Err("native media processing was cancelled".to_owned());
        };
        if processing.cancelled
            || processing.generation != generation
            || generation != self.generation
        {
            return Err("native media renderer session changed during processing".to_owned());
        }
        if total_bytes > MAX_NATIVE_MEDIA_TRANSFER_BYTES {
            return Err("encoded native media exceeds the maximum transfer size".to_owned());
        }
        let next_reserved = self
            .reserved_bytes
            .checked_sub(processing.reserved_bytes)
            .and_then(|reserved| reserved.checked_add(total_bytes))
            .filter(|reserved| *reserved <= MAX_TOTAL_NATIVE_MEDIA_TRANSFER_BYTES)
            .ok_or_else(|| "native media output quota is unavailable".to_owned())?;
        let Some(Transfer::Processing(processing)) = self.transfers.get_mut(id) else {
            unreachable!("validated native media processing disappeared")
        };
        processing.reserved_bytes = total_bytes;
        self.reserved_bytes = next_reserved;
        Ok(())
    }

    fn complete_download(
        &mut self,
        processing_id: &str,
        download_id: String,
        generation: u64,
        total_bytes: u64,
        file: tempfile::NamedTempFile,
    ) -> Result<(), String> {
        let Some(Transfer::Processing(processing)) = self.transfers.get(processing_id) else {
            return Err("native media processing was cancelled".to_owned());
        };
        let processing_generation = processing.generation;
        let reserved_bytes = processing.reserved_bytes;
        let cancelled = processing.cancelled;
        let owner = processing.owner.clone();
        if cancelled || processing_generation != generation || generation != self.generation {
            self.finish_processing(processing_id);
            return Err("native media renderer session changed during processing".to_owned());
        }
        if uuid::Uuid::parse_str(&download_id).is_err()
            || (download_id != processing_id && self.transfers.contains_key(&download_id))
        {
            self.finish_processing(processing_id);
            return Err("invalid native media output transfer ID".to_owned());
        }
        if total_bytes > MAX_NATIVE_MEDIA_TRANSFER_BYTES {
            self.finish_processing(processing_id);
            return Err("encoded native media exceeds the maximum transfer size".to_owned());
        }
        if reserved_bytes != total_bytes {
            self.finish_processing(processing_id);
            return Err("native media output reservation changed".to_owned());
        }
        self.transfers.remove(processing_id);
        self.transfers.insert(
            download_id,
            Transfer::Download(Download {
                generation,
                owner,
                total_bytes,
                sent: 0,
                file,
            }),
        );
        Ok(())
    }

    fn read_download(
        &mut self,
        id: &str,
        start: u64,
        end_exclusive: u64,
    ) -> Result<Vec<u8>, String> {
        let length = end_exclusive
            .checked_sub(start)
            .ok_or_else(|| "invalid native media output range".to_owned())?;
        let read_result = (|| {
            let Some(Transfer::Download(download)) = self.transfers.get_mut(id) else {
                return Err("native media output is unavailable".to_owned());
            };
            if download.generation != self.generation
                || start != download.sent
                || length == 0
                || length > NATIVE_MEDIA_IPC_CHUNK_BYTES as u64
                || end_exclusive > download.total_bytes
            {
                return Err("invalid native media output range".to_owned());
            }
            download
                .file
                .seek(SeekFrom::Start(start))
                .map_err(|error| format!("failed to seek native media output: {error}"))?;
            let mut bytes = vec![0; length as usize];
            download
                .file
                .read_exact(&mut bytes)
                .map_err(|error| format!("failed to read native media output: {error}"))?;
            download.sent = end_exclusive;
            Ok(bytes)
        })();
        if read_result.is_err() && matches!(self.transfers.get(id), Some(Transfer::Download(_))) {
            self.cancel(id);
        }
        read_result
    }

    fn cancel(&mut self, id: &str) {
        if let Some(transfer) = self.transfers.remove(id) {
            self.reserved_bytes -= transfer.reserved_bytes();
        }
    }

    fn cancel_renderer(&mut self, id: &str) {
        if let Some(Transfer::Processing(processing)) = self.transfers.get_mut(id) {
            processing.cancelled = true;
            return;
        }
        self.cancel(id);
    }

    fn finish_processing(&mut self, id: &str) {
        if matches!(self.transfers.get(id), Some(Transfer::Processing(_))) {
            self.cancel(id);
        }
    }

    /// Records the page document that asked for the transfer `id`.
    fn assign_owner(&mut self, id: &str, owner: Option<String>) {
        if let Some(transfer) = self.transfers.get_mut(id) {
            *transfer.owner_mut() = owner;
        }
    }

    /// Ends the transfers that page documents other than `current` asked for.
    /// An encoder that is still running stops at its next check.
    fn release_owned_by(&mut self, replaced: &dyn Fn(&str) -> bool) {
        let mut removable = Vec::new();
        for (id, transfer) in self.transfers.iter_mut() {
            if !transfer.owner_mut().as_deref().is_some_and(replaced) {
                continue;
            }
            match transfer {
                Transfer::Processing(processing) => processing.cancelled = true,
                _ => removable.push(id.clone()),
            }
        }
        for id in removable {
            self.cancel(&id);
        }
    }

    fn reset_renderer_session(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        let removable = self
            .transfers
            .iter_mut()
            .filter_map(|(id, transfer)| match transfer {
                Transfer::Processing(processing) => {
                    processing.cancelled = true;
                    None
                }
                _ => Some((id.clone(), transfer.reserved_bytes())),
            })
            .collect::<Vec<_>>();
        for (id, reserved_bytes) in removable {
            self.transfers.remove(&id);
            self.reserved_bytes -= reserved_bytes;
        }
    }
}

#[derive(Default)]
pub(crate) struct NativeMediaIpcState {
    pool: Mutex<TransferPool>,
    spool_root: Mutex<Option<PathBuf>>,
    processing: Mutex<()>,
    pub(super) send_images: Mutex<super::send_image::ImageCache>,
}

impl NativeMediaIpcState {
    /// In-process encoders share the memory-intensive work slot with IPC
    /// without needing an upload, download, or renderer session.
    pub(super) fn lock_processing(&self) -> Result<MutexGuard<'_, ()>, String> {
        self.processing.lock().map_err(|error| format!("native media processing mutex poisoned: {error}"))
    }

    fn admit_processing(&self, id: &str) -> Result<MutexGuard<'_, ()>, String> {
        let result = (|| {
            let guard = self.lock_processing()?;
            let pool = self.pool.lock()
                .map_err(|error| format!("native media transfer mutex poisoned: {error}"))?;
            if !matches!(pool.transfers.get(id), Some(Transfer::Processing(processing))
                if !processing.cancelled && processing.generation == pool.generation)
            {
                return Err("native media processing was cancelled".to_owned());
            }
            Ok(guard)
        })();
        if result.is_err() {
            if let Ok(mut pool) = self.pool.lock() {
                pool.finish_processing(id);
            }
        }
        result
    }

    pub(crate) fn configure(&self, root: PathBuf) -> Result<(), String> {
        fs::create_dir_all(&root)
            .map_err(|error| format!("failed to create native media IPC directory: {error}"))?;
        for entry in fs::read_dir(&root)
            .map_err(|error| format!("failed to inspect native media IPC directory: {error}"))?
        {
            let entry = entry
                .map_err(|error| format!("failed to inspect native media IPC entry: {error}"))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let file_type = entry.file_type().map_err(|error| {
                format!("failed to inspect native media IPC entry type: {error}")
            })?;
            if file_type.is_file() && name.starts_with(".risunest-native-media-") {
                fs::remove_file(entry.path()).map_err(|error| {
                    format!("failed to remove stale native media IPC file: {error}")
                })?;
            }
        }
        *self
            .spool_root
            .lock()
            .map_err(|error| format!("native media IPC root mutex poisoned: {error}"))? =
            Some(root);
        Ok(())
    }

    fn create_spool(&self) -> Result<tempfile::NamedTempFile, String> {
        let root = self
            .spool_root
            .lock()
            .map_err(|error| format!("native media IPC root mutex poisoned: {error}"))?
            .clone()
            .ok_or_else(|| "native media IPC directory is unavailable".to_owned())?;
        tempfile::Builder::new()
            .prefix(".risunest-native-media-")
            .tempfile_in(root)
            .map_err(|error| format!("failed to create native media IPC spool: {error}"))
    }

    pub(crate) fn reset_renderer_session(&self) -> Result<(), String> {
        self.pool
            .lock()
            .map_err(|error| format!("native media transfer mutex poisoned: {error}"))?
            .reset_renderer_session();
        Ok(())
    }

    pub(crate) fn release_replaced_documents(&self, replaced: &dyn Fn(&str) -> bool) -> Result<(), String> {
        self.pool
            .lock()
            .map_err(|error| format!("native media transfer mutex poisoned: {error}"))?
            .release_owned_by(replaced);
        Ok(())
    }

    /// Opens a streamed input upload the way `native_media_inlay_input_open` does.
    #[cfg(test)]
    pub(crate) fn open_input_upload(&self, directory: &std::path::Path, owner: Option<&str>) -> Result<(), String> {
        let file = tempfile::NamedTempFile::new_in(directory).map_err(|error| error.to_string())?;
        let id = uuid::Uuid::new_v4().to_string();
        let mut pool = self.pool.lock().unwrap();
        pool.open(id.clone(), NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 + 1, file)?;
        pool.assign_owner(&id, owner.map(str::to_owned));
        Ok(())
    }

    /// The transfers the pool holds and the bytes it reserves for them.
    #[cfg(test)]
    pub(crate) fn held_transfers(&self) -> (usize, u64) {
        let pool = self.pool.lock().unwrap();
        (pool.transfers.len(), pool.reserved_bytes)
    }

    /// Reads a spooled output in IPC chunks and releases it, as the page does.
    #[cfg(test)]
    pub(crate) fn take_output(&self, id: &str, total_bytes: u64) -> Result<Vec<u8>, String> {
        let mut pool = self.pool.lock().unwrap();
        let mut bytes = Vec::new();
        while (bytes.len() as u64) < total_bytes {
            let start = bytes.len() as u64;
            let end = total_bytes.min(start + NATIVE_MEDIA_IPC_CHUNK_BYTES as u64);
            bytes.extend(pool.read_download(id, start, end)?);
        }
        pool.cancel_renderer(id);
        Ok(bytes)
    }
}

fn read_processing_input(mut input: ProcessingInput) -> Result<(ProcessingInput, Vec<u8>), String> {
    input
        .file
        .seek(SeekFrom::Start(0))
        .map_err(|error| format!("failed to seek native media input: {error}"))?;
    let mut data = Vec::with_capacity(input.total_bytes as usize);
    input
        .file
        .read_to_end(&mut data)
        .map_err(|error| format!("failed to read native media input: {error}"))?;
    if data.len() as u64 != input.total_bytes {
        return Err("native media input length changed during processing".to_owned());
    }
    Ok((input, data))
}

fn finish_encoded_result<M>(
    state: &NativeMediaIpcState,
    id: String,
    generation: u64,
    encoded: EncodedInlayImage<'_, M>,
) -> Result<EncodedInlayIpcResult<M>, String> {
    let EncodedInlayImage { data, metadata } = encoded;
    finish_output(state, id, generation, data, metadata)
}

/// Sends the output of processing transfer `id` back inline when it fits one
/// IPC chunk, or as a spooled download the renderer reads in chunks.
fn finish_output<M>(
    state: &NativeMediaIpcState,
    id: String,
    generation: u64,
    data: Cow<'_, [u8]>,
    metadata: M,
) -> Result<EncodedInlayIpcResult<M>, String> {
    let output_size = data.len() as u64;
    let data = match data {
        Cow::Borrowed(_) => {
            state
                .pool
                .lock()
                .map_err(|error| format!("native media transfer mutex poisoned: {error}"))?
                .complete_inline(&id, generation)?;
            return Ok(EncodedInlayIpcResult {
                data: None,
                output_id: None,
                output_size,
                source_kept: true,
                metadata,
            });
        }
        Cow::Owned(data) => data,
    };
    {
        let mut pool = state
            .pool
            .lock()
            .map_err(|error| format!("native media transfer mutex poisoned: {error}"))?;
        if let Err(error) = pool.reserve_encoded_output(&id, generation, output_size) {
            pool.finish_processing(&id);
            return Err(error);
        }
    }
    if data.len() <= NATIVE_MEDIA_IPC_CHUNK_BYTES {
        state
            .pool
            .lock()
            .map_err(|error| format!("native media transfer mutex poisoned: {error}"))?
            .complete_inline(&id, generation)?;
        return Ok(EncodedInlayIpcResult {
            data: Some(data),
            output_id: None,
            output_size,
            source_kept: false,
            metadata,
        });
    }
    let mut file = match state.create_spool() {
        Ok(file) => file,
        Err(error) => {
            if let Ok(mut pool) = state.pool.lock() {
                pool.finish_processing(&id);
            }
            return Err(format!(
                "failed to create native media output spool: {error}"
            ));
        }
    };
    if let Err(error) = file.write_all(&data).and_then(|()| file.flush()) {
        if let Ok(mut pool) = state.pool.lock() {
            pool.finish_processing(&id);
        }
        return Err(format!(
            "failed to write native media output spool: {error}"
        ));
    }
    let output_id = uuid::Uuid::new_v4().to_string();
    state
        .pool
        .lock()
        .map_err(|error| format!("native media transfer mutex poisoned: {error}"))?
        .complete_download(&id, output_id.clone(), generation, output_size, file)?;
    Ok(EncodedInlayIpcResult {
        data: None,
        output_id: Some(output_id),
        output_size,
        source_kept: false,
        metadata,
    })
}

#[tauri::command(async)]
pub(crate) async fn native_media_inlay_input_open(
    app: AppHandle,
    upload_id: String,
    total_bytes: u64,
    binary: Option<bool>,
    document: Option<String>,
) -> Result<NativeMediaInputOpened, String> { let _command = risunest_ir::wait_span!("cmd:native_media_inlay_input_open");
    logged("native_media_inlay_input_open", async move {
        tauri::async_runtime::spawn_blocking(move || {
            let _operation = app
                .state::<PersistentStoreState>()
                .admit_renderer_operation()
                .map_err(|error| error.to_string())?;
            let state = app.state::<NativeMediaIpcState>();
            let file = state.create_spool()?;
            let capacity = if binary.unwrap_or(false) { crate::asset_byte_transport::BINARY_PART_BYTES } else { NATIVE_MEDIA_IPC_CHUNK_BYTES };
            #[cfg(not(target_os = "android"))]
            let receiver = None;
            #[cfg(target_os = "android")]
            let receiver = if binary.unwrap_or(false) {
                let receiver_app = app.clone();
                let receiver_id = upload_id.clone();
                Some(crate::asset_byte_transport::register_android_receiver(&upload_id, std::sync::Arc::new(move |offset, bytes| {
                    append_input(&receiver_app, &receiver_id, offset, bytes)
                }))?)
            } else { None };
            let mut pool = state
                .pool
                .lock()
                .map_err(|error| format!("native media transfer mutex poisoned: {error}"))?;
            // Under the lock the release of a replaced page's transfers also takes.
            let owner = TransferRequester { store: &app.state::<PersistentStoreState>(), document }.admit()?;
            pool.open_with_capacity(upload_id.clone(), total_bytes, file, capacity, receiver)?;
            pool.assign_owner(&upload_id, owner);
            Ok(NativeMediaInputOpened {
                capacity,
            })
        })
        .await
        .map_err(|error| format!("failed to join native media input open operation: {error}"))?
    }.await)
}

#[tauri::command(async)]
pub(crate) async fn native_media_inlay_input_chunk(
    app: AppHandle,
    upload_id: String,
    offset: u64,
    data: Vec<u8>,
) -> Result<u64, String> { let _command = risunest_ir::wait_span!("cmd:native_media_inlay_input_chunk");
    logged("native_media_inlay_input_chunk", async move {
        tauri::async_runtime::spawn_blocking(move || {
            if data.len() > NATIVE_MEDIA_IPC_CHUNK_BYTES { return Err("Native media JSON part exceeds its capacity".to_owned()); }
            append_input(&app, &upload_id, offset, &data)
        })
        .await
        .map_err(|error| format!("failed to join native media input chunk operation: {error}"))?
    }.await)
}

fn append_input(app: &AppHandle, upload_id: &str, offset: u64, data: &[u8]) -> Result<u64, String> {
    let _operation = app.state::<PersistentStoreState>().admit_renderer_operation().map_err(|error| error.to_string())?;
    app.state::<NativeMediaIpcState>().pool.lock()
        .map_err(|error| format!("native media transfer mutex poisoned: {error}"))?
        .append(upload_id, offset, data)
}

#[tauri::command(async)]
pub(crate) async fn native_media_inlay_input_chunk_raw(
    app: AppHandle, request: tauri::ipc::Request<'_>,
) -> Result<u64, crate::asset_byte_transport::ByteTransferError> { let _command = risunest_ir::wait_span!("cmd:native_media_inlay_input_chunk_raw");
    logged("native_media_inlay_input_chunk_raw", async move {
        let (id, offset, bytes) = crate::asset_byte_transport::raw_part(&request)?;
        let bytes = bytes.to_vec();
        tauri::async_runtime::spawn_blocking(move || append_input(&app, &id, offset, &bytes))
            .await
            .map_err(|error| format!("failed to join native media input raw chunk operation: {error}"))?
            .map_err(Into::into)
    }.await)
}

#[tauri::command]
pub(crate) fn native_media_inlay_input_cancel(
    state: tauri::State<'_, NativeMediaIpcState>,
    upload_id: String,
) -> Result<(), String> { let _command = risunest_ir::wait_span!("cmd:native_media_inlay_input_cancel");
    logged("native_media_inlay_input_cancel", (|| {
        state
            .pool
            .lock()
            .map_err(|error| format!("native media transfer mutex poisoned: {error}"))?
            .cancel_renderer(&upload_id);
        Ok(())
    })())
}

#[tauri::command(async)]
pub(crate) async fn native_media_encode_inlay_finish(
    app: AppHandle,
    upload_id: String,
    id: String,
    name: String,
    options: Option<InlayEncodeOptions>,
) -> Result<EncodedInlayIpcResult, String> { let _command = risunest_ir::wait_span!("cmd:native_media_encode_inlay_finish");
    logged("native_media_encode_inlay_finish", encode_uploaded(app, upload_id, EncodeRequest::Inlay { id, name, options }).await)
}

#[tauri::command(async)]
pub(crate) async fn native_media_encode_canvas_webp_finish(
    app: AppHandle, upload_id: String, width: u32, height: u32, quality: f32,
) -> Result<EncodedInlayIpcResult, String> { let _command = risunest_ir::wait_span!("cmd:native_media_encode_canvas_webp_finish");
    logged("native_media_encode_canvas_webp_finish", encode_uploaded(app, upload_id, EncodeRequest::CanvasWebp { width, height, quality }).await)
}

#[tauri::command(async)]
pub(crate) async fn native_media_encode_canvas_webp(
    app: AppHandle, data: Vec<u8>, width: u32, height: u32, quality: f32, document: Option<String>,
) -> Result<EncodedInlayIpcResult, String> { let _command = risunest_ir::wait_span!("cmd:native_media_encode_canvas_webp");
    logged("native_media_encode_canvas_webp", async move {
        tauri::async_runtime::spawn_blocking(move || {
            let store = app.state::<PersistentStoreState>();
            let _operation = store.admit_renderer_operation()
                .map_err(|error| error.to_string())?;
            let requester = TransferRequester { store: &store, document };
            encode_direct_request(&app.state::<NativeMediaIpcState>(), &data, EncodeRequest::CanvasWebp { width, height, quality }, Some(requester))
        }).await.map_err(|error| format!("failed to join native canvas encoder: {error}"))?
    }.await)
}

/// A picture the canvas has to draw is routine, so declining it is not a failure.
fn logged_unless_declined(command: &str, result: Result<EncodedInlayIpcResult, String>) -> Result<EncodedInlayIpcResult, String> {
    match result {
        Err(code) if code == super::canvas::PNG_DECLINED => Err(code),
        result => logged(command, result),
    }
}

#[tauri::command(async)]
pub(crate) async fn native_media_reencode_png_finish(
    app: AppHandle, upload_id: String,
) -> Result<EncodedInlayIpcResult, String> { let _command = risunest_ir::wait_span!("cmd:native_media_reencode_png_finish");
    logged_unless_declined("native_media_reencode_png_finish", encode_uploaded(app, upload_id, EncodeRequest::CanvasPng).await)
}

#[tauri::command(async)]
pub(crate) async fn native_media_reencode_png(
    app: AppHandle, data: Vec<u8>, document: Option<String>,
) -> Result<EncodedInlayIpcResult, String> { let _command = risunest_ir::wait_span!("cmd:native_media_reencode_png");
    logged_unless_declined("native_media_reencode_png", encode_inline(app, data, document, EncodeRequest::CanvasPng).await)
}

#[tauri::command(async)]
pub(crate) async fn native_media_persona_png(
    app: AppHandle, data: Vec<u8>, document: Option<String>, card_bytes: Option<usize>, default_icon: bool,
) -> Result<EncodedInlayIpcResult<()>, String> { let _command = risunest_ir::wait_span!("cmd:native_media_persona_png");
    let request = PersonaPng { card_bytes, default_icon };
    logged_without_detail("native_media_persona_png", encode_inline(app, data, document, request).await)
}

#[tauri::command(async)]
pub(crate) async fn native_media_persona_png_finish(
    app: AppHandle, upload_id: String, card_bytes: Option<usize>, default_icon: bool,
) -> Result<EncodedInlayIpcResult<()>, String> { let _command = risunest_ir::wait_span!("cmd:native_media_persona_png_finish");
    let request = PersonaPng { card_bytes, default_icon };
    logged_without_detail("native_media_persona_png_finish", encode_uploaded(app, upload_id, request).await)
}

async fn encode_inline<R: tauri::Runtime, E: MediaRequest>(
    app: AppHandle<R>, data: Vec<u8>, document: Option<String>, request: E,
) -> Result<EncodedInlayIpcResult<E::Metadata>, String> {
    let label = request.label();
    tauri::async_runtime::spawn_blocking(move || {
        let store = app.state::<PersistentStoreState>();
        let _operation = store.admit_renderer_operation().map_err(|error| error.to_string())?;
        let requester = TransferRequester { store: &store, document };
        encode_direct_request(&app.state::<NativeMediaIpcState>(), &data, request, Some(requester))
    }).await.map_err(|error| format!("failed to join native {label} encoder: {error}"))?
}

async fn encode_uploaded<R: tauri::Runtime, E: MediaRequest>(
    app: AppHandle<R>, upload_id: String, request: E,
) -> Result<EncodedInlayIpcResult<E::Metadata>, String> {
    let cleanup_app = app.clone();
    let cleanup_id = upload_id.clone();
    let label = request.label();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let _operation = app
            .state::<PersistentStoreState>()
            .admit_renderer_operation()
            .map_err(|error| error.to_string())?;
        let state = app.state::<NativeMediaIpcState>();
        let input = state
            .pool
            .lock()
            .map_err(|error| format!("native media transfer mutex poisoned: {error}"))?
            .begin_uploaded_processing(&upload_id)?;
        let _admission = state.admit_processing(&upload_id)?;
        let (input, data) = match read_processing_input(input) {
            Ok(value) => value,
            Err(error) => {
                if let Ok(mut pool) = state.pool.lock() {
                    pool.finish_processing(&upload_id);
                }
                return Err(error);
            }
        };
        let encoded = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            request.encode(&data)
        })) {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => {
                if let Ok(mut pool) = state.pool.lock() {
                    pool.finish_processing(&input.id);
                }
                return Err(error);
            }
            Err(_) => {
                if let Ok(mut pool) = state.pool.lock() {
                    pool.finish_processing(&input.id);
                }
                return Err(format!("native {label} encoder panicked"));
            }
        };
        let processing_id = input.id;
        let generation = input.generation;
        drop(input.file);
        finish_encoded_result(&state, processing_id, generation, encoded)
    })
    .await;
    match result {
        Ok(result) => result,
        Err(error) => {
            if let Some(state) = cleanup_app.try_state::<NativeMediaIpcState>() {
                if let Ok(mut pool) = state.pool.lock() {
                    pool.finish_processing(&cleanup_id);
                }
            }
            Err(format!(
                "failed to join native {label} streamed encoder: {error}"
            ))
        }
    }
}

#[tauri::command(async)]
pub(crate) async fn native_media_inlay_output_read(
    app: AppHandle,
    output_id: String,
    start: u64,
    end_exclusive: u64,
) -> Result<Vec<u8>, String> { let _command = risunest_ir::wait_span!("cmd:native_media_inlay_output_read");
    logged("native_media_inlay_output_read", async move {
        tauri::async_runtime::spawn_blocking(move || {
            let _operation = app
                .state::<PersistentStoreState>()
                .admit_renderer_operation()
                .map_err(|error| error.to_string())?;
            app.state::<NativeMediaIpcState>()
                .pool
                .lock()
                .map_err(|error| format!("native media transfer mutex poisoned: {error}"))?
                .read_download(&output_id, start, end_exclusive)
        })
        .await
        .map_err(|error| format!("failed to join native media output read operation: {error}"))?
    }.await)
}

#[tauri::command]
pub(crate) fn native_media_inlay_output_cancel(
    state: tauri::State<'_, NativeMediaIpcState>,
    output_id: String,
) -> Result<(), String> { let _command = risunest_ir::wait_span!("cmd:native_media_inlay_output_cancel");
    logged("native_media_inlay_output_cancel", (|| {
        state
            .pool
            .lock()
            .map_err(|error| format!("native media transfer mutex poisoned: {error}"))?
            .cancel_renderer(&output_id);
        Ok(())
    })())
}

/// The page document that asked for a transfer. One that a later page replaced gets none.
pub(crate) struct TransferRequester<'a> {
    pub(crate) store: &'a PersistentStoreState,
    pub(crate) document: Option<String>,
}

impl TransferRequester<'_> {
    /// Returns the owner to record. Callers hold the transfer lock, which the
    /// release of a replaced page's transfers also takes.
    fn admit(self) -> Result<Option<String>, String> {
        self.store
            .refuse_replaced_document(self.document.as_deref())
            .map_err(|error| error.to_string())?;
        Ok(self.document)
    }
}

pub(super) fn encode_direct(
    state: &NativeMediaIpcState,
    id: &str,
    data: &[u8],
    name: &str,
    options: Option<InlayEncodeOptions>,
    requester: Option<TransferRequester<'_>>,
) -> Result<EncodedInlayIpcResult, String> {
    encode_direct_request(state, data, EncodeRequest::Inlay { id: id.to_owned(), name: name.to_owned(), options }, requester)
}

fn encode_direct_request<E: MediaRequest>(
    state: &NativeMediaIpcState, data: &[u8], request: E, requester: Option<TransferRequester<'_>>,
) -> Result<EncodedInlayIpcResult<E::Metadata>, String> {
    let label = request.label();
    if data.len() > NATIVE_MEDIA_IPC_CHUNK_BYTES {
        return Err(format!("native {label} direct encoder input exceeds one IPC chunk"));
    }
    let (output_id, generation) = {
        let mut pool = state
            .pool
            .lock()
            .map_err(|error| format!("native media transfer mutex poisoned: {error}"))?;
        let owner = requester.map(TransferRequester::admit).transpose()?.flatten();
        let begun = pool.begin_direct_processing(data.len() as u64)?;
        pool.assign_owner(&begun.0, owner);
        begun
    };
    let _admission = state.admit_processing(&output_id)?;
    let encoded = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        request.encode(data)
    })) {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => {
            if let Ok(mut pool) = state.pool.lock() {
                pool.finish_processing(&output_id);
            }
            return Err(error);
        }
        Err(_) => {
            if let Ok(mut pool) = state.pool.lock() {
                pool.finish_processing(&output_id);
            }
            return Err(format!("native {label} encoder panicked"));
        }
    };
    finish_encoded_result(state, output_id, generation, encoded)
}

/// Processing whose input the renderer did not send. It runs alone, as every
/// encoder does, and a renderer that changes session or replaces the page
/// that asked stops its output from being delivered.
pub(super) struct DirectProcessing<'a> {
    state: &'a NativeMediaIpcState,
    id: String,
    generation: u64,
    _admission: MutexGuard<'a, ()>,
}

impl<'a> DirectProcessing<'a> {
    pub(super) fn begin(
        state: &'a NativeMediaIpcState,
        requester: Option<TransferRequester<'_>>,
    ) -> Result<Self, String> {
        let (id, generation) = {
            let mut pool = state
                .pool
                .lock()
                .map_err(|error| format!("native media transfer mutex poisoned: {error}"))?;
            let owner = requester.map(TransferRequester::admit).transpose()?.flatten();
            let begun = pool.begin_direct_processing(0)?;
            pool.assign_owner(&begun.0, owner);
            begun
        };
        let admission = state.admit_processing(&id)?;
        Ok(Self { state, id, generation, _admission: admission })
    }

    pub(super) fn deliver<M>(self, data: Vec<u8>, metadata: M) -> Result<EncodedInlayIpcResult<M>, String> {
        finish_output(self.state, self.id.clone(), self.generation, Cow::Owned(data), metadata)
    }
}

impl Drop for DirectProcessing<'_> {
    fn drop(&mut self) {
        // A delivered output already left the processing state, so this only ends undelivered work.
        if let Ok(mut pool) = self.state.pool.lock() {
            pool.finish_processing(&self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn persona_png_streams_the_card_in_both_directions() {
        let directory = tempfile::tempdir().unwrap();
        let app = crate::test_app::mock_app();
        app.manage(PersistentStoreState::default());
        app.manage(NativeMediaIpcState::default());
        let state = app.state::<NativeMediaIpcState>();
        state.configure(directory.path().to_owned()).unwrap();
        let store = app.state::<PersistentStoreState>();
        store.claim_renderer_document("picker").unwrap();

        let transfer = |source: &[u8], request: PersonaPng| {
            let upload_id = uuid::Uuid::new_v4().to_string();
            {
                let mut pool = state.pool.lock().unwrap();
                pool.open(upload_id.clone(), source.len() as u64, state.create_spool().unwrap()).unwrap();
                pool.assign_owner(&upload_id, Some("picker".to_owned()));
                for (index, chunk) in source.chunks(NATIVE_MEDIA_IPC_CHUNK_BYTES).enumerate() {
                    pool.append(&upload_id, (index * NATIVE_MEDIA_IPC_CHUNK_BYTES) as u64, chunk).unwrap();
                }
            }
            let result = tauri::async_runtime::block_on(encode_uploaded(app.handle().clone(), upload_id, request)).unwrap();
            assert!(result.data.is_none() && !result.source_kept);
            let id = result.output_id.unwrap();
            let mut output = Vec::new();
            let mut pool = state.pool.lock().unwrap();
            while (output.len() as u64) < result.output_size {
                let start = output.len() as u64;
                let end = (start + NATIVE_MEDIA_IPC_CHUNK_BYTES as u64).min(result.output_size);
                output.extend(pool.read_download(&id, start, end).unwrap());
            }
            pool.cancel_renderer(&id);
            assert_eq!(pool.reserved_bytes, 0);
            output
        };

        let card = serde_json::json!({
            "name": "다람쥐",
            "personaPrompt": "🌰".repeat(NATIVE_MEDIA_IPC_CHUNK_BYTES / 4),
        });
        let json = serde_json::to_vec(&card).unwrap();
        let png = transfer(&json, PersonaPng { card_bytes: Some(json.len()), default_icon: true });
        let icon = image::load_from_memory(&png).unwrap().into_rgb8();
        assert_eq!(icon.dimensions(), (256, 256));
        assert!(icon.pixels().all(|pixel| pixel.0 == [100, 116, 139]));
        let imported = transfer(&png, PersonaPng { card_bytes: None, default_icon: false });
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&imported).unwrap(), card);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn persona_png_separates_the_card_from_the_selected_icon() {
        let state = NativeMediaIpcState::default();
        let icon = super::super::tests::encoded_fixture(ImageFormat::Png, 6, 4);
        let invoke = |data: &[u8], card_bytes, default_icon| {
            encode_direct_request(&state, data, PersonaPng { card_bytes, default_icon }, None)
        };
        assert_eq!(invoke(&icon, None, false).unwrap().data.unwrap(), b"null");
        let json = r#"{"name":"다람쥐","personaPrompt":"🌰","note":"memo"}"#.as_bytes();
        let input = [json, &icon].concat();
        let png = invoke(&input, Some(json.len()), false).unwrap().data.unwrap();
        assert_eq!(image::load_from_memory(&png).unwrap().into_rgba8().dimensions(), (6, 4));
        let imported = invoke(&png, None, false).unwrap().data.unwrap();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&imported).unwrap(),
            serde_json::from_slice::<serde_json::Value>(json).unwrap());
        assert!(invoke(&input, Some(json.len()), true).is_err());
        assert!(invoke(&input, Some(json.len() - 1), false).is_err());
        assert!(invoke(&input, Some(input.len() + 1), false).is_err());
        assert!(invoke(&icon, None, true).is_err());
        assert_eq!(state.pool.lock().unwrap().reserved_bytes, 0);
    }

    #[test]
    fn canvas_encoding_returns_webp_and_releases_invalid_inputs() {
        let state = super::NativeMediaIpcState::default();
        let request = || super::EncodeRequest::CanvasWebp { width: 1, height: 1, quality: 0.85 };
        let result = super::encode_direct_request(&state, &[20, 40, 80, 128], request(), None).unwrap();
        assert!(!result.source_kept);
        let decoded = image::load_from_memory(result.data.as_ref().unwrap()).unwrap().into_rgba8();
        assert_eq!(decoded.dimensions(), (1, 1));
        assert_eq!(decoded.get_pixel(0, 0)[3], 128);
        assert!(super::encode_direct_request(&state, &[0; 3], request(), None).is_err());
        assert!(state.pool.lock().unwrap().transfers.is_empty());
        assert_eq!(state.pool.lock().unwrap().reserved_bytes, 0);
    }

    #[test]
    fn canvas_png_encoding_returns_png_and_releases_declined_inputs() {
        let state = super::NativeMediaIpcState::default();
        let jpeg = super::super::tests::encoded_fixture(image::ImageFormat::Jpeg, 6, 4);
        let result = super::encode_direct_request(&state, &jpeg, super::EncodeRequest::CanvasPng, None).unwrap();
        let png = result.data.as_ref().unwrap();
        assert_eq!(image::guess_format(png).unwrap(), image::ImageFormat::Png);
        assert_eq!(image::load_from_memory(png).unwrap().into_rgba8().dimensions(), (6, 4));
        let gif = super::super::tests::encoded_fixture(image::ImageFormat::Gif, 6, 4);
        assert_eq!(
            super::encode_direct_request(&state, &gif, super::EncodeRequest::CanvasPng, None).err().as_deref(),
            Some(super::super::canvas::PNG_DECLINED),
        );
        assert!(state.pool.lock().unwrap().transfers.is_empty());
        assert_eq!(state.pool.lock().unwrap().reserved_bytes, 0);
    }

    #[test]
    fn queued_direct_encoders_do_not_start_before_admission_and_cancel_without_leaking() {
        let state = super::NativeMediaIpcState::default();
        let admission = state.processing.lock().unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            for _ in 0..2 {
                let send = send.clone();
                let state = &state;
                scope.spawn(move || {
                    send.send(super::encode_direct(state, "synthetic", b"original", "file.bin", None, None)).unwrap();
                });
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while state.pool.lock().unwrap().transfers.len() != 2 {
                assert!(std::time::Instant::now() < deadline, "workers did not reserve their inputs");
                std::thread::yield_now();
            }
            assert!(receive.try_recv().is_err());
            state.reset_renderer_session().unwrap();
            drop(admission);
            for _ in 0..2 {
                assert!(receive.recv().unwrap().err().expect("cancelled operation").contains("cancelled"));
            }
        });
        assert!(state.pool.lock().unwrap().transfers.is_empty());
        assert_eq!(state.pool.lock().unwrap().reserved_bytes, 0);
        let result = super::encode_direct(&state, "next", b"original", "file.bin", None, None).unwrap();
        assert!(result.source_kept && result.data.is_none());
        assert_eq!(result.output_size, b"original".len() as u64);
    }

    #[test]
    fn a_later_page_document_ends_the_transfers_earlier_documents_asked_for() {
        let store = crate::persistent_store::PersistentStoreState::default();
        let state = super::NativeMediaIpcState::default();
        let requester = |document: &str| Some(super::TransferRequester { store: &store, document: Some(document.to_owned()) });
        let upload = |owner: Option<&str>| {
            let id = uuid::Uuid::new_v4().to_string();
            let mut pool = state.pool.lock().unwrap();
            pool.open(id.clone(), NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 + 1, spool()).unwrap();
            pool.assign_owner(&id, owner.map(str::to_owned));
            id
        };
        let replaced = |document: &str| store.is_replaced_document(document);
        assert!(store.claim_renderer_document("first").unwrap());
        let outgoing = upload(Some("first"));
        let unnamed = upload(None);
        let admission = state.processing.lock().unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            for document in [Some("first"), None] {
                let send = send.clone();
                let state = &state;
                scope.spawn(move || {
                    send.send((document, super::encode_direct(state, "synthetic", b"original", "file.bin", None, document.and_then(requester)))).unwrap();
                });
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while state.pool.lock().unwrap().transfers.len() != 4 {
                assert!(std::time::Instant::now() < deadline, "workers did not reserve their inputs");
                std::thread::yield_now();
            }
            assert!(store.claim_renderer_document("second").unwrap());
            state.release_replaced_documents(&replaced).unwrap();
            drop(admission);
            for _ in 0..2 {
                let (document, result) = receive.recv().unwrap();
                match document {
                    Some(_) => assert!(result.err().expect("the replaced page's encoder ran").contains("cancelled")),
                    None => assert!(result.unwrap().source_kept),
                }
            }
        });
        let mut pool = state.pool.lock().unwrap();
        assert!(pool.append(&outgoing, 0, &[1]).is_err());
        assert_eq!(pool.append(&unnamed, 0, &[1]).unwrap(), 1);
        drop(pool);
        let late = super::encode_direct(&state, "late", b"original", "file.bin", None, requester("first"));
        assert!(late.err().expect("a replaced page started an encoder").contains("replaced"));
        assert!(super::encode_direct(&state, "current", b"original", "file.bin", None, requester("second")).is_ok());
        // A cleanup that runs after the current page opened a transfer leaves it open.
        let current = upload(Some("second"));
        state.release_replaced_documents(&replaced).unwrap();
        assert_eq!(state.pool.lock().unwrap().append(&current, 0, &[1]).unwrap(), 1);
    }

    #[test]
    fn poisoned_processing_admission_releases_the_reserved_slot() {
        let state = super::NativeMediaIpcState::default();
        let _ = std::panic::catch_unwind(|| {
            let _guard = state.processing.lock().unwrap();
            panic!("synthetic worker failure");
        });
        assert!(super::encode_direct(&state, "synthetic", b"original", "file.bin", None, None).is_err());
        assert!(state.pool.lock().unwrap().transfers.is_empty());
        assert_eq!(state.pool.lock().unwrap().reserved_bytes, 0);
    }

    use super::*;
    use crate::native_media::InlayEncodeFormat;
    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
    use std::io::Cursor;

    fn spool() -> tempfile::NamedTempFile {
        tempfile::NamedTempFile::new().unwrap()
    }

    #[test]
    fn upload_enforces_offsets_lengths_capacity_and_reset_cleanup() {
        let mut pool = TransferPool::default();
        let id = uuid::Uuid::new_v4().to_string();
        pool.open(id.clone(), NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 + 1, spool())
            .unwrap();
        assert!(pool.append(&id, 1, &[1]).is_err());
        assert!(pool
            .append(&id, 0, &vec![1; NATIVE_MEDIA_IPC_CHUNK_BYTES + 1])
            .is_err());
        assert_eq!(
            pool.append(&id, 0, &vec![1; NATIVE_MEDIA_IPC_CHUNK_BYTES])
                .unwrap(),
            NATIVE_MEDIA_IPC_CHUNK_BYTES as u64
        );
        assert!(pool
            .append(&id, NATIVE_MEDIA_IPC_CHUNK_BYTES as u64, &[2, 3])
            .is_err());
        assert_eq!(
            pool.append(&id, NATIVE_MEDIA_IPC_CHUNK_BYTES as u64, &[2])
                .unwrap(),
            NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 + 1
        );
        assert_eq!(pool.transfers.len(), 1);
        pool.reset_renderer_session();
        assert!(pool.transfers.is_empty());
        assert_eq!(pool.reserved_bytes, 0);
    }

    #[test]
    fn processing_survives_until_output_transition_and_old_generation_cannot_reinsert() {
        let mut pool = TransferPool::default();
        let id = uuid::Uuid::new_v4().to_string();
        pool.open(id.clone(), NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 + 1, spool())
            .unwrap();
        pool.append(&id, 0, &vec![1; NATIVE_MEDIA_IPC_CHUNK_BYTES])
            .unwrap();
        pool.append(&id, NATIVE_MEDIA_IPC_CHUNK_BYTES as u64, &[2])
            .unwrap();
        let input = pool.begin_uploaded_processing(&id).unwrap();
        assert!(matches!(
            pool.transfers.get(&id),
            Some(Transfer::Processing(_))
        ));
        pool.reset_renderer_session();
        let output = spool();
        let output_id = uuid::Uuid::new_v4().to_string();
        assert!(pool
            .complete_download(&input.id, output_id, input.generation, 70_000, output)
            .is_err());
        assert!(pool.transfers.is_empty());
        assert_eq!(pool.reserved_bytes, 0);
    }

    #[test]
    fn download_ranges_are_sequential_and_bounded() {
        let mut pool = TransferPool::default();
        let (id, generation) = pool.begin_direct_processing(3).unwrap();
        let mut file = spool();
        file.write_all(&vec![7; NATIVE_MEDIA_IPC_CHUNK_BYTES + 2])
            .unwrap();
        pool.reserve_encoded_output(&id, generation, NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 + 2)
            .unwrap();
        pool.complete_download(
            &id,
            id.clone(),
            generation,
            NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 + 2,
            file,
        )
        .unwrap();
        assert_eq!(
            pool.read_download(&id, 0, NATIVE_MEDIA_IPC_CHUNK_BYTES as u64)
                .unwrap()
                .len(),
            NATIVE_MEDIA_IPC_CHUNK_BYTES
        );
        assert_eq!(
            pool.read_download(
                &id,
                NATIVE_MEDIA_IPC_CHUNK_BYTES as u64,
                NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 + 2,
            )
            .unwrap(),
            vec![7, 7]
        );
        pool.cancel(&id);
        assert_eq!(pool.reserved_bytes, 0);

        let (wrong_offset_id, generation) = pool.begin_direct_processing(1).unwrap();
        let mut file = spool();
        file.write_all(&[1, 2]).unwrap();
        pool.reserve_encoded_output(&wrong_offset_id, generation, 2)
            .unwrap();
        pool.complete_download(
            &wrong_offset_id,
            wrong_offset_id.clone(),
            generation,
            2,
            file,
        )
        .unwrap();
        assert!(pool.read_download(&wrong_offset_id, 1, 2).is_err());
        assert!(!pool.transfers.contains_key(&wrong_offset_id));

        let (oversized_id, generation) = pool.begin_direct_processing(1).unwrap();
        let mut file = spool();
        file.write_all(&vec![1; NATIVE_MEDIA_IPC_CHUNK_BYTES + 1])
            .unwrap();
        pool.reserve_encoded_output(
            &oversized_id,
            generation,
            NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 + 1,
        )
        .unwrap();
        pool.complete_download(
            &oversized_id,
            oversized_id.clone(),
            generation,
            NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 + 1,
            file,
        )
        .unwrap();
        assert!(pool
            .read_download(&oversized_id, 0, NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 + 1,)
            .is_err());
        assert!(!pool.transfers.contains_key(&oversized_id));
    }

    #[test]
    fn enforces_transfer_count_and_reserved_byte_quotas() {
        let mut pool = TransferPool::default();
        for _ in 0..MAX_CONCURRENT_NATIVE_MEDIA_TRANSFERS {
            pool.open(
                uuid::Uuid::new_v4().to_string(),
                NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 + 1,
                spool(),
            )
            .unwrap();
        }
        assert!(pool
            .open(
                uuid::Uuid::new_v4().to_string(),
                NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 + 1,
                spool(),
            )
            .is_err());

        let mut quota_pool = TransferPool::default();
        quota_pool
            .open(
                uuid::Uuid::new_v4().to_string(),
                MAX_NATIVE_MEDIA_TRANSFER_BYTES,
                spool(),
            )
            .unwrap();
        quota_pool
            .open(
                uuid::Uuid::new_v4().to_string(),
                MAX_NATIVE_MEDIA_TRANSFER_BYTES,
                spool(),
            )
            .unwrap();
        assert!(quota_pool
            .open(
                uuid::Uuid::new_v4().to_string(),
                NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 + 1,
                spool(),
            )
            .is_err());
        assert_eq!(
            quota_pool.reserved_bytes,
            MAX_TOTAL_NATIVE_MEDIA_TRANSFER_BYTES
        );
    }

    #[test]
    fn oversized_encoded_output_releases_processing_reservation() {
        let mut pool = TransferPool::default();
        let (id, generation) = pool.begin_direct_processing(1).unwrap();
        let file = spool();

        assert!(pool
            .complete_download(
                &id,
                id.clone(),
                generation,
                MAX_NATIVE_MEDIA_TRANSFER_BYTES + 1,
                file,
            )
            .is_err());
        assert!(pool.transfers.is_empty());
        assert_eq!(pool.reserved_bytes, 0);
    }

    #[test]
    fn renderer_cancel_keeps_processing_capacity_reserved_until_worker_finishes() {
        let mut pool = TransferPool::default();
        let (id, _) = pool.begin_direct_processing(7).unwrap();

        pool.cancel_renderer(&id);

        assert!(matches!(
            pool.transfers.get(&id),
            Some(Transfer::Processing(Processing {
                cancelled: true,
                ..
            }))
        ));
        assert_eq!(pool.reserved_bytes, 7);
        pool.finish_processing(&id);
        assert!(pool.transfers.is_empty());
        assert_eq!(pool.reserved_bytes, 0);
    }

    #[test]
    fn wrong_phase_output_read_does_not_cancel_processing() {
        let mut pool = TransferPool::default();
        let (id, _) = pool.begin_direct_processing(9).unwrap();

        assert!(pool.read_download(&id, 0, 1).is_err());

        assert!(matches!(
            pool.transfers.get(&id),
            Some(Transfer::Processing(Processing {
                cancelled: false,
                ..
            }))
        ));
        assert_eq!(pool.reserved_bytes, 9);
    }

    #[test]
    fn duplicate_finish_does_not_cancel_the_active_worker() {
        let mut pool = TransferPool::default();
        let id = uuid::Uuid::new_v4().to_string();
        pool.open(id.clone(), NATIVE_MEDIA_IPC_CHUNK_BYTES as u64 + 1, spool())
            .unwrap();
        pool.append(&id, 0, &vec![1; NATIVE_MEDIA_IPC_CHUNK_BYTES])
            .unwrap();
        pool.append(&id, NATIVE_MEDIA_IPC_CHUNK_BYTES as u64, &[2])
            .unwrap();
        pool.begin_uploaded_processing(&id).unwrap();

        assert!(pool.begin_uploaded_processing(&id).is_err());
        assert!(matches!(
            pool.transfers.get(&id),
            Some(Transfer::Processing(Processing {
                cancelled: false,
                ..
            }))
        ));
    }

    #[test]
    fn encoded_output_quota_is_reserved_before_spooling() {
        let mut pool = TransferPool::default();
        let first = uuid::Uuid::new_v4().to_string();
        let second = uuid::Uuid::new_v4().to_string();
        pool.open(first, MAX_NATIVE_MEDIA_TRANSFER_BYTES, spool())
            .unwrap();
        pool.open(second, MAX_NATIVE_MEDIA_TRANSFER_BYTES - 1, spool())
            .unwrap();
        let (processing_id, generation) = pool.begin_direct_processing(1).unwrap();

        assert!(pool
            .reserve_encoded_output(&processing_id, generation, 2)
            .is_err());
        assert_eq!(pool.reserved_bytes, MAX_TOTAL_NATIVE_MEDIA_TRANSFER_BYTES);
        assert!(matches!(
            pool.transfers.get(&processing_id),
            Some(Transfer::Processing(Processing {
                reserved_bytes: 1,
                ..
            }))
        ));
    }

    #[test]
    fn configure_removes_only_recognized_stale_spools() {
        let directory = tempfile::tempdir().unwrap();
        let stale = directory.path().join(".risunest-native-media-stale");
        let unrelated = directory.path().join("keep.txt");
        fs::write(&stale, b"stale").unwrap();
        fs::write(&unrelated, b"keep").unwrap();
        let state = NativeMediaIpcState::default();

        state.configure(directory.path().to_owned()).unwrap();
        let spool = state.create_spool().unwrap();

        assert!(!stale.exists());
        assert!(unrelated.exists());
        assert_eq!(spool.path().parent(), Some(directory.path()));
        assert!(spool
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".risunest-native-media-"));
    }

    #[test]
    fn streamed_images_reach_the_renderer_through_the_product_encoder() {
        for format in [InlayEncodeFormat::Original, InlayEncodeFormat::Png] {
            streamed_image_reaches_the_renderer(format);
        }
    }

    fn streamed_image_reaches_the_renderer(format: InlayEncodeFormat) {
        let directory = tempfile::tempdir().unwrap();
        let state = NativeMediaIpcState::default();
        state.configure(directory.path().to_owned()).unwrap();
        let image = DynamicImage::ImageRgba8(RgbaImage::from_fn(320, 320, |x, y| {
            let value = x
                .wrapping_mul(0x9e37_79b9)
                .rotate_left(y % 31)
                .wrapping_add(y.wrapping_mul(0x85eb_ca6b));
            Rgba([value as u8, (value >> 8) as u8, (value >> 16) as u8, 255])
        }));
        let mut encoded = Cursor::new(Vec::new());
        image.write_to(&mut encoded, ImageFormat::Png).unwrap();
        let source = encoded.into_inner();
        assert!(source.len() > NATIVE_MEDIA_IPC_CHUNK_BYTES);
        let upload_id = uuid::Uuid::new_v4().to_string();
        state
            .pool
            .lock()
            .unwrap()
            .open(
                upload_id.clone(),
                source.len() as u64,
                state.create_spool().unwrap(),
            )
            .unwrap();
        for (index, chunk) in source.chunks(NATIVE_MEDIA_IPC_CHUNK_BYTES).enumerate() {
            state
                .pool
                .lock()
                .unwrap()
                .append(
                    &upload_id,
                    (index * NATIVE_MEDIA_IPC_CHUNK_BYTES) as u64,
                    chunk,
                )
                .unwrap();
        }
        let input = state
            .pool
            .lock()
            .unwrap()
            .begin_uploaded_processing(&upload_id)
            .unwrap();
        let (input, uploaded) = read_processing_input(input).unwrap();
        assert_eq!(uploaded, source);
        let processing_id = input.id;
        let generation = input.generation;
        drop(input.file);
        let kept = format == InlayEncodeFormat::Original;
        let options = InlayEncodeOptions {
            format,
            ..InlayEncodeOptions::default()
        };
        let expected = encode_inlay_image("synthetic-round-trip", &source, "synthetic.png", Some(options.clone()))
            .unwrap()
            .data
            .into_owned();
        let result = finish_encoded_result(
            &state,
            processing_id,
            generation,
            encode_inlay_image("synthetic-round-trip", &uploaded, "synthetic.png", Some(options)).unwrap(),
        )
        .unwrap();
        assert!(result.data.is_none());
        assert_eq!(result.output_size, expected.len() as u64);
        if kept {
            // The renderer keeps its own bytes, so nothing is spooled or reserved.
            assert!(result.source_kept);
            assert!(result.output_id.is_none());
            assert_eq!(expected, source);
            assert!(state.pool.lock().unwrap().transfers.is_empty());
        } else {
            assert!(!result.source_kept);
            assert!(expected.len() > NATIVE_MEDIA_IPC_CHUNK_BYTES);
            let output_id = result.output_id.unwrap();
            let mut downloaded = Vec::with_capacity(expected.len());
            for start in (0..expected.len()).step_by(NATIVE_MEDIA_IPC_CHUNK_BYTES) {
                let end = (start + NATIVE_MEDIA_IPC_CHUNK_BYTES).min(expected.len());
                downloaded.extend(
                    state
                        .pool
                        .lock()
                        .unwrap()
                        .read_download(&output_id, start as u64, end as u64)
                        .unwrap(),
                );
            }
            assert_eq!(downloaded, expected);
            state.pool.lock().unwrap().cancel_renderer(&output_id);
        }
        assert_eq!(state.pool.lock().unwrap().reserved_bytes, 0);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}
