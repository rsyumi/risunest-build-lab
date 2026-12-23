//! The selector step of `decodeStyleRule` (`src/ts/parser/parser.svelte.ts:1238-1246`): `postcss-selector-parser`
//! 7.1.6 parses one selector, `walkClasses` prefixes `x-risu-` to every class whose value lacks it, and
//! `processSync` prints the tree again. The escapes the class and namespace setters write come from `cssesc` 3.0.0.
//!
//! The printed text follows the library's raw values: a node keeps the text it was parsed from unless a setter
//! rewrites it, so only renamed classes and escaped namespaces change. Where the library reads a property of a
//! missing token and JavaScript throws a `TypeError`, the port fails with its own message instead.

use crate::css::{css_error, Fail};
use crate::meter::Meter;
use crate::utils::{find_unit, find_units, s, Units};

const SPACE: i32 = 32;
const COMMENT: i32 = -1;
const WORD: i32 = -2;
const COMBINATOR: i32 = -3;
const STR: i32 = 39;
const AMPERSAND: i32 = 38;
const ASTERISK: i32 = 42;
const COMMA: i32 = 44;
const COLON: i32 = 58;
const SEMICOLON: i32 = 59;
const OPEN_PAREN: i32 = 40;
const CLOSE_PAREN: i32 = 41;
const OPEN_SQUARE: i32 = 91;
const CLOSE_SQUARE: i32 = 93;
const DOLLAR: i32 = 36;
const CARET: i32 = 94;
const EQUALS: i32 = 61;
const SLASH: i32 = 47;
const BACKSLASH: u16 = 0x5c;
/// `MAX_NESTING_DEPTH` (`util/maxNestingDepth.js`), the parse, walk and print limit `processSync` uses by default.
const MAX_NESTING_DEPTH: usize = 256;

type R<T> = Result<T, Fail>;

#[derive(Clone, Copy)]
struct Token { kind: i32, start: usize, end: usize }

/// `css.charCodeAt(index)`, with a value no token type uses where JS gives `NaN`.
fn at(css: &[u16], index: usize) -> i32 { css.get(index).map_or(i32::MIN, |&unit| unit as i32) }

fn is_hex(code: i32) -> bool { matches!(code, 0x30..=0x39 | 0x41..=0x46 | 0x61..=0x66) }

/// `wordDelimiters` (`tokenize.js`).
fn is_word_delimiter(code: i32) -> bool {
    matches!(code, 32 | 9 | 10 | 13 | 12 | 38 | 42 | 33 | 44 | 58 | 59 | 40 | 41 | 91 | 93 | 39 | 34 | 43 | 124 | 126 | 62 | 61 | 36 | 94 | 47)
}

/// `consumeEscape` (`tokenize.js`): the index of the last unit of the escape at `start`.
fn consume_escape(css: &[u16], start: usize) -> usize {
    let mut next = start;
    let mut code = at(css, next + 1);
    if matches!(code, 9 | 10 | 13 | 12) {
    } else if is_hex(code) {
        let mut digits = 0;
        loop {
            next += 1;
            digits += 1;
            code = at(css, next + 1);
            if !(is_hex(code) && digits < 6) { break; }
        }
        if digits < 6 && code == SPACE { next += 1; }
    } else {
        next += 1;
    }
    next
}

/// `consumeWord` (`tokenize.js`): the index of the last unit of the word at `start`, which an escape at the end of
/// the input can push past the end.
fn consume_word(css: &[u16], start: usize) -> usize {
    let mut next = start;
    loop {
        let code = at(css, next);
        if is_word_delimiter(code) { return next - 1; }
        if code == BACKSLASH as i32 { next = consume_escape(css, next) + 1; } else { next += 1; }
        if next >= css.len() { break; }
    }
    next - 1
}

/// `tokenize` (`tokenize.js`) without the line and column fields, which only feed source positions.
fn tokenize(css: &[u16], meter: &Meter) -> R<Vec<Token>> {
    let length = css.len();
    let mut tokens = Vec::new();
    let mut start = 0;
    while start < length {
        let code = css[start] as i32;
        let (kind, end) = match code {
            32 | 9 | 10 | 13 | 12 => {
                let mut next = start;
                loop {
                    next += 1;
                    if !matches!(at(css, next), 32 | 10 | 9 | 13 | 12) { break; }
                }
                (SPACE, next)
            }
            43 | 62 | 126 | 124 => {
                let mut next = start;
                loop {
                    next += 1;
                    if !matches!(at(css, next), 43 | 62 | 126 | 124) { break; }
                }
                (COMBINATOR, next)
            }
            42 | 38 | 33 | 44 | 61 | 36 | 94 | 91 | 93 | 58 | 59 | 40 | 41 => (code, start + 1),
            39 | 34 => {
                let quote = code as u16;
                let mut next = start;
                loop {
                    let mut escaped = false;
                    next = find_unit(css, quote, next + 1).ok_or_else(|| css_error("Unclosed quote"))?;
                    let mut escape_pos = next;
                    while escape_pos >= 1 && css[escape_pos - 1] == BACKSLASH {
                        escape_pos -= 1;
                        escaped = !escaped;
                    }
                    if !escaped { break; }
                }
                (STR, next + 1)
            }
            _ if code == SLASH && at(css, start + 1) == ASTERISK => {
                let close = find_units(css, &[0x2a, 0x2f], start + 2).ok_or_else(|| css_error("Unclosed comment"))?;
                (COMMENT, close + 2)
            }
            _ if code == SLASH => (SLASH, start + 1),
            _ => (WORD, consume_word(css, start) + 1),
        };
        tokens.push(Token { kind, start, end });
        start = end;
    }
    meter.work(length + tokens.len())?;
    meter.alloc(tokens.len() * std::mem::size_of::<Token>())?;
    Ok(tokens)
}

/// `cssesc(value, { isIdentifier: true })` (`cssesc` 3.0.0).
pub(crate) fn cssesc_identifier(string: &[u16]) -> Units {
    let single_escape = |unit: u16| matches!(unit, 0x20..=0x2c | 0x2e | 0x2f | 0x3a..=0x40 | 0x5b | 0x5d | 0x5e | 0x60 | 0x7b..=0x7e);
    let mut output = Units::with_capacity(string.len());
    let length = string.len();
    let mut counter = 0;
    while counter < length {
        let unit = string[counter];
        counter += 1;
        let mut code_point = unit as u32;
        if !(0x20..=0x7e).contains(&code_point) {
            if (0xd800..=0xdbff).contains(&code_point) && counter < length {
                let extra = string[counter] as u32;
                counter += 1;
                if extra & 0xfc00 == 0xdc00 {
                    code_point = ((code_point & 0x3ff) << 10) + (extra & 0x3ff) + 0x10000;
                } else {
                    counter -= 1;
                }
            }
            output.push(BACKSLASH);
            output.extend(s(&format!("{code_point:X} ")));
        } else if unit == BACKSLASH || single_escape(unit) {
            output.push(BACKSLASH);
            output.push(unit);
        } else {
            output.push(unit);
        }
    }
    if output.first() == Some(&0x2d) && output.get(1).is_some_and(|&unit| unit == 0x2d || (0x30..=0x39).contains(&unit)) {
        output.splice(0..1, [BACKSLASH, 0x2d]);
    } else if let Some(&first) = string.first().filter(|unit| (0x30..=0x39).contains(*unit)) {
        output.splice(0..1, [BACKSLASH, 0x33, first, 0x20]);
    }
    remove_excessive_spaces(&output)
}

