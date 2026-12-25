use std::borrow::Cow;
use std::iter;

use rustc_hash::FxHashSet;

use super::{Args, Eval};
use crate::input::Options;
use crate::jsimpl::json::{self, Item, ItemsWriter, List, Prop};
use crate::jsimpl::{self, JsStr, JsString};

pub(super) fn all(args: Args) -> Option<Eval<'static>> {
	check_bools(args, true)
}

pub(super) fn any(args: Args) -> Option<Eval<'static>> {
	check_bools(args, false)
}

pub(super) fn min(args: Args) -> Option<Eval<'static>> {
	Some(Eval::num(fold_numbers(args, f64::INFINITY, f64::min)?))
}

pub(super) fn max(args: Args) -> Option<Eval<'static>> {
	Some(Eval::num(fold_numbers(args, f64::NEG_INFINITY, f64::max)?))
}

pub(super) fn sum(args: Args) -> Option<Eval<'static>> {
	Some(Eval::num(fold_numbers(args, 0.0, |a, b| a + b)?))
}

pub(super) fn average(args: Args) -> Option<Eval<'static>> {
	let (sum, len) = fold_numbers(args, (0.0, 0usize), |(s, n), x| (s + x, n + 1))?;
	Some(Eval::num(sum / len as f64))
}

pub(super) fn arraylength(mut args: Args) -> Option<Eval<'static>> {
	let s = args.next()?;
	let len = json::count_array(s).unwrap_or_else(|| s.split("§").count());
	Some(Eval::num(len as f64))
}

pub(super) fn arrayelement(
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let mut items = List::parse(args.next()?);
	let item = jsimpl::rel_index(args.next_num(), items.len()).and_then(|i| items.nth(i));
	Some(match item {
		// `?? 'null'`
		None | Some(Item::Null) => Eval::borrowed(JsStr::from_str("null")),
		Some(Item::Bool(b)) => {
			Eval::borrowed(JsStr::from_str(if b { "true" } else { "false" }))
		}
		Some(Item::Num(x)) => Eval::num(x),
		Some(Item::Str(s)) => {
			out.push_str(&s);
			Eval::Scratch
		}
		Some(item @ (Item::Array(_) | Item::Object(_))) => {
			fit(item.push_json(out, limit))
		}
	})
}

pub(super) fn range(
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let s = args.next()?;
	// only `start`, `end`, `step` convert; `Number(item)` throws: tag kept
	let arr: Vec<f64> =
		List::parse(s).take(3).map(|item| item.to_number()).collect::<Option<_>>()?;
	let (start, end, step) = match arr[..] {
		[] => (0.0, f64::NAN, 1.0),
		[end] => (0.0, end, 1.0),
		[start, end] => (start, end, 1.0),
		[start, end, step, ..] => (start, end, step),
	};
	// `"0",` is 4 bytes; a list the limit cannot hold keeps its tag, as one that
	// no JS array holds does
	if start < end && (end - start) / step > (limit / 4) as f64 {
		return None;
	}
	let cap = if step > 0.0 && start < end {
		let est = ((end - start) / step).ceil();
		if est.is_finite() && est > 0.0 {
			(est as usize).saturating_mul(6).saturating_add(2).min(limit).min(65536)
		} else {
			16
		}
	} else {
		2
	};
	out.reserve(cap);
	out.push_str("[");
	let mut i = start;
	while i < end && out.len() <= limit {
		if out.len() > 1 {
			out.push_str(",");
		}
		out.push_str("\"");
		jsimpl::push_number(out, i);
		out.push_str("\"");
		let next = i + step;
		// never reaches `end`
		if next <= i {
			return None;
		}
		i = next;
	}
	out.push_str("]");
	(out.len() <= limit).then_some(Eval::Scratch)
}

pub(super) fn makearray(
	limit: usize,
	args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let cap = args.remaining().saturating_add(16).min(limit);
	out.reserve(cap);
	Some(if json::push_array(out, args, limit).is_some() {
		Eval::Scratch
	} else {
		Eval::Over
	})
}

pub(super) fn makedict(
	limit: usize,
	args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let cap = args.remaining().saturating_add(16).min(limit);
	out.reserve(cap);
	let pairs = args.filter_map(|arg| arg.split_once("="));
	Some(if json::push_object(out, pairs, limit).is_some() {
		Eval::Scratch
	} else {
		Eval::Over
	})
}

