//! Text operations of HypaV3: summary chunk splitting (`splitBySeparator`, `hypav3.ts:121-132`), inlay sanitizing
//! (`sanitizeSummaryContent`) and the summary cleanup in `summarize` (`:1728-1826`).
use crate::hypa_v2::SummaryOutput;
use risunest_ir::stage::StageError;
use risunest_ir::text::is_whitespace;
use risunest_ir::thoughts::replace_thought_blocks;
use risunest_ir::{Budget, Charge, OwnedVec, Text, TextBuilder};
use risunest_regex::engine::{CompileError, CompiledPattern, DEFAULT_COMPILE_LIMITS, DEFAULT_MATCH_LIMITS};

pub(super) struct Separator {
    pattern: CompiledPattern,
    /// A search of it passed a limit, so it splits nothing any more.
    stopped: bool,
    _charge: Charge,
}

fn units(text: &Text, budget: &Budget) -> Result<OwnedVec<u16>, StageError> {
    budget.work(text.len_units())?;
    let mut units = OwnedVec::new(budget)?;
    for (index, unit) in text.units().enumerate() {
        if index & 4095 == 0 { budget.check()?; }
        units.push(unit)?;
    }
    Ok(units)
}

fn line_terminator(unit: u16) -> bool { matches!(unit, 10 | 13 | 0x2028 | 0x2029) }

/// Recognize the same slash form as the setting's /^\/(.+)\/([gimuy]*)$/ parser.
fn compile_separator(all: &[u16]) -> Result<CompiledPattern, CompileError> {
    let mut pattern = all;
    let mut flags = String::new();
    if all.first() == Some(&47) && !all.iter().any(|&unit| line_terminator(unit)) {
        let last = all.iter().rposition(|&unit| unit == 47).expect("leading slash");
        if last >= 2 && all[last + 1..].iter().all(|&unit| b"gimuy".iter().any(|&flag| u16::from(flag) == unit)) {
            pattern = &all[1..last];
            for &unit in &all[last + 1..] {
                let flag = char::from(unit as u8);
                if flags.contains(flag) { return Err(CompileError::Syntax); }
                flags.push(flag);
            }
        }
    }
    // split scans all positions from zero even for non-global or sticky expressions.
    flags.retain(|flag| flag != 'g' && flag != 'y');
    flags.push('g');
    CompiledPattern::compile_bounded(pattern, &flags, DEFAULT_COMPILE_LIMITS)
}

pub(super) fn separator(value: &Text, budget: &Budget) -> Result<Separator, StageError> {
    let all = units(value, budget)?;
    let pattern = match compile_separator(all.as_slice()) {
        Ok(pattern) => pattern,
        Err(CompileError::Syntax) => CompiledPattern::compile_bounded(&[10, 10], "g", DEFAULT_COMPILE_LIMITS)
            .map_err(|_| super::invalid("hypa-v3-separator"))?,
        Err(CompileError::Unsupported(name)) => return Err(StageError::Limit(name.into())),
    };
    let charge = budget.reserve_owned(pattern.compiled_bytes())?;
    Ok(Separator { pattern, stopped: false, _charge: charge })
}

pub(super) fn split(text: &Text, separator: &mut Separator, budget: &Budget) -> Result<OwnedVec<Text>, StageError> {
    if !separator.stopped {
        match split_all(text, &separator.pattern, budget) {
            Err(StageError::Limit(name)) if name.starts_with("regex-") => separator.stopped = true,
            pieces => return pieces,
        }
    }
    let mut whole = OwnedVec::new(budget)?;
    whole.push(text.copy(budget)?)?;
    Ok(whole)
}

fn split_all(text: &Text, pattern: &CompiledPattern, budget: &Budget) -> Result<OwnedVec<Text>, StageError> {
    let all = units(text, budget)?;
    let all = all.as_slice();
    let mut pieces = OwnedVec::new(budget)?;
    let mut start = 0;
    pattern.each_match(all, DEFAULT_MATCH_LIMITS, budget, |groups| {
        let whole = groups[0].as_ref().expect("whole match");
        // Zero-width matches split only within a piece, never at either edge.
        if whole.end == start || whole.start == all.len() { return Ok(()); }
        pieces.push(Text::from_units(&all[start..whole.start], budget)?)?;
        budget.work(groups.len())?;
        for capture in groups[1..].iter().flatten() {
            pieces.push(Text::from_units(&all[capture.clone()], budget)?)?;
        }
        start = whole.end;
        Ok(())
    })?;
    pieces.push(Text::from_units(&all[start..], budget)?)?;
    Ok(pieces)
}

