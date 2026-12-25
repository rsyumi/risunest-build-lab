//! The glue between the owner (transport, MCP, tokenizer, alerts) and the builders: the answer to a model's tool
//! calls, the composition of a buffered tool round, and the mapping of buffered replies to [`ProviderFailure`].
//! Target resolution, `JSON.parse` messages, the message bound, stream-start failures and decline settlement are shared
//! with the other families in [`crate::common::owner`] and re-exported here.

pub use crate::common::owner::*;
use super::js;
use super::request::ToolReply;
use super::response::{parse_buffered, Buffered, ParseContext, ToolCallEntry, ToolCalls};
use super::BuildError;
use risunest_ir::provider::{FailureCategory, ProviderFailure, ToolSpec};
use risunest_ir::{json, Budget, Error, Text, Value};

/// `db.genTime > 1 && aiModel.startsWith('gpt') && !arg.continue && !arg.noMultiGen`.
pub fn multi_gen(gen_time: f64, ai_model: &Text, continuing: bool, no_multi_gen: bool) -> bool {
    gen_time > 1.0 && js::starts_with(ai_model, "gpt") && !continuing && !no_multi_gen
}


// ---------------------------------------------------------------------------------------------------------------
// Buffered replies.

#[derive(Debug)]
pub struct BufferedOutcome {
    pub result: Buffered,
    /// Set when the outcome is a failure.
    pub failure: Option<ProviderFailure>,
    /// `finishReason` or `finishReasons`, in the order of the results.
    pub finish: Vec<Option<Text>>,
}

/// The text a failure shows after the `httpError` prefix.
fn without_prefix(shown: &Text, prefix: &Text, budget: &Budget) -> Result<Text, Error> {
    let units = js::units(shown);
    let skip = prefix.len_units();
    js::from_units(&units[skip.min(units.len())..], budget)
}

pub fn read_buffered(reply: &BufferedReply<'_>, context: &ParseContext<'_>, budget: &Budget) -> Result<BufferedOutcome, BuildError> {
    let classified = classify(reply, budget)?;
    let (ok, status, data, category, message) = (classified.ok, classified.status, classified.data(), classified.category.clone(), classified.message.as_ref().map(|text| text.copy(budget)).transpose()?);
    let (result, finish) = parse_buffered(ok, data, context, budget)?;
    let failure = match &result {
        Buffered::Fail(shown) => {
            let message = match (&category, message) {
                (FailureCategory::Cancelled, _) => None,
                (_, Some(message)) => Some(bound_message(&message, budget)?),
                (_, None) => Some(bound_message(&without_prefix(shown, context.http_error_prefix, budget)?, budget)?),
            };
            Some(buffered_failure(category, status, message))
        }
        _ => None,
    };
    Ok(BufferedOutcome { result, failure, finish })
}

// ---------------------------------------------------------------------------------------------------------------
// Tool rounds.

/// What the host's tool call produced.
pub enum ToolRun {
    /// The `text` entries of the tool response.
    Texts(Vec<Text>),
    /// The tool threw; the text is `String(error)`.
    Threw(Text),
}

#[derive(Debug, Default)]
pub struct RoundReplies {
    pub replies: Vec<ToolReply>,
    /// `rememberToolUsage` codes, in call order.
    pub call_codes: Vec<Text>,
}

/// What `encodeToolCall` gives: the code, or the text of the error it threw.
pub type EncodeResult = Result<Result<Text, Text>, Error>;

/// The loop over a response's tool calls in `requestHTTPOpenAI` and `wrapToolStream`. `run` calls the tool with its
/// parsed arguments; `encode` is `encodeToolCall` for `rememberToolUsage` and answers `Err(text)` when it throws.
pub fn answer_tool_calls(
    calls: &[ToolCallEntry], tools: &[ToolSpec], remember: bool,
    run: &mut dyn FnMut(&Text, &Value) -> Result<ToolRun, Error>,
    encode: &mut dyn FnMut(&ToolCallEntry, &[Text]) -> EncodeResult,
    budget: &Budget,
) -> Result<RoundReplies, BuildError> {
    let mut output = RoundReplies::default();
    let names: Vec<Option<&Text>> = tools.iter().map(|tool| match &tool.name { Value::Text(name) => Some(name), _ => None }).collect();
    let starts = prepare_calls(calls, &names, budget)?;
    for (call, start) in calls.iter().zip(starts) {
        let (name, arguments) = match start {
            CallStart::Skip => continue,
            CallStart::Answered(reply) => { output.replies.push(reply); continue }
            CallStart::Run { name, arguments } => (name, arguments),
        };
        let ran = run(&name, &arguments)?;
        if let Some(texts) = finish_call(call, ran, remember, &mut output, budget)? {
            let encoded = encode(call, &texts)?;
            finish_encode(call, encoded, &mut output, budget)?;
        }
    }
    Ok(output)
}

