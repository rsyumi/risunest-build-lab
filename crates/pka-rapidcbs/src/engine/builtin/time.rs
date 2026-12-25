use std::mem;

use super::{Args, Eval};
use crate::input::{Context, ListContext, Options};
use crate::jsimpl::{self, JsStr, JsString};

const DAY: f64 = 86_400_000.0;
const MAX_TIME: f64 = 8.64e15;
const MONTHS: [&str; 12] = [
	"January",
	"February",
	"March",
	"April",
	"May",
	"June",
	"July",
	"August",
	"September",
	"October",
	"November",
	"December",
];
const ZERO_TIME: &str = "00:00:00";
const WEEKDAYS: [&str; 7] =
	["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const OLD_MSG: &str = "[Cannot get time, message was sent in older version]";
const OLD_PREV_MSG: &str =
	"[Cannot get time, previous message was sent in older version]";

pub(super) fn unixtime(
	ctx: &mut dyn Context,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	jsimpl::push_fixed(out, time_clip(ctx.now()) / 1000.0, 0.0)?;
	Some(Eval::Scratch)
}

pub(super) fn time(
	opt: &Options,
	ctx: &mut dyn Context,
	args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	if args.clone().next().is_some() {
		return format(opt, ctx, args, out);
	}
	let now = ctx.now();
	Clock::local(ctx, now).push_time(out);
	Some(Eval::Scratch)
}

pub(super) fn date(
	opt: &Options,
	ctx: &mut dyn Context,
	args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	if args.clone().next().is_some() {
		return format(opt, ctx, args, out);
	}
	let now = ctx.now();
	Clock::local(ctx, now).push_date(out);
	Some(Eval::Scratch)
}

pub(super) fn isotime(
	ctx: &mut dyn Context,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	Clock::new(ctx.now(), 0.0).push_time(out);
	Some(Eval::Scratch)
}

pub(super) fn isodate(
	ctx: &mut dyn Context,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	Clock::new(ctx.now(), 0.0).push_date(out);
	Some(Eval::Scratch)
}

pub(super) fn idleduration(
	opt: &Options,
	ctx: &mut dyn Context,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	if opt.deterministic {
		return Some(Eval::borrowed(JsStr::from_str(ZERO_TIME)));
	}
	// no chat: Risu throws
	let len = ctx.get_list_len(ListContext::MessageTexts)?;
	let Some(last) = len.checked_sub(1) else {
		return Some(Eval::borrowed(JsStr::from_str(ZERO_TIME)));
	};
	let Some(time) = sent_at(ctx.get_msg_time(last)?) else {
		return Some(Eval::borrowed(JsStr::from_str(OLD_MSG)));
	};
	push_duration(out, time_clip(ctx.now()) - time);
	Some(Eval::Scratch)
}

pub(super) fn messagetime<'a>(
	opt: &Options,
	ctx: &'a mut dyn Context,
) -> Option<Eval<'a>> {
	if opt.deterministic {
		return Some(Eval::borrowed(JsStr::from_str(ZERO_TIME)));
	}
	Some(Eval::borrowed(match sent_time(ctx)? {
		Ok(time) => ctx.to_locale_time(time),
		Err(text) => JsStr::from_str(text),
	}))
}

pub(super) fn messagedate<'a>(
	opt: &Options,
	ctx: &'a mut dyn Context,
) -> Option<Eval<'a>> {
	if opt.deterministic {
		return Some(Eval::borrowed(JsStr::from_str(ZERO_TIME)));
	}
	Some(Eval::borrowed(match sent_time(ctx)? {
		Ok(time) => ctx.to_locale_date(time),
		Err(text) => JsStr::from_str(text),
	}))
}

