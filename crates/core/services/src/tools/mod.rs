//! Built-in tool servers: the `internal:` entries `initializeMCPs` (`src/ts/process/mcp/mcp.ts`) creates as
//! `MCPClientLike` subclasses and that run outside the page. The owner keeps one [`Server`] per selected entry, as
//! `MCPs[url]` keeps its client, and runs each client method as a [`Run`] over the exchange in
//! [`exchange`](crate::exchange), with the [`Server`] as the machine's context.
//!
//! A run takes the MCP client core's [`Call`] and ends with its [`Outcome`], so the owner handles a built-in entry and
//! a remote one alike:
//! - [`Call::Connect`] gives what `checkHandshake()` resolves with, the server's `serverInfo`;
//! - [`Call::ListTools`] gives what `getToolList()` resolves with, each definition in the key order and value forms
//!   `JSON.stringify` writes into a request body;
//! - [`Call::CallTool`] gives the content parts `callTool(name, arguments)` resolves with, or `String(error)` of what
//!   it throws, a name the server does not offer included;
//! - [`Call::Close`] gives `undefined`, as `destroy()` does.
//!
//! Which entry a tool name goes to is the owner's choice: `mcp.ts` calls the first entry whose list has the name and
//! answers a name no entry lists with [`not_found`].
//!
//! A built-in that reaches outside the crate (an HTTP request, an embedding, a stored value) asks for it as a
//! [`Need`] of its run and continues on the reply. `dice` asks for nothing, so each of its runs
//! ends at its first step; it draws `Math.random` from the server's [`Rng`], in the order and number TypeScript calls it.
//! `googlesearch` asks for the stored credentials, the prompts and the search request; `graphmem` for the chat
//! variable it keeps its entries in and for the embeddings.

mod dice;
mod googlesearch;
mod graphmem;
#[cfg(test)]
mod replay;

pub use crate::mcp::{Call, Outcome};

use crate::exchange::{Machine, Need, Reply, ServiceError, Step};
use crate::js::{self, Fault, Js, Units};
use risunest_ir::chat::copy_value;
use risunest_ir::rng::Rng;
use risunest_ir::{Budget, Error, OwnedVec, Text, TextBuilder, Value};

/// The built-ins this module serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Builtin {
    /// `internal:dice`, `DiceClient` of `src/ts/process/mcp/dice.ts`.
    Dice,
    /// `internal:googlesearch`, `GoogleSearchClient` of `src/ts/process/mcp/googlesearchclient.ts`.
    GoogleSearch,
    /// `internal:graphmem`, `GraphMemClient` of `src/ts/process/mcp/graphmem.ts`.
    GraphMem,
}

impl Builtin {
    const ALL: [Self; 3] = [Self::Dice, Self::GoogleSearch, Self::GraphMem];

    /// The built-in `initializeMCPs` creates for an `internal:` URL, when this module serves it.
    pub fn from_url(url: &Text) -> Option<Self> { Self::ALL.into_iter().find(|builtin| url.equals_ascii(builtin.url().as_bytes())) }

    /// The URL `initializeMCPs` creates it for.
    pub fn url(self) -> &'static str {
        match self {
            Self::Dice => "internal:dice",
            Self::GoogleSearch => "internal:googlesearch",
            Self::GraphMem => "internal:graphmem",
        }
    }
}

/// One built-in entry: the state its calls share, as the client object keeps it in TypeScript, and the source of
/// `Math.random`.
pub struct Server {
    builtin: Builtin,
    rng: Box<dyn Rng + Send>,
    /// The credentials and `initialized` flag of `internal:googlesearch`, charged to the budget of the run that set them.
    google: googlesearch::Credentials,
}

impl Server {
    pub fn new(builtin: Builtin, rng: Box<dyn Rng + Send>) -> Self { Self { builtin, rng, google: googlesearch::Credentials::default() } }

    pub fn builtin(&self) -> Builtin { self.builtin }

    /// The client's `serverInfo` as it stands, which the plugin host tool bridge reads without a handshake.
    pub fn server_info(&self, budget: &Budget) -> Result<Value, ServiceError> {
        budget.check()?;
        Ok(match self.builtin {
            Builtin::Dice => dice::server_info(budget)?,
            Builtin::GoogleSearch => googlesearch::server_info(budget)?,
            Builtin::GraphMem => graphmem::server_info(budget)?,
        })
    }
}

impl std::fmt::Debug for Server {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Server").field("builtin", &self.builtin).finish_non_exhaustive()
    }
}

/// One call on a [`Server`], from its first step to its [`Outcome`]. A run ends with [`ServiceError::Limit`] or
/// [`ServiceError::Cancelled`] where the budget ends it or the host answers [`Reply::Cancelled`], answers a step out of
/// order with `Protocol("tools-step-order")` and a reply that does not answer its need with `Protocol("tools-reply")`.
pub struct Run {
    state: State,
}

enum State {
    Ready(Call),
    Google(googlesearch::Pending),
    Graph(graphmem::Pending),
    Ended,
}

/// What one step of a built-in gives: the need it waits on with the state it resumes from, or its outcome.
enum Flow<P> {
    Ask(P, Need),
    Done(Outcome),
}

impl Run {
    pub fn new(call: Call) -> Self { Self { state: State::Ready(call) } }

