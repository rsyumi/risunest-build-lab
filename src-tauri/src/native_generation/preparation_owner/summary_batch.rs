//! The summaries an experimental HypaV3 run has open at the same time, started as TypeScript's `TaskRateLimiter` starts
//! them. The policy reads the answers in the order of its requests, so it holds each summary as soon as all earlier ones
//! have arrived.
use super::*;
use futures::{future::BoxFuture, stream::{FuturesUnordered, StreamExt}};
use risunest_ir::{chat::{MessageRole, PromptMessage}, history::PreparedBatch, provider::OutputShape, stage::{Effect, SubRequest}};
use risunest_memory::summary::hypa_v3_reply_fails;
use std::collections::{BTreeMap, VecDeque};

struct Answered { index: usize, config: AuxConfig, reply: Result<HostReply, OwnerError>, slot: Charge }

struct Answer { reply: Result<HostReply, OwnerError>, failed: bool, _slot: Charge, _extra: Option<Charge> }

impl Answer {
    fn capture(reply: Result<HostReply, OwnerError>, slot: Charge, operation: &Operation) -> Self {
        let mut failed = true;
        let mut extra = None;
        let reply = reply.or_else(|error| failed_memory_call(error, operation)).and_then(|reply| {
            if let HostReply::Llm(Ok(output)) = &reply {
                // One text is prepaid. A multiline reply can wait here until earlier requests have settled.
                let mut bytes = output.texts.capacity().saturating_sub(1).saturating_mul(size_of::<Text>());
                if let OutputShape::Multiline(roles) = &output.shape {
                    bytes = bytes.saturating_add(roles.capacity().saturating_mul(size_of::<MessageRole>()));
                }
                if bytes > 0 { extra = Some(operation.budget().reserve_owned(bytes)?); }
            }
            failed = hypa_v3_reply_fails(&reply, operation.budget())?;
            Ok(reply)
        });
        Self { reply, failed, _slot: slot, _extra: extra }
    }
}

enum Event { Stopped, PageClosed, Start(Result<bool, OwnerError>), Read, Answered(Answered) }

enum Waiting {
    Resident(VecDeque<SubRequest>),
    Staged(Option<Box<dyn PreparedBatch>>),
}

impl Waiting {
    fn len(&self) -> usize {
        match self {
            Self::Resident(requests) => requests.len(),
            Self::Staged(batch) => batch.as_ref().map_or(0, |batch| batch.remaining()),
        }
    }

    async fn take_next(&mut self, operation: &Operation) -> Result<SubRequest, OwnerError> {
        match self {
            Self::Resident(requests) => Ok(requests.pop_front().expect("a queued summary")),
            Self::Staged(source) => {
                // The owner awaits this read before polling the other requests or resuming the policy.
                let mut batch = source.take().expect("a queued summary batch");
                let worker = operation.clone();
                let mut read = tokio::task::spawn_blocking(move || {
                    let request = batch.take_next(worker.budget());
                    (batch, request)
                });
                let (batch, request) = tokio::select! { biased;
                    _ = operation.cancel().cancelled() => { read.abort(); read.await }
                    result = &mut read => result,
                }.map_err(|_| OwnerError::Join)?;
                *source = Some(batch);
                request.map_err(|_| StageError::Invalid("Could not read a prepared summary request.".into()).into())
            }
        }
    }
}

pub(super) struct SummaryBatch {
    limit: usize,
    rate: TaskRate,
    waiting: Waiting,
    /// What the run stored before its requests.
    writes: Vec<Effect>,
    open: FuturesUnordered<BoxFuture<'static, Answered>>,
    answers: BTreeMap<usize, Answer>,
    /// The plans of answered requests, for the next ones.
    idle: Vec<AuxConfig>,
    started: usize,
    read: usize,
    /// Remains unchanged until a launch succeeds, even if its request has already been read.
    queued: usize,
    launch_error: Option<OwnerError>,
    stop: Cancellation,
    port: Option<Arc<HostPort>>,
}

