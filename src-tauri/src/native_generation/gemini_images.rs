use super::{
    host_port::HostPort,
    ollama_transport::{self as transport, Failure, Stage, TransportContext},
    operation::Owner,
    owner::{joined, segment, OwnerStore, ReceiveWait},
    provider_http::diagnostic,
};
use crate::{
    native_media::{self, ipc::NativeMediaIpcState, InlayEncodeOptions, InlayImageMetadata},
    persistent_store::generation::PreparedInlay,
};
use risunest_ir::{Budget, Charge, Text};
use std::{borrow::Cow, sync::{Arc, Mutex, PoisonError}};
use tauri::{Manager, Runtime};

#[path = "gemini_image_body.rs"]
mod body;
pub(super) use body::{ImageBody, ImageData};

pub(super) type Encoder = Arc<dyn Fn(&str, Vec<u8>, InlayEncodeOptions) -> Result<(Vec<u8>, InlayImageMetadata), String> + Send + Sync>;

pub(super) fn encoder<R: Runtime>(app: tauri::AppHandle<R>) -> Option<Encoder> {
    app.try_state::<NativeMediaIpcState>()?;
    Some(Arc::new(move |id, bytes, options| {
        native_media::encode_generated_inlay(&app.state::<NativeMediaIpcState>(), id, bytes, options)
    }))
}

// Only a claimed ordinary Send owns this capability. Each retry must use its newly issued dispatch.
pub(super) struct Writer {
    pub(super) encode: Encoder,
    pub(super) options: InlayEncodeOptions,
    pub(super) access: Arc<dyn OwnerStore>,
    pub(super) receive: Arc<ReceiveWait>,
    pub(super) owner: Owner,
    pub(super) lifecycle: String,
    pub(super) dispatch: Arc<Mutex<Option<String>>>,
    pub(super) port: Option<Arc<HostPort>>,
    pub(super) ids: Mutex<Vec<String>>,
}

fn failure(detail: &'static str) -> Failure {
    diagnostic("decode", Stage::BufferedJson, Some(detail), None, None)
}

/// The ASCII characters of `text`, which is all that base64 has.
fn characters(text: &Text) -> Option<Cow<'_, str>> {
    if let Some(text) = text.as_unicode() { return Some(Cow::Borrowed(text)); }
    text.units().map(|unit| u8::try_from(unit).ok().filter(u8::is_ascii).map(char::from)).collect::<Option<String>>().map(Cow::Owned)
}

/// Appends what `encoded` holds, as fetch(data:...;base64,...) reads it: unpadded input and ASCII whitespace are allowed.
/// Never construct the data URL.
fn image_bytes(encoded: &[u8], bytes: &mut Vec<u8>) -> Result<(), Failure> {
    let mut decoder = data_url::forgiving_base64::Decoder::new(|chunk| {
        bytes.extend_from_slice(chunk);
        Ok::<_, ()>(())
    });
    decoder.feed(encoded).map_err(|_| failure("image-base64"))?;
    decoder.finish().map_err(|_| failure("image-base64"))
}

fn decode(data: Text, budget: &Budget) -> Result<(Vec<u8>, Charge), Failure> {
    let at = |error| transport::at(Stage::BufferedJson, error);
    budget.work(data.len_units()).map_err(at)?;
    let capacity = data.len_units().checked_mul(3).ok_or(Failure::Limit("image-bytes"))? / 4;
    if capacity > native_media::MAX_NEW_INLAY_INPUT_BYTES { return Err(Failure::Limit("image-bytes")); }
    let charge = budget.reserve_owned(capacity).map_err(at)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(capacity).map_err(|_| Failure::Allocation)?;
    image_bytes(characters(&data).ok_or_else(|| failure("image-base64"))?.as_bytes(), &mut bytes)?;
    if bytes.is_empty() { return Err(failure("image-base64")); }
    Ok((bytes, charge))
}

impl Writer {
    pub(super) fn take_ids(&self) -> Vec<String> {
        std::mem::take(&mut *self.ids.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub(super) async fn publish(self: &Arc<Self>, id: String, data: ImageData, context: &TransportContext) -> Result<(), Failure> {
        let failed = || if context.cancel.is_cancelled() { Failure::Cancelled } else { failure("image-publication") };
        let dispatch = self.dispatch.lock().unwrap_or_else(PoisonError::into_inner).clone().ok_or_else(failed)?;
        let (writer, checked) = (self.clone(), dispatch.clone());
        let root = joined(segment(&self.access, move |store| {
            store.generation_inlay_root(&writer.owner, &writer.lifecycle, &checked)
        })).await.map_err(|_| failed())?;
        // Always join the blocking work. Even a Stop during CAS preparation must release its pin.
        let (writer, budget) = (self.clone(), context.budget.clone());
        let (id, prepared) = tokio::task::spawn_blocking(move || {
            let (bytes, _charges) = match data {
                ImageData::Text(text) => decode(text, &budget).map(|(bytes, charge)| (bytes, vec![charge]))?,
                ImageData::Bytes { data, charges } => (data, charges),
            };
            let capacity = bytes.capacity();
            let at = |error| transport::at(Stage::BufferedJson, error);
            budget.check().map_err(at)?;
            let (encoded, metadata) = (writer.encode)(&id, bytes, writer.options.clone()).map_err(|_| failure("image-encoding"))?;
            let _extra = budget.reserve_owned(encoded.capacity().saturating_sub(capacity)).map_err(at)?;
            let prepared = PreparedInlay::prepare(&root, encoded, metadata).map_err(|_| failure("image-storage"))?;
            Ok::<_, Failure>((id, prepared))
        }).await.map_err(|_| failed())??;
        let (writer, cancel) = (self.clone(), context.cancel.flag());
        let revision = joined(self.receive.segment(&self.access, move |store, _| {
            store.generation_publish_inlay(&writer.owner, &writer.lifecycle, &dispatch, &cancel, prepared)
        })).await.map_err(|_| failed())?;
        self.ids.lock().unwrap_or_else(PoisonError::into_inner).push(id);
        if context.cancel.is_cancelled() { return Err(Failure::Cancelled); }
        if let Some(port) = &self.port { port.inlay_published(revision); }
        Ok(())
    }
}
