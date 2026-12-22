//! Points where a test holds or observes a send.

use super::*;

#[cfg(test)]
pub(in crate::native_generation) struct OpenAiTestUrl(pub String);

#[cfg(test)]
pub(in crate::native_generation) struct NovelListTestOrigin(pub String);

#[cfg(test)]
#[derive(Default)]
pub(in crate::native_generation) struct PreparationGate {
    pub(in crate::native_generation) reached: tokio::sync::Notify,
    pub(in crate::native_generation) release: tokio::sync::Notify,
    pub(in crate::native_generation) failed: tokio::sync::Notify,
    pub(in crate::native_generation) release_failure: tokio::sync::Notify,
}

#[cfg(test)]
fn preparation_gates() -> &'static Mutex<Vec<(Ticket, Arc<PreparationGate>)>> {
    static GATES: OnceLock<Mutex<Vec<(Ticket, Arc<PreparationGate>)>>> = OnceLock::new();
    GATES.get_or_init(Mutex::default)
}

#[cfg(test)]
pub(in crate::native_generation) fn hold_preparation(ticket: &Ticket) -> Arc<PreparationGate> {
    let gate = Arc::new(PreparationGate::default());
    preparation_gates().lock().unwrap().push((ticket.clone(), gate.clone()));
    gate
}

#[cfg(test)]
pub(super) async fn preparation_pause(ticket: &Ticket, failed: bool) {
    let gate = preparation_gates().lock().unwrap().iter().find(|(entry, _)| entry == ticket).map(|(_, gate)| gate.clone());
    if let Some(gate) = gate {
        if failed {
            gate.failed.notify_one();
            gate.release_failure.notified().await;
            preparation_gates().lock().unwrap().retain(|(entry, _)| entry != ticket);
        } else {
            gate.reached.notify_one();
            gate.release.notified().await;
        }
    }
}

#[cfg(test)]
fn status_wait_observers() -> &'static Mutex<Vec<(Ticket, Arc<tokio::sync::Notify>)>> {
    static OBSERVERS: OnceLock<Mutex<Vec<(Ticket, Arc<tokio::sync::Notify>)>>> = OnceLock::new();
    OBSERVERS.get_or_init(Mutex::default)
}

#[cfg(test)]
pub(in crate::native_generation) fn observe_status_wait(ticket: &Ticket) -> Arc<tokio::sync::Notify> {
    let observer = Arc::new(tokio::sync::Notify::new());
    status_wait_observers().lock().unwrap().push((ticket.clone(), observer.clone()));
    observer
}

#[cfg(test)]
pub(super) fn status_waiting(ticket: &Ticket) {
    let mut observers = status_wait_observers().lock().unwrap();
    if let Some(index) = observers.iter().position(|(entry, _)| entry == ticket) {
        observers.remove(index).1.notify_one();
    }
}

#[cfg(test)]
fn maintenance_check_counts() -> MutexGuard<'static, Vec<(Ticket, usize)>> {
    static CHECKS: OnceLock<Mutex<Vec<(Ticket, usize)>>> = OnceLock::new();
    CHECKS.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
pub(super) fn maintenance_checked(ticket: &Ticket) {
    let mut checks = maintenance_check_counts();
    match checks.iter_mut().find(|(entry, _)| entry == ticket) {
        Some((_, count)) => *count += 1,
        None => checks.push((ticket.clone(), 1)),
    }
}

// The maintenance polls the supervisors of `ticket` ran, so a test waits on its own owner's poll.
#[cfg(test)]
pub(in crate::native_generation) fn maintenance_checks(ticket: &Ticket) -> usize {
    maintenance_check_counts().iter().find(|(entry, _)| entry == ticket).map_or(0, |(_, count)| *count)
}

#[cfg(test)]
fn absence_faults() -> MutexGuard<'static, Vec<Ticket>> {
    static FAULTS: OnceLock<Mutex<Vec<Ticket>>> = OnceLock::new();
    FAULTS.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner)
}

// Fails the next read of whether the begin of `ticket` started anything, as closed admission or a store error would.
#[cfg(test)]
pub(in crate::native_generation) fn fail_absence_read(ticket: &Ticket) { absence_faults().push(ticket.clone()); }

#[cfg(test)]
pub(super) fn absence_read_fails(ticket: &Ticket) -> bool {
    let mut faults = absence_faults();
    faults.iter().position(|entry| entry == ticket).map(|index| faults.remove(index)).is_some()
}

