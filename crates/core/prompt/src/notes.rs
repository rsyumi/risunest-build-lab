//! Global note, author note, depth prompt and additional text.
//!
//! Also the other prepared items of `sendChatInternal` that are not chat history: the main and jailbreak prompts, the
//! description, the persona prompt, the inlay instructions and the biases, and the inputs the machine declines.

use crate::breakdown::{Parts, PromptSource};
use crate::machine::{invalid, js, message, Ctx, Prompt};
use risunest_ir::chat::Role;
use risunest_ir::history::Projection;
use risunest_ir::stage::{Effect, MessageEdit, StageError, Step};
use risunest_ir::{Budget, OwnedVec, Text, TextBuilder, Value};
use risunest_records::character::Character;
use risunest_records::conversation::Conversation;
use risunest_records::modules::{ModuleSources, SelectedModules, select_conversation_modules_with_integration};
use risunest_records::persona;
use risunest_records::root::{copy, is_text};
use risunest_records::settings::Settings;

/// Refuses the inputs whose TS behavior this stage does not reproduce yet, from the stored records alone.
pub(crate) fn admit_records(db: &Settings<'_>, character: Character<'_>, conversation: Conversation<'_>,
    modules: Option<&SelectedModules>, budget: &Budget) -> Result<bool, StageError> {
    let module_lua = match modules {
        Some(modules) => !admit_selected_modules(modules, budget)?.lua.as_slice().is_empty(),
        None if modules_active(db, character, conversation, budget)? => return Err(invalid("modules")),
        None => false,
    };
    Ok(module_lua)
}

// A caller that did not capture the selected modules is wrong about this conversation.
fn modules_active(db: &Settings<'_>, character: Character<'_>, conversation: Conversation<'_>, budget: &Budget) -> Result<bool, StageError> {
    let sources = ModuleSources::for_conversation(db.root().value(), character.value(), conversation.value(), budget)?;
    Ok(!select_conversation_modules_with_integration(&sources, db.get("moduleIntergration", budget)?, budget)?.is_empty())
}

pub struct SelectedModuleTriggers {
    /// The scripts that lead a trigger, which join the edit batches, with their module's low-level access.
    pub lua: OwnedVec<(Text, bool)>,
    /// The scripts beside other effects, which only their own trigger runs.
    pub embedded_lua: OwnedVec<(Text, bool)>,
    pub declarative_start: bool,
    pub declarative_request: bool,
    pub declarative_output: bool,
    /// Whether an output trigger calls another trigger by name.
    pub output_calls: bool,
    pub manual_targets: OwnedVec<Text>,
}

fn effect_type<'a>(effect: Option<&'a Value>, budget: &Budget) -> Result<Option<&'a Value>, StageError> {
    Ok(effect.map(|effect| effect.get(b"type", budget)).transpose()?.flatten())
}

/// `canRunTrigger`: a trigger led by a script runs in every mode, any other only in its own.
fn runs_in(trigger: &Value, effects: &[Value], mode: &str, budget: &Budget) -> Result<bool, StageError> {
    let first = effect_type(effects.first(), budget)?;
    Ok(is_text(first, "triggerlua") || is_text(first, "triggercode") || is_text(trigger.get(b"type", budget)?, mode))
}

/// Whether a trigger that runs in `mode` calls another one by name, or has a command text that may.
pub fn calls_trigger(triggers: &[Value], mode: &str, budget: &Budget) -> Result<bool, StageError> {
    for trigger in triggers {
        budget.work(1)?;
        let effects = trigger.get(b"effect", budget)?.map_or(&[][..], Value::stored_list);
        if !runs_in(trigger, effects, mode, budget)? { continue; }
        for effect in effects {
            let kind = effect_type(Some(effect), budget)?;
            if is_text(kind, "runtrigger") || is_text(kind, "v2RunTrigger") { return Ok(true); }
            if is_text(kind, "command") || is_text(kind, "v2Command") {
                if is_text(kind, "v2Command") && !is_text(effect.get(b"valueType", budget)?, "value") { return Ok(true); }
                let Some(text) = effect.get(b"value", budget)?.map(|value| value.stored_text(budget)).transpose()?.flatten() else { continue };
                budget.work(text.len_units())?;
                let units: Vec<u16> = text.units().collect();
                let holds = |part: &[u8]| units.windows(part.len()).any(|window| window.iter().zip(part).all(|(&unit, &byte)| unit == u16::from(byte)));
                // CBS and the name tags write the text a run reads.
                if holds(b"trigger") || holds(b"{{") || holds(b"{#") || holds(b"<") { return Ok(true); }
            }
        }
    }
    Ok(false)
}

