//! The tool entries a native send lists and calls: what `getTools` and `callTool` of `src/ts/process/mcp/mcp.ts` do
//! with the selected entries that have a native client. Each such entry is an [`Executor`] behind one seam, and
//! [`Tools`] keeps them in the order `MCPs` holds its clients: the MCP owner's order of the selected entries.
//!
//! A new kind of entry implements [`Executor`] and gets a case in [`Tools::new`]; listing, the order and the choice of
//! the entry that runs a call stay here.
#![cfg_attr(not(test), allow(dead_code))]

use super::tool_entries::{Entry, Internal, Kind};
use crate::native_mcp::{McpOwner, Reply, RemoteEntry};
use risunest_ir::chat::copy_value;
use risunest_ir::rng::Rng;
use risunest_ir::{json, Budget, Error, Text, Value};
use risunest_services::exchange::{Machine, ServiceError, Step};
use risunest_services::tools::{self as builtins, Builtin, Call, Outcome, Run, Server};
use std::future::Future;
use std::pin::Pin;

/// A future an [`Executor`] returns.
pub(super) type Pending<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What one client method gives: the value it resolves with ([`Value::Undefined`] for `undefined`), or `String(error)`
/// of what it throws.
pub(super) type Settled = Result<Value, Text>;

/// What ends a listing or a call outside the TypeScript client's own results.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ToolsError {
    /// A budget limit or the cancellation the budget carries.
    Budget(Error),
    /// Initialization threw before the client was ready.
    Thrown(Text),
    /// The native client declines an entry that static admission let through.
    Declined(String),
    /// A built-in asked for something its executor does not serve.
    Protocol(&'static str),
}

impl From<Error> for ToolsError {
    fn from(error: Error) -> Self { Self::Budget(error) }
}

/// One selected entry that has a native client, as `MCPs[key]` holds it.
pub(super) trait Executor: Send {
    /// What `initializeMCPs` does for this entry: whether the entry has a client afterwards. A client whose start
    /// failed in a way TypeScript logs and skips leaves the entry without one.
    fn initialize<'a>(&'a mut self, budget: &'a Budget) -> Pending<'a, Result<bool, ToolsError>>;
    /// `getToolList()`.
    fn tools<'a>(&'a mut self, budget: &'a Budget) -> Pending<'a, Result<Settled, ToolsError>>;
    /// `callTool(name, arguments)`.
    fn call<'a>(&'a mut self, name: &'a Text, arguments: &'a Value, budget: &'a Budget) -> Pending<'a, Result<Settled, ToolsError>>;
}

/// One tool definition `getMCPTools` lists, as the request reads it: `tool.name`, `tool.description` and
/// `tool.inputSchema`, each [`Value::Undefined`] where the definition has none.
#[derive(Debug)]
pub(super) struct Listed {
    pub(super) name: Value,
    pub(super) description: Value,
    pub(super) input_schema: Value,
}

struct Slot {
    key: String,
    executor: Box<dyn Executor>,
    /// Whether the last `initializeMCPs` left the entry with a client.
    ready: bool,
}

/// The tool entries of one send.
pub(super) struct Tools {
    registry: McpOwner,
    /// Every selected `mcp.url` in selection order, as `initializeMCPs` passes them to the owner's order.
    selected: Vec<String>,
    /// The call-only entries `initializeMCPs` adds, which the native send never lists.
    call_only: Vec<String>,
    /// The entries with a native client kind, in selection order.
    slots: Vec<Slot>,
}

impl Tools {
    /// The entries of a send. `selected` and `call_only` are what `initializeMCPs` gives the owner's order; `entries`
    /// are the kept entries in selection order, every one of a kind with a native executor; `rng` is the
    /// `Math.random` of `internal:dice`.
    pub(super) fn new(registry: McpOwner, selected: Vec<String>, call_only: Vec<String>, entries: Vec<Entry>,
        rng: Box<dyn Rng + Send>) -> Result<Self, ToolsError> {
        let mut rng = Some(rng);
        let mut slots = Vec::with_capacity(entries.len());
        for Entry { key, kind } in entries {
            let executor: Box<dyn Executor> = match kind {
                Kind::Internal(Internal::Dice) => {
                    let rng = rng.take().ok_or(ToolsError::Declined(key.clone()))?;
                    Box::new(BuiltinExecutor { server: Server::new(Builtin::Dice, rng) })
                }
                Kind::Remote { .. } | Kind::StdioCommand | Kind::StdioInvalid => Box::new(McpExecutor {
                    owner: registry.clone(), entry: key.clone(), kind, denied: false,
                }),
                _ => return Err(ToolsError::Declined(key)),
            };
            slots.push(Slot { key, executor, ready: false });
        }
        Ok(Self { registry, selected, call_only, slots })
    }

