//! What the functions of the app get and give.
use super::{put_scalar, put_values, scalar, values, Malformed, Read, Reader, Writer};
use risunest_lua_engine::{AsyncText, DateRead, GateArgument, Gated, HistoryEvent, HistoryReturn, HistorySink, HostValue, Interaction,
    InteractionReply, NumberArgument, PreparedHistory, ScalarReturn, TimerCall, ValueLimits, VariableReturn};
use std::{borrow::Cow, time::Duration};

fn put_result<'t, T>(out: &mut Writer<'t, '_>, value: &'t Result<T, String>, put: impl FnOnce(&mut Writer<'t, '_>, &'t T)) {
    match value {
        Ok(value) => { out.u8(0); put(out, value); }
        Err(error) => { out.u8(1); out.text(error); }
    }
}
fn result<T>(input: &mut Reader<'_>, read: impl FnOnce(&mut Reader<'_>) -> Read<T>) -> Read<Result<T, String>> {
    Ok(match input.u8()? { 0 => Ok(read(input)?), 1 => Err(input.text()?), _ => return Err(Malformed) })
}

pub fn put_scalar_return<'t>(out: &mut Writer<'t, '_>, value: &'t Result<ScalarReturn, String>) {
    put_result(out, value, |out, value| match value {
        ScalarReturn::NoValues => out.u8(0),
        ScalarReturn::One(value) => { out.u8(1); put_scalar(out, value); }
        ScalarReturn::Unsupported(label) => { out.u8(2); out.text(label); }
    });
}
pub fn scalar_return(input: &mut Reader<'_>) -> Read<Result<ScalarReturn, String>> {
    result(input, |input| Ok(match input.u8()? {
        0 => ScalarReturn::NoValues,
        1 => ScalarReturn::One(scalar(input)?),
        2 => ScalarReturn::Unsupported(input.text()?),
        _ => return Err(Malformed),
    }))
}

pub fn put_variable_return<'t>(out: &mut Writer<'t, '_>, value: &'t Result<VariableReturn, String>) {
    put_result(out, value, |out, value| match value {
        VariableReturn::NoValues => out.u8(0),
        VariableReturn::One(value) => { out.u8(1); put_values(out, std::slice::from_ref(value)); }
        VariableReturn::Unsupported(label) => { out.u8(2); out.text(label); }
    });
}
pub fn variable_return(input: &mut Reader<'_>, limits: ValueLimits) -> Read<Result<VariableReturn, String>> {
    result(input, |input| Ok(match input.u8()? {
        0 => VariableReturn::NoValues,
        1 => VariableReturn::One(values(input, limits)?.pop().ok_or(Malformed)?),
        2 => VariableReturn::Unsupported(input.text()?),
        _ => return Err(Malformed),
    }))
}

pub fn put_history_return<'t>(out: &mut Writer<'t, '_>, value: &'t Result<HistoryReturn, String>) {
    put_result(out, value, |out, value| match value {
        HistoryReturn::Written => out.u8(0),
        HistoryReturn::Unsupported(label) => { out.u8(1); out.text(label); }
    });
}
pub fn history_return(input: &mut Reader<'_>) -> Read<Result<HistoryReturn, String>> {
    result(input, |input| Ok(match input.u8()? { 0 => HistoryReturn::Written, 1 => HistoryReturn::Unsupported(input.text()?), _ => return Err(Malformed) }))
}

pub fn put_gate_argument<'t>(out: &mut Writer<'t, '_>, value: &'t GateArgument) {
    match value {
        GateArgument::Nil => out.u8(0),
        GateArgument::Boolean(value) => out.u8(1 + u8::from(*value)),
        GateArgument::Number(value) => { out.u8(3); out.f64(*value); }
        GateArgument::String(value) => { out.u8(4); out.bytes(value); }
        GateArgument::Other => out.u8(5),
    }
}
pub fn gate_argument(input: &mut Reader<'_>) -> Read<GateArgument> {
    Ok(match input.u8()? {
        0 => GateArgument::Nil,
        1 => GateArgument::Boolean(false),
        2 => GateArgument::Boolean(true),
        3 => GateArgument::Number(input.f64()?),
        4 => GateArgument::String(input.owned_bytes()?),
        5 => GateArgument::Other,
        _ => return Err(Malformed),
    })
}
pub fn put_gate_arguments<'t>(out: &mut Writer<'t, '_>, values: &'t [GateArgument]) {
    out.count(values.len());
    for value in values { put_gate_argument(out, value); }
}
pub fn gate_arguments(input: &mut Reader<'_>) -> Read<Vec<GateArgument>> { input.list(gate_argument) }

pub fn put_gated<'t>(out: &mut Writer<'t, '_>, value: &'t Gated) {
    match value {
        Gated::Refused => out.u8(0),
        Gated::Declined => out.u8(1),
        Gated::Raised(message) => { out.u8(2); out.text(message); }
    }
}
pub fn gated(input: &mut Reader<'_>) -> Read<Gated> {
    Ok(match input.u8()? { 0 => Gated::Refused, 1 => Gated::Declined, 2 => Gated::Raised(Cow::Owned(input.text()?)), _ => return Err(Malformed) })
}

