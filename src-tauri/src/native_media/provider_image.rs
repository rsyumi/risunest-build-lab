//! Prepares a stored Inlay image for a provider request: the stored file when
//! providers read it as it is, otherwise a still WebP within the provider pixel
//! budget, decided the way the WebView canvas path decides. Whatever this cannot
//! reproduce is answered as unsupported, and the canvas path runs instead.

use super::ipc::{DirectProcessing, EncodedInlayIpcResult, NativeMediaIpcState, TransferRequester};
use super::{inlay_animation, InlayAnimation, MAX_WEBP_SIDE};
use crate::asset_repository::{ObjectPart, PayloadCas};
use crate::native_log::logged;
use crate::persistent_store::{AssetAlias, PersistentStoreState};
use image::codecs::gif::GifDecoder;
use image::codecs::png::PngDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{
    AnimationDecoder, ColorType, DynamicImage, Frames, ImageDecoder, ImageFormat, ImageReader,
    Limits, RgbImage, RgbaImage,
};
use moxcms::{ColorProfile, DataColorSpace, Layout, TransformOptions};
use serde::Serialize;
use std::io::Cursor;
use tauri::{AppHandle, Manager};

/// Pixels a provider image carries at most once the canvas path has scaled it.
const PIXEL_BUDGET: f64 = 1_048_576.0;
/// What one call holds at its peak: the stored file and every buffer the
/// conversion keeps alive at once, estimated from the header before decoding.
/// Calls run one at a time, behind every other native image encoder.
const MEMORY_BUDGET_BYTES: u64 = 512 * 1024 * 1024;
/// libwebp's working memory per output pixel, with room to spare.
const ENCODER_BYTES_PER_PIXEL: u64 = 48;
/// Rows a color profile converts at a time, through a copy of those rows.
const COLOR_STRIP_ROWS: usize = 64;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProviderImageMetadata {
    mime: &'static str,
    width: u32,
    height: u32,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum ProviderImage {
    /// The page sends the stored file as it is.
    Stored { size: u64 },
    /// The canvas path decides instead.
    Unsupported { reason: &'static str },
    /// The conversion the page remembered for this object still applies.
    #[serde(rename_all = "camelCase")]
    Reused { size: u64, content_hash: String },
    #[serde(rename_all = "camelCase")]
    Converted {
        size: u64,
        content_hash: String,
        output: EncodedInlayIpcResult<ProviderImageMetadata>,
    },
}

/// The settings the page sends with every request.
#[derive(Clone, Copy, Debug)]
pub(super) struct Settings {
    /// WebP quality from 1 to 100; 100 encodes losslessly, as the canvas does at 1.0.
    pub(super) quality: u8,
    pub(super) still_frame: bool,
}

#[tauri::command(async)]
pub(crate) async fn native_media_provider_image(
    app: AppHandle,
    key: String,
    quality: u8,
    still_frame: bool,
    reuse: Option<String>,
    document: Option<String>,
) -> Result<ProviderImage, String> {
    logged("native_media_provider_image", async move {
        tauri::async_runtime::spawn_blocking(move || {
            let settings = Settings { quality: quality.clamp(1, 100), still_frame };
            provider_image(&app, &key, settings, reuse.as_deref(), document)
        })
        .await
        .map_err(|error| format!("failed to join the native provider image: {error}"))?
    }.await)
}

fn provider_image(
    app: &AppHandle,
    key: &str,
    settings: Settings,
    reuse: Option<&str>,
    document: Option<String>,
) -> Result<ProviderImage, String> {
    // The page reads these keys as assets, never as Inlay images.
    if key.is_empty() || key.starts_with("assets/") || key.starts_with("assets\\") {
        return Ok(ProviderImage::Unsupported { reason: "key" });
    }
    let alias = crate::persistent_store::commands::with_store(app.state(), |store| {
        store.read_asset_alias("inlay", key, None)
    })
    .map_err(|error| error.to_string())?;
    let Some(alias) = alias.map(|versioned| versioned.value) else {
        return Ok(ProviderImage::Unsupported { reason: "missing" });
    };
    let store = app.state::<PersistentStoreState>();
    let _operation = store
        .admit_renderer_operation()
        .map_err(|error| error.to_string())?;
    let root = crate::app_paths::data_root(app)?;
    prepare(
        &alias,
        |hash, size| PayloadCas::new(&root)?.read_object_part(hash, 0, size, size),
        &app.state::<NativeMediaIpcState>(),
        Some(TransferRequester { store: &store, document }),
        settings,
        reuse,
    )
}

/// Answers for the stored object of `alias`, which `read` returns whole.
pub(super) fn prepare(
    alias: &AssetAlias,
    read: impl FnOnce(&str, u64) -> std::io::Result<ObjectPart>,
    ipc: &NativeMediaIpcState,
    requester: Option<TransferRequester<'_>>,
    settings: Settings,
    reuse: Option<&str>,
) -> Result<ProviderImage, String> {
    let (Some(hash), Some("image")) = (alias.object_hash.as_deref(), alias.inlay_type.as_deref())
    else {
        return Ok(ProviderImage::Unsupported { reason: "missing" });
    };
    let size = match u64::try_from(alias.size) {
        Ok(size) if size <= MEMORY_BUDGET_BYTES => size,
        _ => return Ok(ProviderImage::Unsupported { reason: "memory" }),
    };
    let processing = DirectProcessing::begin(ipc, requester)?;
    let ObjectPart::Bytes(bytes) = read(hash, size).map_err(|error| error.to_string())? else {
        return Ok(ProviderImage::Unsupported { reason: "missing" });
    };
    let request = Request {
        mime: &alias.mime,
        width: alias.width,
        height: alias.height,
        bytes: &bytes,
        still_frame: settings.still_frame,
    };
    let conversion = match decide(&request) {
        Decision::Stored => return Ok(ProviderImage::Stored { size }),
        Decision::Unsupported(reason) => return Ok(ProviderImage::Unsupported { reason }),
        Decision::Convert(conversion) => conversion,
    };
    if reuse == Some(hash) {
        return Ok(ProviderImage::Reused { size, content_hash: hash.to_owned() });
    }
    let converted = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        convert(&bytes, &conversion, settings.quality)
    })) {
        Ok(Ok(converted)) => converted,
        Ok(Err(reason)) => return Ok(ProviderImage::Unsupported { reason }),
        Err(_) => return Ok(ProviderImage::Unsupported { reason: "panic" }),
    };
    drop(bytes);
    let metadata = ProviderImageMetadata {
        mime: "image/webp",
        width: converted.width,
        height: converted.height,
    };
    let output = processing.deliver(converted.data, metadata)?;
    Ok(ProviderImage::Converted { size, content_hash: hash.to_owned(), output })
}

