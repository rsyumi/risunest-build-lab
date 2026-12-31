//! The Tauri commands of a send.

use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChainPreset { id: Option<String>, name: Option<String> }

#[derive(Serialize)]
pub(crate) struct ChainSelection { id: Option<String>, missing: Option<String> }

// ---- Tauri commands ----

#[tauri::command]
pub(crate) async fn native_generation_preset_chain(chain: String, presets: Vec<ChainPreset>) -> Result<ChainSelection, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_preset_chain");
    use risunest_records::preset::{choose_chain, ChainChoice};
    let catalog = presets.iter().filter_map(|preset| Some((preset.name.as_deref()?, preset.id.as_deref())));
    let choice = choose_chain(&chain, catalog, &mut risunest_ir::rng::OsEntropy)
        .map_err(|_| invalid("preset-chain-draw"));
    logged("native_generation_preset_chain", choice.map(|choice| match choice {
        ChainChoice::Unset => ChainSelection { id: None, missing: None },
        ChainChoice::Matched(id) => ChainSelection { id: Some(id.to_owned()), missing: None },
        ChainChoice::Missing(name) => ChainSelection { id: None, missing: Some(name.to_owned()) },
    }))
}

#[tauri::command]
pub(crate) async fn native_generation_host_init(user_agent: String) -> Result<(), StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_host_init");
    logged("native_generation_host_init", host_init(&user_agent))
}