#[cfg(test)]
#[derive(Default)]
pub(in crate::native_generation) struct PublicationGate {
    pub(in crate::native_generation) reached: tokio::sync::Notify,
    pub(in crate::native_generation) observed: tokio::sync::Notify,
    pub(in crate::native_generation) release: tokio::sync::Notify,
}

#[cfg(test)]
fn publication_gates() -> &'static Mutex<Vec<(Ticket, Arc<PublicationGate>)>> {
    static GATES: OnceLock<Mutex<Vec<(Ticket, Arc<PublicationGate>)>>> = OnceLock::new();
    GATES.get_or_init(Mutex::default)
}

#[cfg(test)]
pub(in crate::native_generation) fn hold_publication(ticket: &Ticket) -> Arc<PublicationGate> {
    let gate = Arc::new(PublicationGate::default());
    publication_gates().lock().unwrap().push((ticket.clone(), gate.clone()));
    gate
}

#[cfg(test)]
pub(super) fn publication_observed(ticket: &Ticket) {
    if let Some((_, gate)) = publication_gates().lock().unwrap().iter().find(|(entry, _)| entry == ticket) {
        gate.observed.notify_one();
    }
}

#[cfg(test)]
pub(super) async fn publication_pause(ticket: &Ticket) {
    let gate = publication_gates().lock().unwrap().iter().find(|(entry, _)| entry == ticket).map(|(_, gate)| gate.clone());
    if let Some(gate) = gate {
        gate.reached.notify_one();
        gate.release.notified().await;
        publication_gates().lock().unwrap().retain(|(entry, _)| entry != ticket);
    }
}

// Holds one admitted segment of a ticket, counted from its first segment, before admission or after its work ran.
#[cfg(test)]
#[derive(Default)]
pub(in crate::native_generation) struct SegmentGate {
    pub(in crate::native_generation) reached: tokio::sync::Notify,
    released: Mutex<Option<bool>>,
    resumed: std::sync::Condvar,
}

#[cfg(test)]
impl SegmentGate {
    // `lose` drops the acknowledgement of work that ran, as a lost reply would.
    pub(in crate::native_generation) fn release(&self, lose: bool) {
        *self.released.lock().unwrap() = Some(lose);
        self.resumed.notify_all();
    }

    pub(in crate::native_generation) fn hold(&self) -> bool {
        self.reached.notify_one();
        let released = self.released.lock().unwrap();
        let (released, waited) = self.resumed.wait_timeout_while(released, Duration::from_secs(60), |released| released.is_none()).unwrap();
        assert!(!waited.timed_out(), "segment gate was not released");
        released.unwrap()
    }
}

#[cfg(test)]
#[derive(Default)]
struct SegmentCuts { counts: Vec<(Ticket, usize)>, cuts: Vec<(Ticket, usize, bool, Arc<SegmentGate>)>, wraps: Vec<(Ticket, usize, SegmentWrap)> }

// Runs one admitted segment of a ticket, counted as `hold_segment` counts, in place of its plain work: the wrapper gets
// the admitted store and the work, and its result is the segment's.
#[cfg(test)]
pub(in crate::native_generation) type SegmentWrap = Box<dyn FnOnce(&mut PersistentStore, &mut dyn FnMut(&mut PersistentStore)) -> StoreResult<()> + Send>;

#[cfg(test)]
pub(in crate::native_generation) fn wrap_segment(ticket: &Ticket, index: usize, wrap: SegmentWrap) {
    segment_cuts().wraps.push((ticket.clone(), index, wrap));
}

#[cfg(test)]
fn segment_cuts() -> MutexGuard<'static, SegmentCuts> {
    static CUTS: OnceLock<Mutex<SegmentCuts>> = OnceLock::new();
    CUTS.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
pub(in crate::native_generation) fn hold_segment(ticket: &Ticket, index: usize, after: bool) -> Arc<SegmentGate> {
    let gate = Arc::new(SegmentGate::default());
    segment_cuts().cuts.push((ticket.clone(), index, after, gate.clone()));
    gate
}

#[cfg(test)]
pub(super) struct SegmentCut { after: bool, gate: Option<Arc<SegmentGate>>, lose: bool, pub(super) wrap: Option<SegmentWrap> }

