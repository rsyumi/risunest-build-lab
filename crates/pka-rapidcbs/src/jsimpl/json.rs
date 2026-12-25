//! JavaScript JSON parsing, property access, and `JSON.stringify` normalization.
//!
//! This module implements the subset of ECMAScript (Node 26) JSON and object
//! semantics needed by CBS array and dictionary built-ins, operating directly
//! on WTF-8 [`JsStr`] slices:
//! - **Lazy parsing**: [`Item::parse`] validates the full JSON syntax once,
//!   decodes primitive values immediately, and stores arrays and objects as
//!   validated raw JSON slices (`&JsStr`) parsed on demand.
//! - **Stack-safe traversal**: [`JsonParser::skip_val`], [`JsonParser::stringify`],
//!   and [`JsonParser::stringify_js`] use an explicit stack or depth counter
//!   instead of recursion, so deeply nested inputs cannot overflow the call stack.
//! - **SWAR string scanning**: [`scan_plain`] scans 8 bytes at a time for quotes,
//!   backslashes, control bytes (`< 0x20`), and optionally WTF-8 surrogate lead
//!   bytes (`0xED`).
//! - **Exact byte limits**: [`JsonWriter`] caps output growth at a caller-supplied
//!   byte limit without over-allocating.
//!
//! # Main entry points
//!
//! - [`Item`]: Parsed JSON value supporting [`Item::parse`], [`Item::get`],
//!   [`Item::to_number`], [`Item::push_string`], [`Item::push_json`], and
//!   [`Item::push_set`].
//! - [`Prop`]: Result of JavaScript property lookup (`value[key]`).
//! - [`List`] and [`count_array`]: Array-specific parsing and element counting.
//! - [`ItemsWriter`], [`push_array`], and [`push_object`]: Bounded JSON builders.

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::ops::Range;

use rustc_hash::FxHashMap;

use super::{JsSplit, JsStr, JsString, push_number, to_boolean, to_number};

/// Method names inherited from `String.prototype` (Node 26), used by
/// [`Item::get`] when looking up non-index properties on [`Item::Str`].
const STRING_METHODS: &[&str] = &[
	"anchor",
	"at",
	"big",
	"blink",
	"bold",
	"charAt",
	"charCodeAt",
	"codePointAt",
	"concat",
	"endsWith",
	"fontcolor",
	"fontsize",
	"fixed",
	"includes",
	"indexOf",
	"isWellFormed",
	"italics",
	"lastIndexOf",
	"link",
	"localeCompare",
	"match",
	"matchAll",
	"normalize",
	"padEnd",
	"padStart",
	"repeat",
	"replace",
	"replaceAll",
	"search",
	"slice",
	"small",
	"split",
	"strike",
	"sub",
	"substr",
	"substring",
	"sup",
	"startsWith",
	"toWellFormed",
	"trim",
	"trimStart",
	"trimEnd",
	"toLocaleLowerCase",
	"toLocaleUpperCase",
	"toLowerCase",
	"toUpperCase",
];
/// Method names inherited from `Array.prototype` (Node 26), used by
/// [`Item::get`] when looking up non-index properties on [`Item::Array`].
const ARRAY_METHODS: &[&str] = &[
	"at",
	"concat",
	"copyWithin",
	"fill",
	"find",
	"findIndex",
	"findLast",
	"findLastIndex",
	"lastIndexOf",
	"pop",
	"push",
	"reverse",
	"shift",
	"unshift",
	"slice",
	"sort",
	"splice",
	"includes",
	"indexOf",
	"join",
	"keys",
	"entries",
	"values",
	"forEach",
	"filter",
	"flat",
	"flatMap",
	"map",
	"every",
	"some",
	"reduce",
	"reduceRight",
	"toReversed",
	"toSorted",
	"toSpliced",
	"with",
];
/// Method names inherited from `Object.prototype` (Node 26), inherited by all
/// non-null [`Item`] values during [`Item::get`].
const OBJECT_METHODS: &[&str] = &[
	"__defineGetter__",
	"__defineSetter__",
	"hasOwnProperty",
	"__lookupGetter__",
	"__lookupSetter__",
	"isPrototypeOf",
	"propertyIsEnumerable",
	"toString",
	"valueOf",
	"toLocaleString",
];

/// A parsed JSON value preserving its JavaScript type.
///
/// Primitives are decoded eagerly, while [`Array`](Self::Array) and
/// [`Object`](Self::Object) store validated raw JSON slices that are parsed
/// lazily on demand.
pub(crate) enum Item<'a> {
	/// JSON `null`.
	Null,
	/// JSON `true` or `false`.
	Bool(bool),
	/// Unescaped JSON string (borrowed when the source contained no escapes).
	Str(Cow<'a, JsStr>),
	/// JSON number parsed as an IEEE 754 `f64` (may be infinite for overflowed
	/// literals such as `1e400`).
	Num(f64),
	/// Validated raw JSON array slice (`[...]`).
	Array(&'a JsStr),
	/// Validated raw JSON object slice (`{...}`).
	Object(&'a JsStr),
}

/// Wraps a borrowed [`JsStr`] as an [`Item::Str`] without allocating.
impl<'a> From<&'a JsStr> for Item<'a> {
	/// Returns `Item::Str(Cow::Borrowed(s))`.
	fn from(s: &'a JsStr) -> Self {
		Self::Str(Cow::Borrowed(s))
	}
}

impl<'a> Item<'a> {
	/// Parses a single JSON value from `s`, matching JavaScript `JSON.parse`.
	///
	/// Allows leading and trailing JSON whitespace (` `, `\t`, `\n`, `\r`).
	/// Returns `None` if `s` has invalid JSON syntax or trailing tokens.
	pub(crate) fn parse(s: &'a JsStr) -> Option<Self> {
		let mut parser = JsonParser { rest: s };
		parser.skip_whitespace();
		let item = parser.read_val()?;
		parser.skip_whitespace();
		parser.rest.is_empty().then_some(item)
	}

	/// Looks up property `key` on `self`, matching JavaScript `self[key]`.
	///
	/// Returns `None` when `self` is [`Item::Null`] (JavaScript `TypeError`).
	/// Otherwise checks own properties first, then falls back to inherited
	/// prototype properties:
	/// - [`Item::Object`]: own members (last duplicate key wins), then
	///   `Object.prototype`.
	/// - [`Item::Array`]: canonical array indices (`0..2^32 - 1`), `"length"`,
	///   then `Array.prototype` and `Object.prototype`.
	/// - [`Item::Str`]: UTF-16 code-unit indices, `"length"`, legacy aliases
	///   `"trimLeft"` / `"trimRight"`, then `String.prototype` and
	///   `Object.prototype`.
	/// - [`Item::Bool`] / [`Item::Num`]: `Boolean.prototype` / `Number.prototype`
	///   and `Object.prototype`.
	///
	/// Keys containing surrogates never match built-in prototype property names
	/// and return `Some(Prop::Undefined)` when not an own property.
	pub(crate) fn get(&self, key: &JsStr) -> Option<Prop<'_>> {
		let (ctor, proto, methods): (&str, &str, &[&str]) = match self {
			Self::Null => return None,
			Self::Bool(_) => ("Boolean", "false", &[]),
			Self::Num(_) => ("Number", "0", &["toExponential", "toFixed", "toPrecision"]),
			Self::Object(raw) => {
				let mut parser = JsonParser { rest: raw };
				if let Some(item) = parser.read_member(key) {
					return Some(Prop::Value(item));
				}
				("Object", "{}", &[])
			}
			Self::Array(raw) => {
				if let Some(i) = array_index(key) {
					let item = JsonParser { rest: raw }.read_element(i as usize);
					return Some(item.map_or(Prop::Undefined, Prop::Value));
				}
				if key == JsStr::from_str("length") {
					let len = count_array(raw).expect("valid array");
					return Some(Prop::Value(Item::Num(len as f64)));
				}
				("Array", "[]", ARRAY_METHODS)
			}
			Self::Str(s) => {
				if let Some(i) = array_index(key) {
					let unit = s.char_at_js(f64::from(i));
					return Some(if unit.is_empty() {
						Prop::Undefined
					} else {
						Prop::Value(Item::Str(unit))
					});
				}
				if key == JsStr::from_str("length") {
					return Some(Prop::Value(Item::Num(s.len_code_units() as f64)));
				}
				("String", "\"\"", STRING_METHODS)
			}
		};
		let Some(key) = key.as_str() else {
			return Some(Prop::Undefined);
		};
		Some(match key {
			"__proto__" => Prop::Proto(proto),
			"constructor" => Prop::Method(ctor),
			// same function as `trimStart`, `trimEnd`
			"trimLeft" if matches!(self, Self::Str(_)) => Prop::Method("trimStart"),
			"trimRight" if matches!(self, Self::Str(_)) => Prop::Method("trimEnd"),
			_ => match methods.iter().chain(OBJECT_METHODS).find(|&&m| m == key) {
				Some(name) => Prop::Method(name),
				None => Prop::Undefined,
			},
		})
	}

	/// Converts `self` to a number, matching JavaScript `Number(item)`.
	///
	/// Returns `None` if the conversion throws a `TypeError`:
	/// - An object with an own `"toString"` key throws (see
	///   [`push_string`](Self::push_string)).
	/// - An array is first converted via `String(array)` and throws if any
	///   element (at any depth) throws.
	/// - Plain objects without an own `"toString"` key return `Some(f64::NAN)`.
	pub(crate) fn to_number(&self) -> Option<f64> {
		Some(match self {
			Self::Null => 0.0,
			Self::Bool(b) => f64::from(u8::from(*b)),
			Self::Str(s) => to_number(s),
			Self::Num(x) => *x,
			// `Number(String(array))`
			Self::Array(raw) => {
				let mut text = JsString::new();
				// no number has a `,`: one is as good as all elements
				JsonParser { rest: raw }.stringify_js(&mut text, |text| {
					text.clear();
					text.push_str(",");
					true
				})?;
				to_number(&text)
			}
			Self::Object(raw) if has_own_to_string(raw) => return None,
			Self::Object(_) => f64::NAN,
		})
	}

	/// Appends the JavaScript `String(item)` representation of `self` to `out`.
	///
	/// Returns `None` if the conversion throws a `TypeError`, and otherwise whether
	/// the appended bytes fit within `limit`. An array stops at the first element
	/// past it. Unless `Some(true)` is returned, `out` may hold partial output.
	///
	/// # Why objects can throw
	///
	/// In a parsed JSON object, an own `"toString"` key always holds a
	/// non-callable JSON value (not a function), and its inherited `valueOf`
	/// returns the object itself. Because neither method yields a primitive,
	/// JavaScript `ToPrimitive` throws a `TypeError`. Arrays are flattened via
	/// `Array.prototype.join(",")` and throw if any element at any depth throws.
	pub(crate) fn push_string(&self, out: &mut JsString, limit: usize) -> Option<bool> {
		let end = out.len().saturating_add(limit);
		match self {
			Self::Str(s) => out.push_str(s),
			Self::Num(x) => push_number(out, *x),
			Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
			Self::Null => out.push_str("null"),
			Self::Array(raw) => {
				let whole = JsonParser { rest: raw }.stringify_js(out, |out| {
					out.push_str(",");
					out.len() <= end
				})?;
				return Some(whole && out.len() <= end);
			}
			Self::Object(raw) if has_own_to_string(raw) => return None,
			Self::Object(_) => out.push_str("[object Object]"),
		}
		Some(out.len() <= end)
	}

	/// Appends the normalized JavaScript `JSON.stringify(item)` representation
	/// of `self` to `out`.
	///
	/// Returns `None` if that takes more than `limit` bytes, and stops at the first
	/// element past them. A value that a repeated key replaces counts as written.
	///
	/// Non-finite numbers (`NaN`, `±Infinity`) serialize as `"null"`. Strings are
	/// quoted with unpaired surrogates escaped as `\uXXXX`. Objects deduplicate
	/// keys (keeping first position and last value) and place array-index keys
	/// first in ascending numeric order.
	pub(crate) fn push_json(&self, out: &mut JsString, limit: usize) -> Option<()> {
		let end = out.len().saturating_add(limit);
		match self {
			Self::Str(s) => JsonWriter { out, limit: end }.push_quoted(s)?,
			Self::Num(x) if x.is_finite() => push_number(out, *x),
			Self::Num(_) | Self::Null => out.push_str("null"),
			Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
			Self::Array(raw) | Self::Object(raw) => {
				JsonParser { rest: raw }.stringify(out, end)?;
			}
		}
		(out.len() <= end).then_some(())
	}

	/// Simulates strict-mode JavaScript `self[key] = value` (`None` means
	/// `undefined`) and appends the resulting `JSON.stringify` output to `out`.
	///
	/// Return value:
	/// - `Some(true)`: assignment succeeded and the appended bytes fit within
	///   `limit`.
	/// - `Some(false)`: assignment succeeded, but the output exceeded (or would
	///   exceed) `limit` bytes. Large array expansions are rejected before
	///   allocating holes.
	/// - `None`: the assignment threw a JavaScript error (`TypeError` for `null`
	///   or non-`__proto__` keys on primitives; `RangeError` for an invalid
	///   array `"length"`).
	///
	/// # JavaScript edge cases
	///
	/// - On [`Item::Array`]: writing past the end fills holes with `null`,
	///   assigning `None` (`undefined`) writes `null`, setting `"length"` resizes
	///   or truncates, and non-index keys are ignored by `JSON.stringify`.
	/// - On [`Item::Bool`], [`Item::Num`], and [`Item::Str`]: assigning to
	///   `"__proto__"` invokes `Object.prototype.__proto__`'s setter, which is a
	///   no-op for string/`undefined` values instead of throwing, so `self` is
	///   serialized unchanged.
	pub(crate) fn push_set(
		&self,
		out: &mut JsString,
		key: &JsStr,
		value: Option<&JsStr>,
		limit: usize,
	) -> Option<bool> {
		let end = out.len().saturating_add(limit);
		let written = match self {
			Self::Object(raw) => {
				JsonParser { rest: raw }.stringify_assigned(out, key, value, end)
			}
			Self::Array(raw) => {
				let mut items = List::parse(raw);
				let old = items.len();
				let set = array_index(key).map(|i| i as usize);
				let len = if let Some(i) = set {
					old.max(i + 1)
				} else if key == JsStr::from_str("length") {
					let len = value.map_or(f64::NAN, to_number);
					// bad length: RangeError
					if !(len == len.trunc() && (0.0..=f64::from(u32::MAX)).contains(&len)) {
						return None;
					}
					len as usize
				} else {
					// other keys: not in JSON
					old
				};
				// `"null,"` is 5 bytes
				let holes = len.saturating_sub(old + usize::from(set.is_some()));
				if holes.saturating_mul(5) > limit {
					return Some(false);
				}
				out.push_str("[");
				for i in 0..len {
					if i > 0 {
						out.push_str(",");
					}
					let item = items.next();
					let item = match set == Some(i) {
						true => value.map(Item::from),
						false => item,
					};
					// holes, `undefined` -> `null`
					let item = item.unwrap_or(Item::Null);
					if item.push_json(out, end.saturating_sub(out.len())).is_none() {
						return Some(false);
					}
				}
				out.push_str("]");
				Some(())
			}
			Self::Bool(_) | Self::Num(_) | Self::Str(_)
				if key == JsStr::from_str("__proto__") =>
			{
				self.push_json(out, limit)
			}
			// strict mode: null/primitives take no props
			_ => return None,
		};
		Some(written.is_some() && out.len() <= end)
	}
}

/// Result of a JavaScript property lookup (`value[key]`) returned by
/// [`Item::get`].
pub(crate) enum Prop<'a> {
	/// Property does not exist (`undefined`).
	Undefined,
	/// Own data value (or `"length"` / string code unit).
	Value(Item<'a>),
	/// Inherited built-in function or constructor, stored by its JS `name`.
	Method(&'static str),
	/// Inherited `__proto__` object, stored as its `JSON.stringify` text
	/// (`"{}"`, `"[]"`, `""""`, `"0"`, or `"false"`).
	Proto(&'static str),
}

impl Prop<'_> {
	/// Returns the JavaScript truthiness (`!!value`) of this property.
	///
	/// `Undefined` and `Null` are `false`; numbers follow [`to_boolean`];
	/// strings are truthy when non-empty; objects, arrays, methods, and
	/// prototypes are always `true`.
	pub(crate) fn is_truthy(&self) -> bool {
		match self {
			Self::Undefined | Self::Value(Item::Null) => false,
			Self::Value(Item::Bool(b)) => *b,
			Self::Value(Item::Num(x)) => to_boolean(*x),
			Self::Value(Item::Str(s)) => !s.is_empty(),
			Self::Value(Item::Array(_) | Item::Object(_)) => true,
			Self::Method(_) | Self::Proto(_) => true,
		}
	}

	/// Appends the CBS display form of this property to `out`. Returns `None` if
	/// that takes more than `limit` bytes.
	///
	/// Matches JavaScript
	/// `typeof v === 'object' ? JSON.stringify(v) : String(v ?? 'null')`:
	/// - [`Prop::Undefined`] and `Item::Null` emit `"null"`.
	/// - Arrays, objects, and [`Prop::Proto`] emit their `JSON.stringify` text.
	/// - Primitives emit their `String(v)` text.
	/// - [`Prop::Method`] emits `"function <name>() { [native code] }"`.
	pub(crate) fn push_display(&self, out: &mut JsString, limit: usize) -> Option<()> {
		let end = out.len().saturating_add(limit);
		match self {
			Self::Undefined => out.push_str("null"),
			Self::Value(item @ (Item::Array(_) | Item::Object(_))) => {
				return item.push_json(out, limit);
			}
			Self::Value(item) => {
				item.push_string(out, limit).expect("primitives convert");
			}
			Self::Method(name) => {
				out.push_str("function ");
				out.push_utf8(name);
				out.push_str("() { [native code] }");
			}
			Self::Proto(json) => out.push_str(json),
		}
		(out.len() <= end).then_some(())
	}
}

/// Builds a JSON array into a buffer one element at a time under a byte limit.
///
/// [`Self::new`] writes `[`, each `push_*` method appends one element (with a
/// leading `,` after the first), and [`Self::finish`] writes `]`. Every step
/// returns `None` if the output would exceed the configured byte limit.
///
/// Matches RisuAI's `makeArray` escaping: top-level string elements replace `::`
/// with `\u003A\u003A` before quoting so values do not collide with CBS argument
/// separators.
pub(crate) struct ItemsWriter<'a> {
	/// Bounded writer over the target buffer.
	writer: JsonWriter<'a>,
	/// Scratch buffer reused for the text of non-string elements.
	scratch: JsString,
	/// Whether no element has been appended yet.
	empty: bool,
}

