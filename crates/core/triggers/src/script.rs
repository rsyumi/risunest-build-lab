//! Admission: the triggers a run can reach, compiled from their stored objects, and every decline that stored data
//! alone decides.

use crate::input::TriggerInput;
use crate::js::{equals, index_of, units, unsupported};
use risunest_ir::budget::Budget;
use risunest_ir::chat::MessageRole;
use risunest_ir::stage::{StageError, TriggerMode};
use risunest_ir::text::{is_whitespace, Text};
use risunest_ir::value::Value;

mod command;
pub(crate) use command::{cut, parse_int, pipeline, Command, CommandKind, Cut};

/// Which triggers one `runTrigger` invocation runs besides those whose first effect is `triggercode` or `triggerlua`
/// (`canRunTrigger`, `src/ts/process/triggers.ts:1178-1181`).
#[derive(Debug)]
pub(crate) enum Selector {
    /// A truthy `manualName`: the triggers with that `comment`.
    Name(Text),
    /// No `manualName`: the triggers of this `type`.
    Mode(&'static str),
    /// A truthy `manualName` that is not a string, which no `comment` equals.
    Nothing,
    /// A name only the run knows: every trigger. No run selects by it.
    Any,
}

impl Selector {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Name(left), Self::Name(right)) => left.equals(right),
            (Self::Mode(left), Self::Mode(right)) => left == right,
            (Self::Nothing, Self::Nothing) | (Self::Any, Self::Any) => true,
            _ => false,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Trigger {
    pub comment: Option<Text>,
    kind: Option<Text>,
    any_mode: bool,
    pub low_level: bool,
    /// Compiled when some selection of the run reaches the trigger.
    pub body: Option<Body>,
}

impl Trigger {
    pub fn selected(&self, selector: &Selector) -> bool {
        self.any_mode || match selector {
            Selector::Name(name) => self.comment.as_ref().is_some_and(|comment| comment.equals(name)),
            Selector::Mode(mode) => self.kind.as_ref().is_some_and(|kind| equals(kind, mode)),
            Selector::Nothing => false,
            Selector::Any => true,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Body {
    pub conditions: Vec<Condition>,
    pub effects: Vec<Effect>,
}

#[derive(Debug)]
pub(crate) struct Effect {
    /// The `indent` property.
    pub indent: u32,
    pub op: Op,
    /// A display run passes over the effect before it reads its indent (`src/ts/process/triggers.ts:1541-1543`), so
    /// `currentIndent`, which outlives the trigger, keeps the value the last executed effect gave it. The end-of-loop
    /// `v2EndIndent` scan still sees a skipped `v2Loop` header.
    pub skip: bool,
}

#[derive(Debug)]
pub(crate) enum Condition {
    /// `var`, `value` and `chatindex`.
    Compare { left: Left, operator: Option<Text>, value: Text },
    /// `exists`; `start` is `0 - condition.depth`, the `slice` start.
    Exists { value: Text, kind: Option<Text>, start: f64 },
    /// Any other type passes.
    Pass,
}

#[derive(Debug)]
pub(crate) enum Left { Var(Text), Literal(Text), ChatIndex }

/// `xType === 'value' ? parse(x) : getVar(parse(x))`, or its inverse where TS tests for `'var'`.
#[derive(Debug)]
pub(crate) enum Src { Value(Text), Var(Text) }

/// `varType`, which `v2SetDictVar` and `v2DeleteDictKey` test for both `'value'` and `'var'`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VarType { Value, Var, Other }

#[derive(Debug, Clone, Copy)]
pub(crate) enum Location { Start, HistoryEnd, PromptEnd, Other }

#[derive(Debug)]
pub(crate) enum Op {
    Noop,
    /// `stored` holds the commands the stored text alone gives; a run parses `source` before it splits it.
    Command { source: Src, stored: Option<Vec<Command>>, reason: &'static str },
    /// An effect at which `runTrigger` returns undefined.
    Return,
    /// `modulo` is false for v1 `setvar`, which has no `%=`.
    SetVar { var: Text, value: Src, operator: Option<Text>, modulo: bool },
    DeclareLocal { var: Text, value: Src, indent: u32 },
    If { source: Src, target: Src, condition: Option<Text>, indent: u32 },
    Else { indent: u32 },
    EndIndent { indent: u32, end_of_loop: bool },
    Loop,
    LoopTimes { value: Src },
    BreakLoop,
    /// `entry` is the `mode` a Lua effect of the called run passes to `runScripted` ([`target`]).
    RunTrigger { target: Selector, entry: Text },
    /// `triggerlua`: `runScripted(effect.code, ...)` (`src/ts/process/triggers.ts:1729-1747`), the code read as text.
    Lua { code: Text },
    ConsoleLog { source: Src },
    Tokenize { value: Src, output: Text },
    /// `v2RunLLM` with low-level access: `model` is the `requestChatData` mode, `streaming` its `useStreaming`. `legacy`
    /// is v1 `runLLM` (`:1648-1674`): `output` is the variable name as written and a result other than a success
    /// stores `'Error: ' + result.result`.
    RunLlm { value: Src, model: Text, streaming: bool, output: Text, legacy: bool },
    /// `v2CheckSimilarity` with low-level access. `legacy` is v1 `checkSimilarity` (`:1676-1689`): `value` is parsed
    /// before `source`, and `output` is the variable name as written.
    CheckSimilarity { source: Src, value: Src, output: Text, legacy: bool },
    StopTrigger,
    /// `defaults`: `v2CutChat` reads a `NaN` start as 0 and a `NaN` end as the length; v1 `cutchat` slices with them.
    CutChat { start: Src, end: Src, defaults: bool },
    ModifyChat { index: Src, value: Src },
    SystemPrompt { location: Location, value: Src },
    Impersonate { role: Option<MessageRole>, value: Src },
    StopSending,
    SendAiPrompt,
    ExtractRegex { value: Src, regex: Src, flags: Src, result: Src, output: Text },
    /// v1 `extractRegex`: only `value` is parsed, and `output` is the variable name as written.
    LegacyExtract { value: Text, regex: Text, flags: Text, result: Text, output: Text },
    LastMessage { output: Text },
    MessageAt { index: Src, output: Text },
    MessageCount { output: Text },
    Random { min: Src, max: Src, output: Text },
    CharAt { source: Src, index: Src, output: Text },
    CharCount { source: Src, output: Text },
    Case { source: Src, upper: bool, output: Text },
    SetCharAt { source: Src, index: Src, value: Src, output: Text },
    Split { source: Src, delimiter: Src, regex: bool, output: Text },
    Join { var: Src, delimiter: Src, output: Text },
    /// A name that parses to `[...]` returns from `runTrigger` (`:2383-2391`): a display run ends there, any other declines.
    MakeArray { var: Text },
    /// `v2GetDisplayState`: `setVar(risuChatParser(outputVar), arg.displayData ?? 'null')`.
    GetDisplay { output: Text },
    /// `v2SetDisplayState`: `arg.displayData` becomes the value.
    SetDisplay { value: Src },
    GetRequest { index: Src, field: &'static str, output: Text },
    SetRequest { index: Src, field: &'static str, value: Src },
    RequestLength { output: Text },
    ArrayLength { var: Text, output: Text },
    ArrayGet { var: Text, index: Src, output: Text },
    ArrayPush { var: Text, value: Src, front: bool },
    ArrayTake { var: Text, output: Text, front: bool },
    ArraySplice { var: Text, start: Src, item: Src },
    ArraySlice { var: Text, start: Src, end: Src, output: Text },
    ArrayIndexOf { var: Text, value: Src, output: Text },
    ArrayRemove { var: Text, index: Src },
    ArraySet { var: Text, index: Src, value: Src },
    Concat { left: Src, right: Src, output: Text },
    LastByRole { role: &'static str, output: Text },
    FirstMessage { output: Text },
    QuickSearch { value: Src, depth: Src, condition: Option<Text>, output: Text },
    RegexTest { value: Src, regex: Src, flags: Src, output: Text },
    ReplaceString { source: Src, regex: Src, result: Src, replacement: Src, flags: Src, output: Text },
    Calculate { expression: Src, output: Text },
    GetNote { output: Text },
    SetNote { value: Src },
    ResetDict { var: Text },
    DictGet { var: Src, key: Src, output: Text },
    DictSet { var: Text, var_type: VarType, key: Src, value: Src },
    DictDelete { var: Text, var_type: VarType, key: Src },
    DictHas { var: Src, key: Src, output: Text },
    DictSize { var: Src, output: Text },
    DictKeys { var: Src, values: bool, output: Text },
    // The lorebook, character, persona and global-note effects (`src/ts/process/triggers.ts:2208-2382`, `:2698-2837`).
    // A write is `Dependencies::records`'s to decline.
    ModifyLore { target: Src, value: Src },
    GetLore { target: Src, output: Text },
    /// `v2GetLorebookCount` and `v2GetLorebookCountNew`.
    LoreCount { output: Text },
    LoreEntry { index: Src, output: Text },
    /// `value` is `effect.value` as stored, `undefined` when absent.
    SetLoreActivation { index: Src, value: Value },
    LoreIndexOf { name: Src, output: Text },
    AllLore { output: Text },
    LoreByName { name: Src, output: Text },
    LoreByIndex { index: Src, output: Text },
    CreateLore { name: Src, key: Src, content: Src, order: Src },
    ModifyLoreAt { index: Src, name: Src, key: Src, content: Src, order: Src },
    DeleteLoreAt { index: Src },
    /// `value` is `effect.value` as stored, `undefined` when absent.
    SetLoreAlwaysActive { index: Src, value: Value },
    GetDesc { output: Text },
    SetDesc { value: Src },
    GetPersona { output: Text },
    SetPersona { value: Src },
    GetGlobalNote { output: Text },
    SetGlobalNote { value: Src },
    /// v1 `showAlert` with low-level access (`:1653-1687`): `value` and `input` are parsed before `alert` picks the
    /// call, and `None`, an `alertType` TS has no case for, does nothing more.
    ShowAlert { value: Text, input: Text, alert: Option<Alert> },
    Image { prompt: Src, negative: Src, output: Text, v2: bool },
    /// `v2ShowAlert`: `alertNormal(value)`.
    Notice { value: Src },
    /// `v2GetAlertInput`: `setVar(risuChatParser(outputVar), await alertInput(display))`.
    AlertInput { display: Src, output: Text },
    /// `v2GetAlertSelect`: `display`, then `value` split on `|`, then `alertSelect(options, display)`, stored the same way.
    AlertSelect { display: Src, value: Src, output: Text },
    /// `v2Wait`: `sleep(Number(value) * 1000)`.
    Wait { value: Src },
    /// `v2UpdateGUI` (no `row`) and `v2UpdateChatAt`, whose display refresh is left to the owner.
    Refresh { row: Option<Value> },
}

impl Op {
    /// The triggers the effect can run. A computed command counts as any of them when its text can call one: a variable's
    /// text, a computed command name, or the word itself. A run declines a call that only an argument brought in.
    pub fn calls(&self, budget: &Budget) -> Result<Vec<Selector>, StageError> {
        let may_name_one = |value: &Text| {
            budget.work(value.len_units())?;
            let value = units(value);
            let computed_name = |command: &[u16]| command.iter().find(|&&unit| !is_whitespace(unit) && unit != u16::from(b'/'))
                .is_some_and(|&unit| unit == u16::from(b'{'));
            Ok::<_, StageError>(value.split(|&unit| unit == u16::from(b'|')).any(computed_name)
                || index_of(&value, &b"trigger".map(u16::from)).is_some())
        };
        Ok(match self {
            Self::RunTrigger { target, .. } => vec![copy_selector(target, budget)?],
            Self::Command { stored: Some(commands), .. } => commands.iter().filter(|command| command.kind == CommandKind::Trigger)
                .map(|command| Ok(match command.stored_target() { Some(name) => Selector::Name(name.copy(budget)?), None => Selector::Any }))
                .collect::<Result<_, StageError>>()?,
            Self::Command { source: Src::Var(_), .. } => vec![Selector::Any],
            Self::Command { source: Src::Value(value), .. } if may_name_one(value)? => vec![Selector::Any],
            _ => Vec::new(),
        })
    }

    /// The decline of a record write for an owner that does not store it.
    pub fn record_write(&self) -> Option<&'static str> {
        Some(match self {
            Self::ModifyLore { .. } => "trigger-effect-v2ModifyLorebook",
            Self::SetLoreActivation { .. } => "trigger-effect-v2SetLorebookActivation",
            Self::CreateLore { .. } => "trigger-effect-v2CreateLorebook",
            Self::ModifyLoreAt { .. } => "trigger-effect-v2ModifyLorebookByIndex",
            Self::DeleteLoreAt { .. } => "trigger-effect-v2DeleteLorebookByIndex",
            Self::SetLoreAlwaysActive { .. } => "trigger-effect-v2SetLorebookAlwaysActive",
            Self::SetDesc { .. } => "trigger-effect-v2SetCharacterDesc",
            Self::SetPersona { .. } => "trigger-effect-v2SetPersonaDesc",
            Self::SetGlobalNote { .. } => "trigger-effect-v2SetReplaceGlobalNote",
            _ => return None,
        })
    }
}

/// The `alertType` cases of v1 `showAlert`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Alert { Normal, Error, Input, Select }

#[derive(Debug)]
pub(crate) struct Program {
    pub triggers: Vec<Trigger>,
}

// Effects at which `runTrigger` returns outside display mode.
const DISPLAY_STATE: &[&str] = &["v2GetDisplayState", "v2SetDisplayState"];
const REQUEST_STATE: &[&str] = &["v2GetRequestState", "v2SetRequestState",
    "v2GetRequestStateRole", "v2SetRequestStateRole", "v2GetRequestStateLength"];

// `displayAllowList` and `requestAllowList` add their own state effects to this subset (`triggers.ts:1006-1057`).
const SAFE_SUBSET: &[&str] = &["v2SetVar", "v2If", "v2IfAdvanced", "v2Else",
    "v2EndIndent", "v2LoopNTimes", "v2BreakLoop", "v2ConsoleLog", "v2StopTrigger", "v2Random", "v2ExtractRegex", "v2RegexTest",
    "v2GetCharAt", "v2GetCharCount", "v2ToLowerCase", "v2ToUpperCase", "v2SetCharAt", "v2SplitString", "v2JoinArrayVar",
    "v2ConcatString", "v2MakeArrayVar", "v2GetArrayVarLength", "v2GetArrayVar", "v2SetArrayVar", "v2PushArrayVar",
    "v2PopArrayVar", "v2ShiftArrayVar", "v2UnshiftArrayVar", "v2SpliceArrayVar", "v2SliceArrayVar",
    "v2GetIndexOfValueInArrayVar", "v2RemoveIndexFromArrayVar", "v2Calculate", "v2Comment", "v2DeclareLocalVar"];

pub(crate) fn display_mode_allows(kind: &Text, mode: TriggerMode) -> bool {
    let state = match mode {
        TriggerMode::Display => DISPLAY_STATE,
        TriggerMode::Request => REQUEST_STATE,
        _ => return false,
    };
    state.iter().chain(SAFE_SUBSET).any(|name| equals(kind, name))
}

// A stored trigger record of another type than a field reads follows the stored-value rule: a list or an object
// that is not one reads as empty, a text field gives a number or boolean in its string form and an array or object as
// empty text, and a number field reads text and booleans through ToNumber and an array or object as absent.
struct Fields<'a> { value: &'a Value, budget: &'a Budget }
impl<'a> Fields<'a> {
    fn get(&self, key: &str) -> Result<Option<&'a Value>, StageError> {
        Ok(self.value.get(key.as_bytes(), self.budget)?.filter(|value| !matches!(value, Value::Undefined)))
    }
    /// A text field; a nullish or missing one is empty.
    fn text(&self, key: &str) -> Result<Text, StageError> {
        match self.get(key)? {
            Some(value) => match value.stored_text(self.budget)? {
                Some(text) => Ok(text),
                None => Ok(Text::from_str("", self.budget)?),
            },
            None => Ok(Text::from_str("", self.budget)?),
        }
    }
    fn list(&self, key: &str) -> Result<&'a [Value], StageError> { Ok(self.get(key)?.map_or(&[][..], Value::stored_list)) }
    fn optional_text(&self, key: &str) -> Result<Option<Text>, StageError> {
        Ok(match self.get(key)? { Some(Value::Text(text)) => Some(text.copy(self.budget)?), _ => None })
    }
    fn is(&self, key: &str, literal: &str) -> Result<bool, StageError> {
        Ok(matches!(self.get(key)?, Some(Value::Text(text)) if equals(text, literal)))
    }
    /// `typeField === 'value' ? parse(field) : getVar(parse(field))`.
    fn src(&self, key: &str, kind: &str) -> Result<Src, StageError> {
        let text = self.text(key)?;
        Ok(if self.is(kind, "value")? { Src::Value(text) } else { Src::Var(text) })
    }
    fn value(&self, key: &str) -> Result<Src, StageError> { self.src(key, "valueType") }
}

/// The `type` of a trigger's first effect, as `canRunTrigger` reads it with `effect[0]?.type`.
fn first_type<'a>(effects: &'a [Value], budget: &Budget) -> Result<Option<&'a Value>, StageError> {
    match effects.first() {
        None | Some(Value::Undefined | Value::Null) => Ok(None),
        Some(effect) => Ok(effect.get(b"type", budget)?),
    }
}

struct Raw<'a> { value: &'a Value, low_level: bool }

/// Compiles every trigger the `top` selection reaches, directly or through `v2RunTrigger` or `/trigger`, and declines
/// anything this stage does not run. Returns `None` when there are no triggers at all, where `runTrigger` returns `null`. A
/// display-mode run compiles only the effects it executes, so what it skips neither declines nor calls a trigger.
pub(crate) fn admit(input: &TriggerInput, top: Selector, mode: TriggerMode, budget: &Budget) -> Result<Option<(Program, Selector)>, StageError> {
    let mut raws = Vec::new();
    for list in &input.lists {
        for trigger in list.triggers.stored_list() { raws.push(Raw { value: trigger, low_level: list.low_level }); }
    }
    if raws.is_empty() { return Ok(None); }
    let mut triggers = Vec::with_capacity(raws.len());
    for raw in &raws {
        budget.work(1)?;
        // A trigger that is not an object reads as one without fields.
        let fields = Fields { value: raw.value, budget };
        let first = first_type(fields.list("effect")?, budget)?;
        let any_mode = matches!(first, Some(Value::Text(kind)) if equals(kind, "triggercode") || equals(kind, "triggerlua"));
        triggers.push(Trigger { comment: fields.optional_text("comment")?, kind: fields.optional_text("type")?, any_mode,
            low_level: raw.low_level, body: None });
    }
    let mut selectors = vec![top];
    let mut next = 0;
    while next < selectors.len() {
        for index in 0..triggers.len() {
            if triggers[index].body.is_some() || !triggers[index].selected(&selectors[next]) { continue; }
            let body = compile(raws[index].value, triggers[index].low_level, mode, budget)?;
            for effect in &body.effects {
                for target in effect.op.calls(budget)? {
                    if !selectors.iter().any(|known| known.same(&target)) { selectors.push(target); }
                }
            }
            triggers[index].body = Some(body);
        }
        next += 1;
    }
    let top = selectors.swap_remove(0);
    Ok(Some((Program { triggers }, top)))
}

fn copy_selector(selector: &Selector, budget: &Budget) -> Result<Selector, StageError> {
    Ok(match selector {
        Selector::Name(name) => Selector::Name(name.copy(budget)?),
        Selector::Mode(mode) => Selector::Mode(mode),
        Selector::Nothing => Selector::Nothing,
        Selector::Any => Selector::Any,
    })
}

fn compile(trigger: &Value, low_level: bool, mode: TriggerMode, budget: &Budget) -> Result<Body, StageError> {
    let fields = Fields { value: trigger, budget };
    let mut body = Body { conditions: Vec::new(), effects: Vec::new() };
    for condition in fields.list("conditions")? { body.conditions.push(compile_condition(condition, budget)?); }
    for effect in fields.list("effect")? {
        let compiled = match mode {
            TriggerMode::Display | TriggerMode::Request => compile_display_effect(effect, low_level, mode, budget)?,
            _ => compile_effect(effect, low_level, mode, budget)?,
        };
        body.effects.push(compiled);
    }
    Ok(body)
}

/// An effect outside the event's allowlist, including one whose `type` is not a string, is skipped
/// and leaves the indent as it was. A `null` entry, where TS throws reading its `type`, is a malformed stored value and
/// is skipped the same way.
fn compile_display_effect(effect: &Value, low_level: bool, mode: TriggerMode, budget: &Budget) -> Result<Effect, StageError> {
    let fields = Fields { value: effect, budget };
    let allowed = match fields.get("type")? {
        Some(Value::Text(kind)) => display_mode_allows(kind, mode),
        _ => false,
    };
    if allowed { return compile_effect(effect, low_level, mode, budget); }
    // `v2EndIndent` with `endOfLoop` looks back for a `v2Loop` header whatever the mode; only that scan reads its indent.
    if fields.is("type", "v2Loop")? { return Ok(Effect { indent: indent(&fields)?, op: Op::Loop, skip: true }); }
    Ok(Effect { indent: 0, op: Op::Noop, skip: true })
}

fn compile_condition(condition: &Value, budget: &Budget) -> Result<Condition, StageError> {
    let fields = Fields { value: condition, budget };
    let kind = fields.optional_text("type")?;
    let kind = kind.as_ref().map(|kind| ["var", "value", "chatindex", "exists"].into_iter().find(|name| equals(kind, name)));
    Ok(match kind.flatten() {
        Some("var") => Condition::Compare { left: Left::Var(fields.text("var")?), operator: fields.optional_text("operator")?, value: fields.text("value")? },
        Some("value") => Condition::Compare { left: Left::Literal(fields.text("var")?), operator: fields.optional_text("operator")?, value: fields.text("value")? },
        Some("chatindex") => Condition::Compare { left: Left::ChatIndex, operator: fields.optional_text("operator")?, value: fields.text("value")? },
        Some(_) => {
            // `0 - condition.depth`: null is 0, and a missing depth, an array or an object is absent, NaN.
            let depth = match fields.get("depth")? {
                Some(Value::Null) => 0.0,
                Some(value) => value.stored_number(budget)?.unwrap_or(f64::NAN),
                None => f64::NAN,
            };
            Condition::Exists { value: fields.text("value")?, kind: fields.optional_text("type2")?, start: 0.0 - depth }
        }
        None => Condition::Pass,
    })
}

// Text and booleans read through ToNumber. A missing indent, and one that is no number, is the outermost; the editor only
// writes whole ones, so a fraction reads as its whole part.
fn indent(fields: &Fields<'_>) -> Result<u32, StageError> {
    let value = fields.value.get(b"indent", fields.budget)?;
    Ok(value.map(|value| value.stored_number(fields.budget)).transpose()?.flatten().unwrap_or(0.0) as u32)
}

/// `/multisend` in a manual run of its own, where it would send.
pub(crate) fn declined_command(kind: CommandKind, manual: bool) -> bool { manual && kind == CommandKind::MultiSend }

fn command_op(source: Src, manual: bool, reason: &'static str, budget: &Budget) -> Result<Op, StageError> {
    let stored = match &source { Src::Value(value) => command::stored(value, budget)?, Src::Var(_) => None };
    if stored.iter().flatten().any(|command| declined_command(command.kind, manual)) { return Err(unsupported(reason)); }
    Ok(Op::Command { source, stored, reason })
}

fn compile_effect(effect: &Value, low_level: bool, mode: TriggerMode, budget: &Budget) -> Result<Effect, StageError> {
    let display = matches!(mode, TriggerMode::Display | TriggerMode::Request);
    let manual = mode == TriggerMode::Manual;
    let fields = Fields { value: effect, budget };
    let indent = indent(&fields)?;
    let Some(Value::Text(kind)) = fields.get("type")? else { return Ok(Effect { indent, op: Op::Noop, skip: false }) };
    let kind_units: Vec<u16> = kind.units().collect();
    let name = String::from_utf16_lossy(&kind_units);
    let output = || fields.text("outputVar");
    if !display && (DISPLAY_STATE.contains(&name.as_str()) || REQUEST_STATE.contains(&name.as_str())) {
        return Ok(Effect { indent, op: Op::Return, skip: false });
    }
    let src = |key: &str, kind: &str| fields.src(key, kind);
    let op = match name.as_str() {
        "v2GetDisplayState" => Op::GetDisplay { output: output()? },
        "v2SetDisplayState" => Op::SetDisplay { value: fields.value("value")? },
        "v2GetRequestState" | "v2GetRequestStateRole" => Op::GetRequest {
            index: src("index", "indexType")?, field: if name == "v2GetRequestStateRole" { "role" } else { "content" }, output: output()?,
        },
        "v2SetRequestState" | "v2SetRequestStateRole" => Op::SetRequest {
            index: src("index", "indexType")?, field: if name == "v2SetRequestStateRole" { "role" } else { "content" }, value: fields.value("value")?,
        },
        "v2GetRequestStateLength" => Op::RequestLength { output: output()? },
        "command" => command_op(Src::Value(fields.text("value")?), manual, "trigger-effect-command", budget)?,
        "v2Command" => command_op(fields.value("value")?, manual, "trigger-effect-v2Command", budget)?,
        "v2Header" | "v2Comment" => Op::Noop,
        "v2SetVar" => Op::SetVar { var: fields.text("var")?, value: fields.value("value")?, operator: fields.optional_text("operator")?, modulo: true },
        "v2DeclareLocalVar" => Op::DeclareLocal { var: fields.text("var")?, value: fields.value("value")?, indent },
        "v2If" => Op::If { source: Src::Var(fields.text("source")?), target: src("target", "targetType")?,
            condition: fields.optional_text("condition")?, indent },
        "v2IfAdvanced" => {
            let source = fields.text("source")?;
            let source = if fields.is("sourceType", "var")? { Src::Var(source) } else { Src::Value(source) };
            Op::If { source, target: src("target", "targetType")?, condition: fields.optional_text("condition")?, indent }
        }
        "v2Else" => Op::Else { indent },
        "v2EndIndent" => Op::EndIndent { indent, end_of_loop: fields.get("endOfLoop")?.is_some_and(Value::truthy) },
        "v2Loop" => Op::Loop,
        "v2LoopNTimes" => Op::LoopTimes { value: fields.value("value")? },
        "v2BreakLoop" => Op::BreakLoop,
        "v2RunTrigger" => {
            let (target, entry) = target(&fields, "target")?;
            Op::RunTrigger { target, entry }
        }
        "v2ConsoleLog" => Op::ConsoleLog { source: src("source", "sourceType")? },
        "v2Tokenize" => Op::Tokenize { value: fields.value("value")?, output: output()? },
        "v2StopTrigger" => Op::StopTrigger,
        "v2CutChat" => Op::CutChat { start: src("start", "startType")?, end: src("end", "endType")?, defaults: true },
        "v2ModifyChat" => Op::ModifyChat { index: src("index", "indexType")?, value: fields.value("value")? },
        "v2SystemPrompt" => Op::SystemPrompt { location: location(&fields)?, value: fields.value("value")? },
        "v2Impersonate" => Op::Impersonate { role: role(&fields)?, value: fields.value("value")? },
        // The v1 effects parse every value and have no value types (`:1505-1747`).
        "setvar" => Op::SetVar { var: fields.text("var")?, value: Src::Value(fields.text("value")?), operator: fields.optional_text("operator")?,
            modulo: false },
        "systemprompt" => Op::SystemPrompt { location: location(&fields)?, value: Src::Value(fields.text("value")?) },
        "impersonate" => Op::Impersonate { role: role(&fields)?, value: Src::Value(fields.text("value")?) },
        "stop" => Op::StopSending,
        "runtrigger" => {
            let (target, entry) = target(&fields, "value")?;
            Op::RunTrigger { target, entry }
        }
        "triggerlua" => Op::Lua { code: fields.text("code")? },
        "cutchat" => Op::CutChat { start: Src::Value(fields.text("start")?), end: Src::Value(fields.text("end")?), defaults: false },
        "modifychat" => Op::ModifyChat { index: Src::Value(fields.text("index")?), value: Src::Value(fields.text("value")?) },
        "sendAIprompt" => if low_level { Op::SendAiPrompt } else { Op::Noop },
        "extractRegex" if low_level => Op::LegacyExtract { value: fields.text("value")?, regex: fields.text("regex")?,
            flags: fields.text("flags")?, result: fields.text("result")?, output: fields.text("inputVar")? },
        // Low-level host callbacks; without low-level access each is a `break`.
        "runLLM" if low_level => Op::RunLlm { value: Src::Value(fields.text("value")?), model: Text::from_str("model", budget)?,
            streaming: false, output: fields.text("inputVar")?, legacy: true },
        "checkSimilarity" if low_level => Op::CheckSimilarity { source: Src::Value(fields.text("source")?),
            value: Src::Value(fields.text("value")?), output: fields.text("inputVar")?, legacy: true },
        "showAlert" if low_level => Op::ShowAlert { value: fields.text("value")?, input: fields.text("inputVar")?, alert: alert(&fields)? },
        "runImgGen" if low_level => Op::Image { prompt: Src::Value(fields.text("value")?),
            negative: Src::Value(fields.text("negValue")?), output: fields.text("inputVar")?, v2: false },
        "showAlert" | "runLLM" | "checkSimilarity" | "runImgGen" | "extractRegex" => Op::Noop,
        "v2StopPromptSending" => Op::StopSending,
        "v2SendAIprompt" => if low_level { Op::SendAiPrompt } else { Op::Noop },
        "v2RunLLM" if low_level => {
            let streaming = fields.get("streaming")?.is_some_and(Value::truthy);
            Op::RunLlm { value: fields.value("value")?, model: fields.text("model")?, streaming, output: output()?, legacy: false }
        }
        "v2CheckSimilarity" if low_level => Op::CheckSimilarity { source: src("source", "sourceType")?, value: fields.value("value")?,
            output: output()?, legacy: false },
        "v2ImgGen" if low_level => Op::Image { prompt: fields.value("value")?, negative: src("negValue", "negValueType")?,
            output: output()?, v2: true },
        "v2ImgGen" | "v2CheckSimilarity" | "v2RunLLM" => Op::Noop,
        "v2ExtractRegex" => Op::ExtractRegex { value: fields.value("value")?, regex: src("regex", "regexType")?,
            flags: src("flags", "flagsType")?, result: src("result", "resultType")?, output: output()? },
        "v2GetLastMessage" => Op::LastMessage { output: output()? },
        "v2GetMessageAtIndex" => Op::MessageAt { index: src("index", "indexType")?, output: output()? },
        "v2GetMessageCount" => Op::MessageCount { output: output()? },
        "v2Random" => Op::Random { min: src("min", "minType")?, max: src("max", "maxType")?, output: output()? },
        "v2GetCharAt" => Op::CharAt { source: src("source", "sourceType")?, index: src("index", "indexType")?, output: output()? },
        "v2GetCharCount" => Op::CharCount { source: src("source", "sourceType")?, output: output()? },
        "v2ToLowerCase" | "v2ToUpperCase" => Op::Case { source: src("source", "sourceType")?, upper: name == "v2ToUpperCase", output: output()? },
        "v2SetCharAt" => Op::SetCharAt { source: src("source", "sourceType")?, index: src("index", "indexType")?,
            value: fields.value("value")?, output: output()? },
        "v2SplitString" => {
            let delimiter = fields.text("delimiter")?;
            let delimiter = if fields.is("delimiterType", "var")? { Src::Var(delimiter) } else { Src::Value(delimiter) };
            Op::Split { source: src("source", "sourceType")?, delimiter, regex: fields.is("delimiterType", "regex")?, output: output()? }
        }
        "v2JoinArrayVar" => Op::Join { var: src("var", "varType")?, delimiter: src("delimiter", "delimiterType")?, output: output()? },
        "v2MakeArrayVar" => Op::MakeArray { var: fields.text("var")? },
        "v2GetArrayVarLength" => Op::ArrayLength { var: fields.text("var")?, output: output()? },
        "v2GetArrayVar" => Op::ArrayGet { var: fields.text("var")?, index: src("index", "indexType")?, output: output()? },
        "v2PushArrayVar" | "v2UnshiftArrayVar" => Op::ArrayPush { var: fields.text("var")?, value: fields.value("value")?, front: name == "v2UnshiftArrayVar" },
        "v2PopArrayVar" | "v2ShiftArrayVar" => Op::ArrayTake { var: fields.text("var")?, output: output()?, front: name == "v2ShiftArrayVar" },
        "v2SpliceArrayVar" => Op::ArraySplice { var: fields.text("var")?, start: src("start", "startType")?, item: src("item", "itemType")? },
        "v2SliceArrayVar" => Op::ArraySlice { var: fields.text("var")?, start: src("start", "startType")?, end: src("end", "endType")?, output: output()? },
        "v2GetIndexOfValueInArrayVar" => Op::ArrayIndexOf { var: fields.text("var")?, value: fields.value("value")?, output: output()? },
        "v2RemoveIndexFromArrayVar" => Op::ArrayRemove { var: fields.text("var")?, index: src("index", "indexType")? },
        "v2SetArrayVar" => Op::ArraySet { var: fields.text("var")?, index: src("index", "indexType")?, value: fields.value("value")? },
        "v2ConcatString" => Op::Concat { left: src("source1", "source1Type")?, right: src("source2", "source2Type")?, output: output()? },
        "v2GetLastUserMessage" => Op::LastByRole { role: "user", output: output()? },
        "v2GetLastCharMessage" => Op::LastByRole { role: "char", output: output()? },
        "v2GetFirstMessage" => Op::FirstMessage { output: output()? },
        "v2QuickSearchChat" => Op::QuickSearch { value: fields.value("value")?, depth: src("depth", "depthType")?,
            condition: fields.optional_text("condition")?, output: output()? },
        "v2RegexTest" => Op::RegexTest { value: fields.value("value")?, regex: src("regex", "regexType")?, flags: src("flags", "flagsType")?, output: output()? },
        "v2Calculate" => Op::Calculate { expression: src("expression", "expressionType")?, output: output()? },
        "v2ReplaceString" => Op::ReplaceString { source: src("source", "sourceType")?, regex: src("regex", "regexType")?,
            result: src("result", "resultType")?, replacement: src("replacement", "replacementType")?, flags: src("flags", "flagsType")?,
            output: output()? },
        "v2GetAuthorNote" => Op::GetNote { output: output()? },
        "v2SetAuthorNote" => Op::SetNote { value: fields.value("value")? },
        "v2MakeDictVar" | "v2ClearDict" => {
            let var = fields.text("var")?;
            if bracketed(&var, b'{', b'}') { Op::Return } else { Op::ResetDict { var } }
        }
        "v2GetDictVar" => Op::DictGet { var: src("var", "varType")?, key: src("key", "keyType")?, output: output()? },
        "v2SetDictVar" => Op::DictSet { var: fields.text("var")?, var_type: var_type(&fields)?, key: src("key", "keyType")?, value: fields.value("value")? },
        "v2DeleteDictKey" => Op::DictDelete { var: fields.text("var")?, var_type: var_type(&fields)?, key: src("key", "keyType")? },
        "v2HasDictKey" => Op::DictHas { var: src("var", "varType")?, key: src("key", "keyType")?, output: output()? },
        "v2GetDictSize" => Op::DictSize { var: src("var", "varType")?, output: output()? },
        "v2GetDictKeys" | "v2GetDictValues" => Op::DictKeys { var: src("var", "varType")?, values: name == "v2GetDictValues", output: output()? },
        "v2ModifyLorebook" => Op::ModifyLore { target: src("target", "targetType")?, value: fields.value("value")? },
        "v2GetLorebook" => Op::GetLore { target: src("target", "targetType")?, output: output()? },
        "v2GetLorebookCount" | "v2GetLorebookCountNew" => Op::LoreCount { output: output()? },
        "v2GetLorebookEntry" => Op::LoreEntry { index: src("index", "indexType")?, output: output()? },
        "v2SetLorebookActivation" => Op::SetLoreActivation { index: src("index", "indexType")?, value: stored(&fields, "value")? },
        "v2GetLorebookIndexViaName" => Op::LoreIndexOf { name: src("name", "nameType")?, output: output()? },
        "v2GetAllLorebooks" => Op::AllLore { output: output()? },
        "v2GetLorebookByName" => Op::LoreByName { name: src("name", "nameType")?, output: output()? },
        "v2GetLorebookByIndex" => Op::LoreByIndex { index: src("index", "indexType")?, output: output()? },
        "v2CreateLorebook" => Op::CreateLore { name: src("name", "nameType")?, key: src("key", "keyType")?,
            content: src("content", "contentType")?, order: src("insertOrder", "insertOrderType")? },
        "v2ModifyLorebookByIndex" => Op::ModifyLoreAt { index: src("index", "indexType")?, name: src("name", "nameType")?,
            key: src("key", "keyType")?, content: src("content", "contentType")?, order: src("insertOrder", "insertOrderType")? },
        "v2DeleteLorebookByIndex" => Op::DeleteLoreAt { index: src("index", "indexType")? },
        "v2SetLorebookAlwaysActive" => Op::SetLoreAlwaysActive { index: src("index", "indexType")?, value: stored(&fields, "value")? },
        "v2GetCharacterDesc" => Op::GetDesc { output: output()? },
        "v2SetCharacterDesc" => Op::SetDesc { value: fields.value("value")? },
        "v2GetPersonaDesc" => Op::GetPersona { output: output()? },
        "v2SetPersonaDesc" => Op::SetPersona { value: fields.value("value")? },
        "v2GetReplaceGlobalNote" => Op::GetGlobalNote { output: output()? },
        "v2SetReplaceGlobalNote" => Op::SetGlobalNote { value: fields.value("value")? },
        "v2ShowAlert" => Op::Notice { value: fields.value("value")? },
        "v2GetAlertInput" => Op::AlertInput { display: src("display", "displayType")?, output: output()? },
        "v2GetAlertSelect" => Op::AlertSelect { display: src("display", "displayType")?, value: fields.value("value")?, output: output()? },
        "v2Wait" => Op::Wait { value: fields.value("value")? },
        "v2UpdateGUI" => Op::Refresh { row: None },
        "v2UpdateChatAt" => Op::Refresh { row: Some(stored(&fields, "index")?) },
        // `triggercode` and any type TS has no case for.
        _ => Op::Noop,
    };
    Ok(Effect { indent, op, skip: false })
}

/// A field TS stores as it is, `undefined` when absent.
fn stored(fields: &Fields<'_>, key: &str) -> Result<Value, StageError> {
    Ok(match fields.get(key)? { Some(value) => crate::js::copy_value(value, fields.budget)?, None => Value::Undefined })
}

/// The `manualName` a nested `runTrigger` gets from `field`, and the `mode` its Lua effects pass to `runScripted`
/// (`arg.mode ?? 'manual'`, `src/ts/process/scriptings.ts:236`): the value read as text, empty included, and `manual`
/// for a nullish value. The selection compares the value as stored, so a value that is not a string selects nothing.
fn target(fields: &Fields<'_>, field: &str) -> Result<(Selector, Text), StageError> {
    let budget = fields.budget;
    let value = fields.get(field)?.filter(|value| !matches!(value, Value::Null | Value::Undefined));
    let entry = match value {
        None => Text::from_str("manual", budget)?,
        Some(_) => fields.text(field)?,
    };
    let selector = match value {
        Some(Value::Text(name)) if name.len_units() != 0 => Selector::Name(name.copy(budget)?),
        Some(value) if value.truthy() => Selector::Nothing,
        _ => Selector::Mode("manual"),
    };
    Ok((selector, entry))
}

/// `additonalSysPrompt[effect.location]`.
fn location(fields: &Fields<'_>) -> Result<Location, StageError> {
    Ok(match fields.get("location")? {
        Some(Value::Text(text)) if equals(text, "start") => Location::Start,
        Some(Value::Text(text)) if equals(text, "historyend") => Location::HistoryEnd,
        Some(Value::Text(text)) if equals(text, "promptend") => Location::PromptEnd,
        _ => Location::Other,
    })
}

fn role(fields: &Fields<'_>) -> Result<Option<MessageRole>, StageError> {
    Ok(if fields.is("role", "user")? { Some(MessageRole::User) } else if fields.is("role", "char")? { Some(MessageRole::Char) } else { None })
}

fn var_type(fields: &Fields<'_>) -> Result<VarType, StageError> {
    Ok(if fields.is("varType", "value")? { VarType::Value } else if fields.is("varType", "var")? { VarType::Var } else { VarType::Other })
}

/// `switch(effect.alertType)`, which matches only the exact strings.
fn alert(fields: &Fields<'_>) -> Result<Option<Alert>, StageError> {
    for (name, alert) in [("normal", Alert::Normal), ("error", Alert::Error), ("input", Alert::Input), ("select", Alert::Select)] {
        if fields.is("alertType", name)? { return Ok(Some(alert)); }
    }
    Ok(None)
}

/// `text.startsWith(open) && text.endsWith(close)`.
pub(crate) fn bracketed(text: &Text, open: u8, close: u8) -> bool {
    text.units().next() == Some(u16::from(open)) && text.units().last() == Some(u16::from(close))
}
