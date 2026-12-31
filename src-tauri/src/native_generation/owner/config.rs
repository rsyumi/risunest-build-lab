//! The prepared request of each provider and its fallbacks.

use super::*;

pub(in crate::native_generation) enum ReadyConfig {
    Ollama(ReadyOllamaConfig),
    Compatible { provider: CompatibleProvider, messages: Vec<PromptMessage>, before_request: bool, base_label: Option<String>, first_system: bool },
}

pub(in crate::native_generation) fn schema_failure(error: ir::stage::StageError) -> Failure {
    use ir::stage::StageError;
    let message = match error {
        StageError::Cancelled => return Failure::Cancelled,
        StageError::Limit(std::borrow::Cow::Borrowed(kind)) => return Failure::Limit(kind),
        StageError::Invalid(message) => message.encode_utf16().take(MAX_DIAGNOSTIC_UNITS).collect(),
        _ => "Could not evaluate JSON schema".encode_utf16().collect(),
    };
    super::provider_http::diagnostic("type", Stage::Request, Some("json-schema"), None, Some(message))
}

pub(in crate::native_generation) enum CompatibleProvider {
    OpenAiCompatible(Box<OpenAiConfig>),
    Anthropic(Box<AnthropicConfig>),
    Gemini(Box<GeminiConfig>),
    Mistral(Box<MistralConfig>),
    TextTemplate(Box<TextTemplateConfig>),
    NovelAi(Box<NovelAiConfig>),
    NovelList(Box<NovelListConfig>),
    LegacyInstruct(Box<LegacyInstructConfig>),
    Echo(Box<EchoConfig>),
    Cohere(Box<CohereConfig>),
    Plugin(Box<PluginConfig>),
    BlockedPlugin(u32),
    Unbuilt(Unbuilt),
}

/// A target with settings no request can be built from. TypeScript throws there, so the send ends when it gets to the target.
pub(in crate::native_generation) enum Unbuilt {
    /// The thrown message, where it tells the user what to change.
    Thrown(Vec<u16>),
    /// The settings that TypeScript reads into a `TypeError`.
    Setting(&'static str),
}

impl Unbuilt {
    pub(in crate::native_generation) fn failure(&self) -> Failure {
        let (category, detail, message) = match self {
            Self::Thrown(message) => ("type", "thrown", Some(message.clone())),
            Self::Setting(name) => ("unsupported", *name, None),
        };
        super::provider_http::diagnostic(category, Stage::Request, Some(detail), None, message)
    }
}

impl CompatibleProvider {
    pub(in crate::native_generation) fn take_bias_error(&self, prepared: &mut PreparedOllamaTurn) -> Option<Box<Diagnostic>> {
        match self {
            Self::OpenAiCompatible(config) if !config.is_responses() => prepared.deferred_chat_bias_error.take(),
            Self::NovelAi(_) => prepared.deferred_novelai_bias_error.take(),
            _ => None,
        }
    }

    pub(in crate::native_generation) fn uses_schema_variables(&self, schema: &RequestSchema, preview: bool) -> bool {
        match self {
            Self::OpenAiCompatible(config) => schema.uses_variables(config.sends_schema(), preview),
            Self::Gemini(config) if !config.has_retry_request() => schema.uses_variables(true, preview),
            Self::Anthropic(config) if !preview && !config.is_streaming() => schema.uses_variables(false, false),
            _ => false,
        }
    }

    pub(in crate::native_generation) fn apply_schema(&mut self, schema: Option<&mut RequestSchema>, preview: bool, budget: &Budget) -> Result<(), Failure> {
        let Some(schema) = schema else { return Ok(()) };
        let send_schema = match self {
            Self::OpenAiCompatible(config) => config.sends_schema(),
            Self::Gemini(config) if !config.has_retry_request() => true,
            Self::Anthropic(config) if !preview && !config.is_streaming() => false,
            Self::TextTemplate(config) => return config.render_stop_strings(schema, budget).map_err(schema_failure),
            _ => return Ok(()),
        };
        let (schema, extract) = schema.resolve(send_schema, preview, budget).map_err(schema_failure)?;
        match self {
            Self::OpenAiCompatible(config) => config.set_schema(schema, extract),
            Self::Gemini(config) => config.set_schema(schema, extract),
            Self::Anthropic(config) => config.set_extract_json(extract),
            _ => unreachable!(),
        }
        Ok(())
    }

