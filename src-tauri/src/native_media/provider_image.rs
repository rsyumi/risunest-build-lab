//! Prepares a stored Inlay image for a provider request: the stored file when
//! providers read it as it is, otherwise a still WebP within the provider pixel
//! budget, decided the way the WebView canvas path decides. Whatever this cannot
//! reproduce is answered as unsupported, and the canvas path runs instead.

use super::ipc::{DirectProcessing, EncodedInlayIpcResult, NativeMediaIpcState, TransferRequester};
use super::{inlay_animation, walk_webp_chunks, webp_declares_past_end, InlayAnimation, MAX_WEBP_SIDE};
use crate::asset_repository::{ObjectPart, PayloadCas};
use crate::native_log::logged;
use crate::persistent_store::{AssetAlias, PersistentStoreState};
use image::codecs::gif::GifDecoder;
use image::codecs::png::PngDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{
    AnimationDecoder, ColorType, DynamicImage, Frames, GrayAlphaImage, GrayImage, ImageDecoder, ImageFormat,
    ImageReader, Limits, RgbImage, RgbaImage,
};
use moxcms::{
    Chromaticity, ColorPrimaries, ColorProfile, DataColorSpace, Layout, ToneReprCurve, TransformOptions, XyY,
};
use serde::Serialize;
use std::io::Cursor;
use tauri::{AppHandle, Manager, Runtime};

/// Pixels a provider image carries at most once the canvas path has scaled it.
const PIXEL_BUDGET: f64 = 1_048_576.0;
/// What one call holds at its peak: the stored file and every buffer the
/// conversion keeps alive at once, estimated from the header before decoding.
/// Calls run one at a time, behind every other native image encoder.
pub(super) const MEMORY_BUDGET_BYTES: u64 = 512 * 1024 * 1024;
/// libwebp's working memory per output pixel, with room to spare.
const ENCODER_BYTES_PER_PIXEL: u64 = 48;
/// An estimate, not a measurement, of what the JPEG encoder adds per output pixel: the
/// picture on black it reads, and the JPEG it writes, under about 4 bytes a pixel for a
/// photo at quality 100 and held up to three times while its buffer grows.
const JPEG_BYTES_PER_PIXEL: u64 = 3 + 12;
/// The longest side a Chromium canvas draws; past it the canvas holds nothing to encode.
const MAX_CANVAS_SIDE: u32 = 32_767;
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

fn provider_image<R: Runtime>(
    app: &AppHandle<R>,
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
    // A panic anywhere while the processing slot is held answers like an image this
    // cannot convert, and leaves the slot whole for the next encoder.
    let held = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        answer_held(alias, hash, size, read, settings, reuse)
    }));
    let converted = match held {
        Ok(Ok(Held::Converted(converted))) => converted,
        Ok(Ok(Held::Answer(answer))) => return Ok(answer),
        Ok(Err(error)) => return Err(error),
        Err(_) => return Ok(ProviderImage::Unsupported { reason: "panic" }),
    };
    let metadata = ProviderImageMetadata {
        mime: "image/webp",
        width: converted.width,
        height: converted.height,
    };
    let output = processing.deliver(converted.data, metadata)?;
    Ok(ProviderImage::Converted { size, content_hash: hash.to_owned(), output })
}

/// What the work done under the processing slot leaves to deliver.
enum Held {
    Answer(ProviderImage),
    Converted(Converted),
}

/// Reads the stored object, decides, and converts it, releasing the object before it returns.
fn answer_held(
    alias: &AssetAlias,
    hash: &str,
    size: u64,
    read: impl FnOnce(&str, u64) -> std::io::Result<ObjectPart>,
    settings: Settings,
    reuse: Option<&str>,
) -> Result<Held, String> {
    let ObjectPart::Bytes(bytes) = read(hash, size).map_err(|error| error.to_string())? else {
        return Ok(Held::Answer(ProviderImage::Unsupported { reason: "missing" }));
    };
    let request = Request {
        mime: &alias.mime,
        width: alias.width,
        height: alias.height,
        bytes: &bytes,
        still_frame: settings.still_frame,
    };
    let conversion = match decide(&request) {
        Decision::Stored => return Ok(Held::Answer(ProviderImage::Stored { size })),
        Decision::Unsupported(reason) => return Ok(Held::Answer(ProviderImage::Unsupported { reason })),
        Decision::Convert(conversion) => conversion,
    };
    if reuse == Some(hash) {
        return Ok(Held::Answer(ProviderImage::Reused { size, content_hash: hash.to_owned() }));
    }
    Ok(match convert(&bytes, &conversion, settings.quality) {
        Ok(converted) => Held::Converted(converted),
        Err(reason) => Held::Answer(ProviderImage::Unsupported { reason }),
    })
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

/// What a conversion draws for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    /// A still WebP within the provider pixel budget.
    Provider,
    /// A JPEG of the chat copy, at the picture's own size.
    Copy,
    /// A character reference scaled to fit its square.
    Reference(u32, u32),
}

