//! `generationInfo.tokenBreakdown`: the input tokens of each part of the prompt.

use crate::machine::{Ctx, Prompt};
use risunest_ir::chat::{PromptMessage, Role};
use risunest_ir::stage::StageError;
use risunest_ir::{Budget, Text};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};

/// `PromptTokenSource`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptSource { Prompt, Description, Persona, AuthorNote, Lorebook, Memory, Chat, PostEverything, Other }

impl PromptSource {
    pub fn name(self) -> &'static str {
        match self {
            Self::Prompt => "prompt", Self::Description => "description", Self::Persona => "persona", Self::AuthorNote => "authorNote",
            Self::Lorebook => "lorebook", Self::Memory => "memory", Self::Chat => "chat", Self::PostEverything => "postEverything",
            Self::Other => "other",
        }
    }
}

/// One block of the prompt a sent message was built from.
#[derive(Debug)]
pub(crate) struct Part {
    source: PromptSource,
    /// The block's own text. `None` for the models that never join two blocks, which need no text to split a count by.
    content: Option<Text>,
}

impl Part {
    fn copy(&self, budget: &Budget) -> Result<Self, StageError> {
        Ok(Self { source: self.source, content: self.content.as_ref().map(|content| content.copy(budget)).transpose()? })
    }
}

/// The blocks each sent entry was built from, by its place in the arena. Every position one entry was pushed to
/// shares one list.
#[derive(Debug, Default)]
pub(crate) struct Parts(HashMap<usize, Vec<Part>>);

impl Parts {
    pub(crate) fn part(entry: &PromptMessage, source: PromptSource, merges: bool, budget: &Budget) -> Result<Part, StageError> {
        Ok(Part { source, content: if merges { Some(entry.content.copy(budget)?) } else { None } })
    }

    /// `pushFormated(chat, sourcePart)`: an entry pushed before keeps the list it has.
    pub(crate) fn push(&mut self, index: usize, part: Part) { self.0.entry(index).or_insert_with(|| vec![part]); }

    /// The entry at `index` joined the one at `last`, with every block it holds when it was pushed before.
    pub(crate) fn merge(&mut self, last: usize, index: usize, part: Part, budget: &Budget) -> Result<(), StageError> {
        let joined = match self.0.get(&index) {
            Some(known) => known.iter().map(|part| part.copy(budget)).collect::<Result<_, _>>()?,
            None => vec![part],
        };
        self.0.entry(last).or_default().extend(joined);
        Ok(())
    }
}

/// `matchSourcesAfterEdit`: an entry the listeners returned as it was keeps its blocks, matched by role and content
/// in order. `None` is a rewritten or new one.
pub(crate) fn match_after_edit(prompt: &Prompt, before: &[usize], after: &[usize], budget: &Budget) -> Result<Vec<Option<usize>>, StageError> {
    let key = |index: usize| -> Result<(Role, u64), StageError> {
        let entry = &prompt.arena[index];
        budget.work(entry.content.len_units())?;
        let mut hasher = DefaultHasher::new();
        entry.content.units().for_each(|unit| unit.hash(&mut hasher));
        Ok((entry.role, hasher.finish()))
    };
    let mut known: HashMap<(Role, u64), VecDeque<usize>> = HashMap::new();
    for &index in before { known.entry(key(index)?).or_default().push_back(index); }
    after.iter().map(|&index| {
        let Some(entries) = known.get_mut(&key(index)?) else { return Ok(None) };
        let at = entries.iter().position(|&entry| prompt.arena[entry].content == prompt.arena[index].content);
        Ok(at.and_then(|at| entries.remove(at)))
    }).collect()
}

fn add(breakdown: &mut Vec<(PromptSource, f64)>, source: PromptSource, tokens: f64) {
    if tokens <= 0.0 { return; }
    match breakdown.iter_mut().find(|(known, _)| *known == source) {
        Some((_, total)) => *total += tokens,
        None => breakdown.push((source, tokens)),
    }
}

/// `getPromptTokenBreakdown`: splits the counts the recheck took. Only an entry joined from blocks of different sources
/// has its blocks counted, and its own count is shared out by them, so the parts always add up to the input tokens.
pub(crate) async fn breakdown(ctx: &mut Ctx, prompt: &Prompt, sources: &[Option<usize>], counts: &[f64])
    -> Result<Vec<(PromptSource, f64)>, StageError> {
    let mut breakdown = Vec::new();
    for (source, &count) in sources.iter().zip(counts) {
        if count == 0.0 { continue; }
        let parts = source.and_then(|index| prompt.parts.0.get(&index)).map(Vec::as_slice).unwrap_or_default();
        let Some(first) = parts.first() else {
            add(&mut breakdown, PromptSource::Other, count);
            continue;
        };
        if parts.iter().all(|part| part.source == first.source) {
            add(&mut breakdown, first.source, count);
            continue;
        }
        let mut tokens = Vec::with_capacity(parts.len());
        for part in parts {
            let budget = ctx.budget();
            let content = part.content.as_ref().map_or_else(|| Text::from_str("", &budget), |content| content.trim(&budget))?;
            tokens.push(ctx.count_text(&content).await?);
        }
        let total: f64 = tokens.iter().sum();
        if total == 0.0 {
            add(&mut breakdown, first.source, count);
            continue;
        }
        // The first of the largest blocks takes what the rounding leaves.
        let mut largest = 0;
        for (at, &value) in tokens.iter().enumerate() { if value > tokens[largest] { largest = at; } }
        let mut shares: Vec<f64> = tokens.iter().map(|tokens| (count * tokens / total).floor()).collect();
        shares[largest] += count - shares.iter().sum::<f64>();
        for (part, share) in parts.iter().zip(shares) { add(&mut breakdown, part.source, share); }
    }
    Ok(breakdown)
}
