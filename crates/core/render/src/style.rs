//! The string steps around a `<risu-style>` element that `trimMarkdown` (`src/ts/parser/parser.svelte.ts`) swaps for a
//! `<style>` after DOMPurify: `decodeStyleContent` turns the element's hex text back into CSS, runs CBS on it and
//! scopes the CSS, and the scoped CSS is escaped before it becomes the `<style>` text.

use crate::css::scope_css;
use crate::error::{RenderError, Result};
use crate::held::Held;
use crate::meter::Meter;
use crate::utils::{find_unit, is_ascii_alnum, is_js_space, s, starts_with_ignore_case, units_of, Units};
use risunest_ir::{Budget, Text};
use std::collections::HashSet;

/// What `trimMarkdown` (`src/ts/parser/parser.svelte.ts:1105-1117`) puts in place of one `<risu-style>` element.
#[derive(Debug)]
pub enum StyleOutcome {
    /// The text of the `<style>` element: the scoped CSS after [`escape_style_close`].
    Style(Text),
    /// The text node that takes the element's place when the CSS does not parse: `CSS ERROR: ` and the error with
    /// `returnCSSError`, the empty string without it.
    Fallback(Text),
}

/// One distinct `<risu-style>` payload of a render.
#[derive(Debug)]
pub struct StyleEntry<'a> {
    /// The element's text, the hex the sink reads back from the element.
    pub payload: &'a Text,
    /// The CSS the payload decodes to, before CBS.
    pub decoded: Text,
    /// What replaces the element, or `None` when `decoded` holds CBS syntax ([`has_cbs_syntax`]): its outcome is
    /// [`scope_style`] on `decoded` after CBS.
    pub outcome: Option<StyleOutcome>,
}

/// `decodeStyleContent` (`src/ts/parser/parser.svelte.ts:1285-1335`) from the CSS after CBS on: the scoped CSS, or the
/// fallback for the error the parser or the selector parser throws. The scoping container is the `.chattext ` prefix
/// `decodeStyleRule` writes (`src/ts/parser/parser.svelte.ts`).
pub fn scope_style(text: &Text, return_css_error: bool, budget: &Budget) -> Result<StyleOutcome> {
    if let Some((short, held)) = Held::new(text, budget)? {
        // An error names a column of the whole text, and a selector leaves out some of its characters.
        if let StyleOutcome::Style(css) = scope_whole(&short, false, budget)? {
            match held.restore(css, text, budget) {
                Err(RenderError::Unsupported(_)) => {}
                css => return Ok(StyleOutcome::Style(css?)),
            }
        }
    }
    scope_whole(text, return_css_error, budget)
}

fn scope_whole(text: &Text, return_css_error: bool, budget: &Budget) -> Result<StyleOutcome> {
    let meter = Meter::new(budget);
    let src: Units = units_of(text);
    let outcome = match scope_css(&src, &meter)? {
        Ok(css) => {
            meter.text(css.len())?;
            let css = Text::from_units(&css, budget)?;
            StyleOutcome::Style(escape_style_close(&css, budget)?)
        }
        Err(error) if return_css_error => {
            let fallback = [s("CSS ERROR: "), error].concat();
            meter.text(fallback.len())?;
            StyleOutcome::Fallback(Text::from_units(&fallback, budget)?)
        }
        Err(_) => StyleOutcome::Fallback(Text::from_str("", budget)?),
    };
    meter.finish()?;
    Ok(outcome)
}

/// The outcome of every distinct payload among `payloads`, in the order each first appears: the table the WebView
/// looks a surviving `<risu-style>` element up in by its text. A payload whose CSS holds CBS syntax gets no outcome.
pub fn style_table<'a>(payloads: &'a [Text], return_css_error: bool, budget: &Budget) -> Result<Vec<StyleEntry<'a>>> {
    let meter = Meter::new(budget);
    // A payload with a lone surrogate equals none without one.
    let (mut seen, mut seen_units): (HashSet<&str>, HashSet<Units>) = (HashSet::new(), HashSet::new());
    let mut table = Vec::new();
    for payload in payloads {
        meter.work(payload.len_units())?;
        let new = match payload.as_unicode() {
            Some(payload) => {
                meter.alloc(64)?;
                seen.insert(payload)
            }
            None => {
                meter.alloc(2 * payload.len_units() + 64)?;
                seen_units.insert(units_of(payload))
            }
        };
        if !new { continue; }
        let decoded = decode_style_hex(payload, budget)?;
        let outcome = if has_cbs_syntax(&decoded) { None } else { Some(scope_style(&decoded, return_css_error, budget)?) };
        table.push(StyleEntry { payload, decoded, outcome });
    }
    meter.finish()?;
    Ok(table)
}

