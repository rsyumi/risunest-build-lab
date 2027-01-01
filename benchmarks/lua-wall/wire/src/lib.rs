//! The byte form of everything that crosses between the host and the Lua guest. Little endian, u32 lengths.
use risunest_native_lua_experimental::{
    AsyncText, GateArgument, Gated, HistoryEvent, HistorySink, HostValue, Interaction, InteractionReply, NumberArgument,
    PreparedHistory, Scalar, ScalarReturn, Terminal, TimerCall, ValueEvent, ValueLimits, ValueVisitor, VariableReturn, VariableValue,
};
use std::time::Duration;

/// What the host asks of the guest.
pub mod op {
    pub const NEW: u32 = 0;
    pub const PROFILE: u32 = 1;
    pub const REGISTER: u32 = 2;
    pub const LOAD: u32 = 3;
    pub const HANDLER: u32 = 4;
    pub const USED: u32 = 5;
    pub const FAULT: u32 = 6;
    pub const COLLECT: u32 = 7;
}

/// The shapes of a host function.
pub mod kind {
    pub const SCALAR: u8 = 0;
    pub const VARIABLE: u8 = 1;
    pub const HISTORY: u8 = 2;
    pub const GATED: u8 = 3;
    pub const INTERACTION: u8 = 4;
    pub const TIMER: u8 = 5;
    pub const ASYNC_TEXT: u8 = 6;
}

/// Host functions without a Lua name.
pub const WAIT_TIMER: u32 = 0;
pub const WAIT_INTERACTION: u32 = 1;
pub const READ_DATE: u32 = 2;
pub const FIRST_NAMED: u32 = 3;

pub struct Malformed;
pub type Read<T> = Result<T, Malformed>;

pub trait Put {
    fn out(&mut self) -> &mut Vec<u8>;
    fn u8(&mut self, value: u8) { self.out().push(value); }
    fn u32(&mut self, value: u32) { self.out().extend_from_slice(&value.to_le_bytes()); }
    fn f64(&mut self, value: f64) { self.out().extend_from_slice(&value.to_le_bytes()); }
    fn i64(&mut self, value: i64) { self.out().extend_from_slice(&value.to_le_bytes()); }
    fn bytes(&mut self, value: &[u8]) { self.u32(value.len() as u32); self.out().extend_from_slice(value); }
    fn units(&mut self, value: &[u16]) {
        self.u32(value.len() as u32);
        let out = self.out();
        out.reserve(value.len() * 2);
        for unit in value { out.extend_from_slice(&unit.to_le_bytes()); }
    }
}
impl Put for Vec<u8> { fn out(&mut self) -> &mut Vec<u8> { self } }

pub struct Input<'a>(pub &'a [u8]);
impl<'a> Input<'a> {
    pub fn take(&mut self, count: usize) -> Read<&'a [u8]> {
        if count > self.0.len() { return Err(Malformed); }
        let (head, rest) = self.0.split_at(count);
        self.0 = rest;
        Ok(head)
    }
    fn array<const N: usize>(&mut self) -> Read<[u8; N]> { self.take(N)?.try_into().map_err(|_| Malformed) }
    pub fn u8(&mut self) -> Read<u8> { Ok(self.array::<1>()?[0]) }
    pub fn u32(&mut self) -> Read<u32> { Ok(u32::from_le_bytes(self.array()?)) }
    pub fn f64(&mut self) -> Read<f64> { Ok(f64::from_le_bytes(self.array()?)) }
    pub fn i64(&mut self) -> Read<i64> { Ok(i64::from_le_bytes(self.array()?)) }
    pub fn bytes(&mut self) -> Read<&'a [u8]> { let count = self.u32()? as usize; self.take(count) }
    pub fn text(&mut self) -> Read<String> { String::from_utf8(self.bytes()?.to_vec()).map_err(|_| Malformed) }
    pub fn units(&mut self) -> Read<Vec<u16>> {
        let count = self.u32()? as usize;
        let bytes = self.take(count.checked_mul(2).ok_or(Malformed)?)?;
        Ok(bytes.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect())
    }
    pub fn is_empty(&self) -> bool { self.0.is_empty() }
}

