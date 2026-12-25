//! JavaScript UTF-16 strings stored in WTF-8.
//!
//! JavaScript strings are sequences of 16-bit UTF-16 code units, which may contain
//! unpaired surrogates (`0xD800..=0xDFFF`). Rust's [`str`] requires valid UTF-8 and
//! cannot store unpaired surrogates directly.
//!
//! This module stores strings in [WTF-8](https://wtf-8.codeberg.page/), a strict
//! superset of UTF-8 that also encodes lone surrogates as 3-byte
//! sequences:
//! - Valid Unicode scalar values (`U+0000..=U+D7FF`, `U+E000..=U+10FFFF`):
//!   identical to standard 1–4 byte UTF-8.
//! - Lone surrogates (`0xD800..=0xDFFF`): 3 bytes (`0xED 0xA0..=0xBF 0x80..=0xBF`).
//! - Adjacent lead + trail surrogates are never stored separately; concatenating or
//!   editing merges them into a single 4-byte supplementary code point.
//!
//! # Key properties
//!
//! - **Zero-copy UTF-8 interoperability**: Every valid UTF-8 [`str`] (including
//!   supplementary characters) is already valid WTF-8. [`JsStr::from_str`] and
//!   `From<String>` perform no allocation or re-encoding.
//! - **JavaScript ordering**: [`Ord`] matches JavaScript UTF-16 code-unit comparison
//!   (`U+FFFF > "😀"`), comparing raw bytes on the fast path and falling back to code
//!   units only across `0xED..0xF0` vs `>= 0xF0`.
//! - **Byte offsets vs. code-unit indices**: Lengths (`len`), slice ranges, and
//!   UTF-8 search offsets (`find`, `rfind`) are in **WTF-8 bytes**. JavaScript
//!   index methods (`len_code_units`, `code_unit_at`, `code_point_at`) use
//!   **UTF-16 code-unit indices**.
//! - **Code-point boundaries**: Slicing is valid only at WTF-8 code-point
//!   boundaries (or at `len`).
//!
//! # Main types
//!
//! - [`JsStr`]: Borrowed WTF-8 string slice (analogous to [`str`]).
//! - [`JsString`]: Owned, growable WTF-8 string (analogous to [`String`]).
//! - [`CodePoint`]: A Unicode code point (`0..=0x10FFFF`), including surrogates.
//! - [`CodePoints`] / [`CodeUnits`]: Iterators over code points and UTF-16 code
//!   units.
//! - [`JsSplit`]: Iterator over substrings returned by [`JsStr::split`].
//! - [`Replacer`]: Pre-indexed match table for repeated `replaceAll`
//!   substitutions.

use std::borrow::{Borrow, Cow};
use std::cmp::Ordering;
use std::hash::{Hash, Hasher};
use std::ops::{Deref, Index, Range, RangeFrom, RangeTo};

/// A borrowed slice of a JavaScript (UTF-16) string encoded in WTF-8.
///
/// Every valid UTF-8 [`str`] is already valid WTF-8 and can be borrowed via
/// [`JsStr::from_str`] with no copying. Lone surrogates (`0xD800..=0xDFFF`) are
/// stored as 3-byte sequences, while paired surrogates are stored as standard
/// 4-byte UTF-8.
///
/// Lengths ([`len`](Self::len)), search offsets ([`find`](Self::find),
/// [`rfind`](Self::rfind)), and slice ranges are measured in **WTF-8 bytes**,
/// not UTF-16 code units. Use [`len_code_units`](Self::len_code_units) for the
/// UTF-16 code-unit count (JavaScript `s.length`).
///
/// The owned counterpart is [`JsString`].
#[repr(transparent)]
#[derive(PartialEq, Eq)]
pub struct JsStr([u8]);

/// Compares raw WTF-8 bytes directly against UTF-8 bytes.
///
/// Because UTF-8 is a subset of WTF-8, this matches string equality for all
/// UTF-8 inputs (including supplementary characters). Strings with lone
/// surrogates always return `false`.
impl PartialEq<str> for JsStr {
	#[inline]
	fn eq(&self, other: &str) -> bool {
		self.0 == *other.as_bytes()
	}
}

/// Symmetric equality comparison between [`str`] and [`JsStr`].
impl PartialEq<JsStr> for str {
	#[inline]
	fn eq(&self, other: &JsStr) -> bool {
		*other == *self
	}
}

/// Lexicographical comparison matching JavaScript UTF-16 code-unit order.
impl PartialOrd for JsStr {
	#[inline]
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}

/// Lexicographical comparison matching JavaScript UTF-16 code-unit order.
///
/// Compares raw bytes on the fast path and falls back to UTF-16 code units only
/// when the first differing lead bytes fall in `0xED..0xF0` vs `>= 0xF0` (where
/// UTF-8 order differs from UTF-16 order, e.g. `U+FFFF > "😀"`).
impl Ord for JsStr {
	fn cmp(&self, other: &Self) -> Ordering {
		let a = &self.0;
		let b = &other.0;
		let len = a.len().min(b.len());
		let at = 'found: {
			let mut at = 0;
			let (words, _) = a[..len].as_chunks::<8>(); // SWAR
			for (x, y) in words.iter().zip(b[..len].as_chunks::<8>().0) {
				let diff = u64::from_le_bytes(*x) ^ u64::from_le_bytes(*y);
				if diff != 0 {
					break 'found at + diff.trailing_zeros() as usize / 8;
				}
				at += 8;
			}
			match a[at..len].iter().zip(&b[at..len]).position(|(x, y)| x != y) {
				Some(offset) => at + offset,
				None => return a.len().cmp(&b.len()),
			}
		};
		let x = a[at];
		let y = b[at];
		let max = x.max(y);
		let min = x.min(y);
		if (0xED..0xF0).contains(&min) && max >= 0xF0 {
			// SAFETY: `min >= 0xED` -> lead bytes, never continuation.
			let a = unsafe { self.get_unchecked(at..a.len()) };
			let b = unsafe { other.get_unchecked(at..b.len()) };
			return a.code_units().cmp(b.code_units());
		}
		x.cmp(&y)
	}
}

/// Hashes the WTF-8 bytes with a `0xFE` terminator (matching [`str`]'s prefix
/// collision avoidance).
impl Hash for JsStr {
	#[inline]
	fn hash<H: Hasher>(&self, state: &mut H) {
		state.write(&self.0);
		state.write_u8(0xFE); // `0xFE` never in WTF-8
	}
}

/// Slices a [`JsStr`] by a WTF-8 byte range (`start..end`).
///
/// # Panics
///
/// Panics if `range.start > range.end`, `range.end > self.len()`, or either
/// bound is not on a code-point boundary.
impl Index<Range<usize>> for JsStr {
	type Output = JsStr;

	#[inline]
	#[track_caller]
	fn index(&self, range: Range<usize>) -> &JsStr {
		self.check_range(range)
	}
}

/// Slices a [`JsStr`] from a WTF-8 byte offset to the end (`start..`).
///
/// # Panics
///
/// Panics if `range.start > self.len()` or `range.start` is not on a code-point
/// boundary.
impl Index<RangeFrom<usize>> for JsStr {
	type Output = JsStr;

	#[inline]
	#[track_caller]
	fn index(&self, range: RangeFrom<usize>) -> &JsStr {
		self.check_range(range.start..self.len())
	}
}

/// Slices a [`JsStr`] from the start to a WTF-8 byte offset (`..end`).
///
/// # Panics
///
/// Panics if `range.end > self.len()` or `range.end` is not on a code-point
/// boundary.
impl Index<RangeTo<usize>> for JsStr {
	type Output = JsStr;

	#[inline]
	#[track_caller]
	fn index(&self, range: RangeTo<usize>) -> &JsStr {
		self.check_range(0..range.end)
	}
}

/// Borrows any UTF-8 [`str`] as a [`JsStr`] without allocating.
impl AsRef<JsStr> for str {
	#[inline]
	fn as_ref(&self) -> &JsStr {
		JsStr::from_str(self)
	}
}

/// Borrows any UTF-8 [`String`] as a [`JsStr`] without allocating.
impl AsRef<JsStr> for String {
	#[inline]
	fn as_ref(&self) -> &JsStr {
		JsStr::from_str(self)
	}
}

/// Identity borrow of a [`JsStr`].
impl AsRef<JsStr> for JsStr {
	#[inline]
	fn as_ref(&self) -> &JsStr {
		self
	}
}

/// Borrows an owned [`JsString`] as a [`JsStr`].
impl AsRef<JsStr> for JsString {
	#[inline]
	fn as_ref(&self) -> &JsStr {
		self
	}
}

/// Borrows the underlying WTF-8 bytes of a [`JsStr`].
impl AsRef<[u8]> for JsStr {
	#[inline]
	fn as_ref(&self) -> &[u8] {
		&self.0
	}
}

/// Borrows the underlying WTF-8 bytes of a [`JsString`].
impl AsRef<[u8]> for JsString {
	#[inline]
	fn as_ref(&self) -> &[u8] {
		&self.0
	}
}

/// Borrows a [`JsString`] as a [`JsStr`] for map lookups and generic APIs.
impl Borrow<JsStr> for JsString {
	#[inline]
	fn borrow(&self) -> &JsStr {
		self
	}
}

/// Creates an owned [`JsString`] by cloning the bytes of a [`JsStr`].
impl ToOwned for JsStr {
	type Owned = JsString;

	#[inline]
	fn to_owned(&self) -> JsString {
		JsString(self.0.to_vec())
	}
}

/// Formats a [`JsStr`] as UTF-8, replacing lone surrogates with `U+FFFD`.
impl std::fmt::Display for JsStr {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(&self.to_string_lossy())
	}
}

/// Formats a [`JsStr`] as a quoted debug string.
///
/// Valid Unicode scalar values are escaped with [`char::escape_debug`]. Lone
/// surrogates are printed as `\u{xxxx}` using lowercase hexadecimal.
impl std::fmt::Debug for JsStr {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("\"")?;
		for point in self.code_points() {
			match point.to_char() {
				Some(c) => write!(f, "{}", c.escape_debug())?,
				None => write!(f, "\\u{{{:x}}}", point.to_u32())?,
			}
		}
		f.write_str("\"")
	}
}

impl JsStr {
	/// Borrows a UTF-8 `&str` as a [`JsStr`] without allocating or copying.
	pub const fn from_str(s: &str) -> &Self {
		// SAFETY: UTF-8 is WTF-8.
		unsafe { Self::from_bytes_unchecked(s.as_bytes()) }
	}

	/// Reinterprets a WTF-8 byte slice as a [`JsStr`] without validation.
	///
	/// # Safety
	///
	/// `bytes` must be valid WTF-8 (well-formed generalized UTF-8 with no
	/// adjacent lead + trail surrogate pair).
	pub const unsafe fn from_bytes_unchecked(bytes: &[u8]) -> &Self {
		// SAFETY: `#[repr(transparent)]` over `[u8]`.
		unsafe { &*(bytes as *const [u8] as *const Self) }
	}

	/// Borrows this string as a UTF-8 `&str` if it contains no lone surrogates.
	///
	/// Returns `Some` for any well-formed UTF-8 string (including supplementary
	/// characters), and `None` if any lone surrogate (`0xD800..=0xDFFF`) is
	/// present.
	pub fn as_str(&self) -> Option<&str> {
		let surro = match memchr::memchr(0xED, &self.0) {
			None => false,
			// surrogate: `0xED` + `0xA0..=0xBF`
			Some(at) => {
				let rest = &self.0[at..];
				let mask = |lead| 0u8.wrapping_sub(u8::from(lead == 0xED));
				rest
					.iter()
					.zip(&rest[1..])
					.fold(0, |any, (&lead, &next)| any | (mask(lead) & next))
					& 0x20 != 0
			}
		};
		// SAFETY: no surrogates -> UTF-8.
		(!surro).then(|| unsafe { std::str::from_utf8_unchecked(&self.0) })
	}

	/// Returns the underlying WTF-8 byte slice.
	pub fn as_bytes(&self) -> &[u8] {
		&self.0
	}

