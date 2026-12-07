use super::{convert, decide, prepare, provider_target, Conversion, Decision, Request, Settings};
use crate::asset_repository::{ObjectPart, PayloadCas};
use crate::native_media::ipc::{NativeMediaIpcState, NATIVE_MEDIA_IPC_CHUNK_BYTES};
use crate::native_media::tests::{
    animated_apng_fixture, animated_gif_fixture, animated_webp_fixture, animation_frame, encoded_fixture,
    png_chunk, png_chunks, with_exif_orientation, write_cas_object,
};
use crate::persistent_store::AssetAlias;
use image::codecs::gif::GifDecoder;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{
    AnimationDecoder, DynamicImage, ExtendedColorType, GrayImage, ImageEncoder, ImageFormat, Luma, Rgb, RgbImage,
    Rgba, RgbaImage,
};
use moxcms::{ColorProfile, Layout, TransformOptions};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::Path;
use tempfile::TempDir;

const DECISION_CASES: &[u8] =
    include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/fixtures/rust-core/inlay-provider/decisions.cases.json"));
const DECISION_EXPECTED: &[u8] =
    include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/fixtures/rust-core/inlay-provider/decisions.expected.json"));
const TARGET_CASES: &[u8] =
    include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/fixtures/rust-core/inlay-provider/targets.cases.json"));
const TARGET_EXPECTED: &[u8] =
    include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/fixtures/rust-core/inlay-provider/targets.expected.json"));

/// The lowest PSNR a q85 conversion keeps against Lanczos3 scaling of the same source: the
/// conversion measured 32.4 dB on this picture, and the floor leaves room for encoder builds.
const PSNR_FLOOR_DB: f64 = 30.0;

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The case and recorded result pairs of an oracle set whose cases file is the one it was recorded from.
fn oracle(cases: &[u8], expected: &[u8]) -> Vec<(Value, Value)> {
    let (file, recorded): (Value, Value) = (serde_json::from_slice(cases).unwrap(), serde_json::from_slice(expected).unwrap());
    assert_eq!(recorded["fixtureSha256"], json!(sha256_hex(cases)), "regenerate the expected file");
    let (file, recorded) = (file["cases"].as_array().unwrap(), recorded["cases"].as_array().unwrap());
    assert_eq!(file.len(), recorded.len());
    file.iter()
        .zip(recorded)
        .map(|(case, result)| {
            assert_eq!(case["id"], result["id"]);
            (case.clone(), result["result"].clone())
        })
        .collect()
}

/// A PNG that ends after its header: enough for every decision, which never reads pixels.
fn png_header(width: u32, height: u32) -> Vec<u8> {
    let mut header = width.to_be_bytes().to_vec();
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend(png_chunk(b"IHDR", &header));
    bytes.extend(png_chunk(b"IDAT", &[0x78, 0x9c]));
    bytes.extend(png_chunk(b"IEND", &[]));
    bytes
}

/// The JPEG with its frame header claiming `width` x `height`.
fn with_jpeg_size(mut jpeg: Vec<u8>, width: u32, height: u32) -> Vec<u8> {
    let mut offset = 2;
    loop {
        assert_eq!(jpeg[offset], 0xff);
        let marker = jpeg[offset + 1];
        if marker == 0xc0 {
            jpeg[offset + 5..offset + 7].copy_from_slice(&(height as u16).to_be_bytes());
            jpeg[offset + 7..offset + 9].copy_from_slice(&(width as u16).to_be_bytes());
            return jpeg;
        }
        offset += 2 + usize::from(u16::from_be_bytes([jpeg[offset + 2], jpeg[offset + 3]]));
    }
}

/// The GIF with its logical screen set to `width` x `height`.
fn with_gif_screen(mut gif: Vec<u8>, width: u32, height: u32) -> Vec<u8> {
    gif[6..8].copy_from_slice(&(width as u16).to_le_bytes());
    gif[8..10].copy_from_slice(&(height as u16).to_le_bytes());
    gif
}

