//! `formatingOrder` and `promptTemplate` item assembly.

use crate::breakdown::{Parts, PromptSource};
use crate::placement::Placement;
use crate::machine::{clone_message, invalid, js, message, role_name, Ctx, Model, Prompt};
use risunest_ir::chat::{PromptMessage, Role};
use risunest_ir::chat_ml::{parse_chat_ml, ChatMlPart};
use risunest_ir::stage::{StageError, TextContext};
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_records::character::Character;
use risunest_records::root::Fields;
use risunest_records::settings::Settings;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind { Persona, Description, AuthorNote, Lorebook, PostEverything, Plain, Jailbreak, Cot, ChatMl, Chat, Memory, Cache, Other }

/// `rangeStart` or `rangeEnd` as the comparisons and `slice` read it: `Number(None)` is `undefined`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Bound { Number(Option<f64>), End }

/// One `promptTemplate` card with the fields its type reads.
#[derive(Debug)]
pub(crate) struct Card {
    kind: Kind,
    role: Option<js::S>,
    role2: Option<Role>,
    inner: Option<js::S>,
    text: Option<js::S>,
    type2: Option<js::S>,
    default_text: js::S,
    range_start: Bound,
    range_end: Bound,
    original_on_system: bool,
    /// `depth` of a cache card; NaN for a value that never counts down to zero.
    depth: f64,
}

impl Card {
    fn new(kind: Kind) -> Self {
        Self {
            kind, role: None, role2: None, inner: None, text: None, type2: None, default_text: Vec::new(),
            range_start: Bound::Number(None), range_end: Bound::Number(None), original_on_system: false, depth: f64::NAN,
        }
    }

    fn read(value: &Value, budget: &Budget) -> Result<Self, StageError> {
        let Value::Object(_) = value else { return Ok(Self::new(Kind::Other)) };
        let fields = Fields::new(value, "promptTemplate")?;
        let text = |key: &str| -> Result<Option<js::S>, StageError> {
            fields.text(key, budget)?.as_ref().map(|text| js::units(text, budget)).transpose()
        };
        let kind = match text("type")? {
            None => Kind::Other,
            Some(kind) => {
                const KINDS: [(&str, Kind); 12] = [("persona", Kind::Persona), ("description", Kind::Description),
                    ("authornote", Kind::AuthorNote), ("lorebook", Kind::Lorebook), ("postEverything", Kind::PostEverything),
                    ("plain", Kind::Plain), ("jailbreak", Kind::Jailbreak), ("cot", Kind::Cot), ("chatML", Kind::ChatMl),
                    ("chat", Kind::Chat), ("memory", Kind::Memory), ("cache", Kind::Cache)];
                KINDS.iter().find(|(name, _)| js::equals(&kind, name)).map_or(Kind::Other, |(_, kind)| *kind)
            }
        };
        let mut card = Self::new(kind);
        card.role = text("role")?;
        card.role2 = text("role2")?.filter(|role| !role.is_empty()).map(|role| {
            if js::equals(&role, "user") { Role::User }
            else if js::equals(&role, "bot") { Role::Assistant }
            else { Role::System }
        });
        card.inner = text("innerFormat")?.filter(|text| !text.is_empty());
        card.text = if kind == Kind::ChatMl {
            match fields.get("text", budget)? {
                Some(Value::Text(source)) => Some(js::units(source, budget)?),
                _ => None,
            }
        } else { text("text")? };
        card.type2 = text("type2")?;
        card.default_text = text("defaultText")?.unwrap_or_default();
        if kind == Kind::Chat {
            card.range_start = Bound::Number(read_bound(&fields, "rangeStart", budget)?);
            card.range_end = match fields.get("rangeEnd", budget)? {
                Some(Value::Text(text)) if text.equals_ascii(b"end") => Bound::End,
                _ => Bound::Number(read_bound(&fields, "rangeEnd", budget)?),
            };
            card.original_on_system = fields.truthy("chatAsOriginalOnSystem", budget)?;
        }
        if kind == Kind::Cache {
            card.depth = fields.number("depth", budget)?.unwrap_or(f64::NAN);
        }
        Ok(card)
    }

