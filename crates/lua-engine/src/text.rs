//! JS strings and numbers as Wasmoon passes them, and the texts of errors.
use std::borrow::Cow;

/// The bytes Wasmoon's `lua_pushstring` receives for a JS string: Emscripten 3.1 `stringToUTF8Array`, which pairs
/// any surrogate unit with the unit after it (0 past the end), then the C string ends at the first NUL byte.
pub fn js_string_bytes(units: &[u16]) -> Vec<u8> { emscripten_utf8(units, true) }

/// The bytes Wasmoon's `loadString` compiles for a JS string: those of [`js_string_bytes`] without the end at a NUL.
pub fn js_source_bytes(units: &[u16]) -> Vec<u8> { emscripten_utf8(units, false) }

const STRETCH: usize = 8;

fn emscripten_utf8(units: &[u16], until_nul: bool) -> Vec<u8> {
    let mut output = Vec::with_capacity(units.len());
    let mut index = 0;
    while index < units.len() {
        // Most texts are ASCII over long stretches.
        while let Some(block) = units.get(index..index + STRETCH).filter(|block| (1..0x80).contains(&block[0])) {
            if block.iter().fold(false, |other, unit| other | (unit.wrapping_sub(1) > 126)) { break; }
            let mut bytes = [0; STRETCH];
            for (byte, unit) in bytes.iter_mut().zip(block) { *byte = *unit as u8; }
            output.extend_from_slice(&bytes);
            index += STRETCH;
        }
        if index == units.len() { break; }
        let mut point = units[index] as u32;
        if (0xd800..=0xdfff).contains(&point) {
            index += 1;
            let next = units.get(index).copied().unwrap_or(0) as u32;
            point = 0x10000 + ((point & 0x3ff) << 10) + (next & 0x3ff);
        }
        index += 1;
        if point == 0 && until_nul { break; }
        if point < 0x80 { output.push(point as u8); }
        else if point < 0x800 { output.extend([0xc0 | (point >> 6) as u8, 0x80 | (point & 63) as u8]); }
        else if point < 0x10000 {
            output.extend([0xe0 | (point >> 12) as u8, 0x80 | (point >> 6 & 63) as u8, 0x80 | (point & 63) as u8]);
        } else {
            output.extend([0xf0 | (point >> 18) as u8, 0x80 | (point >> 12 & 63) as u8, 0x80 | (point >> 6 & 63) as u8,
                0x80 | (point & 63) as u8]);
        }
    }
    output
}

fn utf16(text: &str) -> Vec<u16> {
    let bytes = text.as_bytes();
    let mut output = Vec::with_capacity(bytes.len().div_ceil(3));
    let mut index = 0;
    while index < bytes.len() {
        while let Some(block) = bytes.get(index..index + STRETCH).filter(|block| block.is_ascii()) {
            let mut units = [0; STRETCH];
            for (unit, byte) in units.iter_mut().zip(block) { *unit = u16::from(*byte); }
            output.extend_from_slice(&units);
            index += STRETCH;
        }
        let Some(character) = text[index..].chars().next() else { break };
        output.extend_from_slice(character.encode_utf16(&mut [0; 2]));
        index += character.len_utf8();
    }
    output
}