pub fn put_scalar(out: &mut Vec<u8>, value: &Scalar) {
    match value {
        Scalar::Nil => out.u8(0),
        Scalar::Boolean(value) => out.u8(1 + u8::from(*value)),
        Scalar::Number(value) => { out.u8(3); out.f64(*value); }
        Scalar::String(value) => { out.u8(4); out.bytes(value.as_bytes()); }
        Scalar::Other => out.u8(5),
    }
}
pub fn scalar(input: &mut Input) -> Read<Scalar> {
    Ok(match input.u8()? {
        0 => Scalar::Nil, 1 => Scalar::Boolean(false), 2 => Scalar::Boolean(true), 3 => Scalar::Number(input.f64()?),
        4 => Scalar::String(input.text()?), 5 => Scalar::Other, _ => return Err(Malformed),
    })
}

pub fn put_scalar_return(out: &mut Vec<u8>, value: &Result<ScalarReturn, String>) {
    match value {
        Ok(ScalarReturn::NoValues) => out.u8(0),
        Ok(ScalarReturn::One(value)) => { out.u8(1); put_scalar(out, value); }
        Ok(ScalarReturn::Unsupported(label)) => { out.u8(2); out.bytes(label.as_bytes()); }
        Err(error) => { out.u8(3); out.bytes(error.as_bytes()); }
    }
}
pub fn scalar_return(input: &mut Input) -> Read<Result<ScalarReturn, String>> {
    Ok(match input.u8()? {
        0 => Ok(ScalarReturn::NoValues), 1 => Ok(ScalarReturn::One(scalar(input)?)),
        2 => Ok(ScalarReturn::Unsupported(input.text()?)), 3 => Err(input.text()?), _ => return Err(Malformed),
    })
}

pub fn put_gate_arguments(out: &mut Vec<u8>, values: &[GateArgument]) {
    out.u32(values.len() as u32);
    for value in values {
        match value {
            GateArgument::Nil => out.u8(0),
            GateArgument::Boolean(value) => out.u8(1 + u8::from(*value)),
            GateArgument::Number(value) => { out.u8(3); out.f64(*value); }
            GateArgument::String(value) => { out.u8(4); out.bytes(value); }
            GateArgument::Other => out.u8(5),
        }
    }
}
pub fn gate_arguments(input: &mut Input) -> Read<Vec<GateArgument>> {
    let count = input.u32()?;
    let mut values = Vec::new();
    for _ in 0..count {
        values.push(match input.u8()? {
            0 => GateArgument::Nil, 1 => GateArgument::Boolean(false), 2 => GateArgument::Boolean(true),
            3 => GateArgument::Number(input.f64()?), 4 => GateArgument::String(input.bytes()?.to_vec()),
            5 => GateArgument::Other, _ => return Err(Malformed),
        });
    }
    Ok(values)
}

pub fn put_gated(out: &mut Vec<u8>, value: Gated) {
    match value {
        Gated::Refused => out.u8(0),
        Gated::Declined => out.u8(1),
        Gated::Raised(_) => out.u8(2),
    }
}
pub fn gated(input: &mut Input) -> Read<Gated> {
    Ok(match input.u8()? { 0 => Gated::Refused, 1 => Gated::Declined, 2 => Gated::Raised("refused by the host"), _ => return Err(Malformed) })
}

pub fn put_timer(out: &mut Vec<u8>, value: TimerCall) {
    match value {
        TimerCall::Refused => out.u8(0),
        TimerCall::Declined => out.u8(1),
        TimerCall::Start(delay) => { out.u8(2); out.f64(delay.as_secs_f64()); }
    }
}
pub fn timer(input: &mut Input) -> Read<TimerCall> {
    Ok(match input.u8()? {
        0 => TimerCall::Refused, 1 => TimerCall::Declined,
        2 => TimerCall::Start(Duration::try_from_secs_f64(input.f64()?).map_err(|_| Malformed)?), _ => return Err(Malformed),
    })
}