pub(super) fn dictelement(
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let dict = parse_dict(args.next_str());
	// `null[key]` throws
	Some(fit(dict.get(args.next_str())?.push_display(out, limit)))
}

pub(super) fn objectassert(
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let dict = parse_dict(args.next_str());
	let key = args.next_str();
	let value = args.next();
	// `null[key]` throws
	if dict.get(key)?.is_truthy() {
		return Some(fit(dict.push_json(out, limit)));
	}
	match dict.push_set(out, key, value, limit)? {
		true => Some(Eval::Scratch),
		// too long a list: tag kept, see `arrayassert`
		false if matches!(dict, Item::Array(_)) => None,
		false => Some(Eval::Over),
	}
}

pub(super) fn element(
	opt: &Options,
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let null = Some(Eval::borrowed(JsStr::from_str("null")));
	// no args: `undefined` -> tag kept
	let mut text = Cow::Borrowed(args.next()?);
	let mut keys = args.peekable();
	while let Some(key) = keys.next() {
		let last = keys.peek().is_none();
		let next = {
			let parsed = Item::parse(&text);
			let Some(base @ (Item::Array(_) | Item::Object(_))) = &parsed else {
				return null;
			};
			let prop = base.get(key).expect("not null");
			if !prop.is_truthy() {
				return null;
			}
			match prop {
				Prop::Value(Item::Str(s)) => s.into_owned(),
				// next step parses `String(array)`
				Prop::Value(array @ Item::Array(_)) if !last => {
					let mut s = JsString::new();
					// `String(array)` throws inside the original's try: `null`
					match array.push_string(&mut s, limit) {
						Some(true) => s,
						Some(false) => return Some(Eval::Over),
						None => return null,
					}
				}
				// `String(value)` parses to no object
				_ if !last => return null,
				// non-string result: original render throws
				// (gap: `{"text", "var"}` swaps tempvars there)
				_ if opt.compat.element_throw => return Some(Eval::Throw),
				prop => return Some(fit(prop.push_display(out, limit))),
			}
		};
		text = Cow::Owned(next);
	}
	out.push_str(&text);
	Some(fit((out.len() <= limit).then_some(())))
}

pub(super) fn split(
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let s = args.next()?;
	let Some(mut writer) = ItemsWriter::new(out, limit) else {
		return Some(Eval::Over);
	};
	let written = match args.next() {
		None => writer.push_str(s),
		Some(sep) => s.split_js_into(sep, |part| writer.push_str(&part)),
	};
	Some(match written.and_then(|()| writer.finish()) {
		Some(()) => Eval::Scratch,
		None => Eval::Over,
	})
}

pub(super) fn filter(
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let s = args.next()?;
	let items = List::parse(s);
	let (nonempty, unique) = match args.next().and_then(JsStr::as_str) {
		Some("nonempty") => (true, false),
		Some("unique") => (false, true),
		_ => (true, true),
	};
	let mut seen = FxHashSet::default();
	let kept = items
		.filter(|item| !(nonempty && matches!(item, Item::Str(s) if s.is_empty())))
		// `indexOf` uses `===`
		.filter(|item| !unique || Key::of(item).is_none_or(|key| seen.insert(key)));
	make_array(limit, kept, out)
}

pub(super) fn arraypush(
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let s = args.next()?;
	let item = args.next().map_or(Item::Null, Item::from);
	make_array(limit, List::parse(s).chain([item]), out)
}

pub(super) fn arraypop(
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let s = args.next()?;
	let items = List::parse(s);
	let kept = items.len().saturating_sub(1);
	make_array(limit, items.take(kept), out)
}

pub(super) fn arrayshift(
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let s = args.next()?;
	make_array(limit, List::parse(s).skip(1), out)
}

pub(super) fn arraysplice(
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let s = args.next()?;
	let items = List::parse(s);
	let start = args.next_num();
	let range = jsimpl::splice_range(start, args.next_num(), items.len());
	// `splice(..., undefined)` inserts `null`
	let item = args.next().map_or(Item::Null, Item::from);
	let tail = items.clone().skip(range.end);
	make_array(limit, items.take(range.start).chain([item]).chain(tail), out)
}

