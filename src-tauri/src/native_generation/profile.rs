use super::{
    inputs::{array, truth, unsupported, PreparationError, PreparationSnapshot, SendMode},
    cbs::{HostCapture, PluginProvider},
    plugin_transport::{self, PluginConfig},
    anthropic_transport::AnthropicConfig,
    chat_template::{self, ChatTemplate},
    cohere_transport::CohereConfig,
    gemini_transport::GeminiConfig,
    mistral_transport::MistralConfig,
    openai_transport::{OpenAiConfig, ToolLoopSettings},
    owner::CompatibleProvider,
    prepare::{ir_value, PREPARATION_LIMITS},
    tool_records::ToolRecords,
    text_template_transport::{Family, TextTemplateConfig},
    echo_transport::{self, EchoConfig},
    legacy_instruct_transport::LegacyInstructConfig,
    novelai_transport::NovelAiConfig,
    novellist_transport::NovelListConfig,
};
use risunest_ir::{provider::LlmFlag, Budget, Error, OwnedVec, Text, Value as Ir};
use risunest_providers::{
    anthropic::{project as anthropic, response::supports_literal_json_extraction},
    catalog::{self, Source},
    cohere::project as cohere,
    google::project as gemini,
    horde::project as horde,
    kobold::project as kobold,
    mistral::project as mistral,
    ooba::project as ooba,
    openai_compatible::{project as openai, BuildError},
    legacy_instruct::project as legacy_instruct,
    novelai::project as novelai,
    novellist::project as novellist,
};
use risunest_records::{preset::{Preset, MIRRORS}, root::Root, settings::Settings};
use risunest_tokenizer::counter::google::{GoogleCloud, GoogleCloudMemo};
use risunest_tokenizer::id::{self, ModelTokenizer, TokenizerId, TokenizerSettings};
use serde_json::Value;
use std::{sync::{atomic::AtomicBool, Arc, OnceLock}, time::Duration};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Profile {
    Ollama, OllamaCloud, OpenAiCompatible, Anthropic, Gemini, Mistral, TextTemplate(TextModel), NovelAi, NovelList, LegacyInstruct, Echo, Cohere, Plugin,
}

pub(super) struct CapturedProvider {
    pub(super) provider: CompatibleProvider,
    pub(super) base_label: Option<String>,
    pub(super) first_system: bool,
}

/// The model of a [`Profile::TextTemplate`] send.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum TextModel { Kobold, Ooba, Mancer, Horde }

pub(super) fn is_plugin_model(id: &str) -> bool { id == "custom" || id.starts_with("pluginmodel:::") }

fn custom_model<'a>(id: &str, root: &'a Value) -> Option<&'a Value> {
    if !id.starts_with("xcustom:::") { return None; }
    array(&root["customModels"]).iter().find(|record| record["id"] == id)
}

pub(super) fn uses_responses(id: &str, preset: &Value, root: &Value) -> bool {
    match id {
        "reverse_proxy" => preset["customAPIFormat"].as_f64() == Some(18.0),
        "ollama-cloud" => cloud_format(root) == CloudFormat::Responses,
        _ => catalog::is_direct_openai_responses(id)
            || custom_model(id, root).is_some_and(|model| model["format"].as_f64() == Some(18.0)),
    }
}

impl Profile {
    pub(super) fn select(preset: &Value, root: &Value) -> Result<Self, PreparationError> {
        Self::select_for(preset, root, None)
    }

    pub(super) fn select_for(preset: &Value, root: &Value, host: Option<&HostCapture>) -> Result<Self, PreparationError> {
        let model = super::inputs::request_model(preset, root).as_str();
        if let Some(id) = model.filter(|id| is_plugin_model(id)) {
            let provider = host.and_then(HostCapture::request_provider).ok_or_else(|| unsupported("model"))?;
            if !provider.matches_model(id, preset, root) {
                // An unregistered V3 id falls through to an OpenAI-compatible request in TypeScript.
                return Err(unsupported("model"));
            }
            if provider.tokenizer_function { return Err(unsupported("tokenizer")); }
            return Ok(Self::Plugin);
        }
        Self::select_model(model, preset, root)
    }

    /// The profile of `model` read with the effective preset's format and routing settings.
    pub(super) fn select_model(model: Option<&str>, preset: &Value, root: &Value) -> Result<Self, PreparationError> {
        // A bound preset resets the root's unprotected model and format mirrors before applying its values.
        match model {
            Some("ollama-hosted") => Ok(Self::Ollama),
            Some("ollama-cloud") => Ok(Self::OllamaCloud),
            Some(id) if id == "reverse_proxy" || id.starts_with("xcustom:::") => {
                let format = if id == "reverse_proxy" { &preset["customAPIFormat"] } else {
                    &custom_model(id, root).ok_or_else(|| unsupported("model"))?["format"]
                };
                match format.as_f64() {
                    Some(0.0 | 18.0) => Ok(Self::OpenAiCompatible),
                    Some(2.0) => Ok(Self::Anthropic),
                    Some(4.0) => Ok(Self::Mistral),
                    Some(5.0) => Ok(Self::Gemini),
                    Some(8.0) => Ok(Self::Cohere),
                    None if id == "reverse_proxy" && format.is_null() => Ok(Self::OpenAiCompatible),
                    _ => Err(unsupported("model")),
                }
            }
            Some("openrouter") => {
                if truth(&preset["useInstructPrompt"]) { return Err(unsupported("openrouter-instruct-prompt")); }
                Ok(Self::OpenAiCompatible)
            }
            Some("nanogpt") => Ok(Self::OpenAiCompatible),
            Some(id) if catalog::is_direct_openai_chat(id) || catalog::is_direct_openai_responses(id)
                || catalog::is_direct_deepseek(id) || catalog::is_direct_deepinfra(id) => Ok(Self::OpenAiCompatible),
            Some(id) if catalog::is_direct_anthropic(id) || catalog::is_bedrock_claude(id) => Ok(Self::Anthropic),
            Some(id) if catalog::is_direct_gemini(id) => Ok(Self::Gemini),
            Some(id) if catalog::is_direct_mistral(id) => Ok(Self::Mistral),
            Some(id) if catalog::is_horde(id) => Ok(Self::TextTemplate(TextModel::Horde)),
            Some("kobold") => Ok(Self::TextTemplate(TextModel::Kobold)),
            Some("ooba") => Ok(Self::TextTemplate(TextModel::Ooba)),
            Some("mancer") => Ok(Self::TextTemplate(TextModel::Mancer)),
            Some(id) if catalog::is_direct_novelai(id) => Ok(Self::NovelAi),
            Some(id) if catalog::is_direct_novellist(id) => Ok(Self::NovelList),
            Some(id) if catalog::is_direct_legacy_instruct(id) => Ok(Self::LegacyInstruct),
            Some(id) if catalog::is_echo(id) => Ok(Self::Echo),
            Some(id) if catalog::is_direct_cohere(id) => Ok(Self::Cohere),
            _ => Err(unsupported("model")),
        }
    }

    pub(super) fn is_ollama(self) -> bool { matches!(self, Self::Ollama | Self::OllamaCloud) }

    /// The profile whose transport sends the request: Ollama Cloud in the Messages or the OpenAI-compatible format uses
    /// those transports.
    pub(super) fn transport(self, root: &Value) -> Self {
        match (self, cloud_format(root)) {
            (Self::OllamaCloud, CloudFormat::Anthropic) => Self::Anthropic,
            (Self::OllamaCloud, CloudFormat::OpenAi | CloudFormat::Responses) => Self::OpenAiCompatible,
            _ => self,
        }
    }

    // A family whose TS request passes through the plugin body interceptors without a native call to them. Hosted
    // Ollama, the text-template requests, NovelAI, NovelList, legacy instruct, Echo and Cohere name no label; every other family calls
    // them from its transport.
    pub(super) fn uses_body_interceptors(self) -> bool {
        match self {
            Self::Ollama | Self::OllamaCloud | Self::OpenAiCompatible | Self::Anthropic | Self::Gemini | Self::Mistral
            | Self::TextTemplate(_) | Self::NovelAi | Self::NovelList | Self::LegacyInstruct | Self::Echo | Self::Cohere | Self::Plugin => false,
        }
    }