pub fn put_interaction(out: &mut Vec<u8>, value: &Interaction) {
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
pub fn interaction(input: &mut Input) -> Read<Interaction> {
    Ok(match input.u8()? {
        0 => Interaction::Done, 1 => Interaction::Pending(input.u32()?), 2 => Interaction::Resolved(input.units()?),
        3 => Interaction::Rejected(input.units()?), 4 => Interaction::Thrown(input.units()?), 5 => Interaction::Refused,
        6 => Interaction::Limit, 7 => Interaction::Declined, 8 => Interaction::Cancelled, _ => return Err(Malformed),
    })
}

fn put_host_value(out: &mut Vec<u8>, value: &HostValue) {
    match value {
        HostValue::Boolean(value) => out.u8(u8::from(*value)),
        HostValue::Text(units) => { out.u8(2); out.units(units); }
        HostValue::List(values) => { out.u8(3); out.u32(values.len() as u32); for value in values { put_host_value(out, value); } }
        HostValue::Fields(_) => out.u8(0),
    }
}
fn host_value(input: &mut Input, depth: usize) -> Read<HostValue> {
    if depth > 64 { return Err(Malformed); }
    Ok(match input.u8()? {
        0 => HostValue::Boolean(false), 1 => HostValue::Boolean(true), 2 => HostValue::Text(input.units()?),
        3 => { let count = input.u32()?; let mut list = Vec::new(); for _ in 0..count { list.push(host_value(input, depth + 1)?); } HostValue::List(list) }
        _ => return Err(Malformed),
    })
}

pub fn put_reply(out: &mut Vec<u8>, value: &InteractionReply) {
    use InteractionReply::*;
    match value {
        Text(id, units) => { out.u8(0); out.u32(*id); out.units(units); }
        Value(id, value) => { out.u8(1); out.u32(*id); put_host_value(out, value); }
        Boolean(id, value) => { out.u8(2); out.u32(*id); out.u8(u8::from(*value)); }
        Integer(id, value) => { out.u8(3); out.u32(*id); out.i64(*value); }
        List(id, values) => { out.u8(4); out.u32(*id); out.u32(values.len() as u32); for units in values { out.units(units); } }
        Rejected(id, units) => { out.u8(5); out.u32(*id); out.units(units); }
        Error(id, units) => { out.u8(6); out.u32(*id); out.units(units); }
        Timer => out.u8(7),
        Cancelled => out.u8(8),
    }
}
pub fn reply(input: &mut Input) -> Read<InteractionReply> {
    Ok(match input.u8()? {
        0 => InteractionReply::Text(input.u32()?, input.units()?), 1 => InteractionReply::Value(input.u32()?, host_value(input, 0)?),
        2 => InteractionReply::Boolean(input.u32()?, input.u8()? != 0), 3 => InteractionReply::Integer(input.u32()?, input.i64()?),
        4 => { let (id, count) = (input.u32()?, input.u32()?); let mut list = Vec::new(); for _ in 0..count { list.push(input.units()?); } InteractionReply::List(id, list) }
        5 => InteractionReply::Rejected(input.u32()?, input.units()?), 6 => InteractionReply::Error(input.u32()?, input.units()?),
        7 => InteractionReply::Timer, 8 => InteractionReply::Cancelled, _ => return Err(Malformed),
    })
}

pub fn put_async_text(out: &mut Vec<u8>, value: &AsyncText) {
    match value {
        AsyncText::Refused => out.u8(0),
        AsyncText::Declined => out.u8(1),
        AsyncText::Cancelled => out.u8(2),
        AsyncText::Resolved(units) => { out.u8(3); out.units(units); }
        AsyncText::Rejected(units) => { out.u8(4); out.units(units); }
    }
}
pub fn async_text(input: &mut Input) -> Read<AsyncText> {
    Ok(match input.u8()? {
        0 => AsyncText::Refused, 1 => AsyncText::Declined, 2 => AsyncText::Cancelled, 3 => AsyncText::Resolved(input.units()?),
        4 => AsyncText::Rejected(input.units()?), _ => return Err(Malformed),
    })
}

struct Events<'a>(&'a mut Vec<u8>);
impl ValueVisitor for Events<'_> {
    fn visit(&mut self, event: ValueEvent<'_>) -> Result<(), String> {
        let out = &mut *self.0;
        match event {
            ValueEvent::Undefined => out.u8(0),
            ValueEvent::Null => out.u8(1),
            ValueEvent::Boolean(value) => out.u8(2 + u8::from(value)),
            ValueEvent::Number(value) => { out.u8(4); out.f64(value); }
            ValueEvent::Text(units) => { out.u8(5); out.units(units); }
            ValueEvent::Array(_) => out.u8(6),
            ValueEvent::Object(_) => out.u8(7),
            ValueEvent::Key(units) => { out.u8(8); out.units(units); }
            ValueEvent::End => out.u8(9),
        }
        Ok(())
    }
}
pub fn put_variable(out: &mut Vec<u8>, value: &VariableValue) -> Result<(), String> { value.visit_own(&mut Events(out)) }

