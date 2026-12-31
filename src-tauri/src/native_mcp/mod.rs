//! One native MCP client per selected remote or desktop stdio entry. The page serves the browser, prompts,
//! device approvals and refresh records (see [`page`]). A page start drops every client.

mod actor;
mod http;
mod page;
mod servers;
#[cfg(desktop)]
mod stdio;
#[cfg(test)]
pub(crate) mod tests;

pub(crate) use actor::Reply;
use actor::{Actor, Links, Msg, StartCall};
use http::Http;
use page::PageBatch;
pub(crate) use page::{PageQueue, PageRequest};
pub(crate) use servers::{error_text, tool_names, Admission, McpServer};
use servers::{Health, Timing, TIMING};
use crate::native_services::http::NativeHttp;
use risunest_services::tools::{Builtin, Server};
use risunest_ir::{rng::OsEntropy, Budget, Limits, Text};
use risunest_services::mcp::Client;
use serde::Serialize;
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;
use tauri::State;
#[cfg(desktop)]
use tokio::sync::watch;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

/// One client's budget. Owned bytes bound what the client keeps between events, work and JSON values bound one event.
const LIMITS: Limits = Limits {
    max_owned_bytes: 1 << 29,
    max_json_bytes: 1 << 28,
    max_text_units: 1 << 28,
    max_values: 1 << 28,
    max_depth: 128,
    max_work: 1 << 31,
};
/// The longest a page waits for its requests in one call.
const MAX_PAGE_WAIT: Duration = Duration::from_secs(30);

struct Instance {
    entry: String,
    inbox: mpsc::Sender<Msg>,
    connected: bool,
    /// The connections that may ask the user to log in.
    logins: usize,
    /// Whether the client has a session, so that its next call needs no handshake.
    session: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    #[cfg(desktop)]
    process: Option<stdio::Stop>,
    #[cfg(desktop)]
    handshake: Option<Reply>,
    task: tauri::async_runtime::JoinHandle<()>,
}

#[cfg(desktop)]
struct Pending {
    instance: u64,
    approval: u64,
    /// Set once the approved process runs. From then on the start goes on without anybody waiting for it.
    launched: watch::Sender<bool>,
    waiters: Vec<StdioWaiter>,
}

#[cfg(desktop)]
struct StdioWaiter {
    reply: oneshot::Sender<Opened>,
    page: bool,
    cancel: Option<Arc<AtomicBool>>,
}

#[cfg(desktop)]
impl StdioWaiter {
    fn active(&self) -> bool {
        !self.reply.is_closed() && self.cancel.as_ref().is_none_or(|flag| !flag.load(Ordering::Acquire))
    }
}

pub(crate) type GoogleClient = Arc<tokio::sync::Mutex<Option<Server>>>;

#[derive(Default)]
struct Registry {
    google: Option<GoogleClient>,
    /// Every selected entry of any kind.
    selected: Vec<String>,
    health: HashMap<String, Health>,
    /// A process is published in `live` only after the handshake.
    #[cfg(desktop)]
    starting: HashMap<String, Pending>,
    live: HashMap<String, u64>,
    instances: HashMap<u64, Instance>,
    last_instance: u64,
}

fn lock(registry: &Mutex<Registry>) -> MutexGuard<'_, Registry> { registry.lock().unwrap_or_else(PoisonError::into_inner) }

/// Removes `instance`; its entry gets a new client next time.
fn forget(registry: &mut Registry, instance: u64) -> Option<Instance> {
    let removed = registry.instances.remove(&instance)?;
    if registry.live.get(&removed.entry) == Some(&instance) { registry.live.remove(&removed.entry); }
    Some(removed)
}

/// Lets a forgotten client end once its calls are done, after `close` when given.
fn release(inbox: mpsc::Sender<Msg>, close: bool) {
    tauri::async_runtime::spawn(async move {
        if close {
            let (reply, _) = oneshot::channel();
            if inbox.send(Msg::Start { call: StartCall::Close, reply }).await.is_err() { return; }
        }
        let _ = inbox.send(Msg::Detach).await;
    });
}

