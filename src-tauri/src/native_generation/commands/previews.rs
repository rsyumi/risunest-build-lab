//! Request previews.

use super::*;

// ---- Previews ----

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PreviewRequest {
    character_id: String,
    conversation_id: String,
    expected_revision: i64,
    library_identity: String,
    binding_authority: DecimalU64,
    effective_preset_id: String,
    #[serde(default)]
    intent: Option<SendIntentDto>,
    #[serde(default)]
    host: Option<HostCapture>,
    #[serde(default)]
    operation: Option<String>,
    kind: super::preview::PreviewKind,
}

/// What the scripts of a preview report: the errors TypeScript shows, and whether one reached the time limit.
#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScriptNotices {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    errors: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    timed_out: bool,
}

impl ScriptNotices {
    fn is_empty(&self) -> bool { self.errors.is_empty() && !self.timed_out }

    fn raise(&mut self, notice: RequestListenerNotice) {
        let text = match notice {
            RequestListenerNotice::Timeout => { self.timed_out = true; return; }
            RequestListenerNotice::Error { message, .. } => handler_error("editRequest", &message),
            RequestListenerNotice::Trigger { name, message, .. } => handler_error(&name, &message),
        };
        if self.errors.len() < MAX_SCRIPT_ALERTS && !self.errors.contains(&text) { self.errors.push(text); }
    }
}

/// A body preview holds the provider key as the TS preview does, so the reply has no `Debug` and is never logged.
#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Preview {
    Prompt {
        prompt: Box<serde_json::value::RawValue>,
        #[serde(rename = "processEmotions", skip_serializing_if = "Vec::is_empty")]
        process_emotions: Vec<String>,
        #[serde(skip_serializing_if = "ScriptNotices::is_empty")]
        scripts: ScriptNotices,
    },
    Body {
        body: String,
        #[serde(rename = "processEmotions", skip_serializing_if = "Vec::is_empty")]
        process_emotions: Vec<String>,
        #[serde(skip_serializing_if = "ScriptNotices::is_empty")]
        scripts: ScriptNotices,
    },
    BodyHandled {
        #[serde(rename = "bodyHandled")]
        body_handled: bool,
        #[serde(skip_serializing_if = "ScriptNotices::is_empty")]
        scripts: ScriptNotices,
    },
    Stopped {
        stopped: bool,
        #[serde(rename = "processEmotions", skip_serializing_if = "Vec::is_empty")]
        process_emotions: Vec<String>,
        #[serde(skip_serializing_if = "ScriptNotices::is_empty")]
        scripts: ScriptNotices,
    },
    Failure {
        failure: RouteFailure,
        #[serde(rename = "processEmotions", skip_serializing_if = "Vec::is_empty")]
        process_emotions: Vec<String>,
        #[serde(skip_serializing_if = "ScriptNotices::is_empty")]
        scripts: ScriptNotices,
    },
    Unsupported { unsupported: String },
}

// The failure an owned run reports for the same request diagnostic.
fn preview_failure(diagnostic: owner::Diagnostic) -> RouteFailure {
    let live = LiveDiagnostic { failure: diagnostic.failure, sdk_message: diagnostic.message.map(|units| String::from_utf16_lossy(&units)),
        prefix: diagnostic.prefix, error_info: None };
    let status = Status { ticket: Ticket { epoch: String::new(), sequence: 0u64.into() }, phase: Phase::Failed, message_id: String::new(),
        continued_message_id: None, streaming: false, follow_up: None, checkpoint: 0u64.into(), committed_revision: None, pending_commit: false,
        preparation_ready: false, preparation_error: None, stopped: false, defer_streaming_display: false, message_time: 0 };
    route_failure(&status, Some(&live.failure), Some(&live)).unwrap_or_else(|| simple("failed"))
}

/// Prepares the send a reservation of the same inputs would make and returns its prompt or request body. It takes no
/// ticket and commits no send effects. A static refusal answers `unsupported`, so the WebView previews instead.
pub(crate) async fn preview<R: Runtime>(app: AppHandle<R>, request: PreviewRequest) -> StoreResult<Preview> {
    preview_limited(app, request, crate::native_generation::host_port::MAX_PAGE_BYTES).await
}

