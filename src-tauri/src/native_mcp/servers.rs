//! The servers of a message, as `connectMCPs` and `reachableTools` of `src/ts/process/mcp/mcp.ts` use them: they connect
//! and list their tools at the same time, a message waits a limited time for all of them, and goes without those that
//! fail.

use super::page::Outage;
use super::*;
use risunest_ir::{json, Error, Value};
use tokio::time::{timeout_at, Instant};

#[derive(Clone, Copy)]
pub(super) struct Timing {
    /// A message waits this long in all for servers that do not answer.
    pub(super) message: Duration,
    /// After such a wait messages go without the server for this long.
    pub(super) pause: Duration,
    /// The first start of a local server may install it.
    #[cfg_attr(mobile, allow(dead_code))]
    pub(super) start: Duration,
}

pub(super) const TIMING: Timing = Timing { message: Duration::from_secs(10), pause: Duration::from_secs(30), start: Duration::from_secs(300) };

const SILENT: &str = "Error: MCP server did not answer in time";
#[cfg(mobile)]
const DESKTOP_ONLY: &str = "Error: Failed to initialize stdio MCP: Error: Local MCPs are available in the desktop app.";

/// How the client of an entry reaches its server.
#[derive(Clone, Debug)]
pub(crate) enum McpServer {
    Http { url: String },
    /// A process the owner starts once the user approved it.
    Stdio,
    /// No client can use the entry: `String(error)` of what its start throws.
    Unusable(&'static str),
}

/// What the owner remembers of an entry between messages.
#[derive(Default)]
pub(super) struct Health {
    pub(super) failure: Option<Failure>,
    /// The tool names the entry listed last, to tell a lost tool from one that never existed.
    pub(super) listed: Vec<String>,
    /// The page was told of a failure and not yet that the entry works again.
    reported: bool,
}

pub(super) struct Failure {
    pub(super) error: String,
    retry_at: Instant,
}

/// Why a message goes without a server.
enum Loss {
    /// It did not answer in time. Only such a server costs time, so any other one is tried again for each message.
    Silent,
    Failed(String),
    /// The start of a local server recorded its failure.
    #[cfg(desktop)]
    Recorded,
}

/// What is left to do for a server once nobody has to approve it.
pub(crate) enum Visit {
    Connected,
    Http { url: String },
    #[cfg(desktop)]
    Stdio(StdioWait),
}

pub(crate) enum Admission {
    Visit(Visit),
    /// The user declined the local server.
    #[cfg(desktop)]
    Declined,
    LeftOut,
}

/// `String(new Error(message))`.
pub(crate) fn error_text(message: &str) -> String { if message.is_empty() { "Error".to_owned() } else { format!("Error: {message}") } }

/// `String(thrown(text))`: an error name with an empty message loses its `: `.
fn rethrown(text: String) -> String {
    match text.strip_suffix(": ") {
        Some(name) if name.ends_with("Error") && name.bytes().all(|byte| byte.is_ascii_alphabetic()) => name.to_owned(),
        _ => text,
    }
}

impl Reply {
    /// What the page's client makes of a reply: the JSON of the value it returns, absent for `undefined`, or
    /// `String(error)` of what it throws.
    pub(crate) fn settle(reply: Option<Self>) -> Result<Option<String>, String> {
        match reply {
            Some(Self::Returned { value, .. }) => Ok(value),
            Some(Self::Threw { error, .. }) => Err(rethrown(serde_json::from_str::<String>(&error).unwrap_or(error))),
            Some(Self::Failed { message }) => Err(error_text(&message)),
            None => Err("Error: MCP client stopped".to_owned()),
        }
    }
}

/// `tools.map(tool => tool.name)`, with `String(error)` of what it throws. A name that is no text matches no call.
pub(crate) fn tool_names(tools: &Value, budget: &Budget) -> Result<Result<Vec<String>, String>, Error> {
    let read = |value: &Value, property: &str| {
        let what = if matches!(value, Value::Null) { "null" } else { "undefined" };
        format!("TypeError: Cannot read properties of {what} (reading '{property}')")
    };
    let Some(items) = tools.array() else {
        return Ok(Err(match tools {
            Value::Undefined | Value::Null => read(tools, "map"),
            _ => "TypeError: tools.map is not a function".to_owned(),
        }));
    };
    let mut names = Vec::new();
    for item in items {
        budget.work(1)?;
        match item {
            Value::Undefined | Value::Null => return Ok(Err(read(item, "name"))),
            Value::Object(_) => if let Some(Value::Text(name)) = item.get(b"name", budget)? {
                budget.work(name.len_units())?;
                names.push(String::from_utf16_lossy(&name.units().collect::<Vec<_>>()));
            },
            _ => {}
        }
    }
    Ok(Ok(names))
}

impl Health {
    pub(super) fn forget_failure(&mut self) { self.failure = None; }
}

impl Registry {
    fn health(&mut self, entry: &str) -> &mut Health { self.health.entry(entry.to_owned()).or_default() }

