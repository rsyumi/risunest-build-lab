// Stored values as UTF-16 JSON.
use super::{number_string, units, Units};

#[derive(Clone, Debug)]
pub(super) enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(Units),
    Arr(Vec<Json>),
    Obj(Vec<(Units, Json)>),
}

/// `JSON.stringify(value)`.
pub(super) fn json_string(value: &Json) -> Units {
    let mut out = Vec::new();
    write(&mut out, value);
    out
}
/// `JSON.stringify` of an object with these fields.
pub(super) fn json_object(fields: &[(Units, Json)]) -> Units {
    let mut out = Vec::new();
    write_object(&mut out, fields);
    out
}

/// `String(value)`; None is the TypeError of an object with a `toString` of its own.
pub(super) fn js_string(value: &Json) -> Option<Units> {
    Some(match value {
        Json::Null => units("null"),
        Json::Bool(value) => units(if *value { "true" } else { "false" }),
        Json::Num(value) => number_string(*value),
        Json::Str(value) => value.clone(),
        Json::Arr(values) => {
            let mut out = Vec::new();
            for (i, value) in values.iter().enumerate() {
                if i > 0 { out.push(44); }
                if !matches!(value, Json::Null) { out.extend(js_string(value)?); }
            }
            out
        }
        Json::Obj(fields) => {
            let own = units("toString");
            if fields.iter().any(|(name, _)| *name == own) { return None; }
            units("[object Object]")
        }
    })
}

fn write(out: &mut Units, value: &Json) {
    match value {
        Json::Null => out.extend(units("null")),
        Json::Bool(value) => out.extend(units(if *value { "true" } else { "false" })),
        Json::Num(value) => out.extend(if value.is_finite() { number_string(*value) } else { units("null") }),
        Json::Str(value) => quote(out, value),
        Json::Arr(values) => {
            out.push(91);
            for (i, value) in values.iter().enumerate() {
                if i > 0 { out.push(44); }
                write(out, value);
            }
            out.push(93);
        }
        Json::Obj(fields) => write_object(out, fields),
    }
}

fn write_object(out: &mut Units, fields: &[(Units, Json)]) {
    // Integer keys come first, in ascending order.
    let mut order: Vec<_> = (0..fields.len()).collect();
    order.sort_by_key(|&i| index_key(&fields[i].0).map_or((1, i), |n| (0, n as usize)));
    out.push(123);
    for (n, i) in order.into_iter().enumerate() {
        if n > 0 { out.push(44); }
        let (name, value) = &fields[i];
        quote(out, name);
        out.push(58);
        write(out, value);
    }
    out.push(125);
}

fn index_key(name: &[u16]) -> Option<u32> {
    if name.len() > 10 { return None; }
    let name = String::from_utf16(name).ok()?;
    name.parse().ok().filter(|n: &u32| *n != u32::MAX && n.to_string() == name)
}

fn quote(out: &mut Units, text: &[u16]) {
    out.push(34);
    let mut i = 0;
    while i < text.len() {
        let c = text[i];
        let escaped = match c {
            34 | 92 => c,
            8 => 98,
            9 => 116,
            10 => 110,
            12 => 102,
            13 => 114,
            0xd800..=0xdbff if text.get(i + 1).is_some_and(|c| (0xdc00..=0xdfff).contains(c)) => {
                out.extend_from_slice(&text[i..i + 2]);
                i += 2;
                continue;
            }
            0..=31 | 0xd800..=0xdfff => {
                out.extend(units(&format!("\\u{c:04x}")));
                i += 1;
                continue;
            }
            _ => {
                out.push(c);
                i += 1;
                continue;
            }
        };
        out.extend([92, escaped]);
        i += 1;
    }
    out.push(34);
}

