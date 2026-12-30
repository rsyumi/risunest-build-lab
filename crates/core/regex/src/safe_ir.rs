//! The plan of a pattern for the `regex` crate, which searches in linear time.
//!
//! A pattern has a plan when the crate's leftmost-first search provably finds what `RegExp` finds. Both try the same
//! ways in the same order, so what is left out is what JavaScript counts or remembers in another way:
//!
//! - Lookaround, backreferences, the flags `v` and `y`, property escapes, inline flags, and any syntax the parser below
//!   does not name. The general engine has compiled the pattern before, so its syntax is known to be right.
//! - A repeat of something that can be empty, unless being empty is the last way that its body tries. JavaScript refuses
//!   an empty round and goes on with the next way; the crate leaves the repeat.
//! - Without `u` JavaScript reads two units where the text has one character beyond U+FFFF. [`pairs`] tells for which
//!   patterns that never shows. The others have no plan for a text with such a character.
//! - The crate's `^` and `$` under `m` know `\n` alone, so a text with another line end is left to the general engine.
//! - JavaScript forgets the captures of a repeat at each new round. A replacement that reads a capture which a later
//!   round can leave out goes to the general engine; the match itself does not depend on it.
//!
//! Classes are written out from the rules of JavaScript, so the crate's own Unicode tables serve `i` with `u` only.

mod charset;
mod pairs;
mod program;
#[cfg(test)]
mod tests;

use crate::engine::{Groups, OUT_OF_TIME};
use crate::replacement::Token;
use crate::script::Held;
use charset::{Halves, Ranges, DIGIT, LAST_POINT, LAST_UNIT, LINE_END, SPACE, WORD, WORD_FOLDED};
use memchr::memmem;
use pairs::Pairs;
use program::{Finder, Reader};
use risunest_ir::budget::{Budget, Error};
use risunest_ir::stage::StageError;
use risunest_ir::Text;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// One bit for each capture group.
type GroupSet = u128;
const MAX_CAPTURES: usize = 127;
/// Groups inside each other. The crate compiles a pattern recursively, and counts up to four levels for each of these.
const MAX_DEPTH: usize = 32;
/// The most states a pattern may ask of the crate, by the estimate of [`cost`].
const MAX_COST: usize = 1 << 14;
/// States times bytes of text. One search cannot be interrupted, and at worst it visits every state at each byte. So many
/// take up to 0.45 s on a desktop. With half as many, a list of 300 names in a message of 16 KB would be left to the general
/// engine, which takes 50 ms for it instead of 0.03.
const MAX_SEARCH: usize = 1 << 26;
/// The most places that take almost any character, by the count of [`wide`]. The state of a search names each one that is
/// open, so with many of them every byte leads to a new and long state, and the general engine is faster. A panel of up to
/// 16 fields such as `<a>([\s\S]*?)</a>` stays below it.
const MAX_WIDE: usize = 500;
const WIDE_LOOP: usize = 30;
/// The bytes a search reads for one unit of the run's work, as many as the steps of the general engine.
const BYTES_PER_WORK: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Look { Start, End, LineStart, LineEnd, Word, NotWord }

#[derive(Debug, Clone, PartialEq)]
enum Node {
    Char(char),
    /// Half of a character beyond U+FFFF, as a pattern without `u` can name it. No character of a text is one.
    Half(u16),
    Class {
        ranges: Ranges,
        /// Without `u`: either half of a character beyond U+FFFF is in the class.
        halves: bool,
        /// Under `i` and `u`: the crate adds the other cases, before it negates.
        folded: Option<Negated>,
    },
    Look(Look),
    Group { capture: Option<usize>, alternatives: Vec<Vec<Node>> },
    Repeat { min: u32, max: Option<u32>, greedy: bool, node: Box<Node> },
}

type Negated = bool;

struct Parser {
    source: Vec<u32>,
    position: usize,
    unicode: bool,
    ignore_case: bool,
    multiline: bool,
    dot_all: bool,
    captures: usize,
    depth: usize,
    /// The pattern has a `^` or `$` under `m`.
    lines: bool,
    /// The pattern names halves of characters in a way that only a text without any is sure of.
    halves: bool,
}

enum ClassAtom { Point(u32), Set(Ranges) }