type Connector = dyn Fn() -> Result<Http, String> + Send + Sync;

#[derive(Clone)]
pub(crate) struct McpOwner {
    registry: Arc<Mutex<Registry>>,
    page: Arc<PageQueue>,
    connect: Arc<Connector>,
    #[cfg(desktop)]
    launch: Arc<stdio::Launcher>,
    pub(crate) google_http: NativeHttp,
    limits: Limits,
    timing: Timing,
    /// A login asks for a code, so one follows another.
    login: Arc<tokio::sync::Mutex<()>>,
}

static APP: OnceLock<McpOwner> = OnceLock::new();

impl Default for McpOwner {
    fn default() -> Self { Self::with_connector(Arc::new(Http::product), LIMITS) }
}

#[derive(Serialize)]
struct ToolCall<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    arguments: Option<&'a RawValue>,
}

impl McpOwner {
    fn with_connector(connect: Arc<Connector>, limits: Limits) -> Self {
        Self {
            registry: Arc::default(), page: Arc::default(), connect, limits, timing: TIMING, login: Arc::default(),
            google_http: NativeHttp::default(),
            #[cfg(desktop)]
            launch: Arc::new(stdio::spawn),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_google_http(mut self, http: NativeHttp) -> Self {
        self.google_http = http;
        self
    }

    pub(crate) fn google_client(&self) -> GoogleClient {
        self.registry().google.get_or_insert_with(GoogleClient::default).clone()
    }

    pub(crate) fn current_google(&self, client: &GoogleClient) -> bool {
        self.registry().google.as_ref().is_some_and(|current| Arc::ptr_eq(current, client))
    }

    /// Check the client and queue its request under the same lock as a page reset.
    pub(crate) fn ask_google(&self, client: &GoogleClient, request: PageRequest) -> Option<(u64, oneshot::Receiver<Option<String>>)> {
        let registry = self.registry();
        if !Arc::ptr_eq(registry.google.as_ref()?, client) { return None; }
        Some(self.page.ask_identified(request))
    }

    /// The app's owner, whose page also runs the Hugging Face models of native requests.
    pub(crate) fn for_app() -> Self {
        let owner = Self::default();
        crate::native_generation::page_model::initialize(&owner);
        let _ = APP.set(owner.clone());
        owner
    }

    /// The owner of [`Self::for_app`], for a request that has no app handle.
    pub(crate) fn app() -> Self { APP.get().cloned().unwrap_or_default() }

    /// The requests this owner's page serves.
    pub(crate) fn page(&self) -> Arc<PageQueue> { self.page.clone() }

    fn registry(&self) -> MutexGuard<'_, Registry> { lock(&self.registry) }

    /// The client of `entry`: the one it has, else a new one for `url`. `None` where the native client declines the
    /// URL; the TypeScript client then serves the entry.
    pub(crate) async fn open(&self, entry: &str, url: &str) -> Option<u64> {
        // A URL-wrapped entry is remote. A command entry must never alias an HTTP client.
        if let Some(json) = entry.strip_prefix("stdio:") {
            let data: serde_json::Value = serde_json::from_str(json).ok()?;
            if data["url"].as_str() != Some(url) || url.is_empty() { return None; }
        }
        if let Some(&instance) = self.registry().live.get(entry) { return Some(instance); }
        let budget = Budget::new(self.limits, Arc::new(AtomicBool::new(false))).ok()?;
        let client = Client::http(&Text::from_str(url, &budget).ok()?, Box::new(OsEntropy), &budget).ok()?;
        let connect = self.connect.clone();
        let http = tauri::async_runtime::spawn_blocking(move || connect()).await.unwrap_or_else(|error| Err(error.to_string()));
        let mut registry = self.registry();
        if let Some(&instance) = registry.live.get(entry) { return Some(instance); }
        registry.last_instance += 1;
        let instance = registry.last_instance;
        let (sender, inbox) = mpsc::channel(actor::INBOX);
        let exit = Arc::downgrade(&self.registry);
        let on_exit = Box::new(move || {
            if let Some(registry) = exit.upgrade() { forget(&mut lock(&registry), instance); }
        });
        let session = Arc::new(AtomicBool::new(false));
        let links = self.links(Arc::new(http), &session);
        let closed = links.closed.clone();
        let actor = Actor::new(client, budget, entry.to_owned(), inbox, sender.downgrade(), links, on_exit);
        let task = tauri::async_runtime::spawn(actor.run());
        registry.live.insert(entry.to_owned(), instance);
        registry.instances.insert(instance, Instance {
            entry: entry.to_owned(), inbox: sender, connected: false, logins: 0, session, closed, task,
            #[cfg(desktop)]
            process: None,
            #[cfg(desktop)]
            handshake: None,
        });
        Some(instance)
    }

    fn links(&self, http: Arc<Result<Http, String>>, session: &Arc<AtomicBool>) -> Links {
        Links { http, page: self.page.clone(), login: self.login.clone(), session: session.clone(), closed: Arc::default() }
    }

    /// Only a call that never reached the client's inbox can safely be submitted again.
    async fn submit(&self, instance: u64, call: StartCall) -> Option<oneshot::Receiver<Reply>> {
        let inbox = {
            let registry = self.registry();
            let client = registry.instances.get(&instance)?;
            #[cfg(desktop)]
            if client.process.is_some() && !client.connected { return None; }
            client.inbox.clone()
        };
        let (reply, answer) = oneshot::channel();
        inbox.send(Msg::Start { call, reply }).await.ok()?;
        // A waiting call must not keep its client open: a closed client ends once nothing can answer its calls.
        drop(inbox);
        Some(answer)
    }

    async fn start(&self, instance: u64, call: StartCall) -> Option<Reply> {
        self.submit(instance, call).await?.await.ok()
    }

    async fn page_call(&self, instance: u64, call: String) -> CallReply {
        let Some(answer) = self.submit(instance, StartCall::CallTool(call)).await else { return CallReply::NotStarted };
        answer.await.ok().into()
    }

    /// `checkHandshake()`. A client whose handshake fails is forgotten, as `connectRemoteMCP` drops that `MCPClient`.
    /// With `login`, the handshake may ask the user to log in.
    pub(crate) async fn connect(&self, instance: u64, login: bool) -> Option<Reply> {
        {
            let mut registry = self.registry();
            let client = registry.instances.get_mut(&instance)?;
            #[cfg(desktop)]
            if let Some(handshake) = client.handshake.clone() { return Some(handshake); }
            client.logins += usize::from(login);
        }
        let reply = self.start(instance, StartCall::Connect { login }).await;
        let mut registry = self.registry();
        if let Some(client) = registry.instances.get_mut(&instance) {
            client.logins -= usize::from(login);
            if matches!(reply, Some(Reply::Returned { .. })) {
                client.connected = true;
                let entry = client.entry.clone();
                registry.works(&entry);
            } else if reply.is_some() {
                if let Some(failed) = forget(&mut registry, instance) { release(failed.inbox, false); }
            }
        }
        reply
    }

    /// `getToolList()` of `instance`.
    pub(crate) async fn list_tools(&self, instance: u64) -> Option<Reply> {
        let reply = self.start(instance, StartCall::ListTools).await;
        if matches!(reply, Some(Reply::Returned { .. })) {
            let mut registry = self.registry();
            if let Some(entry) = registry.instances.get(&instance).map(|client| client.entry.clone()) { registry.works(&entry); }
        }
        reply
    }

    /// `callTool(name, arguments)` of `instance`, `call` being `{"name": …, "arguments": …}` as JSON.
    pub(crate) async fn call_tool(&self, instance: u64, call: String) -> Option<Reply> {
        self.start(instance, StartCall::CallTool(call)).await
    }

    /// A stdio shutdown must reap the process before another registration can take its place.
    pub(crate) fn close(&self, instance: u64) {
        let mut registry = self.registry();
        if let Some(closed) = forget(&mut registry, instance) { closed.close(); }
    }

    /// The native owner may have opened this entry for Send without the page holding an instance.
    #[cfg(desktop)]
    fn close_stdio(&self, entry: &str) {
        if stdio_config(entry).is_none() { return; }
        let mut registry = self.registry();
        registry.selected.retain(|selected| selected != entry);
        let instance = if let Some(pending) = registry.starting.remove(entry) {
            self.page.cancel_approval(pending.approval);
            pending.instance
        } else if let Some(&instance) = registry.live.get(entry) {
            instance
        } else { return };
        if let Some(closed) = forget(&mut registry, instance) { closed.close(); }
    }

    /// Registers the selected entries. An entry that left the selection loses its client, unless the page waits for it:
    /// the user can be adding a server that no message selects yet, and the page ends what it no longer needs.
    pub(crate) fn select(&self, selected: &[String]) {
        let mut registry = self.registry();
        if !selected.iter().any(|entry| entry == Builtin::GoogleSearch.url()) { registry.google = None; }
        registry.selected = selected.to_vec();
        for (entry, health) in &mut registry.health {
            if !selected.contains(entry) { health.forget_failure(); }
        }
        #[cfg(desktop)]
        registry.starting.retain(|entry, pending| {
            if !selected.contains(entry) && !pending.waiters.iter().any(|waiter| waiter.page && waiter.active()) {
                self.page.cancel_approval(pending.approval);
                return false;
            }
            true
        });
        #[cfg(desktop)]
        let starting: Vec<u64> = registry.starting.values().map(|pending| pending.instance).collect();
        #[cfg(mobile)]
        let starting: Vec<u64> = Vec::new();
        let left: Vec<u64> = registry.instances.iter()
            .filter(|(instance, client)| !selected.contains(&client.entry) && client.logins == 0 && !starting.contains(instance))
            .map(|(&instance, _)| instance).collect();
        for instance in left {
            if let Some(closed) = forget(&mut registry, instance) { closed.close(); }
        }
    }

    /// A page start: every client is dropped with its requests, and every request to the page with it.
    pub(crate) fn reset(&self) {
        let mut registry = self.registry();
        registry.google = None;
        registry.selected.clear();
        registry.health.clear();
        registry.live.clear();
        #[cfg(desktop)]
        registry.starting.clear();
        self.page.reset();
        for (_, instance) in registry.instances.drain() { instance.task.abort(); }
    }
}

impl Instance {
    fn close(self) {
        // A login that waits for its turn must see this before the next answer of the user gives it one.
        self.closed.store(true, Ordering::Release);
        #[cfg(desktop)]
        if self.process.is_some() {
            self.task.abort();
            return;
        }
        release(self.inbox, true);
    }
}

const STDIO_FAILED: &str = "Failed to initialize stdio MCP: Error: MCP client stopped";

#[cfg(desktop)]
fn stdio_config(entry: &str) -> Option<stdio::Config> {
    let mut data: serde_json::Value = serde_json::from_str(entry.strip_prefix("stdio:")?).ok()?;
    let fields = data.as_object_mut()?;
    let truthy = |value: &serde_json::Value| match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(value) => *value,
        serde_json::Value::Number(value) => value.as_f64() != Some(0.0),
        serde_json::Value::String(value) => !value.is_empty(),
        _ => true,
    };
    if fields.get("url").is_some_and(truthy) { return None; }
    let config = stdio::Config {
        command: fields.remove("command")?.as_str()?.to_owned(),
        args: match fields.remove("args")? {
            serde_json::Value::String(arg) if !arg.is_empty() => vec![arg],
            args => serde_json::from_value(args).ok()?,
        },
        env: match fields.remove("env").filter(truthy) {
            Some(env) => serde_json::from_value(env).ok()?,
            None => Default::default(),
        },
    };
    if !config.allowed() { return None; }
    Some(config)
}

impl McpOwner {
    #[cfg(mobile)]
    async fn open_stdio(&self, _entry: &str, _consumer: Option<Uuid>) -> Opened { Opened::Failed { message: STDIO_FAILED } }

