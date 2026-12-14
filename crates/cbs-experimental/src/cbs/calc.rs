// Port of calculateCbsExpression (src/ts/process/cbsArithmetic.ts) over UTF-16 code units.
// A value of None is JavaScript undefined, which the shunting-yard stack can produce.
use super::{number_string, units, ws, Budget, Context, Units};
use std::borrow::Cow;

const OPERATORS: [u16; 15] = [43, 45, 42, 47, 94, 37, 60, 62, 124, 38, 0x2264, 0x2265, 61, 0x2260, 33];
fn operator(c: u16) -> bool {
    OPERATORS.contains(&c)
}
fn precedence(c: u16) -> u8 {
    match c {
        43 | 45 => 2,
        42 | 47 | 37 => 3,
        94 => 4,
        33 => 5,
        _ => 1,
    }
}

// parseFloat: the longest StrDecimalLiteral prefix after leading white space.
pub(super) fn parse_float(s: &[u16]) -> f64 {
    let s = super::text::trim_start(s);
    let mut i = 0;
    if matches!(s.first(), Some(43 | 45)) {
        i = 1;
    }
    let infinity = units("Infinity");
    if s[i..].starts_with(&infinity) {
        return if s.first() == Some(&45) { f64::NEG_INFINITY } else { f64::INFINITY };
    }
    let digit = |c: Option<&u16>| c.is_some_and(|c| (48..=57).contains(c));
    let start = i;
    while digit(s.get(i)) {
        i += 1
    }
    let mut digits = i - start;
    if s.get(i) == Some(&46) {
        let dot = i + 1;
        let mut j = dot;
        while digit(s.get(j)) {
            j += 1
        }
        digits += j - dot;
        if digits > 0 {
            i = j
        }
    }
    if digits == 0 {
        return f64::NAN;
    }
    if matches!(s.get(i), Some(101 | 69)) {
        let mut j = i + 1;
        if matches!(s.get(j), Some(43 | 45)) {
            j += 1
        }
        let exponent = j;
        while digit(s.get(j)) {
            j += 1
        }
        if j > exponent {
            i = j
        }
    }
    let text: String = s[..i].iter().map(|&c| c as u8 as char).collect();
    text.parse().unwrap_or(f64::NAN)
}
fn number(token: &[u16]) -> Option<f64> {
    let n = parse_float(token);
    // `parseFloat(token) || token === '0'`
    if (n != 0.0 && !n.is_nan()) || token == [48] {
        Some(n)
    } else {
        None
    }
}
fn truthy(v: Option<f64>) -> bool {
    v.is_some_and(|n| n != 0.0 && !n.is_nan())
}
fn bit(v: bool) -> Option<f64> {
    Some(if v { 1.0 } else { 0.0 })
}
fn odd_integer(n: f64) -> bool {
    n.fract() == 0.0 && (n / 2.0).fract() != 0.0
}
// Number::exponentiate special cases differ from C pow for NaN and infinite exponents. The remaining cases use libm
// so the result does not depend on the platform's math library.
pub(super) fn power(a: f64, b: f64) -> f64 {
    if b.is_nan() {
        return f64::NAN;
    }
    if b == 0.0 {
        return 1.0;
    }
    if a.is_nan() {
        return f64::NAN;
    }
    if a.is_infinite() || a == 0.0 {
        let huge = a.is_infinite() == (b > 0.0);
        let magnitude = if huge { f64::INFINITY } else { 0.0 };
        return if a.is_sign_negative() && odd_integer(b) { -magnitude } else { magnitude };
    }
    if b.is_infinite() {
        let m = a.abs();
        return if m == 1.0 { f64::NAN } else if (m > 1.0) == (b > 0.0) { f64::INFINITY } else { 0.0 };
    }
    if a < 0.0 && b.fract() != 0.0 {
        return f64::NAN;
    }
    libm::pow(a, b)
}
fn apply(op: u16, a: Option<f64>, b: Option<f64>) -> Option<f64> {
    let n = |v: Option<f64>| v.unwrap_or(f64::NAN);
    match op {
        43 => Some(n(a) + n(b)),
        45 => Some(n(a) - n(b)),
        42 => Some(n(a) * n(b)),
        47 => Some(n(a) / n(b)),
        94 => Some(power(n(a), n(b))),
        37 => Some(n(a) % n(b)),
        60 => bit(n(a) < n(b)),
        62 => bit(n(a) > n(b)),
        124 => if truthy(a) { a } else { b },
        38 => if truthy(a) { b } else { a },
        0x2264 => bit(n(a) <= n(b)),
        0x2265 => bit(n(a) >= n(b)),
        61 => bit(match (a, b) { (Some(x), Some(y)) => x == y, (None, None) => true, _ => false }),
        0x2260 => bit(!match (a, b) { (Some(x), Some(y)) => x == y, (None, None) => true, _ => false }),
        33 => bit(!truthy(b)),
        _ => None,
    }
}
fn replace_pairs(s: &[u16]) -> Units {
    let mut s = s.to_vec();
    for (from, to) in [("&&", "&"), ("||", "|"), ("<=", "≤"), (">=", "≥"), ("==", "="), ("!=", "≠")] {
        s = super::replace_literal(&s, &units(from), &units(to));
    }
    // /null/gi without the unicode flag folds ASCII letters only.
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if i + 4 <= s.len() && s[i..i + 4].iter().zip(b"null").all(|(&c, &l)| c < 128 && (c as u8).to_ascii_lowercase() == l) {
            out.push(48);
            i += 4;
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    out
}
fn substitute<'a>(
    text: &'a [u16], marker: u16, variables: Option<&Context>, budget: &mut Budget,
) -> Result<Cow<'a, [u16]>, String> {
    let Some(start) = text.iter().position(|&c| c == marker) else { return Ok(Cow::Borrowed(text)) };
    let word = |c: u16| c == 95 || (c < 128 && (c as u8).is_ascii_alphanumeric());
    let max_units = budget.max_output;
    let mut out = Vec::with_capacity(text.len().min(max_units));
    let mut append = |part: &[u16]| {
        if part.len() > max_units.saturating_sub(out.len()) {
            return Err("output-limit".to_owned());
        }
        out.extend_from_slice(part);
        Ok(())
    };
    append(&text[..start])?;
    let mut rest = &text[start..];
    while let Some(i) = rest.iter().position(|&c| c == marker) {
        append(&rest[..i])?;
        let after = &rest[i + 1..];
        let end = after.iter().position(|&c| !word(c)).unwrap_or(after.len());
        if end == 0 {
            append(&[marker])?;
        } else {
            budget.tick()?;
            let context = variables.ok_or("calc-variable")?;
            let key = &after[..end];
            let value = if marker == 36 {
                super::families::stored_chat_var(context, Some(key))
            } else {
                super::families::observe_global(context);
                context.globals.get(key).map(Vec::as_slice)
            }.unwrap_or_default();
            for _ in value.chunks(256) {
                budget.tick()?;
            }
            let value = parse_float(value);
            append(&js_string(if value.is_nan() { 0.0 } else { value }))?;
        }
        rest = &after[end..];
    }
    append(rest)?;
    Ok(Cow::Owned(out))
}
fn execute(text: &[u16], variables: Option<&Context>, budget: &mut Budget) -> Result<Option<f64>, String> {
    budget.tick()?;
    let chat = substitute(text, 36, variables, budget)?;
    let globals = substitute(&chat, 64, variables, budget)?;
    let expression: Units = replace_pairs(&globals).into_iter().filter(|&c| !ws(c)).collect();
    let mut tokens: Vec<Units> = Vec::new();
    let mut last: Units = Vec::new();
    for (i, &c) in expression.iter().enumerate() {
        if c == 45 && (i == 0 || operator(expression[i - 1]) || expression[i - 1] == 40) {
            last.push(c)
        } else if operator(c) {
            tokens.push(if last.is_empty() { vec![48] } else { std::mem::take(&mut last) });
            tokens.push(vec![c]);
        } else {
            last.push(c)
        }
    }
    tokens.push(if last.is_empty() { vec![48] } else { last });
    let mut output: Vec<Units> = Vec::new();
    let mut stack: Vec<u16> = Vec::new();
    for token in tokens {
        budget.tick()?;
        if number(&token).is_some() {
            output.push(token);
        } else if token.len() == 1 && operator(token[0]) {
            let t = token[0];
            while let Some(&top) = stack.last() {
                let pops = if t == 33 { precedence(t) < precedence(top) } else { precedence(t) <= precedence(top) };
                if !pops {
                    break;
                }
                output.push(vec![stack.pop().unwrap()]);
            }
            stack.push(t);
        }
    }
    while let Some(t) = stack.pop() {
        output.push(vec![t]);
    }
    if output.is_empty() {
        // ''.split(' ') is [''], which pops two values and pushes none.
        return Ok(Some(0.0));
    }
    let mut values: Vec<Option<f64>> = Vec::new();
    for token in output {
        budget.tick()?;
        if let Some(n) = number(&token) {
            values.push(Some(n));
            continue;
        }
        let b = values.pop().flatten();
        let a = values.pop().flatten();
        if let Some(v) = apply(token[0], a, b) {
            values.push(Some(v));
        } else if matches!(token[0], 124 | 38) {
            values.push(None);
        }
    }
    Ok(match values.pop() {
        Some(v) => v,
        None => Some(0.0),
    })
}
pub fn js_string(n: f64) -> Units {
    if n == 0.0 {
        vec![48]
    } else {
        number_string(n)
    }
}
// calcString(text); None means the result is undefined and `.toString()` would throw.
pub fn calc_string(text: &[u16], budget: &mut Budget) -> Result<Option<f64>, String> {
    calc_string_with_variables(text, None, budget)
}

