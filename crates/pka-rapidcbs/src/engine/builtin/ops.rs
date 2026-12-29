use std::borrow::Cow;

use super::{Args, Eval};
use crate::input::{Context, VarRead};
use crate::jsimpl::{self, JsStr, JsString};

const NULL: u16 = 1 << 8;
const CHAT_VAR: u16 = 1 << 0;
const GLOBAL_VAR: u16 = 1 << 1;
const OPERATORS: [(u16, &str, &str); 6] = [
	(1 << 2, "&&", "&"),
	(1 << 3, "||", "|"),
	(1 << 4, "<=", "≤"),
	(1 << 5, ">=", "≥"),
	(1 << 6, "==", "="),
	(1 << 7, "!=", "≠"),
];

type Ops = Stack<u16, 8>;
type Values = Stack<Option<f64>, 10>;
type Groups = Stack<u32, 5>;

struct Stack<T, const N: usize> {
	len: usize,
	spill: Vec<T>,
	inline: [T; N],
}

impl<T: Copy, const N: usize> Stack<T, N> {
	fn new(fill: T) -> Self {
		Self { len: 0, spill: Vec::new(), inline: [fill; N] }
	}

	fn last(&self) -> Option<T> {
		let top = self.len.checked_sub(1)?;
		self.inline.get(top).copied().or_else(|| self.spill.last().copied())
	}

	fn pop(&mut self) -> Option<T> {
		self.len = self.len.checked_sub(1)?;
		match self.inline.get(self.len) {
			Some(&x) => Some(x),
			None => self.spill.pop(),
		}
	}

	fn push(&mut self, x: T) {
		match self.inline.get_mut(self.len) {
			Some(slot) => *slot = x,
			None => self.spill.push(x),
		}
		self.len += 1;
	}

	fn truncate(&mut self, len: usize) {
		if len < self.len {
			self.len = len;
			self.spill.truncate(len.saturating_sub(N));
		}
	}
}

pub(super) fn calc(
	ctx: &mut dyn Context,
	expr: Option<&JsStr>,
) -> Option<Eval<'static>> {
	Some(Eval::num(eval_expr(ctx, expr?)?))
}

pub(super) fn floor(mut args: Args) -> Option<Eval<'static>> {
	Some(Eval::num(args.next_num().floor()))
}

pub(super) fn round(mut args: Args) -> Option<Eval<'static>> {
	Some(Eval::num(jsimpl::math_round(args.next_num())))
}

pub(super) fn ceil(mut args: Args) -> Option<Eval<'static>> {
	Some(Eval::num(args.next_num().ceil()))
}

pub(super) fn abs(mut args: Args) -> Option<Eval<'static>> {
	Some(Eval::num(args.next_num().abs()))
}

pub(super) fn remaind(mut args: Args) -> Option<Eval<'static>> {
	let x = args.next_num();
	Some(Eval::num(jsimpl::math_rem(x, args.next_num())))
}

pub(super) fn pow(mut args: Args) -> Option<Eval<'static>> {
	let x = args.next_num();
	Some(Eval::num(jsimpl::math_pow(x, args.next_num())))
}

pub(super) fn fixnum(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	let x = args.next_num();
	jsimpl::push_fixed(out, x, args.next_num())?;
	Some(Eval::Scratch)
}

pub(super) fn tonumber(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	// `[...undefined]` throws
	let text = args.next()?;
	let bytes = text.as_bytes();
	out.reserve(bytes.len());
	if bytes.is_ascii() {
		let keep =
			|b: u8| b.is_ascii_digit() || b == b'.' || jsimpl::is_ascii_whitespace(b);
		// SAFETY: only ASCII bytes are pushed.
		unsafe { out.as_mut_vec() }.extend(bytes.iter().copied().filter(|&b| keep(b)));
		return Some(Eval::Scratch);
	}
	let keep =
		|unit: u16| matches!(unit, 0x30..=0x39 | 0x2E) || jsimpl::is_whitespace(unit);
	// surrogates dropped, so units == chars
	text.code_units().filter(|&u| keep(u)).for_each(|u| out.push_code_unit(u));
	Some(Eval::Scratch)
}

pub(super) fn fromhex(mut args: Args) -> Option<Eval<'static>> {
	Some(Eval::num(jsimpl::parse_int(args.next_str(), true)))
}

pub(super) fn tohex(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	let x = jsimpl::parse_int(args.next_str(), false);
	jsimpl::push_hex(out, x);
	Some(Eval::Scratch)
}