impl Target {
    fn max_side(self) -> u32 {
        match self {
            Self::Provider => MAX_WEBP_SIDE,
            Self::Copy | Self::Reference(..) => MAX_CANVAS_SIDE,
        }
    }

    fn encoder_bytes_per_pixel(self) -> u64 {
        match self {
            Self::Provider => ENCODER_BYTES_PER_PIXEL,
            Self::Copy => JPEG_BYTES_PER_PIXEL,
            Self::Reference(..) => 0,
        }
    }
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
    color: SourceColor,
}

/// What the stored pixels are drawn as.
#[derive(Clone, Debug, PartialEq)]
enum SourceColor {
    Srgb,
    Icc(Vec<u8>),
    Gamma(PngGamma),
}

/// A PNG gamma, with the white point and primaries of its cHRM chunk when it has one.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PngGamma {
    /// The exponent that turns stored values into linear light.
    exponent: f32,
    /// White, red, green and blue, each as an x, y pair.
    chromaticities: Option<[f32; 8]>,
}

impl PngGamma {
    fn profile(&self) -> Result<ColorProfile, &'static str> {
        let mut profile = ColorProfile::new_srgb();
        // The profile's CICP would stand in for the curves set below.
        profile.cicp = None;
        if let Some([white_x, white_y, red_x, red_y, green_x, green_y, blue_x, blue_y]) = self.chromaticities {
            if [white_y, red_y, green_y, blue_y].iter().any(|y| *y <= 0.0) {
                return Err("color");
            }
            profile.update_rgb_colorimetry(
                XyY::new(f64::from(white_x), f64::from(white_y), 1.0),
                ColorPrimaries {
                    red: Chromaticity::new(red_x, red_y),
                    green: Chromaticity::new(green_x, green_y),
                    blue: Chromaticity::new(blue_x, blue_y),
                },
            );
            let [red, green, blue] = [profile.red_colorant, profile.green_colorant, profile.blue_colorant];
            let determinant = red.x * (green.y * blue.z - green.z * blue.y) - green.x * (red.y * blue.z - red.z * blue.y)
                + blue.x * (red.y * green.z - red.z * green.y);
            // Primaries that span no gamut have no conversion.
            if !determinant.is_finite() || determinant.abs() < 1e-6 {
                return Err("color");
            }
        }
        let curve = ToneReprCurve::Parametric(vec![self.exponent]);
        profile.red_trc = Some(curve.clone());
        profile.green_trc = Some(curve.clone());
        profile.blue_trc = Some(curve);
        Ok(profile)
    }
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
    match header.conversion(bytes, animated, Target::Provider) {
        Ok(conversion) => Decision::Convert(conversion),
        Err(reason) => Decision::Unsupported(reason),
    }
}

pub(super) struct Header {
    format: ImageFormat,
    frames: FrameSource,
    width: u32,
    height: u32,
    color: ColorType,
    orientation: Orientation,
    icc: Option<Vec<u8>>,
}