pub(super) fn arrayassert(
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let s = args.next()?;
	let items = List::parse(s);
	let len = items.len() as f64;
	let index = args.next_num();
	// only valid JS array indices extend
	if !(index >= len && jsimpl::is_array_index(index)) {
		return make_array(limit, items, out);
	}
	let holes = (index - len) as usize;
	// `"null,"` is 5 bytes; a list the limit cannot hold keeps its tag, as one
	// that no JS string holds does
	if holes.saturating_mul(5) > limit {
		return None;
	}
	let value = args.next().map_or(Item::Null, Item::from);
	// array holes stringify as `null`
	let tail = iter::repeat_with(|| Item::Null).take(holes).chain([value]);
	match make_array(limit, items.chain(tail), out)? {
		Eval::Over => None,
		list => Some(list),
	}
}

pub(super) fn spread(
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let s = args.next()?;
	join_with(limit, s, JsStr::from_str("::"), out)
}

pub(super) fn join(
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let s = args.next()?;
	// `join(undefined)` uses `,`
	join_with(limit, s, args.next().unwrap_or(JsStr::from_str(",")), out)
}

fn make_array<'a>(
	limit: usize,
	items: impl IntoIterator<Item = Item<'a>>,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let Some(mut writer) = ItemsWriter::new(out, limit) else {
		return Some(Eval::Over);
	};
	for item in items {
		if writer.push_item(&item).is_none() {
			return Some(Eval::Over);
		}
	}
	Some(if writer.finish().is_some() { Eval::Scratch } else { Eval::Over })
}

fn join_with(
	limit: usize,
	s: &JsStr,
	sep: &JsStr,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	out.reserve(s.len().min(limit));
	for (i, item) in List::parse(s).enumerate() {
		if i > 0 {
			out.push_str(sep);
		}
		// `join` prints `null` as `""`
		let fits = match item {
			Item::Null => true,
			// `String(item)` throws: tag kept
			item => item.push_string(out, limit.saturating_sub(out.len()))?,
		};
		if !fits || out.len() > limit {
			return Some(Eval::Over);
		}
	}
	Some(Eval::Scratch)
}

#[derive(PartialEq, Eq, Hash)]
enum Key<'a> {
	Null,
	Bool(bool),
	Str(Cow<'a, JsStr>),
	Num(u64),
}

impl<'a> Key<'a> {
	fn of(item: &Item<'a>) -> Option<Self> {
		Some(match item {
			Item::Null => Self::Null,
			Item::Bool(b) => Self::Bool(*b),
			Item::Str(s) => Self::Str(s.clone()),
			Item::Num(x) if x.is_nan() => return None, // `NaN !== NaN`
			Item::Num(x) => Self::Num((x + 0.0).to_bits()), // `-0 === 0`
			Item::Array(_) | Item::Object(_) => return None, // objects: by reference
		})
	}
}

fn check_bools(mut args: Args, all: bool) -> Option<Eval<'static>> {
	let first = args.next()?;
	let one = JsStr::from_str("1");
	let hit = match args.next() {
		Some(second) => {
			let mut flags = [first, second].into_iter().chain(args).map(|arg| arg == one);
			if all { flags.all(|f| f) } else { flags.any(|f| f) }
		}
		None => {
			let mut flags = List::parse(first)
				.map(|item| matches!(item, Item::Str(s) if *s == *one));
			if all { flags.all(|f| f) } else { flags.any(|f| f) }
		}
	};
	Some(Eval::bool(hit))
}

fn fold_numbers<T>(
	mut args: Args,
	init: T,
	mut f: impl FnMut(T, f64) -> T,
) -> Option<T> {
	let first = args.next()?;
	let num = |x: f64| if x.is_nan() { 0.0 } else { x };
	Some(match args.next() {
		Some(second) => [first, second]
			.into_iter()
			.chain(args)
			.map(|arg| num(jsimpl::to_number(arg)))
			.fold(init, f),
		// `Number(item)` throws: tag kept
		None => List::parse(first)
			.try_fold(init, |acc, item| Some(f(acc, num(item.to_number()?))))?,
	})
}

// `parseDict`: bad JSON -> `{}`
fn parse_dict(s: &JsStr) -> Item<'_> {
	Item::parse(s).unwrap_or(Item::Object(JsStr::from_str("{}")))
}

fn fit(written: Option<()>) -> Eval<'static> {
	if written.is_some() { Eval::Scratch } else { Eval::Over }
}