const PUNCTUATION: &[u8] = b"!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~";
const SYNTAX: &[u8] = b"^$\\.*+?()[]{}|/";

fn one_of(set: &[u8], point: u32) -> bool { u8::try_from(point).is_ok_and(|byte| set.contains(&byte)) }

impl Parser {
    fn peek(&self) -> Option<u32> { self.source.get(self.position).copied() }
    fn next(&mut self) -> Option<u32> { let value = self.peek()?; self.position += 1; Some(value) }
    fn at(&self, value: u8) -> bool { self.peek() == Some(value.into()) }
    fn take(&mut self, value: u8) -> bool { let found = self.at(value); self.position += usize::from(found); found }
    fn last(&self) -> u32 { if self.unicode { LAST_POINT } else { LAST_UNIT } }

    fn disjunction(&mut self) -> Option<Vec<Vec<Node>>> {
        self.depth += 1;
        if self.depth > MAX_DEPTH { return None; }
        let mut alternatives = vec![self.alternative()?];
        while self.take(b'|') { alternatives.push(self.alternative()?); }
        self.depth -= 1;
        Some(alternatives)
    }

    fn alternative(&mut self) -> Option<Vec<Node>> {
        let mut nodes = Vec::new();
        while self.peek().is_some() && !self.at(b'|') && !self.at(b')') {
            let node = self.term()?;
            // Two halves in a row are a character of the text.
            if let (Some(&Node::Half(high)), &Node::Half(low)) = (nodes.last(), &node) {
                if let Some(Ok(pair)) = char::decode_utf16([high, low]).next() {
                    *nodes.last_mut()? = Node::Char(pair);
                    continue;
                }
            }
            nodes.push(node);
        }
        self.halves |= nodes.iter().any(|node| matches!(node, Node::Half(_)));
        Some(nodes)
    }

    fn term(&mut self) -> Option<Node> {
        let groups = self.captures;
        let node = self.atom()?;
        let quantifier = match self.peek().and_then(char::from_u32) {
            Some('?') => { self.position += 1; Some((0, Some(1))) }
            Some('*') => { self.position += 1; Some((0, None)) }
            Some('+') => { self.position += 1; Some((1, None)) }
            Some('{') => self.braces(),
            _ => None,
        };
        let Some((min, max)) = quantifier else { return Some(node) };
        let greedy = !self.take(b'?');
        if matches!(node, Node::Look(_)) || max.is_some_and(|max| min > max) { return None; }
        self.halves |= matches!(node, Node::Half(_));
        if max == Some(0) {
            // The groups of a term that never runs still count.
            return (self.captures == groups).then(|| Node::Group { capture: None, alternatives: vec![Vec::new()] });
        }
        Some(Node::Repeat { min, max, greedy, node: Box::new(node) })
    }

    /// `{n}`, `{n,}` or `{n,m}`; any other `{` is a character.
    fn braces(&mut self) -> Option<(u32, Option<u32>)> {
        let start = self.position;
        let read = |parser: &mut Self| {
            if !parser.take(b'{') { return None; }
            let min = parser.number()?;
            let max = if !parser.take(b',') { Some(min) } else if parser.at(b'}') { None } else { Some(parser.number()?) };
            parser.take(b'}').then_some((min, max))
        };
        let found = read(self);
        if found.is_none() { self.position = start; }
        found
    }

    fn number(&mut self) -> Option<u32> {
        let (start, mut value) = (self.position, 0u32);
        while let Some(digit) = self.peek().and_then(char::from_u32).and_then(|value| value.to_digit(10)) {
            value = value.saturating_mul(10).saturating_add(digit);
            self.position += 1;
        }
        (self.position > start).then_some(value)
    }