pub(crate) fn admit_selected_modules(modules: &SelectedModules, budget: &Budget) -> Result<SelectedModuleTriggers, StageError> {
    let mut classified = SelectedModuleTriggers {
        lua: OwnedVec::new(budget)?, embedded_lua: OwnedVec::new(budget)?, declarative_start: false, declarative_request: false,
        declarative_output: false, output_calls: false, manual_targets: OwnedVec::new(budget)?,
    };
    for module in modules.records() {
        budget.work(1)?;
        if let Some(triggers) = module.get(b"trigger", budget)?.and_then(Value::array) {
            let low_level = module.get(b"lowLevelAccess", budget)?.is_some_and(Value::truthy);
            classified.output_calls |= calls_trigger(triggers, "output", budget)?;
            for trigger in triggers {
                let effects = trigger.get(b"effect", budget)?.map_or(&[][..], Value::stored_list);
                let first = effect_type(effects.first(), budget)?;
                let any_mode = is_text(first, "triggerlua") || is_text(first, "triggercode");
                let mut declarative = false;
                for (index, effect) in effects.iter().enumerate() {
                    budget.work(1)?;
                    let kind = effect.get(b"type", budget)?;
                    if is_text(kind, "triggerlua") {
                        let code = effect.get(b"code", budget)?.unwrap_or(&Value::Undefined);
                        let code = match code.stored_text(budget)? {
                            Some(text) => text,
                            None => Text::from_str("", budget)?,
                        };
                        let scripts = if index == 0 { &mut classified.lua } else { &mut classified.embedded_lua };
                        scripts.push((code, low_level))?;
                        continue;
                    }
                    // TS keeps the type and runs nothing for it.
                    if is_text(kind, "triggercode") { continue; }
                    declarative = true;
                    let Some(Value::Text(kind)) = kind else { continue };
                    // Request mode skips both forms of manual invocation.
                    if !any_mode && is_text(trigger.get(b"type", budget)?, "request") { continue; }
                    let target = if kind.equals_ascii(b"runtrigger") { b"value".as_slice() }
                        else if kind.equals_ascii(b"v2RunTrigger") { b"target".as_slice() }
                        else { continue };
                    if let Some(Value::Text(name)) = effect.get(target, budget)? {
                        classified.manual_targets.push(name.copy(budget)?)?;
                    }
                }
                // Any other phase runs outside a send. A named call can still reach its effects.
                let runs = |mode| Ok::<_, StageError>(declarative && runs_in(trigger, effects, mode, budget)?);
                classified.declarative_start |= runs("start")?;
                classified.declarative_request |= runs("request")?;
                classified.declarative_output |= runs("output")?;
            }
        }
    }
    Ok(classified)
}

/// Whether the send takes the memory branch instead of trimming.
pub(crate) fn uses_memory(db: &Settings<'_>, character: Character<'_>, budget: &Budget) -> Result<bool, StageError> {
    Ok(character.truthy("supaMemory", budget)?
        && (!is_text(db.get("supaModelType", budget)?, "none") || db.truthy("hanuraiEnable", budget)?
            || db.truthy("hypav2", budget)? || db.truthy("hypaV3", budget)?))
}