impl SummaryBatch {
    pub(super) fn new(request: HostRequest, writes: Vec<Effect>, snapshot: &PreparationSnapshot, resources: &mut Resources)
        -> Result<Self, OwnerError> {
        let waiting = match request {
            HostRequest::LlmBatch(requests) => Waiting::Resident(requests.into()),
            HostRequest::LlmStagedBatch(batch) => Waiting::Staged(Some(batch)),
            _ => return Err(StageError::Invalid("summary-batch".into()).into()),
        };
        let invalid = || StageError::Invalid("memory-config".into());
        let db = effective_settings(snapshot).map_err(|_| invalid())?;
        let (per_minute, limit) = super::super::memory::experimental_summary_limits(snapshot, &db).ok_or_else(invalid)?;
        let port = resources.plugin_port.as_deref().filter(|_| serves_summaries(snapshot, resources.preview));
        Ok(Self {
            limit, rate: TaskRate::new(per_minute, resources.operation.budget())?, queued: waiting.len(), waiting, writes, launch_error: None,
            open: FuturesUnordered::new(), answers: BTreeMap::new(), started: 0, read: 0, stop: Cancellation::new(),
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
            let startable = self.queued > 0 && self.open.len() < self.limit;
            // TypeScript reports a failure once every open request has answered.
            let readable = self.answers.get(&self.read).is_some_and(|answer| !answer.failed || self.open.is_empty());
            if !startable && !readable && self.open.is_empty() {
                // The failed launch follows every open or buffered answer. Let the policy keep its paid prefix first.
                if let Some(error) = self.launch_error.take() { return failed_memory_call(error, &operation); }
                return Ok(HostReply::Cancelled);
            }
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
                Event::Start(started) => {
                    let result = match started {
                        Ok(true) => self.waiting.take_next(&operation).await,
                        Ok(false) => { self.end(resources.host.as_ref(), queue); continue; }
                        Err(error) => Err(error),
                    };
                    operation.check()?;
                    if stop.as_ref().is_some_and(Cancellation::is_cancelled) {
                        self.stop.cancel_as(CancelOrigin::Caller);
                        self.end(resources.host.as_ref(), queue);
                    } else if let Err(error) = result.and_then(|request| self.start(request, resources, snapshot, names, renamed)) {
                        self.launch_error = Some(error);
                        self.end(resources.host.as_ref(), queue);
                    } else {
                        self.queued = self.waiting.len();
                        queue.show(resources.host.as_ref(), HypaProgress::Summary(self.queued));
                    }
                }
                Event::Read => {
                    let answer = self.answers.remove(&self.read).expect("a readable answer");
                    self.read += 1;
                    return answer.reply;
                }
                Event::Answered(Answered { index, config, reply, slot }) => {
                    self.idle.push(config);
                    let answer = Answer::capture(reply, slot, &operation);
                    operation.check()?;
                    if answer.failed { self.end(resources.host.as_ref(), queue); }
                    self.answers.insert(index, answer);
                }
            }
        }
    }

    fn end(&mut self, host: Option<&OwnerHost>, queue: &mut HypaQueue) {
        let shown = self.started > 0 && self.queued > 0;
        self.queued = 0;
        self.waiting = Waiting::Resident(VecDeque::new());
        if shown { queue.show(host, HypaProgress::Summary(0)); }
    }

    fn start(&mut self, request: SubRequest, resources: &mut Resources, snapshot: &PreparationSnapshot, names: &Names, renamed: Option<&str>)
        -> Result<(), OwnerError> {
        // A slow first answer can leave many later ones buffered. Reserve each slot before starting its paid call.
        let slot = resources.operation.budget().reserve_owned(size_of::<(usize, Answer)>() + size_of::<Text>())?;
        let bytes = request.messages.iter().fold(request.messages.capacity().saturating_mul(size_of::<PromptMessage>()),
            |bytes, message| bytes.saturating_add(message.retained_vec_bytes()));
        let messages = resources.operation.budget().reserve_owned(bytes)?;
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
            let _messages = messages;
            // The batch counts its own requests.
            let mut queue = HypaQueue::default();
            let reply = aux_call(&request, &mut config, None, transport, &operation, Some(&stop), Some((0, &mut queue)),
                port.as_deref(), host.as_ref(), lost.as_deref()).await;
            Answered { index, config, reply, slot }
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
