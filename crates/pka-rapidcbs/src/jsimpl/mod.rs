//! JavaScript runtime helpers for the CBS engine.
//!
//! This module implements the subset of ECMAScript semantics that CBS builtins
//! rely on without embedding a JavaScript VM:
//!
//! - [`jsstr`] (re-exported as [`JsStr`], [`JsString`], [`JsSplit`], and
//!   [`Replacer`]): UTF-16 string operations stored in WTF-8.
//! - [`json`]: lazy JSON parsing, JavaScript property access, and bounded
//!   serialization.
//! - [`b64`]: Base64 encoding and decoding matching `Buffer.from(..., "base64")`
//!   in the npm `buffer` polyfill.
//! - Top-level helpers in this file: ECMAScript whitespace/line-terminator
//!   classification, numeric parsing (`Number`, `parseFloat`, `parseInt`),
//!   number formatting (`String`, `toFixed`, `toString(16)`), math and integer
//!   conversions (`Math.round`, `Math.pow`, `%`, `ToInt32`, `ToUint16`,
//!   `ToIntegerOrInfinity`, `ToBoolean`), array/string index helpers (`at`,
//!   `splice`, `repeat`), and UTF-8 `TextDecoder` decoding.

use std::ops::Range;

pub(crate) mod b64;
pub(crate) mod json;
mod jsstr;

pub(crate) use jsstr::Replacer;
pub use jsstr::{CodePoint, CodePoints, CodeUnits, JsSplit, JsStr, JsString};

/// Returns `true` if `unit` is an ECMAScript `LineTerminator`.
///
/// Matches LF (`U+000A`), CR (`U+000D`), line separator (`U+2028`), and
/// paragraph separator (`U+2029`).
#[inline(always)]
pub(crate) fn is_line_terminator(unit: u16) -> bool {
	matches!(unit, 0xA | 0xD | 0x2028 | 0x2029)
}

/// Returns `true` if ASCII byte `b` matches JavaScript `\s`.
///
/// Matches HT (`0x09`), LF (`0x0A`), VT (`0x0B`), FF (`0x0C`), CR (`0x0D`),
/// and space (`0x20`). Unlike [`u8::is_ascii_whitespace`], JavaScript includes
/// vertical tab (`0x0B`).
#[inline(always)]
pub(crate) fn is_ascii_whitespace(b: u8) -> bool {
	// not `u8::is_ascii_whitespace`: JS adds VT
	matches!(b, 9..=13 | b' ')
}

/// Returns `true` if UTF-16 code unit `unit` matches JavaScript `\s`
/// (ECMAScript `WhiteSpace` or `LineTerminator`).
///
/// Unlike [`char::is_whitespace`], JavaScript includes BOM (`U+FEFF`) and
/// excludes NEL (`U+0085`). Lone surrogates (`0xD800..=0xDFFF`) return `false`.
#[inline(always)]
pub(crate) fn is_whitespace(unit: u16) -> bool {
	// JS adds BOM, drops NEL
	char::from_u32(u32::from(unit))
		.is_some_and(|c| c == '\u{FEFF}' || (c != '\u{85}' && c.is_whitespace()))
}

/// Returns `true` if `x` is a valid JavaScript array index.
///
/// A JavaScript array index is an integer in `0..=2^32 - 2` (`0..u32::MAX`).
/// `-0.0` returns `true` because JavaScript converts `-0` to `"0"`.
pub(crate) fn is_array_index(x: f64) -> bool {
	x >= 0.0 && x.fract() == 0.0 && x < f64::from(u32::MAX)
}

/// Returns `true` if JavaScript `String(x)` formats `x` without an exponent
/// (`e+` or `e-`).
///
/// Returns `true` for zero, `±Infinity`, and finite values with
/// `1e-6 <= |x| < 1e21`. Returns `false` for `NaN` and values that use
/// scientific notation.
#[inline(always)]
pub(crate) fn is_plain_num(x: f64) -> bool {
	x == 0.0 || x.is_infinite() || (1e-6..1e21).contains(&x.abs())
}

/// Rounds `x` to the nearest integer, matching JavaScript `Math.round(x)`.
///
/// Half-way ties round toward `+Infinity`. Values in `[-0.5, 0.0)` round to
/// `-0.0`, matching ECMAScript rather than returning `+0.0` from `-1.0 + 1.0`.
#[inline(always)]
pub(crate) fn math_round(x: f64) -> f64 {
	let floor = x.floor();
	let rounded = if x - floor >= 0.5 { floor + 1.0 } else { floor };
	// `-0.5 <= x < 0` rounds to `-0`, not `-1 + 1 = +0`
	if rounded == 0.0 && x.is_sign_negative() { -0.0 } else { rounded }
}

/// Computes `x` raised to the power `y`, matching JavaScript `Math.pow(x, y)`
/// and `x ** y`.
///
/// Handles the two ECMAScript cases where [`libm::pow`] returns `1.0` instead
/// of `NaN`: `y` is `NaN` (even when `x == 1.0`), or `|x| == 1.0` and `y` is
/// infinite. [`f64::powf`] rounds differently on each platform.
#[inline(always)]
pub(crate) fn math_pow(x: f64, y: f64) -> f64 {
	// `pow` returns `1.0` here
	if y.is_nan() || (x.abs() == 1.0 && y.is_infinite()) { f64::NAN } else { libm::pow(x, y) }
}

/// Computes the floating-point remainder `x % y`, matching JavaScript `%`.
///
/// Uses an exact `i64` fast path when both operands are exact integers with
/// `|x|, |y| < 2^53` and `y != 0`, preserving `-0.0` when `x` is negative and
/// the remainder is zero.
#[inline(always)]
pub(crate) fn math_rem(x: f64, y: f64) -> f64 {
	// 2^53 limit; avoids saturated `i64` casts
	const LIM: f64 = 9_007_199_254_740_992.0;
	let (xi, yi) = (x as i64, y as i64);
	if xi as f64 == x && yi as f64 == y && yi != 0 && x.abs() < LIM && y.abs() < LIM {
		let r = (xi % yi) as f64;
		// JS `-4 % 2` is `-0`
		return if r == 0.0 && x.is_sign_negative() { -0.0 } else { r };
	}
	x % y
}

/// Resolves a relative index against `len`, matching JavaScript `at(i)`.
///
/// Converts `i` via [`to_int_or_inf`], adds `len` when negative, and returns
/// `None` if the resulting index lies outside `0..len`.
pub(crate) fn rel_index(i: f64, len: usize) -> Option<usize> {
	let i = to_int_or_inf(i);
	let i = if i < 0.0 { i + len as f64 } else { i };
	(0.0..len as f64).contains(&i).then_some(i as usize)
}

/// Computes the removal range for JavaScript `Array.prototype.splice` on an
/// array of length `len`.
///
/// Converts `start` and `count` via [`to_int_or_inf`], resolves a negative
/// `start` from `len` clamped to `0..=len`, and clamps `count` to
/// `0..=(len - start)`.
pub(crate) fn splice_range(start: f64, count: f64, len: usize) -> Range<usize> {
	let len = len as f64;
	let start = to_int_or_inf(start);
	let start = if start < 0.0 { (len + start).max(0.0) } else { start.min(len) };
	let count = to_int_or_inf(count).clamp(0.0, len - start);
	start as usize..(start + count) as usize
}

/// Converts `x` to a boolean, matching ECMAScript `ToBoolean(x)`.
///
/// Returns `false` for `+0.0`, `-0.0`, and `NaN`, and `true` for all other
/// numbers.
pub(crate) fn to_boolean(x: f64) -> bool {
	x != 0.0 && !x.is_nan()
}

/// Parses `s` into a number, matching JavaScript `Number(s)`
/// (`StringToNumber`).
///
/// Trims leading and trailing JavaScript whitespace; empty or whitespace-only
/// strings return `0.0`. Accepts signed decimal floats, signed `Infinity`, and
/// unsigned `0x`/`0o`/`0b` prefixes (case-insensitive). Returns `NaN` if the
/// syntax is invalid or trailing characters remain.
pub(crate) fn to_number(s: &JsStr) -> f64 {
	let bytes = s.trim().as_bytes();
	if bytes.is_empty() {
		return 0.0;
	}
	if let Some((x, len)) = fast_int(bytes)
		&& len == bytes.len()
	{
		return x;
	}
	if let [b'0', radix, digits @ ..] = bytes {
		match radix {
			b'x' | b'X' => return parse_radix(digits, 4),
			b'o' | b'O' => return parse_radix(digits, 3),
			b'b' | b'B' => return parse_radix(digits, 1),
			_ => {}
		}
	}
	if scan_float(bytes) == Some(bytes.len()) { parse_f64(bytes) } else { f64::NAN }
}

/// Converts `x` to an integer or infinity, matching ECMAScript
/// `ToIntegerOrInfinity(x)`.
///
/// Maps `NaN` to `+0.0` and truncates all other values toward zero, preserving
/// `-0.0` and `±Infinity`.
pub(crate) fn to_int_or_inf(x: f64) -> f64 {
	if x.is_nan() { 0.0 } else { x.trunc() }
}

/// Converts `x` to a signed 32-bit integer, matching ECMAScript `ToInt32(x)`.
///
/// Returns `0` for `NaN` and `±Infinity`. Otherwise truncates toward zero,
/// reduces modulo `2^32`, and reinterprets the low 32 bits as `i32`.
pub(crate) fn to_int32(x: f64) -> i32 {
	if x.is_finite() { x.trunc().rem_euclid(4294967296.0) as u32 as i32 } else { 0 }
}

/// Converts `x` to an unsigned 16-bit integer, matching ECMAScript
/// `ToUint16(x)`.
///
/// Returns `0` for `NaN` and `±Infinity`. Otherwise truncates toward zero and
/// reduces modulo `2^16`.
pub(crate) fn to_uint16(x: f64) -> u16 {
	if x.is_finite() { x.trunc().rem_euclid(65536.0) as u16 } else { 0 }
}

/// Parses a leading floating-point number from `s`, matching JavaScript
/// `parseFloat(s)`.
///
/// Skips leading JavaScript whitespace, consumes the longest valid decimal or
/// `Infinity` prefix (ignoring trailing characters), and returns `NaN` if no
/// valid prefix exists.
pub(crate) fn parse_float(s: &JsStr) -> f64 {
	if let Some((x, _)) = fast_int(s.as_bytes()) {
		return x;
	}
	let bytes = s.trim_start().as_bytes();
	scan_float(bytes).map_or(f64::NAN, |end| parse_f64(&bytes[..end]))
}

/// Parses a leading integer from `s`, matching JavaScript `parseInt(s)` (when
/// `hex` is `false`) or `parseInt(s, 16)` (when `hex` is `true`).
///
/// Skips leading JavaScript whitespace, accepts an optional `+` or `-` sign,
/// and treats a `0x`/`0X` prefix as base 16 regardless of `hex`. Stops at the
/// first non-digit and returns `NaN` if no digits are present.
pub(crate) fn parse_int(s: &JsStr, hex: bool) -> f64 {
	let bytes = s.trim_start().as_bytes();
	let (neg, bytes) = match bytes {
		[b'-', rest @ ..] => (true, rest),
		[b'+', rest @ ..] => (false, rest),
		_ => (false, bytes),
	};
	let (hex, bytes) = match bytes {
		[b'0', b'x' | b'X', rest @ ..] => (true, rest),
		_ => (hex, bytes),
	};
	let len = bytes
		.iter()
		.take_while(|b| if hex { b.is_ascii_hexdigit() } else { b.is_ascii_digit() })
		.count();
	if len == 0 {
		return f64::NAN;
	}
	let x = if hex { parse_radix(&bytes[..len], 4) } else { parse_f64(&bytes[..len]) };
	if neg { -x } else { x }
}

/// Validates and returns the repetition count for JavaScript
/// `s.repeat(count)`.
///
/// Converts `count` via [`to_int_or_inf`] and returns `None` (JavaScript
/// `RangeError`) if `count` is negative, `+Infinity`, or if the resulting
/// UTF-16 length exceeds V8's maximum string length (`2^29 - 24`). Returns
/// `Some(0)` immediately when `s` is empty and `count` is valid.
pub(crate) fn repeat_count(s: &JsStr, count: f64) -> Option<usize> {
	// V8 max string length
	const MAX_LEN: f64 = ((1 << 29) - 24) as f64;
	let count = to_int_or_inf(count);
	if count < 0.0 || count == f64::INFINITY {
		return None;
	}
	if s.is_empty() {
		return Some(0);
	}
	if s.len_code_units() as f64 * count > MAX_LEN {
		return None;
	}
	Some(count as usize)
}

/// Appends the lowercase base-16 representation of integer `x` to `out`,
/// matching JavaScript `x.toString(16)`.
///
/// Non-finite values delegate to [`push_number`]. Values with `|x| >= 2^64`
/// extract the IEEE-754 mantissa and exponent directly and emit trailing zero
/// nibbles so large exact powers of two format without precision loss.
///
/// # Preconditions
///
/// Finite `x` must be an integer (`x.fract() == 0.0`); asserted in debug
/// builds.
pub(crate) fn push_hex(out: &mut JsString, x: f64) {
	if !x.is_finite() {
		return push_number(out, x);
	}
	debug_assert!(x.fract() == 0.0, "only integers are supported");
	if x < 0.0 {
		out.push_str("-");
	}
	let x = x.abs();
	let (mut n, zeros) = if x < 18_446_744_073_709_551_616.0 {
		(x as u64, 0)
	} else {
		// `x >= 2^64`: `mant * 2^exp` as hex
		let bits = x.to_bits();
		let exp = (bits >> 52 & 0x7FF) as u32 - 1075;
		let mant = (bits & ((1 << 52) - 1)) | 1 << 52;
		(mant << (exp % 4), exp / 4)
	};
	let mut buf = [0u8; 16];
	let mut at = buf.len();
	loop {
		at -= 1;
		buf[at] = b"0123456789abcdef"[(n & 0xF) as usize];
		n >>= 4;
		if n == 0 {
			break;
		}
	}
	// SAFETY: ASCII hex digits.
	out.push_str(unsafe { std::str::from_utf8_unchecked(&buf[at..]) });
	for _ in 0..zeros {
		out.push_str("0");
	}
}

