//! Today's engine as the app sees it.
use super::{syntax::compile_message, Runtime, Step};
use mlua::TerminalReason;
use risunest_lua_engine::{self as contract, diagnostic, About, Call, Cancellation, Engine, Error, Function, Language, MemoryCount, Outcome, Setup};
use std::{panic::{catch_unwind, AssertUnwindSafe}, time::Duration};

/// Lua 5.4 in this process, where a fault of the engine is a fault of the app.
pub static NATIVE: &dyn Engine = &Native;

struct Native;

#[cfg(test)]
thread_local! {
    /// Makes the next run of this thread panic in the Rust around the VM.
    pub(super) static BREAKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl Engine for Native {
    fn about(&self) -> About {
        About { name: "native", language: Language::Lua54, isolated: false, bytecode: false, memory: MemoryCount::Heap }
    }

    fn open(&self, setup: Setup<'_>) -> Result<Box<dyn contract::Runtime>, Error> {
        contained(|| Runtime::open(setup, false)).map(|runtime| Box::new(runtime) as _)
    }

    fn check_syntax(&self, chunk: &[u8]) -> Result<Option<Vec<u8>>, Error> { contained(|| compile_message(chunk)) }
}

/// Opens the engine as [`NATIVE`] does, and keeps to [`Setup::packed`]. The caller must run in walls of its own: a packed
/// script that is made to can do in this process whatever the process can.
#[cfg(any(test, feature = "packed"))]
pub fn open_packed(setup: Setup<'_>) -> Result<Runtime, Error> {
    let packed = setup.packed;
    contained(|| Runtime::open(setup, packed))
}

/// A panic of the Rust around the engine ends only what it was doing.
fn contained<T>(run: impl FnOnce() -> mlua::Result<T>) -> Result<T, Error> {
    match catch_unwind(AssertUnwindSafe(run)) {
        Ok(result) => result.map_err(|error| refusal(&error)),
        Err(_) => Err(Error::Panic),
    }
}

fn refusal(error: &mlua::Error) -> Error {
    if matches!(error, mlua::Error::SyntaxError { .. }) { return Error::Syntax(diagnostic(error)); }
    // Lua can report a refused stack expansion as a stack error while the functions are registered.
    for cause in error.chain() {
        match cause.downcast_ref::<mlua::Error>() {
            Some(mlua::Error::MemoryError(_)) => return Error::Memory,
            Some(mlua::Error::StackError) => return Error::Stack,
            _ => {}
        }
    }
    Error::Message(diagnostic(error))
}

impl Runtime {
    /// A VM with the globals of the main-thread Wasmoon engine and the functions of the app.
    fn open(setup: Setup<'_>, packed: bool) -> mlua::Result<Self> {
        let Setup { limits, memory, modules, functions, services, packed: _ } = setup;
        let mut runtime = Self::bare(limits, memory, services, packed)?;
        runtime.install_wasmoon_profile(modules)?;
        let history = functions.iter().any(|(_, function)| matches!(function, Function::History { .. }));
        for (name, function) in functions { runtime.register(name, function)?; }
        if history { runtime.install_history_views()?; }
        Ok(runtime)
    }

    /// The wrapper of the scripts installs the direct readers only after it has defined the three script-visible helpers.
    pub fn install_history_views(&self) -> mlua::Result<()> {
        let install = self.lua.load(include_str!("history.lua")).set_name("history").eval::<mlua::Function>()?;
        self.lua.globals().raw_set("__installHistory", install)
    }
}

impl contract::Runtime for Runtime {
    fn run(&mut self, call: Call<'_>, duration: Duration, cancellation: &Cancellation) -> Result<Outcome, Error> {
        let cancellation = cancellation.clone();
        let done = catch_unwind(AssertUnwindSafe(|| {
            match call {
                Call::Source(source) => self.start_ignoring_result(source, duration, cancellation)?,
                Call::Listener(arguments) => self.start_listener(arguments, duration, cancellation)?,
                Call::Handler { name, arguments } => self.start_handler(name, arguments, duration, cancellation)?,
            }
            loop {
                let step = self.step();
                #[cfg(test)]
                if BREAKS.replace(false) { panic!("injected panic beside the VM"); }
                match step {
                    Step::Suspended => continue,
                    step => return Ok(step),
                }
            }
        }));
        // A panic in a function of the app retired the VM, whether the script caught it or not. One in the Rust around the
        // VM unwinds to here.
        let done = match done {
            Ok(done) if !self.panicked() => done,
            _ => return Err(self.break_down()),
        };
        if let Some(label) = self.declined() { return Ok(Outcome::Stopped(label)); }
        match done {
            Ok(Step::IgnoredComplete) => Ok(Outcome::Loaded),
            Ok(Step::ListenerComplete(result)) => Ok(Outcome::Listener(result)),
            Ok(Step::ScalarComplete(result)) => Ok(Outcome::Handler(result)),
            Ok(Step::Failed(message)) => Ok(Outcome::Failed(message)),
            Ok(Step::Terminal(reason)) => Ok(Outcome::Terminal(reason)),
            // No profile of the app has these.
            Ok(Step::Suspended | Step::Awaiting(_) | Step::Complete(_)) => Err(self.break_down()),
            Err(error) => match self.terminal_reason() {
                Some(reason) => Ok(Outcome::Terminal(reason)),
                None => Err(refusal(&error)),
            },
        }
    }
}

impl Runtime {
    /// Frees what no script can reach any more, between two runs. A script can have code that runs then, so this has a limit
    /// of time as a run has.
    pub fn collect(&mut self, duration: Duration) -> Result<(), Error> {
        let collected = catch_unwind(AssertUnwindSafe(|| self.collect_within(duration)));
        match collected {
            Ok(result) if !self.panicked() => result.map_err(|error| refusal(&error)),
            _ => Err(self.break_down()),
        }
    }

    fn break_down(&mut self) -> Error {
        self.lua.retire_terminal(TerminalReason::Cancelled);
        self.active = None;
        self.retired = true;
        Error::Panic
    }
}
