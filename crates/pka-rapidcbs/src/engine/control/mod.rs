mod each;
mod func;
mod when;

pub(super) use func::{Funcs, call};

use std::ops::Range;

use crate::engine::lexer::{self, Token};
use crate::engine::state::{Frame, Purity, State};
use crate::error::{Error, Result};
use crate::input::{CompatFlags, Context, ListContext, RISU_SCOPE_LIMIT};
use crate::jsimpl::json::{Item, ItemsWriter};
use crate::jsimpl::{self, JsStr, JsString};

const SCAN_ROOM: usize = RISU_SCOPE_LIMIT / 2;

#[derive(Debug, Clone, Copy)]
pub(super) enum Block {
	Parse,
	IfPure,
	Ignore,
	When { truthy: bool, keep: bool },
	LazyWhen { truthy: bool, keep: bool, eval: bool },
	Pure,
	PureDisplay,
	Code,
	Escape { keep: bool },
	Each { keep: bool },
	Func,
	Seal,
	Marker,
}

impl Block {
	const fn is_pure(self) -> bool {
		matches!(
			self,
			Self::Ignore
				| Self::LazyWhen { eval: false, .. }
				| Self::Pure
				| Self::PureDisplay
				| Self::Escape { .. }
				| Self::Each { .. }
				| Self::Func
		)
	}

	fn resolve(ctx: &mut dyn Context, tag: &JsStr) -> Option<Self> {
		if !tag.starts_with("#") {
			return None;
		}
		Some(match tag {
			t if t.starts_with("#if") => {
				let cond = t.split(" ").nth(1).is_some_and(|c| c == "true" || c == "1");
				match (cond, t.starts_with("#if_pure")) {
					(false, _) => Self::Ignore,
					(true, true) => Self::IfPure,
					(true, false) => Self::Parse,
				}
			}
			t if t.starts_with("#when") => when::eval(ctx, &t["#when".len()..]),
			t if t == "#pure" => Self::Pure,
			t if t == "#pure_display" || t == "#puredisplay" => Self::PureDisplay,
			t if t == "#code" => Self::Code,
			t if t.starts_with("#escape") => {
				Self::Escape { keep: t["#escape".len()..].trim() == "::keep" }
			}
			t if t.starts_with("#each") => {
				Self::Each { keep: t["#each".len()..].trim().starts_with("::keep ") }
			}
			t if t.starts_with("#func") && t.contains(" ") => Self::Func,
			_ => return None,
		})
	}
}

pub(super) fn open(state: &mut State<'_>, frame: &mut Frame<'_>, start: usize) {
	let dat = state.buf.tag_body(start);
	// own `:else`: swap arms
	if dat == ":else"
		&& let Some(Block::LazyWhen { truthy, keep, eval }) =
			state.buf.top_block(frame.scopes())
		&& truthy == eval
	{
		return when::swap(state, frame, start, truthy, keep);
	}
	if frame.purity != Purity::Normal {
		// `:else` has no matching `{{/}}`
		let marker = dat != ":else";
		state.buf.push("}}"); // keep as text
		if marker {
			let at = state.buf.len();
			state.buf.open_block(at, Block::Marker);
		}
		return;
	}
	let block = match state.in_history() && dat.starts_with("#seal ") {
		true => Some(Block::Seal),
		false => Block::resolve(state.ctx, dat),
	};
	let Some(block) = block else {
		return state.buf.push("}}"); // keep as text
	};
	let block = match block {
		// false `#if`: whole block -> ""
		Block::Ignore => {
			if skip(state, frame, SkipMode::Ignore) == Some(Stop::End) {
				state.buf.clear_tag(start);
				return;
			}
			Block::Ignore
		}
		Block::When { truthy: false, keep } if !state.opt.compat.eager_when => {
			match skip(state, frame, SkipMode::Then) {
				Some(Stop::End) => {
					state.buf.clear_tag(start);
					return;
				}
				Some(Stop::Else) => {
					state.buf.clear_tag(start);
					// jumped past `:else`: run else arm directly
					Block::LazyWhen { truthy: false, keep, eval: true }
				}
				None => Block::LazyWhen { truthy: false, keep, eval: false },
			}
		}
		Block::When { truthy: true, keep } if !state.opt.compat.eager_when => {
			Block::LazyWhen { truthy: true, keep, eval: true }
		}
		block => block,
	};
	frame.purity = if !block.is_pure() {
		Purity::Normal
	} else if !state.opt.compat.eager_call || matches!(block, Block::LazyWhen { .. }) {
		Purity::Opaque
	} else {
		Purity::Pure
	};
	state.buf.open_block(start, block);
}