/// `parseInt(pair, 16)` for a string of at most two units: leading whitespace, a sign, a `0x` prefix, then the hex
/// digits up to the first other unit, or `None` for NaN.
fn parse_hex_pair(pair: &[u16]) -> Option<i32> {
    let mut rest = pair;
    while let Some((&first, tail)) = rest.split_first() {
        if !is_js_space(first) { break; }
        rest = tail;
    }
    let mut sign = 1;
    if let Some((&first, tail)) = rest.split_first() {
        if first == 0x2d || first == 0x2b {
            sign = if first == 0x2d { -1 } else { 1 };
            rest = tail;
        }
    }
    if rest.len() >= 2 && rest[0] == 0x30 && (rest[1] == 0x78 || rest[1] == 0x58) { rest = &rest[2..]; }
    let digit = |unit: u16| char::from_u32(unit as u32).and_then(|c| c.to_digit(16));
    let digits: Vec<u32> = rest.iter().map_while(|&unit| digit(unit)).collect();
    if digits.is_empty() { return None; }
    Some(sign * digits.iter().fold(0, |value, digit| value * 16 + *digit as i32))
}

/// `Buffer.from(hex, 'hex').toString('utf-8')` with the `buffer` 6.0.3 package the app installs as `globalThis.Buffer`
/// (`src/ts/polyfill.ts`), as `decodeStyleContent` reads a `<risu-style>` body. `hexWrite` parses each pair of units
/// with `parseInt(pair, 16)` and stops at the first NaN, so `'1g'` is the byte 1; `utf8Slice` writes U+FFFD for each
/// byte that starts no valid sequence and moves on by one byte.
pub fn decode_style_hex(hex: &Text, budget: &Budget) -> Result<Text> {
    // What `encode_style` writes needs none of that, and no copy as units.
    if let Some(digits) = hex.as_unicode() {
        budget.work(digits.len())?;
        let _charge = budget.reserve_owned(digits.len() / 2)?;
        let digit = |byte: u8| (byte as char).to_digit(16).map(|digit| digit as u8);
        let bytes: Option<Vec<u8>> = digits.as_bytes().chunks_exact(2).map(|pair| Some(digit(pair[0])? << 4 | digit(pair[1])?)).collect();
        if let Some(text) = bytes.as_deref().and_then(|bytes| std::str::from_utf8(bytes).ok()) { return Ok(Text::from_str(text, budget)?); }
    }
    let meter = Meter::new(budget);
    let src: Units = units_of(&hex);
    meter.alloc(3 * src.len())?;
    meter.work(src.len())?;
    let mut bytes = Vec::with_capacity(src.len() / 2);
    for pair in src.chunks_exact(2) {
        let Some(value) = parse_hex_pair(pair) else { break };
        // A `Uint8Array` element stores its value modulo 256.
        bytes.push(value.rem_euclid(256) as u8);
    }
    let mut out = Units::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let first = bytes[index] as u32;
        let mut length = if first > 0xef { 4 } else if first > 0xdf { 3 } else if first > 0xbf { 2 } else { 1 };
        let continuation = |at: usize| bytes[at] & 0xc0 == 0x80;
        let tail = |at: usize| (bytes[at] & 0x3f) as u32;
        let mut code = None;
        if index + length <= bytes.len() {
            code = match length {
                1 => (first < 0x80).then_some(first),
                2 if continuation(index + 1) => Some((first & 0x1f) << 6 | tail(index + 1)).filter(|code| *code > 0x7f),
                3 if continuation(index + 1) && continuation(index + 2) => Some((first & 0xf) << 12 | tail(index + 1) << 6 | tail(index + 2))
                    .filter(|code| *code > 0x7ff && !(0xd800..=0xdfff).contains(code)),
                4 if continuation(index + 1) && continuation(index + 2) && continuation(index + 3) => {
                    Some((first & 0xf) << 18 | tail(index + 1) << 12 | tail(index + 2) << 6 | tail(index + 3)).filter(|code| (0x10000..0x110000).contains(code))
                }
                _ => None,
            };
        }
        match code {
            None => {
                out.push(0xfffd);
                length = 1;
            }
            Some(code) if code > 0xffff => {
                let code = code - 0x10000;
                out.push(0xd800 | (code >> 10) as u16);
                out.push(0xdc00 | (code & 0x3ff) as u16);
            }
            Some(code) => out.push(code as u16),
        }
        index += length;
    }
    meter.text(out.len())?;
    meter.finish()?;
    Ok(Text::from_units(&out, budget)?)
}

