//! Draws a stored image for the chat copy the way the WebView canvas draws it: at
//! its own size, upright, in sRGB, on black, as a JPEG. Whatever this cannot
//! reproduce is answered as unsupported, and the canvas path runs instead.

use super::ipc::{DirectProcessing, EncodedInlayIpcResult, NativeMediaIpcState, TransferRequester};
use super::provider_image::{self, Header, Target, MEMORY_BUDGET_BYTES};
use crate::asset_repository::{ObjectPart, PayloadCas};
use crate::native_log::logged;
use crate::persistent_store::PersistentStoreState;
use crate::trust_boundary::is_lower_hex_byte;
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ExtendedColorType, ImageEncoder, RgbImage};
use serde::Serialize;
use tauri::{AppHandle, Manager, Runtime};

/// The longest request target the media server answers.
const MAX_REQUEST_TARGET: usize = 16_384;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CopyRenditionMetadata {
    mime: &'static str,
    width: u32,
    height: u32,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum CopyRendition {
    /// The canvas path draws it instead.
    Unsupported { reason: &'static str },
    Converted { output: EncodedInlayIpcResult<CopyRenditionMetadata> },
}

/// A stored object the media server serves whole under its own URL.
#[derive(Debug, PartialEq)]
struct StoredObject {
    hash: String,
    mime: String,
    size: u64,
}

#[tauri::command(async)]
pub(crate) async fn native_media_copy_rendition(
    app: AppHandle,
    source: String,
    quality: f64,
    document: Option<String>,
) -> Result<CopyRendition, String> { let _command = risunest_ir::wait_span!("cmd:native_media_copy_rendition");
    logged("native_media_copy_rendition", async move {
        tauri::async_runtime::spawn_blocking(move || copy_rendition(&app, &source, jpeg_quality(quality), document))
            .await
            .map_err(|error| format!("failed to join the native copy rendition: {error}"))?
    }.await)
}

fn copy_rendition<R: Runtime>(
    app: &AppHandle<R>,
    source: &str,
    quality: u8,
    document: Option<String>,
) -> Result<CopyRendition, String> {
    let Some(object) = stored_object(source) else {
        return Ok(CopyRendition::Unsupported { reason: "source" });
    };
    let store = app.state::<PersistentStoreState>();
    let _operation = store
        .admit_renderer_operation()
        .map_err(|error| error.to_string())?;
    let root = crate::app_paths::data_root(app)?;
    render(
        &object,
        |hash, size| PayloadCas::new(&root)?.read_object_part(hash, 0, size, size),
        &app.state::<NativeMediaIpcState>(),
        Some(TransferRequester { store: &store, document }),
        quality,
    )
}

/// The JPEG quality a Chromium canvas encodes `quality` at: hundredths from 0 to 1,
/// and its default of 92 for anything else.
fn jpeg_quality(quality: f64) -> u8 {
    if (0.0..=1.0).contains(&quality) {
        ((quality * 100.0 + 0.5) as u8).max(1)
    } else {
        92
    }
}

/// The object the media server answers `source` with, read as the server reads its
/// own URLs: a loopback port, a 32-digit capability, then a CAS object key with its
/// type and size and nothing else. Whether the capability is the live server's is
/// for the page to check.
fn stored_object(source: &str) -> Option<StoredObject> {
    let url = url::Url::parse(source).ok()?;
    if url.scheme() != "http"
        || url.host_str() != Some("127.0.0.1")
        || url.port().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let (capability, object) = url.path().strip_prefix('/')?.split_once('/')?;
    if capability.len() != 32 || !capability.bytes().all(is_lower_hex_byte) {
        return None;
    }
    let query = url.query().map(|query| format!("?{query}")).unwrap_or_default();
    if url.path().len() + query.len() > MAX_REQUEST_TARGET {
        return None;
    }
    let served = format!("http://risuasset.localhost/{object}{query}");
    let hash = super::cas_content_hash(&super::decode_physical_key(&served)?)?;
    let (mime, size) = super::cas_descriptor(&served)?;
    Some(StoredObject { hash, mime, size })
}

/// Answers for `object`, which `read` returns whole.
fn render(
    object: &StoredObject,
    read: impl FnOnce(&str, u64) -> std::io::Result<ObjectPart>,
    ipc: &NativeMediaIpcState,
    requester: Option<TransferRequester<'_>>,
    quality: u8,
) -> Result<CopyRendition, String> {
    if object.size > MEMORY_BUDGET_BYTES {
        return Ok(CopyRendition::Unsupported { reason: "memory" });
    }
    let processing = DirectProcessing::begin(ipc, requester)?;
    // A panic anywhere while the processing slot is held answers like an image this
    // cannot draw, and leaves the slot whole for the next encoder.
    let held = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| render_held(object, read, quality)));
    let (data, width, height) = match held {
        Ok(Ok(Ok(rendered))) => rendered,
        Ok(Ok(Err(reason))) => return Ok(CopyRendition::Unsupported { reason }),
        Ok(Err(error)) => return Err(error),
        Err(_) => return Ok(CopyRendition::Unsupported { reason: "panic" }),
    };
    let output = processing.deliver(data, CopyRenditionMetadata { mime: "image/jpeg", width, height })?;
    Ok(CopyRendition::Converted { output })
}