impl<'a> ItemsWriter<'a> {
	/// Opens the array by appending `[` to `out`, allowing at most `limit`
	/// additional bytes for the whole array.
	pub(crate) fn new(out: &'a mut JsString, limit: usize) -> Option<Self> {
		let mut writer = JsonWriter::new(out, limit);
		writer.push(b"[")?;
		Some(Self { writer, scratch: JsString::new(), empty: true })
	}

	/// Closes the array by appending `]`.
	pub(crate) fn finish(mut self) -> Option<()> {
		self.writer.push(b"]")
	}

	/// Appends `s` as a JSON-quoted string element, replacing every `::` with
	/// the literal `\u003A\u003A` first.
	pub(crate) fn push_str(&mut self, s: &JsStr) -> Option<()> {
		self.push_comma()?;
		if s.contains("::") {
			return self.writer.push_quoted(&s.replace_all("::", "\\u003A\\u003A"));
		}
		self.writer.push_quoted(s)
	}

	/// Appends `item` as an element: [`Item::Str`] as [`ItemsWriter::push_str`]
	/// does, and any other item as its [`Item::push_json`] text.
	pub(crate) fn push_item(&mut self, item: &Item<'_>) -> Option<()> {
		if let Item::Str(s) = item {
			return self.push_str(s);
		}
		self.push_comma()?;
		self.scratch.clear();
		let left = self.writer.limit - self.writer.out.len();
		item.push_json(&mut self.scratch, left)?;
		self.writer.push(self.scratch.as_bytes())
	}

	/// Appends `,` unless the next element is the first.
	fn push_comma(&mut self) -> Option<()> {
		if !self.empty {
			self.writer.push(b",")?;
		}
		self.empty = false;
		Some(())
	}
}

/// The elements of a list argument, matching RisuAI's `parseArray`: those of a
/// JSON array, or the pieces between `§` of any other text.
///
/// Reads one element at a time, so a long list takes no memory of its own.
#[derive(Clone)]
pub(crate) enum List<'a> {
	/// A validated JSON array.
	Array {
		/// Cursor before the next element.
		parser: JsonParser<'a>,
		/// Elements not read yet.
		left: usize,
	},
	/// The pieces of a text that is no JSON array.
	Pieces(JsSplit<'a>),
}

impl<'a> List<'a> {
	/// Reads `s` as a list, validating the full syntax of a JSON array.
	pub(crate) fn parse(s: &'a JsStr) -> Self {
		let Some(left) = count_array(s) else {
			return Self::Pieces(s.split("§"));
		};
		let mut parser = JsonParser { rest: s };
		parser.skip_whitespace();
		parser.skip(1); // `[`
		Self::Array { parser, left }
	}

	/// Counts the elements not read yet.
	pub(crate) fn len(&self) -> usize {
		match self {
			Self::Array { left, .. } => *left,
			Self::Pieces(pieces) => pieces.clone().count(),
		}
	}
}

impl<'a> Iterator for List<'a> {
	type Item = Item<'a>;

	fn next(&mut self) -> Option<Item<'a>> {
		match self {
			Self::Array { parser, left } => {
				*left = left.checked_sub(1)?;
				parser.skip_whitespace();
				let item = parser.read_val().expect("valid array");
				parser.skip_whitespace();
				parser.advance(b',');
				Some(item)
			}
			Self::Pieces(pieces) => pieces.next().map(Item::from),
		}
	}
}

/// Collects the elements of a JSON array with [`List`]. Returns `None` if `s` is
/// not a valid JSON array (including valid non-array JSON values).
#[cfg(test)]
fn parse(s: &JsStr) -> Option<Vec<Item<'_>>> {
	count_array(s).map(|_| List::parse(s).collect())
}

/// Looks up `key` on an object with no own properties, matching JavaScript
/// `({})[key]`: only members inherited from `Object.prototype` exist.
///
/// Returns [`Prop::Proto`] for `"__proto__"`, [`Prop::Method`] for
/// `"constructor"` and the [`OBJECT_METHODS`], and `None` for every other
/// key (`undefined`). Agrees with [`Item::get`] on an empty object, without
/// parsing one.
pub(crate) fn inherited(key: &JsStr) -> Option<Prop<'static>> {
	Some(match key.as_bytes() {
		b"__proto__" => Prop::Proto("{}"),
		b"constructor" => Prop::Method("Object"),
		key => Prop::Method(OBJECT_METHODS.iter().find(|m| m.as_bytes() == key)?),
	})
}

/// Counts the elements of a valid JSON array without decoding or allocating
/// [`Item`] values.
///
/// Validates the full array syntax using [`JsonParser::skip_val`]. Returns
/// `None` if `s` is not a valid JSON array.
pub(crate) fn count_array(s: &JsStr) -> Option<usize> {
	// `Vec<()>` never allocates
	JsonParser::parse(s, JsonParser::skip_val).map(|items| items.len())
}

/// Appends `items` to `out` as a JSON array of quoted strings (`["..."]`),
/// returning `None` if the appended bytes would exceed `limit`.
pub(crate) fn push_array<'s>(
	out: &mut JsString,
	items: impl IntoIterator<Item = &'s JsStr>,
	limit: usize,
) -> Option<()> {
	let mut writer = JsonWriter::new(out, limit);
	writer.push(b"[")?;
	for (i, item) in items.into_iter().enumerate() {
		if i > 0 {
			writer.push(b",")?;
		}
		writer.push_quoted(item)?;
	}
	writer.push(b"]")
}

/// Appends the normalized `JSON.stringify` output of an object built by
/// assigning string `pairs` (`key`, `value`) in order to `{}`.
///
/// Returns `None` if the appended bytes would exceed `limit`. Duplicate keys
/// keep their first-seen position and last value, and array-index keys are
/// sorted first in ascending numeric order. Entries with key `"__proto__"` are
/// skipped because assigning a string to inherited `__proto__` is a no-op in
/// JavaScript.
pub(crate) fn push_object<'s>(
	out: &mut JsString,
	pairs: impl IntoIterator<Item = (&'s JsStr, &'s JsStr)>,
	limit: usize,
) -> Option<()> {
	let mut writer = JsonWriter::new(out, limit);
	let mut moves = Moves::default();
	let mut object = Object::new(writer.out.len(), &moves);
	writer.push(b"{")?;
	for (key, value) in pairs {
		if key == JsStr::from_str("__proto__") {
			continue;
		}
		if !object.members.is_empty() {
			writer.push(b",")?;
		}
		let at = writer.out.len();
		writer.push_quoted(key)?;
		object.push_key(writer.out, at);
		writer.push(b":")?;
		writer.push_quoted(value)?;
	}
	// check room for closing `}`
	if writer.out.len() == writer.limit {
		return None;
	}
	object.close(writer.out, &mut moves);
	moves.apply(0, writer.out);
	Some(())
}

/// Tracks an open JSON object being written into an output buffer so its keys
/// can be deduplicated and reordered on [`Object::close`] when needed.
struct Object {
	/// Byte offset of the opening `{` in the output buffer.
	start: usize,
	/// `true` if any recorded key is a canonical JavaScript array index.
	indexed: bool,
	/// `(key_start, colon_offset)` byte positions in the output buffer for each
	/// written member, where `&out[key_start..colon_offset]` is the quoted key.
	members: Vec<(usize, usize)>,
	/// Number of objects [`Moves`] held when this one was opened.
	outside: usize,
}

impl Object {
	/// Creates a tracker for an object whose opening `{` is written at `start`.
	fn new(start: usize, moves: &Moves) -> Self {
		Self { start, indexed: false, members: Vec::new(), outside: moves.objects.len() }
	}

	/// Parses a quoted JSON key (`"..."`) as a canonical JavaScript array index,
	/// returning `None` if it is not a valid index.
	fn index(key: &JsStr) -> Option<u32> {
		array_index(&key[1..key.len() - 1])
	}

	/// Records a quoted key already written at `out[at..out.len()]` (immediately
	/// before the `:` separator).
	fn push_key(&mut self, out: &JsStr, at: usize) {
		self.indexed |= Self::index(&out[at..]).is_some();
		self.members.push((at, out.len()));
	}

	/// Writes `,` (if not the first member), quotes `name`, records its position,
	/// and writes `:`.
	fn push_name(&mut self, out: &mut JsString, name: &JsStr) {
		if !self.members.is_empty() {
			out.push_str(",");
		}
		let at = out.len();
		JsonWriter::new(out, usize::MAX).push_quoted(name).expect("unbounded");
		self.push_key(out, at);
		out.push_str(":");
	}

	/// Returns `true` if the object has duplicate keys or more than 16 members.
	///
	/// Uses an `O(n^2)` pairwise check for `<= 16` members to avoid hash-map
	/// allocation in the common case, and assumes duplicates may exist above 16
	/// members so [`close`](Self::close) uses an `O(n)` [`FxHashMap`] pass.
	fn may_repeat(&self, out: &JsStr) -> bool {
		let key = |&(key, colon): &(usize, usize)| &out[key..colon];
		// skip `O(n^2)` scan above 16 keys
		self.members.len() > 16
			|| self.members.iter().enumerate().any(|(i, member)| {
				self.members[..i].iter().any(|prev| key(prev) == key(member))
			})
	}

	/// Closes the object with `}`. When `JSON.stringify` (`OrdinaryOwnPropertyKeys`)
	/// has the members in another order, records that order in `moves`, which
	/// rewrites the text now or with an object around this one.
	///
	/// - **Fast path**: no array-index keys and no duplicates.
	/// - **Reordering path**: deduplicates keys (keeping first-seen position and
	///   last value) and stably sorts array-index keys first in ascending numeric
	///   order.
	fn close(self, out: &mut JsString, moves: &mut Moves) {
		self.record_order(out, moves);
		// The rewriting costs the length of the object, and the records it frees pay
		// for it: so all of it takes linear time, and the records less room than the text.
		if moves.held_since(self.outside) >= out.len() - self.start {
			moves.apply(self.outside, out);
		}
	}

	/// Writes `}` and records the order of the members in `moves` if it changes.
	fn record_order(&self, out: &mut JsString, moves: &mut Moves) {
		let end = out.len();
		out.push_str("}");
		// already in `JSON.stringify` order
		if !self.indexed && !self.may_repeat(out) {
			return;
		}
		// `(key_start, colon_offset, end)`
		let mut members: Vec<(usize, usize, usize)> = Vec::new();
		let mut seen: FxHashMap<&JsStr, usize> = FxHashMap::default();
		for (i, &(key, colon)) in self.members.iter().enumerate() {
			// drop `,` before next key
			let end = self.members.get(i + 1).map_or(end, |&(next, _)| next - 1);
			match seen.entry(&out[key..colon]) {
				Entry::Occupied(slot) => members[*slot.get()] = (key, colon, end),
				Entry::Vacant(slot) => {
					slot.insert(members.len());
					members.push((key, colon, end));
				}
			}
		}
		// `JSON.stringify` order: index keys first
		if self.indexed {
			members.sort_by_key(|&(key, colon, _)| {
				Self::index(&out[key..colon]).map_or((1, 0), |i| (0, i))
			});
		}
		if members.len() < self.members.len() || !members.is_sorted() {
			let first = moves.members.len();
			moves.members.extend(members.into_iter().map(|(key, _, end)| key..end));
			moves.objects.push((self.start..end, first..moves.members.len()));
		}
	}
}

/// The objects of a written text whose members are to change their order.
///
/// Rewriting nested ones together takes one pass over the text, where one rewriting
/// for each level would copy the innermost text as many times as it is nested.
#[derive(Default)]
struct Moves {
	/// Byte offsets of an object's braces, and the range of its members below.
	/// An object follows the ones inside it.
	objects: Vec<(Range<usize>, Range<usize>)>,
	/// Byte ranges of each `"key":value`, in the final order of their object.
	members: Vec<Range<usize>>,
}

impl Moves {
	/// Bytes the records take from the object at index `first` on.
	fn held_since(&self, first: usize) -> usize {
		let members = self.objects.get(first).map_or(0, |(_, members)| {
			self.members.len() - members.start
		});
		size_of_val(&self.objects[first..]) + members * size_of::<Range<usize>>()
	}

	/// Rewrites the objects from index `from` on, which reach to the end of `out`,
	/// and forgets them.
	fn apply(&mut self, from: usize, out: &mut JsString) {
		let objects = &mut self.objects[from..];
		let Some(kept) = objects.first().map(|(_, members)| members.start) else {
			return;
		};
		objects.sort_unstable_by_key(|(braces, _)| braces.start);
		let first = &objects[0].0;
		let base = first.start;
		let text = out.split_off(base);
		// what is left to write, the next part last; `true` puts `,` before it
		let mut parts = vec![(false, base..base + text.len())];
		while let Some((comma, part)) = parts.pop() {
			if comma {
				out.push_str(",");
			}
			let next = objects.partition_point(|(braces, _)| braces.start < part.start);
			let object = objects.get(next).filter(|(braces, _)| braces.start < part.end);
			let Some((braces, members)) = object else {
				out.push_str(&text[part.start - base..part.end - base]);
				continue;
			};
			// through `{`, then the members, then from `}` on
			out.push_str(&text[part.start - base..braces.start + 1 - base]);
			parts.push((false, braces.end..part.end));
			let members = self.members[members.clone()].iter().enumerate();
			parts.extend(members.rev().map(|(i, member)| (i > 0, member.clone())));
		}
		self.objects.truncate(from);
		self.members.truncate(kept);
	}
}

/// Bounded JSON output writer that rejects writes exceeding a byte budget.
struct JsonWriter<'a> {
	/// Target buffer receiving JSON bytes.
	out: &'a mut JsString,
	/// Maximum allowed total byte length of `out` (`initial_len + budget`).
	limit: usize,
}

impl<'a> JsonWriter<'a> {
	/// Creates a writer that allows at most `limit` additional bytes to be
	/// appended to `out`.
	fn new(out: &'a mut JsString, limit: usize) -> Self {
		let limit = out.len().saturating_add(limit);
		Self { out, limit }
	}

	/// Appends raw WTF-8 bytes to `out`, returning `None` if `out.len()` would
	/// exceed `self.limit`.
	///
	/// Caps `Vec` capacity growth at `self.limit` so bounded writes cannot
	/// trigger large over-allocations.
	#[inline]
	fn push(&mut self, bytes: &[u8]) -> Option<()> {
		let need = self.out.len() + bytes.len();
		if need > self.limit {
			return None;
		}
		// SAFETY: caller passes valid WTF-8 slices separated by ASCII JSON syntax.
		let buf = unsafe { self.out.as_mut_vec() };
		// cap `Vec` growth at `limit`
		if need > buf.capacity() {
			let cap = (buf.capacity() * 2).max(64).clamp(need, self.limit);
			buf.reserve_exact(cap - buf.len());
		}
		buf.extend_from_slice(bytes);
		Some(())
	}

	/// Appends `s` as a JSON-quoted string matching ECMAScript `QuoteJSONString`,
	/// returning `None` if the output would exceed `self.limit`.
	///
	/// Escapes `"`, `\`, control characters (`0x00..=0x1F`, using short escapes
	/// `\b`, `\f`, `\n`, `\r`, `\t` where defined and `\u00XX` otherwise),
	/// and unpaired surrogates (`\uDXXX`). Valid surrogate pairs (supplementary
	/// characters) and non-surrogate characters starting with `0xED`
	/// (`U+D000..=U+D7FF`) are copied unchanged.
	///
	/// Uses [`scan_quoted`] for a fast path that copies plain strings in one
	/// slice when no byte needs escaping.
	fn push_quoted(&mut self, s: &JsStr) -> Option<()> {
		let bytes = s.as_bytes();
		let first = scan_quoted(bytes);
		if first == bytes.len() {
			let need = self.out.len() + bytes.len() + 2;
			if need > self.limit {
				return None;
			}
			// SAFETY: caller passes valid WTF-8 slices separated by ASCII JSON syntax.
			let buf = unsafe { self.out.as_mut_vec() };
			if need > buf.capacity() {
				let cap = (buf.capacity() * 2).max(64).clamp(need, self.limit);
				buf.reserve_exact(cap - buf.len());
			}
			buf.push(b'"');
			buf.extend_from_slice(bytes);
			buf.push(b'"');
			return Some(());
		}
		self.push(b"\"")?;
		let mut at = first;
		let mut from = 0;
		let mut hex;
		while let Some(&b) = bytes.get(at) {
			let escape: &[u8] = match b {
				b'"' => b"\\\"",
				b'\\' => b"\\\\",
				0x8 => b"\\b",
				0xC => b"\\f",
				b'\n' => b"\\n",
				b'\r' => b"\\r",
				b'\t' => b"\\t",
				..0x20 => {
					hex = hex_escape(u16::from(b));
					&hex
				}
				// WTF-8 lone surrogate: `0xED 0xA0..=0xBF`
				0xED if bytes[at + 1] >= 0xA0 => {
					let unit = s[at..].code_units().next().expect("a surrogate");
					self.push(&bytes[from..at])?;
					self.push(&hex_escape(unit))?;
					at += 3;
					from = at;
					at += scan_quoted(&bytes[at..]);
					continue;
				}
				_ => {
					at += 1;
					at += scan_quoted(&bytes[at..]);
					continue;
				}
			};
			self.push(&bytes[from..at])?;
			self.push(escape)?;
			at += 1;
			from = at;
			at += scan_quoted(&bytes[at..]);
		}
		self.push(&bytes[from..])?;
		self.push(b"\"")
	}
}