	/// Converts this string to UTF-8, replacing lone surrogates with `U+FFFD`.
	///
	/// Borrows `self` directly without allocating when it is already valid UTF-8.
	pub fn to_string_lossy(&self) -> Cow<'_, str> {
		if let Some(s) = self.as_str() {
			return Cow::Borrowed(s);
		}
		let mut bytes = self.0.to_vec();
		let mut at = 0;
		while let Some((found, _)) = self.next_surrogate(at) {
			at = found + 3; // both are 3 bytes
			bytes[found..at].copy_from_slice("\u{FFFD}".as_bytes());
		}
		// SAFETY: no surrogates -> UTF-8.
		Cow::Owned(unsafe { String::from_utf8_unchecked(bytes) })
	}

	/// Encodes this string as a newly allocated UTF-16 `Vec<u16>`.
	pub fn to_utf16(&self) -> Vec<u16> {
		self.code_units().collect()
	}

	/// Returns `true` if this string has length 0.
	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}

	/// Returns the length in WTF-8 bytes (not UTF-16 code units).
	///
	/// Use [`len_code_units`](Self::len_code_units) for the UTF-16 code-unit
	/// count matching JavaScript `s.length`.
	pub fn len(&self) -> usize {
		self.0.len()
	}

	/// Returns the length in UTF-16 code units, matching JavaScript `s.length`.
	///
	/// Runs in `O(self.len())` time using 8-byte SWAR counting:
	/// `bytes - continuation_bytes + 4_byte_leads`.
	pub fn len_code_units(&self) -> usize {
		let (words, tail) = self.0.as_chunks::<8>(); // SWAR
		let mut conts = 0;
		let mut quads = 0;
		for &word in words {
			let w = u64::from_le_bytes(word);
			conts += (w & !(w << 1) & 0x8080808080808080).count_ones() as usize;
			quads +=
				(w & w << 1 & w << 2 & w << 3 & 0x8080808080808080).count_ones() as usize;
		}
		for &b in tail {
			conts += usize::from(b & 0xC0 == 0x80);
			quads += usize::from(b >= 0xF0);
		}
		self.len() - conts + quads
	}

	/// Returns an iterator over the UTF-16 code units (`u16`) of this string.
	///
	/// Supplementary code points yield two `u16` values (lead then trail
	/// surrogate); lone surrogates are yielded as-is.
	pub fn code_units(&self) -> CodeUnits<'_> {
		CodeUnits { code_points: self.code_points(), low: 0 }
	}

	/// Returns a double-ended iterator over the [`CodePoint`]s of this string,
	/// matching JavaScript `[...s]`.
	pub fn code_points(&self) -> CodePoints<'_> {
		CodePoints { bytes: self.0.iter() }
	}

	/// Returns the subslice for WTF-8 byte `range`, or `None` if `range` is out
	/// of bounds, inverted, or not on code-point boundaries.
	pub fn get(&self, range: Range<usize>) -> Option<&Self> {
		let valid = range.start <= range.end
			&& range.end <= self.len()
			&& self.0.get(range.start).is_none_or(|&b| !(b & 0xC0 == 0x80))
			&& self.0.get(range.end).is_none_or(|&b| !(b & 0xC0 == 0x80));
		// SAFETY: on code point boundaries.
		valid.then(|| unsafe { Self::from_bytes_unchecked(&self.0[range]) })
	}

	/// Returns the subslice for WTF-8 byte `range` without bounds or boundary
	/// checks.
	///
	/// # Safety
	///
	/// `range` must satisfy `range.start <= range.end <= self.len()`, and both
	/// endpoints must lie on code-point boundaries.
	#[inline]
	pub unsafe fn get_unchecked(&self, range: Range<usize>) -> &Self {
		debug_assert!(self.get(range.clone()).is_some(), "invalid slice range");
		// SAFETY: caller guarantees bounds + code point boundaries.
		unsafe { Self::from_bytes_unchecked(self.0.get_unchecked(range)) }
	}

	/// Returns `true` if byte offset `at` lies on a WTF-8 code-point boundary
	/// (analogous to [`str::is_char_boundary`]).
	pub fn is_code_point_boundary(&self, at: usize) -> bool {
		at <= self.len() && self.0.get(at).is_none_or(|&b| !(b & 0xC0 == 0x80))
	}

	/// Finds the largest WTF-8 code-point boundary `<= at` (analogous to
	/// [`str::floor_char_boundary`]).
	pub fn floor_code_point_boundary(&self, at: usize) -> usize {
		if at >= self.len() {
			return self.len();
		}
		let mut at = at;
		while self.0[at] & 0xC0 == 0x80 {
			at -= 1;
		}
		at
	}

	/// Returns `true` if this string contains no lone surrogates, matching
	/// JavaScript `s.isWellFormed()`.
	pub fn is_well_formed(&self) -> bool {
		self.as_str().is_some()
	}

	/// Replaces every lone surrogate with `U+FFFD`, matching JavaScript
	/// `s.toWellFormed()`. Borrows `self` when already well-formed.
	pub fn to_well_formed(&self) -> Cow<'_, Self> {
		match self.to_string_lossy() {
			Cow::Borrowed(s) => Cow::Borrowed(Self::from_str(s)),
			Cow::Owned(s) => Cow::Owned(JsString(s.into_bytes())),
		}
	}

	/// Returns the Unicode lowercase equivalent, preserving lone surrogates.
	pub fn to_lowercase(&self) -> JsString {
		let mut out = JsString::new();
		self.push_lowercase(&mut out);
		out
	}

	/// Returns the Unicode uppercase equivalent, preserving lone surrogates.
	pub fn to_uppercase(&self) -> JsString {
		let mut out = JsString::new();
		self.push_uppercase(&mut out);
		out
	}

	/// Appends the Unicode lowercase equivalent of `self` to `out`.
	pub(crate) fn push_lowercase(&self, out: &mut JsString) {
		self.push_case(out, str::to_lowercase, u8::to_ascii_lowercase);
	}

	/// Appends the Unicode uppercase equivalent of `self` to `out`.
	pub(crate) fn push_uppercase(&self, out: &mut JsString) {
		self.push_case(out, str::to_uppercase, u8::to_ascii_uppercase);
	}

	/// Shared ASCII fast path + UTF-8 chunk case mapper, preserving lone surrogates.
	fn push_case(
		&self,
		out: &mut JsString,
		map: fn(&str) -> String,
		ascii: fn(&u8) -> u8,
	) {
		out.reserve(self.len());
		if self.0.is_ascii() {
			out.0.extend(self.0.iter().map(ascii));
			return;
		}
		let mut at = 0;
		while let Some((found, unit)) = self.next_surrogate(at) {
			if found > at {
				// SAFETY: no surrogates in `at..found` -> UTF-8.
				let run = unsafe { std::str::from_utf8_unchecked(&self.0[at..found]) };
				out.push_utf8(&map(run));
			}
			out.push_code_unit(unit);
			at = found + 3;
		}
		if at < self.len() {
			// SAFETY: no surrogates in `at..` -> UTF-8.
			let tail = unsafe { std::str::from_utf8_unchecked(&self.0[at..]) };
			out.push_utf8(&map(tail));
		}
	}

	/// Removes leading and trailing ECMAScript whitespace (`WhiteSpace` and
	/// `LineTerminator`), matching JavaScript `s.trim()`.
	pub fn trim(&self) -> &Self {
		self.trim_start().trim_end()
	}

	/// Removes leading ECMAScript whitespace, matching JavaScript
	/// `s.trimStart()`.
	pub fn trim_start(&self) -> &Self {
		let mut points = self.code_points();
		let mut rest = points.bytes.as_slice();
		while points.next().is_some_and(CodePoint::is_js_whitespace) {
			rest = points.bytes.as_slice();
		}
		// SAFETY: `rest` starts on code point boundary.
		unsafe { self.get_unchecked(self.len() - rest.len()..self.len()) }
	}

	/// Removes trailing ECMAScript whitespace, matching JavaScript `s.trimEnd()`.
	pub fn trim_end(&self) -> &Self {
		let mut points = self.code_points();
		let mut rest = points.bytes.as_slice();
		while points.next_back().is_some_and(CodePoint::is_js_whitespace) {
			rest = points.bytes.as_slice();
		}
		// SAFETY: `rest` ends on code point boundary.
		unsafe { self.get_unchecked(0..rest.len()) }
	}

	/// Returns the WTF-8 byte range of [`trim`](Self::trim) within `self`.
	pub fn trim_range(&self) -> Range<usize> {
		let rest = self.trim_start();
		let start = self.len() - rest.len();
		start..start + rest.trim_end().len()
	}

	/// Returns the WTF-8 byte offset of the first occurrence of UTF-8 `pat`, or
	/// `None` if not found. An empty `pat` matches at `0`.
	#[inline]
	pub fn find<P: AsRef<str> + ?Sized>(&self, pat: &P) -> Option<usize> {
		let pat = pat.as_ref().as_bytes();
		match pat {
			[] => Some(0),
			[b] => memchr::memchr(*b, &self.0),
			_ => memchr::memmem::find(&self.0, pat),
		}
	}

	/// Returns the WTF-8 byte offset of the last occurrence of UTF-8 `pat`, or
	/// `None` if not found. An empty `pat` matches at `self.len()`.
	#[inline]
	pub fn rfind<P: AsRef<str> + ?Sized>(&self, pat: &P) -> Option<usize> {
		let pat = pat.as_ref().as_bytes();
		match pat {
			[] => Some(self.len()),
			[b] => memchr::memrchr(*b, &self.0),
			_ => memchr::memmem::rfind(&self.0, pat),
		}
	}

	/// Returns the subslice after removing UTF-8 prefix `pat`, or `None`.
	#[inline]
	pub fn strip_prefix<P: AsRef<str> + ?Sized>(&self, pat: &P) -> Option<&Self> {
		let rest = self.0.strip_prefix(pat.as_ref().as_bytes())?;
		// SAFETY: UTF-8 prefix ends on code point boundary.
		Some(unsafe { Self::from_bytes_unchecked(rest) })
	}

	/// Returns the subslice after removing UTF-8 suffix `pat`, or `None`.
	#[inline]
	pub fn strip_suffix<P: AsRef<str> + ?Sized>(&self, pat: &P) -> Option<&Self> {
		let rest = self.0.strip_suffix(pat.as_ref().as_bytes())?;
		// SAFETY: UTF-8 suffix starts on code point boundary.
		Some(unsafe { Self::from_bytes_unchecked(rest) })
	}

	/// Splits at the first occurrence of UTF-8 `pat`, returning `(before, after)`.
	#[inline]
	pub fn split_once<P: AsRef<str> + ?Sized>(&self, pat: &P) -> Option<(&Self, &Self)> {
		let pat = pat.as_ref();
		let at = self.find(pat)?;
		// SAFETY: UTF-8 match is on code point boundaries.
		unsafe {
			Some((
				self.get_unchecked(0..at),
				self.get_unchecked(at + pat.len()..self.len()),
			))
		}
	}

	/// Splits at the last occurrence of UTF-8 `pat`, returning `(before, after)`.
	#[inline]
	pub fn rsplit_once<P: AsRef<str> + ?Sized>(
		&self,
		pat: &P,
	) -> Option<(&Self, &Self)> {
		let pat = pat.as_ref();
		let at = self.rfind(pat)?;
		// SAFETY: UTF-8 match is on code point boundaries.
		unsafe {
			Some((
				self.get_unchecked(0..at),
				self.get_unchecked(at + pat.len()..self.len()),
			))
		}
	}

	/// Returns a zero-copy iterator splitting `self` by UTF-8 `pat`.
	///
	/// An empty `pat` yields each WTF-8 code point (and yields nothing for `""`).
	#[inline]
	pub fn split<'a, P: AsRef<str> + ?Sized>(&'a self, pat: &'a P) -> JsSplit<'a> {
		let pat = pat.as_ref();
		let rest = if pat.is_empty() && self.is_empty() { None } else { Some(self) };
		JsSplit { rest, pat }
	}

	/// Splits `self` by `pat` using JavaScript UTF-16 `s.split(pat)` semantics,
	/// and passes each part to `push` until that returns `None`.
	///
	/// Allocates `Cow::Owned` parts only when splitting inside a 4-byte
	/// supplementary character (empty `pat` or lone-surrogate-edged `pat`).
	pub(crate) fn split_js_into<'a, P: AsRef<JsStr> + ?Sized>(
		&'a self,
		pat: &P,
		mut push: impl FnMut(Cow<'a, Self>) -> Option<()>,
	) -> Option<()> {
		let pat = pat.as_ref();
		if pat.is_empty() {
			let mut at = 0;
			while at < self.len() {
				// SAFETY: `at` is on code point boundary.
				let cp = unsafe { self.get_unchecked(at..self.len()) }
					.code_points()
					.next()
					.expect("at < len");
				match cp.to_surrogate_pair() {
					Some((lead, trail)) => {
						let mut hi = JsString::new();
						let mut lo = JsString::new();
						hi.push_code_unit(lead);
						lo.push_code_unit(trail);
						push(Cow::Owned(hi))?;
						push(Cow::Owned(lo))?;
						at += 4;
					}
					None => {
						let len = cp.len_wtf8();
						// SAFETY: `at..at + len` is one code point.
						push(Cow::Borrowed(unsafe { self.get_unchecked(at..at + len) }))?;
						at += len;
					}
				}
			}
			return Some(());
		}
		if pat.is_aligned_pattern() {
			let mut last = 0;
			for start in memchr::memmem::find_iter(&self.0, &pat.0) {
				// SAFETY: aligned match is on code point boundaries.
				push(Cow::Borrowed(unsafe { self.get_unchecked(last..start) }))?;
				last = start + pat.len();
			}
			// SAFETY: `last` is on code point boundary.
			return push(Cow::Borrowed(unsafe { self.get_unchecked(last..self.len()) }));
		}
		let (units, pat_len, at) = self.find_units(pat);
		let mut last = 0;
		for start in at {
			push(Cow::Owned(JsString::from_utf16(&units[last..start])))?;
			last = start + pat_len;
		}
		push(Cow::Owned(JsString::from_utf16(&units[last..])))
	}

	/// Collects the parts of [`split_js_into`](Self::split_js_into).
	#[cfg(test)]
	fn split_js<'a, P: AsRef<JsStr> + ?Sized>(&'a self, pat: &P) -> Vec<Cow<'a, Self>> {
		let mut parts = Vec::new();
		let whole = self.split_js_into(pat, |part| {
			parts.push(part);
			Some(())
		});
		whole.expect("no part is refused");
		parts
	}

	/// Finds all non-overlapping UTF-16 code-unit matches of `pat` in `self`.
	fn find_units(&self, pat: &Self) -> (Vec<u16>, usize, Vec<usize>) {
		let units = self.to_utf16();
		let needle = pat.to_utf16();
		let at = if needle.is_empty() {
			(0..=units.len()).collect()
		} else {
			let mut at = Vec::new();
			let mut i = 0;
			while i + needle.len() <= units.len() {
				if units[i..].starts_with(&needle) {
					at.push(i);
					i += needle.len();
				} else {
					i += 1;
				}
			}
			at
		};
		(units, needle.len(), at)
	}

	/// Returns `true` if `pat` occurs anywhere in `self` (JavaScript UTF-16
	/// semantics, including lone surrogates matching half of a surrogate pair).
	pub fn contains<P: AsRef<JsStr> + ?Sized>(&self, pat: &P) -> bool {
		let pat = pat.as_ref();
		if pat.is_empty() {
			return true;
		}
		if pat.is_aligned_pattern() {
			return memchr::memmem::find(&self.0, &pat.0).is_some();
		}
		let units = self.to_utf16();
		let pat_units = pat.to_utf16();
		units.windows(pat_units.len()).any(|w| w == pat_units)
	}

	/// Returns `true` if `self` starts with `pat` (JavaScript UTF-16 semantics).
	pub fn starts_with<P: AsRef<JsStr> + ?Sized>(&self, pat: &P) -> bool {
		let pat = pat.as_ref();
		let Some(lead) = pat.last_lead_surrogate() else {
			return self.0.starts_with(&pat.0);
		};
		let Some(rest) = self.0.strip_prefix(&pat.0[..pat.len() - 3]) else {
			return false;
		};
		// SAFETY: `pat[..pat.len() - 3]` ends on code point boundary.
		let rest = unsafe { Self::from_bytes_unchecked(rest) };
		rest.code_units().next() == Some(lead)
	}

	/// Returns `true` if `self` ends with `pat` (JavaScript UTF-16 semantics).
	pub fn ends_with<P: AsRef<JsStr> + ?Sized>(&self, pat: &P) -> bool {
		let pat = pat.as_ref();
		let Some(trail) = pat.first_trail_surrogate() else {
			return self.0.ends_with(&pat.0);
		};
		let Some(rest) = self.0.strip_suffix(&pat.0[3..]) else {
			return false;
		};
		// SAFETY: `pat[3..]` starts on code point boundary.
		let rest = unsafe { Self::from_bytes_unchecked(rest) };
		rest.code_points().next_back().is_some_and(|cp| match cp.to_surrogate_pair() {
			Some((_, t)) => t == trail,
			None => cp.to_u32() == u32::from(trail),
		})
	}

	/// Replaces every non-overlapping occurrence of `from` with `to`, matching
	/// JavaScript `s.replaceAll(from, to)` (including `$$`, `$&`, `` $` ``, and
	/// `$'` escapes in `to`).
	pub fn replace_all<P, R>(&self, from: &P, to: &R) -> JsString
	where
		P: AsRef<JsStr> + ?Sized,
		R: AsRef<JsStr> + ?Sized,
	{
		let mut out = JsString::new();
		self.push_replace_all(&mut out, from.as_ref(), to.as_ref());
		out
	}

	/// Appends the result of [`replace_all`](Self::replace_all) directly to `out`.
	pub(crate) fn push_replace_all<P, R>(&self, out: &mut JsString, from: &P, to: &R)
	where
		P: AsRef<JsStr> + ?Sized,
		R: AsRef<JsStr> + ?Sized,
	{
		let from = from.as_ref();
		let to = to.as_ref();
		if !from.is_empty() && from.is_aligned_pattern() && !to.contains("$") {
			let mut last = 0;
			if from.len() == 1 {
				for start in memchr::memchr_iter(from.0[0], &self.0) {
					// SAFETY: ASCII match is on code point boundaries.
					out.push_str(unsafe { self.get_unchecked(last..start) });
					out.push_str(to);
					last = start + 1;
				}
			} else {
				for start in memchr::memmem::find_iter(&self.0, &from.0) {
					// SAFETY: aligned match is on code point boundaries.
					out.push_str(unsafe { self.get_unchecked(last..start) });
					out.push_str(to);
					last = start + from.len();
				}
			}
			// SAFETY: `last` is on code point boundary.
			out.push_str(unsafe { self.get_unchecked(last..self.len()) });
			return;
		}
		Replacer::new(self, from).push(out, to);
	}

	/// Like [`push_replace_all`](Self::push_replace_all), but stops with `None` once
	/// `out` is longer than `limit`.
	///
	/// Replaces each match as it is found: a long text can hold more matches than
	/// a [`Replacer`] should keep. Matches of an empty or lone-surrogate-edged
	/// `from` are still indexed.
	pub(crate) fn push_replace_within(
		&self,
		out: &mut JsString,
		from: &Self,
		to: &Self,
		limit: usize,
	) -> Option<()> {
		if self.len() <= 256 || from.is_empty() || !from.is_aligned_pattern() {
			return Replacer::new(self, from).push_within(out, to, limit);
		}
		out.reserve(self.len().min(limit));
		let at = memchr::memmem::find_iter(&self.0, &from.0);
		substitute(out, at, from.len(), self.len(), to, limit, |out, range| {
			// SAFETY: aligned matches are on code point boundaries.
			out.push_str(unsafe { self.get_unchecked(range) });
		})
	}

	/// Returns the UTF-16 code unit at code-unit index `pos` as `f64`, matching
	/// JavaScript `s.charCodeAt(pos)`.
	///
	/// Returns `f64::NAN` if `pos` is out of range. `pos` is converted via
	/// JavaScript `ToIntegerOrInfinity` (`NaN` -> `0`). Runs in `O(pos)` time.
	pub fn code_unit_at(&self, pos: f64) -> f64 {
		let Some((_, point, second)) = self.locate_code_unit(pos) else {
			return f64::NAN;
		};
		let unit = match point.to_surrogate_pair() {
			Some((_, trail)) if second => trail,
			Some((lead, _)) => lead,
			None => point.0 as u16,
		};
		f64::from(unit)
	}

	/// Returns the [`CodePoint`] starting at UTF-16 code-unit index `pos`,
	/// matching JavaScript `s.codePointAt(pos)`.
	///
	/// Returns `None` if `pos` is out of range. Pointing at the second unit of a
	/// surrogate pair returns that trail surrogate as a lone [`CodePoint`]. Runs
	/// in `O(pos)` time.
	pub fn code_point_at(&self, pos: f64) -> Option<CodePoint> {
		let (_, point, second) = self.locate_code_unit(pos)?;
		Some(match point.to_surrogate_pair() {
			// JS reads the second unit of a pair as a lone surrogate
			Some((_, trail)) if second => CodePoint::from(trail),
			_ => point,
		})
	}

	/// Returns the single UTF-16 code unit at index `pos`, matching JavaScript
	/// `s.charAt(pos)` (empty string if out of range).
	pub(crate) fn char_at_js(&self, pos: f64) -> Cow<'_, Self> {
		let Some((at, point, second)) = self.locate_code_unit(pos) else {
			return Cow::Borrowed(Self::from_str(""));
		};
		match point.to_surrogate_pair() {
			Some((lead, trail)) => {
				let mut half = JsString::new();
				half.push_code_unit(if second { trail } else { lead });
				Cow::Owned(half)
			}
			None => {
				// SAFETY: `point` starts at `at`.
				Cow::Borrowed(unsafe { self.get_unchecked(at..at + point.len_wtf8()) })
			}
		}
	}

	/// Resolves JS UTF-16 index `pos` to `(byte_offset, code_point, is_second_unit)`.
	fn locate_code_unit(&self, pos: f64) -> Option<(usize, CodePoint, bool)> {
		let pos = super::to_int_or_inf(pos);
		if pos < 0.0 {
			return None;
		}
		// `as` saturates `+inf` to `usize::MAX`: out of range
		let mut left = pos as usize;
		let bytes = &self.0;
		if left < bytes.len() && bytes[..=left].is_ascii() {
			return Some((left, CodePoint(u32::from(bytes[left])), false));
		}
		let mut at = 0;
		let (words, _) = bytes.as_chunks::<8>(); // SWAR
		for &word in words {
			let w = u64::from_le_bytes(word);
			let conts = (w & !(w << 1) & 0x8080808080808080).count_ones();
			let quads = (w & w << 1 & w << 2 & w << 3 & 0x8080808080808080).count_ones();
			let units = (8 - conts + quads) as usize;
			if units > left {
				break;
			}
			left -= units;
			at += 8;
		}
		for (offset, &b) in bytes[at..].iter().enumerate() {
			if b & 0xC0 == 0x80 {
				continue;
			}
			let width = if b >= 0xF0 { 2 } else { 1 };
			if left < width {
				let start = at + offset;
				// SAFETY: `start < self.len()` and `start` is on code point boundary.
				let point = unsafe {
					self
						.get_unchecked(start..self.len())
						.code_points()
						.next()
						.unwrap_unchecked()
				};
				return Some((start, point, left == 1));
			}
			left -= width;
		}
		None
	}

	/// Returns `&self[range]`, or panics via [`slice_error_fail`] if invalid.
	#[track_caller]
	fn check_range(&self, range: Range<usize>) -> &Self {
		match self.get(range.clone()) {
			Some(s) => s,
			None => slice_error_fail(self, range),
		}
	}

	/// Finds the next lone surrogate at or after `from`, returning
	/// `(byte_offset, u16)`.
	fn next_surrogate(&self, from: usize) -> Option<(usize, u16)> {
		let bytes = &self.0;
		let mut at = from;
		// `0xED` also leads `U+D000..=U+D7FF`
		while let Some(found) = memchr::memchr(0xED, &bytes[at..]) {
			let lead = at + found;
			let b = bytes[lead + 1];
			let c = bytes[lead + 2];
			if b >= 0xA0 {
				return Some((
					lead,
					0xD800 | u16::from(b & 0x3F) << 6 | u16::from(c & 0x3F),
				));
			}
			at = lead + 3;
		}
		None
	}

	/// Returns `true` if `self` cannot split a 4-byte code point when matched as bytes.
	#[inline]
	fn is_aligned_pattern(&self) -> bool {
		self.first_trail_surrogate().is_none() && self.last_lead_surrogate().is_none()
	}

	/// Returns the leading trail surrogate (`0xDC00..=0xDFFF`) of `self`, if any.
	#[inline]
	fn first_trail_surrogate(&self) -> Option<u16> {
		match self.0 {
			[0xED, b @ 0xB0..=0xBF, c, ..] => {
				Some(0xD800 | u16::from(b & 0x3F) << 6 | u16::from(c & 0x3F))
			}
			_ => None,
		}
	}

	/// Returns the trailing lead surrogate (`0xD800..=0xDBFF`) of `self`, if any.
	#[inline]
	fn last_lead_surrogate(&self) -> Option<u16> {
		match self.0 {
			[.., 0xED, b @ 0xA0..=0xAF, c] => {
				Some(0xD800 | u16::from(b & 0x3F) << 6 | u16::from(c & 0x3F))
			}
			_ => None,
		}
	}
}