    pub(in crate::native_generation) fn attempts(&self) -> BufferedAttempts {
        match self {
            Self::OpenAiCompatible(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
            Self::Mistral(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
            Self::TextTemplate(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
            Self::NovelAi(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
            Self::NovelList(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
            Self::LegacyInstruct(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
            Self::Echo(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
            Self::Anthropic(config) => BufferedAttempts::Anthropic { rule: config.attempt_rule(), tries: 0.0 },
            Self::Gemini(config) if config.is_vertex() => BufferedAttempts::Vertex { rule: config.attempt_rule(), tries: 0.0 },
            Self::Gemini(config) => BufferedAttempts::Gemini { rule: config.attempt_rule(), tries: 0.0 },
            Self::Plugin(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
            Self::BlockedPlugin(retries) => BufferedAttempts::OpenAi { remaining: *retries },
            Self::Unbuilt(_) => BufferedAttempts::OpenAi { remaining: 0 },
            Self::Cohere(config) => BufferedAttempts::OpenAi { remaining: config.retry_count() },
        }
    }

    pub(in crate::native_generation) fn with_tool_loop(self, settings: ToolLoopSettings) -> Self {
        match self {
            Self::OpenAiCompatible(config) => Self::OpenAiCompatible(Box::new(config.with_tool_loop(settings))),
            Self::Gemini(config) => Self::Gemini(Box::new(config.with_tool_loop(settings))),
            Self::Anthropic(config) => Self::Anthropic(Box::new(config.with_tool_loop(settings))),
            provider => provider,
        }
    }

    // Lend the single listing to the active model for all retries and follow-ups.
    pub(in crate::native_generation) fn offer_tools(&mut self, offered: &mut Vec<ir::provider::ToolSpec>) {
        match self {
            Self::OpenAiCompatible(config) => config.offer(std::mem::take(offered)),
            Self::Gemini(config) => config.offer(std::mem::take(offered)),
            Self::Anthropic(config) if config.offers_tools() => config.offer(std::mem::take(offered)),
            _ => {}
        }
    }

    pub(in crate::native_generation) fn return_tools(&mut self, offered: &mut Vec<ir::provider::ToolSpec>) {
        *offered = match self {
            Self::OpenAiCompatible(config) => config.take_offered(),
            Self::Gemini(config) => config.take_offered(),
            Self::Anthropic(config) if config.offers_tools() => config.take_offered(),
            _ => return,
        };
    }

    // Buffered Chat, Responses and Claude validate the original tool offer on a charset
    // retry, then skip execution when the session has already run tools.
    pub(in crate::native_generation) fn attempt_tools<'a>(&self, session: Option<&'a mut ToolSession>) -> Option<&'a mut ToolSession> {
        session.filter(|session| !session.tools_ran() || match self {
            Self::OpenAiCompatible(config) => !config.is_streaming(),
            Self::Anthropic(config) => !config.is_streaming(),
            _ => false,
        })
    }

    pub(in crate::native_generation) async fn generate_with_tools(&mut self, prompt: Vec<PromptMessage>, tools: Option<&mut ToolSession>, schema: Option<&mut RequestSchema>,
        limits: TransportLimits, context: &TransportContext, sink: &mut dyn OutputSink) -> (transport::Outcome, bool, bool) {
        if let Self::OpenAiCompatible(config) = self {
            // The catalog runs on each attempt. A failed lookup throws before a provider reply or fallback.
            if let Err(failure) = Box::pin(config.resolve_openrouter(limits, context)).await {
                return (transport::Delivery::new(context, sink).settle(Err(failure)), false, false);
            }
        }
        if let Err(failure) = self.apply_schema(schema, false, &context.budget) {
            return (transport::Delivery::new(context, sink).settle(Err(failure)), false, false);
        }
        match self {
            Self::OpenAiCompatible(config) => {
                if config.is_streaming() {
                    let (outcome, allow_retry) = Box::pin(openai_transport::generate_streamed_with_tools(prompt, config, tools, limits, context, sink)).await;
                    (outcome, false, allow_retry)
                } else {
                    (Box::pin(openai_transport::generate_with_tools(prompt, config, tools, limits, context, sink)).await, false, true)
                }
            }
            Self::Gemini(config) => Box::pin(gemini_transport::generate_with_tools(prompt, config, tools, limits, context, sink)).await,
            Self::Anthropic(config) if config.is_streaming() =>
                Box::pin(anthropic_transport::generate_streamed(prompt, config, limits, context, sink)).await,
            Self::Anthropic(config) => {
                let (outcome, overloaded) = Box::pin(anthropic_transport::generate_with_tools(prompt, config, tools, limits, context, sink)).await;
                (outcome, overloaded, true)
            }
            Self::Mistral(config) => (Box::pin(mistral_transport::generate(prompt, config, limits, context, sink)).await, false, true),
            Self::TextTemplate(config) => Box::pin(text_template_transport::generate(prompt, config, limits, context, sink)).await,
            Self::NovelAi(config) => (Box::pin(novelai_transport::generate(prompt, config, limits, context, sink)).await, false, true),
            Self::NovelList(config) => (Box::pin(novellist_transport::generate(prompt, config, limits, context, sink)).await, false, true),
            Self::LegacyInstruct(config) =>
                (Box::pin(legacy_instruct_transport::generate(prompt, config, limits, context, sink)).await, false, true),
            Self::Echo(config) => (Box::pin(echo_transport::generate(config, limits, context, sink)).await, false, config.is_unknown()),
            Self::Plugin(_) => unreachable!("plugin providers dispatch through the host port"),
            Self::BlockedPlugin(_) => {
                // Unlike a plugin rejection, this failure names no model and can advance to another target.
                let failure = super::provider_http::diagnostic("decode", Stage::Request, Some("plugin-blocked"), None,
                    Some(super::aux_request::BLOCKED_PLUGIN_MESSAGE.encode_utf16().collect()));
                (transport::Delivery::new(context, sink).settle(Err(failure)), false, true)
            }
            Self::Unbuilt(target) => (transport::Delivery::new(context, sink).settle(Err(target.failure())), false, false),
            Self::Cohere(config) => (Box::pin(cohere_transport::generate(prompt, config, limits, context, sink)).await, false, true),
        }
    }
}

impl ReadyConfig {
    pub(super) fn has_wire_retry(&self) -> bool {
        matches!(self, Self::Compatible { provider: CompatibleProvider::Gemini(config), .. } if config.has_retry_request())
    }

    pub(in crate::native_generation) fn offer_tools(&mut self, offered: &mut Vec<ir::provider::ToolSpec>) {
        if let Self::Compatible { provider, .. } = self { provider.offer_tools(offered); }
    }

    pub(in crate::native_generation) fn return_tools(&mut self, offered: &mut Vec<ir::provider::ToolSpec>) {
        if let Self::Compatible { provider, .. } = self { provider.return_tools(offered); }
    }

    /// Names the chat of a send or its preview. No other request belongs to one.
    pub(in crate::native_generation) fn set_chat(&mut self, conversation: &serde_json::Value) {
        if let Self::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } = self { config.set_chat(conversation["id"].as_str()); }
    }

    /// Whether the model has tools it fails a request for, as `multiGen` does.
    pub(in crate::native_generation) fn rejects_tools(&self) -> bool {
        matches!(self, Self::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } if config.rejects_tools())
    }

    pub(super) fn is_batch(&self) -> bool {
        matches!(self, Self::Compatible { provider: CompatibleProvider::Anthropic(config), .. } if config.is_batch())
    }

    // The caller also checks transport eligibility and that no tool or reply was accepted.
    pub(super) fn allows_fallback(&self, failure: &Failure) -> bool {
        match self {
            Self::Ollama(_) | Self::Compatible { provider: CompatibleProvider::Plugin(_), .. } => false,
            Self::Compatible { provider: CompatibleProvider::Anthropic(_), .. } => anthropic_transport::retryable(failure),
            Self::Compatible { .. } => openai_transport::retryable(failure),
        }
    }

    pub(super) fn is_streaming(&self) -> bool {
        match self {
            Self::Ollama(config) => config.streaming,
            Self::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } => config.is_streaming(),
            Self::Compatible { provider: CompatibleProvider::Anthropic(config), .. } => config.is_streaming(),
            Self::Compatible { provider: CompatibleProvider::Gemini(config), .. } => config.is_streaming(),
            Self::Compatible { provider: CompatibleProvider::Mistral(_), .. } => false,
            Self::Compatible { provider: CompatibleProvider::TextTemplate(config), .. } => config.is_streaming(),
            Self::Compatible { provider: CompatibleProvider::NovelAi(_) | CompatibleProvider::NovelList(_)
                | CompatibleProvider::LegacyInstruct(_) | CompatibleProvider::Echo(_), .. } =>
                false,
            Self::Compatible { provider: CompatibleProvider::Cohere(_) | CompatibleProvider::Plugin(_)
                | CompatibleProvider::BlockedPlugin(_) | CompatibleProvider::Unbuilt(_), .. } => false,
        }
    }

    // Plugin providers choose between a single reply and a stream when they answer.
    pub(super) fn checks_bans(&self) -> bool {
        if self.is_streaming() { return false; }
        match self {
            Self::Compatible { provider: CompatibleProvider::NovelList(_) | CompatibleProvider::BlockedPlugin(_)
                | CompatibleProvider::Unbuilt(_), .. } => false,
            Self::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } => !config.multi_gen(),
            _ => true,
        }
    }

    pub(super) fn active_bans(&self, prepared: &PreparedOllamaTurn) -> Arc<BannedScripts> {
        if prepared.banned.is_empty() || self.checks_bans() { prepared.banned.clone() } else { Default::default() }
    }

    pub(super) fn label(&self) -> String {
        match self {
            Self::Ollama(config) => {
                let prefix = if config.cloud.is_some() { "Ollama Cloud " } else { OLLAMA_MODEL_LABEL_PREFIX };
                format!("{prefix}{}", config.model_label())
            }
            Self::Compatible { base_label: Some(label), .. } => label.clone(),
            Self::Compatible { provider, .. } => match provider {
                CompatibleProvider::OpenAiCompatible(config) => config.model_label(),
                CompatibleProvider::Anthropic(config) => config.model_label(),
                CompatibleProvider::Gemini(config) => config.model_label(),
                CompatibleProvider::Mistral(config) => config.model_label(),
                CompatibleProvider::TextTemplate(config) => config.model_label(),
                CompatibleProvider::NovelAi(config) => config.model_label(),
                CompatibleProvider::NovelList(config) => config.model_label(),
                CompatibleProvider::LegacyInstruct(config) => config.model_label(),
                CompatibleProvider::Echo(config) => config.model_label(),
                CompatibleProvider::Cohere(config) => config.model_label(),
                CompatibleProvider::Plugin(config) => config.model_label(),
                CompatibleProvider::BlockedPlugin(_) | CompatibleProvider::Unbuilt(_) => String::new(),
            },
        }
    }
}

pub(in crate::native_generation) struct FallbackTarget {
    pub(in crate::native_generation) config: ReadyConfig,
    pub(in crate::native_generation) format: Option<risunest_providers::common::reformat::MessageFormat>,
}

pub(in crate::native_generation) struct Fallbacks {
    pub(super) remaining: std::collections::VecDeque<FallbackTarget>,
    pub(super) prompt: FallbackPrompt,
    pub(super) after_request: bool,
    pub(super) when_blank: bool,
    pub(super) base_label: String,
}

impl Fallbacks {
    pub(in crate::native_generation) fn new(remaining: std::collections::VecDeque<FallbackTarget>, base_label: String, prepared: &mut PreparedOllamaTurn,
        snapshot: &super::inputs::PreparationSnapshot) -> Self {
        let prompt = if remaining.is_empty() { FallbackPrompt::default() } else { FallbackPrompt::new(prepared, snapshot) };
        let after_request = snapshot.host.as_ref().is_some_and(|host| host.has_after_request(false));
        let when_blank = !super::inputs::fallback_models(&snapshot.preset, &snapshot.root).is_empty()
            && super::inputs::fallback_when_blank(&snapshot.preset, &snapshot.root);
        Self { remaining, prompt, after_request, when_blank, base_label }
    }

    pub(super) fn next(&self) -> Option<&ReadyConfig> { self.remaining.front().map(|target| &target.config) }
    pub(super) fn has_next(&self) -> bool { !self.remaining.is_empty() }
    pub(super) fn checks_bans(&self) -> bool { self.remaining.iter().any(|target| target.config.checks_bans()) }

    fn needs_host(&self) -> bool {
        self.remaining.iter().any(|target| self.prompt.before_request || (self.after_request && !target.config.is_streaming())
            || matches!(target.config, ReadyConfig::Compatible { provider: CompatibleProvider::Plugin(_), .. }))
    }

    pub(super) fn advance(&mut self, prepared: &mut PreparedOllamaTurn, config: &mut ReadyConfig, after_request: &mut bool,
        context: &TransportContext) -> Result<(), Failure> {
        let next = self.remaining.pop_front().expect("next send target");
        *after_request = self.after_request && !next.config.is_streaming();
        self.prompt.advance_target(prepared, config, &context.budget, next, !self.remaining.is_empty())
    }
}

#[derive(Default)]
pub(in crate::native_generation) struct FallbackPrompt {
    original: Vec<PromptMessage>,
    before_request: bool,
}

impl FallbackPrompt {
    pub(in crate::native_generation) fn new(prepared: &mut PreparedOllamaTurn, snapshot: &super::inputs::PreparationSnapshot) -> Self {
        let original = prepared.before_request.take().or_else(|| prepared.buffered_messages.take()).expect("original send prompt");
        let before_request = snapshot.host.as_ref().is_some_and(super::cbs::HostCapture::has_before_request);
        Self { original, before_request }
    }

    // Only the active request owns a mutable copy. The last target can consume the original.
    pub(in crate::native_generation) fn bind(&mut self, prepared: &mut PreparedOllamaTurn, config: &mut ReadyConfig, budget: &Budget,
        has_next: bool) -> Result<(), Failure> {
        let request_error = |error| transport::at(Stage::Request, error);
        let prompt = if has_next { copy_attempt_messages(&self.original, budget).map_err(request_error)? }
            else { std::mem::take(&mut self.original) };
        match config {
            ReadyConfig::Ollama(_) if self.before_request || prepared.request_triggers => prepared.before_request = Some(prompt),
            ReadyConfig::Ollama(_) => prepared.buffered_messages = Some(prompt),
            ReadyConfig::Compatible { provider, messages, .. } => {
                *messages = prompt;
                match provider {
                    CompatibleProvider::TextTemplate(config) => {
                        let stops = if has_next {
                            prepared.stop_strings.as_ref().map(|list| list.iter().map(|entry| entry.copy(budget))
                                .collect::<Result<Vec<_>, _>>()).transpose().map_err(request_error)?
                        } else { prepared.stop_strings.take() };
                        config.set_stop_strings(stops);
                    }
                    CompatibleProvider::OpenAiCompatible(config) if !config.is_responses() => {
                        config.set_chat_bias(std::mem::take(&mut prepared.chat_bias));
                    }
                    CompatibleProvider::NovelList(config) => config.set_bias(std::mem::take(&mut prepared.bias)),
                    CompatibleProvider::NovelAi(config) => {
                        config.set_bias(std::mem::take(&mut prepared.bias), std::mem::take(&mut prepared.bias_tokens));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    pub(in crate::native_generation) fn advance_target(&mut self, prepared: &mut PreparedOllamaTurn, config: &mut ReadyConfig, budget: &Budget,
        next: FallbackTarget, has_next: bool) -> Result<(), Failure> {
        // Return the charged prompt biases to the turn before replacing the active target.
        match config {
            ReadyConfig::Compatible { provider: CompatibleProvider::OpenAiCompatible(config), .. } if !config.is_responses() => {
                prepared.chat_bias = config.take_chat_bias();
            }
            ReadyConfig::Compatible { provider: CompatibleProvider::NovelList(config), .. } => prepared.bias = config.take_bias(),
            ReadyConfig::Compatible { provider: CompatibleProvider::NovelAi(config), .. } => {
                (prepared.bias, prepared.bias_tokens) = config.take_bias();
            }
            _ => {}
        }
        *config = next.config;
        prepared.messages.clear();
        prepared.before_request = None;
        prepared.buffered_messages = None;
        prepared.ollama_format = next.format;
        self.bind(prepared, config, budget, has_next)
    }
}

pub(crate) struct ReadyOllama {
    pub(super) variables: super::preparation_effects::PreparedVariablePlan,
    pub(super) owner: Owner,
    pub(super) lifecycle: Lifecycle,
    pub(super) prepared: PreparedOllamaTurn,
    pub(super) config: ReadyConfig,
    pub(super) fallbacks: Fallbacks,
    pub(super) status: Status,
    pub(super) response: owner_response::Response,
    pub(super) after_request: bool,
    pub(super) preparation_retention: Option<super::preparation_owner::PreparationRetention>,
    pub(super) host_port: Option<Arc<HostPort>>,
    pub(super) edit_output: bool,
    pub(super) body_intercepters: bool,
    pub(super) tools: Option<SendTools>,
}

/// What a send lists and calls its tools with: the MCP owner and the `Math.random` of `internal:dice`.
pub(in crate::native_generation) struct SendTools {
    pub(in crate::native_generation) registry: McpOwner,
    pub(in crate::native_generation) rng: Box<dyn ir::rng::Rng + Send>,
    pub(in crate::native_generation) alerts: Option<Arc<dyn Fn(String) + Send + Sync>>,
}

impl std::fmt::Debug for ReadyOllama {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ReadyOllama").field("status", &self.status).finish_non_exhaustive()
    }
}

impl ReadyOllama {
    pub(in crate::native_generation) fn set_output_notice(&mut self, host: &OwnerHost) {
        self.response.set_output_notices(host.output_listener_notice.clone(), host.output_trigger_notice.clone());
        if let Some(limits) = host.regex_limits() { self.response.set_output_limits(limits); }
        self.response.set_speech(host.speech.clone());
        self.response.lua_request = host.lua_request.clone();
        // A script's model call reads the stored bans. The page can have stopped its updates by now.
        self.response.lua_host = Some(OwnerHost { ban_updates: None, ..host.clone() });
        self.response.redraw = host.redraw.clone();
        self.response.user_agent = host.user_agent.clone();
    }

    pub(in crate::native_generation) fn apply_ban_updates(&mut self, updates: Option<&super::aux_request::BanUpdates>) {
        if let Some(banned) = updates.and_then(|updates| updates.borrow().clone()) {
            self.prepared.banned = banned;
        }
    }

    pub(in crate::native_generation) fn new(owner: Owner, lifecycle: Lifecycle, prepared: PreparedOllamaTurn, (mut config, mut fallbacks): (ReadyConfig, Fallbacks), status: Status,
        mut snapshot: super::inputs::PreparationSnapshot, variables: super::preparation_effects::PreparedVariablePlan) -> Self {
        for config in std::iter::once(&mut config).chain(fallbacks.remaining.iter_mut().map(|target| &mut target.config)) {
            config.set_chat(&snapshot.history.conversation);
        }
        let streaming = config.is_streaming();
        if !config.checks_bans() && !fallbacks.checks_bans() { lifecycle.stop_watching_bans(); }
        let after_request = snapshot.host.as_ref().is_some_and(|host| host.has_after_request(streaming));
        let body_intercepters = snapshot.host.as_ref().is_some_and(|host| host.has_body_intercepters());
        // Pin the image request to the name this send expects after its own preparation writes.
        if super::emotion::image_enabled(&snapshot.history.character) {
            if let Some(name) = variables.character_name_write() {
                snapshot.history.character["name"] = serde_json::Value::String(name.to_owned());
            }
        }
        let response = owner_response::Response::new(snapshot, status.message_id.clone());
        let edit_output = response.has_edit_output();
        Self { variables, owner, lifecycle, prepared, config, fallbacks, status, response, after_request, preparation_retention: None, host_port: None,
            edit_output, body_intercepters, tools: None }
    }
    /// Lists the send's tools through `registry` once its request is claimed.
    pub(in crate::native_generation) fn attach_tools(&mut self, registry: McpOwner) {
        self.tools = Some(SendTools { registry, rng: Box::new(ir::rng::OsEntropy), alerts: None });
    }
    pub(in crate::native_generation) fn set_tool_alert_sink(&mut self, sink: Arc<dyn Fn(String) + Send + Sync>) {
        if let Some(tools) = &mut self.tools { tools.alerts = Some(sink); }
    }
    #[cfg(test)]
    pub(in crate::native_generation) fn attach_tools_with(&mut self, registry: McpOwner, rng: Box<dyn ir::rng::Rng + Send>) {
        self.tools = Some(SendTools { registry, rng, alerts: None });
    }
    /// The finish reasons of the active target's first reply, without the rest of the send.
    #[cfg(test)]
    pub(in crate::native_generation) async fn first_finish_reasons(&mut self) -> Vec<Option<String>> {
        let ReadyConfig::Compatible { provider, messages, .. } = &mut self.config else { panic!("expected a compatible provider") };
        let limits = OwnerLimits::production();
        let context = TransportContext::new(limits.compat, Cancellation::new()).unwrap();
        let mut sink = openai_transport::tests::Sink::default();
        let (outcome, _, _) = provider.generate_with_tools(std::mem::take(messages), None, None, limits.transport, &context, &mut sink).await;
        assert!(matches!(outcome.settlement, transport::Settlement::Normal), "{outcome:?}");
        outcome.last_accepted.expect("a reply").finish.to_vec()
    }
    #[cfg(test)]
    pub(in crate::native_generation) fn pin_response_entropy(&mut self, entropy: super::cbs::Entropy) { self.response.pin_entropy(entropy); }
    #[cfg(test)]
    pub(in crate::native_generation) fn set_prepared_variables(&mut self, variables: super::preparation_effects::PreparedVariablePlan) { self.variables = variables; }
    pub(in crate::native_generation) fn attach_host_port(&mut self, port: impl FnOnce() -> Option<Arc<HostPort>>) {
        if self.prepared.tools.has_page() || self.response.answers_page_calls() || self.after_request || self.response.has_before_request()
            || self.fallbacks.needs_host()
            || matches!(self.config, ReadyConfig::Compatible { provider: CompatibleProvider::Plugin(_), .. })
            || matches!(self.config, ReadyConfig::Compatible { before_request: true, .. }) || self.edit_output || self.body_intercepters {
            self.host_port = port();
        }
    }
    pub(in crate::native_generation) fn attach_lua_search(&mut self, cache: Option<NativeCache>, embedding: Option<Arc<HostPort>>) {
        self.response.lua_cache = cache;
        self.response.lua_embedding = embedding;
    }
    pub(in crate::native_generation) fn memory_time(&self) -> MemoryTime { self.prepared.memory_time }
    pub(in crate::native_generation) fn keeps_embedding_port(&self) -> bool { self.response.lua_embedding.is_some() }
    pub(in crate::native_generation) fn retain_preparation(&mut self, retention: super::preparation_owner::PreparationRetention) {
        self.preparation_retention = Some(retention);
    }
    #[cfg(test)]
    pub(in crate::native_generation) fn preparation_budget(&self) -> Option<Budget> { self.preparation_retention.as_ref().map(|retention| retention.budget()) }
    #[cfg(test)]
    pub(crate) fn ticket(&self) -> &Ticket { &self.owner.ticket }
    #[cfg(test)]
    pub(crate) fn status(&self) -> &Status { &self.status }
    #[cfg(test)]
    pub(crate) fn config(&self) -> &ReadyOllamaConfig {
        match &self.config {
            ReadyConfig::Ollama(config) => config,
            ReadyConfig::Compatible { .. } => panic!("expected Ollama configuration"),
        }
    }
}