pub fn put_timer(out: &mut Writer<'_, '_>, value: TimerCall) {
    match value {
        TimerCall::Refused => out.u8(0),
        TimerCall::Declined => out.u8(1),
        TimerCall::Start(delay) => { out.u8(2); put_duration(out, delay); }
    }
}
pub fn timer(input: &mut Reader<'_>) -> Read<TimerCall> {
    Ok(match input.u8()? { 0 => TimerCall::Refused, 1 => TimerCall::Declined, 2 => TimerCall::Start(duration(input)?), _ => return Err(Malformed) })
}

pub fn put_duration(out: &mut Writer<'_, '_>, value: Duration) { out.i64(i64::try_from(value.as_nanos()).unwrap_or(i64::MAX)); }
pub fn duration(input: &mut Reader<'_>) -> Read<Duration> { u64::try_from(input.i64()?).map(Duration::from_nanos).map_err(|_| Malformed) }

pub fn put_interaction<'t>(out: &mut Writer<'t, '_>, value: &'t Interaction) {
    match value {
        Interaction::Done => out.u8(0),
        Interaction::Pending(id) => { out.u8(1); out.u32(*id); }
        Interaction::Resolved(units) => { out.u8(2); out.units(units); }
        Interaction::Rejected(units) => { out.u8(3); out.units(units); }
        Interaction::Thrown(units) => { out.u8(4); out.units(units); }
        Interaction::Refused => out.u8(5),
        Interaction::Limit => out.u8(6),
        Interaction::Declined => out.u8(7),
        Interaction::Cancelled => out.u8(8),
    }
}
pub fn interaction(input: &mut Reader<'_>) -> Read<Interaction> {
    Ok(match input.u8()? {
        0 => Interaction::Done,
        1 => Interaction::Pending(input.u32()?),
        2 => Interaction::Resolved(input.units()?),
        3 => Interaction::Rejected(input.units()?),
        4 => Interaction::Thrown(input.units()?),
        5 => Interaction::Refused,
        6 => Interaction::Limit,
        7 => Interaction::Declined,
        8 => Interaction::Cancelled,
        _ => return Err(Malformed),
    })
}

pub fn put_async_text<'t>(out: &mut Writer<'t, '_>, value: &'t AsyncText) {
    match value {
        AsyncText::Refused => out.u8(0),
        AsyncText::Declined => out.u8(1),
        AsyncText::Cancelled => out.u8(2),
        AsyncText::Resolved(units) => { out.u8(3); out.units(units); }
        AsyncText::Rejected(units) => { out.u8(4); out.units(units); }
    }
}
pub fn async_text(input: &mut Reader<'_>) -> Read<AsyncText> {
    Ok(match input.u8()? {
        0 => AsyncText::Refused,
        1 => AsyncText::Declined,
        2 => AsyncText::Cancelled,
        3 => AsyncText::Resolved(input.units()?),
        4 => AsyncText::Rejected(input.units()?),
        _ => return Err(Malformed),
    })
}

/// How deep the lists of a [`HostValue`] nest. The app builds a few levels.
const DEPTH: usize = 128;

fn put_host_value<'t>(out: &mut Writer<'t, '_>, value: &'t HostValue) {
    match value {
        HostValue::Boolean(value) => out.u8(u8::from(*value)),
        HostValue::Text(units) => { out.u8(2); out.units(units); }
        HostValue::List(items) => { out.u8(3); out.count(items.len()); for item in items { put_host_value(out, item); } }
        HostValue::Fields(fields) => {
            out.u8(4);
            out.count(fields.len());
            for (name, value) in fields { out.text(name); put_host_value(out, value); }
        }
    }
}
fn host_value(input: &mut Reader<'_>, depth: usize) -> Read<HostValue> {
    let inner = depth.checked_sub(1).ok_or(Malformed)?;
    Ok(match input.u8()? {
        0 => HostValue::Boolean(false),
        1 => HostValue::Boolean(true),
        2 => HostValue::Text(input.units()?),
        3 => HostValue::List(input.list(|input| host_value(input, inner))?),
        4 => HostValue::Fields(input.list(|input| Ok((Cow::Owned(input.text()?), host_value(input, inner)?)))?),
        _ => return Err(Malformed),
    })
}