    #[cfg(desktop)]
    async fn open_stdio(&self, entry: &str, consumer: Option<Uuid>) -> Opened {
        match self.begin_stdio(entry, consumer, None) {
            Ok(mut wait) => wait.opened().await,
            Err(opened) => opened,
        }
    }

    /// Starts the local server of `entry` or joins its start, unless it is clear already how that ends.
    #[cfg(desktop)]
    fn begin_stdio(&self, entry: &str, consumer: Option<Uuid>, cancel: Option<Arc<AtomicBool>>) -> Result<StdioWait, Opened> {
        let failed = Opened::Failed { message: STDIO_FAILED };
        let Some(config) = stdio_config(entry) else {
            return Err(Opened::Failed { message: "Failed to initialize stdio MCP: Error: Invalid MCP command or arguments" });
        };
        let (reply, result) = oneshot::channel();
        let waiter = StdioWaiter { reply, page: consumer.is_some(), cancel };
        let mut registry = self.registry();
        if !waiter.active() || consumer.is_some_and(|consumer| !self.page.current(consumer)) { return Err(failed); }
        // A page may have waited on another client while Send deselected this entry.
        if !registry.selected.iter().any(|key| key == entry) { return Err(failed); }
        if let Some(&instance) = registry.live.get(entry) { return Err(Opened::Opened { instance }); }
        self.prune_stdio_waiters(&mut registry, entry);
        let launched = if let Some(pending) = registry.starting.get_mut(entry) {
            pending.waiters.push(waiter);
            pending.launched.subscribe()
        } else {
            let Some((approval, answer)) = self.page.approve(entry, consumer) else { return Err(failed) };
            registry.last_instance += 1;
            let instance = registry.last_instance;
            let (sender, launched) = watch::channel(false);
            registry.starting.insert(entry.to_owned(), Pending { instance, approval, launched: sender, waiters: vec![waiter] });
            // The first waiter can leave while a page or another Send still needs this registration.
            let (owner, entry) = (self.clone(), entry.to_owned());
            tauri::async_runtime::spawn(async move {
                let mut registration = Registration { owner: &owner, entry: &entry, instance, result: None };
                registration.result = Some(registration.initialize(config, answer).await);
            });
            launched
        };
        Ok(StdioWait { owner: self.clone(), entry: entry.to_owned(), launched, result })
    }

