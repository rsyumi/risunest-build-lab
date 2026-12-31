//! The toggle definitions a conversation reads and the values its toggles have without a stored one.
//!
//! Ports `currentToggleDefinitions` and `defaultToggleValue` (`src/ts/toggleDefinitions.ts`) and `parseToggleSyntax`
//! (`src/ts/util.ts`).

use risunest_ir::budget::{Budget, Error};
use risunest_ir::value::Value;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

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
    Ok(parse(&text(prompt, modules, character, budget)?))
}

/// The variables that read `0` without a stored value: the switches and selects. Any other reads `null`.
pub fn zero_defaults(toggles: &[Toggle]) -> HashSet<Vec<u16>> {
    toggles.iter().filter(|toggle| matches!(toggle.kind, ToggleKind::Switch | ToggleKind::Select)).map(Toggle::variable).collect()
}

/// The [`zero_defaults`] of the definitions read last. The rows of a chat all read the same ones, which are parsed once.
#[derive(Default)]
pub struct LastDefaults(Mutex<Option<(Vec<u16>, Arc<HashSet<Vec<u16>>>)>>);

impl LastDefaults {
    pub const fn new() -> Self { Self(Mutex::new(None)) }

    pub fn read<'a>(&self, prompt: Option<&Value>, modules: impl IntoIterator<Item = &'a Value>, character: Option<&Value>, budget: &Budget)
        -> Result<Arc<HashSet<Vec<u16>>>, Error> {
        let text = text(prompt, modules, character, budget)?;
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, defaults)) = last.as_ref().filter(|(known, _)| *known == text) { return Ok(defaults.clone()); }
        let defaults = Arc::new(zero_defaults(&parse(&text)));
        *last = Some((text, defaults.clone()));
        Ok(defaults)
    }
}

// The definitions of every source, each ending its line.
fn text<'a>(prompt: Option<&Value>, modules: impl IntoIterator<Item = &'a Value>, character: Option<&Value>, budget: &Budget) -> Result<Vec<u16>, Error> {
    let mut units = Vec::new();
    let mut add = |definitions: Option<&Value>| -> Result<(), Error> {
        let Some(text) = definitions.map(|value| value.stored_text(budget)).transpose()?.flatten() else { return Ok(()) };
        budget.work(text.len_units())?;
        units.extend(text.units().chain([0x0a]));
        Ok(())
    };
    add(prompt)?;
    for module in modules { add(module.get(b"customModuleToggle", budget)?)?; }
    add(character)?;
    Ok(units)
}

// A `key=label=type=options` line per toggle, a trailing CR dropped.
fn parse(definitions: &[u16]) -> Vec<Toggle> {
    let mut toggles = Vec::new();
    for line in definitions.split(|unit| *unit == 0x0a) {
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
    toggles
}

#[cfg(test)]
mod tests {
    use super::*;
    use risunest_ir::budget::Limits;
    use risunest_ir::json::parse_json;
    use risunest_ir::Text;
    use std::sync::atomic::AtomicBool;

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

    #[test]
    fn the_same_definitions_are_parsed_once_and_changed_ones_again() {
        let budget = Budget::new(Limits { max_owned_bytes: 1 << 20, max_json_bytes: 1 << 16, max_text_units: 1 << 16, max_values: 1 << 10,
            max_depth: 16, max_work: 1 << 20 }, Arc::new(AtomicBool::new(false))).unwrap();
        let last = LastDefaults::new();
        let read = |prompt: &str, module: &str, character: &str| {
            let source = |text: &str| Value::Text(Text::from_str(text, &budget).unwrap());
            let module = parse_json(&format!(r#"{{"customModuleToggle":"{module}"}}"#), &budget).unwrap();
            last.read(Some(&source(prompt)), [&module], Some(&source(character)), &budget).unwrap()
        };
        let names = |defaults: &HashSet<Vec<u16>>| {
            let mut names: Vec<_> = defaults.iter().map(|name| String::from_utf16_lossy(name)).collect();
            names.sort();
            names.join(" ")
        };
        let first = read("a=A", "b=B", "c=C");
        assert_eq!(names(&first), "toggle_a toggle_b toggle_c");
        assert!(Arc::ptr_eq(&first, &read("a=A", "b=B", "c=C")));
        for (prompt, module, character, expected) in [("x=A", "b=B", "c=C", "toggle_b toggle_c toggle_x"), ("a=A", "x=B", "c=C", "toggle_a toggle_c toggle_x"),
            ("a=A", "b=B", "x=C", "toggle_a toggle_b toggle_x"), ("a=A", "b=B", "c=C=text", "toggle_a toggle_b")] {
            assert_eq!(names(&read(prompt, module, character)), expected);
        }
    }
}