/// What one call of a tool round needs before its tool runs.
pub(crate) enum CallStart {
    /// No tools are configured: TS skips the call without a reply.
    Skip,
    /// The call's reply, known without running a tool.
    Answered(ToolReply),
    /// Run the tool with the parsed arguments.
    Run { name: Text, arguments: Value },
}

/// The part of every call of a round before `callTool`: parsing the arguments and finding the tool. The whole round
/// is prepared before its first tool runs, so a round the native path does not run declines before any of its tools.
pub(crate) fn prepare_calls(calls: &[ToolCallEntry], tool_names: &[Option<&Text>], budget: &Budget) -> Result<Vec<CallStart>, BuildError> {
    calls.iter().map(|call| prepare_call(call, parse_call_arguments(&call.arguments, budget)?, tool_names, budget)).collect()
}

pub(super) fn parse_call_arguments(raw: &Text, budget: &Budget) -> Result<Option<Value>, Error> {
    if raw.len_units() == 0 { return Ok(Some(Value::Object(risunest_ir::OwnedVec::new(budget)?))); }
    match json::parse_text(raw, budget) {
        Ok(value) => Ok(Some(value)),
        Err(Error::Syntax { .. }) => Ok(None),
        Err(other) => Err(other),
    }
}

pub(super) fn prepare_call(call: &ToolCallEntry, parsed: Option<Value>, tool_names: &[Option<&Text>], budget: &Budget) -> Result<CallStart, BuildError> {
    let Some(parsed) = parsed else {
        return Ok(CallStart::Answered(ToolReply::failed(call, &tool_arguments_error(&call.arguments, budget)?, budget)?));
    };
    if tool_names.is_empty() { return Ok(CallStart::Skip); }
    let Some(name) = call.tool_name().and_then(|name| tool_names.iter().flatten().find(|tool| tool.equals(name))) else {
        return Ok(CallStart::Answered(ToolReply::no_tool(call, budget)?));
    };
    Ok(CallStart::Run { name: name.copy(budget)?, arguments: parsed })
}

/// The part of one call after `callTool`. Returns the text parts when the call is to be remembered.
pub(crate) fn finish_call(call: &ToolCallEntry, ran: ToolRun, remember: bool, output: &mut RoundReplies, budget: &Budget) -> Result<Option<Vec<Text>>, Error> {
    match ran {
        ToolRun::Threw(error) => output.replies.push(ToolReply::failed(call, &error, budget)?),
        ToolRun::Texts(texts) if texts.is_empty() => output.replies.push(ToolReply::no_text(call, budget)?),
        ToolRun::Texts(texts) => {
            output.replies.push(ToolReply::text(call, &texts[0], budget)?);
            if remember { return Ok(Some(texts)); }
        }
    }
    Ok(None)
}

/// The part of one call after `encodeToolCall`.
pub(crate) fn finish_encode(call: &ToolCallEntry, encoded: Result<Text, Text>, output: &mut RoundReplies, budget: &Budget) -> Result<(), Error> {
    match encoded {
        Ok(code) => output.call_codes.push(code),
        Err(error) => output.replies.push(ToolReply::failed(call, &error, budget)?),
    }
    Ok(())
}

/// The value `requestHTTPOpenAI` returns after a tool round and the follow-up request: the model's text (left out
/// with `simplifiedToolUse`) and the remembered codes, then the follow-up's text. A failed follow-up leaves the first
/// part alone; a text that cannot be rendered turns the whole round into the failure TS reports, unless
/// `simplifiedToolUse` leaves it out unrendered.
pub fn compose_tool_round(
    round: &ToolCalls, call_codes: &[Text], simplified_tool_use: bool, follow_up: Buffered, budget: &Budget,
) -> Result<Buffered, Error> {
    let codes: Vec<&Text> = call_codes.iter().collect();
    let mut result = if simplified_tool_use { js::text("", budget)? } else {
        match &round.text {
            Err(failure) => return Ok(Buffered::Fail(failure.copy(budget)?)),
            Ok(lead) => js::concat(lead, &js::text("\n\n", budget)?, budget)?,
        }
    };
    result.append(&js::join(&codes, "\n\n", budget)?)?;
    Ok(match follow_up {
        Buffered::Fail(_) => Buffered::Success(result),
        Buffered::Success(rest) => {
            result.append(&js::text("\n\n", budget)?)?;
            result.append(&rest)?;
            Buffered::Success(result)
        }
        other => other,
    })
}
