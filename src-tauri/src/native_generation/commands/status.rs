//! Stop, status, stream, witness and proof of a send.

use super::*;

#[cfg(test)]
pub(crate) async fn cancel<R: Runtime>(app: AppHandle<R>, ticket: Ticket, reason: CancelReason) -> StoreResult<RouteStatus> {
    cancel_with_policy(app, ticket, reason, false, None).await
}

/// What leaves a send as it is instead of cancelling it.
#[derive(Clone, Copy)]
enum Unless { Replied, Dispatched }

pub(in crate::native_generation) async fn cancel_with_policy<R: Runtime>(app: AppHandle<R>, ticket: Ticket, reason: CancelReason, before_reply: bool,
    on_screen: Option<bool>) -> StoreResult<RouteStatus> {
    cancel_unless(app, ticket, reason, before_reply.then_some(Unless::Replied), on_screen).await
}

/// Cancels a send whose request has not left. The status says `issued` for one that has, which goes on.
pub(in crate::native_generation) async fn cancel_unsent<R: Runtime>(app: AppHandle<R>, ticket: Ticket, reason: CancelReason) -> StoreResult<RouteStatus> {
    cancel_unless(app, ticket, reason, Some(Unless::Dispatched), None).await
}

async fn cancel_unless<R: Runtime>(app: AppHandle<R>, ticket: Ticket, reason: CancelReason, unless: Option<Unless>, on_screen: Option<bool>)
    -> StoreResult<RouteStatus> {
    if let Some(on_screen) = on_screen.filter(|_| reason == CancelReason::User && unless.is_none()) {
        let requested = ticket.clone();
        let live = blocking(&app, move |store| Ok(owner::stream_output(&owner::scope(store)?, &requested))).await?;
        if let Some(live) = live { live.stop(on_screen, owner::STREAM_STOP_LIMIT).await; }
    }
    let requested = ticket.clone();
    #[cfg(all(test, target_os = "windows"))]
    let observation = crate::ollama_ui_verification::controller::capture(&app, &ticket);
    let renderer = app.clone();
    let signalled = blocking(&app, move |store| {
        let mut request = || match unless {
            Some(Unless::Replied) if reason == CancelReason::User => service::cancel_before_reply(store, &requested),
            Some(Unless::Dispatched) => service::cancel_before_dispatch(store, &requested, reason),
            _ => service::cancel_generation_for(store, &requested, reason).map(Some),
        };
        #[cfg(all(test, target_os = "windows"))]
        let status = crate::ollama_ui_verification::adapters::cancel_scope(observation, &mut request)?;
        #[cfg(not(all(test, target_os = "windows")))]
        let status = request()?;
        let Some(status) = status else { return Ok(false) };
        // Stop can reach the store just after Normal, before the page has seen the terminal reply.
        if reason == CancelReason::User && status.phase.terminal() && store.generation_reroll_pending(&requested)? {
            if let Some(document) = copy_document(&renderer.state::<PersistentStoreState>())?.filter(|id| !id.is_empty()) {
                if !store.generation_reroll_detached(&requested, &document)? {
                    store.generation_finish_reroll(&requested, RerollAction::Release, &document)?;
                }
            }
        }
        if status.phase.terminal() || reason != CancelReason::User {
            let scope = owner::scope(store)?;
            if let Some(operation) = registry().find(&scope, &requested) {
                if status.phase.terminal() && operation.run == Run::Reserved { operation.close_host_ports(); }
                let finish = reason == CancelReason::User && operation.emotion_view.as_ref()
                    .is_some_and(|view| view.embedding && view.active.is_some());
                if !finish {
                    operation.renderer_reset.store(true, Ordering::Release);
                    operation.emotion_view = None;
                }
            }
        }
        Ok(true)
    }).await?;
    if !signalled {
        return wait_for_publication(&app, &ticket, |store, ticket| report(store, ticket, false)).await;
    }
    changed();
    read_published(&app, &ticket).await
}

#[cfg(test)]
pub(crate) async fn status<R: Runtime>(app: AppHandle<R>, ticket: Ticket, wait_ms: Option<u64>) -> StoreResult<RouteStatus> {
    status_after(app, ticket, wait_ms, None).await
}

pub(crate) struct DeliveredReply {
    pub(crate) replace_tail: bool,
    pub(crate) text: Arc<str>,
    pub(crate) time: u64,
}

