//! Example messages.

use crate::machine::{invalid, js};
use risunest_ir::chat::Role;
use risunest_ir::stage::StageError;
use risunest_ir::Budget;
use risunest_records::character::Character;

/// One `exampleMessage` entry before its CBS pass.
#[derive(Debug, PartialEq)]
pub(crate) struct Example {
    pub(crate) role: Role,
    pub(crate) content: js::S,
    pub(crate) name: Option<&'static str>,
    pub(crate) memo: Option<&'static str>,
}

/// `exampleMessage(char, userName)` (`src/ts/process/exampleMessages.ts`) up to the final CBS pass.
pub(crate) fn read(character: Character<'_>, budget: &Budget) -> Result<Vec<Example>, StageError> {
    let source = js::stored_units(character.get("exampleMessage", budget)?, budget)?;
    if source.is_empty() { return Ok(Vec::new()); }
    // `lowered.startsWith(`${char.name}:`)` compares the lowered line with the stored name.
    let name = js::concat(&[&js::units(&character.name(budget)?, budget)?, &js::s(":")]);
    let assistant = [js::s("{{char}}:"), js::s("<bot>:"), name];
    let user = [js::s("{{user}}:"), js::s("<user>:")];
    let mut output = Vec::new();
    let mut current: Option<Example> = None;
    for line in source.split(|unit| *unit == 0x0a) {
        budget.work(line.len() + 1)?;
        let trimmed = js::trim(line, budget)?;
        let lowered = js::lower(&trimmed, budget)?;
        let role = if js::equals(&lowered, "<start>") {
            output.extend(current.take());
            output.push(Example { role: Role::System, content: js::s("[Start a new chat]"), name: None, memo: Some("NewChatExample") });
            continue;
        } else if assistant.iter().any(|prefix| lowered.starts_with(prefix)) {
            (Role::Assistant, "example_assistant")
        } else if user.iter().any(|prefix| lowered.starts_with(prefix)) {
            (Role::User, "example_user")
        } else {
            if let Some(current) = &mut current {
                current.content.push(0x0a);
                current.content.extend_from_slice(&trimmed);
            }
            continue;
        };
        output.extend(current.take());
        // `trimed.split(':', 2)[1].trimStart()`: the text between the first and second colon.
        let mut parts = trimmed.split(|unit| *unit == 0x3a);
        parts.next();
        let content = parts.next().ok_or_else(|| invalid("character.exampleMessage"))?;
        current = Some(Example { role: role.0, content: js::trim_start(content, budget)?, name: Some(role.1), memo: None });
    }
    output.extend(current);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::{parse_json, Value};

    fn read_with(name: &str, source: &str) -> Result<Vec<Example>, StageError> {
        let budget = crate::machine::tests::budget();
        let json = format!(r#"{{"name":{},"exampleMessage":{}}}"#, quote(name), quote(source));
        let value: Value = parse_json(&json, &budget).unwrap();
        read(Character::new(&value).unwrap(), &budget)
    }

    fn examples(name: &str, source: &str) -> Vec<(Role, String, Option<&'static str>, Option<&'static str>)> {
        read_with(name, source).unwrap().into_iter()
            .map(|example| (example.role, String::from_utf16(&example.content).unwrap(), example.name, example.memo)).collect()
    }
    fn quote(text: &str) -> String { format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")) }

    #[test]
    fn example_lines_split_on_speakers_and_starts() {
        let read = examples("Ann", "<START>\n{{char}}: Hi: there\n  more  \n<USER>:Yo\nAnn: lower name misses\nann: kept\n<start>");
        assert_eq!(read, vec![
            (Role::System, "[Start a new chat]".into(), None, Some("NewChatExample")),
            (Role::Assistant, "Hi\nmore".into(), Some("example_assistant"), None),
            (Role::User, "Yo\nAnn: lower name misses\nann: kept".into(), Some("example_user"), None),
            (Role::System, "[Start a new chat]".into(), None, Some("NewChatExample")),
        ]);
        assert_eq!(examples("ann", "Ann: kept")[0].1, "kept");
        assert!(examples("Ann", "").is_empty());
    }

    #[test]
    fn example_roles_use_rust_lowercase_and_keep_the_original_body() {
        let read = examples("ivy", "Ivy: I think\n<USER>: 안녕하세요");
        assert_eq!(read, vec![
            (Role::Assistant, "I think".into(), Some("example_assistant"), None),
            (Role::User, "안녕하세요".into(), Some("example_user"), None),
        ]);
        let read = examples("\u{a7d3}", "\u{a7d2}: Rust case mapping.");
        assert_eq!(read.first().map(|entry| entry.1.as_str()), Some("Rust case mapping."));
    }
}
