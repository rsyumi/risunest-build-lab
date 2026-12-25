use super::{Args, Eval};
use crate::jsimpl::{self, JsStr, JsString, Replacer, b64};

pub(super) fn cbr(
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let dat = args.source();
	let Some(count) = args.next() else {
		return Some(Eval::borrowed(JsStr::from_str("\\n")));
	};
	let count = jsimpl::to_number(count);
	let count = jsimpl::repeat_count(dat, if count < 1.0 { 1.0 } else { count })?;
	let bytes = dat.len() * count;
	if bytes > limit {
		return Some(Eval::Over);
	}
	out.reserve(bytes);
	for _ in 0..count {
		out.push_str(dat);
	}
	Some(Eval::Scratch)
}

pub(super) fn startswith(mut args: Args) -> Option<Eval<'static>> {
	let text = args.next()?;
	Some(Eval::bool(text.starts_with(args.next_str())))
}

pub(super) fn endswith(mut args: Args) -> Option<Eval<'static>> {
	let text = args.next()?;
	Some(Eval::bool(text.ends_with(args.next_str())))
}

pub(super) fn contains(mut args: Args) -> Option<Eval<'static>> {
	let text = args.next()?;
	Some(Eval::bool(text.contains(args.next_str())))
}

pub(super) fn replace(
	limit: usize,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let text = args.next()?;
	let from = args.next_str();
	Some(match Replacer::new(text, from).push_within(out, args.next_str(), limit) {
		Some(()) => Eval::Scratch,
		None => Eval::Over,
	})
}

pub(super) fn trim(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	out.push_str(args.next()?.trim());
	Some(Eval::Scratch)
}

pub(super) fn length(mut args: Args) -> Option<Eval<'static>> {
	Some(Eval::num(args.next()?.len_code_units() as f64))
}

pub(super) fn lower(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	args.next()?.push_lowercase(out);
	Some(Eval::Scratch)
}

pub(super) fn upper(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	args.next()?.push_uppercase(out);
	Some(Eval::Scratch)
}

pub(super) fn capitalize(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	let text = args.next()?;
	let Some(first) = text.code_points().next() else {
		return Some(Eval::Scratch);
	};
	out.reserve(text.len());
	match first.to_char() {
		Some(c) if c.is_ascii() => {
			out.push_char(c.to_ascii_uppercase());
			out.push_str(&text[1..]);
		}
		Some(c) if (c as u32) <= 0xFFFF => {
			c.to_uppercase().for_each(|u| out.push_char(u));
			out.push_str(&text[c.len_utf8()..]);
		}
		// astral / lone surrogate -> no change
		_ => out.push_str(text),
	}
	Some(Eval::Scratch)
}

pub(super) fn unicodeencode(mut args: Args) -> Option<Eval<'static>> {
	let text = args.next()?;
	// `args[1] ? Number(args[1]) : 0`
	let pos = args.next().filter(|a| !a.is_empty()).map_or(0.0, jsimpl::to_number);
	Some(Eval::num(text.code_unit_at(pos)))
}

pub(super) fn unicodedecode(
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	out.push_code_unit(jsimpl::to_uint16(args.next_num()));
	Some(Eval::Scratch)
}

pub(super) fn unicodedecodehex(
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let unit = jsimpl::to_uint16(jsimpl::parse_int(args.next_str(), true));
	out.push_code_unit(unit);
	Some(Eval::Scratch)
}

pub(super) fn reverse(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	// `args[0] ?? ''`
	let text = args.next().unwrap_or(JsStr::from_str(""));
	let bytes = text.as_bytes();
	out.reserve(bytes.len());
	if bytes.is_ascii() {
		// SAFETY: reversing ASCII bytes stays valid ASCII.
		unsafe { out.as_mut_vec() }.extend(bytes.iter().rev().copied());
		return Some(Eval::Scratch);
	}
	for point in text.code_points().rev() {
		out.push_code_point(point);
	}
	Some(Eval::Scratch)
}

