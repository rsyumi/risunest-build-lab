//! The images of a reply are stored however large its body is.
use super::{loopback::{serve, Reply}, output_harness, output_host, phase, vertex_send::bind_image_writer, view_hooks::{bounded, part}, Phase, USER_AGENT};
use crate::native_generation::{aux_request, host_port::{HostExchange, HostPort}, ollama_decode::Cancellation, owner::{OwnerExecution, OwnerLimits}};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

/// A PNG cannot shorten noise, so this has about three bytes for each pixel.
fn noise(mut seed: u32, side: u32) -> Vec<u8> {
    let noise = image::RgbImage::from_fn(side, side, |_, _| image::Rgb(std::array::from_fn(|_| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as u8
    })));
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(noise).write_to(&mut bytes, image::ImageFormat::Png).unwrap();
    bytes.into_inner()
}

/// About 120 KB.
fn picture(seed: u32) -> Vec<u8> { noise(seed, 200) }

fn painted(pictures: &[Vec<u8>]) -> Reply {
    let mut parts = vec![json!({"text":"Low tide."})];
    parts.extend(pictures.iter().map(|picture| json!({"inlineData":{"mimeType":"image/png","data":STANDARD.encode(picture)}})));
    Reply::Respond { status: "200 OK", body: json!({"candidates":[{"content":{"role":"model","parts":parts}}]}).to_string().into_bytes() }
}

/// Sends once to an image model. Returns the execution, the stored replies and the stored images.
async fn send(pictures: &[Vec<u8>], limits: OwnerLimits) -> (OwnerExecution, Vec<Value>, Vec<Vec<u8>>) {
    let server = serve(vec![painted(pictures)]).await;
    let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":false,"requestRetrys":0,"risunestInlayFormat":"original"},
        "preset":{"aiModel":"reverse_proxy","customAPIFormat":5,"customProxyRequestModel":"gemini-synthetic","proxyKey":"synthetic-key",
            "forceReplaceUrl":format!("{}/gemini", server.origin),"outputImageModal":true}}));
    let _app = bind_image_writer(&mut harness);
    let before = harness.messages().len();
    let ready = harness.ready().await;
    let execution = tokio::time::timeout(Duration::from_secs(600), harness.execute_with(ready, limits)).await.expect("the send did not end").unwrap();
    assert_eq!(server.requests().len(), 1);
    let page = harness.store.gallery_page(&serde_json::from_value(json!({"type":"image"})).unwrap()).unwrap();
    let cas = crate::asset_repository::PayloadCas::new(harness.store.repository_root()).unwrap();
    let stored = page.items.iter().map(|item| cas.read_object(item.alias.object_hash.as_ref().unwrap()).unwrap().unwrap()).collect();
    (execution, harness.messages().split_off(before), stored)
}