    #[cfg(desktop)]
    fn prune_stdio_waiters(&self, registry: &mut Registry, entry: &str) {
        let Some(pending) = registry.starting.get_mut(entry) else { return };
        pending.waiters.retain(StdioWaiter::active);
        if !pending.waiters.is_empty() || *pending.launched.borrow() { return; }
        let pending = registry.starting.remove(entry).unwrap();
        self.page.cancel_approval(pending.approval);
        if let Some(client) = forget(registry, pending.instance) { client.task.abort(); }
    }

    /// Recheck the reservation and page together after entering the blocking pool. Neither lock is held
    /// while waiting for a prompt, a worker, a message or the handshake.
    #[cfg(desktop)]
    fn launch_stdio(&self, entry: String, instance: u64, config: stdio::Config) -> Result<oneshot::Receiver<Reply>, &'static str> {
        let budget = Budget::new(self.limits, Arc::new(AtomicBool::new(false))).map_err(|_| STDIO_FAILED)?;
        let client = Client::stdio(Box::new(OsEntropy), &budget).map_err(|_| STDIO_FAILED)?;
        let (sender, inbox) = mpsc::channel(actor::INBOX);
        let (reply, answer) = oneshot::channel();
        sender.try_send(Msg::Start { call: StartCall::Connect { login: false }, reply }).map_err(|_| STDIO_FAILED)?;
        let mut registry = self.registry();
        let pending = registry.starting.get(&entry).filter(|start| start.instance == instance).ok_or(STDIO_FAILED)?;
        let process = self.page.approved(pending.approval, || {
            // Stop can win while the approved launch is queued in the blocking pool.
            pending.waiters.iter().any(StdioWaiter::active).then(|| stdio::open(&config, &*self.launch, sender.downgrade()))
        }).flatten().ok_or(STDIO_FAILED)?
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => "Failed to initialize stdio MCP: Error: Could not start MCP command. Check that the tool is installed and set env.PATH in this MCP configuration so RisuNest can find it. A command available in Terminal may not be available to a desktop launch.",
                _ => "Failed to initialize stdio MCP: Error: Could not start MCP command.",
            })?;
        pending.launched.send_replace(true);
        let stop = process.stop_handle();
        let exit = Arc::downgrade(&self.registry);
        let on_exit = Box::new(move || {
            if let Some(registry) = exit.upgrade() { forget(&mut lock(&registry), instance); }
        });
        let session = Arc::new(AtomicBool::new(false));
        let links = self.links(Arc::new(Err(String::new())), &session);
        let closed = links.closed.clone();
        let actor = Actor::new(client, budget, String::new(), inbox, sender.downgrade(), links, on_exit).with_stdio(process);
        let task = tauri::async_runtime::spawn(actor.run());
        registry.instances.insert(instance, Instance {
            entry, inbox: sender, connected: false, logins: 0, session, closed, task, process: Some(stop), handshake: None,
        });
        Ok(answer)
    }
}

