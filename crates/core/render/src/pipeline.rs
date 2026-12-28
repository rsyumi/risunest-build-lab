//! One display render of `parseMarkdownForDisplay` (`src/ts/parser/parser.svelte.ts`), from the message text to the
//! HTML that `trimMarkdown` sanitizes (or that `notrim` returns), with every stage in the app's order: the asset tags,
//! the `editdisplay` scripts, the asset tags again when the scripts changed the text, inlays, thoughts and tool calls,
//! styles, then `renderHighlightableMarkdown` with its KaTeX spans and highlight placeholders.
//!
//! What the stages read from the host comes back as answers: the asset index lookups and URLs of each asset pass, the
//! `processScriptFull(char, data, 'editdisplay', ...)` result (Lua edit listeners, the display trigger, plugins and
//! regex scripts all run there), the stored inlays, the KaTeX results and the highlight.js results. Each request
//! depends on the answer before it, so a render takes them one at a time.
//!
//! Two forms run the same stages. [`DisplaySession`] keeps what each stage computed and takes one [`DisplayReply`]
//! per request, so every stage runs once and the host sends the message once. [`render_display`] is stateless: it
//! takes every answer given so far and reruns the stages before the first request it cannot answer.
//!
//! The stages see a short mark in place of the middle of each long Base64 run. What leaves this module has the run.

use crate::assets::{asset_name_ranges, parse_additional_assets, AssetAnswers, AssetCharacter, AssetInputs, AssetLookup, AssetMode, AssetPath, AssetStep, AssetUrlRequest};
use crate::display::{find_math, render_display_markdown, QuoteSettings};
use crate::error::{RenderError, Result};
use crate::held::Held;
use crate::highlight::{locate_highlights, splice_highlights, Highlight, HighlightKind};
use crate::js_engine::JsEngine;
use crate::stages::{encode_style, find_inlays, parse_inlay_assets, parse_thoughts_and_tools, InlayEntry, InlayInputs, InlayRegistration, ThoughtLabels,
    ThoughtMode};
use crate::style::has_risu_style;
use crate::utils::units_of;
use crate::Engine;
use risunest_ir::{Budget, Text};

/// `parseMarkdownForDisplay`'s `mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayMode {
    /// Markdown, then `trimMarkdown`.
    Normal,
    /// No Markdown, background asset markup, then `trimMarkdown`.
    Back,
    /// No Markdown, then `trimMarkdown`.
    Pretranslate,
    /// Markdown, returned without `trimMarkdown`.
    Notrim,
}

/// The language strings the render reads.
pub struct DisplayLabels<'a> {
    /// `language.cot`.
    pub cot: &'a Text,
    /// `language.toolCalled`.
    pub tool_called: &'a Text,
    /// `language.error`.
    pub error: &'a Text,
}

pub struct DisplayInput<'a> {
    pub text: &'a Text,
    pub mode: DisplayMode,
    /// The character the message renders for, or `None` when `charArg` names none: then no asset tag is read and no
    /// script runs.
    pub character: Option<&'a AssetCharacter<'a>>,
    /// `renderContext.hideAllImages ?? DBState.db.hideAllImages`.
    pub hide_all_images: bool,
    /// The slot the render's inlay registry hands out next, `None` when it is disposed.
    pub first_slot: Option<u64>,
    /// `CSS.supports` for the image reservation properties in the WebView.
    pub image_reservation: bool,
    /// `renderContext.streamingThoughtMode ?? 'off'`.
    pub thought_mode: ThoughtMode,
    pub labels: DisplayLabels<'a>,
    /// The quotes of `renderContext.markdownSettings`, or of `DBState.db` when that is undefined.
    pub quotes: &'a QuoteSettings,
    pub js: &'a JsEngine,
}

