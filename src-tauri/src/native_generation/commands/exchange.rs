//! What the page takes from a send and answers to it.

use super::*;

pub(crate) async fn host_exchange<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String, serve: bool,
    holding: Option<DecimalU64>, answer: Option<HostAnswerPart>, wait_ms: Option<u64>) -> StoreResult<HostExchange> {
    exchange_port(app, ticket, consumer, serve, holding, answer, wait_ms, ExchangeLane::Plugin).await
}

/// The page can no longer serve its plugins, so the reply goes on as it does when its page is gone and keeps its text.
/// `Idle` tells that the reply could still have asked the page.
pub(crate) async fn release_host<R: Runtime>(app: AppHandle<R>, ticket: Ticket) -> StoreResult<HostExchange> {
    blocking(&app, move |store| {
        let scope = owner::scope(store)?;
        let report = service::owner_status(store, &ticket)?;
        let port = registry().find(&scope, &ticket).and_then(|operation| operation.host_port.clone());
        let Some(port) = port.filter(|port| !port.is_closed()) else { return Ok(HostExchange::Closed) };
        port.close();
        let ended = report.status.phase.terminal() || report.cancel_decision.is_some();
        Ok(if ended { HostExchange::Closed } else { HostExchange::Idle })
    }).await
}

pub(crate) async fn request_patch<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String,
    holding: DecimalU64, patch: GenerationRequestPatch) -> StoreResult<i64> {
    let consumer = host_consumer(&consumer)?;
    blocking(&app, move |store| {
        let scope = owner::scope(store)?;
        let port = registry().find(&scope, &ticket).filter(|operation| operation.run == Run::Running)
            .and_then(|operation| operation.host_port.clone()).ok_or_else(|| invalid("request-patch-call"))?;
        let execution = store.generation_execution(&ticket)?.ok_or_else(|| invalid("stale-lifecycle"))?;
        let owner = owner::request_patch_owner(&scope, &ticket, &execution.lifecycle_id)?;
        if port.authorizes_request_patch(consumer, holding.0) {
            return store.generation_request_patch(&owner, patch);
        }
        let variables = port.script_variables(consumer, holding.0).ok_or_else(|| invalid("request-patch-call"))?;
        let mut variables = variables.lock();
        store.generation_script_patch(&owner, patch, &mut variables)
    }).await
}

pub(crate) async fn preparation_host_exchange<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String, serve: bool,
    holding: Option<DecimalU64>, answer: Option<HostAnswerPart>, wait_ms: Option<u64>) -> StoreResult<HostExchange> {
    exchange_port(app, ticket, consumer, serve, holding, answer, wait_ms, ExchangeLane::Preparation).await
}

pub(crate) async fn release_preparation_host<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String) -> StoreResult<HostExchange> {
    exchange_port(app, ticket, consumer, false, None, None, None, ExchangeLane::ReleasePreparation).await
}

pub(crate) async fn update_preparation_bans<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String, bans: Vec<String>) -> StoreResult<HostExchange> {
    exchange_bans(app, ticket, consumer, Some(bans)).await
}

pub(crate) async fn release_ban_updates<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String) -> StoreResult<HostExchange> {
    exchange_bans(app, ticket, consumer, None).await
}

// This lane never claims a plugin or embedding call. Edits can arrive before execute subscribes.
async fn exchange_bans<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String, bans: Option<Vec<String>>) -> StoreResult<HostExchange> {
    host_consumer(&consumer)?;
    blocking(&app, move |store| {
        let scope = owner::scope(store)?;
        let library = store.library_identity()?;
        let status = store.generation_status(&ticket)?;
        if status.phase.terminal() || status.preparation_ready { return Ok(HostExchange::Closed); }
        let compiled = bans.map(|names| aux_request::BannedScripts::from_names(&names).map(|patterns| (names, patterns)))
            .transpose().map_err(|_| invalid("banCharacterset"))?;
        #[cfg(test)]
        super::commands_tests::ban_edit_pause(&ticket);
        let mut registry = registry();
        let operation = registry.find(&scope, &ticket).ok_or_else(|| invalid("expired-ticket"))?;
        let Some(slot) = &mut operation.ban_updates else { return Ok(HostExchange::Closed) };
        let Some(updates) = &slot.updates else { return Ok(HostExchange::Closed) };
        if operation.target.as_ref().is_none_or(|target| target.library_identity != library) {
            // The old library cannot receive another edit or wait for the new page to remove a ban.
            owner::signal_preparing_page_loss(&scope, &ticket);
            slot.updates = None;
            return Ok(HostExchange::Closed);
        }
        if let Some((names, compiled)) = compiled {
            if slot.renderer_reset.load(Ordering::Acquire) { return Ok(HostExchange::Closed); }
            if let Some(active) = &mut operation.active_bans { *active = names; }
            updates.send_replace(Some(Arc::new(compiled)));
            return Ok(HostExchange::Idle);
        }
        if status.phase == Phase::Reserved {
            store.generation_cancel_for(&ticket, CancelReason::Authority)?;
        }
        // MiniLM has its own lost-host result. A settings release ends only an auxiliary call.
        slot.updates = None;
        Ok(HostExchange::Closed)
    }).await
}

pub(super) fn host_consumer(consumer: &str) -> StoreResult<uuid::Uuid> {
    uuid::Uuid::parse_str(consumer).ok().filter(|_| consumer.len() == 36).ok_or_else(|| invalid("host-consumer"))
}

#[derive(Clone, Copy)]
pub(super) enum ExchangeLane { Plugin, Preparation, ReleasePreparation, Emotion }

pub(super) async fn exchange_port<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String, serve: bool,
    holding: Option<DecimalU64>, answer: Option<HostAnswerPart>, wait_ms: Option<u64>, lane: ExchangeLane) -> StoreResult<HostExchange> {
    let consumer = host_consumer(&consumer)?;
    let port = blocking(&app, move |store| {
        let scope = owner::scope(store)?;
        let entry = registry().find(&scope, &ticket).map(|operation| {
            let port = match lane {
                ExchangeLane::Plugin => operation.host_port.as_ref(),
                ExchangeLane::Emotion => operation.emotion_view.as_ref()
                    .filter(|_| !operation.renderer_reset.load(Ordering::Acquire)).and_then(|view| view.port.as_ref()),
                ExchangeLane::Preparation | ExchangeLane::ReleasePreparation =>
                    operation.preparation_host_port.as_ref().filter(|slot| slot.renderer_live()).map(|slot| &slot.port),
            };
            port.map(|port| (port.clone(), operation.target.as_ref().map(|target| target.library_identity.clone())))
        });
        let Some(entry) = entry else {
            // A record retained solely for recovery or proof cannot start a new host exchange.
            store.generation_status(&ticket)?;
            return Err(invalid("expired-ticket"));
        };
        let Some((port, target_library)) = entry else { return Ok(None) };
        // A document following the new library cannot take the old library's pending payload.
        if target_library != Some(store.library_identity()?) {
            port.close();
            return Ok(None);
        }
        Ok(Some(port))
    }).await?;
    let Some(port) = port else { return Ok(HostExchange::Closed) };
    if matches!(lane, ExchangeLane::ReleasePreparation) {
        port.close();
        return Ok(HostExchange::Closed);
    }
    let wait = Duration::from_millis(wait_ms.unwrap_or(0).min(MAX_STATUS_WAIT_MS));
    port.exchange(consumer, serve, holding, answer, wait).await.map_err(|_| invalid("host-consumer-limit"))
}
