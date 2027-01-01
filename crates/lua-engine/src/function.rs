//! The functions of the app that a script calls, and what they get and give. An engine that runs elsewhere passes the same
//! values as bytes and calls the same closures. It may also pass what its script made up, in any order, so each function
//! checks its own access key. How many arguments a function gets is settled here: the closures of [`Function::interaction`]
//! and [`Function::async_text`] always see as many as they ask for.
use super::{Scalar, VariableValue};
use std::{any::Any, borrow::Cow, time::{Duration, Instant}};

/// Gives back what it stands for when it drops.
pub type Lease = Box<dyn Any>;

/// A value together with what has to live until the engine has copied it.
pub struct Held<T> { pub value: T, pub lease: Option<Lease> }

impl<T> From<T> for Held<T> { fn from(value: T) -> Self { Self { value, lease: None } } }
impl<T> AsRef<T> for Held<T> { fn as_ref(&self) -> &T { &self.value } }

type Scalars = dyn Fn(Vec<Scalar>) -> Result<Held<ScalarReturn>, String>;
type Values = dyn Fn(Vec<VariableValue>) -> Result<VariableReturn, String>;
type History = dyn Fn(PreparedHistory, &mut dyn HistorySink) -> Result<HistoryReturn, String>;
type Gate = dyn Fn(&[GateArgument]) -> Gated;
type Timer = dyn Fn(&[GateArgument]) -> TimerCall;
type Interact = dyn Fn(&[GateArgument], Option<&[GateArgument]>) -> Interaction;
type Text = dyn Fn(&[GateArgument], &VariableValue) -> AsyncText;

/// A global the app serves. An `Err` raises its text as a Lua error, which the script can catch.
pub enum Function {
    /// Scalar arguments, and at most one scalar back.
    Scalars(Box<Scalars>),
    /// Any arguments, read as Wasmoon reads them into JS, and at most one value back. The arguments of one call share what
    /// they refer to.
    Values(Box<Values>),
    /// A reader of the chat. The JSON text is the public result; the engine also offers the same rows as Lua tables to the
    /// wrapper of the scripts, through the global `__installHistory`.
    History { reader: HistoryReader, call: Box<History> },
    /// A function that returns nothing, or a promise of nothing when it is `asynchronous`.
    Gated { asynchronous: bool, call: Box<Gate> },
    /// A function that returns a promise of `true`, settled when its timer has run.
    Timer(Box<Timer>),
    /// A function whose answer comes later, through [`Services::wait`]. `call` gets `positional` arguments with the access
    /// key first, and the items of a `list` behind them. `admits` sees the key before the engine reads the rest, which a
    /// refused call thus never copies. It only saves that copy: `call` asks for the key again.
    Interaction { asynchronous: bool, positional: usize, list: bool, admits: Box<dyn Fn(&GateArgument) -> bool>, call: Box<Interact> },
    /// A function that answers with a promise of a text while the script stands still. It gets `positional` arguments, and
    /// the one behind them as a value.
    AsyncText { positional: usize, call: Box<Text> },
}

