//! The last TS step of the native content import, run by `risunest-formats` when the prepared receipt is read: the card
//! mapping `mapPreparedNativeCharacterCard`, the module `activatePreparedNativeModuleContent` appends for a RISUM module,
//! and for a card imported as a module, the character mapping and the module converted from it. The receipt carries the
//! character or module TS would store, as the exact text `JSON.stringify` gives for it, or the reason the port declined;
//! TS maps the content itself only where the port does not answer. A `-0` therefore arrives as `0` where the TS mapping
//! keeps `-0` in memory; the stored record is the same.
//!
//! A PNG card is still decoded in TS, which also stages its inline payloads and asks for an RCC password. The port
//! decodes plain base64 metadata the same way to map it; an RCC envelope declines, and a card with an inline payload is
//! one the mapping finds invalid, so TS maps both.

use super::{content_cancelled, NativeJobError, PreparedContent, PreparedContentFormat};
use base64::alphabet::STANDARD as STANDARD_ALPHABET;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::DecodePaddingMode;
use base64::Engine as _;
use risunest_formats::card_import::{map_prepared_card, PreparedAsset, PreparedCard};
use risunest_formats::database_defaults::import_hypa_v3_preset;
use risunest_formats::ids::{Ids, RandomIds};
use risunest_formats::module_import::{
    map_lorebook_editor_json, map_module_json_with_location, map_prepared_risum, map_regex_editor_json,
    module_from_mapped_card, ModuleJsonLocation,
};
use risunest_ir::json::{parse_json, stringify};
use risunest_ir::rng::OsEntropy;
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, Limits, Text, Value};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::sync::{atomic::AtomicBool, Arc};

// One card's metadata is at most 128 MiB; a card whose mapping needs more falls back to TS.
pub(super) const MAPPING_LIMITS: Limits = Limits { max_owned_bytes: 1 << 28, max_json_bytes: 1 << 27, max_text_units: 1 << 27,
    max_values: 1 << 24, max_depth: 128, max_work: usize::MAX / 4 };

// Decoding invalid UTF-8 and converting external rows can expand a content file beyond its input size.
const EDITOR_JSON_LIMITS: Limits = Limits {
    max_owned_bytes: 1 << 29, max_json_bytes: 1 << 29, max_text_units: 1 << 28, ..MAPPING_LIMITS
};

// The core crate's deep copies assume a stage thread's stack at `max_depth`; blocking pool threads have less.
pub(super) const MAPPING_STACK_BYTES: usize = 8 << 20;

// A larger card or RISUM module is mapped in TS alone, and a larger exported module keeps the RISUM job's own metadata
// layout. The release build's mapping time and peak memory grow linearly with the card, to about 200 ms and 185 MiB at
// 24 MiB; by 32 MiB `MAPPING_LIMITS` declines a text-heavy exported module after doing most of the work.
pub(super) const MAX_MAPPED_CARD_BYTES: usize = 24 << 20;
pub(super) const MODULE_JSON_COMPATIBILITY: &str = "compatibility-required";

/// What the content was picked for, which the content import request names: a card imported as a module is also
/// converted. A RISUM module is a module either way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ContentDestination {
    #[default]
    Character,
    Module,
    ModuleJson,
    LorebookJson,
    RegexJson,
    TriggerJson,
    HypaV3PresetJson,
}

/// What `native_file_job_prepared_content` returns: the prepared content and the port's mapping of it, and for a card
/// imported as a module, the module converted from that mapping.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PreparedContentReceipt {
    #[serde(flatten)]
    pub(crate) content: PreparedContent,
    pub(crate) native_mapping: NativeMapping,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) native_module_mapping: Option<NativeMapping>,
}

/// `{"outcome": "mapped", "character": …}` for a card, `{"outcome": "mapped", "module": …}` for a RISUM module or a
/// card's converted module.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
pub(crate) enum NativeMapping {
    Mapped(Mapped),
    Declined { reason: DeclineReason, name: String },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Mapped {
    Character(Box<RawValue>),
    Module(Box<RawValue>),
    Entries(Box<RawValue>),
    Scripts(Box<RawValue>),
    Triggers(Box<RawValue>),
    Preset(Box<RawValue>),
}

/// The `StageError` kind, or `Failed` when the input or the output could not cross to or from the port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum DeclineReason {
    Unsupported,
    Invalid,
    Limit,
    Cancelled,
    Host,
    Failed,
}

