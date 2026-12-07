use crate::persistent_store::generation::{ClosingOutput, OutputInfo};
use risunest_sync_wire::stamp::DecimalU64;
use serde::Serialize;
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StreamUpdate {
    sequence: DecimalU64,
    keep: usize,
    append: String,
    closed: bool,
}

impl StreamUpdate {
    pub(super) fn closed() -> Self {
        Self { sequence: 0.into(), keep: 0, append: String::new(), closed: true }
    }
}

struct Read {
    sequence: u64,
    previous: Option<Arc<str>>,
    text: Option<Arc<str>>,
    closed: bool,
}

impl From<Read> for StreamUpdate {
    fn from(read: Read) -> Self {
        let text = read.text.as_deref().unwrap_or_default();
        let previous = read.previous.as_deref().unwrap_or_default();
        let (mut bytes, mut keep) = (0, 0);
        for (before, after) in previous.chars().zip(text.chars()) {
            if before != after { break; }
            bytes += after.len_utf8();
            keep += after.len_utf16();
        }
        Self { sequence: read.sequence.into(), keep, append: text[bytes..].to_owned(), closed: read.closed }
    }
}

#[derive(Default)]
pub(super) struct LiveState {
    pub(super) text: Option<Arc<str>>,
    frozen: bool,
    sequence: u64,
    delivered: (u64, Option<Arc<str>>),
    reader: u64,
    // Reads waiting for text that is not there yet: the display demand that paces processing.
    waiting: usize,
}

impl LiveState {
    fn read(&mut self, have: Option<u64>, expired: bool) -> Option<Read> {
        let matches = have == Some(self.delivered.0);
        if matches && self.sequence == self.delivered.0 && !self.frozen && !expired { return None; }
        let previous = if matches { self.delivered.1.clone() } else { None };
        let text = self.text.clone();
        self.delivered = (self.sequence, text.clone());
        Some(Read { sequence: self.sequence, previous, text, closed: self.frozen })
    }
}

pub(super) struct LiveOutput {
    state: watch::Sender<LiveState>,
    info: OutputInfo,
}

// Ends a waiting read's demand however the read ends, a dropped command included.
struct Waiting<'a>(&'a watch::Sender<LiveState>);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.send_if_modified(|state| {
            state.waiting -= 1;
            false
        });
    }
}

impl LiveOutput {
    pub(super) fn new(info: OutputInfo) -> Self { Self { state: watch::Sender::default(), info } }

    pub(super) fn publish(&self, next: String) -> bool {
        let mut open = true;
        self.state.send_if_modified(|state| {
            if state.frozen {
                open = false;
                return false;
            }
            if state.text.as_deref() == Some(next.as_str()) { return false; }
            state.text = Some(next.into());
            state.sequence += 1;
            true
        });
        open
    }

    pub(super) fn newest(&self) -> Option<Arc<str>> { self.state.borrow().text.clone() }

    pub(super) fn checkpoint_snapshot(&self) -> Option<(u64, ClosingOutput)> {
        let state = self.state.borrow();
        if state.frozen { return None; }
        Some((state.sequence, ClosingOutput { text: state.text.clone()?, info: self.info.clone() }))
    }

    pub(super) async fn wait_for_publication(&self, after: u64) -> bool {
        self.state.subscribe().wait_for(|state| state.frozen || state.sequence > after)
            .await.is_ok_and(|state| !state.frozen)
    }

    pub(super) async fn wait_closed(&self) {
        let _ = self.state.subscribe().wait_for(|state| state.frozen).await;
    }

    pub(super) async fn read(&self, have: Option<u64>, wait: Duration) -> StreamUpdate {
        let until = tokio::time::Instant::now() + wait;
        let mut changes = self.state.subscribe();
        let (mut reader, mut initial, mut baseline) = (0, None, None);
        self.state.send_modify(|state| {
            state.reader = state.reader.wrapping_add(1);
            reader = state.reader;
            initial = state.read(have, wait.is_zero());
            if initial.is_none() {
                baseline = state.delivered.1.clone();
                state.waiting += 1;
            }
        });
        if let Some(read) = initial { return read.into(); }
        let _waiting = Waiting(&self.state);
        loop {
            let expired = tokio::time::timeout_at(until, changes.changed()).await.is_err();
            let mut result = None;
            self.state.send_if_modified(|state| {
                result = if state.reader == reader {
                    state.read(have, expired)
                } else {
                    // The new reader owns delivery. Preserve the superseded reader's cursor and text.
                    Some(Read { sequence: have.expect("a waiter has a matching cursor"), previous: baseline.clone(),
                        text: baseline.clone(), closed: state.frozen })
                };
                false
            });
            if let Some(read) = result { return read.into(); }
        }
    }

    /// Resolves when a pending snapshot is due: at `paced` while a read waits for text, otherwise at `idle`, or only
    /// once a read waits when there is no `idle`. A closed output is due at once, so its offer sees it closed.
    pub(super) async fn ready(&self, paced: tokio::time::Instant, idle: Option<tokio::time::Instant>) {
        let mut changes = self.state.subscribe();
        loop {
            let (demand, closed) = {
                let state = changes.borrow_and_update();
                (state.waiting != 0, state.frozen)
            };
            if closed { return; }
            if demand {
                tokio::time::sleep_until(paced).await;
                // A read that ended during the wait no longer asks for the snapshot.
                if changes.borrow_and_update().waiting != 0 { return; }
                continue;
            }
            let idle = async {
                match idle {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = idle => return,
                changed = changes.changed() => {
                    if changed.is_err() { return; }
                }
            }
        }
    }

    pub(super) fn close(&self) {
        self.state.send_if_modified(|state| {
            if state.frozen { return false; }
            state.frozen = true;
            true
        });
    }

    pub(super) fn freeze(&self) -> Option<ClosingOutput> {
        self.close();
        self.newest().map(|text| ClosingOutput { text, info: self.info.clone() })
    }

    #[cfg(test)]
    pub(super) fn subscribe(&self) -> watch::Receiver<LiveState> { self.state.subscribe() }

    #[cfg(test)]
    pub(super) async fn wait_for_reader(&self, reader: u64) {
        let mut changes = self.subscribe();
        changes.wait_for(|state| state.reader >= reader).await.unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A pending snapshot is due only while a read waits for it, so a read that ends before the paced time leaves it.
    #[tokio::test]
    async fn a_snapshot_is_due_only_while_a_read_waits_for_it() {
        tokio::time::pause();
        let output = Arc::new(LiveOutput::new(OutputInfo { model: String::new(), input_tokens: 0.into(), output_tokens: 0.into(),
            max_context: 0.into(), stage3: 0, stage4_started: None, prompt_info: None, tool_calls: Vec::new() }));
        let read = |wait| { let output = output.clone(); tokio::spawn(async move { output.read(Some(0), wait).await }) };
        let short = read(Duration::from_millis(50));
        output.wait_for_reader(1).await;
        let paced = tokio::time::Instant::now() + Duration::from_millis(125);
        let ready = { let output = output.clone(); tokio::spawn(async move { output.ready(paced, None).await }) };
        short.await.unwrap();
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert!(!ready.is_finished());
        let waiting = read(Duration::from_secs(25));
        tokio::time::timeout(Duration::from_secs(1), ready).await.expect("a waiting read makes the snapshot due").unwrap();
        output.close();
        waiting.await.unwrap();
    }
}
