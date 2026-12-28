//! Supervision of a running send and its settlement.

use super::*;

// ---- Owner supervision ----

pub(super) fn finish(claim: &RunClaim, diagnostic: Option<LiveDiagnostic>) {
    update_operation(&claim.scope, &claim.ticket, claim.id, |operation| {
        operation.run = Run::Finished;
        operation.diagnostic_ready = true;
        operation.close_host_ports();
        if diagnostic.is_some() { operation.diagnostic = diagnostic; }
        true
    });
}

// Admission is closed during maintenance, so the live owner hears the signal before any store attempt and the
// decision is persisted once admission reopens.
async fn cancel_for_maintenance<R: Runtime>(app: &AppHandle<R>, scope: &str, ticket: &Ticket) {
    owner::signal(scope, ticket, CancelReason::Lifecycle);
    let ticket = ticket.clone();
    let _ = blocking(app, move |store| service::cancel_generation_for(store, &ticket, CancelReason::Lifecycle)).await;
    changed();
}

async fn settle_later<R: Runtime>(app: &AppHandle<R>, ticket: &Ticket, lifecycle: bool) {
    let mut delay = Duration::from_millis(100);
    let mut attempts = 0;
    while attempts < SETTLE_ATTEMPTS {
        let ticket = ticket.clone();
        let result = blocking(app, move |store| if lifecycle {
            service::cancel_generation_for(store, &ticket, CancelReason::Lifecycle)
        } else {
            service::resolve_owner(store, &ticket)
        }).await;
        changed();
        match result {
            Ok(status) if status.phase.terminal() => return,
            Err(error) if ticket_gone(&error) => return,
            // A receive without its connection lasts until the next one, and the reply waits for it here.
            Err(StoreError::CommitBusy) => {}
            _ => attempts += 1,
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(5));
    }
}

// Publication precedes every terminal status a reader can observe for this claim.
async fn publish(claim: &RunClaim, diagnostic: Option<LiveDiagnostic>) {
    #[cfg(test)]
    publication_pause(&claim.ticket).await;
    update_operation(&claim.scope, &claim.ticket, claim.id, |operation| {
        operation.diagnostic = diagnostic;
        operation.diagnostic_ready = true;
        true
    });
}

// Device maintenance or an abandoning caller stops a preparation before its handoff. The live hard control hears it
// first; a signal that found no lifecycle is repeated, since begin may still be registering one. A lifecycle its
// driver already dropped is not signalled, so a stop it never heard leaves its recovery alone.
#[derive(Default)]
struct Stop { lifecycle: bool, abandoned: bool, heard: bool }

impl Stop {
    fn observe(&mut self, maintenance: &AtomicBool, handoff: &watch::Sender<Handoff>, scope: &str, ticket: &Ticket) {
        self.lifecycle |= maintenance.load(Ordering::Acquire);
        self.abandoned |= matches!(*handoff.borrow(), Handoff::Abandoned);
        if self.requested() && !self.heard {
            self.heard = owner::signal_live(scope, ticket, CancelReason::Lifecycle) != owner::Presence::Absent;
        }
    }

    fn requested(&self) -> bool { self.lifecycle || self.abandoned }
}

// A begin that never entered the store, or a record left with no owner or lifecycle once settled, started nothing.
// `None` is a read that failed, which decides nothing.
async fn absent<R: Runtime>(app: &AppHandle<R>, scope: &str, ticket: &Ticket, entered: &AtomicBool) -> Option<bool> {
    if !entered.load(Ordering::Acquire) { return Some(true); }
    let (scope, requested) = (scope.to_owned(), ticket.clone());
    let read = blocking(app, move |store| {
        #[cfg(test)]
        if absence_read_fails(&requested) { return Err(invalid("synthetic-absence-read")); }
        service::resolve_owner(store, &requested)?;
        Ok(store.generation_status(&requested)?.phase == Phase::Reserved && store.generation_preparing(&requested)?.is_none()
            && store.generation_execution(&requested)?.is_none() && !owner::registered(&scope, &requested))
    }).await;
    match read {
        Ok(absent) => Some(absent),
        // An expired journal leaves no ticket to return.
        Err(error) if ticket_gone(&error) => Some(false),
        Err(_) => None,
    }
}