pub(super) fn equal(mut args: Args) -> Option<Eval<'static>> {
	Some(Eval::bool(args.next() == args.next()))
}

pub(super) fn notequal(mut args: Args) -> Option<Eval<'static>> {
	Some(Eval::bool(args.next() != args.next()))
}

pub(super) fn greater(mut args: Args) -> Option<Eval<'static>> {
	Some(Eval::bool(args.next_num() > args.next_num()))
}

pub(super) fn less(mut args: Args) -> Option<Eval<'static>> {
	Some(Eval::bool(args.next_num() < args.next_num()))
}

pub(super) fn greaterequal(mut args: Args) -> Option<Eval<'static>> {
	Some(Eval::bool(args.next_num() >= args.next_num()))
}

pub(super) fn lessequal(mut args: Args) -> Option<Eval<'static>> {
	Some(Eval::bool(args.next_num() <= args.next_num()))
}

pub(super) fn and(mut args: Args) -> Option<Eval<'static>> {
	let one = Some(JsStr::from_str("1"));
	Some(Eval::bool(args.next() == one && args.next() == one))
}

pub(super) fn or(mut args: Args) -> Option<Eval<'static>> {
	let one = Some(JsStr::from_str("1"));
	Some(Eval::bool(args.next() == one || args.next() == one))
}

pub(super) fn not(mut args: Args) -> Option<Eval<'static>> {
	Some(Eval::bool(args.next() != Some(JsStr::from_str("1"))))
}

struct Calc {
	values: Values,
	bases: Groups,
	base: u32,
}

impl Calc {
	fn new() -> Self {
		Self { values: Stack::new(None), bases: Stack::new(0), base: 0 }
	}

	fn finish(&mut self) -> Option<f64> {
		match self.values.pop() {
			None => Some(0.0),
			Some(x) => x,
		}
	}

	fn num(&mut self, x: f64) {
		self.values.push(Some(x));
	}

	fn op(&mut self, op: u16) {
		let truthy = |x: Option<f64>| x.is_some_and(jsimpl::to_boolean);
		let pick = |cond, t, f| if cond { t } else { f };
		let flag = |b| Some(f64::from(u8::from(b)));
		let (values, base) = (&mut self.values, self.base as usize);
		let mut pop = || (values.len > base).then(|| values.pop().flatten()).flatten();
		let (b, a) = (pop(), pop());
		let (x, y) = (a.unwrap_or(f64::NAN), b.unwrap_or(f64::NAN));
		values.push(match op {
			0x7C => pick(truthy(a), a, b),        // |
			0x26 => pick(truthy(a), b, a),        // &
			0x21 => flag(!truthy(b)),             // !
			0x3D => flag(a == b),                 // =
			0x2260 => flag(a != b),               // ≠
			0x3C => flag(x < y),                  // <
			0x3E => flag(x > y),                  // >
			0x2264 => flag(x <= y),               // ≤
			0x2265 => flag(x >= y),               // ≥
			0x2B => Some(x + y),                  // +
			0x2D => Some(x - y),                  // -
			0x2A => Some(x * y),                  // *
			0x2F => Some(x / y),                  // /
			0x5E => Some(jsimpl::math_pow(x, y)), // ^
			0x25 => Some(jsimpl::math_rem(x, y)), // %
			_ => unreachable!("an operator"),
		});
	}

	fn open(&mut self) {
		self.bases.push(self.base);
		// len <= expr bytes < 4 GiB
		self.base = self.values.len as u32;
	}

	fn close(&mut self) -> Option<()> {
		let base = self.base as usize;
		let res = if self.values.len > base {
			let top = self.values.pop().flatten();
			self.values.truncate(base);
			top
		} else {
			Some(0.0)
		};
		self.base = self.bases.pop().expect("open before close");
		// `None`/`NaN` push nothing; `String(-0)` is `"0"`
		if let Some(x) = res
			&& !x.is_nan()
		{
			if !jsimpl::is_plain_num(x) {
				return None;
			}
			self.values.push(Some(if x == 0.0 { 0.0 } else { x }));
		}
		Some(())
	}
}