pub(super) fn messageidleduration(
	opt: &Options,
	ctx: &mut dyn Context,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	if opt.deterministic {
		return Some(Eval::borrowed(JsStr::from_str(ZERO_TIME)));
	}
	let text = |s: &'static str| Some(Eval::borrowed(JsStr::from_str(s)));
	if ctx.get_curr_index().is_none() {
		return text("[Cannot get time]");
	}
	let end = ctx.get_history_index().map_or(0, |at| at + 1);
	// bad index: Risu throws
	if end > ctx.get_list_len(ListContext::MessageTexts)? {
		return None;
	}
	let user = JsStr::from_str("user");
	let Some(msg) = ctx.get_last_msg(user, end) else {
		return text("[No user message found]");
	};
	let Some(prev) = ctx.get_last_msg(user, msg) else {
		return text("[No previous user message found]");
	};
	let Some(time) = sent_at(ctx.get_msg_time(msg)?) else {
		return text(OLD_MSG);
	};
	let Some(prev_time) = sent_at(ctx.get_msg_time(prev)?) else {
		return text(OLD_PREV_MSG);
	};
	push_duration(out, time - prev_time);
	Some(Eval::Scratch)
}

fn format(
	opt: &Options,
	ctx: &mut dyn Context,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let main = args.next()?;
	// Risu bug: timestamp is divided by 1000
	let unit = if opt.compat.div_timestamp { 1000.0 } else { 1.0 };
	let time = match args.next() {
		Some(arg) if !arg.is_empty() => jsimpl::to_number(arg) / unit,
		_ => 0.0,
	};
	let time = if time == 0.0 || time.is_nan() { ctx.now() } else { time };
	let main = main.strip_prefix(":").unwrap_or(main);
	if main.is_empty() || main.len_code_units() > 300 {
		return Some(Eval::borrowed(JsStr::from_str("")));
	}
	let clock = Clock::local(ctx, time);
	// invalid date: `Intl` format throws
	if clock.time.is_nan() {
		return None;
	}
	let month = MONTHS[clock.month as usize - 1];
	let weekday = WEEKDAYS[clock.weekday as usize];
	let half = jsimpl::math_rem(clock.hours, 12.0);
	let (mut text, mut next, mut to) =
		(main.to_owned(), JsString::new(), JsString::new());
	let mut pass = |from: &str, fill: &mut dyn FnMut(&mut JsString)| {
		if !text.contains(from) {
			return;
		}
		to.clear();
		fill(&mut to);
		next.clear();
		text.push_replace_all(&mut next, from, &to);
		mem::swap(&mut text, &mut next);
	};
	pass("YYYY", &mut |to| jsimpl::push_number(to, clock.year));
	pass("YY", &mut |to| {
		let mut year = JsString::new();
		jsimpl::push_number(&mut year, clock.year);
		to.push_str(year.get(2..year.len()).unwrap_or(JsStr::from_str("")));
	});
	pass("MMMM", &mut |to| to.push_str(month));
	pass("MMM", &mut |to| to.push_str(&month[..3]));
	pass("MM", &mut |to| push_pad2(to, clock.month));
	pass("DDDD", &mut |to| jsimpl::push_number(to, clock.day_of_year(ctx)));
	pass("DD", &mut |to| push_pad2(to, clock.day));
	pass("dddd", &mut |to| to.push_str(weekday));
	pass("ddd", &mut |to| to.push_str(&weekday[..3]));
	pass("HH", &mut |to| push_pad2(to, clock.hours));
	pass("hh", &mut |to| push_pad2(to, if half == 0.0 { 12.0 } else { half }));
	pass("mm", &mut |to| push_pad2(to, clock.minutes));
	pass("ss", &mut |to| push_pad2(to, clock.seconds));
	pass("X", &mut |to| jsimpl::push_number(to, (clock.time / 1000.0).floor()));
	pass("x", &mut |to| jsimpl::push_number(to, clock.time));
	pass("A", &mut |to| to.push_str(if clock.hours >= 12.0 { "PM" } else { "AM" }));
	out.push_str(&text);
	Some(Eval::Scratch)
}

struct Clock {
	time: f64,
	year: f64,
	month: f64, // 1..=12
	day: f64,
	hours: f64,
	minutes: f64,
	seconds: f64,
	weekday: f64, // 0 = Sunday
}

impl Clock {
	fn local(ctx: &mut dyn Context, time: f64) -> Self {
		let time = time_clip(time);
		// invalid date: no offset to ask for
		let offset = if time.is_nan() { 0.0 } else { ctx.utc_offset(time) };
		Self::new(time, offset)
	}

