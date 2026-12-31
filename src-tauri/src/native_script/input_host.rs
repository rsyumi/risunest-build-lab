//! The `handlers` call of `native_script_input`: after the stage's declines it runs the `editinput` plugin handlers
//! of the WebView that started the submit as one `script` host call, through a port keyed by the call's request id.
//! The WebView serves the port with `native_script_input_host_exchange`. A new document loses the call.

use super::input::{failed, input_in, InputReply, InputRequest};
use crate::native_generation::commands::MAX_STATUS_WAIT_MS;
use crate::native_generation::host_port::{HostAnswer, HostAnswerPart, HostCall, HostExchange, HostPort};
use crate::native_generation::ollama_decode::Cancellation;
use crate::native_generation::prepare::PREPARATION_LIMITS;
use crate::persistent_store::script_access::error;
use crate::persistent_store::{PersistentStoreState, StoreError, StoreResult};
use risunest_ir::clock::System;
use risunest_ir::rng::OsEntropy;
use risunest_ir::{Budget, Text, Value};
use risunest_sync_wire::stamp::DecimalU64;
use serde::Deserialize;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;
use tauri::{AppHandle, Manager};
use uuid::Uuid;

/// The operations an exchange can still find.
const RETAINED: usize = 32;
/// TypeScript's text for a plugin whose document is gone.
const PLUGIN_LOST: &str = "Plugin sandbox terminated";

struct Operation {
    port: Arc<HostPort>,
    cancel: Cancellation,
    /// The document that serves the call: the first to exchange.
    consumer: Mutex<Option<Uuid>>,
    started: AtomicBool,
}

#[derive(Default)]
pub(crate) struct Operations { entries: HashMap<String, Arc<Operation>>, order: VecDeque<String> }

impl Operations {
    fn find(&mut self, id: &str) -> Arc<Operation> {
        if let Some(operation) = self.entries.get(id) { return Arc::clone(operation); }
        let operation = Arc::new(Operation { port: Arc::default(), cancel: Cancellation::new(), consumer: Mutex::new(None),
            started: AtomicBool::new(false) });
        self.entries.insert(id.to_owned(), Arc::clone(&operation));
        self.order.push_back(id.to_owned());
        while self.order.len() > RETAINED {
            let Some(oldest) = self.order.pop_front() else { break };
            if let Some(evicted) = self.entries.remove(&oldest) { evicted.port.close(); }
        }
        operation
    }

    /// Closes every port: their calls end lost.
    pub(crate) fn reset(&mut self) {
        for (_, operation) in self.entries.drain() { operation.port.close(); }
        self.order.clear();
    }
}

fn lock(operations: &Mutex<Operations>) -> MutexGuard<'_, Operations> { operations.lock().unwrap_or_else(PoisonError::into_inner) }

pub(crate) fn shared() -> &'static Mutex<Operations> {
    static OPERATIONS: OnceLock<Mutex<Operations>> = OnceLock::new();
    OPERATIONS.get_or_init(Default::default)
}

/// Ends the calls of the outgoing document when the main document starts.
pub(crate) fn reset() { lock(shared()).reset(); }

// Closes the port when the call ends, so a later exchange of its document finds it closed.
pub(crate) struct Finish(Arc<Operation>);

impl Finish {
    pub(crate) fn port(&self) -> Arc<HostPort> { self.0.port.clone() }
}
impl Drop for Finish { fn drop(&mut self) { self.0.port.close(); } }

fn lossy(text: &Text) -> String { String::from_utf16_lossy(&text.units().collect::<Vec<_>>()) }

/// Runs the handlers on `text` through `port`: `chained` with the text they returned, or how the submit ends.
pub(crate) async fn chain(port: &HostPort, cancel: &Cancellation, text: String) -> InputReply {
    // A Stop before the call is offered also fails the budget's charges.
    let stopped_or = |name: &'static str| if cancel.is_cancelled() { InputReply::Cancelled { emotions: Vec::new() } } else { failed(name) };
    let Ok(budget) = Budget::new(PREPARATION_LIMITS, cancel.flag()) else { return stopped_or("plugin-limit") };
    let call = match (Text::from_str("editinput", &budget), Text::from_str(&text, &budget)) {
        (Ok(mode), Ok(text)) => HostCall::Script { mode, text },
        _ => return stopped_or("plugin-limit"),
    };
    match port.call(call, cancel, &budget).await {
        // `processScriptFull` keeps the text for a nullish result.
        HostAnswer::Unchanged | HostAnswer::Value(Value::Null | Value::Undefined) => InputReply::Chained { text },
        HostAnswer::Value(Value::Text(result)) => InputReply::Chained { text: lossy(&result) },
        HostAnswer::Value(_) => failed("invalid.plugin-hook-result"),
        HostAnswer::Failed { message } => InputReply::Failed { name: "plugin".into(), message: Some(lossy(&message)), lua: Default::default() },
        HostAnswer::Fallback { .. } | HostAnswer::Invalid => failed("plugin-result"),
        HostAnswer::Limit | HostAnswer::RequestLimit => failed("plugin-limit"),
        HostAnswer::Lost => InputReply::Failed { name: "plugin-lost".into(), message: Some(PLUGIN_LOST.into()), lua: Default::default() },
        HostAnswer::Cancelled => InputReply::Cancelled { emotions: Vec::new() },
    }
}