/// What the page knows about a stored image when it asks.
pub(super) struct Request<'a> {
    pub(super) mime: &'a str,
    pub(super) width: Option<i64>,
    pub(super) height: Option<i64>,
    pub(super) bytes: &'a [u8],
    pub(super) still_frame: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Decision {
    Stored,
    /// The reason is for logs and tests; the page only runs its canvas path.
    Unsupported(&'static str),
    Convert(Conversion),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FrameSource {
    Still,
    Gif,
    Apng,
    WebP,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Conversion {
    format: ImageFormat,
    pub(super) frames: FrameSource,
    /// The decoded picture, before its orientation is applied.
    pub(super) decoded: (u32, u32),
    pub(super) orientation: Orientation,
    /// The size the decoded picture scales to, before its orientation is applied.
    pub(super) scaled: (u32, u32),
    /// The size the page reports for the output.
    pub(super) output: (u32, u32),
    icc: Option<Vec<u8>>,
}

/// The type the page reads from the data URI it builds for `mime`, for the
/// types where both read the same: lowercased, without parameters or spaces.
fn provider_mime(mime: &str) -> Option<String> {
    (!mime.is_empty()
        && mime
            .bytes()
            .all(|byte| (0x21..=0x7e).contains(&byte) && byte != b';' && byte != b','))
    .then(|| mime.to_ascii_lowercase())
}

pub(super) fn is_gif(bytes: &[u8]) -> bool {
    bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")
}

pub(super) fn is_animated_webp(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return false;
    }
    let length = bytes.len() as u64;
    let mut offset = 12u64;
    while offset + 8 <= length {
        let at = offset as usize;
        if matches!(&bytes[at..at + 4], b"ANIM" | b"ANMF") {
            return true;
        }
        let chunk = u64::from(u32::from_le_bytes([bytes[at + 4], bytes[at + 5], bytes[at + 6], bytes[at + 7]]));
        offset += 8 + chunk + chunk % 2;
    }
    false
}

pub(super) fn is_animated_png(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return false;
    }
    let length = bytes.len() as u64;
    let mut offset = 8u64;
    while offset + 12 <= length {
        let at = offset as usize;
        let chunk = u64::from(u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]));
        let chunk_end = offset + 12 + chunk;
        if chunk_end > length {
            return false;
        }
        if &bytes[at + 4..at + 8] == b"acTL" {
            return true;
        }
        offset = chunk_end;
    }
    false
}