    pub(super) fn works(&mut self, entry: &str) {
        if let Some(health) = self.health.get_mut(entry) { health.forget_failure(); }
    }

    pub(super) fn failed(&mut self, entry: &str, error: String) {
        // The entry of a local server can hold keys.
        let name = if entry.starts_with("stdio:") { "a local server" } else { entry };
        crate::nlog!("error", "MCP: {name} failed: {error}");
        self.health(entry).failure = Some(Failure { error, retry_at: Instant::now() });
    }
}

impl McpOwner {
    /// Whether a message, or its call of `tool`, tries this entry now.
    pub(crate) fn due(&self, entry: &str, tool: Option<&str>) -> bool {
        let registry = self.registry();
        let Some(Health { failure: Some(failure), listed, .. }) = registry.health.get(entry) else { return true };
        // A tool call does not wait again for a server that its message already goes without.
        Instant::now() >= failure.retry_at && tool.is_none_or(|tool| listed.iter().any(|name| name == tool))
    }

    pub(crate) fn record_failure(&self, entry: &str, error: String) { self.registry().failed(entry, error); }

    pub(crate) fn record_tools(&self, entry: &str, names: Vec<String>) {
        let mut registry = self.registry();
        let health = registry.health(entry);
        health.failure = None;
        health.listed = names;
    }

    fn lose(&self, entry: &str, loss: Loss) {
        let mut registry = self.registry();
        match loss {
            #[cfg(desktop)]
            Loss::Recorded => {}
            Loss::Failed(error) => registry.failed(entry, error),
            Loss::Silent => {
                registry.failed(entry, SILENT.to_owned());
                let retry_at = Instant::now() + self.timing.pause;
                if let Some(failure) = &mut registry.health(entry).failure { failure.retry_at = retry_at; }
            }
        }
    }

    /// The error of the first of `entries` that listed `tool` last and cannot be reached now.
    pub(crate) fn lost_tool<'a>(&self, entries: impl Iterator<Item = &'a str>, tool: &str) -> Option<String> {
        let registry = self.registry();
        entries.filter_map(|entry| registry.health.get(entry))
            .find(|health| health.failure.is_some() && health.listed.iter().any(|name| name == tool))
            .and_then(|health| Some(health.failure.as_ref()?.error.clone()))
    }