/// Cold panic path for out-of-bounds, inverted, or non-boundary slicing.
#[cold]
#[inline(never)]
#[track_caller]
fn slice_error_fail(s: &JsStr, range: Range<usize>) -> ! {
	let Range { start, end } = range;
	if start > end {
		panic!("slice index starts at {start} but ends at {end}");
	}
	if end > s.len() {
		panic!("byte index {end} is out of bounds of a {}-byte string", s.len());
	}
	panic!(
		"byte index {} is not a code point boundary",
		if s.0.get(start).is_none_or(|&b| !(b & 0xC0 == 0x80)) { end } else { start }
	);
}

/// An owned, growable JavaScript (UTF-16) string encoded in WTF-8.
///
/// The borrowed counterpart is [`JsStr`], to which `JsString` dereferences.
/// Appending or editing automatically merges adjacent lead + trail surrogates
/// into 4-byte supplementary code points to preserve WTF-8 invariants.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct JsString(Vec<u8>);

/// Lexicographical comparison matching JavaScript UTF-16 code-unit order.
impl PartialOrd for JsString {
	#[inline]
	fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
		Some(self.cmp(other))
	}
}

/// Lexicographical comparison matching JavaScript UTF-16 code-unit order.
impl Ord for JsString {
	#[inline]
	fn cmp(&self, other: &Self) -> Ordering {
		(**self).cmp(&**other)
	}
}

