use super::*;
use crate::native_services::{tests::{Answer, Server}, WireBody, WireNeed};
use crate::persistent_store::{PersistentStore, PersistentStoreState};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, value::RawValue, Value as Json};
use std::{sync::Mutex, time::Duration};
use tauri::Manager;

fn say(settings: Json, text: &str) -> SpeechRequest {
    serde_json::from_value(json!({
        "kind": "say", "settings": settings.to_string(), "text": text, "httpError": "HTTP error",
        "translation": {
            "translatorType": "google", "translator": "en", "inputLanguage": "auto", "aiModel": "novellist",
            "usePlainFetch": false, "deeplKey": "", "deeplFreeApi": false, "deeplxUrl": null,
            "deeplxToken": "", "experimentalGoogle": false, "userAgent": "Synthetic/1.0"
        },
        "cache": { "generation": 0, "bytes": 1 << 20 }
    })).unwrap()
}

fn audio(response: SpeechResponse) -> Playback {
    match response {
        SpeechResponse::Done { done: WireOutcome::Say { alerts, playback: Some(audio), .. } } if alerts.is_empty() => audio,
        other => panic!("no audio: {other:?}"),
    }
}

fn fetch(response: SpeechResponse) -> (u32, String) {
    match response {
        SpeechResponse::Need { session, need: WireNeed::Fetch { url, .. } } => (session, url),
        other => panic!("no fetch: {other:?}"),
    }
}

fn frame(session: u32, headers: Json, bytes: &[u8]) -> Vec<u8> {
    let head = json!({"status": 200, "headers": headers}).to_string();
    [session.to_le_bytes().as_slice(), &(head.len() as u32).to_le_bytes(), head.as_bytes(), bytes].concat()
}

fn loopback(port: u16, url: &str) -> String {
    let path = url.split_once("://").unwrap().1.split_once('/').unwrap().1;
    format!("http://127.0.0.1:{port}/{path}")
}

// Read only the selected oracle rows. Other inputs include an isolated surrogate.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    base_db: Option<Json>,
    base_character: Option<Json>,
    cases: Vec<Box<RawValue>>,
}

impl Fixture {
    fn row(&self, name: &str) -> Json {
        #[derive(Deserialize)]
        struct Id { id: String }
        let raw = self.cases.iter().find(|case| serde_json::from_str::<Id>(case.get()).unwrap().id == name).unwrap();
        serde_json::from_str(raw.get()).unwrap()
    }
}