    /// `requested` is `PreparationSnapshot::requested_streaming`.
    pub(super) fn check_streaming(self, mode: SendMode, _root: &Value, requested: bool) -> Result<bool, PreparationError> {
        if matches!(self, Self::OllamaCloud | Self::Gemini) && !mode.is_ordinary() { return Err(unsupported("sendMode.continue")); }
        // The Mistral branch sends the buffered request whatever `useStreaming` says.
        if self == Self::Mistral { return if mode.is_ordinary() { Ok(false) } else { Err(unsupported("sendMode.continue")) }; }
        // So do NovelAI, NovelList, legacy instruct and Echo.
        if matches!(self, Self::NovelAi | Self::NovelList | Self::LegacyInstruct | Self::Echo) {
            return if mode.is_ordinary() { Ok(false) } else { Err(unsupported("sendMode.continue")) };
        }
        // Cohere is buffered. A plugin starts buffered and its reply decides whether to stream.
        if matches!(self, Self::Cohere | Self::Plugin) {
            return if mode.is_ordinary() { Ok(false) } else { Err(unsupported("sendMode.continue")) };
        }
        // Horde, Kobold and Ooba send a buffered request whatever `useStreaming` says; a streamed Mancer reply arrives over a
        // WebSocket.
        if let Self::TextTemplate(model) = self {
            if !mode.is_ordinary() { return Err(unsupported("sendMode.continue")); }
            return if model == TextModel::Mancer && requested { Err(unsupported("useStreaming")) } else { Ok(false) };
        }
        if mode.is_ordinary() || !requested { Ok(requested) } else { Err(unsupported("useStreaming")) }
    }

    pub(super) fn admit(self, snapshot: &PreparationSnapshot, db: &Value) -> Result<(), PreparationError> {
        // Only the preset's tokenizer can put the Google count key in a URL, independent of the request target.
        if truth(&db["googleClaudeTokenizing"]) && google_access_token(db).is_some_and(|token| !token.is_string()) {
            let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).map_err(|_| unsupported("requestBudget"))?;
            google_count(snapshot, db, &budget)?;
        }
        let transport = self.transport(&snapshot.root);
        if transport == Self::Anthropic {
            if !array(&db["bias"]).is_empty() || !array(&snapshot.history.character["bias"]).is_empty() {
                return Err(unsupported("logitBias"));
            }
            return Ok(());
        }
        // NovelAI tokenizes bias strings, and NovelList joins them into `logit_bias` and `logit_bias_values`.
        if matches!(self, Self::NovelAi | Self::NovelList)
            && (!array(&db["bias"]).is_empty() || !array(&snapshot.history.character["bias"]).is_empty()) {
            return Err(unsupported("logitBias"));
        }
        if self == Self::NovelList && super::lua_admission::has_output_listener(&snapshot.history.character) {
            return Err(unsupported("lua-output"));
        }
        if transport != Self::OpenAiCompatible { return Ok(()); }
        let model = snapshot.request_model().as_str().ok_or_else(|| unsupported("model"))?;
        let responses = uses_responses(model, &snapshot.preset, &snapshot.root);
        if model != "reverse_proxy" && !responses && truth(&db["cipherChat"]) { return Err(unsupported("cipherChat")); }
        // The stage commits a card's `editOutput` listener edits only for a single reply.
        if multi_gen(snapshot) && super::lua_admission::has_output_listener(&snapshot.history.character) {
            return Err(unsupported("lua-output"));
        }
        if truth(&snapshot.preset["jsonSchemaEnabled"]) { return Err(unsupported("jsonSchema")); }
        if !responses && (!array(&db["bias"]).is_empty() || !array(&snapshot.history.character["bias"]).is_empty()) {
            return Err(unsupported("logitBias"));
        }
        Ok(())
    }

    pub(super) fn capture_provider(self, snapshot: &PreparationSnapshot) -> Result<Option<CapturedProvider>, PreparationError> {
        let provider_fields;
        let fields = match self {
            Self::Ollama => return Ok(None),
            Self::OllamaCloud => match cloud_format(&snapshot.root) {
                CloudFormat::Ollama => return Ok(None),
                CloudFormat::Anthropic => {
                    provider_fields = [anthropic::OLLAMA_CLOUD_FIELDS, &["jsonSchemaEnabled", "extractJson", "jsonSchema"]].concat();
                    &provider_fields
                }
                CloudFormat::OpenAi | CloudFormat::Responses => {
                    provider_fields = [openai::FIELDS, openai::OLLAMA_CLOUD_FIELDS].concat();
                    &provider_fields
                }
            },
            Self::OpenAiCompatible => {
                provider_fields = [openai::FIELDS, &["localNetworkMode", "localNetworkTimeoutSec"]].concat();
                &provider_fields
            }
            Self::Anthropic => {
                provider_fields = [anthropic::FIELDS, &["jsonSchemaEnabled", "extractJson", "jsonSchema"]].concat();
                &provider_fields
            }
            Self::Gemini => gemini::FIELDS,
            Self::Mistral => mistral::FIELDS,
            Self::TextTemplate(_) | Self::NovelAi | Self::LegacyInstruct | Self::Echo | Self::Cohere => {
                provider_fields = text_fields(self);
                &provider_fields
            }
            Self::NovelList => novellist::FIELDS,
            Self::Plugin => plugin_transport::FIELDS,
        };
        let id = snapshot.request_model().as_str().ok_or_else(|| unsupported("model"))?;
        let base = snapshot.preset["aiModel"].as_str().ok_or_else(|| unsupported("model"))?;
        let mut selected = request_fields(snapshot, id, fields);
        // Plugin replies name the answering model, as do native Ollama replies on their own transport.
        let keep_base_label = base != id && self != Self::Plugin;
        if keep_base_label {
            selected.extend(openai::LABEL_FIELDS.iter().filter(|name| !fields.contains(name)).copied());
        }
        let fields = selected.as_slice();
        let capture_error = |_| unsupported("requestBudget");
        let budget = Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).map_err(capture_error)?;
        let records = ProviderRecords::capture(snapshot, fields, &budget)?;
        let settings = records.settings(&budget)?;
        let source = ProviderSource::new(&settings, fields, &budget).map_err(|_| unsupported("requestBudget"))?
            .with_main_plugin(snapshot).with_defaults(&budget).map_err(capture_error)?;
        let base_label = if keep_base_label {
            let model = Text::from_str(base, &budget).map_err(capture_error)?;
            Some(super::preparation_effects::saved_text(&openai::generation_label(&model, &source, &budget).map_err(capture_error)?))
        } else { None };
        let source = source.for_target(self.transport(&snapshot.root), id, None, &budget).map_err(capture_error)?;
        let streaming = self.check_streaming(snapshot.mode, &snapshot.root, snapshot.requested_streaming())?;
        let provider = match self {
            Self::Ollama => unreachable!("Ollama has its own transport"),
            Self::OllamaCloud if cloud_format(&snapshot.root) == CloudFormat::Anthropic => {
                // `requestClaude` registers the Cloud request for retrieval caching as it does a direct one.
                let config = anthropic_config(&source, &budget)?.with_retrieval_caching(truth(&snapshot.root["claudeRetrivalCaching"]));
                let records = ToolRecords::capture(&snapshot.history.conversation);
                CompatibleProvider::Anthropic(Box::new(config.with_streaming(streaming).with_tool_records(records)))
            }
            Self::OllamaCloud => {
                let config = openai_config("ollama-cloud", &source, &snapshot.root, &budget)?
                    .with_tool_records(ToolRecords::capture(&snapshot.history.conversation));
                CompatibleProvider::OpenAiCompatible(Box::new(config.with_streaming(streaming, None)))
            }
            Self::OpenAiCompatible => {
                let config = openai_config(id, &source, &snapshot.root, &budget)?
                    .with_tool_records(ToolRecords::capture(&snapshot.history.conversation)).with_continue(snapshot.mode.is_continue());
                let idle_timeout = openai_stream_timeout(id, &source);
                CompatibleProvider::OpenAiCompatible(Box::new(config.with_streaming(streaming, idle_timeout)))
            },
            Self::Anthropic => {
                let config = anthropic_config(&source, &budget)?;
                // A body preview returns before batch creation removes the wire stream flag.
                let streaming = if config.is_batch() { snapshot.request_stream_flag() } else { streaming };
                let config = config.with_retrieval_caching(truth(&snapshot.root["claudeRetrivalCaching"]));
                let records = ToolRecords::capture(&snapshot.history.conversation);
                CompatibleProvider::Anthropic(Box::new(config.with_streaming(streaming).with_tool_records(records)))
            }
            Self::Gemini => {
                let projected = gemini::project(&source, &budget).map_err(build_error)?;
                let records = ToolRecords::capture(&snapshot.history.conversation);
                CompatibleProvider::Gemini(Box::new(GeminiConfig::new(projected, streaming).with_tool_records(records)))
            }
            Self::Mistral => {
                let projected = mistral::project(&source, &budget).map_err(build_error)?;
                let retry_count = snapshot.root["requestRetrys"].as_f64().unwrap_or(2.0) as u32;
                let records = ToolRecords::capture(&snapshot.history.conversation);
                CompatibleProvider::Mistral(Box::new(MistralConfig::new(projected, retry_count).with_tool_records(records)))
            }
            Self::TextTemplate(_) | Self::NovelAi | Self::LegacyInstruct | Self::Echo | Self::Cohere => {
                let names = if self == Self::NovelAi { Some(text_names(snapshot, &budget)?) } else { None };
                let options = TextOptions { mode: "model", max_tokens: None, temperature: None };
                text_config(self, &source, snapshot, options, names, &budget).map_err(build_error)?
            }
            Self::NovelList => {
                let projected = novellist::project(&source, &budget).map_err(build_error)?;
                let retry_count = snapshot.root["requestRetrys"].as_f64().unwrap_or(2.0) as u32;
                let names = super::prepare::names(snapshot, &super::inputs::effective_settings(snapshot)?, &budget)?;
                let config = NovelListConfig::new(projected, retry_count, names.character_name, names.user_name);
                config.check(&budget).map_err(build_error)?;
                CompatibleProvider::NovelList(Box::new(config))
            }
            Self::Plugin => {
                let provider = snapshot.host.as_ref().and_then(HostCapture::request_provider).ok_or_else(|| unsupported("model"))?;
                CompatibleProvider::Plugin(Box::new(PluginConfig::capture(&source, &budget, id, "model", provider)?))
            }
        };
        let plugin = match &provider {
            CompatibleProvider::Plugin(config) => Some(config.as_ref()),
            _ => None,
        };
        let first_system = first_system_only(id, &source, plugin, &budget)?;
        Ok(Some(CapturedProvider { provider, base_label, first_system }))
    }
}