/// Waits for the start of a local server. A start that nobody waits for ends, unless its process runs already.
#[cfg(desktop)]
pub(crate) struct StdioWait {
    owner: McpOwner,
    entry: String,
    launched: watch::Receiver<bool>,
    result: oneshot::Receiver<Opened>,
}

#[cfg(desktop)]
impl StdioWait {
    async fn opened(&mut self) -> Opened { (&mut self.result).await.unwrap_or(Opened::Failed { message: STDIO_FAILED }) }

    /// Waits for the user's answer: `None` once the approved process runs, else how the start ended.
    async fn launched(&mut self) -> Option<Opened> {
        // The sender goes away together with the start, whose end is the result.
        if self.launched.wait_for(|launched| *launched).await.is_ok() { return None; }
        Some(self.opened().await)
    }
}

#[cfg(desktop)]
impl Drop for StdioWait {
    fn drop(&mut self) {
        self.result.close();
        self.owner.prune_stdio_waiters(&mut self.owner.registry(), &self.entry);
    }
}

/// A cancelled opener must release both the page request and any process in the middle of its handshake.
#[cfg(desktop)]
struct Registration<'a> {
    owner: &'a McpOwner,
    entry: &'a str,
    instance: u64,
    result: Option<Result<Option<Reply>, &'static str>>,
}