pub(super) fn calc_string_with_variables(
    text: &[u16], variables: Option<&Context>, budget: &mut Budget,
) -> Result<Option<f64>, String> {
    let mut depth: Vec<Units> = vec![Vec::new()];
    let mut pending_units = 0;
    for &c in text {
        if c == 40 {
            depth.push(Vec::new());
        } else if c == 41 && depth.len() > 1 {
            let inner = depth.pop().unwrap();
            let value = execute(&inner, variables, budget)?;
            let rendered = match value {
                Some(n) => js_string(n),
                None => units("undefined"),
            };
            pending_units -= inner.len();
            if rendered.len() > budget.max_output.saturating_sub(pending_units) {
                return Err("output-limit".into());
            }
            pending_units += rendered.len();
            depth.last_mut().unwrap().extend(rendered);
        } else {
            if pending_units >= budget.max_output {
                return Err("output-limit".into());
            }
            pending_units += 1;
            depth.last_mut().unwrap().push(c);
        }
    }
    let joined: Units = depth.concat();
    execute(&joined, variables, budget)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calc(s: &str) -> Result<Option<f64>, String> {
        calc_string(&units(s), &mut Budget::default())
    }
    #[test]
    fn rpn_quirks_follow_the_typescript_tokenizer() {
        assert_eq!(calc("1+2*3"), Ok(Some(7.0)));
        // `parseFloat("0.0") || token === "0"` is false, so the token is dropped and `+` adds to undefined.
        assert!(calc("0.0+2").unwrap().unwrap().is_nan());
        assert_eq!(calc("!0"), Ok(Some(1.0)));
        assert_eq!(calc("0||0||7"), Ok(Some(7.0)));
        assert_eq!(calc("2^3^2"), Ok(Some(64.0)));
        assert_eq!(calc("abc"), Ok(Some(0.0)));
        assert_eq!(calc("$x+1"), Err("calc-variable".into()));
        assert!(calc("$ +1").unwrap().unwrap().is_nan());
        assert_eq!(calc("NuLl+2"), Ok(Some(2.0)));
        assert_eq!(calc(""), Ok(Some(0.0)));
    }
    #[test]
    fn parse_float_takes_the_longest_decimal_prefix() {
        for (s, n) in [("1e", 1.0), ("1.e5", 100000.0), (".5x", 0.5), ("-.5e-3x", -0.0005), ("+Infinityx", f64::INFINITY), ("0x10", 0.0), ("5e+", 5.0)] {
            assert_eq!(parse_float(&units(s)), n, "{s}");
        }
        assert!(parse_float(&units(".")).is_nan());
        assert!(parse_float(&units("-")).is_nan());
        assert!(parse_float(&units("infinity")).is_nan());
    }
    #[test]
    fn power_follows_javascript_math_pow() {
        // String(Math.pow(base, exponent)) in Node 24.12.0.
        let inf = f64::INFINITY;
        for (base, exponent, expected) in [
            (0.5, 1074.0, "5e-324"), (0.5, 1075.0, "0"), (2.0, -1074.0, "5e-324"), (2.0, -1075.0, "0"),
            (10.0, 308.0, "1e+308"), (10.0, 309.0, "Infinity"),
            (10.0, -0.5, "0.31622776601683794"), (27.0, 1.0 / 3.0, "3"),
            (-2.0, 4.0, "16"), (-1.5, -7.0, "-0.05852766346593507"), (-0.5, 1075.0, "0"),
            (-0.12997500830599462, -1.0, "-7.693786775114048"),
            (1.0, f64::NAN, "NaN"), (f64::NAN, 0.0, "1"), (f64::NAN, inf, "NaN"),
            (1.0, inf, "NaN"), (-1.0, -inf, "NaN"), (0.5, -inf, "Infinity"),
            (-inf, 0.5, "Infinity"), (-0.0, -1.0, "-Infinity"), (-8.0, 1.0 / 3.0, "NaN"),
        ] {
            assert_eq!(String::from_utf16(&js_string(power(base, exponent))).unwrap(), expected, "{base} ^ {exponent}");
        }
    }
}