/// Appends JavaScript `x.toFixed(digits)` to `out`.
///
/// Converts `digits` via [`to_int_or_inf`] and returns `None` (JavaScript
/// `RangeError`) if `digits` is outside `0..=100`.
pub(crate) fn push_fixed(out: &mut JsString, x: f64, digits: f64) -> Option<()> {
	let digits = to_int_or_inf(digits);
	if !(0.0..=100.0).contains(&digits) {
		return None;
	}
	out.push_str(ryu_js::Buffer::new().format_to_fixed(x, digits as u8));
	Some(())
}

/// Appends JavaScript `String(x)` (`Number::toString`) to `out`.
///
/// Uses a direct integer formatting fast path for exact integers with
/// `|x| < 2^53` (formatting `-0.0` as `"0"`) and delegates all other values to
/// `ryu_js`.
pub(crate) fn push_number(out: &mut JsString, x: f64) {
	// fast path: exact int `< 2^53`
	if x.fract() == 0.0 && x.abs() < 9_007_199_254_740_992.0 {
		let mut buf = [0u8; 17];
		let mut at = buf.len();
		let mut n = x.abs() as u64;
		loop {
			at -= 1;
			buf[at] = b'0' + (n % 10) as u8;
			n /= 10;
			if n == 0 {
				break;
			}
		}
		if x < 0.0 {
			at -= 1;
			buf[at] = b'-';
		}
		// SAFETY: ASCII digits and sign.
		return out.push_str(unsafe { std::str::from_utf8_unchecked(&buf[at..]) });
	}
	out.push_str(ryu_js::Buffer::new().format(x));
}

/// Decodes UTF-8 `bytes` into `out`, matching JavaScript
/// `new TextDecoder().decode(bytes)`.
///
/// Strips one leading UTF-8 BOM (`0xEF 0xBB 0xBF`) if present and replaces
/// invalid byte sequences with `U+FFFD`.
pub(crate) fn decode_text(out: &mut JsString, bytes: &[u8]) {
	// drops leading BOM
	let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
	out.push_utf8_lossy(bytes);
}

/// Decodes UTF-8 `bytes` into `out`, matching `buf.toString('utf-8')` in the
/// npm `buffer` polyfill.
///
/// Keeps a leading BOM and writes one `U+FFFD` per invalid byte instead of
/// per broken sequence (e.g. `E1 80 41` -> `"\u{FFFD}\u{FFFD}A"`). Every byte
/// after the first in `chunk.invalid()` is a continuation byte, so replacing
/// each byte matches the polyfill's 1-byte step on errors.
pub(crate) fn decode_buffer(out: &mut JsString, bytes: &[u8]) {
	out.reserve(bytes.len());
	for chunk in bytes.utf8_chunks() {
		out.push_utf8(chunk.valid());
		for _ in chunk.invalid() {
			out.push_char(char::REPLACEMENT_CHARACTER);
		}
	}
}

/// Returns the byte length of the longest JavaScript float literal prefix in
/// `bytes`, or `None` if no valid prefix starts at index `0`.
///
/// Recognizes an optional `+`/`-` sign, `Infinity`, decimal digits with an
/// optional `.` (requiring at least one digit), and an optional `e`/`E`
/// exponent (consumed only when followed by at least one digit).
fn scan_float(bytes: &[u8]) -> Option<usize> {
	let sign = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
	if bytes[sign..].starts_with(b"Infinity") {
		return Some(sign + b"Infinity".len());
	}
	let digits =
		|at: usize| at + bytes[at..].iter().take_while(|b| b.is_ascii_digit()).count();
	let int = digits(sign);
	let mut end = int;
	if bytes.get(end) == Some(&b'.') {
		end = digits(end + 1);
	}
	if end - sign <= usize::from(end > int) {
		return None; // no digits (e.g. `.`)
	}
	if matches!(bytes.get(end), Some(b'e' | b'E')) {
		let at = end + 1 + usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
		let exp = digits(at);
		if exp > at {
			end = exp;
		}
	}
	Some(end)
}

/// Fast-path parser for an ASCII integer of 1 to 15 digits (with optional
/// leading `-`) not followed by `.`, `e`, or `E`.
///
/// Returns `(value, bytes_consumed)` when the prefix fits in `f64` without
/// rounding, or `None` to fall back to the general float scanner.
fn fast_int(bytes: &[u8]) -> Option<(f64, usize)> {
	let sign = usize::from(bytes.first() == Some(&b'-'));
	let digits = bytes[sign..].iter().take_while(|b| b.is_ascii_digit()).count();
	let end = sign + digits;
	// `<= 15` digits fit in `f64`
	if !(1..=15).contains(&digits) || matches!(bytes.get(end), Some(b'.' | b'e' | b'E'))
	{
		return None;
	}
	let n = bytes[sign..end].iter().fold(0u64, |n, &d| n * 10 + u64::from(d - b'0'));
	let x = n as f64;
	Some((if sign == 1 { -x } else { x }, end))
}

/// Parses decimal ASCII `bytes` as `f64`, returning `NaN` on invalid UTF-8 or
/// parse failure.
fn parse_f64(bytes: &[u8]) -> f64 {
	std::str::from_utf8(bytes).ok().and_then(|s| s.parse().ok()).unwrap_or(f64::NAN)
}

/// Parses ASCII `digits` in base `2^bits` (`bits` in `{1, 3, 4}` for binary,
/// octal, or hexadecimal) into an `f64` with IEEE-754 round-to-even rounding.
///
/// Collects the leading 64 significant bits into `head`, counts remaining bits
/// in `extra`, and collapses dropped bits into `sticky`. Setting bit 0 of
/// `head` when `sticky` is true preserves round-to-even during the `u64 as f64`
/// cast, which is then scaled by [`exact_exp2`]`(extra)`. Returns `NaN` if
/// `digits` is empty or contains an invalid digit.
fn parse_radix(digits: &[u8], bits: u32) -> f64 {
	if digits.is_empty() {
		return f64::NAN;
	}
	let (mut head, mut len, mut extra, mut sticky) = (0u64, 0, 0i32, false);
	for &d in digits {
		let Some(d) = (d as char).to_digit(1 << bits) else {
			return f64::NAN;
		};
		for i in (0..bits).rev() {
			let bit = u64::from(d >> i & 1);
			if len == 0 && bit == 0 {
				continue;
			}
			if len < 64 {
				head = head << 1 | bit;
				len += 1;
			} else {
				extra = extra.saturating_add(1);
				sticky |= bit == 1;
			}
		}
	}
	// round-to-even via sticky low bit
	(head | u64::from(sticky)) as f64 * exact_exp2(extra)
}

/// Returns the exact IEEE-754 `f64` value `2^exp` without calling `f64::powi`.
///
/// Returns `f64::INFINITY` for `exp > 1023`, and otherwise constructs the
/// normal exponent bits directly via `((exp + 1023) as u64) << 52`.
///
/// # Preconditions
///
/// `exp >= -1022` (subnormal powers are not supported; asserted in debug
/// builds).
fn exact_exp2(exp: i32) -> f64 {
	debug_assert!(exp >= -1022, "subnormal powers are not supported");
	if exp > 1023 { f64::INFINITY } else { f64::from_bits(((exp + 1023) as u64) << 52) }
}

#[cfg(test)]
mod tests {
	use super::*;
	use rustc_hash::FxHashMap;

	/// Random-test iterations; fewer under Miri.
	const ITERATIONS: usize = if cfg!(miri) { 30 } else { 3_000 };

	/// Longest exhaustive [`NUM_SYNTAX`] string; shorter under Miri.
	const SHORT_LEN: usize = if cfg!(miri) { 2 } else { 3 };

	/// Step across `0..=u16::MAX` in `character_classes_match_spec`; coarser under Miri.
	const UNIT_STEP: usize = if cfg!(miri) { 257 } else { 1 };

	/// Number-syntax characters for the exhaustive short-string test.
	const NUM_SYNTAX: &[char] = &['0', '1', '.', 'e', 'x', 'b', '+', '-', ' '];

	/// ECMAScript `WhiteSpace` (TAB, VT, FF, ZWNBSP, and Unicode `Zs`) plus
	/// `LineTerminator` (LF, CR, LS, PS): JS `\s` and `trim`.
	const JS_WHITESPACE: &[u16] = &[
		0x0009, 0x000A, 0x000B, 0x000C, 0x000D, 0x0020, 0x00A0, 0x1680, 0x2000, 0x2001,
		0x2002, 0x2003, 0x2004, 0x2005, 0x2006, 0x2007, 0x2008, 0x2009, 0x200A, 0x2028,
		0x2029, 0x202F, 0x205F, 0x3000, 0xFEFF,
	];

