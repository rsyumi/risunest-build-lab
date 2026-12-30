//! Requests the page makes outside a send.

use super::*;
use crate::native_generation::root_defaults;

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
    /// The settings the page asked with are not the stored ones. Nothing was sent.
    Stale { stale: bool },
    Success {
        #[serde(rename = "type")]
        kind: &'static str,
        result: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        images: Vec<ReplyImage>,
        #[serde(rename = "finishReason", skip_serializing_if = "Option::is_none")]
        finish: Option<String>,
    },
    Multiline {
        #[serde(rename = "type")]
        kind: &'static str,
        result: Vec<(MessageRole, String)>,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(rename = "finishReasons", skip_serializing_if = "Vec::is_empty")]
        finish: Vec<Option<String>>,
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

    pub(super) const STALE: Self = Self::Stale { stale: true };

    pub(super) fn refused(error: PreparationError) -> Self {
        let unsupported = match error {
            PreparationError::Unsupported(field) | PreparationError::Invalid(field) => field,
            PreparationError::Tokenizer(_) => "tokenizer".into(),
            _ => "request".into(),
        };
        Self::Unsupported { unsupported }
    }
}

struct Running {
    cancel: Cancellation,
    port: Option<Arc<HostPort>>,
    bans: tokio::sync::watch::Sender<Option<Arc<BannedScripts>>>,
}

#[derive(Default)]
struct Registry {
    running: HashMap<String, Running>,
    early: VecDeque<String>,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);

pub(in crate::native_generation) struct Registration {
    id: String,
    pub(in crate::native_generation) cancel: Cancellation,
    pub(in crate::native_generation) plugin_port: Option<Arc<HostPort>>,
    pub(in crate::native_generation) bans: BanUpdates,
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
        let (sender, bans) = tokio::sync::watch::channel(None);
        requests.running.insert(id.into(), Running { cancel: cancel.clone(), port: plugin_port.clone(), bans: sender });
        Ok(Self { id: id.into(), cancel, plugin_port, bans })
    }

    pub(in crate::native_generation) fn port(id: &str) -> Option<Arc<HostPort>> {
        let requests = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        requests.running.get(id).and_then(|request| request.port.clone())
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
    if let Some(request) = requests.running.get(&id) {
        request.cancel.cancel();
    } else if !id.is_empty() && id.len() <= 128 {
        // IPC can deliver the cancel first. Bound the IDs left behind by cancels that arrived after completion.
        if requests.early.len() == 128 { requests.early.pop_front(); }
        requests.early.push_back(id);
    }
}

/// Replaces the excluded scripts that the next reply of a running request is held against. Returns whether it runs.
pub(in crate::native_generation) fn update_bans(id: &str, names: &[String]) -> StoreResult<bool> {
    let banned = BannedScripts::from_names(names)
        .map_err(|_| StoreError::Validation { message: "native-generation:banCharacterset".into() })?;
    let requests = REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(request) = requests.running.get(id) else { return Ok(false) };
    request.bans.send_replace(Some(Arc::new(banned)));
    Ok(true)
}

// runLLMModel calls requestChatDataMain directly. It selects exactly one provider and returns its own result shape.
fn direct_plan(mode: &'static str, options: &Overrides, snapshot: &PreparationSnapshot, db: &Value, user_agent: &str, budget: &Budget)
    -> Result<AuxPlan, Response> {
    let host = snapshot.host.as_ref();
    prepare::plugin_participation(db, host)?;
    // The page may have selected another model since the last save, which the request then goes to.
    let id = [&options.static_model, &options.expected_model].into_iter().find_map(|id| id.as_deref().filter(|id| !id.is_empty()))
        .or_else(|| model_id(mode, snapshot, db).as_str()).unwrap_or_default();
    if options.block_plugins && id.starts_with("pluginmodel:::") {
        return Err(Response::fail(BLOCKED_PLUGIN_MESSAGE.into(), false));
    }
    // The page captures the provider of the model it selected. It still checks the plugin's permission when it is called.
    let providers = host.and_then(|host| host.provider_for(id, &snapshot.preset)).map(std::slice::from_ref).unwrap_or_default();
    let mut target = resolve_attempt(mode, id, options, snapshot, db, providers, user_agent)?;
    if let Some(config) = target.attempt.openai_mut() {
        // A pending settings save must not change how many choices the caller pays for.
        config.set_choices(options.gen_time, &options.n_overrides, budget).map_err(budget_error)?;
    }
    let http_error_prefix = host.and_then(HostCapture::http_error_prefix).unwrap_or(DEFAULT_HTTP_ERROR_PREFIX).into();
    let body_intercepters = host.is_some_and(HostCapture::has_body_intercepters) && target.attempt.intercepts_body();
    Ok(AuxPlan { guard: None, progress: None, tools: AuxTools::None, mode, direct: true, http_error_prefix, targets: vec![target],
        blank_fallback: false, banned: BannedScripts::default(), before_request: false, after_request: false, body_intercepters, schema: None, rules: RequestRules::None, images: None })
}

pub(in crate::native_generation) struct Prepared {
    pub(super) plan: AuxPlan,
    pub(super) request: SubRequest,
    pub(super) budget: Budget,
    user_name: Text,
    character_name: Option<Text>,
    bans: Option<BanUpdates>,
}

// The media type of an inline attachment. No asset lookup or remote fetch is needed for one.
fn inline_media(item: &Value) -> Option<&str> {
    let (mime, data) = item["base64"].as_str()?.strip_prefix("data:")?.split_once(";base64,")?;
    let content = data.trim_end_matches('=');
    (mime.bytes().all(|b| b.is_ascii_graphic() && !matches!(b, b',' | b';'))
        && !data.is_empty() && data.len().is_multiple_of(4) && data.len() - content.len() <= 2
        && content.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))).then_some(mime)
}

