use super::preparation_effects::PreparedVariablePlan;
use super::{ollama_decode::Cancellation, owner::STREAM_STOP_LIMIT, scripts::EMOTION_HISTORY, tool_driver::ToolCallRecords};
use crate::persistent_store::generation::{ClosingOutput, OutputInfo, StreamClosing};
use risunest_sync_wire::stamp::DecimalU64;
use serde::Serialize;
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;

#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StreamEmotions {
    pub(crate) count: u64,
    pub(crate) names: Vec<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StreamUpdate {
    sequence: DecimalU64,
    keep: usize,
    append: String,
    closed: bool,
    /// More has arrived than this text covers, and the read did not wait for it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    behind: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) stream_emotions: Option<StreamEmotions>,
}

impl StreamUpdate {
    pub(super) fn closed() -> Self {
        Self { sequence: 0.into(), keep: 0, append: String::new(), closed: true, behind: false, stream_emotions: None }
    }
}

struct Read {
    sequence: u64,
    previous: Option<Arc<str>>,
    text: Option<Arc<str>>,
    closed: bool,
    behind: bool,
    stream_emotions: Option<StreamEmotions>,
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
        Self { sequence: read.sequence.into(), keep, append: text[bytes..].to_owned(), closed: read.closed,
            behind: read.behind, stream_emotions: read.stream_emotions }
    }
}

#[derive(Default)]
pub(super) struct LiveState {
    /// What the scripts answered. Stop and recovery store it unless text is held below.
    pub(super) text: Option<Arc<str>>,
    /// Replaces `text` on the page while a tag in it still waits for its image.
    shown: Option<Arc<str>>,
    /// The received text of a stream whose scripts cannot run yet: stored if the send ends here, never shown.
    withheld: Option<Arc<str>>,
    /// All received text while the scripts have not answered for it, never shown. A Stop of a chat that is not on screen
    /// stores it, and so does any other end once no read came for a while or the scripts are late, which `idle` tells.
    kept: Option<Arc<str>>,
    idle: bool,
    /// Whether `kept` has more than the running pass answers for.
    ahead: bool,
    /// Whether the chat was on screen when the user stopped the reply.
    stopped_on_screen: Option<bool>,
    // Whether the cancel of that Stop is still to come.
    cancelling: bool,
    /// Counts the changes of the stored text that move no reader.
    held_passes: u64,
    prepared_inlays: Option<Arc<[String]>>,
    frozen: bool,
    sequence: u64,
    delivered: (u64, Option<Arc<str>>),
    stream_emotions: Option<StreamEmotions>,
    last_pass_len: usize,
    reader: u64,
    // Reads waiting for text that is not there yet: the display demand that paces processing.
    waiting: usize,
    // Whether the stream holds text that no pass has started on.
    pending: bool,
    pass: Pass,
    // Whether Stop waits for text that the scripts have yet to answer for.
    stopping: bool,
}

/// The run of the output scripts on the text of a stream.
#[derive(Clone, Copy, Default, PartialEq)]
enum Pass {
    #[default]
    None,
    Runs,
    /// It runs, but Stop does not wait for it: the page stops serving plugins first.
    Left,
}

impl LiveState {
    fn received(&self) -> Option<Arc<str>> {
        let kept = self.stopped_on_screen.map_or(self.idle, |on_screen| !on_screen);
        self.kept.clone().filter(|_| kept).or_else(|| self.withheld.clone()).or_else(|| self.text.clone())
    }

    /// Whether Stop has text to wait for.
    fn unprocessed(&self) -> bool { self.pending || self.pass == Pass::Runs }

    fn behind(&self) -> bool { (self.pending || self.pass != Pass::None) && !self.frozen }

    /// Drops the kept text once the scripts have answered for it.
    fn answer_kept(&mut self) {
        if !self.ahead { (self.kept, self.idle) = (None, false); }
    }

    /// Applies a change that can end the wait of Stop, and answers whether it did.
    fn advance(&mut self, change: impl FnOnce(&mut Self)) -> bool {
        let before = self.unprocessed();
        change(self);
        before && !self.unprocessed() && self.stopping
    }

    fn received_sequence(&self) -> u64 { self.sequence + self.held_passes }

    /// Applies a change that moves no reader, and answers whether it changed what is stored.
    fn hold(&mut self, change: impl FnOnce(&mut Self)) -> bool {
        let before = self.received();
        change(self);
        let moved = self.received() != before;
        self.held_passes += u64::from(moved);
        moved
    }

