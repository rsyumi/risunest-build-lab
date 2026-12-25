use std::ops::Range;

use super::{Block, SkipMode, Stop};
use crate::engine::state::{Frame, Purity, State};
use crate::input::{Context, VarRead};
use crate::jsimpl::{self, JsStr, JsString};

pub(super) fn close(
	state: &mut State<'_>,
	start: usize,
	body: usize,
	keep: bool,
	truthy: bool,
) {
	let text = state.buf.block_body(body);
	let len = text.len();
	if !text.contains("\n") {
		let kept = match (text.find("{{:else}}"), truthy) {
			(Some(at), true) => 0..at,
			(Some(at), false) => at + 9..len, // skip `{{:else}}`
			(None, true) => 0..len,
			(None, false) => 0..0,
		};
		state.buf.crop_block(start, body, kept);
		return;
	}
	let mut else_line = None;
	let mut at = 0;
	for line in text.split("\n") {
		if line.trim() == "{{:else}}" {
			else_line = Some(at..at + line.len());
			break;
		}
		at += line.len() + 1;
	}
	let mut kept = match (else_line, truthy) {
		(Some(line), true) => 0..line.start.saturating_sub(1),
		(Some(line), false) => (line.end + 1).min(len)..len,
		(None, true) => 0..len,
		(None, false) => 0..0,
	};
	if !keep {
		kept = trim_lines(text, kept);
	}
	state.buf.crop_block(start, body, kept);
}

pub(super) fn swap(
	state: &mut State<'_>,
	frame: &mut Frame<'_>,
	tag: usize,
	truthy: bool,
	keep: bool,
) {
	let (_, start, body) = state.buf.close_block(frame.scopes()).expect("top block");
	state.buf.clear_tag(tag);
	// truthy: then arm ends; falsy: drop skipped arm
	let kept =
		if truthy { crop(state.buf.block_body(body), keep, true, false) } else { 0..0 };
	state.buf.crop_block(start, body, kept);
	if truthy && super::skip(state, frame, SkipMode::Else) == Some(Stop::End) {
		return;
	}
	let at = state.buf.len();
	state.buf.open_block(at, Block::LazyWhen { truthy, keep, eval: !truthy });
	frame.purity = if truthy { Purity::Opaque } else { Purity::Normal };
}

pub(super) fn crop(
	text: &JsStr,
	keep: bool,
	before_else: bool,
	after_else: bool,
) -> Range<usize> {
	let mut kept = 0..text.len();
	let (Some(first), Some(last)) = (text.find("\n"), text.rfind("\n")) else {
		return kept;
	};
	// `:else` alone on its line: drop that line
	if before_else && text[last + 1..].trim().is_empty() {
		kept.end = last;
	}
	if after_else && text[..first].trim().is_empty() {
		kept.start = first + 1;
	}
	if keep { kept } else { trim_lines(text, kept) }
}

pub(super) fn eval(ctx: &mut dyn Context, rest: &JsStr) -> Block {
	if let Some(cond) = rest.strip_prefix(" ") {
		return Block::When { truthy: is_truthy(cond.split(" ").next()), keep: false };
	}
	let Some(rest) = rest.strip_prefix("::") else {
		return Block::When { truthy: false, keep: false };
	};
	// `None` is JS `undefined`
	let bit = |b: bool| Some(JsStr::from_str(if b { "1" } else { "0" }));
	let float = |s: Option<&JsStr>| s.map_or(f64::NAN, jsimpl::parse_float);
	// the parts are read from the last one: their ends take less memory than the parts
	let mut ends: Vec<u32> = Vec::new();
	let mut end = 0;
	for part in rest.split("::") {
		end += part.len();
		ends.push(end as u32);
		end += 2; // skip `::`
	}
	let mut pop = || {
		let end = ends.pop()? as usize;
		let start = ends.last().map_or(0, |&end| end as usize + 2);
		Some(&rest[start..end])
	};
	let mut cond = pop();
	let (mut keep, mut legacy) = (false, false);
	while let Some(op) = pop() {
		cond = match op.as_str() {
			Some("not") => bit(!is_truthy(cond)),
			Some("keep") => {
				(keep, legacy) = (true, false);
				cond
			}
			Some("legacy") => {
				(keep, legacy) = (false, true);
				cond
			}
			Some("and") => bit(is_truthy(cond) & is_truthy(pop())),
			Some("or") => bit(is_truthy(cond) | is_truthy(pop())),
			Some("is") => bit(cond == pop()),
			Some("isnot") => bit(cond != pop()),
			Some(">") => bit(float(pop()) > float(cond)),
			Some("<") => bit(float(pop()) < float(cond)),
			Some(">=") => bit(float(pop()) >= float(cond)),
			Some("<=") => bit(float(pop()) <= float(cond)),
			Some("var") => bit(is_truthy(local(ctx, cond))),
			Some("toggle") => bit(is_truthy(toggle(ctx, cond))),
			Some("vis") => bit(local(ctx, pop()) == cond),
			Some("visnot") => bit(local(ctx, pop()) != cond),
			Some("tis") => bit(toggle(ctx, pop()) == cond),
			Some("tisnot") => bit(toggle(ctx, pop()) != cond),
			_ => bit(is_truthy(cond)),
		};
	}
	let truthy = is_truthy(cond);
	match (legacy, truthy) {
		(true, true) => Block::Parse,
		(true, false) => Block::Ignore,
		(false, _) => Block::When { truthy, keep },
	}
}

fn trim_lines(text: &JsStr, mut kept: Range<usize>) -> Range<usize> {
	while !kept.is_empty() {
		let part = &text[kept.clone()];
		let first = part.find("\n").unwrap_or(part.len());
		if !part[..first].trim().is_empty() {
			break;
		}
		kept.start = (kept.start + first + 1).min(kept.end);
	}
	while !kept.is_empty() {
		let part = &text[kept.clone()];
		let last = part.rfind("\n").map_or(0, |nl| nl + 1);
		if !part[last..].trim().is_empty() {
			break;
		}
		kept.end = (kept.start + last).saturating_sub(1).max(kept.start);
	}
	kept
}

fn local<'a>(ctx: &'a mut dyn Context, key: Option<&JsStr>) -> Option<&'a JsStr> {
	Some(ctx.read_chat_var(key_or_undef(key), VarRead::Compare).text())
}

fn toggle<'a>(ctx: &'a mut dyn Context, key: Option<&JsStr>) -> Option<&'a JsStr> {
	let mut full = JsString::new();
	full.push_str("toggle_");
	full.push_str(key_or_undef(key));
	Some(ctx.get_global_var(&full).unwrap_or(JsStr::from_str("null")))
}

fn key_or_undef(s: Option<&JsStr>) -> &JsStr {
	s.unwrap_or(JsStr::from_str("undefined"))
}

fn is_truthy(s: Option<&JsStr>) -> bool {
	matches!(s, Some(s) if s == "true" || s == "1")
}