/// `promptInfo`, which `sendChat` builds before it prepares the request when `promptInfoInsideChat` is on: the name of
/// the preset the send uses, and the toggles of its template and of the selected modules with the values set for them.
/// `None` when the setting is off, where TS keeps `{}`.
pub(crate) fn prompt_info(db: &Settings<'_>, preset: Option<&Value>, conversation: Conversation<'_>, modules: &SelectedModules,
    budget: &Budget) -> Result<Option<Value>, StageError> {
    if !db.truthy("promptInfoInsideChat", budget)? { return Ok(None); }
    // `(botPresets.find(...) ?? botPresets[botPresetsId])?.name ?? ''`
    let name = match preset.map(|preset| preset.get(b"name", budget)).transpose()?.flatten() {
        Some(name) if !matches!(name, Value::Undefined | Value::Null) => copy(name, budget)?,
        _ => Value::Text(Text::from_str("", budget)?),
    };
    // `customPromptTemplateToggle + getModuleToggles()`
    let mut template = js::units(&db.get("customPromptTemplateToggle", budget)?.unwrap_or(&Value::Undefined).to_text(budget)?, budget)?;
    for module in modules.records() {
        budget.work(1)?;
        let Some(definitions) = module.get(b"customModuleToggle", budget)?.filter(|value| value.truthy()) else { continue };
        template.push(0x0a);
        template.extend(js::units(&definitions.to_text(budget)?, budget)?);
        template.push(0x0a);
    }
    let variables = toggle_values(db, conversation, budget)?;
    let mut toggles = OwnedVec::new(budget)?;
    for toggle in parse_toggle_syntax(&template, budget)? {
        let raw = field(variables, &js::concat(&[&js::s("toggle_"), &toggle.key]), budget)?;
        let value = match toggle.kind {
            ToggleKind::Select | ToggleKind::Text => option(&toggle.options, raw, budget)?,
            ToggleKind::Other if matches!(raw, Some(Value::Text(raw)) if raw.equals_ascii(b"1")) => Value::Text(Text::from_str("ON", budget)?),
            ToggleKind::Other => continue,
        };
        let mut entry = Value::Object(OwnedVec::new(budget)?);
        entry.define(Text::from_str("key", budget)?, Value::Text(js::text(&toggle.value, budget)?), budget)?;
        entry.define(Text::from_str("value", budget)?, value, budget)?;
        toggles.push(entry)?;
    }
    let mut info = Value::Object(OwnedVec::new(budget)?);
    info.define(Text::from_str("promptName", budget)?, name, budget)?;
    info.define(Text::from_str("promptToggles", budget)?, Value::Array(toggles), budget)?;
    Ok(Some(info))
}

// The toggles `promptInfo` maps from `type`: `select` and `text` read an option, every other type reads as a switch.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ToggleKind { Select, Text, Other }

#[derive(Debug, PartialEq)]
struct Toggle { key: js::S, value: js::S, kind: ToggleKind, options: Vec<js::S> }

// `parseToggleSyntax`: a `key=value=type=options` line per toggle, a trailing CR dropped.
fn parse_toggle_syntax(template: &[u16], budget: &Budget) -> Result<Vec<Toggle>, StageError> {
    let mut toggles = Vec::new();
    if template.is_empty() { return Ok(toggles); }
    budget.work(template.len())?;
    for line in template.split(|unit| *unit == 0x0a) {
        let line = line.strip_suffix(&[0x0d]).unwrap_or(line);
        let mut parts = line.split(|unit| *unit == 0x3d);
        let key = parts.next().unwrap_or_default();
        let (value, kind, option) = (parts.next(), parts.next(), parts.next());
        let is = |part: Option<&[u16]>, name: &str| part.is_some_and(|part| js::equals(part, name));
        let value_set = value.is_some_and(|value| !value.is_empty());
        if is(kind, "group") || is(kind, "groupEnd") || is(kind, "divider") || (is(kind, "caption") && value_set) {
            toggles.push(Toggle { key: key.to_vec(), value: value.unwrap_or_default().to_vec(), kind: ToggleKind::Other, options: Vec::new() });
        } else if !key.is_empty() && value_set {
            let kind = if is(kind, "select") { ToggleKind::Select } else if is(kind, "text") { ToggleKind::Text } else { ToggleKind::Other };
            let options = option.map_or_else(Vec::new, |option| option.split(|unit| *unit == 0x2c).map(<[u16]>::to_vec).collect());
            toggles.push(Toggle { key: key.to_vec(), value: value.unwrap_or_default().to_vec(), kind, options });
        }
    }
    Ok(toggles)
}

