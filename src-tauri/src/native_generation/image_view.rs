//! The non-inlay view requests one prompt for the committed turn. Image generation stays on the page.

use super::{
    aux_request::{self, AuxContext, AuxPlan, Overrides},
    cbs::HostCapture,
    emotion::{self, image_enabled, Failure},
    host_port::HostPort,
    inputs::{budget_error, effective_settings, selected_persona, truth, PreparationError, PreparationSnapshot},
    memory_http::Operation, owner::OwnerLimits, preparation_effects::saved_text, prepare, profile::{self, Profile, TextModel},
    tool_entries::{self, ToolUse},
};
use risunest_ir::{
    chat::{PromptMessage, Role},
    provider::{FailureCategory, ProviderFailure},
    stage::{HostReply, StageError, SubRequest},
    thoughts::replace_thought_blocks,
    Budget, Text, Value as Ir,
};
use risunest_providers::{
    anthropic::project as anthropic, google::project as gemini, mistral::project as mistral, novellist::project as novellist,
    openai_compatible::project as openai, plugin,
};
use risunest_records::preset::{MIRRORS, PROTECTED};
use risunest_regex::engine::{CompiledPattern, DEFAULT_MATCH_LIMITS};
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};

// Pin both the image service and the auxiliary request, including possible fallback providers.
// Screen preferences can be saved while either request is in flight.
pub(super) fn settings(snapshot: &PreparationSnapshot) -> serde_json::Result<String> {
    expected_settings(snapshot, None)
}

fn expected_settings(snapshot: &PreparationSnapshot, renamed: Option<&Text>) -> serde_json::Result<String> {
    let fields: [&[&str]; 10] = [openai::FIELDS, anthropic::FIELDS, gemini::FIELDS, mistral::FIELDS, novellist::FIELDS, plugin::FIELDS,
        openai::OLLAMA_CLOUD_FIELDS, anthropic::OLLAMA_CLOUD_FIELDS, &risunest_services::image::DATABASE_KEYS,
        &["subModel", "customModels", "ollamaURL", "ollamaModel", "ollamaThinkingMode", "banCharacterset",
            "requestRetrys", "claudeRetrivalCaching", "jsonSchema", "cipherChat", "modelTools", "protectedPresetValues",
            "moduleIntergration", "enabledModules", "risunestMcpEmotion", "ollamaRequestFormat", "ollamaApiKey", "ollamaCloudModel", "localStopStrings"]];
    // The text transports only use a persona's name. Pin the selected and bound names below.
    let text = [Profile::TextTemplate(TextModel::Horde), Profile::TextTemplate(TextModel::Kobold),
        Profile::TextTemplate(TextModel::Ooba), Profile::TextTemplate(TextModel::Page), Profile::NovelAi, Profile::LegacyInstruct, Profile::Echo, Profile::Cohere]
        .into_iter().flat_map(profile::text_fields).filter(|key| !matches!(*key, "personas" | "selectedPersona"));
    let mut root = BTreeMap::new();
    let mut preset = BTreeMap::new();
    for key in fields.into_iter().flatten().copied().chain(text).chain(PROTECTED.into_iter().flat_map(|(key, flag)| [key, flag])) {
        if let Some(value) = snapshot.root.get(key) { root.insert(key, value); }
        let mirror = MIRRORS.iter().find(|(name, _)| *name == key).map_or(key, |(_, field)| *field);
        if let Some(value) = snapshot.preset.get(mirror) { preset.insert(mirror, value); }
    }
    let (selected, bound) = selected_persona(&snapshot.root, &snapshot.history.conversation);
    let user = selected.map_or(&snapshot.root["username"], |persona| &persona["name"]);
    let bound_name = bound.map(|persona| &persona["name"]);
    let character = &snapshot.history.character;
    let written = renamed.map(|name| Value::String(saved_text(name)));
    let name = written.as_ref().unwrap_or(&character["name"]);
    let inputs = (root, preset, &snapshot.selected_preset_id, user, bound_name, name, &character["image"], &character["newGenData"]);
    Ok(risunest_sync_wire::hash(&serde_json::to_vec(&inputs)?))
}

// The journal has already released the initiating document's host capture at this point.
pub(super) struct Claim {
    host: Option<HostCapture>,
    user_agent: String,
    settings: Option<String>,
    page_calls: bool,
}

impl Claim {
    pub(super) fn capture(snapshot: &PreparationSnapshot, user_agent: &str, renamed: Option<&Text>) -> Self {
        let page_calls = snapshot.host.as_ref().is_some_and(HostCapture::needs_view_exchange) || tool_entries::offered(ToolUse::Emotion, snapshot);
        Self { host: snapshot.host.clone(), user_agent: user_agent.into(), settings: expected_settings(snapshot, renamed).ok(), page_calls }
    }

    pub(super) fn page_calls(&self) -> bool { self.page_calls }

    pub(super) fn prepare(&mut self, snapshot: &mut PreparationSnapshot, chat: String, settings: &str)
        -> Option<Result<Request, PreparationError>> {
        if !image_enabled(&snapshot.history.character) || self.settings.as_deref()? != settings { return None; }
        snapshot.host = self.host.take();
        Some(effective_settings(snapshot).and_then(|db| screen(snapshot, &db, &self.user_agent, chat)))
    }
}

pub(super) struct Request(Option<Box<Prompt>>);

struct Prompt {
    plan: AuxPlan,
    user_name: Text,
    character_name: Text,
    chat: String,
    instructions: Text,
    template: Text,
    negative: Text,
}

