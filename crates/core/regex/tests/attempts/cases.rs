//! Random patterns, made as trees so that texts can be made that they match or nearly match. A seed always gives the same
//! ones.

pub struct Rng(pub u64);

impl Rng {
    /// Numbers that share nothing with those of the seeds around it.
    fn of(seed: u64) -> Self { Self(Self(seed).next()) }
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    pub fn below(&mut self, n: usize) -> usize { ((self.next() >> 8) % n as u64) as usize }
    pub fn one_in(&mut self, n: usize) -> bool { self.below(n) == 0 }
    pub fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T { &from[self.below(from.len())] }
}

/// Characters with their case variants, line ends, characters outside the BMP, lone halves and the ends of ranges.
const CHARACTERS: &[&[u32]] = &[
    &[0x61, 0x41], &[0x62, 0x42], &[0x73, 0x53, 0x17f], &[0x6b, 0x4b, 0x212a], &[0xe9, 0xc9], &[0xe5, 0xc5, 0x212b],
    &[0x3c9, 0x3a9, 0x2126], &[0x3b8, 0x398, 0x3d1, 0x3f4], &[0x3b9, 0x399, 0x345, 0x1fbe], &[0xb5, 0x3bc, 0x39c], &[0xdf, 0x1e9e],
    &[0x1e61, 0x1e60, 0x1e9b], &[0x1c6, 0x1c5, 0x1c4], &[0x3c2, 0x3c3, 0x3a3], &[0x13a0, 0xab70], &[0x10428, 0x10400],
    &[0x1e900, 0x1e922], &[0x69, 0x49], &[0x131], &[0x130], &[0xff, 0x178], &[0x3b2, 0x3d0, 0x392], &[0x432, 0x412, 0x1c80],
    &[0x0a], &[0x0d], &[0x2028], &[0x2029], &[0x09], &[0x0b], &[0x0f], &[0x202a], &[0xac00], &[0xb098],
    &[0x1f600], &[0x1f602], &[0x1fa00], &[0x10000], &[0x10ffff], &[0xd83d], &[0xde00], &[0xde02], &[0xd800], &[0xdfff],
    &[0], &[1], &[0x100], &[0x101], &[0x20], &[0x30], &[0x31], &[0x5f], &[0x3c], &[0x3e], &[0x2d], &[0x78], &[0x7fff], &[0x8000],
    &[0xffff], &[0x5b], &[0x5d],
];
const LOOKAROUNDS: &[&str] = &["(?=", "(?!", "(?<=", "(?<!"];