pub(crate) fn receipt(mut content: PreparedContent, destination: ContentDestination) -> PreparedContentReceipt {
    match content.format {
        PreparedContentFormat::LorebookJson => return editor_receipt(content, Mapped::Entries, "lorebookJson"),
        PreparedContentFormat::HypaV3PresetJson => return editor_receipt(content, Mapped::Preset, "hypaV3PresetJson"),
        PreparedContentFormat::RegexJson => return editor_receipt(content, Mapped::Scripts, "regexJson"),
        PreparedContentFormat::TriggerJson => return editor_receipt(content, Mapped::Triggers, "triggerJson"),
        _ => {}
    }
    if content.format == PreparedContentFormat::ModuleJson {
        let native_mapping = content.metadata.as_object_mut()
            .and_then(|metadata| metadata.remove("module"))
            .and_then(|module| serde_json::value::to_raw_value(&module).ok())
            .map_or_else(|| declined(DeclineReason::Failed, "moduleJson"), |module| {
                NativeMapping::Mapped(Mapped::Module(module))
            });
        return PreparedContentReceipt { content, native_mapping, native_module_mapping: None };
    }
    let (native_mapping, native_module_mapping) = map_content(&content, destination, &mut RandomIds(OsEntropy));
    PreparedContentReceipt { content, native_mapping, native_module_mapping }
}

fn editor_receipt(mut content: PreparedContent, mapped: fn(Box<RawValue>) -> Mapped, name: &str) -> PreparedContentReceipt {
    let serialized = std::mem::replace(&mut content.metadata, serde_json::json!({}));
    let native_mapping = match serialized {
        serde_json::Value::String(rows) => mapping(Ok(rows), mapped, name),
        _ => declined(DeclineReason::Failed, name),
    };
    PreparedContentReceipt { content, native_mapping, native_module_mapping: None }
}

#[derive(Clone, Copy)]
pub(super) enum EditorJson {
    Lorebook,
    Regex,
    Trigger,
    HypaV3Preset,
}

fn trigger_rows(parsed: Value, budget: &Budget) -> Result<Value, StageError> {
    let invalid = || StageError::Invalid(Cow::Borrowed("triggerJson"));
    let Value::Array(rows) = &parsed else { return Err(invalid()) };
    for row in rows.as_slice() {
        if row.get(b"comment", budget)?.is_none() || row.get(b"type", budget)?.is_none()
            || !matches!(row.get(b"conditions", budget)?, Some(Value::Array(_)))
            || !matches!(row.get(b"effect", budget)?, Some(Value::Array(_)))
        {
            return Err(invalid());
        }
    }
    Ok(parsed)
}

impl EditorJson {
    pub(super) fn format(self) -> PreparedContentFormat {
        match self {
            Self::Lorebook => PreparedContentFormat::LorebookJson,
            Self::Regex => PreparedContentFormat::RegexJson,
            Self::Trigger => PreparedContentFormat::TriggerJson,
            Self::HypaV3Preset => PreparedContentFormat::HypaV3PresetJson,
        }
    }