#[tokio::test]
async fn speech_modes_send_the_oracle_requests_and_deliver_the_recorded_audio() {
    let cases: Fixture = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/services/speech/say.cases.json")).unwrap();
    let expected: Fixture = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/services/speech/say.expected.json")).unwrap();
    let root = tempfile::tempdir().unwrap();
    let app = crate::test_app::mock_app();
    let mut store = PersistentStore::open(root.path()).unwrap();
    let reference = cases.row("gpt-basic");
    for (key, value) in reference["assets"].as_object().unwrap() {
        crate::external_storage::lww_tests::small_asset(&mut store, key, &STANDARD.decode(value.as_str().unwrap()).unwrap());
    }
    app.manage(PersistentStoreState::with_test_store(store));
    let translation = TranslationState::default();

    for name in ["eleven-basic", "vox-basic", "openai-custom", "novelai-basic", "hf-basic", "gpt-basic", "fish-basic"] {
        let input = cases.row(name);
        let result = &expected.row(name)["result"];
        let mut settings = cases.base_db.clone().unwrap();
        settings.as_object_mut().unwrap().extend(cases.base_character.as_ref().unwrap().as_object().unwrap().clone());
        settings.as_object_mut().unwrap().extend(input["character"].as_object().unwrap().clone());
        let replies = Mutex::new(input["replies"].as_array().unwrap().clone().into_iter());
        let server = Server::start(move |_| {
            let reply = replies.lock().unwrap().next().expect("unexpected request");
            let body = match reply["bytes"].as_str() {
                Some(data) => STANDARD.decode(data).unwrap(),
                None => serde_json::to_vec(&reply["json"]).unwrap(),
            };
            Answer::Respond { status: 200, body }
        });
        let port = server.port;
        let requests = result["requests"].as_array().unwrap();
        let first = requests[0].clone();
        let http = NativeHttp::resolving(move |url| {
            assert_eq!(first["transport"], "native");
            assert_eq!(first["url"], url);
            loopback(port, url)
        });
        let state = SpeechState::with(&translation, http, Arc::new(References(app.handle().clone())), CAPS);
        let mut step = state.start(&translation, say(settings, input["text"].as_str().unwrap())).await;
        // Drive the page's fetch against the same owned server and return its bytes through raw IPC.
        for (index, request) in requests.iter().enumerate().filter(|(_, r)| r["transport"] == "webview") {
            let SpeechResponse::Need { session, need: WireNeed::Fetch { url, method, headers, body, .. } } = step else {
                panic!("{name}: expected fetch, got {step:?}")
            };
            assert_eq!(request["url"], url, "{name}");
            assert_eq!(request["headers"], json!(headers), "{name}");
            let mut call = reqwest::Client::new().request(method.parse().unwrap(), loopback(port, &url));
            for (key, value) in headers { call = call.header(key, value); }
            if let Some(WireBody::Text { text }) = body { call = call.body(text); }
            let bytes = call.send().await.unwrap().bytes().await.unwrap();
            let reply = &input["replies"][index];
            let headers = reply.get("headers").cloned().unwrap_or_else(|| json!([]));
            step = response(state.driver.resume_raw(&frame(session, headers, &bytes)).await);
        }
        if name == "vox-basic" {
            assert_eq!(json!(&step)["done"]["translations"], json!([{"text":"Hello","result":"こんにちは"}]));
        }
        let played = audio(step);
        let sent = server.received();
        assert_eq!(sent.len(), requests.len(), "{name}");
        for (got, want) in sent.iter().zip(requests) {
            assert_eq!(want["method"], got.method, "{name}");
            assert_eq!(got.body, want["body"].as_str().unwrap_or_default().as_bytes(), "{name}");
            for header in want["headers"].as_array().unwrap() {
                let key = header[0].as_str().unwrap().to_ascii_lowercase();
                let value = header[1].as_str().unwrap().as_bytes().to_vec();
                assert!(got.headers.contains(&(key, value)), "{name}: {:?}", got.headers);
            }
        }
        let wanted = &result["playbacks"][0];
        assert_eq!(json!(played.mime), wanted["mime"], "{name}");
        assert_eq!(json!(played.gain).as_f64(), wanted["gain"].as_f64(), "{name}");
        let bytes = state.driver.take(played.audio.session).unwrap();
        assert_eq!(bytes.len(), played.audio.bytes);
        assert_eq!(STANDARD.encode(bytes), wanted["audio"], "{name}");
        assert_eq!(state.driver.take(played.audio.session), None);
        if name == "vox-basic" {
            // A normal translation of the same live row sees the embedded translation's cache entry.
            use risunest_services::translation::{Call, Entry, ErrorMode, Outcome, Translation};
            let budget = Budget::new(crate::native_services::limits(1 << 20), Arc::default()).unwrap();
            let SpeechRequest::Say { translation: settings, .. } = say(json!({}), "") else { unreachable!() };
            let call = Call { entry: Entry::Translate, text: Text::from_str("Hello", &budget).unwrap(), reverse: true, live: true, error_mode: ErrorMode::Alert };
            let mut lookup = Translation::new(&settings.settings(&budget).unwrap(), call, &budget).unwrap();
            let context = translation.context().context();
            let found = lookup.start(&mut context.lock().unwrap(), &budget).unwrap();
            assert!(matches!(found, Step::Done(Outcome::Returned { text, alert: None }) if text.as_unicode() == Some("こんにちは")));
        }
    }
}

