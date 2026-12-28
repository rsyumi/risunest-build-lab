//! `renderMarkdown` and `renderHighlightableMarkdown` over texts of the page. KaTeX and highlight.js run in the page: a
//! text that needs them comes back with what to render, and the page sends it again with the results. The HTML is what
//! the renderer returns, so the page sanitizes it before showing it.

use super::optional;
use crate::render_display::{WireText, WireUnicode};
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, Text};
use risunest_render::{find_math, locate_highlights, post_translation_lines, render_display_markdown, render_display_markdown_inline, render_markdown,
    splice_highlights, Engine, Held, HighlightKind, JsEngine, QuoteSettings, UnicodeVersion};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkdownText {
    text: WireText,
    /// The KaTeX result of each formula, or null where it threw.
    math: Option<Vec<Option<WireText>>>,
    /// The highlight.js result of each block, or null where it threw.
    highlights: Option<Vec<Option<WireText>>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MarkdownQuotes {
    custom_quotes: bool,
    custom_quotes_data: Option<[WireText; 4]>,
    unformat_quotes: bool,
    blockquote_styling: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MarkdownEngine {
    case_unicode: Option<WireUnicode>,
    segmenter: Option<WireUnicode>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TextMarkdownRequest {
    texts: Vec<MarkdownText>,
    /// Highlights code blocks, with `error` as the heading of an error block.
    #[serde(default)]
    highlight: bool,
    /// Trims the lines that start with a tag, as `postTranslationParse` does.
    #[serde(default)]
    post_translation: bool,
    /// The texts are the content of an element each, which gets no paragraphs or other blocks.
    #[serde(default)]
    inline: bool,
    /// Renders release notes, which have no formulas, highlighting or quote settings.
    #[serde(default)]
    release_notes: bool,
    error: Option<WireText>,
    quotes: MarkdownQuotes,
    js: MarkdownEngine,
}

/// `hljs.highlight(code, { language })`.
#[derive(Debug, Serialize, PartialEq)]
pub struct HighlightCall { language: &'static str, code: WireText }

#[derive(Debug, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum RenderedMarkdown {
    Html { html: WireText },
    Math { tex: Vec<WireText> },
    Highlights { blocks: Vec<HighlightCall> },
}

fn version(unicode: WireUnicode) -> UnicodeVersion {
    match unicode {
        WireUnicode::Before16 => UnicodeVersion::Before16,
        WireUnicode::Unicode16 => UnicodeVersion::Unicode16,
        WireUnicode::Unicode17 => UnicodeVersion::Unicode17,
        WireUnicode::From18 => UnicodeVersion::From18,
    }
}

pub(super) fn render(request: &TextMarkdownRequest, budget: &Budget) -> Result<Vec<RenderedMarkdown>, StageError> {
    let quotes = &request.quotes;
    let data = match &quotes.custom_quotes_data {
        Some([a, b, c, d]) => Some([a.text(budget)?, b.text(budget)?, c.text(budget)?, d.text(budget)?]),
        None => None,
    };
    let settings = QuoteSettings::from_settings(quotes.custom_quotes, data, quotes.unformat_quotes, quotes.blockquote_styling, budget)?;
    let js = JsEngine { case_unicode: request.js.case_unicode.map(version), segmenter: request.js.segmenter.map(version) };
    let engine = if request.highlight { Engine::Highlight } else { Engine::Markdown };
    request.texts.iter().map(|text| render_one(request, text, engine, &settings, &js, budget)).collect()
}

fn render_one(request: &TextMarkdownRequest, text: &MarkdownText, engine: Engine, settings: &QuoteSettings, js: &JsEngine, budget: &Budget)
    -> Result<RenderedMarkdown, StageError> {
    let given = |values: &[Option<WireText>]| values.iter().map(|value| optional(value, budget)).collect::<Result<Vec<_>, _>>();
    let whole = text.text.text(budget)?;
    if request.release_notes {
        return Ok(RenderedMarkdown::Html { html: WireText::of(&render_markdown(&whole, Engine::Notes, js, budget)?) });
    }
    // The steps read a short mark for each long run of Base64 data, and what the page gets has the run.
    let (short, held) = Held::new(&whole, budget)?.unzip();
    let restored = |text: Text| -> Result<WireText, StageError> {
        let text = match &held { Some(held) => held.restore(text, &whole, budget)?, None => text };
        Ok(WireText::of(&text))
    };
    let lines = if request.post_translation { Some(post_translation_lines(short.as_ref().unwrap_or(&whole), budget)?) } else { None };
    let source = lines.as_ref().or(short.as_ref()).unwrap_or(&whole);
    let math = match &text.math {
        Some(math) => given(math)?,
        None => {
            let tex = find_math(source, budget)?;
            if !tex.is_empty() { return Ok(RenderedMarkdown::Math { tex: tex.into_iter().map(restored).collect::<Result<_, _>>()? }); }
            Vec::new()
        }
    };
    let render = if request.inline { render_display_markdown_inline } else { render_display_markdown };
    let html = render(source, engine, settings, &math, js, budget)?;
    if engine == Engine::Markdown { return Ok(RenderedMarkdown::Html { html: restored(html)? }); }
    let found = locate_highlights(&html, budget)?;
    let blocks = found.iter().filter_map(|block| match block.kind {
        HighlightKind::Language { language, .. } => Some(block.code.copy(budget).map_err(StageError::from).and_then(restored).map(|code| HighlightCall { language, code })),
        _ => None,
    }).collect::<Result<Vec<_>, _>>()?;
    let highlighted = match &text.highlights {
        Some(highlights) if highlights.len() == blocks.len() => given(highlights)?,
        Some(_) => return Err(StageError::Invalid("markdown-highlights".into())),
        None if blocks.is_empty() => Vec::new(),
        None => return Ok(RenderedMarkdown::Highlights { blocks }),
    };
    let error = optional(&request.error, budget)?.ok_or(StageError::Invalid("markdown-error".into()))?;
    Ok(RenderedMarkdown::Html { html: restored(splice_highlights(&html, &found, &highlighted, &error, budget)?)? })
}
