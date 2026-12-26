use std::mem;

use rustc_hash::FxHashMap;

use crate::engine::state::{Callee, Frame, State};
use crate::error::Result;
use crate::input::{RISU_STACK_LIMIT, STACK_LIMIT_TEXT};
use crate::jsimpl::{self, JsStr, JsString, Replacer};

pub(super) fn close(state: &mut State<'_>, start: usize, body: usize) {
	let head = state.buf.block_head(start, body);
	let name = head.split(" ").nth(1).unwrap_or("".as_ref()).to_owned();
	let body = state.buf.block_body(body).trim().to_owned();
	state.funcs.defs.insert(name, body);
	state.buf.clear_tag(start);
}

pub(crate) fn call<'eng>(
	state: &mut State<'eng>,
	frame: &mut Frame<'eng>,
	start: usize,
) -> Result<()> {
	let rest = &state.buf.tag_body(start)["call::".len()..];
	let left = state.alloc_left();
	match state.funcs.expand(rest, state.opt.compat.stack_limit, left) {
		Expand::Over => Err(state.alloc_err()),
		Expand::Missing => {
			state.buf.push("}}"); // keep as text
			Ok(())
		}
		Expand::Limit => {
			state.buf.replace_tag(start, STACK_LIMIT_TEXT.as_ref());
			state.spend(STACK_LIMIT_TEXT.len())
		}
		Expand::Body(source) => state.enter(frame, start, Callee::Func, Some(source)),
	}
}

enum Expand {
	Missing,
	Limit,
	Over,
	Body(JsString),
}

#[derive(Default)]
pub(crate) struct Funcs {
	defs: FxHashMap<JsString, JsString>,
	called: bool,
	calls: u8,
}

impl Funcs {
	pub(crate) fn new() -> Self {
		Self { calls: 1, ..Self::default() }
	}

	pub(crate) fn fork(&self) -> Self {
		Self { calls: self.calls, ..Self::default() }
	}

	pub(crate) fn enter(&mut self, limited: bool) -> bool {
		self.calls = self.calls.saturating_add(1);
		!(limited && self.calls > RISU_STACK_LIMIT)
	}

	pub(crate) fn leave(&mut self, leak: bool) {
		if !(leak && self.called) {
			*self = self.fork();
		}
	}

	fn expand(&mut self, rest: &JsStr, limited: bool, left: usize) -> Expand {
		if limited && self.calls > RISU_STACK_LIMIT {
			return Expand::Limit;
		}
		let args = rest.split("::");
		let Some(mut data) = self.defs.get(args.clone().next().unwrap()).cloned() else {
			return Expand::Missing;
		};
		self.called = true;
		if !self.enter(limited) {
			return Expand::Limit;
		}
		let mut next = JsString::new();
		let mut pattern = JsString::from("{{arg::");
		for (i, arg) in args.enumerate() {
			pattern.truncate("{{arg::".len());
			jsimpl::push_number(&mut pattern, i as f64);
			pattern.push_str("}}");
			let replacer = Replacer::new(&data, &pattern);
			if replacer.is_empty() {
				continue;
			}
			next.clear();
			if replacer.push_within(&mut next, arg, left).is_none() {
				return Expand::Over;
			}
			mem::swap(&mut data, &mut next);
		}
		Expand::Body(data)
	}
}