#[cfg(test)]
impl SegmentCut {
    pub(super) fn new(ticket: &Ticket) -> Self {
        let mut cuts = segment_cuts();
        let index = match cuts.counts.iter_mut().find(|(entry, _)| entry == ticket) {
            Some((_, count)) => { *count += 1; *count - 1 }
            None => { cuts.counts.push((ticket.clone(), 1)); 0 }
        };
        let position = cuts.cuts.iter().position(|(entry, at, _, _)| entry == ticket && *at == index);
        let (after, gate) = position.map_or((false, None), |position| { let (_, _, after, gate) = cuts.cuts.remove(position); (after, Some(gate)) });
        let wrap = cuts.wraps.iter().position(|(entry, at, _)| entry == ticket && *at == index).map(|position| cuts.wraps.remove(position).2);
        drop(cuts);
        let mut cut = Self { after, gate, lose: false, wrap };
        if !cut.after { cut.lose = cut.gate.as_ref().is_some_and(|gate| gate.hold()); }
        cut
    }

    pub(super) fn finish(&self) -> bool {
        if self.after { self.gate.as_ref().is_some_and(|gate| gate.hold()) } else { self.lose }
    }
}

#[cfg(test)]
#[derive(Default)]
pub(in crate::native_generation) struct HandoffGate {
    pub(in crate::native_generation) reached: tokio::sync::Notify,
    pub(in crate::native_generation) release: tokio::sync::Notify,
}

#[cfg(test)]
fn handoff_gates() -> &'static Mutex<Vec<(Ticket, bool, Arc<HandoffGate>)>> {
    static GATES: OnceLock<Mutex<Vec<(Ticket, bool, Arc<HandoffGate>)>>> = OnceLock::new();
    GATES.get_or_init(Mutex::default)
}

// Holds the execute caller once, either at an offer it has not yet accepted or right after it accepted one.
#[cfg(test)]
pub(in crate::native_generation) fn hold_handoff(ticket: &Ticket, accepted: bool) -> Arc<HandoffGate> {
    let gate = Arc::new(HandoffGate::default());
    handoff_gates().lock().unwrap().push((ticket.clone(), accepted, gate.clone()));
    gate
}

#[cfg(test)]
async fn handoff_pause(ticket: &Ticket, accepted: bool) {
    let gate = {
        let mut gates = handoff_gates().lock().unwrap();
        gates.iter().position(|(entry, at, _)| entry == ticket && *at == accepted).map(|index| gates.remove(index).2)
    };
    if let Some(gate) = gate {
        gate.reached.notify_one();
        gate.release.notified().await;
    }
}

#[cfg(test)]
fn join_gates() -> &'static Mutex<Vec<(Ticket, Arc<HandoffGate>)>> {
    static GATES: OnceLock<Mutex<Vec<(Ticket, Arc<HandoffGate>)>>> = OnceLock::new();
    GATES.get_or_init(Mutex::default)
}

// Holds the supervisor once, after its preparation joined and before it looks for a stop again.
#[cfg(test)]
pub(in crate::native_generation) fn hold_join(ticket: &Ticket) -> Arc<HandoffGate> {
    let gate = Arc::new(HandoffGate::default());
    join_gates().lock().unwrap().push((ticket.clone(), gate.clone()));
    gate
}

#[cfg(test)]
pub(super) async fn join_pause(ticket: &Ticket) {
    let gate = {
        let mut gates = join_gates().lock().unwrap();
        gates.iter().position(|(entry, _)| entry == ticket).map(|index| gates.remove(index).1)
    };
    if let Some(gate) = gate {
        gate.reached.notify_one();
        gate.release.notified().await;
    }
}

#[cfg(test)]
pub(super) async fn offer_pause(ticket: &Ticket) { handoff_pause(ticket, false).await }

#[cfg(test)]
pub(super) async fn accepted_pause(ticket: &Ticket) { handoff_pause(ticket, true).await }

#[cfg(test)]
pub(in crate::native_generation) fn attach_test_host_port(ticket: &Ticket) -> Arc<HostPort> {
    let mut registry = registry();
    let operation = registry.operations.iter_mut().find(|operation| &operation.ticket == ticket).unwrap();
    operation.host_port.get_or_insert_with(Arc::default).clone()
}

#[cfg(test)]
pub(in crate::native_generation) fn forget_host(ticket: &Ticket) {
    registry().operations.retain(|operation| &operation.ticket != ticket);
}

#[cfg(test)]
pub(in crate::native_generation) fn finished(ticket: &Ticket) -> bool {
    registry().operations.iter().any(|operation| &operation.ticket == ticket && operation.run == Run::Finished)
}

// Whether the host would let another execute claim this ticket.
#[cfg(test)]
pub(in crate::native_generation) fn reserved(ticket: &Ticket) -> bool {
    registry().operations.iter().any(|operation| &operation.ticket == ticket && operation.run == Run::Reserved)
}