/// `css.replaceAll(/<\/(?=style)/gi, '<\\/')`: the scoped CSS of a `<style>` element with every `</` before `style` in
/// any ASCII case written `<\/`, so the text cannot close the element early once the HTML is parsed again.
pub fn escape_style_close(css: &Text, budget: &Budget) -> Result<Text> {
    let meter = Meter::new(budget);
    let src: Units = units_of(&css);
    meter.alloc(4 * src.len())?;
    meter.work(src.len())?;
    let mut out = Units::with_capacity(src.len());
    for (index, &unit) in src.iter().enumerate() {
        out.push(unit);
        if unit == 0x3c && src.get(index + 1) == Some(&0x2f) && starts_with_ignore_case(&src[index + 2..], "style") { out.push(0x5c); }
    }
    meter.text(out.len())?;
    meter.finish()?;
    Ok(Text::from_units(&out, budget)?)
}

/// `hasCbsSyntax` (`src/ts/parser/cbsSyntax.ts`), `/\{[{#]|<(?:user|char|bot)>/i`: without it, `risuChatParser`
/// returns its input, so the CBS pass on a decoded style changes nothing.
pub fn has_cbs_syntax(text: &Text) -> bool {
    let src: Units = units_of(&text);
    src.iter().enumerate().any(|(index, &unit)| match unit {
        0x7b => matches!(src.get(index + 1), Some(0x7b | 0x23)),
        0x3c => ["user>", "char>", "bot>"].iter().any(|word| starts_with_ignore_case(&src[index + 1..], word)),
        _ => false,
    })
}

