//! The display render of `parseMarkdownForDisplay` in Rust (`risunest-render`'s `DisplaySession`), behind the display
//! commands. `render_display_start` runs a message up to the first request the WebView answers, `render_display_resume`
//! takes that answer and runs on to the next request or the HTML, and `render_display_cancel` drops a session the page
//! no longer needs. Open sessions live in a capped map that a reload of the main page empties.
//! After sanitizing the HTML the page sends surviving style payloads to `render_display_styles` in one batch.
//! For a streaming row, `render_display_prepare` resolves the first CBS pass before the page checks for a translation.
//! A context with `nativeHistory` leaves the conversation in the store: its messages load when a script asks for them, the
//! row's Lua listeners run here, and the chat variables they write come back with the next script step.
//!
//! Strings travel as JSON strings, or as `{ "u": [...] }` UTF-16 units when they hold an isolated surrogate, which a
//! JSON string cannot carry into Rust.

use crate::native_script::lua_thread::{display::{now, DisplayLua, ListenerRow}, Deadlines};
use crate::persistent_store::{commands::with_store_for_read, PersistentStoreState, StoreError};
use crate::render_display_cbs::history::{Conversations, CurrentHistory, History, StoreAccess, StoredConversation};
use crate::render_display_cbs::{DisplayHost, DisplayPrepared, DisplayReadError, DisplayRecords};
use crate::render_display_context::{DisplayAssets, DisplayAssetSettings, DisplayContext, DisplayRow, StyleTarget};
use crate::render_display_regex::{prepare_display, DisplayListeners, DisplayPass, DisplayScriptHost, WireReads, WireScriptReply, WireScriptStep};
use crate::text_service::display::TextPasses;
use risunest_ir::budget::{Budget, Limits};
use risunest_ir::stage::{HostRequest, StageError, Step};
use risunest_ir::Text;
use risunest_render::{
    AssetPath, AssetTag, DisplayCharacter, DisplayMode, DisplayReply, DisplayRequest, DisplaySession, DisplayStep, HighlightKind, InlayEntry,
    InlayKind, InlaySource, JsEngine, QuoteSettings, RenderError, StyleOutcome, ThoughtMode, UnicodeVersion,
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tauri::Manager;

/// Sessions waiting for an answer. The oldest restartable render is dropped past this cap.
const MAX_SESSIONS: usize = 64;
/// The Markdown rules recurse with the nesting of the source.
const STACK_BYTES: usize = 8 << 20;
/// What one render may own, including its stored records and script state.
const SESSION_BYTES: usize = 64 << 20;
/// The total includes a full reservation for running renders and continuations that cannot be safely restarted.
const TOTAL_BYTES: usize = 256 << 20;

/// One budget covers the stored records, both asset passes, scripts, Markdown and any sanitized styles.
fn limits(session_bytes: usize) -> Limits {
    Limits {
        max_owned_bytes: session_bytes,
        max_json_bytes: session_bytes,
        // An image in a style is written as hex, two characters for each of its own.
        max_text_units: 32 << 20,
        max_values: 1 << 20,
        max_depth: 128,
        max_work: 1 << 31,
    }
}

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(untagged)]
pub enum WireText {
    Text(String),
    Units { u: Vec<u16> },
}

impl WireText {
    pub(crate) fn text(&self, budget: &Budget) -> Result<Text, RenderError> {
        Ok(match self {
            WireText::Text(value) => Text::from_str(value, budget)?,
            WireText::Units { u } => Text::from_units(u, budget)?,
        })
    }

    pub(crate) fn of(text: &Text) -> WireText {
        if let Some(value) = text.as_unicode() {
            return WireText::Text(value.to_owned());
        }
        let units: Vec<u16> = text.units().collect();
        match String::from_utf16(&units) {
            Ok(value) => WireText::Text(value),
            Err(_) => WireText::Units { u: units },
        }
    }
}