    #[cfg(test)]
    pub(super) fn with_executors(registry: McpOwner, selected: Vec<String>, slots: Vec<(String, Box<dyn Executor>)>) -> Self {
        let slots = slots.into_iter().map(|(key, executor)| Slot { key, executor, ready: false }).collect();
        Self { registry, selected, call_only: Vec::new(), slots }
    }

    #[cfg(test)]
    pub(super) fn empty_for_tests() -> Self { Self::with_executors(McpOwner::default(), Vec::new(), Vec::new()) }

    pub(super) fn has_entries(&self) -> bool { !self.slots.is_empty() }

    /// `initializeMCPs()`: register the selection, then initialize each entry in selection order.
    /// Returns the indexes of the slots with a client, in that order.
    async fn initialize(&mut self, budget: &Budget) -> Result<Vec<usize>, ToolsError> {
        // The owner must know the selection before it reserves a pending stdio approval.
        let order = self.registry.order(&self.selected, &self.call_only);
        for slot in &mut self.slots {
            budget.check()?;
            slot.ready = slot.executor.initialize(budget).await?;
        }
        let mut ready = Vec::with_capacity(self.slots.len());
        for key in &order {
            budget.work(1)?;
            if let Some(index) = self.slots.iter().position(|slot| &slot.key == key && slot.ready) { ready.push(index); }
        }
        Ok(ready)
    }

    /// `getMCPTools()`: every definition of every client in order, a name two entries list listed twice. `Err(text)`
    /// is `String(error)` of what a client threw, which fails the TypeScript send.
    pub(super) async fn list(&mut self, budget: &Budget) -> Result<Result<Vec<Listed>, Text>, ToolsError> {
        let ready = self.initialize(budget).await?;
        let mut listed = Vec::new();
        for index in ready {
            let list = match self.slots[index].executor.tools(budget).await? {
                Ok(list) => list,
                Err(thrown) => return Ok(Err(thrown)),
            };
            // `list.map(tool => ({ ...tool, mcpURL: key }))`.
            let Some(items) = list.array() else { return Ok(Err(type_error(&list, "list", "map", budget)?)) };
            for item in items {
                budget.work(1)?;
                let field = |name: &[u8]| -> Result<Value, Error> {
                    // Spreading anything but an object gives no `name`, `description` or `inputSchema`.
                    match item { Value::Object(_) => item.get(name, budget)?.map_or(Ok(Value::Undefined), |value| copy_value(value, 0, budget)),
                        _ => Ok(Value::Undefined) }
                };
                listed.push(Listed { name: field(b"name")?, description: field(b"description")?, input_schema: field(b"inputSchema")? });
            }
        }
        Ok(Ok(listed))
    }

    /// `callMCPTool(name, args)`: `initializeMCPs()` again, then the first client whose list has a tool of that name
    /// runs it; when none has one, [`builtins::not_found`]. `Err(text)` is `String(error)` of what a client threw.
    pub(super) async fn call(&mut self, name: &Text, arguments: &Value, budget: &Budget) -> Result<Settled, ToolsError> {
        let ready = self.initialize(budget).await?;
        for index in ready {
            let list = match self.slots[index].executor.tools(budget).await? {
                Ok(list) => list,
                Err(thrown) => return Ok(Err(thrown)),
            };
            // `tools.find(t => t.name === methodName)`.
            let Some(items) = list.array() else { return Ok(Err(type_error(&list, "tools", "find", budget)?)) };
            let mut found = false;
            for item in items {
                budget.work(1)?;
                let tool_name = match item {
                    Value::Undefined | Value::Null => return Ok(Err(read_error(item, "name", budget)?)),
                    Value::Object(_) => item.get(b"name", budget)?,
                    _ => None,
                };
                if matches!(tool_name, Some(Value::Text(tool)) if tool.equals(name)) {
                    found = true;
                    break;
                }
            }
            if found { return self.slots[index].executor.call(name, arguments, budget).await; }
        }
        Ok(Ok(builtins::not_found(name, budget).map_err(service_error)?))
    }
}

/// `String(error)` of the `TypeError` that reading `property` of `null` or `undefined` throws.
fn read_error(value: &Value, property: &str, budget: &Budget) -> Result<Text, Error> {
    let what = if matches!(value, Value::Null) { "null" } else { "undefined" };
    Text::from_str(&format!("TypeError: Cannot read properties of {what} (reading '{property}')"), budget)
}