	/// Every string of up to 3 [`NUM_SYNTAX`] characters with a non-`NaN` result, as
	/// `[Number(s), parseFloat(s), parseInt(s), parseInt(s, 16)]` (Node 26); all
	/// 820 others give `NaN` for all four.
	const SHORT_NUMBERS: &[(&str, [&str; 4])] = &[
		("", ["0", "NaN", "NaN", "NaN"]),
		("0", ["0", "0", "0", "0"]),
		("1", ["1", "1", "1", "1"]),
		("e", ["NaN", "NaN", "NaN", "14"]),
		("b", ["NaN", "NaN", "NaN", "11"]),
		(" ", ["0", "NaN", "NaN", "NaN"]),
		("00", ["0", "0", "0", "0"]),
		("01", ["1", "1", "1", "1"]),
		("0.", ["0", "0", "0", "0"]),
		("0e", ["NaN", "0", "0", "14"]),
		("0x", ["NaN", "0", "NaN", "NaN"]),
		("0b", ["NaN", "0", "0", "11"]),
		("0+", ["NaN", "0", "0", "0"]),
		("0-", ["NaN", "0", "0", "0"]),
		("0 ", ["0", "0", "0", "0"]),
		("10", ["10", "10", "10", "16"]),
		("11", ["11", "11", "11", "17"]),
		("1.", ["1", "1", "1", "1"]),
		("1e", ["NaN", "1", "1", "30"]),
		("1x", ["NaN", "1", "1", "1"]),
		("1b", ["NaN", "1", "1", "27"]),
		("1+", ["NaN", "1", "1", "1"]),
		("1-", ["NaN", "1", "1", "1"]),
		("1 ", ["1", "1", "1", "1"]),
		(".0", ["0", "0", "NaN", "NaN"]),
		(".1", ["0.1", "0.1", "NaN", "NaN"]),
		("e0", ["NaN", "NaN", "NaN", "224"]),
		("e1", ["NaN", "NaN", "NaN", "225"]),
		("e.", ["NaN", "NaN", "NaN", "14"]),
		("ee", ["NaN", "NaN", "NaN", "238"]),
		("ex", ["NaN", "NaN", "NaN", "14"]),
		("eb", ["NaN", "NaN", "NaN", "235"]),
		("e+", ["NaN", "NaN", "NaN", "14"]),
		("e-", ["NaN", "NaN", "NaN", "14"]),
		("e ", ["NaN", "NaN", "NaN", "14"]),
		("b0", ["NaN", "NaN", "NaN", "176"]),
		("b1", ["NaN", "NaN", "NaN", "177"]),
		("b.", ["NaN", "NaN", "NaN", "11"]),
		("be", ["NaN", "NaN", "NaN", "190"]),
		("bx", ["NaN", "NaN", "NaN", "11"]),
		("bb", ["NaN", "NaN", "NaN", "187"]),
		("b+", ["NaN", "NaN", "NaN", "11"]),
		("b-", ["NaN", "NaN", "NaN", "11"]),
		("b ", ["NaN", "NaN", "NaN", "11"]),
		("+0", ["0", "0", "0", "0"]),
		("+1", ["1", "1", "1", "1"]),
		("+e", ["NaN", "NaN", "NaN", "14"]),
		("+b", ["NaN", "NaN", "NaN", "11"]),
		("-0", ["-0", "-0", "-0", "-0"]),
		("-1", ["-1", "-1", "-1", "-1"]),
		("-e", ["NaN", "NaN", "NaN", "-14"]),
		("-b", ["NaN", "NaN", "NaN", "-11"]),
		(" 0", ["0", "0", "0", "0"]),
		(" 1", ["1", "1", "1", "1"]),
		(" e", ["NaN", "NaN", "NaN", "14"]),
		(" b", ["NaN", "NaN", "NaN", "11"]),
		("  ", ["0", "NaN", "NaN", "NaN"]),
		("000", ["0", "0", "0", "0"]),
		("001", ["1", "1", "1", "1"]),
		("00.", ["0", "0", "0", "0"]),
		("00e", ["NaN", "0", "0", "14"]),
		("00x", ["NaN", "0", "0", "0"]),
		("00b", ["NaN", "0", "0", "11"]),
		("00+", ["NaN", "0", "0", "0"]),
		("00-", ["NaN", "0", "0", "0"]),
		("00 ", ["0", "0", "0", "0"]),
		("010", ["10", "10", "10", "16"]),
		("011", ["11", "11", "11", "17"]),
		("01.", ["1", "1", "1", "1"]),
		("01e", ["NaN", "1", "1", "30"]),
		("01x", ["NaN", "1", "1", "1"]),
		("01b", ["NaN", "1", "1", "27"]),
		("01+", ["NaN", "1", "1", "1"]),
		("01-", ["NaN", "1", "1", "1"]),
		("01 ", ["1", "1", "1", "1"]),
		("0.0", ["0", "0", "0", "0"]),
		("0.1", ["0.1", "0.1", "0", "0"]),
		("0..", ["NaN", "0", "0", "0"]),
		("0.e", ["NaN", "0", "0", "0"]),
		("0.x", ["NaN", "0", "0", "0"]),
		("0.b", ["NaN", "0", "0", "0"]),
		("0.+", ["NaN", "0", "0", "0"]),
		("0.-", ["NaN", "0", "0", "0"]),
		("0. ", ["0", "0", "0", "0"]),
		("0e0", ["0", "0", "0", "224"]),
		("0e1", ["0", "0", "0", "225"]),
		("0e.", ["NaN", "0", "0", "14"]),
		("0ee", ["NaN", "0", "0", "238"]),
		("0ex", ["NaN", "0", "0", "14"]),
		("0eb", ["NaN", "0", "0", "235"]),
		("0e+", ["NaN", "0", "0", "14"]),
		("0e-", ["NaN", "0", "0", "14"]),
		("0e ", ["NaN", "0", "0", "14"]),
		("0x0", ["0", "0", "0", "0"]),
		("0x1", ["1", "0", "1", "1"]),
		("0x.", ["NaN", "0", "NaN", "NaN"]),
		("0xe", ["14", "0", "14", "14"]),
		("0xx", ["NaN", "0", "NaN", "NaN"]),
		("0xb", ["11", "0", "11", "11"]),
		("0x+", ["NaN", "0", "NaN", "NaN"]),
		("0x-", ["NaN", "0", "NaN", "NaN"]),
		("0x ", ["NaN", "0", "NaN", "NaN"]),
		("0b0", ["0", "0", "0", "176"]),
		("0b1", ["1", "0", "0", "177"]),
		("0b.", ["NaN", "0", "0", "11"]),
		("0be", ["NaN", "0", "0", "190"]),
		("0bx", ["NaN", "0", "0", "11"]),
		("0bb", ["NaN", "0", "0", "187"]),
		("0b+", ["NaN", "0", "0", "11"]),
		("0b-", ["NaN", "0", "0", "11"]),
		("0b ", ["NaN", "0", "0", "11"]),
		("0+0", ["NaN", "0", "0", "0"]),
		("0+1", ["NaN", "0", "0", "0"]),
		("0+.", ["NaN", "0", "0", "0"]),
		("0+e", ["NaN", "0", "0", "0"]),
		("0+x", ["NaN", "0", "0", "0"]),
		("0+b", ["NaN", "0", "0", "0"]),
		("0++", ["NaN", "0", "0", "0"]),
		("0+-", ["NaN", "0", "0", "0"]),
		("0+ ", ["NaN", "0", "0", "0"]),
		("0-0", ["NaN", "0", "0", "0"]),
		("0-1", ["NaN", "0", "0", "0"]),
		("0-.", ["NaN", "0", "0", "0"]),
		("0-e", ["NaN", "0", "0", "0"]),
		("0-x", ["NaN", "0", "0", "0"]),
		("0-b", ["NaN", "0", "0", "0"]),
		("0-+", ["NaN", "0", "0", "0"]),
		("0--", ["NaN", "0", "0", "0"]),
		("0- ", ["NaN", "0", "0", "0"]),
		("0 0", ["NaN", "0", "0", "0"]),
		("0 1", ["NaN", "0", "0", "0"]),
		("0 .", ["NaN", "0", "0", "0"]),
		("0 e", ["NaN", "0", "0", "0"]),
		("0 x", ["NaN", "0", "0", "0"]),
		("0 b", ["NaN", "0", "0", "0"]),
		("0 +", ["NaN", "0", "0", "0"]),
		("0 -", ["NaN", "0", "0", "0"]),
		("0  ", ["0", "0", "0", "0"]),
		("100", ["100", "100", "100", "256"]),
		("101", ["101", "101", "101", "257"]),
		("10.", ["10", "10", "10", "16"]),
		("10e", ["NaN", "10", "10", "270"]),
		("10x", ["NaN", "10", "10", "16"]),
		("10b", ["NaN", "10", "10", "267"]),
		("10+", ["NaN", "10", "10", "16"]),
		("10-", ["NaN", "10", "10", "16"]),
		("10 ", ["10", "10", "10", "16"]),
		("110", ["110", "110", "110", "272"]),
		("111", ["111", "111", "111", "273"]),
		("11.", ["11", "11", "11", "17"]),
		("11e", ["NaN", "11", "11", "286"]),
		("11x", ["NaN", "11", "11", "17"]),
		("11b", ["NaN", "11", "11", "283"]),
		("11+", ["NaN", "11", "11", "17"]),
		("11-", ["NaN", "11", "11", "17"]),
		("11 ", ["11", "11", "11", "17"]),
		("1.0", ["1", "1", "1", "1"]),
		("1.1", ["1.1", "1.1", "1", "1"]),
		("1..", ["NaN", "1", "1", "1"]),
		("1.e", ["NaN", "1", "1", "1"]),
		("1.x", ["NaN", "1", "1", "1"]),
		("1.b", ["NaN", "1", "1", "1"]),
		("1.+", ["NaN", "1", "1", "1"]),
		("1.-", ["NaN", "1", "1", "1"]),
		("1. ", ["1", "1", "1", "1"]),
		("1e0", ["1", "1", "1", "480"]),
		("1e1", ["10", "10", "1", "481"]),
		("1e.", ["NaN", "1", "1", "30"]),
		("1ee", ["NaN", "1", "1", "494"]),
		("1ex", ["NaN", "1", "1", "30"]),
		("1eb", ["NaN", "1", "1", "491"]),
		("1e+", ["NaN", "1", "1", "30"]),
		("1e-", ["NaN", "1", "1", "30"]),
		("1e ", ["NaN", "1", "1", "30"]),
		("1x0", ["NaN", "1", "1", "1"]),
		("1x1", ["NaN", "1", "1", "1"]),
		("1x.", ["NaN", "1", "1", "1"]),
		("1xe", ["NaN", "1", "1", "1"]),
		("1xx", ["NaN", "1", "1", "1"]),
		("1xb", ["NaN", "1", "1", "1"]),
		("1x+", ["NaN", "1", "1", "1"]),
		("1x-", ["NaN", "1", "1", "1"]),
		("1x ", ["NaN", "1", "1", "1"]),
		("1b0", ["NaN", "1", "1", "432"]),
		("1b1", ["NaN", "1", "1", "433"]),
		("1b.", ["NaN", "1", "1", "27"]),
		("1be", ["NaN", "1", "1", "446"]),
		("1bx", ["NaN", "1", "1", "27"]),
		("1bb", ["NaN", "1", "1", "443"]),
		("1b+", ["NaN", "1", "1", "27"]),
		("1b-", ["NaN", "1", "1", "27"]),
		("1b ", ["NaN", "1", "1", "27"]),
		("1+0", ["NaN", "1", "1", "1"]),
		("1+1", ["NaN", "1", "1", "1"]),
		("1+.", ["NaN", "1", "1", "1"]),
		("1+e", ["NaN", "1", "1", "1"]),
		("1+x", ["NaN", "1", "1", "1"]),
		("1+b", ["NaN", "1", "1", "1"]),
		("1++", ["NaN", "1", "1", "1"]),
		("1+-", ["NaN", "1", "1", "1"]),
		("1+ ", ["NaN", "1", "1", "1"]),
		("1-0", ["NaN", "1", "1", "1"]),
		("1-1", ["NaN", "1", "1", "1"]),
		("1-.", ["NaN", "1", "1", "1"]),
		("1-e", ["NaN", "1", "1", "1"]),
		("1-x", ["NaN", "1", "1", "1"]),
		("1-b", ["NaN", "1", "1", "1"]),
		("1-+", ["NaN", "1", "1", "1"]),
		("1--", ["NaN", "1", "1", "1"]),
		("1- ", ["NaN", "1", "1", "1"]),
		("1 0", ["NaN", "1", "1", "1"]),
		("1 1", ["NaN", "1", "1", "1"]),
		("1 .", ["NaN", "1", "1", "1"]),
		("1 e", ["NaN", "1", "1", "1"]),
		("1 x", ["NaN", "1", "1", "1"]),
		("1 b", ["NaN", "1", "1", "1"]),
		("1 +", ["NaN", "1", "1", "1"]),
		("1 -", ["NaN", "1", "1", "1"]),
		("1  ", ["1", "1", "1", "1"]),
		(".00", ["0", "0", "NaN", "NaN"]),
		(".01", ["0.01", "0.01", "NaN", "NaN"]),
		(".0.", ["NaN", "0", "NaN", "NaN"]),
		(".0e", ["NaN", "0", "NaN", "NaN"]),
		(".0x", ["NaN", "0", "NaN", "NaN"]),
		(".0b", ["NaN", "0", "NaN", "NaN"]),
		(".0+", ["NaN", "0", "NaN", "NaN"]),
		(".0-", ["NaN", "0", "NaN", "NaN"]),
		(".0 ", ["0", "0", "NaN", "NaN"]),
		(".10", ["0.1", "0.1", "NaN", "NaN"]),
		(".11", ["0.11", "0.11", "NaN", "NaN"]),
		(".1.", ["NaN", "0.1", "NaN", "NaN"]),
		(".1e", ["NaN", "0.1", "NaN", "NaN"]),
		(".1x", ["NaN", "0.1", "NaN", "NaN"]),
		(".1b", ["NaN", "0.1", "NaN", "NaN"]),
		(".1+", ["NaN", "0.1", "NaN", "NaN"]),
		(".1-", ["NaN", "0.1", "NaN", "NaN"]),
		(".1 ", ["0.1", "0.1", "NaN", "NaN"]),
		("e00", ["NaN", "NaN", "NaN", "3584"]),
		("e01", ["NaN", "NaN", "NaN", "3585"]),
		("e0.", ["NaN", "NaN", "NaN", "224"]),
		("e0e", ["NaN", "NaN", "NaN", "3598"]),
		("e0x", ["NaN", "NaN", "NaN", "224"]),
		("e0b", ["NaN", "NaN", "NaN", "3595"]),
		("e0+", ["NaN", "NaN", "NaN", "224"]),
		("e0-", ["NaN", "NaN", "NaN", "224"]),
		("e0 ", ["NaN", "NaN", "NaN", "224"]),
		("e10", ["NaN", "NaN", "NaN", "3600"]),
		("e11", ["NaN", "NaN", "NaN", "3601"]),
		("e1.", ["NaN", "NaN", "NaN", "225"]),
		("e1e", ["NaN", "NaN", "NaN", "3614"]),
		("e1x", ["NaN", "NaN", "NaN", "225"]),
		("e1b", ["NaN", "NaN", "NaN", "3611"]),
		("e1+", ["NaN", "NaN", "NaN", "225"]),
		("e1-", ["NaN", "NaN", "NaN", "225"]),
		("e1 ", ["NaN", "NaN", "NaN", "225"]),
		("e.0", ["NaN", "NaN", "NaN", "14"]),
		("e.1", ["NaN", "NaN", "NaN", "14"]),
		("e..", ["NaN", "NaN", "NaN", "14"]),
		("e.e", ["NaN", "NaN", "NaN", "14"]),
		("e.x", ["NaN", "NaN", "NaN", "14"]),
		("e.b", ["NaN", "NaN", "NaN", "14"]),
		("e.+", ["NaN", "NaN", "NaN", "14"]),
		("e.-", ["NaN", "NaN", "NaN", "14"]),
		("e. ", ["NaN", "NaN", "NaN", "14"]),
		("ee0", ["NaN", "NaN", "NaN", "3808"]),
		("ee1", ["NaN", "NaN", "NaN", "3809"]),
		("ee.", ["NaN", "NaN", "NaN", "238"]),
		("eee", ["NaN", "NaN", "NaN", "3822"]),
		("eex", ["NaN", "NaN", "NaN", "238"]),
		("eeb", ["NaN", "NaN", "NaN", "3819"]),
		("ee+", ["NaN", "NaN", "NaN", "238"]),
		("ee-", ["NaN", "NaN", "NaN", "238"]),
		("ee ", ["NaN", "NaN", "NaN", "238"]),
		("ex0", ["NaN", "NaN", "NaN", "14"]),
		("ex1", ["NaN", "NaN", "NaN", "14"]),
		("ex.", ["NaN", "NaN", "NaN", "14"]),
		("exe", ["NaN", "NaN", "NaN", "14"]),
		("exx", ["NaN", "NaN", "NaN", "14"]),
		("exb", ["NaN", "NaN", "NaN", "14"]),
		("ex+", ["NaN", "NaN", "NaN", "14"]),
		("ex-", ["NaN", "NaN", "NaN", "14"]),
		("ex ", ["NaN", "NaN", "NaN", "14"]),
		("eb0", ["NaN", "NaN", "NaN", "3760"]),
		("eb1", ["NaN", "NaN", "NaN", "3761"]),
		("eb.", ["NaN", "NaN", "NaN", "235"]),
		("ebe", ["NaN", "NaN", "NaN", "3774"]),
		("ebx", ["NaN", "NaN", "NaN", "235"]),
		("ebb", ["NaN", "NaN", "NaN", "3771"]),
		("eb+", ["NaN", "NaN", "NaN", "235"]),
		("eb-", ["NaN", "NaN", "NaN", "235"]),
		("eb ", ["NaN", "NaN", "NaN", "235"]),
		("e+0", ["NaN", "NaN", "NaN", "14"]),
		("e+1", ["NaN", "NaN", "NaN", "14"]),
		("e+.", ["NaN", "NaN", "NaN", "14"]),
		("e+e", ["NaN", "NaN", "NaN", "14"]),
		("e+x", ["NaN", "NaN", "NaN", "14"]),
		("e+b", ["NaN", "NaN", "NaN", "14"]),
		("e++", ["NaN", "NaN", "NaN", "14"]),
		("e+-", ["NaN", "NaN", "NaN", "14"]),
		("e+ ", ["NaN", "NaN", "NaN", "14"]),
		("e-0", ["NaN", "NaN", "NaN", "14"]),
		("e-1", ["NaN", "NaN", "NaN", "14"]),
		("e-.", ["NaN", "NaN", "NaN", "14"]),
		("e-e", ["NaN", "NaN", "NaN", "14"]),
		("e-x", ["NaN", "NaN", "NaN", "14"]),
		("e-b", ["NaN", "NaN", "NaN", "14"]),
		("e-+", ["NaN", "NaN", "NaN", "14"]),
		("e--", ["NaN", "NaN", "NaN", "14"]),
		("e- ", ["NaN", "NaN", "NaN", "14"]),
		("e 0", ["NaN", "NaN", "NaN", "14"]),
		("e 1", ["NaN", "NaN", "NaN", "14"]),
		("e .", ["NaN", "NaN", "NaN", "14"]),
		("e e", ["NaN", "NaN", "NaN", "14"]),
		("e x", ["NaN", "NaN", "NaN", "14"]),
		("e b", ["NaN", "NaN", "NaN", "14"]),
		("e +", ["NaN", "NaN", "NaN", "14"]),
		("e -", ["NaN", "NaN", "NaN", "14"]),
		("e  ", ["NaN", "NaN", "NaN", "14"]),
		("b00", ["NaN", "NaN", "NaN", "2816"]),
		("b01", ["NaN", "NaN", "NaN", "2817"]),
		("b0.", ["NaN", "NaN", "NaN", "176"]),
		("b0e", ["NaN", "NaN", "NaN", "2830"]),
		("b0x", ["NaN", "NaN", "NaN", "176"]),
		("b0b", ["NaN", "NaN", "NaN", "2827"]),
		("b0+", ["NaN", "NaN", "NaN", "176"]),
		("b0-", ["NaN", "NaN", "NaN", "176"]),
		("b0 ", ["NaN", "NaN", "NaN", "176"]),
		("b10", ["NaN", "NaN", "NaN", "2832"]),
		("b11", ["NaN", "NaN", "NaN", "2833"]),
		("b1.", ["NaN", "NaN", "NaN", "177"]),
		("b1e", ["NaN", "NaN", "NaN", "2846"]),
		("b1x", ["NaN", "NaN", "NaN", "177"]),
		("b1b", ["NaN", "NaN", "NaN", "2843"]),
		("b1+", ["NaN", "NaN", "NaN", "177"]),
		("b1-", ["NaN", "NaN", "NaN", "177"]),
		("b1 ", ["NaN", "NaN", "NaN", "177"]),
		("b.0", ["NaN", "NaN", "NaN", "11"]),
		("b.1", ["NaN", "NaN", "NaN", "11"]),
		("b..", ["NaN", "NaN", "NaN", "11"]),
		("b.e", ["NaN", "NaN", "NaN", "11"]),
		("b.x", ["NaN", "NaN", "NaN", "11"]),
		("b.b", ["NaN", "NaN", "NaN", "11"]),
		("b.+", ["NaN", "NaN", "NaN", "11"]),
		("b.-", ["NaN", "NaN", "NaN", "11"]),
		("b. ", ["NaN", "NaN", "NaN", "11"]),
		("be0", ["NaN", "NaN", "NaN", "3040"]),
		("be1", ["NaN", "NaN", "NaN", "3041"]),
		("be.", ["NaN", "NaN", "NaN", "190"]),
		("bee", ["NaN", "NaN", "NaN", "3054"]),
		("bex", ["NaN", "NaN", "NaN", "190"]),
		("beb", ["NaN", "NaN", "NaN", "3051"]),
		("be+", ["NaN", "NaN", "NaN", "190"]),
		("be-", ["NaN", "NaN", "NaN", "190"]),
		("be ", ["NaN", "NaN", "NaN", "190"]),
		("bx0", ["NaN", "NaN", "NaN", "11"]),
		("bx1", ["NaN", "NaN", "NaN", "11"]),
		("bx.", ["NaN", "NaN", "NaN", "11"]),
		("bxe", ["NaN", "NaN", "NaN", "11"]),
		("bxx", ["NaN", "NaN", "NaN", "11"]),
		("bxb", ["NaN", "NaN", "NaN", "11"]),
		("bx+", ["NaN", "NaN", "NaN", "11"]),
		("bx-", ["NaN", "NaN", "NaN", "11"]),
		("bx ", ["NaN", "NaN", "NaN", "11"]),
		("bb0", ["NaN", "NaN", "NaN", "2992"]),
		("bb1", ["NaN", "NaN", "NaN", "2993"]),
		("bb.", ["NaN", "NaN", "NaN", "187"]),
		("bbe", ["NaN", "NaN", "NaN", "3006"]),
		("bbx", ["NaN", "NaN", "NaN", "187"]),
		("bbb", ["NaN", "NaN", "NaN", "3003"]),
		("bb+", ["NaN", "NaN", "NaN", "187"]),
		("bb-", ["NaN", "NaN", "NaN", "187"]),
		("bb ", ["NaN", "NaN", "NaN", "187"]),
		("b+0", ["NaN", "NaN", "NaN", "11"]),
		("b+1", ["NaN", "NaN", "NaN", "11"]),
		("b+.", ["NaN", "NaN", "NaN", "11"]),
		("b+e", ["NaN", "NaN", "NaN", "11"]),
		("b+x", ["NaN", "NaN", "NaN", "11"]),
		("b+b", ["NaN", "NaN", "NaN", "11"]),
		("b++", ["NaN", "NaN", "NaN", "11"]),
		("b+-", ["NaN", "NaN", "NaN", "11"]),
		("b+ ", ["NaN", "NaN", "NaN", "11"]),
		("b-0", ["NaN", "NaN", "NaN", "11"]),
		("b-1", ["NaN", "NaN", "NaN", "11"]),
		("b-.", ["NaN", "NaN", "NaN", "11"]),
		("b-e", ["NaN", "NaN", "NaN", "11"]),
		("b-x", ["NaN", "NaN", "NaN", "11"]),
		("b-b", ["NaN", "NaN", "NaN", "11"]),
		("b-+", ["NaN", "NaN", "NaN", "11"]),
		("b--", ["NaN", "NaN", "NaN", "11"]),
		("b- ", ["NaN", "NaN", "NaN", "11"]),
		("b 0", ["NaN", "NaN", "NaN", "11"]),
		("b 1", ["NaN", "NaN", "NaN", "11"]),
		("b .", ["NaN", "NaN", "NaN", "11"]),
		("b e", ["NaN", "NaN", "NaN", "11"]),
		("b x", ["NaN", "NaN", "NaN", "11"]),
		("b b", ["NaN", "NaN", "NaN", "11"]),
		("b +", ["NaN", "NaN", "NaN", "11"]),
		("b -", ["NaN", "NaN", "NaN", "11"]),
		("b  ", ["NaN", "NaN", "NaN", "11"]),
		("+00", ["0", "0", "0", "0"]),
		("+01", ["1", "1", "1", "1"]),
		("+0.", ["0", "0", "0", "0"]),
		("+0e", ["NaN", "0", "0", "14"]),
		("+0x", ["NaN", "0", "NaN", "NaN"]),
		("+0b", ["NaN", "0", "0", "11"]),
		("+0+", ["NaN", "0", "0", "0"]),
		("+0-", ["NaN", "0", "0", "0"]),
		("+0 ", ["0", "0", "0", "0"]),
		("+10", ["10", "10", "10", "16"]),
		("+11", ["11", "11", "11", "17"]),
		("+1.", ["1", "1", "1", "1"]),
		("+1e", ["NaN", "1", "1", "30"]),
		("+1x", ["NaN", "1", "1", "1"]),
		("+1b", ["NaN", "1", "1", "27"]),
		("+1+", ["NaN", "1", "1", "1"]),
		("+1-", ["NaN", "1", "1", "1"]),
		("+1 ", ["1", "1", "1", "1"]),
		("+.0", ["0", "0", "NaN", "NaN"]),
		("+.1", ["0.1", "0.1", "NaN", "NaN"]),
		("+e0", ["NaN", "NaN", "NaN", "224"]),
		("+e1", ["NaN", "NaN", "NaN", "225"]),
		("+e.", ["NaN", "NaN", "NaN", "14"]),
		("+ee", ["NaN", "NaN", "NaN", "238"]),
		("+ex", ["NaN", "NaN", "NaN", "14"]),
		("+eb", ["NaN", "NaN", "NaN", "235"]),
		("+e+", ["NaN", "NaN", "NaN", "14"]),
		("+e-", ["NaN", "NaN", "NaN", "14"]),
		("+e ", ["NaN", "NaN", "NaN", "14"]),
		("+b0", ["NaN", "NaN", "NaN", "176"]),
		("+b1", ["NaN", "NaN", "NaN", "177"]),
		("+b.", ["NaN", "NaN", "NaN", "11"]),
		("+be", ["NaN", "NaN", "NaN", "190"]),
		("+bx", ["NaN", "NaN", "NaN", "11"]),
		("+bb", ["NaN", "NaN", "NaN", "187"]),
		("+b+", ["NaN", "NaN", "NaN", "11"]),
		("+b-", ["NaN", "NaN", "NaN", "11"]),
		("+b ", ["NaN", "NaN", "NaN", "11"]),
		("-00", ["-0", "-0", "-0", "-0"]),
		("-01", ["-1", "-1", "-1", "-1"]),
		("-0.", ["-0", "-0", "-0", "-0"]),
		("-0e", ["NaN", "-0", "-0", "-14"]),
		("-0x", ["NaN", "-0", "NaN", "NaN"]),
		("-0b", ["NaN", "-0", "-0", "-11"]),
		("-0+", ["NaN", "-0", "-0", "-0"]),
		("-0-", ["NaN", "-0", "-0", "-0"]),
		("-0 ", ["-0", "-0", "-0", "-0"]),
		("-10", ["-10", "-10", "-10", "-16"]),
		("-11", ["-11", "-11", "-11", "-17"]),
		("-1.", ["-1", "-1", "-1", "-1"]),
		("-1e", ["NaN", "-1", "-1", "-30"]),
		("-1x", ["NaN", "-1", "-1", "-1"]),
		("-1b", ["NaN", "-1", "-1", "-27"]),
		("-1+", ["NaN", "-1", "-1", "-1"]),
		("-1-", ["NaN", "-1", "-1", "-1"]),
		("-1 ", ["-1", "-1", "-1", "-1"]),
		("-.0", ["-0", "-0", "NaN", "NaN"]),
		("-.1", ["-0.1", "-0.1", "NaN", "NaN"]),
		("-e0", ["NaN", "NaN", "NaN", "-224"]),
		("-e1", ["NaN", "NaN", "NaN", "-225"]),
		("-e.", ["NaN", "NaN", "NaN", "-14"]),
		("-ee", ["NaN", "NaN", "NaN", "-238"]),
		("-ex", ["NaN", "NaN", "NaN", "-14"]),
		("-eb", ["NaN", "NaN", "NaN", "-235"]),
		("-e+", ["NaN", "NaN", "NaN", "-14"]),
		("-e-", ["NaN", "NaN", "NaN", "-14"]),
		("-e ", ["NaN", "NaN", "NaN", "-14"]),
		("-b0", ["NaN", "NaN", "NaN", "-176"]),
		("-b1", ["NaN", "NaN", "NaN", "-177"]),
		("-b.", ["NaN", "NaN", "NaN", "-11"]),
		("-be", ["NaN", "NaN", "NaN", "-190"]),
		("-bx", ["NaN", "NaN", "NaN", "-11"]),
		("-bb", ["NaN", "NaN", "NaN", "-187"]),
		("-b+", ["NaN", "NaN", "NaN", "-11"]),
		("-b-", ["NaN", "NaN", "NaN", "-11"]),
		("-b ", ["NaN", "NaN", "NaN", "-11"]),
		(" 00", ["0", "0", "0", "0"]),
		(" 01", ["1", "1", "1", "1"]),
		(" 0.", ["0", "0", "0", "0"]),
		(" 0e", ["NaN", "0", "0", "14"]),
		(" 0x", ["NaN", "0", "NaN", "NaN"]),
		(" 0b", ["NaN", "0", "0", "11"]),
		(" 0+", ["NaN", "0", "0", "0"]),
		(" 0-", ["NaN", "0", "0", "0"]),
		(" 0 ", ["0", "0", "0", "0"]),
		(" 10", ["10", "10", "10", "16"]),
		(" 11", ["11", "11", "11", "17"]),
		(" 1.", ["1", "1", "1", "1"]),
		(" 1e", ["NaN", "1", "1", "30"]),
		(" 1x", ["NaN", "1", "1", "1"]),
		(" 1b", ["NaN", "1", "1", "27"]),
		(" 1+", ["NaN", "1", "1", "1"]),
		(" 1-", ["NaN", "1", "1", "1"]),
		(" 1 ", ["1", "1", "1", "1"]),
		(" .0", ["0", "0", "NaN", "NaN"]),
		(" .1", ["0.1", "0.1", "NaN", "NaN"]),
		(" e0", ["NaN", "NaN", "NaN", "224"]),
		(" e1", ["NaN", "NaN", "NaN", "225"]),
		(" e.", ["NaN", "NaN", "NaN", "14"]),
		(" ee", ["NaN", "NaN", "NaN", "238"]),
		(" ex", ["NaN", "NaN", "NaN", "14"]),
		(" eb", ["NaN", "NaN", "NaN", "235"]),
		(" e+", ["NaN", "NaN", "NaN", "14"]),
		(" e-", ["NaN", "NaN", "NaN", "14"]),
		(" e ", ["NaN", "NaN", "NaN", "14"]),
		(" b0", ["NaN", "NaN", "NaN", "176"]),
		(" b1", ["NaN", "NaN", "NaN", "177"]),
		(" b.", ["NaN", "NaN", "NaN", "11"]),
		(" be", ["NaN", "NaN", "NaN", "190"]),
		(" bx", ["NaN", "NaN", "NaN", "11"]),
		(" bb", ["NaN", "NaN", "NaN", "187"]),
		(" b+", ["NaN", "NaN", "NaN", "11"]),
		(" b-", ["NaN", "NaN", "NaN", "11"]),
		(" b ", ["NaN", "NaN", "NaN", "11"]),
		(" +0", ["0", "0", "0", "0"]),
		(" +1", ["1", "1", "1", "1"]),
		(" +e", ["NaN", "NaN", "NaN", "14"]),
		(" +b", ["NaN", "NaN", "NaN", "11"]),
		(" -0", ["-0", "-0", "-0", "-0"]),
		(" -1", ["-1", "-1", "-1", "-1"]),
		(" -e", ["NaN", "NaN", "NaN", "-14"]),
		(" -b", ["NaN", "NaN", "NaN", "-11"]),
		("  0", ["0", "0", "0", "0"]),
		("  1", ["1", "1", "1", "1"]),
		("  e", ["NaN", "NaN", "NaN", "14"]),
		("  b", ["NaN", "NaN", "NaN", "11"]),
		("   ", ["0", "NaN", "NaN", "NaN"]),
	];