    fn plain(type2: &str) -> Self {
        let mut card = Self::new(Kind::Plain);
        card.text = Some(Vec::new());
        card.role = Some(js::s("system"));
        card.type2 = Some(js::s(type2));
        card
    }

    // `convertPromptRole[card.role]`.
    fn prompt_role(&self) -> Role {
        match self.role.as_deref() {
            Some(role) if js::equals(role, "user") => Role::User,
            Some(role) if js::equals(role, "bot") => Role::Assistant,
            _ => Role::System,
        }
    }
}

fn read_bound(fields: &Fields<'_>, key: &str, budget: &Budget) -> Result<Option<f64>, StageError> {
    let value = fields.get(key, budget)?;
    if matches!(value, Some(Value::Null)) { return Ok(Some(0.0)); }
    Ok(value.unwrap_or(&Value::Undefined).stored_number(budget)?)
}

/// The template a send uses: `usingPromptTemplate`, and the cards with the postEverything card added and the utility
/// bot template applied; `None` for the `formatingOrder` path.
#[derive(Debug)]
pub(crate) struct Template { pub(crate) using: bool, pub(crate) cards: Option<Vec<Card>> }

impl Template {
    pub(crate) fn read(db: &Settings<'_>, character: Character<'_>, prompt_settings: Fields<'_>, budget: &Budget) -> Result<Self, StageError> {
        let mut cards = match db.get("promptTemplate", budget)? {
            Some(Value::Array(values)) => {
                let mut cards = Vec::with_capacity(values.as_slice().len() + 1);
                for value in values.as_slice() { budget.work(1)?; cards.push(Card::read(value, budget)?); }
                if !cards.iter().any(|card| card.kind == Kind::PostEverything) { cards.push(Card::new(Kind::PostEverything)); }
                Some(cards)
            }
            _ => None,
        };
        let using = cards.is_some();
        if character.truthy("utilityBot", budget)? && !(using && prompt_settings.truthy("utilOverride", budget)?) {
            let mut chat = Card::new(Kind::Chat);
            chat.range_start = Bound::Number(Some(0.0));
            chat.range_end = Bound::End;
            cards = Some(vec![Card::plain("main"), Card::new(Kind::Description), Card::new(Kind::Lorebook), chat,
                Card::plain("globalNote"), Card::new(Kind::PostEverything)]);
        }
        Ok(Self { using, cards })
    }
}

/// Flags the first template pass sets for the second.
#[derive(Debug, Default)]
pub(crate) struct CardState { pub(crate) memory_card_used: bool, pub(crate) has_cache_point: bool }

/// The `}}` that ends a lazy `(.+?)}}` group starting at `start`: at least one unit, and with `dot_all` false no line
/// terminator inside.
pub(crate) fn closing(text: &[u16], start: usize, dot_all: bool) -> Option<usize> {
    let mut index = start;
    while index < text.len() {
        if index > start && text[index..].starts_with(&[0x7d, 0x7d]) { return Some(index); }
        if !dot_all && js::is_line_terminator(text[index]) { return None; }
        index += 1;
    }
    None
}

// `applyPromptBlockRole(chats, card.role2)`.
fn block_role(messages: &mut [PromptMessage], role: Option<Role>) {
    if let Some(role) = role {
        for message in messages { message.role = role; }
    }
}

// The second template pass parses the unmerged prompt text for storage independently of the wire message.
fn push_prompt_text(ctx: &mut Ctx, prompt_text: Option<&mut OwnedVec<Value>>, role: Role, source: &[u16]) -> Result<(), StageError> {
    let Some(entries) = prompt_text else { return Ok(()) };
    let budget = ctx.budget();
    budget.work(source.len())?;
    if source.iter().copied().all(js::is_space) { return Ok(()); }
    let content = ctx.parse_plain(source)?;
    let content = js::text(&content, &budget)?.trim(&budget)?;
    entries.push(PromptMessage::new(role, content).to_value(&budget)?)?;
    Ok(())
}

