//! One native MCP client per selected remote or desktop stdio entry. The page serves the browser, prompts,
//! device approvals and refresh records (see [`page`]). A page start drops every client.

mod actor;
mod http;
mod page;
#[cfg(desktop)]
mod stdio;
#[cfg(test)]
pub(crate) mod tests;

pub(crate) use actor::Reply;
use actor::{Actor, Msg, StartCall};
use http::Http;
use page::PageBatch;
pub(crate) use page::{PageQueue, PageRequest};
use crate::native_services::http::NativeHttp;
use risunest_services::tools::{Builtin, Server};
use risunest_ir::{rng::OsEntropy, Budget, Limits, Text};
use risunest_services::mcp::Client;
use serde::Serialize;
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tauri::State;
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
    waiters: Vec<StdioWaiter>,
}

#[cfg(desktop)]
struct StdioWaiter {
    reply: oneshot::Sender<Opened>,
    cancel: Option<Arc<AtomicBool>>,
}

#[cfg(desktop)]
impl StdioWaiter {
    fn active(&self) -> bool {
        !self.reply.is_closed() && self.cancel.as_ref().is_none_or(|flag| !flag.load(std::sync::atomic::Ordering::Acquire))
    }
}

pub(crate) type GoogleClient = Arc<tokio::sync::Mutex<Option<Server>>>;

#[derive(Default)]
struct Registry {
    google: Option<GoogleClient>,
    /// Every selected entry of any kind, in the order it was first selected.
    order: Vec<String>,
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
            if inbox.send(Msg::Start { call: StartCall::Close, login: true, reply }).await.is_err() { return; }
        }
        let _ = inbox.send(Msg::Detach).await;
    });
}

type Connector = dyn Fn() -> Result<Http, String> + Send + Sync;

/// A remote entry and the URL its client connects to.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct RemoteEntry {
    pub(crate) entry: String,
    pub(crate) url: String,
}

#[derive(Clone)]
pub(crate) struct McpOwner {
    registry: Arc<Mutex<Registry>>,
    page: Arc<PageQueue>,
    connect: Arc<Connector>,
    #[cfg(desktop)]
    launch: Arc<stdio::Launcher>,
    pub(crate) google_http: NativeHttp,
    limits: Limits,
    login: bool,
}

impl Default for McpOwner {
    fn default() -> Self { Self::with_connector(Arc::new(Http::product), LIMITS) }
}

#[derive(Serialize)]
#[cfg_attr(not(test), allow(dead_code))]
struct ToolCall<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    arguments: Option<&'a RawValue>,
}

impl McpOwner {
    fn with_connector(connect: Arc<Connector>, limits: Limits) -> Self {
        Self {
            registry: Arc::default(), page: Arc::default(), connect, limits, login: true,
            google_http: NativeHttp::default(),
            #[cfg(desktop)]
            launch: Arc::new(stdio::spawn),
        }
    }