// The object `globalChatVariables` takes its toggles from once `deriveEffectiveToggleVariables` ran for the chat: the
// chat's own `savedToggleValues` when it keeps them, otherwise `explicitGlobalChatVariables ??= {...globalChatVariables}`.
fn toggle_values<'a>(db: &'a Settings<'_>, conversation: Conversation<'a>, budget: &Budget) -> Result<Option<&'a Value>, StageError> {
    let saved = conversation.get("savedToggleValues", budget)?;
    if saved.is_some() && !db.truthy("disableToggleBinding", budget)? && matches!(conversation.get("id", budget)?, Some(Value::Text(_))) {
        return Ok(saved);
    }
    match db.get("explicitGlobalChatVariables", budget)? {
        Some(Value::Null) | None => db.get("globalChatVariables", budget),
        explicit => Ok(explicit),
    }
}

// An own member of a stored object by its UTF-16 key.
fn field<'a>(object: Option<&'a Value>, key: &[u16], budget: &Budget) -> Result<Option<&'a Value>, StageError> {
    for (name, value) in object.map(Value::stored_fields).unwrap_or_default() {
        budget.work(1)?;
        if name.len_units() == key.len() && name.units().eq(key.iter().copied()) { return Ok(Some(value)); }
    }
    Ok(None)
}

// `options[raw]` on the array of options: the option at a canonical array index, the length, `Array.prototype` for
// `__proto__` (which `JSON.stringify` writes as `[]`), and otherwise `undefined` or an inherited method, which
// `JSON.stringify` leaves out alike.
fn option(options: &[js::S], raw: Option<&Value>, budget: &Budget) -> Result<Value, StageError> {
    let key = js::units(&raw.unwrap_or(&Value::Undefined).to_text(budget)?, budget)?;
    let index = (!key.is_empty() && key.len() <= 10 && key.iter().all(|unit| (0x30..=0x39).contains(unit))
        && (key[0] != 0x30 || key.len() == 1))
        .then(|| key.iter().fold(0u64, |index, unit| index * 10 + u64::from(unit - 0x30)))
        .filter(|index| *index < u64::from(u32::MAX));
    if let Some(index) = index {
        return Ok(match usize::try_from(index).ok().and_then(|index| options.get(index)) {
            Some(option) => Value::Text(js::text(option, budget)?),
            None => Value::Undefined,
        });
    }
    if js::equals(&key, "length") { return Ok(Value::Number(options.len() as f64)); }
    if js::equals(&key, "__proto__") { return Ok(Value::Array(OwnedVec::new(budget)?)); }
    Ok(Value::Undefined)
}

// `formatPrompt(data)`: `@@role` markers split the text into messages; text before the first marker is dropped.
fn format_prompt(data: &[u16], budget: &Budget) -> Result<Vec<(Role, js::S)>, StageError> {
    let prefixed;
    let data = if data.starts_with(&js::s("@@")) { data } else {
        prefixed = js::concat(&[&js::s("@@system\n"), data]);
        &prefixed
    };
    let mut markers = Vec::new();
    let mut at = 0;
    while at < data.len() {
        match marker(data, at) {
            Some((end, role)) => { markers.push((at, end, role)); at = end; }
            None => at += 1,
        }
    }
    let mut output = Vec::with_capacity(markers.len());
    for (index, (_, end, role)) in markers.iter().enumerate() {
        let next = markers.get(index + 1).map_or(data.len(), |next| next.0);
        output.push((*role, js::trim(&data[*end..next], budget)?));
    }
    Ok(output)
}