#[tokio::test]
async fn reference_voices_resolve_both_key_forms_or_alert_before_the_request() {
    let root = tempfile::tempdir().unwrap();
    let app = crate::test_app::mock_app();
    let mut store = PersistentStore::open(root.path()).unwrap();
    let hash = crate::external_storage::lww_tests::small_asset(&mut store, "assets/local.wav", b"voice");
    store.commit_asset_alias(&crate::persistent_store::AssetAlias {
        key: "local.wav".into(), object_hash: Some(hash), kind: "inlay".into(), size: 5,
        mime: "audio/wav".into(), name: "local".into(), ext: "wav".into(),
        inlay_type: Some("audio".into()), width: None, height: None, metadata: json!({}),
    }, store.revision().unwrap()).unwrap();
    app.manage(PersistentStoreState::with_test_store(store));
    let translation = TranslationState::default();
    let state = SpeechState::new(app.handle(), &translation);
    let budget = Budget::new(crate::native_services::limits(1 << 20), Arc::default()).unwrap();
    for prefix in ["assets/", ""] {
        let key = format!("{prefix}local.wav");
        assert_eq!(read_asset(app.handle(), &key, 5, &budget).unwrap(), b"voice");
        assert!(read_asset(app.handle(), &key, 4, &budget).is_err());
        let missing = format!("{prefix}gone.wav");
        let request = say(json!({"ttsMode":"gptsovits","gptSoVitsConfig":{"ref_audio_data":{"assetId":missing}}}), "Hello");
        let result = state.start(&translation, request).await;
        assert_eq!(json!(result), json!({"done":{"alerts":[format!("TTS Error: Error: Missing asset: {missing}")],"playback":null,"translations":[]}}));
    }
}

#[tokio::test]
async fn supplied_translation_reaches_voicevox_and_page_start_ends_the_call() {
    let translation = TranslationState::default();
    let state = SpeechState::with(&translation, NativeHttp::default(), Arc::new(crate::native_services::Unserved), CAPS);
    let mut request = say(json!({"ttsMode":"VOICEVOX","ttsSpeech":"7","voicevoxUrl":"https://synthetic.invalid"}), "before");
    if let SpeechRequest::Say { translated, .. } = &mut request { *translated = Some(WireText::Text("after".into())); }
    let (session, url) = fetch(state.start(&translation, request).await);
    assert_eq!(url, "https://synthetic.invalid/audio_query?text=after&speaker=7");
    translation.reset();
    let late = state.driver.resume(session, WireReply::Failed { error: WireText::Text("late".into()) }).await;
    assert!(matches!(late, Driven::Failed("services-session")));
}

#[tokio::test]
async fn voice_lists_return_settings_values_and_keep_failures_distinct() {
    let translation = TranslationState::default();
    let state = SpeechState::with(&translation, NativeHttp::default(), Arc::new(crate::native_services::Unserved), CAPS);
    let cases: Fixture = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/services/speech/voices.cases.json")).unwrap();
    let expected: Fixture = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/services/speech/voices.expected.json")).unwrap();
    for (list, name) in [("elevenlab", "eleven-list"), ("voicevox", "vox-list"), ("novelai", "novelai-list"), ("openai", "openai-list"), ("fishspeech", "fish")] {
        let settings = json!({"elevenLabKey":"synthetic-eleven-key","voicevoxUrl":"http://localhost:50021","fishSpeechKey":"synthetic-fish-key"});
        let request = serde_json::from_value(json!({"kind":"voices", "list":list, "settings":settings.to_string()})).unwrap();
        let (body, wanted) = if name == "fish" {
            (json!({"items":[{"_id":"fish","title":"Sample"}]}), json!([{"_id":"fish","title":"Sample","description":""}]))
        } else {
            (cases.row(name)["replies"][0]["json"].clone(), expected.row(name)["result"]["outcome"]["returned"].clone())
        };
        let mut step = state.start(&translation, request).await;
        if let SpeechResponse::Need { session, .. } = step {
            step = response(state.driver.resume(session, WireReply::Response {
                status: 200, headers: vec![], body: STANDARD.encode(body.to_string()),
            }).await);
        }
        let SpeechResponse::Done { done: WireOutcome::Returned { returned: Some(WireText::Text(result)) } } = step else { panic!("{name}: {step:?}") };
        assert_eq!(serde_json::from_str::<Json>(&result).unwrap(), wanted, "{name}");
    }
    let request = serde_json::from_value(json!({"kind":"voices","list":"elevenlab","settings":"{}"})).unwrap();
    let (session, _) = fetch(state.start(&translation, request).await);
    let reply = WireReply::Failed { error: WireText::Text("offline".into()) };
    assert_eq!(json!(response(state.driver.resume(session, reply).await)), json!({"done":{"threw":"offline"}}));
}

