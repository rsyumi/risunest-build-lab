use super::{copy_rendition, jpeg_quality, render, stored_object, StoredObject};
use crate::asset_repository::{ObjectPart, PayloadCas};
use crate::native_media::ipc::{encode_direct, NativeMediaIpcState, NATIVE_MEDIA_IPC_CHUNK_BYTES};
use crate::native_media::provider_image::{decide, Decision, Request};
use crate::native_media::tests::{
    animated_gif_fixture, animation_frame, encoded_fixture, png_chunk, with_exif_orientation, write_cas_object,
};
use crate::persistent_store::PersistentStoreState;
use image::codecs::gif::GifDecoder;
use image::codecs::png::PngEncoder;
use image::{AnimationDecoder, DynamicImage, ExtendedColorType, ImageEncoder, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};
use moxcms::{ColorProfile, Layout, TransformOptions};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Cursor;
use std::path::Path;
use tauri::Manager;
use tempfile::TempDir;

const CAPABILITY: &str = "0123456789abcdef0123456789abcdef";

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The URL the page holds for `bytes` stored as `mime`, as `createTauriCasObjectUrl` builds it.
fn media_url(bytes: &[u8], mime: &str) -> String {
    let hash = sha256_hex(bytes);
    let key = hex::encode(format!("assets/objects/{}/{}", &hash[..2], &hash[2..]));
    let mime = mime.replace('/', "%2F").replace('+', "%2B");
    format!("http://127.0.0.1:49152/{CAPABILITY}/{key}?mime={mime}&size={}", bytes.len())
}

fn object(bytes: &[u8], mime: &str) -> StoredObject {
    stored_object(&media_url(bytes, mime)).expect("a stored object URL")
}

fn cas_reader(root: &Path) -> impl FnOnce(&str, u64) -> std::io::Result<ObjectPart> + '_ {
    move |hash, size| PayloadCas::new(root)?.read_object_part(hash, 0, size, size)
}

fn held_reader(bytes: Vec<u8>) -> impl FnOnce(&str, u64) -> std::io::Result<ObjectPart> {
    move |_, _| Ok(ObjectPart::Bytes(bytes))
}

/// The answer for `bytes`, with its output read back as the page reads it.
fn rendered(bytes: &[u8], quality: f64) -> (Value, Vec<u8>) {
    let ipc = NativeMediaIpcState::default();
    let temp = TempDir::new().unwrap();
    ipc.configure(temp.path().join("ipc")).unwrap();
    let answer = render(&object(bytes, "image/png"), held_reader(bytes.to_vec()), &ipc, None, jpeg_quality(quality)).unwrap();
    let answer = serde_json::to_value(answer).unwrap();
    assert_eq!(answer["kind"], "converted", "{answer}");
    let output = &answer["output"];
    let data = match output["outputId"].as_str() {
        Some(id) => ipc.take_output(id, output["outputSize"].as_u64().unwrap()).unwrap(),
        None => serde_json::from_value(output["data"].clone()).unwrap(),
    };
    assert_eq!(ipc.held_transfers(), (0, 0));
    (answer, data)
}

fn jpeg(data: &[u8]) -> RgbImage {
    image::load_from_memory_with_format(data, ImageFormat::Jpeg).unwrap().to_rgb8()
}

fn unsupported(answer: Result<super::CopyRendition, String>) -> Value {
    let answer = serde_json::to_value(answer.unwrap()).unwrap();
    assert_eq!(answer["kind"], "unsupported", "{answer}");
    answer["reason"].clone()
}

fn png(image: &DynamicImage) -> Vec<u8> {
    let mut output = Cursor::new(Vec::new());
    image.write_to(&mut output, ImageFormat::Png).unwrap();
    output.into_inner()
}