fn feed(ctx: &mut dyn Context, bytes: &[u8], m: &mut Calc) -> Option<()> {
	let mut ops = Stack::new(0);
	// saved `op_base` for each open `(`
	let mut groups = Groups::new(0);
	let mut op_base = 0usize;
	// value read, maybe not pushed
	let mut has_val = false;
	let mut prev_is_op = true;
	let mut i = 0;
	while i < bytes.len() {
		let b = bytes[i];
		if b >= 0x80 {
			return None;
		}
		if jsimpl::is_ascii_whitespace(b) {
			i += 1;
			continue;
		}
		match b {
			b'(' => {
				if has_val {
					return None;
				}
				groups.push(op_base as u32);
				op_base = ops.len;
				m.open();
				prev_is_op = true;
				i += 1;
			}
			b')' => {
				let outer = groups.pop()? as usize;
				if !has_val {
					// `push_val("")` reads `"0"`
					m.num(0.0);
				}
				while ops.len > op_base {
					m.op(ops.pop().expect("op"));
				}
				op_base = outer;
				m.close()?;
				has_val = true;
				prev_is_op = false;
				i += 1;
			}
			b'$' | b'@' => {
				if has_val {
					return None;
				}
				let start = i + 1;
				let len = bytes[start..]
					.iter()
					.take_while(|c| c.is_ascii_alphanumeric() || **c == b'_')
					.count();
				if len == 0 {
					return None;
				}
				// SAFETY: ASCII letters, digits, `_` (valid BMP UTF-8)
				let key =
					unsafe { std::str::from_utf8_unchecked(&bytes[start..start + len]) };
				let key: &JsStr = key.as_ref();
				let raw = match b {
					b'$' => ctx.read_chat_var(key, VarRead::Text).text(),
					_ => ctx.get_global_var(key).unwrap_or(JsStr::from_str("null")),
				};
				let x = jsimpl::parse_float(raw);
				// `replace_vars` turns `NaN` into `0`; `String(-0)` is `"0"`
				let x = if x.is_nan() || x == 0.0 { 0.0 } else { x };
				if !jsimpl::is_plain_num(x) {
					return None;
				}
				m.num(x);
				has_val = true;
				prev_is_op = false;
				i = start + len;
			}
			// unary `-` after start, `(`, or op
			b'-' if prev_is_op => {
				if has_val {
					return None;
				}
				i = scan_num(bytes, i, op_base, &mut ops, m)?;
				has_val = true;
				prev_is_op = false;
			}
			b'+' | b'-' | b'*' | b'/' | b'%' | b'^' | b'!' | b'<' | b'>' | b'=' | b'&'
			| b'|' => {
				let next = bytes.get(i + 1).copied();
				let (op, prec, step) = match (b, next) {
					(b'&', Some(b'&')) => (0x26, 1, 2),
					(b'|', Some(b'|')) => (0x7C, 1, 2),
					(b'<', Some(b'=')) => (0x2264, 1, 2),
					(b'>', Some(b'=')) => (0x2265, 1, 2),
					(b'=', Some(b'=')) => (0x3D, 1, 2),
					(b'!', Some(b'=')) => {
						// `==` runs before `!=`, so `!=` and `!==` both become `≠`
						let eqs = bytes[i + 1..].iter().take_while(|&&c| c == b'=').count();
						if eqs > 2 {
							return None;
						}
						(0x2260, 1, 1 + eqs)
					}
					_ => (u16::from(b), precedence(u16::from(b)).expect("op"), 1),
				};
				if has_val {
					has_val = false;
				} else {
					// `push_val("")` reads `"0"`
					m.num(0.0);
				}
				push_op(op, prec, op_base, &mut ops, m);
				prev_is_op = true;
				i += step;
			}
			_ => {
				if has_val {
					return None;
				}
				i = scan_num(bytes, i, op_base, &mut ops, m)?;
				has_val = true;
				prev_is_op = false;
			}
		}
	}
	// unclosed `(` -> slow path
	if groups.len != 0 {
		return None;
	}
	if !has_val {
		// `push_val("")` reads `"0"`
		m.num(0.0);
	}
	while let Some(op) = ops.pop() {
		m.op(op);
	}
	Some(())
}

