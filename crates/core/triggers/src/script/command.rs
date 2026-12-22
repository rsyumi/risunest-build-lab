//! The command text of the `command` and `v2Command` effects (src/ts/process/command.ts).

use crate::js::{index_of, split, text, units};
use crate::runner::substitute;
use risunest_ir::budget::{Budget, Error};
use risunest_ir::stage::StageError;
use risunest_ir::text::{is_whitespace, Text};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandKind {
    Pass, Len, GetVar, SetVar, AddVar, Notice, Input, Buttons, Speak, Send, SendAs, Comment, Cut, Keep, MultiSend, Trigger,
    /// A name `processCommand` has no case for, which ends the pipeline. In a trigger that includes the composer's
    /// `/?` and `/test_lorebook`, which only show a dialog to whoever types them.
    Unknown,
}

impl CommandKind {
    fn of(name: &str) -> Self {
        match name {
            "pass" => Self::Pass,
            "len" => Self::Len,
            "getvar" => Self::GetVar,
            "setvar" => Self::SetVar,
            "addvar" => Self::AddVar,
            "echo" | "popup" => Self::Notice,
            "input" => Self::Input,
            "buttons" => Self::Buttons,
            "speak" => Self::Speak,
            "send" => Self::Send,
            "sendas" => Self::SendAs,
            "comment" => Self::Comment,
            "cut" => Self::Cut,
            "del" => Self::Keep,
            "multisend" => Self::MultiSend,
            "trigger" => Self::Trigger,
            _ => Self::Unknown,
        }
    }

    pub fn needs_page(self) -> bool { matches!(self, Self::Notice | Self::Input | Self::Buttons | Self::Speak) }

    /// Adds, removes or moves messages.
    pub fn restructures(self) -> bool { matches!(self, Self::Send | Self::SendAs | Self::Cut | Self::Keep | Self::MultiSend) }
}

#[derive(Debug)]
pub(crate) struct Command {
    pub kind: CommandKind,
    pub arg: Text,
    pub key: Option<Text>,
    pub labels: Option<Text>,
}

/// The commands of a stored text that no CBS or variable supplies; `None` when a run has to compute them. The trigger
/// parses the whole text before it is split, and only the two command placeholders survive that pass.
pub(super) fn stored(value: &Text, budget: &Budget) -> Result<Option<Vec<Command>>, StageError> {
    budget.work(value.len_units())?;
    let source = units(value);
    for (at, &unit) in source.iter().enumerate() {
        let rest = &source[at..];
        if unit == u16::from(b'{') {
            if rest.starts_with(&b"{#".map(u16::from)) { return Ok(None); }
            if rest.starts_with(&b"{{".map(u16::from)) && !rest.starts_with(&b"{{pipe}}".map(u16::from))
                && !rest.starts_with(&b"{{slot}}".map(u16::from)) { return Ok(None); }
        }
        if unit == u16::from(b'<') {
            for tag in ["<user>", "<char>", "<bot>"] {
                if rest.len() >= tag.len() && tag.bytes().zip(rest).all(|(byte, &unit)|
                    unit == u16::from(byte) || unit == u16::from(byte.to_ascii_uppercase())) { return Ok(None); }
            }
        }
    }
    pipeline(value, budget).map(Some)
}

/// `processMultiCommand` and `commandParser`: the commands of `value`, up to the one that ends the pipeline.
pub(crate) fn pipeline(value: &Text, budget: &Budget) -> Result<Vec<Command>, StageError> {
    budget.work(value.len_units())?;
    let source = units(value);
    let mut quoted = false;
    let mut commands = Vec::new();
    for mut segment in source.split(|&unit| {
        if unit == u16::from(b'"') { quoted = !quoted; }
        unit == u16::from(b'|') && !quoted
    }) {
        budget.work(1)?;
        while segment.first().is_some_and(|&unit| is_whitespace(unit)) { segment = &segment[1..]; }
        while segment.last().is_some_and(|&unit| is_whitespace(unit)) { segment = &segment[..segment.len() - 1]; }
        let command = segment.strip_prefix(&[u16::from(b'/')]).unwrap_or(segment);
        let mut words = command.split(|&unit| unit == u16::from(b' ')).filter(|word| !word.is_empty());
        let kind = CommandKind::of(&String::from_utf16_lossy(words.next().unwrap_or_default()));
        let mut arg = Vec::new();
        let (mut key, mut labels) = (None, None);
        for word in words {
            let mut parts = word.split(|&unit| unit == u16::from(b'='));
            let name = parts.next().unwrap();
            if let Some(value) = parts.next() {
                if name == b"key".map(u16::from) { key = Some(text(value, budget)?); }
                if name == b"labels".map(u16::from) { labels = Some(text(value, budget)?); }
            } else {
                if !arg.is_empty() { arg.push(u16::from(b' ')); }
                arg.extend_from_slice(word);
            }
        }
        commands.push(Command { kind, arg: text(&arg, budget)?, key, labels });
        if kind == CommandKind::Unknown { break; }
    }
    Ok(commands)
}

