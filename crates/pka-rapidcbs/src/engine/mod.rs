mod buffer;
mod builtin;
mod control;
mod lexer;
mod state;

use std::borrow::Cow;
use std::ops::Range;

use buffer::Buffer;
use builtin::Eval;
use lexer::Token;
use state::{Callee, Frame, Purity, State};

use crate::error::{Error, Result};
use crate::input::{Context, Options, RISU_SCOPE_LIMIT};
use crate::jsimpl::{JsStr, JsString};

pub fn render<'src>(
	src: &'src JsStr,
	opt: &Options,
	ctx: &mut dyn Context,
) -> Result<Cow<'src, JsStr>> {
	let Some((head, tail)) = lexer::split_open(src) else {
		return Ok(Cow::Borrowed(src));
	};
	let mut out = JsString::with_capacity(src.len());
	out.push_str(head);
	let state = State::new(opt, ctx, Buffer::new(out));
	let mut frame = Frame::new(Cow::Borrowed(tail), 0, 0);
	frame.funcs = state.funcs.fork();
	exec(state, frame).map(Cow::Owned)
}

fn exec<'eng>(mut state: State<'eng>, mut frame: Frame<'eng>) -> Result<JsString> {
	loop {
		match resume(&mut state, &mut frame) {
			Ok(()) => return Ok(state.buf.into_output()),
			Err(Error::Throw) => frame = state.unwind(frame.scopes(), frame.base())?,
			Err(error) => return Err(error),
		}
	}
}

fn resume<'eng>(state: &mut State<'eng>, frame: &mut Frame<'eng>) -> Result<()> {
	loop {
		if state.ctx.stopped() {
			return Err(Error::Stopped);
		}
		if state.buf.len() > state.opt.budget.text as usize {
			return Err(state.alloc_err());
		}
		let Some(token) = lexer::next(frame.source.as_bytes(), &mut frame.cursor) else {
			state.buf.unwind_frame(frame.scopes(), state.opt.compat.scope_limit);
			if !state.finish(frame) {
				return Ok(());
			}
			continue;
		};
		match token {
			Token::Text { start, end } => {
				state.buf.push(&frame.source[start as usize..end as usize]);
			}
			Token::Open => open(state, frame)?,
			Token::Close => close(state, frame)?,
			Token::LegacyOpen => state.buf.open_tag(),
			Token::LegacyClose => close_legacy(state, frame.scopes()),
		}
	}
}

fn open<'eng>(state: &mut State<'eng>, frame: &mut Frame<'eng>) -> Result<()> {
	let at = frame.cursor;
	let bytes = frame.source.as_bytes();
	let Some(Token::Text { start, end }) = lexer::next(bytes, &mut frame.cursor) else {
		frame.cursor = at;
		state.buf.open_tag();
		return Ok(());
	};
	let body = &bytes[start as usize..end as usize];
	let depth = state.buf.scope_depth() + 1 - frame.scopes();
	let leaf = bytes[end as usize..].starts_with(b"}}")
		&& frame.purity == Purity::Normal
		&& !matches!(body[0], b'#' | b':' | b'/')
		&& !body.starts_with(b"call::")
		&& !(state.opt.compat.scope_limit && depth >= RISU_SCOPE_LIMIT);
	if leaf {
		frame.cursor = end + 2;
		return eval(state, frame, state.buf.len(), Some(start..end));
	}
	state.buf.open_tag();
	state.buf.push(&frame.source[start as usize..end as usize]);
	Ok(())
}

fn close<'eng>(state: &mut State<'eng>, frame: &mut Frame<'eng>) -> Result<()> {
	let Some(start) = state.buf.close_tag(frame.scopes(), state.opt.compat.scope_limit)
	else {
		state.buf.push("}}");
		return Ok(());
	};
	match state.buf.tag_body(start).as_bytes() {
		[b'#' | b':', ..] => {
			control::open(state, frame, start);
			return Ok(());
		}
		// `/...` closes blocks; `//...` is comment
		[b'/', rest @ ..] if !rest.starts_with(b"/") => {
			if let Some((block, open, body)) = state.buf.close_block(frame.scopes()) {
				return control::close(state, frame, block, open, body, start);
			}
		}
		[b'c', b'a', b'l', b'l', b':', b':', ..] if frame.purity != Purity::Opaque => {
			return control::call(state, frame, start);
		}
		_ => {}
	}
	if frame.purity != Purity::Normal {
		state.buf.push("}}"); // keep as text
		return Ok(());
	}
	eval(state, frame, start, None)
}