/// Scalars, arrays and plain objects. Aliases are written out.
pub fn variable(input: &mut Input, limits: ValueLimits) -> Read<VariableValue> {
    enum Frame { Array(Vec<VariableValue>), Object(Vec<(Vec<u16>, VariableValue)>, Option<Vec<u16>>) }
    let mut stack: Vec<Frame> = Vec::new();
    loop {
        let value = match input.u8()? {
            0 | 1 => VariableValue::scalar(Scalar::Nil, limits),
            2 => VariableValue::scalar(Scalar::Boolean(false), limits),
            3 => VariableValue::scalar(Scalar::Boolean(true), limits),
            4 => VariableValue::scalar(Scalar::Number(input.f64()?), limits),
            5 => VariableValue::text(input.units()?, limits),
            6 => { stack.push(Frame::Array(Vec::new())); continue; }
            7 => { stack.push(Frame::Object(Vec::new(), None)); continue; }
            8 => { let units = input.units()?; let Some(Frame::Object(_, key)) = stack.last_mut() else { return Err(Malformed) }; *key = Some(units); continue; }
            9 => match stack.pop().ok_or(Malformed)? {
                Frame::Array(values) => VariableValue::array(values, limits),
                Frame::Object(values, _) => VariableValue::object(values, limits),
            },
            _ => return Err(Malformed),
        };
        match stack.last_mut() {
            None => return Ok(value),
            Some(Frame::Array(values)) => values.push(value),
            Some(Frame::Object(values, key)) => values.push((key.take().ok_or(Malformed)?, value)),
        }
    }
}

pub fn put_variable_return(out: &mut Vec<u8>, value: &Result<VariableReturn, String>) {
    match value {
        Ok(VariableReturn::NoValues) => out.u8(0),
        Ok(VariableReturn::One(value)) => { out.u8(1); let _ = put_variable(out, value); }
        Ok(VariableReturn::Unsupported(label)) => { out.u8(2); out.bytes(label.as_bytes()); }
        Err(error) => { out.u8(3); out.bytes(error.as_bytes()); }
    }
}
pub fn variable_return(input: &mut Input, limits: ValueLimits) -> Read<Result<VariableReturn, String>> {
    Ok(match input.u8()? {
        0 => Ok(VariableReturn::NoValues), 1 => Ok(VariableReturn::One(variable(input, limits)?)),
        2 => Ok(VariableReturn::Unsupported(input.text()?)), 3 => Err(input.text()?), _ => return Err(Malformed),
    })
}