/// The size the canvas path draws a `width` x `height` bitmap at when it holds
/// more pixels than the budget, or `None` when it is drawn at its own size.
pub(super) fn provider_target(width: u32, height: u32) -> Option<(u32, u32)> {
    let pixels = f64::from(width) * f64::from(height);
    if pixels <= PIXEL_BUDGET {
        return None;
    }
    let long_side = f64::from(width.max(height));
    let max_dimension = (long_side * (PIXEL_BUDGET / pixels).sqrt()).floor().max(1.0);
    if long_side <= max_dimension {
        return None;
    }
    let ratio = max_dimension / long_side;
    let side = |value: u32| (f64::from(value) * ratio).round().max(1.0) as u32;
    Some((side(width), side(height)))
}

fn turns_sideways(orientation: Orientation) -> bool {
    matches!(
        orientation,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    )
}

fn decoder_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_alloc = Some(MEMORY_BUDGET_BYTES);
    limits
}

/// The steps of the canvas path, in its order, up to the point where it draws.
pub(super) fn decide(request: &Request<'_>) -> Decision {
    let Some(mime) = provider_mime(request.mime) else {
        return Decision::Unsupported("mime");
    };
    let bytes = request.bytes;
    let animated = is_gif(bytes) || is_animated_webp(bytes) || is_animated_png(bytes);
    if animated && !request.still_frame {
        return Decision::Stored;
    }
    let readable = matches!(mime.as_str(), "image/png" | "image/jpeg" | "image/webp");
    let side = |value: Option<i64>| value.unwrap_or(0) as f64;
    let oversized = side(request.width) * side(request.height) > PIXEL_BUDGET;
    let known = |value: Option<i64>| value.is_some_and(|value| value != 0);
    if readable && !animated && !oversized && known(request.width) && known(request.height) {
        return Decision::Stored;
    }
    let header = match Header::read(bytes) {
        Ok(header) => header,
        Err(reason) => return Decision::Unsupported(reason),
    };
    let (width, height) = header.oriented();
    if !animated && readable && f64::from(width) * f64::from(height) <= PIXEL_BUDGET {
        return Decision::Stored;
    }
    match header.conversion(bytes, animated) {
        Ok(conversion) => Decision::Convert(conversion),
        Err(reason) => Decision::Unsupported(reason),
    }
}

struct Header {
    format: ImageFormat,
    frames: FrameSource,
    width: u32,
    height: u32,
    color: ColorType,
    orientation: Orientation,
    icc: Option<Vec<u8>>,
}

