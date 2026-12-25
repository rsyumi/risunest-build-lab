use std::borrow::Cow;

use super::{Args, Eval};
use crate::input::{Context, ListContext, Options, TextContext};
use crate::jsimpl::json::{Item, List};
use crate::jsimpl::{self, JsStr, JsString};

pub(super) fn random(
	opt: &Options,
	ctx: &mut dyn Context,
	limit: usize,
	args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	Some(choose(opt, ctx.random(), limit, args, out))
}

pub(super) fn pick(
	opt: &Options,
	ctx: &mut dyn Context,
	limit: usize,
	args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	// no chat: Risu throws
	let len = ctx.get_list_len(ListContext::MessageTexts)?;
	let rand = HashRand::new(ctx)?.nth(len as u64);
	Some(choose(opt, rand, limit, args, out))
}

pub(super) fn roll(
	ctx: &mut dyn Context,
	left: &mut usize,
	mut args: Args,
) -> Option<Eval<'static>> {
	let Some(arg) = args.next() else {
		return Some(Eval::num(1.0));
	};
	let Some((count, sides)) = roll_notation(arg) else {
		return Some(Eval::num(f64::NAN));
	};
	if !charge(left, count) {
		return Some(Eval::Over);
	}
	let mut total = 0.0;
	for _ in 0..count as u64 {
		total += (ctx.random() * sides).floor() + 1.0;
	}
	Some(Eval::num(total))
}

pub(super) fn rollp(
	ctx: &mut dyn Context,
	left: &mut usize,
	mut args: Args,
) -> Option<Eval<'static>> {
	let Some(arg) = args.next() else {
		return Some(Eval::num(1.0));
	};
	let Some((count, sides)) = roll_notation(arg) else {
		return Some(Eval::num(f64::NAN));
	};
	if !charge(left, count) {
		return Some(Eval::Over);
	}
	// no chat: Risu throws
	let len = ctx.get_list_len(ListContext::MessageTexts)? as u64;
	let mut rng = HashRand::new(ctx)?;
	let table: Vec<f64> = (0..1000).map(|_| rng.next()).collect();
	let mut total = 0.0;
	for i in 0..count as u64 {
		let rand = table[((len + i * 15) % 1000) as usize];
		total += (rand * sides).floor() + 1.0;
	}
	Some(Eval::num(total))
}

pub(super) fn randint(ctx: &mut dyn Context, mut args: Args) -> Option<Eval<'static>> {
	let min = args.next_num();
	let max = args.next_num();
	if min.is_nan() || max.is_nan() {
		return Some(Eval::num(f64::NAN));
	}
	Some(Eval::num((ctx.random() * (max - min + 1.0)).floor() + min))
}

pub(super) fn dice(
	ctx: &mut dyn Context,
	left: &mut usize,
	mut args: Args,
) -> Option<Eval<'static>> {
	// no arg: original throws -> tag kept
	let mut notation = args.next()?.split("d");
	let count = notation.next().map_or(f64::NAN, jsimpl::to_number);
	let sides = notation.next().map_or(f64::NAN, jsimpl::to_number);
	if count.is_nan() || sides.is_nan() {
		return Some(Eval::num(f64::NAN));
	}
	let count = count.ceil().max(0.0);
	if !charge(left, count) {
		return Some(Eval::Over);
	}
	let mut total = 0.0;
	for _ in 0..count as u64 {
		total += (ctx.random() * sides).floor() + 1.0;
	}
	Some(Eval::num(total))
}

fn charge(left: &mut usize, rolls: f64) -> bool {
	let ok = rolls <= *left as f64;
	if ok {
		*left -= rolls as usize;
	}
	ok
}

fn choose(
	opt: &Options,
	rand: f64,
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Eval<'static> {
	let count = args.clone().count();
	let index = |len: usize| match opt.deterministic {
		true => 0,
		false => (rand * len as f64).floor() as usize,
	};
	let Some(first) = args.next() else {
		return Eval::num(rand);
	};
	// `§X` -> `,` even in plain text
	let mut push = |text: &JsStr| text.push_replace_all(out, "§X", ",");
	if count > 1 {
		let at = index(count);
		push(if at == 0 { first } else { args.nth(at - 1).expect("at < count") });
	} else if first.starts_with("[") && first.ends_with("]") {
		let mut items = List::parse(first);
		match items.nth(index(items.len())) {
			Some(Item::Str(text)) => push(&text),
			Some(item) => {
				if item.push_json(out, limit).is_none() {
					return Eval::Over;
				}
			}
			None => {} // empty array
		}
	} else {
		let text = match first.contains("\\,") {
			true => Cow::Owned(first.replace_all("\\,", "§X")),
			false => Cow::Borrowed(first),
		};
		let is_sep = |b: &u8| matches!(b, b':' | b',');
		let len = 1 + text.as_bytes().iter().filter(|b| is_sep(b)).count();
		let mut ends = text.as_bytes().iter().enumerate().filter(|(_, b)| is_sep(b));
		let at = index(len);
		let start = if at == 0 { 0 } else { ends.nth(at - 1).expect("at < len").0 + 1 };
		let end = ends.next().map_or(text.len(), |(end, _)| end);
		push(&text[start..end]);
	}
	Eval::Scratch
}

fn roll_notation(arg: &JsStr) -> Option<(f64, f64)> {
	let or = |part: &JsStr, default: f64| match part.is_empty() {
		true => default,
		false => jsimpl::to_number(part),
	};
	let mut notation = arg.split("d");
	let (count, sides) = match (notation.next(), notation.next(), notation.next()) {
		(Some(sides), None, _) => (1.0, jsimpl::to_number(sides)),
		(Some(count), Some(sides), None) => (or(count, 1.0), or(sides, 6.0)),
		_ => (1.0, 6.0),
	};
	let bad = count.is_nan() || sides.is_nan() || count < 1.0 || sides < 1.0;
	(!bad).then_some((count.ceil(), sides))
}

struct HashRand([u32; 4]);

impl HashRand {
	fn new(ctx: &mut dyn Context) -> Option<Self> {
		let mut id = JsString::new();
		// no character: Risu throws
		id.push_str(ctx.get_text(TextContext::CharId)?);
		id.push_str(ctx.get_text(TextContext::ChatId).unwrap_or(JsStr::from_str("")));
		let mut hash = 5515.0;
		let mut seeds = [0; 4];
		for seed in &mut seeds {
			for unit in id.code_units() {
				hash = f64::from(jsimpl::to_int32(hash) << 5) + hash + f64::from(unit);
			}
			*seed = jsimpl::to_int32(hash) as u32;
		}
		Some(Self(seeds))
	}

	fn next(&mut self) -> f64 {
		let [a, b, c, d] = &mut self.0;
		let t = a.wrapping_add(*b).wrapping_add(*d);
		*d = d.wrapping_add(1);
		*a = *b ^ (*b >> 9);
		*b = c.wrapping_add(*c << 3);
		*c = c.rotate_left(21).wrapping_add(t);
		f64::from(t) / 4_294_967_296.0
	}

	fn nth(mut self, cid: u64) -> f64 {
		for _ in 0..cid % 1000 {
			self.next();
		}
		self.next()
	}
}
