//! The native owner of remote MCP clients: one `risunest_services::mcp` client for each remote entry `initializeMCPs`
//! (`src/ts/process/mcp/mcp.ts`) selects, sending its requests with the native HTTP client. The page serves the browser,
//! the code prompt and the refresh records it stores (see [`page`]). A page start drops every client.

mod actor;
mod http;
mod page;
#[cfg(test)]
pub(crate) mod tests;

pub(crate) use actor::Reply;
use actor::{Actor, Msg, StartCall};
use http::Http;
use page::{PageBatch, PageQueue};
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
    task: tauri::async_runtime::JoinHandle<()>,
}

#[derive(Default)]
struct Registry {
    /// Every selected entry of any kind, in the order it was first selected.
    order: Vec<String>,
    /// The client each remote entry uses.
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
    limits: Limits,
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
        Self { registry: Arc::default(), page: Arc::default(), connect, limits }
    }

    fn registry(&self) -> MutexGuard<'_, Registry> { lock(&self.registry) }

    /// The client of `entry`: the one it has, else a new one for `url`. `None` where the native client declines the
    /// URL; the TypeScript client then serves the entry.
    pub(crate) async fn open(&self, entry: &str, url: &str) -> Option<u64> {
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
        registry.instances.insert(instance, Instance { entry: entry.to_owned(), inbox: sender, connected: false, task });
        Some(instance)
    }

    /// Only a call that never reached the client's inbox can safely be submitted again.
    async fn submit(&self, instance: u64, call: StartCall) -> Option<oneshot::Receiver<Reply>> {
        let inbox = self.registry().instances.get(&instance)?.inbox.clone();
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

    /// `checkHandshake()`. A client whose handshake fails is forgotten, as `initializeMCPs` drops that `MCPClient`.
    pub(crate) async fn connect(&self, instance: u64) -> Option<Reply> {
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

    /// `destroy()`: the client forgets its session and ends once its calls are done or none can be answered any more.
    pub(crate) fn close(&self, instance: u64) {
        let Some(closed) = forget(&mut self.registry(), instance) else { return };
        release(closed.inbox, true);
    }

    /// The order of the selected entries: each where it was first selected, an entry that left the selection dropped
    /// (with its client), and the call-only entries last.
    pub(crate) fn order(&self, selected: &[String], call_only: &[String]) -> Vec<String> {
        let mut registry = self.registry();
        registry.order.retain(|entry| selected.contains(entry));
        for entry in selected {
            if !registry.order.contains(entry) { registry.order.push(entry.clone()); }
        }
        let left: Vec<u64> = registry.live.iter().filter(|(entry, _)| !selected.contains(*entry)).map(|(_, &instance)| instance).collect();
        let closed: Vec<Instance> = left.into_iter().filter_map(|instance| forget(&mut registry, instance)).collect();
        let (mut ordered, last): (Vec<String>, Vec<String>) = registry.order.iter().cloned().partition(|entry| !call_only.contains(entry));
        drop(registry);
        for instance in closed { release(instance.inbox, true); }
        ordered.extend(last);
        ordered
    }

    /// A page start: every client is dropped with its requests, and every request to the page with it.
    pub(crate) fn reset(&self) {
        let instances: Vec<Instance> = {
            let mut registry = self.registry();
            registry.order.clear();
            registry.live.clear();
            registry.instances.drain().map(|(_, instance)| instance).collect()
        };
        self.page.reset();
        for instance in instances { instance.task.abort(); }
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
        self.start(instance, StartCall::ListTools).await
    }

    /// `callTool(name, arguments)` on the connected client of `entry`, `arguments` as JSON and `None` for `undefined`.
    pub(crate) async fn entry_call(&self, entry: &str, name: &str, arguments: Option<&RawValue>) -> Option<Reply> {
        let instance = self.connected(entry)?;
        let call = serde_json::to_string(&ToolCall { name, arguments }).ok()?;
        self.call_tool(instance, call).await
    }
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub(crate) enum Opened {
    Opened { instance: u64 },
    Declined,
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
pub(crate) async fn native_mcp_open(owner: State<'_, McpOwner>, entry: String, url: String) -> Result<Opened, String> {
    Ok(match Box::pin(owner.open(&entry, &url)).await {
        Some(instance) => Opened::Opened { instance },
        None => Opened::Declined,
    })
}

#[tauri::command]
pub(crate) async fn native_mcp_connect(owner: State<'_, McpOwner>, instance: u64) -> Result<CallReply, String> {
    Ok(Box::pin(owner.connect(instance)).await.into())
}

#[tauri::command]
pub(crate) async fn native_mcp_list_tools(owner: State<'_, McpOwner>, instance: u64) -> Result<CallReply, String> {
    Ok(Box::pin(owner.list_tools(instance)).await.into())
}

#[tauri::command]
pub(crate) async fn native_mcp_call_tool(owner: State<'_, McpOwner>, instance: u64, call: String) -> Result<CallReply, String> {
    Ok(Box::pin(owner.page_call(instance, call)).await)
}

#[tauri::command]
pub(crate) fn native_mcp_close(owner: State<'_, McpOwner>, instance: u64) { owner.close(instance); }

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
