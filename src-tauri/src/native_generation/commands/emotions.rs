//! The emotion and image view run after a reply.

use super::*;

// The primary can update the target. Pin its metadata only after verifying the committed reply.
fn image_settings(snapshot: &super::inputs::PreparationSnapshot) -> StoreResult<(String, String)> {
    // A fresh lease has a different list handle, even when the card is unchanged.
    let mut character = std::borrow::Cow::Borrowed(&snapshot.history.character);
    let assets = snapshot.assets.fingerprint(&character["additionalAssets"]);
    if assets.is_some() { character.to_mut()["additionalAssets"] = serde_json::Value::Null; }
    let target = (character, &snapshot.history.conversation, assets);
    Ok((super::image_view::settings(snapshot)?, risunest_sync_wire::hash(&serde_json::to_vec(&target)?)))
}

fn image_check<R: Runtime>(app: AppHandle<R>, ticket: Ticket, settings: (String, String), reset: Arc<AtomicBool>) -> super::emotion::CheckImage {
    Arc::new(move || {
        let (app, ticket, settings, reset) = (app.clone(), ticket.clone(), settings.clone(), reset.clone());
        Box::pin(async move {
            let current = blocking(&app, move |store| {
                let Some((snapshot, _)) = store.generation_image_chat(&ticket, false)? else { return Ok(false) };
                Ok(image_settings(&snapshot)? == settings)
            }).await;
            matches!(current, Ok(true)) && !reset.load(Ordering::Acquire)
        })
    })
}

struct EmotionClaim { scope: String, ticket: Ticket, id: u64 }

impl Drop for EmotionClaim {
    fn drop(&mut self) {
        update_operation(&self.scope, &self.ticket, self.id, |operation| {
            operation.emotion_view = None;
            false
        });
    }
}

// Claim before doing any work. A lost IPC reply, a later status read or another execute on this
// ticket cannot repeat an auxiliary effect. The primary journal is already settled.
pub(in crate::native_generation) async fn emotion<R: Runtime>(app: AppHandle<R>, ticket: Ticket, recent_emotions: Option<Vec<String>>)
    -> StoreResult<super::emotion::Outcome> {
    use super::emotion::Outcome;
    let claimed = blocking(&app, move |store| {
        let scope = owner::scope(store)?;
        let library = store.library_identity()?;
        let completed = match store.generation_status(&ticket) {
            Ok(status) => status.phase == Phase::Completed && !status.pending_commit,
            Err(error) if ticket_gone(&error) => false,
            Err(error) => return Err(error),
        };
        let mut registry = registry();
        let Some(operation) = registry.find(&scope, &ticket).filter(|op| op.diagnostic_ready) else { return Ok(None) };
        let Some(view) = operation.emotion_view.as_mut().filter(|view| view.pending.is_some()) else { return Ok(None) };
        let Some(recent) = recent_emotions.filter(|_| completed && !operation.renderer_reset.load(Ordering::Acquire)
            && operation.target.as_ref().is_some_and(|target| target.library_identity == library)) else {
            operation.emotion_view = None;
            return Ok(None);
        };
        let Ok(work) = super::preparation_owner::admit(Arc::new(())) else {
            operation.emotion_view = None;
            return Err(invalid("emotion-admission"));
        };
        let mut pending = view.pending.take().expect("unclaimed emotion");
        view.active = Some(work.cancel().clone());
        let claim = EmotionClaim { scope, ticket, id: operation.claim_id };
        let reset = operation.renderer_reset.clone();
        let port = view.port.clone();
        drop(registry);
        let settings = if pending.image() {
            let Some((mut snapshot, chat)) = store.generation_image_chat(&claim.ticket, true)? else { return Ok(None) };
            let (settings, target) = image_settings(&snapshot)?;
            if !pending.set_image_chat(&mut snapshot, chat, &settings) { return Ok(None); }
            Some((settings, target))
        } else { None };
        if pending.reads_conversation() {
            let current = match store.generation_view_snapshot(&claim.ticket) {
                Ok(snapshot) => Ok(snapshot),
                Err(GenerationError::Preparation(error)) => Err(error),
                // Another writer took the conversation away.
                Err(GenerationError::Store(StoreError::Validation { .. })) => return Ok(None),
                Err(GenerationError::Store(error)) => return Err(error),
            };
            pending.capture_conversation(current, work.budget());
        }
        Ok(Some((claim, pending, work, reset, port, recent, settings)))
    }).await?;
    let Some((claim, mut pending, work, reset, port, recent, settings)) = claimed else { return Ok(Outcome::cancelled()) };
    if reset.load(Ordering::Acquire) || work.cancel().is_cancelled() { return Ok(Outcome::cancelled()); }
    let check = settings.map(|settings| image_check(app.clone(), claim.ticket.clone(), settings, reset.clone()));
    if let Some(check) = &check { pending.set_image_check(check.clone()); }
    let mut running = Box::pin(pending.run(&recent, &work, NativeCache::for_app(app.clone()), port.as_deref()));
    let result = loop {
        tokio::select! {
            result = &mut running => break result,
            _ = tokio::time::sleep(MAINTENANCE_POLL) => {
                if reset.load(Ordering::Acquire) { work.cancel().cancel(); }
            }
        }
    };
    if reset.load(Ordering::Acquire) || work.cancel().is_cancelled() { return Ok(Outcome::cancelled()); }
    if let Some(check) = check {
        if !check().await || work.cancel().is_cancelled() { return Ok(Outcome::cancelled()); }
    }
    Ok(Outcome::finish(result))
}

pub(in crate::native_generation) async fn emotion_host_exchange<R: Runtime>(app: AppHandle<R>, ticket: Ticket, consumer: String, serve: bool,
    holding: Option<DecimalU64>, answer: Option<HostAnswerPart>, wait_ms: Option<u64>) -> StoreResult<HostExchange> {
    exchange_port(app, ticket, consumer, serve, holding, answer, wait_ms, ExchangeLane::Emotion).await
}
