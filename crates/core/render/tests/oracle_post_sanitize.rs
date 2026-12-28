//! Replays `tests/fixtures/rust-core/render/post-sanitize.*.json`, recorded by
//! `benchmarks/rust-core-oracles/render-post-sanitize.oracle.test.ts` from the app's `trimMarkdown` and
//! `applyAssetImageHints`.
//!
//! A `style` case runs its payload through `style_table` and the CSS `css.parse` received through `scope_style`: the
//! decoded text, the kind of node that replaced the element and its text must be what JS left on the DOM, and a
//! payload whose CSS holds CBS syntax must get no table outcome. An error
//! the JS engine raised itself (`TypeError`, `RangeError`) only has to be an error, in the cases
//! [`ENGINE_CASES`] names and no others. A `hints` case runs
//! `asset_image_hints` and applies the table the way the WebView sink does, one `<img>` after another: the attributes,
//! the reservation properties and the registered inlay must be what JS left.

use risunest_ir::budget::{Budget, Limits};
use risunest_ir::text::Text;
use risunest_render::{asset_image_hints, has_cbs_syntax, scope_style, style_table, AssetImage, StyleOutcome};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::{atomic::AtomicBool, Arc};

const CASES: &[u8] = include_bytes!("../../../../tests/fixtures/rust-core/render/post-sanitize.cases.json");
const EXPECTED: &[u8] = include_bytes!("../../../../tests/fixtures/rust-core/render/post-sanitize.expected.json");

#[derive(Deserialize, Clone, Debug)]
#[serde(untagged)]
enum Units {
    Plain(String),
    Units { u: Vec<u16> },
}
impl Units {
    fn units(&self) -> Vec<u16> {
        match self {
            Units::Plain(text) => text.encode_utf16().collect(),
            Units::Units { u } => u.clone(),
        }
    }
}

/// A number, or the `String(...)` of one JSON cannot carry.
#[derive(Deserialize, Clone, Debug)]
#[serde(untagged)]
enum Number {
    Plain(f64),
    Text(String),
}
impl Number {
    fn value(&self) -> f64 {
        match self {
            Number::Plain(value) => *value,
            Number::Text(text) => text.parse().expect("a number"),
        }
    }
}

#[derive(Deserialize)]
struct CaseFile { schema: u32, cases: Vec<Case> }

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Image { url: Units, content_hash: String, mime: String, name: String, size: f64, width: Option<Number>, height: Option<Number> }

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Case {
    id: String,
    kind: String,
    css: Option<Units>,
    payload: Option<String>,
    #[serde(rename = "returnCSSError")]
    return_css_error: Option<bool>,
    images: Option<Vec<Image>>,
    probes: Option<Vec<Units>>,
    reservation: Option<bool>,
}

#[derive(Deserialize)]
struct ExpectedFile {
    schema: u32,
    #[serde(rename = "fixtureSha256")]
    fixture_sha256: String,
    cases: Vec<ExpectedCase>,
}

#[derive(Deserialize)]
struct ExpectedCase { id: String, result: Value }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StyleResult { payload: Units, decoded: Units, outcome: String, text: Units, engine: Option<String> }