/// `String(error)` of what `variable.method(...)` throws when `variable` holds a value that is no array.
fn type_error(value: &Value, variable: &str, method: &str, budget: &Budget) -> Result<Text, Error> {
    match value {
        Value::Undefined | Value::Null => read_error(value, method, budget),
        _ => Text::from_str(&format!("TypeError: {variable}.{method} is not a function"), budget),
    }
}

fn service_error(error: ServiceError) -> ToolsError {
    match error {
        ServiceError::Limit(error) => ToolsError::Budget(error),
        ServiceError::Cancelled => ToolsError::Budget(Error::Cancelled),
        ServiceError::Unsupported(name) | ServiceError::Protocol(name) => ToolsError::Protocol(name),
        _ => ToolsError::Protocol("tools-service"),
    }
}

/// An `internal:` entry the services crate serves without needs: `internal:dice`.
struct BuiltinExecutor {
    server: Server,
}

impl BuiltinExecutor {
    fn run(&mut self, call: Call, budget: &Budget) -> Result<Settled, ToolsError> {
        match Run::new(call).start(&mut self.server, budget).map_err(service_error)? {
            Step::Done(Outcome::Returned(value)) => Ok(Ok(value)),
            Step::Done(Outcome::Threw(text)) => Ok(Err(text)),
            Step::Need(_) => Err(ToolsError::Protocol("tools-builtin-need")),
        }
    }
}

impl Executor for BuiltinExecutor {
    // `initializeMCPs` creates the client and awaits `checkHandshake()`, which only reads `serverInfo`.
    fn initialize<'a>(&'a mut self, _budget: &'a Budget) -> Pending<'a, Result<bool, ToolsError>> { Box::pin(async { Ok(true) }) }

    fn tools<'a>(&'a mut self, budget: &'a Budget) -> Pending<'a, Result<Settled, ToolsError>> {
        Box::pin(async move { self.run(Call::ListTools, budget) })
    }

    fn call<'a>(&'a mut self, name: &'a Text, arguments: &'a Value, budget: &'a Budget) -> Pending<'a, Result<Settled, ToolsError>> {
        Box::pin(async move {
            let call = Call::CallTool { name: name.copy(budget)?, arguments: Some(copy_value(arguments, 0, budget)?) };
            self.run(call, budget)
        })
    }
}

/// HTTP and stdio share the owner's list and call protocol.
struct McpExecutor {
    owner: McpOwner,
    entry: String,
    kind: Kind,
    denied: bool,
}

impl McpExecutor {
    fn settle(reply: Option<Reply>, budget: &Budget) -> Result<Settled, ToolsError> {
        Ok(match reply {
            Some(Reply::Returned { value: Some(value), .. }) => Ok(json::parse_json(&value, budget)?),
            Some(Reply::Returned { value: None, .. }) => Ok(Value::Undefined),
            // `thrown(reply.error)` rebuilds what the client threw from `String(error)`.
            Some(Reply::Threw { error, .. }) => Err(Text::from_str(&rethrown(serde_json::from_str::<String>(&error).unwrap_or(error)), budget)?),
            Some(Reply::Failed { message }) => Err(Text::from_str(&error_text(&message), budget)?),
            None => Err(Text::from_str("Error: MCP client stopped", budget)?),
        })
    }
}

/// `String(new Error(message))`.
fn error_text(message: &str) -> String { if message.is_empty() { "Error".to_owned() } else { format!("Error: {message}") } }

/// `String(thrown(text))`: an error name with an empty message loses its `: `.
fn rethrown(text: String) -> String {
    match text.strip_suffix(": ") {
        Some(name) if name.ends_with("Error") && name.bytes().all(|byte| byte.is_ascii_alphabetic()) => name.to_owned(),
        _ => text,
    }
}

impl Executor for McpExecutor {
    fn initialize<'a>(&'a mut self, budget: &'a Budget) -> Pending<'a, Result<bool, ToolsError>> {
        Box::pin(async move {
            match &self.kind {
                Kind::Remote { url } => {
                    let declined = Box::pin(self.owner.ensure(&[RemoteEntry { entry: self.entry.clone(), url: url.clone() }])).await;
                    if !declined.is_empty() { return Err(ToolsError::Declined(self.entry.clone())); }
                    Ok(self.owner.connected(&self.entry).is_some())
                }
                // A call initializes the selection again. Don't repeat a declined prompt in this send.
                Kind::StdioCommand if self.denied => Ok(false),
                Kind::StdioCommand => match Box::pin(self.owner.ensure_stdio(&self.entry)).await {
                    Ok(ready) => {
                        self.denied = !ready;
                        Ok(ready)
                    }
                    Err(message) => Err(ToolsError::Thrown(Text::from_str(&error_text(message), budget)?)),
                },
                Kind::StdioInvalid => Err(ToolsError::Thrown(Text::from_str(
                    "Error: Failed to initialize stdio MCP: Error: MCP JSON does not contain a valid URL", budget)?)),
                _ => Err(ToolsError::Protocol("tools-mcp-entry")),
            }
        })
    }