	// `offset`: local - UTC in ms
	fn new(time: f64, offset: f64) -> Self {
		let time = time_clip(time);
		if time.is_nan() {
			let nan = f64::NAN;
			return Self {
				time,
				year: nan,
				month: nan,
				day: nan,
				hours: nan,
				minutes: nan,
				seconds: nan,
				weekday: nan,
			};
		}
		let local = time + offset;
		let days = (local / DAY).floor();
		let ms = local - days * DAY;
		let (year, month, day) = civil_from_days(days as i64);
		Self {
			time,
			year: year as f64,
			month: month as f64,
			day: day as f64,
			hours: (ms / 3_600_000.0).floor(),
			minutes: (ms / 60_000.0).floor() % 60.0,
			seconds: (ms / 1000.0).floor() % 60.0,
			weekday: (days as i64 + 4).rem_euclid(7) as f64,
		}
	}

	fn day_of_year(&self, ctx: &mut dyn Context) -> f64 {
		let year = self.year as i64;
		// JS: years 0..=99 mean 1900 + year
		let year = if (0..=99).contains(&year) { 1900 + year } else { year };
		let base = time_clip(year_eve(ctx, year));
		((self.time - base) / DAY).floor()
	}

	fn push_time(&self, out: &mut JsString) {
		jsimpl::push_number(out, self.hours);
		out.push_str(":");
		jsimpl::push_number(out, self.minutes);
		out.push_str(":");
		jsimpl::push_number(out, self.seconds);
	}

	fn push_date(&self, out: &mut JsString) {
		jsimpl::push_number(out, self.year);
		out.push_str("-");
		jsimpl::push_number(out, self.month);
		out.push_str("-");
		jsimpl::push_number(out, self.day);
	}
}

// UTC ms of `new Date(year, 0, 0)`
fn year_eve(ctx: &mut dyn Context, year: i64) -> f64 {
	let local = days_from_civil(year - 1, 12, 31) as f64 * DAY;
	if local.abs() > MAX_TIME {
		return f64::NAN;
	}
	// offset of the day before: right unless it changed since
	let before = ctx.utc_offset(local - DAY);
	let time = local - before;
	if ctx.utc_offset(time) == before {
		return time;
	}
	let after = ctx.utc_offset(local + DAY);
	// neither fits (gap): JS keeps the earlier offset
	if ctx.utc_offset(local - after) == after { local - after } else { time }
}

fn time_clip(time: f64) -> f64 {
	if time.abs() <= MAX_TIME { time.trunc() + 0.0 } else { f64::NAN }
}

// `Err`: text shown instead of the time
fn sent_time(ctx: &mut dyn Context) -> Option<Result<f64, &'static str>> {
	if ctx.get_curr_index().is_none() {
		return Some(Err("[Cannot get time]"));
	}
	// bad index: Risu throws
	let at = ctx.get_history_index()?;
	Some(sent_at(ctx.get_msg_time(at)?).ok_or(OLD_MSG))
}

fn sent_at(time: Option<f64>) -> Option<f64> {
	time.filter(|time| *time != 0.0 && !time.is_nan())
}

fn push_duration(out: &mut JsString, duration: f64) {
	let seconds = (duration / 1000.0).floor();
	let minutes = (seconds / 60.0).floor();
	let hours = (minutes / 60.0).floor();
	jsimpl::push_number(out, hours);
	out.push_str(":");
	push_pad2(out, jsimpl::math_rem(minutes, 60.0));
	out.push_str(":");
	push_pad2(out, jsimpl::math_rem(seconds, 60.0));
}

fn push_pad2(out: &mut JsString, x: f64) {
	if (0.0..10.0).contains(&x) {
		out.push_str("0");
	}
	jsimpl::push_number(out, x);
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
	let z = days + 719_468;
	let era = z.div_euclid(146_097);
	let doe = z.rem_euclid(146_097);
	let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
	let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
	let mp = (5 * doy + 2) / 153;
	let day = doy - (153 * mp + 2) / 5 + 1;
	let month = if mp < 10 { mp + 3 } else { mp - 9 };
	(yoe + era * 400 + i64::from(month <= 2), month, day)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
	let year = year - i64::from(month <= 2);
	let era = year.div_euclid(400);
	let yoe = year - era * 400;
	let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
	era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}