/// The bytes a decision case names; see the oracle's cases generator.
fn case_bytes(format: &str, width: u32, height: u32) -> Vec<u8> {
    match format {
        "png" => png_header(width, height),
        "apng" => animated_apng_fixture(&[30, 40], width, height),
        "jpeg" => with_jpeg_size(encoded_fixture(ImageFormat::Jpeg, 16, 16), width, height),
        "webp" => encoded_fixture(ImageFormat::WebP, width, height),
        "animated-webp" => animated_webp_fixture(&[30, 40], width, height),
        "gif" => with_gif_screen(animated_gif_fixture(&[30], 2, 2), width, height),
        "avif" => b"\0\0\0\x10ftypavif\0\0\0\0".to_vec(),
        "damaged" => b"\x89PNG\r\n\x1a\n\x01\x02\x03\x04".to_vec(),
        other => panic!("unknown format {other}"),
    }
}

fn dimension(value: &Value) -> Option<i64> {
    value.as_i64()
}

fn size(value: &Value) -> u32 {
    value.as_u64().unwrap() as u32
}

#[test]
fn decides_as_the_canvas_path_decided() {
    // What the native side leaves to the canvas path, and why: no AVIF decoder, a canvas side libwebp cannot encode,
    // and bytes no decoder reads, which the canvas path also sends as stored.
    let declined = BTreeMap::from([
        ("avif", "format"),
        ("decode-failure", "decode"),
        ("png-200000x10", "dimensions"),
        ("png-1x2000000", "dimensions"),
        ("png-1x1048577", "dimensions"),
    ]);
    let mut seen = Vec::new();
    for (case, recorded) in oracle(DECISION_CASES, DECISION_EXPECTED) {
        let id = case["id"].as_str().unwrap();
        if case["dataUri"] == json!(false) {
            // The page never asks the native side about text that is not a data URI.
            assert_eq!(recorded["kind"], "stored", "{id}");
            continue;
        }
        let (width, height) = (size(&case["width"]), size(&case["height"]));
        let bytes = case_bytes(case["format"].as_str().unwrap(), width, height);
        let decision = decide(&Request {
            mime: case["mime"].as_str().unwrap(),
            width: dimension(&case["aliasWidth"]),
            height: dimension(&case["aliasHeight"]),
            bytes: &bytes,
            still_frame: case["stillFrame"] != json!(false),
        });
        let drawn = || (size(&recorded["width"]), size(&recorded["height"]));
        match (recorded["kind"].as_str().unwrap(), &decision) {
            ("stored", Decision::Stored) if case["decodeFails"] == json!(false) => {}
            ("converted", Decision::Convert(conversion)) => assert_eq!(conversion.output, drawn(), "{id}"),
            ("stored" | "converted", Decision::Unsupported(reason)) => {
                assert_eq!(declined.get(id), Some(reason), "{id}");
                if *reason == "dimensions" {
                    assert_eq!(provider_target(width, height), Some(drawn()), "{id}");
                }
                seen.push(id.to_owned());
            }
            (kind, decision) => panic!("{id}: the page sent {kind}, the native side decided {decision:?}"),
        }
    }
    seen.sort();
    assert_eq!(seen, declined.keys().map(|id| id.to_string()).collect::<Vec<_>>());
}

#[test]
fn scales_to_the_size_the_canvas_draws() {
    for (case, recorded) in oracle(TARGET_CASES, TARGET_EXPECTED) {
        let expected = (!recorded.is_null()).then(|| (size(&recorded[0]), size(&recorded[1])));
        assert_eq!(provider_target(size(&case["width"]), size(&case["height"])), expected, "{}", case["id"]);
    }
}

fn conversion(bytes: &[u8], mime: &str) -> Conversion {
    match decide(&Request { mime, width: None, height: None, bytes, still_frame: true }) {
        Decision::Convert(conversion) => conversion,
        other => panic!("{mime}: expected a conversion, got {other:?}"),
    }
}

fn webp(data: &[u8]) -> DynamicImage {
    image::load_from_memory_with_format(data, ImageFormat::WebP).unwrap()
}

/// Whether the WebP holds its image as a lossless bitstream.
fn lossless(data: &[u8]) -> bool {
    let mut kinds = Vec::new();
    let mut offset = 12;
    while offset + 8 <= data.len() {
        kinds.push(&data[offset..offset + 4]);
        let length = u32::from_le_bytes(data[offset + 4..offset + 8].try_into().unwrap()) as usize;
        offset += 8 + length + length % 2;
    }
    assert!(kinds.iter().any(|kind| matches!(*kind, b"VP8L" | b"VP8 ")), "no image chunk in {kinds:?}");
    kinds.contains(&&b"VP8L"[..])
}