    fn atom(&mut self) -> Option<Node> {
        if self.at(b'{') && (self.unicode || self.braces().is_some()) { return None; }
        let point = self.next()?;
        Some(match char::from_u32(point) {
            Some('(') => {
                let capture = if !self.take(b'?') { true } else if self.take(b':') { false } else { self.name()?; true };
                let capture = capture.then(|| { self.captures += 1; self.captures });
                let alternatives = self.disjunction()?;
                if !self.take(b')') { return None; }
                Node::Group { capture, alternatives }
            }
            Some('[') => self.class()?,
            Some('.') => {
                let left_out = if self.dot_all { &[][..] } else { LINE_END };
                self.set(charset::complement(left_out, self.last()))
            }
            Some('^') => self.edge(Look::Start, Look::LineStart),
            Some('$') => self.edge(Look::End, Look::LineEnd),
            Some('\\') => match self.peek().and_then(char::from_u32) {
                // Under `i` and `u` a word character is another one than the crate's.
                Some('b' | 'B') if self.unicode && self.ignore_case => return None,
                Some('b') => { self.position += 1; Node::Look(Look::Word) }
                Some('B') => { self.position += 1; Node::Look(Look::NotWord) }
                _ => match self.escape(false)? { ClassAtom::Point(point) => self.literal(point), ClassAtom::Set(ranges) => self.set(ranges) },
            },
            Some('*' | '+' | '?' | ')' | '|') => return None,
            Some('}' | ']') if self.unicode => return None,
            _ => self.literal(point),
        })
    }

    fn edge(&mut self, text: Look, line: Look) -> Node {
        self.lines |= self.multiline;
        Node::Look(if self.multiline { line } else { text })
    }

    /// `<name>` of a group.
    fn name(&mut self) -> Option<()> {
        if !self.take(b'<') || self.at(b'=') || self.at(b'!') { return None; }
        while self.next()? != u32::from(b'>') {}
        Some(())
    }

    fn literal(&mut self, point: u32) -> Node {
        if let (false, Ok(unit @ 0xd800..=0xdfff)) = (self.unicode, u16::try_from(point)) { return Node::Half(unit); }
        let same = vec![(point, point)];
        if !self.ignore_case || (point < 0x80 && !(point as u8).is_ascii_alphabetic()) {
            // With `u` half a character matches a half that stands alone, which is in no text here.
            return char::from_u32(point).map_or_else(|| self.set(same), Node::Char);
        }
        if self.unicode { return self.folded(same, false); }
        let cases = charset::any_case(same);
        match char::from_u32(point) { Some(character) if cases == [(point, point)] => Node::Char(character), _ => self.set(cases) }
    }

    /// A class of `ranges`, which hold units without `u` and characters with it.
    fn set(&mut self, ranges: Ranges) -> Node {
        let (mut ranges, halves) = charset::without_halves(&ranges);
        let pairs = !self.unicode && halves == Halves::All;
        if pairs { ranges.push((LAST_UNIT + 1, LAST_POINT)); }
        self.halves |= !self.unicode && halves == Halves::Some;
        Node::Class { ranges: charset::normalize(ranges), halves: pairs, folded: None }
    }

    fn folded(&mut self, ranges: Ranges, negated: Negated) -> Node {
        Node::Class { ranges: charset::without_halves(&ranges).0, halves: false, folded: Some(negated) }
    }

    fn hex(&mut self, digits: usize) -> Option<u32> {
        (0..digits).try_fold(0, |value, _| Some(value * 16 + char::from_u32(self.next()?)?.to_digit(16)?))
    }

    /// What follows a `\` that is no assertion.
    fn escape(&mut self, in_class: bool) -> Option<ClassAtom> {
        let point = self.next()?;
        let (words, last) = (if self.unicode && self.ignore_case { WORD_FOLDED } else { WORD }, self.last());
        let class = |set: &[(u32, u32)], negated: bool| Some(ClassAtom::Set(if negated { charset::complement(set, last) } else { set.to_vec() }));
        let point = match char::from_u32(point) {
            Some('d') => return class(DIGIT, false),
            Some('D') => return class(DIGIT, true),
            Some('w') => return class(words, false),
            Some('W') => return class(words, true),
            Some('s') => return class(SPACE, false),
            Some('S') => return class(SPACE, true),
            Some('b') if in_class => 8,
            Some('t') => 9,
            Some('n') => 10,
            Some('v') => 11,
            Some('f') => 12,
            Some('r') => 13,
            Some('0') if !self.peek().and_then(char::from_u32).is_some_and(|next| next.is_ascii_digit()) => 0,
            Some('x') => self.hex(2)?,
            Some('u') if self.unicode && self.take(b'{') => {
                let start = self.position;
                while !self.at(b'}') { self.next()?; }
                let digits = self.position - start;
                self.position = start;
                let value = (1..=6).contains(&digits).then(|| self.hex(digits)).flatten()?;
                self.position += 1;
                value
            }
            Some('u') => {
                let value = self.hex(4)?;
                let start = self.position;
                let low = if self.unicode && self.take(b'\\') && self.take(b'u') { self.hex(4) } else { None };
                let pair = low.and_then(|low| char::decode_utf16([value as u16, low as u16]).next()?.ok()).filter(|pair| *pair as u32 > LAST_UNIT);
                if pair.is_none() { self.position = start; }
                pair.map_or(value, u32::from)
            }
            // The character itself.
            _ if self.unicode => return (one_of(SYNTAX, point) || (in_class && point == u32::from(b'-'))).then_some(ClassAtom::Point(point)),
            _ if point > 0x7f || point == 0x20 || one_of(PUNCTUATION, point) => point,
            _ => return None,
        };
        Some(ClassAtom::Point(point))
    }