    pub(super) fn prepare(self, bytes: &[u8], cancel: Arc<AtomicBool>) -> Result<serde_json::Value, NativeJobError> {
        let error = |error| self.format_error(error);
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("editor-json-mapping".into())
                .stack_size(MAPPING_STACK_BYTES)
                .spawn_scoped(scope, || {
                    let budget = Budget::new(EDITOR_JSON_LIMITS, cancel).map_err(|err| error(err.into()))?;
                    let rows = {
                        // File.text() strips one UTF-8 BOM in the trigger editor.
                        let bytes = match self {
                            Self::Trigger => bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes),
                            _ => bytes,
                        };
                        let input = String::from_utf8_lossy(bytes);
                        let parsed = parse_json(&input, &budget).map_err(|err| error(err.into()))?;
                        match self {
                            Self::Lorebook => map_lorebook_editor_json(parsed, &budget),
                            Self::Regex => map_regex_editor_json(parsed, &budget),
                            Self::Trigger => trigger_rows(parsed, &budget),
                            Self::HypaV3Preset => import_hypa_v3_preset(&parsed, &budget),
                        }
                        .map_err(error)?
                    };
                    let rows = json_text(&rows, &budget, "editorJson").map_err(|refusal| match refusal {
                        Refusal::Stage(err) => error(err),
                        Refusal::Failed(_) => self.invalid_input(),
                    })?;
                    budget.check().map_err(|err| error(err.into()))?;
                    Ok(serde_json::Value::String(rows))
                })
                .map_err(|error| NativeJobError::new("store-error", error.to_string()))?
                .join()
                .map_err(|_| NativeJobError::new("store-error", "Editor JSON mapping worker panicked"))?
        })
    }

    pub(super) fn limit_error(self) -> NativeJobError {
        match self {
            Self::Lorebook => NativeJobError::new("native-lorebook-import-limit", "Lorebook JSON exceeds native import limits"),
            Self::HypaV3Preset => NativeJobError::new("native-hypa-preset-import-limit", "HypaV3 preset exceeds native import limits"),
            Self::Regex => NativeJobError::new("native-regex-import-limit", "Regex JSON exceeds native import limits"),
            Self::Trigger => NativeJobError::new("native-trigger-import-limit", "Trigger JSON exceeds native import limits"),
        }
    }

    fn invalid_input(self) -> NativeJobError {
        let message = match self {
            Self::Lorebook => "Lorebook JSON or its entries are invalid",
            Self::Regex => "Regex JSON or its scripts are invalid",
            Self::Trigger => "Trigger JSON or its rows are invalid",
            Self::HypaV3Preset => "HypaV3 preset JSON is invalid",
        };
        NativeJobError::new("invalid-input", message)
    }

    fn format_error(self, error: StageError) -> NativeJobError {
        match error {
            StageError::Cancelled => content_cancelled(),
            StageError::Limit(_) => self.limit_error(),
            StageError::Invalid(name) if matches!(self, Self::HypaV3Preset) && name == "hypaPresetEnvelope" =>
                NativeJobError::new("invalid-hypa-preset-file", "Invalid HypaV3 preset file"),
            StageError::Invalid(name) if matches!(self, Self::Regex) && name == "regexEnvelope" =>
                NativeJobError::new("invalid-regex-file", "File invaid or corrupted"),
            StageError::Invalid(_) | StageError::Unsupported(_) => self.invalid_input(),
            _ => NativeJobError::new("store-error", "Editor JSON mapping failed"),
        }
    }
}

pub(super) fn module_json_compatibility() -> NativeJobError {
    NativeJobError::new(MODULE_JSON_COMPATIBILITY, "Module JSON requires the compatibility importer")
}

pub(super) fn prepare_module_json(
    bytes: &[u8],
    cancel: Arc<AtomicBool>,
) -> Result<serde_json::Value, NativeJobError> {
    let input = std::str::from_utf8(bytes).map_err(|_| module_json_compatibility())?;
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("module-json-mapping".into())
            .stack_size(MAPPING_STACK_BYTES)
            .spawn_scoped(scope, || {
                let budget = Budget::new(MAPPING_LIMITS, cancel)
                    .map_err(|error| module_json_format_error(error.into()))?;
                let parsed = parse_json(input, &budget)
                    .map_err(|error| module_json_format_error(error.into()))?;
                let (module, location) = map_module_json_with_location(
                    &parsed, &mut RandomIds(OsEntropy), &budget,
                )
                .map_err(module_json_format_error)?;
                drop(parsed);
                let text = json_text(&module, &budget, "moduleJson").map_err(|refusal| match refusal {
                    Refusal::Stage(error) => module_json_format_error(error),
                    Refusal::Failed(_) => module_json_compatibility(),
                })?;
                drop(module);
                if text.len() > MAX_MAPPED_CARD_BYTES {
                    return Err(module_json_compatibility());
                }
                let module = serde_json::from_str::<serde_json::Value>(&text)
                    .map_err(|_| module_json_compatibility())?;
                budget.check().map_err(|error| module_json_format_error(error.into()))?;
                let kind = match location {
                    ModuleJsonLocation::Module => "module",
                    ModuleJsonLocation::ModuleFromLorebook => "module-from-lorebook",
                };
                Ok(serde_json::json!({ "location": { "kind": kind }, "module": module }))
            })
            .map_err(|error| NativeJobError::new("store-error", error.to_string()))?
            .join()
            .map_err(|_| NativeJobError::new("store-error", "Module JSON mapping worker panicked"))?
    })
}