fn png(image: &DynamicImage) -> Vec<u8> {
    let mut output = Cursor::new(Vec::new());
    image.write_to(&mut output, ImageFormat::Png).unwrap();
    output.into_inner()
}

/// An APNG whose default image (seed 9) is not part of its two-frame animation (seeds 0 and 1).
fn apng_with_hidden_default(width: u32, height: u32) -> Vec<u8> {
    let image_data = |seed: u32| -> Vec<u8> {
        png_chunks(&png(&DynamicImage::ImageRgba8(animation_frame(width, height, seed))))
            .into_iter()
            .filter(|(kind, _)| kind == "IDAT")
            .flat_map(|(_, payload)| payload)
            .collect()
    };
    let base = png(&DynamicImage::ImageRgba8(animation_frame(width, height, 9)));
    let (_, header) = png_chunks(&base).into_iter().find(|(kind, _)| kind == "IHDR").unwrap();
    let mut output = base[..8].to_vec();
    output.extend(png_chunk(b"IHDR", &header));
    output.extend(png_chunk(b"acTL", &[0, 0, 0, 2, 0, 0, 0, 0]));
    output.extend(png_chunk(b"IDAT", &image_data(9)));
    for (index, seed) in [0u32, 1].into_iter().enumerate() {
        let sequence = index as u32 * 2;
        let mut control = sequence.to_be_bytes().to_vec();
        control.extend_from_slice(&width.to_be_bytes());
        control.extend_from_slice(&height.to_be_bytes());
        control.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 30, 3, 232, 0, 0]);
        output.extend(png_chunk(b"fcTL", &control));
        let mut frame = (sequence + 1).to_be_bytes().to_vec();
        frame.extend(image_data(seed));
        output.extend(png_chunk(b"fdAT", &frame));
    }
    output.extend(png_chunk(b"IEND", &[]));
    output
}

#[test]
fn first_frames_and_unscaled_stills_convert_exactly_at_full_quality() {
    let gif = animated_gif_fixture(&[30, 40], 24, 12);
    let (gif_first, gif_second) = {
        let mut frames = GifDecoder::new(Cursor::new(&gif)).unwrap().into_frames();
        let mut next = || frames.next().unwrap().unwrap().into_buffer();
        (next(), next())
    };
    assert_ne!(gif_second, gif_first);
    let still = encoded_fixture(ImageFormat::Png, 24, 12);
    let still_pixels = image::load_from_memory(&still).unwrap().to_rgba8();
    for (name, bytes, mime, expected) in [
        ("gif", gif, "image/gif", gif_first),
        ("apng", animated_apng_fixture(&[30, 40], 24, 12), "image/png", animation_frame(24, 12, 0)),
        // As in Chromium, a default image outside the animation is not its first frame.
        ("apng hidden default", apng_with_hidden_default(24, 12), "image/png", animation_frame(24, 12, 0)),
        ("webp", animated_webp_fixture(&[30, 40], 24, 12), "image/webp", animation_frame(24, 12, 0)),
        // The page converts a type providers do not list even when it is small.
        ("png", still, "image/apng", still_pixels),
    ] {
        let conversion = conversion(&bytes, mime);
        let exact = convert(&bytes, &conversion, 100).unwrap();
        assert!(lossless(&exact.data), "{name}");
        assert_eq!((exact.width, exact.height), (24, 12), "{name}");
        assert_eq!(webp(&exact.data).to_rgba8(), expected, "{name}");
        assert_eq!(convert(&bytes, &conversion, 100).unwrap().data, exact.data, "{name}");
        let lossy = convert(&bytes, &conversion, 85).unwrap();
        assert!(!lossless(&lossy.data), "{name}");
        assert_eq!(convert(&bytes, &conversion, 85).unwrap().data, lossy.data, "{name}");
    }
}

fn psnr(first: &RgbImage, second: &RgbImage) -> f64 {
    assert_eq!(first.dimensions(), second.dimensions());
    let squared: f64 = first
        .as_raw()
        .iter()
        .zip(second.as_raw())
        .map(|(a, b)| (f64::from(*a) - f64::from(*b)).powi(2))
        .sum();
    10.0 * (255.0f64.powi(2) / (squared / first.as_raw().len() as f64)).log10()
}

