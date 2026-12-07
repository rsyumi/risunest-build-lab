//! `DiceClient` of `src/ts/process/mcp/dice.ts`: one tool, `rollDice`, which reads dice notation such as `2d6+3` and
//! rolls each group with `Math.random`.

use super::{text_content, Call, Outcome};
use crate::exchange::ServiceError;
use crate::js::{self, Fault, Held, Js, Units};
use risunest_ir::num::to_number;
use risunest_ir::rng::Rng;
use risunest_ir::{json, Budget, Error, Text, TextBuilder, Value};
use std::ops::Range;

/// `serverInfo`: the `MCPClientLike` defaults with the name, version and instructions the constructor sets.
const SERVER_INFO: &str = r#"{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"Dice","version":"1.0.0"},"instructions":"A tool to roll dice in various formats. like '2d6+3' or 'd20'."}"#;

/// What `getToolList()` resolves with.
const TOOLS: &str = r#"[{"name":"rollDice","description":"Roll dice based on the given notation.","inputSchema":{"type":"object","properties":{"notation":{"type":"string","description":"The dice notation to roll, e.g., \"2d6+3\"."}},"required":["notation"]}}]"#;

pub(super) fn server_info(budget: &Budget) -> Result<Value, Error> { json::parse_json(SERVER_INFO, budget) }

pub(super) fn run(call: Call, rng: &mut dyn Rng, budget: &Budget) -> Result<Outcome, ServiceError> {
    Ok(match call {
        Call::Connect => Outcome::Returned(server_info(budget)?),
        Call::ListTools => Outcome::Returned(json::parse_json(TOOLS, budget)?),
        Call::CallTool { name, arguments } => {
            if !name.equals_ascii(b"rollDice") {
                let mut message = js::utf16("Error: Unknown tool: ");
                budget.work(name.len_units())?;
                message.extend(name.units());
                return Ok(Outcome::Threw(Text::from_units(&message, budget)?));
            }
            match roll_dice(arguments.as_ref(), rng, budget) {
                Ok(text) => Outcome::Returned(text_content(text, budget)?),
                Err(Fault::Thrown(message)) => Outcome::Threw(Text::from_units(&message, budget)?),
                Err(Fault::Stop(error)) => return Err(error),
            }
        }
        Call::Close => Outcome::Returned(Value::Undefined),
    })
}

const D: u16 = b'd' as u16;

fn is_digit(unit: u16) -> bool { (u16::from(b'0')..=u16::from(b'9')).contains(&unit) }

/// The end of the run of ASCII digits that starts at `from`.
fn digits_end(units: &[u16], from: usize) -> usize {
    from + units.get(from..).map_or(0, |rest| rest.iter().take_while(|&&unit| is_digit(unit)).count())
}

/// One match of `/(\d*)d(\d+)([+-]\d+)?/g`.
struct Group {
    count: Range<usize>,
    sides: Range<usize>,
    modifier: Option<Range<usize>>,
    end: usize,
}

/// The next match at or after `from`, as `exec` finds it: the leftmost start, where a run of digits (possibly empty)
/// is followed by `d` and a digit.
fn next_group(units: &[u16], mut from: usize, budget: &Budget) -> Result<Option<Group>, Error> {
    while from < units.len() {
        let run = digits_end(units, from);
        budget.work(run - from + 1)?;
        if units.get(run) == Some(&D) && units.get(run + 1).is_some_and(|&unit| is_digit(unit)) {
            let sides = digits_end(units, run + 1);
            let modifier = match units.get(sides) {
                Some(&sign) if (sign == u16::from(b'+') || sign == u16::from(b'-')) && units.get(sides + 1).is_some_and(|&unit| is_digit(unit)) =>
                    Some(sides..digits_end(units, sides + 1)),
                _ => None,
            };
            let end = modifier.as_ref().map_or(sides, |modifier| modifier.end);
            budget.work(end - run)?;
            return Ok(Some(Group { count: from..run, sides: run + 1..sides, modifier, end }));
        }
        // Every start inside a run of digits ends at the same unit, so none of them matches either.
        from = if run > from { run } else { from + 1 };
    }
    Ok(None)
}