#[tauri::command]
pub(crate) async fn native_generation_reserve_ollama(app: AppHandle, request: ReserveRequest) -> Result<Reservation, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_reserve_ollama");
    crate::native_tokenizer::initialize_generation_models(&app);
    logged("native_generation_reserve_ollama", Box::pin(reserve(app, request)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_execute(app: AppHandle, ticket: Ticket, webview: tauri::Webview,
    hypa_progress: Option<tauri::ipc::JavaScriptChannelId>) -> Result<RouteStatus, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_execute");
    crate::native_tokenizer::initialize_generation_models(&app);
    let progress = hypa_progress.map(|id| {
        let channel: tauri::ipc::Channel<Option<owner::HypaProgress>> = id.channel_on(webview);
        Arc::new(move |queued| { let _ = channel.send(queued); }) as owner::HypaProgressSink
    });
    logged("native_generation_execute", Box::pin(execute_with_progress(app, ticket, progress)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_emotion(webview: tauri::Webview, ticket: Ticket, recent_emotions: Option<Vec<String>>)
    -> Result<super::emotion::Outcome, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_emotion");
    if webview.label() != "main" { return Err(invalid("emotion-access-denied")); }
    logged("native_generation_emotion", Box::pin(emotion(webview.app_handle().clone(), ticket, recent_emotions)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_cancel(app: AppHandle, ticket: Ticket, reason: CancelReason, before_reply: Option<bool>,
    before_dispatch: Option<bool>, on_screen: Option<bool>) -> Result<RouteStatus, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_cancel");
    let cancelled = if before_dispatch.unwrap_or(false) {
        Box::pin(cancel_unsent(app, ticket, reason)).await
    } else {
        Box::pin(cancel_with_policy(app, ticket, reason, before_reply.unwrap_or(false), on_screen)).await
    };
    logged("native_generation_cancel", cancelled)
}

#[tauri::command]
pub(crate) async fn native_generation_status(app: AppHandle, ticket: Ticket, wait_ms: Option<u64>, after: Option<StatusObservation>) -> Result<RouteStatus, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_status");
    logged("native_generation_status", Box::pin(status_after(app, ticket, wait_ms, after)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_stream(webview: tauri::Webview, ticket: Ticket, have: Option<DecimalU64>, wait_ms: Option<u64>,
    seen_emotions: Option<u64>) -> Result<StreamUpdate, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_stream");
    if webview.label() != "main" { return Err(invalid("stream-access-denied")); }
    logged("native_generation_stream", Box::pin(stream(webview.app_handle().clone(), ticket, have, wait_ms, seen_emotions)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_host_exchange(webview: tauri::Webview, ticket: Ticket, consumer: String, serve: bool,
    holding: Option<DecimalU64>, answer: Option<HostAnswerPart>, wait_ms: Option<u64>, preparation: Option<bool>,
    release_preparation: Option<bool>, ban_characterset: Option<Vec<String>>, release_ban_updates: Option<bool>,
    emotion: Option<bool>, release_plugins: Option<bool>) -> Result<HostExchange, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_host_exchange");
    let app = webview.app_handle().clone();
    let preparation = preparation.unwrap_or(false);
    let release = release_preparation.unwrap_or(false);
    if preparation && webview.label() != "main" { return Err(invalid("preparation-host-access-denied")); }
    let exchange = if release_plugins.unwrap_or(false) {
        if webview.label() != "main" || preparation || release || emotion == Some(true) || serve || holding.is_some() || answer.is_some() {
            return Err(invalid("plugin-host-release"));
        }
        Box::pin(release_host(app, ticket)).await
    } else if emotion.unwrap_or(false) {
        if webview.label() != "main" || release || preparation || ban_characterset.is_some() || release_ban_updates == Some(true) {
            return Err(invalid("emotion-host-access-denied"));
        }
        Box::pin(emotion_host_exchange(app, ticket, consumer, serve, holding, answer, wait_ms)).await
    } else if ban_characterset.is_some() || release_ban_updates == Some(true) {
        if !preparation || release || serve || holding.is_some() || answer.is_some() || wait_ms.unwrap_or(0) != 0
            || (ban_characterset.is_some() && release_ban_updates == Some(true)) { return Err(invalid("preparation-ban-update")); }
        if let Some(bans) = ban_characterset {
            Box::pin(update_preparation_bans(app, ticket, consumer, bans)).await
        } else {
            Box::pin(self::release_ban_updates(app, ticket, consumer)).await
        }
    } else if release {
        if !preparation || serve || holding.is_some() || answer.is_some() { return Err(invalid("preparation-host-release")); }
        Box::pin(release_preparation_host(app, ticket, consumer)).await
    } else if preparation {
        Box::pin(preparation_host_exchange(app, ticket, consumer, serve, holding, answer, wait_ms)).await
    } else {
        Box::pin(host_exchange(app, ticket, consumer, serve, holding, answer, wait_ms)).await
    };
    logged("native_generation_host_exchange", exchange)
}

#[tauri::command]
pub(crate) async fn native_generation_request_patch(webview: tauri::Webview, ticket: Ticket, consumer: String,
    holding: DecimalU64, patch: GenerationRequestPatch) -> Result<i64, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_request_patch");
    if webview.label() != "main" { return Err(invalid("request-patch-access-denied")); }
    logged("native_generation_request_patch", Box::pin(request_patch(webview.app_handle().clone(), ticket, consumer, holding, patch)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_active(app: AppHandle) -> Result<Vec<RouteStatus>, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_active");
    logged("native_generation_active", Box::pin(active(app)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_finish_reroll(webview: tauri::Webview, request: FinishRerollRequest) -> Result<FinishRerollResult, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_finish_reroll");
    if webview.label() != "main" { return Err(invalid("reroll-access-denied")); }
    logged("native_generation_finish_reroll", Box::pin(finish_reroll(webview.app_handle().clone(), request)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_capture_witness(app: AppHandle, ticket: Ticket, original: Lease, indices: Vec<usize>) -> Result<Witness, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_capture_witness");
    logged("native_generation_capture_witness", Box::pin(capture_witness(app, ticket, original, indices)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_proof(app: AppHandle, ticket: Ticket, normalization: Option<NormalizationInput>) -> Result<Proof, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_proof");
    logged("native_generation_proof", Box::pin(proof(app, ticket, normalization)).await)
}