impl Header {
    pub(super) fn read(bytes: &[u8]) -> Result<Self, &'static str> {
        Self::read_header(bytes, true)
    }

    fn read_header(bytes: &[u8], read_profile: bool) -> Result<Self, &'static str> {
        let format = image::guess_format(bytes).map_err(|_| "format")?;
        if !matches!(format, ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif) {
            return Err("format");
        }
        // The decoder would reserve what such a chunk declares before finding it missing.
        if format == ImageFormat::WebP && webp_declares_past_end(&mut Cursor::new(bytes)).unwrap_or(true) {
            return Err("decode");
        }
        // The JPEG decoder reads from its own copy of the file.
        if format == ImageFormat::Jpeg && (bytes.len() as u64).saturating_mul(2) > MEMORY_BUDGET_BYTES {
            return Err("memory");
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
        let icc = if read_profile { decoder.icc_profile().map_err(|_| "color profile")? } else { None };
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

    pub(super) fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// What decoding the picture and writing it again as 8-bit RGBA holds at its peak,
    /// the file and one copy of it included, when the canvas draws it exactly as the
    /// decoder reads it: an upright, opaque JPEG or WebP still without a color profile.
    /// `None` for every other picture.
    pub(super) fn plain_rgba_peak(&self, bytes: &[u8]) -> Option<u64> {
        // CMYK and other component counts convert differently everywhere.
        let plain_format = match self.format {
            ImageFormat::Jpeg => jpeg_frame(bytes).is_some_and(|frame| matches!(frame.sampling.len(), 1 | 3)),
            ImageFormat::WebP => true,
            _ => false,
        };
        // The canvas draws only the first frame, turns the picture upright, converts a
        // profile's colors and premultiplies alpha; the re-encoder does none of these.
        if !plain_format
            || self.frames != FrameSource::Still
            || self.orientation != Orientation::NoTransforms
            || self.icc.is_some()
            || self.color.has_alpha()
        {
            return None;
        }
        let decoded = (self.width, self.height);
        let decoding = match self.format {
            ImageFormat::Jpeg => jpeg_decoder_bytes(bytes, decoded)?,
            _ => webp_decoder_bytes(bytes, decoded, self.frames, false)?,
        };
        let pixels = u64::from(self.width).checked_mul(u64::from(self.height))?;
        let picture = pixels.checked_mul(self.color.bytes_per_pixel().into())?;
        let rgba = pixels.checked_mul(4)?;
        // The PNG written from the RGBA copy, held up to twice while its buffer grows.
        let encoded = rgba.checked_mul(2)?;
        let files = (bytes.len() as u64).checked_mul(2)?;
        [decoding, picture, rgba, encoded].into_iter().try_fold(files, u64::checked_add)
    }

    pub(super) fn conversion(mut self, bytes: &[u8], animated: bool, target: Target) -> Result<Conversion, &'static str> {
        // The page's sniffing and the decoder have to agree on what is drawn.
        if animated != (self.frames != FrameSource::Still) {
            return Err("animation");
        }
        // Browsers disagree on orientation outside JPEG and PNG stills.
        let oriented = self.orientation != Orientation::NoTransforms;
        if oriented && (self.frames != FrameSource::Still || self.format == ImageFormat::WebP) {
            return Err("orientation");
        }
        let png_gamma = match self.format {
            ImageFormat::Png => png_color(bytes)?,
            // CMYK and other component counts convert differently everywhere.
            ImageFormat::Jpeg if !jpeg_frame(bytes).is_some_and(|frame| matches!(frame.sampling.len(), 1 | 3)) => {
                return Err("color");
            }
            ImageFormat::Gif if self.icc.is_some() || bytes.windows(8).any(|window| window == b"ICCRGBG1") => {
                return Err("color profile");
            }
            _ => None,
        };
        let source_color = match (png_gamma, self.icc.take()) {
            (Some(gamma), _) => SourceColor::Gamma(gamma),
            (None, Some(icc)) => SourceColor::Icc(icc),
            (None, None) => SourceColor::Srgb,
        };
        let gray_profile = match srgb_transform(&source_color, self.color)? {
            Some((_, source, target)) => source != target,
            None => false,
        };
        self.plan(bytes, target, source_color, gray_profile)
    }

    fn plan(&self, bytes: &[u8], target: Target, source_color: SourceColor, gray_profile: bool) -> Result<Conversion, &'static str> {
        let (width, height) = self.oriented();
        let output = match target {
            Target::Provider => provider_target(width, height).unwrap_or((width, height)),
            Target::Copy => (width, height),
            Target::Reference(width, height) => (width, height),
        };
        if output.0.max(output.1) > target.max_side() {
            return Err("dimensions");
        }
        let scaled = if turns_sideways(self.orientation) { (output.1, output.0) } else { output };
        let decoded = (self.width, self.height);
        let decoding = match self.format {
            ImageFormat::Jpeg => jpeg_decoder_bytes(bytes, decoded),
            ImageFormat::WebP => webp_decoder_bytes(bytes, decoded, self.frames, self.color.has_alpha()),
            _ => Some(0),
        };
        let peak = decoding.and_then(|decoding| {
            let encoder = target.encoder_bytes_per_pixel();
            peak_bytes(bytes.len() as u64, decoding, decoded, self.color, self.frames, scaled, gray_profile, encoder)
        });
        let peak = match target {
            // Allow for the black square, the RGBA overlay and the growing PNG.
            Target::Reference(w, h) => peak.and_then(|bytes| bytes.checked_add(u64::from(w.max(h)).pow(2) * 20)),
            _ => peak,
        };
        if peak.is_none_or(|peak| peak > MEMORY_BUDGET_BYTES) {
            return Err("memory");
        }
        Ok(Conversion {
            format: self.format,
            frames: self.frames,
            decoded,
            orientation: self.orientation,
            scaled,
            output,
            color: source_color,
        })
    }
}