pub(super) fn text_fields(profile: Profile) -> Vec<&'static str> {
    match profile {
        Profile::TextTemplate(TextModel::Kobold) => [kobold::FIELDS, &chat_template::FIELDS].concat(),
        // `db.username` is the selected persona's name.
        Profile::TextTemplate(model) => {
            let fields = if model == TextModel::Horde { horde::FIELDS } else { ooba::FIELDS };
            [fields, &chat_template::FIELDS, &["personas", "selectedPersona"]].concat()
        }
        Profile::NovelAi => novelai::FIELDS.to_vec(),
        Profile::LegacyInstruct => legacy_instruct::FIELDS.to_vec(),
        Profile::Echo => echo_transport::FIELDS.to_vec(),
        Profile::Cohere => cohere::FIELDS.to_vec(),
        _ => unreachable!("not a text profile"),
    }
}

// A caller's arguments can differ from the stored values in the same request (legacy Ooba).
pub(super) struct TextOptions {
    pub(super) mode: &'static str,
    pub(super) max_tokens: Option<f64>,
    pub(super) temperature: Option<f64>,
}

fn text_names(snapshot: &PreparationSnapshot, budget: &Budget) -> Result<super::prepare::Names, PreparationError> {
    super::prepare::names(snapshot, &super::inputs::effective_settings(snapshot)?, budget)
}

pub(super) fn text_config_in_mode(profile: Profile, source: &dyn Source, snapshot: &PreparationSnapshot, mode: &'static str,
    max_tokens: Option<f64>, temperature: Option<f64>, budget: &Budget) -> Result<CompatibleProvider, BuildError> {
    // Unlike a main send, an auxiliary call has no later preparation step to supply the template's names.
    let names = if matches!(profile, Profile::NovelAi | Profile::TextTemplate(_)) {
        Some(text_names(snapshot, budget).map_err(|_| BuildError::Unsupported("requestBudget"))?)
    } else { None };
    text_config(profile, source, snapshot, TextOptions { mode, max_tokens, temperature }, names, budget)
}

fn text_config(profile: Profile, source: &dyn Source, snapshot: &PreparationSnapshot, options: TextOptions,
    names: Option<super::prepare::Names>, budget: &Budget) -> Result<CompatibleProvider, BuildError> {
    let retry_count = snapshot.root["requestRetrys"].as_f64().unwrap_or(2.0) as u32;
    Ok(match profile {
        Profile::TextTemplate(model) => {
            let family = match model {
                TextModel::Horde => Family::Horde(horde::project(source, budget)?),
                TextModel::Kobold => Family::Kobold(kobold::project_in_mode(source, &Text::from_str(options.mode, budget)?, budget)?),
                TextModel::Ooba | TextModel::Mancer => Family::Ooba(ooba::project(source, budget)?),
            };
            let mut template = ChatTemplate::capture(source, snapshot.host.as_ref(), budget)?;
            if let Some(names) = names {
                let character = (!snapshot.history.character["name"].is_null()).then_some(names.character_name);
                template.set_names(character, names.user_name);
            }
            let config = TextTemplateConfig::new(family, template, options, retry_count);
            config.check(budget)?;
            CompatibleProvider::TextTemplate(Box::new(config))
        }
        Profile::NovelAi => {
            let projected = novelai::project(source, budget)?;
            let names = names.expect("NovelAI captures the names used for reply cleanup");
            let config = NovelAiConfig::new(projected, options, retry_count, names.character_name, names.user_name);
            config.check(budget)?;
            CompatibleProvider::NovelAi(Box::new(config))
        }
        Profile::LegacyInstruct => {
            let config = LegacyInstructConfig::new(legacy_instruct::project(source, budget)?, options, retry_count);
            config.check(budget)?;
            CompatibleProvider::LegacyInstruct(Box::new(config))
        }
        Profile::Echo => CompatibleProvider::Echo(Box::new(EchoConfig::capture(source, budget)?)),
        Profile::Cohere => {
            let projected = cohere::project(source, &Text::from_str(options.mode, budget)?, budget)?;
            CompatibleProvider::Cohere(Box::new(CohereConfig::new(projected, retry_count)))
        }
        _ => unreachable!("not a text profile"),
    })
}

#[cfg(test)]
fn route_tokenizer(model: &Value, root: &Value, budget: &Budget) -> Result<TokenizerId, PreparationError> {
    select_tokenizer(model, root, None, budget)
}

fn select_tokenizer(model: &Value, root: &Value, provider: Option<&PluginProvider>, budget: &Budget)
    -> Result<TokenizerId, PreparationError>
{
    let model = model.as_str().ok_or_else(|| unsupported("model"))?;
    let descriptor = custom_model(model, root).or_else(|| provider.and_then(|provider| provider.model_for(model)));
    let invalid = |_| unsupported("requestBudget");
    let model = Text::from_str(model, budget).map_err(invalid)?;
    let model_tokenizer = match descriptor {
        Some(meta) => meta["tokenizer"].as_f64().unwrap_or_default(),
        None => f64::from(catalog::model_tokenizer(&model).ok_or_else(|| unsupported("model"))?),
    };
    let option = provider.and_then(|provider| provider.tokenizer.as_deref())
        .map(|name| Text::from_str(name, budget)).transpose().map_err(invalid)?;
    let plugin = provider.map(|provider| id::PluginOptions {
        tokenizer: option.as_ref(), tokenizer_function: provider.tokenizer_function,
    });
    let custom_tokenizer = root["customTokenizer"].as_str().filter(|_| model.equals_ascii(b"openrouter") || model.equals_ascii(b"reverse_proxy"))
        .map(|name| Text::from_str(name, budget)).transpose().map_err(invalid)?;
    let settings = TokenizerSettings { ai_model: &model, custom_tokenizer: custom_tokenizer.as_ref(),
        google_claude_tokenizing: false, model_tokenizer: ModelTokenizer::from_number(model_tokenizer), plugin };
    match id::select(&settings) {
        Ok(id) if crate::native_tokenizer::GenerationCounter::counts(id) => Ok(id),
        _ => Err(unsupported("tokenizer")),
    }
}

pub(super) fn snapshot_counter(snapshot: &PreparationSnapshot, budget: &Budget)
    -> Result<crate::native_tokenizer::GenerationCounter, PreparationError>
{
    let provider = snapshot.host.as_ref().and_then(HostCapture::provider);
    let id = select_tokenizer(&snapshot.preset["aiModel"], &snapshot.root, provider, budget)?;
    crate::native_tokenizer::GenerationCounter::resolve(id).map_err(|_| unsupported("tokenizerModel"))
}

#[cfg(test)]
pub(super) fn route_counter(model: &Value, root: &Value, budget: &Budget)
    -> Result<crate::native_tokenizer::GenerationCounter, PreparationError>
{
    let id = route_tokenizer(model, root, budget)?;
    crate::native_tokenizer::GenerationCounter::resolve(id).map_err(|_| unsupported("tokenizerModel"))
}

// `db.google?.accessToken`: absent when `google` is not an object or has no key.
fn google_access_token(db: &Value) -> Option<&Value> { db.get("google").and_then(|google| google.get("accessToken")) }

struct NoFields;
impl Source for NoFields {
    fn get(&self, _: &str) -> Option<&Ir> { None }
    fn default(&self, _: &str) -> Option<&Ir> { None }
}

