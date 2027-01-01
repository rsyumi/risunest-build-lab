//! What a send asks the page, what the page answers, and both on the wire.

use super::*;

pub(in crate::native_generation) struct StreamRow {
    pub(in crate::native_generation) index: usize,
    pub(in crate::native_generation) chat_id: Text,
    pub(in crate::native_generation) saying: Text,
    pub(in crate::native_generation) time: u64,
    pub(in crate::native_generation) replace_tail: bool,
}

// Only the response worker and the held script share this call's committed changes.
#[derive(Clone, Default)]
pub(in crate::native_generation) struct ScriptVariables(Arc<Mutex<GenerationScriptVariables>>);

impl ScriptVariables {
    pub(in crate::native_generation) fn lock(&self) -> MutexGuard<'_, GenerationScriptVariables> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(in crate::native_generation) fn take(&self) -> GenerationScriptVariables {
        std::mem::take(&mut *self.lock())
    }
}

#[derive(Default)]
pub(in crate::native_generation) struct ScriptProgress<'a> {
    pub(in crate::native_generation) variables: Option<ScriptVariables>,
    pub(in crate::native_generation) processed_choice: Option<&'a str>,
    pub(in crate::native_generation) listener_committed: bool,
    pub(in crate::native_generation) transient: Option<(&'a StreamRow, &'a str)>,
}

pub(crate) enum McpAction {
    Initialize,
    List,
    Call { name: Text, arguments: Value },
}

pub(crate) enum EmbeddingPhase {
    Preparation { finish_on_stop: bool },
    Tool,
}

pub(crate) enum HostCall {
    Mcp { entry: Text, action: McpAction, in_round: bool },
    InlayImage(Text),
    InlayPublished { bound: bool },
    InlayCaption(Text),
    AssetImage(Text),
    ReplacerBefore { mode: Text, messages: Value },
    ReplacerAfter { mode: Text, text: Text },
    PreviewBody { body: String, process_emotions: Vec<String> },
    IgpPrimary { message_id: Text, output_hash: Text },
    Embed { model: Text, texts: Vec<Text>, phase: EmbeddingPhase },
    LocalSummary(Text),
    /// One summary by a chat model of the page. `messages` holds `{ role, content }` objects.
    LocalChat { model: Text, messages: Value },
    /// One call site's chain of script handlers, `pluginV2[mode]`, on one text.
    Script { mode: Text, text: Text },
    BodyIntercepter { label: Text, body: Value },
    ToolRoundIntercepter { label: Text, body: Value },
    /// `generation_id` is that of the reply when the provider answers it.
    Provider { name: Text, argument: Value, collect_stream: bool, generation_id: Option<Text> },
    /// One `alert*` call of the page, answered with what that function returned.
    Dialog(PageCall),
    LuaAvatar { persona: bool, character_id: Text },
    Image { prompt: Text, negative: Text, orientation: Option<Text>, options: Option<Value>, v2: bool, character: Value },
    /// Stores the base64 `data` of an image a model answered with, as the inlay `key`.
    StoreInlay { key: Text, data: Text },
}

impl HostCall {
    pub(super) fn bound(&self) -> bool {
        matches!(self, Self::Dialog(_) | Self::Image { .. } | Self::InlayImage(_) | Self::InlayCaption(_) |
            Self::LuaAvatar { .. } | Self::LocalSummary(_) | Self::LocalChat { .. } |
            Self::AssetImage(_) | Self::PreviewBody { .. } | Self::IgpPrimary { .. } | Self::InlayPublished { bound: true } |
            Self::Mcp { .. } | Self::Embed { phase: EmbeddingPhase::Tool, .. })
    }

    // Trigger clones and Lua's operationCharacter share these two immutable fields of the captured character.
    pub(in crate::native_generation) fn page(call: PageCall, character: Option<&serde_json::Value>, budget: &Budget) -> Result<Self, Error> {
        if let PageCall::GetMainImage { persona } = call {
            let id = character.and_then(|record| record["chaId"].as_str()).unwrap_or_default();
            return Ok(Self::LuaAvatar { persona, character_id: Text::from_str(id, budget)? });
        }
        let PageCall::Image { prompt, negative, orientation, options, v2 } = call else { return Ok(Self::Dialog(call)); };
        let mut owner = Value::Object(OwnedVec::new(budget)?);
        for key in ["chaId", "image"] {
            if let Some(value) = character.and_then(|record| record.get(key)) {
                if let Some(text) = super::prepare::stored_scalar(value, budget)?.stored_text(budget)? {
                    owner.define(Text::from_str(key, budget)?, Value::Text(text), budget)?;
                }
            }
        }
        Ok(Self::Image { prompt, negative, orientation, options, v2, character: owner })
    }
}

