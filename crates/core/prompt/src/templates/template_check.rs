//! `templateCheck` (`src/ts/process/templates/templateCheck.ts`): the warnings the prompt template editor shows for
//! `db.promptTemplate`.

use serde::Deserialize;

use risunest_ir::num::number_to_text;
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, Text, Value};

/// The texts of the app's language that the warnings consist of. `{0}` stands for the entry or the ranges.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateCheckTexts {
    pub main_prompt: String,
    pub global_note: String,
    pub description: String,
    pub lorebook: String,
    pub until_chat_end: String,
    pub missing_entry: String,
    pub multiple_entries: String,
    pub missing_chat_end: String,
    pub unmatched_ranges: String,
}

fn range_bound(value: Option<&Value>, budget: &Budget) -> Result<Option<f64>, StageError> {
    Ok(value.unwrap_or(&Value::Undefined).stored_number(budget)?)
}

fn same(left: Option<f64>, right: Option<f64>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left == right || (left.is_nan() && right.is_nan()),
        (None, None) => true,
        _ => false,
    }
}

fn is_text(value: Option<&Value>, ascii: &str) -> bool { matches!(value, Some(Value::Text(text)) if text.equals_ascii(ascii.as_bytes())) }

/// The warnings `templateCheck(db, language)` returns for `db.promptTemplate`, in its order.
pub fn template_check(prompt_template: &Value, texts: &TemplateCheckTexts, budget: &Budget) -> Result<Vec<Text>, StageError> {
    let Some(cards) = prompt_template.array() else { return Ok(Vec::new()) };
    let (mut main, mut notes) = (0usize, 0usize);
    let (mut starts, mut ends) = (Vec::new(), Vec::new());
    let (mut description, mut lorebook, mut reach_end) = (false, false, false);
    for card in cards {
        budget.work(1)?;
        let field = |key: &str| card.get(key.as_bytes(), budget);
        let kind = field("type")?;
        if is_text(kind, "jailbreak") || is_text(kind, "plain") {
            let type2 = field("type2")?;
            if is_text(type2, "globalNote") { notes += 1; }
            if is_text(type2, "main") { main += 1; }
        } else if is_text(kind, "chat") {
            let start = range_bound(field("rangeStart")?, budget)?;
            if start != Some(-1000.0) {
                if start != Some(0.0) { starts.push(start); }
                let end = field("rangeEnd")?;
                if is_text(end, "end") { reach_end = true; } else { ends.push(range_bound(end, budget)?); }
            }
        } else if is_text(kind, "description") {
            description = true;
        } else if is_text(kind, "lorebook") {
            lorebook = true;
        }
    }
    budget.work(starts.len().saturating_mul(ends.len()).saturating_mul(2))?;
    let unresolved: Vec<Option<f64>> = starts.iter().copied().filter(|start| !ends.iter().any(|end| same(*end, *start)))
        .chain(ends.iter().copied().filter(|end| !starts.iter().any(|start| same(*start, *end)))).collect();

    let mut warnings = Vec::new();
    let mut warn = |message: &str, entry: &str| -> Result<(), StageError> { warnings.push(Text::from_str(&message.replacen("{0}", entry, 1), budget)?); Ok(()) };
    if main == 0 { warn(&texts.missing_entry, &texts.main_prompt)?; }
    if main > 1 { warn(&texts.multiple_entries, &texts.main_prompt)?; }
    if notes == 0 { warn(&texts.missing_entry, &texts.global_note)?; }
    if notes > 1 { warn(&texts.multiple_entries, &texts.global_note)?; }
    if !description { warn(&texts.missing_entry, &texts.description)?; }
    if !lorebook { warn(&texts.missing_entry, &texts.lorebook)?; }
    if !reach_end { warn(&texts.missing_chat_end, &texts.until_chat_end)?; }
    if !unresolved.is_empty() {
        let mut ranges: Vec<u16> = Vec::new();
        for (index, bound) in unresolved.iter().enumerate() {
            if index > 0 { ranges.extend(", ".encode_utf16()); }
            if let Some(number) = bound { ranges.extend(number_to_text(*number, budget)?.units()); }
        }
        warn(&texts.unmatched_ranges, &String::from_utf16_lossy(&ranges))?;
    }
    Ok(warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_warnings_use_the_same_numeric_values_as_prompt_assembly() {
        let budget = crate::machine::tests::budget();
        let template = risunest_ir::parse_json(r#"[
            {"type":"chat","rangeStart":0,"rangeEnd":"3"},
            {"type":"chat","rangeStart":3,"rangeEnd":"end"},
            {"type":"chat","rangeStart":{"owner":"synthetic"},"rangeEnd":null}
        ]"#, &budget).unwrap();
        let text = |value: &str| value.to_string();
        let texts = TemplateCheckTexts {
            main_prompt: text("Main"), global_note: text("Note"), description: text("Description"), lorebook: text("Lorebook"),
            until_chat_end: text("End"), missing_entry: text("Missing: {0}"), multiple_entries: text("Several: {0}"),
            missing_chat_end: text("Open: {0}"), unmatched_ranges: text("Ranges: {0}"),
        };
        let warnings = template_check(&template, &texts, &budget).unwrap();
        assert_eq!(warnings.len(), 4);
        assert!(warnings.last().unwrap().equals_ascii(b"Missing: Lorebook"));
    }
}