fn module_json_format_error(error: StageError) -> NativeJobError {
    match error {
        StageError::Cancelled => content_cancelled(),
        StageError::Invalid(name) if name == "stdioMcp" => NativeJobError::new(
            "stdio-module-import-blocked", "Modules with a stdio MCP server cannot be imported",
        ),
        StageError::Invalid(_) | StageError::Unsupported(_) | StageError::Limit(_) => {
            module_json_compatibility()
        }
        _ => NativeJobError::new("store-error", "Module JSON mapping failed"),
    }
}

/// The port's mapping of a prepared JSON, PNG or CharX card, or of a RISUM module, and for a card imported as a module,
/// the module converted from the mapped card.
pub(crate) fn map_content(
    content: &PreparedContent,
    destination: ContentDestination,
    ids: &mut (dyn Ids + Send),
) -> (NativeMapping, Option<NativeMapping>) {
    map_content_within(content, destination, ids, MAX_MAPPED_CARD_BYTES)
}

/// [`map_content`] with a content size above which the port declines before it reads the content.
fn map_content_within(
    content: &PreparedContent,
    destination: ContentDestination,
    ids: &mut (dyn Ids + Send),
    max_card_bytes: usize,
) -> (NativeMapping, Option<NativeMapping>) {
    let risum = content.format == PreparedContentFormat::RisuModule;
    let converted = !risum && destination == ContentDestination::Module;
    let both = |mapping: NativeMapping| (mapping.clone(), converted.then_some(mapping));
    if card_bytes(content, max_card_bytes).is_none() {
        return both(declined(DeclineReason::Limit, if risum { "moduleBytes" } else { "cardBytes" }));
    }
    let outcome = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("card-mapping".into())
            .stack_size(MAPPING_STACK_BYTES)
            .spawn_scoped(scope, || match (risum, converted) {
                (true, _) => (map_module(content, ids), None),
                (false, true) => map_card_module(content, ids),
                (false, false) => (map_card(content, ids), None),
            })
            .map(|thread| thread.join())
    });
    match outcome {
        Ok(Ok(mappings)) => mappings,
        Ok(Err(_)) => both(declined(DeclineReason::Failed, "panic")),
        Err(_) => both(declined(DeclineReason::Failed, "thread")),
    }
}

fn map_card(content: &PreparedContent, ids: &mut dyn Ids) -> NativeMapping {
    mapping(mapped_text(content, ids), Mapped::Character, "characterJson")
}

fn map_module(content: &PreparedContent, ids: &mut dyn Ids) -> NativeMapping {
    mapping(mapped_module_text(content, ids), Mapped::Module, "moduleJson")
}

// The character, as for a card imported as one, and the module `activatePreparedNativeModuleContent` converts from it.
// A card the mapping declines declines both; a conversion that declines leaves the character mapped.
fn map_card_module(content: &PreparedContent, ids: &mut dyn Ids) -> (NativeMapping, Option<NativeMapping>) {
    let declined_both = |refusal: Refusal| {
        let declined = refused(refusal);
        (declined.clone(), Some(declined))
    };
    let budget = match Budget::new(MAPPING_LIMITS, Arc::new(AtomicBool::new(false))) {
        Ok(budget) => budget,
        Err(error) => return declined_both(error.into()),
    };
    let character = match mapped_character(content, ids, &budget) {
        Ok(character) => character,
        Err(refusal) => return declined_both(refusal),
    };
    let module = module_from_mapped_card(&character, ids, &budget)
        .map_err(Refusal::from)
        .and_then(|module| json_text(&module, &budget, "moduleText"));
    (
        mapping(json_text(&character, &budget, "characterText"), Mapped::Character, "characterJson"),
        Some(mapping(module, Mapped::Module, "moduleJson")),
    )
}

fn mapping(text: Result<String, Refusal>, mapped: fn(Box<RawValue>) -> Mapped, failed: &str) -> NativeMapping {
    match text.map(RawValue::from_string) {
        Ok(Ok(value)) => NativeMapping::Mapped(mapped(value)),
        Ok(Err(_)) => declined(DeclineReason::Failed, failed),
        Err(refusal) => refused(refusal),
    }
}

fn refused(refusal: Refusal) -> NativeMapping {
    match refusal {
        Refusal::Stage(error) => declined_by(error),
        Refusal::Failed(name) => declined(DeclineReason::Failed, name),
    }
}

