use std::borrow::Cow;
use std::{iter, mem};

use super::buffer::Buffer;
use super::builtin::Vars;
use super::control::Funcs;
use super::lexer;
use crate::error::{Error, Result};
use crate::input::{Context, Options, STACK_LIMIT_TEXT};
use crate::jsimpl::{JsStr, JsString};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Purity {
	Normal,
	Opaque,
	Pure,
}

pub(super) struct Frame<'src> {
	pub(super) source: Cow<'src, JsStr>,
	pub(super) cursor: u32,
	pub(super) purity: Purity,
	pub(super) funcs: Funcs,
	pub(super) vars: Vars,
	scopes: u32,
	base: u32,
}

impl<'src> Frame<'src> {
	pub(super) fn new(source: Cow<'src, JsStr>, scopes: usize, base: usize) -> Self {
		let source = match source {
			Cow::Borrowed(s) => lexer::expand_tavern_macros(s),
			Cow::Owned(s) => match lexer::expand_tavern_macros(&s) {
				Cow::Borrowed(_) => Cow::Owned(s),
				Cow::Owned(expanded) => Cow::Owned(expanded),
			},
		};
		assert!(source.len() <= u32::MAX as usize, "source too long");
		Self {
			source,
			cursor: 0,
			purity: Purity::Normal,
			funcs: Funcs::default(),
			vars: Vars::default(),
			scopes: u32::try_from(scopes).expect("output too long"),
			base: u32::try_from(base).expect("output too long"),
		}
	}

	pub(super) fn len(&self) -> usize {
		self.source.len()
	}

	pub(super) fn scopes(&self) -> usize {
		self.scopes as usize
	}

	pub(super) fn base(&self) -> usize {
		self.base as usize
	}

	pub(super) fn inject(&mut self, text: &JsStr) -> bool {
		let len = text.len();
		if len == 0 {
			return true;
		}
		let at = self.cursor as usize;
		if let Cow::Owned(source) = &mut self.source
			&& len <= at
		{
			let to = at - len;
			let start = source.floor_code_point_boundary(to);
			let joins_right =
				super::ends_with_lead(text) && super::starts_with_trail(&source[at..]);
			let joins_left = start == to
				&& super::ends_with_lead(&source[..to])
				&& super::starts_with_trail(text);
			if !joins_right && !joins_left {
				// SAFETY: `start..to` gets ASCII spaces; `to..at` is valid WTF-8 with no seam merge.
				let bytes = unsafe { source.as_mut_vec() };
				bytes[start..to].fill(b' ');
				bytes[to..at].copy_from_slice(text.as_bytes());
				self.cursor = to as u32;
				return true;
			}
		}
		let rest = &self.source[at..];
		let unread = len + rest.len();
		let Some(room) = (u32::MAX as usize).checked_sub(unread) else {
			return false;
		};
		// front headroom for future injects
		let headroom = (unread / 4).min(room);
		let mut grown = JsString::with_capacity(headroom + unread);
		// SAFETY: only ASCII spaces are pushed.
		unsafe { grown.as_mut_vec() }.extend(iter::repeat_n(b' ', headroom));
		grown.push_str(text);
		grown.push_str(rest);
		self.source = Cow::Owned(grown);
		self.cursor = headroom as u32;
		true
	}

	pub(super) fn finish(&mut self) {
		self.cursor = self.source.len() as u32;
	}
}

pub(super) enum Callee {
	Func,
	Prompt,
	History,
	HistoryItem,
}

struct Caller<'eng> {
	frame: Frame<'eng>,
	callee: Callee,
	start: u32,
}

pub(super) struct State<'eng> {
	pub(super) opt: &'eng Options,
	pub(super) ctx: &'eng mut dyn Context,
	pub(super) buf: Buffer,
	pub(super) tmp: JsString,
	pub(super) funcs: Funcs,
	callers: Vec<Caller<'eng>>,
	left: u32,
}

impl<'eng> State<'eng> {
	pub(super) fn new(
		opt: &'eng Options,
		ctx: &'eng mut dyn Context,
		buf: Buffer,
	) -> Self {
		Self {
			opt,
			ctx,
			buf,
			tmp: JsString::new(),
			funcs: Funcs::new(),
			callers: Vec::new(),
			left: opt.budget.alloc,
		}
	}

