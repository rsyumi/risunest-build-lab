//! Base64 encoding and decoding matching the npm `buffer` polyfill.
//!
//! [`encode`] matches `Buffer.from(bytes).toString('base64')`
//! (standard RFC 4648 Base64 with `=` padding).
//!
//! [`decode`] matches `Buffer.from(s, 'base64')` in the npm `buffer` polyfill
//! used by RisuAI. It accepts both standard (`+`, `/`) and URL-safe (`-`, `_`)
//! digits, stops at the first `=`, and ignores every other character
//! (including non-ASCII).

use std::ptr;

use super::{JsStr, JsString};

/// Lookup value in [`DECODE`] for bytes that are ignored during decoding.
///
/// Both `SKIP` and [`STOP`] are `>= 64`, so a single bitwise OR across a chunk
/// detects any non-digit byte when the result is `>= 64`.
const SKIP: u8 = 0xFE;

/// Lookup value in [`DECODE`] for `=`, which stops decoding immediately.
const STOP: u8 = 0xFF;

/// Standard Base64 alphabet (RFC 4648 Section 4) used by [`encode`].
const DIGITS: &[u8; 64] =
	b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Byte-to-6-bit-value lookup table used by [`decode`] and [`decode_tail`].
///
/// Maps:
/// - Standard digits (`A`–`Z`, `a`–`z`, `0`–`9`, `+`, `/`) to `0..64`.
/// - URL-safe digits (`-`, `_`) to `62` and `63`.
/// - `=` to [`STOP`].
/// - All other bytes (including non-ASCII `0x80..=0xFF`) to [`SKIP`].
const DECODE: [u8; 256] = {
	let mut table = [SKIP; 256];
	let mut i = 0;
	while i < 64 {
		table[DIGITS[i] as usize] = i as u8;
		i += 1;
	}
	table[b'-' as usize] = 62;
	table[b'_' as usize] = 63;
	table[b'=' as usize] = STOP;
	table
};

/// Encodes `bytes` as standard Base64 and appends the result to `out`.
///
/// Matches `Buffer.from(bytes).toString('base64')`:
/// - Uses the standard RFC 4648 Section 4 alphabet (`A`–`Z`, `a`–`z`, `0`–`9`,
///   `+`, `/`).
/// - Pads the output with `=` to a multiple of 4 ASCII characters.
/// - Appends directly to `out` without clearing its existing contents.
pub(crate) fn encode(bytes: &[u8], out: &mut JsString) {
	// SAFETY: only ASCII Base64 bytes are pushed.
	let buf = unsafe { out.as_mut_vec() };
	buf.reserve(bytes.len().div_ceil(3) * 4);
	for chunk in bytes.chunks(3) {
		let byte = |i| chunk.get(i).map_or(0, |&b| u32::from(b));
		let n = byte(0) << 16 | byte(1) << 8 | byte(2);
		for i in 0..4 {
			let digit = DIGITS[(n >> (18 - 6 * i) & 0x3F) as usize];
			buf.push(if i <= chunk.len() { digit } else { b'=' });
		}
	}
}