/// `/<risu-style\b/i.test(data)`, which decides whether the render prepares the CBS history for its styles.
pub fn has_risu_style(text: &Text) -> bool {
    let src: Units = units_of(&text);
    const TAG: &str = "<risu-style";
    let mut from = 0;
    while let Some(index) = find_unit(&src, 0x3c, from) {
        if starts_with_ignore_case(&src[index..], TAG) && !src.get(index + TAG.len()).is_some_and(|&unit| is_ascii_alnum(unit) || unit == 0x5f) {
            return true;
        }
        from = index + 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::held::cases;
    use risunest_ir::budget::Limits;
    use std::sync::{atomic::AtomicBool, Arc};

    fn budget(max_work: usize) -> Budget {
        let limits = Limits { max_owned_bytes: 1 << 30, max_json_bytes: 1 << 24, max_text_units: 1 << 24, max_values: 1 << 22, max_depth: 128,
            max_work };
        Budget::new(limits, Arc::new(AtomicBool::new(false))).expect("limits")
    }

    fn text(value: &str, budget: &Budget) -> Text { Text::from_str(value, budget).expect("text") }
    fn hex(css: &str, budget: &Budget) -> Text { text(&css.bytes().map(|byte| format!("{byte:02x}")).collect::<String>(), budget) }
    fn string(value: &Text) -> String { String::from_utf16_lossy(&units_of(value)) }

    /// The node kind and text an outcome puts in place of the element.
    fn shown(outcome: &StyleOutcome) -> (&'static str, String) {
        match outcome {
            StyleOutcome::Style(css) => ("style", string(css)),
            StyleOutcome::Fallback(text) => ("fallback", string(text)),
        }
    }

    #[test]
    fn the_table_holds_each_payload_once_in_first_seen_order_and_no_outcome_for_cbs() {
        let budget = budget(1 << 30);
        let css = ["a{x:1}", "b{y:2}", "a{x:1}", "c{content:\"{{char}}\"}", "b{y:2}"];
        let payloads: Vec<Text> = css.iter().map(|css| hex(css, &budget)).collect();
        let table = style_table(&payloads, true, &budget).expect("within the budget");
        let entries: Vec<(String, String, Option<(&str, String)>)> =
            table.iter().map(|entry| (string(entry.payload), string(&entry.decoded), entry.outcome.as_ref().map(shown))).collect();
        assert_eq!(entries, [
            (string(&payloads[0]), css[0].to_string(), Some(("style", ".chattext a{x:1;}".to_string()))),
            (string(&payloads[1]), css[1].to_string(), Some(("style", ".chattext b{y:2;}".to_string()))),
            (string(&payloads[3]), css[3].to_string(), None),
        ]);
    }

    #[test]
    fn a_budget_error_ends_the_render_instead_of_becoming_a_css_error() {
        let css = text(&format!("b{{x:{}}}", "a".repeat(10_000)), &budget(1 << 30));
        let outcome = scope_style(&css, true, &budget(1000));
        assert!(matches!(outcome, Err(RenderError::Budget(risunest_ir::Error::Limit("work")))), "{outcome:?}");
    }

    /// The recorded style sheets with a long run in each of their places, and the column an error names after one.
    #[test]
    fn a_long_run_in_a_sheet_changes_nothing_but_itself() {
        let sheets = cases::recorded(include_bytes!("../../../../tests/fixtures/rust-core/render/post-sanitize.cases.json"), "css");
        let mut sources: Vec<String> = sheets.iter().enumerate().flat_map(|(seed, sheet)| cases::with_runs(sheet, seed)).collect();
        sources.push(format!(".a{{background:url(data:image/png;base64,{}==)}}.b{{bad}}", cases::run(0, 1, 5000)));
        cases::check_all(&sources, |_, source| {
            let budget = budget(1 << 40);
            let sheet = text(source, &budget);
            let (held, whole) = (scope_style(&sheet, true, &budget), scope_whole(&sheet, true, &budget));
            let described = |outcome: Result<StyleOutcome>| outcome.map(|outcome| shown(&outcome)).map_or_else(|error| format!("{error:?}"), |shown| format!("{shown:?}"));
            cases::same(&described(held), &described(whole))
        });
    }

    /// An image in a sheet, as the hex that the page reads back from its element, all at an eighth of its size.
    #[test]
    fn a_sheet_with_a_large_image_is_scoped_within_the_memory_of_a_session() {
        let budget = cases::budget(8 << 20);
        let data = cases::run(0, 7, 3 << 19);
        let payload = hex(&format!(".a {{ background: url(data:image/png;base64,{data}) }}"), &budget);
        let table = style_table(std::slice::from_ref(&payload), true, &budget).expect("within the budget");
        let scoped = table[0].outcome.as_ref().map(shown).expect("an outcome").1;
        cases::same(&scoped, &format!(".chattext .x-risu-a{{background:url(data:image/png;base64,{data});}}")).unwrap_or_else(|error| panic!("{error}"));
    }

    /// The library reads a token past the end of these selectors, and JavaScript throws a `TypeError` whose text
    /// names engine internals; the port fails with texts of its own.
    #[test]
    fn missing_tokens_fail_with_texts_of_the_port() {
        let budget = budget(1 << 30);
        for (css, error) in [
            (".e[x*]{padding:0}", "Expected a token after \"*\" in an attribute selector."),
            (".e[x|]{padding:0}", "Expected a token after \"|\" in an attribute selector."),
            (".e[x=a*b]{padding:0}", "An attribute value has no raw text to extend."),
            (".e:is(/*)*/{padding:0}", "Expected a selector after an opening parenthesis."),
            ("(/*)*/{padding:0}", "Expected a selector after an opening parenthesis."),
        ] {
            let outcome = scope_style(&text(css, &budget), true, &budget).expect("within the budget");
            assert_eq!(shown(&outcome), ("fallback", format!("CSS ERROR: Error: {error}")), "{css}");
        }
    }
}

#[cfg(test)]
pub(crate) fn review_compare(source: &str) -> crate::held::cases::Compared {
    let budget = crate::held::cases::budget(1 << 30);
    let sheet = Text::from_str(source, &budget).unwrap();
    let described = |outcome: Result<StyleOutcome>| match outcome {
        Ok(StyleOutcome::Style(css)) => format!("style {}", css.as_unicode().unwrap_or("?")),
        Ok(StyleOutcome::Fallback(css)) => format!("fallback {}", css.as_unicode().unwrap_or("?")),
        Err(error) => format!("{error:?}"),
    };
    crate::held::cases::same(&described(scope_style(&sheet, true, &budget)), &described(scope_whole(&sheet, true, &budget)))
}
