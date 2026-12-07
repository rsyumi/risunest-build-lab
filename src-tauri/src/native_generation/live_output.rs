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
            if initial.is_none() { baseline = state.delivered.1.clone(); }
        });
        if let Some(read) = initial { return read.into(); }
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