// `/@@@?(user|assistant|system)\n/` at `at`.
fn marker(data: &[u16], at: usize) -> Option<(usize, Role)> {
    if !data[at..].starts_with(&js::s("@@")) { return None; }
    let after = at + 2;
    let starts: &[usize] = if data.get(after) == Some(&0x40) { &[after + 1, after] } else { &[after] };
    for &start in starts {
        for (name, role) in [("user", Role::User), ("assistant", Role::Assistant), ("system", Role::System)] {
            let name = js::concat(&[&js::s(name), &[0x0a]]);
            if data[start..].starts_with(&name) { return Some((start + name.len(), role)); }
        }
    }
    None
}

// `systemPrompt?.replaceAll('{{original}}', original) || original`.
fn replace_original(replacement: Option<&Text>, original: &[u16], budget: &Budget) -> Result<js::S, StageError> {
    if let Some(replacement) = replacement {
        let replaced = js::replace(&js::units(replacement, budget)?, &js::s("{{original}}"), original, true, budget)?;
        if !replaced.is_empty() { return Ok(replaced); }
    }
    Ok(original.to_vec())
}

/// The main prompt, the jailbreak and the global note, which only the `formatingOrder` path prepares.
pub(crate) fn main_prompts(ctx: &mut Ctx, prompt: &mut Prompt, db: &Settings<'_>, character: Character<'_>) -> Result<(), StageError> {
    let budget = ctx.budget();
    let main = js::stored_units(db.get("mainPrompt", &budget)?, &budget)?;
    let mut main = replace_original(character.text("systemPrompt", &budget)?.as_ref(), &main, &budget)?;
    if db.truthy("promptPreprocess", &budget)? {
        let additional = db.text("additionalPrompt", &budget)?.as_ref().map_or_else(
            || Ok(js::s("The assistant must act as {{char}}. user is {{user}}.")), |text| js::units(text, &budget))?;
        if !additional.is_empty() { main = js::concat(&[&main, &[0x0a], &additional]); }
    }
    let parsed = ctx.parse_plain(&main)?;
    for (role, content) in format_prompt(&parsed, &budget)? {
        let index = prompt.add(message(role, &content, &budget)?);
        prompt.groups.main.push(index);
    }
    if db.truthy("jailbreakToggle", &budget)? {
        let jailbreak = js::stored_units(db.get("jailbreak", &budget)?, &budget)?;
        let parsed = ctx.parse_plain(&jailbreak)?;
        for (role, content) in format_prompt(&parsed, &budget)? {
            let index = prompt.add(message(role, &content, &budget)?);
            prompt.groups.jailbreak.push(index);
        }
    }
    let note = js::stored_units(db.get("globalNote", &budget)?, &budget)?;
    let note = replace_original(character.text("replaceGlobalNote", &budget)?.as_ref(), &note, &budget)?;
    let parsed = ctx.parse_plain(&note)?;
    for (role, content) in format_prompt(&parsed, &budget)? {
        let index = prompt.add(message(role, &content, &budget)?);
        prompt.groups.global_note.push(index);
    }
    Ok(())
}

// `getAuthorNoteDefaultText()`: the first author note card's `defaultText` in the stored template.
fn author_note_default(db: &Settings<'_>, budget: &Budget) -> Result<js::S, StageError> {
    let cards = db.get("promptTemplate", budget)?.map(Value::stored_list).unwrap_or_default();
    for card in cards {
        budget.work(1)?;
        if is_text(card.get(b"type", budget)?, "authornote") {
            return js::stored_units(card.get(b"defaultText", budget)?, budget);
        }
    }
    Ok(Vec::new())
}

/// The conversation's author note, or the template's default text.
pub(crate) fn author_note(ctx: &mut Ctx, prompt: &mut Prompt, db: &Settings<'_>, conversation: Conversation<'_>) -> Result<(), StageError> {
    let budget = ctx.budget();
    let binding = risunest_records::author_note::Binding::from_records(db.root().value(), conversation.value(), &budget)?;
    let stored = risunest_records::author_note::resolve(binding.as_ref(), conversation.get("note", &budget)?, &budget)?;
    let mut note = js::stored_units(stored, &budget)?;
    if note.is_empty() { note = author_note_default(db, &budget)?; }
    if note.is_empty() { return Ok(()); }
    let content = ctx.parse_plain(&note)?;
    let index = prompt.add(message(Role::System, &content, &budget)?);
    prompt.groups.author_note.push(index);
    Ok(())
}