pub(crate) fn whitespace_only(content: &Text, budget: &Budget) -> Result<bool, StageError> {
    budget.work(content.len_units())?;
    for (index, unit) in content.units().enumerate() {
        if index & 4095 == 0 { budget.check()?; }
        if !is_whitespace(unit) { return Ok(false); }
    }
    Ok(true)
}

fn starts_with(units: &[u16], at: usize, prefix: &[u8]) -> bool {
    units.len() - at.min(units.len()) >= prefix.len() && units[at..at + prefix.len()].iter().zip(prefix).all(|(&unit, &byte)| unit == u16::from(byte))
}

/// `content.replace(/{{(inlay|inlayed|inlayeddata)::(.+?)}}/g, "[Image]")`.
pub(crate) fn sanitize(content: &Text, budget: &Budget) -> Result<Text, StageError> {
    let all = units(content, budget)?;
    let all = all.as_slice();
    let mut result = TextBuilder::new(budget)?;
    let (mut copied, mut at) = (0, 0);
    while at < all.len() {
        budget.work(1)?;
        if at & 4095 == 0 { budget.check()?; }
        let mut end = None;
        if starts_with(all, at, b"{{") {
            // The three names are mutually exclusive once `::` must follow.
            for name in [b"inlay::".as_slice(), b"inlayed::", b"inlayeddata::"] {
                if !starts_with(all, at + 2, name) { continue; }
                // `.+?`: at least one unit that is no line terminator, then the first `}}`.
                let mut close = at + 2 + name.len();
                let first = close;
                while close < all.len() && !line_terminator(all[close]) {
                    budget.work(1)?;
                    close += 1;
                    if close > first && starts_with(all, close, b"}}") { end = Some(close + 2); break; }
                }
                break;
            }
        }
        match end {
            Some(end) => {
                for &unit in &all[copied..at] { result.unit(unit)?; }
                for &byte in b"[Image]" { result.unit(u16::from(byte))?; }
                copied = end;
                at = end;
            }
            None => at += 1,
        }
    }
    for &unit in &all[copied..] { result.unit(unit)?; }
    Ok(result.finish()?)
}

/// `result.replace(/{open}[\s\S]*?{close}/g, "")`.
fn strip_between(result: &Text, open: &[u8], close: &[u8], budget: &Budget) -> Result<Text, StageError> {
    let all = units(result, budget)?;
    let all = all.as_slice();
    let mut output = TextBuilder::new(budget)?;
    let (mut copied, mut at) = (0, 0);
    while at < all.len() {
        budget.work(1)?;
        if at & 4095 == 0 { budget.check()?; }
        if starts_with(all, at, open) {
            let mut end = at + open.len();
            while end < all.len() && !starts_with(all, end, close) { budget.work(1)?; end += 1; }
            // Without a closing tag no later opening can match either.
            if end >= all.len() { break; }
            for &unit in &all[copied..at] { output.unit(unit)?; }
            copied = end + close.len();
            at = copied;
        } else { at += 1; }
    }
    for &unit in &all[copied..] { output.unit(unit)?; }
    Ok(output.finish()?)
}

fn failed(message: &str, budget: &Budget) -> Result<SummaryOutput, StageError> {
    Ok(SummaryOutput::Failed(Text::from_str(message, budget)?))
}

/// What HypaV3's `summarize` makes of a successful auxiliary-model reply (`:1757-1789`): the summary, or the
/// `String(error)` text of the error it throws. A `fail` reply is `Failed("Error: " + result)`.
pub fn sub_model_summary(result: &Text, budget: &Budget) -> Result<SummaryOutput, StageError> {
    if whitespace_only(result, budget)? { return failed("Error: Empty summary returned", budget); }
    let summary = replace_thought_blocks(units(result, budget)?.as_slice(), false, |_, _| Ok::<_, StageError>(()), budget)?;
    let summary = Text::from_units(&summary, budget)?.trim(budget)?;
    if summary.len_units() == 0 { return failed("Error: Empty summary after removing thoughts content", budget); }
    Ok(SummaryOutput::Success(summary))
}

/// What HypaV3's `summarize` makes of a local model's text (`:1811-1825`).
pub fn local_model_summary(result: &Text, budget: &Budget) -> Result<SummaryOutput, StageError> {
    if whitespace_only(result, budget)? { return failed("Error: Empty summary returned", budget); }
    let summary = strip_between(result, b"<think>", b"</think>", budget)?.trim(budget)?;
    if summary.len_units() == 0 { return failed("Error: Empty summary after removing think content", budget); }
    Ok(SummaryOutput::Success(summary))
}