// Decides an absence that a failed read left open, within the settlement bound.
async fn absent_later<R: Runtime>(app: &AppHandle<R>, scope: &str, ticket: &Ticket, entered: &AtomicBool) -> bool {
    let mut delay = Duration::from_millis(100);
    for _ in 0..SETTLE_ATTEMPTS {
        tokio::time::sleep(delay).await;
        if let Some(absent) = absent(app, scope, ticket, entered).await { return absent; }
        delay = (delay * 2).min(Duration::from_secs(5));
    }
    false
}

// Ends a preparation that may have started nothing. Only an established absence (a full owner registry, closed
// admission) returns the ticket to Reserved, before the caller hears the error, so the caller can execute again or
// cancel. A failed read keeps the claim until a later read decides, so an untouched ticket is not left finished while
// its record stays Reserved.
async fn conclude_unstarted<R: Runtime>(app: &AppHandle<R>, ticket: &Ticket, entered: &AtomicBool, mut claim: RunClaim,
    release: &Release, error: StoreError, lifecycle: bool, diagnostic: Option<LiveDiagnostic>) {
    let absence = absent(app, &claim.scope, ticket, entered).await;
    if absence == Some(true) {
        claim.durable = false;
        drop(claim);
        release.release(Some(error));
        return;
    }
    release.release(Some(error));
    publish(&claim, diagnostic).await;
    if absence.is_none() && absent_later(app, &claim.scope, ticket, entered).await {
        claim.durable = false;
        return;
    }
    settle_later(app, ticket, lifecycle).await;
    finish(&claim, None);
}