pub(super) fn dialog_type(call: &PageCall) -> Option<&'static str> {
    match call {
        PageCall::Normal(_) => Some("normal"),
        PageCall::Error(_) => Some("error"),
        PageCall::Input { .. } => Some("input"),
        PageCall::Select { .. } => Some("select"),
        PageCall::Confirm(_) => Some("confirm"),
        PageCall::Speak(_) => Some("speak"),
        _ => None,
    }
}

impl fmt::Debug for HostCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReplacerBefore { mode, messages } => f.debug_struct("ReplacerBefore")
                .field("mode_units", &mode.len_units()).field("messages", &messages.array().map(<[_]>::len)).finish(),
            Self::ReplacerAfter { mode, text } => f.debug_struct("ReplacerAfter")
                .field("mode_units", &mode.len_units()).field("text_units", &text.len_units()).finish(),
            Self::PreviewBody { .. } => f.write_str("PreviewBody"),
            Self::Embed { texts, .. } => f.debug_struct("Embed").field("texts", &texts.len()).finish(),
            Self::LocalSummary(text) => f.debug_struct("LocalSummary").field("text_units", &text.len_units()).finish(),
            Self::LocalChat { messages, .. } => f.debug_struct("LocalChat").field("messages", &messages.array().map(<[_]>::len)).finish(),
            Self::Script { mode, text } => f.debug_struct("Script")
                .field("mode_units", &mode.len_units()).field("text_units", &text.len_units()).finish(),
            Self::Provider { name, .. } => f.debug_struct("Provider").field("name_units", &name.len_units()).finish(),
            Self::BodyIntercepter { label, .. } => f.debug_struct("BodyIntercepter").field("label_units", &label.len_units()).finish(),
            Self::ToolRoundIntercepter { label, .. } => f.debug_struct("ToolRoundIntercepter").field("label_units", &label.len_units()).finish(),
            Self::InlayImage(_) => f.write_str("InlayImage"),
            Self::InlayPublished { .. } => f.write_str("InlayPublished"),
            Self::InlayCaption(_) => f.write_str("InlayCaption"),
            Self::AssetImage(_) => f.write_str("AssetImage"),
            Self::Mcp { .. } => f.write_str("Mcp"),
            Self::IgpPrimary { .. } => f.write_str("IgpPrimary"),
            Self::LuaAvatar { .. } => f.write_str("LuaAvatar"),
            Self::Image { .. } => f.write_str("Image"),
            Self::StoreInlay { data, .. } => f.debug_struct("StoreInlay").field("data_units", &data.len_units()).finish(),
            Self::Dialog(call) => f.debug_struct("Dialog").field("type", &dialog_type(call)).finish(),
        }
    }
}

/// The failure detail of a [`HostAnswer::RequestLimit`], which the page words with the size that fits.
pub(in crate::native_generation) const REQUEST_LIMIT: &str = "request-limit";

pub(crate) enum HostAnswer {
    Unchanged,
    Value(Value),
    Failed { message: Text },
    Fallback { text: Text },
    Invalid,
    Limit,
    /// The request that a plugin was to read does not fit in one call. The page never saw it.
    RequestLimit,
    Lost,
    Cancelled,
}

pub(in crate::native_generation) fn image_key(text: &Text) -> Option<&str> {
    text.as_unicode()?.strip_prefix("{{inlay::")?.strip_suffix("}}").filter(|key| !key.is_empty())
}

impl fmt::Debug for HostAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unchanged => f.write_str("Unchanged"),
            Self::Value(_) => f.write_str("Value"),
            Self::Failed { message } => f.debug_struct("Failed").field("message_units", &message.len_units()).finish(),
            Self::Fallback { text } => f.debug_struct("Fallback").field("text_units", &text.len_units()).finish(),
            Self::Invalid => f.write_str("Invalid"),
            Self::Limit => f.write_str("Limit"),
            Self::RequestLimit => f.write_str("RequestLimit"),
            Self::Lost => f.write_str("Lost"),
            Self::Cancelled => f.write_str("Cancelled"),
        }
    }
}

