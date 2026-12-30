use risunest_ir::{
    chat::Role, json, rng::{OsEntropy, Rng},
    stage::{Effect, HostReply, LoreOutput, LoreSelector, StageError, Step, TextContext, TextOutput, TextProcessor, TokenCounter, TokenInput},
    Budget, Error, OwnedVec, Text, Value,
};
use risunest_lorebook::selector::{LoreInput, LorePolicy, LoreSelection};
use std::{fmt, sync::{Arc, Mutex, PoisonError}};

/// Input and generation have different shared random sources. Keep the same draws as the job's CBS processor.
#[derive(Clone)]
pub(crate) struct LoreRng(Arc<Mutex<dyn Rng + Send>>);

impl LoreRng {
    pub(crate) fn new(rng: impl Rng + Send + 'static) -> Self { Self(Arc::new(Mutex::new(rng))) }
}

impl Default for LoreRng {
    fn default() -> Self { Self::new(OsEntropy) }
}

impl fmt::Debug for LoreRng {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("LoreRng") }
}

impl Rng for LoreRng {
    fn random(&mut self) -> Result<f64, Error> { self.0.lock().unwrap_or_else(PoisonError::into_inner).random() }
}

fn host(error: String) -> StageError { StageError::Host(error.encode_utf16().collect()) }

fn failure(error: StageError) -> String {
    match error {
        StageError::Host(message) => String::from_utf16_lossy(&message),
        StageError::Cancelled => "lua-host-cancelled".into(),
        StageError::Limit(_) => "lua-host-limit".into(),
        StageError::History(_) => "lua-history-read".into(),
        // The selector passes on what its message source reports.
        StageError::Invalid(code) if code.starts_with("history-") => "lua-history-read".into(),
        _ => "lua-script-error:Lorebook selection failed".into(),
    }
}

struct LiveCbs<E, W> { expand: E, write: W }

impl<E, W> TextProcessor for LiveCbs<E, W>
where E: FnMut(&Text) -> Result<Text, String>, W: FnMut(&Effect) -> Result<(), String> {
    fn process(&mut self, input: &Text, _: &TextContext, _: &Budget) -> Result<TextOutput, StageError> {
        Ok(TextOutput { text: (self.expand)(input).map_err(host)?, effects: Vec::new() })
    }

    // Owned selection calls apply after each successful count. Later entries and the final parse see
    // those chat writes immediately, even if selection subsequently fails. Never replay output.effects.
    fn apply(&mut self, effect: &Effect, _: &Budget) -> Result<(), StageError> { (self.write)(effect).map_err(host) }
}

struct OwnerCounter<C>(C);

impl<C: FnMut(&Text) -> Result<u32, String>> TokenCounter for OwnerCounter<C> {
    fn count(&mut self, input: TokenInput<'_>, _: &Budget) -> Result<Step<u32>, StageError> {
        let TokenInput::Text(text) = input else { return Err(StageError::Invalid("lua-lore-count".into())) };
        (self.0)(text).map(Step::Done).map_err(host)
    }

    fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<u32>, StageError> {
        Err(StageError::Invalid("lua-lore-resume".into()))
    }
}

/// The owner resolves each tokenizer request while the Lua host waits. The live view stays on the
/// engine thread throughout both parses and the selector's activation writes.
pub(crate) fn load((input, max_context, rng): (LoreInput, f64, LoreRng), reserve: Option<f64>, budget: &Budget,
    expand_count: impl FnMut(&Text) -> Result<Text, String>, mut expand: impl FnMut(&Text) -> Result<Text, String>,
    write: impl FnMut(&Effect) -> Result<(), String>,
    mut count: impl FnMut(&Text) -> Result<u32, String>) -> Result<Text, String> {
    let mut selector = LoreSelection::with_policy(input, LiveCbs { expand: expand_count, write },
        OwnerCounter(&mut count), super::lore::KeyPatterns::new(crate::render_display_regex::run_limits(None)), rng, LorePolicy::Owned);
    let Step::Done(LoreOutput { fragments, .. }) = selector.select(budget).map_err(failure)? else {
        return Err("lua-host-error:loadLoreBooksMain".into());
    };
    drop(selector);

    // The Lua wrapper omits reserve. It still counts the expanded prompts, with no second cutoff.
    let room = reserve.map_or(f64::INFINITY, |reserved| max_context - reserved);
    let render = || -> Result<Text, StageError> {
        if room < 0.0 { return Ok(Text::from_str("[]", budget)?); }
        let mut rows = OwnedVec::new(budget)?;
        let mut total = 0.0;
        for book in fragments {
            let data = expand(&book.prompt).map_err(host)?.trim(budget)?;
            if data.len_units() == 0 { continue; }
            total += f64::from(count(&data).map_err(host)?);
            if total > room { break; }
            let role = if book.role == Role::Assistant { "char" } else { book.role.name() };
            let mut row = Value::Object(OwnedVec::new(budget)?);
            row.define(Text::from_str("data", budget)?, Value::Text(data), budget)?;
            row.define(Text::from_str("role", budget)?, Value::Text(Text::from_str(role, budget)?), budget)?;
            rows.push(row)?;
        }
        json::stringify(&Value::Array(rows), budget)?.ok_or_else(|| StageError::Invalid("lua-lore-json".into()))
    };
    render().map_err(failure)
}