    fn record_emotions(&mut self, names: Vec<String>, terminal_repeat: bool) -> bool {
        // Each pass fits in the history. Only an identical replay of the last pass at EOF is redundant.
        let previous_len = std::mem::replace(&mut self.last_pass_len, names.len());
        if names.is_empty() { return false; }
        let history = self.stream_emotions.get_or_insert_default();
        if terminal_repeat && previous_len == names.len() && history.names.ends_with(&names) { return false; }
        history.count += names.len() as u64;
        history.names.extend(names);
        history.names.drain(..history.names.len().saturating_sub(EMOTION_HISTORY));
        true
    }

    fn read(&mut self, have: Option<u64>, expired: bool, seen_emotions: Option<u64>) -> Option<Read> {
        let matches = have == Some(self.delivered.0);
        let stream_emotions = self.stream_emotions.as_ref().filter(|events| seen_emotions.is_some_and(|seen| seen < events.count));
        if matches && self.sequence == self.delivered.0 && stream_emotions.is_none() && !self.frozen && !expired { return None; }
        let previous = if matches { self.delivered.1.clone() } else { None };
        let text = self.shown.clone().or_else(|| self.text.clone());
        self.delivered = (self.sequence, text.clone());
        Some(Read { sequence: self.sequence, previous, text, closed: self.frozen, behind: self.behind(), stream_emotions: stream_emotions.cloned() })
    }
}

pub(super) struct LiveOutput {
    state: watch::Sender<LiveState>,
    info: OutputInfo,
    tool_calls: Option<Arc<ToolCallRecords>>,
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
    pub(super) fn new(info: OutputInfo, tool_calls: Option<Arc<ToolCallRecords>>, prepared_inlays: Option<Arc<[String]>>) -> Self {
        Self { state: watch::Sender::new(LiveState { prepared_inlays, ..Default::default() }), info, tool_calls }
    }

    pub(super) fn generation_info(&self, message_id: &str) -> serde_json::Value { self.info.generation_info(message_id, None) }

    pub(super) fn publish(&self, next: String) -> bool {
        self.publish_with_emotions(next, Vec::new())
    }

    pub(super) fn publish_with_emotions(&self, next: String, names: Vec<String>) -> bool {
        self.publish_pass(next, names, &[])
    }

    pub(super) fn prepared_inlays(&self) -> Option<Arc<[String]>> { self.state.borrow().prepared_inlays.clone() }

    // A later listener can reuse an earlier avatar, even when EOF replays the last pass.
    pub(super) fn publish_pass(&self, next: String, names: Vec<String>, inlays: &[String]) -> bool {
        self.publish_frame(next, None, names, inlays)
    }

    pub(super) fn publish_image_wait(&self, next: String, shown: String, inlays: &[String]) -> bool {
        self.publish_frame(next, Some(shown), Vec::new(), inlays)
    }

    pub(super) fn withhold(&self, next: String) -> bool {
        let mut open = true;
        self.state.send_if_modified(|state| {
            open = !state.frozen;
            open && state.hold(|state| {
                state.withheld = Some(next.into());
                state.answer_kept();
            })
        });
        open
    }

    /// Keeps the text that the running pass works on, until it answers.
    pub(super) fn keep(&self, next: String) {
        self.state.send_if_modified(|state| {
            !state.frozen && !state.ahead && state.hold(|state| state.kept = Some(next.into()))
        });
    }

    /// Keeps all text so far, which the pass that may still run does not cover. `idle` tells that no read came for it, or
    /// that the pass is late.
    pub(super) fn keep_newest(&self, next: String, idle: bool) -> bool {
        let mut open = true;
        self.state.send_if_modified(|state| {
            open = !state.frozen;
            open && state.hold(|state| {
                state.kept = Some(next.into());
                state.idle |= idle;
                state.ahead = state.pass != Pass::None;
            })
        });
        open
    }

    /// Kept text has waited too long for its answer: an app that ends now stores it.
    pub(super) fn overdue(&self) {
        self.state.send_if_modified(|state| {
            !state.frozen && state.kept.is_some() && state.hold(|state| state.idle = true)
        });
    }