/// `output.replace(regexExcessiveSpaces, …)` in `cssesc`: the space after a `\HEX` escape goes unless a hex digit or
/// a space follows it or an odd run of backslashes precedes the escape.
fn remove_excessive_spaces(output: &[u16]) -> Units {
    let upper_hex = |unit: u16| matches!(unit, 0x30..=0x39 | 0x41..=0x46);
    let mut result = Units::with_capacity(output.len());
    let mut at = 0;
    while at < output.len() {
        if output[at] != BACKSLASH {
            result.push(output[at]);
            at += 1;
            continue;
        }
        let start = at;
        let mut end = at;
        while end < output.len() && output[end] == BACKSLASH { end += 1; }
        let last = end - 1;
        let mut digits = 0;
        while digits < 6 && output.get(last + 1 + digits).is_some_and(|&unit| upper_hex(unit)) { digits += 1; }
        let space = last + 1 + digits;
        let matched = digits >= 1
            && output.get(space) == Some(&0x20)
            && !output.get(space + 1).is_some_and(|&unit| unit == 0x20 || (unit as u8 as u16 == unit && (unit as u8).is_ascii_hexdigit()));
        if !matched {
            result.extend_from_slice(&output[start..end]);
            at = end;
            continue;
        }
        let keep = (last - start) % 2 == 1;
        result.extend_from_slice(&output[start..if keep { space + 1 } else { space }]);
        at = space + 1;
    }
    result
}

/// `unesc` (`util/unesc.js`).
pub(crate) fn unesc(string: &[u16]) -> Units {
    if !string.contains(&BACKSLASH) { return string.to_vec(); }
    let mut ret = Units::with_capacity(string.len());
    let mut index = 0;
    while index < string.len() {
        if string[index] == BACKSLASH {
            let window = &string[index + 1..(index + 7).min(string.len())];
            if let Some(consumed) = gobble_hex(window, &mut ret) {
                index += consumed + 1;
                continue;
            }
            if string.get(index + 1) == Some(&BACKSLASH) {
                ret.push(BACKSLASH);
                index += 2;
                continue;
            }
            if string.len() == index + 1 { ret.push(BACKSLASH); }
            index += 1;
            continue;
        }
        ret.push(string[index]);
        index += 1;
    }
    ret
}

/// `gobbleHex` (`util/unesc.js`): writes the character of the leading hex digits of `window` and returns how many
/// units the escape takes after its backslash.
fn gobble_hex(window: &[u16], out: &mut Units) -> Option<usize> {
    let mut digits = 0;
    let mut space_terminated = false;
    while digits < 6 && digits < window.len() {
        let unit = window[digits];
        space_terminated = unit == 0x20;
        if !(unit as u8 as u16 == unit && (unit as u8).is_ascii_hexdigit()) { break; }
        digits += 1;
    }
    if digits == 0 { return None; }
    let code = window[..digits].iter().fold(0u32, |value, &unit| value * 16 + (unit as u8 as char).to_digit(16).unwrap_or(0));
    if (0xd800..=0xdfff).contains(&code) || code == 0 || code > 0x10ffff {
        out.push(0xfffd);
    } else {
        crate::utils::from_code_point(code, out);
    }
    Some(digits + usize::from(space_terminated))
}

/// A value as the library's plain objects hold it.
#[derive(Clone, Debug, PartialEq)]
enum Js { Undefined, Null, Bool(bool), Str(Units), Obj(Obj) }