enum Refusal {
    Stage(StageError),
    Failed(&'static str),
}

impl From<StageError> for Refusal {
    fn from(error: StageError) -> Self { Self::Stage(error) }
}

impl From<risunest_ir::Error> for Refusal {
    fn from(error: risunest_ir::Error) -> Self { Self::Stage(error.into()) }
}

fn mapped_text(content: &PreparedContent, ids: &mut dyn Ids) -> Result<String, Refusal> {
    let budget = Budget::new(MAPPING_LIMITS, Arc::new(AtomicBool::new(false)))?;
    let character = mapped_character(content, ids, &budget)?;
    json_text(&character, &budget, "characterText")
}

// The input TS's `mapPreparedNativeContent` builds from the validated receipt: the card, each asset's token and
// logical ID, the portrait and the CharX module. The receipt crosses IPC as JSON text, so the card and the module are
// what `JSON.parse` gives TS for the text they are written as; a PNG card is what TS decodes from its metadata.
fn mapped_character(content: &PreparedContent, ids: &mut dyn Ids, budget: &Budget) -> Result<Value, Refusal> {
    let card = match content.format {
        PreparedContentFormat::PngCard => png_card(&content.metadata, budget)?,
        _ => parse_json(&serde_json::to_string(&content.metadata).map_err(|_| Refusal::Failed("cardJson"))?, budget)?,
    };
    let module = match &content.module {
        Some(module) => Some(parse_json(&serde_json::to_string(module).map_err(|_| Refusal::Failed("moduleJson"))?, budget)?),
        None => None,
    };
    let pairs = content
        .assets
        .iter()
        .map(|asset| Ok((Text::from_str(&asset.token, budget)?, Text::from_str(&asset.logical_id, budget)?)))
        .collect::<Result<Vec<_>, risunest_ir::Error>>()?;
    let assets: Vec<PreparedAsset<'_>> =
        pairs.iter().map(|(token, logical_id)| PreparedAsset { token, logical_id }).collect();
    let portrait = content.portrait_logical_id.as_deref().map(|id| Text::from_str(id, budget)).transpose()?;
    let input = PreparedCard { card: &card, assets: &assets, portrait_logical_id: portrait.as_ref(), module: module.as_ref() };
    Ok(map_prepared_card(&input, ids, budget)?)
}

// The input TS's RISUM activation reads from the validated receipt: the module metadata as `JSON.parse` gives it for
// the text the receipt writes, and each asset's logical ID by its position, which the receipt validator holds equal to
// its index.
fn mapped_module_text(content: &PreparedContent, ids: &mut dyn Ids) -> Result<String, Refusal> {
    let budget = Budget::new(MAPPING_LIMITS, Arc::new(AtomicBool::new(false)))?;
    let metadata = parse_json(&serde_json::to_string(&content.metadata).map_err(|_| Refusal::Failed("moduleJson"))?, &budget)?;
    let logical_ids =
        content.assets.iter().map(|asset| Text::from_str(&asset.logical_id, &budget)).collect::<Result<Vec<_>, _>>()?;
    let logical_ids: Vec<&Text> = logical_ids.iter().collect();
    let module = map_prepared_risum(&metadata, &logical_ids, ids, &budget)?;
    json_text(&module, &budget, "moduleText")
}

fn json_text(value: &Value, budget: &Budget, failed: &'static str) -> Result<String, Refusal> {
    let text = stringify(value, budget)?.ok_or(Refusal::Failed(failed))?;
    match text.as_unicode() {
        Some(text) => Ok(text.to_owned()),
        None => String::from_utf16(&text.units().collect::<Vec<_>>()).map_err(|_| Refusal::Failed(failed)),
    }
}

// `Buffer.from(value, 'base64')` over text `isStandardBase64` accepts, which ignores the bits after the last byte.
const PNG_METADATA_BASE64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD_ALPHABET,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
);

const UTF8_BOM: &[u8] = &[0xef, 0xbb, 0xbf];