impl Header {
    fn read(bytes: &[u8]) -> Result<Self, &'static str> {
        let format = image::guess_format(bytes).map_err(|_| "format")?;
        if !matches!(format, ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif) {
            return Err("format");
        }
        let frames = match inlay_animation(format, bytes) {
            None => FrameSource::Still,
            Some(InlayAnimation::Gif) => FrameSource::Gif,
            Some(InlayAnimation::Apng) => FrameSource::Apng,
            Some(InlayAnimation::WebP) => FrameSource::WebP,
        };
        let mut reader = ImageReader::new(Cursor::new(bytes));
        reader.set_format(format);
        reader.limits(decoder_limits());
        let mut decoder = reader.into_decoder().map_err(|_| "decode")?;
        let (width, height) = decoder.dimensions();
        if width == 0 || height == 0 {
            return Err("decode");
        }
        let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
        let icc = decoder.icc_profile().map_err(|_| "color profile")?;
        // Animation frames always come out as RGBA.
        let color = if frames == FrameSource::Still { decoder.color_type() } else { ColorType::Rgba8 };
        Ok(Self { format, frames, width, height, color, orientation, icc })
    }

    fn oriented(&self) -> (u32, u32) {
        if turns_sideways(self.orientation) {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }

    fn conversion(self, bytes: &[u8], animated: bool) -> Result<Conversion, &'static str> {
        // The page's sniffing and the decoder have to agree on what is drawn.
        if animated != (self.frames != FrameSource::Still) {
            return Err("animation");
        }
        // Browsers disagree on orientation outside JPEG and PNG stills.
        let oriented = self.orientation != Orientation::NoTransforms;
        if oriented && (self.frames != FrameSource::Still || self.format == ImageFormat::WebP) {
            return Err("orientation");
        }
        match self.format {
            ImageFormat::Png => png_color(bytes)?,
            // CMYK and other component counts convert differently everywhere.
            ImageFormat::Jpeg if !matches!(jpeg_components(bytes), Some(1 | 3)) => return Err("color"),
            ImageFormat::Gif if self.icc.is_some() || bytes.windows(8).any(|window| window == b"ICCRGBG1") => {
                return Err("color profile");
            }
            _ => {}
        }
        let gray_profile = match &self.icc {
            Some(icc) => {
                let (source, target) = srgb_transform(icc, self.color)?;
                source != target
            }
            None => false,
        };
        let (width, height) = self.oriented();
        let output = provider_target(width, height).unwrap_or((width, height));
        if output.0.max(output.1) > MAX_WEBP_SIDE {
            return Err("dimensions");
        }
        let scaled = if turns_sideways(self.orientation) { (output.1, output.0) } else { output };
        let peak = peak_bytes(bytes.len() as u64, (self.width, self.height), self.color, self.frames, scaled, gray_profile);
        if peak.is_none_or(|peak| peak > MEMORY_BUDGET_BYTES) {
            return Err("memory");
        }
        Ok(Conversion {
            format: self.format,
            frames: self.frames,
            decoded: (self.width, self.height),
            orientation: self.orientation,
            scaled,
            output,
            icc: self.icc,
        })
    }
}

/// PNG color tags the decoder here would read differently from the WebView:
/// a gamma without an sRGB or ICC tag, an sRGB tag beside an ICC profile, or CICP.
fn png_color(bytes: &[u8]) -> Result<(), &'static str> {
    let (mut srgb, mut icc, mut gamma) = (false, false, false);
    let mut offset = 8usize;
    while offset + 12 <= bytes.len() {
        let length = u32::from_be_bytes([bytes[offset], bytes[offset + 1], bytes[offset + 2], bytes[offset + 3]]) as usize;
        match &bytes[offset + 4..offset + 8] {
            b"sRGB" => srgb = true,
            b"iCCP" => icc = true,
            b"gAMA" => gamma = true,
            b"cICP" => return Err("color"),
            b"IDAT" => break,
            _ => {}
        }
        offset = offset.saturating_add(12).saturating_add(length);
    }
    if (srgb && icc) || (gamma && !srgb && !icc) {
        return Err("color");
    }
    Ok(())
}

/// The component count of the first JPEG frame header.
fn jpeg_components(bytes: &[u8]) -> Option<u8> {
    let mut offset = 2usize;
    while offset + 4 <= bytes.len() {
        if bytes[offset] != 0xff {
            return None;
        }
        let marker = bytes[offset + 1];
        if marker == 0xff {
            offset += 1;
            continue;
        }
        let length = usize::from(u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]));
        if matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
            return bytes.get(offset + 9).copied();
        }
        if marker == 0xda {
            return None;
        }
        offset += 2 + length;
    }
    None
}

/// The layouts a profile converts `color` pixels between, once they are 8-bit.
fn profile_layouts(space: DataColorSpace, color: ColorType) -> Result<(Layout, Layout), &'static str> {
    let gray = matches!(color, ColorType::L8 | ColorType::L16 | ColorType::La8 | ColorType::La16);
    match (space, gray, color.has_alpha()) {
        (DataColorSpace::Rgb, false, false) => Ok((Layout::Rgb, Layout::Rgb)),
        (DataColorSpace::Rgb, false, true) => Ok((Layout::Rgba, Layout::Rgba)),
        (DataColorSpace::Gray, true, false) => Ok((Layout::Gray, Layout::Rgb)),
        (DataColorSpace::Gray, true, true) => Ok((Layout::GrayAlpha, Layout::Rgba)),
        _ => Err("color profile"),
    }
}

type SrgbTransform = std::sync::Arc<moxcms::Transform8BitExecutor>;

fn build_srgb_transform(icc: &[u8], color: ColorType) -> Result<(SrgbTransform, Layout, Layout), &'static str> {
    let profile = ColorProfile::new_from_slice(icc).map_err(|_| "color profile")?;
    let (source, target) = profile_layouts(profile.color_space, color)?;
    let transform = profile
        .create_transform_8bit(source, &ColorProfile::new_srgb(), target, TransformOptions::default())
        .map_err(|_| "color profile")?;
    Ok((transform, source, target))
}