/// `additionalInformations` reads the first four rows of the active chat, before filtering disabled or `allBefore` rows.
fn additional_query(db: &Settings<'_>, character: Character<'_>, conversation: Conversation<'_>, history_start: usize,
    ctx: &Ctx, budget: &Budget) -> Result<Text, StageError> {
    let rows = conversation.get("message", budget)?.and_then(Value::array).unwrap_or_default();
    let user = match persona::bound(db.root(), conversation, budget)? {
        Some(bound) => js::stored_units(bound.get("name", budget)?, budget)?,
        None => match db.get("username", budget)? {
            None | Some(Value::Null) => js::s("User"),
            name => js::stored_units(name, budget)?,
        },
    };
    let name = js::stored_units(character.get("name", budget)?, budget)?;
    // The current-chat parser has already rewritten data in the loaded rows. These edits use absolute indices.
    let mut parsed = [None; 4];
    for effect in &ctx.effects {
        budget.work(1)?;
        if let Effect::Message(MessageEdit::SetData { index, data }) = effect {
            if let Some(local) = risunest_records::edits::window_index(*index, history_start, parsed.len()) {
                parsed[local] = Some(data);
            }
        }
    }
    let mut query = TextBuilder::new(budget)?;
    let count = ctx.history.as_ref().map_or(rows.len(), |h| h.len() - h.floor());
    for index in 0..count.min(parsed.len()) {
        let loaded;
        let row = if let Some(history) = &ctx.history {
            loaded = history.row(history.floor() + index, Projection::Prompt, budget)?;
            &loaded
        } else { &rows[index] };
        if index != 0 { query.character('\n')?; query.character('\n')?; }
        let saying = js::stored_units(row.get(b"saying", budget)?, budget)?;
        let speaker = if !saying.is_empty() { &saying }
            else if is_text(row.get(b"role", budget)?, "user") { &user } else { &name };
        for unit in speaker { query.unit(*unit)?; }
        query.character(':')?;
        query.character(' ')?;
        let data = if ctx.history.is_some() { row.get(b"data", budget)? } else { parsed[index].or(row.get(b"data", budget)?) };
        if let Some(Value::Text(text)) = data {
            for unit in text.units() { query.unit(unit)?; }
        } else {
            for unit in js::stored_units(data, budget)? { query.unit(unit)?; }
        }
    }
    Ok(query.finish()?)
}

async fn additional_info(ctx: &mut Ctx, db: &Settings<'_>, character: Character<'_>, conversation: Conversation<'_>,
    history_start: Option<usize>) -> Result<js::S, StageError> {
    let budget = ctx.budget();
    let stored = character.get("additionalText", &budget)?;
    let converted;
    let source = match stored {
        Some(Value::Text(text)) => text,
        Some(value @ (Value::Bool(_) | Value::Number(_))) => {
            converted = value.to_text(&budget)?;
            &converted
        }
        _ => return Ok(Vec::new()),
    };
    if source.len_units() == 0 { return Ok(Vec::new()); }
    let mut search = ctx.stages.additional.take().ok_or_else(|| invalid("additional-search"))?;
    let query = additional_query(db, character, conversation, history_start.unwrap_or_default(), ctx, &budget)?;
    // Charge the list itself even when a long run of line breaks yields only empty paragraphs.
    budget.work(source.len_units())?;
    let mut count = 1usize;
    let mut lf = false;
    for unit in source.units() {
        if lf && unit == 10 { count += 1; lf = false; }
        else { lf = unit == 10; }
    }
    let _charge = budget.reserve_owned(count.saturating_mul(std::mem::size_of::<Text>()))?;
    let mut documents = Vec::with_capacity(count);
    if let Some(text) = source.as_unicode() {
        for paragraph in text.split("\n\n") { documents.push(Text::from_str(paragraph, &budget)?); }
    } else {
        let units = js::units(source, &budget)?;
        let mut start = 0;
        while let Some(end) = js::find(&units, &[10, 10], start) {
            documents.push(js::text(&units[start..end], &budget)?);
            start = end + 2;
        }
        documents.push(js::text(&units[start..], &budget)?);
    }
    let mut step = search.search(documents, query, &budget)?;
    let ranked = loop {
        match step {
            Step::Done(ranked) => break ranked,
            Step::NeedsHost(request) => {
                let reply = ctx.host(request)?.await;
                step = search.resume(reply, &ctx.budget())?;
            }
        }
    };
    let mut selected = Vec::new();
    for (index, text) in ranked.into_iter().take(3).enumerate() {
        if index != 0 { selected.extend([10, 10]); }
        ctx.budget().work(text.len_units())?;
        selected.extend(text.units());
    }
    Ok(selected)
}