fn texts(list: &[WireText], budget: &Budget) -> Result<Vec<Text>, RenderError> {
    list.iter().map(|value| value.text(budget)).collect()
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum WireStyle {
    Css { css: WireText },
    Fallback { fallback: WireText },
    Decoded { decoded: WireText },
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum WireStyleBatch {
    Plain(Vec<WireStyle>),
    Row { styles: Vec<WireStyle>, #[serde(flatten)] reads: WireReads },
}

fn wire_style(outcome: &StyleOutcome) -> WireStyle {
    match outcome {
        StyleOutcome::Style(css) => WireStyle::Css { css: WireText::of(css) },
        StyleOutcome::Fallback(text) => WireStyle::Fallback { fallback: WireText::of(text) },
    }
}

fn optional(value: &Option<WireText>, budget: &Budget) -> Result<Option<Text>, RenderError> {
    value.as_ref().map(|value| value.text(budget)).transpose()
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WireMode {
    Normal,
    Back,
    Pretranslate,
    Notrim,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WireThoughtMode {
    Off,
    Recent,
    Collapsed,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WireUnicode {
    Before16,
    Unicode16,
    Unicode17,
    From18,
}

impl WireUnicode {
    fn version(self) -> UnicodeVersion {
        match self {
            WireUnicode::Before16 => UnicodeVersion::Before16,
            WireUnicode::Unicode16 => UnicodeVersion::Unicode16,
            WireUnicode::Unicode17 => UnicodeVersion::Unicode17,
            WireUnicode::From18 => UnicodeVersion::From18,
        }
    }
}

/// The WebView's probes, as `JsEngine` describes them.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WireJsEngine {
    case_unicode: Option<WireUnicode>,
    segmenter: Option<WireUnicode>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WireQuotes {
    custom_quotes: bool,
    custom_quotes_data: Option<[WireText; 4]>,
    unformat_quotes: bool,
    blockquote_styling: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WireCharacter {
    asset_width: Option<f64>,
    chat_id: f64,
    cha_id: WireText,
    character_image: Option<WireText>,
    user_image: Option<WireText>,
    sources_throw: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderDisplayPrepareRequest {
    epoch: u32,
    context: Box<DisplayContext>,
    host: DisplayHost,
    /// The text of a row whose history Rust reads. A native delivery brings its own.
    text: Option<WireText>,
    /// `text` is the custom HTML around the row.
    #[serde(default)]
    markup: bool,
}

/// A `DisplayRequest`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RenderDisplayRequest {
    epoch: Option<u32>,
    context: Option<Box<DisplayContext>>,
    /// Omitted when the page wants the exact delivery already in the transient row.
    text: Option<WireText>,
    mode: WireMode,
    character: Option<WireCharacter>,
    hide_all_images: bool,
    first_slot: Option<u64>,
    image_reservation: bool,
    thought_mode: WireThoughtMode,
    cot: WireText,
    tool_called: WireText,
    error: WireText,
    quotes: WireQuotes,
    js: WireJsEngine,
}

impl RenderDisplayRequest {
    fn request(&self, row: Option<&DisplayRow>, budget: &Budget) -> Result<DisplayRequest, RenderError> {
        let character = match &self.character {
            Some(character) => Some(DisplayCharacter {
                asset_width: character.asset_width,
                chat_id: character.chat_id,
                cha_id: character.cha_id.text(budget)?,
                character_image: optional(&character.character_image, budget)?,
                user_image: optional(&character.user_image, budget)?,
                sources_throw: character.sources_throw,
            }),
            None => None,
        };
        let quotes = &self.quotes;
        let data = match &quotes.custom_quotes_data {
            Some([a, b, c, d]) => Some([a.text(budget)?, b.text(budget)?, c.text(budget)?, d.text(budget)?]),
            None => None,
        };
        Ok(DisplayRequest {
            text: match &self.text {
                Some(text) => text.text(budget)?,
                None => row.ok_or(RenderError::Unsupported("display-live"))?.delivery_text(budget)?
                    .ok_or(RenderError::Unsupported("display-live"))?,
            },
            mode: match self.mode {
                WireMode::Normal => DisplayMode::Normal,
                WireMode::Back => DisplayMode::Back,
                WireMode::Pretranslate => DisplayMode::Pretranslate,
                WireMode::Notrim => DisplayMode::Notrim,
            },
            character,
            hide_all_images: self.hide_all_images,
            first_slot: self.first_slot,
            image_reservation: self.image_reservation,
            thought_mode: match self.thought_mode {
                WireThoughtMode::Off => ThoughtMode::Off,
                WireThoughtMode::Recent => ThoughtMode::Recent,
                WireThoughtMode::Collapsed => ThoughtMode::Collapsed,
            },
            cot: self.cot.text(budget)?,
            tool_called: self.tool_called.text(budget)?,
            error: self.error.text(budget)?,
            quotes: QuoteSettings::from_settings(quotes.custom_quotes, data, quotes.unformat_quotes, quotes.blockquote_styling, budget)?,
            js: JsEngine {
                case_unicode: self.js.case_unicode.map(WireUnicode::version),
                segmenter: self.js.segmenter.map(WireUnicode::version),
            },
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WireAssetPath {
    src_paths: Vec<WireText>,
    ext: Option<WireText>,
}

/// A stored inlay as `getInlayRenderSources` describes it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireInlay {
    id: WireText,
    #[serde(rename = "type")]
    kind: String,
    mime: WireText,
    width: Option<f64>,
    height: Option<f64>,
}

/// A `DisplayReply`, tagged with the kind of the step it answers.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum RenderDisplayReply {
    AssetLookups { found: Vec<Option<WireAssetPath>> },
    AssetUrls { urls: Vec<WireText> },
    RunScripts {
        live: bool,
        host: DisplayHost,
        scripts: DisplayScriptHost,
        previous_id: Option<WireText>,
        scriptstate: Option<serde_json::Value>,
        /// Only for a live pass over a history that Rust reads.
        history: Option<CurrentHistory>,
        /// `Date.now()` when the view asked for the row.
        requested_at: Option<f64>,
        #[serde(default)]
        inline_images: bool,
    },
    ScriptReply { value: WireScriptReply },
    Scripts { text: Option<WireText> },
    Inlays { inlays: Vec<WireInlay> },
    Math { values: Vec<Option<WireText>> },
    Highlights { values: Vec<Option<WireText>> },
}

impl RenderDisplayReply {
    fn reply(&self, scripts: &mut Scripts, budget: &Budget) -> Result<DisplayReply, StageError> { let _span = risunest_ir::span!("display.wire-reply");
        Ok(match self {
            RenderDisplayReply::RunScripts { .. } | RenderDisplayReply::ScriptReply { .. } => {
                return Err(wrong_reply());
            }
            RenderDisplayReply::AssetLookups { found } => DisplayReply::AssetLookups(
                found.iter().map(|found| found.as_ref().map(|found| -> Result<AssetPath, RenderError> {
                    Ok(AssetPath { src_paths: texts(&found.src_paths, budget)?, ext: optional(&found.ext, budget)? })
                }).transpose()).collect::<Result<_, _>>()?,
            ),
            RenderDisplayReply::AssetUrls { urls } => DisplayReply::AssetUrls(texts(urls, budget)?),
            RenderDisplayReply::Scripts { text } => DisplayReply::Scripts(match text {
                Some(text) => text.text(budget)?,
                None => match scripts {
                    Scripts::Stored { row, .. } => row.delivery_text(budget)?,
                    Scripts::Native { delivered: Some(text), .. } => Some(text.copy(budget)?),
                    _ => None,
                }.ok_or_else(wrong_reply)?,
            }),
            RenderDisplayReply::Inlays { inlays } => DisplayReply::Inlays(inlays.iter().map(|inlay| -> Result<InlayEntry, RenderError> {
                let kind = match inlay.kind.as_str() {
                    "image" => InlayKind::Image,
                    "video" => InlayKind::Video,
                    "audio" => InlayKind::Audio,
                    _ => InlayKind::Signature,
                };
                Ok(InlayEntry {
                    id: inlay.id.text(budget)?,
                    source: InlaySource { kind, mime: inlay.mime.text(budget)?, width: inlay.width, height: inlay.height },
                })
            }).collect::<Result<_, _>>()?),
            RenderDisplayReply::Math { values } => DisplayReply::Math(values.iter().map(|value| optional(value, budget)).collect::<Result<_, _>>()?),
            RenderDisplayReply::Highlights { values } => {
                DisplayReply::Highlights(values.iter().map(|value| optional(value, budget)).collect::<Result<_, _>>()?)
            }
        })
    }
}

#[derive(Debug, Serialize, PartialEq)]
pub struct WireLookup {
    tag: &'static str,
    name: WireText,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct WireUrlRequest {
    path: WireText,
    image: bool,
}

/// A highlight.js call: one per placeholder of a language the app loads.
#[derive(Debug, Serialize, PartialEq)]
pub struct WireHighlight {
    language: &'static str,
    code: WireText,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct WireRegistration {
    slot: u64,
    id: WireText,
}

/// A `DisplayStep`, with the values the host reads.
#[derive(Debug, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum WireStep {
    AssetLookups { pass: usize, lookups: Vec<WireLookup> },
    AssetUrls { pass: usize, requests: Vec<WireUrlRequest> },
    Scripts { text: WireText },
    ScriptStep { value: WireScriptStep },
    Inlays { ids: Vec<WireText> },
    Math { tex: Vec<WireText> },
    Highlights { blocks: Vec<WireHighlight> },
    Done { html: WireText, registrations: Vec<WireRegistration>, trim: bool, style_history: bool },
}

fn tag_name(tag: AssetTag) -> &'static str {
    match tag {
        AssetTag::Raw => "raw",
        AssetTag::Path => "path",
        AssetTag::Img => "img",
        AssetTag::Image => "image",
        AssetTag::Video => "video",
        AssetTag::Audio => "audio",
        AssetTag::Bgm => "bgm",
        AssetTag::Bg => "bg",
        AssetTag::Emotion => "emotion",
        AssetTag::Asset => "asset",
        AssetTag::VideoImg => "video-img",
        AssetTag::Source => "source",
    }
}

fn wire_step(step: &DisplayStep) -> WireStep {
    let list = |values: &[Text]| values.iter().map(WireText::of).collect();
    match step {
        DisplayStep::AssetLookups { pass, lookups } => WireStep::AssetLookups {
            pass: *pass,
            lookups: lookups.iter().map(|lookup| WireLookup { tag: tag_name(lookup.tag), name: WireText::of(&lookup.name) }).collect(),
        },
        DisplayStep::AssetUrls { pass, requests } => WireStep::AssetUrls {
            pass: *pass,
            requests: requests.iter().map(|request| WireUrlRequest { path: WireText::of(&request.path), image: request.image }).collect(),
        },
        DisplayStep::Scripts(text) => WireStep::Scripts { text: WireText::of(text) },
        DisplayStep::Inlays(ids) => WireStep::Inlays { ids: list(ids) },
        DisplayStep::Math(tex) => WireStep::Math { tex: list(tex) },
        DisplayStep::Highlights(found) => WireStep::Highlights {
            blocks: found.iter().filter_map(|highlight| match highlight.kind {
                HighlightKind::Language { language, .. } => Some(WireHighlight { language, code: WireText::of(&highlight.code) }),
                _ => None,
            }).collect(),
        },
        DisplayStep::Done(output) => WireStep::Done {
            html: WireText::of(&output.html),
            registrations: output.registrations.iter().map(|entry| WireRegistration { slot: entry.slot, id: WireText::of(&entry.id) }).collect(),
            trim: output.trim,
            style_history: output.style_history,
        },
    }
}

/// The next step and the session that waits for its answer. A completed row with styles retains only its script
/// context until the page submits the sanitized payloads or cancels. After a host effect a failure cannot be retried.
#[derive(Debug, Serialize, PartialEq)]
#[serde(untagged)]
pub enum RenderDisplayResponse {
    Prepared { text: WireText, #[serde(flatten)] reads: WireReads },
    Step { session: Option<u32>, step: WireStep },
    Continued { script: WireScriptStep, response: Box<RenderDisplayResponse> },
    Declined { declined: &'static str },
    Failed { failed: &'static str },
}

fn stopped(error: StageError) -> RenderDisplayResponse {
    match error {
        StageError::Unsupported(Cow::Borrowed(declined)) => RenderDisplayResponse::Declined { declined },
        StageError::Limit(_) | StageError::Cancelled => RenderDisplayResponse::Failed { failed: "budget" },
        _ => RenderDisplayResponse::Failed { failed: "display" },
    }
}

fn read_error(error: DisplayReadError) -> StageError {
    match error {
        DisplayReadError::Stage(error) => error,
        DisplayReadError::Missing(name) => StageError::Unsupported(name.into()),
        // The page asks again, as after any other change that met the read.
        DisplayReadError::Store(error) if error.is_busy() || matches!(error, StoreError::RevisionConflict { .. }) => StageError::Unsupported("display-stale".into()),
        DisplayReadError::Store(_) => StageError::Invalid("display-store".into()),
    }
}

/// `error`, or the store failure that stopped the reads of `stored`.
fn read_failure(stored: Option<&Arc<StoredConversation>>, error: StageError) -> StageError {
    match stored { Some(stored) => read_error(stored.failure(error)), None => error }
}

fn wrong_reply() -> StageError { StageError::Unsupported("display-reply".into()) }

const NO_ROOM: RenderDisplayResponse = RenderDisplayResponse::Declined { declined: "display-memory" };
const STALE: RenderDisplayResponse = RenderDisplayResponse::Declined { declined: "display-session" };

enum Scripts {
    Page,
    Stored { records: Box<DisplayRecords>, row: DisplayRow, input: Option<Text> },
    /// `delivered` is the text of a live reply as the page got it. An answer without a text means that one, also after
    /// the pass has edited the row.
    Native { pass: Box<DisplayPass>, awaiting_host: bool, delivered: Option<Text>, inline_images: bool },
}

/// What a row whose history Rust reads needs to run its own listeners.
struct NativeRow {
    shared: Arc<Shared>,
    row: ListenerRow,
    chat_id: Option<String>,
    /// The row is a live reply that continues the last message.
    replaces_tail: bool,
    started: f64,
}

struct Entry {
    session: Option<Box<DisplaySession>>,
    native: Option<NativeRow>,
    assets: Option<DisplayAssets>,
    asset_settings: DisplayAssetSettings,
    style_target: Option<StyleTarget>,
    scripts: Scripts,
    budget: Budget,
    cancel: Arc<AtomicBool>,
}

impl Entry {
    // Lua and plugins may have committed by the time the answer arrives. After the HTML handoff only the
    // original row context can finish its styles. Keep room to resume both, even under competing starts.
    fn protected(&self) -> bool {
        self.session.is_none() || matches!(self.scripts, Scripts::Native { awaiting_host: true, .. })
    }

    fn advance(&mut self, mut step: DisplayStep) -> Result<WireStep, StageError> { let _span = risunest_ir::span!("display.advance");
        while let DisplayStep::AssetLookups { lookups, .. } = &step {
            let assets = match &mut self.assets {
                Some(assets) => assets,
                None => {
                    let (lists, input) = match &mut self.scripts {
                        Scripts::Page => break,
                        Scripts::Stored { records, .. } => (records.history.as_ref().map(History::lists), &records.input),
                        Scripts::Native { pass, .. } => (pass.history().map(History::lists), pass.input()),
                    };
                    self.assets.insert(DisplayAssets::new(input, lists, self.asset_settings, &self.budget)?)
                }
            };
            let found = assets.resolve(lookups, &self.budget)?;
            step = self.session.as_mut().ok_or_else(wrong_reply)?.resume(DisplayReply::AssetLookups(found), &self.budget)?;
        }
        let wire = wire_step(&step);
        match step {
            DisplayStep::Scripts(text) => {
                if let Scripts::Stored { input, .. } = &mut self.scripts { *input = Some(text); }
            }
            DisplayStep::Done(output) => {
                self.session = None;
                self.assets = None;
                if !output.style_history { self.scripts = Scripts::Page; }
            }
            _ => {}
        }
        Ok(wire)
    }

    /// The conversation the row reads from the store.
    fn stored(&mut self) -> Option<Arc<StoredConversation>> {
        let history = match &mut self.scripts {
            Scripts::Page => None,
            Scripts::Stored { records, .. } => records.history.as_ref(),
            Scripts::Native { pass, .. } => pass.history(),
        };
        history.map(|history| history.stored().clone())
    }

    fn resume(&mut self, reply: RenderDisplayReply) -> Result<WireStep, StageError> {
        let mut stored = self.stored();
        self.answer(reply, &mut stored).map_err(|error| read_failure(stored.as_ref(), error))
    }

    fn render_script(&mut self, text: &WireText) -> Result<WireStep, StageError> {
        let reply = DisplayReply::Scripts(text.text(&self.budget)?);
        let step = self.session.as_mut().ok_or_else(wrong_reply)?.resume(reply, &self.budget)?;
        self.advance(step)
    }

    fn answer(&mut self, reply: RenderDisplayReply, conversation: &mut Option<Arc<StoredConversation>>) -> Result<WireStep, StageError> {
        let session = self.session.as_mut().ok_or_else(wrong_reply)?;
        let budget = &self.budget;
        let step = match reply {
            RenderDisplayReply::RunScripts { live, host, scripts, previous_id, scriptstate, history, requested_at, inline_images } => {
                if !matches!(self.scripts, Scripts::Stored { input: Some(_), .. }) { return Err(wrong_reply()); }
                if history.is_some() && !(live && self.native.is_some()) { return Err(wrong_reply()); }
                let Scripts::Stored { mut records, row, input: Some(text) } = std::mem::replace(&mut self.scripts, Scripts::Page)
                    else { return Err(wrong_reply()) };
                let delivered = row.delivery_text(budget)?;
                if let (Some(current), Some(native), Some(open)) = (history, &self.native, &records.history) {
                    let mut renewed = open.renew(&native.shared.conversations, &current, budget).map_err(read_error)?;
                    *conversation = Some(renewed.stored().clone());
                    match row {
                        DisplayRow::Stored(index) => if !renewed.is_message(index, native.chat_id.as_deref())? {
                            return Err(StageError::Unsupported("display-stale".into()));
                        },
                        // The reply is the last message, and the conversation does not hold it yet.
                        DisplayRow::Delivered(_) => {
                            let tail = usize::try_from(native.row.index).map_err(|_| StageError::Unsupported("display-live".into()))?;
                            let follows = renewed.len() == tail + usize::from(native.replaces_tail);
                            if !follows || (native.replaces_tail && !renewed.is_message(tail, native.chat_id.as_deref())?) {
                                return Err(StageError::Unsupported("display-live".into()));
                            }
                            if native.replaces_tail { renewed.pop(budget)?; }
                        }
                        _ => {}
                    }
                    let stored = renewed.stored().clone();
                    drop(records);
                    records = Box::new(stored.display(renewed, budget).map_err(read_error)?);
                }
                // The page acquires the display lock after the asset pass. A previous row may just have committed.
                if let Some(state) = scriptstate { records.override_scriptstate(&state, budget).map_err(read_error)?; }
                if live { self.style_target = None; }
                let previous = optional(&previous_id, budget)?;
                let mut pass = DisplayPass::new(*records, &host, &scripts, previous, live, budget)?;
                if let Some(native) = self.native.as_ref().filter(|_| live) {
                    pass = pass.with_listeners(DisplayListeners { engine: native.shared.lua.clone(), row: native.row.clone(),
                        requested: requested_at.unwrap_or(native.started), cancel: self.cancel.clone() });
                }
                let mut pass = Box::new(pass);
                let step = pass.start(row.row(), &text, budget)?;
                self.scripts = Scripts::Native { pass, awaiting_host: false, delivered, inline_images };
                step
            }
            RenderDisplayReply::ScriptReply { value } => {
                let Scripts::Native { pass, awaiting_host: true, .. } = &mut self.scripts else { return Err(wrong_reply()) };
                pass.resume(value, budget)?
            }
            other => {
                if matches!(self.scripts, Scripts::Native { awaiting_host: true, .. }) { return Err(wrong_reply()); }
                let step = session.resume(other.reply(&mut self.scripts, budget)?, budget)?;
                if matches!(other, RenderDisplayReply::Scripts { .. }) && matches!(self.scripts, Scripts::Stored { .. }) {
                    // The page took over under its display lock. Resolve any new assets and styles on that same view.
                    self.scripts = Scripts::Page;
                    self.assets = None;
                    self.style_target = None;
                }
                return self.advance(step);
            }
        };
        let mut variables = Vec::new();
        if let Scripts::Native { pass, awaiting_host, .. } = &mut self.scripts {
            *awaiting_host = matches!(step, Step::NeedsHost(_));
            // A plugin hook reads the conversation, so the listeners' writes have to be in it by then.
            if matches!(step, Step::NeedsHost(HostRequest::PluginHook { .. })) { variables = pass.take_variables(); }
        }
        Ok(WireStep::ScriptStep { value: WireScriptStep::from_step(step, variables)? })
    }

    fn styles(self, payloads: &[WireText], return_css_error: bool) -> Option<WireStyleBatch> {
        if self.session.is_some() { return None; }
        let Scripts::Native { mut pass, awaiting_host: false, .. } = self.scripts else { return None };
        let payloads = texts(payloads, &self.budget).ok()?;
        let outcomes = pass.styles(&payloads, return_css_error, &self.budget).ok()?;
        let styles = outcomes.iter().map(wire_style).collect();
        let reads = pass.take_reads();
        self.budget.check().ok()?;
        Some(WireStyleBatch::Row { styles, reads })
    }
}

#[derive(Default)]
struct Sessions {
    epoch: u32,
    next_id: u32,
    waiting: BTreeMap<u32, Entry>,
    /// The cancel flags of the renders that run now, by session.
    running: BTreeMap<u32, Arc<AtomicBool>>,
}

impl Sessions {
    /// Protected entries are already bounded by the total budget (four at most).
    fn keep(&mut self, id: u32, entry: Entry) {
        self.waiting.insert(id, entry);
        while self.waiting.len() > MAX_SESSIONS {
            let Some((&id, _)) = self.waiting.iter().find(|(_, entry)| !entry.protected()) else { break };
            if let Some(oldest) = self.waiting.remove(&id) { oldest.cancel.store(true, Ordering::Relaxed); }
        }
    }

    /// Whether one more render fits in the total beside what the waiting sessions hold and the renders that run.
    fn admits(&self, caps: Caps) -> bool {
        let held = self.waiting.values().fold(0usize, |held, entry| {
            held.saturating_add(if entry.protected() { caps.session } else { entry.budget.owned_bytes() })
        });
        held.saturating_add(caps.session.saturating_mul(self.running.len() + 1)) <= caps.total
    }
}

#[derive(Debug, Clone, Copy)]
struct Caps {
    /// Each render's `max_owned_bytes`.
    session: usize,
    total: usize,
}

struct Shared {
    caps: Caps,
    sessions: Mutex<Sessions>,
    conversations: Conversations,
    lua: Arc<DisplayLua>,
    /// The script passes over a text of a message that wait for the page.
    texts: Mutex<TextPasses>,
}

/// The open display render sessions of the main page.
#[derive(Clone)]
pub struct RenderDisplaySessions(Arc<Shared>);

impl Default for RenderDisplaySessions {
    fn default() -> Self {
        Self::new(SESSION_BYTES, TOTAL_BYTES, Deadlines::default())
    }
}

/// A render among those that run. It leaves `running` however it ends, a panic included.
struct Run {
    sessions: RenderDisplaySessions,
    id: u32,
    cancel: Arc<AtomicBool>,
    left: bool,
}

impl Drop for Run {
    fn drop(&mut self) {
        if !self.left {
            self.sessions.lock().running.remove(&self.id);
        }
    }
}

impl RenderDisplaySessions {
    #[cfg(test)]
    fn with_caps(session: usize, total: usize) -> Self { Self::new(session, total, Deadlines::default()) }

    fn new(session: usize, total: usize, deadlines: Deadlines) -> Self {
        Self(Arc::new(Shared { caps: Caps { session, total }, sessions: Mutex::default(), conversations: Conversations::default(),
            lua: Arc::new(DisplayLua::new(deadlines)), texts: Mutex::default() }))
    }

    fn lock(&self) -> MutexGuard<'_, Sessions> {
        self.0.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ends every session, for a page that has started loading again. A render that runs stops at its next check
    /// and counts against the total until then.
    pub fn reset_renderer_session(&self) {
        let mut sessions = self.lock();
        sessions.epoch = sessions.epoch.wrapping_add(1);
        for entry in std::mem::take(&mut sessions.waiting).into_values() {
            entry.cancel.store(true, Ordering::Relaxed);
        }
        for cancel in sessions.running.values() {
            cancel.store(true, Ordering::Relaxed);
        }
        drop(sessions);
        std::mem::take(&mut *self.texts()).cancel();
        self.0.conversations.reset();
        self.0.lua.reset();
    }

    /// Lets go of what is kept for the next displays, since a suspended app is ended sooner the more memory it holds.
    pub(crate) fn release_kept_records(&self) { self.0.conversations.release(); }

    pub(crate) fn texts(&self) -> MutexGuard<'_, TextPasses> { self.0.texts.lock().unwrap_or_else(PoisonError::into_inner) }

    fn epoch(&self) -> u32 { self.lock().epoch }

    fn begin(&self) -> Result<(Run, Budget), RenderDisplayResponse> {
        self.begin_at(None)
    }

    /// Test the document id under the same lock that registers the render. A queued start from a previous
    /// document must not create a waiting session after reset.
    fn begin_at(&self, epoch: Option<u32>) -> Result<(Run, Budget), RenderDisplayResponse> {
        let cancel = Arc::new(AtomicBool::new(false));
        let Ok(budget) = Budget::new(limits(self.0.caps.session), cancel.clone()) else {
            return Err(RenderDisplayResponse::Failed { failed: "budget" });
        };
        let mut sessions = self.lock();
        if epoch.is_some_and(|epoch| epoch != sessions.epoch) {
            return Err(STALE);
        }
        if !sessions.admits(self.0.caps) {
            return Err(NO_ROOM);
        }
        sessions.next_id = sessions.next_id.wrapping_add(1);
        let id = sessions.next_id;
        sessions.running.insert(id, cancel.clone());
        Ok((Run { sessions: self.clone(), id, cancel, left: false }, budget))
    }

    #[cfg(test)]
    fn start(&self, request: RenderDisplayRequest) -> RenderDisplayResponse {
        self.start_with(request, |_, _| panic!("use start_stored for a row with context"))
    }

    #[cfg(test)]
    fn start_stored(&self, request: RenderDisplayRequest, store: &mut crate::persistent_store::PersistentStore) -> RenderDisplayResponse {
        self.start_with(request, |context, budget| context.read(store, budget))
    }

    pub(crate) fn load(&self, context: &DisplayContext, store: &StoreAccess, budget: &Budget) -> Result<(DisplayRecords, DisplayRow), DisplayReadError> { let _span = risunest_ir::span!("display.load");
        context.load(store, &self.0.conversations, budget)
    }

    /// Where the listeners of a row run, `None` when the page runs them.
    pub(crate) fn listeners(&self, context: &DisplayContext, requested: Option<f64>, cancel: Arc<AtomicBool>) -> Option<DisplayListeners> {
        Some(DisplayListeners { engine: self.0.lua.clone(), row: context.listener_row()?, requested: requested.unwrap_or_else(now), cancel })
    }

    fn prepare_with(&self, request: RenderDisplayPrepareRequest,
        read: impl FnOnce(&DisplayContext, &Budget) -> Result<(DisplayRecords, DisplayRow), DisplayReadError>) -> RenderDisplayResponse { let _span = risunest_ir::span!("display.prepare");
        let (_run, budget) = match self.begin_at(Some(request.epoch)) {
            Ok(start) => start,
            Err(response) => return response,
        };
        let prepare = || -> Result<RenderDisplayResponse, StageError> {
            let (records, row) = read(&request.context, &budget).map_err(read_error)?;
            let text = match &request.text {
                Some(text) if records.history.is_some() => text.text(&budget)?,
                Some(_) => return Err(StageError::Unsupported("display-history".into())),
                None => row.delivery_text(&budget)?.ok_or(StageError::Unsupported("display-live".into()))?,
            };
            let stored = records.history.as_ref().map(|history| history.stored().clone());
            let (text, reads) = prepare_display(records, &request.host, row.row(), &text, request.markup, &budget)
                .map_err(|error| read_failure(stored.as_ref(), error))?;
            let text = WireText::of(&text);
            budget.check()?;
            Ok(RenderDisplayResponse::Prepared { text, reads })
        };
        prepare().unwrap_or_else(stopped)
    }

    fn start_with(&self, request: RenderDisplayRequest,
        read: impl FnOnce(&DisplayContext, &Budget) -> Result<(DisplayRecords, DisplayRow), DisplayReadError>) -> RenderDisplayResponse { let _span = risunest_ir::span!("display.start");
        let (run, budget) = match self.begin_at(request.epoch) {
            Ok(start) => start,
            Err(response) => return response,
        };
        let stored = match request.context.as_deref().map(|context| read(context, &budget)).transpose() {
            Ok(stored) => stored,
            Err(error) => return stopped(read_error(error)),
        };
        self.render_start(run, budget, request, stored)
    }

    // A detached render has no stored script context. Decode the page's distinct payloads on a fresh budget.
    fn styles(&self, payloads: &[WireText], return_css_error: bool) -> Option<Vec<WireStyle>> {
        let (_run, budget) = self.begin().ok()?;
        let payloads = texts(payloads, &budget).ok()?;
        let table = risunest_render::style_table(&payloads, return_css_error, &budget).ok()?;
        Some(table.into_iter().map(|entry| match entry.outcome {
            Some(outcome) => wire_style(&outcome),
            None => WireStyle::Decoded { decoded: WireText::of(&entry.decoded) },
        }).collect())
    }

    fn session_styles(&self, id: u32, payloads: &[WireText], return_css_error: bool) -> Option<WireStyleBatch> {
        let (_run, entry) = self.take(id).ok()?;
        entry.styles(payloads, return_css_error)
    }

    fn session_styles_with(&self, id: u32, payloads: &[WireText], return_css_error: bool,
        read: impl FnOnce(&StyleTarget, &Budget) -> Result<(Vec<risunest_ir::Value>, DisplayPrepared), DisplayReadError>)
        -> Option<WireStyleBatch> { let _span = risunest_ir::span!("display.session_styles");
        let (_run, mut entry) = self.take(id).ok()?;
        if entry.session.is_some() { return None; }
        let Scripts::Native { pass, awaiting_host: false, .. } = &mut entry.scripts else { return None };
        match read(entry.style_target.as_ref()?, &entry.budget) {
            Ok((messages, prepared)) => pass.replace_history(messages, prepared),
            // Only a detached capture can request more rows. If the store has since advanced, use the page's
            // original projection for style CBS. No style has run yet and the scripts are never repeated.
            Err(DisplayReadError::Store(StoreError::RevisionConflict { .. })) => {
                let mut styles = Vec::with_capacity(payloads.len());
                for payload in texts(payloads, &entry.budget).ok()? {
                    let decoded = risunest_render::decode_style_hex(&payload, &entry.budget).ok()?;
                    styles.push(if risunest_render::has_cbs_syntax(&decoded) {
                        WireStyle::Decoded { decoded: WireText::of(&decoded) }
                    } else {
                        wire_style(&risunest_render::scope_style(&decoded, return_css_error, &entry.budget).ok()?)
                    });
                }
                entry.budget.check().ok()?;
                return Some(WireStyleBatch::Row { styles, reads: WireReads::default() });
            }
            Err(_) => return None,
        }
        entry.styles(payloads, return_css_error)
    }

    fn render_start(&self, run: Run, budget: Budget, request: RenderDisplayRequest, stored: Option<(DisplayRecords, DisplayRow)>)
        -> RenderDisplayResponse { let _span = risunest_ir::span!("display.render_start");
        let started = request.request(stored.as_ref().map(|(_, row)| row), &budget)
            .and_then(|request| DisplaySession::start(request, &budget));
        let style_target = request.context.as_deref().and_then(DisplayContext::style_target);
        let native = request.context.as_deref().and_then(|context| Some(NativeRow { shared: self.0.clone(), row: context.listener_row()?,
            chat_id: context.chat_id().map(str::to_owned), replaces_tail: context.replaces_tail(), started: now() }));
        let asset_settings = request.context.as_deref().map(DisplayContext::asset_settings).unwrap_or_default();
        drop(request);
        let (session, step) = match started {
            Ok(start) => start,
            Err(error) => return stopped(error.into()),
        };
        let scripts = match stored {
            Some((records, row)) => Scripts::Stored { records: Box::new(records), row, input: None },
            None => Scripts::Page,
        };
        let mut entry = Entry { session: Some(Box::new(session)), native, assets: None, asset_settings, style_target, scripts, budget, cancel: run.cancel.clone() };
        let stored = entry.stored();
        let result = entry.advance(step).map_err(|error| read_failure(stored.as_ref(), error));
        self.finish(run, entry, result)
    }

    fn resume(&self, id: u32, reply: RenderDisplayReply) -> RenderDisplayResponse {
        let (run, mut entry) = match self.take(id) {
            Ok(taken) => taken,
            Err(response) => return response,
        };
        let result = entry.resume(reply);
        // The page needs the writes and reads, but a large picture can go straight into the Markdown pass.
        // Preserve the scripted source for recovery if another host step or a failure intervenes.
        let mut script = match result {
            Ok(WireStep::ScriptStep { value }) if matches!(entry.scripts, Scripts::Native { inline_images: true, .. }) => value,
            other => return self.finish(run, entry, other),
        };
        let source = match &script {
            WireScriptStep::Done { text: Some(text @ WireText::Text(source)), dynamic_assets: false, .. }
                if source.len() >= 4096 && source.contains("data:image/") => text,
            _ => return self.finish(run, entry, Ok(WireStep::ScriptStep { value: script })),
        };
        let stored = entry.stored();
        let next = entry.render_script(source).map_err(|error| read_failure(stored.as_ref(), error));
        let response = self.finish(run, entry, next);
        if matches!(&response, RenderDisplayResponse::Step { step: WireStep::Done { registrations, .. }, .. } if registrations.is_empty()) {
            if let WireScriptStep::Done { text, .. } = &mut script { *text = None; }
        }
        RenderDisplayResponse::Continued { script, response: Box::new(response) }
    }

    /// Takes a waiting session out of the map while a resume runs it. A session that does not fit beside the
    /// renders that run ends.
    fn take(&self, id: u32) -> Result<(Run, Entry), RenderDisplayResponse> {
        let mut sessions = self.lock();
        let Some(entry) = sessions.waiting.remove(&id) else {
            return Err(STALE);
        };
        if !sessions.admits(self.0.caps) {
            entry.cancel.store(true, Ordering::Relaxed);
            return Err(NO_ROOM);
        }
        sessions.running.insert(id, entry.cancel.clone());
        let cancel = entry.cancel.clone();
        Ok((Run { sessions: self.clone(), id, cancel, left: false }, entry))
    }

    /// Ends a render, keeping its session while it waits for another answer, unless a cancel or a reload came first.
    fn finish(&self, mut run: Run, entry: Entry, result: Result<WireStep, StageError>) -> RenderDisplayResponse {
        // A reply of another kind leaves the request open, as the session does.
        let open = match &result {
            Ok(WireStep::Done { .. }) => matches!(entry.scripts, Scripts::Native { .. }),
            Ok(_) | Err(StageError::Unsupported(Cow::Borrowed("display-reply"))) => true,
            Err(_) => false,
        };
        let response = match result {
            Ok(step) => RenderDisplayResponse::Step { session: open.then_some(run.id), step },
            Err(error) => stopped(error),
        };
        let mut sessions = self.lock();
        sessions.running.remove(&run.id);
        run.left = true;
        if run.cancel.load(Ordering::Relaxed) {
            return match response {
                RenderDisplayResponse::Step { .. } => RenderDisplayResponse::Failed { failed: "budget" },
                other => other,
            };
        }
        if open {
            sessions.keep(run.id, entry);
        }
        response
    }

    fn cancel(&self, id: u32) {
        let mut sessions = self.lock();
        if let Some(entry) = sessions.waiting.remove(&id) {
            entry.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(cancel) = sessions.running.get(&id) {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// Runs `work` on its own thread with room for the Markdown rules' recursion.
async fn on_render_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("render-display".into())
        .stack_size(STACK_BYTES)
        .spawn(move || {
            let _ = sender.send(work());
            crate::heap_trim::soon();
        })
        .map_err(|_| "render_display_worker_failed".to_string())?;
    receiver.await.map_err(|_| "render_display_worker_failed".to_string())
}

#[tauri::command]
pub fn render_display_epoch(state: tauri::State<'_, RenderDisplaySessions>) -> u32 { let _command = risunest_ir::wait_span!("cmd:render_display_epoch");
    state.epoch()
}

pub(crate) fn store_access<R: tauri::Runtime>(app: tauri::AppHandle<R>) -> StoreAccess {
    Arc::new(move |read| with_store_for_read(&app.state::<PersistentStoreState>(), |store| Ok(read(store)))?)
}

#[tauri::command]
pub async fn render_display_prepare(app: tauri::AppHandle, state: tauri::State<'_, RenderDisplaySessions>, request: RenderDisplayPrepareRequest)
    -> Result<RenderDisplayResponse, String> { let _command = risunest_ir::wait_span!("cmd:render_display_prepare");
    let sessions = state.inner().clone();
    crate::native_log::logged_without_detail("render_display_prepare", on_render_thread(move || {
        sessions.prepare_with(request, |context, budget| sessions.load(context, &store_access(app), budget))
    }).await)
}

#[tauri::command]
pub async fn render_display_start(app: tauri::AppHandle, state: tauri::State<'_, RenderDisplaySessions>, request: RenderDisplayRequest)
    -> Result<RenderDisplayResponse, String> { let _command = risunest_ir::wait_span!("cmd:render_display_start");
    if request.epoch.is_none() { return Ok(STALE); }
    let sessions = state.inner().clone();
    crate::native_log::logged_without_detail("render_display_start", on_render_thread(move || {
        sessions.start_with(request, |context, budget| sessions.load(context, &store_access(app), budget))
    }).await)
}

#[tauri::command]
pub async fn render_display_resume(state: tauri::State<'_, RenderDisplaySessions>, session: u32, reply: RenderDisplayReply)
    -> Result<RenderDisplayResponse, String> { let _command = risunest_ir::wait_span!("cmd:render_display_resume");
    let sessions = state.inner().clone();
    crate::native_log::logged_without_detail("render_display_resume", on_render_thread(move || sessions.resume(session, reply)).await)
}

#[tauri::command]
pub async fn render_display_styles(app: tauri::AppHandle, state: tauri::State<'_, RenderDisplaySessions>, session: Option<u32>,
    payloads: Vec<WireText>, return_css_error: bool, prepared: Option<Vec<usize>>, searches: Option<Vec<String>>,
    complete: Option<bool>) -> Result<Option<WireStyleBatch>, String> { let _command = risunest_ir::wait_span!("cmd:render_display_styles");
    let sessions = state.inner().clone();
    crate::native_log::logged_without_detail("render_display_styles", on_render_thread(move || match session {
        Some(id) if prepared.is_some() || complete == Some(true) => {
            sessions.session_styles_with(id, &payloads, return_css_error, |target, budget| {
                with_store_for_read(&app.state::<PersistentStoreState>(), |store| {
                    Ok(target.read(store, prepared, searches.unwrap_or_default(), budget))
                })?
            })
        }
        Some(id) => sessions.session_styles(id, &payloads, return_css_error),
        None => sessions.styles(&payloads, return_css_error).map(WireStyleBatch::Plain),
    }).await)
}

#[tauri::command]
pub async fn render_display_cancel(state: tauri::State<'_, RenderDisplaySessions>, session: u32) -> Result<(), String> { let _command = risunest_ir::wait_span!("cmd:render_display_cancel");
    state.cancel(session);
    Ok(())
}

#[cfg(test)]
#[path = "render_display_tests.rs"]
pub(crate) mod tests;