/// The host's answers so far, each `None` until the render has asked for it.
#[derive(Debug, Clone, Copy, Default)]
pub struct DisplayAnswers<'a> {
    /// The first asset pass, then the one after the scripts.
    pub assets: [AssetAnswers<'a>; 2],
    /// `processScriptFull(char, data, 'editdisplay', chatID, cbsConditions, ...).data` for the text of
    /// [`DisplayStep::Scripts`].
    pub scripted: Option<&'a Text>,
    /// The stored inlays found for the ids of [`DisplayStep::Inlays`].
    pub inlays: Option<&'a [InlayEntry]>,
    /// One KaTeX result per TeX string of [`DisplayStep::Math`], `None` where it threw.
    pub math: Option<&'a [Option<Text>]>,
    /// One `hljs.highlight(...).value` per [`HighlightKind::Language`] placeholder of [`DisplayStep::Highlights`],
    /// `None` where it threw.
    pub highlights: Option<&'a [Option<Text>]>,
}

/// What the render needs next, or its result.
#[derive(Debug)]
pub enum DisplayStep {
    /// Index lookups of asset pass `pass` (0 before the scripts, 1 after).
    AssetLookups { pass: usize, lookups: Vec<AssetLookup> },
    /// The URLs of asset pass `pass`, one answer per request in this order. TS starts every lookup of a pass in match
    /// order and lets the URL calls interleave; this list is not that call order, which no answer depends on, since
    /// `getFileSrc` and `getFileImageSource` answer per path.
    AssetUrls { pass: usize, requests: Vec<AssetUrlRequest> },
    /// The text the scripts run on.
    Scripts(Text),
    Inlays(Vec<Text>),
    Math(Vec<Text>),
    /// Every placeholder; the host highlights the [`HighlightKind::Language`] ones.
    Highlights(Vec<Highlight>),
    Done(DisplayOutput),
}

#[derive(Debug)]
pub struct DisplayOutput {
    pub html: Text,
    /// Registrations to make in this order on the render's inlay registry.
    pub registrations: Vec<InlayRegistration>,
    /// The TeX strings and placeholders the answers were for.
    pub math: Vec<Text>,
    pub highlights: Vec<Highlight>,
    /// `false` for `notrim`, whose result is `html`. Otherwise the host runs `trimMarkdown` on `html`, first calling
    /// `prepareStyleHistory` when it has one and `style_history` holds.
    pub trim: bool,
    /// `/<risu-style\b/i.test(html)`.
    pub style_history: bool,
}

/// The text after the inlays, thoughts and tool calls, and styles.
struct Styled { text: Text, registrations: Vec<InlayRegistration>, tex: Vec<Text> }

/// What a render has computed, so that a call with one more answer goes on from the stage that waited for it. Each
/// field holds until the next stage has used it.
#[derive(Default)]
struct Progress {
    /// The first asset pass's result, which the scripts run on.
    first: Option<Text>,
    /// The text the inlays read: after the scripts and the second asset pass.
    data: Option<Text>,
    /// The long runs that `data`, `styled` and `rendered` have marks for, of the [`whole`] text.
    held: Option<Held>,
    /// Runs every stage on the whole text.
    #[cfg(test)]
    unheld: bool,
    styled: Option<Styled>,
    /// The Markdown with its highlight placeholders.
    rendered: Option<(Text, Vec<Highlight>)>,
}

/// The text the stages after the scripts read.
fn whole<'a>(input: &DisplayInput<'a>, answers: &DisplayAnswers<'a>) -> &'a Text {
    if input.character.is_some() { answers.scripted.unwrap_or(input.text) } else { input.text }
}

/// `text` with marks for its long runs, unless the render runs on the whole text.
fn hold(text: &Text, _progress: &Progress, budget: &Budget) -> Result<Option<(Text, Held)>> {
    #[cfg(test)]
    if _progress.unheld { return Ok(None); }
    Held::new(text, budget)
}

fn held_or_copied(text: &Text, progress: &Progress, budget: &Budget) -> Result<(Text, Option<Held>)> {
    Ok(match hold(text, progress, budget)? {
        Some((text, held)) => (text, Some(held)),
        None => (text.copy(budget)?, None),
    })
}

/// `text` with what its marks stand for.
fn restored(held: Option<&Held>, text: Text, whole: &Text, budget: &Budget) -> Result<Text> {
    match held { Some(held) => held.restore(text, whole, budget), None => Ok(text) }
}

