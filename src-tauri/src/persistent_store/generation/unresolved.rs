//! The end of a send whose record can no longer settle. It frees the conversation and keeps what the library holds.

use super::*;

/// The journal refused the record itself, so the same write can never succeed.
pub(super) fn refused(error: &StoreError) -> bool {
    matches!(error, StoreError::Validation { message } if message.starts_with("native-generation:protection-"))
}

// The texts of a reply's own response variants, which a reroll keeps beside those of earlier replies.
fn offered_variants<'a>(record: &Record, row: &'a Value) -> Vec<(&'a Value, String)> {
    let candidates = row["responseVariants"]["candidates"].as_array().map(Vec::as_slice).unwrap_or_default();
    (0..).map_while(|index| {
        let id = format!("{}:{index}", record.message_id);
        let message = &candidates.iter().find(|candidate| candidate["id"] == id.as_str())?["messages"][0];
        Some((message, message["data"].as_str()?.to_owned()))
    }).collect()
}

/// No later pass over the record of a dead session can succeed either. An attempt without any proof is dropped when the next
/// process first opens the store.
pub(super) fn unresolvable(error: &StoreError) -> bool {
    matches!(error, StoreError::Validation { message } if message.starts_with("native-generation:")) && *error != invalid("receipt-missing")
}

impl PersistentStore {
    /// Whether the last commit of a running send was set aside. The next process tries it again.
    pub(crate) fn generation_given_up(&self, ticket: &Ticket) -> StoreResult<bool> {
        let record = self.generation_record(ticket)?;
        match &record.attempt {
            Some(attempt) if record.phase == Phase::Running => self.lww_intent_set_aside(&attempt.request_id),
            _ => Ok(false),
        }
    }

    /// Whether the device keeps a reply of a running send that still has to be stored in its conversation.
    pub(crate) fn generation_keeps_reply(&self, ticket: &Ticket) -> StoreResult<bool> {
        let record = self.generation_record(ticket)?;
        if record.phase != Phase::Running { return Ok(false); }
        if let Some(attempt) = record.attempt.as_ref().filter(|attempt| matches!(attempt.kind, AttemptKind::Output { .. })) {
            // The attempt is recorded before its commit, so a process can end between the two.
            let offered: bool = self.device_store()?.connection().query_row(
                "SELECT EXISTS(SELECT 1 FROM lww_intents WHERE request_id=?1)", [&attempt.request_id], |row| row.get(0))?;
            if offered || read_receipt(&self.connection, &attempt.request_id)?.is_some() { return Ok(true); }
        }
        if rowless_dispatch(&record).is_none() && !awaits_choices(&record) { return Ok(false); }
        match read_stream_partial(self.device_store()?.connection(), &stream_partial_key(ticket)) {
            Err(StoreError::Validation { .. }) => Ok(false),
            saved => Ok(saved?.is_some_and(|saved| !saved.text.is_empty())),
        }
    }

    /// Gives a commit that was set aside one more try before the record is recovered. When nothing of it was applied, the
    /// attempt is dropped and the recovery stores its reply, which is saved first, with a new commit.
    pub(super) fn generation_retry_set_aside(&mut self, ticket: &Ticket, previous: &Record) -> StoreResult<Record> {
        let Some(attempt) = &previous.attempt else { return Ok(previous.clone()) };
        if self.lww_binding_authority()? != previous.target.binding_authority || self.library_identity()? != previous.target.library_identity
            || !self.lww_intent_set_aside(&attempt.request_id)? {
            return Ok(previous.clone());
        }
        self.generation_save_offered_reply(ticket, previous)?;
        match self.lww_retry_set_aside(&attempt.request_id)? {
            Some(applied) => self.generation_resolve_attempt_after(ticket, previous, !applied),
            // One transaction stores a commit whole, so the reply is there too.
            None => self.generation_end_unresolved(ticket, &invalid("receipt-integrity")),
        }
    }