pub(super) fn close<'eng>(
	state: &mut State<'eng>,
	frame: &mut Frame<'eng>,
	block: Block,
	start: usize,
	body: usize,
	end: usize,
) -> Result<()> {
	if matches!(block, Block::Marker) {
		state.buf.push("}}");
		return Ok(());
	}
	state.buf.clear_tag(end);
	if block.is_pure() {
		frame.purity = Purity::Normal;
	}
	let text = state.buf.block_body(body);
	match block {
		Block::Parse => {
			state.tmp.clear();
			let kept = trim_indent_into(text, &mut state.tmp);
			state.buf.replace_tag(start, &state.tmp[kept]);
		}
		Block::IfPure => {
			let len = text.len();
			state.buf.crop_block(start, body, 0..len);
		}
		Block::Ignore => state.buf.crop_block(start, body, 0..0),
		Block::When { truthy, keep } => when::close(state, start, body, keep, truthy),
		Block::LazyWhen { eval: false, .. } => state.buf.crop_block(start, body, 0..0),
		Block::LazyWhen { truthy, keep, .. } => {
			// falsy arm that runs = after `:else`
			let kept = when::crop(text, keep, false, !truthy);
			state.buf.crop_block(start, body, kept);
		}
		Block::Pure => {
			let kept = text.trim_range();
			state.buf.crop_block(start, body, kept);
		}
		Block::PureDisplay => {
			state.tmp.clear();
			display_into(text, &mut state.tmp);
			state.buf.replace_tag(start, &state.tmp);
		}
		Block::Escape { keep } => {
			state.tmp.clear();
			let text = if keep { text } else { text.trim() };
			escape_into(text, &mut state.tmp);
			state.buf.replace_tag(start, &state.tmp);
		}
		Block::Code => {
			state.tmp.clear();
			normalize_into(text, &mut state.tmp);
			state.buf.replace_tag(start, &state.tmp);
		}
		Block::Each { keep } => return each::close(state, frame, start, body, keep),
		Block::Func => func::close(state, start, body),
		Block::Seal => return seal(state, start, body),
		Block::Marker => unreachable!(),
	}
	Ok(())
}