#[test]
fn a_scaled_image_stays_close_to_lanczos3_scaling() {
    let source = RgbImage::from_fn(1100, 1000, |x, y| {
        let (x, y) = (f64::from(x), f64::from(y));
        Rgb([
            (128.0 + 100.0 * (x * 0.5).sin()) as u8,
            (128.0 + 100.0 * (y * 0.37).sin()) as u8,
            (128.0 + 60.0 * ((x + y) * 0.21).sin()) as u8,
        ])
    });
    let bytes = png(&DynamicImage::ImageRgb8(source.clone()));
    let conversion = conversion(&bytes, "image/png");
    assert_eq!(Some(conversion.output), provider_target(1100, 1000));
    let converted = convert(&bytes, &conversion, 85).unwrap();
    let output = webp(&converted.data).to_rgb8();
    let (width, height) = conversion.output;
    assert_eq!(output.dimensions(), (width, height));
    let reference = image::imageops::resize(&source, width, height, FilterType::Lanczos3);
    let measured = psnr(&output, &reference);
    eprintln!("q85 PSNR against Lanczos3: {measured:.2} dB");
    assert!(measured >= PSNR_FLOOR_DB, "{measured:.2} dB is under the {PSNR_FLOOR_DB} dB floor");
}

/// A picture whose stored top-left quadrant is dark and the rest light.
fn quadrant_picture(width: u32, height: u32) -> RgbImage {
    RgbImage::from_fn(width, height, |x, y| {
        if x < width / 2 && y < height / 2 { Rgb([20, 20, 20]) } else { Rgb([230, 230, 230]) }
    })
}

/// The mean light of the middle half of each quadrant: top left, top right, bottom left, bottom right.
fn quadrant_light(image: &RgbImage) -> [f64; 4] {
    let (width, height) = image.dimensions();
    let mean = |left: u32, top: u32| {
        let (from_x, from_y) = (left + width / 8, top + height / 8);
        let (to_x, to_y) = (left + width * 3 / 8, top + height * 3 / 8);
        let mut sum = 0.0;
        for y in from_y..to_y {
            for x in from_x..to_x {
                sum += f64::from(image.get_pixel(x, y)[0]);
            }
        }
        sum / f64::from((to_x - from_x) * (to_y - from_y))
    };
    [mean(0, 0), mean(width / 2, 0), mean(0, height / 2), mean(width / 2, height / 2)]
}

fn with_png_exif(png: &[u8], orientation: u8) -> Vec<u8> {
    let mut tiff = b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
    tiff.extend_from_slice(&[orientation, 0, 0, 0, 0, 0, 0, 0]);
    let mut output = png[..8].to_vec();
    for (kind, payload) in png_chunks(png) {
        output.extend(png_chunk(kind.as_bytes().try_into().unwrap(), &payload));
        if kind == "IHDR" {
            output.extend(png_chunk(b"eXIf", &tiff));
        }
    }
    output
}

#[test]
fn exif_rotations_come_out_upright() {
    let jpeg = |width, height| {
        let mut output = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(quadrant_picture(width, height)).write_to(&mut output, ImageFormat::Jpeg).unwrap();
        output.into_inner()
    };
    let png_source = |width, height| png(&DynamicImage::ImageRgb8(quadrant_picture(width, height)));
    // Orientation 6 turns the stored top left to the top right, and 8 turns it to the bottom left.
    for (name, bytes, mime, dark) in [
        ("large jpeg 6", with_exif_orientation(jpeg(1100, 1000), 6), "image/jpeg", 1),
        ("jpeg 8", with_exif_orientation(jpeg(48, 32), 8), "image/jpg", 2),
        ("png 6", with_png_exif(&png_source(48, 32), 6), "image/apng", 1),
        ("png 8", with_png_exif(&png_source(48, 32), 8), "image/apng", 2),
    ] {
        let conversion = conversion(&bytes, mime);
        let (stored_width, stored_height) = conversion.decoded;
        let expected = provider_target(stored_height, stored_width).unwrap_or((stored_height, stored_width));
        let converted = convert(&bytes, &conversion, 85).unwrap();
        assert_eq!((converted.width, converted.height), expected, "{name}");
        let output = webp(&converted.data).to_rgb8();
        assert_eq!(output.dimensions(), expected, "{name}");
        for (quadrant, light) in quadrant_light(&output).into_iter().enumerate() {
            if quadrant == dark {
                assert!(light < 80.0, "{name}: quadrant {quadrant} is {light}");
            } else {
                assert!(light > 170.0, "{name}: quadrant {quadrant} is {light}");
            }
        }
    }
}