/// The gamma the WebView draws a PNG's pixels with when its color chunks give one,
/// in the order the PNG specification ranks them. The tags it would read
/// differently from what is built here stay with the canvas: CICP, an sRGB tag
/// beside an ICC profile, and gamma or chromaticity chunks it may not take.
fn png_color(bytes: &[u8]) -> Result<Option<PngGamma>, &'static str> {
    let (mut srgb, mut icc, mut palette) = (false, false, false);
    let (mut gamma, mut chromaticities) = (None, None);
    let mut offset = 8usize;
    while offset + 12 <= bytes.len() {
        let length = u32::from_be_bytes([bytes[offset], bytes[offset + 1], bytes[offset + 2], bytes[offset + 3]]) as usize;
        let payload = bytes.get(offset + 8..(offset + 8).saturating_add(length));
        match &bytes[offset + 4..offset + 8] {
            b"sRGB" => srgb = true,
            b"iCCP" => icc = true,
            // Decoders ignore these after a palette, or a second time, in different ways.
            b"gAMA" if gamma.is_none() && !palette => gamma = Some(png_values::<1>(payload)?[0]),
            b"cHRM" if chromaticities.is_none() && !palette => chromaticities = Some(png_values::<8>(payload)?),
            b"gAMA" | b"cHRM" | b"cICP" => return Err("color"),
            b"PLTE" => palette = true,
            b"IDAT" => break,
            _ => {}
        }
        offset = offset.saturating_add(12).saturating_add(length);
    }
    if srgb && icc {
        return Err("color");
    }
    // sRGB and ICC tags rank above gamma and chromaticities, and chromaticities alone change nothing.
    let Some(gamma) = gamma.filter(|_| !srgb && !icc) else {
        return Ok(None);
    };
    if !(10_000..=1_000_000).contains(&gamma) {
        return Err("color");
    }
    // Chromium draws a gamma within 5% of 1/2.2 without chromaticities as sRGB.
    if chromaticities.is_none() && (43_182..=47_727).contains(&gamma) {
        return Ok(None);
    }
    let chromaticities = chromaticities.map(|values| values.map(|value| value as f32 / 100_000.0));
    Ok(Some(PngGamma { exponent: 100_000.0 / gamma as f32, chromaticities }))
}

/// The `N` big-endian 32-bit values a chunk holds, and nothing else.
fn png_values<const N: usize>(payload: Option<&[u8]>) -> Result<[u32; N], &'static str> {
    let payload = payload.filter(|payload| payload.len() == N * 4).ok_or("color")?;
    Ok(std::array::from_fn(|index| {
        let value = &payload[index * 4..index * 4 + 4];
        u32::from_be_bytes([value[0], value[1], value[2], value[3]])
    }))
}

/// The first JPEG frame header: whether its scans are progressive, and the
/// horizontal and vertical sampling factors of each component.
struct JpegFrame {
    progressive: bool,
    sampling: Vec<(u8, u8)>,
}

impl JpegFrame {
    /// The 16-bit coefficients a progressive decoder keeps for the whole picture until
    /// its last scan: each component over whole blocks at its own sampling.
    fn coefficient_bytes(&self, (width, height): (u32, u32)) -> Option<u64> {
        if !self.progressive {
            return Some(0);
        }
        let (width, height) = (u64::from(width), u64::from(height));
        let factor = |value: u8| u64::from(value.max(1));
        let samples = if self.sampling.len() == 1 {
            // A single component is never subsampled.
            width.div_ceil(8).checked_mul(height.div_ceil(8))?.checked_mul(64)?
        } else {
            let horizontal = self.sampling.iter().map(|(h, _)| factor(*h)).max()?;
            let vertical = self.sampling.iter().map(|(_, v)| factor(*v)).max()?;
            self.sampling.iter().try_fold(0u64, |total, (h, v)| {
                let columns = width.div_ceil(8 * horizontal).checked_mul(8 * factor(*h))?;
                let rows = height.div_ceil(8 * vertical).checked_mul(8 * factor(*v))?;
                total.checked_add(columns.checked_mul(rows)?)
            })?
        };
        samples.checked_mul(2)
    }
}

