//! The tool entries a native send lists and calls: what `getTools` and `callTool` of `src/ts/process/mcp/mcp.ts` do
//! with the selected clients, in selection order. The MCP owner connects and lists the servers. Every other entry is an
//! [`Executor`] behind one seam.
//!
//! A new kind of entry implements [`Executor`] and gets a case in [`Tools::new`]; listing, the order and the choice of
//! the entry that runs a call stay here.

mod google;
mod graphmem;
mod listing;

pub(super) use graphmem::GraphMem;
use super::host_port::{HostAnswer, HostCall, HostPort, McpAction};
use super::ollama_decode::{CancelOrigin, Cancellation};
use super::tool_entries::{Entry, Internal, Kind};
use crate::native_mcp::{tool_names, Admission, McpOwner, McpServer, Reply};
use risunest_ir::chat::copy_value;
use risunest_ir::rng::Rng;
use risunest_ir::{json, Budget, Error, Text, Value};
use risunest_services::exchange::{Machine, ServiceError, Step};
use risunest_services::tools::{self as builtins, Builtin, Call, Outcome, Run, Server};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tauri::async_runtime::JoinHandle;
use tokio::time::Instant;

/// A future an [`Executor`] returns.
pub(super) type Pending<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What one client method gives: the value it resolves with ([`Value::Undefined`] for `undefined`), or `String(error)`
/// of what it throws.
pub(super) type Settled = Result<Value, Text>;

