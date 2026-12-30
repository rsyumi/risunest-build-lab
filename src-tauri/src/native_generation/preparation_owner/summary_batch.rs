//! The summaries an experimental HypaV3 run has open at the same time, started as TypeScript's `TaskRateLimiter` starts
//! them. The policy reads the answers in the order of its requests, so it holds each summary as soon as all earlier ones
//! have arrived.
use super::*;
use futures::{future::BoxFuture, stream::{FuturesUnordered, StreamExt}};
use risunest_ir::stage::{Effect, SubRequest};
use risunest_memory::summary::hypa_v3_reply_fails;
use std::collections::{BTreeMap, VecDeque};

struct Answered { index: usize, config: AuxConfig, reply: Result<HostReply, OwnerError> }

struct Answer { reply: HostReply, failed: bool }

enum Event { Stopped, PageClosed, Start(Result<bool, OwnerError>), Read, Answered(Answered) }

pub(super) struct SummaryBatch {
    limit: usize,
    rate: TaskRate,
    waiting: VecDeque<SubRequest>,
    /// What the run stored before its requests.
    writes: Vec<Effect>,
    open: FuturesUnordered<BoxFuture<'static, Answered>>,
    answers: BTreeMap<usize, Answer>,
    /// The plans of answered requests, for the next ones.
    idle: Vec<AuxConfig>,
    started: usize,
    read: usize,
    /// Nothing starts after a failure or a Stop.
    ended: bool,
    stop: Cancellation,
    port: Option<Arc<HostPort>>,
}

impl SummaryBatch {
    pub(super) fn new(requests: Vec<SubRequest>, writes: Vec<Effect>, snapshot: &PreparationSnapshot, resources: &mut Resources)
        -> Result<Self, OwnerError> {
        let invalid = || StageError::Invalid("memory-config".into());
        let db = effective_settings(snapshot).map_err(|_| invalid())?;
        let (per_minute, limit) = super::super::memory::experimental_summary_limits(snapshot, &db).ok_or_else(invalid)?;
        let port = resources.plugin_port.as_deref().filter(|_| serves_summaries(snapshot, resources.preview));
        Ok(Self {
            limit, rate: TaskRate::new(per_minute, resources.operation.budget())?, waiting: requests.into(), writes,
            open: FuturesUnordered::new(), answers: BTreeMap::new(), started: 0, read: 0, ended: false, stop: Cancellation::new(),
            port: port.map(|port| Arc::new(port.taking_turns())), idle: resources.memory.take().into_iter().collect(),
        })
    }

    /// The answer to the next request in the policy's order. More requests start while it is awaited.
    pub(super) async fn next(&mut self, resources: &mut Resources, snapshot: &PreparationSnapshot, names: &Names,
        renamed: Option<&str>, queue: &mut HypaQueue) -> Result<HostReply, OwnerError> {
        let (operation, stop) = (resources.operation.clone(), resources.stop.clone());
        let closed = page_closed(resources.host.as_ref().and_then(|host| host.ban_updates.clone()));
        tokio::pin!(closed);
        loop {
            let startable = !self.ended && !self.waiting.is_empty() && self.open.len() < self.limit;
            // TypeScript reports a failure once every open request has answered.
            let readable = self.answers.get(&self.read).is_some_and(|answer| !answer.failed || self.open.is_empty());
            if !startable && !readable && self.open.is_empty() { return Ok(HostReply::Cancelled); }
            let event = tokio::select! { biased;
                _ = async { match &stop { Some(stop) => stop.cancelled().await, None => std::future::pending().await } },
                    if !self.stop.is_cancelled() => Event::Stopped,
                _ = &mut closed => Event::PageClosed,
                started = self.rate.start(&operation, Some(&self.stop)), if startable => Event::Start(started),
                _ = std::future::ready(()), if readable => Event::Read,
                Some(answered) = self.open.next(), if !self.open.is_empty() => Event::Answered(answered),
            };
            match event {
                Event::Stopped => {
                    self.stop.cancel_as(CancelOrigin::Caller);
                    self.end(resources.host.as_ref(), queue);
                }
                Event::PageClosed => {
                    if let Some(lost) = &resources.page_lost { lost(); }
                    operation.check()?;
                    return Ok(HostReply::Cancelled);
                }
                Event::Start(started) => if started? {
                    self.start(resources, snapshot, names, renamed)?;
                    queue.show(resources.host.as_ref(), HypaProgress::Summary(self.waiting.len()));
                } else { self.end(resources.host.as_ref(), queue); },
                Event::Read => {
                    let answer = self.answers.remove(&self.read).expect("a readable answer");
                    self.read += 1;
                    return Ok(answer.reply);
                }
                Event::Answered(Answered { index, config, reply }) => {
                    self.idle.push(config);
                    let reply = reply.or_else(|error| failed_memory_call(error, &operation))?;
                    let failed = hypa_v3_reply_fails(&reply, operation.budget())?;
                    if failed { self.end(resources.host.as_ref(), queue); }
                    self.answers.insert(index, Answer { reply, failed });
                }
            }
        }
    }

    fn end(&mut self, host: Option<&OwnerHost>, queue: &mut HypaQueue) {
        self.ended = true;
        let shown = self.started > 0 && !self.waiting.is_empty();
        self.waiting.clear();
        if shown { queue.show(host, HypaProgress::Summary(0)); }
    }

    fn start(&mut self, resources: &mut Resources, snapshot: &PreparationSnapshot, names: &Names, renamed: Option<&str>)
        -> Result<(), OwnerError> {
        let Some(request) = self.waiting.pop_front() else { return Ok(()) };
        let writes = self.writes.iter().map(|write| write.copy(resources.operation.budget())).collect::<Result<_, _>>()?;
        // Each open request edits a plan of its own.
        resources.memory = self.idle.pop();
        resources.capture_summary(snapshot, names, renamed, RequestView { writes, ..RequestView::default() })?;
        let mut config = resources.memory.take().ok_or_else(|| StageError::Invalid("memory-config".into()))?;
        config.rate = None;
        let index = self.started;
        self.started += 1;
        let (transport, operation, stop, port) = (resources.transport, resources.operation.clone(), self.stop.clone(), self.port.clone());
        let (host, lost) = (resources.host.clone(), resources.page_lost.clone());
        self.open.push(Box::pin(async move {
            // The batch counts its own requests.
            let mut queue = HypaQueue::default();
            let reply = aux_call(&request, &mut config, None, transport, &operation, Some(&stop), Some((0, &mut queue)),
                port.as_deref(), host.as_ref(), lost.as_deref()).await;
            Answered { index, config, reply }
        }));
        Ok(())
    }

    /// Ends the requests that are still open. A later summary of the run takes the returned plan.
    pub(super) async fn close(mut self) -> Option<AuxConfig> {
        self.stop.cancel_as(CancelOrigin::Caller);
        while let Some(answered) = self.open.next().await { self.idle.push(answered.config); }
        self.idle.pop()
    }
}
