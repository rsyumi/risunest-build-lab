//! What the app and a Lua engine say to each other. An [`Engine`] is one way to run Lua, a [`Runtime`] one open instance
//! of it with its own globals. Functions of the app stay closures on the side of the app, whatever runs the script.
mod function;
mod text;
mod value;
#[cfg(test)]
mod value_tests;
pub use function::{AsyncText, DateRead, Function, GateArgument, Gated, Held, HistoryEvent, HistoryReader, HistoryReturn,
    HistorySink, HostValue, Interaction, InteractionReply, Lease, NumberArgument, PreparedHistory, ScalarReturn, Services,
    TimerCall, VariableReturn, Wait};
pub use text::{diagnostic, js_number, js_source_bytes, js_string_bytes, js_string_units, js_unchanged, units_are};
pub use value::{Js, Leniency, Node, PropertyKeyVisitor, Prototype, Scalar, ValueEvent, ValueLimits, ValueVisitor, VariableValue};
use std::{fmt, sync::{atomic::{AtomicBool, Ordering}, Arc}, time::Duration};

/// Stands before the text of an error that is the script's own mistake, when a function of the app raises it.
pub const SCRIPT_ERROR: &str = "lua-script-error:";
/// Why an engine itself ends a script: the memory a runtime may use is full.
pub const MEMORY_LABEL: &str = "lua-memory";
/// Why an engine itself ends a script: a value is larger than [`ValueLimits`] allow.
pub const LIMIT_LABEL: &str = "lua-host-limit";

/// The label of a script that ended because the app does not serve the function `name`.
pub fn declined_label(name: &str) -> String { format!("lua-host:{name}") }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language { Lua54 }

/// What the memory budget of a runtime counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryCount {
    /// The live heap of the script, which also shrinks while the runtime is open.
    Heap,
    /// All memory the runtime holds. It can give some of it back between two runs.
    Whole,
}

/// What an engine says about itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct About {
    pub name: &'static str,
    pub language: Language,
    /// A fault of the engine's own code ends only the runtime, and not the process.
    pub isolated: bool,
    /// It can load what `string.dump` made, where [`Setup::packed`] allows it.
    pub bytecode: bool,
    pub memory: MemoryCount,
}

/// One way to run Lua.
pub trait Engine: Sync {
    fn about(&self) -> About;