fn srgb_transform(icc: &[u8], color: ColorType) -> Result<(Layout, Layout), &'static str> {
    build_srgb_transform(icc, color).map(|(_, source, target)| (source, target))
}

/// The most a conversion holds at once, or `None` past `u64`.
fn peak_bytes(
    source: u64,
    (width, height): (u32, u32),
    color: ColorType,
    frames: FrameSource,
    (scaled_width, scaled_height): (u32, u32),
    gray_profile: bool,
) -> Option<u64> {
    let pixels = u64::from(width).checked_mul(u64::from(height))?;
    let decoded = pixels.checked_mul(color.bytes_per_pixel().into())?;
    // A frame is composited onto a canvas, beside the previous canvas and the frame being read.
    let compositing = if frames == FrameSource::Still { 0 } else { pixels.checked_mul(12)? };
    // Anything but 8-bit RGB is copied into it, and a gray profile writes RGB.
    let eight_bit = if matches!(color, ColorType::Rgb8 | ColorType::Rgba8) && !gray_profile {
        0
    } else {
        pixels.checked_mul(4)?
    };
    let color_strip = u64::from(width).checked_mul(4 * COLOR_STRIP_ROWS as u64)?;
    let output = u64::from(scaled_width).checked_mul(u64::from(scaled_height))?;
    // Scaling holds a vertical pass in 32-bit float RGBA beside its result.
    let scaling = if (scaled_width, scaled_height) == (width, height) {
        0
    } else {
        u64::from(width)
            .checked_mul(u64::from(scaled_height))?
            .checked_mul(16)?
            .checked_add(output.checked_mul(4)?)?
    };
    let encoding = output.checked_mul(4 + ENCODER_BYTES_PER_PIXEL)?;
    [decoded, compositing, eight_bit, color_strip, scaling, encoding]
        .into_iter()
        .try_fold(source, u64::checked_add)
}

/// The output of a conversion: a WebP the page reports at `width` x `height`.
pub(super) struct Converted {
    pub(super) data: Vec<u8>,
    pub(super) width: u32,
    pub(super) height: u32,
}

pub(super) fn convert(bytes: &[u8], conversion: &Conversion, quality: u8) -> Result<Converted, &'static str> {
    let decoded = decode(bytes, conversion)?;
    if (decoded.width(), decoded.height()) != conversion.decoded {
        return Err("decode");
    }
    let mut image = to_srgb(decoded, conversion.icc.as_deref())?;
    if let DynamicImage::ImageRgba8(pixels) = &mut image {
        // The canvas keeps premultiplied pixels, so nothing fully transparent keeps a color.
        for pixel in pixels.pixels_mut() {
            if pixel[3] == 0 {
                pixel.0 = [0; 4];
            }
        }
    }
    if (image.width(), image.height()) != conversion.scaled {
        image = scale(image, conversion.scaled);
    }
    image.apply_orientation(conversion.orientation);
    let data = encode_webp(&image, quality)?;
    Ok(Converted { data, width: conversion.output.0, height: conversion.output.1 })
}

fn first_frame(mut frames: Frames<'_>) -> Result<DynamicImage, &'static str> {
    let frame = frames.next().ok_or("decode")?.map_err(|_| "decode")?;
    Ok(DynamicImage::ImageRgba8(frame.into_buffer()))
}

fn decode(bytes: &[u8], conversion: &Conversion) -> Result<DynamicImage, &'static str> {
    let source = Cursor::new(bytes);
    match conversion.frames {
        FrameSource::Still => {
            let mut reader = ImageReader::new(source);
            reader.set_format(conversion.format);
            reader.limits(decoder_limits());
            let decoder = reader.into_decoder().map_err(|_| "decode")?;
            DynamicImage::from_decoder(decoder).map_err(|_| "decode")
        }
        FrameSource::Gif => {
            let mut decoder = GifDecoder::new(source).map_err(|_| "decode")?;
            decoder.set_limits(decoder_limits()).map_err(|_| "memory")?;
            first_frame(decoder.into_frames())
        }
        FrameSource::Apng => {
            let decoder = PngDecoder::with_limits(source, decoder_limits()).map_err(|_| "decode")?;
            first_frame(decoder.apng().map_err(|_| "decode")?.into_frames())
        }
        FrameSource::WebP => {
            let mut decoder = WebPDecoder::new(source).map_err(|_| "decode")?;
            decoder.set_limits(decoder_limits()).map_err(|_| "memory")?;
            first_frame(decoder.into_frames())
        }
    }
}

