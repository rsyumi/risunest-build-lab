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
//! [`Need`](crate::exchange::Need) of its run and continues on the reply. `dice` asks for nothing, so each of its runs
//! ends at its first step; it draws `Math.random` from the server's [`Rng`], in the order and number TypeScript calls it.

mod dice;
#[cfg(test)]
mod replay;

pub use crate::mcp::{Call, Outcome};

use crate::exchange::{Machine, Reply, ServiceError, Step};
use risunest_ir::rng::Rng;
use risunest_ir::{Budget, Error, OwnedVec, Text, TextBuilder, Value};

/// The built-ins this module serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Builtin {
    /// `internal:dice`, `DiceClient` of `src/ts/process/mcp/dice.ts`.
    Dice,
}

impl Builtin {
    /// The built-in `initializeMCPs` creates for an `internal:` URL, when this module serves it.
    pub fn from_url(url: &Text) -> Option<Self> { url.equals_ascii(b"internal:dice").then_some(Self::Dice) }

    /// The URL `initializeMCPs` creates it for.
    pub fn url(self) -> &'static str {
        match self {
            Self::Dice => "internal:dice",
        }
    }
}

/// One built-in entry: the state its calls share, as the client object keeps it in TypeScript, and the source of
/// `Math.random`.
pub struct Server {
    builtin: Builtin,
    rng: Box<dyn Rng + Send>,
}

impl Server {
    pub fn new(builtin: Builtin, rng: Box<dyn Rng + Send>) -> Self { Self { builtin, rng } }

    pub fn builtin(&self) -> Builtin { self.builtin }

    /// The client's `serverInfo` as it stands, which the plugin host tool bridge reads without a handshake.
    pub fn server_info(&self, budget: &Budget) -> Result<Value, ServiceError> {
        budget.check()?;
        Ok(match self.builtin {
            Builtin::Dice => dice::server_info(budget)?,
        })
    }
}

impl std::fmt::Debug for Server {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Server").field("builtin", &self.builtin).finish_non_exhaustive()
    }
}

/// One call on a [`Server`], from its first step to its [`Outcome`]. A run ends with [`ServiceError::Limit`] or
/// [`ServiceError::Cancelled`] where the budget ends it, and answers a step out of order with
/// `Protocol("tools-step-order")`.
#[derive(Debug)]
pub struct Run {
    call: Option<Call>,
}

impl Run {
    pub fn new(call: Call) -> Self { Self { call: Some(call) } }
}

impl Machine for Run {
    type Context = Server;
    type Output = Outcome;

    fn start(&mut self, server: &mut Server, budget: &Budget) -> Result<Step<Outcome>, ServiceError> {
        let call = self.call.take().ok_or(ServiceError::Protocol("tools-step-order"))?;
        budget.check()?;
        match server.builtin {
            Builtin::Dice => dice::run(call, server.rng.as_mut(), budget).map(Step::Done),
        }
    }

    /// No built-in served here asks for anything, so there is never a need to answer.
    fn resume(&mut self, _server: &mut Server, _reply: Reply, _budget: &Budget) -> Result<Step<Outcome>, ServiceError> {
        Err(ServiceError::Protocol("tools-step-order"))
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