	/// Hand-picked strings as `[Number(s), parseFloat(s), parseInt(s),
	/// parseInt(s, 16)]` (Node 26).
	const STRING_NUMBERS: &[(&str, [&str; 4])] = &[
		("Infinity", ["Infinity", "Infinity", "NaN", "NaN"]),
		("-Infinity", ["-Infinity", "-Infinity", "NaN", "NaN"]),
		("+Infinity", ["Infinity", "Infinity", "NaN", "NaN"]),
		("infinity", ["NaN", "NaN", "NaN", "NaN"]),
		("INFINITY", ["NaN", "NaN", "NaN", "NaN"]),
		("Infinityx", ["NaN", "Infinity", "NaN", "NaN"]),
		(" Infinity ", ["Infinity", "Infinity", "NaN", "NaN"]),
		("Inf", ["NaN", "NaN", "NaN", "NaN"]),
		("NaN", ["NaN", "NaN", "NaN", "NaN"]),
		("0x1F", ["31", "0", "31", "31"]),
		("0X1f", ["31", "0", "31", "31"]),
		("0x", ["NaN", "0", "NaN", "NaN"]),
		("0xg", ["NaN", "0", "NaN", "NaN"]),
		("-0x1", ["NaN", "-0", "-1", "-1"]),
		("+0x1", ["NaN", "0", "1", "1"]),
		("0x1p3", ["NaN", "0", "1", "1"]),
		("0b101", ["5", "0", "0", "45313"]),
		("0B11", ["3", "0", "0", "2833"]),
		("0b2", ["NaN", "0", "0", "178"]),
		("0o17", ["15", "0", "0", "0"]),
		("0O8", ["NaN", "0", "0", "0"]),
		("0o", ["NaN", "0", "0", "0"]),
		("0x 1", ["NaN", "0", "NaN", "NaN"]),
		("1e3", ["1000", "1000", "1", "483"]),
		("1E+3", ["1000", "1000", "1", "30"]),
		("1e-3", ["0.001", "0.001", "1", "30"]),
		("1e", ["NaN", "1", "1", "30"]),
		("1e+", ["NaN", "1", "1", "30"]),
		("5.", ["5", "5", "5", "5"]),
		(".5", ["0.5", "0.5", "NaN", "NaN"]),
		("+.5", ["0.5", "0.5", "NaN", "NaN"]),
		("-.5e-3", ["-0.0005", "-0.0005", "NaN", "NaN"]),
		("1_000", ["NaN", "1", "1", "1"]),
		("1,000", ["NaN", "1", "1", "1"]),
		("00012", ["12", "12", "12", "18"]),
		("007", ["7", "7", "7", "7"]),
		("-0", ["-0", "-0", "-0", "-0"]),
		("+0", ["0", "0", "0", "0"]),
		("-", ["NaN", "NaN", "NaN", "NaN"]),
		("+", ["NaN", "NaN", "NaN", "NaN"]),
		(".", ["NaN", "NaN", "NaN", "NaN"]),
		("..1", ["NaN", "NaN", "NaN", "NaN"]),
		("1..2", ["NaN", "1", "1", "1"]),
		("12abc", ["NaN", "12", "12", "76476"]),
		("12.5px", ["NaN", "12.5", "12", "18"]),
		(
			" \t\n\r\u{b}\u{c} 12 \u{a0}\u{feff}\u{2028}\u{2029}\u{3000}",
			["12", "12", "12", "18"],
		),
		("\u{85} 1", ["NaN", "NaN", "NaN", "NaN"]),
		("1\u{85}", ["NaN", "1", "1", "1"]),
		("\u{180e}1", ["NaN", "NaN", "NaN", "NaN"]),
		(
			"123456789012345",
			["123456789012345", "123456789012345", "123456789012345", "81985529205302080"],
		),
		(
			"1234567890123456",
			[
				"1234567890123456",
				"1234567890123456",
				"1234567890123456",
				"1311768467284833300",
			],
		),
		(
			"-123456789012345",
			[
				"-123456789012345",
				"-123456789012345",
				"-123456789012345",
				"-81985529205302080",
			],
		),
		(
			"12345678901234567890",
			[
				"12345678901234567000",
				"12345678901234567000",
				"12345678901234567000",
				"8.596805827197883e+22",
			],
		),
		(
			"123456789012345678901",
			[
				"123456789012345680000",
				"123456789012345680000",
				"123456789012345680000",
				"1.3754889323516613e+24",
			],
		),
		(
			"1234567890123456789012345678901234567890",
			[
				"1.2345678901234568e+39",
				"1.2345678901234568e+39",
				"1.2345678901234568e+39",
				"1.0392900530713021e+47",
			],
		),
		(
			"9007199254740993",
			[
				"9007199254740992",
				"9007199254740992",
				"9007199254740992",
				"10378291982571407000",
			],
		),
		(
			"9007199254740995",
			[
				"9007199254740996",
				"9007199254740996",
				"9007199254740996",
				"10378291982571407000",
			],
		),
		("0.1", ["0.1", "0.1", "0", "0"]),
		("0.30000000000000004", ["0.30000000000000004", "0.30000000000000004", "0", "0"]),
		("1e400", ["Infinity", "Infinity", "1", "123904"]),
		("-1e400", ["-Infinity", "-Infinity", "-1", "-123904"]),
		("1e-400", ["0", "0", "1", "30"]),
		("2.4703282292062327e-324", ["0", "0", "2", "2"]),
		("2.4703282292062328e-324", ["5e-324", "5e-324", "2", "2"]),
		(
			"0x20000000000001",
			["9007199254740992", "0", "9007199254740992", "9007199254740992"],
		),
		(
			"0x20000000000003",
			["9007199254740996", "0", "9007199254740996", "9007199254740996"],
		),
		(
			"0x1fffffffffffff",
			["9007199254740991", "0", "9007199254740991", "9007199254740991"],
		),
		(
			"0xffffffffffffffffffff",
			[
				"1.2089258196146292e+24",
				"0",
				"1.2089258196146292e+24",
				"1.2089258196146292e+24",
			],
		),
		(
			"0x888888888888888888888888888888",
			[
				"7.089215977519551e+35",
				"0",
				"7.089215977519551e+35",
				"7.089215977519551e+35",
			],
		),
		(
			"0x1000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
			[
				"1.1235582092889474e+307",
				"0",
				"1.1235582092889474e+307",
				"1.1235582092889474e+307",
			],
		),
		(
			"0x10000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
			["Infinity", "0", "Infinity", "Infinity"],
		),
		(
			"0b111111111111111111111111111111111111111111111111111111111111",
			["1152921504606847000", "0", "0", "1.9553107516880786e+73"],
		),
		(
			"0b100000000000000000000000000000000000000000000000000001",
			["9007199254740992", "0", "0", "1.1650172265834139e+66"],
		),
		("0o7777777777777777777777777", ["3.777893186295716e+22", "0", "0", "0"]),
		(
			"1.7976931348623157e308",
			["1.7976931348623157e+308", "1.7976931348623157e+308", "1", "1"],
		),
		("1.7976931348623159e308", ["Infinity", "Infinity", "1", "1"]),
		("4.9e-324", ["5e-324", "5e-324", "4", "4"]),
		("  -12  ", ["-12", "-12", "-12", "-18"]),
		("\t+3", ["3", "3", "3", "3"]),
		("0.", ["0", "0", "0", "0"]),
		("-0.0", ["-0", "-0", "-0", "-0"]),
		("1e+0", ["1", "1", "1", "30"]),
		("١٢", ["NaN", "NaN", "NaN", "NaN"]),
		("１２", ["NaN", "NaN", "NaN", "NaN"]),
	];