pub(crate) fn delivered_reply(store: &PersistentStore, ticket: &Ticket, sequence: DecimalU64,
    character_id: &str, conversation_id: &str, chat_id: &str) -> StoreResult<Option<DeliveredReply>> {
    let scope = owner::scope(store)?;
    let Some(live) = owner::stream_output(&scope, ticket) else { return Ok(None) };
    let registered = registry().find(&scope, ticket).and_then(|operation| operation.target.clone());
    let target = match registered {
        Some(target) => target,
        None => {
            let Target { character_id, conversation_id, library_identity, .. } = store.generation_target(ticket)?;
            TargetIds { character_id, conversation_id, library_identity }
        }
    };
    if target.character_id != character_id || target.conversation_id != conversation_id
        || target.library_identity != store.library_identity()? { return Ok(None); }
    let status = store.generation_status(ticket)?;
    let tail = streamed_tail_id(&status);
    if status.phase != Phase::Running || status.defer_streaming_display || tail.unwrap_or(&status.message_id) != chat_id { return Ok(None); }
    Ok(owner::delivered_text(&scope, ticket, &live, sequence.0).map(|text| DeliveredReply {
        text, time: status.message_time, replace_tail: tail.is_some(),
    }))
}

pub(crate) async fn stream<R: Runtime>(app: AppHandle<R>, ticket: Ticket, have: Option<DecimalU64>, wait_ms: Option<u64>,
    seen_emotions: Option<u64>) -> StoreResult<StreamUpdate> {
    let selected = blocking_renderer(&app, move |store| {
        let scope = owner::scope(store)?;
        let Some(live) = owner::stream_output(&scope, &ticket) else {
            store.generation_status(&ticket)?;
            return Ok(None);
        };
        let registered = registry().find(&scope, &ticket).and_then(|operation| operation.target.as_ref())
            .map(|target| target.library_identity.clone());
        let library = match registered {
            Some(library) => library,
            None => store.generation_target(&ticket)?.library_identity,
        };
        Ok((store.library_identity()? == library).then_some((live, scope, library)))
    }).await?;
    let Some((live, scope, library)) = selected else { return Ok(StreamUpdate::closed()) };
    let wait = Duration::from_millis(wait_ms.unwrap_or(0).min(MAX_STATUS_WAIT_MS));
    let update = live.read(have.map(|value| value.0), wait, seen_emotions).await;
    // The store can be replaced after the lookup. Recheck its identity before releasing the reply.
    if !blocking_renderer(&app, move |store| Ok(owner::scope(store)? == scope && store.library_identity()? == library)).await? {
        return Ok(StreamUpdate::closed());
    }
    Ok(update)
}

pub(crate) async fn status_after<R: Runtime>(app: AppHandle<R>, ticket: Ticket, wait_ms: Option<u64>, after: Option<StatusObservation>) -> StoreResult<RouteStatus> {
    let wait = Duration::from_millis(wait_ms.unwrap_or(0).min(MAX_STATUS_WAIT_MS));
    let deadline = tokio::time::Instant::now() + wait;
    let mut updates = changes().subscribe();
    let first = wait_for_publication(&app, &ticket, |store, ticket| {
        let scope = owner::scope(store)?;
        let ports = registry().find(&scope, ticket).map(|operation|
            [operation.host_port.clone(), operation.preparation_host_port.as_ref().map(|slot| slot.port.clone())]);
        for port in ports.into_iter().flatten().flatten() { port.page_runs(); }
        read(store, ticket)
    }).await?;
    let status_changed = after.is_some_and(|after| {
        let mut observed = StatusObservation::from(&first);
        if after.streaming.is_none() { observed.streaming = None; }
        after != observed
    });
    if wait.is_zero() || first.phase.terminal() || status_changed { return Ok(first); }
    #[cfg(test)]
    status_waiting(&ticket);
    loop {
        if tokio::time::timeout_at(deadline, updates.changed()).await.is_err() {
            return read_published(&app, &ticket).await;
        }
        let latest = read_published(&app, &ticket).await?;
        if latest != first { return Ok(latest); }
    }
}

