//! Chat history formatting and selection.

use crate::items::{closing, Template};
use crate::machine::{js, message, pinned_assets, Ctx, Prompt, PromptAssets};
use risunest_ir::chat::{Multimodal, MultimodalData, MultimodalKind, PromptMessage, Role};
use risunest_ir::history::{HistorySource, PreparedWriter, Projection};
use risunest_ir::thoughts::take_thoughts;
use risunest_ir::rng::{uuid_v4, OsEntropy};
use risunest_ir::stage::{CbsConditions, Effect, HostReply, HostRequest, InlayAnswer, InlayMedia, InlayRead,
    MessageEdit, ScriptMode, ScriptRequest, StageError, TextContext};
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_records::character::Character;
use risunest_records::conversation::Conversation;
use risunest_records::history::History;
use risunest_records::message::{Disabled, Message};
use risunest_records::root::{copy, is_text, Fields};
use risunest_records::settings::Settings;

/// CBS runs over all loaded rows, including disabled ones. A complete chat exposes each changed row to the next
/// parse. A history window keeps the original rows visible until its range edit, while variables are live in both.
pub(crate) fn parse_current_chat(ctx: &mut Ctx, rows: &[Message<'_>], history_start: Option<usize>) -> Result<(), StageError> {
    let budget = ctx.budget();
    let mut pending = Vec::new();
    let mut parse = |ctx: &mut Ctx, local_index: usize, data: Option<&Value>| -> Result<(), StageError> {
        let data = js::stored_units(data, &budget)?;
        let parsed = ctx.parse(&data, TextContext { run_var: true, ..TextContext::default() })?;
        if parsed == data { return Ok(()); }
        let index = history_start.unwrap_or_default().checked_add(local_index)
            .ok_or_else(|| crate::machine::invalid("history-start"))?;
        let edit = Effect::Message(MessageEdit::SetData { index: index as f64, data: Value::Text(js::text(&parsed, &budget)?) });
        if history_start.is_some() { pending.push(edit); }
        else { ctx.absorb(Some(edit), false)?; }
        Ok(())
    };
    if let Some(history) = &ctx.history {
        let rows = history.fork(&budget)?;
        let mut index = rows.floor();
        while index < rows.len() {
            let span = rows.span(index..rows.len(), &budget)?;
            if !span.parse_identity {
                for at in index..span.end {
                    if !rows.span(at..at + 1, &budget)?.parse_identity && rows.is_record(at, &budget)? {
                        let data = rows.row(at, Projection::Field("data"), &budget)?;
                        parse(ctx, at - rows.floor(), Some(&data))?;
                    }
                }
            }
            index = span.end;
        }
    } else {
        for (local_index, row) in rows.iter().enumerate() {
            if row.fields().value().object().is_some() { parse(ctx, local_index, row.data(&budget)?)?; }
        }
    }
    ctx.absorb(pending, false)
}

/// `selectPromptHistory`: the history after the last `allBefore` message, without disabled messages.
#[derive(Debug)]
pub(crate) struct Selection {
    pub(crate) start: usize,
    pub(crate) reset_by_all_before: bool,
    /// Enabled messages after `start`.
    pub(crate) message_count: usize,
}

pub(crate) fn select(rows: &[Message<'_>], budget: &Budget) -> Result<Selection, StageError> {
    let mut selection = Selection { start: 0, reset_by_all_before: false, message_count: 0 };
    for (index, row) in rows.iter().enumerate().rev() {
        budget.work(1)?;
        match row.disabled(budget)? {
            Disabled::Yes => {}
            Disabled::AllBefore => { selection.start = index + 1; selection.reset_by_all_before = true; break; }
            Disabled::No => selection.message_count += 1,
        }
    }
    Ok(selection)
}

pub(crate) fn select_history(history: &History, budget: &Budget) -> Result<Selection, StageError> {
    let mut selection = Selection { start: 0, reset_by_all_before: false, message_count: 0 };
    let mut index = history.floor();
    while index < history.len() {
        let span = history.span(index..history.len(), budget)?;
        if let Some(reset) = span.last_reset {
            selection.start = reset + 1 - history.floor();
            selection.reset_by_all_before = true;
            selection.message_count = 0;
        }
        selection.message_count = selection.message_count.checked_add(span.enabled)
            .ok_or_else(|| crate::machine::invalid("history-count"))?;
        index = span.end;
    }
    Ok(selection)
}

/// The selected stored greeting. A missing or out-of-range alternate supplies empty text.
pub(crate) fn greeting_source(character: Character<'_>, conversation: Conversation<'_>, budget: &Budget) -> Result<Text, StageError> {
    let index = conversation.greeting_index(budget)?;
    character.greeting(index, budget)?.unwrap_or(&Value::Undefined).stored_text(budget)?
        .map_or_else(|| Ok(Text::from_str("", budget)?), Ok)
}

/// The greeting from [`greeting_source`] through CBS and `editprocess`.
pub(crate) async fn greeting(ctx: &mut Ctx, greeting: &Text, character: Character<'_>, template: &Template,
    prompt_settings: Fields<'_>) -> Result<PromptMessage, StageError> {
    let budget = ctx.budget();
    let parsed = ctx.parse_plain(&js::units(greeting, &budget)?)?;
    let request = ScriptRequest { mode: ScriptMode::EditProcess, input: js::text(&parsed, &budget)?, chat_index: -1,
        conditions: CbsConditions::default() };
    let mut content = ctx.script(request, None).await?;
    let budget = ctx.budget();
    let mut entry = message(Role::Assistant, &[], &budget)?;
    if template.using && prompt_settings.truthy("sendName", &budget)? {
        content = js::concat(&[&js::units(&character.name(&budget)?, &budget)?, &js::s(": "), &content]);
        entry.attr = Some(vec![Text::from_str("nameAdded", &budget)?]);
    }
    entry.content = js::text(&content, &budget)?;
    Ok(entry)
}

/// The inlay markers in a history message: `/{{(inlay|inlayed|inlayeddata)::(.+?)}}/g` as `(start, end, data)`.
fn inlays(text: &[u16]) -> Vec<(usize, usize, bool)> {
    let mut output = Vec::new();
    let mut from = 0;
    let open = js::s("{{inlay");
    while let Some(at) = js::find(text, &open, from) {
        let rest = &text[at + open.len()..];
        let (data, name) = if rest.starts_with(&js::s("::")) { (false, 0) }
            else if rest.starts_with(&js::s("ed::")) { (false, 2) }
            else if rest.starts_with(&js::s("eddata::")) { (true, 6) }
            else { from = at + 1; continue };
        let start = at + open.len() + name + 2;
        match closing(text, start, false) {
            Some(end) => { output.push((at, end + 2, data)); from = end + 2; }
            None => from = at + 1,
        }
    }
    output
}

// `/\{\{asset_?prompt::(.+?)\}\}/gmsiu` matches as `(start, end, name)`; `i` with `u` also folds U+017F to `s`.
fn asset_prompts(text: &[u16]) -> Vec<(usize, usize, js::S)> {
    fn letter(unit: u16, expected: u8) -> bool {
        let lower = if (0x41..=0x5a).contains(&unit) { unit + 0x20 } else { unit };
        lower == u16::from(expected) || (expected == b's' && unit == 0x17f)
    }
    fn word(text: &[u16], at: usize, expected: &str) -> Option<usize> {
        let end = at + expected.len();
        (end <= text.len() && expected.bytes().zip(&text[at..end]).all(|(expected, unit)| letter(*unit, expected))).then_some(end)
    }
    let mut output = Vec::new();
    let mut at = 0;
    while at + 1 < text.len() {
        let matched = (|| {
            if text[at] != 0x7b || text[at + 1] != 0x7b { return None; }
            let mut index = word(text, at + 2, "asset")?;
            if text.get(index) == Some(&0x5f) && word(text, index + 1, "prompt").is_some() { index += 1; }
            let index = word(text, index, "prompt")?;
            if !text[index..].starts_with(&js::s("::")) { return None; }
            let end = closing(text, index + 2, true)?;
            Some((at, end + 2, text[index + 2..end].to_vec()))
        })();
        match matched {
            Some(found) => { at = found.1; output.push(found); }
            None => at += 1,
        }
    }
    output
}

fn asset(name: &[u16], character: Character<'_>, assets: &PromptAssets, modules: &[Value], budget: &Budget) -> Result<Option<Text>, StageError> {
    let path = |value: Option<&Value>| -> Result<Option<Text>, StageError> {
        Ok(Some(value.unwrap_or(&Value::Undefined).stored_text(budget)?.unwrap_or(Text::from_str("", budget)?)))
    };
    let find = |value: Option<&Value>| -> Result<Option<Text>, StageError> {
        if let Some(list) = pinned_assets(assets, value, budget)? { return list.path(name, budget); }
        for entry in value.map_or(&[][..], Value::stored_list) {
            budget.work(1)?;
            let row = entry.stored_list();
            let Some(Value::Text(key)) = row.first() else { continue };
            if key.len_units() == name.len() && key.units().eq(name.iter().copied()) { return path(row.get(1)); }
        }
        Ok(None)
    };
    if let Some(path) = find(character.get("additionalAssets", budget)?)? { return Ok(Some(path)); }
    for module in modules {
        if let Some(path) = find(module.get(b"assets", budget)?)? { return Ok(Some(path)); }
    }
    if js::equals(name, "icon") { return path(character.get("image", budget)?); }
    Ok(None)
}

async fn read(ctx: &mut Ctx, request: InlayRead) -> Result<InlayAnswer, StageError> {
    match ctx.host(HostRequest::Inlay(request))?.await {
        HostReply::Failed { message } | HostReply::Inlay(InlayAnswer::Failed { message }) =>
            Err(StageError::Host(message.units().collect())),
        HostReply::Inlay(answer) => Ok(answer),
        HostReply::Unsupported(name) => Err(StageError::Unsupported(name)),
        HostReply::Cancelled => Err(StageError::Cancelled),
        _ => Err(crate::machine::invalid("inlay reply")),
    }
}

// TS applies four first-occurrence replacements even when the captured id itself contains marker syntax.
fn inlay_id(marker: &[u16], budget: &Budget) -> Result<Text, StageError> {
    let mut id = marker.to_vec();
    for pattern in ["{{inlayed::", "{{inlay::", "}}", "{{inlayeddata::"] {
        id = js::replace(&id, &js::s(pattern), &[], false, budget)?;
    }
    js::text(&id, budget)
}

fn inline(kind: MultimodalKind, data: Text, width: Option<f64>, height: Option<f64>) -> Multimodal {
    Multimodal { kind, data: MultimodalData::Inline(data), width, height, extra: Vec::new() }
}

fn apply_inlay(content: &mut js::S, media: &mut Vec<Multimodal>, marker: &[u16], answer: InlayAnswer, budget: &Budget)
    -> Result<(), StageError> {
    match answer {
        InlayAnswer::Image { data, width, height } => media.push(inline(MultimodalKind::Image, data, width, height)),
        InlayAnswer::Media { kind, data } => {
            if media.is_empty() {
                let kind = match kind { InlayMedia::Video => MultimodalKind::Video, InlayMedia::Audio => MultimodalKind::Audio };
                media.push(inline(kind, data, None, None));
            }
        }
        InlayAnswer::Signature { text } => media.push(inline(MultimodalKind::Signature, text, None, None)),
        InlayAnswer::Caption { text } => {
            content.push(b'[' as u16);
            content.extend(text.units());
            content.push(b']' as u16);
        }
        InlayAnswer::Missing => {}
        _ => return Err(StageError::Invalid("inlay-answer".into())),
    }
    *content = js::replace(content, marker, &[], false, budget)?;
    Ok(())
}

async fn resolve_inlays(ctx: &mut Ctx, input: js::S, is_character: bool, media: &mut Vec<Multimodal>)
    -> Result<js::S, StageError> {
    let found = inlays(&input);
    if found.is_empty() { return Ok(input); }
    // Character rows lose all markers up front, then lose the first occurrence of each bare id after its read.
    let mut content = if is_character { remove(&input, found.iter().map(|(start, end, _)| (*start, *end))) }
        else { input.clone() };
    for (start, end, data) in found {
        let marker = if !is_character { &input[start..end] }
            else if data { &input[start + "{{inlayeddata::".len()..end - 2] }
            else { continue };
        let id = inlay_id(marker, &ctx.budget())?;
        let answer = read(ctx, InlayRead::Inlay { id }).await?;
        apply_inlay(&mut content, media, marker, answer, &ctx.budget())?;
    }
    Ok(content)
}

async fn resolve_assets(ctx: &mut Ctx, input: js::S, character: Character<'_>, assets: &PromptAssets, modules: &[Value], media: &mut Vec<Multimodal>)
    -> Result<js::S, StageError> {
    let prompts = asset_prompts(&input);
    if prompts.is_empty() { return Ok(input); }
    for (_, _, name) in &prompts {
        let budget = ctx.budget();
        let Some(path) = asset(name, character, assets, modules, &budget)? else { continue };
        match read(ctx, InlayRead::AssetImage { path }).await? {
            InlayAnswer::Image { data, .. } => media.push(inline(MultimodalKind::Image, data, None, None)),
            InlayAnswer::Missing => {}
            _ => return Err(crate::machine::invalid("asset image reply")),
        }
    }
    Ok(remove(&input, prompts.iter().map(|(start, end, _)| (*start, *end))))
}

/// `promptSettings?.maxThoughtTagDepth ?? -1` as the depth check computes with it: `depth === -1 || depth - count <=
/// index` reads any other value as `Number(depth)`, and one equal to -1 keeps every thought as well.
pub(crate) fn max_thought_depth(prompt_settings: Fields<'_>, budget: &Budget) -> Result<f64, StageError> {
    Ok(prompt_settings.number("maxThoughtTagDepth", budget)?.unwrap_or(-1.0))
}

fn remove(text: &[u16], ranges: impl Iterator<Item = (usize, usize)>) -> js::S {
    let mut output = Vec::with_capacity(text.len());
    let mut last = 0;
    for (start, end) in ranges {
        output.extend_from_slice(&text[last..start]);
        last = end;
    }
    output.extend_from_slice(&text[last..]);
    output
}

#[derive(Clone, Copy)]
pub(crate) struct ScriptHistory<'a> {
    pub(crate) source: Option<&'a History>,
    pub(crate) conversation: Conversation<'a>,
    pub(crate) character: Character<'a>,
    pub(crate) adopted: Option<&'a Value>,
    /// The stored position of the first loaded row, where message edits land.
    pub(crate) offset: usize,
    /// The number scripts see on the first enabled row: the enabled rows a saved summary covers. `None` in an explicit
    /// window, where scripts see stored positions.
    pub(crate) ordinal_start: Option<usize>,
    pub(crate) effects_start: usize,
    /// The first row the prompt keeps. An earlier one runs for its effects unless it is plain, and is not counted.
    pub(crate) keep_from: usize,
}

impl ScriptHistory<'_> {
    pub(crate) fn repeat_back(self, chat_index: i64, effects: &[Effect], budget: &Budget) -> Result<HostReply, StageError> {
        let offset = self.offset;
        let target = chat_index - offset as i64;
        let (row, reply) = match self.source {
            Some(source) => crate::response::history_repeat_back(self.conversation.value(), self.character.value(), source, Some(target), budget)?,
            None => crate::response::repeat_back_source(self.conversation.value(), self.character.value(), self.adopted, target, budget)?,
        };
        // The adopted rows already contain the start trigger's writes. Overlay only later injections.
        if let Some(row) = row {
            for effect in effects[self.effects_start..].iter().rev() {
                budget.work(1)?;
                if let Effect::Message(MessageEdit::SetData { index, data: Value::Text(text) }) = effect {
                    if *index == (offset + row) as f64 { return Ok(HostReply::Value(Value::Text(text.copy(budget)?))); }
                }
            }
        }
        Ok(reply)
    }
}

/// The prompt history loop: each selected message through CBS, `editprocess`, the name template, thoughts and asset
/// prompts, counted as it is added to `chats`. Returns the tokens it adds.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn messages<'a>(ctx: &mut Ctx, prompt: &mut Prompt, chats: &mut Vec<usize>, raw_memos: &mut OwnedVec<(usize, &'a Value)>,
    rows: &[Message<'a>], selection: &Selection, history: ScriptHistory<'_>, db: &Settings<'_>, template: &Template, prompt_settings: Fields<'_>,
    max_thought_depth: f64, assets: &PromptAssets, modules: &[Value], mut writer: Option<&mut dyn PreparedWriter>, reuse_counts: bool,
    owned_memos: &mut OwnedVec<(usize, Value)>, counted_rows: &mut OwnedVec<(usize, u32)>)
    -> Result<f64, StageError> {
    let ScriptHistory { character, offset, ordinal_start, keep_from, .. } = history;
    let budget = ctx.budget();
    let send_name = template.using && prompt_settings.truthy("sendName", &budget)?;
    let mut tokens = 0.0;
    let message_count = match history.source {
        Some(source) => source.len(),
        None => offset.checked_add(rows.len()).ok_or_else(|| crate::machine::invalid("history-start"))?,
    };
    let covered = ordinal_start.unwrap_or_default();
    let mut relative = covered;
    let mut next = offset + selection.start;
    while next < message_count {
        let absolute = next;
        if let Some(source) = history.source.filter(|_| absolute < keep_from) {
            let mut span = source.span(absolute..keep_from, &budget)?;
            if !span.plain_body { span = source.span(absolute..absolute + 1, &budget)?; }
            if span.plain_body {
                relative += span.enabled;
                next = span.end;
                continue;
            }
        }
        next += 1;
        let local_index = absolute - offset;
        let loaded;
        let row = if let Some(source) = history.source {
            let disabled = source.row(absolute, Projection::Field("disabled"), &budget)?;
            if matches!(disabled, Value::Bool(true)) { continue; }
            loaded = source.row(absolute, Projection::Prompt, &budget)?;
            Message::new(&loaded)?
        } else { rows[local_index] };
        if row.disabled(&budget)? != Disabled::No { continue; }
        let index = relative;
        relative += 1;
        let budget = ctx.budget();
        // Start can replace the history. Assign only the row reached, before CBS reads it, at its stored position.
        let memo = row.id(&budget)?;
        let entry_memo = if row.fields().value().object().is_some() && (memo.is_none() || is_text(memo, "")) {
            let chat_id = uuid_v4(&mut OsEntropy, &budget)?;
            ctx.record(Effect::Message(MessageEdit::SetId { index: absolute as f64, chat_id: chat_id.copy(&budget)? }))?;
            Some(chat_id)
        } else {
            memo.unwrap_or(&Value::Undefined).stored_text(&budget)?
        };
        let role = row.role(&budget)?;
        let is_character = role.equals_ascii(b"char");
        let mut entry_role = if role.equals_ascii(b"user") { Role::User } else { Role::Assistant };
        let data = js::stored_units(row.data(&budget)?, &budget)?;
        let parsed = ctx.parse(&data, TextContext { role: Some(role.copy(&budget)?), ..TextContext::default() })?;
        // Full chats expose a filtered ordinal to scripts, but inject edits the stored row.
        let script_index = i64::try_from(if ordinal_start.is_some() { index } else { absolute })
            .map_err(|_| crate::machine::invalid("history-start"))?;
        if !ctx.stages.scripts.set_prompt_message(message_count, absolute) {
            return Err(crate::machine::invalid("prompt-scripts-busy"));
        }
        let request = ScriptRequest { mode: ScriptMode::EditProcess, input: js::text(&parsed, &budget)?, chat_index: script_index,
            conditions: CbsConditions { first_message: None, chat_role: Some(role) } };
        let processed = ctx.script(request, Some(history)).await?;
        let mut media = Vec::new();
        let mut content = resolve_inlays(ctx, processed, is_character, &mut media).await?;
        let budget = ctx.budget();
        if send_name {
            let mut form = js::stored_units(db.get("messageNameTemplate", &budget)?, &budget)?;
            if form.is_empty() { form = js::s("<{{char}}'s Message>\n{{slot}}\n</{{char}}'s Message>"); }
            let form = ctx.parse_plain(&form)?;
            content = js::replace(&form, &js::s("{{slot}}"), &content, false, &budget)?;
            let named = db.get("namedMessageRole", &budget)?;
            entry_role = [("user", Role::User), ("assistant", Role::Assistant), ("system", Role::System)].into_iter()
                .find(|(name, _)| is_text(named, name)).map_or(Role::Assistant, |(_, role)| role);
        }
        let (rest, thoughts) = take_thoughts(&content, true, &budget)?;
        content = rest;
        let keep = max_thought_depth == -1.0 || max_thought_depth - (covered + selection.message_count) as f64 <= index as f64;
        let thoughts = if keep { thoughts.iter().map(|thought| js::text(thought, &budget)).collect::<Result<Vec<_>, _>>()? } else { Vec::new() };
        content = resolve_assets(ctx, content, character, assets, modules, &mut media).await?;
        let budget = ctx.budget();
        let mut entry = message(entry_role, &content, &budget)?;
        entry.memo = entry_memo;
        entry.attr = Some(Vec::new());
        if !media.is_empty() { entry.multimodals = Some(media); }
        entry.thoughts = Some(thoughts);
        if absolute < keep_from { continue; }
        let counted = match counted_rows.as_slice().last() {
            Some(&(at, count)) if at == absolute => {
                counted_rows.truncate(counted_rows.as_slice().len() - 1);
                f64::from(count)
            }
            _ => ctx.count(&entry).await?,
        };
        tokens += counted;
        if let Some(writer) = writer.as_deref_mut() {
            let raw = memo.filter(|value| !matches!(value, Value::Text(_))).map(|value| copy(value, &budget)).transpose()?;
            writer.append(entry, raw, reuse_counts.then_some(counted as u32), &budget)?;
            continue;
        }
        let index = prompt.add(entry);
        if let Some(raw) = memo.filter(|value| !matches!(value, Value::Text(_))) {
            if history.source.is_some() { owned_memos.push((index, copy(raw, &budget)?))?; }
            else if let Some(raw) = rows[local_index].id(&budget)? { raw_memos.push((index, raw))?; }
        }
        chats.push(index);
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(text: &str) -> (Vec<(usize, usize, bool)>, Vec<(usize, usize, String)>) {
        let units = js::s(text);
        (inlays(&units), asset_prompts(&units).into_iter().map(|(start, end, name)| (start, end, String::from_utf16(&name).unwrap())).collect())
    }

    #[test]
    fn nested_marker_replacements_also_apply_to_a_bare_character_id() {
        let budget = crate::machine::tests::budget();
        for marker in ["{{inlayed::{{inlay::k}}", "{{inlay::k"] {
            assert!(inlay_id(&js::s(marker), &budget).unwrap().equals_ascii(b"k"));
        }
    }

    #[test]
    fn character_id_is_removed_once_even_when_the_caption_supplies_it() {
        let budget = crate::machine::tests::budget();
        let mut content = js::s("left ");
        let mut media = Vec::new();
        let answer = InlayAnswer::Caption { text: Text::from_str("ab ab", &budget).unwrap() };
        apply_inlay(&mut content, &mut media, &js::s("ab"), answer, &budget).unwrap();
        assert_eq!(content, js::s("left [ ab]"));
        assert!(media.is_empty());
    }

    #[test]
    fn inlay_and_asset_markers_follow_their_patterns() {
        assert_eq!(view("a{{inlay::x}}{{inlayeddata::y}}{{inlayed::\n}}").0, vec![(1, 13, false), (13, 31, true)]);
        assert_eq!(view("{{ASSET_PROMPT::a\nb}}{{aſſetprompt::c}}{{asset_prompt::}}").1,
            vec![(0, 21, "a\nb".into()), (21, 39, "c".into())]);
        assert_eq!(view("{{asset_prompt::}}}").1, vec![(0, 19, "}".into())]);
    }
}