    // A process can end after the commit of a reply was offered and before its last text was saved.
    fn generation_save_offered_reply(&mut self, ticket: &Ticket, record: &Record) -> StoreResult<()> {
        let Some(attempt) = &record.attempt else { return Ok(()) };
        // A commit at the stored sequence only changes the choice that is there.
        let AttemptKind::Output { sequence, tool_calls: writes_calls, .. } = attempt.kind else { return Ok(()) };
        if sequence <= record.checkpoint { return Ok(()); }
        if rowless_dispatch(record).is_none() && !awaits_choices(record) { return Ok(()); }
        let key = stream_partial_key(ticket);
        let saved = match read_stream_partial(self.device_store()?.connection(), &key) {
            Err(StoreError::Validation { .. }) => None,
            saved => saved?,
        };
        if saved.as_ref().is_some_and(|saved| saved.sequence == u64::MAX) { return Ok(()); }
        let Some(commit) = self.lww_unfinished_commit(&attempt.request_id)? else { return Ok(()) };
        let row = commit.conversations.iter().flatten().find_map(|range| match range {
            ConversationMutation::ReplaceRange { messages, .. } => messages.iter().find(|row| row["chatId"] == output_message_id(record)),
            _ => None,
        });
        let Some((row, text)) = row.and_then(|row| Some((row, row["data"].as_str()?))) else { return Ok(()) };
        let info = &row["generationInfo"];
        let count = |field: &str| info[field].as_number().cloned().unwrap_or_else(|| 0.into());
        let tool_calls = if writes_calls { self.generation_offered_calls(record, &commit)? }
            else { saved.as_ref().map(|saved| saved.info.tool_calls.clone()).unwrap_or_default() };
        let streams = record.preparation.as_ref().is_some_and(|preparation| preparation.streaming);
        let (results, variants): (Vec<&Value>, Vec<String>) = if streams { Default::default() } else { offered_variants(record, row).into_iter().unzip() };
        let reason = |message: &Value| message["generationInfo"]["stopReason"].as_str().map(str::to_owned);
        let mut finish: Vec<_> = if results.is_empty() { vec![reason(row)] } else { results.into_iter().map(reason).collect() };
        if finish.iter().all(Option::is_none) { finish.clear(); }
        let mut partial = StreamPartial {
            sequence: u64::MAX,
            text: Cow::Borrowed(text),
            info: Cow::Owned(OutputInfo { model: info["model"].as_str().unwrap_or_default().into(), input_tokens: count("inputTokens"),
                output_tokens: count("outputTokens"), max_context: count("maxContext"),
                stage3: info["stageTiming"]["stage3"].as_u64().unwrap_or(0), stage4_started: None, memory_time: Default::default(),
                prompt_info: Some(row["promptInfo"].clone()).filter(Value::is_object), tool_calls, finish,
                token_breakdown: Some(info["tokenBreakdown"].clone()).filter(Value::is_object),
                plugin_provider: Some(info["pluginProvider"].clone()).filter(Value::is_object),
                empty: info["generationId"] != record.message_id.as_str() }),
            choices: if streams { None } else {
                let role = serde_json::from_value(row["role"].clone()).unwrap_or(MessageRole::Char);
                Some(SavedChoices { role, variants: Cow::Owned(variants) })
            },
            prepared_inlays: saved.as_ref().and_then(|saved| saved.prepared_inlays.clone()),
            graph: saved.and_then(|saved| saved.graph),
        };
        let device = self.device_store()?.connection();
        match partial.validate().and_then(|()| write_stream_partial(device, &key, &partial)) {
            Err(StoreError::Validation { .. }) => {
                // The text of a stored commit always fits alone.
                let info = partial.info.to_mut();
                (info.model, info.prompt_info, info.plugin_provider, info.tool_calls) = (String::new(), None, None, Vec::new());
                info.finish.truncate(1);
                if let Some(choices) = &mut partial.choices { choices.variants = Cow::Owned(Vec::new()); }
                partial.graph = None;
                write_stream_partial(device, &key, &partial)
            }
            written => written,
        }
    }