/// The JS string Wasmoon reads from the bytes of a Lua string.
// Only bytes owned by Lua, including its one trailing NUL, may be consulted. A short text that ends inside a character
// makes Wasmoon read whatever follows; that character becomes U+FFFD here, as the end of a longer text does.
pub fn js_string_units(bytes: &[u8]) -> Vec<u16> {
    let end = bytes.iter().position(|value| *value == 0).unwrap_or(bytes.len());
    if end > 16 {
        let text = std::str::from_utf8(&bytes[..end]).map_or_else(|_| String::from_utf8_lossy(&bytes[..end]), Cow::Borrowed);
        return utf16(text.strip_prefix('\u{feff}').unwrap_or(&text));
    }
    let mut output = Vec::new();
    let mut position = 0;
    while position < end {
        let first = bytes[position];
        let width = if first & 128 == 0 { 1 } else if first & 224 == 192 { 2 } else if first & 240 == 224 { 3 } else { 4 };
        if position + width - 1 > bytes.len() { output.push(0xfffd); break; }
        let byte = |offset: usize| if offset == bytes.len() { 0 } else { bytes[offset] };
        let value = match width {
            1 => first as u32,
            2 => ((first & 31) as u32) << 6 | (byte(position + 1) & 63) as u32,
            3 => ((first & 15) as u32) << 12 | ((byte(position + 1) & 63) as u32) << 6 | (byte(position + 2) & 63) as u32,
            _ => ((first & 7) as u32) << 18 | ((byte(position + 1) & 63) as u32) << 12
                | ((byte(position + 2) & 63) as u32) << 6 | (byte(position + 3) & 63) as u32,
        };
        if value < 65536 { output.push(value as u16); }
        else { let value = value - 65536; output.push((55296 | value >> 10) as u16); output.push((56320 | value & 1023) as u16); }
        position += width;
    }
    output
}

fn whitespace(value: u16) -> bool {
    matches!(value, 0x0009..=0x000d | 0x0020 | 0x00a0 | 0x1680 | 0x2000..=0x200a | 0x2028 | 0x2029 | 0x202f | 0x205f | 0x3000 | 0xfeff)
}

/// `Number(text)` of a JS string.
pub fn js_number(value: &[u16]) -> f64 {
    let start = value.iter().position(|unit| !whitespace(*unit)).unwrap_or(value.len());
    let end = value.iter().rposition(|unit| !whitespace(*unit)).map_or(start, |index| index + 1);
    let value = &value[start..end];
    if value.is_empty() { return 0.0; }
    if value.iter().any(|unit| *unit > 127) { return f64::NAN; }
    let bytes = value.iter().map(|unit| *unit as u8).collect::<Vec<_>>();
    if bytes == b"Infinity" || bytes == b"+Infinity" { return f64::INFINITY; }
    if bytes == b"-Infinity" { return f64::NEG_INFINITY; }
    if bytes.len() >= 2 && bytes[0] == b'0' {
        let bits = match bytes[1] { b'x' | b'X' => 4, b'b' | b'B' => 1, b'o' | b'O' => 3, _ => 0 };
        if bits != 0 { return radix_number(&bytes[2..], bits); }
    }
    let mut index = usize::from(matches!(bytes[0], b'+' | b'-'));
    let mut digits = 0;
    while index < bytes.len() && bytes[index].is_ascii_digit() { digits += 1; index += 1; }
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_digit() { digits += 1; index += 1; }
    }
    if digits == 0 { return f64::NAN; }
    if index < bytes.len() && matches!(bytes[index], b'e' | b'E') {
        index += 1;
        if index < bytes.len() && matches!(bytes[index], b'+' | b'-') { index += 1; }
        let before = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() { index += 1; }
        if before == index { return f64::NAN; }
    }
    if index != bytes.len() { return f64::NAN; }
    std::str::from_utf8(&bytes).unwrap().parse::<f64>().unwrap_or(f64::NAN)
}

fn radix_number(bytes: &[u8], width: usize) -> f64 {
    if bytes.is_empty() { return f64::NAN; }
    let mut significand = 0_u64;
    let mut length = 0_usize;
    let mut guard = false;
    let mut sticky = false;
    for byte in bytes {
        let digit = match byte { b'0'..=b'9' => byte - b'0', b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10, _ => return f64::NAN };
        if digit as usize >= 1 << width { return f64::NAN; }
        for shift in (0..width).rev() {
            let bit = digit >> shift & 1;
            if length == 0 && bit == 0 { continue; }
            if length < 53 { significand = significand * 2 + bit as u64; }
            else if length == 53 { guard = bit != 0; }
            else { sticky |= bit != 0; }
            length += 1;
        }
    }
    if length == 0 { return 0.0; }
    if length <= 53 { return significand as f64; }
    if guard && (sticky || significand & 1 != 0) { significand += 1; }
    if length > 1024 { return f64::INFINITY; }
    significand as f64 * 2_f64.powi((length - 53) as i32)
}