/// The cases whose recorded error the JS engine raised itself, which the replay only checks to be errors.
const ENGINE_CASES: [&str; 8] = [
    "selector-engine-star", "selector-engine-caret", "selector-engine-tilde", "selector-engine-pipe", "selector-engine-dollar",
    "selector-engine-value-star", "selector-engine-open-paren", "selector-engine-open-paren-alone",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Probe {
    width: Option<Units>,
    height: Option<Units>,
    size: Option<Units>,
    css_width: String,
    css_height: String,
    slot: Option<String>,
    inlay: Option<Inlay>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Inlay {
    id: Units,
    #[serde(rename = "type")]
    kind: String,
    url: Units,
    mime: String,
    name: String,
    size: f64,
    width: Option<Number>,
    height: Option<Number>,
    object_url: bool,
    source_type: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HintsResult { probes: Vec<Probe> }

fn budget() -> Budget {
    let limits = Limits {
        max_owned_bytes: 1 << 30,
        max_json_bytes: 1 << 24,
        max_text_units: 1 << 24,
        max_values: 1 << 22,
        max_depth: 128,
        max_work: 1 << 30,
    };
    Budget::new(limits, Arc::new(AtomicBool::new(false))).expect("limits")
}

fn text(units: &[u16], budget: &Budget) -> Text { Text::from_units(units, budget).expect("text") }
fn units(value: &Text) -> Vec<u16> { value.units().collect() }
fn show(units: &[u16]) -> String { String::from_utf16_lossy(units) }
fn differ(what: &str, rust: &[u16], js: &[u16]) -> String { format!("{what}\n  rust {:?}\n  js   {:?}", show(rust), show(js)) }

/// The kind and text of an outcome.
fn outcome(found: &StyleOutcome) -> (&'static str, Vec<u16>) {
    match found {
        StyleOutcome::Style(css) => ("style", units(css)),
        StyleOutcome::Fallback(text) => ("fallback", units(text)),
    }
}

fn check_outcome(what: &str, found: &StyleOutcome, recorded: &StyleResult) -> Result<(), String> {
    let (kind, value) = outcome(found);
    if kind != recorded.outcome { return Err(format!("{what}: {kind} {:?}, js {} {:?}", show(&value), recorded.outcome, show(&recorded.text.units()))); }
    if recorded.engine.is_some() { return Ok(()); }
    if value != recorded.text.units() { return Err(differ(what, &value, &recorded.text.units())); }
    Ok(())
}

/// Returns whether the payload's table entry has no outcome, which it must have exactly when its CSS holds CBS syntax:
/// such an entry carries the CSS as written, which is the case's `css`, and `css.parse` received it after CBS.
fn replay_style(case: &Case, recorded: &Value) -> Result<bool, String> {
    let recorded = StyleResult::deserialize(recorded).map_err(|error| error.to_string())?;
    let budget = budget();
    let return_css_error = case.return_css_error.unwrap_or(true);
    let parsed = recorded.decoded.units();
    let scoped = scope_style(&text(&parsed, &budget), return_css_error, &budget).map_err(|error| format!("{error:?}"))?;
    check_outcome("scope_style", &scoped, &recorded)?;
    let payload = text(&recorded.payload.units(), &budget);
    let payloads = [payload.copy(&budget).unwrap(), payload];
    let table = style_table(&payloads, return_css_error, &budget).map_err(|error| format!("{error:?}"))?;
    if table.len() != 1 { return Err(format!("{} table entries for one payload", table.len())); }
    let entry = &table[0];
    if units(entry.payload) != recorded.payload.units() { return Err(differ("payload", &units(entry.payload), &recorded.payload.units())); }
    let decoded = units(&entry.decoded);
    match &entry.outcome {
        None => {
            if !has_cbs_syntax(&entry.decoded) { return Err("no outcome for CSS without CBS syntax".into()); }
            if case.payload.is_some() { return Err("a CBS case encodes its css".into()); }
            let css = case.css.as_ref().ok_or("a CBS case has no css")?.units();
            if decoded != css { return Err(differ("decoded before CBS", &decoded, &css)); }
            Ok(true)
        }
        Some(found) => {
            if has_cbs_syntax(&entry.decoded) { return Err("an outcome for CSS with CBS syntax".into()); }
            if decoded != parsed { return Err(differ("decoded", &decoded, &parsed)); }
            check_outcome("style_table", found, &recorded)?;
            Ok(false)
        }
    }
}

fn base36(mut value: usize) -> String {
    let mut digits = Vec::new();
    loop {
        digits.push(std::char::from_digit((value % 36) as u32, 36).unwrap());
        value /= 36;
        if value == 0 { break; }
    }
    digits.iter().rev().collect()
}

fn same_number(found: Option<f64>, recorded: &Option<Number>) -> bool {
    match (found, recorded) {
        (None, None) => true,
        (Some(found), Some(recorded)) => {
            let recorded = recorded.value();
            (found.is_nan() && recorded.is_nan()) || (found == recorded && found.is_sign_negative() == recorded.is_sign_negative())
        }
        _ => false,
    }
}

fn replay_hints(case: &Case, recorded: &Value) -> Result<(), String> {
    let recorded = HintsResult::deserialize(recorded).map_err(|error| error.to_string())?;
    let budget = budget();
    let images = case.images.as_ref().expect("images");
    let probes = case.probes.as_ref().expect("probes");
    let inputs: Vec<AssetImage> = images.iter().map(|image| AssetImage {
        url: text(&image.url.units(), &budget),
        content_hash: Text::from_str(&image.content_hash, &budget).unwrap(),
        width: image.width.as_ref().map(Number::value),
        height: image.height.as_ref().map(Number::value),
    }).collect();
    let hints = asset_image_hints(&inputs, case.reservation.unwrap_or(false), &budget).map_err(|error| format!("{error:?}"))?;
    if recorded.probes.len() != probes.len() { return Err("probe count".into()); }
    let mut next_slot = 0;
    for (index, (probe, found)) in probes.iter().zip(&recorded.probes).enumerate() {
        let src = probe.units();
        let hint = hints.iter().find(|hint| units(&hint.src) == src);
        let what = |field: &str| format!("probe {index} {field}");
        let attribute = |value: Option<&Text>, recorded: &Option<Units>, field: &str| -> Result<(), String> {
            let value = value.map(units);
            let recorded = recorded.as_ref().map(Units::units);
            if value != recorded { return Err(format!("{}: {:?}, js {:?}", what(field), value.map(|v| show(&v)), recorded.map(|v| show(&v)))); }
            Ok(())
        };
        let dimensions = hint.and_then(|hint| hint.dimensions.as_ref());
        attribute(dimensions.map(|(width, _)| width), &found.width, "width")?;
        attribute(dimensions.map(|(_, height)| height), &found.height, "height")?;
        let reservation = hint.and_then(|hint| hint.reservation.as_ref());
        attribute(reservation.map(|value| &value.size), &found.size, "data-risu-image-size")?;
        let property = |value: Option<&Text>| value.map(|value| show(&units(value))).unwrap_or_default();
        if property(reservation.map(|value| &value.width)) != found.css_width { return Err(what("--risu-image-width")); }
        if property(reservation.map(|value| &value.height)) != found.css_height { return Err(what("--risu-image-height")); }
        match (hint, &found.inlay) {
            (None, None) => {
                if found.slot.is_some() { return Err(what("slot")); }
            }
            (Some(hint), Some(inlay)) => {
                if found.slot.as_deref() != Some(base36(next_slot).as_str()) { return Err(what("slot")); }
                next_slot += 1;
                if units(&hint.inlay_id) != inlay.id.units() { return Err(differ(&what("inlay id"), &units(&hint.inlay_id), &inlay.id.units())); }
                let image = &images[hint.image];
                let source_ok = image.url.units() == inlay.url.units() && image.mime == inlay.mime && image.name == inlay.name && image.size == inlay.size
                    && same_number(inputs[hint.image].width, &inlay.width) && same_number(inputs[hint.image].height, &inlay.height);
                if !source_ok || inlay.kind != "image" || inlay.source_type != "image" || inlay.object_url { return Err(what("inlay source")); }
            }
            (hint, _) => return Err(format!("{}: rust {}, js {}", what("hint"), hint.is_some(), found.inlay.is_some())),
        }
    }
    Ok(())
}

/// The replay runs on a thread with the 8 MiB stack of a stage thread, like the other render replays.
#[test]
fn replays_the_post_sanitize_oracle() {
    std::thread::Builder::new().stack_size(8 << 20).spawn(replay).unwrap().join().unwrap();
}

fn replay() {
    let cases: CaseFile = serde_json::from_slice(CASES).expect("cases");
    let expected: ExpectedFile = serde_json::from_slice(EXPECTED).expect("expected");
    assert_eq!(expected.schema, cases.schema);
    let digest: String = Sha256::digest(CASES).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(expected.fixture_sha256, digest, "regenerate the expected file");
    assert_eq!(expected.cases.len(), cases.cases.len());
    let mut failures = Vec::new();
    let (mut styles, mut cbs, mut hints) = (0, 0, 0);
    let mut engine = Vec::new();
    for (case, recorded) in cases.cases.iter().zip(&expected.cases) {
        assert_eq!(case.id, recorded.id);
        let outcome = match case.kind.as_str() {
            "style" => {
                styles += 1;
                if recorded.result.get("engine").is_some() { engine.push(case.id.as_str()); }
                replay_style(case, &recorded.result).map(|without| if without { cbs += 1 })
            }
            "hints" => {
                hints += 1;
                replay_hints(case, &recorded.result)
            }
            other => panic!("kind {other}"),
        };
        if let Err(error) = outcome { failures.push(format!("{}: {error}", case.id)); }
    }
    if engine != ENGINE_CASES { failures.push(format!("engine-cases: recorded {engine:?}")); }
    assert!(failures.is_empty(), "{} cases differ:\n{}", failures.len(), failures.join("\n"));
    assert!(cbs > 0, "no case covers a payload with CBS syntax");
    println!("post-sanitize oracle: {styles} style cases ({cbs} without an outcome for CBS, {} engine errors), {hints} hint cases", engine.len());
}