fn invalid_request(field: &str) -> PreparationError { PreparationError::Invalid(field.into()) }

impl Request {
    pub(super) fn screen_media(&self, budget: &Budget) -> Result<(), PreparationError> {
        // Each item can fit where all of them do not. The page tells the user 90 MB of files, which are 120 MiB as base64.
        let media: usize = self.messages.iter().flat_map(|raw| array(&raw["multimodals"])).filter_map(|item| item["base64"].as_str())
            .map(str::len).sum();
        let limit = budget.limits().max_json_bytes;
        if media > limit - limit / 16 { return Err(budget_error(Error::Limit("json-bytes"))); }
        let Some(schema) = self.options.schema.as_deref() else { return Ok(()) };
        if !matches!(risunest_ir::parse_json(schema, budget), Ok(Ir::Object(_))) { return Err(invalid_request("jsonSchema")); }
        // Playground translation supplies a canvas data URL.
        let [message] = self.messages.as_slice() else { return Err(invalid_request("messages")) };
        let [image] = array(&message["multimodals"]) else { return Err(invalid_request("multimodals")) };
        if message["role"] != "user" || image["type"] != "image" || image.as_object().is_none_or(|item| item.len() != 2)
            || inline_media(image) != Some("image/png") {
            return Err(invalid_request("multimodals"));
        }
        Ok(())
    }

    pub(in crate::native_generation) fn needs_host(&self) -> bool {
        if self.options.direct { self.host.has_body_intercepters() || self.host.has_request_provider() }
        else { self.options.risu_access || self.options.mcp_tools || self.host.needs_aux_exchange() }
    }

    fn read(&mut self, store: &PersistentStore, lease: &str) -> StoreResult<Option<PreparationSnapshot>> {
        let records = store.generation_root_at_lease(self.host.plugins.is_none(), lease)?;
        let (root, mut assets) = (records.root, records.assets);
        let selected = match &self.effective_preset_id {
            Some(id) => Some(id.clone()),
            None => store.generation_selected_preset_at_lease(&root, lease)?,
        };
        let Some(id) = selected.as_ref() else { return Ok(None) };
        let Some(preset) = store.read_preset(id, Some(lease))? else { return Ok(None) };
        let mut character = serde_json::json!({});
        let mut conversation = serde_json::json!({});
        // A character or chat that is not saved yet, or a chat of another character, counts as none.
        let card = match &self.character_id { Some(id) => store.generation_character(id, lease, &mut assets)?, None => None };
        let metadata = match (&card, &self.character_id, &self.conversation_id) {
            (Some(_), Some(id), Some(chat)) => store.read_conversation_metadata(id, chat, Some(lease))?,
            _ => None,
        };
        if metadata.is_none() { self.conversation_id = None; }
        if let Some(card) = card { character = card; }
        if let Some(metadata) = metadata { conversation = metadata.value.conversation; }
        root_defaults::load_lorebooks(&mut character, &mut conversation);
        let history = StoredHistory { lua_history: None, revision: self.expected_revision, character, conversation, messages: Vec::new(), window: None };
        Ok(Some(PreparationSnapshot { assets, root, preset: preset.value, history, host: Some(self.host.clone()), selected_preset_id: selected,
            scratch_root: Some(crate::native_generation::prepared_history::ScratchRoot::new(store.repository_root())),
            hypa_v3_window: None, mode: Default::default(), streaming: None, defer_streaming_display: None, record_units: None }))
    }

    pub(in crate::native_generation) fn capture(mut self, store: &mut PersistentStore, user_agent: &str) -> StoreResult<Result<Prepared, Response>> {
        let lease = match store.acquire_revision(self.expected_revision) {
            Ok(token) => token.lease,
            Err(StoreError::RevisionConflict { .. }) => return Ok(Err(Response::STALE)),
            Err(error) => return Err(error),
        };
        let snapshot = self.read(store, &lease);
        store.release_revision(&lease)?;
        let Some(mut snapshot) = snapshot? else { return Ok(Err(Response::STALE)) };
        let mut prepared = match self.prepare(&snapshot, user_agent) {
            Ok(prepared) => prepared,
            Err(refusal) => return Ok(Err(refusal)),
        };
        // Only a request trigger or a provider that reads CBS needs the conversation at this revision, if one is open.
        if prepared.plan.reads_conversation() {
            if let Err(refusal) = self.load_history(store, &mut snapshot)? { return Ok(Err(refusal)); }
        }
        if let Err(error) = prepared.plan.capture_conversation(&snapshot, &Draws::Fresh, RequestView::default(), &prepared.budget) {
            return Ok(Err(error.into()));
        }
        Ok(Ok(prepared))
    }

