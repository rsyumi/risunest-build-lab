//! Auxiliary requests from the page.

use super::*;

pub(in crate::native_generation) async fn auxiliary<R: Runtime>(app: AppHandle<R>, request: aux_request::Request) -> StoreResult<aux_request::Response> {
    let registration = aux_request::Registration::start(&request.request_id, request.needs_host())?;
    // The answer belongs to the page that asked. Without it, nothing else would stop a retry that has no limit.
    app.state::<PersistentStoreState>().cancel_on_renderer_maintenance(&registration.cancel.flag())?;
    if registration.cancel.is_cancelled() { return Ok(aux_request::Response::aborted()); }
    let host = owner_host().get().cloned().ok_or_else(|| invalid("host-uninitialized"))?;
    let prepared = blocking(&app, move |store| request.capture(store, host.user_agent())).await?;
    if registration.cancel.is_cancelled() { return Ok(aux_request::Response::aborted()); }
    let request = match prepared { Ok(request) => request, Err(refusal) => return Ok(refusal) };
    let request = request.follow_bans(registration.bans.clone());
    let mut executing = Box::pin(request.execute(&registration.cancel, registration.plugin_port.clone()));
    // A renderer reset sets the cancellation flag without waking a pending reply, retry wait or plugin answer.
    loop {
        tokio::select! {
            reply = &mut executing => return Ok(reply),
            _ = tokio::time::sleep(MAINTENANCE_POLL) => {
                if registration.cancel.is_cancelled() { return Ok(aux_request::Response::aborted()); }
            }
        }
    }
}

pub(in crate::native_generation) async fn auxiliary_host_exchange(request_id: String, consumer: String, serve: bool, holding: Option<DecimalU64>,
    answer: Option<HostAnswerPart>, wait_ms: Option<u64>) -> StoreResult<HostExchange> {
    let consumer = host_consumer(&consumer)?;
    let wait = Duration::from_millis(wait_ms.unwrap_or(0).min(MAX_STATUS_WAIT_MS));
    let Some(port) = aux_request::Registration::port(&request_id) else {
        // IPC can deliver the first poll before the request. Only an initial poll can precede registration.
        if !serve || holding.is_some() || answer.is_some() { return Ok(HostExchange::Closed); }
        tokio::time::sleep(wait.min(Duration::from_millis(25))).await;
        return Ok(HostExchange::Idle);
    };
    port.exchange(consumer, serve, holding, answer, wait).await.map_err(|_| invalid("host-consumer-limit"))
}

#[tauri::command]
pub(crate) async fn native_generation_aux_host_exchange(webview: tauri::Webview, request_id: String, consumer: String, serve: bool,
    holding: Option<DecimalU64>, answer: Option<HostAnswerPart>, wait_ms: Option<u64>) -> Result<HostExchange, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_aux_host_exchange");
    if webview.label() != "main" { return Err(invalid("aux-host-access-denied")); }
    logged("native_generation_aux_host_exchange", Box::pin(auxiliary_host_exchange(request_id, consumer, serve, holding, answer, wait_ms)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_aux_request(webview: tauri::Webview, request: aux_request::Request,
    progress: Option<tauri::ipc::JavaScriptChannelId>) -> Result<aux_request::Response, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_aux_request");
    Box::pin(auxiliary_with_progress(webview, request, progress)).await
}

async fn auxiliary_with_progress(webview: tauri::Webview, mut request: aux_request::Request,
    progress: Option<tauri::ipc::JavaScriptChannelId>) -> Result<aux_request::Response, StoreError> {
    if request.needs_host() && webview.label() != "main" { return Err(invalid("aux-host-access-denied")); }
    let app = webview.app_handle().clone();
    request.progress = progress.map(|id| {
        let channel: tauri::ipc::Channel<String> = id.channel_on(webview);
        Arc::new(move |text| { let _ = channel.send(text); }) as aux_request::Progress
    });
    logged("native_generation_aux_request", Box::pin(auxiliary(app, request)).await)
}

#[tauri::command]
pub(crate) async fn native_generation_aux_cancel(request_id: String) { let _command = risunest_ir::wait_span!("cmd:native_generation_aux_cancel");
    aux_request::cancel(request_id);
}

#[tauri::command]
pub(crate) async fn native_generation_aux_bans(request_id: String, ban_characterset: Vec<String>) -> Result<bool, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_aux_bans");
    aux_request::update_bans(&request_id, &ban_characterset)
}
