//! The requests MCP clients make of the page: opening the browser, the code prompt, and the refresh records the page
//! keeps in its database. The page serves them through one long poll per document; with no page serving, a request
//! waits, and a page start drops what was pending.

use serde::Serialize;
use serde_json::value::RawValue;
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{oneshot, Notify};
use tokio::time::{timeout_at, Instant};
use uuid::Uuid;

/// Retired documents kept so that none of them takes a request again.
const MAX_RETIRED: usize = 64;
/// Requests that need no answer and that no page has taken yet. A request past this is dropped.
const MAX_UNANSWERED: usize = 4096;

#[derive(Clone)]
pub(crate) enum PageRequest {
    OpenUrl { url: String },
    Prompt { message: &'static str },
    /// The refresh record stored for `entry`, answered with its JSON or nothing.
    LoadRefresh { entry: String },
    /// `record` is a JSON object holding the fields the client defined.
    StoreRefresh { entry: String, record: String },
    /// `error` is `String(error)` as a JSON string.
    Unhandled { error: String },
}

impl PageRequest {
    fn answered(&self) -> bool { matches!(self, Self::Prompt { .. } | Self::LoadRefresh { .. }) }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum WireRequest {
    OpenUrl { id: u64, url: String },
    Prompt { id: u64, message: &'static str },
    LoadRefresh { id: u64, entry: String },
    StoreRefresh { id: u64, entry: String, record: Box<RawValue> },
    Unhandled { id: u64, error: Box<RawValue> },
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub(crate) enum PageBatch {
    Requests { requests: Vec<WireRequest>, through: u64 },
    Idle,
    Closed,
}

#[derive(Default)]
struct State {
    consumer: Option<Uuid>,
    retired: VecDeque<Uuid>,
    last_id: u64,
    queued: VecDeque<(u64, PageRequest)>,
    waiting: HashMap<u64, oneshot::Sender<Option<String>>>,
}

impl State {
    /// Whether `consumer` is the document the requests go to; a new document takes over from the one before it.
    fn accepts(&mut self, consumer: Uuid, changed: &Notify) -> bool {
        if self.consumer == Some(consumer) { return true; }
        if self.retired.contains(&consumer) { return false; }
        if let Some(previous) = self.consumer.take() {
            self.retire(previous);
            changed.notify_waiters();
        }
        self.consumer = Some(consumer);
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
        let (sender, receiver) = oneshot::channel();
        let mut state = self.state();
        let id = state.push(request);
        state.waiting.insert(id, sender);
        drop(state);
        self.changed.notify_waiters();
        receiver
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
                while state.queued.front().is_some_and(|(id, _)| *id <= after) { state.queued.pop_front(); }
                if !state.queued.is_empty() {
                    let requests = state.queued.iter().cloned().filter_map(|(id, request)| Some(match request {
                        PageRequest::OpenUrl { url } => WireRequest::OpenUrl { id, url },
                        PageRequest::Prompt { message } => WireRequest::Prompt { id, message },
                        PageRequest::LoadRefresh { entry } => WireRequest::LoadRefresh { id, entry },
                        PageRequest::StoreRefresh { entry, record } => WireRequest::StoreRefresh { id, entry, record: raw(record)? },
                        PageRequest::Unhandled { error } => WireRequest::Unhandled { id, error: raw(error)? },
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
        if !state.accepts(consumer, &self.changed) { return; }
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
        drop(state);
        self.changed.notify_waiters();
    }
}