pub(crate) async fn active<R: Runtime>(app: AppHandle<R>) -> StoreResult<Vec<RouteStatus>> {
    let (records, scope, library) = blocking(&app, move |store| {
        let library = store.library_identity()?;
        let records = service::active_generations(store)?.into_iter()
            .filter(|record| record.library_identity == library && record.phase != Phase::Reserved).collect::<Vec<_>>();
        Ok((records, owner::scope(store)?, library))
    }).await?;
    let mut statuses = Vec::new();
    for record in records {
        let running = record.phase == Phase::Running;
        // The renderer installs its guard before status can turn a foreign checkpoint into a library write.
        // A lost active-list response can then be retried without losing a newly committed row.
        let renderer = app.clone();
        let result = wait_for_publication(&app, &record.ticket, move |store, ticket| {
            let (mut status, publishing) = if running || store.generation_reroll_pending(ticket)? {
                report(store, ticket, false)?
            } else { read(store, ticket)? };
            if status.reroll_pending {
                if store.generation_target(ticket)?.binding_authority != store.lww_binding_authority()? {
                    return Err(invalid("stale-reroll"));
                }
                let document = copy_document(&renderer.state::<PersistentStoreState>())?
                    .filter(|id| !id.is_empty()).ok_or_else(|| invalid("store-unavailable"))?;
                status.reroll_detached = store.generation_reroll_detached(ticket, &document)?;
            }
            if !publishing {
                // Preparation can outlive its renderer. Hold its record fields until dispatch too.
                status.output_record_keys = if status.phase == Phase::Running && status.dispatch == RouteDispatch::None {
                    store.generation_record_units(ticket)?
                } else {
                    store.generation_output_record_units(ticket)?
                };
            }
            Ok((status, publishing))
        }).await;
        match result {
            // A send that settled during the listing may have committed only effects, including a tool call.
            Ok(mut status) if status.phase == Phase::Running || status.pending_commit || status.reroll_pending
                || (running && status.committed_revision.is_some()) => {
                if status.phase == Phase::Running && !status.streaming && status.cancel_decision.is_none() && status.output == RouteOutput::None {
                    if let Some(operation) = registry().find(&scope, &status.ticket) {
                        status.ban_characterset = operation.active_bans.clone().unwrap_or_default();
                    }
                }
                statuses.push(status);
            }
            Ok(_) => {}
            Err(error) if ticket_gone(&error) || is_code(&error, "stale-reroll") => {}
            Err(error) => return Err(error),
        }
    }
    if !statuses.is_empty() && !blocking(&app, move |store| Ok(owner::scope(store)? == scope && store.library_identity()? == library)).await? {
        statuses.clear();
    }
    Ok(statuses)
}

pub(crate) async fn finish_reroll<R: Runtime>(app: AppHandle<R>, request: FinishRerollRequest) -> StoreResult<FinishRerollResult> {
    let epoch = app.state::<PersistentStoreState>().renderer_dispatch_epoch()?;
    let result = tokio::task::spawn_blocking(move || {
        let FinishRerollRequest { ticket, document, action } = request;
        let state = app.state::<PersistentStoreState>();
        let permit = state.admit_renderer_operation_dispatched_at(epoch)?;
        let mut store = state.open_admitted_native_job_store(&permit)?;
        let target = store.generation_target(&ticket)?;
        if target.library_identity != store.library_identity()? || target.binding_authority != store.lww_binding_authority()? {
            return Err(invalid("stale-target"));
        }
        if document.is_empty() || copy_document(&state)?.as_deref() != Some(document.as_str()) {
            return Err(invalid("renderer-document"));
        }
        let (revision, retained) = match store.generation_finish_reroll(&ticket, action, &document)? {
            RerollDisposition::Pending => return Ok(FinishRerollResult::Pending),
            RerollDisposition::Released => return Ok(FinishRerollResult::Released),
            RerollDisposition::Issued { .. } => return Err(StoreError::CommitBusy),
            RerollDisposition::Projected(receipt) => (receipt.revision, false),
            RerollDisposition::Retained(receipt) => (receipt.revision, true),
        };
        let Target { character_id, conversation_id, .. } = target;
        let key = |parts: &[&str]| UnitKey::new(parts).map(|key| key.as_str().to_owned()).map_err(|_| invalid("unit-key"));
        let recovery = key(&["conversation", &character_id, &conversation_id, "rerollRecovery"])?;
        if retained {
            Ok(FinishRerollResult::Retained { revision, character_id, conversation_id, affected_unit_keys: vec![recovery] })
        } else {
            let messages = key(&["messages", &character_id, &conversation_id])?;
            Ok(FinishRerollResult::Projected { revision, character_id, conversation_id, affected_unit_keys: vec![messages, recovery] })
        }
    }).await.unwrap_or_else(|_| Err(invalid("worker-stopped")));
    changed();
    result
}