fn scan_num(
	bytes: &[u8],
	start: usize,
	op_base: usize,
	ops: &mut Ops,
	m: &mut Calc,
) -> Option<usize> {
	// ASCII token byte (not space, op, `(`, `)`, `$`, `@`)
	let is_body = |b: u8| {
		(b' ' + 1..0x80).contains(&b)
			&& precedence(b.into()).is_none()
			&& !matches!(b, b'(' | b')' | b'$' | b'@')
	};
	let mut at = start;
	while bytes.get(at) == Some(&b'-') {
		at += 1;
	}
	let signs = at - start;
	let mut acc: u64 = 0;
	while let Some(&b @ b'0'..=b'9') = bytes.get(at) {
		acc = acc.wrapping_mul(10).wrapping_add(u64::from(b - b'0'));
		at += 1;
	}
	let digits = at - start - signs;
	let int_end = at;
	while bytes.get(at).is_some_and(|&b| is_body(b)) {
		at += 1;
	}
	if at == start + signs {
		// only `-`: `-(1)`, `-$a`, `- 5` need slow path
		match bytes.get(at) {
			None | Some(b')') => {}
			Some(&b) if b < 0x80 && precedence(b.into()).is_some() => {}
			_ => return None,
		}
	}
	if at == int_end && signs <= 1 && (1..=15).contains(&digits) {
		// JS `if (x || token === '0')`: `00` and `-0` push nothing
		if acc != 0 {
			let x = acc as f64;
			m.num(if signs == 1 { -x } else { x });
		} else if digits == 1 && signs == 0 {
			m.num(0.0);
		}
		return Some(at);
	}
	let slice = &bytes[start..at];
	if slice.len() >= 4 && slice.iter().any(|&b| b | 0x20 == b'n') {
		if slice.eq_ignore_ascii_case(b"null") {
			m.num(0.0);
			return Some(at);
		}
		if slice.windows(4).any(|w| w.eq_ignore_ascii_case(b"null")) {
			return None;
		}
	}
	// SAFETY: `is_body` and `-` accept ASCII only (valid BMP UTF-8).
	let s: &JsStr = unsafe { std::str::from_utf8_unchecked(slice) }.as_ref();
	push_val(s, op_base, ops, m);
	Some(at)
}

fn push_val(token: &JsStr, op_base: usize, ops: &mut Ops, m: &mut Calc) {
	let token = if token.is_empty() { JsStr::from_str("0") } else { token };
	let x = jsimpl::parse_float(token);
	// JS `if (x || token === '0')`
	if jsimpl::to_boolean(x) || *token == *"0" {
		return m.num(x);
	}
	// lone `-` (e.g. `--1`) is op
	if *token == *"-" {
		push_op(0x2D, 2, op_base, ops, m);
	}
}

fn push_op(op: u16, prec: u8, op_base: usize, ops: &mut Ops, m: &mut Calc) {
	while ops.len > op_base {
		let top = ops.last().expect("ops.len > op_base");
		let top_prec = precedence(top).expect("an operator");
		// `!` is right-associative
		let pops = if op == 0x21 { prec < top_prec } else { prec <= top_prec };
		if !pops {
			break;
		}
		ops.pop();
		m.op(top);
	}
	ops.push(op);
}

fn eval_expr(ctx: &mut dyn Context, text: &JsStr) -> Option<f64> {
	let mut c = Calc::new();
	if feed(ctx, text.as_bytes(), &mut c).is_some() {
		return c.finish();
	}
	// slow path
	let Some(first) = text.find("(") else {
		return eval_flat(ctx, text);
	};
	let mut out = JsString::with_capacity(text.len());
	out.push_str(&text[..first + 1]);
	// offsets after each `(` in `out`
	let mut groups = Stack::<usize, 8>::new(0);
	groups.push(out.len());
	let mut from = first + 1;
	for off in memchr::memchr2_iter(b'(', b')', &text.as_bytes()[first + 1..]) {
		let at = first + 1 + off;
		if text.as_bytes()[at] == b'(' {
			out.push_str(&text[from..at + 1]);
			groups.push(out.len());
		} else {
			// unmatched `)` stays as text
			let Some(start) = groups.pop() else { continue };
			out.push_str(&text[from..at]);
			let result = eval_flat(ctx, &out[start..]);
			out.truncate(start - 1);
			match result {
				Some(x) => jsimpl::push_number(&mut out, x),
				None => out.push_str("undefined"),
			}
		}
		from = at + 1;
	}
	out.push_str(&text[from..]);
	while let Some(start) = groups.pop() {
		debug_assert_eq!(out.as_bytes()[start - 1], b'(');
		out.replace_range(start - 1..start, "");
	}
	eval_flat(ctx, &out)
}