	/// Expected `[String(x), Math.round(x), x.toFixed(0), x.toFixed(2),
	/// x.toFixed(20)]` vectors (Node 26).
	const NUMBER_STRINGS: &[(&str, [&str; 5])] = &[
		("0", ["0", "0", "0", "0.00", "0.00000000000000000000"]),
		("-0", ["0", "-0", "0", "0.00", "0.00000000000000000000"]),
		("0.5", ["0.5", "1", "1", "0.50", "0.50000000000000000000"]),
		("-0.5", ["-0.5", "-0", "-1", "-0.50", "-0.50000000000000000000"]),
		("1.5", ["1.5", "2", "2", "1.50", "1.50000000000000000000"]),
		("-1.5", ["-1.5", "-1", "-2", "-1.50", "-1.50000000000000000000"]),
		("2.5", ["2.5", "3", "3", "2.50", "2.50000000000000000000"]),
		("-2.5", ["-2.5", "-2", "-3", "-2.50", "-2.50000000000000000000"]),
		(
			"0.49999999999999994",
			["0.49999999999999994", "0", "0", "0.50", "0.49999999999999994449"],
		),
		(
			"-0.49999999999999994",
			["-0.49999999999999994", "-0", "-0", "-0.50", "-0.49999999999999994449"],
		),
		("0.2", ["0.2", "0", "0", "0.20", "0.20000000000000001110"]),
		("-0.2", ["-0.2", "-0", "-0", "-0.20", "-0.20000000000000001110"]),
		("1", ["1", "1", "1", "1.00", "1.00000000000000000000"]),
		("-1", ["-1", "-1", "-1", "-1.00", "-1.00000000000000000000"]),
		("7", ["7", "7", "7", "7.00", "7.00000000000000000000"]),
		("-7", ["-7", "-7", "-7", "-7.00", "-7.00000000000000000000"]),
		("0.1", ["0.1", "0", "0", "0.10", "0.10000000000000000555"]),
		("1.005", ["1.005", "1", "1", "1.00", "1.00499999999999989342"]),
		("1.45", ["1.45", "1", "1", "1.45", "1.44999999999999995559"]),
		("123.456", ["123.456", "123", "123", "123.46", "123.45600000000000306954"]),
		(
			"2147483648",
			[
				"2147483648",
				"2147483648",
				"2147483648",
				"2147483648.00",
				"2147483648.00000000000000000000",
			],
		),
		(
			"-2147483648",
			[
				"-2147483648",
				"-2147483648",
				"-2147483648",
				"-2147483648.00",
				"-2147483648.00000000000000000000",
			],
		),
		(
			"4294967301",
			[
				"4294967301",
				"4294967301",
				"4294967301",
				"4294967301.00",
				"4294967301.00000000000000000000",
			],
		),
		("-1.9", ["-1.9", "-2", "-2", "-1.90", "-1.89999999999999991118"]),
		(
			"4503599627370495.5",
			[
				"4503599627370495.5",
				"4503599627370496",
				"4503599627370496",
				"4503599627370495.50",
				"4503599627370495.50000000000000000000",
			],
		),
		(
			"4503599627370497",
			[
				"4503599627370497",
				"4503599627370497",
				"4503599627370497",
				"4503599627370497.00",
				"4503599627370497.00000000000000000000",
			],
		),
		(
			"9007199254740992",
			[
				"9007199254740992",
				"9007199254740992",
				"9007199254740992",
				"9007199254740992.00",
				"9007199254740992.00000000000000000000",
			],
		),
		(
			"9007199254740994",
			[
				"9007199254740994",
				"9007199254740994",
				"9007199254740994",
				"9007199254740994.00",
				"9007199254740994.00000000000000000000",
			],
		),
		(
			"-9007199254740992",
			[
				"-9007199254740992",
				"-9007199254740992",
				"-9007199254740992",
				"-9007199254740992.00",
				"-9007199254740992.00000000000000000000",
			],
		),
		(
			"18446744073709552000",
			[
				"18446744073709552000",
				"18446744073709552000",
				"18446744073709551616",
				"18446744073709551616.00",
				"18446744073709551616.00000000000000000000",
			],
		),
		(
			"1.1805916207174113e+21",
			[
				"1.1805916207174113e+21",
				"1.1805916207174113e+21",
				"1.1805916207174113e+21",
				"1.1805916207174113e+21",
				"1.1805916207174113e+21",
			],
		),
		(
			"1000000000000000",
			[
				"1000000000000000",
				"1000000000000000",
				"1000000000000000",
				"1000000000000000.00",
				"1000000000000000.00000000000000000000",
			],
		),
		(
			"100000000000000000000",
			[
				"100000000000000000000",
				"100000000000000000000",
				"100000000000000000000",
				"100000000000000000000.00",
				"100000000000000000000.00000000000000000000",
			],
		),
		("1e+21", ["1e+21", "1e+21", "1e+21", "1e+21", "1e+21"]),
		("-1e+21", ["-1e+21", "-1e+21", "-1e+21", "-1e+21", "-1e+21"]),
		("0.000001", ["0.000001", "0", "0", "0.00", "0.00000100000000000000"]),
		("1e-7", ["1e-7", "0", "0", "0.00", "0.00000010000000000000"]),
		(
			"999999999999999900000",
			[
				"999999999999999900000",
				"999999999999999900000",
				"999999999999999868928",
				"999999999999999868928.00",
				"999999999999999868928.00000000000000000000",
			],
		),
		("1.23e-18", ["1.23e-18", "0", "0", "0.00", "0.00000000000000000123"]),
		("1e+300", ["1e+300", "1e+300", "1e+300", "1e+300", "1e+300"]),
		("5e-324", ["5e-324", "0", "0", "0.00", "0.00000000000000000000"]),
		(
			"1.7976931348623157e+308",
			[
				"1.7976931348623157e+308",
				"1.7976931348623157e+308",
				"1.7976931348623157e+308",
				"1.7976931348623157e+308",
				"1.7976931348623157e+308",
			],
		),
		("NaN", ["NaN", "NaN", "NaN", "NaN", "NaN"]),
		("Infinity", ["Infinity", "Infinity", "Infinity", "Infinity", "Infinity"]),
		("-Infinity", ["-Infinity", "-Infinity", "-Infinity", "-Infinity", "-Infinity"]),
	];

	/// `x.toFixed(digits)`, or `None` for a `RangeError` (Node 26).
	const FIXED_DIGITS: &[(&str, &str, Option<&str>)] = &[
		("1.25", "-1", None),
		("1.25", "-0.5", Some("1")),
		("1.25", "NaN", Some("1")),
		("1.25", "1.9", Some("1.3")),
		(
			"1.25",
			"99",
			Some(
				"1.250000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
			),
		),
		(
			"1.25",
			"100",
			Some(
				"1.2500000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
			),
		),
		(
			"1.25",
			"100.5",
			Some(
				"1.2500000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
			),
		),
		("1.25", "101", None),
		("1.25", "Infinity", None),
		("-0", "-1", None),
		("-0", "-0.5", Some("0")),
		("-0", "NaN", Some("0")),
		("-0", "1.9", Some("0.0")),
		(
			"-0",
			"99",
			Some(
				"0.000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
			),
		),
		(
			"-0",
			"100",
			Some(
				"0.0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
			),
		),
		(
			"-0",
			"100.5",
			Some(
				"0.0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
			),
		),
		("-0", "101", None),
		("-0", "Infinity", None),
		("NaN", "-1", None),
		("NaN", "-0.5", Some("NaN")),
		("NaN", "NaN", Some("NaN")),
		("NaN", "1.9", Some("NaN")),
		("NaN", "99", Some("NaN")),
		("NaN", "100", Some("NaN")),
		("NaN", "100.5", Some("NaN")),
		("NaN", "101", None),
		("NaN", "Infinity", None),
	];