    fn class_atom(&mut self) -> Option<ClassAtom> {
        if self.take(b'\\') { self.escape(true) } else { self.next().map(ClassAtom::Point) }
    }

    fn class(&mut self) -> Option<Node> {
        let negated = self.take(b'^');
        let mut ranges = Vec::new();
        let add = |ranges: &mut Ranges, atom| match atom { ClassAtom::Point(point) => ranges.push((point, point)), ClassAtom::Set(set) => ranges.extend(set) };
        while !self.take(b']') {
            let start = self.class_atom()?;
            if !self.at(b'-') || self.source.get(self.position + 1) == Some(&u32::from(b']')) { add(&mut ranges, start); continue; }
            self.position += 1;
            match (start, self.class_atom()?) {
                (ClassAtom::Point(start), ClassAtom::Point(end)) if start <= end => ranges.push((start, end)),
                (ClassAtom::Point(_), ClassAtom::Point(_)) => return None,
                _ if self.unicode => return None,
                (start, end) => { add(&mut ranges, start); ranges.push((0x2d, 0x2d)); add(&mut ranges, end); }
            }
        }
        let mut ranges = charset::normalize(ranges);
        if self.ignore_case && self.unicode { return Some(self.folded(ranges, negated)); }
        if self.ignore_case { ranges = charset::any_case(ranges); }
        Some(self.set(if negated { charset::complement(&ranges, self.last()) } else { ranges }))
    }
}

fn can_be_empty(node: &Node) -> bool {
    match node {
        Node::Char(_) | Node::Half(_) | Node::Class { .. } => false,
        Node::Look(_) => true,
        Node::Group { alternatives, .. } => alternatives.iter().any(|nodes| nodes.iter().all(can_be_empty)),
        Node::Repeat { min, node, .. } => *min == 0 || can_be_empty(node),
    }
}

/// Whether every way that takes a character comes before the one that takes none.
fn empty_last(node: &Node) -> bool {
    match node {
        Node::Char(_) | Node::Half(_) | Node::Class { .. } | Node::Look(_) => true,
        Node::Group { alternatives, .. } => alternatives.iter().enumerate().all(|(index, nodes)| {
            !nodes.iter().all(can_be_empty) || (index + 1 == alternatives.len() && nodes.iter().all(empty_last))
        }),
        Node::Repeat { min, greedy, node, .. } => (*min > 0 && !can_be_empty(node)) || (*greedy && empty_last(node)),
    }
}

fn bit(capture: usize) -> GroupSet { 1 << capture }

fn captures(node: &Node) -> GroupSet {
    match node {
        Node::Group { capture, alternatives } => capture.map_or(0, bit) | alternatives.iter().flatten().fold(0, |all, node| all | captures(node)),
        Node::Repeat { node, .. } => captures(node),
        _ => 0,
    }
}

/// The groups that take part whenever `node` matches.
fn always_set(node: &Node) -> GroupSet {
    match node {
        Node::Group { capture, alternatives } => {
            let each = alternatives.iter().map(|nodes| nodes.iter().fold(0, |all, node| all | always_set(node)));
            capture.map_or(0, bit) | each.reduce(|left, right| left & right).unwrap_or(0)
        }
        Node::Repeat { min: 1.., node, .. } => always_set(node),
        _ => 0,
    }
}

