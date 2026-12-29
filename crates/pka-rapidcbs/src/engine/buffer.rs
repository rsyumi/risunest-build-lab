use std::ops::Range;

use super::control::Block;
use crate::input::RISU_SCOPE_LIMIT;
use crate::jsimpl::{self, JsStr, JsString};

#[derive(Clone, Copy)]
enum Scope {
	Tag(usize),
	Block { block: Block, start: usize, body: usize },
}

pub(super) struct Buffer {
	output: JsString,
	scopes: Vec<Scope>,
}

impl Buffer {
	pub(super) fn new(output: JsString) -> Self {
		Self { output, scopes: Vec::new() }
	}

	pub(super) fn into_output(self) -> JsString {
		self.output
	}

	pub(super) fn len(&self) -> usize {
		self.output.len()
	}

	pub(super) fn scope_depth(&self) -> usize {
		self.scopes.len()
	}

	pub(super) fn push<S: AsRef<JsStr> + ?Sized>(&mut self, text: &S) {
		self.output.push_str(text.as_ref());
	}

	pub(super) fn truncate(&mut self, depth: usize, base: usize) {
		self.scopes.truncate(depth);
		self.output.truncate(base);
	}

	pub(super) fn remove(&mut self, range: Range<usize>) {
		self.output.replace_range(range, "");
	}

	pub(super) fn erase(&mut self, start: usize, depth: usize, base: usize, word: bool) {
		self.output.truncate(start);
		let open = self.scopes.len() > depth;
		let from = match self.scopes.last() {
			Some(&Scope::Tag(start)) if open => start + 2,
			Some(&Scope::Block { body, .. }) if open => body,
			_ => base,
		};
		let text = self.output[from..].trim_end();
		let mut bytes = text.as_bytes().iter();
		let mark = match word {
			// first unit never ends a word
			true => bytes.skip(1).rposition(|b| matches!(b, b' ' | b'\n' | b'\t')),
			false => bytes.rposition(|b| matches!(b, b'.' | b'!' | b'?' | b'\n')),
		};
		// word: cut at mark; sentence: after it
		let kept = text[..mark.map_or(0, |at| at + 1)].trim_end().len();
		self.output.truncate(from + kept);
	}

	pub(super) fn crop(&mut self, start: usize, range: Range<usize>) {
		if range.is_empty() {
			self.output.truncate(start);
			return;
		}
		self.output.truncate(range.end);
		self.output.replace_range(start..range.start, "");
	}

	pub(super) fn open_tag(&mut self) {
		let start = self.output.len();
		self.scopes.push(Scope::Tag(start));
		self.push("{{");
	}

	pub(super) fn close_tag(&mut self, depth: usize, limited: bool) -> Option<usize> {
		let len = self.scopes.len();
		if len <= depth {
			return None;
		}
		// deep tag never closes
		if limited && len - depth >= RISU_SCOPE_LIMIT {
			return None;
		}
		if let Scope::Tag(start) = self.scopes[len - 1] {
			self.scopes.truncate(len - 1);
			return Some(start);
		}
		None
	}

	pub(super) fn tag_body(&self, start: usize) -> &JsStr {
		&self.output[start + 2..] // skip `{{`
	}

	pub(super) fn replace_tag(&mut self, start: usize, text: &JsStr) {
		self.output.truncate(start);
		self.push(text);
	}

	pub(super) fn replace_tag_num(&mut self, start: usize, x: f64) -> usize {
		self.output.truncate(start);
		jsimpl::push_number(&mut self.output, x);
		self.output.len() - start
	}

	pub(super) fn restore_legacy_tag(&mut self, start: usize) {
		self.output.replace_range(start + 1..start + 2, "#"); // `{{` -> `{#`
		self.output.push_str("#}");
	}

	pub(super) fn clear_tag(&mut self, start: usize) {
		self.output.truncate(start);
	}

	pub(super) fn crop_tag(&mut self, start: usize, range: Range<usize>) {
		self.crop(start, start + 2 + range.start..start + 2 + range.end);
	}

	pub(super) fn open_block(&mut self, start: usize, block: Block) {
		if start < self.output.len() {
			// keep `}}` to stop head + body merge
			self.output.push_str("}}");
		} else if super::ends_with_lead(&self.output) {
			// lead + headless -> 1-byte guard
			self.output.push_str("\0");
		}
		let body = self.output.len();
		self.scopes.push(Scope::Block { block, start, body });
	}

	pub(super) fn close_block(&mut self, depth: usize) -> Option<(Block, usize, usize)> {
		let len = self.scopes.len();
		if len <= depth {
			return None;
		}
		if let Scope::Block { block, start, body } = self.scopes[len - 1] {
			self.scopes.truncate(len - 1);
			return Some((block, start, body));
		}
		None
	}

	pub(super) fn block_head(&self, start: usize, body: usize) -> &JsStr {
		debug_assert!(body >= start + 4 && &self.output[body - 2..body] == "}}");
		&self.output[start + 2..body - 2]
	}

	pub(super) fn block_body(&self, body: usize) -> &JsStr {
		&self.output[body..]
	}

	pub(super) fn top_block(&self, depth: usize) -> Option<Block> {
		match self.scopes.last() {
			Some(&Scope::Block { block, .. }) if self.scopes.len() > depth => Some(block),
			_ => None,
		}
	}

	pub(super) fn crop_block(&mut self, start: usize, body: usize, range: Range<usize>) {
		self.crop(start, body + range.start..body + range.end);
	}

	pub(super) fn unwind_frame(&mut self, depth: usize, limited: bool) {
		if self.scopes.len() <= depth {
			return;
		}
		let cuts = self.scopes[depth..].iter().enumerate().filter_map(|(at, scope)| {
			match *scope {
				Scope::Tag(start) if limited && at + 1 >= RISU_SCOPE_LIMIT => {
					Some(start..start + 2) // deep tag: `{{` -> `<`
				}
				Scope::Tag(_) => None,
				// unclosed blocks emit `<`;
				Scope::Block { start, body, .. } => Some(start..body),
			}
		});
		// SAFETY: cuts are at code point boundaries; `<` is ASCII (no surrogate merge).
		let bytes = unsafe { self.output.as_mut_vec() };
		let mut holes = 0;
		let mut shrunk = 0;
		let mut cursor = None;
		for cut in cuts.clone() {
			if cut.is_empty() {
				holes += 1;
				continue;
			}
			let write = match cursor {
				Some((write, read)) => {
					bytes.copy_within(read..cut.start, write);
					write + (cut.start - read)
				}
				None => cut.start,
			};
			bytes[write] = b'<';
			shrunk += cut.len() - 1;
			cursor = Some((write + 1, cut.end));
		}
		if let Some((write, read)) = cursor {
			let len = bytes.len();
			bytes.copy_within(read..len, write);
			bytes.truncate(write + (len - read));
		}
		// pass 2, backward: open a `<` at each empty cut
		if holes > 0 {
			let mut end = bytes.len();
			bytes.resize(end + holes, b'<');
			for cut in cuts.rev() {
				if !cut.is_empty() {
					shrunk -= cut.len() - 1;
					continue;
				}
				let at = cut.start - shrunk; // where pass 1 left this cut
				bytes.copy_within(at..end, at + holes);
				holes -= 1;
				bytes[at + holes] = b'<';
				end = at;
			}
		}
		self.scopes.truncate(depth);
	}
}
