//! The requests native code makes of the page: opening the browser, the code prompt and the refresh records of an MCP
//! client, the notice of servers a message goes without, and the Hugging Face models that run in the page. The page
//! serves them through one long poll per document; with no page serving, a request waits, and a page start drops what
//! was pending.

use serde::Serialize;
use serde_json::value::RawValue;
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
#[cfg(desktop)]
use tokio::sync::watch;
use tokio::sync::{oneshot, Notify};
use tokio::time::{timeout_at, Instant};
use uuid::Uuid;

/// Retired documents kept so that none of them takes a request again.
const MAX_RETIRED: usize = 64;
/// Requests that need no answer and that no page has taken yet. A request past this is dropped.
const MAX_UNANSWERED: usize = 4096;

/// An entry whose tools a message goes without.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Outage {
    pub(crate) entry: String,
    /// `String(error)` of why.
    pub(crate) error: String,
    /// How long messages go without it from now on.
    pub(crate) retry_ms: u64,
}

#[derive(Clone)]
pub(crate) enum PageRequest {
    #[cfg(desktop)]
    ApproveStdio { entry: String },
    OpenUrl { url: String },
    /// `default` is the text the prompt is filled with.
    Prompt { message: &'static str, default: Option<&'static str> },
    /// One snapshot of the key, engine ID and address. All are written together after every prompt succeeds.
    LoadGoogleSearch,
    StoreGoogleSearch { load_id: u64, key: String, engine: String, base: String },
    /// The refresh record stored for `entry`, answered with its JSON or nothing.
    LoadRefresh { entry: String },
    /// `record` is a JSON object holding the fields the client defined.
    StoreRefresh { entry: String, record: String },
    Outages { failed: Vec<Outage>, working: Vec<String> },
    /// The token ids of `text`, a JSON string, from the tokenizer of the Hugging Face repository `model`.
    TokenizeLocal { model: String, text: String },
    /// The text the Hugging Face model `model` adds to `prompt`, a JSON string, with the settings object `config`.
    GenerateLocal { model: String, prompt: String, config: String },
}

