//! Whether a pattern without `u` shows that it reads units.
//!
//! JavaScript reads a character beyond U+FFFF as two units, and the `regex` crate reads it as one character. Taking the
//! first unit with some class leaves a search between the two. When the only thing it can do there first is to take the
//! second unit as well, and that leads to where the class led, then it stands behind the character just as the crate does,
//! with the same ways left in the same order. [`of`] asks this for every class of the pattern that takes such units.

use super::{bit, GroupSet, Look, Node};

/// More states than these are not worth the look.
const MAX_STATES: usize = 4096;
const MAX_STEPS: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Pairs {
    /// A match can end or begin inside a character, or count its units.
    pub(super) in_match: bool,
    /// The groups that can hold half of a character.
    pub(super) in_groups: GroupSet,
}

impl Pairs {
    pub(super) const NEVER_SHOW: Self = Self { in_match: false, in_groups: 0 };
    pub(super) const SHOW: Self = Self { in_match: true, in_groups: 0 };
}

enum State {
    /// Takes a character. `halves` tells of a class with both halves of the characters beyond U+FFFF.
    Take { halves: bool, whole: bool, next: usize },
    /// In the order they are tried.
    Try(Vec<usize>),
    /// The start or the end of a group.
    Edge { group: usize, next: usize },
    Look { look: Look, next: usize },
    Accept,
}

#[derive(Default)]
struct Machine { states: Vec<State>, counted: bool }

impl Machine {
    fn add(&mut self, state: State) -> usize { self.states.push(state); self.states.len() - 1 }

    fn sequence(&mut self, nodes: &[Node], next: usize) -> usize { nodes.iter().rev().fold(next, |next, node| self.node(node, next)) }

    fn alternatives(&mut self, alternatives: &[Vec<Node>], next: usize) -> usize {
        if let [nodes] = alternatives { return self.sequence(nodes, next); }
        let ways = alternatives.iter().map(|nodes| self.sequence(nodes, next)).collect();
        self.add(State::Try(ways))
    }

    /// The state that matches `node` and goes on with `next`.
    fn node(&mut self, node: &Node, next: usize) -> usize {
        if self.states.len() > MAX_STATES { self.counted = true; return next; }
        match node {
            Node::Char(character) => self.add(State::Take { halves: false, whole: character.len_utf16() == 2, next }),
            Node::Half(_) => self.add(State::Take { halves: false, whole: false, next }),
            Node::Class { halves, .. } => self.add(State::Take { halves: *halves, whole: false, next }),
            Node::Look(look) => self.add(State::Look { look: *look, next }),
            Node::Group { capture: None, alternatives } => self.alternatives(alternatives, next),
            Node::Group { capture: Some(group), alternatives } => {
                let end = self.add(State::Edge { group: *group, next });
                let start = self.alternatives(alternatives, end);
                self.add(State::Edge { group: *group, next: start })
            }
            Node::Repeat { min, max, greedy, node } => {
                let order = |body, next| State::Try(if *greedy { vec![body, next] } else { vec![next, body] });
                if !takes_halves(node) || *max == Some(1) {
                    // Without a class that takes halves the rounds behind the first add nothing to what is asked.
                    let body = self.node(node, next);
                    return if *min == 0 { self.add(order(body, next)) } else { body };
                }
                self.counted |= *min > 1 || max.is_some();
                let head = self.add(State::Accept);
                let body = self.node(node, head);
                self.states[head] = order(body, next);
                if *min == 0 { head } else { body }
            }
        }
    }

    /// What `state` leads to without taking a character, in order: the states that take one and the end of the match, each
    /// with the groups that begin or end on the way and with whether the way passes a look. `passes` tells which looks hold.
    fn ways(&self, state: usize, passes: impl Fn(Look) -> bool, steps: &mut usize) -> Vec<Way> {
        let (mut open, mut seen, mut ways) = (vec![Way { state, groups: 0, looks: false }], vec![false; self.states.len()], Vec::new());
        while let Some(way) = open.pop() {
            if std::mem::replace(&mut seen[way.state], true) { continue; }
            *steps += 1;
            match &self.states[way.state] {
                State::Take { .. } | State::Accept => ways.push(way),
                State::Try(next) => { *steps += next.len(); open.extend(next.iter().rev().map(|&state| Way { state, ..way })) }
                State::Edge { group, next } => open.push(Way { state: *next, groups: way.groups | bit(*group), ..way }),
                State::Look { look, next } => if passes(*look) { open.push(Way { state: *next, looks: true, ..way }) },
            }
        }
        ways
    }