#[test]
fn translucent_pixels_keep_their_alpha() {
    let source = RgbaImage::from_fn(32, 16, |x, y| {
        Rgba([(x * 8) as u8, (y * 16) as u8, 200, ((x + y * 32) * 7 % 256) as u8])
    });
    assert!(source.pixels().filter(|pixel| pixel[3] == 0).count() >= 2);
    let bytes = png(&DynamicImage::ImageRgba8(source.clone()));
    let conversion = conversion(&bytes, "image/apng");
    let exact = webp(&convert(&bytes, &conversion, 100).unwrap().data);
    assert!(exact.color().has_alpha());
    // As on the canvas, a fully transparent pixel keeps no color.
    let expected = RgbaImage::from_fn(32, 16, |x, y| {
        let pixel = *source.get_pixel(x, y);
        if pixel[3] == 0 { Rgba([0; 4]) } else { pixel }
    });
    assert_eq!(exact.to_rgba8(), expected);
    let lossy = webp(&convert(&bytes, &conversion, 85).unwrap().data);
    assert!(lossy.color().has_alpha());
    let alpha: Vec<u8> = lossy.to_rgba8().pixels().map(|pixel| pixel[3]).collect();
    assert!(alpha.iter().zip(source.pixels()).all(|(out, pixel)| out.abs_diff(pixel[3]) <= 8));
}

fn tagged_png(color: ExtendedColorType, width: u32, height: u32, pixels: &[u8], profile: Vec<u8>) -> Vec<u8> {
    let mut output = Vec::new();
    let mut encoder = PngEncoder::new(&mut output);
    encoder.set_icc_profile(profile).unwrap();
    encoder.write_image(pixels, width, height, color).unwrap();
    output
}

#[test]
fn a_color_profile_converts_to_srgb() {
    let source = RgbImage::from_fn(16, 16, |x, y| Rgb([(x * 16) as u8, 255 - (y * 16) as u8, if (x + y) % 2 == 0 { 255 } else { 0 }]));
    let p3 = ColorProfile::new_display_p3();
    let bytes = tagged_png(ExtendedColorType::Rgb8, 16, 16, source.as_raw(), p3.encode().unwrap());
    let output = webp(&convert(&bytes, &conversion(&bytes, "image/apng"), 100).unwrap().data).to_rgb8();
    assert_ne!(output, source);
    let transform = p3
        .create_transform_8bit(Layout::Rgb, &ColorProfile::new_srgb(), Layout::Rgb, TransformOptions::default())
        .unwrap();
    let mut expected = vec![0; source.as_raw().len()];
    transform.transform(source.as_raw(), &mut expected).unwrap();
    assert_eq!(output.into_raw(), expected);

    let gray_source = GrayImage::from_fn(16, 16, |x, y| Luma([(x * 16 + y) as u8]));
    let gray = ColorProfile::new_gray_with_gamma(1.6);
    let bytes = tagged_png(ExtendedColorType::L8, 16, 16, gray_source.as_raw(), gray.encode().unwrap());
    let output = webp(&convert(&bytes, &conversion(&bytes, "image/apng"), 100).unwrap().data).to_rgb8();
    let transform = gray
        .create_transform_8bit(Layout::Gray, &ColorProfile::new_srgb(), Layout::Rgb, TransformOptions::default())
        .unwrap();
    let mut expected = vec![0; gray_source.as_raw().len() * 3];
    transform.transform(gray_source.as_raw(), &mut expected).unwrap();
    assert_ne!(output, DynamicImage::ImageLuma8(gray_source).to_rgb8());
    assert_eq!(output.into_raw(), expected);
}

fn with_png_chunks_after(png: &[u8], after: &str, added: &[Vec<u8>]) -> Vec<u8> {
    let mut output = png[..8].to_vec();
    for (kind, payload) in png_chunks(png) {
        output.extend(png_chunk(kind.as_bytes().try_into().unwrap(), &payload));
        if kind == after {
            added.iter().for_each(|chunk| output.extend_from_slice(chunk));
        }
    }
    output
}

fn riff_chunk(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut chunk = kind.to_vec();
    chunk.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    chunk.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        chunk.push(0);
    }
    chunk
}

