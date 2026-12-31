//! Evaluates text the page holds outside a send and outside the chat screen: editor previews, dialogs, playground pages,
//! slash command arguments and the plugin text API. Each command reads the stored records at one revision, puts the
//! page's unsaved values over them and runs the engines the send uses. No command writes: chat variable writes and
//! message edits come back in order and the page applies the ones its caller wants.

mod cbs;
mod chat_template;
pub(crate) mod display;
mod lore;
mod markdown;
mod records;
mod scripts;

use crate::native_log::{logged_without_detail, CommandFailure};
use crate::persistent_store::StoreError;
use crate::render_display::{store_access, RenderDisplaySessions, WireText};
use crate::render_display_cbs::{DisplayReadError, DisplayZone};
use crate::render_display_regex::WireScriptReply;
use risunest_ir::budget::{Budget, Limits};
use risunest_ir::rng::OsEntropy;
use risunest_ir::stage::StageError;
use risunest_ir::Text;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::sync::{atomic::AtomicBool, Arc};

/// The CBS engine recurses with the nesting of the text.
const STACK_BYTES: usize = 8 << 20;
const OWNED_BYTES: usize = 64 << 20;
/// Markdown holds up to 27 bytes for a character of an image in a text, unless its data is one long run of Base64.
const MARKDOWN_BYTES: usize = 384 << 20;
/// Evaluations that run at once. The others wait, so that a burst of previews holds at most two sets of records.
static RUNNING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
/// How often an evaluation of the latest revision starts again after the store ended the revision it read.
const ATTEMPTS: usize = 4;

fn limits() -> Limits {
    Limits {
        max_owned_bytes: OWNED_BYTES,
        max_json_bytes: OWNED_BYTES,
        // An image in a style is written as hex, two characters for each of its own.
        max_text_units: 32 << 20,
        max_values: 1 << 20,
        max_depth: 128,
        max_work: 1 << 31,
    }
}

/// The WebView state an evaluation reads outside the stored records.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TextHost {
    viewport_width: u32,
    viewport_height: u32,
    browser_language: String,
    app_version: String,
    /// `Date.now()`, or the time a caller fixed for several evaluations.
    current_time: f64,
    time_zone: DisplayZone,
    /// The record of a selected model only the page lists: a plugin's, or one its model registry found.
    plugin_model: Option<serde_json::Value>,
    trigger_id: Option<WireText>,
}

/// `toLocaleDateString()` and `toLocaleTimeString()` of a message's `time`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageTime {
    timestamp: f64,
    date: String,
    time: String,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct TextFailure {
    /// `stale` for a pinned revision the store has left or a store another commit still holds, `missing` for a record that
    /// is not stored, `unsupported` for a text the engine declines, `limit` for one past the resource limits, `rejected` for
    /// a chat template that throws, with its message, and `failed`.
    code: &'static str,
    name: Option<String>,
}

impl CommandFailure for TextFailure {
    fn code(&self) -> Cow<'_, str> { Cow::Borrowed(self.code) }
    fn expected(&self) -> bool { matches!(self.code, "stale" | "missing" | "rejected") }
}

impl From<DisplayReadError> for TextFailure {
    fn from(error: DisplayReadError) -> Self {
        let (code, name) = match error {
            DisplayReadError::Missing("display-stale") => ("stale", None),
            DisplayReadError::Store(error) if error.is_busy() || matches!(error, StoreError::RevisionConflict { .. }) => ("stale", None),
            DisplayReadError::Store(_) => ("failed", Some("store".to_owned())),
            DisplayReadError::Missing(name) => ("missing", Some(name.to_owned())),
            DisplayReadError::Stage(StageError::Unsupported(name)) => ("unsupported", Some(name.into_owned())),
            DisplayReadError::Stage(StageError::Limit(name)) => ("limit", Some(name.into_owned())),
            DisplayReadError::Stage(StageError::Invalid(name)) => ("failed", Some(name.into_owned())),
            DisplayReadError::Stage(_) => ("failed", None),
        };
        Self { code, name }
    }
}

fn optional(value: &Option<WireText>, budget: &Budget) -> Result<Option<Text>, StageError> {
    Ok(value.as_ref().map(|value| value.text(budget)).transpose()?)
}

fn wire_units(units: Vec<u16>) -> WireText {
    match String::from_utf16(&units) {
        Ok(value) => WireText::Text(value),
        Err(_) => WireText::Units { u: units },
    }
}

/// Runs `work` on a fresh budget. Without a pinned revision it starts again when the store has left the one it read.
fn attempt<T>(pinned: bool, mut work: impl FnMut(&Budget) -> Result<T, DisplayReadError>) -> Result<T, TextFailure> {
    let mut left = if pinned { 1 } else { ATTEMPTS };
    loop {
        left -= 1;
        let budget = Budget::new(limits(), Arc::new(AtomicBool::new(false))).map_err(|error| DisplayReadError::from(StageError::from(error)))?;
        match work(&budget) {
            Err(DisplayReadError::Store(StoreError::RevisionConflict { .. }) | DisplayReadError::Missing("display-stale")) if left > 0 => {}
            result => return Ok(result?),
        }
    }
}