    /// The ways between the two units of a character, where `\B` holds and no other look does.
    fn ways_inside(&self, state: usize, steps: &mut usize) -> Vec<Way> {
        let mut ways = self.ways(state, |look| look == Look::NotWord, steps);
        ways.retain(|way| !matches!(self.states[way.state], State::Take { halves: false, .. }));
        ways
    }

    fn accepts(&self, way: &Way) -> bool { matches!(self.states[way.state], State::Accept) }

    /// Where `state` stands behind the starts and ends of groups, and those groups.
    fn settled(&self, mut state: usize) -> (usize, GroupSet) {
        let mut groups = 0;
        while let State::Edge { group, next } = self.states[state] { groups |= bit(group); state = next; }
        (state, groups)
    }

    /// The groups that can hold half of a character that a class takes on its way to `next`, `None` when the match can show it.
    fn taken(&self, next: usize, steps: &mut usize) -> Option<GroupSet> {
        let ways = self.ways_inside(next, steps);
        let (settled, groups) = self.settled(next);
        let mut wrong = None;
        for way in &ways {
            match self.states[way.state] {
                State::Take { next: other, .. } => {
                    let (other_settled, other_groups) = self.settled(other);
                    if other_settled != settled { return None; }
                    wrong.get_or_insert(way.groups | if other == next { 0 } else { groups | other_groups });
                }
                // Behind the character the match can end as well, unless a look was in the way.
                _ => if wrong.is_none() || way.looks { return None; },
            }
        }
        wrong
    }

    /// Whether a search that has to begin inside a character finds nothing that it would not have found before it.
    fn starts(&self, start: usize, steps: &mut usize) -> bool {
        let inside = self.ways_inside(start, steps);
        if inside.is_empty() { return true; }
        if inside.iter().any(|way| way.looks) { return false; }
        let before = self.ways(start, |_| true, steps);
        if !before.iter().any(|way| self.accepts(way)) { return true; }
        // The search only comes there behind an empty match before the character. The first way has to take the character,
        // and must not fail behind it.
        let first = before.iter().find(|way| !matches!(self.states[way.state], State::Take { halves: false, whole: false, .. }));
        first.is_some_and(|way| match self.states[way.state] {
            State::Take { halves: true, next, .. } if !way.looks => self.ways_inside(next, steps).iter().any(|way| self.accepts(way)),
            _ => false,
        })
    }
}

#[derive(Clone, Copy)]
struct Way { state: usize, groups: GroupSet, looks: bool }

fn takes_halves(node: &Node) -> bool {
    match node {
        Node::Class { halves, .. } => *halves,
        Node::Group { alternatives, .. } => alternatives.iter().flatten().any(takes_halves),
        Node::Repeat { node, .. } => takes_halves(node),
        _ => false,
    }
}

pub(super) fn of(alternatives: &[Vec<Node>]) -> Pairs {
    let mut machine = Machine::default();
    let accept = machine.add(State::Accept);
    let start = machine.alternatives(alternatives, accept);
    if machine.counted { return Pairs::SHOW; }
    let mut steps = 0;
    if !machine.starts(start, &mut steps) { return Pairs::SHOW; }
    let mut in_groups = 0;
    for state in &machine.states {
        let State::Take { halves: true, next, .. } = state else { continue };
        let Some(groups) = machine.taken(*next, &mut steps).filter(|_| steps < MAX_STEPS) else { return Pairs::SHOW };
        in_groups |= groups;
    }
    Pairs { in_match: false, in_groups }
}