#[cfg(desktop)]
impl Registration<'_> {
    async fn initialize(&self, config: stdio::Config, mut answer: tokio::sync::watch::Receiver<Option<bool>>)
        -> Result<Option<Reply>, &'static str> {
        answer.changed().await.map_err(|_| STDIO_FAILED)?;
        match *answer.borrow_and_update() {
            Some(true) => {}
            Some(false) => return Ok(None),
            None => return Err(STDIO_FAILED),
        }
        let (owner, entry, instance) = (self.owner.clone(), self.entry.to_owned(), self.instance);
        let handshake = tauri::async_runtime::spawn_blocking(move || owner.launch_stdio(entry, instance, config))
            .await.map_err(|_| STDIO_FAILED)??;
        let reply = tokio::select! {
            _ = answer.changed() => return Err(STDIO_FAILED),
            reply = tokio::time::timeout(self.owner.timing.start, handshake) => match reply {
                Ok(reply) => reply.map_err(|_| STDIO_FAILED)?,
                Err(_) => return Err("Failed to initialize stdio MCP: Error: MCP server did not answer in time"),
            },
        };
        match reply {
            Reply::Returned { .. } => Ok(Some(reply)),
            Reply::Threw { .. } => Err(Reply::settle(Some(reply)).err().and_then(|error| actor::stdio_error(&error)?.strip_prefix("Error: "))
                .unwrap_or(STDIO_FAILED)),
            Reply::Failed { .. } => Err(STDIO_FAILED),
        }
    }
}

