//! The CSS scoping of `decodeStyleContent` (`src/ts/parser/parser.svelte.ts:1314-1325`): `@adobe/css-tools` 4.5.0
//! `parse` without options, `decodeStyleRule` (`parser.svelte.ts:1231-1264`) over the top-level rules, then
//! `stringify` with `{ indent: '', compress: true }`.
//!
//! The parser is the library's recursive descent over the remaining text, its regular expressions written out as the
//! backtracking order of the JS engine resolves them. Errors carry the text `${error}` gives: `Error: :line:column:
//! reason` for a `CssParseError` and `Error: reason` for the plain errors of the selector parser and the bracket
//! search. Where only the engine's call stack limits the library, the port has its own limit with its own message.

use crate::error::RenderError;
use crate::meter::Meter;
use crate::selector::scope_selector;
use crate::utils::{find_units, is_js_space, js_trim, s, Units};

/// A failure while scoping: a thrown error, which `decodeStyleContent` catches, or a budget error, which ends the
/// render.
pub(crate) enum Fail {
    Css(Units),
    Render(RenderError),
}

impl From<RenderError> for Fail {
    fn from(value: RenderError) -> Self { Self::Render(value) }
}

impl From<risunest_ir::Error> for Fail {
    fn from(value: risunest_ir::Error) -> Self { Self::Render(value.into()) }
}

/// `new Error(message)` as `${error}` prints it.
pub(crate) fn css_error(message: &str) -> Fail { Fail::Css(s(&format!("Error: {message}"))) }

type R<T> = Result<T, Fail>;

/// `MAX_LOOP` (`utils/stringSearch.ts`).
const MAX_LOOP: usize = 10000;
/// Nested blocks the port parses. The library recurses once per block and is bounded only by the JS call stack;
/// a block nested deeper than this fails here with its own message.
const MAX_CSS_DEPTH: usize = 256;
const NONE: u32 = u32::MAX;
const ITEM_BYTES: usize = std::mem::size_of::<Item>();
const UNITS_BYTES: usize = std::mem::size_of::<Units>();

const OPEN_BRACE: u16 = 0x7b;
const CLOSE_BRACE: u16 = 0x7d;
const SEMICOLON: u16 = 0x3b;
const BACKSLASH: u16 = 0x5c;
const DOUBLE_QUOTE: u16 = 0x22;
const SINGLE_QUOTE: u16 = 0x27;

fn is_word(unit: u16) -> bool { matches!(unit, 0x30..=0x39 | 0x41..=0x5a | 0x61..=0x7a | 0x5f) }
fn is_word_or_dash(unit: u16) -> bool { is_word(unit) || unit == 0x2d }
fn count(src: &[u16], from: usize, test: impl Fn(u16) -> bool) -> usize { src.get(from..).map_or(0, |rest| rest.iter().take_while(|&&unit| test(unit)).count()) }
fn starts(src: &[u16], from: usize, word: &str) -> bool { src.get(from..).is_some_and(|rest| crate::utils::starts_with(rest, word)) }

/// `indexOfArrayNonEscaped(string, [quote], position)`.
fn index_non_escaped(string: &[u16], quote: u16, position: usize, meter: &Meter) -> R<Option<usize>> {
    let mut position = position;
    let mut max_loop = MAX_LOOP;
    loop {
        let found = string.get(position..).and_then(|rest| rest.iter().position(|&unit| unit == quote || unit == BACKSLASH));
        let Some(found) = found.map(|index| index + position) else {
            meter.work(string.len().saturating_sub(position))?;
            return Ok(None);
        };
        meter.work(found + 1 - position)?;
        if string[found] != BACKSLASH { return Ok(Some(found)); }
        position = found + 2;
        max_loop -= 1;
        if max_loop == 0 { return Err(css_error("Too many escaping")); }
    }
}

/// `indexOfArrayWithBracketAndQuoteSupport(string, search, position)`, with the recursion for `(` kept on a stack:
/// each nested search looks for `)` and counts its own `MAX_LOOP`.
fn index_bracketed(string: &[u16], search: &[u16], position: usize, meter: &Meter) -> R<Option<usize>> {
    let mut frames: Vec<(usize, usize)> = vec![(position, MAX_LOOP)];
    loop {
        let depth = frames.len() - 1;
        let (start, _) = frames[depth];
        let targets: &[u16] = if depth == 0 { search } else { &[0x29] };
        let found = string.get(start..).and_then(|rest| {
            rest.iter().position(|unit| targets.contains(unit) || matches!(*unit, 0x28 | DOUBLE_QUOTE | SINGLE_QUOTE | BACKSLASH))
        });
        let Some(found) = found.map(|index| index + start) else {
            meter.work(string.len().saturating_sub(start))?;
            return Ok(None);
        };
        meter.work(found + 1 - start)?;
        let next = match string[found] {
            BACKSLASH => found + 2,
            0x28 => {
                meter.alloc(16)?;
                frames.push((found + 1, MAX_LOOP));
                continue;
            }
            quote @ (DOUBLE_QUOTE | SINGLE_QUOTE) => match index_non_escaped(string, quote, found + 1, meter)? {
                Some(end) => end + 1,
                None => return Ok(None),
            },
            _ => {
                if depth == 0 { return Ok(Some(found)); }
                frames.pop();
                found + 1
            }
        };
        let frame = frames.last_mut().expect("a search frame");
        frame.0 = next;
        frame.1 -= 1;
        if frame.1 == 0 { return Err(css_error("Too many escaping")); }
    }
}

/// `splitWithBracketAndQuoteSupport(string, search)`.
fn split_bracketed(string: &[u16], search: &[u16], meter: &Meter) -> R<Vec<Units>> {
    let mut result = Vec::new();
    let mut position = 0;
    while position < string.len() {
        match index_bracketed(string, search, position, meter)? {
            None => {
                result.push(string[position..].to_vec());
                return Ok(result);
            }
            Some(index) => {
                result.push(string[position..index].to_vec());
                position = index + 1;
            }
        }
    }
    Ok(result)
}