    fn prepare(&mut self, snapshot: &PreparationSnapshot, user_agent: &str) -> Result<Prepared, Response> {
        let budget = Budget::new(OwnerLimits::production().compat, Arc::new(AtomicBool::new(false))).map_err(budget_error)?;
        let mode = request_mode(&Text::from_str(&self.mode, &budget).map_err(budget_error)?);
        let db = effective_settings(snapshot)?;
        self.screen_media(&budget)?;
        let has_current_char = self.options.has_current_char;
        let mut plan = if self.options.direct {
            direct_plan(mode, &self.options, snapshot, &db, user_agent, &budget)?
        } else {
            screen_request(snapshot, &db)?;
            // The page's own list can be newer than the stored one.
            let banned = BannedScripts::from_names(&self.options.ban_characterset).map_err(|message| Response::fail(message, true))?;
            let host = snapshot.host.as_ref();
            let tools = if self.options.risu_access { AuxTools::RisuAccess } else { module_tools(self.options.mcp_tools, snapshot, &db, host)? };
            resolve_targets(mode, &self.options, snapshot, &db, host, user_agent, false, banned, tools)?
        };
        plan.progress = self.progress.take();
        let mut messages = Vec::new();
        for raw in std::mem::take(&mut self.messages) {
            let value = prepare::ir_value(&raw, 0, &budget).map_err(budget_error)?;
            let message = PromptMessage::from_request_value(value, &budget).map_err(|_| invalid_request("messages"))?;
            // Every request but a plugin's own unescapes the text of each message first.
            if !self.options.direct && message.own_content().is_some() {
                return Err(Response::fail("Message content must be text".into(), true));
            }
            messages.push(message);
        }
        let request = SubRequest { mode: Text::from_str(mode, &budget).map_err(budget_error)?, messages, options: Ir::Undefined,
            collect_plugin_stream: self.options.accept_stream };
        let names = prepare::names(snapshot, &db, &budget)?;
        let user_name = Text::from_str(&names.user_name, &budget).map_err(budget_error)?;
        let character_name = has_current_char.then(|| Text::from_str(&names.character_name, &budget)).transpose().map_err(budget_error)?;
        Ok(Prepared { plan, request, budget, user_name, character_name, bans: None })
    }
}

impl Prepared {
    #[cfg(test)]
    pub(in crate::native_generation) fn limit(&mut self, change: impl FnOnce(&mut risunest_ir::Limits)) {
        let mut limits = *self.budget.limits();
        change(&mut limits);
        self.budget = Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
    }

    /// Holds each reply against the scripts that the page excludes by then. A plugin's own request excludes none.
    pub(in crate::native_generation) fn follow_bans(mut self, bans: BanUpdates) -> Self {
        self.bans = (!self.plan.direct).then_some(bans);
        self
    }

    pub(in crate::native_generation) async fn execute(mut self, cancel: &Cancellation, plugin_port: Option<Arc<HostPort>>) -> Response {
        if plugin_port.is_none() { self.plan = self.plan.keep_images(); }
        let context = AuxContext { limits: OwnerLimits::production().transport, budget: &self.budget, user_name: &self.user_name,
            character_name: self.character_name.as_ref(), hypa_v3: false, plugin_port };
        let answer = run_targets(&mut self.plan, &self.request, context, cancel, self.bans.take(), None).await;
        if cancel.is_cancelled() { return Response::aborted(); }
        let images = self.plan.take_images();
        let direct = self.plan.direct;
        // No post-dispatch error can re-enter the WebView's request loop.
        match answer {
            Ok(Answer { reply: HostReply::Llm(Ok(output)), model, flags }) => match (output.shape, output.texts.as_slice()) {
                // Only a plugin gets to see why the model ended its reply.
                (OutputShape::Text, [text]) => Response::Success { kind: "success", result: saved_text(text), model, images,
                    finish: flags.finish.first().filter(|_| direct).cloned().flatten() },
                // The progress view may have shown part of this text. The reply always carries all of it.
                (OutputShape::Streamed, [text]) => Response::Success { kind: "streaming", result: saved_text(text), model, images, finish: None },
                (OutputShape::Multiline(roles), texts) if roles.len() == texts.len() =>
                    Response::Multiline { kind: "multiline", result: roles.into_iter().zip(texts.iter().map(saved_text)).collect(), model,
                        finish: if direct { flags.finish.to_vec() } else { Vec::new() } },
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
            // The page words a limit by its name, as one that was met before the request started.
            Err(StageError::Limit(name)) => Response::Unsupported { unsupported: format!("limit:{name}") },
            _ => Response::fail("Invalid auxiliary model response".into(), false),
        }
    }
}