#[cfg(desktop)]
impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let mut registry = self.owner.registry();
        if !registry.starting.get(self.entry).is_some_and(|pending| pending.instance == self.instance) { return; }
        let pending = registry.starting.remove(self.entry).unwrap();
        let result = match self.result.take().unwrap_or(Err(STDIO_FAILED)) {
            Ok(Some(handshake)) => self.owner.page.approved(pending.approval, || {
                let client = registry.instances.get_mut(&self.instance)?;
                client.connected = true;
                client.handshake = Some(handshake);
                registry.live.insert(self.entry.to_owned(), self.instance);
                registry.works(self.entry);
                Some(Opened::Opened { instance: self.instance })
            }).flatten().unwrap_or(Opened::Failed { message: STDIO_FAILED }),
            Ok(None) => Opened::Denied,
            Err(message) => Opened::Failed { message },
        };
        self.owner.page.cancel_approval(pending.approval);
        if !matches!(result, Opened::Opened { .. }) {
            if let Some(client) = forget(&mut registry, self.instance) { client.task.abort(); }
        }
        // A message may have stopped waiting for the start.
        if let Opened::Failed { message } = result { registry.failed(self.entry, error_text(message)); }
        drop(registry);
        for waiter in pending.waiters {
            if waiter.active() { let _ = waiter.reply.send(result); }
        }
    }
}

/// The interface of the native Send loop, which keys clients by entry.
impl McpOwner {
    /// The client of `entry` whose handshake succeeded.
    pub(crate) fn connected(&self, entry: &str) -> Option<u64> {
        let registry = self.registry();
        let instance = *registry.live.get(entry)?;
        registry.instances.get(&instance).filter(|found| found.connected).map(|_| instance)
    }