impl Command {
    /// The trigger a stored `/trigger` names; `None` when the pipe has a part in it.
    pub fn stored_target(&self) -> Option<&Text> {
        let piped = |pattern: [u8; 8]| index_of(&units(&self.arg), &pattern.map(u16::from)).is_some();
        (self.kind == CommandKind::Trigger && self.arg.len_units() != 0 && !piped(*b"{{pipe}}") && !piped(*b"{{slot}}")).then_some(&self.arg)
    }

    // commandParser replaces the first of each placeholder, in order, on the joined positional arguments.
    pub fn argument(&self, pipe: &Text, budget: &Budget) -> Result<Text, StageError> {
        let mut arg = units(&self.arg);
        for pattern in [b"{{pipe}}".map(u16::from), b"{{slot}}".map(u16::from)] {
            budget.work(arg.len())?;
            if let Some(at) = index_of(&arg, &pattern) {
                budget.work(pipe.len_units())?;
                let inserted = substitute(&units(pipe), &pattern, &arg, at, budget)?;
                if (arg.len() - pattern.len()).saturating_add(inserted.len()) > budget.limits().max_text_units {
                    return Err(Error::Limit("text-units").into());
                }
                arg.splice(at..at + pattern.len(), inserted);
            }
        }
        if arg.is_empty() { Ok(pipe.copy(budget)?) } else { Ok(text(&arg, budget)?) }
    }
}

/// What `/cut` leaves of the conversation.
pub(crate) enum Cut { Slice { start: f64, end: f64 }, One(f64), WithoutId }

/// `cutConversationMessages` (`src/ts/conversationMutations.ts`): the range `a-b`, the one message at an index, or
/// every message but the one with that ID.
pub(crate) fn cut(argument: &[u16], budget: &Budget) -> Result<Cut, StageError> {
    if argument.contains(&u16::from(b'-')) {
        let ends = split(argument, &[u16::from(b'-')], budget)?;
        let end = |at: usize| parse_int(&units(&ends[at]));
        return Ok(Cut::Slice { start: end(0), end: end(1) });
    }
    let index = parse_int(argument);
    Ok(if index.is_nan() { Cut::WithoutId } else { Cut::One(index) })
}

/// `parseInt(value)` without a radix.
pub(crate) fn parse_int(value: &[u16]) -> f64 {
    let mut rest = value;
    while rest.first().is_some_and(|&unit| is_whitespace(unit)) { rest = &rest[1..]; }
    let negative = rest.first() == Some(&u16::from(b'-'));
    if negative || rest.first() == Some(&u16::from(b'+')) { rest = &rest[1..]; }
    let hex = rest.len() > 1 && rest[0] == u16::from(b'0') && (rest[1] | 0x20) == u16::from(b'x');
    let (radix, rest) = if hex { (16, &rest[2..]) } else { (10, rest) };
    let digits: String = rest.iter().map_while(|&unit| char::from_u32(unit.into()).filter(|digit| digit.is_digit(radix))).collect();
    let value = match radix {
        10 => digits.parse().unwrap_or(f64::NAN),
        _ if digits.is_empty() => f64::NAN,
        _ => digits.chars().fold(0.0, |value, digit| value * 16.0 + f64::from(digit.to_digit(16).unwrap_or(0))),
    };
    if negative { -value } else { value }
}

#[cfg(test)]
mod tests {
    use super::parse_int;

    #[test]
    fn integers_read_as_parse_int_reads_them() {
        let read = |value: &str| parse_int(&value.encode_utf16().collect::<Vec<_>>());
        for (value, expected) in [(" 12px", 12.0), ("-3", -3.0), ("+4.9", 4.0), ("0x1fG", 31.0), ("007", 7.0)] {
            assert_eq!(read(value), expected, "{value}");
        }
        for value in ["", "-", "0x", "x1", "Infinity"] { assert!(read(value).is_nan(), "{value}"); }
    }
}