    /// The same clients for calls that never open a sign-in: a server that wants one is left without a client.
    pub(crate) fn without_login(&self) -> Self { Self { login: false, ..self.clone() } }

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
        owner
    }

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
        let actor = Actor::new(client, budget, entry.to_owned(), inbox, sender.downgrade(), Arc::new(http), self.page.clone(), on_exit);
        let task = tauri::async_runtime::spawn(actor.run());
        registry.live.insert(entry.to_owned(), instance);
        registry.instances.insert(instance, Instance {
            entry: entry.to_owned(), inbox: sender, connected: false, task,
            #[cfg(desktop)]
            process: None,
            #[cfg(desktop)]
            handshake: None,
        });
        Some(instance)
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
        inbox.send(Msg::Start { call, login: self.login, reply }).await.ok()?;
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

    /// `checkHandshake()`. A client whose handshake fails is forgotten, as `initializeMCPs` drops that `MCPClient`.
    pub(crate) async fn connect(&self, instance: u64) -> Option<Reply> {
        #[cfg(desktop)]
        if let Some(handshake) = self.registry().instances.get(&instance)?.handshake.clone() { return Some(handshake); }
        let reply = self.start(instance, StartCall::Connect).await;
        if let Some(reply) = &reply {
            let mut registry = self.registry();
            if matches!(reply, Reply::Returned { .. }) {
                if let Some(connected) = registry.instances.get_mut(&instance) { connected.connected = true; }
            } else if let Some(failed) = forget(&mut registry, instance) {
                drop(registry);
                release(failed.inbox, false);
            }
        }
        reply
    }

    /// `getToolList()` of `instance`.
    pub(crate) async fn list_tools(&self, instance: u64) -> Option<Reply> { self.start(instance, StartCall::ListTools).await }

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
        registry.order.retain(|selected| selected != entry);
        let instance = if let Some(pending) = registry.starting.remove(entry) {
            self.page.cancel_approval(pending.approval);
            pending.instance
        } else if let Some(&instance) = registry.live.get(entry) {
            instance
        } else { return };
        if let Some(closed) = forget(&mut registry, instance) { closed.close(); }
    }

    /// The order of the selected entries: each where it was first selected, an entry that left the selection dropped
    /// (with its client), and the call-only entries last.
    pub(crate) fn order(&self, selected: &[String], call_only: &[String]) -> Vec<String> {
        let mut registry = self.registry();
        if !selected.iter().any(|entry| entry == Builtin::GoogleSearch.url()) { registry.google = None; }
        registry.order.retain(|entry| selected.contains(entry));
        for entry in selected {
            if !registry.order.contains(entry) { registry.order.push(entry.clone()); }
        }
        #[cfg(desktop)]
        registry.starting.retain(|entry, pending| {
            if !selected.contains(entry) {
                self.page.cancel_approval(pending.approval);
                return false;
            }
            true
        });
        let left: Vec<u64> = registry.instances.iter().filter(|(_, client)| !selected.contains(&client.entry))
            .map(|(&instance, _)| instance).collect();
        for instance in left {
            if let Some(closed) = forget(&mut registry, instance) { closed.close(); }
        }
        let (mut ordered, last): (Vec<String>, Vec<String>) = registry.order.iter().cloned().partition(|entry| !call_only.contains(entry));
        drop(registry);
        ordered.extend(last);
        ordered
    }

    /// A page start: every client is dropped with its requests, and every request to the page with it.
    pub(crate) fn reset(&self) {
        let mut registry = self.registry();
        registry.google = None;
        registry.order.clear();
        registry.live.clear();
        #[cfg(desktop)]
        registry.starting.clear();
        self.page.reset();
        for (_, instance) in registry.instances.drain() { instance.task.abort(); }
    }
}

impl Instance {
    fn close(self) {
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
    pub(crate) async fn ensure_stdio(&self, entry: &str, cancel: Arc<AtomicBool>) -> Result<bool, &'static str> {
        match Box::pin(self.wait_stdio(entry, None, Some(cancel))).await {
            Opened::Opened { .. } => Ok(true),
            #[cfg(desktop)]
            Opened::Denied => Ok(false),
            Opened::Failed { message } => Err(message),
            Opened::Declined => Err(STDIO_FAILED),
        }
    }

    async fn open_stdio(&self, entry: &str, consumer: Option<Uuid>) -> Opened {
        self.wait_stdio(entry, consumer, None).await
    }

    #[cfg(mobile)]
    async fn wait_stdio(&self, _entry: &str, _consumer: Option<Uuid>, _cancel: Option<Arc<AtomicBool>>) -> Opened {
        Opened::Failed { message: STDIO_FAILED }
    }