/// The groups that hold something else than in JavaScript when a round of a repeat leaves them out or is empty. `None`
/// for a repeat whose matches differ.
fn lost_captures(node: &Node) -> Option<GroupSet> {
    match node {
        Node::Group { alternatives, .. } => alternatives.iter().flatten().try_fold(0, |all, node| Some(all | lost_captures(node)?)),
        Node::Repeat { max, node, .. } => {
            let inside = lost_captures(node)?;
            if can_be_empty(node) { return empty_last(node).then(|| captures(node)); }
            Some(if *max == Some(1) { inside } else { inside | (captures(node) & !always_set(node)) })
        }
        _ => Some(0),
    }
}

/// The places of `node` that take almost any character. One that can repeat without an end counts [`WIDE_LOOP`] more, since it
/// stays open for the rest of the text.
fn wide(node: &Node) -> usize {
    match node {
        Node::Class { folded: Some(true), .. } => 1,
        Node::Class { ranges, .. } => usize::from(ranges.last().is_some_and(|(_, end)| *end >= LAST_UNIT)),
        Node::Group { alternatives, .. } => alternatives.iter().flatten().fold(0, |sum, node| sum.saturating_add(wide(node))),
        Node::Repeat { min, max, node, .. } => {
            let once = wide(node);
            let open = if max.is_none() && once > 0 { WIDE_LOOP } else { 0 };
            once.saturating_mul(max.unwrap_or(*min).max(1) as usize).saturating_add(open)
        }
        _ => 0,
    }
}

/// An estimate of the states that `node` takes in the crate's program.
fn cost(node: &Node) -> usize {
    match node {
        Node::Char(character) => character.len_utf8(),
        Node::Class { ranges, folded: None, .. } if ranges.last().is_none_or(|(_, end)| *end < 0x80) => 1,
        Node::Class { ranges, .. } => ranges.len().saturating_mul(2).saturating_add(4),
        Node::Half(_) | Node::Look(_) => 1,
        Node::Group { alternatives, .. } => alternatives.iter().flatten().fold(2 + alternatives.len(), |sum, node| sum.saturating_add(cost(node))),
        Node::Repeat { min, max, node, .. } => cost(node).saturating_add(1).saturating_mul(max.unwrap_or(*min).max(1) as usize),
    }
}

/// The longest run of characters that every match holds.
fn needle(alternatives: &[Vec<Node>]) -> String {
    fn flush(run: &mut String, best: &mut String) {
        if run.len() > best.len() { std::mem::swap(run, best); }
        run.clear();
    }
    fn walk(nodes: &[Node], run: &mut String, best: &mut String) {
        for node in nodes {
            match node {
                Node::Char(character) => run.push(*character),
                Node::Look(_) => {}
                Node::Group { alternatives, .. } if alternatives.len() == 1 => walk(&alternatives[0], run, best),
                // What follows is next to the last round.
                Node::Repeat { min: 1.., node, .. } => {
                    flush(run, best);
                    walk(std::slice::from_ref(node), run, best);
                }
                _ => flush(run, best),
            }
        }
    }
    let (mut run, mut best) = (String::new(), String::new());
    if let [nodes] = alternatives { walk(nodes, &mut run, &mut best); }
    flush(&mut run, &mut best);
    best
}

/// Whether `node` can match in more than one way at a place.
fn varies(node: &Node) -> bool {
    match node {
        Node::Group { alternatives, .. } => alternatives.len() > 1 || alternatives.iter().flatten().any(varies),
        Node::Repeat { min, max, node, .. } => *max != Some(*min) || varies(node),
        _ => false,
    }
}

fn write(alternatives: &[Vec<Node>], output: &mut String) {
    for (index, nodes) in alternatives.iter().enumerate() {
        if index > 0 { output.push('|'); }
        for node in nodes { write_node(node, output); }
    }
    // The crate takes what all alternatives begin with out of them. When that varies, a later alternative then comes before
    // the other ways of an earlier one. An alternative that never matches begins like no other.
    if alternatives.len() > 1 && alternatives.iter().all(|nodes| nodes.iter().any(varies)) { output.push_str("|[a&&b]"); }
}