    /// Resolves when received text has waited too long for its answer: at `late` while a read waits as well, else at `idle`.
    pub(super) async fn wait_overdue(&self, idle: tokio::time::Instant, late: tokio::time::Instant) {
        let mut changes = self.state.subscribe();
        loop {
            let at = if changes.borrow_and_update().waiting == 0 { idle } else { late };
            tokio::select! { biased;
                () = tokio::time::sleep_until(at) => return,
                _ = changes.changed() => {}
            }
        }
    }

    fn publish_frame(&self, next: String, shown: Option<String>, names: Vec<String>, inlays: &[String]) -> bool {
        let mut open = true;
        self.state.send_if_modified(|state| {
            if state.frozen {
                open = false;
                return false;
            }
            let added = state.record_emotions(names, false);
            let previous = state.prepared_inlays.as_deref().unwrap_or_default();
            let changed = inlays.iter().any(|key| !previous.contains(key));
            if changed {
                let mut keys = previous.to_vec();
                for key in inlays {
                    if !keys.contains(key) { keys.push(key.clone()); }
                }
                state.prepared_inlays = Some(keys.into());
            }
            // An answer to held text is news to a chat that came back, even if it is the text of an earlier pass.
            let answered = state.hold(|state| {
                state.withheld = None;
                state.answer_kept();
            });
            if !changed && !answered && state.text.as_deref() == Some(next.as_str()) && state.shown.as_deref() == shown.as_deref() { return added; }
            state.text = Some(next.into());
            state.shown = shown.map(Into::into);
            state.sequence += 1;
            true
        });
        open
    }

    // A commit can be acknowledged after the stream closed. Its events still belong to the final status.
    pub(super) fn finish_emotions(&self, names: Vec<String>, terminal_repeat: bool) {
        self.state.send_if_modified(|state| state.record_emotions(names, terminal_repeat));
    }

    // A lost acknowledgement must not publish the terminal pass to a live reader.
    pub(super) fn provisional_emotions(&self, names: Vec<String>, terminal_repeat: bool) -> Option<StreamEmotions> {
        let live = self.state.borrow();
        let mut state = LiveState { stream_emotions: live.stream_emotions.clone(), last_pass_len: live.last_pass_len, ..Default::default() };
        if state.record_emotions(names, terminal_repeat) { state.stream_emotions } else { None }
    }

    pub(super) fn emotions(&self) -> Option<StreamEmotions> { self.state.borrow().stream_emotions.clone() }

    pub(super) fn newest(&self) -> Option<Arc<str>> { self.state.borrow().text.clone() }

    pub(super) fn delivered(&self, sequence: u64) -> Option<Arc<str>> {
        let state = self.state.borrow();
        if state.delivered.0 != sequence { return None; }
        state.delivered.1.clone()
    }

    // Read records after the text so a published marker always has its record. Only store snapshots need this copy.
    fn closing_output(&self, text: Arc<str>, prepared_inlays: Option<Arc<[String]>>,
        calls: Vec<(String, serde_json::Value)>) -> ClosingOutput {
        let mut info = self.info.clone();
        if self.tool_calls.is_some() { info.tool_calls = calls; }
        ClosingOutput { text, info, prepared_inlays }
    }

    pub(super) fn checkpoint_snapshot(&self) -> Option<(u64, ClosingOutput, Option<Arc<PreparedVariablePlan>>)> {
        let state = self.state.borrow();
        if state.frozen { return None; }
        let (sequence, text, inlays) = (state.received_sequence(), state.received()?, state.prepared_inlays.clone());
        drop(state);
        let (calls, variables) = self.tool_calls.as_ref().map(|records| records.effects()).unwrap_or_default();
        Some((sequence, self.closing_output(text, inlays, calls), variables))
    }

    pub(super) async fn wait_for_publication(&self, after: u64) -> bool {
        self.state.subscribe().wait_for(|state| state.frozen || state.received_sequence() > after)
            .await.is_ok_and(|state| !state.frozen)
    }

    pub(super) async fn wait_closed(&self) {
        let _ = self.state.subscribe().wait_for(|state| state.frozen).await;
    }