/// `tokenizeGoogleCloud` uses the device's Google service even when a custom model selects this tokenizer.
/// Its answers are kept for the session, as TypeScript keeps its count cache.
pub(super) fn google_count(snapshot: &PreparationSnapshot, db: &Value, budget: &Budget) -> Result<Option<GoogleCloud>, PreparationError> {
    google_count_for(&snapshot.preset["aiModel"], db, snapshot.host.as_ref().and_then(HostCapture::provider), budget)
}

fn google_count_for(model: &Value, db: &Value, provider: Option<&PluginProvider>, budget: &Budget)
    -> Result<Option<GoogleCloud>, PreparationError> {
    static MEMO: OnceLock<GoogleCloudMemo> = OnceLock::new();
    if !truth(&db["googleClaudeTokenizing"]) { return Ok(None); }
    let Some(name) = model.as_str() else { return Ok(None) };
    let invalid = |_| unsupported("requestBudget");
    let internal_id = if let Some(record) = custom_model(name, db) {
        if ModelTokenizer::from_number(record["tokenizer"].as_f64().unwrap_or_default()) != ModelTokenizer::GoogleCloud { return Ok(None); }
        Text::from_str(record["internalId"].as_str().unwrap_or(""), budget).map_err(invalid)?
    } else if let Some(meta) = provider.and_then(|p| p.model_for(name)) {
        if ModelTokenizer::from_number(meta["tokenizer"].as_f64().unwrap_or_default()) != ModelTokenizer::GoogleCloud { return Ok(None); }
        Text::from_str(meta["internalID"].as_str().unwrap_or(name), budget).map_err(invalid)?
    } else if catalog::is_direct_gemini(name) {
        let model = Text::from_str(name, budget).map_err(invalid)?;
        let tokenizer = catalog::model_tokenizer(&model).ok_or_else(|| unsupported("model"))?;
        if ModelTokenizer::from_number(f64::from(tokenizer)) != ModelTokenizer::GoogleCloud { return Ok(None); }
        catalog::describe(&model, &NoFields, budget).map_err(build_error)?.internal_id.ok_or_else(|| unsupported("model"))?
    } else { return Ok(None) };
    let access_token = match google_access_token(db) {
        None => None,
        Some(Value::String(token)) => Some(Text::from_str(token, budget).map_err(invalid)?),
        Some(_) => return Err(unsupported("tokenizer")),
    };
    Ok(Some(GoogleCloud { internal_id, access_token, memo: MEMO.get_or_init(GoogleCloudMemo::new).clone() }))
}

#[cfg(test)]
#[test]
fn the_anthropic_catalog_capture_selects_direct_messages_and_bedrock_claude_models() {
    let catalog: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/providers/anthropic/catalog.expected.json")).unwrap();
    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    let entries = catalog["cases"][0]["result"]["entries"].as_array().unwrap();
    for entry in entries {
        let record = &entry["record"];
        let preset = serde_json::json!({"aiModel":record["id"]});
        if record["provider"] == 1 && (record["format"] == 2 || record["format"] == 3)
            || record["provider"] == 11 && record["format"] == 17 {
            assert!(matches!(Profile::select(&preset, &Value::Null), Ok(Profile::Anthropic)), "{}", record["id"]);
            assert_eq!(route_tokenizer(&preset["aiModel"], &Value::Null, &budget).unwrap(), TokenizerId::Claude);
        } else {
            assert!(!matches!(Profile::select(&preset, &Value::Null), Ok(Profile::Anthropic)), "{}", record["id"]);
        }
    }
}

