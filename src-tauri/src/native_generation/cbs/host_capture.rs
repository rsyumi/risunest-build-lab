//! What the page reports about itself before a send.

use super::*;
use risunest_providers::catalog::{self, LiveModel, Reported};

/// Ollama entries of `getModelInfo` in the property order used by `JSON.stringify`.
pub(crate) const OLLAMA_HOSTED: &str = r#"{"id":"ollama-hosted","name":"Local","fullName":"Ollama Local","provider":16,"format":15,"flags":[6,8],"parameters":["temperature","top_p","frequency_penalty","presence_penalty"],"tokenizer":0,"recommended":true,"shortName":"Local","internalID":"ollama-hosted"}"#;
pub(crate) const OLLAMA_CLOUD: &str = r#"{"id":"ollama-cloud","name":"Cloud","fullName":"Ollama Cloud","provider":16,"format":15,"flags":[6,8],"parameters":["temperature","top_p","frequency_penalty","presence_penalty"],"tokenizer":0,"recommended":true,"shortName":"Cloud","internalID":"ollama-cloud"}"#;

/// The WebView state sampled at reservation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HostCapture {
    time_zone: Zone,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cbs: Option<crate::cbs_records::CbsHost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::native_generation) month_names: Option<Box<super::chat_template::MonthLabels>>,
    /// A recovery start keeps regex off, so a script run takes only the character's scripts.
    regex_excluded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) plugins: Option<PluginCapture>,
    /// Total rows in the selected, persisted window when the page can use summary-aware history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) summary_aware_total: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) block_plugins: bool,
    #[serde(default, rename = "localMiniLM", skip_serializing_if = "std::ops::Not::not")]
    pub(crate) local_mini_lm: bool,
    /// Post-output inference uses a separate port after the preparation host has closed.
    #[serde(default, rename = "emotionMiniLM", skip_serializing_if = "std::ops::Not::not")]
    pub(in crate::native_generation) emotion_mini_lm: bool,
    /// The initiating page can generate an image from a completed reply's prompt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(in crate::native_generation) image_view: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) local_distil_bart: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) finish_local_embedding_on_stop: bool,
    #[serde(default, deserialize_with = "context_limit_error", skip_serializing_if = "Option::is_none")]
    hanurai_context_limit_error: Option<String>,
    #[serde(default, deserialize_with = "context_limit_error", skip_serializing_if = "Option::is_none")]
    http_error_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    banned_text: Option<BannedText>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) low_spec: bool,
    /// What the page's model list holds for each selected id its starting list, prefix and settings do not decide.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    models: Vec<SelectedModel>,
    /// The page serves callbacks reached during preparation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) page_calls: bool,
}

/// What the page tells about a reply in a character set the settings exclude.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::native_generation) struct BannedText {
    /// `{0}` stands for the name of the set.
    text: String,
    names: std::collections::BTreeMap<String, String>,
}

impl Default for BannedText {
    fn default() -> Self {
        Self { text: r#"The response contains characters selected in "Auto Regenerate On Characterset": {0}"#.into(), names: Default::default() }
    }
}

impl BannedText {
    pub(in crate::native_generation) fn of(&self, set: &str) -> String {
        self.text.replacen("{0}", self.names.get(set).map_or(set, String::as_str), 1)
    }

    pub(in crate::native_generation) fn retained_bytes(&self) -> usize {
        self.text.len() + self.names.iter().map(|(set, name)| set.len() + name.len() + 2 * size_of::<String>()).sum::<usize>()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectedModel {
    id: String,
    /// Absent for an id the list does not hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live: Option<LiveRecord>,
}

/// The list entry of a model the page registered after its start, before the custom flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "StoredRecord", into = "StoredRecord")]
struct LiveRecord(LiveModel);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredRecord {
    name: String,
    short_name: String,
    #[serde(rename = "internalID")]
    internal_id: String,
    provider: u8,
    format: u8,
    flags: Vec<u8>,
    parameters: Vec<String>,
    tokenizer: u8,
}

impl TryFrom<StoredRecord> for LiveRecord {
    type Error = &'static str;

    fn try_from(record: StoredRecord) -> Result<Self, Self::Error> {
        Ok(Self(LiveModel {
            name: record.name, short_name: record.short_name, internal_id: record.internal_id, provider: record.provider,
            format: catalog::format_of(record.format.into()).ok_or("unknown model format")?,
            flags: record.flags.into_iter().map(|flag| catalog::flag_of(flag.into())).collect::<Option<_>>().ok_or("unknown model flag")?,
            parameters: record.parameters, tokenizer: record.tokenizer,
        }))
    }
}

impl From<LiveRecord> for StoredRecord {
    fn from(LiveRecord(model): LiveRecord) -> Self {
        Self { name: model.name, short_name: model.short_name, internal_id: model.internal_id, provider: model.provider,
            format: model.format as u8, flags: model.flags.into_iter().map(|flag| flag as u8).collect(),
            parameters: model.parameters, tokenizer: model.tokenizer }
    }
}

fn context_limit_error<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.filter(|text| {
        text.len() <= 512 && !text.trim().is_empty() && !text.chars().any(char::is_control)
    }))
}

impl HostCapture {
    pub(in crate::native_generation) fn hanurai_context_limit_error(&self) -> Option<&str> { self.hanurai_context_limit_error.as_deref() }
    pub(in crate::native_generation) fn http_error_prefix(&self) -> Option<&str> { self.http_error_prefix.as_deref() }
    pub(in crate::native_generation) fn banned_text(&self) -> Option<&BannedText> { self.banned_text.as_ref() }