/// Decodes a Base64 [`JsStr`] into bytes, matching `Buffer.from(s, 'base64')`
/// in the npm `buffer` polyfill.
///
/// Decoding rules:
/// - Accepts standard (`+`, `/`) and URL-safe (`-`, `_`) digits, even mixed.
/// - Stops at the first `=`. Trailing `=` padding is optional.
/// - Ignores all other characters without error, including whitespace,
///   punctuation, and all non-ASCII text (such as emoji or lone surrogates).
/// - Drops leftover trailing bits when fewer than 8 bits remain (for example,
///   one trailing digit has 6 bits and produces no byte).
///
/// # Implementation
///
/// Scans `s.as_bytes()` directly. In WTF-8, ASCII bytes are `0x00..=0x7F`
/// and non-ASCII characters only use bytes `>= 0x80`. Because [`DECODE`] maps
/// all bytes `>= 0x80` to [`SKIP`], non-ASCII text is ignored automatically.
///
/// The fast path decodes 16-byte and 4-byte digit groups straight into `out`,
/// skipping [`SKIP`] bytes between groups. It only processes full 4-digit
/// groups, so 0 bits are left buffered when the loop stops. If bytes remain
/// before `=`, [`decode_tail`] decodes the rest.
pub(crate) fn decode(s: &JsStr) -> Vec<u8> {
	let bytes = s.as_bytes();
	let len = bytes.len();
	let cap = len / 4 * 3 + (len & 3).saturating_sub(1);
	let mut out = Vec::<u8>::with_capacity(cap);
	let dst = out.as_mut_ptr();
	let (mut at, mut written) = (0, 0);
	// fast path; always exits at `bits == 0`
	loop {
		for chunk in bytes[at..].as_chunks::<16>().0 {
			let d = chunk.map(|b| DECODE[b as usize]);
			if d.iter().fold(0, |a, &b| a | b) >= 64 {
				break;
			}
			let pack = |d: &[u8]| {
				(u64::from(d[0]) << 58
					| u64::from(d[1]) << 52
					| u64::from(d[2]) << 46
					| u64::from(d[3]) << 40
					| u64::from(d[4]) << 34
					| u64::from(d[5]) << 28
					| u64::from(d[6]) << 22
					| u64::from(d[7]) << 16)
					.to_be_bytes()
			};
			// SAFETY: `4 * written <= 3 * at` and `at + 16 <= len`,
			//         so `written + 12 <= cap`
			unsafe {
				ptr::copy_nonoverlapping(pack(&d[..8]).as_ptr(), dst.add(written), 6);
				ptr::copy_nonoverlapping(pack(&d[8..]).as_ptr(), dst.add(written + 6), 6);
			}
			written += 12;
			at += 16;
		}
		for chunk in bytes[at..].as_chunks::<4>().0 {
			let [d0, d1, d2, d3] = chunk.map(|b| DECODE[b as usize]);
			if (d0 | d1 | d2 | d3) >= 64 {
				break;
			}
			let n = u32::from(d0) << 26
				| u32::from(d1) << 20
				| u32::from(d2) << 14
				| u32::from(d3) << 8;
			// SAFETY: `4 * written <= 3 * at` and `at + 4 <= len`, so `written + 3 <= cap`
			unsafe {
				ptr::copy_nonoverlapping(n.to_be_bytes().as_ptr(), dst.add(written), 3);
			}
			written += 3;
			at += 4;
		}
		// skip ignored bytes between groups; non-ASCII bytes are all `SKIP`
		let start = at;
		while at < len && DECODE[bytes[at] as usize] == SKIP {
			at += 1;
		}
		if at == start {
			break;
		}
	}
	// SAFETY: `written <= cap` and `out[..written]` are initialized
	unsafe { out.set_len(written) };
	if at == len || bytes[at] == b'=' {
		return out;
	}
	decode_tail(bytes[at..].iter().copied(), &mut out);
	out
}