fn asset_pass(data: &Text, inputs: &AssetInputs, answers: &AssetAnswers, pass: usize, progress: &Progress, budget: &Budget)
    -> Result<std::result::Result<(Text, Option<Held>), DisplayStep>> {
    // The host looks a name up as it is written.
    let named = |text: &Text, held: &Held| -> Result<bool> {
        let units = units_of(text);
        let _charge = budget.reserve_owned(2 * units.len())?;
        Ok(asset_name_ranges(&units, budget)?.as_slice().iter().any(|(_, name)| held.marks(&units[name.clone()])))
    };
    let (short, held) = match hold(data, progress, budget)? {
        Some((text, held)) if !named(&text, &held)? => (Some(text), Some(held)),
        _ => (None, None),
    };
    Ok(match parse_additional_assets(short.as_ref().unwrap_or(data), inputs, answers, budget)? {
        AssetStep::Lookups(lookups) => Err(DisplayStep::AssetLookups { pass, lookups }),
        AssetStep::Urls(requests) => Err(DisplayStep::AssetUrls { pass, requests }),
        AssetStep::Done(text) => Ok((text, held)),
    })
}

fn copy_highlights(found: &[Highlight], held: Option<&Held>, whole: &Text, budget: &Budget) -> Result<Vec<Highlight>> {
    found.iter().map(|highlight| Ok(Highlight { start: highlight.start, end: highlight.end, lang: restored(held, highlight.lang.copy(budget)?, whole, budget)?,
        code: restored(held, highlight.code.copy(budget)?, whole, budget)?, kind: highlight.kind })).collect()
}