    fn step<P>(&mut self, flow: Flow<P>, pending: impl FnOnce(P) -> State) -> Step<Outcome> {
        match flow {
            Flow::Ask(state, need) => {
                self.state = pending(state);
                Step::Need(need)
            }
            Flow::Done(outcome) => Step::Done(outcome),
        }
    }
}

impl std::fmt::Debug for Run {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = match self.state {
            State::Ready(_) => "ready",
            State::Google(_) | State::Graph(_) => "waiting",
            State::Ended => "ended",
        };
        formatter.debug_struct("Run").field("state", &state).finish()
    }
}

impl Machine for Run {
    type Context = Server;
    type Output = Outcome;

    fn start(&mut self, server: &mut Server, budget: &Budget) -> Result<Step<Outcome>, ServiceError> {
        let State::Ready(call) = std::mem::replace(&mut self.state, State::Ended) else {
            return Err(ServiceError::Protocol("tools-step-order"));
        };
        budget.check()?;
        Ok(match server.builtin {
            Builtin::Dice => Step::Done(dice::run(call, server.rng.as_mut(), budget)?),
            Builtin::GoogleSearch => {
                let flow = googlesearch::start(call, &mut server.google, budget)?;
                self.step(flow, State::Google)
            }
            Builtin::GraphMem => {
                let flow = graphmem::start(call, budget)?;
                self.step(flow, State::Graph)
            }
        })
    }

    fn resume(&mut self, server: &mut Server, reply: Reply, budget: &Budget) -> Result<Step<Outcome>, ServiceError> {
        if !matches!(self.state, State::Google(_) | State::Graph(_)) { return Err(ServiceError::Protocol("tools-step-order")); }
        let state = std::mem::replace(&mut self.state, State::Ended);
        if matches!(reply, Reply::Cancelled) { return Err(ServiceError::Cancelled); }
        budget.check()?;
        Ok(match state {
            State::Google(pending) => {
                let flow = googlesearch::resume(pending, reply, &mut server.google, budget)?;
                self.step(flow, State::Google)
            }
            State::Graph(pending) => {
                let flow = graphmem::resume(pending, reply, budget)?;
                self.step(flow, State::Graph)
            }
            State::Ready(_) | State::Ended => return Err(ServiceError::Protocol("tools-step-order")),
        })
    }
}

/// What the `callTool` of `mcp.ts` resolves with when no selected entry lists `name`.
pub fn not_found(name: &Text, budget: &Budget) -> Result<Value, ServiceError> {
    let mut text = TextBuilder::new(budget)?;
    "Tool ".encode_utf16().chain(name.units()).chain(" not found on any MCP".encode_utf16()).try_for_each(|unit| text.unit(unit))?;
    Ok(text_content(text.finish()?, budget)?)
}

/// `[{ type: 'text', text }]`.
fn text_content(text: Text, budget: &Budget) -> Result<Value, Error> {
    let mut part = Value::Object(OwnedVec::new(budget)?);
    part.define(Text::from_str("type", budget)?, Value::Text(Text::from_str("text", budget)?), budget)?;
    part.define(Text::from_str("text", budget)?, Value::Text(text), budget)?;
    let mut parts = OwnedVec::new(budget)?;
    parts.push(part)?;
    Ok(Value::Array(parts))
}

/// `[{ type: 'text', text: prefix + rest }]`.
fn joined_content(prefix: &str, rest: &[u16], budget: &Budget) -> Result<Value, Error> {
    let mut text = js::utf16(prefix);
    budget.work(rest.len())?;
    text.extend_from_slice(rest);
    text_content(js::text(&text, budget)?, budget)
}

/// `const { first, ... } = args`, which throws on `undefined` and `null`.
fn destructure(args: Js<'_>, first: &str) -> Result<(), Fault> {
    let what = match args {
        Js::Undefined | Js::Value(Value::Undefined) => "undefined",
        Js::Value(Value::Null) => "null",
        _ => return Ok(()),
    };
    Err(js::thrown(&format!("TypeError: Cannot destructure property '{first}' of 'args' as it is {what}.")))
}

/// A copy of a value read from parsed JSON.
fn owned(value: Js<'_>, budget: &Budget) -> Result<Value, Error> {
    Ok(match value {
        Js::Undefined => Value::Undefined,
        Js::Value(value) => copy_value(value, 0, budget)?,
        Js::Number(number) => Value::Number(number),
        Js::Unit(unit) => Value::Text(js::text(&[unit], budget)?),
    })
}

/// `error instanceof Error ? error.message : 'Unknown error occurred'` for a thrown value carried as `String(error)`.
/// `String` of an `Error` is its name, then `: ` and its message unless that is empty; these clients see only
/// built-in errors, whose names end in `Error`, so text of another form is a thrown value that is no `Error`.
fn caught(thrown: &[u16]) -> Units {
    let identifier = |unit: u16| u8::try_from(unit).is_ok_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$');
    let name = thrown.iter().take_while(|&&unit| identifier(unit)).count();
    let suffix = js::utf16("Error");
    let is_error = thrown[..name].ends_with(&suffix);
    match &thrown[name..] {
        [] if is_error => Units::new(),
        [colon, space, message @ ..] if is_error && *colon == u16::from(b':') && *space == u16::from(b' ') => message.to_vec(),
        _ => js::utf16("Unknown error occurred"),
    }
}