/// Decodes Base64 digits from a byte stream and appends the bytes to `out`.
///
/// Collects valid 6-bit ASCII digits and pushes a byte to `out` each time 8
/// or more bits are ready. Stops at [`STOP`] (`'='`), ignores [`SKIP`] bytes
/// (including non-ASCII bytes `>= 0x80`), and drops fewer than 8 leftover
/// bits at the end.
fn decode_tail(chars: impl Iterator<Item = u8>, out: &mut Vec<u8>) {
	let (mut acc, mut bits) = (0u32, 0);
	for c in chars {
		let digit = DECODE[c as usize];
		if digit >= 64 {
			if digit == STOP {
				break;
			}
			continue;
		}
		acc = acc << 6 | u32::from(digit);
		bits += 6;
		if bits >= 8 {
			bits -= 8;
			out.push((acc >> bits) as u8);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Random-test iterations; fewer under Miri.
	const ITERATIONS: usize = if cfg!(miri) { 100 } else { 10_000 };

	/// Reference decoder matching `base64clean` (`buffer`) and `toByteArray`
	/// (`base64-js`).
	///
	/// Works directly on UTF-16 code units with no lookup table or fast path so
	/// tests can check [`decode`] independently.
	fn decode_ref(s: &JsStr) -> Vec<u8> {
		let digit = |unit: u16| match u8::try_from(unit).ok()? {
			c @ b'A'..=b'Z' => Some(c - b'A'),
			c @ b'a'..=b'z' => Some(c - b'a' + 26),
			c @ b'0'..=b'9' => Some(c - b'0' + 52),
			b'+' | b'-' => Some(62),
			b'/' | b'_' => Some(63),
			_ => None,
		};
		// base64clean
		let d: Vec<u32> = s
			.code_units()
			.take_while(|&unit| unit != u16::from(b'='))
			.filter_map(digit)
			.map(u32::from)
			.collect();
		if d.len() < 2 {
			return Vec::new();
		}
		// toByteArray
		let mut bytes = Vec::new();
		let (groups, tail) = d.as_chunks::<4>();
		for &[a, b, c, d] in groups {
			let n = a << 18 | b << 12 | c << 6 | d;
			bytes.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8]);
		}
		match *tail {
			[a, b] => bytes.push((a << 2 | b >> 4) as u8),
			[a, b, c] => {
				let n = a << 10 | b << 4 | c >> 2;
				bytes.extend_from_slice(&[(n >> 8) as u8, n as u8]);
			}
			_ => {}
		}
		bytes
	}

	/// Verifies [`encode`] against RFC 4648 Section 10 vectors and all byte
	/// values (`0..=255`).
	#[test]
	fn encode_vectors() {
		let cases: &[(&[u8], &str)] = &[
			(b"", ""),
			(b"f", "Zg=="),
			(b"fo", "Zm8="),
			(b"foo", "Zm9v"),
			(b"foob", "Zm9vYg=="),
			(b"fooba", "Zm9vYmE="),
			(b"foobar", "Zm9vYmFy"),
		];
		for &(raw, expected) in cases {
			let mut out = JsString::new();
			encode(raw, &mut out);
			assert_eq!(*out, *expected, "{raw:?}");
		}
		// 0..=255
		const ALL: &str = "\
			AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEy\
			MzQ1Njc4OTo7PD0+P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5fYGFiY2Rl\
			ZmdoaWprbG1ub3BxcnN0dXZ3eHl6e3x9fn+AgYKDhIWGh4iJiouMjY6PkJGSk5SVlpeY\
			mZqbnJ2en6ChoqOkpaanqKmqq6ytrq+wsbKztLW2t7i5uru8vb6/wMHCw8TFxsfIycrL\
			zM3Oz9DR0tPU1dbX2Nna29zd3t/g4eLj5OXm5+jp6uvs7e7v8PHy8/T19vf4+fr7/P3+\
			/w==";
		let raw: Vec<u8> = (0..=255).collect();
		let mut out = JsString::new();
		encode(&raw, &mut out);
		assert_eq!(*out, *ALL);
	}

	/// Verifies [`decode`] and [`decode_ref`] against fixed npm `buffer`
	/// vectors: padding, trailing bits, early `=`, mixed alphabets, ignored
	/// ASCII/non-ASCII characters, emoji, and lone surrogates.
	#[test]
	fn decode_vectors() {
		let cases: &[(&str, &[u8])] = &[
			("", &[]),
			("Zg==", &[102]),
			// partial/no padding
			("Zg=", &[102]),
			("Zg", &[102]),
			// dangling 6 bits
			("Z", &[]),
			("Zm9v", &[102, 111, 111]),
			("Zm9vYg", &[102, 111, 111, 98]),
			("Zm9vYmFy", &[102, 111, 111, 98, 97, 114]),
			("Zm9vYmFy====", &[102, 111, 111, 98, 97, 114]),
			// stops at first `=`
			("YQ=AAAA", &[97]),
			("A=B", &[]),
			("====", &[]),
			// mixed standard and URL-safe
			("-_8", &[251, 255]),
			("+/8", &[251, 255]),
			("-_+/", &[251, 255, 191]),
			// skips whitespace and junk
			("Zm9v\r\nYmFy", &[102, 111, 111, 98, 97, 114]),
			(" Z m 9 v ", &[102, 111, 111]),
			("!Zm9v!", &[102, 111, 111]),
			("Zm\tlv", &[102, 105, 111]),
			// non-ASCII (low bytes `A` / `=`, emoji)
			("QUFBŁłŃń", &[65, 65, 65]),
			("QUŁFB", &[65, 65, 65]),
			("ŁłĽŃ", &[]),
			("QUĽFB", &[65, 65, 65]),
			("Q㴽UFB", &[65, 65, 65]),
			("QUFBQUĽĽQUFB", &[65, 65, 65, 65, 68, 20, 20]),
			("Zm9vé", &[102, 111, 111]),
			("QUFB😀QUFB", &[65, 65, 65, 65, 65, 65]),
			// issue #18
			("{\"😀\":{\"a\":\"00\"", &[107, 77]),
		];
		for &(input, expected) in cases {
			let s = JsStr::from_str(input);
			assert_eq!(decode(s), expected, "{input:?}");
			assert_eq!(decode_ref(s), expected, "reference: {input:?}");
		}
		// lone surrogates
		let cases: &[(&[u16], &[u8])] = &[
			(&[0xD841, 0xD842], &[65, 65, 65, 65, 65, 65]),
			(&[0xDC41, 0xD842, 0xD83D], &[65, 65, 65, 65, 65, 65]),
		];
		for &(units, expected) in cases {
			let mut s = JsString::from("QUFB");
			units.iter().for_each(|&unit| s.push_code_unit(unit));
			s.push_str("QUFB");
			assert_eq!(decode(&s), expected, "{s:?}");
			assert_eq!(decode_ref(&s), expected, "reference: {s:?}");
		}
	}

	/// Inserts whitespace, punctuation, `=`, non-ASCII, and surrogates at every
	/// position (`0..=48`) of a 48-digit Base64 string to test fast-path and
	/// [`decode_tail`] transitions against [`decode_ref`].
	#[test]
	fn fast_path_boundaries() {
		let raw: Vec<u8> = (0..36).map(|i| (i * 73 + 5) as u8).collect();
		let mut base = JsString::new();
		encode(&raw, &mut base);
		assert_eq!(base.len(), 48);
		let disruptors: &[&[u16]] = &[
			&[0x0A],                   // `\n`
			&[0x0D, 0x0A],             // `\r\n`
			&[0x20, 0x20, 0x0A],       // 3 junk bytes
			&[0x20, 0x20, 0x20, 0x20], // 4 junk bytes
			&[0x21],                   // `!`
			&[0x3D],                   // `=`
			&[0x00E9],                 // `é`
			&[0x0141],                 // `Ł`
			&[0x013D],                 // `Ľ`
			&[0x3D3D],                 // `㴽`
			&[0xD841],                 // lone high surrogate
			&[0xDC2B],                 // lone low surrogate
			&[0xD83D, 0xDE00],         // `😀`
		];
		for at in 0..=base.len() {
			for &units in disruptors {
				let mut s = base[..at].to_owned();
				units.iter().for_each(|&unit| s.push_code_unit(unit));
				s.push_str(&base[at..]);
				assert_eq!(decode(&s), decode_ref(&s), "{s:?}");
			}
		}
	}

	/// Checks decoded lengths (`len * 6 / 8`) for unpadded digit strings of
	/// length `0..=70`, and [`encode`]/[`decode`] round trips for `0..=128`
	/// raw bytes.
	#[test]
	fn decode_lengths() {
		for len in 0..=70 {
			let s: String = DIGITS.iter().cycle().take(len).map(|&b| b as char).collect();
			let s = JsStr::from_str(&s);
			let out = decode(s);
			assert_eq!(out.len(), len * 6 / 8, "len {len}");
			assert_eq!(out, decode_ref(s), "len {len}");
		}
		for len in 0..=128usize {
			let raw: Vec<u8> = (0..len).map(|i| (i * 37 + 13) as u8).collect();
			let mut enc = JsString::new();
			encode(&raw, &mut enc);
			assert_eq!(enc.len(), len.div_ceil(3) * 4, "len {len}");
			assert_eq!(decode(&enc), raw, "len {len}");
		}
	}

	/// Compares [`decode`] against [`decode_ref`] on [`ITERATIONS`] seeded
	/// random inputs (~90% valid digits, ~10% edge cases like `=`, whitespace,
	/// URL-safe digits, non-ASCII, and surrogates).
	#[test]
	fn random_differential() {
		let mut state = 0x9E37_79B9_7F4A_7C15u64;
		let mut next = move || {
			state ^= state << 13;
			state ^= state >> 7;
			state ^= state << 17;
			state
		};
		let specials: &[&[u16]] = &[
			&[0x3D],           // `=`
			&[0x0A],           // `\n`
			&[0x20],           // ` `
			&[0x21],           // `!`
			&[0x2D],           // `-`
			&[0x5F],           // `_`
			&[0x00E9],         // `é`
			&[0x0141],         // `Ł`
			&[0x013D],         // `Ľ`
			&[0x3D3D],         // `㴽`
			&[0xD841],         // lone high surrogate
			&[0xDC2B],         // lone low surrogate
			&[0xD83D, 0xDE00], // `😀`
		];
		for _ in 0..ITERATIONS {
			let len = next() % 81;
			let mut s = JsString::new();
			for _ in 0..len {
				let r = next();
				if r % 100 < 90 {
					s.push_code_unit(u16::from(DIGITS[(r >> 8) as usize % 64]));
				} else {
					let units = specials[(r >> 8) as usize % specials.len()];
					units.iter().for_each(|&unit| s.push_code_unit(unit));
				}
			}
			assert_eq!(decode(&s), decode_ref(&s), "{s:?}");
		}
	}

	/// Verifies that [`encode`] appends without modifying existing bytes in
	/// `out` and emits only valid Base64 digits or `=`.
	#[test]
	fn encode_appends() {
		for prefix in ["", "head:", "Ł😀"] {
			let mut out = JsString::from(prefix);
			let start = out.len();
			encode(b"foobar", &mut out);
			encode(b"f", &mut out);
			let prefix = JsStr::from_str(prefix);
			assert_eq!(out[..start], *prefix);
			assert_eq!(out[start..], *"Zm9vYmFyZg==");
		}
		let raw: Vec<u8> = (0..=255).rev().collect();
		let mut out = JsString::new();
		encode(&raw, &mut out);
		assert!(out.as_bytes().iter().all(|&b| DECODE[usize::from(b)] < 64 || b == b'='));
	}
}
