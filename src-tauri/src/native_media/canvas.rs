use super::provider_image::{Header, MEMORY_BUDGET_BYTES};
use super::{EncodedInlayImage, InlayImageMetadata};
use crate::native_file_jobs::character_png_export::{prepare_png_portrait, PngExportLimits};
use std::borrow::Cow;

/// The answer for a picture the canvas has to draw because the re-encoder would draw it differently.
pub(super) const PNG_DECLINED: &str = "native-png-declined";

pub(super) fn encode_webp(
    data: &[u8], width: u32, height: u32, quality: f32,
) -> Result<EncodedInlayImage<'static>, String> {
    let pixels = u64::from(width) * u64::from(height);
    if width == 0 || height == 0 || width > 16383 || height > 16383
        || pixels > 16 * 1024 * 1024 || pixels * 4 != data.len() as u64
        || !quality.is_finite() || !(0.0..=1.0).contains(&quality)
    {
        return Err("invalid plugin WebP canvas input".to_owned());
    }
    let encoded = webp::Encoder::from_rgba(data, width, height)
        .encode_simple(false, quality * 100.0)
        .map_err(|error| format!("failed to encode plugin WebP canvas: {error:?}"))?
        .to_vec();
    Ok(EncodedInlayImage {
        metadata: InlayImageMetadata {
            key: "plugin-canvas".to_owned(),
            kind: "inlay".to_owned(),
            size: encoded.len() as u64,
            mime: "image/webp".to_owned(),
            name: "canvas.webp".to_owned(),
            ext: "webp".to_owned(),
            inlay_type: "image".to_owned(),
            width: Some(width), height: Some(height), preservation_reason: None,
        },
        data: Cow::Owned(encoded),
    })
}

/// The PNG the canvas writes for a picture it draws exactly as decoded, as the PNG card
/// export writes it, or `PNG_DECLINED` for every other picture.
pub(super) fn reencode_png(data: &[u8]) -> Result<EncodedInlayImage<'static>, String> {
    let header = Header::read(data).map_err(|_| PNG_DECLINED)?;
    if header.plain_rgba_peak(data).is_none_or(|peak| peak > MEMORY_BUDGET_BYTES) {
        return Err(PNG_DECLINED.to_owned());
    }
    let (width, height) = header.dimensions();
    let encoded = prepare_png_portrait(data.to_vec(), PngExportLimits::default(), || false)
        .map_err(|_| PNG_DECLINED)?;
    Ok(EncodedInlayImage {
        metadata: InlayImageMetadata {
            key: "canvas-png".to_owned(),
            kind: "inlay".to_owned(),
            size: encoded.len() as u64,
            mime: "image/png".to_owned(),
            name: "image.png".to_owned(),
            ext: "png".to_owned(),
            inlay_type: "image".to_owned(),
            width: Some(width), height: Some(height), preservation_reason: None,
        },
        data: Cow::Owned(encoded),
    })
}

#[cfg(test)]
mod tests {
    use super::{reencode_png, PNG_DECLINED};
    use crate::native_file_jobs::character_png_export::{prepare_png_portrait, PngExportLimits};
    use crate::native_media::provider_image::{Header, MEMORY_BUDGET_BYTES};
    use crate::native_media::tests::{encoded_fixture, with_exif_orientation};
    use image::codecs::jpeg::JpegEncoder;
    use image::{DynamicImage, ExtendedColorType, ImageEncoder, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};
    use std::io::Cursor;

    #[test]
    fn encodes_canvas_pixels_with_transparency_at_quality_endpoints() {
        for quality in [0.0, 0.85, 1.0] {
            let result = super::encode_webp(&[240, 120, 60, 0, 20, 40, 80, 128], 2, 1, quality).unwrap();
            assert_eq!(result.metadata.mime, "image/webp");
            let image = image::load_from_memory(&result.data).unwrap().into_rgba8();
            assert_eq!(image.dimensions(), (2, 1));
            assert_eq!(image.get_pixel(0, 0)[3], 0);
            assert_eq!(image.get_pixel(1, 0)[3], 128);
        }
    }