/// Lightweight cursor over WTF-8 JSON text.
#[derive(Clone, Copy)]
pub(crate) struct JsonParser<'a> {
	/// Unparsed suffix of the input string.
	rest: &'a JsStr,
}

impl<'a> JsonParser<'a> {
	/// Parses a top-level JSON array from `s`, invoking `item` for each element.
	///
	/// Allows surrounding JSON whitespace and returns `None` if the input is not
	/// a valid JSON array or has trailing non-whitespace bytes.
	fn parse<T>(
		s: &'a JsStr,
		mut item: impl FnMut(&mut Self) -> Option<T>,
	) -> Option<Vec<T>> {
		let mut parser = Self { rest: s };
		parser.skip_whitespace();
		parser.advance(b'[').then_some(())?;
		let mut items = Vec::new();
		parser.skip_whitespace();
		if !parser.advance(b']') {
			items.reserve((parser.rest.len() / 8).clamp(4, 64));
			loop {
				parser.skip_whitespace();
				items.push(item(&mut parser)?);
				parser.skip_whitespace();
				if parser.advance(b']') {
					break;
				}
				parser.advance(b',').then_some(())?;
			}
		}
		parser.skip_whitespace();
		parser.rest.is_empty().then_some(items)
	}

	/// Scans a validated JSON object for own member `key`.
	///
	/// Scans the entire object so that when duplicate keys exist, the last
	/// matching value wins (matching JavaScript `JSON.parse`).
	///
	/// # Preconditions
	///
	/// `self.rest` must start with a syntactically valid JSON object (`{...}`).
	fn read_member(&mut self, key: &JsStr) -> Option<Item<'a>> {
		self.skip(1); // `{`
		self.skip_whitespace();
		let mut found = None;
		while self.peek() == Some(b'"') {
			let name = self.read_str().expect("valid key");
			self.skip_whitespace();
			self.skip(1); // `:`
			self.skip_whitespace();
			if *name == *key {
				found = Some(self.read_val().expect("valid value"));
			} else {
				self.skip_val().expect("valid value");
			}
			self.skip_whitespace();
			self.advance(b',');
			self.skip_whitespace();
		}
		found
	}

	/// Returns element `index` of a validated JSON array, or `None` if `index`
	/// is out of bounds.
	///
	/// Skips preceding elements with [`skip_val`](Self::skip_val) without
	/// decoding them.
	///
	/// # Preconditions
	///
	/// `self.rest` must start with a syntactically valid JSON array (`[...]`).
	fn read_element(&mut self, index: usize) -> Option<Item<'a>> {
		self.skip(1); // `[`
		self.skip_whitespace();
		if self.advance(b']') {
			return None;
		}
		for _ in 0..index {
			self.skip_val().expect("valid value");
			self.skip_whitespace();
			if !self.advance(b',') {
				return None;
			}
			self.skip_whitespace();
		}
		Some(self.read_val().expect("valid value"))
	}

	/// Parses one JSON value from `self.rest` and appends its normalized
	/// `JSON.stringify` output to `out`.
	///
	/// Returns `None` on invalid JSON syntax, or if `out` would get longer than `end`
	/// bytes (leaving partial output in `out`). Uses an explicit container stack
	/// (`None` for arrays, `Some(Object)` for objects) so arbitrarily deep nesting is
	/// stack-safe. Short canonical integers (`<= 15` digits) are copied directly via
	/// [`read_int`](Self::read_int).
	fn stringify(&mut self, out: &mut JsString, end: usize) -> Option<()> {
		// `None` for arrays, `Some` for objects
		let mut stack: Vec<Option<Object>> = Vec::new();
		let mut moves = Moves::default();
		loop {
			if out.len() > end {
				return None;
			}
			self.skip_whitespace();
			match self.peek()? {
				b'[' => {
					self.skip(1);
					out.push_str("[");
					self.skip_whitespace();
					if !self.advance(b']') {
						stack.push(None);
						continue;
					}
					out.push_str("]");
				}
				b'{' => {
					self.skip(1);
					let mut object = Object::new(out.len(), &moves);
					out.push_str("{");
					self.skip_whitespace();
					if !self.advance(b'}') {
						self.stringify_key(&mut object, out, end)?;
						stack.push(Some(object));
						continue;
					}
					out.push_str("}");
				}
				b'"' => self.stringify_str(out, end)?,
				b't' => out.push_str(self.read_lit("true")?),
				b'f' => out.push_str(self.read_lit("false")?),
				b'n' => out.push_str(self.read_lit("null")?),
				_ => match self.read_int() {
					Some(int) => out.push_str(int),
					None => {
						let x = self.read_num()?;
						if x.is_finite() {
							push_number(out, x);
						} else {
							out.push_str("null");
						}
					}
				},
			}
			loop {
				let Some(top) = stack.last_mut() else {
					moves.apply(0, out);
					return (out.len() <= end).then_some(());
				};
				self.skip_whitespace();
				if self.advance(b',') {
					out.push_str(",");
					if let Some(object) = top {
						self.stringify_key(object, out, end)?;
					}
					break;
				}
				self.advance(if top.is_some() { b'}' } else { b']' }).then_some(())?;
				match stack.pop().expect("open container") {
					None => out.push_str("]"),
					Some(object) => object.close(out, &mut moves),
				}
			}
		}
	}

	/// Parses one JSON value from `self.rest` and appends its JavaScript
	/// `String(value)` representation to `out`. `comma` writes the `,` between two
	/// elements, and ends the conversion with `Some(false)` by returning `false`.
	///
	/// Returns `None` on invalid JSON syntax or if any encountered object has an
	/// own `"toString"` key (which throws a `TypeError` in JavaScript). Uses a
	/// `depth` counter instead of recursion to flatten nested arrays via
	/// `Array.prototype.join(",")`: `null` prints as `""` inside an array
	/// (`depth > 0`) and as `"null"` at top level (`depth == 0`).
	fn stringify_js(
		&mut self,
		out: &mut JsString,
		mut comma: impl FnMut(&mut JsString) -> bool,
	) -> Option<bool> {
		// `Array.toString` flattens via `join(",")`
		let mut depth = 0usize;
		loop {
			self.skip_whitespace();
			match self.peek()? {
				b'[' => {
					self.skip(1);
					self.skip_whitespace();
					if !self.advance(b']') {
						depth += 1;
						continue;
					}
				}
				b'{' => {
					let start = self.rest;
					self.skip_val()?;
					if has_own_to_string(&start[..start.len() - self.rest.len()]) {
						return None;
					}
					out.push_str("[object Object]");
				}
				b'"' => self.read_str_into(out)?,
				b't' => out.push_str(self.read_lit("true")?),
				b'f' => out.push_str(self.read_lit("false")?),
				b'n' => {
					self.read_lit("null")?;
					// array `join` prints `null` as `""`
					if depth == 0 {
						out.push_str("null");
					}
				}
				_ => push_number(out, self.read_num()?),
			}
			loop {
				if depth == 0 {
					return Some(true);
				}
				self.skip_whitespace();
				if self.advance(b',') {
					if !comma(out) {
						return Some(false);
					}
					break;
				}
				self.advance(b']').then_some(())?;
				depth -= 1;
			}
		}
	}

	/// Parses one object key and its following `:`, appends the normalized
	/// `"key":` text to `out`, and registers the key in `obj`.
	///
	/// Returns `None` if the next token is not a valid JSON string followed by `:`,
	/// or if the key would make `out` longer than `end` bytes.
	fn stringify_key(
		&mut self,
		obj: &mut Object,
		out: &mut JsString,
		end: usize,
	) -> Option<()> {
		self.skip_whitespace();
		(self.peek() == Some(b'"')).then_some(())?;
		let key = out.len();
		self.stringify_str(out, end)?;
		self.skip_whitespace();
		self.advance(b':').then_some(())?;
		obj.push_key(out, key);
		out.push_str(":");
		Some(())
	}

	/// Parses a JSON string literal and re-emits it to `out` with canonical
	/// `JSON.stringify` escaping. Returns `None` if `out` would get longer than
	/// `end` bytes.
	fn stringify_str(&mut self, out: &mut JsString, end: usize) -> Option<()> {
		let s = self.read_str()?;
		JsonWriter { out, limit: end }.push_quoted(&s)
	}

	/// Re-serializes a validated JSON object to `out` after simulating
	/// `object[key] = value` (`None` means `undefined`).
	///
	/// - If `value` is `None`, existing members named `key` are omitted (because
	///   `JSON.stringify` omits `undefined` properties).
	/// - If `value` is `Some`, the first member named `key` gets the new string
	///   value and later ones are omitted. Without such a member, it is appended.
	/// - Assigning a string to `"__proto__"` when the object has no own
	///   `"__proto__"` key is ignored as a no-op, matching JavaScript.
	///
	/// Returns `None` if a member makes `out` longer than `end` bytes.
	///
	/// # Preconditions
	///
	/// `self.rest` must start with a syntactically valid JSON object (`{...}`).
	fn stringify_assigned(
		&mut self,
		out: &mut JsString,
		key: &JsStr,
		value: Option<&JsStr>,
		end: usize,
	) -> Option<()> {
		let mut moves = Moves::default();
		let mut members = Object::new(out.len(), &moves);
		out.push_str("{");
		self.skip(1); // `{`
		self.skip_whitespace();
		let mut seen_key = false;
		while self.peek() == Some(b'"') {
			let name = self.read_str().expect("valid key");
			self.skip_whitespace();
			self.skip(1); // `:`
			self.skip_whitespace();
			let start = self.rest;
			self.skip_val().expect("valid value");
			if *name != *key {
				members.push_name(out, &name);
				let raw = &start[..start.len() - self.rest.len()];
				Self { rest: raw }.stringify(out, end)?;
			} else if let Some(value) = value
				&& !seen_key
			{
				members.push_name(out, key);
				JsonWriter { out, limit: end }.push_quoted(value)?;
			}
			seen_key |= *name == *key;
			self.skip_whitespace();
			self.advance(b',');
			self.skip_whitespace();
		}
		// assigning string to inherited `__proto__` is a no-op
		if let Some(value) = value
			&& !seen_key
			&& key != JsStr::from_str("__proto__")
		{
			members.push_name(out, key);
			JsonWriter { out, limit: end }.push_quoted(value)?;
		}
		members.close(out, &mut moves);
		moves.apply(0, out);
		Some(())
	}

	/// Reads one JSON value from `self.rest` into an [`Item`].
	///
	/// Arrays and objects are validated with [`skip_val`](Self::skip_val) and
	/// returned as raw slices without decoding their contents. Short canonical
	/// integers (`<= 15` digits) are parsed directly without calling `str::parse`.
	/// Returns `None` on invalid JSON syntax.
	fn read_val(&mut self) -> Option<Item<'a>> {
		Some(match self.peek()? {
			b'"' => Item::Str(self.read_str()?),
			b't' => self.read_lit("true").map(|_| Item::Bool(true))?,
			b'f' => self.read_lit("false").map(|_| Item::Bool(false))?,
			b'n' => self.read_lit("null").map(|_| Item::Null)?,
			open @ (b'[' | b'{') => {
				let start = self.rest;
				self.skip_val()?;
				let raw = &start[..start.len() - self.rest.len()];
				if open == b'[' { Item::Array(raw) } else { Item::Object(raw) }
			}
			// `<= 15` digits fit in `f64`
			_ => match self.read_int() {
				Some(int) => {
					let (neg, digits) = match int.as_bytes() {
						[b'-', digits @ ..] => (true, digits),
						digits => (false, digits),
					};
					let n = digits.iter().fold(0, |n, &d| n * 10 + u64::from(d - b'0'));
					Item::Num(if neg { -(n as f64) } else { n as f64 })
				}
				None => Item::Num(self.read_num()?),
			},
		})
	}

	/// Consumes exact literal `lit` from the start of `self.rest` and returns it,
	/// or `None` if `self.rest` does not begin with `lit`.
	fn read_lit(&mut self, lit: &'static str) -> Option<&'static str> {
		self.rest = self.rest.strip_prefix(lit)?;
		Some(lit)
	}

	/// Parses a JSON string literal starting with `"` from `self.rest`.
	///
	/// Returns `Cow::Borrowed` directly into `self.rest` when the string contains
	/// no backslash escapes; otherwise unescapes into a newly allocated
	/// [`JsString`]. Returns `None` if the string is unterminated, contains an
	/// unescaped control byte (`0x00..=0x1F`), or contains an invalid escape.
	fn read_str(&mut self) -> Option<Cow<'a, JsStr>> {
		let s = self.rest;
		let bytes = s.as_bytes();
		let at = 1 + scan_str(&bytes[1..]); // skip `"`
		match *bytes.get(at)? {
			b'"' => {
				self.rest = &s[at + 1..];
				Some(Cow::Borrowed(&s[1..at]))
			}
			b'\\' => {
				let mut out = JsString::new();
				self.read_str_tail(at, &mut out)?;
				Some(Cow::Owned(out))
			}
			_ => None, // `0..=0x1F`
		}
	}

	/// Parses a JSON string literal starting with `"` from `self.rest` and
	/// appends its unescaped contents directly to `out`.
	fn read_str_into(&mut self, out: &mut JsString) -> Option<()> {
		let at = 1 + scan_str(&self.rest.as_bytes()[1..]); // skip `"`
		self.read_str_tail(at, out)
	}

	/// Finishes parsing a JSON string literal whose first special byte (`"`,
	/// `\`, or control byte) is at byte offset `at`, appending unescaped text
	/// to `out` and advancing `self.rest` past the closing `"`.
	fn read_str_tail(&mut self, mut at: usize, out: &mut JsString) -> Option<()> {
		let s = self.rest;
		let bytes = s.as_bytes();
		let mut from = 1; // skip `"`
		loop {
			match *bytes.get(at)? {
				b'"' => {
					out.push_str(&s[from..at]);
					self.rest = &s[at + 1..];
					return Some(());
				}
				b'\\' => {
					out.push_str(&s[from..at]);
					let (unit, len) = self.peek_escape(at)?;
					out.push_code_unit(unit);
					at += len;
					from = at;
				}
				_ => return None, // `0..=0x1F`
			}
			at += scan_str(&bytes[at..]);
		}
	}

	/// Fast-path parser for short canonical JSON integers (`<= 15` digits).
	///
	/// Accepts `"0"` or an optional `'-'` followed by `1..=15` digits with no
	/// leading zero and no following `.`, `e`, or `E`. Rejects `"-0"` because
	/// `JSON.stringify(-0)` is `"0"`. Every accepted value fits exactly in an
	/// IEEE 754 `f64` and is already in canonical `JSON.stringify` form.
	///
	/// Returns `None` without advancing `self.rest` if the number does not match
	/// this fast path.
	fn read_int(&mut self) -> Option<&'a JsStr> {
		let bytes = self.rest.as_bytes();
		let sign = usize::from(bytes.first() == Some(&b'-'));
		let digits = bytes[sign..].iter().take_while(|b| b.is_ascii_digit()).count();
		let canonical = match bytes[sign..] {
			// `-0` is not canonical
			[b'0', ..] => digits == 1 && sign == 0,
			_ => (1..=15).contains(&digits),
		};
		let end = sign + digits;
		(canonical && !matches!(bytes.get(end), Some(b'.' | b'e' | b'E')))
			.then_some(())?;
		let int = &self.rest[..end];
		self.skip(end);
		Some(int)
	}

	/// Validates and parses a JSON number token from `self.rest` into an `f64`.
	///
	/// Overflowing literals (such as `1e400`) parse to `±f64::INFINITY`. Returns
	/// `None` if `self.rest` does not begin with a valid JSON number.
	fn read_num(&mut self) -> Option<f64> {
		let s = self.rest;
		self.skip_num()?;
		let text = &s[..s.len() - self.rest.len()];
		Some(text.as_str().and_then(|s| s.parse().ok()).expect("JSON number"))
	}

	/// Returns the next byte in `self.rest` without advancing the cursor.
	#[inline(always)]
	fn peek(&self) -> Option<u8> {
		self.rest.as_bytes().first().copied()
	}

	/// Parses 4 ASCII hexadecimal digits starting at byte offset `at` in
	/// `self.rest` into a `u16` UTF-16 code unit, or `None` if invalid or short.
	fn peek_hex(&self, at: usize) -> Option<u16> {
		let digits = self.rest.as_bytes().get(at..at + 4)?;
		digits
			.iter()
			.try_fold(0, |unit, &b| Some(unit << 4 | (b as char).to_digit(16)? as u16))
	}

	/// Decodes a JSON string escape sequence starting with `\` at byte offset
	/// `at` in `self.rest`.
	///
	/// Returns `Some((unit, byte_len))`, where `byte_len` is `2` for single-letter
	/// escapes (`\"`, `\\`, `\/`, `\b`, `\f`, `\n`, `\r`, `\t`) and `6`
	/// for `\uXXXX`. Returns `None` for any invalid or truncated escape.
	#[inline(always)]
	fn peek_escape(&self, at: usize) -> Option<(u16, usize)> {
		Some(match *self.rest.as_bytes().get(at + 1)? {
			b'"' => (0x22, 2),
			b'\\' => (0x5C, 2),
			b'/' => (0x2F, 2),
			b'b' => (0x8, 2),
			b'f' => (0xC, 2),
			b'n' => (0xA, 2),
			b'r' => (0xD, 2),
			b't' => (0x9, 2),
			b'u' => (self.peek_hex(at + 2)?, 6),
			_ => return None,
		})
	}

	/// Consumes ASCII byte `b` if it is next in `self.rest`, returning `true`
	/// if consumed.
	#[inline(always)]
	fn advance(&mut self, b: u8) -> bool {
		let hit = self.peek() == Some(b);
		self.skip(usize::from(hit));
		hit
	}

	/// Advances `self.rest` forward by `len` bytes (must lie on a code-unit
	/// boundary).
	#[inline(always)]
	fn skip(&mut self, len: usize) {
		self.rest = &self.rest[len..];
	}

	/// Advances past any leading RFC 8259 JSON whitespace (` `, `\t`, `\n`,
	/// `\r`).
	///
	/// Other JavaScript whitespace characters (such as `\u{000B}` or `\u{00A0}`)
	/// are not valid JSON whitespace and are not skipped.
	#[inline(always)]
	fn skip_whitespace(&mut self) {
		let bytes = self.rest.as_bytes();
		if !matches!(bytes.first(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
			return;
		}
		let len = bytes
			.iter()
			.take_while(|&&b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
			.count();
		self.skip(len);
	}

	/// Advances past one or more ASCII decimal digits, returning `true` if at
	/// least one digit was consumed.
	fn skip_digits(&mut self) -> bool {
		let len = self.rest.as_bytes().iter().take_while(|b| b.is_ascii_digit()).count();
		self.skip(len);
		len > 0
	}

	/// Validates and skips an object member prefix (`"key":` with optional
	/// surrounding JSON whitespace).
	fn skip_key(&mut self) -> Option<()> {
		self.skip_whitespace();
		(self.peek() == Some(b'"')).then_some(())?;
		self.skip_str()?;
		self.skip_whitespace();
		self.advance(b':').then_some(())
	}

	/// Validates and advances past one complete JSON value in `self.rest`.
	///
	/// Uses an explicit container stack (`false` for arrays, `true` for objects)
	/// instead of recursion so deeply nested values never overflow the stack.
	/// Returns `None` on any JSON syntax error.
	fn skip_val(&mut self) -> Option<()> {
		// `false` for arrays, `true` for objects
		let mut stack: Vec<bool> = Vec::new();
		loop {
			self.skip_whitespace();
			match self.peek()? {
				b'[' => {
					self.skip(1);
					self.skip_whitespace();
					if !self.advance(b']') {
						stack.push(false);
						continue;
					}
				}
				b'{' => {
					self.skip(1);
					self.skip_whitespace();
					if !self.advance(b'}') {
						self.skip_key()?;
						stack.push(true);
						continue;
					}
				}
				b'"' => self.skip_str()?,
				b't' => {
					self.read_lit("true")?;
				}
				b'f' => {
					self.read_lit("false")?;
				}
				b'n' => {
					self.read_lit("null")?;
				}
				_ => self.skip_num()?,
			}
			loop {
				let Some(&object) = stack.last() else {
					return Some(());
				};
				self.skip_whitespace();
				if self.advance(b',') {
					if object {
						self.skip_key()?;
					}
					break;
				}
				self.advance(if object { b'}' } else { b']' }).then_some(())?;
				stack.pop();
			}
		}
	}

	/// Validates and advances past a JSON string literal starting with `"`.
	///
	/// Uses [`scan_str`] to skip plain runs and validates all escape sequences
	/// and absence of unescaped control bytes (`0x00..=0x1F`).
	fn skip_str(&mut self) -> Option<()> {
		let bytes = self.rest.as_bytes();
		let mut at = 1; // skip `"`
		loop {
			at += scan_str(&bytes[at..]);
			match *bytes.get(at)? {
				b'"' => {
					self.skip(at + 1);
					return Some(());
				}
				b'\\' => at += self.peek_escape(at)?.1,
				_ => return None, // `0..=0x1F`
			}
		}
	}

	/// Validates and advances past a JSON number according to RFC 8259 grammar:
	/// optional `-`, integer part without leading zeros, optional `.digits`, and
	/// optional `[e|E][+|-]digits`.
	fn skip_num(&mut self) -> Option<()> {
		self.advance(b'-');
		// JSON forbids leading `0` before digits
		if !self.advance(b'0') && !self.skip_digits() {
			return None;
		}
		if self.advance(b'.') && !self.skip_digits() {
			return None;
		}
		if self.advance(b'e') || self.advance(b'E') {
			let _ = self.advance(b'+') || self.advance(b'-');
			self.skip_digits().then_some(())?;
		}
		Some(())
	}
}

/// Parses `key` as a canonical JavaScript array index (`0..=2^32 - 2`).
///
/// Matches ECMAScript's array index definition: `"0"` or ASCII digits with no
/// leading zero whose numeric value is strictly less than `u32::MAX`
/// (`4294967295` is not an array index).
fn array_index(key: &JsStr) -> Option<u32> {
	key.as_str()
		.filter(|s| *s == "0" || !s.starts_with('0'))
		.filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
		.and_then(|s| s.parse::<u32>().ok())
		// JS array index is `< 2^32 - 1`
		.filter(|&i| i < u32::MAX)
}

/// Formats a UTF-16 code unit as a 6-byte lowercase JSON Unicode escape
/// (`\uXXXX`).
fn hex_escape(unit: u16) -> [u8; 6] {
	let hex = |shift: u16| b"0123456789abcdef"[usize::from(unit >> shift & 0xF)];
	[b'\\', b'u', hex(12), hex(8), hex(4), hex(0)]
}

/// Returns the byte offset of the first byte in `bytes` that ends a plain
/// JSON input string run (`"`, `\`, or a control byte `< 0x20`), or
/// `bytes.len()` if none is found.
#[inline(always)]
fn scan_str(bytes: &[u8]) -> usize {
	scan_plain::<false>(bytes)
}

/// Like [`scan_str`], but also stops at byte `0xED` (the WTF-8 lead byte of
/// `U+D000..=U+DFFF`, which includes all surrogates) so
/// [`JsonWriter::push_quoted`] can escape unpaired surrogates.
#[inline(always)]
fn scan_quoted(bytes: &[u8]) -> usize {
	scan_plain::<true>(bytes)
}

/// Scans `bytes` in 8-byte SWAR words and returns the offset of the first
/// special byte (`< 0x20`, `"`, `\`, and `0xED` when `SURRO` is `true`), or
/// `bytes.len()` if none is found.
///
/// Uses a branchless const bitmask (`0u64.wrapping_sub(u64::from(SURRO))`) to
/// enable or disable `0xED` detection at compile time. In little-endian layout,
/// `m.trailing_zeros() >> 3` directly yields the byte lane index of the first
/// match.
#[inline(always)]
fn scan_plain<const SURRO: bool>(bytes: &[u8]) -> usize {
	let mut i = 0;
	while i + 8 <= bytes.len() {
		let w = u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
		let mut m = has_lt_0x20(w)
			| has_zero(w ^ 0x2222_2222_2222_2222) // `"`
			| has_zero(w ^ 0x5C5C_5C5C_5C5C_5C5C); // `\`
		m |= has_zero(w ^ 0xEDED_EDED_EDED_EDED) & 0u64.wrapping_sub(u64::from(SURRO));
		if m != 0 {
			return i + (m.trailing_zeros() as usize >> 3);
		}
		i += 8;
	}
	while i < bytes.len() {
		let b = bytes[i];
		if b < 0x20 || b == b'"' || b == b'\\' || (SURRO && b == 0xED) {
			return i;
		}
		i += 1;
	}
	bytes.len()
}

/// Returns `true` if a validated raw JSON object (`{...}`) defines an own
/// `"toString"` property.
///
/// Used by [`Item::push_string`], [`Item::to_number`], and
/// [`JsonParser::stringify_js`] to detect JavaScript `TypeError` during
/// primitive conversion.
fn has_own_to_string(raw: &JsStr) -> bool {
	JsonParser { rest: raw }.read_member(JsStr::from_str("toString")).is_some()
}

/// SWAR helper that sets bit 7 (`0x80`) of each byte lane in `x` that equals
/// `0x00`, and clears all other bits.
///
/// Subtracting `0x01` from a `0x00` byte borrows into bit 7 while `!x` ensures
/// the original byte did not already have bit 7 set.
#[inline(always)]
const fn has_zero(x: u64) -> u64 {
	x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080
}

/// SWAR helper that sets bit 7 (`0x80`) of each byte lane in `w` whose value is
/// strictly less than `0x20`, and clears all other bits.
///
/// Subtracting `0x20` sets bit 7 via borrow for `0x00..=0x1F`, leaves bit 7
/// clear for `0x20..=0x7F`, and `!w` clears bit 7 for `0x80..=0xFF`.
#[inline(always)]
const fn has_lt_0x20(w: u64) -> u64 {
	// SWAR: high bit set if byte < 0x20
	w.wrapping_sub(0x2020_2020_2020_2020) & !w & 0x8080_8080_8080_8080
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Container nesting depth used by [`deep_nesting_is_stack_safe`] (reduced
	/// under Miri).
	const DEEP: usize = if cfg!(miri) { 1_000 } else { 100_000 };

	/// Maximum string length for the exhaustive [`JSON_SYNTAX`] sweep (reduced
	/// under Miri).
	const SHORT_LEN: usize = if cfg!(miri) { 2 } else { 3 };

	/// Iteration count for randomized tests (reduced under Miri).
	const ITERATIONS: usize = if cfg!(miri) { 30 } else { 3_000 };

	/// Alphabet of JSON syntax characters used by [`short_texts`] for exhaustive
	/// short-input testing.
	const JSON_SYNTAX: &[char] = &[
		'0', '1', '-', '+', '.', 'e', '[', ']', '{', '}', ',', ':', '"', '\\', 'u', 'n',
		' ', '\t',
	];

	/// Node 26 test vectors for `JSON.stringify(JSON.parse(text))`, or `None`
	/// when `JSON.parse` throws a `SyntaxError`.
	const STRINGIFY: &[(&str, Option<&str>)] = &[
		("null", Some("null")),
		("true", Some("true")),
		("false", Some("false")),
		("0", Some("0")),
		("-0", Some("0")),
		("1.0", Some("1")),
		("1.50", Some("1.5")),
		("1e2", Some("100")),
		("1E+2", Some("100")),
		("1e-7", Some("1e-7")),
		("0.000001", Some("0.000001")),
		("1e21", Some("1e+21")),
		("1e400", Some("null")),
		("-1e400", Some("null")),
		("123456789012345", Some("123456789012345")),
		("1234567890123456", Some("1234567890123456")),
		("123456789012345678901", Some("123456789012345680000")),
		("9007199254740993", Some("9007199254740992")),
		("5e-324", Some("5e-324")),
		("  1  ", Some("1")),
		("\t[1]\n", Some("[1]")),
		("\"\"", Some("\"\"")),
		("\"abc\"", Some("\"abc\"")),
		("\"\\ud83d\\ude00\"", Some("\"😀\"")),
		("\"\\ud800\"", Some("\"\\ud800\"")),
		("\"\\udc00\\ud800\"", Some("\"\\udc00\\ud800\"")),
		("\"\\u2028\\u2029\"", Some("\"\u{2028}\u{2029}\"")),
		("\"\\u0007\\u001f\\u007f\"", Some("\"\\u0007\\u001f\u{7f}\"")),
		("\"\\/\\b\\f\\n\\r\\t\\\"\\\\\"", Some("\"/\\b\\f\\n\\r\\t\\\"\\\\\"")),
		("\"😀é\"", Some("\"😀é\"")),
		("\"힣\"", Some("\"힣\"")),
		("\"\\ud7ff\\ud000\"", Some("\"퟿퀀\"")),
		(
			"\"a plain sentence longer than eight bytes, with 힣, 😀, \\u0007 and \\ud800 inside\"",
			Some(
				"\"a plain sentence longer than eight bytes, with 힣, 😀, \\u0007 and \\ud800 inside\"",
			),
		),
		("[]", Some("[]")),
		("[ ]", Some("[]")),
		("[1,2,3]", Some("[1,2,3]")),
		("[[[]]]", Some("[[[]]]")),
		(
			"[[1,[2,[3,null]]],{\"a\":1},\"x\",true,null]",
			Some("[[1,[2,[3,null]]],{\"a\":1},\"x\",true,null]"),
		),
		("[1e400,-0,1.0]", Some("[null,0,1]")),
		("{}", Some("{}")),
		("{ }", Some("{}")),
		("{\"a\":1}", Some("{\"a\":1}")),
		("{\"b\":1,\"a\":2,\"1\":3,\"0\":4}", Some("{\"0\":4,\"1\":3,\"b\":1,\"a\":2}")),
		("{\"a\":1,\"b\":2,\"a\":3}", Some("{\"a\":3,\"b\":2}")),
		("{\"__proto__\":1}", Some("{\"__proto__\":1}")),
		("{\"__proto__\":{\"x\":1}}", Some("{\"__proto__\":{\"x\":1}}")),
		(
			"{\"4294967294\":1,\"4294967295\":2,\"1\":3}",
			Some("{\"1\":3,\"4294967294\":1,\"4294967295\":2}"),
		),
		(
			"{\"01\":1,\"1\":2,\"-1\":3,\"1.5\":4}",
			Some("{\"1\":2,\"01\":1,\"-1\":3,\"1.5\":4}"),
		),
		(
			"{\"a\":{\"b\":{\"c\":[1,{\"d\":2,\"d\":3}]}}}",
			Some("{\"a\":{\"b\":{\"c\":[1,{\"d\":3}]}}}"),
		),
		("{\"\\u0061\":1,\"a\":2}", Some("{\"a\":2}")),
		(
			"{\"k0\":17,\"k1\":18,\"k2\":19,\"k3\":3,\"k4\":4,\"k5\":5,\"k6\":6,\"k7\":7,\"k8\":8,\"k9\":9,\"k10\":10,\"k11\":11,\"k12\":12,\"k13\":13,\"k14\":14,\"k15\":15,\"k16\":16,\"k0\":99}",
			Some(
				"{\"k0\":99,\"k1\":18,\"k2\":19,\"k3\":3,\"k4\":4,\"k5\":5,\"k6\":6,\"k7\":7,\"k8\":8,\"k9\":9,\"k10\":10,\"k11\":11,\"k12\":12,\"k13\":13,\"k14\":14,\"k15\":15,\"k16\":16}",
			),
		),
		("", None),
		(" ", None),
		("\u{b}1", None),
		("\u{a0}1", None),
		("01", None),
		("-", None),
		("1.", None),
		(".1", None),
		("1e", None),
		("+1", None),
		("--1", None),
		("NaN", None),
		("Infinity", None),
		("'a'", None),
		("\"\\x41\"", None),
		("\"\\u12\"", None),
		("\"a\nb\"", None),
		("\"\\ud83d\\u\"", None),
		("[1,]", None),
		("[,1]", None),
		("[1 2]", None),
		("[", None),
		("]", None),
		("{\"a\":1,}", None),
		("{\"a\" 1}", None),
		("{a:1}", None),
		("{\"a\":1", None),
		("[1]x", None),
		("nul", None),
		("truee", None),
	];

	/// Node 26 test vectors mapping `(json_text, String(v), Number(v))`, with
	/// `None` when the conversion throws a `TypeError`.
	const CONVERT: &[(&str, Option<&str>, Option<&str>)] = &[
		("null", Some("null"), Some("0")),
		("true", Some("true"), Some("1")),
		("false", Some("false"), Some("0")),
		("0", Some("0"), Some("0")),
		("-0", Some("0"), Some("0")),
		("1e400", Some("Infinity"), Some("Infinity")),
		("\"\"", Some(""), Some("0")),
		("\"  \"", Some("  "), Some("0")),
		("\" 12 \"", Some(" 12 "), Some("12")),
		("\"0x1f\"", Some("0x1f"), Some("31")),
		("\"abc\"", Some("abc"), Some("NaN")),
		("\"😀\"", Some("😀"), Some("NaN")),
		("[]", Some(""), Some("0")),
		("[null]", Some(""), Some("0")),
		("[[]]", Some(""), Some("0")),
		("[1,2]", Some("1,2"), Some("NaN")),
		("[\" 12 \"]", Some(" 12 "), Some("12")),
		("[[\"0x1f\"]]", Some("0x1f"), Some("31")),
		(
			"[[1,[2,[3,null]]],{\"a\":1},\"x\",true,null]",
			Some("1,2,3,,[object Object],x,true,"),
			Some("NaN"),
		),
		("{}", Some("[object Object]"), Some("NaN")),
		("{\"a\":1}", Some("[object Object]"), Some("NaN")),
		("{\"valueOf\":1}", Some("[object Object]"), Some("NaN")),
		("{\"toString\":1}", None, None),
		("{\"toString\":null,\"a\":1}", None, None),
		("{\"a\":{\"toString\":1}}", Some("[object Object]"), Some("NaN")),
		("[1,{\"toString\":1}]", None, None),
		("[[{\"toString\":1}]]", None, None),
		("[{\"a\":{\"toString\":1}}]", Some("[object Object]"), Some("NaN")),
		("[{\"valueOf\":1}]", Some("[object Object]"), Some("NaN")),
	];

	/// Node 26 test vectors for `JSON.parse(text)[key]`, pairing its CBS display
	/// form (`typeof v === 'object' ? JSON.stringify(v) : String(v ?? 'null')`)
	/// with `!!v`, or `None` when property access throws a `TypeError`.
	const GET: &[GetCase] = &[
		("null", "0", None),
		("null", "1", None),
		("null", "2", None),
		("null", "3", None),
		("null", "01", None),
		("null", "-1", None),
		("null", "4294967295", None),
		("null", "length", None),
		("null", "a", None),
		("null", "b", None),
		("null", "t", None),
		("null", "f", None),
		("null", "o", None),
		("null", "", None),
		("null", "__proto__", None),
		("null", "constructor", None),
		("null", "toString", None),
		("null", "hasOwnProperty", None),
		("null", "trimLeft", None),
		("null", "trimRight", None),
		("null", "toFixed", None),
		("null", "map", None),
		("null", "isWellFormed", None),
		("null", "foo", None),
		("true", "0", Some(("null", false))),
		("true", "1", Some(("null", false))),
		("true", "2", Some(("null", false))),
		("true", "3", Some(("null", false))),
		("true", "01", Some(("null", false))),
		("true", "-1", Some(("null", false))),
		("true", "4294967295", Some(("null", false))),
		("true", "length", Some(("null", false))),
		("true", "a", Some(("null", false))),
		("true", "b", Some(("null", false))),
		("true", "t", Some(("null", false))),
		("true", "f", Some(("null", false))),
		("true", "o", Some(("null", false))),
		("true", "", Some(("null", false))),
		("true", "__proto__", Some(("false", true))),
		("true", "constructor", Some(("function Boolean() { [native code] }", true))),
		("true", "toString", Some(("function toString() { [native code] }", true))),
		(
			"true",
			"hasOwnProperty",
			Some(("function hasOwnProperty() { [native code] }", true)),
		),
		("true", "trimLeft", Some(("null", false))),
		("true", "trimRight", Some(("null", false))),
		("true", "toFixed", Some(("null", false))),
		("true", "map", Some(("null", false))),
		("true", "isWellFormed", Some(("null", false))),
		("true", "foo", Some(("null", false))),
		("1.5", "0", Some(("null", false))),
		("1.5", "1", Some(("null", false))),
		("1.5", "2", Some(("null", false))),
		("1.5", "3", Some(("null", false))),
		("1.5", "01", Some(("null", false))),
		("1.5", "-1", Some(("null", false))),
		("1.5", "4294967295", Some(("null", false))),
		("1.5", "length", Some(("null", false))),
		("1.5", "a", Some(("null", false))),
		("1.5", "b", Some(("null", false))),
		("1.5", "t", Some(("null", false))),
		("1.5", "f", Some(("null", false))),
		("1.5", "o", Some(("null", false))),
		("1.5", "", Some(("null", false))),
		("1.5", "__proto__", Some(("0", true))),
		("1.5", "constructor", Some(("function Number() { [native code] }", true))),
		("1.5", "toString", Some(("function toString() { [native code] }", true))),
		(
			"1.5",
			"hasOwnProperty",
			Some(("function hasOwnProperty() { [native code] }", true)),
		),
		("1.5", "trimLeft", Some(("null", false))),
		("1.5", "trimRight", Some(("null", false))),
		("1.5", "toFixed", Some(("function toFixed() { [native code] }", true))),
		("1.5", "map", Some(("null", false))),
		("1.5", "isWellFormed", Some(("null", false))),
		("1.5", "foo", Some(("null", false))),
		("\"abc\"", "0", Some(("a", true))),
		("\"abc\"", "1", Some(("b", true))),
		("\"abc\"", "2", Some(("c", true))),
		("\"abc\"", "3", Some(("null", false))),
		("\"abc\"", "01", Some(("null", false))),
		("\"abc\"", "-1", Some(("null", false))),
		("\"abc\"", "4294967295", Some(("null", false))),
		("\"abc\"", "length", Some(("3", true))),
		("\"abc\"", "a", Some(("null", false))),
		("\"abc\"", "b", Some(("null", false))),
		("\"abc\"", "t", Some(("null", false))),
		("\"abc\"", "f", Some(("null", false))),
		("\"abc\"", "o", Some(("null", false))),
		("\"abc\"", "", Some(("null", false))),
		("\"abc\"", "__proto__", Some(("\"\"", true))),
		("\"abc\"", "constructor", Some(("function String() { [native code] }", true))),
		("\"abc\"", "toString", Some(("function toString() { [native code] }", true))),
		(
			"\"abc\"",
			"hasOwnProperty",
			Some(("function hasOwnProperty() { [native code] }", true)),
		),
		("\"abc\"", "trimLeft", Some(("function trimStart() { [native code] }", true))),
		("\"abc\"", "trimRight", Some(("function trimEnd() { [native code] }", true))),
		("\"abc\"", "toFixed", Some(("null", false))),
		("\"abc\"", "map", Some(("null", false))),
		(
			"\"abc\"",
			"isWellFormed",
			Some(("function isWellFormed() { [native code] }", true)),
		),
		("\"abc\"", "foo", Some(("null", false))),
		("\"a😀\"", "0", Some(("a", true))),
		("\"a😀\"", "3", Some(("null", false))),
		("\"a😀\"", "01", Some(("null", false))),
		("\"a😀\"", "-1", Some(("null", false))),
		("\"a😀\"", "4294967295", Some(("null", false))),
		("\"a😀\"", "length", Some(("3", true))),
		("\"a😀\"", "a", Some(("null", false))),
		("\"a😀\"", "b", Some(("null", false))),
		("\"a😀\"", "t", Some(("null", false))),
		("\"a😀\"", "f", Some(("null", false))),
		("\"a😀\"", "o", Some(("null", false))),
		("\"a😀\"", "", Some(("null", false))),
		("\"a😀\"", "__proto__", Some(("\"\"", true))),
		("\"a😀\"", "constructor", Some(("function String() { [native code] }", true))),
		("\"a😀\"", "toString", Some(("function toString() { [native code] }", true))),
		(
			"\"a😀\"",
			"hasOwnProperty",
			Some(("function hasOwnProperty() { [native code] }", true)),
		),
		("\"a😀\"", "trimLeft", Some(("function trimStart() { [native code] }", true))),
		("\"a😀\"", "trimRight", Some(("function trimEnd() { [native code] }", true))),
		("\"a😀\"", "toFixed", Some(("null", false))),
		("\"a😀\"", "map", Some(("null", false))),
		(
			"\"a😀\"",
			"isWellFormed",
			Some(("function isWellFormed() { [native code] }", true)),
		),
		("\"a😀\"", "foo", Some(("null", false))),
		("[]", "0", Some(("null", false))),
		("[]", "1", Some(("null", false))),
		("[]", "2", Some(("null", false))),
		("[]", "3", Some(("null", false))),
		("[]", "01", Some(("null", false))),
		("[]", "-1", Some(("null", false))),
		("[]", "4294967295", Some(("null", false))),
		("[]", "length", Some(("0", false))),
		("[]", "a", Some(("null", false))),
		("[]", "b", Some(("null", false))),
		("[]", "t", Some(("null", false))),
		("[]", "f", Some(("null", false))),
		("[]", "o", Some(("null", false))),
		("[]", "", Some(("null", false))),
		("[]", "__proto__", Some(("[]", true))),
		("[]", "constructor", Some(("function Array() { [native code] }", true))),
		("[]", "toString", Some(("function toString() { [native code] }", true))),
		(
			"[]",
			"hasOwnProperty",
			Some(("function hasOwnProperty() { [native code] }", true)),
		),
		("[]", "trimLeft", Some(("null", false))),
		("[]", "trimRight", Some(("null", false))),
		("[]", "toFixed", Some(("null", false))),
		("[]", "map", Some(("function map() { [native code] }", true))),
		("[]", "isWellFormed", Some(("null", false))),
		("[]", "foo", Some(("null", false))),
		("[10,\"x\",[1]]", "0", Some(("10", true))),
		("[10,\"x\",[1]]", "1", Some(("x", true))),
		("[10,\"x\",[1]]", "2", Some(("[1]", true))),
		("[10,\"x\",[1]]", "3", Some(("null", false))),
		("[10,\"x\",[1]]", "01", Some(("null", false))),
		("[10,\"x\",[1]]", "-1", Some(("null", false))),
		("[10,\"x\",[1]]", "4294967295", Some(("null", false))),
		("[10,\"x\",[1]]", "length", Some(("3", true))),
		("[10,\"x\",[1]]", "a", Some(("null", false))),
		("[10,\"x\",[1]]", "b", Some(("null", false))),
		("[10,\"x\",[1]]", "t", Some(("null", false))),
		("[10,\"x\",[1]]", "f", Some(("null", false))),
		("[10,\"x\",[1]]", "o", Some(("null", false))),
		("[10,\"x\",[1]]", "", Some(("null", false))),
		("[10,\"x\",[1]]", "__proto__", Some(("[]", true))),
		(
			"[10,\"x\",[1]]",
			"constructor",
			Some(("function Array() { [native code] }", true)),
		),
		(
			"[10,\"x\",[1]]",
			"toString",
			Some(("function toString() { [native code] }", true)),
		),
		(
			"[10,\"x\",[1]]",
			"hasOwnProperty",
			Some(("function hasOwnProperty() { [native code] }", true)),
		),
		("[10,\"x\",[1]]", "trimLeft", Some(("null", false))),
		("[10,\"x\",[1]]", "trimRight", Some(("null", false))),
		("[10,\"x\",[1]]", "toFixed", Some(("null", false))),
		("[10,\"x\",[1]]", "map", Some(("function map() { [native code] }", true))),
		("[10,\"x\",[1]]", "isWellFormed", Some(("null", false))),
		("[10,\"x\",[1]]", "foo", Some(("null", false))),
		("{}", "0", Some(("null", false))),
		("{}", "1", Some(("null", false))),
		("{}", "2", Some(("null", false))),
		("{}", "3", Some(("null", false))),
		("{}", "01", Some(("null", false))),
		("{}", "-1", Some(("null", false))),
		("{}", "4294967295", Some(("null", false))),
		("{}", "length", Some(("null", false))),
		("{}", "a", Some(("null", false))),
		("{}", "b", Some(("null", false))),
		("{}", "t", Some(("null", false))),
		("{}", "f", Some(("null", false))),
		("{}", "o", Some(("null", false))),
		("{}", "", Some(("null", false))),
		("{}", "__proto__", Some(("{}", true))),
		("{}", "constructor", Some(("function Object() { [native code] }", true))),
		("{}", "toString", Some(("function toString() { [native code] }", true))),
		(
			"{}",
			"hasOwnProperty",
			Some(("function hasOwnProperty() { [native code] }", true)),
		),
		("{}", "trimLeft", Some(("null", false))),
		("{}", "trimRight", Some(("null", false))),
		("{}", "toFixed", Some(("null", false))),
		("{}", "map", Some(("null", false))),
		("{}", "isWellFormed", Some(("null", false))),
		("{}", "foo", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "0", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "1", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "2", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "3", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "01", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "-1", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "4294967295", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "length", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "a", Some(("3", true))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "b", Some(("[2]", true))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "t", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "f", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "o", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "__proto__", Some(("{}", true))),
		(
			"{\"a\":1,\"b\":[2],\"a\":3}",
			"constructor",
			Some(("function Object() { [native code] }", true)),
		),
		(
			"{\"a\":1,\"b\":[2],\"a\":3}",
			"toString",
			Some(("function toString() { [native code] }", true)),
		),
		(
			"{\"a\":1,\"b\":[2],\"a\":3}",
			"hasOwnProperty",
			Some(("function hasOwnProperty() { [native code] }", true)),
		),
		("{\"a\":1,\"b\":[2],\"a\":3}", "trimLeft", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "trimRight", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "toFixed", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "map", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "isWellFormed", Some(("null", false))),
		("{\"a\":1,\"b\":[2],\"a\":3}", "foo", Some(("null", false))),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"0",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"1",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"2",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"3",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"01",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"-1",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"4294967295",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"length",
			Some(("", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"a",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"b",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"t",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"f",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"o",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"__proto__",
			Some(("5", true)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"constructor",
			Some(("c", true)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"toString",
			Some(("function toString() { [native code] }", true)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"hasOwnProperty",
			Some(("function hasOwnProperty() { [native code] }", true)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"trimLeft",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"trimRight",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"toFixed",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"map",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"isWellFormed",
			Some(("null", false)),
		),
		(
			"{\"__proto__\":5,\"constructor\":\"c\",\"length\":\"\"}",
			"foo",
			Some(("null", false)),
		),
		("{\"0\":\"zero\",\"01\":\"one\"}", "0", Some(("zero", true))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "1", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "2", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "3", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "01", Some(("one", true))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "-1", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "4294967295", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "length", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "a", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "b", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "t", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "f", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "o", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "__proto__", Some(("{}", true))),
		(
			"{\"0\":\"zero\",\"01\":\"one\"}",
			"constructor",
			Some(("function Object() { [native code] }", true)),
		),
		(
			"{\"0\":\"zero\",\"01\":\"one\"}",
			"toString",
			Some(("function toString() { [native code] }", true)),
		),
		(
			"{\"0\":\"zero\",\"01\":\"one\"}",
			"hasOwnProperty",
			Some(("function hasOwnProperty() { [native code] }", true)),
		),
		("{\"0\":\"zero\",\"01\":\"one\"}", "trimLeft", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "trimRight", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "toFixed", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "map", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "isWellFormed", Some(("null", false))),
		("{\"0\":\"zero\",\"01\":\"one\"}", "foo", Some(("null", false))),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "0", Some(("null", false))),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "1", Some(("null", false))),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "2", Some(("null", false))),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "3", Some(("null", false))),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "01", Some(("null", false))),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "-1", Some(("null", false))),
		(
			"{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}",
			"4294967295",
			Some(("null", false)),
		),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "length", Some(("null", false))),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "a", Some(("null", false))),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "b", Some(("null", false))),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "t", Some(("true", true))),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "f", Some(("false", false))),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "o", Some(("{\"x\":[1]}", true))),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "", Some(("null", false))),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "__proto__", Some(("{}", true))),
		(
			"{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}",
			"constructor",
			Some(("function Object() { [native code] }", true)),
		),
		(
			"{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}",
			"toString",
			Some(("function toString() { [native code] }", true)),
		),
		(
			"{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}",
			"hasOwnProperty",
			Some(("function hasOwnProperty() { [native code] }", true)),
		),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "trimLeft", Some(("null", false))),
		(
			"{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}",
			"trimRight",
			Some(("null", false)),
		),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "toFixed", Some(("null", false))),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "map", Some(("null", false))),
		(
			"{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}",
			"isWellFormed",
			Some(("null", false)),
		),
		("{\"t\":true,\"f\":false,\"o\":{\"x\":[1]}}", "foo", Some(("null", false))),
	];

	/// Node 26 test vectors for `JSON.stringify` after strict-mode
	/// `value[key] = v` on `JSON.parse(text)` (`None` input = `undefined`), or
	/// `None` when the assignment throws an error.
	const SET: &[(&str, &str, Option<&str>, Option<&str>)] = &[
		("null", "0", None, None),
		("null", "0", Some("x"), None),
		("null", "1", None, None),
		("null", "1", Some("x"), None),
		("null", "3", None, None),
		("null", "3", Some("x"), None),
		("null", "01", None, None),
		("null", "01", Some("x"), None),
		("null", "-1", None, None),
		("null", "-1", Some("x"), None),
		("null", "1.5", None, None),
		("null", "1.5", Some("x"), None),
		("null", "4294967295", None, None),
		("null", "4294967295", Some("x"), None),
		("null", "length", None, None),
		("null", "length", Some("x"), None),
		("null", "__proto__", None, None),
		("null", "__proto__", Some("x"), None),
		("null", "a", None, None),
		("null", "a", Some("x"), None),
		("null", "b", None, None),
		("null", "b", Some("x"), None),
		("null", "2", None, None),
		("null", "2", Some("x"), None),
		("null", "", None, None),
		("null", "", Some("x"), None),
		("true", "0", None, None),
		("true", "0", Some("x"), None),
		("true", "1", None, None),
		("true", "1", Some("x"), None),
		("true", "3", None, None),
		("true", "3", Some("x"), None),
		("true", "01", None, None),
		("true", "01", Some("x"), None),
		("true", "-1", None, None),
		("true", "-1", Some("x"), None),
		("true", "1.5", None, None),
		("true", "1.5", Some("x"), None),
		("true", "4294967295", None, None),
		("true", "4294967295", Some("x"), None),
		("true", "length", None, None),
		("true", "length", Some("x"), None),
		("true", "__proto__", None, Some("true")),
		("true", "__proto__", Some("x"), Some("true")),
		("true", "a", None, None),
		("true", "a", Some("x"), None),
		("true", "b", None, None),
		("true", "b", Some("x"), None),
		("true", "2", None, None),
		("true", "2", Some("x"), None),
		("true", "", None, None),
		("true", "", Some("x"), None),
		("1", "0", None, None),
		("1", "0", Some("x"), None),
		("1", "1", None, None),
		("1", "1", Some("x"), None),
		("1", "3", None, None),
		("1", "3", Some("x"), None),
		("1", "01", None, None),
		("1", "01", Some("x"), None),
		("1", "-1", None, None),
		("1", "-1", Some("x"), None),
		("1", "1.5", None, None),
		("1", "1.5", Some("x"), None),
		("1", "4294967295", None, None),
		("1", "4294967295", Some("x"), None),
		("1", "length", None, None),
		("1", "length", Some("x"), None),
		("1", "__proto__", None, Some("1")),
		("1", "__proto__", Some("x"), Some("1")),
		("1", "a", None, None),
		("1", "a", Some("x"), None),
		("1", "b", None, None),
		("1", "b", Some("x"), None),
		("1", "2", None, None),
		("1", "2", Some("x"), None),
		("1", "", None, None),
		("1", "", Some("x"), None),
		("\"s\"", "0", None, None),
		("\"s\"", "0", Some("x"), None),
		("\"s\"", "1", None, None),
		("\"s\"", "1", Some("x"), None),
		("\"s\"", "3", None, None),
		("\"s\"", "3", Some("x"), None),
		("\"s\"", "01", None, None),
		("\"s\"", "01", Some("x"), None),
		("\"s\"", "-1", None, None),
		("\"s\"", "-1", Some("x"), None),
		("\"s\"", "1.5", None, None),
		("\"s\"", "1.5", Some("x"), None),
		("\"s\"", "4294967295", None, None),
		("\"s\"", "4294967295", Some("x"), None),
		("\"s\"", "length", None, None),
		("\"s\"", "length", Some("x"), None),
		("\"s\"", "__proto__", None, Some("\"s\"")),
		("\"s\"", "__proto__", Some("x"), Some("\"s\"")),
		("\"s\"", "a", None, None),
		("\"s\"", "a", Some("x"), None),
		("\"s\"", "b", None, None),
		("\"s\"", "b", Some("x"), None),
		("\"s\"", "2", None, None),
		("\"s\"", "2", Some("x"), None),
		("\"s\"", "", None, None),
		("\"s\"", "", Some("x"), None),
		("[]", "0", None, Some("[null]")),
		("[]", "0", Some("x"), Some("[\"x\"]")),
		("[]", "1", None, Some("[null,null]")),
		("[]", "1", Some("x"), Some("[null,\"x\"]")),
		("[]", "3", None, Some("[null,null,null,null]")),
		("[]", "3", Some("x"), Some("[null,null,null,\"x\"]")),
		("[]", "01", None, Some("[]")),
		("[]", "01", Some("x"), Some("[]")),
		("[]", "-1", None, Some("[]")),
		("[]", "-1", Some("x"), Some("[]")),
		("[]", "1.5", None, Some("[]")),
		("[]", "1.5", Some("x"), Some("[]")),
		("[]", "4294967295", None, Some("[]")),
		("[]", "4294967295", Some("x"), Some("[]")),
		("[]", "length", None, None),
		("[]", "length", Some("x"), None),
		("[]", "__proto__", None, Some("[]")),
		("[]", "__proto__", Some("x"), Some("[]")),
		("[]", "a", None, Some("[]")),
		("[]", "a", Some("x"), Some("[]")),
		("[]", "b", None, Some("[]")),
		("[]", "b", Some("x"), Some("[]")),
		("[]", "2", None, Some("[null,null,null]")),
		("[]", "2", Some("x"), Some("[null,null,\"x\"]")),
		("[]", "", None, Some("[]")),
		("[]", "", Some("x"), Some("[]")),
		("[1,2]", "0", None, Some("[null,2]")),
		("[1,2]", "0", Some("x"), Some("[\"x\",2]")),
		("[1,2]", "1", None, Some("[1,null]")),
		("[1,2]", "1", Some("x"), Some("[1,\"x\"]")),
		("[1,2]", "3", None, Some("[1,2,null,null]")),
		("[1,2]", "3", Some("x"), Some("[1,2,null,\"x\"]")),
		("[1,2]", "01", None, Some("[1,2]")),
		("[1,2]", "01", Some("x"), Some("[1,2]")),
		("[1,2]", "-1", None, Some("[1,2]")),
		("[1,2]", "-1", Some("x"), Some("[1,2]")),
		("[1,2]", "1.5", None, Some("[1,2]")),
		("[1,2]", "1.5", Some("x"), Some("[1,2]")),
		("[1,2]", "4294967295", None, Some("[1,2]")),
		("[1,2]", "4294967295", Some("x"), Some("[1,2]")),
		("[1,2]", "length", None, None),
		("[1,2]", "length", Some("x"), None),
		("[1,2]", "__proto__", None, Some("[1,2]")),
		("[1,2]", "__proto__", Some("x"), Some("[1,2]")),
		("[1,2]", "a", None, Some("[1,2]")),
		("[1,2]", "a", Some("x"), Some("[1,2]")),
		("[1,2]", "b", None, Some("[1,2]")),
		("[1,2]", "b", Some("x"), Some("[1,2]")),
		("[1,2]", "2", None, Some("[1,2,null]")),
		("[1,2]", "2", Some("x"), Some("[1,2,\"x\"]")),
		("[1,2]", "", None, Some("[1,2]")),
		("[1,2]", "", Some("x"), Some("[1,2]")),
		("{\"a\":1}", "0", None, Some("{\"a\":1}")),
		("{\"a\":1}", "0", Some("x"), Some("{\"0\":\"x\",\"a\":1}")),
		("{\"a\":1}", "1", None, Some("{\"a\":1}")),
		("{\"a\":1}", "1", Some("x"), Some("{\"1\":\"x\",\"a\":1}")),
		("{\"a\":1}", "3", None, Some("{\"a\":1}")),
		("{\"a\":1}", "3", Some("x"), Some("{\"3\":\"x\",\"a\":1}")),
		("{\"a\":1}", "01", None, Some("{\"a\":1}")),
		("{\"a\":1}", "01", Some("x"), Some("{\"a\":1,\"01\":\"x\"}")),
		("{\"a\":1}", "-1", None, Some("{\"a\":1}")),
		("{\"a\":1}", "-1", Some("x"), Some("{\"a\":1,\"-1\":\"x\"}")),
		("{\"a\":1}", "1.5", None, Some("{\"a\":1}")),
		("{\"a\":1}", "1.5", Some("x"), Some("{\"a\":1,\"1.5\":\"x\"}")),
		("{\"a\":1}", "4294967295", None, Some("{\"a\":1}")),
		("{\"a\":1}", "4294967295", Some("x"), Some("{\"a\":1,\"4294967295\":\"x\"}")),
		("{\"a\":1}", "length", None, Some("{\"a\":1}")),
		("{\"a\":1}", "length", Some("x"), Some("{\"a\":1,\"length\":\"x\"}")),
		("{\"a\":1}", "__proto__", None, Some("{\"a\":1}")),
		("{\"a\":1}", "__proto__", Some("x"), Some("{\"a\":1}")),
		("{\"a\":1}", "a", None, Some("{}")),
		("{\"a\":1}", "a", Some("x"), Some("{\"a\":\"x\"}")),
		("{\"a\":1}", "b", None, Some("{\"a\":1}")),
		("{\"a\":1}", "b", Some("x"), Some("{\"a\":1,\"b\":\"x\"}")),
		("{\"a\":1}", "2", None, Some("{\"a\":1}")),
		("{\"a\":1}", "2", Some("x"), Some("{\"2\":\"x\",\"a\":1}")),
		("{\"a\":1}", "", None, Some("{\"a\":1}")),
		("{\"a\":1}", "", Some("x"), Some("{\"a\":1,\"\":\"x\"}")),
		("{\"b\":1,\"a\":2}", "0", None, Some("{\"b\":1,\"a\":2}")),
		("{\"b\":1,\"a\":2}", "0", Some("x"), Some("{\"0\":\"x\",\"b\":1,\"a\":2}")),
		("{\"b\":1,\"a\":2}", "1", None, Some("{\"b\":1,\"a\":2}")),
		("{\"b\":1,\"a\":2}", "1", Some("x"), Some("{\"1\":\"x\",\"b\":1,\"a\":2}")),
		("{\"b\":1,\"a\":2}", "3", None, Some("{\"b\":1,\"a\":2}")),
		("{\"b\":1,\"a\":2}", "3", Some("x"), Some("{\"3\":\"x\",\"b\":1,\"a\":2}")),
		("{\"b\":1,\"a\":2}", "01", None, Some("{\"b\":1,\"a\":2}")),
		("{\"b\":1,\"a\":2}", "01", Some("x"), Some("{\"b\":1,\"a\":2,\"01\":\"x\"}")),
		("{\"b\":1,\"a\":2}", "-1", None, Some("{\"b\":1,\"a\":2}")),
		("{\"b\":1,\"a\":2}", "-1", Some("x"), Some("{\"b\":1,\"a\":2,\"-1\":\"x\"}")),
		("{\"b\":1,\"a\":2}", "1.5", None, Some("{\"b\":1,\"a\":2}")),
		("{\"b\":1,\"a\":2}", "1.5", Some("x"), Some("{\"b\":1,\"a\":2,\"1.5\":\"x\"}")),
		("{\"b\":1,\"a\":2}", "4294967295", None, Some("{\"b\":1,\"a\":2}")),
		(
			"{\"b\":1,\"a\":2}",
			"4294967295",
			Some("x"),
			Some("{\"b\":1,\"a\":2,\"4294967295\":\"x\"}"),
		),
		("{\"b\":1,\"a\":2}", "length", None, Some("{\"b\":1,\"a\":2}")),
		(
			"{\"b\":1,\"a\":2}",
			"length",
			Some("x"),
			Some("{\"b\":1,\"a\":2,\"length\":\"x\"}"),
		),
		("{\"b\":1,\"a\":2}", "__proto__", None, Some("{\"b\":1,\"a\":2}")),
		("{\"b\":1,\"a\":2}", "__proto__", Some("x"), Some("{\"b\":1,\"a\":2}")),
		("{\"b\":1,\"a\":2}", "a", None, Some("{\"b\":1}")),
		("{\"b\":1,\"a\":2}", "a", Some("x"), Some("{\"b\":1,\"a\":\"x\"}")),
		("{\"b\":1,\"a\":2}", "b", None, Some("{\"a\":2}")),
		("{\"b\":1,\"a\":2}", "b", Some("x"), Some("{\"b\":\"x\",\"a\":2}")),
		("{\"b\":1,\"a\":2}", "2", None, Some("{\"b\":1,\"a\":2}")),
		("{\"b\":1,\"a\":2}", "2", Some("x"), Some("{\"2\":\"x\",\"b\":1,\"a\":2}")),
		("{\"b\":1,\"a\":2}", "", None, Some("{\"b\":1,\"a\":2}")),
		("{\"b\":1,\"a\":2}", "", Some("x"), Some("{\"b\":1,\"a\":2,\"\":\"x\"}")),
		("{\"__proto__\":0}", "0", None, Some("{\"__proto__\":0}")),
		("{\"__proto__\":0}", "0", Some("x"), Some("{\"0\":\"x\",\"__proto__\":0}")),
		("{\"__proto__\":0}", "1", None, Some("{\"__proto__\":0}")),
		("{\"__proto__\":0}", "1", Some("x"), Some("{\"1\":\"x\",\"__proto__\":0}")),
		("{\"__proto__\":0}", "3", None, Some("{\"__proto__\":0}")),
		("{\"__proto__\":0}", "3", Some("x"), Some("{\"3\":\"x\",\"__proto__\":0}")),
		("{\"__proto__\":0}", "01", None, Some("{\"__proto__\":0}")),
		("{\"__proto__\":0}", "01", Some("x"), Some("{\"__proto__\":0,\"01\":\"x\"}")),
		("{\"__proto__\":0}", "-1", None, Some("{\"__proto__\":0}")),
		("{\"__proto__\":0}", "-1", Some("x"), Some("{\"__proto__\":0,\"-1\":\"x\"}")),
		("{\"__proto__\":0}", "1.5", None, Some("{\"__proto__\":0}")),
		("{\"__proto__\":0}", "1.5", Some("x"), Some("{\"__proto__\":0,\"1.5\":\"x\"}")),
		("{\"__proto__\":0}", "4294967295", None, Some("{\"__proto__\":0}")),
		(
			"{\"__proto__\":0}",
			"4294967295",
			Some("x"),
			Some("{\"__proto__\":0,\"4294967295\":\"x\"}"),
		),
		("{\"__proto__\":0}", "length", None, Some("{\"__proto__\":0}")),
		(
			"{\"__proto__\":0}",
			"length",
			Some("x"),
			Some("{\"__proto__\":0,\"length\":\"x\"}"),
		),
		("{\"__proto__\":0}", "__proto__", None, Some("{}")),
		("{\"__proto__\":0}", "__proto__", Some("x"), Some("{\"__proto__\":\"x\"}")),
		("{\"__proto__\":0}", "a", None, Some("{\"__proto__\":0}")),
		("{\"__proto__\":0}", "a", Some("x"), Some("{\"__proto__\":0,\"a\":\"x\"}")),
		("{\"__proto__\":0}", "b", None, Some("{\"__proto__\":0}")),
		("{\"__proto__\":0}", "b", Some("x"), Some("{\"__proto__\":0,\"b\":\"x\"}")),
		("{\"__proto__\":0}", "2", None, Some("{\"__proto__\":0}")),
		("{\"__proto__\":0}", "2", Some("x"), Some("{\"2\":\"x\",\"__proto__\":0}")),
		("{\"__proto__\":0}", "", None, Some("{\"__proto__\":0}")),
		("{\"__proto__\":0}", "", Some("x"), Some("{\"__proto__\":0,\"\":\"x\"}")),
		("{\"1\":1,\"a\":2}", "0", None, Some("{\"1\":1,\"a\":2}")),
		("{\"1\":1,\"a\":2}", "0", Some("x"), Some("{\"0\":\"x\",\"1\":1,\"a\":2}")),
		("{\"1\":1,\"a\":2}", "1", None, Some("{\"a\":2}")),
		("{\"1\":1,\"a\":2}", "1", Some("x"), Some("{\"1\":\"x\",\"a\":2}")),
		("{\"1\":1,\"a\":2}", "3", None, Some("{\"1\":1,\"a\":2}")),
		("{\"1\":1,\"a\":2}", "3", Some("x"), Some("{\"1\":1,\"3\":\"x\",\"a\":2}")),
		("{\"1\":1,\"a\":2}", "01", None, Some("{\"1\":1,\"a\":2}")),
		("{\"1\":1,\"a\":2}", "01", Some("x"), Some("{\"1\":1,\"a\":2,\"01\":\"x\"}")),
		("{\"1\":1,\"a\":2}", "-1", None, Some("{\"1\":1,\"a\":2}")),
		("{\"1\":1,\"a\":2}", "-1", Some("x"), Some("{\"1\":1,\"a\":2,\"-1\":\"x\"}")),
		("{\"1\":1,\"a\":2}", "1.5", None, Some("{\"1\":1,\"a\":2}")),
		("{\"1\":1,\"a\":2}", "1.5", Some("x"), Some("{\"1\":1,\"a\":2,\"1.5\":\"x\"}")),
		("{\"1\":1,\"a\":2}", "4294967295", None, Some("{\"1\":1,\"a\":2}")),
		(
			"{\"1\":1,\"a\":2}",
			"4294967295",
			Some("x"),
			Some("{\"1\":1,\"a\":2,\"4294967295\":\"x\"}"),
		),
		("{\"1\":1,\"a\":2}", "length", None, Some("{\"1\":1,\"a\":2}")),
		(
			"{\"1\":1,\"a\":2}",
			"length",
			Some("x"),
			Some("{\"1\":1,\"a\":2,\"length\":\"x\"}"),
		),
		("{\"1\":1,\"a\":2}", "__proto__", None, Some("{\"1\":1,\"a\":2}")),
		("{\"1\":1,\"a\":2}", "__proto__", Some("x"), Some("{\"1\":1,\"a\":2}")),
		("{\"1\":1,\"a\":2}", "a", None, Some("{\"1\":1}")),
		("{\"1\":1,\"a\":2}", "a", Some("x"), Some("{\"1\":1,\"a\":\"x\"}")),
		("{\"1\":1,\"a\":2}", "b", None, Some("{\"1\":1,\"a\":2}")),
		("{\"1\":1,\"a\":2}", "b", Some("x"), Some("{\"1\":1,\"a\":2,\"b\":\"x\"}")),
		("{\"1\":1,\"a\":2}", "2", None, Some("{\"1\":1,\"a\":2}")),
		("{\"1\":1,\"a\":2}", "2", Some("x"), Some("{\"1\":1,\"2\":\"x\",\"a\":2}")),
		("{\"1\":1,\"a\":2}", "", None, Some("{\"1\":1,\"a\":2}")),
		("{\"1\":1,\"a\":2}", "", Some("x"), Some("{\"1\":1,\"a\":2,\"\":\"x\"}")),
		("[]", "length", Some(""), Some("[]")),
		("[]", "length", Some("3"), Some("[null,null,null]")),
		("[]", "length", Some("0"), Some("[]")),
		("[]", "length", Some("1.5"), None),
		("[]", "length", Some("-1"), None),
		("[]", "length", Some("4294967296"), None),
		("[]", "length", Some(" 2 "), Some("[null,null]")),
		(
			"[]",
			"length",
			Some("1e1"),
			Some("[null,null,null,null,null,null,null,null,null,null]"),
		),
		("[1,2]", "length", Some(""), Some("[]")),
		("[1,2]", "length", Some("3"), Some("[1,2,null]")),
		("[1,2]", "length", Some("0"), Some("[]")),
		("[1,2]", "length", Some("1.5"), None),
		("[1,2]", "length", Some("-1"), None),
		("[1,2]", "length", Some("4294967296"), None),
		("[1,2]", "length", Some(" 2 "), Some("[1,2]")),
		(
			"[1,2]",
			"length",
			Some("1e1"),
			Some("[1,2,null,null,null,null,null,null,null,null]"),
		),
	];

	/// Node 26 test vectors for [`push_array`] (`JSON.stringify(strings)`).
	const PUSH_ARRAY: &[(&[&str], &str)] = &[
		(&[], "[]"),
		(&["a", "b"], "[\"a\",\"b\"]"),
		(&["", "\"\\\n\t\u{1}\u{7f}"], "[\"\",\"\\\"\\\\\\n\\t\\u0001\u{7f}\"]"),
		(&["😀", "é", "\u{2028}"], "[\"😀\",\"é\",\"\u{2028}\"]"),
		(&["::", "a::b"], "[\"::\",\"a::b\"]"),
	];

	/// Node 26 test vectors for [`push_object`] (`JSON.stringify` of `{}` after
	/// assigning each `(key, value)` pair in sequence).
	const PUSH_OBJECT: &[(&[&str], &str)] = &[
		(&[], "{}"),
		(&["a", "1"], "{\"a\":\"1\"}"),
		(
			&["b", "1", "a", "2", "1", "x", "0", "y"],
			"{\"0\":\"y\",\"1\":\"x\",\"b\":\"1\",\"a\":\"2\"}",
		),
		(&["a", "1", "b", "2", "a", "3"], "{\"a\":\"3\",\"b\":\"2\"}"),
		(&["__proto__", "x", "k", "v"], "{\"k\":\"v\"}"),
		(
			&["4294967295", "a", "4294967294", "b", "01", "c"],
			"{\"4294967294\":\"b\",\"4294967295\":\"a\",\"01\":\"c\"}",
		),
		(&["\"", "\\"], "{\"\\\"\":\"\\\\\"}"),
		(
			&[
				"k0", "0", "k1", "1", "k2", "2", "k3", "3", "k4", "4", "k5", "5", "k6",
				"6", "k7", "7", "k8", "8", "k9", "9", "k10", "10", "k11", "11", "k12",
				"12", "k13", "13", "k14", "14", "k15", "15", "k16", "16", "k0", "17", "k1",
				"18", "k2", "19",
			],
			"{\"k0\":\"17\",\"k1\":\"18\",\"k2\":\"19\",\"k3\":\"3\",\"k4\":\"4\",\"k5\":\"5\",\"k6\":\"6\",\"k7\":\"7\",\"k8\":\"8\",\"k9\":\"9\",\"k10\":\"10\",\"k11\":\"11\",\"k12\":\"12\",\"k13\":\"13\",\"k14\":\"14\",\"k15\":\"15\",\"k16\":\"16\"}",
		),
	];

	/// Complete list of strings of length `0..=3` over [`JSON_SYNTAX`] accepted
	/// by Node 26 `JSON.parse`, paired with their `JSON.stringify` output; every
	/// other combination throws a `SyntaxError`.
	const SHORT_ACCEPTED: &[(&str, &str)] = &[
		("0", "0"),
		("1", "1"),
		("0 ", "0"),
		("0\t", "0"),
		("10", "10"),
		("11", "11"),
		("1 ", "1"),
		("1\t", "1"),
		("-0", "0"),
		("-1", "-1"),
		("[]", "[]"),
		("{}", "{}"),
		("\"\"", "\"\""),
		(" 0", "0"),
		(" 1", "1"),
		("\t0", "0"),
		("\t1", "1"),
		("0.0", "0"),
		("0.1", "0.1"),
		("0e0", "0"),
		("0e1", "0"),
		("0  ", "0"),
		("0 \t", "0"),
		("0\t ", "0"),
		("0\t\t", "0"),
		("100", "100"),
		("101", "101"),
		("10 ", "10"),
		("10\t", "10"),
		("110", "110"),
		("111", "111"),
		("11 ", "11"),
		("11\t", "11"),
		("1.0", "1"),
		("1.1", "1.1"),
		("1e0", "1"),
		("1e1", "10"),
		("1  ", "1"),
		("1 \t", "1"),
		("1\t ", "1"),
		("1\t\t", "1"),
		("-0 ", "0"),
		("-0\t", "0"),
		("-10", "-10"),
		("-11", "-11"),
		("-1 ", "-1"),
		("-1\t", "-1"),
		("[0]", "[0]"),
		("[1]", "[1]"),
		("[] ", "[]"),
		("[]\t", "[]"),
		("[ ]", "[]"),
		("[\t]", "[]"),
		("{} ", "{}"),
		("{}\t", "{}"),
		("{ }", "{}"),
		("{\t}", "{}"),
		("\"0\"", "\"0\""),
		("\"1\"", "\"1\""),
		("\"-\"", "\"-\""),
		("\"+\"", "\"+\""),
		("\".\"", "\".\""),
		("\"e\"", "\"e\""),
		("\"[\"", "\"[\""),
		("\"]\"", "\"]\""),
		("\"{\"", "\"{\""),
		("\"}\"", "\"}\""),
		("\",\"", "\",\""),
		("\":\"", "\":\""),
		("\"\" ", "\"\""),
		("\"\"\t", "\"\""),
		("\"u\"", "\"u\""),
		("\"n\"", "\"n\""),
		("\" \"", "\" \""),
		(" 0 ", "0"),
		(" 0\t", "0"),
		(" 10", "10"),
		(" 11", "11"),
		(" 1 ", "1"),
		(" 1\t", "1"),
		(" -0", "0"),
		(" -1", "-1"),
		(" []", "[]"),
		(" {}", "{}"),
		(" \"\"", "\"\""),
		("  0", "0"),
		("  1", "1"),
		(" \t0", "0"),
		(" \t1", "1"),
		("\t0 ", "0"),
		("\t0\t", "0"),
		("\t10", "10"),
		("\t11", "11"),
		("\t1 ", "1"),
		("\t1\t", "1"),
		("\t-0", "0"),
		("\t-1", "-1"),
		("\t[]", "[]"),
		("\t{}", "{}"),
		("\t\"\"", "\"\""),
		("\t 0", "0"),
		("\t 1", "1"),
		("\t\t0", "0"),
		("\t\t1", "1"),
	];

	/// Single entry in [`GET`]: `(json_text, key, Some((display, truthy)) | None)`.
	type GetCase = (&'static str, &'static str, Option<(&'static str, bool)>);

	/// Deterministic `xorshift64` pseudo-random generator for reproducible tests.
	struct Rng(u64);

	impl Rng {
		/// Creates a generator initialized with a fixed non-zero seed.
		fn new() -> Self {
			Self(0x9E37_79B9_7F4A_7C15)
		}

		/// Advances the `xorshift64` state and returns the next 64-bit value.
		fn next(&mut self) -> u64 {
			self.0 ^= self.0 << 13;
			self.0 ^= self.0 >> 7;
			self.0 ^= self.0 << 17;
			self.0
		}

		/// Picks one element uniformly at random from `items`.
		fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
			items[self.below(items.len())]
		}

		/// Generates a random valid JSON document up to nesting depth 4, mixing
		/// edge-case numbers, keys, escapes, surrogates, and whitespace.
		fn json(&mut self, depth: usize) -> String {
			const WS: &[&str] = &["", "", "", " ", "\n", "\t", "\r\n"];
			const NUMS: &[&str] = &[
				"0",
				"-0",
				"1",
				"-1",
				"1.0",
				"1.50",
				"1e2",
				"1E+2",
				"1e-7",
				"1e21",
				"1e400",
				"123456789012345",
				"1234567890123456",
				"123456789012345678901",
				"5e-324",
			];
			const KEYS: &[&str] = &[
				"a",
				"b",
				"0",
				"1",
				"10",
				"01",
				"-1",
				"4294967294",
				"4294967295",
				"__proto__",
				"toString",
				"length",
				"",
				"é",
				"😀",
			];
			const PIECES: &[&str] = &[
				"a",
				"\\\"",
				"\\\\",
				"\\/",
				"\\n",
				"\\b",
				"\\u0000",
				"\\u001f",
				"\\ud83d\\ude00",
				"\\ud800",
				"\\udc00",
				"\\u2028",
				"😀",
				"é",
				"\u{2028}",
				"\u{7f}",
			];
			match self.below(10) {
				_ if depth > 3 => self.pick(&["null", "true", "1"]).to_owned(),
				0 => self.pick(&["null", "true", "false"]).to_owned(),
				1 | 2 => self.pick(NUMS).to_owned(),
				3 | 4 => {
					let pieces: String =
						(0..self.below(5)).map(|_| self.pick(PIECES)).collect();
					format!("\"{pieces}\"")
				}
				5..=7 => {
					let items: Vec<String> =
						(0..self.below(4)).map(|_| self.json(depth + 1)).collect();
					let sep = format!("{},{}", self.pick(WS), self.pick(WS));
					format!("[{}{}{}]", self.pick(WS), items.join(&sep), self.pick(WS))
				}
				_ => {
					let members: Vec<String> = (0..self.below(5))
						.map(|_| {
							let key = self.pick(KEYS);
							format!(
								"\"{key}\"{}:{}{}",
								self.pick(WS),
								self.pick(WS),
								self.json(depth + 1)
							)
						})
						.collect();
					format!("{{{}{}}}", self.pick(WS), members.join(","))
				}
			}
		}

		/// Corrupts `text` by deleting one character, inserting a syntax character,
		/// or truncating at a random position.
		fn mutate(&mut self, text: &str) -> String {
			let chars: Vec<char> = text.chars().collect();
			let at = self.below(chars.len() + 1);
			let (head, tail): (String, String) =
				(chars[..at].iter().collect(), chars[at..].iter().collect());
			match self.below(3) {
				0 => format!("{head}{}", tail.chars().skip(1).collect::<String>()),
				1 => {
					let junk = self
						.pick(&[",", "]", "}", "\"", "0", "-", ".", "e", "\u{b}", "\\", "x"]);
					format!("{head}{junk}{tail}")
				}
				_ => head,
			}
		}

		/// Returns a pseudo-random integer in `0..n`.
		fn below(&mut self, n: usize) -> usize {
			(self.next() >> 8) as usize % n
		}
	}

	/// Serializes `item` into a new [`JsString`] using [`Item::push_json`].
	fn json_of(item: &Item<'_>) -> JsString {
		let mut out = JsString::new();
		item.push_json(&mut out, usize::MAX).expect("unbounded");
		out
	}

	/// Parses `text` with [`Item::parse`] and re-serializes it with [`json_of`].
	fn stringify(text: &JsStr) -> Option<JsString> {
		Item::parse(text).map(|item| json_of(&item))
	}

	/// Asserts that `fits(limit)` is `true` if and only if `limit >= len`,
	/// checking every byte limit from `0` through `len + 1`.
	fn assert_limit(len: usize, fits: impl Fn(usize) -> bool, what: &str) {
		for limit in 0..=len + 1 {
			assert_eq!(fits(limit), limit >= len, "{what} with limit {limit} (len {len})");
		}
	}

	/// Generates all strings of length `0..=max_len` over [`JSON_SYNTAX`].
	fn short_texts(max_len: usize) -> Vec<String> {
		let mut texts = vec![String::new()];
		let mut frontier = texts.clone();
		for _ in 0..max_len {
			frontier = frontier
				.iter()
				.flat_map(|text| JSON_SYNTAX.iter().map(move |c| format!("{text}{c}")))
				.collect();
			texts.extend(frontier.iter().cloned());
		}
		texts
	}

	/// Simple UTF-16 reference implementation of ECMAScript `QuoteJSONString`.
	///
	/// Uses short escapes for `\b`, `\f`, `\n`, `\r`, `\t`, `\"`, and `\\`,
	/// keeps valid surrogate pairs unchanged, escapes other control units
	/// (`< 0x20`) and unpaired surrogates as `\uXXXX`, and copies all other
	/// code units as-is.
	fn quote_ref(units: &[u16]) -> Vec<u16> {
		let mut out = vec![u16::from(b'"')];
		let mut i = 0;
		while i < units.len() {
			let unit = units[i];
			let short = match unit {
				0x22 => Some('"'),
				0x5C => Some('\\'),
				0x08 => Some('b'),
				0x0C => Some('f'),
				0x0A => Some('n'),
				0x0D => Some('r'),
				0x09 => Some('t'),
				_ => None,
			};
			let paired = (0xD800..0xDC00).contains(&unit)
				&& units.get(i + 1).is_some_and(|low| (0xDC00..0xE000).contains(low));
			if let Some(c) = short {
				out.extend([u16::from(b'\\'), c as u16]);
			} else if paired {
				out.extend(&units[i..i + 2]);
				i += 1;
			} else if unit < 0x20 || (0xD800..0xE000).contains(&unit) {
				out.extend(format!("\\u{unit:04x}").encode_utf16());
			} else {
				out.push(unit);
			}
			i += 1;
		}
		out.push(u16::from(b'"'));
		out
	}

	/// Verifies the member order of objects that nest inside each other against a
	/// recursive reference: index keys first in ascending order, then the others in
	/// first-seen order, each with its last value.
	#[test]
	fn nested_objects_keep_js_order() {
		/// Returns a random value as written and as `JSON.stringify` writes it.
		fn value(rng: &mut Rng, depth: usize) -> (String, String) {
			if depth == 0 || rng.below(6) == 0 {
				let number = rng.below(100).to_string();
				return (number.clone(), number);
			}
			if rng.below(4) == 0 {
				let items: Vec<_> = (0..rng.below(4)).map(|_| value(rng, depth - 1)).collect();
				let (raw, json): (Vec<_>, Vec<_>) = items.into_iter().unzip();
				return (format!("[{}]", raw.join(",")), format!("[{}]", json.join(",")));
			}
			let mut raw = Vec::new();
			let mut members: Vec<(&str, String)> = Vec::new();
			for _ in 0..rng.below(6) {
				let key = rng.pick(&["1", "0", "10", "01", "a", "b"]);
				let (text, json) = value(rng, depth - 1);
				raw.push(format!("\"{key}\":{text}"));
				match members.iter_mut().find(|(name, _)| *name == key) {
					Some(member) => member.1 = json,
					None => members.push((key, json)),
				}
			}
			members.sort_by_key(|(key, _)| match *key {
				"01" | "a" | "b" => u32::MAX,
				index => index.parse().expect("number"),
			});
			let json: Vec<_> =
				members.iter().map(|(key, json)| format!("\"{key}\":{json}")).collect();
			(format!("{{{}}}", raw.join(",")), format!("{{{}}}", json.join(",")))
		}
		let mut rng = Rng::new();
		for _ in 0..ITERATIONS {
			let (raw, json) = value(&mut rng, 5);
			let got = stringify(JsStr::from_str(&raw));
			assert_eq!(got, Some(JsString::from(json.as_str())), "{raw}");
		}
	}

	/// Verifies [`Item::parse`] and [`Item::push_json`] against Node 26
	/// [`STRINGIFY`] vectors, covering number formatting, escapes, surrogates,
	/// object key ordering/deduplication, and syntax errors.
	#[test]
	fn stringify_matches_node() {
		for &(text, expected) in STRINGIFY {
			let text = JsStr::from_str(text);
			assert_eq!(stringify(text), expected.map(JsString::from), "{text:?}");
		}
	}

	/// Verifies [`Item::push_string`] and [`Item::to_number`] against Node 26
	/// [`CONVERT`] vectors, including own-`"toString"` `TypeError` cases directly
	/// and inside nested arrays.
	#[test]
	fn conversions_match_node() {
		for &(text, string, number) in CONVERT {
			let text = JsStr::from_str(text);
			let item = Item::parse(text).expect("valid JSON");
			let mut out = JsString::new();
			let got = item.push_string(&mut out, usize::MAX);
			let got = got.map(|fits| fits.then_some(out).expect("unbounded"));
			assert_eq!(got, string.map(JsString::from), "String({text:?})");
			let got = item.to_number().map(|x| {
				let mut out = JsString::new();
				push_number(&mut out, x);
				out
			});
			assert_eq!(got, number.map(JsString::from), "Number({text:?})");
		}
	}

	/// Verifies [`Item::get`], [`Prop::push_display`], and [`Prop::is_truthy`]
	/// against Node 26 [`GET`] vectors, plus lone-surrogate keys that cannot
	/// match any prototype method.
	#[test]
	fn get_matches_node() {
		for &(text, key, expected) in GET {
			let (text, key) = (JsStr::from_str(text), JsStr::from_str(key));
			let item = Item::parse(text).expect("valid JSON");
			let got = item.get(key).map(|prop| {
				let mut out = JsString::new();
				prop.push_display(&mut out, usize::MAX).expect("unbounded");
				(out, prop.is_truthy())
			});
			let expected = expected.map(|(shown, truthy)| (JsString::from(shown), truthy));
			assert_eq!(got, expected, "{text:?}[{key:?}]");
		}
		// a key with a lone surrogate names no method
		let mut key = JsString::from("map");
		key.push_code_unit(0xD800);
		let array = Item::parse(JsStr::from_str("[]")).expect("valid JSON");
		assert!(matches!(array.get(&key), Some(Prop::Undefined)));
	}

	/// Verifies [`inherited`] against Node 26 `({})[key]`: `__proto__`,
	/// `constructor`, and every [`OBJECT_METHODS`] name are inherited, while
	/// other keys (including methods of other prototypes and lone-surrogate
	/// keys) are `undefined`.
	#[test]
	fn inherited_matches_node() {
		let shown = |prop: Prop<'_>| {
			let mut out = JsString::new();
			prop.push_display(&mut out, usize::MAX).expect("unbounded");
			(out, prop.is_truthy())
		};
		let proto = inherited(JsStr::from_str("__proto__")).map(shown);
		assert_eq!(proto, Some((JsString::from("{}"), true)));
		let ctor = JsString::from("function Object() { [native code] }");
		assert_eq!(
			inherited(JsStr::from_str("constructor")).map(shown),
			Some((ctor, true))
		);
		for name in OBJECT_METHODS {
			let text = JsString::from(format!("function {name}() {{ [native code] }}"));
			let method = inherited(JsStr::from_str(name)).map(shown);
			assert_eq!(method, Some((text, true)));
		}
		for key in ["", "x", "length", "map", "toFixed", "trimLeft", "tostring"] {
			assert!(inherited(JsStr::from_str(key)).is_none(), "({{}})[{key:?}]");
		}
		let mut lone = JsString::from("toString");
		lone.push_code_unit(0xD800);
		assert!(inherited(&lone).is_none());
		// same answers as a parsed empty object
		let empty = Item::parse(JsStr::from_str("{}")).expect("valid JSON");
		let keys = ["__proto__", "constructor", "", "x", "length", "map", "toFixed"];
		for key in keys.iter().chain(OBJECT_METHODS) {
			let key = JsStr::from_str(key);
			let got = inherited(key).map_or_else(|| shown(Prop::Undefined), shown);
			assert_eq!(Some(got), empty.get(key).map(shown), "({{}})[{key:?}]");
		}
	}

	/// Verifies [`Item::push_set`] against Node 26 [`SET`] vectors across
	/// `null`, primitives (including `__proto__` no-ops), arrays (indices, holes,
	/// and `length`), and objects (including own and inherited `__proto__`).
	#[test]
	fn push_set_matches_node() {
		for &(text, key, value, expected) in SET {
			let (text, key) = (JsStr::from_str(text), JsStr::from_str(key));
			let value = value.map(JsStr::from_str);
			let item = Item::parse(text).expect("valid JSON");
			let mut out = JsString::new();
			let got = item
				.push_set(&mut out, key, value, usize::MAX)
				.map(|fits| fits.then_some(out).expect("unbounded"));
			assert_eq!(got, expected.map(JsString::from), "{text:?}[{key:?}] = {value:?}");
		}
	}

	/// Verifies [`push_array`] and [`push_object`] against Node 26
	/// [`PUSH_ARRAY`] and [`PUSH_OBJECT`] vectors, including key reordering,
	/// duplicate keys past the 16-key fast path, and skipped `__proto__`.
	#[test]
	fn push_array_and_object_match_node() {
		for &(items, expected) in PUSH_ARRAY {
			let items: Vec<_> = items.iter().map(|s| JsStr::from_str(s)).collect();
			let mut out = JsString::new();
			push_array(&mut out, items.iter().map(|s| &**s), usize::MAX)
				.expect("unbounded");
			assert_eq!(out, JsString::from(expected), "{items:?}");
		}
		for &(pairs, expected) in PUSH_OBJECT {
			let pairs: Vec<_> = pairs.iter().map(|s| JsStr::from_str(s)).collect();
			let mut out = JsString::new();
			let pairs_iter = pairs.chunks(2).map(|kv| (kv[0], kv[1]));
			push_object(&mut out, pairs_iter, usize::MAX).expect("unbounded");
			assert_eq!(out, JsString::from(expected), "{pairs:?}");
		}
	}

	/// Verifies on randomized valid JSON that `JSON.stringify(JSON.parse(s))`
	/// is idempotent (re-parsing and re-stringifying yields the exact same text).
	#[test]
	fn stringify_is_idempotent() {
		let mut rng = Rng::new();
		for _ in 0..ITERATIONS {
			let text = rng.json(0);
			let once = stringify(JsStr::from_str(&text)).expect("generated JSON is valid");
			assert_eq!(stringify(&once).as_ref(), Some(&once), "{text:?}");
		}
	}

	/// Verifies on randomized JSON arrays that [`parse`], [`count_array`],
	/// [`Item::parse`] + [`Item::push_json`], and [`Item::get`] (for indices,
	/// out-of-bounds index, and `"length"`) all agree.
	#[test]
	fn array_views_agree() {
		let mut rng = Rng::new();
		for _ in 0..ITERATIONS {
			let text = format!(
				"[{}]",
				(0..rng.below(5)).map(|_| rng.json(1)).collect::<Vec<_>>().join(",")
			);
			let text = JsStr::from_str(&text);
			let items = parse(text).expect("generated array is valid");
			assert_eq!(count_array(text), Some(items.len()), "{text:?}");
			let joined: Vec<JsString> = items.iter().map(json_of).collect();
			let mut rebuilt = JsString::from("[");
			for (i, item) in joined.iter().enumerate() {
				if i > 0 {
					rebuilt.push_str(",");
				}
				rebuilt.push_str(item);
			}
			rebuilt.push_str("]");
			assert_eq!(stringify(text), Some(rebuilt), "{text:?}");
			let array = Item::parse(text).expect("valid");
			for (i, json) in joined.iter().enumerate() {
				let key = JsString::from(i.to_string());
				let got = array.get(&key);
				assert!(
					matches!(&got, Some(Prop::Value(item)) if json_of(item) == *json),
					"{text:?}[{i}]"
				);
			}
			let past = JsString::from(items.len().to_string());
			assert!(matches!(array.get(&past), Some(Prop::Undefined)), "{text:?}");
			let len = array.get(JsStr::from_str("length"));
			let expected = items.len() as f64;
			assert!(
				matches!(len, Some(Prop::Value(Item::Num(n))) if n == expected),
				"{text:?}"
			);
		}
	}

	/// Verifies on randomly mutated inputs that [`Item::parse`], [`parse`], and
	/// [`count_array`] never panic, agree on array validity, and produce valid
	/// idempotent JSON whenever an input is accepted.
	#[test]
	fn corrupted_input_is_handled() {
		let mut rng = Rng::new();
		for _ in 0..ITERATIONS {
			let valid = rng.json(0);
			let text = rng.mutate(&format!("[{valid}]"));
			let text = JsStr::from_str(&text);
			let item = Item::parse(text);
			let is_array = matches!(item, Some(Item::Array(_)));
			assert_eq!(parse(text).is_some(), is_array, "{text:?}");
			assert_eq!(count_array(text).is_some(), is_array, "{text:?}");
			if let Some(item) = item {
				let once = json_of(&item);
				assert_eq!(stringify(&once).as_ref(), Some(&once), "{text:?}");
			}
		}
	}

	/// Verifies exact byte-limit enforcement in [`push_array`], [`ItemsWriter`],
	/// [`push_object`], [`Item::push_json`], [`Item::push_string`], and
	/// [`Item::push_set`] (including early rejection before allocating huge sparse
	/// array holes).
	#[test]
	fn limits_are_exact() {
		let mut rng = Rng::new();
		let strings = ["a", "", "\"", "😀", "é", "힣", "::", "k1", "k2", "0", "5"];
		let mixed = JsStr::from_str(r#"[1,null,"a::b",[2,"c"],{"k":"v"},true,"x"]"#);
		let mixed = parse(mixed).expect("valid");
		for _ in 0..ITERATIONS / 10 {
			let items: Vec<_> =
				(0..rng.below(6)).map(|_| JsStr::from_str(rng.pick(&strings))).collect();
			let items = || items.iter().map(|s| &**s);
			let mut full = JsString::new();
			push_array(&mut full, items(), usize::MAX).expect("unbounded");
			let fits = |limit| push_array(&mut JsString::new(), items(), limit).is_some();
			assert_limit(full.len(), fits, "push_array");

			let picked: Vec<&Item<'_>> =
				(0..rng.below(6)).map(|_| &mixed[rng.below(mixed.len())]).collect();
			let write = |out: &mut JsString, limit| {
				let mut writer = ItemsWriter::new(out, limit)?;
				picked.iter().try_for_each(|item| writer.push_item(item))?;
				items().try_for_each(|s| writer.push_str(s))?;
				writer.finish()
			};
			let mut full = JsString::new();
			write(&mut full, usize::MAX).expect("unbounded");
			let fits = |limit| write(&mut JsString::new(), limit).is_some();
			assert_limit(full.len(), fits, "ItemsWriter");
			let keys = ["k1", "__proto__", "0", "5"];
			let values: Vec<_> = items().collect();
			let pairs =
				|| keys.iter().map(|k| JsStr::from_str(k)).zip(values.iter().copied());
			let mut full = JsString::new();
			push_object(&mut full, pairs(), usize::MAX).expect("unbounded");
			let fits = |limit| push_object(&mut JsString::new(), pairs(), limit).is_some();
			assert_limit(full.len(), fits, "push_object");
		}
		// `push_set` reports overflow as `Some(false)`
		let array = Item::parse(JsStr::from_str("[1,2]")).expect("valid");
		let value = Some(JsStr::from_str("x"));
		for key in ["3", "length"] {
			let key = JsStr::from_str(key);
			let value = if key == JsStr::from_str("length") {
				Some(JsStr::from_str("5"))
			} else {
				value
			};
			let mut full = JsString::new();
			assert_eq!(array.push_set(&mut full, key, value, usize::MAX), Some(true));
			let fits = |limit| {
				array.push_set(&mut JsString::new(), key, value, limit).expect("no throw")
			};
			assert_limit(full.len(), fits, "push_set");
		}
		// elements inside elements, whose numbers grow as they are written
		let nested = r#"[1e20,[1e20,null,"a\"b"],{"k":[1e20,1e20],"0":true}]"#;
		let item = Item::parse(JsStr::from_str(nested)).expect("valid");
		let fits = |limit| item.push_json(&mut JsString::new(), limit).is_some();
		assert_limit(json_of(&item).len(), fits, "push_json");
		let list = Item::parse(JsStr::from_str("[1e20,[1e20,null,[1e20]],1]"));
		let list = list.expect("valid");
		let mut full = JsString::new();
		assert_eq!(list.push_string(&mut full, usize::MAX), Some(true));
		let fits = |limit| {
			list.push_string(&mut JsString::new(), limit).expect("no throw")
		};
		assert_limit(full.len(), fits, "push_string");
		let object = Item::parse(JsStr::from_str(r#"{"a":[1e20,{"b":1e20}],"k":1}"#));
		let object = object.expect("valid");
		for key in ["k", "new"] {
			let key = JsStr::from_str(key);
			let mut full = JsString::new();
			assert_eq!(object.push_set(&mut full, key, value, usize::MAX), Some(true));
			let fits = |limit| {
				object.push_set(&mut JsString::new(), key, value, limit).expect("no throw")
			};
			assert_limit(full.len(), fits, "push_set on an object");
		}
		// far holes are rejected before allocating them
		let far = |key, value| {
			array.push_set(&mut JsString::new(), JsStr::from_str(key), value, 100)
		};
		assert_eq!(far("4294967294", value), Some(false));
		assert_eq!(far("length", Some(JsStr::from_str("4294967295"))), Some(false));
	}

	/// Compares [`JsonWriter::push_quoted`] against [`quote_ref`] on random
	/// UTF-16 strings spanning 8-byte SWAR word boundaries, `U+D000..=U+D7FF`
	/// non-surrogates (`0xED` lead byte), surrogate pairs, lone surrogates, and
	/// exact byte limits.
	#[test]
	fn quoted_matches_reference() {
		const UNITS: &[u16] = &[
			0x61, 0x7A, 0x22, 0x5C, 0x2F, 0x08, 0x0C, 0x0A, 0x0D, 0x09, 0x00, 0x1F, 0x7F,
			0xE9, 0x2028, 0xD000, 0xD7A3, 0xD7FF, 0xE000, 0xFFFF, 0xD83D, 0xDE00, 0xD800,
			0xDC00,
		];
		let mut rng = Rng::new();
		for _ in 0..ITERATIONS {
			let units: Vec<u16> = (0..rng.below(41))
				.map(
					|_| if rng.below(3) == 0 { UNITS[rng.below(UNITS.len())] } else { 0x61 },
				)
				.collect();
			let mut s = JsString::new();
			units.iter().for_each(|&unit| s.push_code_unit(unit));
			let mut out = JsString::new();
			JsonWriter::new(&mut out, usize::MAX).push_quoted(&s).expect("unbounded");
			let got: Vec<u16> = out.code_units().collect();
			assert_eq!(got, quote_ref(&units), "{s:?}");
			let fits = |limit| {
				JsonWriter::new(&mut JsString::new(), limit).push_quoted(&s).is_some()
			};
			assert_limit(out.len(), fits, "push_quoted");
		}
	}

	/// Verifies that [`DEEP`]-level nested arrays and objects parse, serialize,
	/// convert, index, and fail cleanly when unbalanced without overflowing the
	/// call stack.
	#[test]
	fn deep_nesting_is_stack_safe() {
		let arrays = format!("{}{}", "[".repeat(DEEP), "]".repeat(DEEP));
		let text = JsStr::from_str(&arrays);
		assert_eq!(stringify(text).as_deref(), Some(text));
		assert_eq!(count_array(text), Some(1));
		let item = Item::parse(text).expect("valid");
		let mut out = JsString::new();
		assert_eq!(item.push_string(&mut out, usize::MAX), Some(true));
		assert!(out.is_empty());
		assert!(matches!(
			item.get(JsStr::from_str("0")),
			Some(Prop::Value(Item::Array(_)))
		));
		let objects = format!("{}1{}", "{\"a\":".repeat(DEEP), "}".repeat(DEEP));
		let text = JsStr::from_str(&objects);
		assert_eq!(stringify(text).as_deref(), Some(text));
		let unbalanced = "[".repeat(DEEP);
		assert!(Item::parse(JsStr::from_str(&unbalanced)).is_none());
		assert!(count_array(JsStr::from_str(&unbalanced)).is_none());
	}

	/// Exhaustively tests every string of length `0..=SHORT_LEN` over
	/// [`JSON_SYNTAX`] against Node 26 [`SHORT_ACCEPTED`], verifying
	/// [`Item::parse`], [`Item::push_json`], [`parse`], and [`count_array`].
	#[test]
	fn short_syntax_matches_node() {
		let accepted: FxHashMap<&str, &str> = SHORT_ACCEPTED.iter().copied().collect();
		let texts = short_texts(SHORT_LEN);
		for text in &texts {
			let js = JsStr::from_str(text);
			let expected = accepted.get(text.as_str()).map(|&json| JsString::from(json));
			let is_array = expected.as_ref().is_some_and(|json| json.starts_with("["));
			assert_eq!(stringify(js), expected, "{text:?}");
			assert_eq!(parse(js).is_some(), is_array, "{text:?}");
			assert_eq!(count_array(js).is_some(), is_array, "{text:?}");
		}
		let all: usize = (0..=SHORT_LEN as u32).map(|k| JSON_SYNTAX.len().pow(k)).sum();
		let found =
			texts.iter().filter(|text| accepted.contains_key(text.as_str())).count();
		let short =
			SHORT_ACCEPTED.iter().filter(|(text, _)| text.chars().count() <= SHORT_LEN);
		assert_eq!((texts.len(), found), (all, short.count()));
	}

	/// Verifies across exhaustive short inputs and randomized/mutated JSON that
	/// [`JsonParser::skip_val`], [`JsonParser::stringify`], and
	/// [`JsonParser::stringify_js`] agree on validity, consumed length, and
	/// output with [`Item::parse`] + [`Item::push_json`] / [`Item::push_string`].
	#[test]
	fn raw_parsers_agree_with_skip_val() {
		let mut rng = Rng::new();
		let mut texts = short_texts(SHORT_LEN);
		for _ in 0..ITERATIONS {
			let valid = rng.json(0);
			texts.push(rng.mutate(&valid));
			texts.push(valid);
		}
		texts.extend(
			["null", "{\"toString\":1}", "[{\"toString\":1}]", " [1, [2]] x"]
				.map(String::from),
		);
		for text in &texts {
			let js = JsStr::from_str(text);
			let mut skip = JsonParser { rest: js };
			let end = skip.skip_val().map(|()| js.len() - skip.rest.len());
			let mut emit = JsonParser { rest: js };
			let mut json = JsString::new();
			let emitted = emit
				.stringify(&mut json, usize::MAX)
				.map(|()| js.len() - emit.rest.len());
			assert_eq!(emitted, end, "stringify {text:?}");
			let mut convert = JsonParser { rest: js };
			let mut string = JsString::new();
			let comma = |out: &mut JsString| {
				out.push_str(",");
				true
			};
			let converted = convert.stringify_js(&mut string, comma).map(|_| string);
			let Some(end) = end else {
				assert_eq!(converted, None, "stringify_js {text:?}");
				continue;
			};
			let item = Item::parse(&js[..end]).expect("skip_val accepted it");
			assert_eq!(json, json_of(&item), "stringify {text:?}");
			let mut expected = JsString::new();
			let expected = item.push_string(&mut expected, usize::MAX).map(|_| expected);
			assert_eq!(converted, expected, "stringify_js {text:?}");
		}
	}
}
