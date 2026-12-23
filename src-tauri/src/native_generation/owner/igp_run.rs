//! The IGP append after a stored reply.

use super::*;

impl CheckpointSink {
    // Run outside the transport offer: the primary must have its durable receipt and no pending retry.
    pub(super) async fn run_igp(&mut self) -> Result<(), Refusal> {
        if self.follow_up.is_some() || self.cancel.is_cancelled() { return Ok(()); }
        let Some((response, inlays)) = self.igp.take() else { return Ok(()) };
        let OfferState::Committed { receipt, output_hash, failure: None, .. } = &self.state else { return Ok(()) };
        let receipt = receipt.clone();
        let sequence = receipt.source_sequence.checked_add(1)
            .ok_or_else(|| Refusal::Failed(descriptor("limit", Some("checkpoint-sequence"), Some("igp"))))?;
        // The initiating page speaks and runs chatOutput before IGP, outside any storage segment.
        if let Some(port) = self.host_port.as_ref().filter(|_| response.answers_page_calls()) {
            let continued = self.stream.as_ref().and(self.continued_message_id.as_deref());
            let call = response.igp_primary_call(continued, output_hash, &self.budget)?;
            match port.call(call, &self.cancel, &self.budget).await {
                HostAnswer::Unchanged => {}
                HostAnswer::Cancelled => return Ok(()),
                HostAnswer::Lost => return Err(Refusal::Failed(descriptor("interrupted", Some("renderer"), Some("igp")))),
                _ => return Err(Refusal::Failed(descriptor("plugin", Some("primary-output"), Some("igp")))),
            }
        }
        let (access, owner, budget) = (self.access.clone(), self.owner.clone(), self.budget.clone());
        let output_id = self.stream.as_ref().and(self.continued_message_id.clone()).unwrap_or_else(|| response.message_id().to_owned());
        let prepared = self.response_worker(move || {
            let followed = response.followed_preset();
            let (mut current, _) = response_context(run_segment(&*access, |store|
                store.generation_live_response_snapshot(&owner, followed.as_deref())))?;
            response.refresh_host(&mut current);
            if response.history_withheld(&current) {
                return Err(Refusal::Failed(descriptor("invalid", Some(super::owner_response::HISTORY_WITHHELD), Some("igp"))));
            }
            let Some(request) = super::igp::prepare(&current, &budget, &response.draws(), &response.user_agent)?
                else { return Ok(None); };
            // An output trigger can leave messages after the reply.
            let primary = current.history.messages.iter_mut().rev().find(|row| row["chatId"].as_str() == Some(output_id.as_str()))
                .and_then(|row| row.get_mut("data")).map(serde_json::Value::take);
            let Some(serde_json::Value::String(primary)) = primary else {
                return Err(Refusal::Failed(descriptor("store", Some("missing-output"), Some("igp"))));
            };
            if risunest_sync_wire::hash(primary.as_bytes()) != receipt.output_hash {
                return Err(Refusal::Failed(descriptor("store", Some("output-evidence-unavailable"), Some("igp"))));
            }
            let claimed = run_segment(&*access, |store| store.generation_claim_igp(&owner, &receipt))
                .map_err(|_| Refusal::Failed(descriptor("store", Some("igp-claim"), Some("igp"))))?;
            Ok(claimed.then_some((request, primary)))
        }).await?;
        let Some((request, mut primary)) = prepared else { return Ok(()); };
        let Some(suffix) = request.send(self.transport, &self.budget, &self.cancel, self.host_port.as_deref()).await else { return Ok(()); };
        if primary.len().saturating_add(suffix.len()) > self.max_output_bytes {
            return Err(Refusal::Failed(descriptor("limit", Some("output-bytes"), Some("igp"))));
        }
        primary.push_str(&suffix);
        let checkpoint = Checkpoint { sequence, text: primary };
        let output_hash = risunest_sync_wire::hash(checkpoint.text.as_bytes());
        let offer = Arc::new(OfferWrite { checkpoint, output_hash, inlays, streaming: self.stream.is_some(), reply: None });
        let (owner, write, cancel) = (self.owner.clone(), offer.clone(), self.cancel.clone());
        let handle = self.receive.segment(&self.access, move |store, late| {
            if cancel.is_cancelled() { return Ok(Offered::Uncommitted { closed: true }); }
            write.run(store, &owner, late)
        });
        let original = std::mem::replace(&mut self.state, OfferState::Pending(PendingOffer { offer, failure: None, handle }));
        self.join().await;
        if matches!(self.state, OfferState::Uncommitted) {
            self.state = original;
            if !self.cancel.is_cancelled() {
                return Err(Refusal::Failed(descriptor("store", Some("igp-append"), Some("igp"))));
            }
        }
        Ok(())
    }
}
