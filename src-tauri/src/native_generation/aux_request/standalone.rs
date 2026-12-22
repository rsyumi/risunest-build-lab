//! Requests the page makes outside a send.

use super::*;

// A WebView request owns its cancellation independently of any Send running on the same conversation.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Request {
    pub(in crate::native_generation) request_id: String,
    mode: String,
    messages: Vec<Value>,
    pub(super) options: Overrides,
    pub(super) expected_revision: i64,
    pub(super) character_id: Option<String>,
    pub(super) conversation_id: Option<String>,
    effective_preset_id: Option<String>,
    pub(super) host: HostCapture,
    #[serde(skip)]
    pub(in crate::native_generation) progress: Option<Progress>,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Response {
    Unsupported { unsupported: String },
    Success {
        #[serde(rename = "type")]
        kind: &'static str,
        result: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    Multiline {
        #[serde(rename = "type")]
        kind: &'static str,
        result: Vec<(MessageRole, String)>,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    Failure {
        #[serde(rename = "type")]
        kind: &'static str,
        result: Value,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        thrown: bool,
        #[serde(rename = "failByServerError", skip_serializing_if = "Option::is_none")]
        server_error: Option<bool>,
        #[serde(rename = "noRetry", skip_serializing_if = "std::ops::Not::not")]
        no_retry: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
}

impl From<PreparationError> for Response {
    fn from(error: PreparationError) -> Self { Self::refused(error) }
}

impl Response {
    pub(in crate::native_generation) fn aborted() -> Self { Self::fail("Aborted".into(), false) }

    fn fail(result: String, thrown: bool) -> Self {
        Self::Failure { kind: "fail", result: Value::String(result), thrown, server_error: None, no_retry: false, model: None }
    }

    pub(super) fn refused(error: PreparationError) -> Self {
        let unsupported = match error {
            PreparationError::Unsupported(field) => field,
            PreparationError::Invalid(field) if field.starts_with("limit:") => field,
            _ => "requestBuild".into(),
        };
        Self::Unsupported { unsupported }
    }
}

#[derive(Default)]
struct Registry {
    running: HashMap<String, (Cancellation, Option<Arc<HostPort>>)>,
    early: VecDeque<String>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);

pub(in crate::native_generation) struct Registration {
    id: String,
    pub(in crate::native_generation) cancel: Cancellation,
    pub(in crate::native_generation) plugin_port: Option<Arc<HostPort>>,
}

impl Registration {
    pub(in crate::native_generation) fn start(id: &str, needs_host: bool) -> StoreResult<Self> {
        let mut requests = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if id.is_empty() || id.len() > 128 || requests.running.contains_key(id) {
            return Err(StoreError::Validation { message: "native-generation:aux-request-id".into() });
        }
        let cancel = Cancellation::new();
        if let Some(index) = requests.early.iter().position(|key| key == id) {
            requests.early.remove(index);
            cancel.cancel();
        }
        let plugin_port = needs_host.then(|| Arc::new(HostPort::default().with_mcp()));
        requests.running.insert(id.into(), (cancel.clone(), plugin_port.clone()));
        Ok(Self { id: id.into(), cancel, plugin_port })
    }

    pub(in crate::native_generation) fn port(id: &str) -> Option<Arc<HostPort>> {
        let requests = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        requests.running.get(id).and_then(|(_, port)| port.clone())
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner).running.remove(&self.id);
        if let Some(port) = &self.plugin_port { port.close(); }
    }
}

pub(in crate::native_generation) fn cancel(id: String) {
    let mut requests = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((cancel, _)) = requests.running.get(&id) {
        cancel.cancel();
    } else if !id.is_empty() && id.len() <= 128 {
        // IPC can deliver the cancel first. Bound the IDs left behind by cancels that arrived after completion.
        if requests.early.len() == 128 { requests.early.pop_front(); }
        requests.early.push_back(id);
    }
}

// runLLMModel calls requestChatDataMain directly. It selects exactly one provider and returns its own result shape.
fn direct_plan(mode: &'static str, options: &Overrides, snapshot: &PreparationSnapshot, db: &Value, user_agent: &str)
    -> Result<AuxPlan, Response> {
    if options.has_schema || options.schema.is_some() { return Err(unsupported("jsonSchema").into()); }
    let host = snapshot.host.as_ref();
    prepare::plugin_participation(db, host, false, false)?;
    let id = match options.static_model.as_deref().filter(|id| !id.is_empty()) {
        Some(id) => id,
        None => {
            let id = model_id(mode, snapshot, db).as_str().ok_or_else(|| model_refusal(mode))?;
            // The current page may have selected a different provider since the last save.
            if options.expected_model.as_deref() != Some(id) { return Err(model_refusal(mode).into()); }
            id
        }
    };
    if options.block_plugins && id.starts_with("pluginmodel:::") {
        return Err(Response::fail(BLOCKED_PLUGIN_MESSAGE.into(), false));
    }
    // The page captures the provider of the model it selected. It still checks the plugin's permission when it is called.
    let providers = host.and_then(|host| host.provider_for(id, &snapshot.preset, &snapshot.root)).map(std::slice::from_ref).unwrap_or_default();
    let mut defer = SchemaDeferral::new(snapshot);
    let mut target = resolve_attempt(mode, id, options, snapshot, db, providers, user_agent, Some(&mut defer))?;
    target.deferred_schema = defer.used;
    if let Some(config) = target.attempt.openai() {
        // A pending settings save must not change how many choices the caller pays for.
        let gpt_chat = id.starts_with("gpt") && catalog::is_direct_openai_chat(id);
        let expected = options.expected_gen_time.filter(|&n| n > 1.0 && !options.no_multi_gen && gpt_chat);
        if config.multi_gen_count() != expected || (expected.is_some() && config.is_streaming())
            || !config.matches_n_overrides(&options.expected_n_overrides) {
            return Err(unsupported("multiGen").into());
        }
    }
    let http_error_prefix = host.and_then(HostCapture::http_error_prefix).unwrap_or(DEFAULT_HTTP_ERROR_PREFIX).into();
    let body_intercepters = host.is_some_and(HostCapture::has_body_intercepters) && target.attempt.intercepts_body();
    Ok(AuxPlan { guard: None, progress: None, risu_access: false, mode, direct: true, http_error_prefix, targets: vec![target],
        blank_fallback: false, banned: BannedScripts::default(), before_request: false, after_request: false, body_intercepters })
}

pub(in crate::native_generation) struct Prepared {
    pub(super) plan: AuxPlan,
    pub(super) request: SubRequest,
    pub(super) budget: Budget,
    user_name: Text,
    character_name: Option<Text>,
    schema: Option<prepare::RequestSchema>,
    edits: Option<Box<PreparationSnapshot>>,
}

// The media type of an inline attachment. No asset lookup or remote fetch is needed for one.
fn inline_media(item: &Value) -> Option<&str> {
    let (mime, data) = item["base64"].as_str()?.strip_prefix("data:")?.split_once(";base64,")?;
    let content = data.trim_end_matches('=');
    (mime.bytes().all(|b| b.is_ascii_graphic() && !matches!(b, b',' | b';'))
        && !data.is_empty() && data.len().is_multiple_of(4) && data.len() - content.len() <= 2
        && content.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))).then_some(mime)
}

impl Request {
    pub(super) fn screen_media(&self, budget: &Budget) -> Result<(), PreparationError> {
        // Each item can fit where all of them do not, and such a body fails only after the page gave the request away.
        let media: usize = self.messages.iter().flat_map(|raw| array(&raw["multimodals"])).filter_map(|item| item["base64"].as_str())
            .map(str::len).sum();
        let limit = budget.limits().max_json_bytes;
        if media > limit - limit / 16 { return Err(budget_error(Error::Limit("json-bytes"))); }
        let Some(schema) = self.options.schema.as_deref() else {
            let served = |item: &Value| matches!(item["type"].as_str(), Some("image" | "audio" | "video")) && inline_media(item).is_some();
            if !self.messages.iter().all(|raw| array(&raw["multimodals"]).iter().all(served)) { return Err(unsupported("requestBuild")); }
            return Ok(());
        };
        if !matches!(risunest_ir::parse_json(schema, budget), Ok(Ir::Object(_))) { return Err(unsupported("jsonSchema")); }
        // Playground translation supplies a canvas data URL.
        let [message] = self.messages.as_slice() else { return Err(unsupported("requestBuild")) };
        let [image] = array(&message["multimodals"]) else { return Err(unsupported("requestBuild")) };
        if message["role"] != "user" || image["type"] != "image" || image.as_object().is_none_or(|item| item.len() != 2)
            || inline_media(image) != Some("image/png") {
            return Err(unsupported("requestBuild"));
        }
        Ok(())
    }

    pub(in crate::native_generation) fn needs_host(&self) -> bool {
        if self.options.direct { self.host.has_body_intercepters() || self.host.has_request_provider() }
        else { self.options.risu_access || self.host.needs_aux_exchange() }
    }

    fn read(&self, store: &PersistentStore, lease: &str) -> StoreResult<Option<PreparationSnapshot>> {
        let root = store.generation_root_at_lease(self.host.plugins.is_none(), lease)?;
        let selected = match &self.effective_preset_id {
            Some(id) => Some(id.clone()),
            None => store.generation_selected_preset_at_lease(&root, lease)?,
        };
        let Some(id) = selected.as_ref() else { return Ok(None) };
        let Some(preset) = store.read_preset(id, Some(lease))? else { return Ok(None) };
        let mut character = serde_json::json!({});
        let mut conversation = serde_json::json!({});
        if let Some(id) = self.character_id.as_ref() {
            let Some(card) = store.read_character(id, Some(lease))? else { return Ok(None) };
            character = card.value;
            if let Some(chat) = self.conversation_id.as_ref() {
                let Some(metadata) = store.read_conversation_metadata(id, chat, Some(lease))? else { return Ok(None) };
                conversation = metadata.value.conversation;
            }
        }
        let history = StoredHistory { revision: self.expected_revision, character, conversation, messages: Vec::new(), window: None };
        Ok(Some(PreparationSnapshot { root, preset: preset.value, history, host: Some(self.host.clone()), selected_preset_id: selected,
            hypa_v3_window: None, mode: Default::default(), streaming: None, defer_streaming_display: None, record_units: None }))
    }

    pub(in crate::native_generation) fn capture(mut self, store: &mut PersistentStore, user_agent: &str) -> StoreResult<Result<Prepared, Response>> {
        let lease = match store.acquire_revision(self.expected_revision) {
            Ok(token) => token.lease,
            Err(StoreError::RevisionConflict { .. }) => return Ok(Err(Response::refused(unsupported("requestBuild")))),
            Err(error) => return Err(error),
        };
        let snapshot = self.read(store, &lease);
        store.release_revision(&lease)?;
        let Some(mut snapshot) = snapshot? else { return Ok(Err(Response::refused(unsupported("requestBuild")))) };
        let (mut prepared, edits) = match self.prepare(&snapshot, user_agent) {
            Ok(prepared) => prepared,
            Err(refusal) => return Ok(Err(refusal)),
        };
        let schema = prepared.plan.targets.iter().any(|target| target.deferred_schema);
        // Only a selected request rule or a provider that reads CBS needs the conversation at this revision.
        if edits || schema {
            if let Err(refusal) = self.load_history(store, &mut snapshot)? { return Ok(Err(refusal)); }
        }
        if edits {
            if let Err(error) = super::request_triggers::admit_selected(&snapshot, &prepared.budget) {
                let reason = match error {
                    StageError::Unsupported(name) => unsupported(&name),
                    error @ StageError::Limit(_) => budget_error(error),
                    _ => unsupported("triggers"),
                };
                return Ok(Err(reason.into()));
            }
        }
        if schema {
            prepared.schema = match aux_context::schema(&snapshot, &prepared.budget) {
                Ok(schema) => Some(schema),
                Err(error) => return Ok(Err(error.into())),
            };
        }
        if edits { prepared.edits = Some(Box::new(snapshot)); }
        Ok(Ok(prepared))
    }

    fn prepare(&mut self, snapshot: &PreparationSnapshot, user_agent: &str) -> Result<(Prepared, bool), Response> {
        let mode = ["model", "submodel", "memory", "emotion", "translate", "otherAx"].into_iter()
            .find(|mode| *mode == self.mode).ok_or_else(|| unsupported("model"))?;
        let budget = Budget::new(OwnerLimits::production().compat, Arc::new(AtomicBool::new(false))).map_err(budget_error)?;
        let db = effective_settings(snapshot)?;
        self.screen_media(&budget)?;
        let has_current_char = self.options.has_current_char;
        let (mut plan, edits) = if self.options.direct {
            (direct_plan(mode, &self.options, snapshot, &db, user_agent)?, false)
        } else {
            let edits = screen_selected(snapshot, &db, &budget, true)?;
            // The WebView cancels on changes to its live ban list. Never start with a different stored list.
            if array(&db["banCharacterset"]).iter().map(Value::as_str).ne(self.options.ban_characterset.iter().map(|s| Some(s.as_str()))) {
                return Err(unsupported("banCharacterset").into());
            }
            if self.options.streaming(&db) && !self.options.accept_stream { return Err(unsupported("useStreaming").into()); }
            (resolve_targets(mode, &self.options, snapshot, &db, snapshot.host.as_ref(), user_agent, Caller::Standalone)?, edits)
        };
        plan.progress = self.progress.take();
        let mut messages = Vec::new();
        for raw in std::mem::take(&mut self.messages) {
            let value = prepare::ir_value(&raw, 0, &budget).map_err(budget_error)?;
            messages.push(PromptMessage::from_value(value, &budget).map_err(|_| unsupported("requestBuild"))?);
        }
        let request = SubRequest { mode: Text::from_str(mode, &budget).map_err(budget_error)?, messages, options: Ir::Undefined,
            collect_plugin_stream: self.options.accept_stream };
        let names = prepare::names(snapshot, &db, &budget)?;
        let user_name = Text::from_str(&names.user_name, &budget).map_err(budget_error)?;
        let character_name = has_current_char.then(|| Text::from_str(&names.character_name, &budget)).transpose().map_err(budget_error)?;
        Ok((Prepared { plan, request, budget, user_name, character_name, schema: None, edits: None }, edits))
    }
}

impl Prepared {
    pub(in crate::native_generation) async fn execute(mut self, cancel: &Cancellation, plugin_port: Option<Arc<HostPort>>) -> Response {
        let context = AuxContext { limits: OwnerLimits::production().transport, budget: &self.budget, user_name: &self.user_name,
            character_name: self.character_name.as_ref(), hypa_v3: false, plugin_port };
        let answer = run_targets(&mut self.plan, &self.request, context, cancel, None, self.schema.as_mut(), self.edits).await;
        if cancel.is_cancelled() { return Response::aborted(); }
        // No post-dispatch error can re-enter the WebView's request loop.
        match answer {
            Ok(Answer { reply: HostReply::Llm(Ok(output)), model, .. }) => match (output.shape, output.texts.as_slice()) {
                (OutputShape::Text, [text]) => Response::Success { kind: "success", result: saved_text(text), model },
                // The progress view may have shown part of this text. The reply always carries all of it.
                (OutputShape::Streamed, [text]) if self.request.collect_plugin_stream =>
                    Response::Success { kind: "streaming", result: saved_text(text), model },
                (OutputShape::Multiline(roles), texts) if self.plan.direct && roles.len() == texts.len() =>
                    Response::Multiline { kind: "multiline", result: roles.into_iter().zip(texts.iter().map(saved_text)).collect(), model },
                _ => Response::fail("Unexpected response type".into(), false),
            },
            Ok(Answer { reply: HostReply::Llm(Err(ProviderFailure { sdk_message: Some(message), .. })), model, flags }) => {
                // Restore NovelList's JSON only from the scrubbed diagnostic. A truncated body stays text.
                let message = saved_text(&message);
                let result = if flags.json_result { serde_json::from_str(&message).ok() } else { None };
                Response::Failure { kind: "fail", result: result.unwrap_or(Value::String(message)), thrown: false,
                    server_error: flags.server_error, no_retry: flags.no_retry, model }
            }
            Ok(Answer { reply: HostReply::Failed { message }, .. }) => Response::fail(saved_text(&message), true),
            _ => Response::fail("Invalid auxiliary model response".into(), false),
        }
    }
}
