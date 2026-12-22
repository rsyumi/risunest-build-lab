//! The literal command pipelines a start trigger can run (src/ts/process/command.ts).

use super::Op;
use crate::js::{index_of, text, units, unsupported};
use crate::runner::substitute;
use risunest_ir::budget::{Budget, Error};
use risunest_ir::stage::StageError;
use risunest_ir::text::{is_whitespace, Text};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandKind { Pass, Len, GetVar, SetVar, AddVar, Notice }

#[derive(Debug)]
pub(crate) struct Command {
    pub kind: CommandKind,
    pub arg: Text,
    pub key: Option<Text>,
}

// The trigger parses the entire script before splitting it. The two command placeholders
// survive that pass unchanged. Other substitutions even inside an argument could add another command.
fn dynamic(source: &[u16]) -> bool {
    for (at, &unit) in source.iter().enumerate() {
        let rest = &source[at..];
        if unit == u16::from(b'{') {
            if rest.starts_with(&b"{#".map(u16::from)) { return true; }
            if rest.starts_with(&b"{{".map(u16::from)) && !rest.starts_with(&b"{{pipe}}".map(u16::from))
                && !rest.starts_with(&b"{{slot}}".map(u16::from)) { return true; }
        }
        if unit == u16::from(b'<') {
            for tag in ["<user>", "<char>", "<bot>"] {
                if rest.len() >= tag.len() && tag.bytes().zip(rest).all(|(byte, &unit)|
                    unit == u16::from(byte) || unit == u16::from(byte.to_ascii_uppercase())) { return true; }
            }
        }
    }
    false
}

pub(super) fn pipeline(value: &Text, reason: &'static str, budget: &Budget) -> Result<Op, StageError> {
    budget.work(value.len_units())?;
    let source = units(value);
    if dynamic(&source) { return Err(unsupported(reason)); }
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
        let kind = match String::from_utf16_lossy(words.next().unwrap_or_default()).as_str() {
            "pass" => CommandKind::Pass,
            "len" => CommandKind::Len,
            "getvar" => CommandKind::GetVar,
            "setvar" => CommandKind::SetVar,
            "addvar" => CommandKind::AddVar,
            "echo" | "popup" => CommandKind::Notice,
            _ => return Err(unsupported(reason)),
        };
        let mut arg = Vec::new();
        let mut key = None;
        for word in words {
            let mut parts = word.split(|&unit| unit == u16::from(b'='));
            let name = parts.next().unwrap();
            if let Some(value) = parts.next() {
                if name == b"key".map(u16::from) { key = Some(text(value, budget)?); }
            } else {
                if !arg.is_empty() { arg.push(u16::from(b' ')); }
                arg.extend_from_slice(word);
            }
        }
        commands.push(Command { kind, arg: text(&arg, budget)?, key });
    }
    Ok(Op::Command { commands, reason })
}

impl Command {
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