async fn on_text_thread<T: Send + 'static>(work: impl FnOnce() -> Result<T, TextFailure> + Send + 'static) -> Result<T, TextFailure> {
    const FAILED: TextFailure = TextFailure { code: "failed", name: None };
    let _permit = RUNNING.acquire().await.map_err(|_| FAILED)?;
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().name("text-service".into()).stack_size(STACK_BYTES)
        .spawn(move || { let _ = sender.send(work()); }).map_err(|_| FAILED)?;
    receiver.await.map_err(|_| FAILED)?
}

#[tauri::command]
pub async fn text_cbs(app: tauri::AppHandle, request: Box<cbs::TextCbsRequest>) -> Result<cbs::TextCbsReply, TextFailure> { let _command = risunest_ir::wait_span!("cmd:text_cbs");
    logged_without_detail("text_cbs", on_text_thread(move || {
        let store = store_access(app);
        attempt(request.target.revision.is_some(), |budget| cbs::evaluate(&store, &request, OsEntropy, budget))
    }).await)
}

/// The `editprocess` scripts of the character, the preset and the selected modules.
#[tauri::command]
pub async fn text_scripts(app: tauri::AppHandle, request: Box<scripts::TextScriptsRequest>) -> Result<scripts::TextScriptsReply, TextFailure> { let _command = risunest_ir::wait_span!("cmd:text_scripts");
    logged_without_detail("text_scripts", on_text_thread(move || {
        let store = store_access(app);
        attempt(request.target.revision.is_some(), |budget| scripts::run(&store, &request, OsEntropy, budget))
    }).await)
}

/// The `editdisplay` scripts on a text of a message. The caller answers each step other than `done` with
/// `text_display_resume`.
#[tauri::command]
pub async fn text_display(app: tauri::AppHandle, sessions: tauri::State<'_, RenderDisplaySessions>, request: Box<display::TextDisplayRequest>)
    -> Result<display::TextDisplayStep, TextFailure> { let _command = risunest_ir::wait_span!("cmd:text_display");
    let sessions = sessions.inner().clone();
    logged_without_detail("text_display", on_text_thread(move || {
        Ok(display::start(&sessions, &store_access(app), &request)?)
    }).await)
}

#[tauri::command]
pub async fn text_display_resume(sessions: tauri::State<'_, RenderDisplaySessions>, session: u32, reply: WireScriptReply)
    -> Result<display::TextDisplayStep, TextFailure> { let _command = risunest_ir::wait_span!("cmd:text_display_resume");
    let sessions = sessions.inner().clone();
    logged_without_detail("text_display_resume", on_text_thread(move || Ok(display::resume(&sessions, session, reply)?)).await)
}

#[tauri::command]
pub async fn text_lore(app: tauri::AppHandle, request: Box<lore::TextLoreRequest>) -> Result<lore::TextLoreReply, TextFailure> { let _command = risunest_ir::wait_span!("cmd:text_lore");
    logged_without_detail("text_lore", on_text_thread(move || {
        let store = store_access(app);
        attempt(request.target.revision.is_some(), |budget| lore::run(&store, &request, OsEntropy, budget))
    }).await)
}

#[tauri::command]
pub async fn text_chat_template(request: Box<chat_template::TextChatTemplateRequest>) -> Result<WireText, TextFailure> { let _command = risunest_ir::wait_span!("cmd:text_chat_template");
    logged_without_detail("text_chat_template", on_text_thread(move || {
        let budget = Budget::new(limits(), Arc::new(AtomicBool::new(false))).map_err(|error| DisplayReadError::from(StageError::from(error)))?;
        chat_template::render(&request, &budget)
    }).await)
}

fn markdown_of(request: &markdown::TextMarkdownRequest) -> Result<Vec<markdown::RenderedMarkdown>, TextFailure> {
    let limits = Limits { max_owned_bytes: MARKDOWN_BYTES, max_json_bytes: MARKDOWN_BYTES, ..limits() };
    let rendered = Budget::new(limits, Arc::new(AtomicBool::new(false))).map_err(StageError::from)
        .and_then(|budget| markdown::render(request, &budget));
    Ok(rendered.map_err(DisplayReadError::from)?)
}

#[tauri::command]
pub async fn text_markdown(request: Box<markdown::TextMarkdownRequest>) -> Result<Vec<markdown::RenderedMarkdown>, TextFailure> { let _command = risunest_ir::wait_span!("cmd:text_markdown");
    logged_without_detail("text_markdown", on_text_thread(move || markdown_of(&request)).await)
}

#[cfg(test)]
mod replay_tests;
#[cfg(test)]
pub(crate) mod tests;