/// A PNG that ends after its header, which is all the decisions read.
fn png_header(width: u32, height: u32, color: u8) -> Vec<u8> {
    let mut header = width.to_be_bytes().to_vec();
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, color, 0, 0, 0]);
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend(png_chunk(b"IHDR", &header));
    bytes.extend(png_chunk(b"IDAT", &[0x78, 0x9c]));
    bytes.extend(png_chunk(b"IEND", &[]));
    bytes
}

fn mean_error(first: &RgbImage, second: &RgbImage) -> f64 {
    assert_eq!(first.dimensions(), second.dimensions());
    let total: f64 = first.as_raw().iter().zip(second.as_raw()).map(|(a, b)| f64::from(a.abs_diff(*b))).sum();
    total / first.as_raw().len() as f64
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

#[test]
fn copy_rendition_reads_the_object_a_media_url_serves() {
    let bytes = encoded_fixture(ImageFormat::Png, 4, 2);
    let hash = sha256_hex(&bytes);
    assert_eq!(
        stored_object(&media_url(&bytes, "image/png")),
        Some(StoredObject { hash, mime: "image/png".to_owned(), size: bytes.len() as u64 })
    );
    let url = media_url(&bytes, "image/png");
    let long_type = media_url(&bytes, &format!("image/{}", "x".repeat(16_384)));
    for refused in [
        url.replace("http://", "https://"),
        url.replace("127.0.0.1:49152", "localhost:49152"),
        url.replace("127.0.0.1:49152", "127.0.0.1"),
        url.replace("http://", "http://user@"),
        url.replace(CAPABILITY, &CAPABILITY[1..]),
        url.replace(CAPABILITY, &CAPABILITY.to_uppercase()),
        url.replace(&format!("/{CAPABILITY}"), ""),
        format!("{url}&thumbnail=v1"),
        url.replace("&size=", "&length="),
        url.replace("?mime=image%2Fpng&", "?"),
        url.replace("/6173736574", "/626c6f6273746f72652f"),
        long_type,
        "blob:http://127.0.0.1:49152/copy".to_owned(),
        "data:image/png;base64,AA==".to_owned(),
    ] {
        assert_eq!(stored_object(&refused), None, "{refused}");
    }

    // A source the media server would not serve is answered before the store is touched.
    let app = crate::test_app::mock_app();
    app.manage(PersistentStoreState::unopened_without_purge());
    let answer = copy_rendition(app.handle(), &url.replace(CAPABILITY, "x"), 90, None);
    assert_eq!(unsupported(answer), json!("source"));
}

#[test]
fn copy_rendition_draws_upright_srgb_pictures_on_black() {
    // An opaque picture comes out as it is stored.
    let gradient = RgbImage::from_fn(32, 32, |x, y| Rgb([(x * 8) as u8, (y * 8) as u8, 128]));
    let (answer, data) = rendered(&png(&DynamicImage::ImageRgb8(gradient.clone())), 1.0);
    assert_eq!(answer["output"]["metadata"], json!({ "mime": "image/jpeg", "width": 32, "height": 32 }));
    assert!(mean_error(&jpeg(&data), &gradient) < 4.0);

    // A translucent picture is composited onto black, transparent pixels included.
    let alpha = [255u8, 200, 128, 64, 0, 255, 32, 0];
    let translucent = RgbaImage::from_fn(64, 8, |x, _| Rgba([200, 120, 40, alpha[(x / 8) as usize]]));
    let on_black = RgbImage::from_fn(64, 8, |x, _| {
        let alpha = u32::from(alpha[(x / 8) as usize]);
        Rgb([200, 120, 40].map(|channel: u32| ((channel * alpha + 127) / 255) as u8))
    });
    let (_, data) = rendered(&png(&DynamicImage::ImageRgba8(translucent)), 1.0);
    assert!(mean_error(&jpeg(&data), &on_black) < 4.0);

    // Orientation 6 turns the stored top left quadrant to the top right, and the sides swap.
    let quadrants = RgbImage::from_fn(48, 32, |x, y| if x < 24 && y < 16 { Rgb([20; 3]) } else { Rgb([230; 3]) });
    let mut stored = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(quadrants).write_to(&mut stored, ImageFormat::Jpeg).unwrap();
    let (answer, data) = rendered(&with_exif_orientation(stored.into_inner(), 6), 0.9);
    assert_eq!((answer["output"]["metadata"]["width"].clone(), answer["output"]["metadata"]["height"].clone()), (json!(32), json!(48)));
    for (quadrant, light) in quadrant_light(&jpeg(&data)).into_iter().enumerate() {
        assert!(if quadrant == 1 { light < 80.0 } else { light > 170.0 }, "quadrant {quadrant} is {light}");
    }

    // A color profile is converted to sRGB.
    let colors = RgbImage::from_fn(16, 16, |x, _| if x < 8 { Rgb([200, 100, 50]) } else { Rgb([60, 140, 190]) });
    let p3 = ColorProfile::new_display_p3();
    let mut tagged = Vec::new();
    let mut encoder = PngEncoder::new(&mut tagged);
    encoder.set_icc_profile(p3.encode().unwrap()).unwrap();
    encoder.write_image(colors.as_raw(), 16, 16, ExtendedColorType::Rgb8).unwrap();
    let mut srgb = vec![0; colors.as_raw().len()];
    p3.create_transform_8bit(Layout::Rgb, &ColorProfile::new_srgb(), Layout::Rgb, TransformOptions::default())
        .unwrap()
        .transform(colors.as_raw(), &mut srgb)
        .unwrap();
    let srgb = RgbImage::from_raw(16, 16, srgb).unwrap();
    assert!(mean_error(&srgb, &colors) > 8.0);
    let (_, data) = rendered(&tagged, 1.0);
    assert!(mean_error(&jpeg(&data), &srgb) < 4.0);

    // An animation gives its first frame.
    let gif = animated_gif_fixture(&[30, 40], 24, 12);
    let frames: Vec<RgbImage> = GifDecoder::new(Cursor::new(&gif))
        .unwrap()
        .into_frames()
        .map(|frame| DynamicImage::ImageRgba8(frame.unwrap().into_buffer()).to_rgb8())
        .collect();
    let (_, data) = rendered(&gif, 1.0);
    let output = jpeg(&data);
    assert!(mean_error(&output, &frames[0]) < 10.0);
    assert!(mean_error(&output, &frames[1]) > 40.0);
}

/// The first value of the first quantization table: the luma DC step the quality sets.
fn luma_dc_step(jpeg: &[u8]) -> u8 {
    let at = jpeg.windows(2).position(|marker| marker == [0xff, 0xdb]).unwrap();
    assert_eq!(jpeg[at + 4] & 0x0f, 0);
    jpeg[at + 5]
}

#[test]
fn copy_rendition_encodes_at_the_quality_the_canvas_reads() {
    let picture = encoded_fixture(ImageFormat::Png, 16, 16);
    // The canvas reads 0.6 as quality 60 and 0.9 as 90, which scale the base step of 16.
    assert_eq!(luma_dc_step(&rendered(&picture, 0.6).1), 13);
    assert_eq!(luma_dc_step(&rendered(&picture, 0.9).1), 3);
}

#[test]
fn copy_rendition_leaves_to_the_canvas_what_it_would_draw_differently() {
    let ipc = NativeMediaIpcState::default();
    let answer = |object: &StoredObject, bytes: Vec<u8>| unsupported(render(object, held_reader(bytes), &ipc, None, 90));
    let still = encoded_fixture(ImageFormat::Png, 8, 4);

    // A file past the memory budget is never read, and neither is one whose picture would pass it.
    let mut huge = object(&still, "image/png");
    huge.size = 600 * 1024 * 1024;
    assert_eq!(unsupported(render(&huge, |_, _| panic!("read an object past the memory budget"), &ipc, None, 90)), json!("memory"));
    let large = png_header(9_000, 9_000, 2);
    assert!(matches!(
        decide(&Request { mime: "image/apng", width: None, height: None, bytes: &large, still_frame: true }),
        Decision::Convert(_)
    ));
    assert_eq!(answer(&object(&large, "image/png"), large.clone()), json!("memory"));

    // Past this side the canvas holds nothing to encode.
    let wide = png_header(32_768, 1, 2);
    assert_eq!(answer(&object(&wide, "image/png"), wide.clone()), json!("dimensions"));
    let widest = encoded_fixture(ImageFormat::Png, 32_767, 1);
    assert_eq!(rendered(&widest, 0.9).0["output"]["metadata"]["width"], json!(32_767));

    // The WebView reads a file of an SVG type as SVG, whatever its bytes are.
    assert_eq!(answer(&object(&still, "image/svg+xml; charset=utf-8"), still.clone()), json!("format"));

    let temp = TempDir::new().unwrap();
    let missing = render(&object(&still, "image/png"), cas_reader(temp.path()), &ipc, None, 90);
    assert_eq!(unsupported(missing), json!("missing"));
    write_cas_object(temp.path(), &still);
    let mut other_size = object(&still, "image/png");
    other_size.size += 1;
    assert_eq!(unsupported(render(&other_size, cas_reader(temp.path()), &ipc, None, 90)), json!("missing"));
    assert_eq!(ipc.held_transfers(), (0, 0));
}

#[test]
fn copy_rendition_delivers_and_releases_what_it_held() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("data");
    std::fs::create_dir_all(&root).unwrap();
    let ipc = NativeMediaIpcState::default();
    ipc.configure(temp.path().join("ipc")).unwrap();

    let still = encoded_fixture(ImageFormat::Png, 8, 4);
    write_cas_object(&root, &still);
    let inline = serde_json::to_value(render(&object(&still, "image/png"), cas_reader(&root), &ipc, None, 90).unwrap()).unwrap();
    let output = &inline["output"];
    assert_eq!((output["outputId"].clone(), output["sourceKept"].clone()), (Value::Null, json!(false)));
    let data: Vec<u8> = serde_json::from_value(output["data"].clone()).unwrap();
    assert_eq!(output["outputSize"], json!(data.len()));
    assert_eq!(jpeg(&data).dimensions(), (8, 4));
    assert_eq!(ipc.held_transfers(), (0, 0));

    // A JPEG of noise is larger than one IPC chunk, so it is spooled.
    let noise = png(&DynamicImage::ImageRgba8(animation_frame(320, 320, 7)));
    write_cas_object(&root, &noise);
    let spooled = serde_json::to_value(render(&object(&noise, "image/png"), cas_reader(&root), &ipc, None, 100).unwrap()).unwrap();
    let output = &spooled["output"];
    assert_eq!(output["data"], Value::Null);
    let total = output["outputSize"].as_u64().unwrap();
    assert!(total > NATIVE_MEDIA_IPC_CHUNK_BYTES as u64);
    assert_eq!(ipc.held_transfers(), (1, total));
    let data = ipc.take_output(output["outputId"].as_str().unwrap(), total).unwrap();
    assert_eq!(jpeg(&data).dimensions(), (320, 320));
    assert_eq!(ipc.held_transfers(), (0, 0));

    // A panic while the slot is held answers like a picture this cannot draw, and frees the slot.
    let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        render(&object(&still, "image/png"), |_, _| panic!("synthetic read failure"), &ipc, None, 90)
    }));
    let answer = answer.ok().and_then(Result::ok).map(|answer| serde_json::to_value(answer).unwrap());
    assert_eq!(answer, Some(json!({ "kind": "unsupported", "reason": "panic" })));
    assert_eq!(ipc.held_transfers(), (0, 0));
    let next = encode_direct(&ipc, "next", b"original", "file.bin", None, None);
    assert!(next.is_ok(), "{:?}", next.err());
}