pub fn put_prepared(out: &mut Vec<u8>, value: PreparedHistory) {
    let (tag, number) = match value { PreparedHistory::One(number) => (0, number), PreparedHistory::Recent(number) => (1, number), PreparedHistory::Full => (2, NumberArgument::Invalid) };
    out.u8(tag);
    match number { NumberArgument::Value(value) => { out.u8(1); out.f64(value); } NumberArgument::Invalid => out.u8(0) }
}
pub fn prepared(input: &mut Input) -> Read<PreparedHistory> {
    let tag = input.u8()?;
    let number = if input.u8()? == 1 { NumberArgument::Value(input.f64()?) } else { NumberArgument::Invalid };
    Ok(match tag { 0 => PreparedHistory::One(number), 1 => PreparedHistory::Recent(number), 2 => PreparedHistory::Full, _ => return Err(Malformed) })
}

/// Collects the events of a history reader as bytes. The guest plays them into fresh tables.
pub struct HistoryBytes { pub out: Vec<u8>, pub direct: bool }
impl HistorySink for HistoryBytes {
    fn direct(&self) -> bool { self.direct }
    fn emit(&mut self, event: HistoryEvent<'_>) -> bool {
        if !self.direct { return true; }
        let out = &mut self.out;
        match event {
            HistoryEvent::Null => out.u8(0),
            HistoryEvent::Boolean(value) => out.u8(1 + u8::from(value)),
            HistoryEvent::Number(text) => { out.u8(3); out.bytes(text.as_bytes()); }
            HistoryEvent::Text(text) => { out.u8(4); out.bytes(text.as_bytes()); }
            HistoryEvent::Key(text) => { out.u8(5); out.bytes(text.as_bytes()); }
            HistoryEvent::Array(count) => { out.u8(6); out.u32(count as u32); }
            HistoryEvent::Object => out.u8(7),
            HistoryEvent::End => out.u8(8),
            HistoryEvent::Checkpoint => out.u8(9),
        }
        true
    }
}
pub fn play_history(input: &mut Input, sink: &mut dyn HistorySink) -> Read<()> {
    fn text<'a>(input: &mut Input<'a>) -> Read<&'a str> { std::str::from_utf8(input.bytes()?).map_err(|_| Malformed) }
    while !input.is_empty() {
        let event = match input.u8()? {
            0 => HistoryEvent::Null, 1 => HistoryEvent::Boolean(false), 2 => HistoryEvent::Boolean(true),
            3 => HistoryEvent::Number(text(input)?), 4 => HistoryEvent::Text(text(input)?), 5 => HistoryEvent::Key(text(input)?),
            6 => HistoryEvent::Array(input.u32()? as usize), 7 => HistoryEvent::Object, 8 => HistoryEvent::End, 9 => HistoryEvent::Checkpoint,
            _ => return Err(Malformed),
        };
        if !sink.emit(event) { break; }
    }
    Ok(())
}

/// How one call into the guest ended.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome { Value(Scalar), Ignored, Failed(String), Terminal(Terminal) }
pub fn put_outcome(out: &mut Vec<u8>, value: &Outcome) {
    match value {
        Outcome::Value(value) => { out.u8(0); put_scalar(out, value); }
        Outcome::Ignored => out.u8(1),
        Outcome::Failed(error) => { out.u8(2); out.bytes(error.as_bytes()); }
        Outcome::Terminal(Terminal::Cancelled) => out.u8(3),
        Outcome::Terminal(Terminal::Deadline) => out.u8(4),
    }
}
pub fn outcome(input: &mut Input) -> Read<Outcome> {
    Ok(match input.u8()? {
        0 => Outcome::Value(scalar(input)?), 1 => Outcome::Ignored, 2 => Outcome::Failed(input.text()?),
        3 => Outcome::Terminal(Terminal::Cancelled), 4 => Outcome::Terminal(Terminal::Deadline), _ => return Err(Malformed),
    })
}