	/// Integer `x.toString(16)` (Node 26).
	const HEX_STRINGS: &[(&str, &str)] = &[
		("0", "0"),
		("-0", "0"),
		("1", "1"),
		("-1", "-1"),
		("255", "ff"),
		("-4096", "-1000"),
		("9007199254740992", "20000000000000"),
		("18446744073709552000", "10000000000000000"),
		("18446744073709556000", "10000000000001000"),
		("-1.1805916207174113e+21", "-400000000000000000"),
		("3.402823669209385e+38", "100000000000000000000000000000000"),
		("4.0833884030512616e+39", "c00000000000000000000000000000000"),
		("1e+30", "c9f2c9cd04675000000000000"),
		(
			"8.98846567431158e+307",
			"8000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
		),
		(
			"1.7976931348623157e+308",
			"fffffffffffff800000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
		),
		("NaN", "NaN"),
		("Infinity", "Infinity"),
		("-Infinity", "-Infinity"),
	];

	/// `x ** y` (Node 26).
	const POW: &[(&str, &str, &str)] = &[
		("0", "0", "1"),
		("0", "-0", "1"),
		("0", "1", "0"),
		("0", "-1", "Infinity"),
		("0", "0.5", "0"),
		("0", "-0.5", "Infinity"),
		("0", "2", "0"),
		("0", "3", "0"),
		("0", "0.3333333333333333", "0"),
		("0", "0.1", "0"),
		("0", "NaN", "NaN"),
		("0", "Infinity", "0"),
		("0", "-Infinity", "Infinity"),
		("-0", "0", "1"),
		("-0", "-0", "1"),
		("-0", "1", "-0"),
		("-0", "-1", "-Infinity"),
		("-0", "0.5", "0"),
		("-0", "-0.5", "Infinity"),
		("-0", "2", "0"),
		("-0", "3", "-0"),
		("-0", "0.3333333333333333", "0"),
		("-0", "0.1", "0"),
		("-0", "NaN", "NaN"),
		("-0", "Infinity", "0"),
		("-0", "-Infinity", "Infinity"),
		("1", "0", "1"),
		("1", "-0", "1"),
		("1", "1", "1"),
		("1", "-1", "1"),
		("1", "0.5", "1"),
		("1", "-0.5", "1"),
		("1", "2", "1"),
		("1", "3", "1"),
		("1", "0.3333333333333333", "1"),
		("1", "0.1", "1"),
		("1", "NaN", "NaN"),
		("1", "Infinity", "NaN"),
		("1", "-Infinity", "NaN"),
		("-1", "0", "1"),
		("-1", "-0", "1"),
		("-1", "1", "-1"),
		("-1", "-1", "-1"),
		("-1", "0.5", "NaN"),
		("-1", "-0.5", "NaN"),
		("-1", "2", "1"),
		("-1", "3", "-1"),
		("-1", "0.3333333333333333", "NaN"),
		("-1", "0.1", "NaN"),
		("-1", "NaN", "NaN"),
		("-1", "Infinity", "NaN"),
		("-1", "-Infinity", "NaN"),
		("2", "0", "1"),
		("2", "-0", "1"),
		("2", "1", "2"),
		("2", "-1", "0.5"),
		("2", "0.5", "1.4142135623730951"),
		("2", "-0.5", "0.7071067811865476"),
		("2", "2", "4"),
		("2", "3", "8"),
		("2", "0.3333333333333333", "1.2599210498948732"),
		("2", "0.1", "1.0717734625362931"),
		("2", "NaN", "NaN"),
		("2", "Infinity", "Infinity"),
		("2", "-Infinity", "0"),
		("-2", "0", "1"),
		("-2", "-0", "1"),
		("-2", "1", "-2"),
		("-2", "-1", "-0.5"),
		("-2", "0.5", "NaN"),
		("-2", "-0.5", "NaN"),
		("-2", "2", "4"),
		("-2", "3", "-8"),
		("-2", "0.3333333333333333", "NaN"),
		("-2", "0.1", "NaN"),
		("-2", "NaN", "NaN"),
		("-2", "Infinity", "Infinity"),
		("-2", "-Infinity", "0"),
		("0.5", "0", "1"),
		("0.5", "-0", "1"),
		("0.5", "1", "0.5"),
		("0.5", "-1", "2"),
		("0.5", "0.5", "0.7071067811865476"),
		("0.5", "-0.5", "1.4142135623730951"),
		("0.5", "2", "0.25"),
		("0.5", "3", "0.125"),
		("0.5", "0.3333333333333333", "0.7937005259840998"),
		("0.5", "0.1", "0.9330329915368074"),
		("0.5", "NaN", "NaN"),
		("0.5", "Infinity", "0"),
		("0.5", "-Infinity", "Infinity"),
		("10", "0", "1"),
		("10", "-0", "1"),
		("10", "1", "10"),
		("10", "-1", "0.1"),
		("10", "0.5", "3.1622776601683795"),
		("10", "-0.5", "0.31622776601683794"),
		("10", "2", "100"),
		("10", "3", "1000"),
		("10", "0.3333333333333333", "2.154434690031884"),
		("10", "0.1", "1.2589254117941673"),
		("10", "NaN", "NaN"),
		("10", "Infinity", "Infinity"),
		("10", "-Infinity", "0"),
		("1.1", "0", "1"),
		("1.1", "-0", "1"),
		("1.1", "1", "1.1"),
		("1.1", "-1", "0.9090909090909091"),
		("1.1", "0.5", "1.0488088481701516"),
		("1.1", "-0.5", "0.9534625892455922"),
		("1.1", "2", "1.2100000000000002"),
		("1.1", "3", "1.3310000000000004"),
		("1.1", "0.3333333333333333", "1.0322801154563672"),
		("1.1", "0.1", "1.009576582776887"),
		("1.1", "NaN", "NaN"),
		("1.1", "Infinity", "Infinity"),
		("1.1", "-Infinity", "0"),
		("-8", "0", "1"),
		("-8", "-0", "1"),
		("-8", "1", "-8"),
		("-8", "-1", "-0.125"),
		("-8", "0.5", "NaN"),
		("-8", "-0.5", "NaN"),
		("-8", "2", "64"),
		("-8", "3", "-512"),
		("-8", "0.3333333333333333", "NaN"),
		("-8", "0.1", "NaN"),
		("-8", "NaN", "NaN"),
		("-8", "Infinity", "Infinity"),
		("-8", "-Infinity", "0"),
		("NaN", "0", "1"),
		("NaN", "-0", "1"),
		("NaN", "1", "NaN"),
		("NaN", "-1", "NaN"),
		("NaN", "0.5", "NaN"),
		("NaN", "-0.5", "NaN"),
		("NaN", "2", "NaN"),
		("NaN", "3", "NaN"),
		("NaN", "0.3333333333333333", "NaN"),
		("NaN", "0.1", "NaN"),
		("NaN", "NaN", "NaN"),
		("NaN", "Infinity", "NaN"),
		("NaN", "-Infinity", "NaN"),
		("Infinity", "0", "1"),
		("Infinity", "-0", "1"),
		("Infinity", "1", "Infinity"),
		("Infinity", "-1", "0"),
		("Infinity", "0.5", "Infinity"),
		("Infinity", "-0.5", "0"),
		("Infinity", "2", "Infinity"),
		("Infinity", "3", "Infinity"),
		("Infinity", "0.3333333333333333", "Infinity"),
		("Infinity", "0.1", "Infinity"),
		("Infinity", "NaN", "NaN"),
		("Infinity", "Infinity", "Infinity"),
		("Infinity", "-Infinity", "0"),
		("-Infinity", "0", "1"),
		("-Infinity", "-0", "1"),
		("-Infinity", "1", "-Infinity"),
		("-Infinity", "-1", "-0"),
		("-Infinity", "0.5", "Infinity"),
		("-Infinity", "-0.5", "0"),
		("-Infinity", "2", "Infinity"),
		("-Infinity", "3", "-Infinity"),
		("-Infinity", "0.3333333333333333", "Infinity"),
		("-Infinity", "0.1", "Infinity"),
		("-Infinity", "NaN", "NaN"),
		("-Infinity", "Infinity", "Infinity"),
		("-Infinity", "-Infinity", "0"),
	];

	/// `x % y` (Node 26).
	const REM: &[(&str, &str, &str)] = &[
		("0", "0", "NaN"),
		("0", "-0", "NaN"),
		("0", "2", "0"),
		("0", "-3", "0"),
		("0", "0.5", "0"),
		("0", "9007199254740992", "0"),
		("0", "Infinity", "0"),
		("0", "NaN", "NaN"),
		("-0", "0", "NaN"),
		("-0", "-0", "NaN"),
		("-0", "2", "-0"),
		("-0", "-3", "-0"),
		("-0", "0.5", "-0"),
		("-0", "9007199254740992", "-0"),
		("-0", "Infinity", "-0"),
		("-0", "NaN", "NaN"),
		("4", "0", "NaN"),
		("4", "-0", "NaN"),
		("4", "2", "0"),
		("4", "-3", "1"),
		("4", "0.5", "0"),
		("4", "9007199254740992", "4"),
		("4", "Infinity", "4"),
		("4", "NaN", "NaN"),
		("-4", "0", "NaN"),
		("-4", "-0", "NaN"),
		("-4", "2", "-0"),
		("-4", "-3", "-1"),
		("-4", "0.5", "-0"),
		("-4", "9007199254740992", "-4"),
		("-4", "Infinity", "-4"),
		("-4", "NaN", "NaN"),
		("5.5", "0", "NaN"),
		("5.5", "-0", "NaN"),
		("5.5", "2", "1.5"),
		("5.5", "-3", "2.5"),
		("5.5", "0.5", "0"),
		("5.5", "9007199254740992", "5.5"),
		("5.5", "Infinity", "5.5"),
		("5.5", "NaN", "NaN"),
		("-5.5", "0", "NaN"),
		("-5.5", "-0", "NaN"),
		("-5.5", "2", "-1.5"),
		("-5.5", "-3", "-2.5"),
		("-5.5", "0.5", "-0"),
		("-5.5", "9007199254740992", "-5.5"),
		("-5.5", "Infinity", "-5.5"),
		("-5.5", "NaN", "NaN"),
		("7", "0", "NaN"),
		("7", "-0", "NaN"),
		("7", "2", "1"),
		("7", "-3", "1"),
		("7", "0.5", "0"),
		("7", "9007199254740992", "7"),
		("7", "Infinity", "7"),
		("7", "NaN", "NaN"),
		("9007199254740992", "0", "NaN"),
		("9007199254740992", "-0", "NaN"),
		("9007199254740992", "2", "0"),
		("9007199254740992", "-3", "2"),
		("9007199254740992", "0.5", "0"),
		("9007199254740992", "9007199254740992", "0"),
		("9007199254740992", "Infinity", "9007199254740992"),
		("9007199254740992", "NaN", "NaN"),
		("9007199254740994", "0", "NaN"),
		("9007199254740994", "-0", "NaN"),
		("9007199254740994", "2", "0"),
		("9007199254740994", "-3", "1"),
		("9007199254740994", "0.5", "0"),
		("9007199254740994", "9007199254740992", "2"),
		("9007199254740994", "Infinity", "9007199254740994"),
		("9007199254740994", "NaN", "NaN"),
		("-9007199254740994", "0", "NaN"),
		("-9007199254740994", "-0", "NaN"),
		("-9007199254740994", "2", "-0"),
		("-9007199254740994", "-3", "-1"),
		("-9007199254740994", "0.5", "-0"),
		("-9007199254740994", "9007199254740992", "-2"),
		("-9007199254740994", "Infinity", "-9007199254740994"),
		("-9007199254740994", "NaN", "NaN"),
		("1e+300", "0", "NaN"),
		("1e+300", "-0", "NaN"),
		("1e+300", "2", "0"),
		("1e+300", "-3", "0"),
		("1e+300", "0.5", "0"),
		("1e+300", "9007199254740992", "0"),
		("1e+300", "Infinity", "1e+300"),
		("1e+300", "NaN", "NaN"),
		("NaN", "0", "NaN"),
		("NaN", "-0", "NaN"),
		("NaN", "2", "NaN"),
		("NaN", "-3", "NaN"),
		("NaN", "0.5", "NaN"),
		("NaN", "9007199254740992", "NaN"),
		("NaN", "Infinity", "NaN"),
		("NaN", "NaN", "NaN"),
		("Infinity", "0", "NaN"),
		("Infinity", "-0", "NaN"),
		("Infinity", "2", "NaN"),
		("Infinity", "-3", "NaN"),
		("Infinity", "0.5", "NaN"),
		("Infinity", "9007199254740992", "NaN"),
		("Infinity", "Infinity", "NaN"),
		("Infinity", "NaN", "NaN"),
		("-Infinity", "0", "NaN"),
		("-Infinity", "-0", "NaN"),
		("-Infinity", "2", "NaN"),
		("-Infinity", "-3", "NaN"),
		("-Infinity", "0.5", "NaN"),
		("-Infinity", "9007199254740992", "NaN"),
		("-Infinity", "Infinity", "NaN"),
		("-Infinity", "NaN", "NaN"),
	];

	/// `[...Array(len).keys()].at(i)` (Node 26).
	const AT: &[(&str, usize, Option<usize>)] = &[
		("NaN", 0, None),
		("-Infinity", 0, None),
		("-6", 0, None),
		("-1.5", 0, None),
		("-0.5", 0, None),
		("0", 0, None),
		("1.5", 0, None),
		("4", 0, None),
		("100000000000000000000", 0, None),
		("Infinity", 0, None),
		("NaN", 1, Some(0)),
		("-Infinity", 1, None),
		("-6", 1, None),
		("-1.5", 1, Some(0)),
		("-0.5", 1, Some(0)),
		("0", 1, Some(0)),
		("1.5", 1, None),
		("4", 1, None),
		("100000000000000000000", 1, None),
		("Infinity", 1, None),
		("NaN", 5, Some(0)),
		("-Infinity", 5, None),
		("-6", 5, None),
		("-1.5", 5, Some(4)),
		("-0.5", 5, Some(0)),
		("0", 5, Some(0)),
		("1.5", 5, Some(1)),
		("4", 5, Some(4)),
		("100000000000000000000", 5, None),
		("Infinity", 5, None),
	];