#[cfg(test)]
#[test]
fn the_google_catalog_capture_selects_stock_models_and_the_custom_gemini_format() {
    let catalog: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/providers/google/catalog.expected.json")).unwrap();
    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    let result = &catalog["cases"][0]["result"];
    let entries = result["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 49);
    let mut vertex_count = 0;
    for entry in entries {
        let base = entry["record"]["id"].as_str().unwrap();
        let image = entry["record"]["flags"].as_array().unwrap().contains(&serde_json::json!(1)); // LLMFlags.hasImageOutput
        for (id, vertex) in [(base.to_owned(), false), (format!("{base}-vertex"), true)] {
            let preset = serde_json::json!({"aiModel":id});
            let selected = Profile::select(&preset, &Value::Null);
            if vertex && image {
                assert!(matches!(selected, Err(error) if error == unsupported("model")), "{id}");
                continue;
            }
            assert!(matches!(selected, Ok(Profile::Gemini)), "{id}");
            assert_eq!(route_tokenizer(&preset["aiModel"], &Value::Null, &budget).unwrap(), TokenizerId::Gemma, "{id}");
            if vertex { vertex_count += 1; }
        }
    }
    assert_eq!(vertex_count, 43);
    for base in result["refused"].as_array().unwrap().iter().map(|id| id.as_str().unwrap()) {
        for id in [base.to_owned(), format!("{base}-vertex")] {
            assert!(matches!(Profile::select(&serde_json::json!({"aiModel":id}), &Value::Null), Err(error) if error == unsupported("model")), "{id}");
        }
    }
    for (format, gemini) in [(serde_json::json!(5), true), (serde_json::json!(6), false), (serde_json::json!("5"), false)] {
        let selected = Profile::select(&serde_json::json!({"aiModel":"reverse_proxy","customAPIFormat":format}), &Value::Null);
        assert_eq!(matches!(selected, Ok(Profile::Gemini)), gemini, "{format}");
    }
}

#[cfg(test)]
#[test]
fn plugin_profile_uses_the_effective_provider_for_metadata_and_counts() {
    use super::cbs::{processor, Draws};
    use crate::persistent_store::generation::preparation_tests::{database, stored};
    use risunest_ir::stage::TextContext;
    use serde_json::json;

    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    let id = "pluginmodel:::fixture";
    let card = database(&json!({"preset":{"aiModel":id, "currentPluginProvider":"other", "enableCustomFlags":true, "customFlags":[]}}));
    let (_directory, mut store, mut intent) = stored(&card);
    let mut host = HostCapture::new(Vec::new(), 0);
    host.plugins = Some(serde_json::from_value(json!({
        "settled":true,"editProcess":0,"editOutput":0,"replacerBeforeRequest":0,"replacerAfterRequest":0,
        "chatOutput":0,"bodyIntercepters":0,
        "provider":{"name":"fixture","registered":true,"tokenizer":"custom","tokenizerFunction":false,
            "model":{"id":id,"name":"Fixture","shortName":"F","fullName":"Synthetic","internalID":"fixture-v2",
                "provider":4,"format":12,"flags":[0,6],"parameters":["temperature"],"tokenizer":10}}
    })).unwrap());
    assert!(host.needs_exchange(true));
    host.plugins.as_mut().unwrap().replacer_after_request = 1;
    assert!(host.has_after_request(true));
    intent.host = Some(host);
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let host = snapshot.host.as_ref().unwrap();
    let profile = Profile::select_for(&snapshot.preset, &snapshot.root, Some(host)).unwrap();
    assert!(profile == Profile::Plugin);
    assert!(!profile.uses_body_interceptors());
    assert_eq!(profile.check_streaming(SendMode::Ordinary, &snapshot.root, true), Ok(false));
    assert_eq!(select_tokenizer(&json!(id), &snapshot.root, host.provider(), &budget), Ok(TokenizerId::Gemma));
    let google = google_count(&snapshot, &json!({"googleClaudeTokenizing":true}), &budget).unwrap().unwrap();
    assert_eq!(google.internal_id.as_unicode(), Some("fixture-v2"));
    let input = super::prepare::prompt_input(&snapshot, &budget).unwrap();
    let mut cbs = processor(&input, &budget, &Draws::Fresh, Some(host)).unwrap();
    let source = Text::from_str("{{metadata::modelName}}/{{metadata::modelinternalid}}/{{metadata::modeltokenizer}}", &budget).unwrap();
    let output = cbs.process(&source, &TextContext::default(), &budget).unwrap();
    assert_eq!(output.text.as_unicode(), Some("Fixture/fixture-v2/10"));

    let mut host = host.clone();
    fn provider(host: &mut HostCapture) -> &mut PluginProvider { host.plugins.as_mut().unwrap().provider.as_mut().unwrap() }
    provider(&mut host).registered = false;
    assert!(matches!(Profile::select_for(&snapshot.preset, &snapshot.root, Some(&host)), Err(error) if error == unsupported("model")));
    let legacy = json!({"aiModel":"custom","currentPluginProvider":"fixture"});
    assert!(matches!(Profile::select_for(&legacy, &snapshot.root, Some(&host)), Ok(Profile::Plugin)));
    provider(&mut host).registered = true;
    provider(&mut host).tokenizer_function = true;
    assert!(matches!(Profile::select_for(&legacy, &snapshot.root, Some(&host)), Err(error) if error == unsupported("tokenizer")));
}

#[cfg(test)]
#[test]
fn separate_plugin_request_uses_the_reply_label_and_base_counts() {
    use crate::persistent_store::generation::preparation_tests::{database, stored};
    use serde_json::json;

    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    let target = "pluginmodel:::answer";
    for (base, internal) in [("gemini-2.5-flash-vertex", "gemini-2.5-flash"), ("pluginmodel:::prompt", "fixture-v2")] {
        let card = database(&json!({"root":{"googleClaudeTokenizing":true},
            "preset":{"aiModel":base,"seperateModelsForAxModels":true,"seperateModels":{"model":target}}}));
        let (_directory, mut store, mut intent) = stored(&card);
        let mut host = HostCapture::new(Vec::new(), 0);
        let provider = base.starts_with("pluginmodel:::").then(|| json!({"name":"prompt","registered":true,
            "model":{"id":base,"internalID":internal,"tokenizer":10}}));
        host.plugins = Some(serde_json::from_value(json!({
            "settled":true,"editProcess":0,"editOutput":0,"replacerBeforeRequest":0,"replacerAfterRequest":0,
            "chatOutput":0,"bodyIntercepters":0,"provider":provider,
            "requestProvider":{"name":"answer","registered":true,"model":{"id":target,"flags":[6]}}
        })).unwrap());
        intent.host = Some(host);
        let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
        let profile = Profile::select_for(&snapshot.preset, &snapshot.root, snapshot.host.as_ref()).unwrap();
        let CapturedProvider { provider: CompatibleProvider::Plugin(config), base_label: label, .. } = profile.capture_provider(&snapshot).unwrap().unwrap()
            else { panic!("{base}: expected a plugin request") };
        assert_eq!(config.model_label(), target);
        assert!(label.is_none(), "{base}: plugin reply must select its own model");
        let db = super::inputs::effective_settings(&snapshot).unwrap();
        let count = google_count(&snapshot, &db, &budget).unwrap().unwrap();
        assert_eq!(count.internal_id.as_unicode(), Some(internal));
        let reply = Text::from_str("Reply from the separate plugin", &budget).unwrap();
        assert!(matches!(super::output_count::request(&snapshot, reply, &budget), Ok(Some(_))), "{base}");
    }
}

#[cfg(test)]
#[test]
fn plugin_profile_legacy_tokenizer_options_count_custom_without_a_callback() {
    use crate::persistent_store::generation::preparation_tests::{database, stored};
    use serde_json::json;

    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    let card = database(&json!({"root":{"googleClaudeTokenizing":false},"character":{"supaMemory":false},
        "preset":{"aiModel":"custom","currentPluginProvider":"fixture","maxContext":4000}}));
    let (_directory, mut store, mut intent) = stored(&card);
    let mut host = HostCapture::new(Vec::new(), 0);
    let mut provider = PluginProvider { name: "fixture".into(), registered: true, tokenizer_function: false, tokenizer: None, model: None };
    for (option, expected) in [
        (None, TokenizerId::O200kBase), (Some(""), TokenizerId::Cl100kBase),
        (Some("cl100k_base"), TokenizerId::Cl100kBase), (Some("claude"), TokenizerId::Claude),
        (Some("unknown"), TokenizerId::O200kBase), (Some("custom"), TokenizerId::PluginMissing),
    ] {
        provider.tokenizer = option.map(String::from);
        assert_eq!(select_tokenizer(&json!("custom"), &Value::Null, Some(&provider), &budget), Ok(expected), "{option:?}");
    }
    host.plugins = Some(super::cbs::PluginCapture { settled: true, provider: Some(provider), ..Default::default() });
    intent.host = Some(host);
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let counter = snapshot_counter(&snapshot, &budget).unwrap();
    for input in ["", "Many tokens still count as one"] {
        let text = Text::from_str(input, &budget).unwrap();
        assert_eq!(counter.evaluate(&text, &budget, true).unwrap(), 1);
    }
    let (_, window, _) = super::service::history_window_selector(&snapshot, 10, 1.0).unwrap().unwrap();
    let row = "生成言語のためのテストを続けます。";
    let expected = risunest_tokenizer::tiktoken::Encoding::O200kBase.count(row).unwrap();
    assert!(expected > 1);
    assert_eq!(window.evaluate(&Text::from_str(row, &budget).unwrap(), &budget, true).unwrap() as usize, expected);
}

#[cfg(test)]
#[test]
fn plugin_profile_checks_streamed_memory_before_reserving_even_when_streaming_is_off() {
    use super::service::{self, GenerationError};
    use crate::persistent_store::generation::preparation_tests::{database, stored};
    use serde_json::json;

    for hanurai in [true, false] {
        let card = database(&json!({"root":{"useStreaming":false,"hypaModel":"MiniLM","hanuraiEnable":hanurai,"hypav2":!hanurai},
            "character":{"supaMemory":true},"preset":{"aiModel":"custom","currentPluginProvider":"fixture","subModel":"ollama-hosted"}}));
        let (_directory, mut store, mut intent) = stored(&card);
        let mut host = HostCapture::new(vec![(0, 0)], 8_640_000_000_000_000);
        host.local_mini_lm = true;
        let provider = PluginProvider { name: "fixture".into(), registered: true, tokenizer_function: false, tokenizer: None, model: None };
        host.plugins = Some(super::cbs::PluginCapture { settled: true, provider: Some(provider), ..Default::default() });
        intent.host = Some(host);
        assert!(matches!(service::reserve_ollama(&mut store, &intent),
            Err(GenerationError::Preparation(error)) if error == unsupported("memory-local-embedding")), "Hanurai: {hanurai}");
        assert!(service::active_generations(&store).unwrap().is_empty());
    }
}

#[cfg(test)]
#[test]
fn openrouter_respects_native_custom_tokenizer_choices() {
    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    let model = serde_json::json!("openrouter");
    for (choice, expected) in [
        (None, Ok(TokenizerId::O200kBase)),
        (Some("tik"), Ok(TokenizerId::O200kBase)),
        (Some("claude"), Ok(TokenizerId::Claude)),
        (Some("gemma"), Ok(TokenizerId::Gemma)),
        (Some("mistral"), Ok(TokenizerId::Mistral)),
        (Some("custom"), Ok(TokenizerId::O200kBase)),
    ] {
        assert_eq!(route_tokenizer(&model, &serde_json::json!({"customTokenizer":choice}), &budget), expected, "{choice:?}");
    }
}

// Each `customTokenizer` name `encode` reads on reverse_proxy and OpenRouter counts a Send with its bundled model, as
// the TS recording of `tokenizeWebTokenizers` counts the same text.
#[cfg(test)]
#[test]
fn custom_tokenizers_count_sends_as_the_typescript_web_tokenizers() {
    use crate::native_tokenizer::tests::{public_asset, with_generation_assets};

    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    let read = |name: &str| -> Value {
        let path = format!("{}/../tests/fixtures/rust-core/tokenizer/web-encode.{name}.json", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    };
    let (cases, expected) = (read("cases"), read("expected"));
    let find = |rows: &Value, id: &str| rows["cases"].as_array().unwrap().iter().find(|row| row["id"] == id).unwrap().clone();
    with_generation_assets(public_asset, || {
        for (name, tokenizer) in [
            ("mistral", TokenizerId::Mistral), ("llama", TokenizerId::Llama), ("novelai", TokenizerId::NovelAi),
            ("novellist", TokenizerId::NovelList), ("cohere", TokenizerId::Cohere), ("llama3", TokenizerId::Llama3),
            ("glm4", TokenizerId::Glm4), ("glm5", TokenizerId::Glm5), ("gemma", TokenizerId::Gemma),
            ("deepseek", TokenizerId::DeepSeek), ("deepseek-v4", TokenizerId::DeepSeekV4),
        ] {
            for model in ["reverse_proxy", "openrouter"] {
                let model = serde_json::json!(model);
                assert_eq!(route_tokenizer(&model, &serde_json::json!({"customTokenizer":name}), &budget), Ok(tokenizer), "{model} {name}");
                let counter = route_counter(&model, &serde_json::json!({"customTokenizer":name}), &budget).unwrap();
                // No two of the families from Mistral to GLM5 give the same counts for both texts.
                for case in ["nfkc-compatibility", "devanagari"] {
                    let id = format!("{name}:{case}");
                    let text = Text::from_str(find(&cases, &id)["input"].as_str().unwrap(), &budget).unwrap();
                    let recorded = find(&expected, &id)["result"]["ids"].as_array().unwrap().len();
                    assert_eq!(counter.evaluate(&text, &budget, true).unwrap() as usize, recorded, "{model} {id}");
                }
            }
        }
    });
}

#[cfg(test)]
#[test]
fn vertex_counts_use_the_base_model_and_the_google_count_key() {
    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    let id = serde_json::json!("gemini-2.5-flash-vertex");
    let db = serde_json::json!({"googleClaudeTokenizing":true,"google":{"accessToken":"count-key"},"vertexAccessToken":"send-token"});
    let count = google_count_for(&id, &db, None, &budget).unwrap().unwrap();
    assert_eq!(count.internal_id.as_unicode(), Some("gemini-2.5-flash"));
    assert_eq!(count.access_token.unwrap().as_unicode(), Some("count-key"));
}

#[cfg(test)]
#[test]
fn custom_model_uses_its_tokenizer_and_separate_google_count_service() {
    use crate::persistent_store::generation::preparation_tests::{database, stored};

    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    let id = serde_json::json!("xcustom:::tokenized");
    let mut db = serde_json::json!({"customTokenizer":"claude","customModels":[
        {"id":"xcustom:::other","tokenizer":3},
        {"id":id,"internalId":"synthetic","key":"custom-key","tokenizer":2}],
        "googleClaudeTokenizing":true,"google":{"accessToken":"count-key"}});
    assert_eq!(route_tokenizer(&id, &db, &budget), Ok(TokenizerId::O200kBase));
    assert!(google_count_for(&id, &db, None, &budget).unwrap().is_none());
    db["customModels"][1]["tokenizer"] = serde_json::json!(10);
    let count = google_count_for(&id, &db, None, &budget).unwrap().unwrap();
    assert_eq!(count.internal_id.as_unicode(), Some("synthetic"));
    assert_eq!(count.access_token.unwrap().as_unicode(), Some("count-key"));

    let card = database(&serde_json::json!({"root":db, "preset":{"aiModel":id}}));
    let (_directory, mut store, intent) = stored(&card);
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let reply = Text::from_str("A new custom model reply", &budget).unwrap();
    assert!(matches!(super::output_count::request(&snapshot, reply, &budget), Ok(Some(_))));
}

#[cfg(test)]
#[test]
fn nanogpt_resolves_cl100k_with_custom_tokenizer_configured() {
    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    let model = serde_json::json!("nanogpt");
    for choice in [None, Some("tik"), Some("claude")] {
        assert_eq!(route_tokenizer(&model, &serde_json::json!({"customTokenizer":choice}), &budget), Ok(TokenizerId::Cl100kBase), "{choice:?}");
    }
}

#[cfg(test)]
#[test]
fn deepseek_stock_models_use_shipped_generation_counters() {
    use crate::native_tokenizer::tests::{public_asset, with_generation_assets};

    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    let text = Text::from_str("First question. 한국어 처리와 일본어文章の分割を確かめます。 Quote this marker: <｜title｜>.", &budget).unwrap();
    with_generation_assets(public_asset, || {
        // DeepInfra models count with the legacy DeepSeek tokenizer.
        for (model, tokens) in [("deepseek-v4-pro", 25), ("deepseek-v4-flash", 25),
            ("deepseek-chat", 27), ("deepseek-reasoner", 27), ("deepinfra_deepseek-ai/DeepSeek-V3", 27),
            ("deepinfra_google/gemma-2-9b-it", 27)] {
            assert!(matches!(Profile::select(&serde_json::json!({"aiModel": model}), &Value::Null), Ok(Profile::OpenAiCompatible)), "{model}");
            let counter = route_counter(&serde_json::json!(model), &serde_json::json!({"customTokenizer":"tik"}), &budget).unwrap();
            assert_eq!(counter.evaluate(&text, &budget, true).unwrap(), tokens, "{model}");
        }
    });
}

#[cfg(test)]
#[test]
fn mistral_routes_send_buffered_whatever_the_streaming_setting() {
    for id in ["mistral-small-latest", "mistral-medium-latest", "mistral-large-2411", "open-mistral-nemo", "mistral-large-latest"] {
        assert!(matches!(Profile::select(&serde_json::json!({"aiModel":id}), &Value::Null), Ok(Profile::Mistral)), "{id}");
    }
    assert!(matches!(Profile::select(&serde_json::json!({"aiModel":"reverse_proxy","customAPIFormat":4}), &Value::Null), Ok(Profile::Mistral)));
    assert!(matches!(Profile::select(&serde_json::json!({"aiModel":"mistral-tiny"}), &Value::Null), Err(_)));
    let streamed = serde_json::json!({"useStreaming": true});
    assert_eq!(Profile::Mistral.check_streaming(SendMode::Ordinary, &streamed, true), Ok(false));
    assert_eq!(Profile::Mistral.check_streaming(SendMode::Continue { used_continue_tokens: 0 }, &streamed, false),
        Err(unsupported("sendMode.continue")));
}

#[cfg(test)]
#[test]
fn novelai_novellist_legacy_instruct_and_echo_send_buffered_without_continue() {
    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    let streamed = serde_json::json!({"useStreaming": true});
    for (id, profile, tokenizer) in [("novelai", Profile::NovelAi, TokenizerId::NovelAi), ("novelai_kayra", Profile::NovelAi, TokenizerId::NovelAi),
        ("novellist", Profile::NovelList, TokenizerId::NovelList), ("novellist_damsel", Profile::NovelList, TokenizerId::NovelList),
        ("instructgpt35", Profile::LegacyInstruct, TokenizerId::Cl100kBase), ("echo_model", Profile::Echo, TokenizerId::Cl100kBase)] {
        assert!(matches!(Profile::select(&serde_json::json!({"aiModel":id}), &Value::Null), Ok(selected) if selected == profile), "{id}");
        assert_eq!(route_tokenizer(&serde_json::json!(id), &serde_json::json!({"customTokenizer":"tik"}), &budget), Ok(tokenizer), "{id}");
        assert_eq!(profile.check_streaming(SendMode::Ordinary, &streamed, true), Ok(false), "{id}");
        assert_eq!(profile.check_streaming(SendMode::Ordinary, &streamed, false), Ok(false), "{id}");
        assert_eq!(profile.check_streaming(SendMode::Continue { used_continue_tokens: 0 }, &streamed, true),
            Err(unsupported("sendMode.continue")), "{id}");
    }
    for id in ["novelai_clio", "novellist_unknown", "instructgpt35-response-api", "echo"] {
        assert!(matches!(Profile::select(&serde_json::json!({"aiModel":id}), &Value::Null), Err(_)), "{id}");
    }
}

#[cfg(test)]
#[test]
fn mistral_routes_count_with_the_mistral_model() {
    use crate::native_tokenizer::tests::{public_asset, with_generation_assets};

    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    // A direct model counts with its catalog tokenizer whatever `customTokenizer` says.
    let direct = ["mistral-small-latest", "mistral-medium-latest", "mistral-large-2411", "open-mistral-nemo", "mistral-large-latest"];
    for model in direct {
        assert_eq!(route_tokenizer(&serde_json::json!(model), &serde_json::json!({"customTokenizer":"tik"}), &budget), Ok(TokenizerId::Mistral), "{model}");
    }

    // Token counts of the TypeScript `web-tokenizers` Mistral SentencePiece model.
    let cases: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/tokenizer/web-encode.cases.json")).unwrap();
    let expected: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/tokenizer/web-encode.expected.json")).unwrap();
    let counts: Vec<(&str, usize)> = ["mistral:ascii-word", "mistral:korean", "mistral:japanese", "mistral:source-code", "mistral:synthetic-chat-segment"]
        .into_iter().map(|id| {
            let input = cases["cases"].as_array().unwrap().iter().find(|case| case["id"] == id).unwrap()["input"].as_str().unwrap();
            let ids = &expected["cases"].as_array().unwrap().iter().find(|case| case["id"] == id).unwrap()["result"]["ids"];
            (input, ids.as_array().unwrap().len())
        }).collect();
    with_generation_assets(public_asset, || {
        for model in direct {
            let counter = route_counter(&serde_json::json!(model), &serde_json::json!({"customTokenizer":"tik"}), &budget).unwrap();
            for (input, tokens) in &counts {
                let text = Text::from_str(input, &budget).unwrap();
                assert_eq!(counter.evaluate(&text, &budget, true).unwrap() as usize, *tokens, "{model}: {input}");
            }
        }
    });
}

#[cfg(test)]
const COHERE_MODELS: [&str; 6] = ["cohere-command-r", "cohere-command-r-plus", "cohere-command-r-08-2024", "cohere-command-r-03-2024",
    "cohere-command-r-plus-08-2024", "cohere-command-r-plus-04-2024"];

#[cfg(test)]
#[test]
fn cohere_routes_send_buffered_whatever_the_streaming_setting() {
    for id in COHERE_MODELS {
        assert!(matches!(Profile::select(&serde_json::json!({"aiModel":id}), &Value::Null), Ok(Profile::Cohere)), "{id}");
    }
    assert!(matches!(Profile::select(&serde_json::json!({"aiModel":"reverse_proxy","customAPIFormat":8}), &Value::Null), Ok(Profile::Cohere)));
    for preset in [serde_json::json!({"aiModel":"command-r"}), serde_json::json!({"aiModel":"cohere-command-a"}),
        serde_json::json!({"aiModel":"reverse_proxy","customAPIFormat":7})] {
        assert!(Profile::select(&preset, &Value::Null).is_err(), "{preset}");
    }
    let streamed = serde_json::json!({"useStreaming": true});
    assert_eq!(Profile::Cohere.check_streaming(SendMode::Ordinary, &streamed, true), Ok(false));
    assert_eq!(Profile::Cohere.check_streaming(SendMode::Ordinary, &streamed, false), Ok(false));
    assert_eq!(Profile::Cohere.check_streaming(SendMode::Continue { used_continue_tokens: 0 }, &streamed, true),
        Err(unsupported("sendMode.continue")));
}

#[cfg(test)]
#[test]
fn cohere_routes_count_with_the_cohere_model() {
    use crate::native_tokenizer::tests::{public_asset, with_generation_assets};

    let budget = Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap();
    // A direct model counts with its catalog tokenizer whatever `customTokenizer` says.
    for model in COHERE_MODELS {
        assert_eq!(route_tokenizer(&serde_json::json!(model), &serde_json::json!({"customTokenizer":"tik"}), &budget), Ok(TokenizerId::Cohere), "{model}");
    }

    // Token counts of the TypeScript `web-tokenizers` Cohere model.
    let cases: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/tokenizer/web-encode.cases.json")).unwrap();
    let expected: Value = serde_json::from_str(include_str!("../../../tests/fixtures/rust-core/tokenizer/web-encode.expected.json")).unwrap();
    let counts: Vec<(&str, usize)> = ["cohere:ascii-word", "cohere:source-code", "cohere:json", "cohere:markdown", "cohere:url"]
        .into_iter().map(|id| {
            let input = cases["cases"].as_array().unwrap().iter().find(|case| case["id"] == id).unwrap()["input"].as_str().unwrap();
            let ids = &expected["cases"].as_array().unwrap().iter().find(|case| case["id"] == id).unwrap()["result"]["ids"];
            (input, ids.as_array().unwrap().len())
        }).collect();
    with_generation_assets(public_asset, || {
        for model in COHERE_MODELS {
            let counter = route_counter(&serde_json::json!(model), &serde_json::json!({"customTokenizer":"tik"}), &budget).unwrap();
            for (input, tokens) in &counts {
                let text = Text::from_str(input, &budget).unwrap();
                assert_eq!(counter.evaluate(&text, &budget, true).unwrap() as usize, *tokens, "{model}: {input}");
            }
        }
    });
}

pub(super) fn request_fields(snapshot: &PreparationSnapshot, id: &str, fields: &[&'static str]) -> Vec<&'static str> {
    let mut selected = fields.to_vec();
    if id.starts_with("xcustom:::") || snapshot.preset["aiModel"].as_str().is_some_and(|base| base.starts_with("xcustom:::")) {
        selected.push("customModels");
    }
    selected
}

pub(super) struct ProviderRecords { root: Ir, preset: Ir }

impl ProviderRecords {
    pub(super) fn capture(snapshot: &PreparationSnapshot, fields: &[&str], budget: &Budget) -> Result<Self, PreparationError> {
        let limit = |_| unsupported("requestBudget");
        Ok(Self {
            root: provider_record(&snapshot.root, false, fields, budget).map_err(limit)?,
            preset: provider_record(&snapshot.preset, true, fields, budget).map_err(limit)?,
        })
    }

    pub(super) fn settings(&self, budget: &Budget) -> Result<Settings<'_>, PreparationError> {
        let root = Root::new(&self.root).map_err(|_| unsupported("requestBudget"))?;
        let preset = Preset::new(&self.preset).map_err(|_| unsupported("requestBudget"))?;
        Settings::derive(root, Some(preset), budget).map_err(|_| unsupported("requestBudget"))
    }
}

// The catalog and projector read only a small list of resolved settings. Keep failures budgeted while
// collecting those values, before the projector's infallible lookup interface is used.
pub(super) struct ProviderSource<'a> {
    settings: Vec<(&'static str, &'a Ir)>,
    defaults: Ir,
    ai_model: Option<Ir>,
    main_plugin_flags: Option<Vec<LlmFlag>>,
    max_tokens: Option<Ir>,
}

impl<'a> ProviderSource<'a> {
    pub(super) fn new(settings: &'a Settings<'_>, fields: &[&'static str], budget: &Budget)
        -> Result<Self, risunest_ir::stage::StageError>
    {
        let mut values = Vec::with_capacity(fields.len());
        for &name in fields {
            if let Some(value) = settings.get(name, budget)? { values.push((name, value)); }
        }
        Ok(Self { settings: values, defaults: Ir::Undefined, ai_model: None, main_plugin_flags: None, max_tokens: None })
    }

    pub(super) fn with_main_plugin(mut self, snapshot: &PreparationSnapshot) -> Self {
        self.main_plugin_flags = snapshot.host.as_ref().and_then(HostCapture::provider)
            .and_then(|provider| provider.model_for(snapshot.preset["aiModel"].as_str()?)).map(PluginProvider::flags);
        self
    }

    pub(super) fn for_target(mut self, profile: Profile, id: &str, max_tokens: Option<f64>, budget: &Budget) -> Result<Self, Error> {
        // OpenAI receives its target descriptor separately and reads aiModel for the base model's image support.
        if profile != Profile::OpenAiCompatible {
            self.ai_model = Some(Ir::Text(Text::from_str(id, budget)?));
        }
        self.max_tokens = max_tokens.map(Ir::Number);
        Ok(self)
    }

    pub(super) fn with_defaults(mut self, budget: &Budget) -> Result<Self, Error> {
        self.defaults = risunest_ir::parse_json(DEFAULTS, budget)?;
        Ok(self)
    }
}

impl Source for ProviderSource<'_> {
    fn main_plugin_flags(&self) -> Option<&[LlmFlag]> { self.main_plugin_flags.as_deref() }

    fn get(&self, name: &str) -> Option<&Ir> {
        match name {
            "aiModel" if self.ai_model.is_some() => return self.ai_model.as_ref(),
            "maxResponse" if self.max_tokens.is_some() => return self.max_tokens.as_ref(),
            _ => {}
        }
        let value = self.settings.iter().find(|(field, _)| *field == name).map(|(_, value)| *value);
        match name {
            "autofillRequestUrl" | "generationSeed" | "newOAIHandle" | "gptVisionQuality" | "openrouterFallback" =>
                value.filter(|value| !matches!(value, Ir::Null)).or_else(|| self.default(name)),
            _ => value,
        }
    }
    fn default(&self, name: &str) -> Option<&Ir> {
        self.defaults.object()?.iter().find(|(key, _)| key.equals_ascii(name.as_bytes())).map(|(_, value)| value)
    }
}

// Database normalization defaults used by the projector for non-mirrored fields and malformed numbers.
const DEFAULTS: &str = r#"{"autofillRequestUrl":true,"generationSeed":-1,"newOAIHandle":true,"gptVisionQuality":"low","openrouterFallback":true,"maxResponse":500,"temperature":80,"frequencyPenalty":70,"PresensePenalty":70,"top_p":1,"top_k":0,"repetition_penalty":1,"min_p":0,"top_a":0,"reasoningEffort":0,"verbosity":1}"#;

pub(super) fn build_error(error: BuildError) -> PreparationError {
    match error {
        BuildError::Unsupported(name) => unsupported(name),
        BuildError::Fail(_) | BuildError::Thrown(_) => unsupported("requestBuild"),
        BuildError::Budget(_) => unsupported("requestBudget"),
    }
}

pub(super) fn first_system_only(id: &str, source: &dyn Source, plugin: Option<&PluginConfig>, budget: &Budget)
    -> Result<bool, PreparationError> {
    if let Some(plugin) = plugin { return Ok(plugin.first_system_only()); }
    let id = Text::from_str(id, budget).map_err(|_| unsupported("requestBudget"))?;
    let model = catalog::describe(&id, source, budget).map_err(build_error)?;
    Ok(risunest_providers::common::reformat::first_system_only(&model.flags))
}

fn openai_config(id: &str, source: &ProviderSource<'_>, raw_root: &Value, budget: &Budget) -> Result<OpenAiConfig, PreparationError> {
    Ok(openai_config_in_mode(id, source, raw_root, "model", false, budget).map_err(build_error)?.with_tool_loop(tool_loop_settings(raw_root)))
}

/// Chat Completions reads these settings after database loading applies the nullish defaults.
fn tool_loop_settings(raw_root: &Value) -> ToolLoopSettings {
    let remember = &raw_root["rememberToolUsage"];
    ToolLoopSettings { remember_tool_usage: remember.is_null() || truth(remember), simplified_tool_use: truth(&raw_root["simplifiedToolUse"]),
        request_retries: raw_root["requestRetrys"].as_f64().unwrap_or(2.0) }
}

pub(super) fn openai_config_in_mode(id: &str, source: &dyn Source, raw_root: &Value, mode: &'static str, no_multi_gen: bool,
    budget: &Budget) -> Result<OpenAiConfig, BuildError> {
    let id = Text::from_str(id, budget)?;
    let model_mode = Text::from_str(mode, budget)?;
    let model = catalog::describe(&id, source, budget)?;
    let projected = if id.equals_ascii(b"ollama-cloud") {
        openai::project_ollama_cloud(source, model, &model_mode, cloud_format(raw_root) == CloudFormat::Responses, budget)?
    } else {
        openai::project(source, model, &model_mode, budget)?
    };
    let retry_count = raw_root["requestRetrys"].as_f64().unwrap_or(2.0) as u32;
    Ok(OpenAiConfig::new(projected, retry_count).with_mode(mode, no_multi_gen))
}

/// The request format `requestOllama` selects for `ollama-cloud`; it compares `db.ollamaRequestFormat` with `===`, and
/// any other value takes the Ollama format.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CloudFormat { Ollama, Anthropic, OpenAi, Responses }

fn cloud_format(root: &Value) -> CloudFormat {
    match root["ollamaRequestFormat"].as_f64() {
        Some(2.0) => CloudFormat::Anthropic,
        Some(0.0) => CloudFormat::OpenAi,
        Some(18.0) => CloudFormat::Responses,
        _ => CloudFormat::Ollama,
    }
}

/// `arg.multiGen` of a direct Chat Completions send (`db.genTime > 1 && aiModel.startsWith('gpt') && !continue`), with
/// `genTime` read as the request build reads it.
pub(super) fn multi_gen(snapshot: &PreparationSnapshot) -> bool {
    if !snapshot.request_model().as_str().is_some_and(|model| catalog::is_direct_openai_chat(model) && model.starts_with("gpt")) { return false; }
    let count = match &snapshot.root["genTime"] {
        Value::Number(count) => count.as_f64(),
        Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
        Value::String(count) => Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).ok()
            .and_then(|budget| Some(risunest_ir::num::to_number(&Text::from_str(count, &budget).ok()?, &budget).ok()?)),
        _ => None,
    };
    snapshot.mode.is_ordinary() && count.is_some_and(|count| count > 1.0)
}

#[cfg(test)]
#[test]
fn ordinary_compatible_providers_respect_the_reserved_streaming_mode() {
    let root = serde_json::json!({});
    let continuing = SendMode::Continue { used_continue_tokens: 0 };
    for profile in [Profile::OpenAiCompatible, Profile::Anthropic] {
        assert_eq!(profile.check_streaming(SendMode::Ordinary, &root, true), Ok(true));
        assert_eq!(profile.check_streaming(SendMode::Ordinary, &root, false), Ok(false));
        assert_eq!(profile.check_streaming(continuing, &root, false), Ok(false));
        assert_eq!(profile.check_streaming(continuing, &root, true), Err(unsupported("useStreaming")));
    }
}

#[cfg(test)]
#[test]
fn chat_template_models_send_one_buffered_ordinary_request() {
    let streamed = serde_json::json!({"useStreaming": true});
    let continuing = SendMode::Continue { used_continue_tokens: 0 };
    for (id, model) in [("kobold", TextModel::Kobold), ("ooba", TextModel::Ooba), ("mancer", TextModel::Mancer), ("horde:::auto", TextModel::Horde)] {
        let profile = Profile::select(&serde_json::json!({"aiModel": id}), &Value::Null).unwrap();
        assert!(profile == Profile::TextTemplate(model), "{id}");
        assert_eq!(profile.check_streaming(continuing, &serde_json::json!({}), false), Err(unsupported("sendMode.continue")), "{id}");
        let streaming = profile.check_streaming(SendMode::Ordinary, &streamed, true);
        assert_eq!(streaming, if model == TextModel::Mancer { Err(unsupported("useStreaming")) } else { Ok(false) }, "{id}");
        assert_eq!(profile.check_streaming(SendMode::Ordinary, &streamed, false), Ok(false), "{id}");
    }
}

pub(super) fn openai_stream_timeout(id: &str, source: &ProviderSource<'_>) -> Option<Duration> {
    if matches!(id, "openrouter" | "nanogpt") || catalog::is_direct_deepseek(id) || catalog::is_direct_deepinfra(id) { return None; }
    if !source.get("localNetworkMode").is_some_and(Ir::truthy) { return None; }
    let timeout = match source.get("localNetworkTimeoutSec") {
        Some(Ir::Number(seconds)) if seconds.is_finite() && *seconds > 0.0 => *seconds,
        _ => 600.0,
    };
    Some(Duration::from_millis(((timeout * 1_000.0).floor() as u64).max(1)))
}

fn anthropic_config(source: &ProviderSource<'_>, budget: &Budget) -> Result<AnthropicConfig, PreparationError> {
    anthropic_config_in_mode(source, "model", budget).map_err(build_error)
}

/// The Messages request of a call in model mode `mode`, whose `aiModel` is the model the call targets.
pub(super) fn anthropic_config_in_mode(source: &dyn Source, mode: &'static str, budget: &Budget) -> Result<AnthropicConfig, BuildError> {
    let model_mode = Text::from_str(mode, budget)?;
    let projected = if matches!(source.get("aiModel"), Some(Ir::Text(model)) if model.equals_ascii(b"ollama-cloud")) {
        anthropic::project_ollama_cloud_in_mode(source, &model_mode, budget)?
    } else {
        anthropic::project_in_mode(source, &model_mode, budget)?
    };
    anthropic_config_with(projected, source, mode, budget)
}

fn anthropic_config_with(projected: anthropic::Projected, source: &dyn Source, mode: &'static str, budget: &Budget)
    -> Result<AnthropicConfig, BuildError> {
    // The Anthropic reply parser tests extractJson but reads the format from jsonSchema.
    let format = if source.get("jsonSchemaEnabled").is_some_and(Ir::truthy)
        && source.get("extractJson").is_some_and(Ir::truthy) {
        let format = source.get("jsonSchema").unwrap_or(&Ir::Undefined).stored_text(budget)
            .and_then(|format| format.map_or_else(|| Text::from_str("", budget), Ok))?;
        let units: Vec<_> = format.units().collect();
        if !supports_literal_json_extraction(&format) || risunest_cbs_experimental::cbs::parser::has_cbs_syntax(&units) {
            return Err(BuildError::Unsupported("jsonSchema"));
        }
        Some(format)
    } else { None };
    Ok(AnthropicConfig::new(projected, format).with_mode(mode))
}

/// `db.localStopStrings` as a send reads it, each entry with its `\n` unescaped; `None` when the list is falsy. A truthy
/// value that is not a list of text throws in TS at `map` or `replace`, and fails the send here.
pub(super) fn local_stop_strings(snapshot: &PreparationSnapshot, budget: &Budget) -> Result<Option<Vec<Text>>, PreparationError> {
    let fields = ["localStopStrings"];
    let records = ProviderRecords::capture(snapshot, &fields, budget)?;
    let settings = records.settings(budget)?;
    let invalid = || PreparationError::Invalid("localStopStrings".into());
    let list = match settings.get("localStopStrings", budget).map_err(|_| unsupported("requestBudget"))? {
        Some(value) if value.truthy() => value.array().ok_or_else(invalid)?,
        _ => return Ok(None),
    };
    list.iter().map(|entry| match entry {
        Ir::Text(text) => risunest_providers::ooba::unescape_stop_string(text, budget).map_err(|_| unsupported("requestBudget")),
        _ => Err(invalid()),
    }).collect::<Result<_, _>>().map(Some)
}

pub(super) fn provider_record(record: &Value, preset: bool, fields: &[&str], budget: &Budget) -> Result<Ir, Error> {
    let mut result = Ir::Object(OwnedVec::new(budget)?);
    let protection = ["disableSeperateParameterChangeOnPresetChange", "protectedPresetValues"];
    for &name in fields.iter().chain(protection.iter().take(if preset { 0 } else { protection.len() })) {
        let key = if preset {
            MIRRORS.iter().find(|(field, _)| *field == name).map(|(_, key)| *key).unwrap_or(name)
        } else { name };
        if let Some(value) = record.get(key) {
            result.define(Text::from_str(key, budget)?, ir_value(value, 0, budget)?, budget)?;
        }
    }
    Ok(result)
}