/// Reads the stored object and draws it, releasing the object before it returns.
fn render_held(
    object: &StoredObject,
    read: impl FnOnce(&str, u64) -> std::io::Result<ObjectPart>,
    quality: u8,
) -> Result<Result<(Vec<u8>, u32, u32), &'static str>, String> {
    let ObjectPart::Bytes(bytes) = read(&object.hash, object.size).map_err(|error| error.to_string())? else {
        return Ok(Err("missing"));
    };
    // Only an SVG type makes the WebView read the file as something other than the image its bytes hold.
    let essence = object.mime.split(';').next().unwrap_or_default().trim();
    if essence.eq_ignore_ascii_case("image/svg+xml") {
        return Ok(Err("format"));
    }
    // The sniffing and the decoder have to agree on whether a first frame is drawn.
    let animated = provider_image::is_gif(&bytes)
        || provider_image::is_animated_webp(&bytes)
        || provider_image::is_animated_png(&bytes);
    let conversion = match Header::read(&bytes).and_then(|header| header.conversion(&bytes, animated, Target::Copy)) {
        Ok(conversion) => conversion,
        Err(reason) => return Ok(Err(reason)),
    };
    let image = match provider_image::draw(&bytes, &conversion) {
        Ok(image) => image,
        Err(reason) => return Ok(Err(reason)),
    };
    drop(bytes);
    let (width, height) = (image.width(), image.height());
    Ok(encode_jpeg(&on_black(image), quality).map(|data| (data, width, height)))
}

/// The picture composited onto black, as the canvas encodes the premultiplied pixels it holds.
fn on_black(image: DynamicImage) -> RgbImage {
    match image {
        DynamicImage::ImageRgba8(pixels) => {
            let (width, height) = pixels.dimensions();
            let mut composited = RgbImage::new(width, height);
            for (target, pixel) in composited.pixels_mut().zip(pixels.pixels()) {
                let alpha = u16::from(pixel[3]);
                for (channel, value) in target.0.iter_mut().zip(&pixel.0[..3]) {
                    *channel = ((u16::from(*value) * alpha + 127) / 255) as u8;
                }
            }
            composited
        }
        image => image.into_rgb8(),
    }
}

fn encode_jpeg(image: &RgbImage, quality: u8) -> Result<Vec<u8>, &'static str> {
    let mut data = Vec::new();
    JpegEncoder::new_with_quality(&mut data, quality)
        .write_image(image.as_raw(), image.width(), image.height(), ExtendedColorType::Rgb8)
        .map_err(|_| "encode")?;
    Ok(data)
}

#[cfg(test)]
mod tests;