pub(super) fn constant(text: &'static str) -> Option<Eval<'static>> {
	Some(Eval::borrowed(JsStr::from_str(text)))
}

pub(super) fn hash(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	let word = args.next()?;
	// `pickHashRand(0, word)`
	let mut h = 5515.0;
	let mut rand = || {
		for unit in word.code_units() {
			h = (f64::from(jsimpl::to_int32(h) << 5) + h) + f64::from(unit);
		}
		jsimpl::to_int32(h)
	};
	let [a, b, _, d] = [rand(), rand(), rand(), rand()];
	// first `sfc32` output
	let t = a.wrapping_add(b).wrapping_add(d);
	let r = f64::from(t as u32) / 4294967296.0;
	jsimpl::push_fixed(out, r * 10000000.0 + 1.0, 0.0)?;
	// pad to 7 digits
	let pad = 7usize.saturating_sub(out.len());
	out.replace_range(0..0, &"0000000"[..pad]);
	Some(Eval::Scratch)
}

pub(super) fn crypt(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	let s = args.next()?;
	// `args[1] ? Number(args[1]) : 32768`, `NaN` -> `32768`
	let shift =
		args.next().filter(|arg| !arg.is_empty()).map_or(f64::NAN, jsimpl::to_number);
	let shift = if shift.is_nan() { 32768.0 } else { shift };
	out.reserve(s.len());
	for unit in s.code_units() {
		let mut x = f64::from(unit) + shift;
		if x > 65535.0 {
			x -= 65536.0;
		}
		out.push_code_unit(jsimpl::to_uint16(x));
	}
	Some(Eval::Scratch)
}

pub(super) fn xor(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	// `TextEncoder` encodes `undefined` as `""`
	let utf8 = args.next().unwrap_or(JsStr::from_str("")).to_string_lossy();
	let mut bytes = utf8.into_owned().into_bytes();
	bytes.iter_mut().for_each(|b| *b ^= 0xFF);
	b64::encode(&bytes, out);
	Some(Eval::Scratch)
}

pub(super) fn xordecrypt(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	let mut bytes = b64::decode(args.next()?);
	bytes.iter_mut().for_each(|b| *b ^= 0xFF);
	jsimpl::decode_text(out, &bytes);
	Some(Eval::Scratch)
}

pub(super) fn iserror(mut args: Args) -> Option<Eval<'static>> {
	// no non-ASCII char lowercases into `error:`
	let prefix = args.next()?.as_bytes().get(..6);
	Some(Eval::bool(prefix.is_some_and(|p| p.eq_ignore_ascii_case(b"error:"))))
}

pub(super) fn comment(
	visualize: bool,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	if !visualize {
		return constant("");
	}
	Some(wrap(&["<div class=\"risu-comment\">", "</div>"], [args.next_str()], out))
}

pub(super) fn file(
	visualize: bool,
	mut args: Args,
	out: &mut JsString,
) -> Option<Eval<'static>> {
	let name = args.next_str();
	if visualize {
		return Some(wrap(&["<br><div class=\"risu-file\">", "</div><br>"], [name], out));
	}
	// `Buffer.from(undefined)` throws
	jsimpl::decode_buffer(out, &b64::decode(args.next()?));
	Some(Eval::Scratch)
}

pub(super) fn tex(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	Some(wrap(&["$$", "$$"], [args.next_str()], out))
}

pub(super) fn ruby(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	let parts = ["<ruby>", "<rp> (</rp><rt>", "</rt><rp>) </rp></ruby>"];
	Some(wrap(&parts, [args.next_str(), args.next_str()], out))
}

pub(super) fn button(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	let (text, trigger) = (args.next_str(), args.next_str());
	let parts = ["<button class=\"button-default\" risu-trigger=\"", "\">", "</button>"];
	Some(wrap(&parts, [trigger, text], out))
}

pub(super) fn risu(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	// `args[0] || '45'`
	let size = args.next().filter(|s| !s.is_empty()).unwrap_or(JsStr::from_str("45"));
	let parts = ["<img src=\"/logo2.png\" style=\"height:", "px;width:", "px\" />"];
	Some(wrap(&parts, [size, size], out))
}

pub(super) fn codeblock(mut args: Args, out: &mut JsString) -> Option<Eval<'static>> {
	let first = args.next()?;
	let (lang, code) = match args.last() {
		Some(code) => (Some(first), code),
		None => (None, first),
	};
	out.reserve(code.len() + 64);
	let close = match lang {
		Some(lang) => {
			out.push_str("<pre-hljs-placeholder lang=\"");
			out.push_str(lang);
			out.push_str("\">");
			"</pre-hljs-placeholder>"
		}
		None => {
			out.push_str("<pre><code>");
			"</code></pre>"
		}
	};
	// `&` is left as is
	let bytes = code.as_bytes();
	let mut from = 0;
	for (at, &b) in bytes.iter().enumerate() {
		let escaped = match b {
			b'"' => "&quot;",
			b'\'' => "&#39;",
			b'<' => "&lt;",
			b'>' => "&gt;",
			_ => continue,
		};
		out.push_str(&code[from..at]);
		out.push_str(escaped);
		from = at + 1;
	}
	out.push_str(&code[from..]);
	out.push_str(close);
	Some(Eval::Scratch)
}

fn wrap<const N: usize>(
	parts: &[&str],
	args: [&JsStr; N],
	out: &mut JsString,
) -> Eval<'static> {
	let len = parts.iter().map(|p| p.len()).sum::<usize>()
		+ args.iter().map(|a| a.len()).sum::<usize>();
	out.reserve(len);
	out.push_str(parts[0]);
	for (arg, part) in args.iter().zip(&parts[1..]) {
		out.push_str(*arg);
		out.push_str(*part);
	}
	Eval::Scratch
}
