//! How a runtime opens, what it runs and how that ended.
use super::{duration, put_duration, put_scalar, scalar, Malformed, Read, Reader, Writer};
use risunest_lua_engine::{Call, Error, Function, HistoryReader, Limits, Outcome, Setup, Terminal, ValueLimits};
use std::time::Duration;

/// What the app tells the engine to do.
pub mod operation {
    /// An [`Opening`](super::Opening). The answer is an error or nothing.
    pub const OPEN: u32 = 0;
    /// A [`Running`](super::Running). The answer is an [`outcome`](super::outcome).
    pub const RUN: u32 = 1;
    /// A chunk to compile. The answer is an error, or what the compiler says.
    pub const SYNTAX: u32 = 2;
    /// A part of the rows a history reader writes, while the engine waits for that reader. The answer is a flag: go on.
    pub const ROWS: u32 = 3;
    /// The whole text of a history reader, in the same way.
    pub const TEXT: u32 = 4;
    /// Frees what no script can reach any more, in the time that the message gives.
    pub const COLLECT: u32 = 5;
    /// Puts the free areas aside. The app lets the guest have no more memory meanwhile.
    pub const REST: u32 = 6;
}

/// What the engine asks of the app. A smaller number is that of a function, in the order of the opening.
pub mod ask {
    pub const DATE: u32 = u32::MAX;
    pub const WAIT: u32 = u32::MAX - 1;
}

/// A [`Function`] without its closures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Scalars, Values, History(HistoryReader),
    Gated { asynchronous: bool },
    Timer,
    Interaction { asynchronous: bool, positional: usize, list: bool },
    AsyncText { positional: usize },
}

impl Shape {
    pub fn of(function: &Function) -> Self {
        match *function {
            Function::Scalars(_) => Self::Scalars,
            Function::Values(_) => Self::Values,
            Function::History { reader, .. } => Self::History(reader),
            Function::Gated { asynchronous, .. } => Self::Gated { asynchronous },
            Function::Timer(_) => Self::Timer,
            Function::Interaction { asynchronous, positional, list, .. } => Self::Interaction { asynchronous, positional, list },
            Function::AsyncText { positional, .. } => Self::AsyncText { positional },
        }
    }
}

fn put_shape(out: &mut Writer<'_, '_>, shape: Shape) {
    match shape {
        Shape::Scalars => out.u8(0),
        Shape::Values => out.u8(1),
        Shape::History(reader) => { out.u8(2); out.u8(match reader { HistoryReader::One => 0, HistoryReader::Recent => 1, HistoryReader::Full => 2 }); }
        Shape::Gated { asynchronous } => { out.u8(3); out.flag(asynchronous); }
        Shape::Timer => out.u8(4),
        Shape::Interaction { asynchronous, positional, list } => { out.u8(5); out.flag(asynchronous); out.count(positional); out.flag(list); }
        Shape::AsyncText { positional } => { out.u8(6); out.count(positional); }
    }
}
fn shape(input: &mut Reader<'_>) -> Read<Shape> {
    Ok(match input.u8()? {
        0 => Shape::Scalars,
        1 => Shape::Values,
        2 => Shape::History(match input.u8()? { 0 => HistoryReader::One, 1 => HistoryReader::Recent, 2 => HistoryReader::Full, _ => return Err(Malformed) }),
        3 => Shape::Gated { asynchronous: input.flag()? },
        4 => Shape::Timer,
        5 => Shape::Interaction { asynchronous: input.flag()?, positional: input.u32()? as usize, list: input.flag()? },
        6 => Shape::AsyncText { positional: input.u32()? as usize },
        _ => return Err(Malformed),
    })
}

/// A [`Setup`] without its closures, and the time since the first engine of the app opened, where `os.clock()` begins.
pub struct Opening<'a> { pub clock: Duration, pub limits: Limits, pub packed: bool, pub modules: Vec<(&'a str, &'a str)>, pub functions: Vec<(&'a str, Shape)> }

pub fn put_setup<'t>(out: &mut Writer<'t, '_>, setup: &Setup<'t>, clock: Duration) {
    put_duration(out, clock);
    let Limits { memory_bytes, source_bytes, values: ValueLimits { depth, nodes, utf8_bytes } } = setup.limits;
    for limit in [memory_bytes, source_bytes, depth, nodes, utf8_bytes] { out.count(limit); }
    out.flag(setup.packed);
    out.count(setup.modules.len());
    for (name, source) in setup.modules { out.text(name); out.text(source); }
    out.count(setup.functions.len());
    for (name, function) in &setup.functions { out.text(name); put_shape(out, Shape::of(function)); }
}