/// Delegates hashing to [`JsStr`], preserving the `Borrow<JsStr>` contract.
impl Hash for JsString {
	#[inline]
	fn hash<H: Hasher>(&self, state: &mut H) {
		(**self).hash(state);
	}
}

/// Dereferences a [`JsString`] to its borrowed [`JsStr`] slice.
impl Deref for JsString {
	type Target = JsStr;

	#[inline]
	fn deref(&self) -> &JsStr {
		// SAFETY: `JsString` holds WTF-8.
		unsafe { JsStr::from_bytes_unchecked(&self.0) }
	}
}

/// Clones a UTF-8 `&str` into a new [`JsString`].
impl From<&str> for JsString {
	#[inline]
	fn from(s: &str) -> Self {
		JsStr::from_str(s).to_owned()
	}
}

/// Converts a UTF-8 [`String`] into a [`JsString`] without copying or
/// reallocating (every UTF-8 string is already valid WTF-8).
impl From<String> for JsString {
	#[inline]
	fn from(s: String) -> Self {
		Self(s.into_bytes()) // UTF-8 is WTF-8
	}
}

/// Clones a borrowed [`JsStr`] into a new [`JsString`].
impl From<&JsStr> for JsString {
	#[inline]
	fn from(s: &JsStr) -> Self {
		s.to_owned()
	}
}

/// Extracts or clones a [`JsString`] from a `Cow<JsStr>`.
impl From<Cow<'_, JsStr>> for JsString {
	#[inline]
	fn from(s: Cow<'_, JsStr>) -> Self {
		s.into_owned()
	}
}

/// Compares a [`JsString`] against a UTF-8 [`str`].
impl PartialEq<str> for JsString {
	#[inline]
	fn eq(&self, other: &str) -> bool {
		**self == *other
	}
}

/// Symmetric equality comparison between [`str`] and [`JsString`].
impl PartialEq<JsString> for str {
	#[inline]
	fn eq(&self, other: &JsString) -> bool {
		*self == **other
	}
}

/// Collects UTF-16 code units into a [`JsString`], merging adjacent surrogate
/// pairs.
impl FromIterator<u16> for JsString {
	fn from_iter<I: IntoIterator<Item = u16>>(iter: I) -> Self {
		let mut s = Self::new();
		s.extend(iter);
		s
	}
}

/// Collects Unicode scalar values (`char`) into a [`JsString`].
impl FromIterator<char> for JsString {
	fn from_iter<I: IntoIterator<Item = char>>(iter: I) -> Self {
		let mut s = Self::new();
		s.extend(iter);
		s
	}
}

/// Collects [`CodePoint`]s into a [`JsString`], merging adjacent surrogate pairs.
impl FromIterator<CodePoint> for JsString {
	fn from_iter<I: IntoIterator<Item = CodePoint>>(iter: I) -> Self {
		let mut s = Self::new();
		s.extend(iter);
		s
	}
}

/// Concatenates borrowed [`JsStr`] slices into a [`JsString`].
impl<'a> FromIterator<&'a JsStr> for JsString {
	fn from_iter<I: IntoIterator<Item = &'a JsStr>>(iter: I) -> Self {
		let mut s = Self::new();
		s.extend(iter);
		s
	}
}

/// Appends UTF-16 code units, merging adjacent surrogate pairs.
impl Extend<u16> for JsString {
	fn extend<I: IntoIterator<Item = u16>>(&mut self, iter: I) {
		let iter = iter.into_iter();
		// at least one byte each
		self.reserve(iter.size_hint().0);
		iter.for_each(|item| self.push_code_unit(item));
	}
}

/// Appends Unicode scalar values (`char`).
impl Extend<char> for JsString {
	fn extend<I: IntoIterator<Item = char>>(&mut self, iter: I) {
		let iter = iter.into_iter();
		// at least one byte each
		self.reserve(iter.size_hint().0);
		iter.for_each(|item| self.push_char(item));
	}
}

/// Appends [`CodePoint`]s, merging adjacent surrogate pairs.
impl Extend<CodePoint> for JsString {
	fn extend<I: IntoIterator<Item = CodePoint>>(&mut self, iter: I) {
		let iter = iter.into_iter();
		// at least one byte each
		self.reserve(iter.size_hint().0);
		iter.for_each(|item| self.push_code_point(item));
	}
}

/// Appends borrowed [`JsStr`] slices, merging surrogate seams.
impl<'a> Extend<&'a JsStr> for JsString {
	fn extend<I: IntoIterator<Item = &'a JsStr>>(&mut self, iter: I) {
		iter.into_iter().for_each(|item| self.push_str(item));
	}
}

/// Delegates formatting to [`JsStr`]'s [`Display`](std::fmt::Display).
impl std::fmt::Display for JsString {
	#[inline]
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		std::fmt::Display::fmt(&**self, f)
	}
}

/// Delegates formatting to [`JsStr`]'s [`Debug`](std::fmt::Debug).
impl std::fmt::Debug for JsString {
	#[inline]
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		std::fmt::Debug::fmt(&**self, f)
	}
}

/// Writes UTF-8 text into a [`JsString`].
impl std::fmt::Write for JsString {
	#[inline]
	fn write_str(&mut self, s: &str) -> std::fmt::Result {
		self.push_str(s);
		Ok(())
	}

	#[inline]
	fn write_char(&mut self, c: char) -> std::fmt::Result {
		self.push_char(c);
		Ok(())
	}
}

impl JsString {
	/// Creates a new empty [`JsString`] without allocating.
	#[inline]
	pub const fn new() -> Self {
		Self(Vec::new())
	}

	/// Creates a new empty [`JsString`] with at least `capacity` bytes reserved.
	#[inline]
	pub fn with_capacity(capacity: usize) -> Self {
		Self(Vec::with_capacity(capacity))
	}

	/// Decodes a UTF-16 code-unit slice into a [`JsString`], preserving lone
	/// surrogates and merging surrogate pairs into 4-byte WTF-8.
	pub fn from_utf16(units: &[u16]) -> Self {
		let mut out = Self::with_capacity(units.len());
		out.extend(units.iter().copied());
		out
	}

	/// Returns a mutable reference to the underlying WTF-8 byte buffer.
	///
	/// # Safety
	///
	/// The caller must ensure the buffer remains valid WTF-8 (well-formed
	/// generalized UTF-8 with no adjacent lead + trail surrogate pair) after
	/// mutation.
	#[inline]
	pub unsafe fn as_mut_vec(&mut self) -> &mut Vec<u8> {
		&mut self.0
	}

	/// Reserves capacity for at least `additional` more WTF-8 bytes.
	#[inline]
	pub fn reserve(&mut self, additional: usize) {
		self.0.reserve(additional);
	}

	/// Returns the allocated capacity in bytes.
	#[inline]
	pub fn capacity(&self) -> usize {
		self.0.capacity()
	}

	/// Truncates this string to length 0, keeping its allocated capacity.
	#[inline]
	pub fn clear(&mut self) {
		self.0.clear();
	}

	/// Shortens this string to `new_len` bytes (no-op if `new_len > self.len()`).
	///
	/// # Panics
	///
	/// Panics if `new_len <= self.len()` and `new_len` is not on a code-point
	/// boundary.
	#[inline]
	pub fn truncate(&mut self, new_len: usize) {
		if new_len <= self.len() {
			assert!(self.is_code_point_boundary(new_len));
			self.0.truncate(new_len);
		}
	}

	/// Splits the string at byte offset `at`, returning `[at..]` and keeping
	/// `[..at]` in `self`.
	///
	/// # Panics
	///
	/// Panics if `at` is out of bounds or not on a code-point boundary.
	#[inline]
	pub fn split_off(&mut self, at: usize) -> Self {
		assert!(self.is_code_point_boundary(at));
		Self(self.0.split_off(at))
	}

	/// Replaces byte `range` with `with`, merging any surrogate pair formed at
	/// the left or right seam.
	///
	/// # Panics
	///
	/// Panics if `range` is out of bounds, inverted, or not on code-point
	/// boundaries.
	pub fn replace_range<S: AsRef<JsStr> + ?Sized>(
		&mut self,
		range: Range<usize>,
		with: &S,
	) {
		let _ = self.check_range(range.clone());
		let with = with.as_ref();
		let head_lead = self[..range.start].last_lead_surrogate().is_some();
		let tail_trail = self[range.end..].first_trail_surrogate().is_some();
		let merges = if with.is_empty() {
			head_lead && tail_trail
		} else {
			(head_lead && with.first_trail_surrogate().is_some())
				|| (with.last_lead_surrogate().is_some() && tail_trail)
		};
		if !merges {
			self.0.splice(range, with.0.iter().copied());
			return;
		}
		// rare: merge at left / right / both seams
		let tail = self.0.split_off(range.end);
		self.0.truncate(range.start);
		self.push_str(with);
		// SAFETY: `range.end` is on code point boundary -> WTF-8.
		self.push_str(unsafe { JsStr::from_bytes_unchecked(&tail) });
	}

	/// Appends `s`, merging a trailing lead surrogate in `self` with a leading
	/// trail surrogate in `s` into a single 4-byte code point.
	pub fn push_str<S: AsRef<JsStr> + ?Sized>(&mut self, s: &S) {
		let other = s.as_ref();
		match (self.last_lead_surrogate(), other.first_trail_surrogate()) {
			(Some(lead), Some(trail)) => {
				let rest = &other.0[3..];
				self.0.truncate(self.0.len() - 3);
				self.0.reserve(4 + rest.len());
				self.push_code_point_raw(CodePoint::from_surrogate_pair(lead, trail));
				self.0.extend_from_slice(rest);
			}
			_ => self.0.extend_from_slice(&other.0),
		}
	}

	/// Appends a UTF-8 `&str` directly (skipping the surrogate-seam check).
	#[inline]
	pub fn push_utf8(&mut self, s: &str) {
		// UTF-8 never starts with trail surrogate
		self.0.extend_from_slice(s.as_bytes());
	}

	/// Appends `bytes` as UTF-8, replacing invalid byte sequences with `U+FFFD`.
	pub fn push_utf8_lossy(&mut self, bytes: &[u8]) {
		self.reserve(bytes.len());
		for chunk in bytes.utf8_chunks() {
			self.push_utf8(chunk.valid());
			if !chunk.invalid().is_empty() {
				self.push_char(char::REPLACEMENT_CHARACTER);
			}
		}
	}

	/// Appends a Unicode scalar value (`char`).
	#[inline]
	pub fn push_char(&mut self, c: char) {
		self.push_code_point_raw(CodePoint::from_char(c));
	}

	/// Appends a single UTF-16 code unit, merging with a preceding lone lead
	/// surrogate if `unit` is a trail surrogate.
	#[inline]
	pub fn push_code_unit(&mut self, unit: u16) {
		self.push_code_point(CodePoint::from(unit));
	}

	/// Appends a [`CodePoint`], merging with a preceding lone lead surrogate if
	/// `code_point` is a trail surrogate.
	#[inline]
	pub fn push_code_point(&mut self, mut code_point: CodePoint) {
		if let Some(trail) = code_point.to_trail_surrogate()
			&& let Some(lead) = self.last_lead_surrogate()
		{
			self.0.truncate(self.0.len() - 3);
			code_point = CodePoint::from_surrogate_pair(lead, trail);
		}
		self.push_code_point_raw(code_point);
	}

	/// Encodes `code_point` directly into the buffer without surrogate-seam checks.
	#[inline]
	fn push_code_point_raw(&mut self, code_point: CodePoint) {
		let mut bytes = [0; 4];
		self.0.extend_from_slice(code_point.encode_wtf8(&mut bytes));
	}
}

/// A Unicode code point (`0..=0x10FFFF`), including surrogates (`0xD800..=0xDFFF`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CodePoint(u32);

impl From<char> for CodePoint {
	#[inline]
	fn from(value: char) -> Self {
		Self::from_char(value)
	}
}

impl From<u16> for CodePoint {
	#[inline]
	fn from(unit: u16) -> Self {
		Self(u32::from(unit))
	}
}

impl std::fmt::Debug for CodePoint {
	#[inline]
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "U+{:04X}", self.0)
	}
}