    // The tool calls that the commit adds to those of the conversation.
    fn generation_offered_calls(&mut self, record: &Record, commit: &WorkingSetCommit) -> StoreResult<Vec<(String, Value)>> {
        let key = send_effect_unit_keys(&record.target)?.tool_calls;
        let Some(calls) = commit.unit_mutations.iter().flatten().find_map(|unit| match unit {
            UnitMutation::Set { key: written, value: Value::Object(calls) } if *written == key => Some(calls),
            _ => None,
        }) else { return Ok(Vec::new()) };
        let stored = match self.generation_history_on_lease(&record.target, |store, lease|
            store.generation_fields_at_lease(&record.target, &[], &["toolCalls"], lease)) {
            Ok((history, _)) => history.conversation["toolCalls"].clone(),
            // The conversation is gone, and its reply has no place either.
            Err(StoreError::Validation { .. }) => Value::Null,
            Err(error) => return Err(error),
        };
        Ok(calls.iter().filter(|(id, call)| stored.get(id.as_str()) != Some(*call)).map(|(id, call)| (id.clone(), call.clone())).collect())
    }

    /// Ends the send as an interrupted one. Its rows stay, and the saved text of its reply is stored first.
    pub(super) fn generation_end_unresolved(&mut self, ticket: &Ticket, cause: &StoreError) -> StoreResult<Record> {
        crate::nlog!("warn", "native generation {} ends unsettled: {cause}", ticket.sequence.0);
        // The commit of a reply may have stored the text already.
        if self.generation_record(ticket)?.attempt.is_some_and(|attempt| !matches!(attempt.kind, AttemptKind::Output { .. })) {
            let recovered = self.generation_release_attempt(ticket, false)
                .and_then(|released| self.generation_recover_record(ticket, &released, true));
            match recovered {
                Ok(_) | Err(StoreError::Validation { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        self.generation_release_attempt(ticket, true)
    }

    // Takes the attempt from the record. Only the revision of a commit that the library proves stays.
    fn generation_release_attempt(&mut self, ticket: &Ticket, end: bool) -> StoreResult<Record> {
        let library = &self.connection;
        let tx = self.device_store.as_mut().map_err(|error| error.clone())?.transaction()?;
        let mut journal = read_journal(&tx)?.ok_or_else(|| invalid("expired-ticket"))?;
        let previous = journal.record(ticket)?.clone();
        let end = end && !previous.phase.terminal();
        if previous.attempt.is_none() && !end { return Ok(previous); }
        let mut next = previous.clone();
        if let Some(attempt) = &previous.attempt {
            // A stored intent can still apply, unless it was set aside.
            if tx.query_row("SELECT EXISTS(SELECT 1 FROM lww_intents i WHERE request_id=?1 AND NOT EXISTS(
                    SELECT 1 FROM lww_intent_failures f WHERE f.request_id=i.request_id AND quarantined=1))", [&attempt.request_id], |row| row.get(0))? {
                return Err(StoreError::CommitBusy);
            }
            let proven = read_receipt(library, &attempt.request_id)?.filter(|(digest, revision)|
                *digest == attempt.intent_digest && attempt.expected_revision.checked_add(1) == Some(*revision));
            next.committed_revision = next.committed_revision.max(proven.map(|(_, revision)| revision));
            next.attempt = None;
        }
        if matches!(next.tool_write, Some(ToolWrite::Pending)) { next.tool_write = None; }
        if end { next.phase = Phase::Interrupted; }
        match store_record(&tx, &mut journal, ticket.sequence.0, &next) {
            // A preparation that chose another end refuses this one. The journal takes a stale record in any state.
            Err(error) if end && refused(&error) => {
                next.phase = Phase::Stale;
                store_record(&tx, &mut journal, ticket.sequence.0, &next)?;
            }
            stored => stored?,
        }
        tx.commit()?;
        Ok(next)
    }
}