// The persona, description, author note and memory cards: copies of the prepared messages, wrapped in `innerFormat`.
fn block(ctx: &mut Ctx, lore: &Placement, mut messages: Vec<PromptMessage>, card: &Card,
    mut prompt_text: Option<&mut OwnedVec<Value>>) -> Result<Vec<PromptMessage>, StageError> {
    let budget = ctx.budget();
    if card.kind != Kind::Description { block_role(&mut messages, card.role2); }
    let Some(inner) = &card.inner else { return Ok(messages) };
    if messages.is_empty() { return Ok(messages); }
    for message in &mut messages {
        let location = match card.kind { Kind::Persona => "persona", Kind::Description => "description", Kind::AuthorNote => "authornote", _ => "" };
        let format = if card.kind == Kind::Memory { inner.clone() } else { lore.position(inner, Some(&js::s(location)), &budget)? };
        let format = ctx.parse_plain(&format)?;
        let mut content = js::units(&message.content, &budget)?;
        if card.kind == Kind::AuthorNote && content.is_empty() {
            content.clone_from(&card.default_text);
        }
        message.content = js::text(&js::replace(&format, &js::s("{{slot}}"), &content, false, &budget)?, &budget)?;
        push_prompt_text(ctx, prompt_text.as_deref_mut(), message.role, inner)?;
    }
    Ok(messages)
}

fn copies(prompt: &Prompt, indices: &[usize], budget: &Budget) -> Result<Vec<PromptMessage>, StageError> {
    indices.iter().map(|index| clone_message(&prompt.arena[*index], budget)).collect()
}

// `getDescriptionPrompts(card.role2)`: only the base description takes the block role.
fn description(prompt: &Prompt, base: usize, card: &Card, budget: &Budget) -> Result<Vec<PromptMessage>, StageError> {
    let mut messages = copies(prompt, &prompt.groups.description, budget)?;
    if let Some(at) = prompt.groups.description.iter().position(|index| *index == base) {
        block_role(&mut messages[at..at + 1], card.role2);
    }
    Ok(messages)
}

const PREBUILT_ASSET_COMMAND: &str = r#"
<Image Tag Instruction>Insert HTML image tags between paragraphs based on context.
Set src as keywords from the list below that matches current character, outfit, situation sentiment and etc.
print as many different images as possible. Use only available keywords.
if there are no matching keywords, try to put clostest matching image src.
try to put at least 1 image per output.
<keywords>{{join::{{chardisplayasset}}::,}}</keywords>
Example: <img src="{{ele::{{chardisplayasset}}::0}}">
<Image Tag Instruction>
"#;

// The plain, jailbreak and cot cards; `None` for a card the settings skip.
fn plain(ctx: &mut Ctx, lore: &Placement, card: &Card, db: &Settings<'_>, character: Character<'_>,
    prompt_text: Option<&mut OwnedVec<Value>>) -> Result<Option<PromptMessage>, StageError> {
    let budget = ctx.budget();
    if card.kind == Kind::Jailbreak && !db.truthy("jailbreakToggle", &budget)? { return Ok(None); }
    if card.kind == Kind::Cot && !db.truthy("chainOfThought", &budget)? { return Ok(None); }
    let text = card.text.as_deref().unwrap_or_default();
    let location = match card.kind {
        Kind::Jailbreak => Some(js::s("jailbreak")), Kind::Cot => Some(js::s("cot")), _ => card.type2.clone(),
    };
    let mut content = lore.position(text, location.as_deref(), &budget)?;
    let global_note = card.type2.as_deref().is_some_and(|type2| js::equals(type2, "globalNote"));
    if global_note {
        if let Some(replace) = character.text("replaceGlobalNote", &budget)?.filter(|text| text.len_units() != 0) {
            let replace = lore.position(&js::units(&replace, &budget)?, location.as_deref(), &budget)?;
            content = js::replace(&replace, &js::s("{{original}}"), &content, true, &budget)?;
        }
        if character.truthy("prebuiltAssetCommand", &budget)? && js::find(text, &js::s("{{//@customimageinstruction}}"), 0).is_none() {
            budget.work(PREBUILT_ASSET_COMMAND.len())?;
            content.extend(PREBUILT_ASSET_COMMAND.encode_utf16());
        }
    }
    let role = card.role.as_deref().map(|role| js::text(role, &budget)).transpose()?;
    let content = ctx.parse(&content, TextContext { role, ..TextContext::default() })?;
    let role = card.prompt_role();
    if !global_note { push_prompt_text(ctx, prompt_text, role, &content)?; }
    Ok(Some(message(role, &content, &budget)?))
}