    /// Opens a runtime on the calling thread, where it stays. No script code runs here.
    fn open(&self, setup: Setup<'_>) -> Result<Box<dyn Runtime>, Error>;

    /// What the compiler says about a text it refuses, or `None` for one it takes. The text never runs, and a packed script
    /// is none.
    fn check_syntax(&self, chunk: &[u8]) -> Result<Option<Vec<u8>>, Error>;
}

/// An open instance of an engine. Globals stay from one call to the next.
pub trait Runtime {
    /// Runs one call to its end. Time the app takes for [`Services::wait`] and for an [`AsyncText`] does not count against
    /// `duration`; `cancellation` ends the call at any time. Only after an [`Outcome`] that is [`Outcome::reusable`] may the
    /// runtime run again, if it is not [`Runtime::spent`]. After any other outcome and after an error the app closes it.
    ///
    /// A panic of a function of the app arrives here as [`Error::Panic`], whatever the script made of it.
    fn run(&mut self, call: Call<'_>, duration: Duration, cancellation: &Cancellation) -> Result<Outcome, Error>;

    /// Whether the runtime ended with its last call, which can be also after an outcome that is [`Outcome::reusable`]. Then
    /// that outcome holds, and the app closes the runtime and opens a new one for the next call.
    fn spent(&self) -> bool { false }
}

/// All a runtime gets when it opens.
pub struct Setup<'a> {
    pub limits: Limits,
    /// The shared allowance. Without one only `limits` bound the memory.
    pub memory: Option<Arc<dyn MemoryBudget>>,
    /// The files `require` finds: name and source. An engine may answer calls of the module `json` itself where a script
    /// cannot tell. One that does not is only slower.
    pub modules: &'a [(&'a str, &'a str)],
    /// The globals the app serves. Of two with one name the later stays.
    pub functions: Vec<(&'a str, Function)>,
    /// Whether the scripts may load what `string.dump` made. Lua does not check such a script, which can break the engine on
    /// purpose, so only an [`About::isolated`] engine may be told so. Any other engine loads texts whatever stands here.
    pub packed: bool,
    pub services: Services,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// What the scripts of one runtime may use.
    pub memory_bytes: usize,
    pub source_bytes: usize,
    pub values: ValueLimits,
}

impl Default for Limits {
    fn default() -> Self {
        Self { memory_bytes: 16 * 1024 * 1024, source_bytes: 256 * 1024, values: ValueLimits::default() }
    }
}

/// An allowance several runtimes share. The thread of the runtime calls it, also while the runtime closes. An
/// implementation must not panic or use the runtime.
pub trait MemoryBudget: Send + Sync {
    /// Charge a positive byte delta, or decline it without changing the balance. The script then runs out of memory.
    fn try_reserve(&self, bytes: usize) -> bool;
    /// Return bytes that are free again.
    fn release(&self, bytes: usize);
}

/// What a runtime runs. Each text is a JS string, and enters Lua as Wasmoon passes one.
#[derive(Clone, Copy)]
pub enum Call<'a> {
    /// Runs a source, and drops what it returns. The interactions that it leaves open, and those that start behind their
    /// answers, are answered before the run ends, up to 256 of them. A timer is not waited for.
    Source(&'a str),
    /// `callListenMain(mode, key, value, meta)`.
    Listener([&'a [u16]; 4]),
    /// `await getFunction(name)(...arguments)` of `runScripted`.
    Handler { name: &'a [u16], arguments: &'a [&'a [u16]] },
}

/// How a call ended.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// A [`Call::Source`] ran to its end.
    Loaded,
    /// The string result of a [`Call::Listener`] as Wasmoon reads it into JS, or `None` when it keeps the value.
    Listener(Option<Vec<u16>>),
    /// The first result of a [`Call::Handler`] once settled. Nil, null, what is no scalar, and a missing function give
    /// `Scalar::Nil`.
    Handler(Scalar),
    /// The script raised this error.
    Failed(String),
    /// A limit of the engine or a function of the app ended the script for the reason the label names.
    Stopped(String),
    /// The time or the cancellation ended the script.
    Terminal(Terminal),
}

impl Outcome {
    /// Whether the runtime may run again.
    pub fn reusable(&self) -> bool { !matches!(self, Self::Stopped(_) | Self::Terminal(_)) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Terminal {
    Cancelled,
    Deadline,
}

/// Why an engine could not open, load or go on. Each text holds at most what [`diagnostic`] leaves of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The compiler refused the source.
    Syntax(String),
    Memory,
    Stack,
    /// The engine refused the call, for example for the size of an argument.
    Message(String),
    /// The engine broke, and only this runtime with it.
    Fault(String),
    /// Code of this process panicked: a function of the app, or an engine that is not [`About::isolated`]. The runtime is
    /// gone.
    Panic,
}

impl fmt::Display for Error {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(text) | Self::Message(text) => output.write_str(text),
            Self::Memory => output.write_str("not enough memory"),
            Self::Stack => output.write_str("stack overflow"),
            Self::Fault(text) => write!(output, "the Lua engine broke: {text}"),
            Self::Panic => output.write_str("the code around the Lua engine panicked"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn cancel(&self) { self.0.store(true, Ordering::Release); }
    pub fn is_cancelled(&self) -> bool { self.0.load(Ordering::Acquire) }
    /// The flag itself, for an engine that looks at it from its own code.
    pub fn flag(&self) -> &Arc<AtomicBool> { &self.0 }
}