pub(crate) fn begin(operations: &Mutex<Operations>, id: &str) -> StoreResult<Finish> {
    let operation = lock(operations).find(id);
    if operation.started.swap(true, Ordering::AcqRel) { return Err(error("request-id-integrity")); }
    Ok(Finish(operation))
}

/// The port of another operation of the WebView, which serves it as it serves a `handlers` call.
pub(crate) fn open(id: &str) -> StoreResult<Finish> { begin(shared(), id) }

/// The `handlers` call over `operations`: `admit` checks the current target, then the handlers run once.
pub(super) async fn handlers<A: Future<Output = StoreResult<InputReply>>>(operations: &Mutex<Operations>, id: &str, admit: impl FnOnce() -> A)
    -> StoreResult<InputReply> {
    let finish = begin(operations, id)?;
    let operation = &finish.0;
    let text = match admit().await? {
        InputReply::Chained { text } => text,
        reply => return Ok(reply),
    };
    Ok(chain(&operation.port, &operation.cancel, text).await)
}

/// `native_script_input` in the `handlers` phase. The store and the renderer permit are released before the handlers
/// run, so a handler that writes does not wait for this call.
pub(crate) async fn run(app: AppHandle, request: InputRequest) -> StoreResult<InputReply> {
    let id = request.request_id.clone();
    handlers(shared(), &id, || async move {
        let permit = app.state::<PersistentStoreState>().admit_renderer_operation()?;
        tauri::async_runtime::spawn_blocking(move || {
            let state = app.state::<PersistentStoreState>();
            let mut store = state.open_admitted_native_job_store(&permit)?;
            store.waiting_for_admission(|store| input_in(store, &request, OsEntropy, Arc::new(System), &mut String::new,
                Arc::new(AtomicBool::new(false))))
        }).await.unwrap_or_else(|_| Err(StoreError::Store { message: "native script input worker stopped".to_owned() }))
    }).await
}

/// How the WebView ends a handlers call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum HostEnd {
    /// Stop: the call ends cancelled unless a handler has received it, which then runs to its answer.
    Withdraw,
    /// The WebView can no longer serve the call: it ends lost.
    Close,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn exchange(operations: &Mutex<Operations>, operation: &str, consumer: &str, serve: bool, holding: Option<DecimalU64>,
    answer: Option<HostAnswerPart>, wait_ms: Option<u64>, end: Option<HostEnd>) -> StoreResult<HostExchange> {
    let consumer = Uuid::parse_str(consumer).ok().filter(|_| consumer.len() == 36).ok_or_else(|| error("host-consumer"))?;
    let operation = lock(operations).find(operation);
    {
        let mut bound = operation.consumer.lock().unwrap_or_else(PoisonError::into_inner);
        if bound.is_some_and(|document| document != consumer) {
            operation.port.close();
            return Ok(HostExchange::Closed);
        }
        *bound = Some(consumer);
    }
    match end {
        Some(HostEnd::Withdraw) => { operation.port.withdraw(&operation.cancel); }
        Some(HostEnd::Close) => operation.port.close(),
        None => {}
    }
    let wait = Duration::from_millis(wait_ms.unwrap_or(0).min(MAX_STATUS_WAIT_MS));
    operation.port.exchange(consumer, serve, holding, answer, wait).await.map_err(|_| error("host-consumer-limit"))
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn native_script_input_host_exchange(webview: tauri::Webview, operation: String, consumer: String, serve: bool,
    holding: Option<DecimalU64>, answer: Option<HostAnswerPart>, wait_ms: Option<u64>, end: Option<HostEnd>) -> StoreResult<HostExchange> { let _command = risunest_ir::wait_span!("cmd:native_script_input_host_exchange");
    let exchanged = if webview.label() != "main" {
        Err(error("input-host-access-denied"))
    } else {
        Box::pin(exchange(shared(), &operation, &consumer, serve, holding, answer, wait_ms, end)).await
    };
    crate::native_log::logged("native_script_input_host_exchange", exchanged)
}

#[cfg(test)]
#[path = "input_host_tests.rs"]
mod tests;