#[cfg(test)]
pub(super) fn json_parse(s: &[u16]) -> Option<Json> {
    fn ws_json(s: &[u16], p: &mut usize) {
        while *p < s.len() && matches!(s[*p], 9 | 10 | 13 | 32) {
            *p += 1
        }
    }
    fn value(s: &[u16], p: &mut usize, d: usize) -> Option<Json> {
        if d > 64 {
            return None;
        }
        ws_json(s, p);
        let c = *s.get(*p)?;
        *p += 1;
        match c {
            34 => {
                let mut o = Vec::new();
                loop {
                    let c = *s.get(*p)?;
                    *p += 1;
                    if c == 34 {
                        return Some(Json::Str(o));
                    }
                    if c < 32 {
                        return None;
                    }
                    if c != 92 {
                        o.push(c);
                        continue;
                    }
                    let e = *s.get(*p)?;
                    *p += 1;
                    o.push(match e {
                        34 | 92 | 47 => e,
                        98 => 8,
                        102 => 12,
                        110 => 10,
                        114 => 13,
                        116 => 9,
                        117 => {
                            let h = s.get(*p..*p + 4)?;
                            let t = String::from_utf16(h).ok()?;
                            if !t.bytes().all(|c| c.is_ascii_hexdigit()) {
                                return None;
                            }
                            *p += 4;
                            u16::from_str_radix(&t, 16).ok()?
                        }
                        _ => return None,
                    })
                }
            }
            91 => {
                let mut o = Vec::new();
                ws_json(s, p);
                if s.get(*p) == Some(&93) {
                    *p += 1;
                    return Some(Json::Arr(o));
                }
                loop {
                    o.push(value(s, p, d + 1)?);
                    ws_json(s, p);
                    let c = *s.get(*p)?;
                    *p += 1;
                    if c == 93 {
                        break;
                    }
                    if c != 44 {
                        return None;
                    }
                }
                Some(Json::Arr(o))
            }
            123 => {
                let mut o: Vec<(Units, Json)> = Vec::new();
                ws_json(s, p);
                if s.get(*p) == Some(&125) {
                    *p += 1;
                    return Some(Json::Obj(o));
                }
                loop {
                    let Json::Str(k) = value(s, p, d + 1)? else {
                        return None;
                    };
                    ws_json(s, p);
                    if s.get(*p) != Some(&58) {
                        return None;
                    }
                    *p += 1;
                    let v = value(s, p, d + 1)?;
                    if let Some(pair) = o.iter_mut().find(|(key, _)| *key == k) {
                        pair.1 = v
                    } else {
                        o.push((k, v))
                    }
                    ws_json(s, p);
                    let c = *s.get(*p)?;
                    *p += 1;
                    if c == 125 {
                        break;
                    }
                    if c != 44 {
                        return None;
                    }
                }
                Some(Json::Obj(o))
            }
            _ => {
                *p -= 1;
                for (word, v) in [
                    (&[110, 117, 108, 108][..], Json::Null),
                    (&[116, 114, 117, 101][..], Json::Bool(true)),
                    (&[102, 97, 108, 115, 101][..], Json::Bool(false)),
                ] {
                    if s[*p..].starts_with(word) {
                        *p += word.len();
                        return Some(v);
                    }
                }
                let start = *p;
                if s.get(*p) == Some(&45) {
                    *p += 1
                }
                if s.get(*p) == Some(&48) {
                    *p += 1
                } else {
                    if !s.get(*p).is_some_and(|c| (49..=57).contains(c)) {
                        return None;
                    }
                    while s.get(*p).is_some_and(|c| (48..=57).contains(c)) {
                        *p += 1
                    }
                }
                if s.get(*p) == Some(&46) {
                    *p += 1;
                    let a = *p;
                    while s.get(*p).is_some_and(|c| (48..=57).contains(c)) {
                        *p += 1
                    }
                    if a == *p {
                        return None;
                    }
                }
                if s.get(*p).is_some_and(|c| *c == 101 || *c == 69) {
                    *p += 1;
                    if s.get(*p).is_some_and(|c| *c == 43 || *c == 45) {
                        *p += 1
                    }
                    let a = *p;
                    while s.get(*p).is_some_and(|c| (48..=57).contains(c)) {
                        *p += 1
                    }
                    if a == *p {
                        return None;
                    }
                }
                Some(Json::Num(String::from_utf16(&s[start..*p]).ok()?.parse().ok()?))
            }
        }
    }
    let mut p = 0;
    let v = value(s, &mut p, 0)?;
    ws_json(s, &mut p);
    if p == s.len() {
        Some(v)
    } else {
        None
    }
}
