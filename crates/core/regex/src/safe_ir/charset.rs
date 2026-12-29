//! Sets of characters, and the ones JavaScript takes as the same character under `i`.

use std::sync::OnceLock;

/// Sorted ranges that do not touch, both ends included.
pub(super) type Ranges = Vec<(u32, u32)>;

pub(super) const LAST_UNIT: u32 = 0xffff;
pub(super) const LAST_POINT: u32 = 0x10ffff;
const HALVES: (u32, u32) = (0xd800, 0xdfff);

pub(super) const DIGIT: &[(u32, u32)] = &[(0x30, 0x39)];
pub(super) const WORD: &[(u32, u32)] = &[(0x30, 0x39), (0x41, 0x5a), (0x5f, 0x5f), (0x61, 0x7a)];
/// `\w` under `i` and `u`, where `ſ` and the Kelvin sign fold to `s` and `k`.
pub(super) const WORD_FOLDED: &[(u32, u32)] = &[(0x30, 0x39), (0x41, 0x5a), (0x5f, 0x5f), (0x61, 0x7a), (0x17f, 0x17f), (0x212a, 0x212a)];
pub(super) const SPACE: &[(u32, u32)] = &[(9, 13), (0x20, 0x20), (0xa0, 0xa0), (0x1680, 0x1680), (0x2000, 0x200a), (0x2028, 0x2029),
    (0x202f, 0x202f), (0x205f, 0x205f), (0x3000, 0x3000), (0xfeff, 0xfeff)];
pub(super) const LINE_END: &[(u32, u32)] = &[(10, 10), (13, 13), (0x2028, 0x2029)];

pub(super) fn normalize(mut ranges: Ranges) -> Ranges {
    ranges.sort_unstable();
    let mut joined: Ranges = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match joined.last_mut() {
            Some(last) if start <= last.1.saturating_add(1) => last.1 = last.1.max(end),
            _ => joined.push((start, end)),
        }
    }
    joined
}

/// What `ranges` leave out of `0..=last`.
pub(super) fn complement(ranges: &[(u32, u32)], last: u32) -> Ranges {
    let (mut rest, mut next) = (Vec::with_capacity(ranges.len() + 1), 0);
    for &(start, end) in ranges {
        if start > next { rest.push((next, start - 1)); }
        next = end + 1;
    }
    if next <= last { rest.push((next, last)); }
    rest
}

pub(super) fn contains(ranges: &[(u32, u32)], value: u32) -> bool {
    ranges.binary_search_by(|&(start, end)| {
        if end < value { std::cmp::Ordering::Less } else if start > value { std::cmp::Ordering::Greater } else { std::cmp::Ordering::Equal }
    }).is_ok()
}

/// How much of the surrogates a set holds.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Halves { None, Some, All }

/// The set without surrogates, and what it held of them.
pub(super) fn without_halves(ranges: &[(u32, u32)]) -> (Ranges, Halves) {
    let (first, last) = HALVES;
    let (mut rest, mut halves) = (Vec::with_capacity(ranges.len() + 1), Halves::None);
    for &(start, end) in ranges {
        if end < first || start > last { rest.push((start, end)); continue; }
        halves = if start <= first && end >= last { Halves::All } else { Halves::Some };
        if start < first { rest.push((start, first - 1)); }
        if end > last { rest.push((last + 1, end)); }
    }
    // As characters these two are neighbours, and the crate's negation needs neighbours in one range.
    if let Some(at) = rest.windows(2).position(|pair| pair[0].1 == first - 1 && pair[1].0 == last + 1) { rest[at].1 = rest.remove(at + 1).1; }
    (rest, halves)
}

/// `Canonicalize` without `u`: the upper case, when that is one unit and does not lead from outside ASCII into it.
fn canonical(unit: u16) -> u16 {
    let Some(character) = char::from_u32(unit.into()) else { return unit };
    let mut upper = character.to_uppercase();
    match (upper.next().map(u32::from).map(u16::try_from), upper.next()) {
        (Some(Ok(upper)), None) if unit < 0x80 || upper >= 0x80 => upper,
        _ => unit,
    }
}

/// The units outside ASCII that are the same letter to [`canonical`], two or more in each entry.
fn letters() -> &'static [Vec<u16>] {
    static LETTERS: OnceLock<Vec<Vec<u16>>> = OnceLock::new();
    LETTERS.get_or_init(|| {
        let mut changed: Vec<(u16, u16)> = (0x80..=u16::MAX).map(|unit| (canonical(unit), unit)).filter(|(upper, unit)| upper != unit).collect();
        changed.sort_unstable();
        changed.chunk_by(|left, right| left.0 == right.0)
            .map(|group| std::iter::once(group[0].0).chain(group.iter().map(|(_, unit)| *unit)).collect()).collect()
    })
}

/// Blocks without a letter that has two cases: Han, kana, Hangul and their punctuation.
const ONE_CASE: &[(u32, u32)] = &[(0x3000, 0xa63f), (0xac00, 0xd7a3)];

/// Every unit that is the same letter as one of `ranges` under `i` without `u`.
pub(super) fn any_case(ranges: Ranges) -> Ranges {
    let mut all = ranges.clone();
    let ascii = |first: u32, last: u32, other: i64| {
        ranges.iter().filter_map(move |&(start, end)| {
            let (start, end) = (start.max(first), end.min(last));
            (start <= end).then(|| ((start as i64 + other) as u32, (end as i64 + other) as u32))
        })
    };
    all.extend(ascii(0x41, 0x5a, 32));
    all.extend(ascii(0x61, 0x7a, -32));
    let one_case = |&(start, end): &(u32, u32)| end < 0x80 || ONE_CASE.iter().any(|&(first, last)| first <= start && end <= last);
    if !ranges.iter().all(one_case) {
        for group in letters().iter().filter(|group| group.iter().any(|unit| contains(&ranges, u32::from(*unit)))) {
            all.extend(group.iter().map(|unit| (u32::from(*unit), u32::from(*unit))));
        }
    }
    normalize(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_of_one_case_hold_no_letter_with_another() {
        for unit in letters().iter().flatten() { assert!(ONE_CASE.iter().all(|(first, last)| !(first..=last).contains(&&u32::from(*unit))), "{unit:x}"); }
    }
}