fn chat_ml(ctx: &mut Ctx, card: &Card) -> Result<Vec<PromptMessage>, StageError> {
    let budget = ctx.budget();
    let Some(text) = card.text.as_deref() else { return Ok(Vec::new()) };
    let parts = parse_chat_ml(text, &budget)?.ok_or_else(|| invalid("promptTemplate.chatML"))?;
    let mut messages = Vec::with_capacity(parts.len());
    for ChatMlPart { role, content, thoughts } in parts {
        let content = ctx.parse_plain(&content)?;
        let mut entry = message(role, &content, &budget)?;
        entry.thoughts = Some(thoughts.iter().map(|thought| js::text(thought, &budget)).collect::<Result<_, _>>()?);
        messages.push(entry);
    }
    Ok(messages)
}

fn post_end(using: bool, prompt_settings: Fields<'_>, budget: &Budget) -> Result<Option<PromptMessage>, StageError> {
    if !using { return Ok(None); }
    Ok(prompt_settings.text("postEndInnerFormat", budget)?.filter(|text| text.len_units() != 0)
        .map(|text| PromptMessage::new(Role::System, text)))
}

/// The first template pass, or the `unformated` count without a template: the tokens of every prepared item.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn count_items(ctx: &mut Ctx, prompt: &Prompt, lore: &Placement, template: &Template, base: usize, db: &Settings<'_>,
    character: Character<'_>, prompt_settings: Fields<'_>, state: &mut CardState) -> Result<f64, StageError> {
    let budget = ctx.budget();
    let mut tokens = 0.0;
    let Some(cards) = &template.cards else {
        for group in prompt.groups.in_order() {
            for index in group { tokens += ctx.count(&prompt.arena[*index]).await?; }
        }
        return Ok(tokens);
    };
    for card in cards {
        budget.work(1)?;
        let messages = match card.kind {
            Kind::Persona => block(ctx, lore, copies(prompt, &prompt.groups.persona_prompt, &budget)?, card, None)?,
            Kind::Description => block(ctx, lore, description(prompt, base, card, &budget)?, card, None)?,
            Kind::AuthorNote => block(ctx, lore, copies(prompt, &prompt.groups.author_note, &budget)?, card, None)?,
            Kind::Lorebook => copies(prompt, &prompt.groups.lorebook, &budget)?,
            Kind::PostEverything => {
                for index in &prompt.groups.post_everything { tokens += ctx.count(&prompt.arena[*index]).await?; }
                post_end(template.using, prompt_settings, &budget)?.into_iter().collect()
            }
            Kind::Plain | Kind::Jailbreak | Kind::Cot => plain(ctx, lore, card, db, character, None)?.into_iter().collect(),
            Kind::ChatMl => chat_ml(ctx, card)?,
            // `unformated.chats` is still empty in this pass.
            Kind::Chat | Kind::Other => Vec::new(),
            Kind::Memory => { state.memory_card_used = true; Vec::new() }
            Kind::Cache => { state.has_cache_point = true; Vec::new() }
        };
        for message in &messages { tokens += ctx.count(message).await?; }
    }
    Ok(tokens)
}

/// `pushPrompts(cha)`: blank entries are skipped, and for the models that merge them a system entry joins the previous
/// system entry with the same `memo` and `name`. `source` is the part of the prompt the entries belong to, except for
/// lore and memory, which stay their own part wherever they are placed.
pub(crate) fn push_prompts(prompt: &mut Prompt, formated: &mut Vec<usize>, entries: &[usize], source: PromptSource, model: Model,
    budget: &Budget) -> Result<(), StageError> {
    for &index in entries {
        budget.work(1)?;
        let entry = &prompt.arena[index];
        if !crate::machine::sendable(entry) { continue; }
        let memory = entry.memo.as_ref().is_some_and(|memo| memo.equals_ascii(b"supaMemory") || memo.equals_ascii(b"hypaMemory"));
        let source = if prompt.lore.contains(&index) { PromptSource::Lorebook } else if memory { PromptSource::Memory } else { source };
        let part = Parts::part(entry, source, model.merges_system, budget)?;
        if !model.merges_system || entry.role != Role::System {
            formated.push(index);
            prompt.parts.push(index, part);
            continue;
        }
        let merge = formated.last().copied().filter(|last| {
            let previous = &prompt.arena[*last];
            previous.role == Role::System && same(&previous.memo, &entry.memo) && same(&previous.name, &entry.name)
        });
        match merge {
            // The same object can be pushed twice, so both sides are read before the write.
            Some(last) => {
                let joined = js::concat(&[&js::units(&prompt.arena[last].content, budget)?, &js::s("\n\n"),
                    &js::units(&prompt.arena[index].content, budget)?]);
                prompt.arena[last].content = js::text(&joined, budget)?;
                prompt.parts.merge(last, index, part, budget)?;
            }
            None => {
                formated.push(index);
                prompt.parts.push(index, part);
            }
        }
    }
    Ok(())
}