    /// The page's answer for a selected model id. Plugins register their models while they start, so an answer that
    /// names one missing holds only after that.
    pub(in crate::native_generation) fn reported_model(&self, id: &str) -> Option<Reported<'_>> {
        let model = self.models.iter().find(|model| model.id == id)?;
        match &model.live {
            Some(LiveRecord(live)) => Some(Reported::Live(live)),
            None if id.starts_with("pluginmodel:::") && !self.plugins.as_ref().is_some_and(|plugins| plugins.settled) => None,
            None => Some(Reported::Unlisted),
        }
    }

    pub(in crate::native_generation) fn provider(&self) -> Option<&PluginProvider> {
        self.plugins.as_ref()?.provider.as_ref()
    }

    /// The provider whose tokenizer options `encode` reads for the base model of `preset`.
    pub(in crate::native_generation) fn tokenizer_provider(&self, preset: &serde_json::Value) -> Option<&PluginProvider> {
        let provider = self.provider();
        if super::inputs::base_model(preset) != "custom" { return provider; }
        let name = PluginProvider::current_name(preset);
        provider.into_iter().chain(self.plugins.iter().flat_map(|plugins| &plugins.tokenizers))
            .find(|provider| provider.registered && provider.name == name)
    }

    pub(in crate::native_generation) fn provider_for(&self, id: &str, preset: &serde_json::Value) -> Option<&PluginProvider> {
        let plugins = self.plugins.as_ref()?;
        plugins.request_provider.iter().chain(&plugins.provider).chain(&plugins.fallback_providers)
            .filter(|provider| provider.matches_model(id, preset))
            // A V3 model and the legacy custom target can share a registered name.
            .min_by_key(|provider| provider.model.is_some())
    }

    pub(in crate::native_generation) fn has_request_provider(&self) -> bool {
        self.plugins.as_ref().is_some_and(|plugins| plugins.request_provider.is_some()
            || plugins.provider.is_some() || !plugins.fallback_providers.is_empty())
    }

    pub(in crate::native_generation) fn has_before_request(&self) -> bool {
        self.plugins.as_ref().is_some_and(|report| report.settled && report.replacer_before_request != 0)
    }

    pub(in crate::native_generation) fn has_after_request(&self, streaming: bool) -> bool {
        (!streaming || self.has_request_provider())
            && self.plugins.as_ref().is_some_and(|report| report.settled && report.replacer_after_request != 0)
    }

    pub(in crate::native_generation) fn needs_aux_exchange(&self) -> bool {
        self.has_before_request() || self.has_after_request(false) || self.has_body_intercepters()
            || self.plugins.as_ref().is_some_and(|report| report.settled && !report.aux_providers.is_empty())
    }

    pub(in crate::native_generation) fn has_edit_process(&self) -> bool {
        self.plugins.as_ref().is_some_and(|report| report.settled && report.edit_process != 0)
    }

    pub(in crate::native_generation) fn needs_exchange(&self, streaming: bool) -> bool {
        self.has_before_request() || self.has_after_request(streaming) || self.has_edit_process() || self.has_edit_output()
            || self.has_body_intercepters() || self.has_request_provider()
    }

    /// Whether an emotion or image view can reach a plugin. The image request is resolved only once the page asks for it.
    pub(in crate::native_generation) fn needs_view_exchange(&self) -> bool {
        self.has_before_request() || self.has_after_request(false) || self.has_body_intercepters()
            || self.plugins.as_ref().is_some_and(|report| report.settled && !report.view_providers.is_empty())
    }