/// A proof with the reads that its page takes the commits over from.
pub(crate) async fn proof_for_takeover<R: Runtime>(app: AppHandle<R>, ticket: Ticket, normalization: Option<NormalizationInput>,
    request: Option<TakeoverRequest>) -> StoreResult<WithTakeover<Proof>> {
    let proof = proof(app.clone(), ticket, normalization).await?;
    if request.is_none() { return Ok(WithTakeover::none(proof)); }
    tokio::task::spawn_blocking(move || {
        let state = app.state::<PersistentStoreState>();
        Ok(match state.admit_renderer_operation() {
            Ok(permit) => WithTakeover::new(&state, &permit, request, proof, |proof| Some((proof.revision, &proof.affected_unit_keys))),
            Err(_) => WithTakeover::none(proof),
        })
    }).await.unwrap_or_else(|_| Err(invalid("worker-stopped")))
}

// Leases belong to the renderer's own store, so the witness and the projection read that store, not a job store.
fn with_renderer_store<R: Runtime, T>(app: &AppHandle<R>, work: impl FnOnce(&PersistentStore) -> StoreResult<T>) -> StoreResult<T> {
    with_store_if_ready(&app.state::<PersistentStoreState>(), work)?.ok_or_else(|| invalid("store-unavailable"))
}

pub(super) async fn blocking_renderer<R: Runtime, T: Send + 'static>(app: &AppHandle<R>, work: impl FnOnce(&PersistentStore) -> StoreResult<T> + Send + 'static) -> StoreResult<T> {
    let app = app.clone();
    tokio::task::spawn_blocking(move || with_renderer_store(&app, work)).await.unwrap_or_else(|_| Err(invalid("worker-stopped")))
}

pub(crate) async fn capture_witness<R: Runtime>(app: AppHandle<R>, ticket: Ticket, original: Lease, indices: Vec<usize>) -> StoreResult<Witness> {
    tokio::task::spawn_blocking(move || with_renderer_store(&app, |store| {
        service::capture_normalization_witness(store, &ticket, &original.into(), &indices).map(Witness::from)
    })).await.unwrap_or_else(|_| Err(invalid("worker-stopped")))
}

fn normalization_receipt_proof(receipt: &NormalizationReceipt) -> NormalizationReceiptProof {
    NormalizationReceiptProof { request_id: receipt.request_id.clone(), intent_digest: receipt.intent_digest.clone(), receipt_revision: receipt.receipt_revision }
}

fn output_receipt_proof(receipt: &OutputReceipt) -> OutputReceiptProof {
    OutputReceiptProof { request_id: receipt.request_id.clone(), intent_digest: receipt.intent_digest.clone(), receipt_revision: receipt.receipt_revision,
        source_sequence: DecimalU64(receipt.source_sequence), output_hash: receipt.output_hash.clone() }
}

fn id_delta(row: &NormalizedResidentRow) -> IdDelta {
    IdDelta { original_index: row.original_index, current_index: row.current_index, original_row_hash: row.original_row_hash.clone(),
        original_id_state: (&row.original_id_state).into(), assigned_id: row.assigned_id.clone() }
}

/// How long a proof waits for an open commit of a running send.
const OPEN_COMMIT_WAIT: Duration = Duration::from_secs(2);