fn close_legacy(state: &mut State<'_>, depth: usize) {
	let Some(start) = state.buf.close_tag(depth, state.opt.compat.scope_limit) else {
		return state.buf.push("#}");
	};
	let body = state.buf.tag_body(start);
	// eval legacy if
	let result = body.split_once("\n").and_then(|(logic, content)| {
		let mut stmt = logic.split(" ");
		stmt.next().is_some_and(|s| s == "if").then(|| match stmt.next() {
			Some(s) if s.is_empty() || s == "0" || s == "-1" => 0..0,
			_ => {
				let at = body.len() - content.len();
				let kept = content.trim_range();
				at + kept.start..at + kept.end
			}
		})
	});
	match result {
		Some(range) => state.buf.crop_tag(start, range),
		None => state.buf.restore_legacy_tag(start),
	}
}

fn eval<'eng>(
	state: &mut State<'eng>,
	frame: &mut Frame<'eng>,
	start: usize,
	leaf: Option<Range<u32>>,
) -> Result<()> {
	state.tmp.clear();
	let body = match &leaf {
		Some(body) => &frame.source[body.start as usize..body.end as usize],
		None => state.buf.tag_body(start),
	};
	if state.in_history()
		&& let Some(at) = body.strip_prefix("msg::")
		&& let Ok(at) = at.to_string_lossy().parse()
	{
		let source = builtin::history_item(state.ctx, at).map(JsStr::to_owned);
		return state.enter(frame, start, Callee::HistoryItem, source);
	}
	let visualize = state.visualize();
	let before = state.alloc_left();
	let mut left = before;
	let result = builtin::eval(
		state.opt,
		visualize,
		state.ctx,
		&mut left,
		&mut frame.vars,
		body,
		&mut state.tmp,
	);
	let keep = match &result {
		None | Some(Eval::History | Eval::Render(None)) => true,
		Some(Eval::Render(Some(_))) => state.opt.compat.render_throw,
		_ => false,
	};
	if keep && let Some(range) = leaf {
		state.buf.push("{{");
		state.buf.push(&frame.source[range.start as usize..range.end as usize]);
	}
	let len = match result {
		Some(Eval::Borrowed(text)) => {
			state.buf.replace_tag(start, text);
			text.len()
		}
		Some(Eval::Scratch) => {
			state.buf.replace_tag(start, &state.tmp);
			state.tmp.len()
		}
		Some(Eval::Num(x)) => state.buf.replace_tag_num(start, x),
		Some(Eval::Render(text)) => {
			let source = text.map(JsStr::to_owned);
			return state.enter(frame, start, Callee::Prompt, source);
		}
		Some(Eval::History) => {
			let source = Some(state.tmp.clone());
			return state.enter(frame, start, Callee::History, source);
		}
		Some(Eval::Return) => {
			state.exit(frame);
			0
		}
		Some(Eval::Bkspc) => {
			state.buf.erase(start, frame.scopes(), frame.base(), true);
			0
		}
		Some(Eval::Erase) => {
			state.buf.erase(start, frame.scopes(), frame.base(), false);
			0
		}
		Some(Eval::Over) => return Err(state.alloc_err()),
		Some(Eval::Throw) => return Err(Error::Throw),
		None => {
			state.buf.push("}}"); // keep as text
			0
		}
	};
	// output size + work a builtin charged
	state.spend(len + (before - left))
}

fn ends_with_lead(s: &JsStr) -> bool {
	matches!(s.as_bytes().last_chunk::<3>(), Some([0xED, 0xA0..=0xAF, _]))
}

fn starts_with_trail(s: &JsStr) -> bool {
	matches!(s.as_bytes().first_chunk::<3>(), Some([0xED, 0xB0..=0xBF, _]))
}