    /// The same capture with the providers of the views in place of the memory summary's.
    pub(in crate::native_generation) fn for_views(&self) -> Self {
        let mut host = self.clone();
        if let Some(report) = &mut host.plugins { report.aux_providers = report.view_providers.clone(); }
        host
    }

    /// `editoutput` handlers the reply runs: once on a buffered reply, and on a stream for each processed snapshot.
    pub(in crate::native_generation) fn has_edit_output(&self) -> bool {
        self.plugins.as_ref().is_some_and(|report| report.settled && report.edit_output != 0)
    }

    pub(in crate::native_generation) fn has_body_intercepters(&self) -> bool {
        self.plugins.as_ref().is_some_and(|report| report.settled && report.body_intercepters != 0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(Default))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PluginCapture {
    /// All plugins have finished starting.
    pub(crate) settled: bool,
    pub(crate) edit_process: u32,
    pub(crate) edit_output: u32,
    pub(crate) replacer_before_request: u32,
    pub(crate) replacer_after_request: u32,
    pub(crate) chat_output: u32,
    pub(crate) body_intercepters: u32,
    /// The `plugin:` MCP ids registered in the page, in the form the store keeps text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) mcp_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) provider: Option<PluginProvider>,
    /// The separate main request target. Prompt metadata and tokenization still use `provider`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) request_provider: Option<PluginProvider>,
    /// Distinct explicit main targets not already captured above.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) fallback_providers: Vec<PluginProvider>,
    /// Only providers the reserved sub-request can select, including fallback targets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) aux_providers: Vec<PluginProvider>,
    /// Start triggers can choose model or submodel independently of the memory request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) script_providers: Vec<PluginProvider>,
    /// The emotion and image views and IGP request their own models after the reply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) view_providers: Vec<PluginProvider>,
    /// The registered providers that name a tokenizer. The `custom` model can change its provider during a send.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) tokenizers: Vec<PluginProvider>,
}

/// A legacy `custom` model has no V3 descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PluginProvider {
    pub name: String,
    pub registered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokenizer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<serde_json::Value>,
}

impl PluginProvider {
    // Applying a preset that has no provider clears the current one.
    pub(in crate::native_generation) fn current_name(preset: &serde_json::Value) -> &str {
        preset["currentPluginProvider"].as_str().unwrap_or_default()
    }

    pub(in crate::native_generation) fn matches_model(&self, id: &str, preset: &serde_json::Value) -> bool {
        if id == "custom" {
            Self::current_name(preset) == self.name
        } else {
            self.model_for(id).is_some()
        }
    }

    pub(in crate::native_generation) fn model_for(&self, id: &str) -> Option<&serde_json::Value> {
        self.model.as_ref().filter(|model| self.registered && id.strip_prefix("pluginmodel:::") == Some(self.name.as_str())
            && model["id"] == id)
    }

    pub(in crate::native_generation) fn flags(model: &serde_json::Value) -> Vec<risunest_ir::provider::LlmFlag> {
        super::inputs::array(&model["flags"]).iter().filter_map(|flag| flag.as_f64().and_then(risunest_providers::catalog::flag_of)).collect()
    }
}

/// The offsets `Date`'s local getters add: each `[start, offset]` holds from its start until the next one, in
/// milliseconds, up to `end`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Zone { transitions: Vec<(i64, i64)>, end: i64 }

impl HostCapture {
    #[cfg(test)]
    pub(crate) fn new(transitions: Vec<(i64, i64)>, end: i64) -> Self {
        Self { time_zone: Zone { transitions, end }, cbs: None, month_names: None, regex_excluded: false,
            plugins: None, summary_aware_total: None, block_plugins: false,
            local_mini_lm: false, emotion_mini_lm: false, local_distil_bart: false, finish_local_embedding_on_stop: false,
            hanurai_context_limit_error: None, http_error_prefix: None, banned_text: None,
            models: Vec::new(), image_view: false, page_calls: false, low_spec: false }
    }

    #[cfg(test)]
    pub(crate) fn with_regex_excluded(self, regex_excluded: bool) -> Self { Self { regex_excluded, ..self } }

    pub(crate) fn regex_excluded(&self) -> bool { self.regex_excluded }

    pub(in crate::native_generation) fn time_zone(&self) -> Option<TimeZone> {
        crate::cbs_records::local_time_zone(&self.time_zone.transitions, self.time_zone.end)
    }
}
