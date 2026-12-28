use super::*;
use super::super::{tests::{Answer, Server}, WireBody, WireNeed};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use risunest_ir::{clock::Fixed, rng::Tape};
use serde_json::{json, value::RawValue, Value};
use std::io::{Cursor, Write};
use std::sync::Mutex;
use std::time::Duration;

#[test]
fn snapshot_includes_every_image_setting() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../src/ts/process/nativeImage.ts");
    let source = std::fs::read_to_string(path).unwrap();
    let keys = source.split_once("const databaseKeys = [").unwrap().1.split_once(']').unwrap().0;
    let keys: Vec<_> = keys.split(',').map(str::trim).filter(|key| !key.is_empty()).map(|key| key.trim_matches('\'')).collect();
    assert_eq!(keys, risunest_services::image::DATABASE_KEYS);
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Cases<'a> {
    #[serde(borrow)]
    cases: Vec<&'a RawValue>,
    now: Option<f64>,
    boundary_tape: Option<Vec<f64>>,
}

struct Example {
    request: ImageRequest,
    replies: Vec<(Vec<u8>, Vec<(&'static str, String)>)>,
    expected: Value,
    context: Session,
}

// The first case of each set is a complete successful generation. Some
// cases include isolated UTF-16 units, so decode just the selected record.
fn example(provider: &str, id: Option<&str>) -> Example {
    #[derive(Deserialize)]
    struct Named { id: String }
    let named = |record: &&RawValue| id.is_none_or(|id| serde_json::from_str::<Named>(record.get()).unwrap().id == id);
    let read = |suffix: &str| {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../tests/fixtures/rust-core/services/image/{provider}.{suffix}.json"));
        std::fs::read_to_string(path).unwrap()
    };
    let cases = read("cases");
    let cases: Cases = serde_json::from_str(&cases).unwrap();
    let entry: Value = serde_json::from_str(cases.cases.iter().find(|record| named(record)).unwrap().get()).unwrap();
    let expected = read("expected");
    let expected: Cases = serde_json::from_str(&expected).unwrap();
    let mut expected: Value = serde_json::from_str(expected.cases.iter().find(|record| named(record)).unwrap().get()).unwrap();
    assert_eq!(entry["id"], expected["id"]);
    let expected = expected["result"].take();
    let request = serde_json::from_value(json!({
        "settings": expected["db"].to_string(),
        "prompt": entry["call"]["prompt"], "negative": entry["call"]["neg"],
        "returnSdData": entry["call"]["returnSdData"],
        "hubUrl": expected["hubUrl"].as_str().unwrap_or("https://hub.invalid"),
        "orientation": entry["options"]["orientation"],
        "characters": entry["options"].get("characters").map(Value::to_string),
        "useCoords": entry["options"]["use_coords"],
    })).unwrap();
    let random = entry["random"].as_array().map(|values| values.iter().map(|v| v.as_f64().unwrap()).collect())
        .unwrap_or_else(|| cases.boundary_tape.unwrap());
    let context = Session::new(Box::new(Fixed(cases.now.unwrap())), Box::new(Tape::new(random)));
    let replies = entry["replies"].as_array().unwrap().iter().map(|reply| {
        let body = if let Some(data) = reply["base64"].as_str() { STANDARD.decode(data).unwrap() }
            else { serde_json::to_vec(&reply["json"]).unwrap() };
        let headers = reply["headers"]["content-type"].as_str().map(|mime| ("content-type", mime.to_owned())).into_iter().collect();
        (body, headers)
    }).collect();
    Example { request, replies, expected, context }
}

fn local(port: u16, url: &str) -> String {
    let path = url.split_once("://").unwrap().1.split_once('/').unwrap().1;
    format!("http://127.0.0.1:{port}/{path}")
}

fn done(response: ImageResponse) -> Value {
    match response {
        ServiceResponse::Done { done } => serde_json::to_value(done).unwrap(),
        other => panic!("expected a result, got {other:?}"),
    }
}

#[tokio::test]
async fn native_provider_requests_and_images_follow_the_page_oracles() {
    let app = crate::test_app::mock_app();
    let providers = ["webui", "dalle", "fal", "imagen", "openai-compat", "kei", "comfy", "comfyui", "wavespeed", "novelai"];
    let sets = providers.map(|provider| (provider, None)).into_iter().chain([("novelai", Some("novelai-characters-with-orientation"))]);
    for (provider, id) in sets {
        let Example { request, replies, expected, context } = example(provider, id);
        let answers = Mutex::new(replies.into_iter());
        let server = Server::start(move |_| match answers.lock().unwrap().next() {
            Some((body, headers)) => Answer::Headed { status: 200, headers, body },
            None => Answer::Close,
        });
        let port = server.port;
        let urls = Arc::new(Mutex::new(Vec::new()));
        let record = urls.clone();
        let http = NativeHttp::resolving(move |url| {
            record.lock().unwrap().push(url.to_owned());
            local(port, url)
        });
        let state = ImageState::with_server(context, http, CAPS, Arc::new(ImageNeeds(app.handle().clone())));
        let result = done(state.start(request).await);
        assert_eq!(result["outcome"]["returned"], expected["outcome"]["resolved"], "{provider}: {result}");
        assert_eq!(result["alerts"], expected["alerts"], "{provider}");
        let received = server.received();
        let wanted = expected["requests"].as_array().unwrap();
        assert_eq!(received.len(), wanted.len(), "{provider}");
        for (i, (actual, wanted)) in received.iter().zip(wanted).enumerate() {
            assert_eq!(urls.lock().unwrap()[i], wanted["url"], "{provider}");
            assert_eq!(actual.method, wanted["method"], "{provider}");
            assert_eq!(actual.body, wanted["body"].as_str().unwrap_or_default().as_bytes(), "{provider} {}", actual.target);
            for pair in wanted["headers"].as_array().unwrap() {
                let name = pair[0].as_str().unwrap().to_ascii_lowercase();
                let header = actual.headers.iter().find(|(key, _)| key == &name).unwrap();
                assert_eq!(header.1, pair[1].as_str().unwrap().as_bytes(), "{provider} {name}");
            }
        }
    }
}

fn webview(context: Session) -> ImageState {
    let http = NativeHttp::resolving(|_| panic!("expected a WebView fetch"));
    ImageState::with_server(context, http, CAPS, Arc::new(super::super::Unserved))
}

fn fetch(response: ImageResponse) -> (u32, WireNeed) {
    let ServiceResponse::Need { session, need } = response else { panic!("expected fetch: {response:?}") };
    (session, need)
}

#[tokio::test]
async fn stability_sends_the_form_and_resumes_with_the_webview_bytes() {
    let Example { request, replies, expected, context } = example("stability", None);
    let app = crate::test_app::mock_app();
    app.manage(webview(context));
    let state = app.state::<ImageState>();
    let (id, need) = fetch(native_image_start(app.state(), request, tauri::ipc::Channel::new(|_| Ok(()))).await.unwrap());
    let WireNeed::Fetch { url, headers, body: Some(WireBody::Text { text }), max_response_bytes, .. } = need else { panic!() };
    let wanted = &expected["requests"][0];
    assert_eq!(url, wanted["url"]);
    assert_eq!(serde_json::to_value(headers).unwrap(), wanted["headers"]);
    assert_eq!(text, wanted["body"]);
    assert_eq!(max_response_bytes, 128 << 20);
    let head = br#"{"status":200,"headers":[]}"#;
    let frame = [&id.to_le_bytes()[..], &(head.len() as u32).to_le_bytes(), head, &replies[0].0].concat();
    let result = done(state.0.resume_raw(&frame).await.respond(generated));
    assert_eq!(result["outcome"]["returned"], expected["outcome"]["resolved"]);
}

fn model_request() -> ImageRequest {
    serde_json::from_value(json!({
        "wavespeedModels": "synthetic-key", "url": "https://unused.invalid"
    })).unwrap()
}

fn model_state(server: &Server) -> ImageState {
    let port = server.port;
    let http = NativeHttp::resolving(move |url| {
        assert_eq!(url, "https://api.wavespeed.ai/api/v3/models");
        local(port, url)
    });
    ImageState::with_server(session(), http, CAPS, Arc::new(super::super::Unserved))
}

#[tokio::test]
async fn wavespeed_models_request_and_projection() {
    let response = json!({"code":200,"data":[
        {"type":"text-to-video","model_id":"video","name":"Skip","base_price":1},
        {"type":"image-to-image","model_id":"edit","name":"Edit","base_price":0.125,
         "api_schema":{"api_schemas":[{},{"request_schema":{"properties":{"loras":null,"prompt":"internal"}}}]}},
        {"type":"text-to-image","model_id":"draw","name":"그림","base_price":"0.10",
         "api_schema":{"api_schemas":[{"request_schema":{"properties":{}}}]}},
        {"type":"text-to-image","model_id":"free","name":"Free"}
    ]});
    let server = Server::start(move |_| Answer::Respond { status: 200, body: serde_json::to_vec(&response).unwrap() });
    let app = crate::test_app::mock_app();
    app.manage(model_state(&server));
    let result = native_image_start(app.state(), model_request(), tauri::ipc::Channel::new(|_| Ok(()))).await.unwrap();
    let requests = server.received();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "GET");
    assert!(request.body.is_empty());
    assert!(request.headers.contains(&("authorization".to_owned(), b"Bearer synthetic-key".to_vec())));
    assert_eq!(done(result), json!({"models":[
        {"type":"image-to-image","model_id":"edit","name":"Edit","base_price":0.125,
         "supportsImageInput":true,"supportsLoras":true},
        {"type":"text-to-image","model_id":"draw","name":"그림","base_price":"0.10",
         "supportsImageInput":false,"supportsLoras":false},
        {"type":"text-to-image","model_id":"free","name":"Free","base_price":null,
         "supportsImageInput":false,"supportsLoras":false}
    ]}));
}

#[tokio::test]
async fn wavespeed_models_fail_without_echoing_provider_data() {
    let cases = [
        (200, r#"{"code":403,"data":[],"message":"synthetic-key"}"#, json!({"error":"invalid"})),
        (403, r#"{"code":200,"data":[]}"#, json!({"error":"fetch"})),
        (200, "not JSON", json!({"error":"fetch"})),
        (200, r#""not JSON""#, json!({"error":"parse"})),
        (200, r#"{"code":200,"data":{}}"#, json!({"error":"invalid"})),
        (200, r#"{"code":200,"data":[{"type":"text-to-image","model_id":"m","name":"synthetic-key"}]}"#, json!({"error":"invalid"})),
        (200, r#""{\"code\":200,\"data\":[]}""#, json!({"models":[]})),
    ];
    let replies = Mutex::new(cases.iter().map(|(status, body, _)| (*status, body.as_bytes().to_vec())).collect::<Vec<_>>().into_iter());
    let server = Server::start(move |_| match replies.lock().unwrap().next() {
        Some((status, body)) => Answer::Respond { status, body },
        None => Answer::Close,
    });
    let state = model_state(&server);
    for (_, _, expected) in &cases {
        assert_eq!(done(state.start(model_request()).await), *expected);
    }
    assert_eq!(server.received().len(), cases.len());
}

#[tokio::test(start_paused = true)]
async fn wavespeed_waits_between_polls_and_can_be_cancelled_while_waiting() {
    // A paused clock jumps to the next timer when nothing runs, except while a blocking task is running.
    let (_held, hold) = std::sync::mpsc::channel::<()>();
    tokio::task::spawn_blocking(move || { let _ = hold.recv(); });
    // Real time in small steps for the requests, against far more time on the clock.
    async fn advance(step: Duration) {
        std::thread::sleep(Duration::from_millis(1));
        tokio::time::advance(step).await;
    }
    const STEP: Duration = Duration::from_millis(50);
    let Example { request, replies, context, .. } = example("wavespeed", None);
    let server = Server::start(move |_| Answer::Respond { status: 200, body: replies[0].0.clone() });
    let port = server.port;
    let http = NativeHttp::resolving(move |url| local(port, url));
    let app = crate::test_app::mock_app();
    app.manage(ImageState::with_server(context, http, CAPS, Arc::new(super::super::Unserved)));
    let (send, mut ids) = tokio::sync::mpsc::unbounded_channel();
    let started = tauri::ipc::Channel::new(move |body| {
        send.send(body.deserialize::<u32>().unwrap()).unwrap();
        Ok(())
    });
    let running = app.handle().clone();
    let task = tokio::spawn(async move { native_image_start(running.state(), request, started).await.unwrap() });
    // The submit and the first poll, then the wait before the next one.
    while server.received().len() < 2 { advance(Duration::ZERO).await; }
    let first = tokio::time::Instant::now();
    while server.received().len() < 3 { advance(STEP).await; }
    assert!(first.elapsed() >= Duration::from_secs(3), "polled again after {:?}", first.elapsed());
    for _ in 0..20 { advance(STEP).await; }
    native_image_cancel(app.state(), ids.recv().await.unwrap()).await.unwrap();
    assert!(matches!(task.await.unwrap(), ServiceResponse::Failed { failed: "services-cancelled" }));
    assert_eq!(server.received().len(), 3);
}

#[tokio::test]
async fn page_reset_stops_an_http_request_and_the_response_bound_fails_oversized_images() {
    let server = Server::start(|_| Answer::Hold);
    let port = server.port;
    let http = NativeHttp::resolving(move |url| local(port, url));
    let app = crate::test_app::mock_app();
    app.manage(ImageState::with_server(session(), http, CAPS, Arc::new(super::super::Unserved)));
    let running = app.handle().clone();
    let (send, mut ids) = tokio::sync::mpsc::unbounded_channel();
    let started = tauri::ipc::Channel::new(move |body| {
        send.send(body.deserialize::<u32>().unwrap()).unwrap();
        Ok(())
    });
    let other = running.clone();
    let task = tokio::spawn(async move { native_image_start(running.state(), example("webui", None).request, started).await.unwrap() });
    let second = tokio::spawn(async move {
        native_image_start(other.state(), example("webui", None).request, tauri::ipc::Channel::new(|_| Ok(()))).await.unwrap()
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while server.received().len() < 2 { tokio::task::yield_now().await; }
    }).await.unwrap();
    let id = tokio::time::timeout(Duration::from_secs(5), ids.recv()).await.expect("session id before HTTP completes").unwrap();
    native_image_cancel(app.state(), id).await.unwrap();
    assert!(matches!(tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap(),
        ServiceResponse::Failed { failed: "services-cancelled" }));
    assert!(!second.is_finished());
    crate::reset_renderer_sessions(app.handle());
    assert!(matches!(tokio::time::timeout(Duration::from_secs(5), second).await.unwrap().unwrap(),
        ServiceResponse::Failed { failed: "services-cancelled" }));

    let server = Server::start(|_| Answer::Respond { status: 200, body: br#"{"images":["ok"]}"#.to_vec() });
    let port = server.port;
    let http = NativeHttp::resolving(move |url| local(port, url));
    let state = ImageState::with_server(session(), http, Caps { response_bytes: 4, ..CAPS }, Arc::new(super::super::Unserved));
    let result = done(state.start(example("webui", None).request).await);
    assert_eq!(result["outcome"]["returned"], "");
    assert_eq!(result["alerts"], json!([{"message": "\"RangeError: The response body is larger than 4 bytes\""}]));
}

#[tokio::test]
async fn comfy_alerts_the_serialized_http_plugin_error_whole() {
    let Example { request, replies, context, .. } = example("comfy", None);
    let server = Server::start(move |_| Answer::Respond { status: 200, body: replies[0].0.clone() });
    let port = server.port;
    let refused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = refused.local_addr().unwrap().port();
    drop(refused);
    let url = format!("http://127.0.0.1:{closed}/history");
    let error = crate::platform_tls::client_builder().build().unwrap().get(&url).send().await.unwrap_err();
    let expected = serde_json::to_value(tauri_plugin_http::Error::Network(error)).unwrap();
    let http = NativeHttp::resolving(move |target| if target.ends_with("/history") { url.clone() } else { local(port, target) });
    let state = ImageState::with_server(context, http, CAPS, Arc::new(super::super::Unserved));
    let result = done(state.start(request).await);
    assert_eq!(result["alerts"], json!([{ "message": expected }]));
}

fn archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        writer.start_file(*name, zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Deflated)).unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn media(need: Need) -> Reply {
    let app = crate::test_app::mock_app();
    app.manage(crate::native_media::ipc::NativeMediaIpcState::default());
    let budget = Budget::new(Policy::PER_NEED.limits(64 << 20), Arc::default()).unwrap();
    ImageNeeds(app.handle().clone()).serve(need, &budget).unwrap().0
}

#[test]
fn archive_selects_the_first_image_and_validates_the_other_entries() {
    let read = |archive| media(Need::ArchiveImage { archive, max_entry_bytes: 8 });
    let jpg = ("a.JPG", &b"jpg"[..]);
    let png = ("b.png", &b"png"[..]);
    for (first, second) in [(jpg, png), (png, jpg)] {
        assert!(matches!(read(archive(&[("info", b"x"), first, second])), Reply::ArchiveImage(Some(bytes)) if bytes == first.1));
    }
    assert!(matches!(read(archive(&[jpg, png, ("a.JPG", b"new")])), Reply::ArchiveImage(Some(bytes)) if bytes == b"new"));
    assert!(matches!(read(archive(&[("info", b"x")])), Reply::ArchiveImage(None)));
    assert!(matches!(read(archive(&[jpg, ("extra", b"123456789")])), Reply::Failed { .. }));
    assert!(matches!(read(vec![1]), Reply::Failed { .. }));
}

#[test]
fn reference_is_centered_on_black_and_undecodable_or_oversize_images_fail() {
    use image::{codecs::png::PngEncoder, ImageEncoder, Rgb, RgbImage};
    let draw = |image| media(Need::Letterbox { image, side: 12 });
    for (w, h) in [(4, 2), (2, 4), (2, 2)] {
        let red = Rgb([255, 0, 0]);
        let picture = RgbImage::from_pixel(w, h, red);
        let mut data = Vec::new();
        PngEncoder::new(&mut data).write_image(&picture, w, h, image::ColorType::Rgb8.into()).unwrap();
        let Reply::Png(png) = draw(data) else { panic!("not letterboxed") };
        let square = image::load_from_memory_with_format(&png, image::ImageFormat::Png).unwrap().into_rgb8();
        assert_eq!(square.dimensions(), (12, 12));
        for (x, y, pixel) in square.enumerate_pixels() {
            let black = w > h && !(3..9).contains(&y) || w < h && !(3..9).contains(&x);
            assert_eq!(*pixel, if black { Rgb([0; 3]) } else { red }, "({x},{y})");
        }
    }
    assert!(matches!(draw(vec![0]), Reply::Failed { .. }));
    // GIF logical screen of 65535 by 65535, valid first frame of one pixel.
    let mut huge = STANDARD.decode("R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==").unwrap();
    huge[6..10].fill(255);
    assert!(matches!(draw(huge), Reply::Failed { .. }));
}