/// `.replace(commentRegex, '')` with `commentRegex = /\/\*[^]*?(?:\*\/|$)/g`, which does not look again at the text
/// a removal joins.
fn remove_comments(text: &[u16]) -> Units {
    let mut out = Units::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        if text[at] == 0x2f && text.get(at + 1) == Some(&0x2a) {
            at = find_units(text, &[0x2a, 0x2f], at + 2).map_or(text.len(), |end| end + 2);
            continue;
        }
        out.push(text[at]);
        at += 1;
    }
    out
}

/// The node types of the library's AST that compress printing and `decodeStyleRule` tell apart.
enum Item {
    Rule { selectors: Vec<Units>, declarations: Vec<Item> },
    Declaration { property: Units, value: Units },
    Comment,
    /// `@media`, `@supports` and `@container` with their prelude, printed as `@name prelude{…}`.
    Conditional { name: &'static str, prelude: Units, rules: Vec<Item> },
    Document { vendor: Units, document: Units, rules: Vec<Item> },
    Host { rules: Vec<Item> },
    Layer { layer: Units, rules: Option<Vec<Item>> },
    StartingStyle { rules: Vec<Item> },
    Scope { scope: Units, rules: Vec<Item> },
    FontFeatureValues { family: Units, rules: Vec<Item> },
    Keyframes { vendor: Units, name: Units, frames: Vec<Item> },
    Keyframe { values: Vec<Units>, declarations: Vec<Item> },
    Page { selectors: Vec<Units>, declarations: Vec<Item> },
    /// `@font-face`, `@view-transition`, a page margin box, `@property`, `@counter-style` and `@position-try`: a
    /// prefix such as `@font-face` or `@property --x` before a declaration block.
    Declarations { prefix: Units, declarations: Vec<Item> },
    CustomMedia { name: Units, media: Units },
    /// `@import`, `@charset` and `@namespace`.
    Statement { name: &'static str, value: Units },
    Generic { name: Units, prelude: Units, rules: Option<Vec<Item>> },
}

/// The outcome of `_compileAtRule`'s expression from each position to the end of the CSS, computed once from the
/// right: `looped[p]` is where the terminator starts when the repeated group has matched at least once and stands at
/// `p`, `double[p]` and `single[p]` the same from inside a quoted alternative whose next unit is at `p`. Each is the
/// first success of the backtracking order, or `NONE`.
struct StatementTable { looped: Vec<u32>, double: Vec<u32>, single: Vec<u32> }

impl StatementTable {
    fn build(src: &[u16], meter: &Meter) -> R<Self> {
        let n = src.len();
        meter.alloc(12 * (n + 2))?;
        meter.work(n)?;
        let mut table = Self { looped: vec![NONE; n + 2], double: vec![NONE; n + 2], single: vec![NONE; n + 2] };
        table.looped[n] = n as u32;
        for p in (0..n).rev() {
            let unit = src[p];
            table.double[p] = table.quoted(src, p, DOUBLE_QUOTE, &table.double);
            table.single[p] = table.quoted(src, p, SINGLE_QUOTE, &table.single);
            let iteration = table.iteration(src, p);
            table.looped[p] = if iteration != NONE { iteration } else if unit == SEMICOLON { p as u32 } else { NONE };
        }
        Ok(table)
    }

    /// `"(?:\\"|[^"])*?"` from inside the quotes: the closing quote first, then an escaped quote, then any other unit.
    fn quoted(&self, src: &[u16], p: usize, quote: u16, inside: &[u32]) -> u32 {
        let unit = src[p];
        if unit == quote { return self.looped[p + 1]; }
        if unit == BACKSLASH && src.get(p + 1) == Some(&quote) {
            return if inside[p + 2] != NONE { inside[p + 2] } else { inside[p + 1] };
        }
        inside[p + 1]
    }

    /// One more repetition of `(?::?[^;'"]|"…"|'…')` at `p`, then the rest of the expression.
    fn iteration(&self, src: &[u16], p: usize) -> u32 {
        let Some(&unit) = src.get(p) else { return NONE };
        match unit {
            SEMICOLON => NONE,
            DOUBLE_QUOTE => self.double[p + 1],
            SINGLE_QUOTE => self.single[p + 1],
            _ => {
                let pair = unit == 0x3a && src.get(p + 1).is_some_and(|&next| !matches!(next, SEMICOLON | DOUBLE_QUOTE | SINGLE_QUOTE));
                if pair && self.looped[p + 2] != NONE { self.looped[p + 2] } else { self.looped[p + 1] }
            }
        }
    }
}

struct Parser<'a, 'b> {
    src: &'a [u16],
    pos: usize,
    line: usize,
    column: usize,
    depth: usize,
    statements: Option<StatementTable>,
    meter: &'a Meter<'b>,
}

impl<'a, 'b> Parser<'a, 'b> {
    fn cur(&self) -> Option<u16> { self.src.get(self.pos).copied() }
    fn at_end(&self) -> bool { self.pos >= self.src.len() }

    /// `processMatch` over the next `length` units: `updatePosition`, then the slice.
    fn consume(&mut self, length: usize) -> R<()> {
        let chunk = &self.src[self.pos..self.pos + length];
        match chunk.iter().rposition(|&unit| unit == 0x0a) {
            Some(last) => {
                self.line += chunk.iter().filter(|&&unit| unit == 0x0a).count();
                self.column = length - last;
            }
            None => self.column += length,
        }
        self.pos += length;
        self.meter.work(length)?;
        Ok(())
    }

    /// `whitespace()`: `/^\s*/`.
    fn ws(&mut self) -> R<()> { self.consume(count(self.src, self.pos, is_js_space)) }

    /// `CssParseError(filename, msg, lineno, column)` with the empty file name.
    fn error(&self, reason: &[u16]) -> Fail {
        let mut text = s(&format!("Error: :{}:{}: ", self.line, self.column));
        text.extend_from_slice(reason);
        Fail::Css(text)
    }

    fn fail(&self, reason: &str) -> Fail { self.error(&s(reason)) }

    /// A copy of `units` the sheet keeps until it is printed, charged as owned memory.
    fn keep(&self, units: &[u16]) -> R<Units> {
        self.meter.alloc(2 * units.len() + UNITS_BYTES)?;
        Ok(units.to_vec())
    }

    fn enter(&mut self) -> R<()> {
        self.depth += 1;
        if self.depth > MAX_CSS_DEPTH {
            return Err(css_error(&format!("CSS nesting depth exceeds the maximum of {MAX_CSS_DEPTH}.")));
        }
        self.meter.alloc(64)?;
        Ok(())
    }

    fn open(&mut self) -> R<bool> {
        if self.cur() != Some(OPEN_BRACE) { return Ok(false); }
        self.consume(1)?;
        self.ws()?;
        Ok(true)
    }

    fn close(&mut self) -> R<bool> {
        if self.cur() != Some(CLOSE_BRACE) { return Ok(false); }
        self.consume(1)?;
        Ok(true)
    }

    fn stylesheet(&mut self) -> R<Vec<Item>> {
        let mut rules = Vec::new();
        self.ws()?;
        self.comments(&mut rules)?;
        while !self.at_end() {
            if self.cur() == Some(CLOSE_BRACE) { break; }
            let node = match self.at_rule()? {
                Some(node) => node,
                None => self.rule()?,
            };
            rules.push(node);
            self.comments(&mut rules)?;
        }
        Ok(rules)
    }

    fn comments(&mut self, out: &mut Vec<Item>) -> R<()> {
        while let Some(comment) = self.comment()? { out.push(comment); }
        Ok(())
    }

    fn comment(&mut self) -> R<Option<Item>> {
        if self.cur() != Some(0x2f) || self.src.get(self.pos + 1) != Some(&0x2a) { return Ok(None); }
        let Some(end) = find_units(self.src, &[0x2a, 0x2f], self.pos + 2) else { return Err(self.fail("End of comment missing")) };
        self.consume(end + 2 - self.pos)?;
        self.ws()?;
        self.meter.alloc(ITEM_BYTES)?;
        Ok(Some(Item::Comment))
    }

    fn selector(&mut self) -> R<Option<Vec<Units>>> {
        let rest = &self.src[self.pos..];
        let brace = match index_bracketed(rest, &[OPEN_BRACE], 0, self.meter)? {
            None | Some(0) => return Ok(None),
            Some(brace) => brace,
        };
        let text = &rest[..brace];
        self.consume(brace)?;
        let cleaned = remove_comments(js_trim(text));
        let pieces = split_bracketed(&cleaned, &[0x2c], self.meter)?;
        self.meter.alloc(2 * cleaned.len() + 24 * pieces.len())?;
        Ok(Some(pieces.iter().map(|piece| js_trim(piece).to_vec()).collect()))
    }

    fn declaration(&mut self) -> R<Option<Item>> {
        let src = self.src;
        let start = self.pos;
        let run = count(src, start, |unit| is_word(unit) || matches!(unit, 0x2d | 0x23 | 0x2f | 0x2a | BACKSLASH));
        if run == 0 { return Ok(None); }
        let mut end = start + run;
        if src.get(end) == Some(&0x5b) {
            let inner = count(src, end + 1, |unit| matches!(unit, 0x30..=0x39 | 0x61..=0x7a | 0x5f | 0x2d));
            if inner > 0 && src.get(end + 1 + inner) == Some(&0x5d) { end += inner + 2; }
        }
        let property = remove_comments(&src[start..end]);
        self.consume(end - start)?;
        self.ws()?;
        if self.cur() != Some(0x3a) { return Err(self.fail("property missing ':'")); }
        self.consume(1)?;
        self.ws()?;
        let rest = &src[self.pos..];
        let mut value = Units::new();
        if let Some(end) = index_bracketed(rest, &[SEMICOLON, CLOSE_BRACE], 0, self.meter)? {
            value = remove_comments(js_trim(&rest[..end]));
            self.consume(end)?;
        }
        self.meter.alloc(2 * (property.len() + value.len()) + 64)?;
        self.ws()?;
        self.consume(count(src, self.pos, |unit| unit == SEMICOLON || is_js_space(unit)))?;
        Ok(Some(Item::Declaration { property, value }))
    }

    /// `declarations()`, the block of a keyframe.
    fn declarations(&mut self) -> R<Vec<Item>> {
        if !self.open()? { return Err(self.fail("missing '{'")); }
        let mut declarations = Vec::new();
        self.comments(&mut declarations)?;
        while let Some(declaration) = self.declaration()? {
            declarations.push(declaration);
            self.comments(&mut declarations)?;
        }
        if !self.close()? { return Err(self.fail("missing '}'")); }
        Ok(declarations)
    }

    /// The declaration block of `@font-face` and the other declaration-only at-rules, which name themselves in
    /// their errors.
    fn named_declarations(&mut self, name: &[u16]) -> R<Vec<Item>> {
        if !self.open()? { return Err(self.error(&[name, &s(" missing '{'")].concat())); }
        let mut declarations = Vec::new();
        self.comments(&mut declarations)?;
        while let Some(declaration) = self.declaration()? {
            declarations.push(declaration);
            self.comments(&mut declarations)?;
        }
        if !self.close()? { return Err(self.error(&[name, &s(" missing '}'")].concat())); }
        Ok(declarations)
    }

    fn looks_like_nested_rule(&mut self) -> R<bool> {
        let rest = &self.src[self.pos..];
        let Some(brace) = index_bracketed(rest, &[OPEN_BRACE], 0, self.meter)? else { return Ok(false) };
        let semicolon = index_bracketed(rest, &[SEMICOLON], 0, self.meter)?;
        let close = index_bracketed(rest, &[CLOSE_BRACE], 0, self.meter)?;
        Ok(!semicolon.is_some_and(|index| index < brace) && !close.is_some_and(|index| index < brace))
    }

    /// The loop `ruleBody` and `rulesOrDeclarations` share.
    fn block_items(&mut self, items: &mut Vec<Item>) -> R<()> {
        while !self.at_end() && self.cur() != Some(CLOSE_BRACE) {
            if self.cur() == Some(0x40) {
                if let Some(rule) = self.at_rule()? {
                    items.push(rule);
                    self.comments(items)?;
                    continue;
                }
            }
            if self.looks_like_nested_rule()? {
                let rule = self.rule()?;
                items.push(rule);
                self.comments(items)?;
                continue;
            }
            if let Some(declaration) = self.declaration()? {
                items.push(declaration);
                self.comments(items)?;
                continue;
            }
            break;
        }
        Ok(())
    }

    fn rule_body(&mut self) -> R<Vec<Item>> {
        if !self.open()? { return Err(self.fail("missing '{'")); }
        let mut items = Vec::new();
        self.comments(&mut items)?;
        self.block_items(&mut items)?;
        if !self.close()? { return Err(self.fail("missing '}'")); }
        Ok(items)
    }

    fn rules_or_declarations(&mut self) -> R<Vec<Item>> {
        let mut items = Vec::new();
        self.ws()?;
        self.comments(&mut items)?;
        self.block_items(&mut items)?;
        Ok(items)
    }

    /// The block of an at-rule that holds rules: `{`, the rules, `}`, each failure naming `label`.
    fn rules_block(&mut self, label: &[u16]) -> R<Vec<Item>> {
        if !self.open()? { return Err(self.error(&[label, &s(" missing '{'")].concat())); }
        let rules = self.rules_or_declarations()?;
        if !self.close()? { return Err(self.error(&[label, &s(" missing '}'")].concat())); }
        Ok(rules)
    }

    fn rule(&mut self) -> R<Item> {
        self.enter()?;
        let Some(selectors) = self.selector()? else { return Err(self.fail("selector missing")) };
        let mut ignored = Vec::new();
        self.comments(&mut ignored)?;
        let declarations = self.rule_body()?;
        self.ws()?;
        self.depth -= 1;
        Ok(Item::Rule { selectors, declarations })
    }

    /// `atRule()`: the first of the at-rule parsers, in the library's order, that matches. They run from a table so
    /// the frame that every nested block passes through holds a single result.
    fn at_rule(&mut self) -> R<Option<Item>> {
        if self.cur() != Some(0x40) { return Ok(None); }
        self.enter()?;
        let parsers: [fn(&mut Self) -> R<Option<Item>>; 22] = [
            Self::at_keyframes,
            |parser| parser.at_conditional("media"),
            Self::at_custom_media,
            |parser| parser.at_conditional("supports"),
            |parser| parser.at_statement("import"),
            |parser| parser.at_statement("charset"),
            |parser| parser.at_statement("namespace"),
            Self::at_document,
            Self::at_page,
            Self::at_host,
            |parser| parser.at_simple_declarations("@font-face"),
            Self::at_font_feature_values,
            |parser| parser.at_conditional("container"),
            Self::at_starting_style,
            Self::at_layer,
            |parser| parser.at_named_declarations("@property", true),
            |parser| parser.at_named_declarations("@counter-style", false),
            Self::at_scope,
            |parser| parser.at_simple_declarations("@view-transition"),
            |parser| parser.at_named_declarations("@position-try", true),
            Self::at_page_margin_box,
            Self::at_generic,
        ];
        let mut found = None;
        for parse in parsers {
            found = parse(self)?;
            if found.is_some() { break; }
        }
        self.depth -= 1;
        Ok(found)
    }

    /// ` *([^{]+)` (or `[^{;@]+` for `@layer`) after `after`: the group's span, giving one space back to the group
    /// when nothing else would fill it.
    fn space_prelude(&self, after: usize, stop: impl Fn(u16) -> bool) -> Option<(usize, usize)> {
        let spaces = count(self.src, after, |unit| unit == 0x20);
        let group = after + spaces;
        match self.src.get(group) {
            Some(&unit) if !stop(unit) => Some((group, group + count(self.src, group, |unit| !stop(unit)))),
            _ if spaces >= 1 => Some((group - 1, group)),
            _ => None,
        }
    }

    /// `/^@([-\w]+)?keyframes\s*/`, the vendor being the longest prefix that leaves `keyframes` after it.
    fn at_keyframes(&mut self) -> R<Option<Item>> {
        let src = self.src;
        let at = self.pos;
        let run = count(src, at + 1, is_word_or_dash);
        let mut vendor = Units::new();
        let mut end = None;
        for length in (1..=run).rev() {
            if starts(src, at + 1 + length, "keyframes") {
                vendor = self.keep(&src[at + 1..at + 1 + length])?;
                end = Some(at + 1 + length + 9);
                break;
            }
        }
        if end.is_none() && starts(src, at + 1, "keyframes") { end = Some(at + 10); }
        let Some(end) = end else { return Ok(None) };
        self.consume(end - at)?;
        self.ws()?;
        let name_length = count(src, self.pos, is_word_or_dash);
        if name_length == 0 { return Err(self.fail("@keyframes missing name")); }
        let name = self.keep(&src[self.pos..self.pos + name_length])?;
        self.consume(name_length)?;
        self.ws()?;
        if !self.open()? { return Err(self.fail("@keyframes missing '{'")); }
        let mut frames = Vec::new();
        self.comments(&mut frames)?;
        while let Some(frame) = self.keyframe()? {
            frames.push(frame);
            self.comments(&mut frames)?;
        }
        if !self.close()? { return Err(self.fail("@keyframes missing '}'")); }
        self.ws()?;
        Ok(Some(Item::Keyframes { vendor, name, frames }))
    }

    /// `/^((\d+\.\d+|\.\d+|\d+)%?|[a-z]+)\s*/`: the length of the value and of the whole match.
    fn keyframe_value(&self) -> Option<(usize, usize)> {
        let src = self.src;
        let at = self.pos;
        let digit = |unit: u16| (0x30..=0x39).contains(&unit);
        let mut value = 0;
        let integer = count(src, at, digit);
        if integer > 0 {
            value = integer;
            if src.get(at + integer) == Some(&0x2e) {
                let fraction = count(src, at + integer + 1, digit);
                if fraction > 0 { value = integer + 1 + fraction; }
            }
        } else if src.get(at) == Some(&0x2e) {
            let fraction = count(src, at + 1, digit);
            if fraction > 0 { value = 1 + fraction; }
        }
        if value > 0 {
            if src.get(at + value) == Some(&0x25) { value += 1; }
        } else {
            value = count(src, at, |unit| (0x61..=0x7a).contains(&unit));
            if value == 0 { return None; }
        }
        Some((value, value + count(src, at + value, is_js_space)))
    }

    fn keyframe(&mut self) -> R<Option<Item>> {
        let mut values = Vec::new();
        while let Some((value, length)) = self.keyframe_value() {
            values.push(self.keep(&self.src[self.pos..self.pos + value])?);
            self.consume(length)?;
            if self.cur() == Some(0x2c) {
                self.consume(1)?;
                self.ws()?;
            }
        }
        if values.is_empty() { return Ok(None); }
        let declarations = self.declarations()?;
        self.ws()?;
        Ok(Some(Item::Keyframe { values, declarations }))
    }

    /// `@media`, `@supports` and `@container`: `/^@name *([^{]+)/`.
    fn at_conditional(&mut self, name: &'static str) -> R<Option<Item>> {
        if !starts(self.src, self.pos + 1, name) { return Ok(None); }
        let Some((start, end)) = self.space_prelude(self.pos + 1 + name.len(), |unit| unit == OPEN_BRACE) else { return Ok(None) };
        let prelude = self.keep(js_trim(&self.src[start..end]))?;
        self.consume(end - self.pos)?;
        let rules = self.rules_block(&s(&format!("@{name}")))?;
        self.ws()?;
        Ok(Some(Item::Conditional { name, prelude, rules }))
    }

    /// `/^@custom-media\s+(--\S+)\s+([^{;\s][^{;]*);/`.
    fn at_custom_media(&mut self) -> R<Option<Item>> {
        let src = self.src;
        if !starts(src, self.pos + 1, "custom-media") { return Ok(None); }
        let after = self.pos + 13;
        let gap = count(src, after, is_js_space);
        let name = after + gap;
        if gap == 0 || !starts(src, name, "--") { return Ok(None); }
        let tail = count(src, name + 2, |unit| !is_js_space(unit));
        let gap = count(src, name + 2 + tail, is_js_space);
        let media = name + 2 + tail + gap;
        if tail == 0 || gap == 0 || media >= src.len() || matches!(src[media], OPEN_BRACE | SEMICOLON) { return Ok(None); }
        let end = media + 1 + count(src, media + 1, |unit| unit != OPEN_BRACE && unit != SEMICOLON);
        if src.get(end) != Some(&SEMICOLON) { return Ok(None); }
        let item = Item::CustomMedia { name: self.keep(js_trim(&src[name..name + 2 + tail]))?, media: self.keep(js_trim(&src[media..end]))? };
        self.consume(end + 1 - self.pos)?;
        self.ws()?;
        Ok(Some(item))
    }

    /// `_compileAtRule(name)`: `/^@name\s*((?::?[^;'"]|"(?:\\"|[^"])*?"|'(?:\\'|[^'])*?')+)(?:;|$)/`.
    fn at_statement(&mut self, name: &'static str) -> R<Option<Item>> {
        let src = self.src;
        if !starts(src, self.pos + 1, name) { return Ok(None); }
        let after = self.pos + 1 + name.len();
        let group = after + count(src, after, is_js_space);
        if self.statements.is_none() { self.statements = Some(StatementTable::build(src, self.meter)?); }
        let table = self.statements.as_ref().expect("the statement table");
        let first = table.iteration(src, group);
        let (start, end) = if first != NONE {
            (group, first as usize)
        } else if group > after && (group == src.len() || src[group] == SEMICOLON) {
            (group - 1, group)
        } else {
            return Ok(None);
        };
        let value = self.keep(js_trim(&src[start..end]))?;
        let matched = if end < src.len() { end + 1 } else { end };
        self.consume(matched - self.pos)?;
        self.ws()?;
        Ok(Some(Item::Statement { name, value }))
    }

    /// `/^@([-\w]+)?document *([^{]+)/`.
    fn at_document(&mut self) -> R<Option<Item>> {
        let src = self.src;
        let at = self.pos;
        let run = count(src, at + 1, is_word_or_dash);
        let mut found = None;
        for length in (1..=run).rev() {
            if !starts(src, at + 1 + length, "document") { continue; }
            if let Some(group) = self.space_prelude(at + 1 + length + 8, |unit| unit == OPEN_BRACE) {
                found = Some((src[at + 1..at + 1 + length].to_vec(), group));
                break;
            }
        }
        if found.is_none() && starts(src, at + 1, "document") {
            found = self.space_prelude(at + 9, |unit| unit == OPEN_BRACE).map(|group| (Units::new(), group));
        }
        let Some((vendor, (start, end))) = found else { return Ok(None) };
        let vendor = self.keep(js_trim(&vendor))?;
        let document = self.keep(js_trim(&src[start..end]))?;
        self.consume(end - at)?;
        let rules = self.rules_block(&s("@document"))?;
        self.ws()?;
        Ok(Some(Item::Document { vendor, document, rules }))
    }

    fn at_page(&mut self) -> R<Option<Item>> {
        if !starts(self.src, self.pos + 1, "page") { return Ok(None); }
        self.consume(5 + count(self.src, self.pos + 5, |unit| unit == 0x20))?;
        let selectors = self.selector()?.unwrap_or_default();
        if !self.open()? { return Err(self.fail("@page missing '{'")); }
        let mut declarations = Vec::new();
        self.comments(&mut declarations)?;
        while !self.at_end() && self.cur() != Some(CLOSE_BRACE) {
            if self.cur() == Some(0x40) {
                if let Some(rule) = self.at_rule()? {
                    declarations.push(rule);
                    self.comments(&mut declarations)?;
                    continue;
                }
            }
            if let Some(declaration) = self.declaration()? {
                declarations.push(declaration);
                self.comments(&mut declarations)?;
                continue;
            }
            break;
        }
        if !self.close()? { return Err(self.fail("@page missing '}'")); }
        self.ws()?;
        Ok(Some(Item::Page { selectors, declarations }))
    }

    fn at_host(&mut self) -> R<Option<Item>> {
        if !starts(self.src, self.pos + 1, "host") { return Ok(None); }
        self.consume(5)?;
        self.ws()?;
        let rules = self.rules_block(&s("@host"))?;
        self.ws()?;
        Ok(Some(Item::Host { rules }))
    }

    /// `@font-face` and `@view-transition`: `/^@name\s*/` and a declaration block.
    fn at_simple_declarations(&mut self, prefix: &'static str) -> R<Option<Item>> {
        if !starts(self.src, self.pos, prefix) { return Ok(None); }
        self.consume(prefix.len())?;
        self.ws()?;
        let label = self.keep(&s(prefix))?;
        let declarations = self.named_declarations(&label)?;
        self.ws()?;
        Ok(Some(Item::Declarations { prefix: label, declarations }))
    }

    /// `@property` and `@position-try` (`/^@name\s+(--[-\w]+)\s*/`), `@counter-style` (`/^@name\s+([-\w]+)\s*/`).
    fn at_named_declarations(&mut self, prefix: &'static str, dashed: bool) -> R<Option<Item>> {
        let src = self.src;
        if !starts(src, self.pos, prefix) { return Ok(None); }
        let after = self.pos + prefix.len();
        let gap = count(src, after, is_js_space);
        let name = after + gap;
        let head = if dashed { 2 } else { 0 };
        if gap == 0 || (dashed && !starts(src, name, "--")) { return Ok(None); }
        let run = count(src, name + head, is_word_or_dash);
        if run == 0 { return Ok(None); }
        let prefix_text = self.keep(&[&s(prefix)[..], &s(" "), &src[name..name + head + run]].concat())?;
        self.consume(name + head + run - self.pos)?;
        self.ws()?;
        let declarations = self.named_declarations(&s(prefix))?;
        self.ws()?;
        Ok(Some(Item::Declarations { prefix: prefix_text, declarations }))
    }

    /// `/^@font-feature-values\s+([^{]+)/`.
    fn at_font_feature_values(&mut self) -> R<Option<Item>> {
        let src = self.src;
        if !starts(src, self.pos + 1, "font-feature-values") { return Ok(None); }
        let after = self.pos + 20;
        let gap = count(src, after, is_js_space);
        let group = after + gap;
        let (start, end) = match src.get(group) {
            _ if gap == 0 => return Ok(None),
            Some(&unit) if unit != OPEN_BRACE => (group, group + count(src, group, |unit| unit != OPEN_BRACE)),
            _ if gap >= 2 => (group - 1, group),
            _ => return Ok(None),
        };
        let family = self.keep(js_trim(&src[start..end]))?;
        self.consume(end - self.pos)?;
        let rules = self.rules_block(&s("@font-feature-values"))?;
        self.ws()?;
        Ok(Some(Item::FontFeatureValues { family, rules }))
    }

    fn at_starting_style(&mut self) -> R<Option<Item>> {
        if !starts(self.src, self.pos + 1, "starting-style") { return Ok(None); }
        self.consume(15)?;
        self.ws()?;
        let rules = self.rules_block(&s("@starting-style"))?;
        self.ws()?;
        Ok(Some(Item::StartingStyle { rules }))
    }

    /// `/^@layer *([^{;@]+)/`, a statement when no block follows.
    fn at_layer(&mut self) -> R<Option<Item>> {
        if !starts(self.src, self.pos + 1, "layer") { return Ok(None); }
        let Some((start, end)) = self.space_prelude(self.pos + 6, |unit| matches!(unit, OPEN_BRACE | SEMICOLON | 0x40)) else { return Ok(None) };
        let layer = self.keep(js_trim(&self.src[start..end]))?;
        self.consume(end - self.pos)?;
        if !self.open()? {
            self.consume(count(self.src, self.pos, |unit| unit == SEMICOLON || is_js_space(unit)))?;
            self.ws()?;
            return Ok(Some(Item::Layer { layer, rules: None }));
        }
        let rules = self.rules_or_declarations()?;
        if !self.close()? { return Err(self.fail("@layer missing '}'")); }
        self.ws()?;
        Ok(Some(Item::Layer { layer, rules: Some(rules) }))
    }

    /// `/^@scope\s*([^{]*)/`.
    fn at_scope(&mut self) -> R<Option<Item>> {
        let src = self.src;
        if !starts(src, self.pos + 1, "scope") { return Ok(None); }
        let after = self.pos + 6;
        let start = after + count(src, after, is_js_space);
        let end = start + count(src, start, |unit| unit != OPEN_BRACE);
        let scope = self.keep(js_trim(&src[start..end]))?;
        self.consume(end - self.pos)?;
        let rules = self.rules_block(&s("@scope"))?;
        self.ws()?;
        Ok(Some(Item::Scope { scope, rules }))
    }

    /// `/^@(top-left-corner|…|right-bottom)(?![\w-])\s*/`: the name must be the whole `[\w-]` run.
    fn at_page_margin_box(&mut self) -> R<Option<Item>> {
        const NAMES: [&str; 16] = [
            "top-left-corner", "top-left", "top-center", "top-right", "top-right-corner", "bottom-left-corner", "bottom-left", "bottom-center",
            "bottom-right", "bottom-right-corner", "left-top", "left-middle", "left-bottom", "right-top", "right-middle", "right-bottom",
        ];
        let run = count(self.src, self.pos + 1, is_word_or_dash);
        let name = &self.src[self.pos + 1..self.pos + 1 + run];
        if !NAMES.iter().any(|candidate| s(candidate) == name) { return Ok(None); }
        let label = self.keep(&[&s("@")[..], name].concat())?;
        self.consume(1 + run)?;
        self.ws()?;
        let declarations = self.named_declarations(&label)?;
        self.ws()?;
        Ok(Some(Item::Declarations { prefix: label, declarations }))
    }

    fn at_generic(&mut self) -> R<Option<Item>> {
        let run = count(self.src, self.pos + 1, is_word_or_dash);
        if run == 0 { return Ok(None); }
        let name = self.keep(&self.src[self.pos + 1..self.pos + 1 + run])?;
        self.consume(1 + run)?;
        self.ws()?;
        let rest = &self.src[self.pos..];
        let mut prelude = Units::new();
        if let Some(end) = index_bracketed(rest, &[OPEN_BRACE, SEMICOLON], 0, self.meter)?.filter(|&end| end > 0) {
            prelude = self.keep(js_trim(&rest[..end]))?;
            self.consume(end)?;
        }
        if self.open()? {
            let rules = self.rules_or_declarations()?;
            if !self.close()? { return Err(self.error(&[s("@"), name, s(" missing '}'")].concat())); }
            self.ws()?;
            return Ok(Some(Item::Generic { name, prelude, rules: Some(rules) }));
        }
        self.consume(count(self.src, self.pos, |unit| unit == SEMICOLON || is_js_space(unit)))?;
        self.ws()?;
        Ok(Some(Item::Generic { name, prelude, rules: None }))
    }
}

/// The selector `decodeStyleRule` writes for one selector of a scoped rule.
fn scoped_selector(selector: &[u16], meter: &Meter) -> R<Units> {
    let scoped = scope_selector(selector, meter)?;
    Ok([&s(".chattext ")[..], &scoped].concat())
}

fn join(parts: &[Units], separator: &[u16], out: &mut Units) {
    for (index, part) in parts.iter().enumerate() {
        if index > 0 { out.extend_from_slice(separator); }
        out.extend_from_slice(part);
    }
}

/// `decodeStyleRule` and the compress printer of `Compiler` together. `scoped` holds at the top level and inside the
/// rule lists `decodeStyleRule` descends into (`@media`, `@supports`, `@document`, `@host`, `@container`).
fn print_items(items: &[Item], scoped: bool, meter: &Meter, out: &mut Units) -> R<()> {
    for item in items { print_item(item, scoped, meter, out)?; }
    Ok(())
}

fn block(items: &[Item], scoped: bool, meter: &Meter, out: &mut Units) -> R<()> {
    out.push(OPEN_BRACE);
    print_items(items, scoped, meter, out)?;
    out.push(CLOSE_BRACE);
    Ok(())
}

fn print_item(item: &Item, scoped: bool, meter: &Meter, out: &mut Units) -> R<()> {
    meter.work(1)?;
    match item {
        Item::Rule { selectors, declarations } => {
            let mut printed = Vec::with_capacity(selectors.len());
            for selector in selectors {
                let selector = if scoped && !selector.is_empty() { scoped_selector(selector, meter)? } else { selector.clone() };
                meter.alloc(2 * selector.len() + UNITS_BYTES)?;
                printed.push(selector);
            }
            if declarations.is_empty() { return Ok(()); }
            join(&printed, &[0x2c], out);
            block(declarations, false, meter, out)?;
        }
        Item::Declaration { property, value } => {
            out.extend_from_slice(property);
            out.push(0x3a);
            out.extend_from_slice(value);
            out.push(SEMICOLON);
        }
        Item::Comment => {}
        Item::Conditional { name, prelude, rules } => {
            out.extend(s(&format!("@{name} ")));
            out.extend_from_slice(prelude);
            block(rules, scoped, meter, out)?;
        }
        Item::Document { vendor, document, rules } => {
            out.push(0x40);
            out.extend_from_slice(vendor);
            out.extend(s("document "));
            out.extend_from_slice(document);
            block(rules, scoped, meter, out)?;
        }
        Item::Host { rules } => {
            out.extend(s("@host"));
            block(rules, scoped, meter, out)?;
        }
        Item::Layer { layer, rules } => {
            out.extend(s("@layer "));
            out.extend_from_slice(layer);
            match rules {
                Some(rules) => block(rules, false, meter, out)?,
                None => out.push(SEMICOLON),
            }
        }
        Item::StartingStyle { rules } => {
            out.extend(s("@starting-style"));
            block(rules, false, meter, out)?;
        }
        Item::Scope { scope, rules } => {
            out.extend(s("@scope"));
            if !scope.is_empty() {
                out.push(0x20);
                out.extend_from_slice(scope);
            }
            block(rules, false, meter, out)?;
        }
        Item::FontFeatureValues { family, rules } => {
            out.extend(s("@font-feature-values "));
            out.extend_from_slice(family);
            block(rules, false, meter, out)?;
        }
        Item::Keyframes { vendor, name, frames } => {
            out.push(0x40);
            out.extend_from_slice(vendor);
            out.extend(s("keyframes "));
            out.extend_from_slice(name);
            block(frames, false, meter, out)?;
        }
        Item::Keyframe { values, declarations } => {
            join(values, &[0x2c], out);
            block(declarations, false, meter, out)?;
        }
        Item::Page { selectors, declarations } => {
            out.extend(s("@page "));
            join(selectors, &[0x2c, 0x20], out);
            block(declarations, false, meter, out)?;
        }
        Item::Declarations { prefix, declarations } => {
            out.extend_from_slice(prefix);
            block(declarations, false, meter, out)?;
        }
        Item::CustomMedia { name, media } => {
            out.extend(s("@custom-media "));
            out.extend_from_slice(name);
            out.push(0x20);
            out.extend_from_slice(media);
            out.push(SEMICOLON);
        }
        Item::Statement { name, value } => {
            out.extend(s(&format!("@{name} ")));
            if scoped && *name == "import" && crate::utils::starts_with(value, "data:") {
                out.extend(s("data:,"));
            } else {
                out.extend_from_slice(value);
            }
            out.push(SEMICOLON);
        }
        Item::Generic { name, prelude, rules } => {
            out.push(0x40);
            out.extend_from_slice(name);
            if !prelude.is_empty() {
                out.push(0x20);
                out.extend_from_slice(prelude);
            }
            match rules {
                Some(rules) => block(rules, false, meter, out)?,
                None => out.push(SEMICOLON),
            }
        }
    }
    Ok(())
}

/// The scoped CSS `decodeStyleContent` returns for `text` (the decoded style after CBS), or the text `${error}`
/// gives for the error it catches.
pub(crate) fn scope_css(text: &[u16], meter: &Meter) -> Result<Result<Units, Units>, RenderError> {
    let scoped = (|| {
        meter.alloc(2 * text.len())?;
        let mut parser = Parser { src: text, pos: 0, line: 1, column: 1, depth: 0, statements: None, meter };
        let rules = parser.stylesheet()?;
        let mut out = Units::with_capacity(text.len());
        print_items(&rules, true, meter, &mut out)?;
        meter.alloc(2 * out.len())?;
        Ok(out)
    })();
    match scoped {
        Ok(css) => Ok(Ok(css)),
        Err(Fail::Css(message)) => Ok(Err(message)),
        Err(Fail::Render(error)) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::budget::{Budget, Limits};
    use std::sync::{atomic::AtomicBool, Arc};

    fn scope_owning(css: &str, max_owned_bytes: usize) -> Result<Result<Units, Units>, RenderError> {
        let limits = Limits { max_owned_bytes, max_json_bytes: 1 << 24, max_text_units: 1 << 24, max_values: 1 << 22, max_depth: 128,
            max_work: 1 << 30 };
        let budget = Budget::new(limits, Arc::new(AtomicBool::new(false))).expect("limits");
        let meter = Meter::new(&budget);
        scope_css(&s(css), &meter)
    }

    fn scope(css: &str) -> Result<Units, Units> { scope_owning(css, 1 << 30).expect("within the budget") }

    /// The library nests one call per block and stops only at the JS stack; the port parses blocks 256 deep and
    /// answers a deeper sheet with its own error. It runs on a thread with the 8 MiB stack of a stage thread.
    #[test]
    fn blocks_nest_to_the_limit_and_fail_past_it() {
        std::thread::Builder::new().stack_size(8 << 20).spawn(|| {
            let nested = |depth: usize, inner: &str| format!("{}{inner}{}", "@media p{".repeat(depth), "}".repeat(depth));
            assert_eq!(scope(&nested(255, "b{x:1}")), Ok(s(&nested(255, ".chattext b{x:1;}"))));
            let limit = s("Error: CSS nesting depth exceeds the maximum of 256.");
            assert_eq!(scope(&nested(256, "b{x:1}")), Err(limit.clone()));
            assert_eq!(scope(&format!("{}{}", ".a{".repeat(10_000), "}".repeat(10_000))), Err(limit));
        }).unwrap().join().unwrap();
    }

    /// Parentheses in a value are searched without recursion, however deep.
    #[test]
    fn deep_parentheses_in_a_value_need_no_recursion() {
        let value = format!("{}{}", "(".repeat(100_000), ")".repeat(100_000));
        assert_eq!(scope(&format!("b{{x:{value}}}")), Ok(s(&format!(".chattext b{{x:{value};}}"))));
    }

    /// The selector parser follows a namespace chain such as `a|a|a` with one call per `|`; the port loops, so a chain
    /// far longer than the JS stack allows scopes on the 8 MiB stack of a stage thread.
    #[test]
    fn namespace_chains_need_no_recursion() {
        std::thread::Builder::new().stack_size(8 << 20).spawn(|| {
            assert_eq!(scope(&format!("{}a{{x:1}}", "a|".repeat(200_000))), Ok(s(".chattext a|a{x:1;}")));
            assert_eq!(scope(&format!("{}*{{x:1}}", "*|".repeat(200_000))), Ok(s(".chattext *|*{x:1;}")));
        }).unwrap().join().unwrap();
    }

    /// The comments a sheet keeps are owned memory: a sheet of comments fails the owned-memory limit that a sheet of
    /// the same length without them meets.
    #[test]
    fn kept_comments_count_against_the_owned_memory_limit() {
        let comments = "/**/".repeat(50_000);
        let plain = format!("b{{x:{}}}", "a".repeat(comments.len() - 5));
        assert_eq!(plain.len(), comments.len());
        let limit = 6 * 2 * comments.len();
        assert!(matches!(scope_owning(&plain, limit), Ok(Ok(_))));
        assert_eq!(scope_owning(&comments, 1 << 30), Ok(Ok(Units::new())));
        assert_eq!(scope_owning(&comments, limit), Err(RenderError::Budget(risunest_ir::Error::Limit("owned-bytes"))));
    }
}