impl CodePoint {
	/// Creates a [`CodePoint`] from a Unicode scalar value (`char`).
	#[inline]
	pub const fn from_char(value: char) -> Self {
		Self(value as u32)
	}

	/// Creates a [`CodePoint`] if `value <= 0x10FFFF`, or returns `None`.
	#[inline]
	pub const fn from_u32(value: u32) -> Option<Self> {
		if value <= 0x10FFFF { Some(Self(value)) } else { None }
	}

	/// Creates a [`CodePoint`] without checking the range.
	///
	/// # Safety
	///
	/// `value` must be `<= 0x10FFFF`.
	#[inline]
	pub const unsafe fn from_u32_unchecked(value: u32) -> Self {
		Self(value)
	}

	/// Combines a lead (`0xD800..=0xDBFF`) and trail (`0xDC00..=0xDFFF`) surrogate.
	#[inline]
	fn from_surrogate_pair(lead: u16, trail: u16) -> Self {
		Self(0x10000 + (u32::from(lead & 0x3FF) << 10 | u32::from(trail & 0x3FF)))
	}

	/// Converts to a `char` if not a surrogate, or returns `None`.
	#[inline]
	pub const fn to_char(self) -> Option<char> {
		match self.0 {
			0xD800..=0xDFFF => None,
			// SAFETY: not surrogate, <= 0x10FFFF.
			valid => Some(unsafe { char::from_u32_unchecked(valid) }),
		}
	}

	/// Converts to a `char`, replacing surrogates with `U+FFFD`.
	#[inline]
	pub const fn to_char_lossy(self) -> char {
		match self.to_char() {
			Some(c) => c,
			None => char::REPLACEMENT_CHARACTER,
		}
	}

	/// Returns the numeric code-point value (`0..=0x10FFFF`).
	#[inline]
	pub const fn to_u32(self) -> u32 {
		self.0
	}

	/// Returns `Some(u16)` if this code point is a lead surrogate
	/// (`0xD800..=0xDBFF`).
	#[inline]
	pub const fn to_lead_surrogate(self) -> Option<u16> {
		match self.0 {
			lead @ 0xD800..=0xDBFF => Some(lead as u16),
			_ => None,
		}
	}

	/// Returns `Some(u16)` if this code point is a trail surrogate
	/// (`0xDC00..=0xDFFF`).
	#[inline]
	pub const fn to_trail_surrogate(self) -> Option<u16> {
		match self.0 {
			trail @ 0xDC00..=0xDFFF => Some(trail as u16),
			_ => None,
		}
	}

	/// Splits a supplementary code point (`>= U+10000`) into `(lead, trail)`.
	#[inline]
	fn to_surrogate_pair(self) -> Option<(u16, u16)> {
		let offset = self.0.checked_sub(0x10000)?;
		Some((0xD800 | (offset >> 10) as u16, 0xDC00 | (offset & 0x3FF) as u16))
	}

	/// Returns `true` if `self` is an ECMAScript `WhiteSpace` or `LineTerminator`.
	#[inline]
	fn is_js_whitespace(self) -> bool {
		u16::try_from(self.0).is_ok_and(super::is_whitespace)
	}

	/// Returns the WTF-8 byte width (`1..=4`) of `self`.
	#[inline]
	const fn len_wtf8(self) -> usize {
		match self.0 {
			..0x80 => 1,
			0x80..0x800 => 2,
			0x800..0x10000 => 3,
			_ => 4,
		}
	}

	/// Encodes `self` into `dst` as 1–4 WTF-8 bytes and returns the written slice.
	#[inline]
	fn encode_wtf8(self, dst: &mut [u8; 4]) -> &[u8] {
		match self.to_char() {
			Some(c) => c.encode_utf8(dst).as_bytes(),
			// surrogates are 3 bytes
			None => {
				dst[0] = 0xED;
				dst[1] = 0x80 | (self.0 >> 6 & 0x3F) as u8;
				dst[2] = 0x80 | (self.0 & 0x3F) as u8;
				&dst[..3]
			}
		}
	}
}

/// Double-ended iterator over the [`CodePoint`]s of a [`JsStr`], created by
/// [`JsStr::code_points`].
#[derive(Clone, Debug)]
pub struct CodePoints<'a> {
	bytes: std::slice::Iter<'a, u8>,
}

impl std::iter::FusedIterator for CodePoints<'_> {}

impl Iterator for CodePoints<'_> {
	type Item = CodePoint;

	fn next(&mut self) -> Option<CodePoint> {
		let x = *self.bytes.next()?;
		if x < 0x80 {
			return Some(CodePoint(u32::from(x)));
		}
		let init = u32::from(x & 0x1F);
		// SAFETY: WTF-8 has continuation byte.
		let y = unsafe { *self.bytes.next().unwrap_unchecked() };
		let mut point = init << 6 | u32::from(y & 0x3F);
		if x >= 0xE0 {
			// SAFETY: as above.
			let z = unsafe { *self.bytes.next().unwrap_unchecked() };
			let y_z = u32::from(y & 0x3F) << 6 | u32::from(z & 0x3F);
			point = init << 12 | y_z;
			if x >= 0xF0 {
				// SAFETY: as above.
				let w = unsafe { *self.bytes.next().unwrap_unchecked() };
				point = (init & 0x07) << 18 | y_z << 6 | u32::from(w & 0x3F);
			}
		}
		Some(CodePoint(point))
	}

	fn size_hint(&self) -> (usize, Option<usize>) {
		let len = self.bytes.len();
		(len.div_ceil(4), Some(len))
	}
}

impl DoubleEndedIterator for CodePoints<'_> {
	fn next_back(&mut self) -> Option<CodePoint> {
		let w = *self.bytes.next_back()?;
		if w < 0x80 {
			return Some(CodePoint(u32::from(w)));
		}
		// SAFETY: WTF-8 has preceding byte.
		let z = unsafe { *self.bytes.next_back().unwrap_unchecked() };
		let mut point = u32::from(z & 0x1F);
		if z & 0xC0 == 0x80 {
			// SAFETY: as above.
			let y = unsafe { *self.bytes.next_back().unwrap_unchecked() };
			point = u32::from(y & 0x0F);
			if y & 0xC0 == 0x80 {
				// SAFETY: as above.
				let x = unsafe { *self.bytes.next_back().unwrap_unchecked() };
				point = u32::from(x & 0x07) << 6 | u32::from(y & 0x3F);
			}
			point = point << 6 | u32::from(z & 0x3F);
		}
		Some(CodePoint(point << 6 | u32::from(w & 0x3F)))
	}
}

/// Iterator over the UTF-16 code units (`u16`) of a [`JsStr`], created by
/// [`JsStr::code_units`].
#[derive(Clone, Debug)]
pub struct CodeUnits<'a> {
	code_points: CodePoints<'a>,
	low: u16,
}

impl std::iter::FusedIterator for CodeUnits<'_> {}

impl Iterator for CodeUnits<'_> {
	type Item = u16;

	fn next(&mut self) -> Option<u16> {
		if self.low != 0 {
			return Some(std::mem::take(&mut self.low));
		}
		let point = self.code_points.next()?;
		Some(match point.to_surrogate_pair() {
			None => point.0 as u16,
			Some((lead, trail)) => {
				self.low = trail;
				lead
			}
		})
	}

	fn size_hint(&self) -> (usize, Option<usize>) {
		let len = self.code_points.bytes.len();
		let low = usize::from(self.low != 0);
		(len.div_ceil(3) + low, Some(len + low))
	}
}

/// Iterator over substrings of a [`JsStr`] split by a UTF-8 separator, created
/// by [`JsStr::split`].
#[derive(Clone, Debug)]
pub struct JsSplit<'a> {
	rest: Option<&'a JsStr>,
	pat: &'a str,
}

impl std::iter::FusedIterator for JsSplit<'_> {}

impl<'a> Iterator for JsSplit<'a> {
	type Item = &'a JsStr;

	#[inline(always)]
	fn next(&mut self) -> Option<&'a JsStr> {
		let rest = self.rest?;
		if self.pat.is_empty() {
			let len = match rest.0[0] {
				..0x80 => 1,
				0x80..0xE0 => 2,
				0xE0..0xF0 => 3,
				_ => 4,
			};
			// SAFETY: `len` is on code point boundary.
			let head = unsafe { rest.get_unchecked(0..len) };
			let tail = unsafe { rest.get_unchecked(len..rest.len()) };
			self.rest = (!tail.is_empty()).then_some(tail);
			return Some(head);
		}
		match rest.split_once(self.pat) {
			Some((part, tail)) => {
				self.rest = Some(tail);
				Some(part)
			}
			None => self.rest.take(),
		}
	}
}

/// Pre-indexed match table for repeated JavaScript `replaceAll` substitutions
/// on a [`JsStr`].
pub(crate) struct Replacer<'a> {
	s: &'a JsStr,
	matches: Matches,
}

impl<'a> Replacer<'a> {
	/// Scans `s` once for all non-overlapping matches of `from`.
	pub fn new(s: &'a JsStr, from: &JsStr) -> Self {
		let matches = if from.is_empty() || !from.is_aligned_pattern() {
			let (units, len, at) = s.find_units(from);
			Matches::Units { units, len, at }
		} else if s.len() <= 256 {
			// skip `memmem` setup on short `s`
			let mut at = Vec::new();
			let mut pos = 0;
			while let Some(found) = memchr::memchr(from.0[0], &s.0[pos..]) {
				let start = pos + found;
				if s.0[start..].starts_with(&from.0) {
					at.push(start);
					pos = start + from.len();
				} else {
					pos = start + 1;
				}
			}
			Matches::Bytes { len: from.len(), at }
		} else {
			Matches::Bytes {
				len: from.len(),
				at: memchr::memmem::find_iter(&s.0, &from.0).collect(),
			}
		};
		Self { s, matches }
	}

	/// Returns `true` if `from` had no matches in `s`.
	pub fn is_empty(&self) -> bool {
		match &self.matches {
			Matches::Bytes { at, .. } | Matches::Units { at, .. } => at.is_empty(),
		}
	}

	/// Appends `s` to `out` with every cached match replaced by `to` (supporting
	/// JavaScript `$$`, `$&`, `` $` ``, and `$'` escapes).
	pub fn push(&self, out: &mut JsString, to: &JsStr) {
		let _ = self.push_within(out, to, usize::MAX);
	}

	/// Like [`push`](Self::push), but stops with `None` once `out` is longer than `limit`.
	pub fn push_within(
		&self,
		out: &mut JsString,
		to: &JsStr,
		limit: usize,
	) -> Option<()> {
		let (len, at, end) = match &self.matches {
			Matches::Bytes { len, at } => {
				let grown = (self.s.len() - at.len() * len)
					.saturating_add(at.len().saturating_mul(to.len()));
				out.reserve(grown.min(limit));
				(*len, at.as_slice(), self.s.len())
			}
			Matches::Units { units, len, at } => (*len, at.as_slice(), units.len()),
		};
		let at = at.iter().copied();
		substitute(out, at, len, end, to, limit, |out, range| self.push_slice(out, range))
	}

	/// Appends `range` from the cached byte or UTF-16 match representation into `out`.
	#[inline(always)]
	fn push_slice(&self, out: &mut JsString, range: Range<usize>) {
		match &self.matches {
			// SAFETY: `Matches::Bytes` is on code point boundaries.
			Matches::Bytes { .. } => out.push_str(unsafe { self.s.get_unchecked(range) }),
			Matches::Units { units, .. } => out.extend(units[range].iter().copied()),
		}
	}
}

/// Appends a text of length `end` to `out` with the `len` units at each position of
/// `at` replaced by `to` (supporting JavaScript `$$`, `$&`, `` $` ``, and `$'`
/// escapes). `push_slice` appends a range of the text. Stops with `None` once `out`
/// is longer than `limit`.
#[inline(always)]
fn substitute(
	out: &mut JsString,
	at: impl Iterator<Item = usize>,
	len: usize,
	end: usize,
	to: &JsStr,
	limit: usize,
	push_slice: impl Fn(&mut JsString, Range<usize>),
) -> Option<()> {
	let dollars = to.contains("$");
	let mut last = 0;
	for start in at {
		if out.len() > limit {
			return None;
		}
		push_slice(out, last..start);
		last = start + len;
		if !dollars {
			out.push_str(to);
			continue;
		}
		let mut rest = to;
		while let Some(dollar) = rest.find("$") {
			out.push_str(&rest[..dollar]);
			let next = rest.0.get(dollar + 1).copied();
			match next {
				Some(b'&') => push_slice(out, start..last),
				Some(b'`') => push_slice(out, 0..start),
				Some(b'\'') => push_slice(out, last..end),
				_ => out.push_utf8("$"),
			}
			let skip = usize::from(next.is_some_and(|b| b"$&`'".contains(&b)));
			rest = &rest[dollar + 1 + skip..];
			if out.len() > limit {
				return None;
			}
		}
		out.push_str(rest);
	}
	push_slice(out, last..end);
	(out.len() <= limit).then_some(())
}