fn jpeg_frame(bytes: &[u8]) -> Option<JpegFrame> {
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
            let count = usize::from(*bytes.get(offset + 9)?);
            let sampling = (0..count)
                .map(|index| bytes.get(offset + 11 + index * 3).map(|factors| (factors >> 4, factors & 0x0f)))
                .collect::<Option<Vec<_>>>()?;
            return Some(JpegFrame { progressive: matches!(marker, 0xc2 | 0xc6 | 0xca | 0xce), sampling });
        }
        if marker == 0xda {
            return None;
        }
        offset += 2 + length;
    }
    None
}

/// What the JPEG decoder holds beside the picture it writes: its own copy of the
/// file and, for a progressive picture, its coefficients.
fn jpeg_decoder_bytes(bytes: &[u8], decoded: (u32, u32)) -> Option<u64> {
    (bytes.len() as u64).checked_add(jpeg_frame(bytes)?.coefficient_bytes(decoded)?)
}

/// What the WebP decoder holds beside the picture it writes. A lossy picture keeps its
/// YUV planes over whole macroblocks, its coded data, and an alpha plane it decodes
/// through RGBA rows; a lossless still without alpha decodes through RGBA rows.
fn webp_decoder_bytes(bytes: &[u8], (width, height): (u32, u32), frames: FrameSource, alpha: bool) -> Option<u64> {
    let (mut lossy, mut alpha_plane) = (false, false);
    walk_webp_chunks(&mut Cursor::new(bytes), |kind, _| {
        lossy |= &kind == b"VP8 ";
        alpha_plane |= &kind == b"ALPH";
    })
    .ok()?;
    let pixels = u64::from(width).checked_mul(u64::from(height))?;
    if lossy {
        let blocks = u64::from(width.div_ceil(16)).checked_mul(u64::from(height.div_ceil(16)))?;
        let planes = blocks.checked_mul(16 * 16 * 3 / 2)?;
        let alpha_rows = if alpha_plane { pixels.checked_mul(5)? } else { 0 };
        planes.checked_add(bytes.len() as u64)?.checked_add(alpha_rows)
    } else if frames == FrameSource::Still && !alpha {
        pixels.checked_mul(4)
    } else {
        Some(0)
    }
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

/// The transform that draws `color` pixels from `source` in sRGB once they are 8-bit,
/// with the layouts it reads and writes, or `None` when they are drawn as they are.
fn srgb_transform(
    source: &SourceColor,
    color: ColorType,
) -> Result<Option<(SrgbTransform, Layout, Layout)>, &'static str> {
    let (profile, color) = match source {
        SourceColor::Srgb => return Ok(None),
        SourceColor::Icc(icc) => (ColorProfile::new_from_slice(icc).map_err(|_| "color profile")?, color),
        // A gamma applies to gray pixels as to the three channels they stand for.
        SourceColor::Gamma(gamma) => {
            (gamma.profile()?, if color.has_alpha() { ColorType::Rgba8 } else { ColorType::Rgb8 })
        }
    };
    let (source, target) = profile_layouts(profile.color_space, color)?;
    let transform = profile
        .create_transform_8bit(source, &ColorProfile::new_srgb(), target, TransformOptions::default())
        .map_err(|_| "color profile")?;
    Ok(Some((transform, source, target)))
}

/// The most a conversion holds at once, or `None` past `u64`. `decoding` is what the
/// decoder holds beside the picture it writes, and `encoder` what the encoder holds
/// per output pixel beside the picture it reads.
#[allow(clippy::too_many_arguments)]
fn peak_bytes(
    source: u64,
    decoding: u64,
    (width, height): (u32, u32),
    color: ColorType,
    frames: FrameSource,
    (scaled_width, scaled_height): (u32, u32),
    gray_profile: bool,
    encoder: u64,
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
    let encoding = output.checked_mul(4 + encoder)?;
    [decoding, decoded, compositing, eight_bit, color_strip, scaling, encoding]
        .into_iter()
        .try_fold(source, u64::checked_add)
}