    /// A page may have waited on another client while Send deselected this entry.
    #[cfg(desktop)]
    async fn wait_stdio(&self, entry: &str, consumer: Option<Uuid>, cancel: Option<Arc<AtomicBool>>) -> Opened {
        let failed = Opened::Failed { message: STDIO_FAILED };
        let Some(config) = stdio_config(entry) else {
            return Opened::Failed { message: "Failed to initialize stdio MCP: Error: Invalid MCP command or arguments" };
        };
        let (reply, result) = oneshot::channel();
        let waiter = StdioWaiter { reply, cancel };
        let (instance, start) = {
            let mut registry = self.registry();
            if !waiter.active() || consumer.is_some_and(|consumer| !self.page.current(consumer)) { return failed; }
            if !registry.order.iter().any(|key| key == entry) { return failed; }
            if let Some(&instance) = registry.live.get(entry) { return Opened::Opened { instance }; }
            self.prune_stdio_waiters(&mut registry, entry);
            if let Some(pending) = registry.starting.get_mut(entry) {
                pending.waiters.push(waiter);
                (pending.instance, None)
            } else {
                let Some((approval, answer)) = self.page.approve(entry, consumer) else { return failed };
                registry.last_instance += 1;
                let instance = registry.last_instance;
                registry.starting.insert(entry.to_owned(), Pending { instance, approval, waiters: vec![waiter] });
                (instance, Some(answer))
            }
        };
        let mut wait = StdioWait { owner: self, entry, result };
        if let Some(answer) = start {
            // The first waiter can leave while a page or another Send still needs this registration.
            let (owner, entry) = (self.clone(), entry.to_owned());
            tauri::async_runtime::spawn(async move {
                let mut registration = Registration { owner: &owner, entry: &entry, instance, result: None };
                registration.result = Some(registration.initialize(config, answer).await);
            });
        }
        (&mut wait.result).await.unwrap_or(failed)
    }

    #[cfg(desktop)]
    fn prune_stdio_waiters(&self, registry: &mut Registry, entry: &str) {
        let Some(pending) = registry.starting.get_mut(entry) else { return };
        pending.waiters.retain(StdioWaiter::active);
        if !pending.waiters.is_empty() { return; }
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
        sender.try_send(Msg::Start { call: StartCall::Connect, login: true, reply }).map_err(|_| STDIO_FAILED)?;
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
        let stop = process.stop_handle();
        let exit = Arc::downgrade(&self.registry);
        let on_exit = Box::new(move || {
            if let Some(registry) = exit.upgrade() { forget(&mut lock(&registry), instance); }
        });
        let actor = Actor::new(client, budget, String::new(), inbox, sender.downgrade(), Arc::new(Err(String::new())),
            self.page.clone(), on_exit).with_stdio(process);
        let task = tauri::async_runtime::spawn(actor.run());
        registry.instances.insert(instance, Instance {
            entry, inbox: sender, connected: false, task, process: Some(stop), handshake: None,
        });
        Ok(answer)
    }
}

#[cfg(desktop)]
struct StdioWait<'a> {
    owner: &'a McpOwner,
    entry: &'a str,
    result: oneshot::Receiver<Opened>,
}

#[cfg(desktop)]
impl Drop for StdioWait<'_> {
    fn drop(&mut self) {
        self.result.close();
        self.owner.prune_stdio_waiters(&mut self.owner.registry(), self.entry);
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
            reply = handshake => reply.map_err(|_| STDIO_FAILED)?,
        };
        match reply {
            Reply::Returned { .. } => Ok(Some(reply)),
            Reply::Threw { error, .. } => Err(match error.as_str() {
                r#""Error: Failed to initialize stdio MCP: Error: MCP did not respond""# => "Failed to initialize stdio MCP: Error: MCP did not respond",
                r#""Error: Failed to initialize stdio MCP: Error: MCP write failed""# => "Failed to initialize stdio MCP: Error: MCP write failed",
                _ => "Failed to initialize stdio MCP: MCP Handshake Failed",
            }),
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
                if !pending.waiters.iter().any(StdioWaiter::active) { return None; }
                let client = registry.instances.get_mut(&self.instance)?;
                client.connected = true;
                client.handshake = Some(handshake);
                registry.live.insert(self.entry.to_owned(), self.instance);
                Some(Opened::Opened { instance: self.instance })
            }).flatten().unwrap_or(Opened::Failed { message: STDIO_FAILED }),
            Ok(None) => Opened::Denied,
            Err(message) => Opened::Failed { message },
        };
        self.owner.page.cancel_approval(pending.approval);
        if !matches!(result, Opened::Opened { .. }) {
            if let Some(client) = forget(&mut registry, self.instance) { client.task.abort(); }
        }
        drop(registry);
        for waiter in pending.waiters {
            if waiter.active() { let _ = waiter.reply.send(result); }
        }
    }
}