/// Runs the stages `progress` has not finished with `answers`, up to the first request they leave open.
fn advance(input: &DisplayInput, answers: &DisplayAnswers, progress: &mut Progress, budget: &Budget) -> Result<DisplayStep> {
    if progress.data.is_none() && progress.styled.is_none() {
        let (data, held) = match input.character {
            None => held_or_copied(input.text, progress, budget)?,
            Some(character) => {
                let mode = if input.mode == DisplayMode::Back { AssetMode::Back } else { AssetMode::Normal };
                let inputs = AssetInputs { character, hide_all_images: input.hide_all_images, mode };
                if progress.first.is_none() {
                    match asset_pass(input.text, &inputs, &answers.assets[0], 0, progress, budget)? {
                        Ok((text, held)) => progress.first = Some(restored(held.as_ref(), text, input.text, budget)?),
                        Err(step) => return Ok(step),
                    }
                }
                let first = progress.first.as_ref().expect("first asset pass");
                let Some(scripted) = answers.scripted else { return Ok(DisplayStep::Scripts(first.copy(budget)?)) };
                let data = if scripted.equals(first) {
                    held_or_copied(scripted, progress, budget)?
                } else {
                    match asset_pass(scripted, &inputs, &answers.assets[1], 1, progress, budget)? {
                        Ok(text) => text,
                        Err(step) => return Ok(step),
                    }
                };
                progress.first = None;
                data
            }
        };
        progress.data = Some(data);
        progress.held = held;
    }
    let whole = whole(input, answers);
    if progress.styled.is_none() {
        let mut data = progress.data.take().expect("scripted text");
        let mut ids = find_inlays(&data, budget)?;
        if let Some(held) = progress.held.take() {
            // The host looks an id up as it is written.
            if ids.iter().any(|id| held.marks(&units_of(id))) {
                data = held.restore(data, whole, budget)?;
                ids = find_inlays(&data, budget)?;
            } else { progress.held = Some(held); }
        }
        let sources = match answers.inlays {
            _ if ids.is_empty() => &[][..],
            None => {
                progress.data = Some(data);
                return Ok(DisplayStep::Inlays(ids));
            }
            Some(sources) => sources,
        };
        let inlay_inputs = InlayInputs { sources, hide_all_images: input.hide_all_images, first_slot: input.first_slot, image_reservation: input.image_reservation };
        let inlaid = parse_inlay_assets(&data, &inlay_inputs, budget)?;
        drop(data);
        let labels = ThoughtLabels { cot: input.labels.cot, tool_called: input.labels.tool_called };
        let thoughts = parse_thoughts_and_tools(&inlaid.text, input.thought_mode, &labels, input.js, budget)?;
        let text = encode_style(&thoughts, budget)?;
        drop(thoughts);
        let tex = match input.mode {
            DisplayMode::Back | DisplayMode::Pretranslate => Vec::new(),
            DisplayMode::Normal | DisplayMode::Notrim => find_math(&text, budget)?,
        };
        progress.styled = Some(Styled { text, registrations: inlaid.registrations, tex });
    }
    let styled = progress.styled.as_ref().expect("styled text");
    let held = progress.held.as_ref();
    let html = match input.mode {
        DisplayMode::Back | DisplayMode::Pretranslate => None,
        DisplayMode::Normal | DisplayMode::Notrim => {
            if progress.rendered.is_none() {
                let results = match answers.math {
                    _ if styled.tex.is_empty() => &[][..],
                    None => return Ok(DisplayStep::Math(styled.tex.iter().map(|tex| restored(held, tex.copy(budget)?, whole, budget)).collect::<Result<_>>()?)),
                    Some(results) => results,
                };
                let rendered = render_display_markdown(&styled.text, Engine::Highlight, input.quotes, results, input.js, budget)?;
                let found = locate_highlights(&rendered, budget)?;
                progress.rendered = Some((rendered, found));
            }
            let (rendered, found) = progress.rendered.as_ref().expect("rendered Markdown");
            let languages = found.iter().filter(|highlight| matches!(highlight.kind, HighlightKind::Language { .. })).count();
            let values = match answers.highlights {
                _ if languages == 0 => &[][..],
                None => return Ok(DisplayStep::Highlights(copy_highlights(found, held, whole, budget)?)),
                Some(values) if values.len() != languages => return Err(RenderError::Unsupported("display-highlights")),
                Some(values) => values,
            };
            Some(splice_highlights(rendered, found, values, input.labels.error, budget)?)
        }
    };
    let styled = progress.styled.take().expect("styled text");
    let held = progress.held.take();
    let restored = |text| restored(held.as_ref(), text, whole, budget);
    let (html, highlights) = match html {
        Some(html) => (html, progress.rendered.take().expect("rendered Markdown").1),
        None => (styled.text, Vec::new()),
    };
    let style_history = has_risu_style(&html);
    let math = styled.tex.into_iter().map(restored).collect::<Result<_>>()?;
    let highlights = highlights.into_iter()
        .map(|highlight| Ok(Highlight { lang: restored(highlight.lang)?, code: restored(highlight.code)?, ..highlight })).collect::<Result<_>>()?;
    Ok(DisplayStep::Done(DisplayOutput { html: restored(html)?, registrations: styled.registrations, math, highlights, trim: input.mode != DisplayMode::Notrim,
        style_history }))
}

/// `parseMarkdownForDisplay(data, charArg, mode, chatID, cbsConditions, renderContext)` up to `trimMarkdown`, as one
/// stateless step: it runs the stages with `answers` and returns the first request they leave open, or the result.
/// The host calls it again with that answer added. Highlight answers whose count differs from the `Language`
/// placeholders decline as `display-highlights`.
pub fn render_display(input: &DisplayInput, answers: &DisplayAnswers, budget: &Budget) -> Result<DisplayStep> {
    advance(input, answers, &mut Progress::default(), budget)
}

/// The character fields of a [`DisplayRequest`], owned.
pub struct DisplayCharacter {
    pub asset_width: Option<f64>,
    pub chat_id: f64,
    pub cha_id: Text,
    pub character_image: Option<Text>,
    pub user_image: Option<Text>,
    /// As [`AssetCharacter::sources_throw`].
    pub sources_throw: bool,
}

/// A [`DisplayInput`] with owned strings, which a [`DisplaySession`] keeps for the whole render.
pub struct DisplayRequest {
    pub text: Text,
    pub mode: DisplayMode,
    pub character: Option<DisplayCharacter>,
    pub hide_all_images: bool,
    pub first_slot: Option<u64>,
    pub image_reservation: bool,
    pub thought_mode: ThoughtMode,
    /// `language.cot`, `language.toolCalled` and `language.error`.
    pub cot: Text,
    pub tool_called: Text,
    pub error: Text,
    pub quotes: QuoteSettings,
    pub js: JsEngine,
}