impl Function {
    pub fn scalars(call: impl Fn(Vec<Scalar>) -> Result<Held<ScalarReturn>, String> + 'static) -> Self { Self::Scalars(Box::new(call)) }
    pub fn values(call: impl Fn(Vec<VariableValue>) -> Result<VariableReturn, String> + 'static) -> Self { Self::Values(Box::new(call)) }
    pub fn history(reader: HistoryReader,
        call: impl Fn(PreparedHistory, &mut dyn HistorySink) -> Result<HistoryReturn, String> + 'static) -> Self {
        Self::History { reader, call: Box::new(call) }
    }
    pub fn gated(asynchronous: bool, call: impl Fn(&[GateArgument]) -> Gated + 'static) -> Self {
        Self::Gated { asynchronous, call: Box::new(call) }
    }
    pub fn timer(call: impl Fn(&[GateArgument]) -> TimerCall + 'static) -> Self { Self::Timer(Box::new(call)) }
    pub fn interaction(asynchronous: bool, positional: usize, list: bool, admits: impl Fn(&GateArgument) -> bool + 'static,
        call: impl Fn(&[GateArgument], Option<&[GateArgument]>) -> Interaction + 'static) -> Self {
        Self::Interaction { asynchronous, positional, list, admits: Box::new(admits),
            call: Box::new(move |arguments, items| call(&exactly(arguments, positional), items.filter(|_| list))) }
    }
    pub fn async_text(positional: usize, call: impl Fn(&[GateArgument], &VariableValue) -> AsyncText + 'static) -> Self {
        Self::AsyncText { positional, call: Box::new(move |arguments, value| call(&exactly(arguments, positional), value)) }
    }
}

/// The first `count` arguments. What is missing is nil.
fn exactly(arguments: &[GateArgument], count: usize) -> Cow<'_, [GateArgument]> {
    match arguments.get(..count) {
        Some(arguments) => Cow::Borrowed(arguments),
        None => Cow::Owned(arguments.iter().cloned().chain(std::iter::repeat(GateArgument::Nil)).take(count).collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    #[test]
    fn a_function_gets_the_arguments_it_asks_for_whatever_an_engine_passes() {
        let text = |value: &str| GateArgument::String(value.as_bytes().to_vec());
        let seen = Rc::new(RefCell::new(Vec::new()));
        let record = |list: bool| {
            let seen = seen.clone();
            Function::interaction(true, 2, list, |_| true, move |arguments, items| {
                seen.borrow_mut().push((arguments.to_vec(), items.map(<[_]>::to_vec)));
                Interaction::Done
            })
        };
        let Function::Interaction { call, .. } = record(true) else { unreachable!() };
        call(&[], None);
        call(&[text("key"), text("a"), text("b")], Some(&[text("item")]));
        let Function::Interaction { call, .. } = record(false) else { unreachable!() };
        call(&[text("key")], Some(&[text("item")]));
        assert_eq!(*seen.borrow(), [
            (vec![GateArgument::Nil, GateArgument::Nil], None),
            (vec![text("key"), text("a")], Some(vec![text("item")])),
            (vec![text("key"), GateArgument::Nil], None),
        ]);
        let Function::AsyncText { call, .. } = Function::async_text(3, |arguments, _| match arguments {
            [_, _, GateArgument::Nil] => AsyncText::Refused,
            _ => AsyncText::Cancelled,
        }) else { unreachable!() };
        assert_eq!(call(&[text("key")], &VariableValue::undefined(Default::default())), AsyncText::Refused);
    }
}

/// What a runtime asks of the app without a call of the script.
pub struct Services {
    /// The clock and time zone of `os.time` and `os.date`, which decline a read that has no answer.
    pub date: Box<dyn Fn(DateRead) -> Option<f64>>,
    /// Waits for what an awaited promise needs, when no job of the script can go on.
    pub wait: Box<dyn Fn(Wait) -> InteractionReply>,
    /// Admits bytes that an engine holds outside its own memory: the arguments of [`Function::Values`],
    /// [`Function::History`] and [`Function::AsyncText`] and the copy of a value it returns. An `Err` ends the script for
    /// the reason its label names.
    pub reserve: Box<dyn Fn(usize) -> Result<Lease, String>>,
}

impl Default for Services {
    /// No dates, no answers, and no bound but that of the values.
    fn default() -> Self {
        Self { date: Box::new(|_| None), wait: Box::new(|_| InteractionReply::Cancelled), reserve: Box::new(|_| Ok(Box::new(()))) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    /// Only timers are pending, and the earliest is due then. The reply is [`InteractionReply::Timer`].
    Timer(Instant),
    /// An interaction is pending. With a timer, the wait ends with [`InteractionReply::Timer`] when that is due.
    Interaction(Option<Instant>),
}

/// What `os.time` and `os.date` ask of the host's `Date`, in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DateRead {
    /// `Date.now()`.
    Now,
    /// How far local time is ahead of UTC at an instant.
    Offset(f64),
    /// The instant of a local time, which is written as the UTC time with the same fields.
    Instant(f64),
}

#[derive(Clone, Debug, PartialEq)]
pub enum ScalarReturn {
    NoValues,
    One(Scalar),
    /// Ends the script for the reason this label names.
    Unsupported(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum VariableReturn {
    NoValues,
    One(VariableValue),
    /// Ends the script for the reason this label names.
    Unsupported(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryReturn {
    /// The sink got the whole answer.
    Written,
    /// Ends the script for the reason this label names.
    Unsupported(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryReader { One, Recent, Full }

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NumberArgument { Value(f64), Invalid }

/// What a script asks of a [`HistoryReader`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PreparedHistory { One(NumberArgument), Recent(NumberArgument), Full }

/// One step of the rows a history reader gives.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum HistoryEvent<'a> {
    Null, Boolean(bool),
    /// A number as JS writes it.
    Number(&'a str),
    Text(&'a str), Key(&'a str), Array(usize), Object, End,
    /// A place to look at the clock in a long row.
    Checkpoint,
}

/// Takes the answer of a history reader. After a `false` the app stops: the engine keeps what went wrong.
pub trait HistorySink {
    /// The rows become Lua tables from the events. Otherwise the script gets [`HistorySink::text`], and the events only
    /// mark the progress.
    fn direct(&self) -> bool;

    /// The engine runs nothing of the script here, so the app may have its state in use.
    fn emit(&mut self, event: HistoryEvent<'_>) -> bool;

    /// The rows as JSON, in one piece. The engine may run a finalizer of the script here, so nothing that a function of the
    /// app needs may be borrowed.
    fn text(&mut self, text: &str) -> bool;
}

/// An argument as the check of an access key sees it. A text holds the bytes of the Lua string.
#[derive(Clone, Debug, PartialEq)]
pub enum GateArgument { Nil, Boolean(bool), Number(f64), String(Vec<u8>), Other }

/// What a [`Function::Gated`] does with one call's arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gated {
    /// Returns what TS returns for a call its permission check refuses.
    Refused,
    /// Ends the script with [`declined_label`](crate::declined_label).
    Declined,
    /// Raises a Lua error with this message where the TS function throws, so the handler's error path runs.
    Raised(Cow<'static, str>),
}

/// What a [`Function::Timer`] does with one call's arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerCall {
    /// Returns nothing, as TS does for a call its permission check refuses.
    Refused,
    /// Ends the script with [`declined_label`](crate::declined_label).
    Declined,
    /// Returns a promise that fulfills with `true` once the timer, due after this long, has run.
    Start(Duration),
}

/// The answer of a [`Function::AsyncText`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AsyncText {
    /// What a call without its access key gets: a promise of nothing.
    Refused,
    /// Ends the script with [`declined_label`](crate::declined_label).
    Declined,
    /// The script ends as cancelled.
    Cancelled,
    Resolved(Vec<u16>),
    Rejected(Vec<u16>),
}

/// Starting an interaction never waits for the answer. Notices have no Lua return value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Interaction {
    Done,
    /// A promise that the [`InteractionReply`] with this number settles.
    Pending(u32),
    Resolved(Vec<u16>),
    Rejected(Vec<u16>),
    /// A promise rejected with a JS Error of this message.
    Thrown(Vec<u16>),
    /// What a call without its access key gets: a promise of nothing, or no result.
    Refused,
    /// Ends the script with [`LIMIT_LABEL`](crate::LIMIT_LABEL).
    Limit,
    /// Ends the script with [`declined_label`](crate::declined_label).
    Declined,
    /// The script ends as cancelled.
    Cancelled,
}

/// A JS value that Wasmoon copies into Lua, an array or a plain object as a table.
#[derive(Clone, Debug, PartialEq)]
pub enum HostValue {
    Boolean(bool),
    Text(Vec<u16>),
    List(Vec<HostValue>),
    Fields(Vec<(Cow<'static, str>, HostValue)>),
}

/// The first reply to a pending interaction, or the earliest timer if it became due first.
#[derive(Clone, Debug, PartialEq)]
pub enum InteractionReply {
    Text(u32, Vec<u16>),
    Value(u32, HostValue),
    Boolean(u32, bool),
    Integer(u32, i64),
    List(u32, Vec<Vec<u16>>),
    Rejected(u32, Vec<u16>),
    /// A rejected JS Error exposes its message to Lua, unlike a string rejection.
    Error(u32, Vec<u16>),
    Timer,
    /// The script ends as cancelled.
    Cancelled,
}