fn write_node(node: &Node, output: &mut String) {
    use std::fmt::Write;
    let _ = match node {
        Node::Char(character) => write!(output, r"\x{{{:x}}}", *character as u32),
        Node::Half(_) => write!(output, "[a&&b]"),
        Node::Class { ranges, folded: None | Some(false), .. } if ranges.is_empty() => write!(output, "[a&&b]"),
        Node::Class { ranges, folded: Some(true), .. } if ranges.is_empty() => write!(output, "(?s:.)"),
        // The crate would look for the other cases of every character.
        Node::Class { ranges, folded: Some(negated), .. } if ranges[..] == [(0, LAST_POINT)] => {
            write!(output, "{}", if *negated { "[a&&b]" } else { "(?s:.)" })
        }
        Node::Class { ranges, folded, .. } => {
            output.push_str(match folded { None => "[", Some(false) => "(?i:[", Some(true) => "(?i:[^" });
            for (start, end) in ranges { let _ = write!(output, r"\x{{{start:x}}}-\x{{{end:x}}}"); }
            write!(output, "{}", if folded.is_some() { "])" } else { "]" })
        }
        Node::Look(look) => write!(output, "{}", match look {
            Look::Start => r"\A",
            Look::End => r"\z",
            Look::LineStart => "(?m:^)",
            Look::LineEnd => "(?m:$)",
            Look::Word => r"(?-u:\b)",
            Look::NotWord => r"(?-u:\B)",
        }),
        Node::Group { capture, alternatives } => {
            output.push_str(if capture.is_some() { "(" } else { "(?:" });
            write(alternatives, output);
            write!(output, ")")
        }
        Node::Repeat { min, max, greedy, node } => {
            write_node(node, output);
            let _ = match max { Some(max) => write!(output, "{{{min},{max}}}"), None => write!(output, "{{{min},}}") };
            write!(output, "{}", if *greedy { "" } else { "?" })
        }
    };
}

fn beyond_units(input: &str) -> bool {
    // The first byte of a character that takes four. Without a way out inside a chunk, so that it vectorizes.
    input.as_bytes().chunks(4096).any(|chunk| chunk.iter().fold(false, |found, byte| found | (*byte >= 0xf0)))
}

/// Whether `input` holds a line end that the crate's `^` and `$` do not know.
fn other_line_ends(input: &str) -> bool {
    let bytes = input.as_bytes();
    memchr::memchr(b'\r', bytes).is_some()
        || memmem::find_iter(bytes, b"\xe2\x80").any(|at| matches!(bytes.get(at + 2), Some(0xa8 | 0xa9)))
}

#[derive(Debug)]
pub struct SafeRegex {
    /// The pattern as the crate reads it, which compiles at the first search that needs it.
    source: String,
    finder: OnceLock<Option<Finder>>,
    /// Only a replacement that shows groups needs it, or a search that a plan takes over.
    reader: OnceLock<Option<Reader>>,
    needle: Option<memmem::Finder<'static>>,
    cost: usize,
    /// Past [`MAX_WIDE`]. The plan only takes over a search that the general engine does not end soon.
    slow: bool,
    global: bool,
    /// `^` or `$` under `m`.
    lines: bool,
    pairs: Pairs,
    /// The groups that JavaScript can have cleared.
    lost: GroupSet,
}

/// The plan of a pattern, or `None` when it is outside the subset.
pub fn compile(pattern: &[u16], flags: &str) -> Option<SafeRegex> {
    if flags.contains(['v', 'y']) { return None; }
    let unicode = flags.contains('u');
    let source = if unicode {
        char::decode_utf16(pattern.iter().copied()).map(|point| point.map_or_else(|half| half.unpaired_surrogate().into(), u32::from)).collect()
    } else { pattern.iter().copied().map(u32::from).collect() };
    let mut parser = Parser { source, position: 0, unicode, ignore_case: flags.contains('i'), multiline: flags.contains('m'),
        dot_all: flags.contains('s'), captures: 0, depth: 0, lines: false, halves: false };
    let alternatives = parser.disjunction()?;
    if parser.position != parser.source.len() || parser.captures > MAX_CAPTURES { return None; }
    let cost = alternatives.iter().flatten().fold(0, |sum: usize, node| sum.saturating_add(cost(node)));
    if cost > MAX_COST { return None; }
    let wide = alternatives.iter().flatten().fold(0, |sum: usize, node| sum.saturating_add(wide(node)));
    let lost = alternatives.iter().flatten().try_fold(0, |all, node| Some(all | lost_captures(node)?))?;
    let mut source = String::new();
    write(&alternatives, &mut source);
    let needle = needle(&alternatives);
    Some(SafeRegex {
        lines: parser.lines,
        finder: OnceLock::new(),
        reader: OnceLock::new(),
        needle: (!needle.is_empty()).then(|| memmem::Finder::new(&needle).into_owned()),
        cost,
        slow: wide > MAX_WIDE,
        global: flags.contains('g'),
        pairs: if unicode { Pairs::NEVER_SHOW } else if parser.halves { Pairs::SHOW } else { pairs::of(&alternatives) },
        lost,
        source,
    })
}

