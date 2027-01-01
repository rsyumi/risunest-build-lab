//! The characters that a part of a pattern can start with, so that a branch which cannot match is not tried.
//!
//! They are a set of 64 bits, one for the last six bits of a character. Characters that share a bit are not told apart,
//! so a set can hold more than it should, never less.
use crate::bytesearch::ByteSet;
use crate::insn::Insn;
use crate::types::BracketContents;

/// The set of a part that can match without a character, or whose characters are not known.
pub(crate) const ANY: u64 = u64::MAX;
/// How many instructions that take nothing are followed.
const MAX_STEPS: usize = 64;
/// A class with more characters holds nearly every bit.
const MAX_CLASS: u32 = 256;

#[inline(always)]
pub(crate) fn bit(c: u32) -> u64 { 1 << (c & 63) }

/// Sets the characters of both branches of each alternation, and returns those of the whole pattern.
pub(crate) fn set_starts(insns: &mut [Insn], brackets: &[BracketContents]) -> u64 {
    // From the last one, so that an alternation at the beginning of a branch has its set already.
    for ip in (0..insns.len()).rev() {
        if let Insn::Alt { secondary, .. } = insns[ip] {
            let found = [starts(insns, brackets, ip + 1), starts(insns, brackets, secondary as usize)];
            if let Insn::Alt { starts, .. } = &mut insns[ip] { *starts = found; }
        }
    }
    starts(insns, brackets, 0)
}

/// The characters with which a match from `ip` on starts, and [`ANY`] where it need not take one.
fn starts(insns: &[Insn], brackets: &[BracketContents], mut ip: usize) -> u64 {
    let mut found = 0;
    for _ in 0..MAX_STEPS {
        return found | match &insns[ip] {
            Insn::Char(c) => bit(*c),
            Insn::CharSet(chars) => chars.iter().fold(0, |bits, c| bits | bit(*c)),
            Insn::AsciiBracket(bitmap) => (0..128u8).filter(|c| bitmap.contains(*c)).fold(0, |bits, c| bits | bit(u32::from(c))),
            Insn::Bracket(index) if !brackets[*index].invert => {
                let (mut left, mut bits) = (MAX_CLASS, 0);
                for range in brackets[*index].cps.intervals() {
                    let Some(rest) = left.checked_sub(range.last - range.first + 1) else { return ANY };
                    left = rest;
                    bits = (range.first..=range.last).fold(bits, |bits, c| bits | bit(c));
                }
                bits
            }
            Insn::Loop1CharBody { min_iters, .. } => {
                let body = starts(insns, brackets, ip + 1);
                if *min_iters > 0 { body } else {
                    // None or some of them, and then what follows.
                    found |= body;
                    ip += 2;
                    continue;
                }
            }
            Insn::Alt { starts, .. } => starts[0] | starts[1],
            Insn::EnterLoop(fields) if fields.min_iters > 0 => { ip += 1; continue }
            // These take nothing. What they ask for besides can only make the set smaller.
            Insn::BeginCaptureGroup(_) | Insn::EndCaptureGroup(_) | Insn::ResetCaptureGroup(_) | Insn::StartOfLine { .. } | Insn::EndOfLine { .. }
                | Insn::WordBoundary { .. } | Insn::WordBoundaryUnicodeICase { .. } | Insn::PeekBracket(_) => { ip += 1; continue }
            Insn::Lookahead { continuation, .. } | Insn::Lookbehind { continuation, .. } => { ip = *continuation as usize; continue }
            Insn::JustFail => 0,
            _ => ANY,
        };
    }
    ANY
}

#[cfg(all(test, feature = "std", feature = "utf16"))]
mod tests {
    use crate::{MatchBudget, MatchLimits, Range, Regex};