pub(in crate::native_generation) async fn preview_limited<R: Runtime>(app: AppHandle<R>, request: PreviewRequest, max_bytes: usize) -> StoreResult<Preview> {
    use super::preview::Outcome;
    let refused = |error: GenerationError| reservation_error(error).map(|reservation| match reservation {
        Reservation::Unsupported { unsupported } => Preview::Unsupported { unsupported },
        Reservation::Ticket { .. } => unreachable!("a refusal reserves nothing"),
    });
    let mode = match send_mode::from_intent(request.intent.as_ref()) {
        Ok(_) if request.intent.as_ref().is_some_and(|intent| intent.parent_ticket.is_some()) =>
            return refused(PreparationError::Invalid("intent".into()).into()),
        Ok(mode) => mode,
        Err(error) => return refused(error.into()),
    };
    let host = owner_host().get().cloned().ok_or_else(|| invalid("host-uninitialized"))?;
    let PreviewRequest { character_id, conversation_id, expected_revision, library_identity, binding_authority, effective_preset_id, host: capture, kind, .. } = request;
    let session = request.operation.as_deref().map(begin_preview).transpose()?;
    let maintenance = Arc::new(AtomicBool::new(false));
    app.state::<PersistentStoreState>().cancel_on_renderer_maintenance(&maintenance)?;
    let port = session.as_ref().map(|guard| guard.port());
    let ensure_live = {
        let maintenance = maintenance.clone();
        let port = port.clone();
        move || {
            if maintenance.load(Ordering::Acquire) || port.as_ref().is_some_and(|port| port.is_closed()) {
                return Err(invalid("preview-cancelled"));
            }
            Ok(())
        }
    };
    // The preview port serves the page's part of preparation and lists the tools of page clients.
    let capture = capture.map(|mut capture| {
        capture.page_calls &= session.is_some();
        capture.local_mini_lm &= session.is_some();
        capture.local_distil_bart &= session.is_some();
        capture.emotion_mini_lm = false;
        capture.image_view = false;
        capture.finish_local_embedding_on_stop = false;
        capture
    });
    let intent = OllamaIntent { effective_preset_id, mode, host: capture, history_window: None,
        target: Target { character_id, conversation_id, expected_revision, library_identity, binding_authority } };
    let body = kind == super::preview::PreviewKind::Body;
    let check = ensure_live.clone();
    let (snapshot, target) = blocking(&app, move |store| Ok((store.generation_preview_snapshot_guarded(&intent, body, check), intent.target))).await?;
    ensure_live()?;
    let snapshot = match snapshot {
        Ok(snapshot) => snapshot,
        Err(error) => return refused(error),
    };
    let too_large = || Preview::Unsupported { unsupported: "preview-limit".into() };
    let emotions = Arc::new(Mutex::new(Vec::new()));
    let host = host.with_inlays(app.clone()).with_lua_request(app.clone()).with_process_emotions({
        let emotions = emotions.clone();
        Arc::new(move |names| { *emotions.lock().unwrap_or_else(PoisonError::into_inner) = names; })
    });
    let scripts = Arc::new(Mutex::new(ScriptNotices::default()));
    let raised: RequestListenerNoticeSink = {
        let scripts = scripts.clone();
        Arc::new(move |notice| scripts.lock().unwrap_or_else(PoisonError::into_inner).raise(notice))
    };
    let host = host.with_listener_notices(raised.clone(), raised.clone(), raised);
    // Preview hooks can save directly through the renderer without a generation ticket.
    let read_variables = |revision: i64| {
        let target = target.clone();
        blocking_renderer(&app, move |store| {
            if store.library_identity()? != target.library_identity || store.lww_binding_authority()? != target.binding_authority {
                return Err(invalid("stale-target"));
            }
            if store.revision()? == revision { return Ok(None); }
            let mut metadata = store.read_conversation_metadata(&target.character_id, &target.conversation_id, None)?
                .ok_or_else(|| invalid("missing-conversation"))?;
            Ok(Some((metadata.revision, metadata.value.conversation["scriptstate"].take())))
        })
    };
    let mcp = app.try_state::<crate::native_mcp::McpOwner>().map(|owner| owner.inner().clone()).unwrap_or_default();
    let prepared = super::preview::prepare(snapshot, kind, &host, port.clone(), mcp, NativeCache::for_app(app.clone()),
        max_bytes, &emotions, read_variables);
    tokio::pin!(prepared);
    let outcome = loop {
        tokio::select! {
            result = &mut prepared => break result,
            _ = tokio::time::sleep(MAINTENANCE_POLL) => {
                if maintenance.load(Ordering::Acquire) {
                    if let Some(session) = &session {
                        session.port().close();
                        prepared.await;
                    }
                    return Err(invalid("preview-cancelled"));
                }
            }
        }
    };
    ensure_live()?;
    let process_emotions = std::mem::take(&mut *emotions.lock().unwrap_or_else(PoisonError::into_inner));
    let scripts = std::mem::take(&mut *scripts.lock().unwrap_or_else(PoisonError::into_inner));
    Ok(match outcome {
        Outcome::Prompt(prompt) if prompt.len() > max_bytes => too_large(),
        Outcome::Body(body) if body.len() > max_bytes => too_large(),
        Outcome::Prompt(prompt) => {
            Preview::Prompt { prompt: serde_json::value::RawValue::from_string(prompt).map_err(|_| invalid("preview-prompt"))?, process_emotions, scripts }
        }
        Outcome::Body(body) => Preview::Body { body, process_emotions, scripts },
        Outcome::BodyHandled => Preview::BodyHandled { body_handled: true, scripts },
        Outcome::Limit => too_large(),
        Outcome::Stopped => Preview::Stopped { stopped: true, process_emotions, scripts },
        Outcome::Preparation(error) => Preview::Failure { process_emotions, scripts, failure: preparation_failure(&error, preparation_live_diagnostic(Some(error.clone())).as_ref()) },
        Outcome::Request(diagnostic) => Preview::Failure { process_emotions, scripts, failure: preview_failure(diagnostic) },
    })
}