pub(crate) async fn proof<R: Runtime>(app: AppHandle<R>, ticket: Ticket, normalization: Option<NormalizationInput>) -> StoreResult<Proof> {
    let mut updates = changes().subscribe();
    let deadline = tokio::time::Instant::now() + OPEN_COMMIT_WAIT;
    let (status, normalization_evidence, output, effects, revision) = loop {
        let read_ticket = ticket.clone();
        let ((status, publishing), normalization, output, effects, revision) = blocking(&app, move |store| loop {
            let revision = store.revision()?;
            let (mut status, publishing) = read(store, &read_ticket)?;
            if !status.phase.terminal() {
                status.output_record_keys = if status.dispatch == RouteDispatch::Issued { store.generation_output_record_units(&read_ticket)? }
                    else { store.generation_record_units(&read_ticket)? };
            }
            let normalization = service::resolve_normalization(store, &read_ticket)?.evidence;
            let output = service::owner_status(store, &read_ticket)?.output;
            let effects = store.generation_effects_evidence(&read_ticket)?;
            // A commit in between may be the send's own, whose units the evidence before it does not name.
            if store.revision()? == revision { return Ok(((status, publishing), normalization, output, effects, revision)); }
        }).await?;
        if !publishing {
            match effects {
                Some(effects) => break (status, normalization, output, effects, revision),
                None if status.phase.terminal() || tokio::time::Instant::now() >= deadline => return Err(invalid("proof-unavailable")),
                // The send has a commit open, which it records in a moment.
                None => { let _ = tokio::time::timeout(Duration::from_millis(25), updates.changed()).await; }
            }
            continue;
        }
        #[cfg(test)]
        publication_observed(&ticket);
        let _ = updates.changed().await;
    };
    let at = if status.phase.terminal() { phase_name(&status.phase) }
        else if status.dispatch == RouteDispatch::Issued { "issued" }
        else { "preparing" };
    let mapping = match normalization {
        Some(NormalizationInput { witness, original, current }) => {
            let (ticket, witness) = (ticket.clone(), NormalizationWitness::from(witness));
            let app = app.clone();
            Some(tokio::task::spawn_blocking(move || with_renderer_store(&app, |store| {
                service::project_normalization(store, &ticket, &witness, &original.into(), &current.into())
            })).await.unwrap_or_else(|_| Err(invalid("worker-stopped")))?.mapping)
        }
        None => None,
    };
    let messages = UnitKey::new(&["messages", status.character_id.as_str(), status.conversation_id.as_str()]).map_err(|_| invalid("unit-key"))?.as_str().to_owned();
    let mut affected_unit_keys = effects.affected_unit_keys;
    let (normalization_receipt, id_deltas, mapping_unavailable) = match &normalization_evidence {
        NormalizationEvidence::NoIdEffects => (None, Some(Vec::new()), false),
        NormalizationEvidence::Verified(receipt) => {
            if !affected_unit_keys.contains(&messages) { affected_unit_keys.push(messages.clone()); }
            match &mapping {
                Some(NormalizationMapping::Mapped(projection)) => (Some(normalization_receipt_proof(receipt)), Some(projection.rows.iter().map(id_delta).collect()), false),
                Some(NormalizationMapping::NoIdEffects) => (Some(normalization_receipt_proof(receipt)), Some(Vec::new()), false),
                Some(NormalizationMapping::Unavailable(_)) | None => (Some(normalization_receipt_proof(receipt)), None, true),
            }
        }
        // Effects that cannot be certified here still name their unit, so adoption refreshes it.
        NormalizationEvidence::Recorded(_) | NormalizationEvidence::Pending | NormalizationEvidence::Unknown => {
            if !affected_unit_keys.contains(&messages) { affected_unit_keys.push(messages.clone()); }
            (None, None, true)
        }
    };
    let output_receipt = match &output { OutputState::Committed(receipt) => Some(output_receipt_proof(receipt)), _ => None };
    if !matches!(output, OutputState::None) {
        if !affected_unit_keys.contains(&messages) { affected_unit_keys.push(messages); }
        for field in ["scriptstate", "note", "authorNotePreset"] {
            let key = UnitKey::new(&["conversation", &status.character_id, &status.conversation_id, field])
                .map_err(|_| invalid("unit-key"))?;
            if !affected_unit_keys.iter().any(|affected| affected == key.as_str()) {
                affected_unit_keys.push(key.as_str().to_owned());
            }
        }
    }
    Ok(Proof {
        ticket, revision, at, affected_unit_keys, output_record_keys: status.output_record_keys,
        output_message_id: output_receipt.as_ref().map(|_| status.message_id.clone()),
        failed_with_output: status.phase == Phase::Failed && output_receipt.is_some(),
        receipts: ProofReceipts {
            normalization: normalization_receipt,
            effects: effects.receipts.into_iter().map(|receipt| serde_json::json!({
                "requestId": receipt.request_id, "intentDigest": receipt.digest, "receiptRevision": receipt.revision,
            })).collect(),
            output: output_receipt,
        },
        id_deltas, mapping_unavailable,
    })
}