/// A still lossless WebP in the extended format, with an EXIF orientation.
fn webp_with_exif(width: u32, height: u32, orientation: u8) -> Vec<u8> {
    let simple = encoded_fixture(ImageFormat::WebP, width, height);
    assert_eq!(&simple[12..16], b"VP8L");
    let mut tiff = b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
    tiff.extend_from_slice(&[orientation, 0, 0, 0, 0, 0, 0, 0]);
    let mut canvas = vec![0x08 | 0x10, 0, 0, 0];
    canvas.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
    canvas.extend_from_slice(&(height - 1).to_le_bytes()[..3]);
    let mut body = b"WEBP".to_vec();
    body.extend(riff_chunk(b"VP8X", &canvas));
    body.extend_from_slice(&simple[12..]);
    body.extend(riff_chunk(b"EXIF", &tiff));
    let mut output = b"RIFF".to_vec();
    output.extend_from_slice(&(body.len() as u32).to_le_bytes());
    output.extend(body);
    output
}

#[test]
fn leaves_to_the_canvas_what_it_would_draw_differently() {
    let decline = |bytes: &[u8], mime: &str| match decide(&Request { mime, width: None, height: None, bytes, still_frame: true }) {
        Decision::Unsupported(reason) => reason,
        other => panic!("{mime}: expected a decline, got {other:?}"),
    };
    let still = encoded_fixture(ImageFormat::Png, 8, 4);
    let gamma = png_chunk(b"gAMA", &45_455u32.to_be_bytes());
    let srgb = png_chunk(b"sRGB", &[0]);
    assert_eq!(decline(&with_png_chunks_after(&still, "IHDR", &[gamma.clone()]), "image/apng"), "color");
    // A gamma beside an sRGB tag is what browsers ignore, so that one converts.
    assert!(matches!(
        decide(&Request {
            mime: "image/apng",
            width: None,
            height: None,
            bytes: &with_png_chunks_after(&still, "IHDR", &[gamma, srgb.clone()]),
            still_frame: true,
        }),
        Decision::Convert(_)
    ));
    let tagged = tagged_png(ExtendedColorType::Rgb8, 1, 1, &[1, 2, 3], ColorProfile::new_display_p3().encode().unwrap());
    assert_eq!(decline(&with_png_chunks_after(&tagged, "IHDR", &[srgb]), "image/apng"), "color");
    assert_eq!(decline(&with_png_chunks_after(&still, "IHDR", &[png_chunk(b"cICP", &[1, 13, 0, 1])]), "image/apng"), "color");
    let broken_profile = tagged_png(ExtendedColorType::Rgb8, 1, 1, &[1, 2, 3], vec![0; 132]);
    assert_eq!(decline(&broken_profile, "image/apng"), "color profile");

    // Chromium leaves a WebP's EXIF orientation alone, and browsers disagree on an animation's.
    assert_eq!(decline(&webp_with_exif(8, 4, 6), "image/x-webp"), "orientation");
    assert_eq!(decline(&with_png_exif(&animated_apng_fixture(&[30, 40], 8, 4), 6), "image/png"), "orientation");

    let gif = animated_gif_fixture(&[30, 40], 4, 4);
    let flags = gif[10];
    let table = if flags & 0x80 != 0 { 3 << ((flags & 7) + 1) } else { 0 };
    let mut profiled = gif[..13 + table].to_vec();
    profiled.extend_from_slice(b"\x21\xff\x0bICCRGBG1012\x04\x01\x02\x03\x04\x00");
    profiled.extend_from_slice(&gif[13 + table..]);
    assert_eq!(decline(&profiled, "image/gif"), "color profile");

    // The page finds an animation control after the image data, which the decoder ignores.
    let late_animation = with_png_chunks_after(&still, "IDAT", &[png_chunk(b"acTL", &[0, 0, 0, 2, 0, 0, 0, 0])]);
    assert_eq!(decline(&late_animation, "image/png"), "animation");
    assert_eq!(decline(&with_gif_screen(gif, 65_535, 65_535), "image/gif"), "memory");
    let mut bitmap = b"BM".to_vec();
    bitmap.resize(64, 0);
    assert_eq!(decline(&bitmap, "image/bmp"), "format");
    assert_eq!(decline(&still, "image/png;x=1"), "mime");
}

