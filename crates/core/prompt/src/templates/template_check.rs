//! `templateCheck` (`src/ts/process/templates/templateCheck.ts`): the warnings the prompt template editor shows for
//! `db.promptTemplate`.

use risunest_ir::num::number_to_text;
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, Text, Value};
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

/// The warnings `templateCheck(db)` returns for `db.promptTemplate`, in its order.
pub fn template_check(prompt_template: &Value, budget: &Budget) -> Result<Vec<Text>, StageError> {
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
    let mut warn = |message: &str| -> Result<(), StageError> { warnings.push(Text::from_str(message, budget)?); Ok(()) };
    if main == 0 { warn("No main prompt entry found")?; }
    if main > 1 { warn("Multiple main prompt entries found, this can result in unexpected behavior")?; }
    if notes == 0 { warn("No global notes entry found")?; }
    if notes > 1 { warn("Multiple global notes entries found, this can result in unexpected behavior")?; }
    if !description { warn("No description entry found")?; }
    if !lorebook { warn("No lorebook entry found")?; }
    if !reach_end { warn("No chat entry found with range end set to \"Until chat end\"")?; }
    if !unresolved.is_empty() {
        let mut units: Vec<u16> = "Chat are not connected: [".encode_utf16().collect();
        for (index, bound) in unresolved.iter().enumerate() {
            if index > 0 { units.extend(", ".encode_utf16()); }
            if let Some(number) = bound { units.extend(number_to_text(*number, budget)?.units()); }
        }
        units.push(u16::from(b']'));
        warnings.push(Text::from_units(&units, budget)?);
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
        let warnings = template_check(&template, &budget).unwrap();
        assert_eq!(warnings.len(), 4);
        assert!(warnings.last().unwrap().equals_ascii(b"No lorebook entry found"));
    }
}