/// A part of what replaces a match.
enum Piece { Literal(String), Match, Prefix, Suffix, Capture(usize), Named(Vec<usize>) }

/// What [`SafeRegex::replace`] made of a text.
pub enum Replaced {
    /// Nothing matched, so the text stays as it is.
    Same,
    New(Text),
    /// The general engine has to do it.
    Declined,
}

impl SafeRegex {
    /// An estimate of the heap that the plan holds once it has searched.
    pub(crate) fn heap_bytes(&self) -> usize { 2 * self.source.len() + program::heap_bytes(self.cost) }

    /// The steps for each unit of a text that the general engine does in the time of a slow search here, `0` when it is not slow.
    pub(crate) fn patience(&self) -> u64 { if self.slow { self.cost as u64 / 2 } else { 0 } }

    /// `false` for a text of so many units that a search in it is certainly refused.
    pub(crate) fn may_take_over(&self, units: usize) -> bool { self.needle.is_some() || self.cost.saturating_mul(units) <= MAX_SEARCH }

    fn reader(&self) -> Option<&Reader> { self.reader.get_or_init(|| Reader::new(&self.source)).as_ref() }

    /// What finds a match in `input`, and the groups that it can get wrong there, `None` when the text needs the general engine.
    fn plan(&self, input: &str) -> Option<(&Finder, GroupSet)> {
        if self.cost.saturating_mul(input.len()) > MAX_SEARCH || (self.lines && other_line_ends(input)) { return None; }
        let pairs = self.pairs != Pairs::NEVER_SHOW && beyond_units(input);
        if pairs && self.pairs.in_match { return None; }
        Some((self.finder.get_or_init(|| Finder::new(&self.source, self.cost)).as_ref()?, self.lost | if pairs { self.pairs.in_groups } else { 0 }))
    }

    /// Whether `input` lacks a string that every match holds.
    fn cannot_match(&self, input: &str) -> bool { self.needle.as_ref().is_some_and(|needle| needle.find(input.as_bytes()).is_none()) }

    /// `regex.test(input)` on a fresh RegExp, `None` when the general engine has to do it.
    pub fn is_match(&self, input: &str) -> Option<bool> {
        if self.cannot_match(input) { return Some(false); }
        if self.slow { return None; }
        // The crate's own `is_match` loses a match when `\B` holds between the bytes of a character inside it.
        Some(self.plan(input)?.0.search().find(input, 0).is_some())
    }

    /// The byte ranges of the first match that starts at or after `start` and of its groups, `None` when the general engine
    /// has to search.
    pub fn find_from(&self, input: &str, start: usize) -> Option<Option<Groups>> {
        if self.cannot_match(input) { return Some(None); }
        let (finder, wrong) = self.plan(input)?;
        if wrong != 0 { return None; }
        let Some(whole) = finder.search().find(input, start) else { return Some(None) };
        let mut read = self.reader()?.read();
        if !read.short(input, whole.clone()) {
            if self.cost.saturating_mul(whole.len()).saturating_mul(read.slots()) > MAX_SEARCH { return None; }
            read.long(input, whole)?;
        }
        Some(Some((0..read.slots() / 2).map(|group| read.group(group)).collect()))
    }