fn alias_for(bytes: &[u8], mime: &str, dimensions: Option<(i64, i64)>) -> AssetAlias {
    AssetAlias {
        key: "inlay-key".to_owned(),
        object_hash: Some(sha256_hex(bytes)),
        kind: "inlay".to_owned(),
        size: bytes.len() as i64,
        mime: mime.to_owned(),
        name: "image".to_owned(),
        ext: "png".to_owned(),
        inlay_type: Some("image".to_owned()),
        width: dimensions.map(|(width, _)| width),
        height: dimensions.map(|(_, height)| height),
        metadata: json!({}),
    }
}

fn cas_reader(root: &Path) -> impl FnOnce(&str, u64) -> std::io::Result<ObjectPart> + '_ {
    move |hash, size| PayloadCas::new(root)?.read_object_part(hash, 0, size, size)
}

#[test]
fn answers_for_the_stored_object_and_releases_what_it_held() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("data");
    std::fs::create_dir_all(&root).unwrap();
    let ipc = NativeMediaIpcState::default();
    ipc.configure(temp.path().join("ipc")).unwrap();
    let settings = Settings { quality: 85, still_frame: true };
    let answer = |alias: &AssetAlias, settings: Settings, reuse: Option<&str>| {
        let answer = serde_json::to_value(prepare(alias, cas_reader(&root), &ipc, None, settings, reuse).unwrap()).unwrap();
        assert_eq!(ipc.held_transfers().1, 0);
        answer
    };

    let still = encoded_fixture(ImageFormat::Png, 8, 4);
    let (hash, _) = write_cas_object(&root, &still);
    assert_eq!(answer(&alias_for(&still, "image/png", Some((8, 4))), settings, None), json!({ "kind": "stored", "size": still.len() }));
    let absent = encoded_fixture(ImageFormat::Png, 9, 4);
    assert_eq!(answer(&alias_for(&absent, "image/png", None), settings, None), json!({ "kind": "unsupported", "reason": "missing" }));
    let mut huge = alias_for(&still, "image/png", None);
    huge.size = 600 * 1024 * 1024;
    let unread = prepare(&huge, |_, _| panic!("read a stored object past the memory budget"), &ipc, None, settings, None);
    assert_eq!(serde_json::to_value(unread.unwrap()).unwrap(), json!({ "kind": "unsupported", "reason": "memory" }));

    let alias = alias_for(&still, "image/apng", None);
    let converted = answer(&alias, settings, None);
    assert_eq!(converted["kind"], "converted");
    assert_eq!(converted["contentHash"], json!(hash));
    assert_eq!(converted["size"], json!(still.len()));
    let output = &converted["output"];
    assert_eq!(output["metadata"], json!({ "mime": "image/webp", "width": 8, "height": 4 }));
    assert_eq!((output["outputId"].clone(), output["sourceKept"].clone()), (Value::Null, json!(false)));
    let data: Vec<u8> = serde_json::from_value(output["data"].clone()).unwrap();
    assert_eq!(output["outputSize"], json!(data.len()));
    assert_eq!(webp(&data).to_rgba8().dimensions(), (8, 4));
    assert_eq!(ipc.held_transfers(), (0, 0));

    assert_eq!(answer(&alias, settings, Some(hash.as_str())), json!({ "kind": "reused", "size": still.len(), "contentHash": hash }));
    assert_eq!(answer(&alias, settings, Some("0".repeat(64).as_str()))["kind"], "converted");
    assert_eq!(ipc.held_transfers(), (0, 0));

    // A lossless picture of noise is larger than one IPC chunk, so it is spooled.
    let noise = png(&DynamicImage::ImageRgba8(animation_frame(320, 320, 7)));
    write_cas_object(&root, &noise);
    let spooled = serde_json::to_value(
        prepare(&alias_for(&noise, "image/apng", None), cas_reader(&root), &ipc, None, Settings { quality: 100, still_frame: true }, None)
            .unwrap(),
    )
    .unwrap();
    let output = &spooled["output"];
    assert_eq!(output["data"], Value::Null);
    let total = output["outputSize"].as_u64().unwrap();
    assert!(total > NATIVE_MEDIA_IPC_CHUNK_BYTES as u64);
    assert_eq!(ipc.held_transfers(), (1, total));
    let data = ipc.take_output(output["outputId"].as_str().unwrap(), total).unwrap();
    assert_eq!(webp(&data).to_rgba8(), animation_frame(320, 320, 7));
    assert_eq!(ipc.held_transfers(), (0, 0));
}
