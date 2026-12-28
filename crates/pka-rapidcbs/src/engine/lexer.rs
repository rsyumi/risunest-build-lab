use std::borrow::Cow;

use memchr::{memchr_iter, memchr2_iter};

use crate::jsimpl::{JsStr, JsString};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Token {
	Text { start: u32, end: u32 },
	Open,        // {{
	Close,       // }}
	LegacyOpen,  // {#
	LegacyClose, // #}
}

pub(super) fn next(source: &[u8], cursor: &mut u32) -> Option<Token> {
	let start = *cursor;
	let rest = &source[start as usize..];
	let token = match *rest {
		[] => return None,
		[b'{', b'{', ..] => Token::Open,
		[b'}', b'}', ..] => Token::Close,
		[b'{', b'#', ..] => Token::LegacyOpen,
		[b'#', b'}', ..] => Token::LegacyClose,
		_ => {
			// `#}` is caught via `}`
			let len = memchr2_iter(b'{', b'}', &rest[1..])
				.map(|offset| offset + 1)
				.find_map(|at| match rest[at - 1..] {
					[b'#', b'}', ..] => Some(at - 1),
					[_, b'{', b'{', ..] => Some(at),
					[_, b'{', b'#', ..] => Some(at),
					[_, b'}', b'}', ..] => Some(at),
					[_, b'#', b'}', ..] => Some(at),
					_ => None,
				})
				.unwrap_or(rest.len());
			let end = start + len as u32;
			*cursor = end;
			return Some(Token::Text { start, end });
		}
	};
	*cursor = start + 2;
	Some(token)
}

pub(super) fn split_open(source: &JsStr) -> Option<(&JsStr, &JsStr)> {
	let bytes = source.as_bytes();
	let at = memchr2_iter(b'{', b'<', bytes).find(|&at| match &bytes[at..] {
		[b'{', b'{' | b'#', ..] => true,
		// `{<user>` grows into `{{{user}}`
		[b'{', b'<', rest @ ..] | [b'<', rest @ ..] => tavern_macro_len(rest).is_some(),
		_ => false,
	})?;
	Some((&source[..at], &source[at..]))
}

pub(super) fn expand_tavern_macros(source: &JsStr) -> Cow<'_, JsStr> {
	let mut copied = 0;
	let mut expanded = JsString::new();
	for at in memchr_iter(b'<', source.as_bytes()) {
		let Some(len) = tavern_macro_len(&source.as_bytes()[at + 1..]) else {
			continue;
		};
		if expanded.is_empty() {
			expanded.reserve(source.len() + 16);
		}
		expanded.push_str(&source[copied..at]);
		expanded.push_str("{{");
		expanded.push_str(&source[at + 1..at + 1 + len]);
		expanded.push_str("}}");
		copied = at + len + 2; // skip `<alias>`
	}
	if copied == 0 {
		return Cow::Borrowed(source);
	}
	expanded.push_str(&source[copied..]);
	Cow::Owned(expanded)
}

fn tavern_macro_len(rest: &[u8]) -> Option<usize> {
	[&b"user"[..], b"char", b"bot"].into_iter().find_map(|alias| {
		let len = alias.len();
		(rest.get(len) == Some(&b'>') && rest[..len].eq_ignore_ascii_case(alias))
			.then_some(len)
	})
}