impl PageRequest {
    fn answered(&self) -> bool {
        match self {
            #[cfg(desktop)]
            Self::ApproveStdio { .. } => true,
            Self::Prompt { .. } | Self::LoadRefresh { .. } => true,
            Self::LoadGoogleSearch | Self::StoreGoogleSearch { .. } => true,
            Self::TokenizeLocal { .. } | Self::GenerateLocal { .. } => true,
            _ => false,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum WireRequest {
    #[cfg(desktop)]
    ApproveStdio { id: u64, entry: String },
    OpenUrl { id: u64, url: String },
    Prompt { id: u64, message: &'static str, #[serde(skip_serializing_if = "Option::is_none")] default: Option<&'static str> },
    LoadGoogleSearch { id: u64 },
    StoreGoogleSearch { id: u64, #[serde(rename = "loadId")] load_id: u64, key: Box<RawValue>, engine: Box<RawValue>, base: Box<RawValue> },
    LoadRefresh { id: u64, entry: String },
    StoreRefresh { id: u64, entry: String, record: Box<RawValue> },
    Outages { id: u64, failed: Vec<Outage>, working: Vec<String> },
    TokenizeLocal { id: u64, model: String, text: Box<RawValue> },
    GenerateLocal { id: u64, model: String, prompt: Box<RawValue>, config: Box<RawValue> },
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub(crate) enum PageBatch {
    Requests { requests: Vec<WireRequest>, through: u64 },
    Idle,
    Closed,
}

/// Unlike an OAuth answer, permission to launch expires if the serving document changes during startup.
#[cfg(desktop)]
struct Approval {
    delivered: bool,
    answer: watch::Sender<Option<bool>>,
}

#[derive(Default)]
struct State {
    consumer: Option<Uuid>,
    retired: VecDeque<Uuid>,
    last_id: u64,
    queued: VecDeque<(u64, PageRequest)>,
    waiting: HashMap<u64, oneshot::Sender<Option<String>>>,
    #[cfg(desktop)]
    approvals: HashMap<u64, Approval>,
}

impl State {
    /// Whether `consumer` is the document the requests go to; a new document takes over from the one before it.
    fn accepts(&mut self, consumer: Uuid, changed: &Notify) -> bool {
        if self.consumer == Some(consumer) { return true; }
        if self.retired.contains(&consumer) { return false; }
        if let Some(previous) = self.consumer.take() {
            self.retire(previous);
            #[cfg(desktop)]
            {
                self.approvals.clear();
                self.queued.retain(|(_, request)| !matches!(request, PageRequest::ApproveStdio { .. }));
            }
        }
        self.consumer = Some(consumer);
        changed.notify_waiters();
        true
    }

    fn retire(&mut self, consumer: Uuid) {
        if self.retired.len() == MAX_RETIRED { self.retired.pop_front(); }
        self.retired.push_back(consumer);
    }

    fn push(&mut self, request: PageRequest) -> u64 {
        self.last_id += 1;
        self.queued.push_back((self.last_id, request));
        self.last_id
    }
}

#[derive(Default)]
pub(crate) struct PageQueue {
    state: Mutex<State>,
    changed: Notify,
}

fn raw(json: String) -> Option<Box<RawValue>> { RawValue::from_string(json).ok() }

impl PageQueue {
    fn state(&self) -> MutexGuard<'_, State> { self.state.lock().unwrap_or_else(PoisonError::into_inner) }

    /// Queues a request that needs no answer.
    pub(crate) fn post(&self, request: PageRequest) {
        let mut state = self.state();
        if state.queued.iter().filter(|(_, queued)| !queued.answered()).count() >= MAX_UNANSWERED { return; }
        state.push(request);
        drop(state);
        self.changed.notify_waiters();
    }

    /// Queues a request and returns where its answer arrives. A page start drops the sender.
    pub(crate) fn ask(&self, request: PageRequest) -> oneshot::Receiver<Option<String>> {
        self.ask_identified(request).1
    }

    pub(super) fn ask_identified(&self, request: PageRequest) -> (u64, oneshot::Receiver<Option<String>>) {
        let (sender, receiver) = oneshot::channel();
        let mut state = self.state();
        let id = state.push(request);
        state.waiting.insert(id, sender);
        drop(state);
        self.changed.notify_waiters();
        (id, receiver)
    }

    /// Asks the page that serves requests and waits for its answer. `None` where no page serves within `start`, or where
    /// the page has nothing to give or is gone. Dropping the future withdraws the request.
    pub(crate) async fn ask_serving(&self, request: PageRequest, start: Duration) -> Option<String> {
        struct Withdraw<'a>(&'a PageQueue, u64);
        impl Drop for Withdraw<'_> {
            fn drop(&mut self) {
                let mut state = self.0.state();
                state.waiting.remove(&self.1);
                state.queued.retain(|(id, _)| *id != self.1);
            }
        }
        let deadline = Instant::now() + start;
        loop {
            let ready = self.changed.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            if self.state().consumer.is_some() { break; }
            timeout_at(deadline, ready).await.ok()?;
        }
        let (id, answer) = self.ask_identified(request);
        let _withdraw = Withdraw(self, id);
        answer.await.ok().flatten()
    }

    /// A page may begin opening a client before its first long poll reaches the owner.
    #[cfg(desktop)]
    pub(super) fn current(&self, consumer: Uuid) -> bool {
        let mut state = self.state();
        state.consumer.is_none_or(|active| active == consumer) && state.accepts(consumer, &self.changed)
    }

    #[cfg(desktop)]
    pub(super) fn approve(&self, entry: &str, consumer: Option<Uuid>) -> Option<(u64, watch::Receiver<Option<bool>>)> {
        let mut state = self.state();
        if consumer.is_some() && consumer != state.consumer { return None; }
        let (answer, receiver) = watch::channel(None);
        let id = state.push(PageRequest::ApproveStdio { entry: entry.to_owned() });
        state.approvals.insert(id, Approval { delivered: false, answer });
        drop(state);
        self.changed.notify_waiters();
        Some((id, receiver))
    }

    #[cfg(desktop)]
    pub(super) fn cancel_approval(&self, id: u64) {
        let mut state = self.state();
        state.approvals.remove(&id);
        state.queued.retain(|(queued, _)| *queued != id);
    }

    /// Keep the authorization valid at the instant the process starts.
    #[cfg(desktop)]
    pub(super) fn approved<T>(&self, id: u64, launch: impl FnOnce() -> T) -> Option<T> {
        let state = self.state();
        let approval = state.approvals.get(&id)?;
        if *approval.answer.borrow() != Some(true) { return None; }
        Some(launch())
    }

    /// Keep the batch until the page's next poll acknowledges receipt, independently of any pending answers.
    pub(crate) async fn next(&self, consumer: Uuid, after: u64, wait: Duration) -> PageBatch {
        let deadline = Instant::now() + wait;
        loop {
            let ready = self.changed.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            {
                let mut state = self.state();
                if !state.accepts(consumer, &self.changed) { return PageBatch::Closed; }
                while let Some((id, _)) = state.queued.front() {
                    if *id > after { break; }
                    #[cfg(desktop)]
                    if state.approvals.get(id).is_some_and(|approval| !approval.delivered) { break; }
                    state.queued.pop_front();
                }
                if !state.queued.is_empty() {
                    #[cfg(desktop)]
                    for approval in state.approvals.values_mut() { approval.delivered = true; }
                    let requests = state.queued.iter().cloned().filter_map(|(id, request)| Some(match request {
                        #[cfg(desktop)]
                        PageRequest::ApproveStdio { entry } => WireRequest::ApproveStdio { id, entry },
                        PageRequest::OpenUrl { url } => WireRequest::OpenUrl { id, url },
                        PageRequest::Prompt { message, default } => WireRequest::Prompt { id, message, default },
                        PageRequest::LoadGoogleSearch => WireRequest::LoadGoogleSearch { id },
                        PageRequest::StoreGoogleSearch { load_id, key, engine, base } => WireRequest::StoreGoogleSearch {
                            id, load_id, key: raw(key)?, engine: raw(engine)?, base: raw(base)?,
                        },
                        PageRequest::LoadRefresh { entry } => WireRequest::LoadRefresh { id, entry },
                        PageRequest::StoreRefresh { entry, record } => WireRequest::StoreRefresh { id, entry, record: raw(record)? },
                        PageRequest::Outages { failed, working } => WireRequest::Outages { id, failed, working },
                        PageRequest::TokenizeLocal { model, text } => WireRequest::TokenizeLocal { id, model, text: raw(text)? },
                        PageRequest::GenerateLocal { model, prompt, config } => WireRequest::GenerateLocal {
                            id, model, prompt: raw(prompt)?, config: raw(config)?,
                        },
                    })).collect();
                    return PageBatch::Requests { requests, through: state.last_id };
                }
            }
            if wait.is_zero() || timeout_at(deadline, ready).await.is_err() { return PageBatch::Idle; }
        }
    }

    /// The page's answer to request `id`; `None` where the page had nothing to give.
    pub(crate) fn answer(&self, consumer: Uuid, id: u64, answer: Option<String>) {
        let mut state = self.state();
        if state.consumer != Some(consumer) { return; }
        #[cfg(desktop)]
        if let Some(approval) = state.approvals.get(&id) {
            if !approval.delivered || approval.answer.borrow().is_some() { return; }
            match answer.as_deref() {
                Some("true") => { approval.answer.send_replace(Some(true)); }
                Some("false") => { approval.answer.send_replace(Some(false)); }
                _ => { state.approvals.remove(&id); }
            }
            state.queued.retain(|(queued, _)| *queued != id);
            return;
        }
        if let Some(sender) = state.waiting.remove(&id) { let _ = sender.send(answer); }
    }

    /// Waits until `count` requests wait for a page to take them.
    #[cfg(test)]
    pub(crate) async fn until_queued(&self, count: usize) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.state().queued.len() >= count { return; }
            changed.await;
        }
    }

    /// A page start: the current document is retired, and every request it did not answer is dropped.
    pub(crate) fn reset(&self) {
        let mut state = self.state();
        if let Some(consumer) = state.consumer.take() { state.retire(consumer); }
        state.queued.clear();
        state.waiting.clear();
        #[cfg(desktop)]
        state.approvals.clear();
        drop(state);
        self.changed.notify_waiters();
    }
}