    #[test]
    fn rejects_invalid_canvas_dimensions_bytes_and_quality() {
        for (width, height, quality) in [
            (0, 1, 0.85), (1, 0, 0.85), (16384, 1, 0.85),
            (u32::MAX, u32::MAX, 0.85), (4097, 4097, 0.85), (2, 1, 0.85),
            (1, 1, -0.1), (1, 1, 1.1), (1, 1, f32::NAN), (1, 1, f32::INFINITY),
        ] {
            assert!(super::encode_webp(&[0; 4], width, height, quality).is_err());
        }
    }

    fn encoded(image: DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut output = Cursor::new(Vec::new());
        image.write_to(&mut output, format).unwrap();
        output.into_inner()
    }

    /// `jpeg` with the size its baseline frame header declares replaced.
    fn with_jpeg_size(mut jpeg: Vec<u8>, width: u16, height: u16) -> Vec<u8> {
        let mut offset = 2;
        while jpeg[offset + 1] != 0xc0 {
            offset += 2 + usize::from(u16::from_be_bytes([jpeg[offset + 2], jpeg[offset + 3]]));
        }
        jpeg[offset + 5..offset + 7].copy_from_slice(&height.to_be_bytes());
        jpeg[offset + 7..offset + 9].copy_from_slice(&width.to_be_bytes());
        jpeg
    }

    #[test]
    fn reencodes_plain_pictures_as_the_card_export_does_and_declines_the_rest() {
        // An opaque JPEG or WebP comes out as the PNG card export writes it.
        let picture = RgbImage::from_fn(24, 16, |x, y| Rgb([(x * 10) as u8, (y * 15) as u8, 90]));
        for format in [ImageFormat::Jpeg, ImageFormat::WebP] {
            let stored = encoded(DynamicImage::ImageRgb8(picture.clone()), format);
            let result = reencode_png(&stored).unwrap();
            let expected = prepare_png_portrait(stored, PngExportLimits::default(), || false).unwrap();
            assert_eq!(result.data.as_ref(), expected.as_slice(), "{format:?}");
            let metadata = &result.metadata;
            assert_eq!(
                (metadata.mime.as_str(), metadata.width, metadata.height, metadata.size),
                ("image/png", Some(24), Some(16), expected.len() as u64),
            );
        }

        // The canvas turns, converts, premultiplies or picks a frame of everything else.
        let jpeg = encoded(DynamicImage::ImageRgb8(picture.clone()), ImageFormat::Jpeg);
        let mut tagged = Vec::new();
        let mut encoder = JpegEncoder::new(&mut tagged);
        encoder.set_icc_profile(moxcms::ColorProfile::new_display_p3().encode().unwrap()).unwrap();
        encoder.write_image(picture.as_raw(), 24, 16, ExtendedColorType::Rgb8).unwrap();
        let translucent = RgbaImage::from_fn(24, 16, |x, _| Rgba([200, 120, 40, (x * 10) as u8]));
        for (name, declined) in [
            ("oriented", with_exif_orientation(jpeg.clone(), 6)),
            ("profiled", tagged),
            ("translucent", encoded(DynamicImage::ImageRgba8(translucent), ImageFormat::WebP)),
            ("gif", encoded_fixture(ImageFormat::Gif, 24, 16)),
            ("unknown", b"not a picture".to_vec()),
        ] {
            assert_eq!(reencode_png(&declined).err().as_deref(), Some(PNG_DECLINED), "{name}");
        }

        // A picture whose decoding and PNG would not fit the encoders' budget is declined unread.
        let budget = |jpeg: &[u8]| Header::read(jpeg).unwrap().plain_rgba_peak(jpeg).unwrap();
        assert!(budget(&with_jpeg_size(jpeg.clone(), 5_800, 5_800)) <= MEMORY_BUDGET_BYTES);
        assert!(budget(&with_jpeg_size(jpeg, 6_200, 6_200)) > MEMORY_BUDGET_BYTES);
    }
}