impl<'a> Opening<'a> {
    pub fn read(input: &mut Reader<'a>) -> Read<Self> {
        let clock = duration(input)?;
        let mut limit = || input.u32().map(|limit| limit as usize);
        let limits = Limits { memory_bytes: limit()?, source_bytes: limit()?,
            values: ValueLimits { depth: limit()?, nodes: limit()?, utf8_bytes: limit()? } };
        let packed = input.flag()?;
        let modules = input.list(|input| Ok((input.str()?, input.str()?)))?;
        let functions = input.list(|input| Ok((input.str()?, shape(input)?)))?;
        Ok(Self { clock, limits, packed, modules, functions })
    }
}

pub fn put_call<'t>(out: &mut Writer<'t, '_>, call: Call<'t>, time: Duration) {
    put_duration(out, time);
    match call {
        Call::Source(source) => { out.u8(0); out.text(source); }
        Call::Listener(arguments) => { out.u8(1); for argument in arguments { out.units(argument); } }
        Call::Handler { name, arguments } => {
            out.u8(2);
            out.units(name);
            out.count(arguments.len());
            for argument in arguments { out.units(argument); }
        }
    }
}

/// A [`Call`] with the time it has.
pub struct Running<'a> { pub time: Duration, pub what: Work<'a> }
pub enum Work<'a> { Source(&'a str), Listener([Vec<u16>; 4]), Handler { name: Vec<u16>, arguments: Vec<Vec<u16>> } }

impl<'a> Running<'a> {
    pub fn read(input: &mut Reader<'a>) -> Read<Self> {
        let time = duration(input)?;
        let what = match input.u8()? {
            0 => Work::Source(input.str()?),
            1 => Work::Listener([input.units()?, input.units()?, input.units()?, input.units()?]),
            2 => Work::Handler { name: input.units()?, arguments: input.list(Reader::units)? },
            _ => return Err(Malformed),
        };
        Ok(Self { time, what })
    }
}

pub fn put_error<'t>(out: &mut Writer<'t, '_>, error: &'t Error) {
    match error {
        Error::Syntax(text) => { out.u8(0); out.text(text); }
        Error::Memory => out.u8(1),
        Error::Stack => out.u8(2),
        Error::Message(text) => { out.u8(3); out.text(text); }
        Error::Fault(text) => { out.u8(4); out.text(text); }
        Error::Panic => out.u8(5),
    }
}
pub fn error(input: &mut Reader<'_>) -> Read<Error> {
    Ok(match input.u8()? {
        0 => Error::Syntax(input.text()?),
        1 => Error::Memory,
        2 => Error::Stack,
        3 => Error::Message(input.text()?),
        4 => Error::Fault(input.text()?),
        5 => Error::Panic,
        _ => return Err(Malformed),
    })
}

/// An answer that may be an error.
pub fn put_answer<'t, T>(out: &mut Writer<'t, '_>, value: &'t Result<T, Error>, put: impl FnOnce(&mut Writer<'t, '_>, &'t T)) {
    match value { Ok(value) => { out.u8(0); put(out, value); } Err(error) => { out.u8(1); put_error(out, error); } }
}
pub fn answer<T>(input: &mut Reader<'_>, read: impl FnOnce(&mut Reader<'_>) -> Read<T>) -> Read<Result<T, Error>> {
    Ok(match input.u8()? { 0 => Ok(read(input)?), 1 => Err(error(input)?), _ => return Err(Malformed) })
}

pub fn put_outcome<'t>(out: &mut Writer<'t, '_>, value: &'t Outcome) {
    match value {
        Outcome::Loaded => out.u8(0),
        Outcome::Listener(None) => out.u8(1),
        Outcome::Listener(Some(units)) => { out.u8(2); out.units(units); }
        Outcome::Handler(value) => { out.u8(3); put_scalar(out, value); }
        Outcome::Failed(text) => { out.u8(4); out.text(text); }
        Outcome::Stopped(label) => { out.u8(5); out.text(label); }
        Outcome::Terminal(Terminal::Cancelled) => out.u8(6),
        Outcome::Terminal(Terminal::Deadline) => out.u8(7),
    }
}
pub fn outcome(input: &mut Reader<'_>) -> Read<Outcome> {
    Ok(match input.u8()? {
        0 => Outcome::Loaded,
        1 => Outcome::Listener(None),
        2 => Outcome::Listener(Some(input.units()?)),
        3 => Outcome::Handler(scalar(input)?),
        4 => Outcome::Failed(input.text()?),
        5 => Outcome::Stopped(input.text()?),
        6 => Outcome::Terminal(Terminal::Cancelled),
        7 => Outcome::Terminal(Terminal::Deadline),
        _ => return Err(Malformed),
    })
}
