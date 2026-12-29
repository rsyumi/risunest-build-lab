//! Character and module triggers (`runTrigger`, `src/ts/process/triggers.ts`) as a sans-IO stage.
//!
//! [`runner::TriggerRun`] runs the start, input, output and manual events, and the display event in display mode, over
//! a [`input::TriggerInput`] copied from the stored records. It runs the v1 and v2 effects that need no plugin host:
//! variables and locals, conditions and loops, chat reads and edits, strings, arrays and dictionaries, system prompts
//! and nested `v2RunTrigger` calls, the display state effects of a display run, and, when the owner serves Lua
//! ([`runner::Dependencies`]), `triggerlua` through a `HostRequest::Lua`, and, when it serves page calls, the alert
//! effects through a `HostRequest::Page` and `v2Wait` through a `HostRequest::Wait`. Anything else declines in admission with a
//! named `StageError::Unsupported`, which [`runner::admit`] reports without running; a value the stage cannot
//! reproduce, such as an object CBS would read as a `{text, var}` result, declines when the run reaches it.

pub mod input;
pub mod runner;

mod js;
mod script;
mod vars;