#[derive(Clone)]
enum Node {
    Text(Vec<u32>),
    Class(bool, Vec<Item>),
    /// A class that is written as an escape.
    Any(&'static str),
    Strings(Vec<Vec<u32>>),
    Sequence(Vec<Node>),
    Choice(Vec<Node>),
    Group(Option<usize>, Box<Node>),
    Flags(&'static str, Box<Node>),
    Repeat(Box<Node>, usize, Option<usize>, bool),
    Lookaround(&'static str, Box<Node>),
    Assertion(&'static str),
    Backreference(usize, bool),
    Empty,
}

#[derive(Clone)]
enum Item { One(u32), Range(u32, u32), Any(&'static str) }

#[derive(Clone, Copy)]
struct Flags { i: bool, m: bool, s: bool, u: bool, v: bool }

impl Flags {
    fn unicode(self) -> bool { self.u || self.v }
    fn text(self) -> String {
        [(self.i, 'i'), (self.m, 'm'), (self.s, 's'), (self.u, 'u'), (self.v, 'v')].iter().filter(|flag| flag.0).map(|flag| flag.1).collect()
    }
}

fn push(out: &mut Vec<u16>, c: u32) {
    if c <= 0xffff { return out.push(c as u16); }
    let c = c - 0x1_0000;
    out.extend([0xd800 | (c >> 10) as u16, 0xdc00 | (c & 0x3ff) as u16]);
}

/// Patterns of every kind, as rules are written and as they are not.
struct Broad<'a> { rng: &'a mut Rng, some: Vec<u32>, flags: Flags, groups: usize, named: bool }

impl Broad<'_> {
    fn text(&mut self, max: usize) -> Vec<u32> {
        let count = 1 + self.rng.below(max);
        (0..count).map(|_| *self.rng.pick(&self.some)).collect()
    }

    fn class(&mut self) -> Node {
        match self.rng.below(8) {
            0 => Node::Any("."),
            1 => Node::Any("[^]"),
            2 => Node::Any(self.rng.pick(&["\\d", "\\D", "\\w", "\\W", "\\s", "\\S"])),
            3 if self.flags.unicode() => Node::Any(self.rng.pick(&["\\p{L}", "\\P{L}", "\\p{Lu}", "\\p{ASCII}"])),
            4 if self.flags.v => {
                let count = 1 + self.rng.below(4);
                Node::Strings((0..count).map(|_| self.text(4)).collect())
            }
            _ => {
                let (count, inverted) = (1 + self.rng.below(5), self.rng.one_in(4));
                Node::Class(inverted, (0..count).map(|_| self.item()).collect())
            }
        }
    }

    fn item(&mut self) -> Item {
        let from = *self.rng.pick(&self.some);
        match self.rng.below(8) {
            0 => {
                let to = from + 1 + self.rng.below(6) as u32;
                if (to > 0xffff) == (from > 0xffff) && to <= 0x10ffff { Item::Range(from, to) } else { Item::One(from) }
            }
            1 => Item::Any(self.rng.pick(&["\\d", "\\w", "\\s"])),
            _ => Item::One(from),
        }
    }

    fn repeat(&mut self, of: Node) -> Node {
        let (min, max) = *self.rng.pick(&[(0, None), (1, None), (0, Some(1)), (0, None), (1, None), (2, Some(2)), (1, Some(3)), (2, None),
            (0, Some(0)), (6, None), (6, Some(8)), (0, Some(2)), (1, Some(1)), (5, Some(5)), (7, Some(7))]);
        Node::Repeat(Box::new(of), min, max, self.rng.one_in(3))
    }

    fn part(&mut self, depth: usize) -> Node { if self.rng.one_in(2) { self.choice(depth) } else { self.sequence(depth, 3) } }

    fn group(&mut self, of: Node) -> Node {
        self.groups += 1;
        Node::Group(Some(self.groups), Box::new(of))
    }

    fn node(&mut self, depth: usize) -> Node {
        match self.rng.below(30) {
            0..=7 => Node::Text(self.text(5)),
            8 => Node::Text(self.text(45)),
            9 | 10 => self.class(),
            11..=13 => {
                let of = if self.rng.one_in(2) { self.class() } else { Node::Text(self.text(1)) };
                self.repeat(of)
            }
            14..=16 if depth > 0 => self.choice(depth - 1),
            17 | 18 if depth > 0 => {
                let of = self.part(depth - 1);
                self.group(of)
            }
            19 | 20 if depth > 0 => {
                let of = self.part(depth - 1);
                let of = if self.rng.one_in(3) { self.group(of) } else { Node::Group(None, Box::new(of)) };
                self.repeat(of)
            }
            21 | 22 if depth > 0 => {
                let kind = self.rng.pick(LOOKAROUNDS);
                Node::Lookaround(kind, Box::new(self.part(depth - 1)))
            }
            23 | 24 => Node::Assertion(self.rng.pick(&["^", "^", "^", "$", "\\b", "\\B"])),
            25 | 26 if self.groups > 0 => {
                // Also to a group that only comes later.
                let ahead = usize::from(self.rng.one_in(8));
                Node::Backreference(1 + self.rng.below(self.groups + ahead), self.named && self.rng.one_in(2))
            }
            27 if depth > 0 && self.rng.one_in(2) => {
                let flags = self.rng.pick(&["i", "m", "s", "-i", "-m", "im", "i-m", "-s"]);
                Node::Flags(flags, Box::new(self.sequence(depth - 1, 3)))
            }
            28 => Node::Empty,
            _ => Node::Text(self.text(2)),
        }
    }

    fn sequence(&mut self, depth: usize, max: usize) -> Node {
        let count = 1 + self.rng.below(max);
        Node::Sequence((0..count).map(|_| self.node(depth)).collect())
    }

    fn choice(&mut self, depth: usize) -> Node {
        let count = 2 + if self.rng.one_in(4) { self.rng.below(8) } else { self.rng.below(3) };
        Node::Choice((0..count).map(|_| match self.rng.below(9) {
            0 => Node::Empty,
            1..=4 => Node::Text(self.text(4)),
            5 => Node::Sequence(vec![Node::Assertion("^"), Node::Text(self.text(3))]),
            _ => self.sequence(depth, 3),
        }).collect())
    }

    fn pattern(&mut self) -> Node {
        match self.rng.below(12) {
            // More needed strings than the engine keeps.
            0 => {
                let count = 6 + self.rng.below(14);
                Node::Sequence((0..count).flat_map(|_| {
                    let class = self.class();
                    let gap = if self.rng.one_in(3) { self.repeat(class) } else { class };
                    [if self.rng.one_in(3) { self.choice(0) } else { Node::Text(self.text(2)) }, gap]
                }).collect())
            }
            1 => self.choice(2),
            2 => Node::Sequence(vec![Node::Assertion("^"), Node::Group(None, Box::new(self.choice(1))), self.sequence(2, 4)]),
            3 => {
                let look = Node::Lookaround(self.rng.pick(LOOKAROUNDS), Box::new(self.sequence(1, 3)));
                let assertion = Node::Assertion(self.rng.pick(&["^", "\\b", "\\B", ""]));
                Node::Sequence(vec![look, assertion, self.sequence(2, 4)])
            }
            4 => {
                let line = Node::Sequence(vec![Node::Assertion("^"), Node::Text(self.text(2))]);
                Node::Sequence(vec![self.repeat(Node::Group(None, Box::new(line))), self.sequence(2, 3)])
            }
            5 => {
                let class = self.class();
                Node::Sequence(vec![self.repeat(class), self.sequence(2, 4)])
            }
            _ => self.sequence(3, 6),
        }
    }
}

/// Few characters with many loops in loops, choices that take the same text, lookarounds and backreferences in between.
struct Tight<'a> { rng: &'a mut Rng, some: &'static [u32], groups: usize }

impl Tight<'_> {
    fn piece(&mut self) -> Node {
        match self.rng.below(7) {
            0..=3 => Node::Text(vec![*self.rng.pick(self.some)]),
            4 => Node::Any("[^]"),
            5 => Node::Any(self.rng.pick(&["\\w", ".", "\\W"])),
            _ => {
                let (inverted, count) = (self.rng.one_in(3), 1 + self.rng.below(2));
                Node::Class(inverted, (0..count).map(|_| Item::One(*self.rng.pick(self.some))).collect())
            }
        }
    }

    fn group(&mut self, of: impl FnOnce(&mut Self) -> Node) -> Node {
        self.groups += 1;
        let index = self.groups;
        Node::Group(Some(index), Box::new(of(self)))
    }

    fn node(&mut self, depth: usize) -> Node {
        if depth == 0 {
            return match self.rng.below(8) {
                0 => Node::Empty,
                1 => Node::Assertion(self.rng.pick(&["^", "$", "\\b", "\\B"])),
                _ => self.piece(),
            };
        }
        match self.rng.below(16) {
            0 | 1 => self.piece(),
            2..=5 => {
                let of = if self.rng.one_in(3) { self.group(|this| this.node(depth - 1)) } else {
                    match self.node(depth - 1) {
                        single @ (Node::Text(_) | Node::Any(_) | Node::Class(..)) => single,
                        of => Node::Group(None, Box::new(of)),
                    }
                };
                let (min, max) = *self.rng.pick(&[(0, None), (1, None), (0, None), (1, None), (0, Some(1)), (2, None), (3, None),
                    (0, Some(2)), (1, Some(3)), (2, Some(4)), (2, Some(2)), (3, Some(3))]);
                Node::Repeat(Box::new(of), min, max, self.rng.one_in(3))
            }
            6..=9 => {
                let count = 2 + self.rng.below(3);
                Node::Sequence((0..count).map(|_| self.node(depth - 1)).collect())
            }
            10 | 11 => {
                let count = 2 + self.rng.below(2);
                self.group(|this| Node::Choice((0..count).map(|_| this.node(depth - 1)).collect()))
            }
            12 | 13 => Node::Lookaround(self.rng.pick(LOOKAROUNDS), Box::new(self.node(depth - 1))),
            14 if self.groups > 0 => Node::Backreference(1 + self.rng.below(self.groups), false),
            _ => self.group(|this| this.node(depth - 1)),
        }
    }
}

fn write_character(out: &mut Vec<u16>, c: u32, unicode: bool) {
    if c > 0xffff && unicode { return out.extend(format!("\\u{{{c:x}}}").encode_utf16()); }
    let mut units = Vec::new();
    push(&mut units, c);
    for unit in units {
        // Some as they are, the others escaped.
        if matches!(unit, 0x61 | 0x62 | 0x6b | 0xac00..0xd800) { out.push(unit); } else { out.extend(format!("\\u{unit:04x}").encode_utf16()); }
    }
}

fn write(node: &Node, flags: Flags, named: bool, out: &mut Vec<u16>) {
    let raw = |out: &mut Vec<u16>, text: &str| out.extend(text.encode_utf16());
    let inside = |out: &mut Vec<u16>, open: &str, node: &Node| { raw(out, open); write(node, flags, named, out); raw(out, ")"); };
    match node {
        Node::Text(text) => text.iter().for_each(|c| write_character(out, *c, flags.unicode())),
        Node::Class(inverted, items) => {
            raw(out, if *inverted { "[^" } else { "[" });
            for item in items {
                match *item {
                    Item::One(c) => write_character(out, c, flags.unicode()),
                    Item::Range(from, _) if from > 0xffff && !flags.unicode() => write_character(out, from, false),
                    Item::Range(from, to) => {
                        write_character(out, from, flags.unicode());
                        raw(out, "-");
                        write_character(out, to, flags.unicode());
                    }
                    Item::Any(class) => raw(out, class),
                }
            }
            raw(out, "]");
        }
        Node::Any(text) | Node::Assertion(text) => raw(out, text),
        Node::Strings(strings) => {
            raw(out, "[\\q{");
            for (at, text) in strings.iter().enumerate() {
                if at > 0 { raw(out, "|"); }
                text.iter().for_each(|c| write_character(out, *c, true));
            }
            raw(out, "}]");
        }
        Node::Sequence(nodes) => for node in nodes {
            if matches!(node, Node::Choice(_)) { inside(out, "(?:", node); } else { write(node, flags, named, out); }
        },
        Node::Choice(nodes) => for (at, node) in nodes.iter().enumerate() {
            if at > 0 { raw(out, "|"); }
            write(node, flags, named, out);
        },
        Node::Group(Some(index), of) if named => inside(out, &format!("(?<n{index}>"), of),
        Node::Group(Some(_), of) => inside(out, "(", of),
        Node::Group(None, of) => inside(out, "(?:", of),
        Node::Flags(change, of) => inside(out, &format!("(?{change}:"), of),
        Node::Lookaround(kind, of) => inside(out, kind, of),
        Node::Repeat(of, min, max, lazy) => {
            if matches!(**of, Node::Choice(_) | Node::Sequence(_)) { inside(out, "(?:", of); } else { write(of, flags, named, out); }
            raw(out, &match (*min, *max) {
                (0, None) => "*".into(), (1, None) => "+".into(), (0, Some(1)) => "?".into(), (min, None) => format!("{{{min},}}"),
                (min, Some(max)) if min == max => format!("{{{min}}}"),
                (min, Some(max)) => format!("{{{min},{max}}}"),
            });
            if *lazy { raw(out, "?"); }
        }
        Node::Backreference(index, true) => raw(out, &format!("\\k<n{index}>")),
        Node::Backreference(index, false) => raw(out, &format!("(?:\\{index})")),
        Node::Empty => {}
    }
}

/// Writes a text that the node likely matches.
struct Sample<'a> { rng: &'a mut Rng, some: &'a [u32], groups: Vec<Vec<u16>> }

impl Sample<'_> {
    fn character(&mut self, c: u32, icase: bool, out: &mut Vec<u16>) {
        let variants = CHARACTERS.iter().find(|variants| icase && variants.contains(&c));
        push(out, variants.map_or(c, |variants| *self.rng.pick(variants)));
    }

    fn write(&mut self, node: &Node, icase: bool, out: &mut Vec<u16>) {
        if out.len() > 3000 { return; }
        match node {
            Node::Text(text) => for c in text { self.character(*c, icase, out); },
            Node::Class(false, items) => match self.rng.pick(items) {
                Item::One(c) => self.character(*c, icase, out),
                Item::Range(from, to) => push(out, from + self.rng.below((to - from + 1) as usize) as u32),
                Item::Any(_) => push(out, 0x31),
            },
            Node::Class(true, _) => push(out, *self.rng.pick(&[0x7a, 0x20, 0x1f601])),
            Node::Any(class) => push(out, match *class {
                "\\d" => 0x31,
                "\\s" => *self.rng.pick(&[0x20, 0x0a, 0x2028]),
                "\\W" => 0x2d,
                "\\w" | "\\p{L}" | "\\p{ASCII}" => 0x7a,
                "\\p{Lu}" => 0x5a,
                _ => *self.rng.pick(self.some),
            }),
            Node::Strings(strings) => for c in self.rng.pick(strings) { self.character(*c, icase, out); },
            Node::Sequence(nodes) => for node in nodes { self.write(node, icase, out); },
            Node::Choice(nodes) => { let at = self.rng.below(nodes.len()); self.write(&nodes[at], icase, out); }
            Node::Group(index, of) => {
                let from = out.len();
                self.write(of, icase, out);
                if let Some(index) = *index {
                    if self.groups.len() <= index { self.groups.resize(index + 1, Vec::new()); }
                    self.groups[index] = out[from..].to_vec();
                }
            }
            Node::Flags(change, of) => self.write(of, (icase || change.starts_with('i')) && !change.starts_with("-i"), out),
            Node::Repeat(of, min, max, _) => {
                let count = (min + self.rng.below(4)).min(max.unwrap_or(usize::MAX));
                for _ in 0..count { self.write(of, icase, out); }
            }
            Node::Backreference(index, _) => if let Some(text) = self.groups.get(*index) { out.extend(text); },
            Node::Lookaround(..) | Node::Assertion(_) | Node::Empty => {}
        }
    }
}

fn sample(rng: &mut Rng, pattern: &Node, some: &[u32], icase: bool, out: &mut Vec<u16>) {
    Sample { rng, some, groups: Vec::new() }.write(pattern, icase, out);
}

pub struct Case { pub pattern: Vec<u16>, pub flags: String, pub unicode: bool, pub texts: Vec<Vec<u16>> }

/// The texts up to this length are short ones.
pub const SHORT: usize = 140;

pub fn case(seed: u64) -> Case { if seed.is_multiple_of(4) { broad(seed) } else { tight(seed) } }

fn broad(seed: u64) -> Case {
    let rng = &mut Rng::of(seed);
    let mut some = Vec::new();
    for _ in 0..1 + rng.below(6) {
        let variants = *rng.pick(CHARACTERS);
        if rng.one_in(3) { some.extend(variants); } else { some.push(*rng.pick(variants)); }
    }
    // The halves of one of them.
    if let Some(c) = some.iter().copied().find(|c| *c > 0xffff) {
        let mut units = Vec::new();
        push(&mut units, c);
        for unit in units { if rng.one_in(3) { some.push(unit.into()); } }
    }
    let mode = rng.below(6);
    let flags = Flags { i: rng.one_in(3), m: rng.one_in(2), s: rng.one_in(3), u: mode < 2, v: mode == 2 };
    let named = rng.one_in(4);
    let pattern = Broad { rng, some: some.clone(), flags, groups: 0, named }.pattern();
    let mut written = Vec::new();
    write(&pattern, flags, named, &mut written);

    let filler: &[u32] = rng.pick(&[&[0x7a][..], &[0x2e], &[0xc774], &[0x1f601], &[0x20], &[0x0a], &[0x09, 0x0a], &[0x65, 0x20], &[0xd83d], &[0xde00]]);
    let fill = |text: &mut Vec<u16>, count: usize| (0..count).for_each(|at| push(text, filler[at % filler.len()]));
    // A match, a near miss, or some of the characters.
    let bit = |rng: &mut Rng, text: &mut Vec<u16>| match rng.below(6) {
        0..=2 => sample(rng, &pattern, &some, flags.i, text),
        3 => {
            let mut near = Vec::new();
            sample(rng, &pattern, &some, flags.i, &mut near);
            if !near.is_empty() {
                let at = rng.below(near.len());
                match rng.below(3) { 0 => { near.remove(at); } 1 => near.truncate(at), _ => push(&mut near, *rng.pick(&some)) }
            }
            text.extend(near);
        }
        4 => for _ in 0..1 + rng.below(4) { push(text, *rng.pick(&some)); },
        _ => text.push(*rng.pick(&[0x0a, 0x20, 0x7a, 0x2029])),
    };
    let texts = (0..9).map(|kind| {
        let mut text = Vec::new();
        match kind {
            0 => for _ in 0..rng.below(4) { bit(rng, &mut text); },
            1 | 2 => { fill(&mut text, rng.below(40)); bit(rng, &mut text); }
            3 | 4 => {
                let target = rng.below(100);
                while text.len() < target { bit(rng, &mut text); fill(&mut text, rng.below(20)); }
            }
            5 => {
                let target = 20 + rng.below(100);
                while text.len() < target { bit(rng, &mut text); }
            }
            // Around the ends of the stretches in which the engine looks for needed strings.
            6 | 7 => {
                let units = 1024 * (1 + rng.below(2)) - 22 + rng.below(60);
                fill(&mut text, units / if filler[0] > 0xffff { 2 } else { 1 });
                bit(rng, &mut text);
                fill(&mut text, rng.below(40));
                if rng.one_in(2) { bit(rng, &mut text); }
            }
            _ => {
                let target = 300 + rng.below(3000);
                while text.len() < target { fill(&mut text, rng.below(400)); bit(rng, &mut text); }
            }
        }
        text.truncate(if kind < 6 { SHORT } else { 4000 });
        text
    }).collect();
    Case { pattern: written, flags: flags.text(), unicode: flags.unicode(), texts }
}

fn tight(seed: u64) -> Case {
    let rng = &mut Rng::of(seed);
    let some: &[u32] = rng.pick(&[&[0x61][..], &[0x61, 0x62], &[0x61, 0x62], &[0x61, 0x62, 0x20], &[0x61, 0x0a], &[0x61, 0x1f600],
        &[0x1f600, 0xd83d, 0xde00], &[0x61, 0x41, 0x62]]);
    let flags = Flags { i: rng.one_in(5), m: rng.one_in(3), s: rng.one_in(3), u: rng.one_in(3), v: false };
    let (depth, count) = (3 + rng.below(3), 1 + rng.below(4));
    let mut tight = Tight { rng, some, groups: 0 };
    let pattern = Node::Sequence((0..count).map(|_| tight.node(depth)).collect());
    let mut written = Vec::new();
    write(&pattern, flags, false, &mut written);
    // The last is long enough for an ordinary search to lose its patience.
    let texts = [6, 12, 20, 30, 24, 130, 2500].iter().enumerate().map(|(kind, &target)| {
        let mut text = Vec::new();
        while text.len() < target {
            if kind == 4 || (kind > 4 && rng.one_in(3)) {
                sample(rng, &pattern, some, flags.i, &mut text);
                push(&mut text, *rng.pick(some));
            } else {
                let c = *rng.pick(some);
                for _ in 0..1 + rng.below(6) { push(&mut text, c); }
                if rng.one_in(8) { push(&mut text, *rng.pick(&[0x7a, 0x21, 0x0a])); }
            }
        }
        text.truncate(target + 8);
        text
    }).collect();
    Case { pattern: written, flags: flags.text(), unicode: flags.unicode(), texts }
}