    /// Tells the page which entries a message goes without, and which work again since it was told so.
    pub(crate) fn report_outages<'a>(&self, entries: impl Iterator<Item = &'a str>) {
        let mut registry = self.registry();
        let (mut failed, mut working) = (Vec::new(), Vec::new());
        for entry in entries {
            let Some(health) = registry.health.get_mut(entry) else { continue };
            match &health.failure {
                Some(Failure { error, retry_at }) => failed.push(Outage {
                    entry: entry.to_owned(), error: error.clone(),
                    retry_ms: retry_at.saturating_duration_since(Instant::now()).as_millis() as u64,
                }),
                None if health.reported => working.push(entry.to_owned()),
                None => continue,
            }
            health.reported = health.failure.is_some();
        }
        if !failed.is_empty() || !working.is_empty() { self.page.post(PageRequest::Outages { failed, working }); }
    }

    pub(crate) fn message_deadline(&self) -> Instant { Instant::now() + self.timing.message }

    /// Readies a server for a message. The approval of a local server takes as long as the user does, so it comes before
    /// the limit of the message starts.
    #[cfg_attr(mobile, allow(unused_variables))]
    pub(crate) async fn admit(&self, entry: &str, server: &McpServer, tool: Option<&str>, cancel: Arc<AtomicBool>) -> Admission {
        if self.connected(entry).is_some() { return Admission::Visit(Visit::Connected); }
        if !self.due(entry, tool) { return Admission::LeftOut; }
        let error = match server {
            McpServer::Http { url } => return Admission::Visit(Visit::Http { url: url.clone() }),
            McpServer::Unusable(error) => (*error).to_owned(),
            #[cfg(mobile)]
            McpServer::Stdio => DESKTOP_ONLY.to_owned(),
            #[cfg(desktop)]
            McpServer::Stdio => match self.begin_stdio(entry, None, Some(cancel)) {
                Ok(mut wait) => return match wait.launched().await {
                    None => Admission::Visit(Visit::Stdio(wait)),
                    Some(Opened::Opened { .. }) => Admission::Visit(Visit::Connected),
                    Some(Opened::Denied) => Admission::Declined,
                    Some(_) => Admission::LeftOut,
                },
                Err(Opened::Opened { .. }) => return Admission::Visit(Visit::Connected),
                Err(Opened::Failed { message }) => error_text(message),
                Err(_) => error_text(STDIO_FAILED),
            },
        };
        self.lose(entry, Loss::Failed(error));
        Admission::LeftOut
    }

    /// Connects a server and lists its tools as JSON, or leaves it out of the message.
    pub(crate) async fn visit(self, entry: String, visit: Visit, tool: Option<String>, deadline: Instant) -> Option<String> {
        if let Err(loss) = Box::pin(self.reach(&entry, visit, deadline)).await {
            self.lose(&entry, loss);
            return None;
        }
        if !self.due(&entry, tool.as_deref()) { return None; }
        let instance = self.connected(&entry)?;
        let loss = match timeout_at(deadline, self.start(instance, StartCall::ListTools)).await.map(Reply::settle) {
            Ok(Ok(tools)) => match self.names(tools.as_deref()) {
                Ok(names) => {
                    self.record_tools(&entry, names);
                    return tools;
                }
                Err(error) => Loss::Failed(error),
            },
            Ok(Err(error)) => Loss::Failed(error),
            Err(_) => Loss::Silent,
        };
        self.lose(&entry, loss);
        // A client that still has its session is asked again. Any other one starts over with the next message.
        self.close_unless(instance, |client| client.session.load(Ordering::Acquire));
        None
    }

    fn names(&self, tools: Option<&str>) -> Result<Vec<String>, String> {
        let refused = |error: Error| format!("Error: MCP result refused: {}", actor::code(&error.into()));
        let budget = Budget::new(self.limits, Arc::new(AtomicBool::new(false))).map_err(refused)?;
        let tools = tools.map_or(Ok(Value::Undefined), |tools| json::parse_json(tools, &budget)).map_err(refused)?;
        tool_names(&tools, &budget).map_err(refused)?
    }

    async fn reach(&self, entry: &str, visit: Visit, deadline: Instant) -> Result<(), Loss> {
        match visit {
            Visit::Connected => Ok(()),
            Visit::Http { url } => {
                let connect = async {
                    let instance = self.open(entry, &url).await;
                    let reply = match instance { Some(instance) => self.connect(instance, false).await, None => None };
                    Reply::settle(reply).map(|_| ()).map_err(Loss::Failed)
                };
                let Ok(result) = timeout_at(deadline, connect).await else {
                    let instance = self.registry().live.get(entry).copied();
                    if let Some(instance) = instance { self.close_unless(instance, |client| client.connected); }
                    return Err(Loss::Silent);
                };
                result
            }
            // The start goes on without the message, which the next one can use.
            #[cfg(desktop)]
            Visit::Stdio(mut wait) => match timeout_at(deadline, wait.opened()).await {
                Ok(Opened::Opened { .. }) => Ok(()),
                Ok(_) => Err(Loss::Recorded),
                Err(_) => Err(Loss::Silent),
            },
        }
    }

    /// Closes the client that failed a message, unless it is of use still or the user logs in to its server.
    fn close_unless(&self, instance: u64, useful: impl FnOnce(&Instance) -> bool) {
        let mut registry = self.registry();
        if registry.instances.get(&instance).is_none_or(|client| client.logins > 0 || useful(client)) { return; }
        if let Some(closed) = forget(&mut registry, instance) { closed.close(); }
    }
}