/// What ends a listing or a call outside the TypeScript client's own results.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ToolsError {
    /// The page disappeared or returned an unusable reply.
    Page(&'static str),
    /// A newly created internal client threw during initialization.
    Handshake(Text),
    /// A budget limit or the cancellation the budget carries.
    Budget(Error),
    /// Initialization threw before the client was ready.
    Thrown(Text),
    /// A built-in asked for something its executor does not serve.
    Protocol(&'static str),
}

impl From<Error> for ToolsError {
    fn from(error: Error) -> Self { Self::Budget(error) }
}

fn check_cancel(cancel: &Cancellation) -> Result<(), ToolsError> {
    if cancel.is_cancelled() { return Err(Error::Cancelled.into()); }
    Ok(())
}

/// How long a stopped request still waits for a server outside the app, which can stay silent for minutes. The calls of
/// a round share the time, and an answer that comes later is dropped.
#[derive(Clone)]
pub(super) struct StopWait {
    cancel: Cancellation,
    limit: Duration,
    stopped: Arc<OnceLock<Instant>>,
}

impl StopWait {
    pub(super) fn new(cancel: Cancellation, limit: Duration) -> Self { Self { cancel, limit, stopped: Arc::default() } }

    pub(super) fn none(cancel: &Cancellation) -> Self { Self::new(cancel.clone(), Duration::ZERO) }

    /// The same limit with a time of its own. A call that comes late in its round still has to find its client.
    fn again(&self) -> Self { Self::new(self.cancel.clone(), self.limit) }

    async fn over(&self) {
        self.cancel.cancelled().await;
        tokio::time::sleep_until(*self.stopped.get_or_init(Instant::now) + self.limit).await;
    }

    async fn answer<T>(&self, call: impl Future<Output = T>) -> Result<T, Error> {
        tokio::select! {
            biased;
            answer = call => Ok(answer),
            () = self.over() => Err(Error::Cancelled),
        }
    }
}

/// One selected page, plugin or built-in client, as `MCPs[key]` holds it.
pub(super) trait Executor: Send {
    /// After discovery, lookup and execution of a dispatched round outlive a user Stop.
    fn begin_calls(&mut self, _hard_cancel: &Cancellation, _stop: &StopWait) {}
    /// What `connectMCPs` does for this entry: whether the entry has a client afterwards.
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

enum Client {
    /// `ready`: whether lookup can reach this client, including one initialized lazily.
    Own { executor: Box<dyn Executor>, ready: bool },
    /// `declined`: the user refused to start the local server, which this send does not ask again.
    Server { server: McpServer, declined: bool },
}

struct Slot {
    key: String,
    client: Client,
}

/// The list of tools of each server a message can use, as JSON, by the index of its slot. A list that nobody waits for
/// any more still ends by the message's limit.
type Lists = Vec<Option<JoinHandle<Option<String>>>>;

/// The tool entries of one send.
pub(super) struct Tools {
    registry: McpOwner,
    /// Every selected `mcp.url` in selection order, and the call-only entries behind them.
    selected: Vec<String>,
    /// The call-only entries `connectMCPs` adds, which the native send never lists.
    call_only: Vec<String>,
    /// The kept entries, in selection order.
    slots: Vec<Slot>,
    // Discovery stops on User. Once dispatched, only a hard cancellation stops the round, or a server that stays silent
    // after the Stop.
    cancel: Cancellation,
    stop: StopWait,
}

impl Tools {
    /// The entries of a send. `selected` is what the owner keeps clients for; `entries` are the kept entries in
    /// selection order; `rng` is the `Math.random` of `internal:dice`.
    pub(super) fn new(registry: McpOwner, selected: Vec<String>, call_only: Vec<String>, entries: Vec<Entry>,
        rng: Box<dyn Rng + Send>, host: Option<ToolHost>, mut graph: Option<GraphMem>) -> Result<Self, ToolsError> {
        let ToolHost { port, cancel } = host.unwrap_or_else(|| ToolHost { port: None, cancel: Cancellation::new() });
        let mut rng = Some(rng);
        let mut slots = Vec::with_capacity(entries.len());
        for Entry { key, kind } in entries {
            let own = |executor: Box<dyn Executor>| Client::Own { executor, ready: false };
            let server = |server| Client::Server { server, declined: false };
            let client = match kind {
                Kind::Remote { url } => server(McpServer::Http { url }),
                Kind::StdioCommand => server(McpServer::Stdio),
                Kind::Unusable(error) => server(McpServer::Unusable(error)),
                Kind::Internal(Internal::GoogleSearch) => own(Box::new(google::GoogleExecutor::new(registry.clone(), cancel.clone()))),
                Kind::Internal(Internal::Dice) => {
                    let rng = rng.take().ok_or(ToolsError::Protocol("dice-rng"))?;
                    own(Box::new(BuiltinExecutor { server: Server::new(Builtin::Dice, rng), graph: None }))
                }
                Kind::Internal(Internal::GraphMem) if graph.is_some() => {
                    let host = graph.take();
                    own(Box::new(BuiltinExecutor { server: Server::new(Builtin::GraphMem, Box::new(risunest_ir::rng::OsEntropy)), graph: host }))
                }
                // The memory graph of a request without a journal is the page's.
                Kind::Plugin | Kind::Internal(Internal::Fs | Internal::RisuAi | Internal::AiAccess | Internal::GraphMem) => {
                    let port = port.clone().ok_or(ToolsError::Page("lost"))?;
                    own(Box::new(PageExecutor { port, entry: key.clone(), cancel: cancel.clone(), in_round: false }))
                }
            };
            slots.push(Slot { key, client });
        }
        Ok(Self { registry, selected, call_only, slots, stop: StopWait::none(&cancel), cancel })
    }

    #[cfg(test)]
    pub(super) fn with_executors(registry: McpOwner, selected: Vec<String>, slots: Vec<(String, Box<dyn Executor>)>) -> Self {
        let slots = slots.into_iter().map(|(key, executor)| Slot { key, client: Client::Own { executor, ready: false } }).collect();
        let cancel = Cancellation::new();
        Self { registry, selected, call_only: Vec::new(), slots, stop: StopWait::none(&cancel), cancel }
    }

    #[cfg(test)]
    pub(super) fn empty_for_tests() -> Self { Self::with_executors(McpOwner::default(), Vec::new(), Vec::new()) }

    pub(super) fn has_entries(&self) -> bool { !self.slots.is_empty() }

    pub(super) fn has_selected_entries(&self) -> bool {
        self.slots.iter().any(|slot| !self.call_only.contains(&slot.key))
    }

    pub(super) fn begin_calls(&mut self, hard_cancel: &Cancellation, stop: &StopWait) {
        self.cancel = hard_cancel.clone();
        self.stop = stop.clone();
        for slot in &mut self.slots {
            if let Client::Own { executor, .. } = &mut slot.client { executor.begin_calls(&self.cancel, stop); }
        }
    }

    pub(super) fn cancel_origin(&self) -> Option<CancelOrigin> {
        self.cancel.is_cancelled().then(|| self.cancel.origin())
    }

    /// `connectMCPs({ tool })`: registers the selection, readies the entries in selection order, then lets the servers
    /// connect and list their tools at the same time. Call-only clients open only when lookup reaches them.
    async fn connect(&mut self, tool: Option<&str>, budget: &Budget) -> Result<Lists, ToolsError> {
        // The owner must know the selection before it reserves a pending stdio approval.
        budget.check()?;
        check_cancel(&self.cancel)?;
        self.registry.select(&self.selected);
        let wait = self.stop.again();
        let mut visits = Vec::with_capacity(self.slots.len());
        for Slot { key, client } in &mut self.slots {
            budget.check()?;
            check_cancel(&self.cancel)?;
            let mut visit = None;
            match client {
                Client::Own { executor, ready } => *ready = self.call_only.contains(key) || executor.initialize(budget).await?,
                Client::Server { declined: true, .. } => {}
                Client::Server { server, declined } => {
                    let admission = tokio::select! {
                        biased;
                        _ = self.cancel.cancelled() => return Err(Error::Cancelled.into()),
                        admission = wait.answer(Box::pin(self.registry.admit(key, server, tool, self.cancel.flag()))) => admission?,
                    };
                    match admission {
                        Admission::Visit(found) => visit = Some(found),
                        #[cfg(desktop)]
                        Admission::Declined => *declined = true,
                        Admission::LeftOut => {}
                    }
                }
            }
            visits.push(visit);
        }
        check_cancel(&self.cancel)?;
        let deadline = self.registry.message_deadline();
        Ok(self.slots.iter().zip(visits).map(|(slot, visit)| {
            let list = self.registry.clone().visit(slot.key.clone(), visit?, tool.map(str::to_owned), deadline);
            Some(tauri::async_runtime::spawn(list))
        }).collect())
    }

    /// `reachableTools`: the list of one entry, or `None` where the message goes without it.
    async fn reachable(&mut self, index: usize, lists: &mut Lists, tool: Option<&str>, budget: &Budget) -> Result<Option<Value>, ToolsError> {
        budget.check()?;
        check_cancel(&self.cancel)?;
        let Slot { key, client } = &mut self.slots[index];
        let executor = match client {
            Client::Own { executor, ready: true } if self.registry.due(key, tool) => executor,
            Client::Own { .. } => return Ok(None),
            Client::Server { .. } => {
                let Some(list) = lists[index].take() else { return Ok(None) };
                let wait = self.stop.again();
                let list = tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => return Err(Error::Cancelled.into()),
                    list = wait.answer(list) => list?,
                };
                return Ok(list.ok().flatten().map(|list| json::parse_json(&list, budget)).transpose()?);
            }
        };
        let error = match executor.tools(budget).await? {
            Ok(list) => match tool_names(&list, budget)? {
                Ok(names) => {
                    self.registry.record_tools(key, names);
                    return Ok(Some(list));
                }
                Err(error) => error,
            },
            Err(thrown) => String::from_utf16_lossy(&thrown.units().collect::<Vec<_>>()),
        };
        self.registry.record_failure(key, error);
        Ok(None)
    }

    /// `getTools()`: every definition of every reachable client in order, a name two entries list listed twice. The page
    /// learns which entries the send goes without.
    pub(super) async fn list(&mut self, budget: &Budget) -> Result<Vec<Listed>, ToolsError> {
        let mut lists = self.connect(None, budget).await?;
        let mut listed = Vec::new();
        for index in 0..self.slots.len() {
            if self.call_only.contains(&self.slots[index].key) { continue; }
            let Some(list) = self.reachable(index, &mut lists, None, budget).await? else { continue };
            // `list.map(tool => ({ ...tool, mcpURL: key }))`.
            for item in list.array().unwrap_or_default() {
                budget.work(1)?;
                let field = |name: &[u8]| -> Result<Value, Error> {
                    // Spreading anything but an object gives no `name`, `description` or `inputSchema`.
                    match item { Value::Object(_) => item.get(name, budget)?.map_or(Ok(Value::Undefined), |value| copy_value(value, 0, budget)),
                        _ => Ok(Value::Undefined) }
                };
                listed.push(Listed { name: field(b"name")?, description: field(b"description")?, input_schema: field(b"inputSchema")? });
            }
        }
        self.registry.report_outages(self.slots.iter().map(|slot| slot.key.as_str()).filter(|key| !self.call_only.iter().any(|only| only == key)));
        Ok(listed)
    }

    /// `callMCPTool(name, args)`: `connectMCPs` again, then the first client whose list has a tool of that name runs it.
    /// When none has one, the error of an entry that had it, or [`builtins::not_found`]. `Err(text)` is `String(error)`
    /// of what a client threw.
    pub(super) async fn call(&mut self, name: &Text, arguments: &Value, budget: &Budget) -> Result<Settled, ToolsError> {
        let tool = String::from_utf16_lossy(&name.units().collect::<Vec<_>>());
        let mut lists = match self.connect(Some(&tool), budget).await {
            Err(ToolsError::Thrown(message)) => return Ok(Err(message)),
            result => result?,
        };
        for index in 0..self.slots.len() {
            if self.call_only.contains(&self.slots[index].key) {
                check_cancel(&self.cancel)?;
                if let Client::Own { executor, .. } = &mut self.slots[index].client {
                    match executor.initialize(budget).await {
                        Ok(false) => continue,
                        Ok(true) => {}
                        Err(ToolsError::Thrown(message)) => return Ok(Err(message)),
                        Err(error) => return Err(error),
                    }
                }
            }
            let Some(list) = self.reachable(index, &mut lists, Some(&tool), budget).await? else { continue };
            let mut found = false;
            for item in list.array().unwrap_or_default() {
                budget.work(1)?;
                if !matches!(item, Value::Object(_)) { continue; }
                if matches!(item.get(b"name", budget)?, Some(Value::Text(listed)) if listed.equals(name)) {
                    found = true;
                    break;
                }
            }
            if !found { continue; }
            check_cancel(&self.cancel)?;
            let Slot { key, client } = &mut self.slots[index];
            return match client {
                Client::Own { executor, .. } => executor.call(name, arguments, budget).await,
                Client::Server { .. } => self.stop.answer(call_server(&self.registry, key, &tool, arguments, budget)).await?,
            };
        }
        if let Some(error) = self.registry.lost_tool(self.slots.iter().map(|slot| slot.key.as_str()), &tool) {
            return Ok(Ok(failed_call(&tool, &error, budget)?));
        }
        Ok(Ok(builtins::not_found(name, budget).map_err(service_error)?))
    }
}

/// `callTool(name, arguments)` of a connected server, which gives every failure to the model as the text of the result.
async fn call_server(owner: &McpOwner, entry: &str, name: &str, arguments: &Value, budget: &Budget) -> Result<Settled, ToolsError> {
    let arguments = json::stringify(arguments, budget)?.map(|text|
        serde_json::value::RawValue::from_string(String::from_utf16_lossy(&text.units().collect::<Vec<_>>())))
        .transpose().map_err(|_| ToolsError::Protocol("tools-call-arguments"))?;
    // A lost reply can follow an executed call. Never retry it on a fresh client.
    Ok(Ok(match Reply::settle(owner.entry_call(entry, name, arguments.as_deref()).await) {
        Ok(Some(content)) => json::parse_json(&content, budget)?,
        Ok(None) => Value::Undefined,
        Err(error) => failed_call(name, &error, budget)?,
    }))
}

fn failed_call(name: &str, error: &str, budget: &Budget) -> Result<Value, Error> {
    json::parse_json(&serde_json::json!([{ "type": "text", "text": format!("Error calling {name}: {error}") }]).to_string(), budget)
}

fn service_error(error: ServiceError) -> ToolsError {
    match error {
        ServiceError::Limit(error) => ToolsError::Budget(error),
        ServiceError::Cancelled => ToolsError::Budget(Error::Cancelled),
        ServiceError::Unsupported(name) | ServiceError::Protocol(name) => ToolsError::Protocol(name),
        _ => ToolsError::Protocol("tools-service"),
    }
}

/// The ticket also controls a stdio approval when there are no page tools.
pub(super) struct ToolHost {
    pub(super) port: Option<Arc<HostPort>>,
    pub(super) cancel: Cancellation,
}

struct PageExecutor {
    port: Arc<HostPort>,
    cancel: Cancellation,
    entry: String,
    in_round: bool,
}

impl PageExecutor {
    async fn request(&self, action: McpAction, budget: &Budget) -> Result<Settled, ToolsError> {
        let entry = Text::from_str(&self.entry, budget)?;
        let answer = self.port.call(HostCall::Mcp { entry, action, in_round: self.in_round }, &self.cancel, budget).await;
        if self.cancel.is_cancelled() { return Err(Error::Cancelled.into()); }
        match answer {
            HostAnswer::Value(value) => Ok(Ok(value)),
            // JSON.stringify omits a plugin method's undefined result.
            HostAnswer::Unchanged => Ok(Ok(Value::Undefined)),
            HostAnswer::Failed { message } => Ok(Err(message)),
            HostAnswer::Cancelled => Err(Error::Cancelled.into()),
            HostAnswer::Lost => Err(ToolsError::Page("lost")),
            HostAnswer::Limit | HostAnswer::RequestLimit => Err(Error::Limit("tools-page").into()),
            HostAnswer::Invalid | HostAnswer::Fallback { .. } => Err(ToolsError::Page("result")),
        }
    }
}

impl Executor for PageExecutor {
    fn begin_calls(&mut self, hard_cancel: &Cancellation, _stop: &StopWait) {
        self.cancel = hard_cancel.clone();
        self.in_round = true;
    }

    fn initialize<'a>(&'a mut self, budget: &'a Budget) -> Pending<'a, Result<bool, ToolsError>> {
        Box::pin(async move {
            match self.request(McpAction::Initialize, budget).await? {
                Ok(Value::Bool(true)) => Ok(true),
                Ok(Value::Bool(false)) if self.entry.starts_with("plugin:") => Ok(false),
                Ok(_) => Err(ToolsError::Page("result")),
                Err(message) => Err(ToolsError::Thrown(message)),
            }
        })
    }

    fn tools<'a>(&'a mut self, budget: &'a Budget) -> Pending<'a, Result<Settled, ToolsError>> {
        Box::pin(self.request(McpAction::List, budget))
    }

    fn call<'a>(&'a mut self, name: &'a Text, arguments: &'a Value, budget: &'a Budget) -> Pending<'a, Result<Settled, ToolsError>> {
        Box::pin(async move {
            self.request(McpAction::Call { name: name.copy(budget)?, arguments: copy_value(arguments, 0, budget)? }, budget).await
        })
    }
}

/// A built-in runs on the send's budget, including the owner's replies to its needs.
struct BuiltinExecutor {
    server: Server,
    graph: Option<GraphMem>,
}

impl BuiltinExecutor {
    async fn run(&mut self, call: Call, budget: &Budget) -> Result<Settled, ToolsError> {
        let mut run = Run::new(call);
        let mut step = run.start(&mut self.server, budget).map_err(service_error)?;
        let mut read = None;
        loop {
            let need = match step {
                Step::Done(Outcome::Returned(value)) => return Ok(Ok(value)),
                Step::Done(Outcome::Threw(text)) => return Ok(Err(text)),
                Step::Need(need) => need,
            };
            let graph = self.graph.as_mut().ok_or(ToolsError::Protocol("tools-builtin-need"))?;
            let reply = graph.answer(need, &mut read, budget).await?;
            step = run.resume(&mut self.server, reply, budget).map_err(service_error)?;
        }
    }
}

impl Executor for BuiltinExecutor {
    // `connectMCPs` creates the client and awaits `checkHandshake()`, which only reads `serverInfo`.
    fn initialize<'a>(&'a mut self, _budget: &'a Budget) -> Pending<'a, Result<bool, ToolsError>> { Box::pin(async { Ok(true) }) }

    fn tools<'a>(&'a mut self, budget: &'a Budget) -> Pending<'a, Result<Settled, ToolsError>> {
        Box::pin(self.run(Call::ListTools, budget))
    }

    fn call<'a>(&'a mut self, name: &'a Text, arguments: &'a Value, budget: &'a Budget) -> Pending<'a, Result<Settled, ToolsError>> {
        Box::pin(async move {
            let call = Call::CallTool { name: name.copy(budget)?, arguments: Some(copy_value(arguments, 0, budget)?) };
            self.run(call, budget).await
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

    /// An entry whose list and results the test sets, recording every method it runs. A list that is no JSON is what
    /// `tools` throws.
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
            Box::pin(async move { Ok(json::parse_json(self.list, budget).map_err(|_| text(self.list, budget))) })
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

    // Each entry is initialized, then listed, in selection order; a name two entries list is listed twice, a call goes
    // to the first entry that lists the name, and an entry without a client is neither listed nor asked.
    #[test]
    fn listing_and_calls_follow_the_selection_and_the_first_entry_that_lists_a_name() {
        let budget = budget();
        let log = Arc::new(Mutex::new(Vec::new()));
        let registry = McpOwner::default();
        // An earlier send selected `b` first, which this one does not follow.
        registry.select(&["entry:b".to_owned()]);
        let selected = ["entry:a", "entry:b", "entry:c"].map(str::to_owned).to_vec();
        let mut tools = Tools::with_executors(registry, selected, vec![
            scripted(&log, "a", true, r#"[{"name":"roll","description":5}, "spread"]"#),
            scripted(&log, "b", true, r#"[{"name":"roll","description":"B"},{"name":"only_b","inputSchema":{"type":"object"}}]"#),
            scripted(&log, "c", false, r#"[{"name":"roll"}]"#),
        ]);
        let listed = run(tools.list(&budget)).unwrap();
        let shown: Vec<String> = listed.iter().map(|tool| format!("{}|{}|{}", as_json(&tool.name, &budget), as_json(&tool.description, &budget),
            as_json(&tool.input_schema, &budget))).collect();
        assert_eq!(shown, [r#""roll"|5|undefined"#, "undefined|undefined|undefined",
            r#""roll"|"B"|undefined"#, r#""only_b"|undefined|{"type":"object"}"#]);
        assert_eq!(std::mem::take(&mut *log.lock().unwrap()), ["a:initialize", "b:initialize", "c:initialize", "a:tools", "b:tools"]);

        let arguments = json::parse_json(r#"{"n":1}"#, &budget).unwrap();
        for (name, asked) in [
            ("roll", vec!["a:tools", r#"a:call:roll:{"n":1}"#]),
            ("only_b", vec!["a:tools", "b:tools", r#"b:call:only_b:{"n":1}"#]),
        ] {
            run(tools.call(&text(name, &budget), &arguments, &budget)).unwrap().unwrap();
            assert_eq!(std::mem::take(&mut *log.lock().unwrap())[3..], asked, "{name}");
        }
    }

    // A list that throws or is malformed leaves the entry out. The model learns why a tool that the entry listed before
    // does not answer.
    #[test]
    fn an_entry_whose_list_fails_is_left_out_and_its_tools_answer_with_the_error() {
        let budget = budget();
        let log = Arc::new(Mutex::new(Vec::new()));
        for (list, error) in [
            ("TypeError: Failed to fetch", "TypeError: Failed to fetch"),
            ("null", "TypeError: Cannot read properties of null (reading 'map')"),
            (r#"{"0":1}"#, "TypeError: tools.map is not a function"),
            (r#"[{"name":"lost"},null]"#, "TypeError: Cannot read properties of null (reading 'name')"),
        ] {
            let registry = McpOwner::default();
            let selected = ["entry:a", "entry:b"].map(str::to_owned).to_vec();
            let entries = |first: &'static str| vec![scripted(&log, "a", true, first), scripted(&log, "b", true, r#"[{"name":"kept"}]"#)];
            let mut before = Tools::with_executors(registry.clone(), selected.clone(), entries(r#"[{"name":"lost"}]"#));
            assert_eq!(run(before.list(&budget)).unwrap().len(), 2);
            let mut tools = Tools::with_executors(registry, selected, entries(list));
            let listed = run(tools.list(&budget)).unwrap();
            assert_eq!(listed.iter().map(|tool| as_json(&tool.name, &budget)).collect::<Vec<_>>(), [r#""kept""#], "{list}");
            let answers = ["lost", "kept", "missing"].map(|name| {
                let answer = run(tools.call(&text(name, &budget), &Value::Undefined, &budget)).unwrap().unwrap();
                serde_json::from_str::<serde_json::Value>(&as_json(&answer, &budget)).unwrap()[0]["text"].as_str().unwrap().to_owned()
            });
            assert_eq!(answers, [format!("Error calling lost: {error}"), "b".into(), "Tool missing not found on any MCP".into()]);
        }
    }

    #[test]
    fn page_tools_risu_access_is_call_only_when_implicit() {
        let budget = budget();
        let log = Arc::new(Mutex::new(Vec::new()));
        let key = "internal:risuai".to_owned();
        let registry = McpOwner::default();
        let (_, only) = scripted(&log, "access", true, r#"[{"name":"only_access"}]"#);
        let mut single = Tools::with_executors(McpOwner::default(), vec![key.clone()], vec![(key.clone(), only)]);
        single.call_only = vec![key.clone()];
        assert!(!single.has_selected_entries(), "an implicit Claude client is not a selected Gemini client");
        single.call_only.clear();
        assert!(single.has_selected_entries(), "explicit RisuAccess is a selected client");

        let (_, access) = scripted(&log, "access", true, r#"[{"name":"shared"},{"name":"only_access"}]"#);
        let mut tools = Tools::with_executors(registry, vec!["entry:plugin".into(), key.clone()], vec![
            scripted(&log, "plugin", true, r#"[{"name":"shared"}]"#), (key.clone(), access),
        ]);
        tools.call_only = vec![key];
        assert!(tools.has_selected_entries(), "implicit RisuAccess does not hide a selected plugin");
        let listed = run(tools.list(&budget)).unwrap();
        assert_eq!(listed.len(), 1, "implicit RisuAccess was advertised");
        assert_eq!(as_json(&listed[0].name, &budget), r#""shared""#);
        for (name, source) in [("shared", "plugin"), ("only_access", "access")] {
            let result = run(tools.call(&text(name, &budget), &Value::Undefined, &budget)).unwrap().unwrap();
            assert_eq!(as_json(&result, &budget), format!(r#"[{{"type":"text","text":"{source}"}}]"#), "{name}");
        }
        tools.call_only.clear();
        let explicit = run(tools.list(&budget)).unwrap();
        assert_eq!(explicit.iter().map(|tool| as_json(&tool.name, &budget)).collect::<Vec<_>>(),
            [r#""shared""#, r#""shared""#, r#""only_access""#], "explicit RisuAccess follows the selection");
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

    // A round can outlive its wait for silent servers, as while a page tool is open. The servers that are connected must not
    // end the next call.
    #[cfg(desktop)]
    #[tokio::test]
    async fn a_call_after_the_wait_for_servers_still_finds_its_client() {
        let budget = budget();
        let (registry, _log) = crate::native_mcp::tests::stdio(Some(true), false, &serde_json::json!({
            "tools": [{"name":"lookup","description":"","inputSchema":{"type":"object"}}], "content": []
        }));
        let local = r#"stdio:{"command":"node","args":[]}"#.to_owned();
        let entries = vec![Entry { key: local.clone(), kind: Kind::StdioCommand }, Entry { key: "internal:dice".into(), kind: Kind::Internal(Internal::Dice) }];
        let mut tools = Tools::new(registry.as_ref().clone(), vec![local, "internal:dice".into()], vec![], entries,
            Box::new(Tape::new(vec![0.5, 0.0])), None, None).unwrap();
        assert_eq!(tools.list(&budget).await.unwrap().len(), 2);
        let (stopped, limit) = (Cancellation::new(), Duration::from_secs(20));
        tools.begin_calls(&Cancellation::new(), &StopWait::new(stopped.clone(), limit));
        stopped.cancel();
        tools.stop.stopped.set(Instant::now() - 2 * limit).unwrap();
        let arguments = json::parse_json(r#"{"notation":"2d6"}"#, &budget).unwrap();
        let result = tools.call(&text("rollDice", &budget), &arguments, &budget).await.unwrap().unwrap();
        registry.reset();
        assert_eq!(as_json(&result, &budget), r#"[{"type":"text","text":"Rolled 2d6: 5 (Details: 2d6: [4, 1] = 5)"}]"#);
    }

    // `internal:dice` lists `rollDice` and rolls with the send's `Math.random`.
    #[test]
    fn dice_lists_its_tool_and_rolls_with_the_send_random_source() {
        let budget = budget();
        let entries = vec![Entry { key: "internal:dice".into(), kind: Kind::Internal(Internal::Dice) }];
        let mut tools = Tools::new(McpOwner::default(), vec!["internal:dice".into()], vec!["internal:risuai".into()], entries,
            Box::new(Tape::new(vec![0.5, 0.0])), None, None).unwrap();
        let listed = run(tools.list(&budget)).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(as_json(&listed[0].name, &budget), r#""rollDice""#);
        let arguments = json::parse_json(r#"{"notation":"2d6"}"#, &budget).unwrap();
        let result = run(tools.call(&text("rollDice", &budget), &arguments, &budget)).unwrap().unwrap();
        assert_eq!(as_json(&result, &budget), r#"[{"type":"text","text":"Rolled 2d6: 5 (Details: 2d6: [4, 1] = 5)"}]"#);
    }

}