fn hf() -> SpeechRequest {
    say(json!({"ttsMode":"huggingface","hfTTS":{"model":"synthetic","language":"en"}}), "Hello")
}

fn busy(estimate: Json) -> WireReply {
    WireReply::Response {
        status: 503, headers: vec![("content-type".into(), "application/json".into())],
        body: STANDARD.encode(json!({"estimated_time":estimate}).to_string()),
    }
}

#[tokio::test(start_paused = true)]
async fn hugging_face_retries_on_its_timer_and_cancel_ends_the_wait() {
    let translation = TranslationState::default();
    let state = SpeechState::with(&translation, NativeHttp::default(), Arc::new(crate::native_services::Unserved), CAPS);
    let (session, url) = fetch(state.start(&translation, hf()).await);
    for (estimate, waits) in [(json!("nan"), false), (json!(-3), false), (json!(3_000_000), false), (json!(3), true)] {
        let start = tokio::time::Instant::now();
        let next = response(state.driver.resume(session, busy(estimate)).await);
        assert_eq!(fetch(next), (session, url.clone()));
        assert_eq!(start.elapsed() >= Duration::from_secs(3), waits);
    }
    let pending = state.driver.resume(session, busy(json!(600)));
    tokio::pin!(pending);
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_secs(1)) => state.driver.cancel(session),
        outcome = &mut pending => panic!("timer did not wait: {outcome:?}"),
    }
    assert!(matches!(pending.await, Driven::Failed("services-cancelled")));
}

#[tokio::test]
async fn a_page_start_cancels_a_pending_native_request() {
    let translation = TranslationState::default();
    let server = Server::start(|_| Answer::Hold);
    let port = server.port;
    let http = NativeHttp::resolving(move |url| loopback(port, url));
    let state = SpeechState::with(&translation, http, Arc::new(crate::native_services::Unserved), CAPS);
    let pending = state.start(&translation, say(json!({"ttsMode":"openai","openAIKey":"synthetic"}), "Hello"));
    tokio::pin!(pending);
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            _ = async { while server.received().is_empty() { tokio::task::yield_now().await; } } => translation.reset(),
            outcome = &mut pending => panic!("did not wait for native response: {outcome:?}"),
        }
        assert!(matches!(pending.await, SpeechResponse::Failed { failed: "services-cancelled" }));
    }).await.unwrap();
}

#[tokio::test]
async fn raw_audio_is_kept_up_to_the_response_limit() {
    let translation = TranslationState::default();
    let caps = Caps { response_bytes: 4 << 20, ..CAPS };
    let state = SpeechState::with(&translation, NativeHttp::default(), Arc::new(crate::native_services::Unserved), caps);
    let bytes = vec![0x85; caps.response_bytes as usize];
    let (session, _) = fetch(state.start(&translation, hf()).await);
    let result = audio(response(state.driver.resume_raw(&frame(session, json!([]), &bytes)).await));
    assert_eq!(state.driver.take(result.audio.session).unwrap(), bytes);
    let (session, _) = fetch(state.start(&translation, hf()).await);
    let too_many = vec![0; bytes.len() + 1];
    let result = response(state.driver.resume_raw(&frame(session, json!([]), &too_many)).await);
    let expected = format!("TTS Error: {}", crate::native_services::too_large(caps.response_bytes));
    assert_eq!(json!(result), json!({"done":{"alerts":[expected],"playback":null,"translations":[]}}));
}