    /// `input.replace(regex, template)`, where `tokens` reads the template once there is a match. The clock is read between
    /// the matches.
    pub(crate) fn replace(&self, input: &str, tokens: impl FnOnce() -> Vec<Token>, names: &[(Vec<u16>, usize)], time: Duration,
        budget: &Budget) -> Result<Replaced, StageError> {
        let started = Instant::now();
        budget.work(input.len() / BYTES_PER_WORK + 1)?;
        if self.cannot_match(input) { return Ok(Replaced::Same); }
        if self.slow { return Ok(Replaced::Declined); }
        let Some((finder, wrong)) = self.plan(input) else { return Ok(Replaced::Declined) };
        let mut search = finder.search();
        let Some(first) = search.find(input, 0) else { return Ok(Replaced::Same) };
        let Some(pieces) = pieces(tokens(), names) else { return Ok(Replaced::Declined) };
        let read = pieces.iter().fold(0, |all, piece| match piece {
            Piece::Capture(group) => all | bit(*group),
            Piece::Named(groups) => groups.iter().fold(all, |all, group| all | bit(*group)),
            _ => all,
        });
        if read & wrong != 0 { return Ok(Replaced::Declined); }
        let mut groups = None;
        if read != 0 {
            let Some(reader) = self.reader() else { return Ok(Replaced::Declined) };
            groups = Some(reader.read());
        }
        let mut found = Some(first);
        let mut output = Output::new(input.len(), budget)?;
        let mut copied = 0;
        while let Some(whole) = found {
            if groups.as_mut().is_some_and(|groups| !groups.short(input, whole.clone())) { return Ok(Replaced::Declined); }
            output.push(&input[copied..whole.start], budget)?;
            let group = |group: usize| groups.as_ref().and_then(|groups| groups.group(group)).map_or("", |found| &input[found]);
            for piece in &pieces {
                output.push(match piece {
                    Piece::Literal(value) => value,
                    Piece::Match => &input[whole.clone()],
                    Piece::Prefix => &input[..whole.start],
                    Piece::Suffix => &input[whole.end..],
                    Piece::Capture(index) => group(*index),
                    Piece::Named(indexes) => indexes.iter().map(|index| group(*index)).find(|value| !value.is_empty()).unwrap_or(""),
                }, budget)?;
            }
            copied = whole.end;
            // `lastIndex` steps past an empty match, and a match may begin where the last one ended.
            let next = if whole.is_empty() { input[whole.end..].chars().next().map(|character| whole.end + character.len_utf8()) } else { Some(whole.end) };
            let Some(next) = next.filter(|_| self.global) else { break };
            budget.check()?;
            if started.elapsed() >= time { return Err(StageError::Limit(OUT_OF_TIME.into())); }
            found = search.find(input, next);
        }
        output.push(&input[copied..], budget)?;
        output.finish(budget).map(Replaced::New)
    }
}

/// A growing text, whose room is charged before it is taken.
struct Output { data: String, held: Held }

impl Output {
    fn new(bytes: usize, budget: &Budget) -> Result<Self, StageError> {
        let held = Held::new(bytes, budget)?;
        Ok(Self { data: String::with_capacity(bytes), held })
    }

    fn push(&mut self, value: &str, budget: &Budget) -> Result<(), StageError> {
        budget.work(value.len())?;
        let needed = self.data.len() + value.len();
        // A unit takes at most three bytes.
        if needed / 3 > budget.limits().max_text_units { return Err(StageError::Limit("text-units".into())); }
        if needed > self.data.capacity() {
            let target = needed.max(2 * self.data.capacity());
            self.held.cover(target, budget)?;
            self.data.try_reserve_exact(target - self.data.len()).map_err(|_| Error::Allocation)?;
        }
        self.data.push_str(value);
        Ok(())
    }

    fn finish(self, budget: &Budget) -> Result<Text, StageError> {
        let Self { data, held } = self;
        drop(held);
        let text = Text::from_file(data, budget)?;
        if text.len_units() > budget.limits().max_text_units { return Err(StageError::Limit("text-units".into())); }
        Ok(text)
    }
}

/// `None` for a template that is no Unicode text.
fn pieces(tokens: Vec<Token>, names: &[(Vec<u16>, usize)]) -> Option<Vec<Piece>> {
    tokens.into_iter().map(|token| Some(match token {
        Token::Literal(value) => Piece::Literal(String::from_utf16(&value).ok()?),
        Token::Match => Piece::Match,
        Token::Prefix => Piece::Prefix,
        Token::Suffix => Piece::Suffix,
        Token::Capture(group) => Piece::Capture(group),
        // Of the groups of one name at most one takes part.
        Token::Named(name) => Piece::Named(names.iter().filter(|(candidate, _)| *candidate == name).map(|(_, group)| *group).collect()),
    })).collect()
}