	/// Range `a.splice(start, count)` removes from `len` items (Node 26).
	const SPLICE: &[(&str, &str, usize, std::ops::Range<usize>)] = &[
		("NaN", "0", 0, 0..0),
		("NaN", "Infinity", 0, 0..0),
		("-Infinity", "0", 0, 0..0),
		("-Infinity", "Infinity", 0, 0..0),
		("-6", "0", 0, 0..0),
		("-6", "Infinity", 0, 0..0),
		("-1.5", "0", 0, 0..0),
		("-1.5", "Infinity", 0, 0..0),
		("-0.5", "0", 0, 0..0),
		("-0.5", "Infinity", 0, 0..0),
		("0", "0", 0, 0..0),
		("0", "Infinity", 0, 0..0),
		("1.5", "0", 0, 0..0),
		("1.5", "Infinity", 0, 0..0),
		("4", "0", 0, 0..0),
		("4", "Infinity", 0, 0..0),
		("100000000000000000000", "0", 0, 0..0),
		("100000000000000000000", "Infinity", 0, 0..0),
		("Infinity", "0", 0, 0..0),
		("Infinity", "Infinity", 0, 0..0),
		("NaN", "NaN", 5, 0..0),
		("NaN", "-Infinity", 5, 0..0),
		("NaN", "-6", 5, 0..0),
		("NaN", "-1.5", 5, 0..0),
		("NaN", "-0.5", 5, 0..0),
		("NaN", "0", 5, 0..0),
		("NaN", "1.5", 5, 0..1),
		("NaN", "4", 5, 0..4),
		("NaN", "100000000000000000000", 5, 0..5),
		("NaN", "Infinity", 5, 0..5),
		("-Infinity", "NaN", 5, 0..0),
		("-Infinity", "-Infinity", 5, 0..0),
		("-Infinity", "-6", 5, 0..0),
		("-Infinity", "-1.5", 5, 0..0),
		("-Infinity", "-0.5", 5, 0..0),
		("-Infinity", "0", 5, 0..0),
		("-Infinity", "1.5", 5, 0..1),
		("-Infinity", "4", 5, 0..4),
		("-Infinity", "100000000000000000000", 5, 0..5),
		("-Infinity", "Infinity", 5, 0..5),
		("-6", "NaN", 5, 0..0),
		("-6", "-Infinity", 5, 0..0),
		("-6", "-6", 5, 0..0),
		("-6", "-1.5", 5, 0..0),
		("-6", "-0.5", 5, 0..0),
		("-6", "0", 5, 0..0),
		("-6", "1.5", 5, 0..1),
		("-6", "4", 5, 0..4),
		("-6", "100000000000000000000", 5, 0..5),
		("-6", "Infinity", 5, 0..5),
		("-1.5", "NaN", 5, 4..4),
		("-1.5", "-Infinity", 5, 4..4),
		("-1.5", "-6", 5, 4..4),
		("-1.5", "-1.5", 5, 4..4),
		("-1.5", "-0.5", 5, 4..4),
		("-1.5", "0", 5, 4..4),
		("-1.5", "1.5", 5, 4..5),
		("-1.5", "4", 5, 4..5),
		("-1.5", "100000000000000000000", 5, 4..5),
		("-1.5", "Infinity", 5, 4..5),
		("-0.5", "NaN", 5, 0..0),
		("-0.5", "-Infinity", 5, 0..0),
		("-0.5", "-6", 5, 0..0),
		("-0.5", "-1.5", 5, 0..0),
		("-0.5", "-0.5", 5, 0..0),
		("-0.5", "0", 5, 0..0),
		("-0.5", "1.5", 5, 0..1),
		("-0.5", "4", 5, 0..4),
		("-0.5", "100000000000000000000", 5, 0..5),
		("-0.5", "Infinity", 5, 0..5),
		("0", "NaN", 5, 0..0),
		("0", "-Infinity", 5, 0..0),
		("0", "-6", 5, 0..0),
		("0", "-1.5", 5, 0..0),
		("0", "-0.5", 5, 0..0),
		("0", "0", 5, 0..0),
		("0", "1.5", 5, 0..1),
		("0", "4", 5, 0..4),
		("0", "100000000000000000000", 5, 0..5),
		("0", "Infinity", 5, 0..5),
		("1.5", "NaN", 5, 1..1),
		("1.5", "-Infinity", 5, 1..1),
		("1.5", "-6", 5, 1..1),
		("1.5", "-1.5", 5, 1..1),
		("1.5", "-0.5", 5, 1..1),
		("1.5", "0", 5, 1..1),
		("1.5", "1.5", 5, 1..2),
		("1.5", "4", 5, 1..5),
		("1.5", "100000000000000000000", 5, 1..5),
		("1.5", "Infinity", 5, 1..5),
		("4", "NaN", 5, 4..4),
		("4", "-Infinity", 5, 4..4),
		("4", "-6", 5, 4..4),
		("4", "-1.5", 5, 4..4),
		("4", "-0.5", 5, 4..4),
		("4", "0", 5, 4..4),
		("4", "1.5", 5, 4..5),
		("4", "4", 5, 4..5),
		("4", "100000000000000000000", 5, 4..5),
		("4", "Infinity", 5, 4..5),
		("100000000000000000000", "NaN", 5, 5..5),
		("100000000000000000000", "-Infinity", 5, 5..5),
		("100000000000000000000", "-6", 5, 5..5),
		("100000000000000000000", "-1.5", 5, 5..5),
		("100000000000000000000", "-0.5", 5, 5..5),
		("100000000000000000000", "0", 5, 5..5),
		("100000000000000000000", "1.5", 5, 5..5),
		("100000000000000000000", "4", 5, 5..5),
		("100000000000000000000", "100000000000000000000", 5, 5..5),
		("100000000000000000000", "Infinity", 5, 5..5),
		("Infinity", "NaN", 5, 5..5),
		("Infinity", "-Infinity", 5, 5..5),
		("Infinity", "-6", 5, 5..5),
		("Infinity", "-1.5", 5, 5..5),
		("Infinity", "-0.5", 5, 5..5),
		("Infinity", "0", 5, 5..5),
		("Infinity", "1.5", 5, 5..5),
		("Infinity", "4", 5, 5..5),
		("Infinity", "100000000000000000000", 5, 5..5),
		("Infinity", "Infinity", 5, 5..5),
	];

	/// Copy count `"a".repeat(len).repeat(count)` emits, or `None` for a
	/// `RangeError` (Node 26; counts past 10^6 are not built, but their
	/// `RangeError` check is real).
	const REPEAT: &[(usize, &str, Option<usize>)] = &[
		(0, "NaN", Some(0)),
		(0, "-Infinity", None),
		(0, "-1", None),
		(0, "-0.5", Some(0)),
		(0, "0", Some(0)),
		(0, "0.9", Some(0)),
		(0, "2.5", Some(0)),
		(0, "100000000000000000000", Some(0)),
		(0, "Infinity", None),
		(0, "536870888", Some(0)),
		(0, "536870889", Some(0)),
		(0, "178956962", Some(0)),
		(0, "178956963", Some(0)),
		(1, "NaN", Some(0)),
		(1, "-Infinity", None),
		(1, "-1", None),
		(1, "-0.5", Some(0)),
		(1, "0", Some(0)),
		(1, "0.9", Some(0)),
		(1, "2.5", Some(2)),
		(1, "100000000000000000000", None),
		(1, "Infinity", None),
		(1, "536870888", Some(536870888)),
		(1, "536870889", None),
		(1, "178956962", Some(178956962)),
		(1, "178956963", Some(178956963)),
		(3, "NaN", Some(0)),
		(3, "-Infinity", None),
		(3, "-1", None),
		(3, "-0.5", Some(0)),
		(3, "0", Some(0)),
		(3, "0.9", Some(0)),
		(3, "2.5", Some(2)),
		(3, "100000000000000000000", None),
		(3, "Infinity", None),
		(3, "536870888", None),
		(3, "536870889", None),
		(3, "178956962", Some(178956962)),
		(3, "178956963", None),
	];

	/// `[]`-assignment `a[x] = 1` makes `x` an array index (grows `length`) (Node 26).
	const ARRAY_INDEX: &[(&str, bool)] = &[
		("0", true),
		("-0", true),
		("1", true),
		("1.5", false),
		("-1", false),
		("4294967294", true),
		("4294967295", false),
		("9007199254740992", false),
		("NaN", false),
		("Infinity", false),
	];

	/// `new TextDecoder().decode(bytes)` (Node 26).
	const DECODE: &[(&[u8], &str)] = &[
		(&[], ""),
		(&[0x61], "a"),
		(&[0xEF, 0xBB, 0xBF, 0x61], "a"),
		(&[0xEF, 0xBB, 0xBF, 0xEF, 0xBB, 0xBF], "\u{feff}"),
		(&[0xEF, 0xBB], "�"),
		(&[0x61, 0xEF, 0xBB, 0xBF], "a\u{feff}"),
		(&[0x61, 0xFF, 0x62], "a�b"),
		(&[0xE2, 0x82], "�"),
		(&[0xED, 0xA0, 0x80], "���"),
		(&[0xF0, 0x9F, 0x98, 0x80], "😀"),
		(&[0xC0, 0x80], "��"),
		(&[0xF0, 0x9F, 0x98], "�"),
	];

	/// `[bytes, expected]` pairs from `buffer@6.0.3`:
	/// `Buffer.from(bytes).toString('utf-8')`.
	const DECODE_BUFFER: &[(&[u8], &str)] = &[
		(&[], ""),
		(&[0x61], "a"),
		(&[0xEF, 0xBB, 0xBF, 0x61], "\u{feff}a"),
		(&[0xEF, 0xBB], "��"),
		(&[0x61, 0xFF, 0x62], "a�b"),
		(&[0xE2, 0x82], "��"),
		(&[0xE1, 0x80, 0x41], "��A"),
		(&[0xED, 0xA0, 0x80], "���"),
		(&[0xF0, 0x9F, 0x98, 0x80], "😀"),
		(&[0xF0, 0x9F, 0x98], "���"),
		(&[0xF0, 0x90, 0x80], "���"),
		(&[0xF0, 0x9F, 0x98, 0x41], "���A"),
		(&[0xC0, 0x80], "��"),
		(&[0xC0, 0xAF], "��"),
		(&[0xE0, 0x80, 0x80], "���"),
		(&[0xF4, 0x90, 0x80, 0x80], "����"),
		(&[0xF5, 0x80], "��"),
		(&[0xF8, 0x88, 0x80, 0x80], "����"),
		(&[0xFF, 0xFE], "��"),
		(&[0x80, 0xBF], "��"),
	];

	/// Deterministic xorshift64 PRNG used by randomized property tests.
	struct Rng(u64);

	impl Rng {
		/// Creates a generator with a fixed non-zero seed.
		fn new() -> Self {
			Self(0x9E37_79B9_7F4A_7C15)
		}

		/// Advances the xorshift64 state and returns the next `u64`.
		fn next(&mut self) -> u64 {
			self.0 ^= self.0 << 13;
			self.0 ^= self.0 >> 7;
			self.0 ^= self.0 << 17;
			self.0
		}

		/// Returns a pseudo-random integer in `0..n`.
		fn below(&mut self, n: u64) -> u64 {
			(self.next() >> 8) % n
		}

		/// Generates a random `f64` biased across raw bit patterns, integers,
		/// quarter-integers, milli-decimals, and exact powers of two.
		fn f64(&mut self) -> f64 {
			let sign = if self.below(2) == 0 { 1.0 } else { -1.0 };
			match self.below(5) {
				0 => f64::from_bits(self.next()),
				1 => sign * self.below(1 << 31) as f64,
				2 => sign * self.below(4_000) as f64 / 4.0,
				3 => sign * self.below(2_000_000) as f64 / 1_000.0,
				_ => sign * exact_exp2(self.below(140) as i32 - 40),
			}
		}

		/// Generates a non-empty digit string of length `1..=max_len` drawn
		/// from `alphabet`.
		fn digits(&mut self, alphabet: &[u8], max_len: u64) -> String {
			let len = 1 + self.below(max_len);
			(0..len)
				.map(|_| alphabet[self.below(alphabet.len() as u64) as usize] as char)
				.collect()
		}
	}

	/// Parses a JavaScript number rendering (`NaN`, `Infinity`, `-Infinity`,
	/// or a decimal float) into an `f64`.
	fn num(s: &str) -> f64 {
		match s {
			"NaN" => f64::NAN,
			"Infinity" => f64::INFINITY,
			"-Infinity" => f64::NEG_INFINITY,
			_ => s.parse().expect("a JS number rendering"),
		}
	}