/// A plain object with its keys in insertion order.
#[derive(Clone, Debug, PartialEq, Default)]
struct Obj(Vec<(&'static str, Js)>);

impl Obj {
    fn get(&self, key: &str) -> &Js {
        self.0.iter().find(|(name, _)| *name == key).map_or(&Js::Undefined, |(_, value)| value)
    }
    fn set(&mut self, key: &'static str, value: Js) {
        match self.0.iter_mut().find(|(name, _)| *name == key) {
            Some(slot) => slot.1 = value,
            None => self.0.push((key, value)),
        }
    }
    fn delete(&mut self, key: &str) { self.0.retain(|(name, _)| *name != key); }
    fn position(&self, key: &str) -> Option<usize> { self.0.iter().position(|(name, _)| *name == key) }
}

fn truthy(value: &Js) -> bool {
    match value {
        Js::Undefined | Js::Null => false,
        Js::Bool(value) => *value,
        Js::Str(text) => !text.is_empty(),
        Js::Obj(_) => true,
    }
}

/// `String(value)`.
fn js_string(value: &Js) -> Units {
    match value {
        Js::Undefined => s("undefined"),
        Js::Null => s("null"),
        Js::Bool(value) => s(if *value { "true" } else { "false" }),
        Js::Str(text) => text.clone(),
        Js::Obj(_) => s("[object Object]"),
    }
}

fn concat(left: &Js, right: &[u16]) -> Js {
    let mut text = js_string(left);
    text.extend_from_slice(right);
    Js::Str(text)
}

fn or<'a>(left: &'a Js, right: &'a Js) -> &'a Js { if truthy(left) { left } else { right } }

/// `ensureObject(obj, ...props)` (`util/ensureObject.js`), returning the innermost object. Under strict mode a
/// property can only be created on an object, so a truthy primitive on the path is the `TypeError` JS would throw.
fn ensure<'a>(mut obj: &'a mut Obj, path: &[&'static str]) -> R<&'a mut Obj> {
    for &key in path {
        if !truthy(obj.get(key)) { obj.set(key, Js::Obj(Obj::default())); }
        let slot = obj.0.iter_mut().find(|(name, _)| *name == key).map(|(_, value)| value);
        obj = match slot {
            Some(Js::Obj(inner)) => inner,
            _ => return Err(css_error("A selector attribute part is not an object.")),
        };
    }
    Ok(obj)
}

/// `getProp(obj, ...props)` (`util/getProp.js`).
fn get_prop<'a>(mut obj: &'a Obj, path: &[&str]) -> &'a Js {
    for (index, &key) in path.iter().enumerate() {
        let value = obj.get(key);
        if !truthy(value) { return &Js::Undefined; }
        if index + 1 == path.len() { return value; }
        match value {
            Js::Obj(inner) => obj = inner,
            _ => return &Js::Undefined,
        }
    }
    &Js::Undefined
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind { Root, Selector, Pseudo, Class, Id, Tag, Universal, Nesting, Combinator, Comment, Str, Attribute }

/// A namespace argument as `newNode` receives it: `true` or a string.
#[derive(Clone, PartialEq, Debug)]
enum Namespace { True, Text(Units) }

/// What an `Attribute` keeps after its constructor ran `Object.assign` over the parsed fields.
#[derive(Clone, Debug)]
struct Attribute {
    attribute: Js,
    namespace: Js,
    operator: Js,
    value: Js,
    quote_mark: Js,
    insensitive: Js,
    spaces: Obj,
    raws: Obj,
}

#[derive(Clone, Debug)]
struct Node {
    kind: Kind,
    parent: usize,
    nodes: Vec<usize>,
    value: Units,
    raws_value: Option<Units>,
    spaces_before: Units,
    spaces_after: Units,
    raws_spaces_before: Option<Units>,
    raws_spaces_after: Option<Units>,
    namespace: Option<Namespace>,
    raws_namespace: Option<Units>,
    attribute: Option<Box<Attribute>>,
    /// `nodes.every(node => node.type === 'comment')`, kept up to date as children are appended.
    only_comments: bool,
}

impl Node {
    fn new(kind: Kind, value: Units) -> Self {
        Self {
            kind, parent: 0, nodes: Vec::new(), value, raws_value: None, spaces_before: Units::new(), spaces_after: Units::new(),
            raws_spaces_before: None, raws_spaces_after: None, namespace: None, raws_namespace: None, attribute: None, only_comments: true,
        }
    }

    /// `unescapeProp(opts, "value")` on the options of a class, id or tag.
    fn unescaped(kind: Kind, value: Units) -> Self {
        let mut node = Node::new(kind, unesc(&value));
        if value.contains(&BACKSLASH) { node.raws_value = Some(value); }
        node
    }

    fn raw_space_before(&self) -> Units { self.raws_spaces_before.clone().unwrap_or_else(|| self.spaces_before.clone()) }
    fn raw_space_after(&self) -> Units { self.raws_spaces_after.clone().unwrap_or_else(|| self.spaces_after.clone()) }

    /// `stringifyProperty("value")`.
    fn value_property(&self) -> Units {
        match &self.raws_value {
            Some(raw) if !raw.is_empty() => raw.clone(),
            _ => self.value.clone(),
        }
    }

    /// The `namespace` setter of `Namespace` (`selectors/namespace.js`).
    fn set_namespace(&mut self, namespace: Namespace) {
        match &namespace {
            Namespace::True => self.raws_namespace = None,
            Namespace::Text(text) if *text == s("*") || *text == s("&") => self.raws_namespace = None,
            Namespace::Text(text) => {
                let escaped = cssesc_identifier(text);
                self.raws_namespace = (escaped != *text).then_some(escaped);
            }
        }
        self.namespace = Some(namespace);
    }

    /// `qualifiedName(value)` of `Namespace`.
    fn qualified_name(&self, value: Units) -> Units {
        let namespace_string = match &self.namespace {
            None => return value,
            Some(Namespace::Text(text)) if text.is_empty() => return value,
            Some(namespace) => match (&self.raws_namespace, namespace) {
                (Some(raw), _) if !raw.is_empty() => raw.clone(),
                (_, Namespace::True) => Units::new(),
                (_, Namespace::Text(text)) => text.clone(),
            },
        };
        [namespace_string, s("|"), value].concat()
    }
}

/// `new Attribute(node)` over the object `Parser.attribute` built: the constructor assigns the fields in the order
/// the parser created them, and the `namespace` setter writes or deletes `raws.namespace` on whatever `raws` object
/// is current at that moment, which a later `raws` assignment replaces.
fn construct_attribute(fields: Obj) -> Attribute {
    let mut attribute = Attribute {
        attribute: Js::Undefined, namespace: Js::Undefined, operator: Js::Undefined, value: Js::Undefined, quote_mark: Js::Undefined,
        insensitive: Js::Undefined, spaces: Obj::default(), raws: Obj::default(),
    };
    let mut raws: Option<Obj> = None;
    for (key, value) in fields.0 {
        match key {
            "raws" => raws = match value { Js::Obj(object) => Some(object), _ => None },
            "namespace" => {
                let special = matches!(&value, Js::Bool(true)) || matches!(&value, Js::Str(text) if *text == s("*") || *text == s("&"));
                if special {
                    if let Some(raws) = raws.as_mut() { raws.delete("namespace"); }
                } else {
                    let text = js_string(&value);
                    let escaped = cssesc_identifier(&text);
                    if escaped != text {
                        raws.get_or_insert_with(Obj::default).set("namespace", Js::Str(escaped));
                    } else if let Some(raws) = raws.as_mut() {
                        raws.delete("namespace");
                    }
                }
                attribute.namespace = value;
            }
            "attribute" => attribute.attribute = value,
            "operator" => attribute.operator = value,
            "value" => attribute.value = value,
            "quoteMark" => attribute.quote_mark = value,
            "insensitive" => attribute.insensitive = value,
            "spaces" => if let Js::Obj(object) = value { attribute.spaces = object },
            _ => {}
        }
    }
    attribute.raws = raws.unwrap_or_default();
    attribute
}

/// `unescapeProp(node, prop)` on the object `Parser.attribute` builds.
fn unescape_field(node: &mut Obj, prop: &'static str) -> R<()> {
    let Js::Str(value) = node.get(prop).clone() else { return Ok(()) };
    if !value.contains(&BACKSLASH) { return Ok(()); }
    ensure(node, &["raws"])?;
    node.set(prop, Js::Str(unesc(&value)));
    let raws = ensure(node, &["raws"])?;
    if matches!(raws.get(prop), Js::Undefined) { raws.set(prop, Js::Str(value)); }
    Ok(())
}

/// `unescapeValue(value)` (`selectors/attribute.js`): the value without its wrapping quotes, unescaped.
fn unescape_value(value: &[u16]) -> (Units, Js) {
    if value.len() >= 2 && matches!(value[0], 0x22 | 0x27) && value[value.len() - 1] == value[0] {
        return (unesc(&value[1..value.len() - 1]), Js::Str(vec![value[0]]));
    }
    (unesc(value), Js::Null)
}

fn an(description: &str) -> &'static str { if description.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" } }

/// `Parser.expected(description, index)`.
fn expected(description: &str) -> Fail { css_error(&format!("Expected {} {description}.", an(description))) }

fn message(parts: &[&[u16]]) -> Fail {
    let mut text = s("Error: ");
    for part in parts { text.extend_from_slice(part); }
    Fail::Css(text)
}

/// The `TypeError` the library hits reading the type of a token past the end of an attribute selector.
fn missing_attribute_token(content: &[u16]) -> Fail {
    message(&[&s("Expected a token after \""), content, &s("\" in an attribute selector.")])
}

struct Parser<'a> {
    css: &'a [u16],
    tokens: Vec<Token>,
    position: usize,
    nodes: Vec<Node>,
    current: usize,
    spaces: Units,
    nesting_depth: usize,
    trailing_comma: bool,
    meter: &'a Meter<'a>,
}

impl<'a> Parser<'a> {
    fn content_of(&self, token: Token) -> &'a [u16] { &self.css[token.start.min(self.css.len())..token.end.min(self.css.len())] }
    fn content(&self) -> &'a [u16] { self.content_of(self.tokens[self.position]) }
    fn curr(&self) -> Option<Token> { self.tokens.get(self.position).copied() }
    fn next_token(&self) -> Option<Token> { self.tokens.get(self.position + 1).copied() }
    fn prev_token(&self) -> Option<Token> { self.position.checked_sub(1).and_then(|index| self.tokens.get(index).copied()) }
    fn last(&self, container: usize) -> Option<usize> { self.nodes[container].nodes.last().copied() }

    fn push(&mut self, node: Node) -> R<usize> {
        self.meter.alloc(std::mem::size_of::<Node>() + 2 * node.value.len())?;
        self.nodes.push(node);
        Ok(self.nodes.len() - 1)
    }

    fn append(&mut self, container: usize, node: usize) {
        self.nodes[node].parent = container;
        self.nodes[container].nodes.push(node);
        if self.nodes[node].kind != Kind::Comment { self.nodes[container].only_comments = false; }
    }

    fn unexpected(&self) -> Fail {
        message(&[&s("Unexpected '"), self.content(), &s("'. Escaping special characters with \\ may help.")])
    }

    /// `newNode(node, namespace)`.
    fn new_node(&mut self, mut node: Node, namespace: Option<Namespace>) -> R<()> {
        if let Some(mut namespace) = namespace {
            if let Namespace::Text(text) = &namespace {
                if !text.is_empty() && text.iter().all(|&unit| unit == 0x20) {
                    self.spaces.extend_from_slice(text);
                    namespace = Namespace::True;
                }
            }
            if matches!(node.kind, Kind::Tag | Kind::Universal) {
                node.set_namespace(namespace.clone());
                if let Namespace::Text(raw) = &namespace {
                    if raw.contains(&BACKSLASH) {
                        node.set_namespace(Namespace::Text(unesc(raw)));
                        if node.raws_namespace.is_none() { node.raws_namespace = Some(raw.clone()); }
                    }
                }
            } else {
                node.namespace = Some(namespace);
            }
        }
        if !self.spaces.is_empty() { node.spaces_before = std::mem::take(&mut self.spaces); }
        let index = self.push(node)?;
        self.append(self.current, index);
        Ok(())
    }

    fn run(&mut self) -> R<()> {
        while self.position < self.tokens.len() {
            self.parse(true)?;
        }
        Ok(())
    }

    fn parse(&mut self, throw_on_parenthesis: bool) -> R<()> {
        self.meter.work(1)?;
        match self.tokens[self.position].kind {
            SPACE => self.space(),
            COMMENT => self.comment(),
            OPEN_PAREN => self.parentheses(),
            CLOSE_PAREN => if throw_on_parenthesis { Err(expected("opening parenthesis")) } else { Ok(()) },
            OPEN_SQUARE => self.attribute(),
            DOLLAR | CARET | EQUALS | WORD => self.word(None),
            COLON => self.pseudo(),
            COMMA => self.comma(),
            ASTERISK => self.universal(None),
            AMPERSAND => self.nesting(),
            SLASH | COMBINATOR => self.combinator(),
            STR => self.string(),
            CLOSE_SQUARE => Err(expected("opening square bracket")),
            SEMICOLON => Err(css_error("Expected a backslash preceding the semicolon.")),
            _ => Err(self.unexpected()),
        }
    }

    fn attribute(&mut self) -> R<()> {
        self.position += 1;
        let mut attr = Vec::new();
        while self.position < self.tokens.len() && self.tokens[self.position].kind != CLOSE_SQUARE {
            attr.push(self.tokens[self.position]);
            self.position += 1;
        }
        if self.position >= self.tokens.len() { return Err(expected("closing square bracket")); }
        let len = attr.len();
        if len == 1 && attr[0].kind != WORD { return Err(expected("attribute")); }
        let mut node = Obj::default();
        let mut space_before = Units::new();
        let mut comment_before = Units::new();
        let mut last_added: Option<&'static str> = None;
        let mut space_after = false;
        let mut pos = 0;
        while pos < len {
            let token = attr[pos];
            let content = self.content_of(token);
            let next = attr.get(pos + 1).copied();
            let next_kind = |next: Option<Token>| next.map(|token| token.kind).ok_or_else(|| missing_attribute_token(content));
            match token.kind {
                SPACE => {
                    space_after = true;
                    if let Some(last) = last_added {
                        let spaces = ensure(&mut node, &["spaces", last])?;
                        let previous = or(spaces.get("after"), &Js::Str(Units::new())).clone();
                        spaces.set("after", concat(&previous, content));
                        let existing = get_prop(&node, &["raws", "spaces", last, "after"]).clone();
                        if truthy(&existing) { ensure(&mut node, &["raws", "spaces", last])?.set("after", concat(&existing, content)); }
                    } else {
                        space_before.extend_from_slice(content);
                        comment_before.extend_from_slice(content);
                    }
                }
                ASTERISK => {
                    if next_kind(next)? == EQUALS {
                        node.set("operator", Js::Str(content.to_vec()));
                        last_added = Some("operator");
                    } else if (!truthy(node.get("namespace")) || (last_added == Some("namespace") && !space_after)) && next.is_some() {
                        self.attribute_spaces(&mut node, "attribute", &mut space_before, &mut comment_before)?;
                        let namespace = concat(or(node.get("namespace"), &Js::Str(Units::new())), content);
                        node.set("namespace", namespace);
                        let raw = get_prop(&node, &["raws", "namespace"]).clone();
                        if truthy(&raw) { ensure(&mut node, &["raws"])?.set("namespace", concat(&raw, content)); }
                        last_added = Some("namespace");
                    }
                    space_after = false;
                }
                DOLLAR | CARET => {
                    if token.kind == DOLLAR && last_added == Some("value") {
                        let old_raw = get_prop(&node, &["raws", "value"]).clone();
                        let value = concat(node.get("value"), &s("$"));
                        node.set("value", value);
                        if truthy(&old_raw) { ensure(&mut node, &["raws"])?.set("value", concat(&old_raw, &s("$"))); }
                    } else {
                        if next_kind(next)? == EQUALS {
                            node.set("operator", Js::Str(content.to_vec()));
                            last_added = Some("operator");
                        }
                        space_after = false;
                    }
                }
                COMBINATOR => {
                    if content == [0x7e] && next_kind(next)? == EQUALS {
                        node.set("operator", Js::Str(content.to_vec()));
                        last_added = Some("operator");
                    }
                    if content != [0x7c] {
                        space_after = false;
                    } else {
                        if next_kind(next)? == EQUALS {
                            node.set("operator", Js::Str(content.to_vec()));
                            last_added = Some("operator");
                        } else if !truthy(node.get("namespace")) && !truthy(node.get("attribute")) {
                            node.set("namespace", Js::Bool(true));
                        }
                        space_after = false;
                    }
                }
                WORD => {
                    let pipe_next = next.is_some_and(|next| self.content_of(next) == [0x7c]);
                    let namespace_ahead = attr.get(pos + 2).is_some_and(|after| after.kind != EQUALS);
                    if pipe_next && namespace_ahead && !truthy(node.get("operator")) && !truthy(node.get("namespace")) {
                        node.set("namespace", Js::Str(content.to_vec()));
                        last_added = Some("namespace");
                    } else if !truthy(node.get("attribute")) || (last_added == Some("attribute") && !space_after) {
                        self.attribute_spaces(&mut node, "attribute", &mut space_before, &mut comment_before)?;
                        let attribute = concat(or(node.get("attribute"), &Js::Str(Units::new())), content);
                        node.set("attribute", attribute);
                        let raw = get_prop(&node, &["raws", "attribute"]).clone();
                        if truthy(&raw) { ensure(&mut node, &["raws"])?.set("attribute", concat(&raw, content)); }
                        last_added = Some("attribute");
                    } else if !has_value(node.get("value"))
                        || (last_added == Some("value") && !(space_after || truthy(node.get("quoteMark"))))
                    {
                        let unescaped = unesc(content);
                        let old_raw = or(get_prop(&node, &["raws", "value"]), &Js::Str(Units::new())).clone();
                        let old_value = or(node.get("value"), &Js::Str(Units::new())).clone();
                        node.set("value", concat(&old_value, &unescaped));
                        node.set("quoteMark", Js::Null);
                        if unescaped != content || truthy(&old_raw) {
                            let raw = concat(or(&old_raw, &old_value), content);
                            ensure(&mut node, &["raws"])?.set("value", raw);
                        }
                        last_added = Some("value");
                    } else {
                        let insensitive = content == [0x69] || content == [0x49];
                        if has_value(node.get("value")) && (truthy(node.get("quoteMark")) || space_after) {
                            node.set("insensitive", Js::Bool(insensitive));
                            if !insensitive || content == [0x49] { ensure(&mut node, &["raws"])?.set("insensitiveFlag", Js::Str(content.to_vec())); }
                            last_added = Some("insensitive");
                            self.attribute_spaces(&mut node, "insensitive", &mut space_before, &mut comment_before)?;
                        } else if has_value(node.get("value")) {
                            last_added = Some("value");
                            let value = concat(node.get("value"), content);
                            node.set("value", value);
                            let raws = match node.get("raws") {
                                Js::Undefined | Js::Null => return Err(css_error("An attribute value has no raw text to extend.")),
                                raws => raws.clone(),
                            };
                            let raw = match &raws { Js::Obj(raws) => raws.get("value").clone(), _ => Js::Undefined };
                            if truthy(&raw) { ensure(&mut node, &["raws"])?.set("value", concat(&raw, content)); }
                        }
                    }
                    space_after = false;
                }
                STR => {
                    if !truthy(node.get("attribute")) || !truthy(node.get("operator")) {
                        return Err(css_error("Expected an attribute followed by an operator preceding the string."));
                    }
                    let (unescaped, quote_mark) = unescape_value(content);
                    node.set("value", Js::Str(unescaped));
                    node.set("quoteMark", quote_mark);
                    last_added = Some("value");
                    ensure(&mut node, &["raws"])?.set("value", Js::Str(content.to_vec()));
                    space_after = false;
                }
                EQUALS => {
                    if !truthy(node.get("attribute")) {
                        return Err(message(&[&s("Expected an attribute, found \""), content, &s("\" instead.")]));
                    }
                    if truthy(node.get("value")) { return Err(css_error("Unexpected \"=\" found; an operator was already defined.")); }
                    let operator = if truthy(node.get("operator")) { concat(node.get("operator"), content) } else { Js::Str(content.to_vec()) };
                    node.set("operator", operator);
                    last_added = Some("operator");
                    space_after = false;
                }
                COMMENT => {
                    if let Some(last) = last_added {
                        if space_after || next.is_some_and(|next| next.kind == SPACE) || last == "insensitive" {
                            let last_comment = or(get_prop(&node, &["spaces", last, "after"]), &Js::Str(Units::new())).clone();
                            let raw_last_comment = or(get_prop(&node, &["raws", "spaces", last, "after"]), &last_comment).clone();
                            ensure(&mut node, &["raws", "spaces", last])?.set("after", concat(&raw_last_comment, content));
                        } else {
                            let last_value = or(node.get(last), &Js::Str(Units::new())).clone();
                            let raw_last_value = or(get_prop(&node, &["raws", last]), &last_value).clone();
                            ensure(&mut node, &["raws"])?.set(last, concat(&raw_last_value, content));
                        }
                    } else {
                        comment_before.extend_from_slice(content);
                    }
                }
                _ => return Err(message(&[&s("Unexpected \""), content, &s("\" found.")])),
            }
            pos += 1;
        }
        unescape_field(&mut node, "attribute")?;
        unescape_field(&mut node, "namespace")?;
        let mut created = Node::new(Kind::Attribute, Units::new());
        created.attribute = Some(Box::new(construct_attribute(node)));
        self.new_node(created, None)?;
        self.position += 1;
        Ok(())
    }

    /// The `spaceBefore` and `commentBefore` moves of `Parser.attribute` onto `name`.
    fn attribute_spaces(&self, node: &mut Obj, name: &'static str, space_before: &mut Units, comment_before: &mut Units) -> R<()> {
        if !space_before.is_empty() { ensure(node, &["spaces", name])?.set("before", Js::Str(std::mem::take(space_before))); }
        if !comment_before.is_empty() { ensure(node, &["raws", "spaces", name])?.set("before", Js::Str(std::mem::take(comment_before))); }
        Ok(())
    }

    /// `parseWhitespaceEquivalentTokens(stopPosition)`.
    fn whitespace_equivalent(&mut self, stop: Option<usize>) -> R<Vec<Node>> {
        let stop = stop.unwrap_or(self.tokens.len());
        let mut nodes: Vec<Node> = Vec::new();
        let mut space = Units::new();
        let mut last_comment: Option<usize> = None;
        loop {
            let token = self.tokens[self.position];
            if token.kind == SPACE {
                space.extend_from_slice(self.content());
            } else if token.kind == COMMENT {
                let mut comment = Node::new(Kind::Comment, self.content().to_vec());
                comment.spaces_before = std::mem::take(&mut space);
                self.meter.alloc(std::mem::size_of::<Node>() + 2 * (comment.value.len() + comment.spaces_before.len()))?;
                nodes.push(comment);
                last_comment = Some(nodes.len() - 1);
            }
            self.position += 1;
            if self.position >= stop { break; }
        }
        if !space.is_empty() {
            self.meter.alloc(std::mem::size_of::<Node>() + 2 * space.len())?;
            match last_comment {
                Some(index) => nodes[index].spaces_after = space,
                None => {
                    let mut string = Node::new(Kind::Str, Units::new());
                    string.spaces_before = space;
                    nodes.push(string);
                }
            }
        }
        Ok(nodes)
    }

    /// `convertWhitespaceNodesToSpace(nodes)`: the space text and, where it differs, the raw text with comments.
    fn whitespace_to_space(nodes: &[Node]) -> (Units, Option<Units>) {
        let mut space = Units::new();
        let mut raw = Units::new();
        for node in nodes {
            space.extend_from_slice(&node.spaces_before);
            space.extend_from_slice(&node.spaces_after);
            raw.extend_from_slice(&node.spaces_before);
            raw.extend_from_slice(&node.value);
            raw.extend(node.raw_space_after());
        }
        let raw = (raw != space).then_some(raw);
        (space, raw)
    }

    fn locate_next_meaningful(&self, start: usize) -> Option<usize> {
        (start..self.tokens.len()).find(|&index| !matches!(self.tokens[index].kind, SPACE | COMMENT))
    }

    fn is_named_combinator(&self) -> bool {
        let kind = |offset: usize| self.tokens.get(self.position + offset).map(|token| token.kind);
        kind(0) == Some(SLASH) && kind(1) == Some(WORD) && kind(2) == Some(SLASH)
    }

    fn combinator(&mut self) -> R<()> {
        if self.content() == [0x7c] { return self.namespace(); }
        let next_meaningful = self.locate_next_meaningful(self.position);
        let trailing = match next_meaningful {
            None => true,
            Some(index) => matches!(self.tokens[index].kind, COMMA | CLOSE_PAREN),
        };
        if trailing {
            let nodes = self.whitespace_equivalent(next_meaningful)?;
            if !nodes.is_empty() {
                match self.last(self.current) {
                    Some(last) => {
                        let (space, raw) = Self::whitespace_to_space(&nodes);
                        let node = &mut self.nodes[last];
                        if let Some(raw) = raw {
                            let mut after = node.raw_space_after();
                            after.extend(raw);
                            node.raws_spaces_after = Some(after);
                        }
                        node.spaces_after.extend(space);
                    }
                    None => for node in nodes { self.new_node(node, None)?; },
                }
            }
            return Ok(());
        }
        let next_meaningful = next_meaningful.expect("a meaningful token");
        let mut space_nodes = None;
        if next_meaningful > self.position { space_nodes = Some(self.whitespace_equivalent(Some(next_meaningful))?); }
        let mut node = if self.is_named_combinator() {
            let name = self.content_of(self.tokens[self.position + 1]);
            self.position += 3;
            Some(Node::new(Kind::Combinator, [&[SLASH as u16][..], name, &[SLASH as u16]].concat()))
        } else if self.tokens[self.position].kind == COMBINATOR {
            let combinator = Node::new(Kind::Combinator, self.content().to_vec());
            self.position += 1;
            Some(combinator)
        } else if self.tokens[self.position].kind == SPACE {
            None
        } else if space_nodes.is_none() {
            return Err(self.unexpected());
        } else {
            None
        };
        let mut node = match node.take() {
            Some(mut node) => {
                if let Some(nodes) = &space_nodes {
                    let (space, raw) = Self::whitespace_to_space(nodes);
                    node.spaces_before = space;
                    node.raws_spaces_before = raw;
                }
                node
            }
            None => {
                let (space, raw) = Self::whitespace_to_space(space_nodes.as_deref().unwrap_or_default());
                let raw = raw.filter(|raw| !raw.is_empty()).unwrap_or_else(|| space.clone());
                let mut node = Node::new(Kind::Combinator, s(" "));
                if space.last() == Some(&0x20) && raw.last() == Some(&0x20) {
                    node.spaces_before = space[..space.len() - 1].to_vec();
                    node.raws_spaces_before = Some(raw[..raw.len() - 1].to_vec());
                } else if space.first() == Some(&0x20) && raw.first() == Some(&0x20) {
                    node.spaces_after = space[1..].to_vec();
                    node.raws_spaces_after = Some(raw[1..].to_vec());
                } else {
                    node.raws_value = Some(raw);
                }
                node
            }
        };
        if self.curr().is_some_and(|token| token.kind == SPACE) {
            node.spaces_after = self.content().to_vec();
            self.position += 1;
        }
        self.new_node(node, None)
    }

    fn comma(&mut self) -> R<()> {
        if self.position == self.tokens.len() - 1 {
            self.trailing_comma = true;
            self.position += 1;
            return Ok(());
        }
        let selector = self.push(Node::new(Kind::Selector, Units::new()))?;
        let parent = self.nodes[self.current].parent;
        self.append(parent, selector);
        self.current = selector;
        self.position += 1;
        Ok(())
    }

    fn comment(&mut self) -> R<()> {
        let node = Node::new(Kind::Comment, self.content().to_vec());
        self.new_node(node, None)?;
        self.position += 1;
        Ok(())
    }

    fn namespace(&mut self) -> R<()> {
        let (before, universal) = self.namespace_step()?;
        self.qualified(Some(before), universal)
    }

    /// `namespace()` up to its call of `word` or `universal`: the namespace before the `|` at the current position and
    /// whether a `*` follows it, with the position moved onto that token.
    fn namespace_step(&mut self) -> R<(Namespace, bool)> {
        let before = match self.prev_token() {
            Some(prev) if matches!(prev.kind, WORD | ASTERISK | AMPERSAND) => Namespace::Text(self.content_of(prev).to_vec()),
            _ => Namespace::True,
        };
        let Some(next) = self.next_token() else { return Err(css_error("Unexpected '|'.")) };
        let universal = match next.kind {
            WORD => false,
            ASTERISK => true,
            _ => return Err(css_error("Unexpected '|'.")),
        };
        self.position += 1;
        Ok((before, universal))
    }

    fn nesting(&mut self) -> R<()> {
        if self.next_token().is_some_and(|next| self.content_of(next) == [0x7c]) {
            self.position += 1;
            return Ok(());
        }
        self.new_node(Node::new(Kind::Nesting, s("&")), None)?;
        self.position += 1;
        Ok(())
    }

    fn parentheses(&mut self) -> R<()> {
        let last = self.last(self.current);
        let mut unbalanced = 1usize;
        self.position += 1;
        if let Some(pseudo) = last.filter(|&last| self.nodes[last].kind == Kind::Pseudo) {
            if self.position >= self.tokens.len() { return Err(css_error("Expected a selector after an opening parenthesis.")); }
            let selector = self.push(Node::new(Kind::Selector, Units::new()))?;
            let cache = self.current;
            self.append(pseudo, selector);
            self.current = selector;
            self.nesting_depth += 1;
            let result = (|| {
                if self.nesting_depth > MAX_NESTING_DEPTH {
                    return Err(css_error(&format!("Cannot parse selector: nesting depth exceeds the maximum of {MAX_NESTING_DEPTH}.")));
                }
                while self.position < self.tokens.len() && unbalanced > 0 {
                    let kind = self.tokens[self.position].kind;
                    if kind == OPEN_PAREN { unbalanced += 1; }
                    if kind == CLOSE_PAREN { unbalanced -= 1; }
                    if unbalanced > 0 { self.parse(false)?; } else { self.position += 1; }
                }
                Ok(())
            })();
            self.nesting_depth -= 1;
            result?;
            self.current = cache;
        } else {
            let start = self.position;
            let mut paren_value = s("(");
            while self.position < self.tokens.len() && unbalanced > 0 {
                let kind = self.tokens[self.position].kind;
                if kind == OPEN_PAREN { unbalanced += 1; }
                if kind == CLOSE_PAREN { unbalanced -= 1; }
                paren_value.extend_from_slice(self.content());
                self.position += 1;
                self.meter.work(1)?;
            }
            match last {
                Some(last) => self.append_value(last, &paren_value),
                None => {
                    if start >= self.tokens.len() { return Err(css_error("Expected a selector after an opening parenthesis.")); }
                    self.new_node(Node::new(Kind::Str, paren_value), None)?;
                }
            }
        }
        if unbalanced > 0 { return Err(expected("closing parenthesis")); }
        Ok(())
    }

    /// `appendToPropertyAndEscape("value", value, value)` on the last node.
    fn append_value(&mut self, index: usize, value: &[u16]) {
        let node = &mut self.nodes[index];
        if let Some(attribute) = node.attribute.as_mut() {
            let original_escaped = attribute.raws.get("value").clone();
            let joined = js_string(&concat(&attribute.value, value));
            let (unescaped, quote_mark) = unescape_value(&joined);
            attribute.value = Js::Str(unescaped);
            attribute.quote_mark = quote_mark;
            if truthy(&original_escaped) {
                attribute.raws.set("value", concat(&original_escaped, value));
            } else {
                attribute.raws.delete("value");
            }
            return;
        }
        node.raws_value = node.raws_value.take().filter(|raw| !raw.is_empty()).map(|raw| [&raw[..], value].concat());
        node.value.extend_from_slice(value);
    }

    fn pseudo(&mut self) -> R<()> {
        let mut pseudo = Units::new();
        while self.curr().is_some_and(|token| token.kind == COLON) {
            pseudo.extend_from_slice(self.content());
            self.position += 1;
        }
        match self.curr() {
            Some(token) if token.kind == WORD => self.split_word(None, Some(pseudo)),
            _ => Err(expected("pseudo-class or pseudo-element")),
        }
    }

    fn space(&mut self) -> R<()> {
        let content = self.content().to_vec();
        let leading = self.position == 0
            || self.prev_token().is_some_and(|prev| matches!(prev.kind, COMMA | OPEN_PAREN))
            || self.nodes[self.current].only_comments;
        if leading {
            self.spaces = content;
            self.position += 1;
        } else if self.position == self.tokens.len() - 1 || self.next_token().is_some_and(|next| matches!(next.kind, COMMA | CLOSE_PAREN)) {
            let last = self.last(self.current).expect("a node that is not a comment");
            self.nodes[last].spaces_after = content;
            self.position += 1;
        } else {
            self.combinator()?;
        }
        Ok(())
    }

    fn string(&mut self) -> R<()> {
        self.new_node(Node::new(Kind::Str, self.content().to_vec()), None)?;
        self.position += 1;
        Ok(())
    }

    fn universal(&mut self, namespace: Option<Namespace>) -> R<()> { self.qualified(namespace, true) }

    fn word(&mut self, namespace: Option<Namespace>) -> R<()> { self.qualified(namespace, false) }

    /// `universal(namespace)` or `word(namespace)`. Each hands a following `|` to `namespace()`, which calls one of
    /// them again: the library recurses once per `|` of a chain such as `a|a|a`, and the port loops.
    fn qualified(&mut self, mut namespace: Option<Namespace>, mut universal: bool) -> R<()> {
        while self.next_token().is_some_and(|next| self.content_of(next) == [0x7c]) {
            self.position += 1;
            self.meter.work(1)?;
            let (before, next_universal) = self.namespace_step()?;
            (namespace, universal) = (Some(before), next_universal);
        }
        if universal {
            self.new_node(Node::new(Kind::Universal, s("*")), namespace)?;
            self.position += 1;
            return Ok(());
        }
        self.split_word(namespace, None)
    }

    /// `splitWord(namespace, firstCallback)`; `pseudo` stands for the callback `Parser.pseudo` passes, with the colons
    /// it collected.
    fn split_word(&mut self, mut namespace: Option<Namespace>, pseudo: Option<Units>) -> R<()> {
        let mut word = self.content().to_vec();
        while self.next_token().is_some_and(|next| matches!(next.kind, DOLLAR | CARET | EQUALS | WORD)) {
            self.position += 1;
            let current = self.content();
            word.extend_from_slice(current);
            if current.last() == Some(&BACKSLASH) {
                if let Some(next) = self.next_token().filter(|next| next.kind == SPACE) {
                    word.extend_from_slice(self.content_of(next));
                    self.position += 1;
                }
            }
        }
        self.meter.work(word.len())?;
        let keyframes_percent = is_keyframes_percent(&word);
        let escaped = |index: usize| index > 0 && word[index - 1] == BACKSLASH;
        let classes: Vec<usize> = (0..word.len()).filter(|&index| word[index] == 0x2e && !escaped(index) && !keyframes_percent).collect();
        let ids: Vec<usize> = (0..word.len())
            .filter(|&index| word[index] == 0x23 && !escaped(index) && word.get(index + 1) != Some(&0x7b))
            .collect();
        let mut indices: Vec<usize> = std::iter::once(0).chain(classes.iter().copied()).chain(ids.iter().copied()).collect();
        indices.sort_unstable();
        indices.dedup();
        let count = indices.len();
        for (position, &start) in indices.iter().enumerate() {
            let end = indices.get(position + 1).copied().unwrap_or(word.len());
            let value = word[start..end].to_vec();
            if position == 0 {
                if let Some(mut text) = pseudo.clone() {
                    text.extend_from_slice(&value);
                    self.new_node(Node::new(Kind::Pseudo, text), None)?;
                    if count > 1 && self.next_token().is_some_and(|next| next.kind == OPEN_PAREN) {
                        return Err(css_error("Misplaced parenthesis."));
                    }
                    continue;
                }
            }
            let node = if classes.binary_search(&start).is_ok() {
                Node::unescaped(Kind::Class, value[1..].to_vec())
            } else if ids.binary_search(&start).is_ok() {
                Node::unescaped(Kind::Id, value[1..].to_vec())
            } else {
                Node::unescaped(Kind::Tag, value)
            };
            self.new_node(node, namespace.take())?;
        }
        self.position += 1;
        Ok(())
    }

    /// `root.walkClasses(...)` with the callback of `decodeStyleRule`.
    fn walk(&mut self, container: usize, depth: usize) -> R<()> {
        if depth > MAX_NESTING_DEPTH {
            return Err(css_error(&format!("Cannot walk selector: nesting depth exceeds the maximum of {MAX_NESTING_DEPTH}.")));
        }
        for index in 0..self.nodes[container].nodes.len() {
            let child = self.nodes[container].nodes[index];
            self.meter.work(1)?;
            if self.nodes[child].kind == Kind::Class && !self.nodes[child].value.starts_with(&s("x-risu-")) {
                let node = &mut self.nodes[child];
                let value = [&s("x-risu-")[..], &node.value].concat();
                let escaped = cssesc_identifier(&value);
                node.raws_value = (escaped != value).then_some(escaped);
                node.value = value;
            }
            if !self.nodes[child].nodes.is_empty() { self.walk(child, depth + 1)?; }
        }
        Ok(())
    }

    /// `root.toString()`.
    fn print(&self, index: usize, depth: usize, out: &mut Units) -> R<()> {
        let node = &self.nodes[index];
        match node.kind {
            Kind::Root => {
                for (position, &selector) in node.nodes.iter().enumerate() {
                    if position > 0 { out.push(0x2c); }
                    self.print(selector, depth, out)?;
                }
                if self.trailing_comma { out.push(0x2c); }
            }
            Kind::Selector => for &child in &node.nodes { self.print(child, depth, out)?; },
            Kind::Pseudo => {
                if depth >= MAX_NESTING_DEPTH {
                    return Err(css_error(&format!("Cannot serialize selector: nesting depth exceeds the maximum of {MAX_NESTING_DEPTH}.")));
                }
                out.extend(node.raw_space_before());
                out.extend(node.value_property());
                if !node.nodes.is_empty() {
                    out.push(0x28);
                    for (position, &selector) in node.nodes.iter().enumerate() {
                        if position > 0 { out.push(0x2c); }
                        self.print(selector, depth + 1, out)?;
                    }
                    out.push(0x29);
                }
                out.extend(node.raw_space_after());
            }
            Kind::Attribute => print_attribute(node, out),
            kind => {
                out.extend(node.raw_space_before());
                match kind {
                    Kind::Class => out.push(0x2e),
                    Kind::Id => out.push(0x23),
                    _ => {}
                }
                let value = node.value_property();
                if matches!(kind, Kind::Tag | Kind::Universal) { out.extend(node.qualified_name(value)); } else { out.extend(value); }
                out.extend(node.raw_space_after());
            }
        }
        Ok(())
    }
}

/// `!node.value && node.value !== ""` negated: the value was set.
fn has_value(value: &Js) -> bool { truthy(value) || *value == Js::Str(Units::new()) }

/// `/^\d+\.\d+%$/`.
fn is_keyframes_percent(word: &[u16]) -> bool {
    let digits = |from: usize| word[from..].iter().take_while(|&&unit| (0x30..=0x39).contains(&unit)).count();
    let integer = digits(0);
    if integer == 0 || word.get(integer) != Some(&0x2e) { return false; }
    let fraction = digits(integer + 1);
    fraction > 0 && integer + 1 + fraction + 1 == word.len() && word[word.len() - 1] == 0x25
}

/// `Attribute.toString()` (`selectors/attribute.js`).
fn print_attribute(node: &Node, out: &mut Units) {
    let attribute = node.attribute.as_deref().expect("attribute fields");
    out.extend(node.raw_space_before());
    out.push(0x5b);
    let name = or(attribute.raws.get("attribute"), &attribute.attribute).clone();
    let qualified = if truthy(&attribute.namespace) {
        let namespace = or(attribute.raws.get("namespace"), &attribute.namespace);
        let namespace = if *namespace == Js::Bool(true) { Units::new() } else { js_string(namespace) };
        Js::Str([namespace, s("|"), js_string(&name)].concat())
    } else {
        name
    };
    print_part(attribute, "attribute", &qualified, false, out);
    if truthy(&attribute.operator) && has_value(&attribute.value) {
        print_part(attribute, "operator", or(attribute.raws.get("operator"), &attribute.operator), false, out);
        print_part(attribute, "value", or(attribute.raws.get("value"), &attribute.value), false, out);
        let flag = match attribute.raws.get("insensitiveFlag") {
            raw if truthy(raw) => raw.clone(),
            _ => Js::Str(s(if truthy(&attribute.insensitive) { "i" } else { "" })),
        };
        print_part(attribute, "insensitive", &flag, true, out);
    }
    out.push(0x5d);
    out.extend(node.raw_space_after());
}

/// `_stringFor(name, spaceName)`, with the `insensitiveFlag` concatenation when `insensitive` is set.
fn print_part(attribute: &Attribute, spaces_name: &str, value: &Js, insensitive: bool, out: &mut Units) {
    let mut before = Js::Str(Units::new());
    let mut after = Js::Str(Units::new());
    let sources = [attribute.spaces.get(spaces_name), get_prop(&attribute.raws, &["spaces", spaces_name])];
    for source in sources {
        if let Js::Obj(object) = source {
            if object.position("before").is_some() { before = object.get("before").clone(); }
            if object.position("after").is_some() { after = object.get("after").clone(); }
        }
    }
    let text = js_string(value);
    if insensitive && !text.is_empty() {
        let quoted = matches!(&attribute.quote_mark, Js::Str(mark) if *mark == [0x27] || *mark == [0x22]);
        let value_after = matches!(attribute.spaces.get("value"), Js::Obj(object) if truthy(object.get("after")));
        if !quoted && js_string(&before).is_empty() && !value_after { before = Js::Str(s(" ")); }
    }
    out.extend(js_string(&before));
    out.extend(text);
    out.extend(js_string(&after));
}

/// `processSync(selector)` with the class prefix of `decodeStyleRule`; a thrown error comes back as
/// [`Fail::Css`] with the text `${error}` gives.
pub(crate) fn scope_selector(selector: &[u16], meter: &Meter) -> R<Units> {
    let tokens = tokenize(selector, meter)?;
    let mut parser = Parser {
        css: selector, tokens, position: 0, nodes: Vec::new(), current: 0, spaces: Units::new(), nesting_depth: 0, trailing_comma: false, meter,
    };
    let root = parser.push(Node::new(Kind::Root, Units::new()))?;
    let selector_node = parser.push(Node::new(Kind::Selector, Units::new()))?;
    parser.append(root, selector_node);
    parser.current = selector_node;
    parser.run()?;
    parser.walk(root, 0)?;
    let mut out = Units::with_capacity(selector.len() + 16);
    parser.print(root, 0, &mut out)?;
    meter.alloc(2 * out.len())?;
    Ok(out)
}
