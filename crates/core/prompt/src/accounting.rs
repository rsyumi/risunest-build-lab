//! Token accounting and context trimming.

use crate::machine::{Ctx, Prompt};
use risunest_ir::stage::StageError;
use risunest_ir::Budget;
use risunest_records::settings::Settings;

/// The per-message accounting of the `ChatTokenizer` a send builds, which [`crate::machine::PromptStages::tokens`]
/// applies: `chatAdditonalTokens` and whether a message name counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageAccounting {
    pub additional_tokens: u32,
    pub use_name: bool,
}

/// `new ChatTokenizer(gpt ? 5 : 3, gpt ? 'noName' : 'name', true)` for the effective `aiModel`.
pub fn message_accounting(settings: &Settings<'_>, budget: &Budget) -> Result<MessageAccounting, StageError> {
    let model = crate::machine::Model::read(settings, budget)?;
    Ok(MessageAccounting { additional_tokens: if model.gpt { 5 } else { 3 }, use_name: !model.gpt })
}

/// Drops the oldest chats while the total exceeds the context. `Err` carries the required tokens when one chat is
/// left and the total still exceeds it.
pub(crate) async fn trim(ctx: &mut Ctx, prompt: &Prompt, chats: &mut Vec<usize>, mut tokens: f64, max_context: f64)
    -> Result<Result<f64, f64>, StageError> {
    let mut removed = 0;
    while tokens > max_context {
        if chats.len() - removed <= 1 { return Ok(Err(tokens)); }
        tokens -= ctx.count(&prompt.arena[chats[removed]]).await?;
        removed += 1;
    }
    chats.drain(..removed);
    Ok(Ok(tokens))
}

/// Use the same removal order as trim. An observable counter must see the actual row again.
pub(crate) async fn trim_prepared(ctx: &mut Ctx, rows: &dyn risunest_ir::history::PreparedHistory, mut tokens: f64, max_context: f64)
    -> Result<Result<usize, f64>, StageError> {
    let mut removed = 0;
    while tokens > max_context {
        if rows.len() - removed <= 1 { return Ok(Err(tokens)); }
        let budget = ctx.budget();
        let cost = match rows.meta(removed, &budget)?.first_count {
            Some(value) => f64::from(value),
            None => ctx.count(&rows.row(removed, &budget)?).await?,
        };
        tokens -= cost;
        removed += 1;
    }
    Ok(Ok(removed))
}

/// The final token recheck: the array's total and the count of each entry it was given, emptying removable entries from
/// the front while the total exceeds the context. `Err` carries the required tokens when no removable entry is left.
pub(crate) async fn recheck(ctx: &mut Ctx, prompt: &mut Prompt, formated: &mut Vec<usize>, max_context: f64)
    -> Result<Result<(f64, Vec<f64>), f64>, StageError> {
    let mut counts = Vec::with_capacity(formated.len());
    for index in formated.iter() { counts.push(ctx.count(&prompt.arena[*index]).await?); }
    let mut tokens = counts.iter().fold(0.0, |total, count| total + count);
    if tokens <= max_context { return Ok(Ok((tokens, counts))); }
    let mut pointer = 0;
    while tokens > max_context {
        let Some(&index) = formated.get(pointer) else { return Ok(Err(tokens)) };
        if prompt.arena[index].removable == Some(true) {
            let removed = ctx.count(&prompt.arena[index]).await?;
            tokens -= removed;
            counts[pointer] -= removed;
            let budget = ctx.budget();
            prompt.arena[index].content = risunest_ir::Text::from_str("", &budget)?;
        }
        pointer += 1;
    }
    formated.retain(|index| {
        let entry = &prompt.arena[*index];
        entry.content.len_units() != 0 || entry.multimodals.as_ref().is_some_and(|values| !values.is_empty())
    });
    Ok(Ok((tokens, counts)))
}