impl From<Error> for HostAnswer {
    fn from(error: Error) -> Self {
        match error {
            Error::Cancelled => Self::Cancelled,
            Error::Limit(_) | Error::Allocation => Self::Limit,
            _ => Self::Invalid,
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum WireCall {
    Json(#[serde(serialize_with = "raw_call")] Text),
    PreviewBody {
        kind: &'static str,
        body: String,
        #[serde(rename = "processEmotions", skip_serializing_if = "Vec::is_empty")]
        process_emotions: Vec<String>,
    },
}

impl fmt::Debug for WireCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(text) => f.debug_struct("WireCall").field("json_units", &text.len_units()).finish(),
            Self::PreviewBody { .. } => f.write_str("PreviewBody"),
        }
    }
}

fn raw_call<S: serde::Serializer>(text: &Text, serializer: S) -> Result<S::Ok, S::Error> {
    let json = text.as_unicode().ok_or_else(|| serde::ser::Error::custom("host call JSON"))?;
    let raw: &RawValue = serde_json::from_str(json).map_err(|_| serde::ser::Error::custom("host call JSON"))?;
    raw.serialize(serializer)
}

fn shared_call<S: serde::Serializer>(call: &Arc<WireCall>, serializer: S) -> Result<S::Ok, S::Error> {
    call.serialize(serializer)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HostAnswerPart {
    pub(super) id: DecimalU64,
    pub(super) index: u64,
    pub(super) last: bool,
    #[serde(default)]
    pub(super) chunk: bool,
    #[serde(default)]
    pub(super) opened: bool,
    #[serde(default)]
    pub(super) abandoned: bool,
    // Preserve malformed UTF-16 escapes until after matching the call so a bad part can finish it.
    pub(super) text: Box<RawValue>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub(crate) enum HostExchange {
    Call { id: DecimalU64, #[serde(serialize_with = "shared_call")] call: Arc<WireCall> },
    More,
    Idle,
    Cancelled { id: DecimalU64 },
    Detached { id: DecimalU64 },
    Closed,
}

#[derive(Default)]
pub(super) struct AnswerParts {
    pub(super) next: u64,
    pub(super) text: String,
    pub(super) charge: Option<Charge>,
    pub(super) chunk: bool,
}

impl AnswerParts {
    pub(super) fn push(&mut self, part: &HostAnswerPart, budget: &Budget, limit: usize) -> Result<(), HostAnswer> {
        if part.index != self.next { return Err(HostAnswer::Invalid); }
        // Even a maximally escaped JSON string occupies at most six bytes per UTF-16 unit.
        if part.text.get().len() > MAX_PART_UNITS * 6 + 2 { return Err(HostAnswer::Limit); }
        let text: String = serde_json::from_str(part.text.get()).map_err(|_| HostAnswer::Invalid)?;
        if text.encode_utf16().count() > MAX_PART_UNITS { return Err(HostAnswer::Limit); }
        let needed = self.text.len().checked_add(text.len()).filter(|bytes| *bytes <= limit)
            .ok_or(HostAnswer::Limit)?;
        if needed > self.text.capacity() {
            let capacity = needed.max(self.text.capacity().saturating_mul(2)).min(limit);
            let charge = budget.reserve_owned(capacity)?;
            self.text.try_reserve_exact(capacity - self.text.len()).map_err(|_| HostAnswer::Limit)?;
            self.charge = Some(charge);
        }
        self.text.push_str(&text);
        self.next = self.next.checked_add(1).ok_or(HostAnswer::Limit)?;
        Ok(())
    }

    pub(super) fn decode(self, budget: &Budget) -> Result<HostAnswer, HostAnswer> {
        let mut value = json::parse_json(&self.text, budget)?;
        match value.get(b"ok", budget)? {
            Some(Value::Bool(true)) => Ok(value.take(b"value", budget)?.map_or(HostAnswer::Unchanged, HostAnswer::Value)),
            Some(Value::Bool(false)) if matches!(value.get(b"limit", budget)?, Some(Value::Bool(true))) => Ok(HostAnswer::Limit),
            Some(Value::Bool(false)) => match (value.take(b"message", budget)?, value.take(b"fallbackText", budget)?) {
                (Some(Value::Text(message)), _) => Ok(HostAnswer::Failed { message }),
                (None, Some(Value::Text(text))) => Ok(HostAnswer::Fallback { text }),
                _ => Err(HostAnswer::Invalid),
            },
            _ => Err(HostAnswer::Invalid),
        }
    }
}