    /// `callTool(name, arguments)` on the connected client of `entry`, `arguments` as JSON and `None` for `undefined`.
    pub(crate) async fn entry_call(&self, entry: &str, name: &str, arguments: Option<&RawValue>) -> Option<Reply> {
        let instance = self.connected(entry)?;
        let call = serde_json::to_string(&ToolCall { name, arguments }).ok()?;
        self.call_tool(instance, call).await
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub(crate) enum Opened {
    Opened { instance: u64 },
    Declined,
    #[cfg(desktop)]
    Denied,
    Failed { message: &'static str },
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub(crate) enum CallReply {
    Returned {
        #[serde(skip_serializing_if = "Option::is_none")]
        value: Option<Box<RawValue>>,
        #[serde(rename = "serverInfo", skip_serializing_if = "Option::is_none")]
        server_info: Option<Box<RawValue>>,
    },
    Threw {
        error: Box<RawValue>,
        #[serde(rename = "serverInfo", skip_serializing_if = "Option::is_none")]
        server_info: Option<Box<RawValue>>,
    },
    Failed { message: String },
    NotStarted,
    Gone,
}

fn raw(json: Option<String>) -> Option<Box<RawValue>> { json.and_then(|json| RawValue::from_string(json).ok()) }

impl From<Option<Reply>> for CallReply {
    fn from(reply: Option<Reply>) -> Self {
        match reply {
            None => Self::Gone,
            Some(Reply::Returned { value, server_info }) => Self::Returned { value: raw(value), server_info: raw(server_info) },
            Some(Reply::Threw { error, server_info }) => match raw(Some(error)) {
                Some(error) => Self::Threw { error, server_info: raw(server_info) },
                None => Self::Failed { message: "MCP result refused: error".to_owned() },
            },
            Some(Reply::Failed { message }) => Self::Failed { message },
        }
    }
}

fn consumer(consumer: &str) -> Result<Uuid, String> { Uuid::parse_str(consumer).map_err(|_| "invalid MCP page consumer".to_owned()) }

#[tauri::command]
pub(crate) async fn native_mcp_open(owner: State<'_, McpOwner>, entry: String, url: String, consumer: Option<String>) -> Result<Opened, String> { let _command = risunest_ir::wait_span!("cmd:native_mcp_open");
    if url.is_empty() {
        let Some(consumer) = consumer.as_deref() else { return Ok(Opened::Failed { message: STDIO_FAILED }); };
        return Ok(Box::pin(owner.open_stdio(&entry, Some(self::consumer(consumer)?))).await);
    }
    Ok(match Box::pin(owner.open(&entry, &url)).await {
        Some(instance) => Opened::Opened { instance },
        None => Opened::Declined,
    })
}

#[tauri::command]
pub(crate) async fn native_mcp_connect(owner: State<'_, McpOwner>, instance: u64, login: bool) -> Result<CallReply, String> { let _command = risunest_ir::wait_span!("cmd:native_mcp_connect");
    if !owner.registry().instances.contains_key(&instance) { return Ok(CallReply::NotStarted); }
    Ok(Box::pin(owner.connect(instance, login)).await.into())
}

#[tauri::command]
pub(crate) async fn native_mcp_list_tools(owner: State<'_, McpOwner>, instance: u64) -> Result<CallReply, String> { let _command = risunest_ir::wait_span!("cmd:native_mcp_list_tools");
    if !owner.registry().instances.contains_key(&instance) { return Ok(CallReply::NotStarted); }
    Ok(Box::pin(owner.list_tools(instance)).await.into())
}

#[tauri::command]
pub(crate) async fn native_mcp_call_tool(owner: State<'_, McpOwner>, instance: u64, call: String) -> Result<CallReply, String> { let _command = risunest_ir::wait_span!("cmd:native_mcp_call_tool");
    Ok(Box::pin(owner.page_call(instance, call)).await)
}

#[tauri::command]
pub(crate) fn native_mcp_close(owner: State<'_, McpOwner>, instance: Option<u64>, entry: Option<String>) { let _command = risunest_ir::wait_span!("cmd:native_mcp_close");
    match (instance, entry) {
        (Some(instance), None) => owner.close(instance),
        #[cfg(desktop)]
        (None, Some(entry)) => owner.close_stdio(&entry),
        _ => {}
    }
}

#[tauri::command]
pub(crate) fn native_mcp_order(owner: State<'_, McpOwner>, selected: Vec<String>) { let _command = risunest_ir::wait_span!("cmd:native_mcp_order"); owner.select(&selected); }

#[tauri::command]
pub(crate) async fn native_mcp_page_next(owner: State<'_, McpOwner>, consumer: String, after: u64, wait_ms: u64) -> Result<PageBatch, String> { let _command = risunest_ir::wait_span!("cmd:native_mcp_page_next");
    let consumer = self::consumer(&consumer)?;
    Ok(Box::pin(owner.page.next(consumer, after, Duration::from_millis(wait_ms).min(MAX_PAGE_WAIT))).await)
}

#[tauri::command]
pub(crate) fn native_mcp_page_answer(owner: State<'_, McpOwner>, consumer: String, id: u64, answer: Option<String>) -> Result<(), String> { let _command = risunest_ir::wait_span!("cmd:native_mcp_page_answer");
    owner.page.answer(self::consumer(&consumer)?, id, answer);
    Ok(())
}