fn same(left: &Option<Text>, right: &Option<Text>) -> bool {
    match (left, right) { (None, None) => true, (Some(left), Some(right)) => left.equals(right), _ => false }
}

// `systemizeChat(chats)`, in place on the shared entries.
fn systemize(prompt: &mut Prompt, entries: &[usize], budget: &Budget) -> Result<(), StageError> {
    for &index in entries {
        let entry = &mut prompt.arena[index];
        if !matches!(entry.role, Role::User | Role::Assistant) { continue; }
        let content = js::units(&entry.content, budget)?;
        let name = entry.name.as_ref().map(|name| js::units(name, budget)).transpose()?;
        let named = entry.attr.as_ref().is_some_and(|attr| attr.iter().any(|value| value.equals_ascii(b"nameAdded")));
        let prefix = match name {
            Some(name) if name.starts_with(&js::s("example_")) => Some(name),
            _ if !named => Some(js::s(role_name(entry.role))),
            _ => None,
        };
        if let Some(prefix) = prefix { entry.content = js::text(&js::concat(&[&prefix, &js::s(": "), &content]), budget)?; }
        entry.role = Role::System;
        entry.memo = None;
        entry.name = None;
    }
    Ok(())
}

// Sets `cachePoint` on up to `depth` matching entries, walking back from the end.
fn mark_cache(prompt: &mut Prompt, formated: &[usize], depth: f64, matches: impl Fn(Role) -> bool) {
    let mut remaining = depth;
    for &index in formated.iter().rev() {
        if remaining == 0.0 { break; }
        if matches(prompt.arena[index].role) {
            prompt.arena[index].cache_point = Some(true);
            remaining -= 1.0;
        }
    }
}

// The chat card's `unformated.chats.slice(start, end)`, or `None` when `start >= end`.
fn chat_range(card: &Card, length: usize) -> Option<(usize, usize)> {
    let total = length as f64;
    let Bound::Number(mut start) = card.range_start else { return None };
    let mut end = match card.range_end { Bound::End => Some(total), Bound::Number(end) => end };
    if start == Some(-1000.0) {
        start = Some(0.0);
        end = Some(total);
    }
    if let Some(value) = start.filter(|value| *value < 0.0) { start = Some((total + value).max(0.0)); }
    if let Some(value) = end.filter(|value| *value < 0.0) { end = Some((total + value).max(0.0)); }
    if let (Some(start), Some(end)) = (start, end) { if start >= end { return None; } }
    let relative = |value: Option<f64>, absent: usize| -> usize {
        let Some(value) = value else { return absent };
        let value = if value.is_nan() { 0.0 } else { value.trunc() };
        if value < 0.0 { (total + value).max(0.0) as usize } else { value.min(total) as usize }
    };
    let (start, end) = (relative(start, 0), relative(end, length));
    Some((start, end.max(start)))
}