pub fn put_reply<'t>(out: &mut Writer<'t, '_>, value: &'t InteractionReply) {
    let mut settled = |tag: u8, id: u32| { out.u8(tag); out.u32(id); };
    match value {
        InteractionReply::Text(id, units) => { settled(0, *id); out.units(units); }
        InteractionReply::Value(id, value) => { settled(1, *id); put_host_value(out, value); }
        InteractionReply::Boolean(id, value) => { settled(2, *id); out.flag(*value); }
        InteractionReply::Integer(id, value) => { settled(3, *id); out.i64(*value); }
        InteractionReply::List(id, items) => { settled(4, *id); out.count(items.len()); for units in items { out.units(units); } }
        InteractionReply::Rejected(id, units) => { settled(5, *id); out.units(units); }
        InteractionReply::Error(id, units) => { settled(6, *id); out.units(units); }
        InteractionReply::Timer => out.u8(7),
        InteractionReply::Cancelled => out.u8(8),
    }
}
pub fn reply(input: &mut Reader<'_>) -> Read<InteractionReply> {
    Ok(match input.u8()? {
        0 => InteractionReply::Text(input.u32()?, input.units()?),
        1 => InteractionReply::Value(input.u32()?, host_value(input, DEPTH)?),
        2 => InteractionReply::Boolean(input.u32()?, input.flag()?),
        3 => InteractionReply::Integer(input.u32()?, input.i64()?),
        4 => InteractionReply::List(input.u32()?, input.list(Reader::units)?),
        5 => InteractionReply::Rejected(input.u32()?, input.units()?),
        6 => InteractionReply::Error(input.u32()?, input.units()?),
        7 => InteractionReply::Timer,
        8 => InteractionReply::Cancelled,
        _ => return Err(Malformed),
    })
}

/// A wait for the earliest timer, or for an answer, which ends early when a timer is due. The time is what is left of it,
/// since the two sides have no clock in common.
pub fn put_wait(out: &mut Writer<'_, '_>, interaction: bool, left: Option<Duration>) {
    out.flag(interaction);
    out.flag(left.is_some());
    if let Some(left) = left { put_duration(out, left); }
}
pub fn wait(input: &mut Reader<'_>) -> Read<(bool, Option<Duration>)> {
    let interaction = input.flag()?;
    let left = if input.flag()? { Some(duration(input)?) } else { None };
    if !interaction && left.is_none() { return Err(Malformed); }
    Ok((interaction, left))
}

pub fn put_date(out: &mut Writer<'_, '_>, value: DateRead) {
    match value {
        DateRead::Now => out.u8(0),
        DateRead::Offset(value) => { out.u8(1); out.f64(value); }
        DateRead::Instant(value) => { out.u8(2); out.f64(value); }
    }
}
pub fn date(input: &mut Reader<'_>) -> Read<DateRead> {
    Ok(match input.u8()? { 0 => DateRead::Now, 1 => DateRead::Offset(input.f64()?), 2 => DateRead::Instant(input.f64()?), _ => return Err(Malformed) })
}
pub fn put_date_answer(out: &mut Writer<'_, '_>, value: Option<f64>) { out.flag(value.is_some()); if let Some(value) = value { out.f64(value); } }
pub fn date_answer(input: &mut Reader<'_>) -> Read<Option<f64>> { Ok(if input.flag()? { Some(input.f64()?) } else { None }) }

pub fn put_prepared(out: &mut Writer<'_, '_>, value: PreparedHistory) {
    let mut number = |tag: u8, value: NumberArgument| {
        out.u8(tag);
        out.flag(matches!(value, NumberArgument::Value(_)));
        if let NumberArgument::Value(value) = value { out.f64(value); }
    };
    match value {
        PreparedHistory::One(value) => number(0, value),
        PreparedHistory::Recent(value) => number(1, value),
        PreparedHistory::Full => out.u8(2),
    }
}
pub fn prepared(input: &mut Reader<'_>) -> Read<PreparedHistory> {
    let number = |input: &mut Reader<'_>| Ok(if input.flag()? { NumberArgument::Value(input.f64()?) } else { NumberArgument::Invalid });
    Ok(match input.u8()? { 0 => PreparedHistory::One(number(input)?), 1 => PreparedHistory::Recent(number(input)?), 2 => PreparedHistory::Full, _ => return Err(Malformed) })
}

pub fn put_event(out: &mut Writer<'_, '_>, event: HistoryEvent<'_>) {
    match event {
        HistoryEvent::Null => out.u8(0),
        HistoryEvent::Boolean(value) => out.u8(1 + u8::from(value)),
        HistoryEvent::Number(text) => { out.u8(3); out.copy(text.as_bytes()); }
        HistoryEvent::Text(text) => { out.u8(4); out.copy(text.as_bytes()); }
        HistoryEvent::Key(text) => { out.u8(5); out.copy(text.as_bytes()); }
        HistoryEvent::Array(count) => { out.u8(6); out.count(count); }
        HistoryEvent::Object => out.u8(7),
        HistoryEvent::End => out.u8(8),
        HistoryEvent::Checkpoint => out.u8(9),
    }
}
/// Plays the events of a message. `false` when the sink had enough.
pub fn play_events(input: &mut Reader<'_>, sink: &mut dyn HistorySink) -> Read<bool> {
    while !input.is_empty() {
        let event = match input.u8()? {
            0 => HistoryEvent::Null,
            1 => HistoryEvent::Boolean(false),
            2 => HistoryEvent::Boolean(true),
            3 => HistoryEvent::Number(input.str()?),
            4 => HistoryEvent::Text(input.str()?),
            5 => HistoryEvent::Key(input.str()?),
            6 => HistoryEvent::Array(input.u32()? as usize),
            7 => HistoryEvent::Object,
            8 => HistoryEvent::End,
            9 => HistoryEvent::Checkpoint,
            _ => return Err(Malformed),
        };
        if !sink.emit(event) { return Ok(false); }
    }
    Ok(true)
}