// Owns the claim from before the first owned begin: preparation, maintenance, the caller handoff, the accepted owner,
// recovery and publication. A preparation that ends without a ready offer releases the caller to the stored phase.
pub(super) async fn supervise<R: Runtime>(app: AppHandle<R>, ticket: Ticket, host: OwnerHost, mut claim: RunClaim,
    handoff: Arc<watch::Sender<Handoff>>, detached: Arc<AtomicBool>) {
    // Dropped on every exit, including a panic, so an attached caller is never left waiting.
    let release = Release(handoff.clone());
    let scope = claim.scope.clone();
    // Registered before begin, so maintenance that starts while a segment is admitted still reaches this owner.
    let maintenance = Arc::new(AtomicBool::new(false));
    if let Err(error) = app.state::<PersistentStoreState>().cancel_on_device_maintenance(&maintenance) {
        // Nothing began, so the ticket returns to Reserved and the caller can execute again or cancel.
        drop(claim);
        release.release(Some(error));
        return;
    }
    let entered = Arc::new(AtomicBool::new(false));
    let access: Arc<dyn OwnerStore> = Arc::new(AdmittedStore { app: app.clone(), entered: entered.clone(), #[cfg(test)] ticket: ticket.clone() });
    // A begin may be in flight from here, so only an established absence returns the ticket to Reserved.
    claim.durable = true;
    let claim_id = claim.id;
    let listener_notice = |slot: fn(&mut ListenerNotices) -> &mut Option<RequestListenerNotice>| -> RequestListenerNoticeSink {
        let (scope, ticket) = (scope.clone(), ticket.clone());
        Arc::new(move |notice| {
            update_operation(&scope, &ticket, claim_id, |operation| {
                if operation.run != Run::Running { return false; }
                let notice = match notice {
                    RequestListenerNotice::Trigger { name, message } => {
                        // A trigger in a loop, or a preparation that starts again, repeats its error.
                        let text = handler_error(&name, &message);
                        if operation.tool_alerts.len() >= MAX_SCRIPT_ALERTS || operation.tool_alerts.contains(&text) { return false; }
                        operation.tool_alerts.push(text);
                        return true;
                    }
                    notice => notice,
                };
                // The initiating renderer presents one transient notice per listener phase. An error, which names the
                // fault, follows a time limit.
                let slot = slot(&mut operation.lua_notices);
                if matches!((&*slot, &notice), (Some(RequestListenerNotice::Error { .. }), _) | (Some(_), RequestListenerNotice::Timeout)) {
                    return false;
                }
                *slot = Some(notice);
                true
            });
        })
    };
    let host = host.with_listener_notices(
        listener_notice(|notices| &mut notices.request),
        listener_notice(|notices| &mut notices.output),
        listener_notice(|notices| &mut notices.output_trigger),
    );
    let host = host.with_regex_notice({
        let (scope, ticket) = (scope.clone(), ticket.clone());
        Arc::new(move || update_operation(&scope, &ticket, claim_id, |operation| {
            if operation.run != Run::Running || operation.lua_notices.regex_timeout { return false; }
            operation.lua_notices.regex_timeout = true;
            true
        }))
    });
    let host = host.with_redraw({
        let (scope, ticket) = (scope.clone(), ticket.clone());
        Arc::new(move |row| update_operation(&scope, &ticket, claim_id, |operation| {
            if operation.run != Run::Running { return false; }
            operation.redraw.push(row);
            true
        }))
    });
    let host = host.with_process_emotions({
        let (scope, ticket) = (scope.clone(), ticket.clone());
        Arc::new(move |names| update_operation(&scope, &ticket, claim_id, |operation| {
            if operation.run == Run::Running { operation.process_emotions = names; }
            false // The preparation or terminal status already wakes readers.
        }))
    });
    let speech = {
        let (scope, ticket) = (scope.clone(), ticket.clone());
        Arc::new(move |text: String, streamed: bool| update_operation(&scope, &ticket, claim_id, |operation| {
            // A status shows it only once the reply is committed, so readers need no wake for it.
            if operation.run == Run::Running { Arc::make_mut(&mut operation.speech).push(RouteSpeech { text, streamed }); }
            false
        }))
    };
    let mut host = host.with_speech(speech).with_inlays(app.clone()).with_inlay_writer(app.clone()).with_lua_request(app.clone());
    #[cfg(test)]
    { host.openai_test_url = app.try_state::<OpenAiTestUrl>().map(|url| url.inner().0.clone()); }
    let (embedding, plugins, mut renderer) = registry().find(&scope, &ticket).filter(|operation| operation.claim_id == claim.id)
        .map(|operation| {
            host.ban_updates = operation.ban_updates.as_ref().map(|slot| (slot.receiver.clone(), slot.renderer_reset.clone()));
            (operation.preparation_host_port.clone(), operation.host_port.clone(),
                operation.ban_updates.as_ref().map(|slot| slot.renderer_reset.clone()))
        }).unwrap_or_default();
    let live_port = embedding.as_ref().filter(|slot| slot.renderer_live()).map(|slot| slot.port.clone());
    let preparation_started = std::time::Instant::now();
    let mut preparing = tokio::spawn(service::prepare_ready_ollama_async(ticket.clone(), host, access.clone(), detached, live_port, plugins.clone()));
    let mut updates = handoff.subscribe();
    let mut stop = Stop::default();
    let joined = loop {
        if let Some(slot) = &embedding { slot.renderer_live(); }
        if let Some(port) = &plugins { port.observe_document(); }
        if renderer.as_ref().is_some_and(|reset| reset.load(Ordering::Acquire)) {
            renderer = None;
            update_operation(&scope, &ticket, claim_id, |operation| {
                // Wake any waiting auxiliary call but keep the last accepted edit for the main request.
                if let Some(slot) = &mut operation.ban_updates { slot.updates = None; }
                false
            });
        }
        stop.observe(&maintenance, &handoff, &scope, &ticket);
        tokio::select! {
            joined = &mut preparing => break joined,
            _ = updates.changed() => {}
            _ = tokio::time::sleep(MAINTENANCE_POLL) => {
                #[cfg(test)]
                maintenance_checked(&ticket);
            }
        }
    };
    let stage1 = u64::try_from(preparation_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if !matches!(&joined, Ok(Ok(ReadyPreparation::Ready(ready))) if ready.keeps_embedding_port()) {
        if let Some(slot) = embedding { slot.port.close(); }
    }
    #[cfg(test)]
    join_pause(&ticket).await;
    stop.observe(&maintenance, &handoff, &scope, &ticket);
    let (source, joined, diagnostic) = match joined {
        Ok(Ok(ReadyPreparation::Ready(mut ready))) => {
            // An edit can read the preparing status before promotion and publish afterwards.
            // Take its final value under the same registry lock that acknowledges edits.
            update_operation(&scope, &ticket, claim_id, |operation| {
                if let Some(slot) = operation.ban_updates.take() {
                    ready.apply_ban_updates(Some(&slot.receiver));
                }
                false
            });
            // Offered only to an attached caller; nothing dispatches before it accepts.
            let offered = handoff.send_if_modified(|state| {
                if !matches!(state, Handoff::Attached) { return false; }
                *state = Handoff::Offered;
                true
            });
            let accepted = offered && loop {
                let decided = match &*updates.borrow_and_update() { Handoff::Accepted => Some(true), Handoff::Abandoned => Some(false), _ => None };
                if let Some(accepted) = decided { break accepted; }
                stop.observe(&maintenance, &handoff, &scope, &ticket);
                tokio::select! {
                    _ = updates.changed() => {}
                    _ = tokio::time::sleep(MAINTENANCE_POLL) => {}
                }
            };
            if accepted { return supervise_ready(app, ticket, ready, access, maintenance, stop.lifecycle, claim, stage1).await; }
            // An abandoned offer never dispatches; recovery settles the dropped lifecycle as a cancellation.
            stop.observe(&maintenance, &handoff, &scope, &ticket);
            drop(ready);
            publish(&claim, None).await;
            settle_later(&app, &ticket, stop.lifecycle).await;
            finish(&claim, None);
            return;
        }
        Ok(Ok(result @ (ReadyPreparation::Existing(_) | ReadyPreparation::Failed { .. }))) => {
            let (status, diagnostic) = match result {
                ReadyPreparation::Existing(status) => (status, None),
                ReadyPreparation::Failed { status, error } => (status, preparation_live_diagnostic(Some(error))),
                ReadyPreparation::Ready(_) => unreachable!(),
            };
            if status.phase == Phase::Reserved {
                // Begin found the caller gone before its lifecycle could hear the signal. A caller still attached is told
                // so, since a Reserved success would leave it waiting for a phase that never comes.
                return conclude_unstarted(&app, &ticket, &entered, claim, &release, invalid("preparation-not-started"), stop.lifecycle, None).await;
            }
            // The caller reads the stored phase, so an interrupted preparation is never reported as failed.
            release.release(None);
            publish(&claim, diagnostic).await;
            if !status.phase.terminal() || status.pending_commit { settle_later(&app, &ticket, stop.lifecycle).await; }
            finish(&claim, None);
            return;
        }
        Ok(Err(error)) => (error.source, true, preparation_live_diagnostic(error.diagnostic)),
        // A panicked driver may leave segment work behind, so its lifecycle stays a generic recovery obligation.
        Err(_) => (invalid("preparation-stopped"), false, None),
    };
    // A joined driver holds no work, so a stop its live lifecycle heard settles as that cancellation, not as a loss. Only
    // a live lifecycle is signalled, so a stop first seen once it was gone leaves the loss to recovery, and the stop
    // the lifecycle heard is already recorded for it.
    if joined && stop.requested() { owner::retain_joined_preparing_hard(&scope, &ticket); }
    #[cfg(test)]
    preparation_pause(&ticket, true).await;
    conclude_unstarted(&app, &ticket, &entered, claim, &release, source, false, diagnostic).await;
}

async fn supervise_ready<R: Runtime>(app: AppHandle<R>, ticket: Ticket, mut ready: ReadyOllama, access: Arc<dyn OwnerStore>,
    maintenance: Arc<AtomicBool>, lifecycle: bool, claim: RunClaim, stage1: u64) {
    let scope = claim.scope.clone();
    let plugins = registry().find(&scope, &ticket).filter(|operation| operation.claim_id == claim.id)
        .and_then(|operation| operation.host_port.clone());
    ready.attach_host_port(|| plugins.clone());
    #[cfg(test)]
    if let Some(url) = app.try_state::<OpenAiTestUrl>() { ready.set_openai_direct_test_url(url.inner().0.clone()); }
    #[cfg(test)]
    if let Some(origin) = app.try_state::<NovelListTestOrigin>() { ready.set_novellist_test_origin(&origin.inner().0); }
    if let Some(registry) = app.try_state::<crate::native_mcp::McpOwner>() {
        ready.attach_tools(registry.inner().clone());
        let (scope, ticket, id) = (scope.clone(), ticket.clone(), claim.id);
        ready.set_tool_alert_sink(Arc::new(move |message| {
            update_operation(&scope, &ticket, id, |operation| {
                operation.tool_alerts.push(message);
                true
            });
        }));
    }
    let output_embedding = if ready.keeps_embedding_port() {
        registry().find(&scope, &ticket).filter(|operation| operation.claim_id == claim.id)
            .and_then(|operation| operation.preparation_host_port.clone())
    } else { None };
    let mut lifecycle = lifecycle || maintenance.load(Ordering::Acquire);
    if lifecycle { cancel_for_maintenance(&app, &scope, &ticket).await; }
    #[cfg(all(test, target_os = "windows"))]
    let observation = crate::ollama_ui_verification::controller::capture(&app, &ticket);
    #[cfg(not(all(test, target_os = "windows")))]
    let mut running = tokio::spawn(owner::execute_ready_ollama(ready, access, OwnerLimits::production()));
    #[cfg(all(test, target_os = "windows"))]
    let mut running = tokio::spawn(async move {
        let execution = owner::execute_ready_ollama(ready, access, OwnerLimits::production());
        crate::ollama_ui_verification::adapters::owner_scope(observation, execution).await
    });
    let mut execution = loop {
        tokio::select! {
            joined = &mut running => break joined.ok(),
            _ = tokio::time::sleep(MAINTENANCE_POLL), if !lifecycle => {
                if let Some(slot) = &output_embedding { slot.renderer_live(); }
                if let Some(port) = &plugins { port.observe_document(); }
                if maintenance.load(Ordering::Acquire) {
                    lifecycle = true;
                    cancel_for_maintenance(&app, &scope, &ticket).await;
                }
                #[cfg(test)]
                maintenance_checked(&ticket);
            }
        }
    };
    drop(maintenance);
    let pending = execution.as_ref().is_none_or(|execution| execution.result.is_err());
    // A deferred commit can still settle on this document. Only report() exposes completed work.
    let emotion_view = execution.as_mut().and_then(|execution| match &execution.result {
        Ok(status) if status.phase.terminal() && status.phase != Phase::Completed && !status.pending_commit => None,
        _ => execution.emotion_view.take(),
    });
    let emotions = execution.as_mut().filter(|execution| execution.output.is_some())
        .map(|execution| std::mem::take(&mut execution.emotions)).unwrap_or_default();
    let stream_emotions = execution.as_mut().and_then(|execution| execution.stream_emotions.take());
    let unresolved_stream_emotions = execution.as_mut().and_then(|execution| execution.unresolved_stream_emotions.take());
    // The phase decides the outcome; the diagnostic only explains a failure and carries the live SDK text.
    let diagnostic = execution.and_then(|execution| {
        let diagnostic = execution.diagnostic?;
        Some(LiveDiagnostic {
            failure: diagnostic.failure, sdk_message: diagnostic.message.map(|units| String::from_utf16_lossy(&units)),
            prefix: diagnostic.prefix, error_info: execution.error_info.map(|info| owner::ErrorInfo { stage1, ..info }),
        })
    });
    // Readers wait for publication, so the names are in place before any terminal status shows.
    if emotion_view.is_some() || !emotions.is_empty() || stream_emotions.is_some() || unresolved_stream_emotions.is_some() {
        update_operation(&claim.scope, &claim.ticket, claim.id, |operation| {
            if let Some(pending) = emotion_view.filter(|_| !operation.renderer_reset.load(Ordering::Acquire)) {
                let port = pending.page_calls().then(|| Arc::new(HostPort::for_page(operation.renderer_reset.clone()).with_mcp()));
                operation.emotion_view = Some(EmotionView { port, embedding: pending.embedding(), pending: Some(pending), active: None });
            }
            operation.emotions = emotions;
            operation.stream_emotions = stream_emotions;
            operation.unresolved_stream_emotions = unresolved_stream_emotions;
            false
        });
    }
    publish(&claim, diagnostic.clone()).await;
    if pending || lifecycle {
        settle_later(&app, &ticket, lifecycle).await;
    }
    finish(&claim, diagnostic);
}