/// The host's answer to the last [`DisplayStep`] of a [`DisplaySession`], as [`DisplayAnswers`] describes each.
#[derive(Debug)]
pub enum DisplayReply {
    AssetLookups(Vec<Option<AssetPath>>),
    AssetUrls(Vec<Text>),
    Scripts(Text),
    Inlays(Vec<InlayEntry>),
    Math(Vec<Option<Text>>),
    Highlights(Vec<Option<Text>>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending { Lookups(usize), Urls(usize), Scripts, Inlays, Math, Highlights }

/// The replies a session holds while a stage may still read them.
#[derive(Default)]
struct Replies {
    lookups: [Option<Vec<Option<AssetPath>>>; 2],
    urls: [Option<Vec<Text>>; 2],
    scripted: Option<Text>,
    inlays: Option<Vec<InlayEntry>>,
    math: Option<Vec<Option<Text>>>,
    highlights: Option<Vec<Option<Text>>>,
}

/// One display render that keeps its stages' results between requests: [`DisplaySession::start`] runs up to the
/// first request, and each [`DisplaySession::resume`] takes the reply to the last one and runs on to the next request
/// or the result. It makes the same requests and returns the same output as [`render_display`] fed the same answers.
/// Every call takes the same budget, whose limits then bound the whole render. A reply of another kind than the
/// request declines as `display-reply` and leaves the request open; one after the result or an error declines too.
pub struct DisplaySession {
    request: DisplayRequest,
    replies: Replies,
    progress: Progress,
    pending: Option<Pending>,
}

impl DisplaySession {
    pub fn start(request: DisplayRequest, budget: &Budget) -> Result<(DisplaySession, DisplayStep)> {
        let mut session = DisplaySession { request, replies: Replies::default(), progress: Progress::default(), pending: None };
        let step = session.advance(budget)?;
        Ok((session, step))
    }

    pub fn resume(&mut self, reply: DisplayReply, budget: &Budget) -> Result<DisplayStep> {
        let replies = &mut self.replies;
        match (self.pending, reply) {
            (Some(Pending::Lookups(pass)), DisplayReply::AssetLookups(found)) => replies.lookups[pass] = Some(found),
            (Some(Pending::Urls(pass)), DisplayReply::AssetUrls(urls)) => replies.urls[pass] = Some(urls),
            (Some(Pending::Scripts), DisplayReply::Scripts(text)) => replies.scripted = Some(text),
            (Some(Pending::Inlays), DisplayReply::Inlays(inlays)) => replies.inlays = Some(inlays),
            (Some(Pending::Math), DisplayReply::Math(math)) => replies.math = Some(math),
            (Some(Pending::Highlights), DisplayReply::Highlights(values)) => replies.highlights = Some(values),
            _ => return Err(RenderError::Unsupported("display-reply")),
        }
        self.pending = None;
        self.advance(budget)
    }

    fn advance(&mut self, budget: &Budget) -> Result<DisplayStep> {
        let request = &self.request;
        let character = request.character.as_ref().map(|character| AssetCharacter {
            asset_width: character.asset_width, chat_id: character.chat_id, cha_id: &character.cha_id, character_image: character.character_image.as_ref(),
            user_image: character.user_image.as_ref(), sources_throw: character.sources_throw,
        });
        let input = DisplayInput {
            text: &request.text, mode: request.mode, character: character.as_ref(), hide_all_images: request.hide_all_images,
            first_slot: request.first_slot, image_reservation: request.image_reservation, thought_mode: request.thought_mode,
            labels: DisplayLabels { cot: &request.cot, tool_called: &request.tool_called, error: &request.error }, quotes: &request.quotes, js: &request.js,
        };
        let replies = &self.replies;
        let answers = DisplayAnswers {
            assets: [0, 1].map(|pass| AssetAnswers { lookups: replies.lookups[pass].as_deref(), urls: replies.urls[pass].as_deref() }),
            scripted: replies.scripted.as_ref(),
            inlays: replies.inlays.as_deref(),
            math: replies.math.as_deref(),
            highlights: replies.highlights.as_deref(),
        };
        let step = advance(&input, &answers, &mut self.progress, budget)?;
        self.pending = match &step {
            DisplayStep::AssetLookups { pass, .. } => Some(Pending::Lookups(*pass)),
            DisplayStep::AssetUrls { pass, .. } => Some(Pending::Urls(*pass)),
            DisplayStep::Scripts(_) => Some(Pending::Scripts),
            DisplayStep::Inlays(_) => Some(Pending::Inlays),
            DisplayStep::Math(_) => Some(Pending::Math),
            DisplayStep::Highlights(_) => Some(Pending::Highlights),
            DisplayStep::Done(_) => None,
        };
        // The stages before this request keep their results in `progress`, so the replies they read are dropped.
        let stage = match self.pending {
            Some(Pending::Lookups(_) | Pending::Urls(_) | Pending::Scripts) => 0,
            Some(Pending::Inlays) => 1,
            Some(Pending::Math) => 2,
            Some(Pending::Highlights) => 3,
            None => 4,
        };
        let replies = &mut self.replies;
        if stage >= 1 {
            replies.lookups = [None, None];
            replies.urls = [None, None];
            if self.progress.held.is_none() { replies.scripted = None; }
        }
        if stage >= 2 { replies.inlays = None; }
        if stage >= 3 { replies.math = None; }
        if stage >= 4 { replies.highlights = None; }
        Ok(step)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::held::cases::{budget, check_all, recorded, run, same, with_runs, Compared};
    use crate::{InlayKind, InlaySource};

    /// A display with host answers that depend only on what the host is asked.
    fn session(source: &str, choice: usize, unheld: bool, budget: &Budget) -> DisplaySession {
        let text = |value: &str| Text::from_str(value, budget).expect("text");
        let mode = match choice % 8 { 3 => DisplayMode::Back, 5 => DisplayMode::Pretranslate, _ => DisplayMode::Notrim };
        let custom = (choice % 3 == 1).then(|| ["«$&", "$`»", "‹$1", "›"].map(text));
        let quotes = QuoteSettings::from_settings(custom.is_some(), custom, choice % 7 == 2, choice % 5 == 3, budget).expect("quotes");
        let character = (choice % 2 == 0).then(|| DisplayCharacter {
            asset_width: Some(2.0), chat_id: 1.0, cha_id: text("held"), character_image: Some(text("char.png")), user_image: None, sources_throw: false,
        });
        let request = DisplayRequest {
            text: text(source), mode, character, hide_all_images: false, first_slot: Some(0), image_reservation: choice % 2 == 0,
            thought_mode: [ThoughtMode::Off, ThoughtMode::Recent, ThoughtMode::Collapsed][choice % 3], cot: text("Thoughts"),
            tool_called: text("{{tool}} called"), error: text("Error"), quotes, js: JsEngine::UNICODE_16,
        };
        DisplaySession { request, replies: Replies::default(), progress: Progress { unheld, ..Progress::default() }, pending: None }
    }

    /// Every request of a display and its result or error, answered by `scripts` and by what each request names.
    fn trace(mut session: DisplaySession, scripts: &dyn Fn(&str) -> String, budget: &Budget) -> Vec<String> {
        let text = |value: &str| Text::from_str(value, budget).expect("text");
        let string = |value: &Text| value.as_unicode().expect("well-formed text").to_owned();
        let mut steps = Vec::new();
        let mut step = session.advance(budget);
        loop {
            let reply = match step {
                Err(error) => {
                    steps.push(format!("{error:?}"));
                    return steps;
                }
                Ok(DisplayStep::AssetLookups { pass, lookups }) => {
                    steps.extend(lookups.iter().map(|lookup| format!("lookup {pass} {:?} {}", lookup.tag, string(&lookup.name))));
                    DisplayReply::AssetLookups(lookups.iter().enumerate().map(|(index, lookup)| (index % 5 != 4)
                        .then(|| AssetPath { src_paths: vec![text(&format!("assets/{}", string(&lookup.name)))], ext: Some(text("png")) })).collect())
                }
                Ok(DisplayStep::AssetUrls { pass, requests }) => {
                    steps.extend(requests.iter().map(|request| format!("url {pass} {}", string(&request.path))));
                    DisplayReply::AssetUrls(requests.iter().map(|request| text(&format!("risu://{}", string(&request.path)))).collect())
                }
                Ok(DisplayStep::Scripts(read)) => {
                    steps.push(format!("scripts {}", string(&read)));
                    DisplayReply::Scripts(text(&scripts(read.as_unicode().expect("well-formed text"))))
                }
                Ok(DisplayStep::Inlays(ids)) => {
                    steps.extend(ids.iter().map(|id| format!("inlay {}", string(id))));
                    DisplayReply::Inlays(ids.iter().map(|id| InlayEntry { id: text(&string(id)),
                        source: InlaySource { kind: InlayKind::Image, mime: text("image/png"), width: Some(4.0), height: Some(3.0) } }).collect())
                }
                Ok(DisplayStep::Math(tex)) => {
                    steps.extend(tex.iter().map(|tex| format!("math {}", string(tex))));
                    DisplayReply::Math(tex.iter().map(|tex| Some(text(&format!("<math>{}</math>", string(tex))))).collect())
                }
                Ok(DisplayStep::Highlights(found)) => {
                    steps.extend(found.iter().map(|block| format!("code {:?} {} {}", block.kind, string(&block.lang), string(&block.code))));
                    DisplayReply::Highlights(found.iter().filter(|block| matches!(block.kind, HighlightKind::Language { .. }))
                        .map(|block| Some(text(&format!("<i>{}</i>", string(&block.code))))).collect())
                }
                Ok(DisplayStep::Done(output)) => {
                    steps.extend(output.registrations.iter().map(|entry| format!("slot {} {}", entry.slot, string(&entry.id))));
                    steps.extend(output.math.iter().map(|tex| format!("math {}", string(tex))));
                    steps.extend(output.highlights.iter().map(|block| format!("code {:?} {} {}", block.kind, string(&block.lang), string(&block.code))));
                    steps.push(format!("{} {} {}", output.trim, output.style_history, string(&output.html)));
                    return steps;
                }
            };
            step = session.resume(reply, budget);
        }
    }

    /// The display of `source` with marks for its long runs against the display of the whole text.
    fn compare(choice: usize, source: &str) -> Compared {
        let scripts = |read: &str| if choice % 4 == 2 { format!("{read}\n\n**w** {{{{img::Smile}}}} {{{{inlay::i}}}}") } else { read.to_owned() };
        let traced = |unheld| {
            let budget = budget(1 << 30);
            trace(session(source, choice, unheld, &budget), &scripts, &budget)
        };
        let (held, whole) = (traced(false), traced(true));
        let named = |error| format!("choice {choice}: {error}");
        for (held, whole) in held.iter().zip(&whole) { same(held, whole).map_err(named)?; }
        if held.len() == whole.len() { Ok(()) } else { Err(named(format!("{} steps, {} on the whole text", held.len(), whole.len()))) }
    }

    pub(super) fn review_compare(choice: usize, source: &str) -> Compared { compare(choice, source) }
    /// The display of `source` when the host finds no asset and no inlay.
    pub(super) fn review_show(source: &str) -> String {
        let budget = budget(1 << 30);
        let mut session = session(source, 0, false, &budget);
        let mut step = session.advance(&budget);
        loop {
            let reply = match step {
                Err(error) => return format!("{error:?}"),
                Ok(DisplayStep::AssetLookups { lookups, .. }) => DisplayReply::AssetLookups(lookups.iter().map(|_| None).collect()),
                Ok(DisplayStep::AssetUrls { requests, .. }) => DisplayReply::AssetUrls(requests.iter().map(|_| Text::from_str("", &budget).unwrap()).collect()),
                Ok(DisplayStep::Scripts(text)) => DisplayReply::Scripts(text),
                Ok(DisplayStep::Inlays(_)) => DisplayReply::Inlays(Vec::new()),
                Ok(DisplayStep::Math(tex)) => DisplayReply::Math(tex.iter().map(|_| None).collect()),
                Ok(DisplayStep::Highlights(found)) => DisplayReply::Highlights(found.iter().filter(|block| matches!(block.kind, HighlightKind::Language { .. })).map(|_| None).collect()),
                Ok(DisplayStep::Done(output)) => return output.html.as_unicode().unwrap().to_owned(),
            };
            step = session.resume(reply, &budget);
        }
    }

    /// Every recorded source with a long run in each of its places: in attributes, links, labels, code, tables, quotes,
    /// formulas, tags, entities, styles, thoughts, asset names and plain text.
    #[test]
    fn a_long_run_changes_nothing_but_itself_wherever_it_stands() {
        const FILES: [&[u8]; 3] = [
            include_bytes!("../../../../tests/fixtures/rust-core/render/pipeline.cases.json"),
            include_bytes!("../../../../tests/fixtures/rust-core/render/markdown.cases.json"),
            include_bytes!("../../../../tests/fixtures/rust-core/render/display.cases.json"),
        ];
        let sources: Vec<String> = FILES.iter().flat_map(|file| recorded(file, "source")).enumerate()
            .flat_map(|(seed, source)| with_runs(&source, seed)).collect();
        assert!(sources.len() > 1500, "{} sources", sources.len());
        check_all(&sources, compare);
    }

    /// Two labels that differ in case name one reference, and a run may look like a mark.
    #[test]
    fn runs_that_a_stage_compares_keep_their_result() {
        let (upper, digits) = (run(0, 1, 5000), run(2, 2, 5000));
        let lower = upper.to_ascii_lowercase();
        // The only `/` and `+` are where a mark stands.
        let letters = run(1, 3, 2500);
        let [slash, plus] = ['/', '+'].map(|special| format!("{letters}{special}{letters}"));
        let sources = [
            format!("[{upper}]: /x 'title'\n\n[{upper}] and [{lower}] and [{digits}]"),
            format!("[{lower}]: /x\n[{upper}]: /y\n\n[a][{upper}]"),
            format!("Qheld0000000000 5168656c6430303030303030303030 {upper}\n\n<style>.a{{x:Qheld0000000000{digits}}}</style>"),
            format!("<Thoughts>first {upper}\nsecond {digits} third"),
            format!("<Thoughts>{upper}</Thoughts><Thoughts>{digits}</Thoughts> \"{upper}\" '{digits}'"),
            format!("<{slash}> <{plus}> <{letters}{letters}> <a {slash}=1> <a {plus}=1> <{slash}@a.test> <a@{plus}.test> <a href={slash}>"),
            format!("{{{{inlay::{upper}}}}} {{{{inlayed::a{digits}}}}} {{{{img::{upper}}}}} {{{{raw::x}}}}"),
        ];
        for source in &sources { for choice in 0..24 { compare(choice, source).unwrap_or_else(|error| panic!("{error}")); } }
    }

    /// A rule that writes an image into a message leaves the message its paragraphs, up to what the scripts can write.
    #[test]
    fn a_message_with_a_large_image_is_rendered_within_the_memory_of_a_session() {
        let message = |data: &str| format!("**Hi** <img src=\"data:image/png;base64,{data}==\">\n\n\"Said\" she.\n\n```js\na()\n```\n");
        let shown = |data: &str| {
            // An eighth of what a session has, and an image of an eighth of the longest that the scripts write.
            let budget = budget(8 << 20);
            trace(session("**Hi** IMG", 0, false, &budget), &|_| message(data), &budget).pop().expect("a result")
        };
        let (small, large) = (run(0, 5, 3000), run(0, 6, 3 << 19));
        let expected = shown(&small).replace(&small, &large);
        assert!(expected.contains("<strong>Hi</strong>") && expected.contains(&large));
        same(&shown(&large), &expected).unwrap_or_else(|error| panic!("{error}"));
    }
}

#[cfg(test)]
pub(crate) fn review_compare(choice: usize, source: &str) -> crate::held::cases::Compared { tests::review_compare(choice, source) }
#[cfg(test)]
pub(crate) fn review_show(source: &str) -> String { tests::review_show(source) }