pub(super) fn screen(snapshot: &PreparationSnapshot, db: &Value, user_agent: &str, chat: String) -> Result<Request, PreparationError> {
    if db["sdProvider"].as_str().is_none_or(str::is_empty) { return Ok(Request(None)); }
    let budget = Budget::new(prepare::PREPARATION_LIMITS, Default::default()).map_err(budget_error)?;
    let options = Overrides { no_multi_gen: true, max_tokens: Some(300.0), temperature: Some(0.2),
        has_current_char: true, ..Default::default() };
    let plan = emotion::request_plan("submodel", options, snapshot, db, user_agent)?.keep_images();
    let names = prepare::names(snapshot, db, &budget)?;
    let data = &snapshot.history.character["newGenData"];
    // characterFormatUpdate supplies updateInlayScreen's defaults only when the entire object is missing.
    let field = |key: &str, default: &str| -> Result<Text, PreparationError> {
        if !truth(data) { return Text::from_str(default, &budget).map_err(budget_error); }
        let value = prepare::stored_scalar(&data[key], &budget).and_then(|v| v.stored_text(&budget)).map_err(budget_error)?;
        value.map_or_else(|| Text::from_str("", &budget).map_err(budget_error), Ok)
    };
    Ok(Request(Some(Box::new(Prompt {
        plan, chat,
        user_name: Text::from_str(&names.user_name, &budget).map_err(budget_error)?,
        character_name: Text::from_str(&names.character_name, &budget).map_err(budget_error)?,
        instructions: field("instructions", concat!("You must always output the character's image as a keyword-formatted prompts ",
            "that can be used in stable diffusion. only output the that prompt, depending on character, place, situation, etc. ",
            "keyword should be long enough."))?,
        template: field("prompt", "best quality, {{slot}}")?,
        negative: field("negative", "worse quality")?,
    }))))
}

#[derive(Serialize)]
pub(crate) struct Image {
    pub(crate) prompt: String,
    pub(crate) negative: String,
}

impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.debug_struct("Image").finish_non_exhaustive() }
}

impl Request {
    pub(super) fn aux_mut(&mut self) -> Option<&mut AuxPlan> { self.0.as_mut().map(|prompt| &mut prompt.plan) }

    pub(super) fn set_guard(&mut self, check: aux_request::AttemptGuard) {
        if let Some(prompt) = self.0.as_mut() { prompt.plan.guard = Some(check); }
    }

    pub(super) async fn run(&mut self, operation: &Operation, plugin_port: Option<Arc<HostPort>>) -> Result<Image, Failure> {
        let Some(prompt) = self.0.as_mut() else { return Err(Failure::Returned("Stable diffusion is not set in settings.".into())); };
        let (budget, cancel) = (operation.budget(), operation.cancel());
        let mut user = Text::from_str("Chat:\n", budget)?;
        user.append(&Text::from_str(&prompt.chat, budget)?)?;
        let messages = vec![
            PromptMessage::new(Role::System, prompt.instructions.copy(budget)?),
            PromptMessage::new(Role::User, user),
        ];
        let request = SubRequest { mode: Text::from_str("submodel", budget)?, messages, options: Ir::Undefined, collect_plugin_stream: false };
        let context = AuxContext { limits: OwnerLimits::production().transport, budget, user_name: &prompt.user_name,
            character_name: Some(&prompt.character_name), hypa_v3: false, plugin_port };
        if prompt.plan.guard.is_none() || cancel.is_cancelled() { return Err(StageError::Cancelled.into()); }
        let reply = aux_request::run(&mut prompt.plan, &request, context, cancel).await?;
        if cancel.is_cancelled() { return Err(StageError::Cancelled.into()); }
        match reply {
            HostReply::Llm(Ok(output)) => {
                let Some(answer) = emotion::answer_text(&output) else { return Err(Failure::Returned("Unexpected response type".into())); };
                let visible = replace_thought_blocks(&answer.units().collect::<Vec<_>>(), false, |_, _| Ok::<_, risunest_ir::Error>(()), budget)?;
                let visible = Text::from_units(&visible, budget)?.trim(budget)?;
                let filled = replace(&prompt.template, r"\{\{slot\}\}", &visible.units().collect::<Vec<_>>(), budget)?;
                Ok(Image { prompt: saved_text(&filled), negative: saved_text(&prompt.negative) })
            }
            HostReply::Cancelled | HostReply::Llm(Err(ProviderFailure { category: FailureCategory::Cancelled, .. })) =>
                Err(StageError::Cancelled.into()),
            HostReply::Llm(Err(ProviderFailure { sdk_message: Some(message), .. })) => Err(Failure::Returned(saved_text(&message))),
            HostReply::Failed { message } => Err(StageError::Host(message.units().collect()).into()),
            HostReply::Unsupported(name) => Err(StageError::Unsupported(name).into()),
            _ => Err(Failure::Returned("Unexpected response type".into())),
        }
    }
}

// The existing replacement engine handles string substitutions in the answer and bounds repeated slots.
fn replace(input: &Text, pattern: &str, replacement: &[u16], budget: &Budget) -> Result<Text, StageError> {
    let regex = CompiledPattern::compile(&pattern.encode_utf16().collect::<Vec<_>>(), "g")
        .map_err(|_| StageError::Invalid("image-prompt".into()))?;
    let output = regex.replace(&input.units().collect::<Vec<_>>(), replacement, DEFAULT_MATCH_LIMITS, budget)?;
    Ok(Text::from_units(&output, budget)?)
}