pub(in crate::native_generation) fn previews() -> &'static Mutex<input_host::Operations> {
    static PREVIEWS: OnceLock<Mutex<input_host::Operations>> = OnceLock::new();
    PREVIEWS.get_or_init(Default::default)
}

pub(crate) fn reset_previews() {
    previews().lock().unwrap_or_else(PoisonError::into_inner).reset();
}

fn preview_id(operation: &str) -> StoreResult<&str> {
    if operation.len() != 36 || uuid::Uuid::parse_str(operation).is_err() { return Err(invalid("preview-id")); }
    Ok(operation)
}

fn begin_preview(operation: &str) -> StoreResult<input_host::Finish> {
    input_host::begin(previews(), preview_id(operation)?)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn native_generation_preview_host_exchange(webview: tauri::Webview, operation: String, consumer: String, serve: bool,
    holding: Option<DecimalU64>, answer: Option<HostAnswerPart>, wait_ms: Option<u64>, close: Option<bool>) -> StoreResult<HostExchange> { let _command = risunest_ir::wait_span!("cmd:native_generation_preview_host_exchange");
    if webview.label() != "main" { return Err(invalid("preview-host-access")); }
    let end = close.unwrap_or(false).then_some(input_host::HostEnd::Close);
    Box::pin(input_host::exchange(previews(), preview_id(&operation)?, &consumer, serve, holding, answer, wait_ms, end)).await
}

#[tauri::command]
pub(crate) async fn native_generation_preview(app: AppHandle, request: PreviewRequest) -> Result<Preview, StoreError> { let _command = risunest_ir::wait_span!("cmd:native_generation_preview");
    crate::native_tokenizer::initialize_generation_models(&app);
    logged("native_generation_preview", Box::pin(preview(app, request)).await)
}
