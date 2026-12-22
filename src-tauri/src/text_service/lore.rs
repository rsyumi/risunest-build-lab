//! `loadLoreBookV3Prompt` over a stored conversation, for the tools that show which entries activate. The page counts the
//! tokens: the first call returns the texts to count, and the second repeats the selection with the counts at the same
//! revision and with the same random draws.

use super::cbs::{writes, CbsOptions, Draws, StageText, TextCbs};
use super::records::{Stored, TextRecords, TextTarget};
use super::TextHost;
use crate::native_generation::KeyPatterns;
use crate::native_script::lore_start;
use crate::render_display::WireText;
use crate::render_display_cbs::DisplayReadError;
use crate::script_records;
use risunest_ir::rng::Rng;
use risunest_ir::stage::{HostReply, InjectOperation, LoreOutput, LoreSelector, StageError, Step, TokenCounter, TokenInput};
use risunest_ir::chat::Role;
use risunest_ir::{Budget, OwnedVec, Text, Value};
use risunest_lorebook::selector::{LoreInput, LorePolicy, LoreSelection};
use risunest_records::{preset::Preset, root::{copy, Root}, settings::Settings};
use risunest_regex::runner::OutputLimits;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TextLoreRequest {
    #[serde(default)]
    pub(super) target: TextTarget,
    host: TextHost,
    /// What the first call returned, with one token count for each text.
    counted: Option<CountedLore>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CountedLore { tokens: Vec<u32>, draws: Vec<f64> }

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase", untagged)]
pub enum TextLoreReply {
    /// Send the request again with `target.revision` set to this revision and `counted`.
    Count { revision: i64, count: Vec<WireText>, draws: Vec<f64> },
    Lore {
        revision: i64,
        actives: Vec<ActiveLore>,
        match_log: Vec<LoreMatch>,
        /// The chat variables a selection sets, a preview included; the store has none of them.
        writes: Vec<(WireText, Option<WireText>)>,
        /// A key past the search limits matched nothing.
        skipped: bool,
    },
}

/// An entry of `actives`. A number `parseInt` could not read arrives as null.
#[derive(Debug, Serialize, PartialEq)]
pub struct ActiveLore {
    depth: f64,
    pos: WireText,
    pub(super) prompt: WireText,
    role: &'static str,
    order: f64,
    tokens: u32,
    priority: f64,
    source: WireText,
    inject: Option<InjectLore>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct InjectLore { operation: &'static str, location: WireText, param: WireText, lore: bool }

#[derive(Debug, Serialize, PartialEq)]
pub struct LoreMatch { prompt: WireText, source: WireText, activated: WireText }

/// Collects the texts of a first call, or hands out the counts of a second one in order.
struct Counts { texts: Vec<WireText>, given: Option<VecDeque<u32>> }

impl TokenCounter for Counts {
    fn count(&mut self, input: TokenInput<'_>, _: &Budget) -> Result<Step<u32>, StageError> {
        let TokenInput::Text(text) = input else { return Err(invalid("lore-count")) };
        match &mut self.given {
            Some(given) => given.pop_front().map(Step::Done).ok_or_else(|| invalid("lore-count")),
            None => {
                self.texts.push(WireText::of(text));
                Ok(Step::Done(0))
            }
        }
    }
    fn resume(&mut self, _: HostReply, _: &Budget) -> Result<Step<u32>, StageError> { Err(invalid("lore-count")) }
}

fn invalid(name: &'static str) -> StageError { StageError::Invalid(name.into()) }

/// The lore of the records with the messages a selection can search, and the names of the characters that spoke them.
fn read_input(records: &mut TextRecords, stored: &mut impl Stored, budget: &Budget) -> Result<LoreInput, DisplayReadError> {
    let input = &records.input;
    let modules = script_records::selected_modules(input, budget)?;
    let settings = Settings::derive(Root::new(&input.root)?, input.preset.as_ref().map(Preset::new).transpose()?, budget)?;
    let mut root = copy(&input.root, budget)?;
    let mut define = |name: &str, value: Option<&Value>| -> Result<(), StageError> {
        Ok(root.define(Text::from_str(name, budget)?, value.map_or(Ok(Value::Undefined), |value| copy(value, budget))?, budget)?)
    };
    define("templateDefaultVariables", settings.get("templateDefaultVariables", budget)?)?;
    define("username", records.persona.name.as_ref().or(settings.get("username", budget)?))?;
    let mut lore = LoreInput::from_records_with_modules(&root, &input.character, &input.conversation, &modules, budget)?;
    let start = lore_start(&lore, records.total, budget).map_err(|_| invalid("lore-history"))?;
    if start < records.total {
        let mut conversation = copy(&input.conversation, budget)?;
        let mut speakers = OwnedVec::new(budget).map_err(StageError::from)?;
        speakers.push(copy(&input.character, budget)?).map_err(StageError::from)?;
        let messages = records.read_from(start, stored, budget)?;
        for speaker in records.other_speakers(&messages, stored, budget)? { speakers.push(speaker).map_err(StageError::from)?; }
        let mut rows = OwnedVec::new(budget).map_err(StageError::from)?;
        for message in messages { rows.push(message).map_err(StageError::from)?; }
        let define = |target: &mut Value, name: &str, values| -> Result<(), StageError> {
            Ok(target.define(Text::from_str(name, budget)?, Value::Array(values), budget)?)
        };
        define(&mut root, "characters", speakers)?;
        define(&mut conversation, "message", rows)?;
        lore = LoreInput::from_records_with_modules(&root, &records.input.character, &conversation, &modules, budget)?;
    }
    lore.history_start = start;
    Ok(lore)
}

pub(super) fn run<R: Rng + Send>(stored: &mut impl Stored, request: &TextLoreRequest, rng: R, budget: &Budget)
    -> Result<TextLoreReply, DisplayReadError> {
    let mut records = TextRecords::read(stored, &request.target, &[], budget)?;
    let revision = records.revision;
    let input = read_input(&mut records, stored, budget)?;
    let (given, values) = match &request.counted {
        Some(counted) => (Some(counted.tokens.iter().copied().collect()), counted.draws.clone()),
        None => (None, Vec::new()),
    };
    let drawn = values.len();
    let draws = Draws::new(rng, values);
    let options = CbsOptions { consistent_char: false, tokenize_accurate: false };
    let cbs = TextCbs::new(&records, &request.host, options, draws.clone(), budget)?;
    let skipped = Arc::new(AtomicBool::new(false));
    let seen = skipped.clone();
    let limits = OutputLimits::new(Some(Arc::new(move || seen.store(true, Ordering::Relaxed))));
    let mut selection = LoreSelection::with_policy(input, StageText::new(cbs, &mut records, stored), Counts { texts: Vec::new(), given },
        KeyPatterns::new(Arc::new(limits)), draws.clone(), LorePolicy::Owned);
    let step = selection.select(budget);
    let (mut text, counts, ..) = selection.into_parts();
    let Step::Done(output) = step.map_err(|error| text.error(error))? else { return Err(invalid("lore-host").into()) };
    match counts.given {
        // The counts belong to another selection.
        Some(left) if !left.is_empty() || draws.position() != drawn => return Err(invalid("lore-count").into()),
        None if !counts.texts.is_empty() => return Ok(TextLoreReply::Count { revision, count: counts.texts, draws: draws.values() }),
        _ => {}
    }
    reply(revision, &output, skipped.load(Ordering::Relaxed), budget).map_err(Into::into)
}

fn reply(revision: i64, output: &LoreOutput, skipped: bool, budget: &Budget) -> Result<TextLoreReply, StageError> {
    let actives = output.fragments.iter().map(|active| ActiveLore {
        depth: active.depth, pos: WireText::of(&active.position), prompt: WireText::of(&active.prompt),
        role: match active.role { Role::System => "system", Role::User => "user", Role::Assistant => "assistant", Role::Function => "function" },
        order: active.order, tokens: active.tokens, priority: active.priority, source: WireText::of(&active.source),
        inject: active.inject.as_ref().map(|inject| InjectLore {
            operation: match inject.operation {
                InjectOperation::Append => "append", InjectOperation::Prepend => "prepend", InjectOperation::Replace => "replace",
            },
            location: WireText::of(&inject.location), param: WireText::of(&inject.param), lore: inject.lore,
        }),
    }).collect();
    let match_log = output.match_log.iter().map(|found| LoreMatch { prompt: WireText::of(&found.prompt),
        source: WireText::of(&found.source), activated: WireText::of(&found.activated) }).collect();
    let writes = writes(&output.effects, budget)?;
    budget.check()?;
    Ok(TextLoreReply::Lore { revision, actives, match_log, writes, skipped })
}