/// Cached match positions for [`Replacer`] (byte offsets on the fast path,
/// UTF-16 units on the slow path).
enum Matches {
	Bytes { len: usize, at: Vec<usize> },
	Units { units: Vec<u16>, len: usize, at: Vec<usize> },
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Number of random differential iterations (scaled down under Miri).
	const ITERATIONS: usize = if cfg!(miri) { 10 } else { 200 };

	/// Representative UTF-16 code units across width and surrogate boundaries.
	const EDGES: &[u16] = &[
		0x0000, 0x0061, 0x007F, 0x0080, 0x00E9, 0x07FF, 0x0800, 0x20AC, 0xD000, 0xD7FF,
		0xD800, 0xD83D, 0xDBFF, 0xDC00, 0xDE00, 0xDFFF, 0xE000, 0xFFFF,
	];

	/// Small alphabet with ASCII, 2-byte, and lead/trail surrogates for search tests.
	const SEARCH: &[u16] = &[0x61, 0x62, 0xE9, 0xD83D, 0xDE00];

	/// Full ECMAScript `WhiteSpace` and `LineTerminator` code-unit set.
	const JS_WHITESPACE: &[u16] = &[
		0x0009, 0x000A, 0x000B, 0x000C, 0x000D, 0x0020, 0x00A0, 0x1680, 0x2000, 0x2001,
		0x2002, 0x2003, 0x2004, 0x2005, 0x2006, 0x2007, 0x2008, 0x2009, 0x200A, 0x2028,
		0x2029, 0x202F, 0x205F, 0x3000, 0xFEFF,
	];

	/// Returns all `u16` values (or [`EDGES`] under Miri).
	fn all_units() -> Vec<u16> {
		#[cfg(miri)]
		return EDGES.to_vec();
		#[cfg(not(miri))]
		(0..=u16::MAX).collect()
	}

	/// Reference JS `ToIntegerOrInfinity` bounds check for a UTF-16 length.
	fn js_index(pos: f64, len: usize) -> Option<usize> {
		let i = super::super::to_int_or_inf(pos);
		(0.0 <= i && i < len as f64).then_some(i as usize)
	}

	/// Reference UTF-16 implementation of `String.prototype.codePointAt`.
	fn code_point_at_ref(u: &[u16], pos: f64) -> Option<CodePoint> {
		let i = js_index(pos, u.len())?;
		let first = u[i];
		if (0xD800..=0xDBFF).contains(&first)
			&& let Some(&second) = u.get(i + 1)
			&& (0xDC00..=0xDFFF).contains(&second)
		{
			return Some(CodePoint::from_surrogate_pair(first, second));
		}
		Some(CodePoint::from(first))
	}

	/// Reference UTF-16 implementation of `String.prototype.toWellFormed`.
	fn well_formed_ref(u: &[u16]) -> Vec<u16> {
		let mut out = Vec::with_capacity(u.len());
		let mut i = 0;
		while i < u.len() {
			let a = u[i];
			if (0xD800..=0xDBFF).contains(&a)
				&& let Some(&b) = u.get(i + 1)
				&& (0xDC00..=0xDFFF).contains(&b)
			{
				out.extend_from_slice(&[a, b]);
				i += 2;
			} else if (0xD800..=0xDFFF).contains(&a) {
				out.push(0xFFFD);
				i += 1;
			} else {
				out.push(a);
				i += 1;
			}
		}
		out
	}

	/// Deterministic xorshift64 generator for differential tests.
	struct Rng(u64);

	impl Rng {
		fn new() -> Self {
			Self(0x5EED_CAFE_BABE_1234)
		}

		fn next(&mut self) -> u64 {
			let mut x = self.0;
			x ^= x << 13;
			x ^= x >> 7;
			x ^= x << 17;
			self.0 = x;
			x
		}

		fn below(&mut self, n: usize) -> usize {
			(self.next() as usize) % n
		}

		fn pick(&mut self, alphabet: &[u16], max_len: usize) -> Vec<u16> {
			let len = self.below(max_len + 1);
			(0..len).map(|_| alphabet[self.below(alphabet.len())]).collect()
		}

		fn text(&mut self, max_len: usize) -> Vec<u16> {
			self.pick(EDGES, max_len)
		}

		fn slice_of(&mut self, hay: &[u16], max_len: usize) -> Vec<u16> {
			if hay.is_empty() {
				return Vec::new();
			}
			let start = self.below(hay.len());
			let len = self.below((hay.len() - start).min(max_len) + 1);
			hay[start..start + len].to_vec()
		}
	}

	/// Reference non-overlapping UTF-16 match positions for `pat` in `hay`.
	fn matches_ref(hay: &[u16], pat: &[u16]) -> Vec<usize> {
		if pat.is_empty() {
			return (0..=hay.len()).collect();
		}
		let mut out = Vec::new();
		let mut i = 0;
		while i + pat.len() <= hay.len() {
			if hay[i..].starts_with(pat) {
				out.push(i);
				i += pat.len();
			} else {
				i += 1;
			}
		}
		out
	}

	/// Reference UTF-16 implementation of `String.prototype.split`.
	fn split_ref(hay: &[u16], pat: &[u16]) -> Vec<Vec<u16>> {
		if pat.is_empty() {
			return hay.iter().map(|&u| vec![u]).collect();
		}
		let mut parts = Vec::new();
		let mut last = 0;
		for start in matches_ref(hay, pat) {
			parts.push(hay[last..start].to_vec());
			last = start + pat.len();
		}
		parts.push(hay[last..].to_vec());
		parts
	}

	/// Reference JS `$` replacement-pattern expansion (`$$`, `$&`, `` $` ``, `$'`).
	fn substitute_ref(hay: &[u16], at: usize, len: usize, to: &[u16]) -> Vec<u16> {
		let mut out = Vec::new();
		let mut i = 0;
		while i < to.len() {
			if to[i] == u16::from(b'$') {
				match to.get(i + 1).copied() {
					Some(x) if x == u16::from(b'$') => {
						out.push(u16::from(b'$'));
						i += 2;
					}
					Some(x) if x == u16::from(b'&') => {
						out.extend_from_slice(&hay[at..at + len]);
						i += 2;
					}
					Some(x) if x == u16::from(b'`') => {
						out.extend_from_slice(&hay[..at]);
						i += 2;
					}
					Some(x) if x == u16::from(b'\'') => {
						out.extend_from_slice(&hay[at + len..]);
						i += 2;
					}
					_ => {
						out.push(u16::from(b'$'));
						i += 1;
					}
				}
			} else {
				out.push(to[i]);
				i += 1;
			}
		}
		out
	}

	/// Reference UTF-16 implementation of `String.prototype.replaceAll`.
	fn replace_all_ref(hay: &[u16], from: &[u16], to: &[u16]) -> Vec<u16> {
		let mut out = Vec::new();
		let mut last = 0;
		for at in matches_ref(hay, from) {
			out.extend_from_slice(&hay[last..at]);
			out.extend_from_slice(&substitute_ref(hay, at, from.len(), to));
			last = at + from.len();
		}
		out.extend_from_slice(&hay[last..]);
		out
	}

	/// Checks [`JsStr::as_str`] and [`JsStr::to_string_lossy`] on UTF-8 (including
	/// astral chars and `U+D000..=U+D7FF`) and lone surrogates.
	#[test]
	fn js_str_as_str_and_lossy() {
		// valid UTF-8 (including astral and `U+D000..=U+D7FF`) borrows directly
		for text in ["", "plain", "é€", "😀", "a😀b", "\u{D000}\u{D7FF}", "\u{10FFFF}"]
		{
			let s = JsStr::from_str(text);
			assert_eq!(s.as_str(), Some(text));
			assert_eq!(s.to_string_lossy(), Cow::Borrowed(text));
		}

		// lone surrogate -> `as_str() == None`, `to_string_lossy()` uses `U+FFFD`
		for lone in [0xD800u16, 0xD83D, 0xDBFF, 0xDC00, 0xDE00, 0xDFFF] {
			let s = JsString::from_utf16(&[0x61, lone, 0x62]);
			assert_eq!(s.as_str(), None, "{lone:#x}");
			assert_eq!(s.to_string_lossy(), Cow::<str>::Owned("a\u{FFFD}b".into()));
		}

		// reversed surrogate pair is two lone surrogates
		let rev = JsString::from_utf16(&[0x61, 0xDE00, 0xD83D, 0x62]);
		assert_eq!(rev.as_str(), None);
		assert_eq!(rev.to_string_lossy(), "a\u{FFFD}\u{FFFD}b");
	}

	/// Checks code-point boundary helpers and [`JsStr::get`] across 1/3/4-byte chars
	/// and lone surrogates.
	#[test]
	fn js_str_boundaries_and_get() {
		// `a` (1) | `€` (3) | `😀` (4) = 8 bytes
		let s = JsString::from("a€😀");
		let starts = [0, 1, 4, 8];
		let boundaries: Vec<usize> =
			(0..=10).filter(|&at| s.is_code_point_boundary(at)).collect();
		assert_eq!(boundaries, starts);
		let floors: Vec<usize> =
			(0..=10).map(|at| s.floor_code_point_boundary(at)).collect();
		assert_eq!(floors, [0, 1, 1, 1, 4, 4, 4, 4, 8, 8, 8]);

		for start in 0..=9 {
			for end in 0..=9 {
				let ok = start <= end && starts.contains(&start) && starts.contains(&end);
				assert_eq!(s.get(start..end).is_some(), ok, "{start}..{end}");
			}
		}

		// lone surrogate is 3 bytes: `a` (1) | `\uD83D` (3) | `b` (1) = 5 bytes
		let lone = JsString::from_utf16(&[0x61, 0xD83D, 0x62]);
		let lone_bounds: Vec<usize> =
			(0..=6).filter(|&at| lone.is_code_point_boundary(at)).collect();
		assert_eq!(lone_bounds, [0, 1, 4, 5]);

		let empty = JsStr::from_str("");
		assert!(empty.is_code_point_boundary(0));
		assert!(!empty.is_code_point_boundary(1));
		assert_eq!(empty.floor_code_point_boundary(5), 0);
	}

	/// Checks forward/reverse [`JsStr::code_points`], [`JsStr::code_units`],
	/// `FromIterator`, and `Extend` round-trips.
	#[test]
	fn js_str_code_points_and_code_units() {
		// 1-byte, 2-byte, 3-byte, lone lead, 4-byte, lone trail
		let raw = [0x61, 0xE9, 0x20AC, 0xD800, 0xD83D, 0xDE00, 0xDC00];
		let s = JsString::from_utf16(&raw);

		let expected_cps = [
			CodePoint::from_char('a'),
			CodePoint::from_char('é'),
			CodePoint::from_char('€'),
			CodePoint::from(0xD800),
			CodePoint::from_char('😀'),
			CodePoint::from(0xDC00),
		];
		let fwd: Vec<CodePoint> = s.code_points().collect();
		let mut rev: Vec<CodePoint> = s.code_points().rev().collect();
		rev.reverse();
		assert_eq!(fwd, expected_cps);
		assert_eq!(rev, expected_cps);
		assert_eq!(s.to_utf16(), raw);

		// `FromIterator` and `Extend` round-trip
		let from_cps: JsString = expected_cps.into_iter().collect();
		assert_eq!(from_cps, s);
		let from_u16: JsString = raw.into_iter().collect();
		assert_eq!(from_u16, s);
		let from_parts: JsString = JsString::from("a,b,c").split(",").collect();
		assert_eq!(from_parts, *"abc");
		let mut built: JsString = "x".chars().collect();
		built.extend("yé😀".chars());
		built.extend([0xDC00]);
		built.extend([JsStr::from_str("z")]);
		assert_eq!(built.to_utf16(), [0x78, 0x79, 0xE9, 0xD83D, 0xDE00, 0xDC00, 0x7A]);
	}

