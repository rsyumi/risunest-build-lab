//! What an auxiliary request is refused for.

use super::*;

// The settings each compatible request reads that its native build does not reproduce.
pub(super) fn screen(profile: Profile, id: &str, snapshot: &PreparationSnapshot, db: &Value) -> Result<(), PreparationError> {
    match profile {
        // A Messages batch returns a stream even for a caller that requested a buffered sub-request.
        Profile::Anthropic => if id != "ollama-cloud" && !profile::is_bedrock(id, &snapshot.root) && truth(&db["claudeBatching"]) {
            return Err(unsupported("useStreaming"));
        },
        Profile::OpenAiCompatible => {
            if profile::uses_responses(id, &snapshot.preset, &snapshot.root, snapshot.host.as_ref()) {
                super::tool_entries::admit_model_tools(db)?;
            } else if id != "reverse_proxy" && truth(&db["cipherChat"]) {
                return Err(unsupported("cipherChat"));
            }
        }
        Profile::Gemini => {
            // Sub-requests have no destination for generated inlays.
            if profile::gemini_output(id, &snapshot.preset, &snapshot.root, snapshot.host.as_ref()).0 { return Err(unsupported("outputImageModal")); }
        }
        Profile::Mistral | Profile::Ollama | Profile::OllamaCloud | Profile::TextTemplate(_) | Profile::NovelAi
            | Profile::NovelList | Profile::LegacyInstruct | Profile::Echo | Profile::Cohere | Profile::Plugin => {}
    }
    Ok(())
}

fn screen_triggers(triggers: &[Value], standalone: bool) -> Result<bool, PreparationError> {
    let mut edits = false;
    for trigger in triggers {
        let effects = array(&trigger["effect"]);
        let lua = effects.first().is_some_and(|effect| effect["type"] == "triggerlua");
        if trigger["type"] == "request" {
            if !standalone || lua { return Err(unsupported("triggers")); }
            edits |= !effects.is_empty();
        }
        if lua {
            if effects.len() > 1 { return Err(unsupported("triggers")); }
            if super::lua_admission::has_request_listener(effects[0]["code"].as_str().unwrap_or_default()) {
                return Err(unsupported("lua-edit-request"));
            }
        }
    }
    Ok(edits)
}

pub(in crate::native_generation) fn screen_request(snapshot: &PreparationSnapshot, db: &Value, budget: &Budget) -> Result<(), PreparationError> {
    screen_selected(snapshot, db, budget, false).map(|_| ())
}

pub(super) fn screen_selected(snapshot: &PreparationSnapshot, db: &Value, budget: &Budget, standalone: bool) -> Result<bool, PreparationError> {
    prepare::plugin_participation(db, snapshot.host.as_ref(), false, false)?;
    // A page request states its tools itself and is never offered those of the conversation's MCP modules.
    if !standalone && snapshot.host.as_ref().and_then(|host| host.plugins.as_ref()).is_some_and(|p| !p.mcp_ids.is_empty()) {
        return Err(unsupported("tools"));
    }
    let mut edits = screen_triggers(array(&snapshot.history.character["triggerscript"]), standalone)?;
    let source = profile::provider_record(db, false, &["modules", "moduleIntergration", "enabledModules"], budget).map_err(budget_refusal)?;
    let character = prepare::ir_value(&snapshot.history.character["modules"], 0, budget).map_err(budget_refusal)?;
    let chat = prepare::ir_value(&snapshot.history.conversation["modules"], 0, budget).map_err(budget_refusal)?;
    let (_, bound) = super::inputs::selected_persona(db, &snapshot.history.conversation);
    let bound = bound.map(|persona| prepare::ir_value(persona, 0, budget)).transpose().map_err(budget_refusal)?;
    let sources = ModuleSources { root: &source, character_modules: Some(&character), chat_modules: Some(&chat), bound_persona: bound.as_ref() };
    for module in select_conversation_modules(&sources, budget).map_err(budget_refusal)? {
        if let Some(mcp) = module.get(b"mcp", budget).map_err(budget_refusal)?.filter(|_| !standalone) {
            if mcp.get(b"url", budget).map_err(budget_refusal)?.is_some_and(Ir::truthy) { return Err(unsupported("tools")); }
        }
        if let Some(triggers) = module.get(b"trigger", budget).map_err(budget_refusal)?.and_then(stored) {
            edits |= screen_triggers(array(&triggers), standalone)?;
        }
    }
    Ok(edits)
}