	/// Returns `true` if `a` and `b` have identical IEEE-754 bits (so `-0.0`
	/// differs from `+0.0`) or are both `NaN`.
	fn same(a: f64, b: f64) -> bool {
		a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan())
	}

	/// Runs `write` against a fresh [`JsString`] buffer and returns it.
	fn text(write: impl FnOnce(&mut JsString)) -> JsString {
		let mut out = JsString::new();
		write(&mut out);
		out
	}

	/// Reference decoder ported from `utf8Slice` in `buffer@6.0.3`, returning
	/// UTF-16 code units. Tests compare [`decode_buffer`] against it.
	fn decode_buffer_ref(bytes: &[u8]) -> Vec<u16> {
		let mut units = Vec::new();
		let mut i = 0;
		while i < bytes.len() {
			let first = u32::from(bytes[i]);
			let mut len = match first {
				0xF0.. => 4,
				0xE0.. => 3,
				0xC0.. => 2,
				_ => 1,
			};
			let mut point = None;
			if let Some(seq) = bytes.get(i..i + len) {
				let cont = |k: usize| u32::from(seq[k]) & 0x3F;
				let valid = seq[1..].iter().all(|&b| b & 0xC0 == 0x80);
				point = match len {
					1 => (first < 0x80).then_some(first),
					2 if valid => Some((first & 0x1F) << 6 | cont(1)).filter(|&p| p > 0x7F),
					3 if valid => Some((first & 0xF) << 12 | cont(1) << 6 | cont(2))
						.filter(|&p| p > 0x7FF && !(0xD800..=0xDFFF).contains(&p)),
					4 if valid => {
						Some((first & 0xF) << 18 | cont(1) << 12 | cont(2) << 6 | cont(3))
							.filter(|&p| p > 0xFFFF && p < 0x11_0000)
					}
					_ => None,
				};
			}
			let point = point.unwrap_or_else(|| {
				// insert `U+FFFD` and advance only 1 byte
				len = 1;
				0xFFFD
			});
			let c = char::from_u32(point).expect("a scalar value");
			units.extend_from_slice(c.encode_utf16(&mut [0; 2]));
			i += len;
		}
		units
	}

	/// Enumerates every string of length `0..=max_len` over [`NUM_SYNTAX`].
	fn short_texts(max_len: usize) -> Vec<String> {
		let mut texts = vec![String::new()];
		let mut frontier = texts.clone();
		for _ in 0..max_len {
			frontier = frontier
				.iter()
				.flat_map(|text| NUM_SYNTAX.iter().map(move |c| format!("{text}{c}")))
				.collect();
			texts.extend(frontier.iter().cloned());
		}
		texts
	}

	/// Reference implementation of ECMAScript `ToInt32`/`ToUint16` modular
	/// reduction for finite numbers whose magnitude is below `2^120`.
	fn modulo_ref(x: f64, modulus: i128) -> i128 {
		if !x.is_finite() || x.abs() >= exact_exp2(120) {
			return 0;
		}
		(x.trunc() as i128).rem_euclid(modulus)
	}

	/// Reference implementation of ECMAScript `Math.round(x)`, handling
	/// non-finite values, integers, `(-0.5, 0)`, and `(0, 0.5)` explicitly.
	fn round_ref(x: f64) -> f64 {
		if !x.is_finite() || x.fract() == 0.0 {
			x
		} else if (0.0..0.5).contains(&x) {
			0.0
		} else if (-0.5..0.0).contains(&x) {
			-0.0
		} else {
			// `x.fract() != 0` implies `|x| < 2^52`, so `+ 0.5` is exact
			(x + 0.5).floor()
		}
	}

	/// Exhaustively checks [`to_number`], [`parse_float`], and [`parse_int`]
	/// (decimal and hex) on every string of length `<= SHORT_LEN` over
	/// [`NUM_SYNTAX`] against [`SHORT_NUMBERS`].
	#[test]
	fn short_strings_to_number_match_node() {
		let expected: FxHashMap<&str, [&str; 4]> =
			SHORT_NUMBERS.iter().copied().collect();
		let texts = short_texts(SHORT_LEN);
		for text in &texts {
			let s = JsStr::from_str(text);
			let want =
				expected.get(text.as_str()).map_or([f64::NAN; 4], |row| row.map(num));
			let got =
				[to_number(s), parse_float(s), parse_int(s, false), parse_int(s, true)];
			for (i, (got, want)) in got.into_iter().zip(want).enumerate() {
				assert!(same(got, want), "{text:?} #{i}: got {got}, want {want}");
			}
		}
		// every length up to `SHORT_LEN` was generated, and every golden seen
		let all: usize = (0..=SHORT_LEN as u32).map(|k| NUM_SYNTAX.len().pow(k)).sum();
		let found =
			texts.iter().filter(|text| expected.contains_key(text.as_str())).count();
		let short =
			SHORT_NUMBERS.iter().filter(|(text, _)| text.chars().count() <= SHORT_LEN);
		assert_eq!((texts.len(), found), (all, short.count()));
	}

	/// Verifies [`to_number`], [`parse_float`], and [`parse_int`] against
	/// hand-picked Node 26 edge cases in [`STRING_NUMBERS`].
	#[test]
	fn strings_to_number_match_node() {
		for &(text, row) in STRING_NUMBERS {
			let s = JsStr::from_str(text);
			let got =
				[to_number(s), parse_float(s), parse_int(s, false), parse_int(s, true)];
			for (i, (got, want)) in got.into_iter().zip(row.map(num)).enumerate() {
				assert!(same(got, want), "{text:?} #{i}: got {got}, want {want}");
			}
		}
	}

	/// Compares [`to_number`] and [`parse_int`] on random base-2, base-8, and
	/// base-16 strings against `u128 as f64`, and checks [`exact_exp2`] at
	/// `2^1023`, overflow, and `2^-1022`.
	#[test]
	fn radix_strings_round_like_u128() {
		let mut rng = Rng::new();
		for _ in 0..ITERATIONS {
			let hex = rng.digits(b"0123456789abcdefABCDEF", 32);
			let want = u128::from_str_radix(&hex, 16).expect("hex") as f64;
			assert!(same(to_number(&JsString::from(format!("0x{hex}"))), want), "0x{hex}");
			assert!(same(parse_int(&JsString::from(hex.as_str()), true), want), "{hex}");
			assert!(same(parse_int(&JsString::from(format!("-0X{hex}")), false), -want));
			let oct = rng.digits(b"01234567", 42);
			let want = u128::from_str_radix(&oct, 8).expect("octal") as f64;
			assert!(same(to_number(&JsString::from(format!("0o{oct}"))), want), "0o{oct}");
			let bin = rng.digits(b"01", 128);
			let want = u128::from_str_radix(&bin, 2).expect("binary") as f64;
			assert!(same(to_number(&JsString::from(format!("0B{bin}"))), want), "0b{bin}");
		}
		// past 1087 bits the scale `2^extra` itself overflows; 2^1023 still fits
		let huge = format!("0x1{}", "0".repeat(300));
		assert_eq!(to_number(&JsString::from(huge.as_str())), f64::INFINITY);
		let max_pow = format!("0x8{}", "0".repeat(255));
		assert!(same(to_number(&JsString::from(max_pow.as_str())), exact_exp2(1023)));
		assert!(same(exact_exp2(-1022), f64::MIN_POSITIVE));
	}

	/// Verifies [`push_number`], [`math_round`], and [`push_fixed`] (for 0, 2,
	/// and 20 fraction digits) against Node 26 vectors in [`NUMBER_STRINGS`].
	#[test]
	fn numbers_to_string_match_node() {
		for &(x, [string, rounded, fixed0, fixed2, fixed20]) in NUMBER_STRINGS {
			let x = num(x);
			assert_eq!(text(|out| push_number(out, x)), *string, "String({x})");
			assert!(same(math_round(x), num(rounded)), "Math.round({x})");
			for (digits, want) in [(0.0, fixed0), (2.0, fixed2), (20.0, fixed20)] {
				let got = text(|out| push_fixed(out, x, digits).expect("valid digits"));
				assert_eq!(got, *want, "{x}.toFixed({digits})");
			}
		}
	}

	/// Verifies [`push_fixed`] rounding and `RangeError` bounds against
	/// [`FIXED_DIGITS`].
	#[test]
	fn fixed_digits_match_node() {
		for &(x, digits, expected) in FIXED_DIGITS {
			let (x, digits) = (num(x), num(digits));
			let mut out = JsString::new();
			let got = push_fixed(&mut out, x, digits).map(|()| out);
			assert_eq!(got, expected.map(JsString::from), "{x}.toFixed({digits})");
		}
	}

	/// Verifies [`push_number`] and [`is_plain_num`] on random `f64` values
	/// against `ryu_js`.
	#[test]
	fn push_number_matches_ryu() {
		let mut rng = Rng::new();
		for _ in 0..ITERATIONS {
			let x = rng.f64();
			let got = text(|out| push_number(out, x));
			assert_eq!(got, *ryu_js::Buffer::new().format(x), "{x:e}");
			let plain = !x.is_nan() && !got.contains("e");
			assert_eq!(is_plain_num(x), plain, "{x:e}");
		}
	}

	/// Verifies [`push_hex`] against [`HEX_STRINGS`] and against `u128` hex
	/// formatting for random integer `f64` values below `2^128`.
	#[test]
	fn hex_matches_node_and_u128() {
		for &(x, expected) in HEX_STRINGS {
			let x = num(x);
			assert_eq!(text(|out| push_hex(out, x)), *expected, "{x}.toString(16)");
		}
		let mut rng = Rng::new();
		// `NaN` and integers past 2^128 drop out
		let ints = (0..ITERATIONS)
			.map(|_| rng.f64().trunc())
			.filter(|x| x.abs() < exact_exp2(128));
		for x in ints {
			let sign = if x < 0.0 { "-" } else { "" };
			let want = format!("{sign}{:x}", x.abs() as u128);
			assert_eq!(text(|out| push_hex(out, x)), *want.as_str(), "{x:e}");
		}
	}

	/// Verifies [`math_pow`] and [`math_rem`] against Node 26 edge cases in
	/// [`POW`] and [`REM`].
	#[test]
	fn math_matches_node() {
		for &(x, y, expected) in POW {
			let (x, y) = (num(x), num(y));
			// Miri perturbs `powf` (its precision is unspecified); allow 1e-12
			let (got, want) = (math_pow(x, y), num(expected));
			let close = (got - want).abs() <= want.abs() * 1e-12;
			assert!(same(got, want) | (cfg!(miri) & close), "{x} ** {y}: {got}");
		}
		for &(x, y, expected) in REM {
			let (x, y) = (num(x), num(y));
			assert!(same(math_rem(x, y), num(expected)), "{x} % {y}");
		}
	}

	/// Compares [`math_rem`] against Rust `%` and [`math_round`] against
	/// [`round_ref`] on random `f64` values.
	#[test]
	fn math_matches_reference() {
		let mut rng = Rng::new();
		for _ in 0..ITERATIONS {
			let (x, y) = (rng.f64(), rng.f64());
			assert!(same(math_rem(x, y), x % y), "{x:e} % {y:e}");
			let small = rng.below(20) as f64 - 10.0;
			assert!(same(math_rem(x, small), x % small), "{x:e} % {small}");
			assert!(same(math_round(x), round_ref(x)), "Math.round({x:e})");
		}
	}

	/// Compares [`to_int32`], [`to_uint16`], [`to_int_or_inf`], and
	/// [`to_boolean`] against [`modulo_ref`] and direct definitions on edge
	/// cases and random `f64` values.
	#[test]
	fn integer_conversions_match_reference() {
		let mut rng = Rng::new();
		let edges = [
			0.0,
			-0.0,
			f64::NAN,
			f64::INFINITY,
			f64::NEG_INFINITY,
			exact_exp2(31),
			exact_exp2(32) + 5.0,
		];
		let random: Vec<f64> = (0..ITERATIONS).map(|_| rng.f64()).collect();
		for x in edges.into_iter().chain(random) {
			assert_eq!(
				i128::from(to_int32(x) as u32),
				modulo_ref(x, 1 << 32),
				"ToInt32({x:e})"
			);
			assert_eq!(
				i128::from(to_uint16(x)),
				modulo_ref(x, 1 << 16),
				"ToUint16({x:e})"
			);
			let integer = if x.is_nan() { 0.0 } else { x.trunc() };
			assert_eq!(to_int_or_inf(x), integer, "ToIntegerOrInfinity({x:e})");
			assert_eq!(to_boolean(x), x != 0.0 && !x.is_nan(), "ToBoolean({x:e})");
		}
	}

	/// Verifies [`rel_index`], [`splice_range`], [`repeat_count`], and
	/// [`is_array_index`] against [`AT`], [`SPLICE`], [`REPEAT`], and
	/// [`ARRAY_INDEX`].
	#[test]
	fn indices_match_node() {
		for &(i, len, expected) in AT {
			assert_eq!(rel_index(num(i), len), expected, "at({i}) of {len}");
		}
		for &(start, count, len, ref expected) in SPLICE {
			let got = splice_range(num(start), num(count), len);
			assert_eq!(got, *expected, "splice({start}, {count}) of {len}");
		}
		for &(len, count, expected) in REPEAT {
			let s = JsString::from("a".repeat(len).as_str());
			assert_eq!(repeat_count(&s, num(count)), expected, "repeat({count}) of {len}");
		}
		for &(x, expected) in ARRAY_INDEX {
			assert_eq!(is_array_index(num(x)), expected, "{x}");
		}
	}

	/// Exhaustively verifies [`is_whitespace`], [`is_line_terminator`], and
	/// [`is_ascii_whitespace`] over all `u16` code units and ASCII bytes.
	#[test]
	fn character_classes_match_spec() {
		let units = (0..=u16::MAX)
			.step_by(UNIT_STEP)
			.chain(JS_WHITESPACE.iter().copied())
			.chain([0x0085]);
		for unit in units {
			assert_eq!(is_whitespace(unit), JS_WHITESPACE.contains(&unit), "{unit:#x}");
			let terminator = matches!(unit, 0x0A | 0x0D | 0x2028 | 0x2029);
			assert_eq!(is_line_terminator(unit), terminator, "{unit:#x}");
		}
		for b in 0..0x80u8 {
			assert_eq!(is_ascii_whitespace(b), is_whitespace(u16::from(b)), "{b:#x}");
		}
	}

	/// Verifies [`decode_text`] (including BOM stripping and invalid-UTF-8
	/// replacement) against [`DECODE`].
	#[test]
	fn decode_matches_node() {
		for &(bytes, expected) in DECODE {
			assert_eq!(text(|out| decode_text(out, bytes)), *expected, "{bytes:x?}");
		}
	}

	/// Verifies [`decode_buffer`] and [`decode_buffer_ref`] against
	/// [`DECODE_BUFFER`], then compares them on random byte strings biased
	/// toward lead, continuation, and boundary bytes.
	#[test]
	fn decode_buffer_matches_polyfill() {
		for &(bytes, expected) in DECODE_BUFFER {
			let expected = JsString::from(expected);
			assert_eq!(text(|out| decode_buffer(out, bytes)), expected, "{bytes:x?}");
			assert!(
				decode_buffer_ref(bytes).into_iter().eq(expected.code_units()),
				"{bytes:x?}"
			);
		}
		const POOL: &[u8] = &[
			0x00, 0x41, 0x7F, 0x80, 0x8F, 0x90, 0x9F, 0xA0, 0xBF, 0xC0, 0xC1, 0xC2, 0xDF,
			0xE0, 0xE1, 0xED, 0xEE, 0xEF, 0xF0, 0xF1, 0xF4, 0xF5, 0xF8, 0xFF,
		];
		let mut rng = Rng::new();
		for _ in 0..ITERATIONS {
			let len = rng.below(13) as usize;
			let bytes: Vec<u8> = (0..len)
				.map(|_| match rng.below(4) {
					0 => rng.next() as u8,
					_ => POOL[rng.below(POOL.len() as u64) as usize],
				})
				.collect();
			let got = text(|out| decode_buffer(out, &bytes));
			assert!(got.code_units().eq(decode_buffer_ref(&bytes)), "{bytes:x?}");
		}
	}
}