/// 8-bit RGB or RGBA in sRGB, converted through `icc` when the source has one.
fn to_srgb(image: DynamicImage, icc: Option<&[u8]>) -> Result<DynamicImage, &'static str> {
    let alpha = image.color().has_alpha();
    let Some(icc) = icc else {
        return Ok(if alpha {
            DynamicImage::ImageRgba8(image.into_rgba8())
        } else {
            DynamicImage::ImageRgb8(image.into_rgb8())
        });
    };
    let (transform, source, target) = build_srgb_transform(icc, image.color())?;
    let (width, height) = (image.width(), image.height());
    let converted = match source {
        Layout::Rgb | Layout::Rgba => {
            let mut pixels = if alpha { image.into_rgba8().into_raw() } else { image.into_rgb8().into_raw() };
            let channels = if alpha { 4 } else { 3 };
            let strip = width as usize * channels * COLOR_STRIP_ROWS;
            let mut copy = Vec::with_capacity(strip.min(pixels.len()));
            for rows in pixels.chunks_mut(strip) {
                copy.clear();
                copy.extend_from_slice(rows);
                transform.transform(&copy, rows).map_err(|_| "color profile")?;
            }
            pixels
        }
        _ => {
            let gray = if alpha { image.into_luma_alpha8().into_raw() } else { image.into_luma8().into_raw() };
            let (from, to) = if alpha { (2, 4) } else { (1, 3) };
            let mut pixels = vec![0; gray.len() / from * to];
            let rows = width as usize * COLOR_STRIP_ROWS;
            for (source_rows, target_rows) in gray.chunks(rows * from).zip(pixels.chunks_mut(rows * to)) {
                transform.transform(source_rows, target_rows).map_err(|_| "color profile")?;
            }
            pixels
        }
    };
    match target {
        Layout::Rgba => RgbaImage::from_raw(width, height, converted).map(DynamicImage::ImageRgba8),
        _ => RgbImage::from_raw(width, height, converted).map(DynamicImage::ImageRgb8),
    }
    .ok_or("color profile")
}

/// Lanczos3 to exactly `width` x `height`. Translucent pixels scale premultiplied,
/// as on the canvas, so the color of a transparent pixel never bleeds into its neighbors.
fn scale(image: DynamicImage, (width, height): (u32, u32)) -> DynamicImage {
    match image {
        DynamicImage::ImageRgba8(mut pixels) if pixels.pixels().any(|pixel| pixel[3] != 255) => {
            for pixel in pixels.pixels_mut() {
                let alpha = u16::from(pixel[3]);
                for channel in &mut pixel.0[..3] {
                    *channel = ((u16::from(*channel) * alpha + 127) / 255) as u8;
                }
            }
            let mut scaled = image::imageops::resize(&pixels, width, height, FilterType::Lanczos3);
            for pixel in scaled.pixels_mut() {
                let alpha = u32::from(pixel[3]);
                for channel in &mut pixel.0[..3] {
                    *channel = if alpha == 0 {
                        0
                    } else {
                        ((u32::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8
                    };
                }
            }
            DynamicImage::ImageRgba8(scaled)
        }
        image => image.resize_exact(width, height, FilterType::Lanczos3),
    }
}

fn encode_webp(image: &DynamicImage, quality: u8) -> Result<Vec<u8>, &'static str> {
    let (width, height) = (image.width(), image.height());
    let encoder = match image {
        DynamicImage::ImageRgb8(pixels) => webp::Encoder::from_rgb(pixels.as_raw(), width, height),
        DynamicImage::ImageRgba8(pixels) => webp::Encoder::from_rgba(pixels.as_raw(), width, height),
        _ => return Err("encode"),
    };
    let mut config = webp::WebPConfig::new().map_err(|()| "encode")?;
    if quality >= 100 {
        // The canvas encodes quality 1.0 losslessly; the quality is then libwebp's default effort.
        config.lossless = 1;
        config.exact = 1;
    } else {
        config.quality = f32::from(quality);
    }
    encoder
        .encode_advanced(&config)
        .map(|memory| memory.to_vec())
        .map_err(|_| "encode")
}

#[cfg(test)]
mod tests;