    /// The first match and the steps to it.
    fn find(pattern: &str, flags: &str, text: &[u16]) -> (Option<Range>, u64) {
        let (regex, limits) = (Regex::with_flags(pattern, flags).unwrap(), MatchLimits { work_units: 1_000_000, allocation_bytes: 1 << 24, lookaround_depth: 16 });
        let mut budget = MatchBudget::new(limits, None, None);
        let found = if flags.contains('u') { regex.find_first_from_utf16_controlled(text, 0, &mut budget) } else { regex.find_first_from_ucs2_controlled(text, 0, &mut budget) };
        (found.unwrap().map(|found| found.range), budget.usage().work_units)
    }

    #[test]
    fn a_branch_is_tried_wherever_it_can_match() {
        for (pattern, flags, text, expected) in [
            // A part that takes nothing, or takes some first and what follows else.
            ("(?:|a)b", "", "b", 0..1),
            ("(?:a*c|x)", "", "ac", 0..2),
            ("(?:a*c|x)", "", "-c", 1..2),
            ("(?:a*|x)c", "", "-c", 1..2),
            ("(?:(?:ab)*c|x)", "", "-c", 1..2),
            ("(?:(?:ab)+c|x)", "", "-abc", 1..4),
            ("(?:(?:a|b)c|x)", "", "-bc", 1..3),
            (r"(?:$|x)", "", "-", 1..1),
            (r"(?:\b|x)a", "", "-a", 1..2),
            (r"(a|)(?:\1b|x)", "", "-b", 1..2),
            // What a lookaround asks for is not taken.
            ("(?:(?=[^]b)a|x)", "", "-ab", 1..2),
            ("(?:(?!b)a|x)", "", "-a", 1..2),
            ("(?:(?<=-)a|x)", "", "-a", 1..2),
            // Classes, also with more characters than are looked at.
            ("(?:[^a]|x)b", "", "-b", 0..2),
            ("(?:[c-e]|x)b", "", "-eb", 1..3),
            ("(?:[\u{100}-\u{300}]|x)b", "", "-\u{200}b", 1..3),
            ("(?:[\u{3b1}\u{3b2}]|x)b", "", "-\u{3b2}b", 1..3),
            ("(?:k|x)b", "iu", "-\u{212a}B", 1..3),
            ("(?:\u{e9}|x)b", "i", "-\u{c9}b", 1..3),
            // Backwards a branch starts with its last character.
            ("(?<=-(?:ab|cd))e", "", "-abe", 3..4),
            ("(?<=(?:a|^)b)e", "", "be", 1..2),
            // A character of two units, of which the first tells nothing.
            ("[\u{1f600}-\u{1f60f}]", "u", "-\u{1f602}", 1..3),
            ("(?:\u{1f600}|x)b", "u", "-\u{1f600}b", 1..4),
        ] {
            let text: Vec<u16> = text.encode_utf16().collect();
            assert_eq!(find(pattern, flags, &text).0, Some(expected), "{pattern} in {text:?}");
        }
        assert_eq!(find(r"\ud83d", "u", &[97, 0xd83d, 98]).0, Some(1..2));
        assert_eq!(find(r"(?:\ude00|x)", "u", &[0xd83d, 0xde00, 0xde00]).0, Some(2..3));
    }

    #[test]
    fn only_branches_that_start_with_the_character_are_tried() {
        let names: Vec<String> = (0..500).map(|name| format!("{}{name}", (b'a' + (name % 20) as u8) as char)).collect();
        let names = names.join("|");
        for pattern in [format!("(?:{names})"), format!(r"\b(?:{names})\b"), format!("(?<=(?:{names}))z")] {
            for text in ["z".repeat(4000), "zy ".repeat(1000) + "zy"] {
                let text: Vec<u16> = text.encode_utf16().collect();
                let (found, steps) = find(&pattern, "", &text);
                assert_eq!(found, None);
                // Each name would be a step or more.
                assert!(steps < 100 * text.len() as u64, "{steps}");
            }
        }
        // A place where the pattern cannot begin takes less than a step.
        assert!(find("[A-Z0-9][a-z]+", "", &[122; 4000]).1 < 1000);
    }
}
