//! The toggle definitions a conversation reads and the values its toggles have without a stored one.
//!
//! Ports `currentToggleDefinitions` and `defaultToggleValue` (`src/ts/toggleDefinitions.ts`) and `parseToggleSyntax`
//! (`src/ts/util.ts`).

use risunest_ir::budget::{Budget, Error};
use risunest_ir::value::Value;
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleKind {
    Switch,
    Select,
    /// A `text` or `textarea` field.
    Text,
    /// A group, its end, a divider or a caption, which hold no value of their own.
    Layout,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Toggle {
    pub key: Vec<u16>,
    pub label: Vec<u16>,
    pub kind: ToggleKind,
    pub options: Vec<Vec<u16>>,
}

impl Toggle {
    /// The global variable that holds its value.
    pub fn variable(&self) -> Vec<u16> { "toggle_".encode_utf16().chain(self.key.iter().copied()).collect() }
}

/// The definitions in sidebar order: `customPromptTemplateToggle` of the settings, `customModuleToggle` of the selected
/// modules, then that of the character.
pub fn definitions<'a>(prompt: Option<&Value>, modules: impl IntoIterator<Item = &'a Value>, character: Option<&Value>, budget: &Budget)
    -> Result<Vec<Toggle>, Error> {
    let mut toggles = Vec::new();
    parse(prompt, &mut toggles, budget)?;
    for module in modules { parse(module.get(b"customModuleToggle", budget)?, &mut toggles, budget)?; }
    parse(character, &mut toggles, budget)?;
    Ok(toggles)
}

/// The variables that read `0` without a stored value: the switches and selects. Any other reads `null`.
pub fn zero_defaults(toggles: &[Toggle]) -> HashSet<Vec<u16>> {
    toggles.iter().filter(|toggle| matches!(toggle.kind, ToggleKind::Switch | ToggleKind::Select)).map(Toggle::variable).collect()
}

// A `key=label=type=options` line per toggle, a trailing CR dropped.
fn parse(definitions: Option<&Value>, toggles: &mut Vec<Toggle>, budget: &Budget) -> Result<(), Error> {
    let Some(text) = definitions.map(|value| value.stored_text(budget)).transpose()?.flatten() else { return Ok(()) };
    budget.work(text.len_units())?;
    let units: Vec<u16> = text.units().collect();
    for line in units.split(|unit| *unit == 0x0a) {
        let line = line.strip_suffix(&[0x0d]).unwrap_or(line);
        let mut parts = line.split(|unit| *unit == 0x3d);
        let key = parts.next().unwrap_or_default();
        let label = parts.next().unwrap_or_default();
        let (kind, options) = (parts.next().unwrap_or_default(), parts.next());
        let is = |name: &str| kind.iter().copied().eq(name.encode_utf16());
        let kind = if is("group") || is("groupEnd") || is("divider") || (is("caption") && !label.is_empty()) { ToggleKind::Layout }
            else if key.is_empty() || label.is_empty() { continue }
            else if is("select") { ToggleKind::Select }
            else if is("text") || is("textarea") { ToggleKind::Text }
            else { ToggleKind::Switch };
        let options = options.filter(|_| kind == ToggleKind::Select)
            .map_or_else(Vec::new, |options| options.split(|unit| *unit == 0x2c).map(<[u16]>::to_vec).collect());
        toggles.push(Toggle { key: key.to_vec(), label: label.to_vec(), kind, options });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::budget::Limits;
    use risunest_ir::json::parse_json;
    use std::sync::{atomic::AtomicBool, Arc};

    #[test]
    fn switches_and_selects_of_every_source_read_zero() {
        let budget = Budget::new(Limits { max_owned_bytes: 1 << 20, max_json_bytes: 1 << 16, max_text_units: 1 << 16, max_values: 1 << 10,
            max_depth: 16, max_work: 1 << 20 }, Arc::new(AtomicBool::new(false))).unwrap();
        let records = parse_json(r#"{"prompt":"flag=Flag\r\nmode=Mode=select=Low,High\nname=Name=text\narea=Area=textarea\ng=Group=group\n=nokey\nnolabel\nc=Caption=caption\ne==caption\nend==groupEnd",
            "modules":[{"customModuleToggle":"m=Module=unknown"},{},{"customModuleToggle":null},{"customModuleToggle":7}],"character":"own=Own"}"#, &budget).unwrap();
        let field = |name: &str| records.get(name.as_bytes(), &budget).unwrap();
        let toggles = definitions(field("prompt"), field("modules").unwrap().stored_list(), field("character"), &budget).unwrap();
        let text = |units: &[u16]| String::from_utf16_lossy(units);
        let read: Vec<_> = toggles.iter().map(|toggle| (text(&toggle.key), text(&toggle.label), toggle.kind)).collect();
        assert_eq!(read, [("flag", "Flag", ToggleKind::Switch), ("mode", "Mode", ToggleKind::Select), ("name", "Name", ToggleKind::Text),
            ("area", "Area", ToggleKind::Text), ("g", "Group", ToggleKind::Layout), ("c", "Caption", ToggleKind::Layout),
            ("end", "", ToggleKind::Layout), ("m", "Module", ToggleKind::Switch), ("own", "Own", ToggleKind::Switch)]
            .map(|(key, label, kind)| (key.to_string(), label.to_string(), kind)));
        assert_eq!(toggles[1].options.iter().map(|option| text(option)).collect::<Vec<_>>(), ["Low", "High"]);
        let mut zero: Vec<_> = zero_defaults(&toggles).iter().map(|name| text(name)).collect();
        zero.sort();
        assert_eq!(zero, ["toggle_flag", "toggle_m", "toggle_mode", "toggle_own"]);
    }
}