    pub(super) async fn read(&self, have: Option<u64>, wait: Duration, seen_emotions: Option<u64>) -> StreamUpdate {
        let until = tokio::time::Instant::now() + wait;
        let mut changes = self.state.subscribe();
        let (mut reader, mut initial, mut baseline) = (0, None, None);
        self.state.send_modify(|state| {
            state.reader = state.reader.wrapping_add(1);
            reader = state.reader;
            initial = state.read(have, wait.is_zero(), seen_emotions);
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
                    let read = state.read(have, expired, seen_emotions);
                    // What a pass published while this waited is as new as a reader can have it.
                    if expired { read } else { read.map(|read| Read { behind: false, ..read }) }
                } else {
                    // The new reader owns delivery. Preserve the superseded reader's cursor and text.
                    Some(Read { sequence: have.expect("a waiter has a matching cursor"), previous: baseline.clone(),
                        text: baseline.clone(), closed: state.frozen, behind: state.behind(),
                        stream_emotions: None })
                };
                false
            });
            if let Some(read) = result { return read.into(); }
        }
    }

    /// Settles what a Stop of the user stores: in a chat on screen the text that it shows, elsewhere all that was received.
    /// Text that no pass has processed gets one for that, which may take up to `limit`.
    pub(super) async fn stop(&self, on_screen: bool, limit: Duration) {
        let mut changes = self.state.subscribe();
        let mut wait = false;
        self.state.send_if_modified(|state| {
            if state.frozen { return false; }
            wait = !on_screen && state.unprocessed();
            (state.stopping, state.cancelling) = (state.stopping | wait, true);
            state.hold(|state| { state.stopped_on_screen.get_or_insert(on_screen); }) || wait
        });
        if !wait { return; }
        let _ = tokio::time::timeout(limit, changes.wait_for(|state| state.frozen || !state.unprocessed())).await;
        self.state.send_modify(|state| state.stopping = false);
    }

    pub(super) fn stopping(&self) -> bool { self.state.borrow().stopping }

    pub(super) async fn wait_stopping(&self) {
        let _ = self.state.subscribe().wait_for(|state| state.stopping).await;
    }

    /// Holds a reply that the user has stopped until its cancel is here, so that nothing more of it starts. Without a
    /// cancel in time the reply goes on, and this does not hold it again.
    pub(super) async fn hold_for_cancel(&self, cancel: &Cancellation) {
        if !self.state.borrow().cancelling { return; }
        if tokio::time::timeout(STREAM_STOP_LIMIT, cancel.cancelled()).await.is_err() {
            self.state.send_modify(|state| state.cancelling = false);
        }
    }

    /// The same for the thread that runs the scripts of a reply.
    pub(super) fn hold_worker(&self, cancel: &Cancellation) {
        tokio::runtime::Handle::current().block_on(self.hold_for_cancel(cancel));
    }

    /// Text has arrived that no pass has started on.
    pub(super) fn arrived(&self) {
        self.state.send_if_modified(|state| {
            state.pending = true;
            false
        });
    }

    /// The scripts start on all text so far.
    pub(super) fn begin_pass(&self) {
        self.state.send_if_modified(|state| {
            (state.pending, state.pass, state.ahead) = (false, Pass::Runs, false);
            false
        });
    }

    /// Stop no longer waits for the running pass, as its text is kept. `newest` tells that this holds for all text so far.
    pub(super) fn leave_pass(&self, newest: bool) {
        self.state.send_if_modified(|state| state.advance(|state| {
            state.pending &= !newest;
            if state.pass == Pass::Runs { state.pass = Pass::Left; }
        }));
    }

    pub(super) fn processed(&self) {
        self.state.send_if_modified(|state| state.advance(|state| state.pass = Pass::None));
    }

    /// Resolves when a pending snapshot is due: at `paced` while a read waits for text, which answers true, otherwise at
    /// `idle`. For Stop it is due at once, and so it is for a closed output, whose offer sees it closed.
    pub(super) async fn ready(&self, paced: tokio::time::Instant, idle: tokio::time::Instant) -> bool {
        let mut changes = self.state.subscribe();
        loop {
            let (demand, due) = {
                let state = changes.borrow_and_update();
                (state.waiting != 0, state.frozen || state.stopping)
            };
            if due { return false; }
            if demand {
                tokio::time::sleep_until(paced).await;
                // A read that ended during the wait no longer asks for the snapshot.
                if changes.borrow_and_update().waiting != 0 { return true; }
                continue;
            }
            tokio::select! {
                () = tokio::time::sleep_until(idle) => return false,
                changed = changes.changed() => {
                    if changed.is_err() { return false; }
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

    pub(super) fn freeze(&self) -> StreamClosing {
        self.close();
        let text = self.state.borrow().received();
        let (tool_calls, variables) = self.tool_calls.as_ref().map(|records| records.effects()).unwrap_or_default();
        match text {
            Some(text) => StreamClosing {
                output: Some(self.closing_output(text, self.prepared_inlays(), tool_calls)), tool_calls: Vec::new(), variables,
            },
            None => StreamClosing { output: None, tool_calls, variables },
        }
    }

    #[cfg(test)]
    pub(super) fn subscribe(&self) -> watch::Receiver<LiveState> { self.state.subscribe() }

    #[cfg(test)]
    pub(super) async fn wait_for_unread(&self) {
        let unread = || { let state = self.state.borrow(); state.unprocessed() && state.waiting == 0 };
        while !unread() { tokio::time::sleep(Duration::from_millis(5)).await; }
    }

    /// Waits for text that no pass has started on.
    #[cfg(test)]
    pub(super) async fn wait_for_arrival(&self) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while !self.state.borrow().pending { tokio::time::sleep(Duration::from_millis(5)).await; }
        }).await.expect("text arrives");
    }

    #[cfg(test)]
    pub(super) async fn wait_for_kept(&self) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while self.state.borrow().kept.is_none() { tokio::time::sleep(Duration::from_millis(5)).await; }
        }).await.expect("text is kept while its handlers run");
    }

    #[cfg(test)]
    pub(super) async fn wait_for_kept_text(&self, text: &str) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while self.state.borrow().kept.as_deref() != Some(text) { tokio::time::sleep(Duration::from_millis(5)).await; }
        }).await.expect("the text is kept");
    }

    #[cfg(test)]
    pub(super) async fn wait_for_reader(&self, reader: u64) {
        let mut changes = self.subscribe();
        changes.wait_for(|state| state.reader >= reader).await.unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live_output() -> LiveOutput {
        LiveOutput::new(OutputInfo { model: String::new(), input_tokens: 0.into(), output_tokens: 0.into(),
            max_context: 0.into(), stage3: 0, stage4_started: None, memory_time: Default::default(), prompt_info: None, tool_calls: Vec::new(), finish: Vec::new(), token_breakdown: None, plugin_provider: None, empty: false }, None, None)
    }

    #[test]
    fn a_new_avatar_on_unchanged_text_updates_the_recoverable_partial() {
        let output = live_output();
        let text = "{{inlayed::face.png}}";
        assert!(output.publish(text.into()));
        let (before, _, _) = output.checkpoint_snapshot().unwrap();
        let keys = [String::from("face.png")];
        assert!(output.publish_pass(text.into(), Vec::new(), &keys));
        let (after, partial, _) = output.checkpoint_snapshot().unwrap();
        assert!(after > before);
        assert_eq!(partial.prepared_inlays.as_deref(), Some(keys.as_slice()));
        assert!(output.publish_pass("later".into(), Vec::new(), &keys));
        assert_eq!(output.freeze().output.unwrap().prepared_inlays.as_deref(), Some(keys.as_slice()));
    }

    #[test]
    fn a_late_commit_skips_only_an_identical_replay_of_the_last_preview() {
        for (last, repeat, expected) in [
            (vec!["Happy"], true, vec!["Happy", "Happy"]),
            (vec!["Happy"], false, vec!["Happy", "Happy", "Happy"]),
            (vec![], true, vec!["Happy", "Happy"]),
            (vec!["Sad"], true, vec!["Happy", "Sad", "Happy"]),
            (vec!["Sad", "Happy"], true, vec!["Happy", "Sad", "Happy", "Happy"]),
        ] {
            let output = live_output();
            output.publish_with_emotions("a".into(), vec!["Happy".into()]);
            output.publish_with_emotions("a".into(), last.iter().copied().map(String::from).collect());
            output.close();
            assert!(!output.publish_with_emotions("late".into(), vec!["Sad".into()]));
            output.finish_emotions(vec!["Happy".into()], repeat);
            let events = output.emotions().unwrap();
            assert_eq!(events.count, expected.len() as u64, "last {last:?}, repeat {repeat}");
            assert_eq!(events.names, expected, "last {last:?}, repeat {repeat}");
        }
    }

    #[tokio::test]
    async fn display_reads_only_the_last_delivered_snapshot() {
        let output = live_output();
        output.publish("first".into());
        output.read(None, Duration::ZERO, None).await;
        output.publish("second".into());
        assert_eq!(output.delivered(1).as_deref(), Some("first"));
        assert!(output.delivered(2).is_none());
        output.read(Some(1), Duration::ZERO, None).await;
        assert!(output.delivered(1).is_none());
        assert_eq!(output.delivered(2).as_deref(), Some("second"));
    }

    // A listener that hides a block answers with the text of its last pass, for which the whole text was held meanwhile.
    #[tokio::test]
    async fn an_answer_replaces_the_text_that_was_held_for_it_even_when_it_repeats_an_earlier_one() {
        let output = live_output();
        for hold in [LiveOutput::withhold as fn(&LiveOutput, String) -> bool, |output, text| output.keep_newest(text, true)] {
            output.publish("Shown".into());
            let seen = output.read(None, Duration::ZERO, None).await.sequence.0;
            assert!(hold(&output, "Shown <hidden".into()));
            let (held, closing, _) = output.checkpoint_snapshot().unwrap();
            assert_eq!(&*closing.text, "Shown <hidden");
            output.publish("Shown".into());
            let (answered, closing, _) = output.checkpoint_snapshot().unwrap();
            assert_eq!(&*closing.text, "Shown");
            assert!(answered > held, "the store takes the answer");
            let update = output.read(Some(seen), Duration::from_secs(20), None).await;
            assert!(update.sequence.0 > seen && update.append.is_empty(), "the page learns of the answer");
        }
    }

    // The scripts answer for the text they started on. What arrived since stays the text that a restart or Stop finds.
    #[test]
    fn an_answer_leaves_the_text_that_arrived_after_its_own() {
        let output = live_output();
        let stored = || output.checkpoint_snapshot().unwrap().1.text.to_string();
        output.begin_pass();
        output.keep_newest("One, two.".into(), true);
        output.keep("One,".into());
        assert_eq!(stored(), "One, two.");
        output.publish("One, (edited)".into());
        output.processed();
        assert_eq!(stored(), "One, two.");
        output.begin_pass();
        output.keep("One, two.".into());
        output.publish("One, two. (edited)".into());
        assert_eq!(stored(), "One, two. (edited)");
    }

    // The page counts a chat that was left as on screen again from the first answer that is not behind.
    #[tokio::test]
    async fn a_read_tells_whether_more_has_arrived_than_its_text_covers() {
        let output = live_output();
        let behind = |update: StreamUpdate| serde_json::to_value(update).unwrap()["behind"] == true;
        output.publish("One".into());
        assert!(!behind(output.read(None, Duration::ZERO, None).await));
        output.arrived();
        assert!(behind(output.read(None, Duration::from_secs(20), None).await), "answered at once");
        assert!(behind(output.read(Some(1), Duration::from_millis(1), None).await), "nothing came in time");
        output.begin_pass();
        let (update, _) = tokio::join!(output.read(Some(1), Duration::from_secs(20), None), async { output.publish("One, two".into()) });
        assert_eq!((update.append.clone(), behind(update)), (", two".into(), false), "it waited for the pass");
        output.processed();
        assert!(!behind(output.read(Some(2), Duration::from_millis(1), None).await), "nothing more has arrived");
    }

    // Until the idle time a pending snapshot is due only while a read waits, so a read that ends before the paced time leaves it.
    #[tokio::test]
    async fn a_snapshot_is_due_early_only_while_a_read_waits_for_it() {
        tokio::time::pause();
        let output = Arc::new(live_output());
        let read = |wait| { let output = output.clone(); tokio::spawn(async move { output.read(Some(0), wait, None).await }) };
        let short = read(Duration::from_millis(50));
        output.wait_for_reader(1).await;
        let start = tokio::time::Instant::now();
        let due = |idle| {
            let output = output.clone();
            tokio::spawn(async move { output.ready(start + Duration::from_millis(125), start + Duration::from_secs(idle)).await })
        };
        let (ready, unread) = (due(60), due(5));
        short.await.unwrap();
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert!(!ready.is_finished());
        assert!(unread.is_finished() && !unread.await.unwrap(), "the idle time passed without a read");
        let waiting = read(Duration::from_secs(25));
        assert!(tokio::time::timeout(Duration::from_secs(1), ready).await.expect("a waiting read makes the snapshot due").unwrap());
        output.close();
        waiting.await.unwrap();
    }
}