/// `baseDescriptionPrompt`: parse the description, selected information, personality and scenario in order.
pub(crate) async fn description(ctx: &mut Ctx, prompt: &mut Prompt, db: &Settings<'_>, character: Character<'_>,
    conversation: Conversation<'_>, history_start: Option<usize>) -> Result<usize, StageError> {
    let budget = ctx.budget();
    let prefix = if db.truthy("promptPreprocess", &budget)? {
        db.text("descriptionPrefix", &budget)?.as_ref().map_or_else(
            || Ok(js::s("description of {{char}}: ")), |text| js::units(text, &budget))?
    } else { Vec::new() };
    let desc = js::stored_units(character.get("desc", &budget)?, &budget)?;
    let mut content = ctx.parse_plain(&js::concat(&[&prefix, &desc]))?;
    let additional = additional_info(ctx, db, character, conversation, history_start).await?;
    if !additional.is_empty() {
        content.extend([10, 10]);
        content.extend(ctx.parse_plain(&additional)?);
    }
    let budget = ctx.budget();
    for (field, label) in [("personality", "\n\nDescription of {{char}}: "), ("scenario", "\n\nCircumstances and context of the dialogue: ")] {
        let Some(value) = character.text(field, &budget)?.filter(|value| value.len_units() != 0) else { continue };
        let parsed = ctx.parse_plain(&js::concat(&[&js::s(label), &js::units(&value, &budget)?]))?;
        content.extend_from_slice(&parsed);
    }
    let index = prompt.add(message(Role::System, &content, &budget)?);
    prompt.groups.description.push(index);
    Ok(index)
}

/// The persona prompt: `getPersonaPrompt()`, the bound persona's prompt or else `personaPrompt`, when it is truthy.
pub(crate) fn persona(ctx: &mut Ctx, prompt: &mut Prompt, db: &Settings<'_>, conversation: Conversation<'_>) -> Result<(), StageError> {
    let budget = ctx.budget();
    let stored = match persona::bound(db.root(), conversation, &budget)? {
        Some(bound) => bound.get("personaPrompt", &budget)?,
        None => db.get("personaPrompt", &budget)?,
    };
    let content = js::stored_units(stored, &budget)?;
    if content.is_empty() { return Ok(()); }
    let content = ctx.parse_plain(&content)?;
    let index = prompt.add(message(Role::System, &content, &budget)?);
    prompt.groups.persona_prompt.push(index);
    Ok(())
}

/// The emotion and image view instructions, which TS adds without a CBS pass.
pub(crate) fn inlay_instructions(prompt: &mut Prompt, character: Character<'_>, budget: &Budget) -> Result<(), StageError> {
    if !character.truthy("inlayViewScreen", budget)? { return Ok(()); }
    let view = character.get("viewScreen", budget)?;
    let content = if is_text(view, "emotion") {
        let instructions = character.new_gen_data(budget)?.map(|data| data.get("emotionInstructions", budget))
            .transpose()?.flatten();
        let instructions = js::stored_units(instructions, budget)?;
        let mut names = Vec::new();
        for (index, image) in character.array("emotionImages", budget)?.unwrap_or_default().iter().enumerate() {
            if index > 0 { names.extend_from_slice(&js::s(", ")); }
            names.extend(js::stored_units(image.stored_list().first(), budget)?);
        }
        js::replace(&instructions, &js::s("{{slot}}"), &names, true, budget)?
    } else if is_text(view, "imggen") {
        let instructions = character.new_gen_data(budget)?.map(|data| data.get("instructions", budget))
            .transpose()?.flatten();
        js::stored_units(instructions, budget)?
    } else {
        return Ok(());
    };
    let index = prompt.add(message(Role::System, &content, budget)?);
    prompt.groups.post_everything.push(index);
    Ok(())
}