	pub(super) fn visualize(&self) -> bool {
		self.opt.visualize
			&& !(self.opt.compat.drop_visualize
				&& self.callers.iter().any(|c| !matches!(c.callee, Callee::Func)))
	}

	pub(super) fn in_history(&self) -> bool {
		matches!(self.callers.last(), Some(Caller { callee: Callee::History, .. }))
	}

	pub(super) fn alloc_left(&self) -> usize {
		self.left.min(self.opt.budget.text) as usize
	}

	pub(super) fn alloc_err(&self) -> Error {
		Error::AllocBudget { limit: self.opt.budget.alloc }
	}

	pub(super) fn spend(&mut self, bytes: usize) -> Result<()> {
		if bytes > self.opt.budget.text as usize {
			return Err(self.alloc_err());
		}
		let left = u32::try_from(bytes).ok().and_then(|n| self.left.checked_sub(n));
		self.left = left.ok_or_else(|| self.alloc_err())?;
		Ok(())
	}

	pub(super) fn enter(
		&mut self,
		frame: &mut Frame<'eng>,
		start: usize,
		callee: Callee,
		source: Option<JsString>,
	) -> Result<()> {
		let limit = self.opt.compat.stack_limit;
		let limited = match callee {
			Callee::Prompt => !frame.funcs.enter(limit),
			Callee::HistoryItem => !self.funcs.enter(limit),
			Callee::Func | Callee::History => false,
		};
		if limited {
			self.buf.replace_tag(start, STACK_LIMIT_TEXT.as_ref());
			return self.spend(STACK_LIMIT_TEXT.len());
		}
		if matches!(callee, Callee::Prompt | Callee::History) {
			mem::swap(&mut self.funcs, &mut frame.funcs);
		}
		let undefined = source.is_none();
		self.push(frame, start, source.unwrap_or_default(), callee)?;
		// undefined data: Risu throws inside the render
		if undefined {
			return Err(Error::Throw);
		}
		Ok(())
	}

	pub(super) fn exit(&mut self, frame: &mut Frame<'eng>) {
		self.buf.truncate(frame.scopes(), frame.base());
		self.buf.push(&self.tmp);
		frame.finish();
	}

	pub(super) fn finish(&mut self, frame: &mut Frame<'eng>) -> bool {
		let Some(caller) = self.pop() else { return false };
		self.buf.remove(caller.start as usize..frame.base());
		*frame = caller.frame;
		true
	}

	pub(super) fn unwind(
		&mut self,
		mut depth: usize,
		mut base: usize,
	) -> Result<Frame<'eng>> {
		while let Some(caller) = self.pop() {
			if matches!(caller.callee, Callee::Prompt | Callee::History) {
				// `{{tag}}` stays as text
				self.buf.truncate(depth, base);
				return Ok(caller.frame);
			}
			depth = caller.frame.scopes();
			base = caller.frame.base();
		}
		Err(Error::Throw)
	}

	fn new_frame(&mut self, source: JsString) -> Result<Frame<'eng>> {
		let mut callee =
			Frame::new(Cow::Owned(source), self.buf.scope_depth(), self.buf.len());
		self.spend(callee.len())?;
		callee.funcs = self.funcs.fork();
		Ok(callee)
	}

	fn push(
		&mut self,
		frame: &mut Frame<'eng>,
		start: usize,
		source: JsString,
		callee: Callee,
	) -> Result<()> {
		if self.callers.len() >= self.opt.budget.depth as usize {
			return Err(Error::DepthBudget { limit: self.opt.budget.depth });
		}
		self.buf.push("}}");
		let next = self.new_frame(source)?;
		let caller = mem::replace(frame, next);
		let start = u32::try_from(start).expect("output too long");
		self.callers.push(Caller { frame: caller, callee, start });
		Ok(())
	}

	fn pop(&mut self) -> Option<Caller<'eng>> {
		let mut caller = self.callers.pop()?;
		match caller.callee {
			Callee::Func => {}
			Callee::HistoryItem => self.funcs.leave(self.opt.compat.leak_funcs),
			Callee::Prompt | Callee::History => {
				mem::swap(&mut self.funcs, &mut caller.frame.funcs);
				caller.frame.funcs.leave(self.opt.compat.leak_funcs);
			}
		}
		Some(caller)
	}
}
