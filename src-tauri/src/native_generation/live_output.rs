use crate::persistent_store::generation::{ClosingOutput, OutputInfo};
use std::sync::Arc;
use tokio::sync::watch;

#[derive(Default)]
pub(super) struct LiveState {
    pub(super) text: Option<Arc<str>>,
    frozen: bool,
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
            true
        });
        open
    }

    pub(super) fn newest(&self) -> Option<Arc<str>> { self.state.borrow().text.clone() }

    pub(super) fn freeze(&self) -> Option<ClosingOutput> {
        self.state.send_if_modified(|state| {
            if state.frozen { return false; }
            state.frozen = true;
            true
        });
        self.newest().map(|text| ClosingOutput { text, info: self.info.clone() })
    }

    #[cfg(test)]
    pub(super) fn subscribe(&self) -> watch::Receiver<LiveState> { self.state.subscribe() }
}