/// The interface of the native Send loop, which keys clients by entry.
#[cfg_attr(not(test), allow(dead_code))]
impl McpOwner {
    /// The client of `entry` whose handshake succeeded.
    pub(crate) fn connected(&self, entry: &str) -> Option<u64> {
        let registry = self.registry();
        let instance = *registry.live.get(entry)?;
        registry.instances.get(&instance).filter(|found| found.connected).map(|_| instance)
    }

    /// The remote entries of a Send: each entry without a connected client gets one, as `initializeMCPs` creates an
    /// `MCPClient`; a failed handshake is logged and leaves the entry without one. Returns the entries the native client
    /// declines, which only the TypeScript client serves.
    pub(crate) async fn ensure(&self, entries: &[RemoteEntry]) -> Vec<String> {
        let mut declined = Vec::new();
        for RemoteEntry { entry, url } in entries {
            if self.connected(entry).is_some() { continue; }
            let Some(instance) = Box::pin(self.open(entry, url)).await else {
                declined.push(entry.clone());
                continue;
            };
            let failure = match Box::pin(self.connect(instance)).await {
                Some(Reply::Returned { .. }) => continue,
                Some(Reply::Threw { error, .. }) => serde_json::from_str::<String>(&error).unwrap_or(error),
                Some(Reply::Failed { message }) => format!("Error: {message}"),
                None => "Error: MCP client stopped".to_owned(),
            };
            crate::nlog!("error", "MCP: Failed to initialize MCP: {failure}");
        }
        declined
    }

    /// `getToolList()` of the connected client of `entry`; `None` where the entry has none.
    pub(crate) async fn entry_tools(&self, entry: &str) -> Option<Reply> {
        let instance = self.connected(entry)?;
        let reply = self.start(instance, StartCall::ListTools).await?;
        // The next call opens a client that can sign in.
        if reply.login_required() { forget(&mut self.registry(), instance); }
        Some(reply)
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
pub(crate) async fn native_mcp_open(owner: State<'_, McpOwner>, entry: String, url: String, consumer: Option<String>) -> Result<Opened, String> {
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
pub(crate) async fn native_mcp_connect(owner: State<'_, McpOwner>, instance: u64) -> Result<CallReply, String> {
    if !owner.registry().instances.contains_key(&instance) { return Ok(CallReply::NotStarted); }
    Ok(Box::pin(owner.connect(instance)).await.into())
}

#[tauri::command]
pub(crate) async fn native_mcp_list_tools(owner: State<'_, McpOwner>, instance: u64) -> Result<CallReply, String> {
    if !owner.registry().instances.contains_key(&instance) { return Ok(CallReply::NotStarted); }
    Ok(Box::pin(owner.list_tools(instance)).await.into())
}

#[tauri::command]
pub(crate) async fn native_mcp_call_tool(owner: State<'_, McpOwner>, instance: u64, call: String) -> Result<CallReply, String> {
    Ok(Box::pin(owner.page_call(instance, call)).await)
}

#[tauri::command]
pub(crate) fn native_mcp_close(owner: State<'_, McpOwner>, instance: Option<u64>, entry: Option<String>) {
    match (instance, entry) {
        (Some(instance), None) => owner.close(instance),
        #[cfg(desktop)]
        (None, Some(entry)) => owner.close_stdio(&entry),
        _ => {}
    }
}

#[tauri::command]
pub(crate) fn native_mcp_order(owner: State<'_, McpOwner>, selected: Vec<String>, call_only: Vec<String>) -> Vec<String> {
    owner.order(&selected, &call_only)
}

#[tauri::command]
pub(crate) async fn native_mcp_page_next(owner: State<'_, McpOwner>, consumer: String, after: u64, wait_ms: u64) -> Result<PageBatch, String> {
    let consumer = self::consumer(&consumer)?;
    Ok(Box::pin(owner.page.next(consumer, after, Duration::from_millis(wait_ms).min(MAX_PAGE_WAIT))).await)
}

#[tauri::command]
pub(crate) fn native_mcp_page_answer(owner: State<'_, McpOwner>, consumer: String, id: u64, answer: Option<String>) -> Result<(), String> {
    owner.page.answer(self::consumer(&consumer)?, id, answer);
    Ok(())
}
