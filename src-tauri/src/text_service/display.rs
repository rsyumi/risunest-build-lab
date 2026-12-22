//! The `editdisplay` pass over a text that is not the display of a message, such as one translated part of it. The page
//! runs the plugin listeners, and the Lua ones unless it lets Rust read the history, so a pass waits between two calls.

use super::{limits, optional};
use crate::render_display::{RenderDisplaySessions, WireText};
use crate::render_display_cbs::history::StoreAccess;
use crate::render_display_cbs::{DisplayHost, DisplayReadError};
use crate::render_display_context::{DisplayContext, DisplayRow};
use crate::render_display_regex::{DisplayPass, DisplayScriptHost, DisplayScriptOutput, WireScriptReply, WireScriptStep};
use risunest_ir::stage::{HostRequest, StageError, Step};
use risunest_ir::Budget;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Passes that wait for a listener. Newer ones replace those the page has given up.
const WAITING: usize = 8;

/// The passes of one page load.
#[derive(Default)]
pub(crate) struct TextPasses { last: u32, waiting: BTreeMap<u32, (DisplayPass, Budget)>, cancel: Arc<AtomicBool> }

impl TextPasses {
    /// Ends the passes that run now as well, so that none of them waits for a page that is gone.
    pub(crate) fn cancel(self) { self.cancel.store(true, Ordering::Relaxed); }

    fn keep(&mut self, pass: DisplayPass, budget: Budget) -> u32 {
        while self.waiting.len() >= WAITING { self.waiting.pop_first(); }
        self.last = self.last.wrapping_add(1);
        self.waiting.insert(self.last, (pass, budget));
        self.last
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TextDisplayRequest {
    /// The message the text belongs to.
    context: Box<DisplayContext>,
    host: DisplayHost,
    text: WireText,
    live: bool,
    scripts: DisplayScriptHost,
    previous_id: Option<WireText>,
    /// The page's chat variables, in place of the stored ones.
    scriptstate: Option<serde_json::Value>,
    /// When the view asked for the text, which orders its listeners against an earlier timeout.
    requested_at: Option<f64>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct TextDisplayStep {
    /// The pass that waits for the answer to a step other than `done`.
    pub(super) session: Option<u32>,
    pub(super) step: WireScriptStep,
}

fn advance(sessions: &RenderDisplaySessions, mut pass: DisplayPass, step: Step<DisplayScriptOutput>, budget: &Budget)
    -> Result<TextDisplayStep, DisplayReadError> {
    let waits = matches!(step, Step::NeedsHost(_));
    // A plugin hook reads the conversation, so the listeners' writes have to be in it by then.
    let variables = if matches!(step, Step::NeedsHost(HostRequest::PluginHook { .. })) { pass.take_variables() } else { Vec::new() };
    let step = WireScriptStep::from_step(step, variables)?;
    budget.check().map_err(StageError::from)?;
    let session = waits.then(|| sessions.texts().keep(pass, budget.clone()));
    Ok(TextDisplayStep { session, step })
}

pub(super) fn start(sessions: &RenderDisplaySessions, store: &StoreAccess, request: &TextDisplayRequest) -> Result<TextDisplayStep, DisplayReadError> {
    let cancel = sessions.texts().cancel.clone();
    let budget = &Budget::new(limits(), cancel.clone()).map_err(StageError::from)?;
    let (mut records, row) = sessions.load(&request.context, store, budget)?;
    if let Some(state) = &request.scriptstate { records.override_scriptstate(state, budget)?; }
    // The scripts of a delivered reply never run live listeners.
    if request.live && matches!(row, DisplayRow::Delivered(_)) { return Err(StageError::Unsupported("display-live".into()).into()); }
    let previous = optional(&request.previous_id, budget)?;
    let text = request.text.text(budget).map_err(StageError::from)?;
    let mut pass = DisplayPass::new(records, &request.host, &request.scripts, previous, request.live, budget)?;
    if request.live {
        if let Some(listeners) = sessions.listeners(&request.context, request.requested_at, cancel) {
            pass = pass.with_listeners(listeners);
        }
    }
    let step = pass.start(row.row(), &text, budget)?;
    advance(sessions, pass, step, budget)
}

pub(super) fn resume(sessions: &RenderDisplaySessions, session: u32, reply: WireScriptReply) -> Result<TextDisplayStep, DisplayReadError> {
    let (mut pass, budget) = sessions.texts().waiting.remove(&session).ok_or(DisplayReadError::Missing("session"))?;
    let step = pass.resume(reply, &budget)?;
    advance(sessions, pass, step, &budget)
}