fn small_limits() -> OwnerLimits {
    let mut limits = OwnerLimits::production();
    let decode = &mut limits.transport.decode;
    (decode.max_encoded_bytes, decode.max_layer_decoded_bytes, decode.max_total_decoded_bytes) = (64 * 1024, 64 * 1024, 64 * 1024);
    limits.transport.max_buffered_bytes = 64 * 1024;
    limits
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_image_of_a_reply_is_stored_when_its_body_is_over_the_limit_of_a_text() {
    let mut pictures = [1, 2, 3].map(picture).to_vec();
    let (execution, rows, mut stored) = send(&pictures, small_limits()).await;
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_eq!(rows.len(), 1);
    let text = rows[0]["data"].as_str().unwrap();
    assert!(text.starts_with("Low tide.") && text.matches("{{inlayeddata::").count() == 3, "{text}");
    pictures.sort();
    stored.sort();
    assert!(stored == pictures, "the stored images differ");
}

// Ten images of 20 MB in one reply, whose body has 270 MB.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "takes minutes in a debug build"]
async fn ten_large_images_are_stored_with_little_more_memory_than_their_files() {
    let mut pictures = (1..=10).map(|seed| noise(seed, 2_600)).collect::<Vec<_>>();
    let files = pictures.iter().map(Vec::len).sum::<usize>();
    let mut limits = OwnerLimits::production();
    limits.compat.max_owned_bytes = files + files / 4;
    let started = std::time::Instant::now();
    let (execution, _, mut stored) = send(&pictures, limits).await;
    println!("{files} bytes of images in {:?}", started.elapsed());
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    pictures.sort();
    stored.sort();
    assert!(stored == pictures, "the stored images differ");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_with_too_many_images_names_the_reply() {
    let mut wire = small_limits();
    wire.transport.max_stream_bytes = 64 * 1024;
    let mut held = small_limits();
    held.compat.max_owned_bytes = 1024 * 1024;
    for (label, limits) in [("body", wire), ("memory", held)] {
        let (execution, rows, stored) = send(&vec![picture(1); 12], limits).await;
        assert_eq!((phase(&execution), rows.len(), stored.len()), (Phase::Failed, 0, 0), "{label}");
        let failure = execution.diagnostic.unwrap().failure;
        assert_eq!((failure.category.as_str(), failure.stage.as_deref()), ("limit", Some("body")), "{label}: {failure:?}");
    }
}

// The page shows the text of such a reply and leaves the images out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compatible_reply_that_carries_an_image_beside_its_text_is_stored() {
    let image = format!("data:image/png;base64,{}", "iVBORw0K".repeat(20 * 1024 * 1024 / 8));
    let message = json!({"role":"assistant","content":"Painted.","images":[{"type":"image_url","image_url":{"url":image}}]});
    let server = serve(vec![Reply::Respond { status: "200 OK", body: json!({"choices":[{"index":0,"message":message}]}).to_string().into_bytes() }]).await;
    let mut harness = output_harness(&server.origin, &json!({"root":{"useStreaming":false,"requestRetrys":0},"preset":{"aiModel":"reverse_proxy",
        "customAPIFormat":0,"customProxyRequestModel":"synthetic-model","proxyKey":"synthetic-key",
        "forceReplaceUrl":format!("{}/v1/chat/completions", server.origin)}}));
    let ready = harness.ready().await;
    let execution = bounded(harness.execute(ready)).await.unwrap();
    assert_eq!(phase(&execution), Phase::Completed, "{:?}", execution.diagnostic);
    assert_eq!(harness.messages().last().unwrap()["data"], "Painted.");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_gets_a_large_image_of_another_request() {
    let picture = (0..13 * 1024 * 1024).map(|at: usize| (at * 7 + at / 251) as u8).collect::<Vec<_>>();
    let server = serve(vec![painted(std::slice::from_ref(&picture))]).await;
    let settings = json!({"subModel":"xcustom:::drawing","requestRetrys":0,"customModels":[{"id":"xcustom:::drawing","internalId":"drawing",
        "format":5,"url":format!("{}/drawing", server.origin),"key":"synthetic-key","flags":[1]}]});
    let mut harness = output_harness(&server.origin, &json!({"root":settings,"preset":settings}));
    let request: aux_request::Request = serde_json::from_value(json!({"requestId":"image","mode":"submodel","options":{"storesImages":true},
        "expectedRevision":harness.store.revision().unwrap(),"messages":[{"role":"user","content":"Paint."}],
        "characterId":"character","conversationId":"conversation","host":output_host(false)})).unwrap();
    let prepared = request.capture(&mut harness.store, USER_AGENT).unwrap()
        .unwrap_or_else(|refusal| panic!("{}", serde_json::to_value(refusal).unwrap()));
    let port = Arc::<HostPort>::default();
    let page = async {
        let consumer = uuid::Uuid::new_v4();
        let next = port.exchange(consumer, true, None, None, Duration::from_secs(60)).await.unwrap();
        let HostExchange::Call { id, .. } = next else { panic!("the image was not offered: {next:?}") };
        let call = serde_json::to_value(&next).unwrap()["call"].take();
        port.exchange(consumer, true, Some(id), part(id, json!({"ok":true})), Duration::ZERO).await.unwrap();
        call
    };
    let cancel = Cancellation::new();
    let (response, call) = bounded(async { tokio::join!(prepared.execute(&cancel, Some(port.clone())), page) }).await;
    assert_eq!(call["kind"], "storeInlay");
    assert!(STANDARD.decode(call["data"].as_str().unwrap()).unwrap() == picture, "the page got another image");
    let response = serde_json::to_value(response).unwrap();
    assert_eq!(response["result"], format!("Low tide.\n\n{{{{inlayeddata::{}}}}}", call["key"].as_str().unwrap()));
}