/// `biases`: the stored and character biases with their escapes and CBS evaluated.
pub(crate) fn biases(ctx: &mut Ctx, db: &Settings<'_>, character: Character<'_>) -> Result<Vec<(Text, f64)>, StageError> {
    let budget = ctx.budget();
    let stored = db.get("bias", &budget)?.map(Value::stored_list).unwrap_or_default();
    let own = character.array("bias", &budget)?.unwrap_or_default();
    let mut output = Vec::with_capacity(stored.len() + own.len());
    for entry in stored.iter().chain(own) {
        budget.work(1)?;
        let [key, weight, ..] = entry.stored_list() else { continue };
        let mut key = js::stored_units(Some(key), &budget)?;
        let weight = weight.stored_number(&budget)?.unwrap_or(0.0);
        for (from, to) in [("\\n", "\n"), ("\\r", "\r"), ("\\\\", "\\")] {
            key = js::replace(&key, &js::s(from), &js::s(to), true, &budget)?;
        }
        let key = ctx.parse_plain(&key)?;
        output.push((js::text(&key, &budget)?, weight));
    }
    Ok(output)
}

/// `depth_prompt`: spliced at `formated.length - depth` after the final trim.
pub(crate) fn depth_prompt(ctx: &mut Ctx, prompt: &mut Prompt, formated: &mut Vec<usize>, character: Character<'_>) -> Result<(), StageError> {
    let budget = ctx.budget();
    let Some(depth_prompt) = character.depth_prompt(&budget)? else { return Ok(()) };
    let text = js::stored_units(depth_prompt.get("prompt", &budget)?, &budget)?;
    if text.is_empty() { return Ok(()); }
    let depth_value = depth_prompt.get("depth", &budget)?;
    // A null depth is zero in the splice arithmetic. An absent depth produces NaN.
    let depth = if matches!(depth_value, Some(Value::Null)) { 0.0 } else {
        depth_value.unwrap_or(&Value::Undefined).stored_number(&budget)?.unwrap_or(f64::NAN)
    };
    // `splice(start, 0, item)`: NaN reads as 0, a negative start counts from the end.
    let length = formated.len() as f64;
    let start = length - depth;
    let start = if start.is_nan() { 0.0 } else { start.trunc() };
    let at = if start < 0.0 { (length + start).max(0.0) } else { start.min(length) } as usize;
    let content = ctx.parse_plain(&text)?;
    let entry = message(Role::System, &content, &budget)?;
    let part = Parts::part(&entry, PromptSource::Description, false, &budget)?;
    let index = prompt.add(entry);
    prompt.parts.push(index, part);
    formated.insert(at, index);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_prompt_splits_on_role_markers() {
        let view = |input: &str| -> Vec<(Role, String)> {
            format_prompt(&js::s(input), &crate::machine::tests::budget()).unwrap().into_iter().map(|(role, content)| (role, String::from_utf16(&content).unwrap())).collect()
        };
        assert_eq!(view(" A "), vec![(Role::System, "A".into())]);
        assert_eq!(view("@@@user\n B \n@@assistant\nC"), vec![(Role::User, "B".into()), (Role::Assistant, "C".into())]);
        // Text before the first marker is dropped, including a marker this pattern does not read.
        assert_eq!(view("@@other\nX@@@@system\nY"), vec![(Role::System, "Y".into())]);
        assert_eq!(view("@@user\n"), vec![(Role::User, "".into())]);
    }
}