/// The second template pass, or the `formatingOrder` pass: the prompt array before its final trim.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn assemble(ctx: &mut Ctx, prompt: &mut Prompt, lore: &Placement, template: &Template, base: usize, memories: &[usize],
    db: &Settings<'_>, character: Character<'_>, prompt_settings: Fields<'_>, model: Model, state: &CardState,
    mut prompt_text: Option<&mut OwnedVec<Value>>) -> Result<Vec<usize>, StageError> {
    let budget = ctx.budget();
    let mut formated = Vec::new();
    let Some(cards) = &template.cards else {
        let order = db.get("formatingOrder", &budget)?.map(Value::stored_list).unwrap_or_default();
        for key in order {
            let key = js::stored_units(Some(key), &budget)?;
            if let Some((entries, source)) = prompt.groups.by_key(&key).map(|(entries, source)| (entries.clone(), source)) {
                push_prompts(prompt, &mut formated, &entries, source, model, &budget)?;
            }
        }
        let entries = prompt.groups.post_everything.clone();
        push_prompts(prompt, &mut formated, &entries, PromptSource::PostEverything, model, &budget)?;
        return Ok(formated);
    };
    let send_chat_as_system = template.using && prompt_settings.truthy("sendChatAsSystem", &budget)?;
    let automatic_cache = db.truthy("automaticCachePoint", &budget)?;
    for card in cards {
        budget.work(1)?;
        let added = match card.kind {
            Kind::Persona => block(ctx, lore, copies(prompt, &prompt.groups.persona_prompt, &budget)?, card, prompt_text.as_deref_mut())?,
            Kind::Description => block(ctx, lore, description(prompt, base, card, &budget)?, card, prompt_text.as_deref_mut())?,
            Kind::AuthorNote => block(ctx, lore, copies(prompt, &prompt.groups.author_note, &budget)?, card, prompt_text.as_deref_mut())?,
            Kind::Memory => block(ctx, lore, copies(prompt, memories, &budget)?, card, prompt_text.as_deref_mut())?,
            Kind::Lorebook => {
                let entries = prompt.groups.lorebook.clone();
                push_prompts(prompt, &mut formated, &entries, PromptSource::Lorebook, model, &budget)?;
                continue;
            }
            Kind::PostEverything => {
                let entries = prompt.groups.post_everything.clone();
                push_prompts(prompt, &mut formated, &entries, PromptSource::PostEverything, model, &budget)?;
                post_end(template.using, prompt_settings, &budget)?.into_iter().collect()
            }
            Kind::Plain | Kind::Jailbreak | Kind::Cot => plain(ctx, lore, card, db, character, prompt_text.as_deref_mut())?.into_iter().collect(),
            Kind::ChatMl => chat_ml(ctx, card)?,
            Kind::Chat => {
                let Some((start, end)) = chat_range(card, prompt.groups.chats.len()) else { continue };
                let entries = prompt.groups.chats[start..end].to_vec();
                if send_chat_as_system && !card.original_on_system { systemize(prompt, &entries, &budget)?; }
                push_prompts(prompt, &mut formated, &entries, PromptSource::Chat, model, &budget)?;
                if automatic_cache && !state.has_cache_point { mark_cache(prompt, &formated, 3.0, |role| role == Role::User); }
                continue;
            }
            Kind::Cache => {
                let role = card.role.as_deref();
                mark_cache(prompt, &formated, card.depth, |entry| {
                    role.is_some_and(|role| js::equals(role, "all") || js::equals(role, role_name(entry)))
                });
                continue;
            }
            Kind::Other => continue,
        };
        let entries: Vec<usize> = added.into_iter().map(|entry| prompt.add(entry)).collect();
        let source = match card.kind {
            Kind::Persona => PromptSource::Persona,
            Kind::Description => {
                // The card's entries are copies of the group's, in its order.
                for (at, &entry) in entries.iter().enumerate() {
                    if prompt.lore.contains(&prompt.groups.description[at]) { prompt.lore.insert(entry); }
                }
                PromptSource::Description
            }
            Kind::AuthorNote => PromptSource::AuthorNote,
            Kind::Memory => PromptSource::Memory,
            Kind::PostEverything => PromptSource::PostEverything,
            _ => PromptSource::Prompt,
        };
        push_prompts(prompt, &mut formated, &entries, source, model, &budget)?;
    }
    Ok(formated)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(units: &[u16]) -> String { String::from_utf16_lossy(units) }

    #[test]
    fn position_markers_resolve_to_nothing_across_rounds() {
        let budget = crate::machine::tests::budget();
        let resolve = |input: &str| text(&Placement::new(Vec::new()).resolve(&js::s(input), &budget).unwrap());
        assert_eq!(resolve("a{{position::x}}b"), "ab");
        // A removal can join a new marker; a marker with a line break inside stays.
        assert_eq!(resolve("{{posi{{position::a}}tion::b}}c"), "c");
        assert_eq!(resolve("{{position::}}}x"), "x");
        assert_eq!(resolve("{{position::a\nb}}"), "{{position::a\nb}}");
    }

    fn fragment(position: &str, content: &str, budget: &Budget) -> risunest_ir::stage::LoreFragment {
        let text = |value| Text::from_str(value, budget).unwrap();
        risunest_ir::stage::LoreFragment { position: text(position), prompt: text(content), role: Role::System,
            depth: 0.0, order: 0.0, priority: 0.0, tokens: 0, source: text("synthetic"), inject: None }
    }

    #[test]
    fn named_positions_join_literal_sources_and_stop_after_five_rounds() {
        let budget = crate::machine::tests::budget();
        let lore = Placement::new(vec![
            fragment("pt_name", "$&", &budget), fragment("pt_name", "{{position::tail}}", &budget),
            fragment("pt_tail", "end", &budget), fragment("pt_cycle", "C{{position::cycle}}", &budget),
            fragment("pt_one", "{{position::two}}", &budget), fragment("pt_two", "{{position::three}}", &budget),
            fragment("pt_three", "{{position::four}}", &budget), fragment("pt_four", "{{position::five}}", &budget),
            fragment("pt_five", "5{{position::six}}", &budget), fragment("pt_six", "6", &budget),
        ]);
        let resolve = |input: &str| text(&lore.resolve(&js::s(input), &budget).unwrap());
        assert_eq!(resolve("{{position::name}}/{{position::missing}}"), "$&\nend/");
        assert_eq!(resolve("{{position::cycle}}"), "CCCCC");
        assert_eq!(resolve("{{position::one}}"), "5");
        assert_eq!(resolve("{{position::tail\n}}"), "{{position::tail\n}}");
    }

    #[test]
    fn injections_use_ordered_first_replacement_before_position_resolution() {
        use risunest_ir::stage::{InjectOperation, LoreInject};
        let budget = crate::machine::tests::budget();
        let inject = |operation, param, content, location, lore| {
            let mut entry = fragment("", content, &budget);
            entry.inject = Some(LoreInject { operation, location: Text::from_str(location, &budget).unwrap(),
                param: Text::from_str(param, &budget).unwrap(), lore });
            entry
        };
        let lore = Placement::new(vec![
            inject(InjectOperation::Replace, "x", "[$$][$&][$`][$']", "main", false),
            inject(InjectOperation::Prepend, "", "P", "main", false),
            inject(InjectOperation::Append, "", "{{position::tail}}", "main", false),
            inject(InjectOperation::Append, "", "wrong site", "persona", false),
            inject(InjectOperation::Append, "", "already applied", "main", true),
            fragment("pt_tail", "T", &budget),
        ]);
        assert_eq!(text(&lore.position(&js::s("x-x"), Some(&js::s("main")), &budget).unwrap()), "P [$][x][][-x]-x T");
        assert_eq!(text(&lore.position(&js::s("x-x"), None, &budget).unwrap()), "x-x");
        let empty = Placement::new(vec![inject(InjectOperation::Replace, "", "<$&$`$'>", "main", false)]);
        assert_eq!(text(&empty.position(&js::s("x-x"), Some(&js::s("main")), &budget).unwrap()), "<x-x>x-x");
    }

    #[test]
    fn a_nonempty_memory_block_skips_injections_and_named_positions() {
        use risunest_cbs_experimental::cbs::processor::{Processor, Snapshot};
        use risunest_ir::stage::{InjectOperation, LoreInject};
        let (mut ctx, budget) = crate::machine::tests::text_context();
        ctx.stages.text = Box::new(Processor::new(Snapshot::default(), risunest_ir::rng::Tape::new(vec![0.1, 0.75, 0.1, 0.1])));
        let mut injection = fragment("", "must not appear", &budget);
        injection.inject = Some(LoreInject { operation: InjectOperation::Append, location: Text::from_str("memory", &budget).unwrap(),
            param: Text::from_str("", &budget).unwrap(), lore: false });
        let lore = Placement::new(vec![injection, fragment("pt_named", "must not resolve", &budget)]);
        let mut card = Card::new(Kind::Memory);
        card.inner = Some(js::s("{{random::Memory::Stored}} {{slot}} {{position::named}}"));
        card.role2 = Some(Role::Assistant);
        let mut entries = OwnedVec::new(&budget).unwrap();
        let input = ["summary.", "second."].map(|s| message(Role::System, &js::s(s), &budget).unwrap());
        let messages = block(&mut ctx, &lore, Vec::from(input), &card, Some(&mut entries)).unwrap();
        assert_eq!(text(&js::units(&messages[0].content, &budget).unwrap()), "Memory summary. {{position::named}}");
        let stored = risunest_ir::json::stringify(&Value::Array(entries), &budget).unwrap().unwrap();
        assert_eq!(text(&js::units(&stored, &budget).unwrap()), concat!(
            r#"[{"role":"assistant","content":"Stored {{slot}} {{position::named}}"},"#,
            r#"{"role":"assistant","content":"Memory {{slot}} {{position::named}}"}]"#,
        ), "memory prompt text");
        assert_eq!(text(&js::units(&messages[1].content, &budget).unwrap()), "Memory second. {{position::named}}");
    }

    #[test]
    fn plain_prompt_text_reparses_the_rendered_card() {
        use risunest_cbs_experimental::cbs::processor::{Processor, Snapshot};
        use risunest_records::root::Root;
        let (mut ctx, budget) = crate::machine::tests::text_context();
        let snapshot = Snapshot { user: js::s("{{random::one::two}}"), ..Snapshot::default() };
        ctx.stages.text = Box::new(Processor::new(snapshot, risunest_ir::rng::Tape::new(vec![0.75])));
        let empty = Value::Object(OwnedVec::new(&budget).unwrap());
        let db = Settings::derive(Root::new(&empty).unwrap(), None, &budget).unwrap();
        let character = Character::new(&empty).unwrap();
        let lore = Placement::new(Vec::new());
        let mut entries = OwnedVec::new(&budget).unwrap();
        let mut card = Card::plain("main");
        card.text = Some(js::s("  Hello {{user}}  "));
        let wire = plain(&mut ctx, &lore, &card, &db, character, Some(&mut entries)).unwrap().unwrap();
        assert_eq!(text(&js::units(&wire.content, &budget).unwrap()), "  Hello {{random::one::two}}  ");
        card.text = Some(js::s(" \t "));
        plain(&mut ctx, &lore, &card, &db, character, Some(&mut entries)).unwrap();
        card.type2 = Some(js::s("globalNote"));
        card.text = Some(js::s("Global"));
        plain(&mut ctx, &lore, &card, &db, character, Some(&mut entries)).unwrap();
        let stored = risunest_ir::json::stringify(&Value::Array(entries), &budget).unwrap().unwrap();
        assert_eq!(text(&js::units(&stored, &budget).unwrap()), r#"[{"role":"system","content":"Hello two"}]"#, "plain prompt text");
    }

    #[test]
    fn chat_ranges_follow_the_js_comparisons() {
        let card = |start: Option<f64>, end: Bound| {
            let mut card = Card::new(Kind::Chat);
            card.range_start = Bound::Number(start);
            card.range_end = end;
            card
        };
        assert_eq!(chat_range(&card(Some(0.0), Bound::End), 5), Some((0, 5)));
        assert_eq!(chat_range(&card(Some(-1000.0), Bound::Number(Some(1.0))), 5), Some((0, 5)));
        assert_eq!(chat_range(&card(Some(-2.0), Bound::End), 5), Some((3, 5)));
        assert_eq!(chat_range(&card(Some(-9.0), Bound::Number(Some(-1.0))), 5), Some((0, 4)));
        assert_eq!(chat_range(&card(Some(3.0), Bound::Number(Some(3.0))), 5), None);
        assert_eq!(chat_range(&card(None, Bound::Number(None)), 5), Some((0, 5)));
        assert_eq!(chat_range(&card(Some(1.0), Bound::Number(Some(9.0))), 5), Some((1, 5)));
    }
}
