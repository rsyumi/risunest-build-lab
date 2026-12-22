//! The `editdisplay` pass over a text that is not the display of a message, such as one translated part of it. The page
//! runs the Lua and plugin listeners, so a pass waits between two calls.

use super::optional;
use super::records::Stored;
use crate::render_display::WireText;
use crate::render_display_cbs::{DisplayHost, DisplayReadError};
use crate::render_display_context::{DisplayContext, DisplayRow};
use crate::render_display_regex::{DisplayPass, DisplayScriptHost, DisplayScriptOutput, WireScriptReply, WireScriptStep};
use risunest_ir::stage::{StageError, Step};
use risunest_ir::Budget;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

/// Passes that wait for a listener. A page that reloads leaves its passes behind, and newer ones replace them.
const WAITING: usize = 8;
static PASSES: Mutex<Passes> = Mutex::new(Passes { last: 0, waiting: BTreeMap::new() });

struct Passes { last: u32, waiting: BTreeMap<u32, (DisplayPass, Budget)> }

impl Passes {
    fn with<T>(run: impl FnOnce(&mut Self) -> T) -> T { run(&mut PASSES.lock().unwrap_or_else(PoisonError::into_inner)) }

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
}

#[derive(Debug, Serialize, PartialEq)]
pub struct TextDisplayStep {
    /// The pass that waits for the answer to a `lua` or `plugin` step.
    pub(super) session: Option<u32>,
    pub(super) step: WireScriptStep,
}

fn advance(pass: DisplayPass, step: Step<DisplayScriptOutput>, budget: &Budget) -> Result<TextDisplayStep, DisplayReadError> {
    let waits = matches!(step, Step::NeedsHost(_));
    let step = WireScriptStep::from_step(step)?;
    budget.check().map_err(StageError::from)?;
    let session = waits.then(|| Passes::with(|passes| passes.keep(pass, budget.clone())));
    Ok(TextDisplayStep { session, step })
}

pub(super) fn start(stored: &mut impl Stored, request: &TextDisplayRequest, budget: &Budget) -> Result<TextDisplayStep, DisplayReadError> {
    let (mut records, row) = stored.read(|store| request.context.read(store, budget))?;
    if let Some(state) = &request.scriptstate { records.override_scriptstate(state, budget)?; }
    // The scripts of a delivered reply never run live listeners.
    if request.live && matches!(row, DisplayRow::Delivered(_)) { return Err(StageError::Unsupported("display-live".into()).into()); }
    let previous = optional(&request.previous_id, budget)?;
    let text = request.text.text(budget).map_err(StageError::from)?;
    let mut pass = DisplayPass::new(records, &request.host, &request.scripts, previous, request.live, budget)?;
    let step = pass.start(row.row(), &text, budget)?;
    advance(pass, step, budget)
}

pub(super) fn resume(session: u32, reply: WireScriptReply) -> Result<TextDisplayStep, DisplayReadError> {
    let (mut pass, budget) = Passes::with(|passes| passes.waiting.remove(&session)).ok_or(DisplayReadError::Missing("session"))?;
    let step = pass.resume(reply, &budget)?;
    advance(pass, step, &budget)
}