	/// Checks `Debug`, `Display`, and `fmt::Write` with escapes, astral chars, and
	/// lone surrogates.
	#[test]
	fn js_str_debug_display_and_write() {
		use std::fmt::Write;

		let s = JsString::from_utf16(&[0x61, 0x22, 0xD800, 0xD83D, 0xDE00, 0x0A]);
		assert_eq!(format!("{s:?}"), r#""a\"\u{d800}😀\n""#);
		assert_eq!(format!("{s}"), "a\"\u{FFFD}😀\n");
		assert_eq!(format!("{:?}", &*s), format!("{s:?}"));

		let mut out = JsString::new();
		write!(out, "{}-😀", 42).unwrap();
		out.write_char('😀').unwrap();
		assert_eq!(out, JsString::from("42-😀😀"));
	}

	/// Checks that slicing and in-place edits panic on invalid boundaries or ranges.
	#[test]
	fn js_str_slicing_panics() {
		use std::hint::black_box;
		use std::panic::catch_unwind;

		fn euro() -> JsString {
			JsString::from("€")
		}

		fn emoji() -> JsString {
			JsString::from("😀")
		}

		let cases: &[(&str, fn())] = &[
			("index mid", || _ = black_box(&euro()[0..2])),
			("index from mid", || _ = black_box(&euro()[1..])),
			("index to mid", || _ = black_box(&euro()[..2])),
			("index past end", || _ = black_box(&euro()[0..4])),
			("index inverted", || {
				let (start, end) = black_box((3, 0));
				_ = black_box(&euro()[start..end]);
			}),
			("index mid astral", || _ = black_box(&emoji()[0..2])),
			("truncate", || euro().truncate(1)),
			("replace_range", || euro().replace_range(1..2, "x")),
			("split_off", || _ = euro().split_off(1)),
		];
		for &(name, case) in cases {
			assert!(catch_unwind(case).is_err(), "{name} did not panic");
		}
	}

	/// Checks `JsString` constructors, zero-copy `From<String>`, WTF-8 byte layout,
	/// `AsRef`, `PartialEq`, `PartialOrd`, and `Hash`/`Borrow`.
	#[test]
	fn js_string_from_str_and_bytes() {
		assert_eq!(JsString::new().as_bytes(), b"");
		assert_eq!(JsString::from("aé€😀").as_bytes(), "aé€😀".as_bytes());
		assert_eq!(JsStr::from_str("a😀").as_bytes(), "a😀".as_bytes());

		// `From<String>` reuses buffer even for astral chars
		let text = String::from("héllo😀");
		let ptr = text.as_ptr();
		let s = JsString::from(text);
		assert_eq!(s.as_bytes().as_ptr(), ptr);

		// lone surrogates encode as 3-byte WTF-8
		assert_eq!(JsString::from_utf16(&[0xD83D]).as_bytes(), b"\xED\xA0\xBD");
		assert_eq!(JsString::from_utf16(&[0xDE00]).as_bytes(), b"\xED\xB8\x80");
		// paired surrogates merge into 4-byte UTF-8
		assert_eq!(JsString::from_utf16(&[0xD83D, 0xDE00]).as_bytes(), "😀".as_bytes());

		// `From`, `AsRef`, `PartialEq<str>`, `PartialOrd`, `Hash` + `Borrow`
		let q = JsString::from(JsStr::from_str("q"));
		assert!(q == *"q" && *"q" == q && *"q" == *q);
		assert_eq!(JsString::from(Cow::Borrowed(JsStr::from_str("w"))), *"w");
		let owned = String::from("é😀");
		let as_js: &JsStr = owned.as_ref();
		assert_eq!(AsRef::<[u8]>::as_ref(as_js), owned.as_bytes());
		assert_eq!(AsRef::<[u8]>::as_ref(&q), b"q");
		assert_eq!(
			JsStr::from_str("a").partial_cmp(JsStr::from_str("b")),
			Some(Ordering::Less)
		);
		let mut map = std::collections::HashMap::new();
		map.insert(JsString::from("k😀"), 1);
		assert_eq!(map.get(JsStr::from_str("k😀")), Some(&1));
	}

	/// Checks [`JsString::push_code_unit`] / [`JsString::push_code_point`] merging
	/// lead + trail surrogates and keeping other orders separate.
	#[test]
	fn js_string_push_code_point_and_merge() {
		let mut s = JsString::new();
		s.push_char('a');
		s.push_code_unit(0xD83D);
		assert_eq!(s.as_bytes(), b"a\xED\xA0\xBD");
		// lead + trail -> 4-byte `😀`
		s.push_code_unit(0xDE00);
		assert_eq!(s.as_bytes(), "a😀".as_bytes());

		// non-merging surrogate orders stay separate (3 + 3 bytes)
		let mut trail_lead = JsString::new();
		trail_lead.push_code_unit(0xDE00);
		trail_lead.push_code_unit(0xD83D);
		assert_eq!(trail_lead.as_bytes(), b"\xED\xB8\x80\xED\xA0\xBD");

		let mut lead_lead = JsString::new();
		lead_lead.push_code_unit(0xD83D);
		lead_lead.push_code_unit(0xD83D);
		assert_eq!(lead_lead.as_bytes(), b"\xED\xA0\xBD\xED\xA0\xBD");

		// lead + lead + trail -> lone lead + 4-byte `😀`
		lead_lead.push_code_point(CodePoint::from(0xDE00));
		assert_eq!(lead_lead.as_bytes(), b"\xED\xA0\xBD\xF0\x9F\x98\x80");
	}

	/// Checks [`JsString::push_str`] seam merging, [`JsString::push_utf8`], and
	/// [`JsString::push_utf8_lossy`].
	#[test]
	fn js_string_push_str_and_merge() {
		let mut s = JsString::from_utf16(&[0x61, 0xD83D]);
		s.push_str(&JsString::from_utf16(&[0xDE00, 0x62]));
		assert_eq!(s.as_bytes(), "a😀b".as_bytes());

		// pushing empty or UTF-8 after lead does not corrupt
		let mut s = JsString::from_utf16(&[0xD83D]);
		s.push_str("");
		assert_eq!(s.as_bytes(), b"\xED\xA0\xBD");
		s.push_utf8("x");
		assert_eq!(s.as_bytes(), b"\xED\xA0\xBDx");

		// `push_utf8_lossy` replaces invalid UTF-8 with `U+FFFD`
		let mut s = JsString::new();
		s.push_utf8_lossy(b"a\xFFb\xF0\x9F\x98\x80");
		assert_eq!(s, *"a\u{FFFD}b😀");
	}

	/// Checks `split_off`, `truncate`, `clear`, `reserve`, `as_mut_vec`, and
	/// `replace_range` (fast path + left/right/both/empty seam merges).
	#[test]
	fn js_string_editing_and_replace_range() {
		// basic `split_off`, `truncate`, `clear`, `reserve`
		let mut s = JsString::from("a€😀b");
		let tail = s.split_off(4);
		assert_eq!((&*s, &*tail), (JsStr::from_str("a€"), JsStr::from_str("😀b")));
		s.truncate(1);
		assert_eq!(s, *"a");
		s.truncate(99);
		assert_eq!(s, *"a");
		// SAFETY: ASCII byte is valid WTF-8.
		unsafe { s.as_mut_vec().extend_from_slice(b"!") };
		assert_eq!(s, *"a!");
		s.reserve(64);
		assert!(s.capacity() >= 64);
		s.clear();
		assert!(s.is_empty());

		// `replace_range`: no merge (fast path)
		let mut s = JsString::from("a€😀b");
		s.replace_range(1..4, "xy");
		assert_eq!(s, *"axy😀b");

		// `replace_range`: left seam merge (`\uD83D` + `\uDE00`)
		let mut s = JsString::from_utf16(&[0xD83D, 0x78]);
		s.replace_range(3..4, &JsString::from_utf16(&[0xDE00]));
		assert_eq!(s.as_bytes(), "😀".as_bytes());

		// `replace_range`: right seam merge (`\uD83D` + `\uDE00`)
		let mut s = JsString::from_utf16(&[0x78, 0xDE00]);
		s.replace_range(0..1, &JsString::from_utf16(&[0xD83D]));
		assert_eq!(s.as_bytes(), "😀".as_bytes());

		// `replace_range`: both seams merge (`\uD83D` + `\uDE00\uD83D` + `\uDE00`)
		let mut s = JsString::from_utf16(&[0xD83D, 0x78, 0xDE00]);
		s.replace_range(3..4, &JsString::from_utf16(&[0xDE00, 0xD83D]));
		assert_eq!(s.as_bytes(), "😀😀".as_bytes());

		// `replace_range`: empty replacement merges neighbors (`\uD83D` + `\uDE00`)
		let mut s = JsString::from_utf16(&[0xD83D, 0x78, 0xDE00]);
		s.replace_range(3..4, "");
		assert_eq!(s.as_bytes(), "😀".as_bytes());
	}

	/// Checks the panic message for a non-boundary slice index.
	#[test]
	#[should_panic(expected = "byte index 2 is not a code point boundary")]
	fn slice_mid_code_point_message() {
		_ = std::hint::black_box(&JsString::from("€")[0..2]);
	}

	/// Checks the panic message for an out-of-bounds slice index.
	#[test]
	#[should_panic(expected = "byte index 4 is out of bounds of a 3-byte string")]
	fn slice_out_of_bounds_message() {
		_ = std::hint::black_box(&JsString::from("€")[0..4]);
	}

	/// Checks the panic message for an inverted slice range.
	#[test]
	#[should_panic(expected = "slice index starts at 3 but ends at 1")]
	fn slice_inverted_message() {
		let (start, end) = std::hint::black_box((3, 1));
		_ = std::hint::black_box(&JsString::from("€")[start..end]);
	}

	/// Checks [`CodePoint`] constructors, surrogate checks, UTF-8/WTF-8 helpers,
	/// and `Debug`.
	#[test]
	fn code_point_basics() {
		assert_eq!(CodePoint::from_u32(0).map(CodePoint::to_u32), Some(0));
		assert_eq!(CodePoint::from_u32(0xD800).map(CodePoint::to_u32), Some(0xD800));
		assert_eq!(CodePoint::from_u32(0x10FFFF).map(CodePoint::to_u32), Some(0x10FFFF));
		assert_eq!(CodePoint::from_u32(0x110000), None);
		assert_eq!(CodePoint::from_u32(u32::MAX), None);

		let a = CodePoint::from_char('a');
		assert_eq!(CodePoint::from('a'), a);
		assert_eq!(a.to_char(), Some('a'));
		assert_eq!(a.to_char_lossy(), 'a');
		assert_eq!(a.to_lead_surrogate(), None);
		assert_eq!(a.to_trail_surrogate(), None);

		let lead = CodePoint::from(0xD83D);
		// SAFETY: `0xD83D <= 0x10FFFF`.
		assert_eq!(unsafe { CodePoint::from_u32_unchecked(0xD83D) }, lead);
		assert_eq!(lead.to_char(), None);
		assert_eq!(lead.to_char_lossy(), char::REPLACEMENT_CHARACTER);
		assert_eq!(lead.to_lead_surrogate(), Some(0xD83D));
		assert_eq!(lead.to_trail_surrogate(), None);

		let trail = CodePoint::from(0xDE00);
		assert_eq!(trail.to_char(), None);
		assert_eq!(trail.to_char_lossy(), char::REPLACEMENT_CHARACTER);
		assert_eq!(trail.to_lead_surrogate(), None);
		assert_eq!(trail.to_trail_surrogate(), Some(0xDE00));

		let emoji = CodePoint::from_char('😀');
		assert_eq!(emoji.to_char(), Some('😀'));
		assert_eq!(emoji.len_wtf8(), 4);
		assert_eq!(emoji.to_surrogate_pair(), Some((0xD83D, 0xDE00)));
		assert_eq!(format!("{lead:?}"), "U+D83D");
		assert_eq!(format!("{a:?}"), "U+0061");
	}

	/// Checks [`JsStr::len_code_units`] for every code unit and across SWAR 8-byte
	/// boundaries.
	#[test]
	fn len_code_units_counts_every_unit() {
		for unit in all_units() {
			assert_eq!(JsString::from_utf16(&[unit]).len_code_units(), 1, "{unit:#x}");
		}
		for len in 0..=40 {
			let u: Vec<u16> = EDGES.iter().copied().cycle().take(len).collect();
			assert_eq!(JsString::from_utf16(&u).len_code_units(), len);
		}
	}

	/// Compares `len_code_units`, `char_at_js`, `code_unit_at`, and `code_point_at`
	/// against UTF-16 reference functions (including `NaN`, infinities, fractions).
	#[test]
	fn unit_index_matches_spec() {
		let mut rng = Rng::new();
		let edges = [f64::NAN, -0.5, 0.5, f64::INFINITY, f64::NEG_INFINITY, 1e300];
		for _ in 0..ITERATIONS {
			let u = rng.text(40);
			let s = JsString::from_utf16(&u);
			assert_eq!(s.len_code_units(), u.len(), "{s:?}");
			for pos in (-2..u.len() as i32 + 2).map(f64::from).chain(edges) {
				let unit = js_index(pos, u.len()).map(|i| u[i]);
				assert_eq!(
					s.char_at_js(pos).to_utf16(),
					Vec::from_iter(unit),
					"{s:?}[{pos}]"
				);
				match unit {
					Some(unit) => assert_eq!(s.code_unit_at(pos), f64::from(unit)),
					None => assert!(s.code_unit_at(pos).is_nan(), "{s:?}[{pos}]"),
				}
				assert_eq!(
					s.code_point_at(pos),
					code_point_at_ref(&u, pos),
					"{s:?}[{pos}]"
				);
			}
		}
	}

	/// Compares [`JsStr::is_well_formed`] and [`JsStr::to_well_formed`] against the
	/// UTF-16 reference function.
	#[test]
	fn well_formed_matches_spec() {
		let mut rng = Rng::new();
		for _ in 0..ITERATIONS {
			let u = rng.text(24);
			let s = JsString::from_utf16(&u);
			let fixed = well_formed_ref(&u);
			assert_eq!(s.is_well_formed(), fixed == u, "{s:?}");
			let out = s.to_well_formed();
			assert_eq!(matches!(out, Cow::Borrowed(_)), fixed == u, "{s:?}");
			assert_eq!(out.to_utf16(), fixed, "{s:?}");
			assert!(out.is_well_formed());
		}
		// `U+D000..=U+D7FF` are not surrogates
		assert!(JsString::from_utf16(&[0xD7FF, 0xD000]).is_well_formed());
		assert!(JsString::from("😀").is_well_formed());
	}

	/// Compares `contains`/`starts_with`/`ends_with` (`&JsStr`) and
	/// `find`/`rfind`/`strip_*`/`split_once`/`rsplit_once` (`&str`) against UTF-16.
	#[test]
	fn search_matches_reference() {
		let emoji = JsString::from("😀");
		let lead = JsString::from_utf16(&[0xD83D]);
		let trail = JsString::from_utf16(&[0xDE00]);
		assert!(emoji.contains(&lead));
		assert!(emoji.contains(&trail));
		assert!(emoji.starts_with(&lead));
		assert!(!emoji.starts_with(&trail));
		assert!(emoji.ends_with(&trail));
		assert!(!emoji.ends_with(&lead));

		let mut rng = Rng::new();
		for _ in 0..ITERATIONS {
			let hay = rng.pick(SEARCH, 40);
			let pat = if rng.below(2) == 0 {
				rng.slice_of(&hay, 12)
			} else {
				rng.pick(SEARCH, 12)
			};
			let s = JsString::from_utf16(&hay);
			let p = JsString::from_utf16(&pat);
			let hits = matches_ref(&hay, &pat);
			assert_eq!(s.contains(&p), !hits.is_empty(), "{s:?} / {p:?}");
			assert_eq!(s.starts_with(&p), hay.starts_with(&pat), "{s:?} / {p:?}");
			assert_eq!(s.ends_with(&p), hay.ends_with(&pat), "{s:?} / {p:?}");

			if let Some(pat_str) = p.as_str() {
				let unit_at = |byte: usize| s[..byte].len_code_units();
				let first = if pat.is_empty() {
					Some(0)
				} else {
					hay.windows(pat.len()).position(|w| w == pat)
				};
				let last = if pat.is_empty() {
					Some(hay.len())
				} else {
					hay.windows(pat.len()).rposition(|w| w == pat)
				};
				assert_eq!(s.find(pat_str).map(unit_at), first, "{s:?} / {pat_str:?}");
				assert_eq!(s.rfind(pat_str).map(unit_at), last, "{s:?} / {pat_str:?}");
				assert_eq!(
					s.strip_prefix(pat_str).map(JsStr::to_utf16),
					hay.strip_prefix(pat.as_slice()).map(<[u16]>::to_vec)
				);
				assert_eq!(
					s.strip_suffix(pat_str).map(JsStr::to_utf16),
					hay.strip_suffix(pat.as_slice()).map(<[u16]>::to_vec)
				);
				let halves = |i: usize| (hay[..i].to_vec(), hay[i + pat.len()..].to_vec());
				let pair = |(a, b): (&JsStr, &JsStr)| (a.to_utf16(), b.to_utf16());
				assert_eq!(s.split_once(pat_str).map(pair), first.map(halves));
				assert_eq!(s.rsplit_once(pat_str).map(pair), last.map(halves));
			}
		}
	}

	/// Compares [`JsStr::split_js`] and [`JsStr::split`] against UTF-16 `split` on
	/// edge cases (empty / lone surrogates) and random inputs.
	#[test]
	fn split_matches_spec() {
		for (text, pat) in
			[(",a,", ","), ("", ","), ("", ""), ("aaa", "aa"), ("a😀b", "")]
		{
			let s = JsString::from(text);
			let got: Vec<Vec<u16>> =
				s.split_js(JsStr::from_str(pat)).iter().map(|p| p.to_utf16()).collect();
			let hay: Vec<u16> = text.encode_utf16().collect();
			let sep: Vec<u16> = pat.encode_utf16().collect();
			assert_eq!(got, split_ref(&hay, &sep), "{text:?}.split_js({pat:?})");
		}
		// `split("")` splits by code point (1/2/3/4-byte), and `""` yields empty
		assert_eq!(JsStr::from_str("").split("").next(), None);
		let cp_parts: Vec<&JsStr> = JsStr::from_str("aé€😀").split("").collect();
		assert_eq!(
			cp_parts,
			[
				JsStr::from_str("a"),
				JsStr::from_str("é"),
				JsStr::from_str("€"),
				JsStr::from_str("😀"),
			]
		);
		// splitting astral char on a lone surrogate
		let emoji = JsString::from("😀");
		assert_eq!(
			emoji.split_js(&JsString::from_utf16(&[0xD83D])),
			[
				Cow::<JsStr>::Owned(JsString::new()),
				Cow::Owned(JsString::from_utf16(&[0xDE00])),
			]
		);

		let mut rng = Rng::new();
		for _ in 0..ITERATIONS {
			let hay = rng.pick(SEARCH, 30);
			let pat =
				if rng.below(2) == 0 { rng.slice_of(&hay, 3) } else { rng.pick(SEARCH, 2) };
			let s = JsString::from_utf16(&hay);
			let p = JsString::from_utf16(&pat);
			let got: Vec<Vec<u16>> = s.split_js(&p).iter().map(|x| x.to_utf16()).collect();
			assert_eq!(got, split_ref(&hay, &pat), "{s:?} / {pat:x?}");
			if let Some(pat_str) = p.as_str()
				&& !pat_str.is_empty()
			{
				let aligned: Vec<Vec<u16>> =
					s.split(pat_str).map(JsStr::to_utf16).collect();
				assert_eq!(aligned, got, "{s:?}.split({pat_str:?})");
			}
		}
	}

	/// Checks `Debug`, `Clone`, and `FusedIterator` on [`JsSplit`].
	#[test]
	fn js_split_traits() {
		let s = JsString::from("a,b");
		let mut split = s.split(",");
		assert_eq!(format!("{split:?}"), r#"JsSplit { rest: Some("a,b"), pat: "," }"#);
		let copy = split.clone();
		assert_eq!(split.by_ref().count(), 2);
		assert_eq!(split.next(), None);
		assert_eq!(split.next(), None);
		assert_eq!(
			copy.collect::<Vec<_>>(),
			[JsStr::from_str("a"), JsStr::from_str("b")]
		);
	}

	/// Compares [`JsStr::replace_all`] and [`Replacer`] (including `$` escapes and
	/// surrogate re-merging) against the UTF-16 reference function.
	#[test]
	fn replace_all_matches_reference() {
		// replacing lead half of `😀` with lead half re-merges into 4-byte `😀`
		let lead = JsString::from_utf16(&[0xD83D]);
		let remerged = JsString::from("😀").replace_all(&lead, &lead);
		assert_eq!(remerged.as_bytes(), "😀".as_bytes());

		// `$`, `&`, `` ` ``, `'`, `1`, `<` build every `$` form
		let to_units = [0x61, 0xE9, 0xD83D, 0x24, 0x24, 0x26, 0x60, 0x27, 0x31, 0x3C];
		let mut rng = Rng::new();
		for _ in 0..(ITERATIONS / 5).max(1) {
			let hay = rng.pick(SEARCH, 300);
			let from = match rng.below(8) {
				0 => Vec::new(),
				1..4 => rng.slice_of(&hay, 3),
				_ => rng.pick(SEARCH, 2),
			};
			let to = rng.pick(&to_units, 4);
			let s = JsString::from_utf16(&hay);
			let f = JsString::from_utf16(&from);
			let t = JsString::from_utf16(&to);
			let out = s.replace_all(&f, &t);
			assert_eq!(
				out.to_utf16(),
				replace_all_ref(&hay, &from, &to),
				"{f:?} -> {t:?}"
			);

			let replacer = Replacer::new(&s, &f);
			assert_eq!(replacer.is_empty(), matches_ref(&hay, &from).is_empty());
			let mut direct = JsString::new();
			replacer.push(&mut direct, &t);
			assert_eq!(direct, out);

			// a text over 256 bytes is replaced without a list of its matches
			let mut within = JsString::new();
			assert_eq!(s.push_replace_within(&mut within, &f, &t, out.len()), Some(()));
			assert_eq!(within, out, "{f:?} -> {t:?}");
			if let Some(short) = out.len().checked_sub(1) {
				assert_eq!(s.push_replace_within(&mut JsString::new(), &f, &t, short), None);
			}
		}
	}

	/// Checks `trim`/`trim_start`/`trim_end`/`trim_range` against the full JS
	/// whitespace set (excluding `U+0085`).
	#[test]
	fn trim_matches_js_whitespace() {
		let extra = JS_WHITESPACE.iter().copied().chain([0x0085]);
		for unit in all_units().into_iter().chain(extra) {
			let ws = JS_WHITESPACE.contains(&unit);
			let s = JsString::from_utf16(&[unit, unit, 0x78, unit, unit]);
			let full = s.to_utf16();
			let kept = |r: Range<usize>| if ws { full[r].to_vec() } else { full.clone() };
			assert_eq!(s.trim_start().to_utf16(), kept(2..5), "{unit:#x}");
			assert_eq!(s.trim_end().to_utf16(), kept(0..3), "{unit:#x}");
			assert_eq!(s.trim().to_utf16(), kept(2..3), "{unit:#x}");
			assert_eq!(&s[s.trim_range()], s.trim());
		}
		let all = JsString::from_utf16(JS_WHITESPACE);
		assert!(all.trim().is_empty());
		assert!(all.trim_start().is_empty());
		assert!(all.trim_end().is_empty());
		assert_eq!(JsString::from("\u{3000}😀\u{3000}").trim(), JsStr::from_str("😀"));
	}

	/// Checks [`JsStr::to_lowercase`] and [`JsStr::to_uppercase`] across ASCII,
	/// UTF-8, and leading/middle/trailing lone surrogates.
	#[test]
	fn case_mapping_preserves_lone_surrogates() {
		let runs = ["AΣ", "Bß", "x"];
		let join = |map: fn(&str) -> String| {
			let [a, b, c] = runs.map(|run| map(run).encode_utf16().collect::<Vec<_>>());
			[a, vec![0xD800], b, vec![0xDC00], c].concat()
		};
		let s = JsString::from_utf16(&join(str::to_owned));
		assert_eq!(s.to_lowercase().to_utf16(), join(str::to_lowercase));
		assert_eq!(s.to_uppercase().to_utf16(), join(str::to_uppercase));

		// leading & trailing lone surrogates (`found == at` and `at == len`)
		let edge = JsString::from_utf16(&[0xD800, 0x61, 0x41, 0xDC00]);
		assert_eq!(edge.to_lowercase().to_utf16(), [0xD800, 0x61, 0x61, 0xDC00]);
		assert_eq!(edge.to_uppercase().to_utf16(), [0xD800, 0x41, 0x41, 0xDC00]);

		// ASCII fast path, UTF-8 path (including astral), and empty
		for text in ["Hello, World! 123", "Straße ΑΣ 😀", ""] {
			let s = JsStr::from_str(text);
			assert_eq!(s.to_lowercase(), JsString::from(text.to_lowercase()));
			assert_eq!(s.to_uppercase(), JsString::from(text.to_uppercase()));
		}
	}

	/// Checks that [`Ord`] and [`Eq`] match JS UTF-16 order (`U+FFFF > "😀"`)
	/// across short and SWAR (> 8-byte) strings.
	#[test]
	fn ordering_matches_utf16() {
		// UTF-8 would sort `U+FFFF` (EF ..) below `😀` (F0 ..)
		let emoji = JsString::from("😀");
		assert!(JsString::from_utf16(&[0xFFFF]) > emoji);
		// > 8 bytes exercises the SWAR word loop (equal prefix + differing word)
		assert!(JsStr::from_str("abcdefgh0") < JsStr::from_str("abcdefgh1"));
		assert!(JsStr::from_str("01234567") < JsStr::from_str("01234568"));

		let mut rng = Rng::new();
		for _ in 0..ITERATIONS {
			let a = rng.pick(EDGES, 16);
			let b = rng.pick(EDGES, 16);
			let sa = JsString::from_utf16(&a);
			let sb = JsString::from_utf16(&b);
			assert_eq!(sa.cmp(&sb), a.cmp(&b), "{a:x?} / {b:x?}");
			assert_eq!(sa == sb, a == b);
		}
	}
}