    fn tools<'a>(&'a mut self, budget: &'a Budget) -> Pending<'a, Result<Settled, ToolsError>> {
        Box::pin(async move {
            let mut reply = self.owner.entry_tools(&self.entry).await;
            // Only listing may reconnect a client that disappeared while the request was in flight.
            if reply.is_none() && self.initialize(budget).await? {
                reply = self.owner.entry_tools(&self.entry).await;
            }
            Self::settle(reply, budget)
        })
    }

    fn call<'a>(&'a mut self, name: &'a Text, arguments: &'a Value, budget: &'a Budget) -> Pending<'a, Result<Settled, ToolsError>> {
        Box::pin(async move {
            let name = String::from_utf16_lossy(&name.units().collect::<Vec<_>>());
            let arguments = json::stringify(arguments, budget)?.map(|text|
                serde_json::value::RawValue::from_string(String::from_utf16_lossy(&text.units().collect::<Vec<_>>())))
                .transpose().map_err(|_| ToolsError::Protocol("tools-call-arguments"))?;
            // A lost reply can follow an executed call. Never retry it on a fresh client.
            Self::settle(self.owner.entry_call(&self.entry, &name, arguments.as_deref()).await, budget)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_generation::prepare::PREPARATION_LIMITS;
    use risunest_ir::rng::Tape;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    fn budget() -> Budget { Budget::new(PREPARATION_LIMITS, Arc::new(AtomicBool::new(false))).unwrap() }

    fn text(value: &str, budget: &Budget) -> Text { Text::from_str(value, budget).unwrap() }

    fn as_string(text: &Text) -> String { String::from_utf16_lossy(&text.units().collect::<Vec<_>>()) }

    fn as_json(value: &Value, budget: &Budget) -> String {
        json::stringify(value, budget).unwrap().map(|text| as_string(&text)).unwrap_or_else(|| "undefined".to_owned())
    }

    /// An entry whose list and results the test sets, recording every method it runs.
    struct Scripted {
        name: &'static str,
        ready: bool,
        list: &'static str,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl Executor for Scripted {
        fn initialize<'a>(&'a mut self, _budget: &'a Budget) -> Pending<'a, Result<bool, ToolsError>> {
            self.log.lock().unwrap().push(format!("{}:initialize", self.name));
            Box::pin(async move { Ok(self.ready) })
        }
        fn tools<'a>(&'a mut self, budget: &'a Budget) -> Pending<'a, Result<Settled, ToolsError>> {
            self.log.lock().unwrap().push(format!("{}:tools", self.name));
            Box::pin(async move { Ok(Ok(json::parse_json(self.list, budget)?)) })
        }
        fn call<'a>(&'a mut self, name: &'a Text, arguments: &'a Value, budget: &'a Budget) -> Pending<'a, Result<Settled, ToolsError>> {
            self.log.lock().unwrap().push(format!("{}:call:{}:{}", self.name, as_string(name), as_json(arguments, budget)));
            Box::pin(async move { Ok(Ok(json::parse_json(&format!("[{{\"type\":\"text\",\"text\":\"{}\"}}]", self.name), budget)?)) })
        }
    }

    fn scripted(log: &Arc<Mutex<Vec<String>>>, name: &'static str, ready: bool, list: &'static str) -> (String, Box<dyn Executor>) {
        (format!("entry:{name}"), Box::new(Scripted { name, ready, list, log: log.clone() }))
    }

    fn run<F: Future>(future: F) -> F::Output { tauri::async_runtime::block_on(future) }

    // Each entry is initialized in selection order, then listed in the owner's order; a name two entries list is
    // listed twice, a call goes to the first entry in that order that lists the name, and an entry without a client
    // is neither listed nor asked.
    #[test]
    fn listing_and_calls_follow_the_owner_order_and_the_first_entry_that_lists_a_name() {
        let budget = budget();
        let log = Arc::new(Mutex::new(Vec::new()));
        let registry = McpOwner::default();
        // An earlier send selected `b` first, so the owner keeps it ahead of `a`.
        registry.order(&["entry:b".to_owned()], &[]);
        let selected = ["entry:a", "entry:b", "entry:c"].map(str::to_owned).to_vec();
        let mut tools = Tools::with_executors(registry, selected, vec![
            scripted(&log, "a", true, r#"[{"name":"roll","description":"A"},{"name":"only_a","inputSchema":{"type":"object"}}]"#),
            scripted(&log, "b", true, r#"[{"name":"roll","description":5}, "spread", null]"#),
            scripted(&log, "c", false, r#"[{"name":"roll"}]"#),
        ]);
        let listed = run(tools.list(&budget)).unwrap().unwrap();
        let shown: Vec<String> = listed.iter().map(|tool| format!("{}|{}|{}", as_json(&tool.name, &budget), as_json(&tool.description, &budget),
            as_json(&tool.input_schema, &budget))).collect();
        assert_eq!(shown, [r#""roll"|5|undefined"#, "undefined|undefined|undefined", "undefined|undefined|undefined",
            r#""roll"|"A"|undefined"#, r#""only_a"|undefined|{"type":"object"}"#]);
        assert_eq!(std::mem::take(&mut *log.lock().unwrap()), ["a:initialize", "b:initialize", "c:initialize", "b:tools", "a:tools"]);

        let arguments = json::parse_json(r#"{"n":1}"#, &budget).unwrap();
        // `b` lists `roll` first; its `null` entry is never read because the search stops at `roll`.
        let result = run(tools.call(&text("roll", &budget), &arguments, &budget)).unwrap().unwrap();
        assert_eq!(as_json(&result, &budget), r#"[{"type":"text","text":"b"}]"#);
        assert_eq!(std::mem::take(&mut *log.lock().unwrap()), ["a:initialize", "b:initialize", "c:initialize", "b:tools",
            r#"b:call:roll:{"n":1}"#]);
        // `b` throws reading `null.name` before `a` is asked.
        let thrown = run(tools.call(&text("only_a", &budget), &arguments, &budget)).unwrap().unwrap_err();
        assert_eq!(as_string(&thrown), "TypeError: Cannot read properties of null (reading 'name')");
    }

    #[test]
    fn a_name_no_entry_lists_answers_that_no_mcp_has_it() {
        let budget = budget();
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut tools = Tools::with_executors(McpOwner::default(), vec!["entry:a".to_owned()],
            vec![scripted(&log, "a", true, r#"[{"name":"roll"}]"#)]);
        let result = run(tools.call(&text("missing", &budget), &Value::Undefined, &budget)).unwrap().unwrap();
        assert_eq!(as_json(&result, &budget), r#"[{"type":"text","text":"Tool missing not found on any MCP"}]"#);
        assert_eq!(*log.lock().unwrap(), ["a:initialize", "a:tools"]);
    }

    // `internal:dice` lists `rollDice` and rolls with the send's `Math.random`.
    #[test]
    fn dice_lists_its_tool_and_rolls_with_the_send_random_source() {
        let budget = budget();
        let entries = vec![Entry { key: "internal:dice".into(), kind: Kind::Internal(Internal::Dice) }];
        let mut tools = Tools::new(McpOwner::default(), vec!["internal:dice".into()], vec!["internal:risuai".into()], entries,
            Box::new(Tape::new(vec![0.5, 0.0]))).unwrap();
        let listed = run(tools.list(&budget)).unwrap().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(as_json(&listed[0].name, &budget), r#""rollDice""#);
        let arguments = json::parse_json(r#"{"notation":"2d6"}"#, &budget).unwrap();
        let result = run(tools.call(&text("rollDice", &budget), &arguments, &budget)).unwrap().unwrap();
        assert_eq!(as_json(&result, &budget), r#"[{"type":"text","text":"Rolled 2d6: 5 (Details: 2d6: [4, 1] = 5)"}]"#);
    }

    #[test]
    fn a_kind_without_an_executor_is_declined() {
        let entries = vec![Entry { key: "internal:fs".into(), kind: Kind::Internal(Internal::Fs) }];
        let declined = Tools::new(McpOwner::default(), Vec::new(), Vec::new(), entries, Box::new(Tape::new(Vec::new()))).err();
        assert_eq!(declined, Some(ToolsError::Declined("internal:fs".into())));
    }

    #[test]
    fn thrown_text_keeps_the_string_of_the_error_it_rebuilds() {
        assert_eq!(rethrown("TypeError: ".into()), "TypeError");
        assert_eq!(rethrown("Error: boom".into()), "Error: boom");
        assert_eq!(rethrown("plain: ".into()), "plain: ");
        assert_eq!(error_text(""), "Error");
        assert_eq!(error_text("MCP client stopped"), "Error: MCP client stopped");
    }
}