/// The text [`js_string_units`] reads from these bytes, when it is the bytes themselves.
pub fn js_unchanged(bytes: &[u8]) -> Option<&str> {
    if bytes.contains(&0) || bytes.len() > 16 && bytes.starts_with("\u{feff}".as_bytes()) { return None; }
    std::str::from_utf8(bytes).ok()
}

/// Whether a JS string is this text.
pub fn units_are(units: &[u16], text: &str) -> bool { units.iter().copied().eq(text.encode_utf16()) }

/// The text of an error, cut after 4,096 bytes.
pub fn diagnostic(error: &dyn std::fmt::Display) -> String {
    use std::fmt::Write;
    struct Output { text: String, truncated: bool }
    impl std::fmt::Write for Output {
        fn write_str(&mut self, value: &str) -> std::fmt::Result {
            let remaining = 4093 - self.text.len();
            if value.len() <= remaining { self.text.push_str(value); return Ok(()); }
            let mut end = remaining;
            while !value.is_char_boundary(end) { end -= 1; }
            self.text.push_str(&value[..end]);
            self.truncated = true;
            Err(std::fmt::Error)
        }
    }
    let mut output = Output { text: String::new(), truncated: false };
    let _ = write!(&mut output, "{error}");
    if output.truncated { output.text.push_str("..."); }
    output.text
}

#[cfg(test)]
mod tests {
    use super::{js_source_bytes, js_string_bytes, js_string_units, js_unchanged};

    // A part is shorter than the stretches a long text is read in.
    #[test]
    fn a_long_text_reads_as_its_parts() {
        let parts: [&[u16]; 8] = [&[0x7f], &[0x80], &[0x7ff], &[0xac00], &[0xfeff], &[0xd83e, 0xdd8a], &[0xd800, 0x79], &[0xdc00, 0xd83e]];
        for (before, part, after) in (0..20).flat_map(|before| parts.map(|part| (before, part))).flat_map(|(before, part)| [0, 1, 7, 8, 17].map(|after| (before, part, after))) {
            let units = [&vec![0x61; before], part, &vec![0x7a; after]].concat();
            let bytes = [b"a".repeat(before), js_string_bytes(part), b"z".repeat(after)].concat();
            assert_eq!(js_string_bytes(&units), bytes);
            assert_eq!(js_source_bytes(&units), bytes);
            if before > 0 { assert_eq!(js_string_units(&bytes), std::str::from_utf8(&bytes).unwrap().encode_utf16().collect::<Vec<_>>()); }
            let ended = [&units[..], &[0], &[0x62; 9]].concat();
            assert_eq!(js_string_bytes(&ended), bytes);
            assert_eq!(js_source_bytes(&ended), [&bytes[..], b"\0bbbbbbbbb"].concat());
        }
    }

    // The copy an engine saves must be the text that the long way gives.
    #[test]
    fn a_text_taken_as_it_is_reads_the_same() {
        let long = "x".repeat(17);
        for text in ["", "a", "한글 🦊", "\u{feff}", "\u{feff}x", &long, &format!("x\u{feff}{long}"), &"한글 🦊".repeat(9)] {
            assert_eq!(js_unchanged(text.as_bytes()), Some(text));
            assert_eq!(js_string_units(text.as_bytes()), text.encode_utf16().collect::<Vec<_>>());
        }
        for bytes in [b"a\0b".as_slice(), b"\0", b"\xff", b"\xed\xa0\x80", b"x\xe2\x82", format!("\u{feff}{long}").as_bytes(), format!("{long}\0").as_bytes()] {
            assert_eq!(js_unchanged(bytes), None, "{bytes:?}");
        }
    }
}