/// `decodePreparedNativePngCardMetadata` (`src/ts/storage/nativePngCardAdapter.ts`) up to the inline payload staging,
/// for metadata that is no RCC envelope: `ccv3 ?? chara`, standard base64 of UTF-8 JSON (a leading BOM dropped as
/// `TextDecoder` drops it), and a v2 card's numeric `character_version` as its JS string.
fn png_card(metadata: &serde_json::Value, budget: &Budget) -> Result<Value, Refusal> {
    let decline = |name: &'static str| Refusal::Stage(StageError::Invalid(Cow::Borrowed(name)));
    let selected = selected_png_metadata(metadata).ok_or_else(|| decline("pngMetadata"))?;
    if selected.starts_with("rcc||") {
        return Err(Refusal::Stage(StageError::Unsupported(Cow::Borrowed("rcc"))));
    }
    if !is_standard_base64(selected) {
        return Err(decline("pngBase64"));
    }
    let bytes = PNG_METADATA_BASE64.decode(selected).map_err(|_| decline("pngBase64"))?;
    let text = std::str::from_utf8(bytes.strip_prefix(UTF8_BOM).unwrap_or(&bytes)).map_err(|_| decline("pngUtf8"))?;
    let mut card = parse_json(text, budget)?;
    drop(bytes);
    normalize_v2_character_version(&mut card, budget)?;
    Ok(card)
}

/// `metadata.ccv3 ?? metadata.chara`, the text chunk TS decodes, when it is a string.
fn selected_png_metadata(metadata: &serde_json::Value) -> Option<&str> {
    let present = |key: &str| metadata.get(key).filter(|value| !value.is_null());
    present("ccv3").or_else(|| present("chara"))?.as_str()
}

/// `isStandardBase64`: nonempty, a multiple of four, the standard alphabet, and `=` only to pad a partial last group.
fn is_standard_base64(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return false;
    }
    let padding = if bytes.ends_with(b"==") { 2 } else { usize::from(bytes.ends_with(b"=")) };
    let content = bytes.len() - padding;
    bytes[..content].iter().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
        && match padding { 0 => true, 1 => content % 4 == 3, _ => content % 4 == 2 }
}

/// `normalizeV2CharacterVersion`: a v2 card's numeric `data.character_version` becomes `characterVersion.toString()`.
fn normalize_v2_character_version(card: &mut Value, budget: &Budget) -> Result<(), risunest_ir::Error> {
    if !matches!(card.get(b"spec", budget)?, Some(Value::Text(spec)) if spec.equals_ascii(b"chara_card_v2")) {
        return Ok(());
    }
    let Value::Object(entries) = card else { return Ok(()) };
    let Some((_, Value::Object(data))) = entries.as_mut_slice().iter_mut().find(|(key, _)| key.equals_ascii(b"data")) else {
        return Ok(());
    };
    if let Some((_, version)) = data.as_mut_slice().iter_mut().find(|(key, _)| key.equals_ascii(b"character_version")) {
        if matches!(version, Value::Number(_)) {
            *version = Value::Text(version.to_text(budget)?);
        }
    }
    Ok(())
}

/// The content's size as JSON text, or `None` above `max_bytes`, where counting stops: the receipt's card or module
/// metadata and CharX module as the IPC response writes them, or the decoded length of a PNG card's selected metadata.
fn card_bytes(content: &PreparedContent, max_bytes: usize) -> Option<usize> {
    if content.format == PreparedContentFormat::PngCard {
        let size = selected_png_metadata(&content.metadata).map_or(0, |text| text.len() / 4 * 3);
        return (size <= max_bytes).then_some(size);
    }
    struct Count {
        written: usize,
        max_bytes: usize,
    }
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.written = self.written.saturating_add(bytes.len());
            if self.written > self.max_bytes {
                return Err(std::io::Error::other("content exceeds the mapped size"));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    let mut count = Count { written: 0, max_bytes };
    serde_json::to_writer(&mut count, &content.metadata).ok()?;
    if let Some(module) = &content.module {
        serde_json::to_writer(&mut count, module).ok()?;
    }
    Some(count.written)
}

fn declined(reason: DeclineReason, name: &str) -> NativeMapping {
    NativeMapping::Declined { reason, name: name.to_owned() }
}

fn declined_by(error: StageError) -> NativeMapping {
    match error {
        StageError::Unsupported(name) => declined(DeclineReason::Unsupported, &name),
        StageError::Invalid(name) => declined(DeclineReason::Invalid, &name),
        StageError::Limit(name) => declined(DeclineReason::Limit, &name),
        StageError::Cancelled => declined(DeclineReason::Cancelled, ""),
        StageError::Host(message) => declined(DeclineReason::Host, &String::from_utf16_lossy(&message)),
        _ => declined(DeclineReason::Failed, "stage"),
    }
}

#[cfg(test)]
#[path = "card_mapping_tests.rs"]
mod tests;