/// `parseInt` of a matched run, which holds ASCII digits after an optional sign and reads as `Number` reads it.
fn parse_int(units: &[u16], budget: &Budget) -> Result<f64, Error> {
    if units.is_empty() { return Ok(f64::NAN); }
    to_number(&Text::from_units(units, budget)?, budget)
}

fn truthy(number: f64) -> bool { number != 0.0 && !number.is_nan() }

fn push_str(builder: &mut TextBuilder, value: &str) -> Result<(), Error> {
    value.encode_utf16().try_for_each(|unit| builder.unit(unit))
}

fn push_units(builder: &mut TextBuilder, units: impl IntoIterator<Item = u16>) -> Result<(), Error> {
    units.into_iter().try_for_each(|unit| builder.unit(unit))
}

/// Appends `String(number)`.
fn push_number(builder: &mut TextBuilder, number: f64, budget: &Budget) -> Result<(), Error> {
    push_units(builder, Value::Number(number).to_text(budget)?.units())
}

/// `callTool('rollDice', args)`: `Rolled ${notation}: ${total} (Details: ${details})`. Each roll is written to the
/// details as it is drawn, so a call stops drawing as soon as its text passes the budget.
fn roll_dice(arguments: Option<&Value>, rng: &mut dyn Rng, budget: &Budget) -> Result<Text, Fault> {
    let notation = js::read(arguments.map_or(Js::Undefined, Js::Value), "notation", budget)?;
    let notation: Units = js::to_string(notation, budget)?;
    let mut held = Held::default();
    held.charge(notation.len(), budget)?;
    let mut details = TextBuilder::new(budget)?;
    let mut total = 0.0;
    let mut from = 0;
    let mut first = true;
    while let Some(group) = next_group(&notation, from, budget)? {
        if !first { push_str(&mut details, "; ")?; }
        first = false;
        from = group.end;
        let count = parse_int(&notation[group.count.clone()], budget)?;
        let count = if truthy(count) { count } else { 1.0 };
        let sides = parse_int(&notation[group.sides.clone()], budget)?;
        let modifier_text = group.modifier.clone().map(|range| &notation[range]);
        let modifier = match modifier_text { Some(text) => parse_int(text, budget)?, None => 0.0 };
        push_number(&mut details, count, budget)?;
        push_str(&mut details, "d")?;
        push_number(&mut details, sides, budget)?;
        if truthy(modifier) { push_units(&mut details, modifier_text.unwrap_or_default().iter().copied())?; }
        push_str(&mut details, ": [")?;
        let mut roll_total = 0.0;
        let mut index = 0.0;
        while index < count {
            budget.work(1)?;
            let roll = (rng.random()? * sides).floor() + 1.0;
            if index != 0.0 { push_str(&mut details, ", ")?; }
            push_number(&mut details, roll, budget)?;
            roll_total += roll;
            index += 1.0;
        }
        roll_total += modifier;
        total += roll_total;
        push_str(&mut details, "]")?;
        if truthy(modifier) {
            push_str(&mut details, " ")?;
            push_units(&mut details, modifier_text.unwrap_or_default().iter().copied())?;
        }
        push_str(&mut details, " = ")?;
        push_number(&mut details, roll_total, budget)?;
    }
    let details = details.finish()?;
    let mut text = TextBuilder::new(budget)?;
    push_str(&mut text, "Rolled ")?;
    push_units(&mut text, notation.iter().copied())?;
    push_str(&mut text, ": ")?;
    push_number(&mut text, total, budget)?;
    push_str(&mut text, " (Details: ")?;
    push_units(&mut text, details.units())?;
    push_str(&mut text, ")")?;
    Ok(text.finish()?)
}
