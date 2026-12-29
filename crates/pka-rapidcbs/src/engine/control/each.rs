use std::borrow::Cow;
use std::ops::Range;

use super::trim_indent_into;
use crate::engine::state::{Frame, State};
use crate::error::Result;
use crate::jsimpl::json::{Item, List};
use crate::jsimpl::{JsStr, JsString, Replacer};

pub(super) fn close<'eng>(
	state: &mut State<'eng>,
	frame: &mut Frame<'eng>,
	start: usize,
	body: usize,
	keep: bool,
) -> Result<()> {
	let head = state.buf.block_head(start, body);
	let body = state.buf.block_body(body);
	let left = state.alloc_left();
	let out = &mut state.tmp;
	out.clear();
	let Some((list, var)) = parse_each_tag(head, keep) else {
		state.buf.clear_tag(start);
		return inject(state, frame, 0..0);
	};
	let template = if keep {
		Cow::Borrowed(body)
	} else {
		let mut owned = JsString::new();
		trim_indent_into(body, &mut owned);
		Cow::Owned(owned)
	};
	let mut slot = JsString::from("{{slot::");
	slot.push_str(var);
	slot.push_str("}}");
	let replacer = Replacer::new(&template, &slot);
	let mut text = JsString::new();
	for item in List::parse(list) {
		let item: &JsStr = match &item {
			Item::Str(s) => s,
			// no slot shows it
			_ if replacer.is_empty() => JsStr::from_str(""),
			_ => {
				text.clear();
				if item.push_json(&mut text, left).is_none() {
					return Err(state.alloc_err());
				}
				&text
			}
		};
		if replacer.push_within(out, item, left).is_none() {
			return Err(state.alloc_err());
		}
	}
	let added = if keep { 0..out.len() } else { out.trim_range() };
	state.buf.clear_tag(start);
	inject(state, frame, added)
}

fn parse_each_tag(head: &JsStr, keep: bool) -> Option<(&JsStr, &JsStr)> {
	let mut spec = head["#each".len()..].trim();
	if keep {
		spec = spec["::keep ".len()..].trim();
	}
	if let Some(rest) = spec.strip_prefix("as ") {
		spec = rest.trim();
	}
	match spec.rfind(" as ") {
		// skip ` as `
		Some(at) => Some((&spec[..at], spec[at + 4..].trim())),
		// legacy `#each list var` without `as`
		None => spec.rsplit_once(" "),
	}
}

fn inject<'eng>(
	state: &mut State<'eng>,
	frame: &mut Frame<'eng>,
	range: Range<usize>,
) -> Result<()> {
	state.spend(range.len())?;
	if !frame.inject(&state.tmp[range]) {
		return Err(state.alloc_err());
	}
	Ok(())
}