/// Draw a NovelAI character reference with the same decoder, orientation,
/// processing slot and allocation bound as the other canvas conversions.
pub(crate) fn letterbox_png(ipc: &NativeMediaIpcState, bytes: &[u8], side: u32) -> Result<Vec<u8>, String> {
    use image::{codecs::png::PngEncoder, ImageEncoder, Rgba};
    let _processing = DirectProcessing::begin(ipc, None)?;
    std::panic::catch_unwind(|| {
        if side == 0 || side > 1472 { return Err("dimensions"); }
        // A reference must be a square even when browsers disagree on color
        // profiles or EXIF. Use the decoder's colors and apply its orientation.
        let header = Header::read_header(bytes, false)?;
        let (width, height) = header.oriented();
        let place = risunest_services::exchange::letterbox(width, height, side);
        let target = Target::Reference(place.width as u32, place.height as u32);
        let mut canvas = RgbaImage::from_pixel(side, side, Rgba([0, 0, 0, 255]));
        if place.width > 0.0 && place.height > 0.0 {
            let conversion = header.plan(bytes, target, SourceColor::Srgb, false)?;
            let picture = draw(bytes, &conversion)?.into_rgba8();
            image::imageops::overlay(&mut canvas, &picture, place.x as i64, place.y as i64);
            // A half-pixel offset spreads a sample equally over its two neighbors.
            let (dx, dy) = ((place.x.fract() != 0.0) as u32, (place.y.fract() != 0.0) as u32);
            if dx + dy != 0 {
                for y in (dy..side).rev() {
                    for x in (dx..side).rev() {
                        let previous = *canvas.get_pixel(x - dx, y - dy);
                        let pixel = canvas.get_pixel_mut(x, y);
                        for (value, neighbor) in pixel.0.iter_mut().zip(previous.0) {
                            *value = (u16::from(*value) + u16::from(neighbor)).div_ceil(2) as u8;
                        }
                    }
                }
            }
        }
        let mut png = Vec::new();
        PngEncoder::new(&mut png).write_image(&canvas, side, side, ColorType::Rgba8.into()).map_err(|_| "encode")?;
        Ok(png)
    }).unwrap_or(Err("decode")).map_err(str::to_owned)
}

/// The output of a conversion: a WebP the page reports at `width` x `height`.
pub(super) struct Converted {
    pub(super) data: Vec<u8>,
    pub(super) width: u32,
    pub(super) height: u32,
}

pub(super) fn convert(bytes: &[u8], conversion: &Conversion, quality: u8) -> Result<Converted, &'static str> {
    let data = encode_webp(&draw(bytes, conversion)?, quality)?;
    Ok(Converted { data, width: conversion.output.0, height: conversion.output.1 })
}

/// The picture as the canvas holds it once drawn: 8-bit RGB or RGBA in sRGB, at the
/// size the conversion scales it to, upright.
pub(super) fn draw(bytes: &[u8], conversion: &Conversion) -> Result<DynamicImage, &'static str> {
    let decoded = decode(bytes, conversion)?;
    if (decoded.width(), decoded.height()) != conversion.decoded {
        return Err("decode");
    }
    let mut image = to_srgb(decoded, &conversion.color)?;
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
    Ok(image)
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

/// The image with 8-bit samples, reduced as the WebView reduces a 16-bit PNG before it
/// converts colors: each sample keeps its high byte.
fn eight_bit(image: DynamicImage) -> Result<DynamicImage, &'static str> {
    let high = |samples: Vec<u16>| samples.into_iter().map(|sample| (sample >> 8) as u8).collect::<Vec<u8>>();
    let (width, height) = (image.width(), image.height());
    match image {
        DynamicImage::ImageLuma16(pixels) => {
            GrayImage::from_raw(width, height, high(pixels.into_raw())).map(DynamicImage::ImageLuma8)
        }
        DynamicImage::ImageLumaA16(pixels) => {
            GrayAlphaImage::from_raw(width, height, high(pixels.into_raw())).map(DynamicImage::ImageLumaA8)
        }
        DynamicImage::ImageRgb16(pixels) => {
            RgbImage::from_raw(width, height, high(pixels.into_raw())).map(DynamicImage::ImageRgb8)
        }
        DynamicImage::ImageRgba16(pixels) => {
            RgbaImage::from_raw(width, height, high(pixels.into_raw())).map(DynamicImage::ImageRgba8)
        }
        image => Some(image),
    }
    .ok_or("decode")
}

/// 8-bit RGB or RGBA in sRGB, converted from what the source is drawn as.
fn to_srgb(image: DynamicImage, source_color: &SourceColor) -> Result<DynamicImage, &'static str> {
    let image = eight_bit(image)?;
    let alpha = image.color().has_alpha();
    let Some((transform, source, target)) = srgb_transform(source_color, image.color())? else {
        return Ok(if alpha {
            DynamicImage::ImageRgba8(image.into_rgba8())
        } else {
            DynamicImage::ImageRgb8(image.into_rgb8())
        });
    };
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