fn eval_flat(ctx: &mut dyn Context, text: &JsStr) -> Option<f64> {
	let bytes = text.as_bytes();
	let mut passes = 0;
	let mut has_ws = false;
	for (i, &b) in bytes.iter().enumerate() {
		has_ws |= b >= 0x80 || jsimpl::is_ascii_whitespace(b);
		passes |= match bytes[i..] {
			[b'$', ..] => CHAT_VAR,
			[b'@', ..] => GLOBAL_VAR,
			[b'&', b'&', ..] => OPERATORS[0].0,
			[b'|', b'|', ..] => OPERATORS[1].0,
			[b'<', b'=', ..] => OPERATORS[2].0,
			[b'>', b'=', ..] => OPERATORS[3].0,
			[b'=', b'=', ..] => OPERATORS[4].0,
			[b'!', b'=', ..] => OPERATORS[5].0,
			[b'n' | b'N', b'u' | b'U', b'l' | b'L', b'l' | b'L', ..] => NULL,
			_ => 0,
		};
	}
	let mut text = Cow::Borrowed(text);
	if passes != 0 {
		if passes & CHAT_VAR != 0 {
			text = Cow::Owned(replace_vars(&text, b'$', |k| {
				jsimpl::parse_float(ctx.read_chat_var(k, VarRead::Text).text())
			}));
		}
		if passes & GLOBAL_VAR != 0 {
			text = Cow::Owned(replace_vars(&text, b'@', |k| {
				jsimpl::parse_float(
					ctx.get_global_var(k).unwrap_or(JsStr::from_str("null")),
				)
			}));
		}
		for (pass, from, to) in OPERATORS {
			if passes & pass != 0 {
				text = Cow::Owned(text.replace_all(from, to));
			}
		}
		if passes & NULL != 0 {
			text = Cow::Owned(replace_null(&text));
		}
	}
	if has_ws {
		let mut stripped = JsString::with_capacity(text.len());
		for unit in text.code_units() {
			if !jsimpl::is_whitespace(unit) {
				stripped.push_code_unit(unit);
			}
		}
		text = Cow::Owned(stripped);
	}
	let bytes = text.as_bytes();
	let mut ops = Stack::new(0);
	let mut c = Calc::new();
	let (mut start, mut at, mut allow_unary) = (0, 0, true);
	while at < bytes.len() {
		let (len, unit) = match bytes[at..] {
			[b @ ..0x80, ..] => (1, u16::from(b)),
			[0xE2, 0x89, 0xA0, ..] => (3, 0x2260), // ≠
			[0xE2, 0x89, 0xA4, ..] => (3, 0x2264), // ≤
			[0xE2, 0x89, 0xA5, ..] => (3, 0x2265), // ≥
			[0x80..0xE0, ..] => (2, 0),
			[0xE0..0xF0, ..] => (3, 0),
			_ => (4, 0),
		};
		let prec = precedence(unit);
		// unary `-` at start, or after op / `(`
		if let Some(prec) = prec
			&& !(unit == 0x2D && allow_unary)
		{
			push_val(&text[start..at], 0, &mut ops, &mut c);
			push_op(unit, prec, 0, &mut ops, &mut c);
			start = at + len;
		}
		allow_unary = prec.is_some() || unit == 0x28;
		at += len;
	}
	push_val(&text[start..], 0, &mut ops, &mut c);
	while let Some(op) = ops.pop() {
		c.op(op);
	}
	c.finish()
}

fn replace_vars(
	text: &JsStr,
	sigil: u8,
	mut var: impl FnMut(&JsStr) -> f64,
) -> JsString {
	let bytes = text.as_bytes();
	let mut out = JsString::with_capacity(text.len());
	let mut from = 0;
	let mut at = 0;
	while let Some(found) = memchr::memchr(sigil, &bytes[at..]) {
		let start = at + found;
		let len = bytes[start + 1..]
			.iter()
			.take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
			.count();
		at = start + 1 + len;
		if len == 0 {
			continue;
		}
		out.push_str(&text[from..start]);
		let x = var(&text[start + 1..at]);
		jsimpl::push_number(&mut out, if x.is_nan() { 0.0 } else { x });
		from = at;
	}
	out.push_str(&text[from..]);
	out
}

fn replace_null(text: &JsStr) -> JsString {
	let bytes = text.as_bytes();
	let mut out = JsString::with_capacity(text.len());
	let mut from = 0;
	let mut at = 0;
	while at + 4 <= bytes.len() {
		if bytes[at..at + 4].eq_ignore_ascii_case(b"null") {
			out.push_str(&text[from..at]);
			out.push_str("0");
			at += 4;
			from = at;
		} else {
			at += 1;
		}
	}
	out.push_str(&text[from..]);
	out
}

fn precedence(unit: u16) -> Option<u8> {
	Some(match unit {
		0x2B | 0x2D => 2,        // + -
		0x2A | 0x2F | 0x25 => 3, // * / %
		0x5E => 4,               // ^
		0x21 => 5,               // !
		// <      >      |      &      =        ≠        ≤        ≥
		0x3C | 0x3E | 0x7C | 0x26 | 0x3D | 0x2260 | 0x2264 | 0x2265 => 1,
		_ => return None,
	})
}