pub(super) fn skip(
	state: &State<'_>,
	frame: &mut Frame<'_>,
	mode: SkipMode,
) -> Option<Stop> {
	let compat = state.opt.compat;
	if compat.scope_limit && state.buf.scope_depth() - frame.scopes() >= SCAN_ROOM {
		return None;
	}
	let (end, stop) = scan_skip(&frame.source, frame.cursor, mode, compat)?;
	frame.cursor = end;
	Some(stop)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Open {
	Ok,
	Call,
	Bail,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Stop {
	Else,
	End,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SkipMode {
	Ignore,
	Then,
	Else,
}

#[derive(Default)]
struct Nesting {
	tags: usize, // opened `{{`
	blks: usize, // opened `#`/`:`
	kind: u8,    // outer tag
}

impl Nesting {
	fn open(&mut self, head: &[u8]) -> Open {
		let (found, res) = match head {
			[b'c', b'a', b'l', b'l', b':', b':', ..] => (0, Open::Call),
			// `:else` opens no block; `//...` is comment
			[b':', b'e', b'l', b's', b'e', b'}', b'}', ..] => (b'e', Open::Ok),
			[b'/', b'/', ..] => (0, Open::Ok),
			[b @ (b'#' | b':' | b'/'), ..] => (*b, Open::Ok),
			_ => (0, Open::Ok),
		};
		match self.tags {
			0 => self.kind = found,
			// this `:else` not a branch
			_ if found != 0 && found != b'e' => return Open::Bail,
			_ => {}
		}
		self.tags += 1;
		res
	}

	fn close(&mut self) -> Option<Stop> {
		// `}}` with no `{{` = text
		if self.tags == 0 {
			return None;
		}
		self.tags -= 1;
		match self.kind {
			_ if self.tags > 0 => {}
			b'#' | b':' => self.blks += 1,
			b'/' if self.blks == 0 => return Some(Stop::End),
			b'/' => self.blks -= 1,
			b'e' if self.blks == 0 => return Some(Stop::Else),
			_ => {}
		}
		None
	}

	fn has_room(&self) -> bool {
		self.tags + self.blks < SCAN_ROOM
	}
}

fn scan_skip(
	source: &JsStr,
	mut at: u32,
	mode: SkipMode,
	compat: CompatFlags,
) -> Option<(u32, Stop)> {
	let bytes = source.as_bytes();
	let mut nest = Nesting::default();
	loop {
		match lexer::next(bytes, &mut at)? {
			Token::Text { .. } => {}
			Token::Open if !compat.scope_limit || nest.has_room() => {
				match nest.open(&bytes[at as usize..]) {
					Open::Ok => {}
					// eager call runs even in false `#if`
					Open::Call if mode != SkipMode::Ignore || !compat.eager_call => {}
					Open::Call | Open::Bail => return None,
				}
			}
			Token::Close => match nest.close() {
				Some(Stop::End) => return Some((at, Stop::End)),
				Some(Stop::Else) if mode == SkipMode::Then => {
					return Some((at, Stop::Else));
				}
				Some(Stop::Else) | None => {}
			},
			_ => return None,
		}
	}
}

fn trim_indent_into(body: &JsStr, out: &mut JsString) -> Range<usize> {
	out.reserve(body.len());
	for (i, line) in body.trim().split("\n").enumerate() {
		if i > 0 {
			out.push_str("\n");
		}
		out.push_str(line.trim_start());
	}
	out.trim_range()
}

fn display_into(body: &JsStr, out: &mut JsString) {
	let body = body.trim();
	let bytes = body.as_bytes();
	out.reserve(bytes.len());
	let mut from = 0;
	let mut i = 0;
	while i + 1 < bytes.len() {
		let repl = match (bytes[i], bytes[i + 1]) {
			(b'{', b'{') => "\\{\\{",
			(b'}', b'}') => "\\}\\}",
			_ => {
				i += 1;
				continue;
			}
		};
		out.push_str(&body[from..i]);
		out.push_str(repl);
		i += 2;
		from = i;
	}
	out.push_str(&body[from..]);
}

fn escape_into(body: &JsStr, out: &mut JsString) {
	out.reserve(body.len());
	let mut from = 0;
	for (at, &b) in body.as_bytes().iter().enumerate() {
		// Risu PUA escape placeholders
		let unit = match b {
			b'{' => 0xE9B8,
			b'}' => 0xE9B9,
			b'(' => 0xE9BA,
			b')' => 0xE9BB,
			_ => continue,
		};
		out.push_str(&body[from..at]);
		out.push_code_unit(unit);
		from = at + 1;
	}
	out.push_str(&body[from..]);
}

fn normalize_into(body: &JsStr, out: &mut JsString) {
	// drop `\n`, `\t`
	let flat: Vec<u16> =
		body.trim().code_units().filter(|&u| u != 0xA && u != 0x9).collect();
	let hex = |at: usize| {
		let digits = flat.get(at + 2..at + 6)?;
		// `\u`
		flat[at..].starts_with(&[0x5C, 0x75]).then_some(())?;
		digits.iter().try_fold(0, |unit, &d| {
			Some(unit << 4 | char::from_u32(u32::from(d))?.to_digit(16)? as u16)
		})
	};
	// decode `\uXXXX` before other `\` escapes
	let mut decoded = Vec::with_capacity(flat.len());
	let mut at = 0;
	while at < flat.len() {
		match hex(at) {
			Some(unit) => {
				decoded.push(unit);
				at += 6;
			}
			None => {
				decoded.push(flat[at]);
				at += 1;
			}
		}
	}
	out.reserve(decoded.len());
	let mut units = decoded.into_iter().peekable();
	while let Some(unit) = units.next() {
		let next = units.peek().copied();
		let Some(next) =
			// JS `.` skips newlines (from `\u000a`)
			next.filter(|&n| unit == 0x5C && !jsimpl::is_line_terminator(n))
		else {
			out.push_code_unit(unit);
			continue;
		};
		units.next();
		out.push_code_unit(match next {
			0x6E => 0xA, // n
			0x72 => 0xD, // r
			0x74 => 0x9, // t
			0x62 => 0x8, // b
			0x66 => 0xC, // f
			0x76 => 0xB, // v
			0x78 => 0x0, // x
			unit => unit,
		});
	}
}

fn seal(state: &mut State<'_>, start: usize, body: usize) -> Result<()> {
	let head = state.buf.block_head(start, body);
	let at: usize =
		head["#seal ".len()..].to_string_lossy().parse().expect("own source");
	let limit = state.alloc_left();
	let msg = match at.checked_sub(1) {
		Some(i) => state.ctx.get_list_item(ListContext::Messages, i),
		None => Some(JsStr::from_str("{\"role\":\"char\",\"data\":\"\"}")),
	};
	let body = state.buf.block_body(body);
	let mut item =
		JsString::with_capacity(limit.min(msg.map_or(0, |m| m.len()) + body.len()));
	// not an object: Risu throws
	let fits = msg
		.and_then(Item::parse)
		.and_then(|m| {
			m.push_set(&mut item, "data".as_ref(), Some(body), limit)
		})
		.ok_or(Error::Throw)?;
	state.tmp.clear();
	// one-element array, used without its `[`
	let quoted =
		ItemsWriter::new(&mut state.tmp, limit + 1).and_then(|mut w| w.push_str(&item));
	if !fits || quoted.is_none() {
		return Err(state.alloc_err());
	}
	state.buf.replace_tag(start, &state.tmp[1..]);
	state.spend(state.tmp.len() - 1)
}
