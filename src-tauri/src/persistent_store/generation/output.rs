//! The commits of a reply: checkpoints, listener writes, saved partials and their resolution.

use super::{reply_edits::EditedRows, *};

fn last_message_id(db: &Connection, target: &Target) -> StoreResult<Option<String>> {
    Ok(db.query_row("SELECT message_id FROM messages WHERE generation=?1 AND character_id=?2 AND conversation_id=?3
        ORDER BY message_index DESC LIMIT 1", params![target.library_identity, target.character_id, target.conversation_id],
        |row| row.get::<_, Option<String>>(0)).optional()?.flatten().filter(|id| !id.is_empty()))
}

impl PersistentStore {
    pub(super) fn generation_output_row(&self, target: &Target, index: i64, lease: &str) -> StoreResult<Value> {
        if index < 0 { return Err(invalid("continue-empty-conversation")); }
        let page = self.read_conversation_window(&ConversationWindowQuery {
            character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(),
            start_index: Some(index), limit: Some(1), anchor_message_id: None,
            anchor_occurrence: None, before: None, after: None, skip_parser_work: None,
        }, Some(lease))?.ok_or_else(|| invalid("missing-output"))?;
        page.value.messages.into_iter().next().filter(Value::is_object).ok_or_else(|| invalid("missing-output"))
    }

    pub(super) fn generation_output_view(&mut self, record: &Record, read_row: bool, fields: &GuardedFields)
        -> StoreResult<(StoredHistory, Fence, Option<Value>, Option<Value>)> {
        self.generation_history_on_lease(&record.target, |store, lease| {
            let (history, fence) = store.generation_fields_at_lease(&record.target, &fields.character, &fields.conversation, lease)?;
            let row = if read_row && fence == record.fence && reroll_matches(record, &history.conversation) {
                Some(store.generation_output_row(&record.target, output_index(record), lease)?)
            } else { None };
            let root = if fields.root.is_empty() { None } else {
                store.read_named_fields(FieldRecord::Root, &fields.root, Some(lease))?.map(Value::Object)
            };
            Ok((history, fence, row, root))
        })
    }
}

impl PersistentStore {
    /// The view of a record that follows its target. `None` when the reply has no place there.
    pub(super) fn generation_fenced_output_view(&mut self, ticket: &Ticket, previous: &mut Record, read_row: bool, fields: &GuardedFields)
        -> StoreResult<Option<(StoredHistory, Option<Value>, Option<Value>)>> {
        self.generation_read_followed(ticket, previous, |store, record| {
            let (snapshot, fence, row, root) = store.generation_output_view(record, read_row, fields)?;
            if fence == record.fence && !reroll_matches(record, &snapshot.conversation) { return Err(invalid("stale-target")); }
            Ok(((snapshot, row, root), fence))
        })
    }

    #[cfg(test)]
    pub(crate) fn generation_checkpoint(&mut self, owner: &Owner, checkpoint: &Checkpoint) -> StoreResult<Status> {
        self.generation_checkpoint_with(owner, checkpoint, None)
    }

    // The first output row carries the send's generation metadata. A definite revision conflict that left the
    // target unchanged retries with a new frozen request, as the TS save path resends its commit.
    #[cfg(test)]
    pub(crate) fn generation_checkpoint_with(&mut self, owner: &Owner, checkpoint: &Checkpoint, info: Option<&OutputInfo>) -> StoreResult<Status> {
        self.generation_write_checkpoint(owner, checkpoint, None, info)
    }

    pub(crate) fn generation_begin_batch_stream(&mut self, owner: &Owner, lifecycle_id: &str, info: &OutputInfo) -> StoreResult<bool> {
        let partial = StreamPartial { sequence: 1, text: Cow::Borrowed(""), info: Cow::Borrowed(info), prepared_inlays: None, graph: None,
            choices: None };
        self.generation_store_partial(owner, lifecycle_id, partial, None, Some(now_millis()?), false)
    }

    pub(crate) fn generation_save_stream_partial(&mut self, owner: &Owner, lifecycle_id: &str, sequence: u64,
        output: &ClosingOutput, variables: Option<&PreparedVariablePlan>) -> StoreResult<bool> {
        let partial = StreamPartial { sequence, text: Cow::Borrowed(&output.text), info: Cow::Borrowed(&output.info),
            prepared_inlays: output.prepared_inlays.as_deref().map(Cow::Borrowed), graph: None, choices: None };
        self.generation_store_partial(owner, lifecycle_id, partial, variables, None, false)
    }

    /// Saves the last text of a reply while its commit is still refused, for a process that ends first. A buffered
    /// reply adds its role and response variants.
    pub(crate) fn generation_save_reply(&mut self, owner: &Owner, lifecycle_id: &str, output: &ClosingOutput,
        variables: Option<&PreparedVariablePlan>, choices: Option<(MessageRole, &[String])>) -> StoreResult<bool> {
        // No periodic save of the same reply is newer.
        let partial = StreamPartial { sequence: u64::MAX, text: Cow::Borrowed(&output.text), info: Cow::Borrowed(&output.info),
            prepared_inlays: output.prepared_inlays.as_deref().map(Cow::Borrowed), graph: None,
            choices: choices.map(|(role, variants)| SavedChoices { role, variants: Cow::Borrowed(variants) }) };
        self.generation_store_partial(owner, lifecycle_id, partial, variables, None, true)
    }

    fn generation_store_partial<'a>(&mut self, owner: &Owner, lifecycle_id: &str, mut partial: StreamPartial<'a>,
        variables: Option<&'a PreparedVariablePlan>, created_at: Option<u64>, complete: bool) -> StoreResult<bool> {
        if owner.session != runtime_session_id() { return Ok(false); }
        partial.graph = variables.map(StreamGraph::from_plan).transpose()?;
        partial.validate()?;
        let ticket = &owner.ticket;
        let gate = segment_gate(ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        for follow in [true, false] {
            let library = &self.connection;
            let tx = self.device_store.as_mut().map_err(|error| error.clone())?.transaction()?;
            let Some(mut journal) = read_journal(&tx)? else { return Ok(false) };
            if ticket.epoch != journal.epoch { return Ok(false); }
            let Some(record) = journal.records.get(&ticket.sequence.0) else { return Ok(false) };
            let execution = if partial.choices.is_some() && awaits_choices(record) { record.execution.as_ref() }
                else if complete { rowless_dispatch(record) } else { stream_partial_execution(record) };
            if require_owner(record, owner).is_err()
                || created_at.is_some() && continues(record)
                || !execution.is_some_and(|execution| execution.lifecycle_id == lifecycle_id)
                || super::lww::authority(&tx)? != record.target.binding_authority
                || super::active_generation(library)? != record.target.library_identity {
                return Ok(false);
            }
            // Read before the fence, which then says that it is still the last one.
            let last = match created_at { Some(_) => last_message_id(library, &record.target)?, None => None };
            if capture_fence(library, &record.target, record.fence.count)? != record.fence {
                let previous = record.clone();
                drop(tx);
                if !follow || self.generation_follow(ticket, &previous)?.is_none() { return Ok(false); }
                continue;
            }
            if variables.is_some_and(|plan| retired_graph(&tx, ticket, record, plan)) { partial.graph = None; }
            let key = stream_partial_key(ticket);
            if !complete && read_stream_partial(&tx, &key)?.is_some_and(|stored| stored.sequence >= partial.sequence
                || stored.text == partial.text && stored.info.tool_calls == partial.info.tool_calls
                    && stored.prepared_inlays == partial.prepared_inlays && stored.graph == partial.graph) {
                return Ok(false);
            }
            // Checkpoint the timestamp and empty output atomically so recovery observes the same row as the display.
            if let Some(time) = created_at {
                let mut next = record.streams_after(last.as_deref()).unwrap_or_else(|| record.clone());
                next.message_time = time;
                store_record(&tx, &mut journal, ticket.sequence.0, &next)?;
            }
            write_stream_partial(&tx, &key, &partial)?;
            tx.commit()?;
            return Ok(true);
        }
        Ok(false)
    }

    #[cfg(test)]
    pub(crate) fn generation_stream_partial(&self, ticket: &Ticket) -> StoreResult<Option<(u64, String)>> {
        Ok(read_stream_partial(self.device_store()?.connection(), &stream_partial_key(ticket))?
            .map(|partial| (partial.sequence, partial.text.into_owned())))
    }

    // Recheck generated images on every commit attempt. Gallery deletion can race the write
    // and cause a revision conflict even after these reads.
    fn missing_generation_markers(&self, inlays: &[String], mut visit: impl FnMut(&str) -> StoreResult<()>) -> StoreResult<()> {
        for key in inlays {
            if self.read_asset_alias("inlay", key, None)?.is_some_and(|entry| {
                entry.value.object_hash.is_some() && entry.value.inlay_type.as_deref() == Some("image")
            }) { continue; }
            for name in ["inlayeddata", "inlayed", "inlay"] {
                visit(&format!("{{{{{name}::{key}}}}}"))?;
            }
        }
        Ok(())
    }

    pub(super) fn validate_generation_inlays(&self, inlays: &[String], ranges: &[ConversationMutation]) -> StoreResult<()> {
        // Listener refreshes and IGP can carry forward candidates without supplying new variant texts.
        fn references(row: &Value, marker: &str) -> bool {
            let contains = |message: &Value| message["data"].as_str().is_some_and(|text| text.contains(marker));
            if contains(row) { return true; }
            let Some(candidates) = row["responseVariants"]["candidates"].as_array() else { return false };
            candidates.iter().any(|candidate| candidate["messages"].as_array().is_some_and(|messages| messages.iter().any(contains)))
        }
        if ranges.is_empty() { return Ok(()); }
        self.missing_generation_markers(inlays, |marker| {
            if ranges.iter().any(|range| matches!(range, ConversationMutation::ReplaceRange { messages, .. }
                if messages.iter().any(|row| references(row, marker)))) {
                return Err(invalid("missing-inlay"));
            }
            Ok(())
        })
    }
}

impl PersistentStore {
    // Publish a finished listener batch without consuming the next output sequence.
    pub(crate) fn generation_commit_listener(&mut self, owner: &Owner, plan: &PreparedVariablePlan,
        choice: Option<(&OutputReceipt, &str)>, records: &[(String, Value)], inlays: &[String]) -> StoreResult<ListenerCommit> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        let previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        let execution = previous.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
        // A listener that runs when the user stops the send goes on to its end. Behind a stored choice or a continued reply
        // it no longer writes.
        let stopped = execution.cancel == Some(CancelReason::User) && choice.is_none() && !continues(&previous);
        if previous.phase != Phase::Running || execution.cancel.is_some() && !stopped || execution.terminal.is_some() {
            return Ok(ListenerCommit::Closed);
        }
        if execution.dispatch_id.is_none() { return Err(invalid("dispatch-required")); }
        let preparation = previous.preparation.as_ref().ok_or_else(|| invalid("preparation-required"))?;
        if !preparation.allows_listener(choice.is_some()) || execution.igp_claimed
            || previous.checkpoint != u64::from(choice.is_some()) || previous.staged_choices != choice.is_some() {
            return Err(invalid("checkpoint-sequence"));
        }
        if plan.note.is_some() || plan.last_memory.is_some() || plan.supa_memory_data.is_some()
            || plan.hypa_v2_data.is_some() || plan.hypa_v3_data.is_some()
            || plan.messages.as_ref().is_some_and(|edits| edits.rows.len() != edits.base.len()
                || edits.start.checked_add(edits.base.len()).is_none_or(|end| end > edits.base_count)
                || preparation.window.is_some_and(|window| edits.start < window.start)) {
            return Err(invalid("output-edits"));
        }
        if let Some((first, text)) = choice {
            let checkpoint = Checkpoint { sequence: 1, text: text.to_owned() };
            let rows = CheckpointRows::RefreshChoice { first: first.clone() };
            let status = self.generation_write_checkpoint_with_variants(owner, previous, &checkpoint, Some(plan), None, rows, CheckpointWrite::Strict(inlays))?;
            if status.phase != Phase::Running { return Ok(ListenerCommit::Closed); }
            return match self.generation_resolve_output_held(owner, 1, &risunest_sync_wire::hash(text.as_bytes()))? {
                OutputResolution::Committed(receipt) => Ok(ListenerCommit::Applied(Some(receipt))),
                OutputResolution::Unresolved => Err(StoreError::CommitBusy),
                OutputResolution::Uncommitted => Err(invalid("receipt-missing")),
            };
        }

        let editing_tail = continues(&previous) && plan.messages.as_ref().is_some_and(|edits|
            !edits.rows.is_empty() && edits.start + edits.base.len() == edits.base_count);
        let keys = send_effect_unit_keys(&previous.target)?;
        let fields = response_fields(&previous, plan)?.with_tool_calls(records);
        let resolved = self.generation_commit_rowless(owner, previous, editing_tail, &fields, false, |store, record, mut snapshot, tail, root| {
            let mut written = BTreeSet::new();
            let before_count = history_count_before_output(record);
            let (mut units, mut messages) = match variable_mutation(&store.connection, &snapshot, root, plan, &keys, record, before_count)? {
                EffectPlan::Stale => return Ok(None),
                EffectPlan::Settled => (Vec::new(), None),
                EffectPlan::Mutations(units) => (units, None),
                EffectPlan::Edits { units, messages: MessageEdits { range: Some(messages), count, .. } } if count == before_count => {
                    written.insert(ListenerUnit::Messages);
                    (units, Some(messages))
                }
                EffectPlan::Edits { .. } => return Err(invalid("output-edits")),
            };
            // A listener can undo writeMemory. Receipt even a net-zero graph so Stop cannot restore it.
            if units.iter().any(|unit| unit.key() == &keys.variables) || plan.original.contains_key("$graphmem_graph") {
                written.insert(ListenerUnit::Variables);
            }
            if editing_tail {
                let Some(tail) = tail else { return Ok(None) };
                let Some(ConversationMutation::ReplaceRange { start, messages, .. }) = &mut messages else { return Err(invalid("output-edits")) };
                let next = usize::try_from(output_index(record) - *start).ok().and_then(|at| messages.get_mut(at)).ok_or_else(|| invalid("output-edits"))?;
                let id = tail["chatId"].as_str();
                if tail["chatId"] != next["chatId"] || !record.keeps_text(&tail)
                    || record.preparation.as_ref().and_then(|value| value.continued_message_id.as_deref())
                        .is_some_and(|expected| id != Some(expected)) {
                    return Ok(None);
                }
                if record.preparation.as_ref().is_some_and(|value| value.reroll_attempt.is_some()) {
                    let index = output_index(record);
                    if !record.rerolls(&snapshot.conversation["rerollRecovery"], &tail) { return Ok(None); }
                    units.push(reroll_mutation(&store.connection, record, &mut snapshot.conversation, &keys, next, index, Some(&tail))?);
                    written.insert(ListenerUnit::Reroll);
                }
            }
            if (!written.is_empty() || !units.is_empty()) && record.needs_tool_calls(records) {
                units.push(tool_calls_mutation(&keys, &snapshot, records));
                written.insert(ListenerUnit::ToolCalls);
            }
            store.validate_generation_inlays(inlays, messages.as_slice())?;
            Ok(Some((AttemptKind::Listener { units: written }, units, messages)))
        })?;
        Ok(if resolved.phase == Phase::Running { ListenerCommit::Applied(None) } else { ListenerCommit::Closed })
    }

    #[cfg(test)]
    pub(crate) fn generation_output_commit(&mut self, owner: &Owner, checkpoint: &Checkpoint, effects: &PreparedVariablePlan, info: &OutputInfo) -> StoreResult<Status> {
        self.generation_output_commit_with_variants(owner, checkpoint, effects, info, CheckpointRows::Reply { role: MessageRole::Char, variants: Vec::new() })
    }

    #[cfg(test)]
    pub(crate) fn generation_output_commit_with_variants(&mut self, owner: &Owner, checkpoint: &Checkpoint, effects: &PreparedVariablePlan,
        info: &OutputInfo, rows: CheckpointRows) -> StoreResult<Status> {
        self.generation_output_commit_with_inlays(owner, checkpoint, effects, info, rows, &[], false)
    }

    /// The buffered output, with the texts of its response variants when a `multiline` result gave two or more.
    /// A `late` reply is stored after a Stop too.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn generation_output_commit_with_inlays(&mut self, owner: &Owner, checkpoint: &Checkpoint, effects: &PreparedVariablePlan,
        info: &OutputInfo, rows: CheckpointRows, inlays: &[String], late: bool) -> StoreResult<Status> {
        rows.validate_offer(checkpoint.sequence)?;
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        let write = if late { CheckpointWrite::Late(inlays) } else { CheckpointWrite::Strict(inlays) };
        self.generation_write_checkpoint_with_variants(owner, previous, checkpoint, Some(effects), Some(info), rows, write)
    }

    #[cfg(test)]
    pub(super) fn generation_write_checkpoint(&mut self, owner: &Owner, checkpoint: &Checkpoint, effects: Option<&PreparedVariablePlan>, info: Option<&OutputInfo>) -> StoreResult<Status> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        self.generation_write_checkpoint_held(owner, previous, checkpoint, effects, info, CheckpointWrite::Strict(&[]))
    }

    fn generation_write_checkpoint_held(&mut self, owner: &Owner, previous: Record, checkpoint: &Checkpoint,
        effects: Option<&PreparedVariablePlan>, info: Option<&OutputInfo>, write: CheckpointWrite<'_>) -> StoreResult<Status> {
        self.generation_write_checkpoint_with_variants(owner, previous, checkpoint, effects, info,
            CheckpointRows::Reply { role: MessageRole::Char, variants: Vec::new() }, write)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn generation_write_checkpoint_with_variants(&mut self, owner: &Owner, previous: Record, checkpoint: &Checkpoint,
        effects: Option<&PreparedVariablePlan>, info: Option<&OutputInfo>, output: CheckpointRows, write: CheckpointWrite<'_>) -> StoreResult<Status> {
        let closing = matches!(write, CheckpointWrite::Partial { closing: true, .. });
        if checkpoint.text.len() > MAX_OUTPUT_BYTES || checkpoint.sequence == 0 { return Err(invalid("checkpoint-limit")); }
        require_owner(&previous, owner)?;
        let mut previous = self.generation_resolve_attempt(&owner.ticket, &previous)?;
        let effects = if matches!(write, CheckpointWrite::Partial { .. }) {
            let device = self.device_store()?.connection();
            effects.filter(|plan| !previous.applied_tool_graph() && !retired_graph(device, &owner.ticket, &previous, plan))
        } else { effects };
        if !preparation_ready(&previous) { return Err(invalid("preparation-pending")); }
        let output_hash = output.hash(&checkpoint.text);
        let first = output.previous_choice();
        let replacing_choice = first.is_some();
        let refresh = replacing_choice && !matches!(output, CheckpointRows::FinalChoices { .. });
        let igp_append = previous.execution.as_ref().is_some_and(|run| run.igp_claimed);
        if igp_append && (checkpoint.sequence != primary_sequence(&previous) + 1 || effects.is_some() || info.is_some() || closing) {
            return Err(invalid("checkpoint-sequence"));
        }
        let staged_choices = replacing_choice || matches!(output, CheckpointRows::FirstChoice { .. })
            || (igp_append && previous.staged_choices);
        let (empty_choices, role, variants) = match &output {
            CheckpointRows::EmptyChoices => (true, MessageRole::Char, &[][..]),
            CheckpointRows::RefreshChoice { .. } => (false, MessageRole::Char, &[][..]),
            CheckpointRows::Reply { role, variants } | CheckpointRows::FirstChoice { role, variants, .. }
            | CheckpointRows::FinalChoices { role, variants, .. } =>
                (false, *role, variants.as_slice()),
        };
        if (empty_choices && !checkpoint.text.is_empty()) || (previous.checkpoint > 0 && previous.staged_choices != staged_choices) {
            return Err(invalid("checkpoint-sequence"));
        }
        if (empty_choices || staged_choices) && (previous.execution.is_none()
            || previous.preparation.as_ref().is_none_or(|preparation| empty_choices && preparation.streaming)) {
            return Err(invalid("checkpoint-sequence"));
        }
        if !refresh && checkpoint.sequence == previous.checkpoint {
            if previous.output_hash.as_deref() != Some(output_hash.as_str()) { return Err(invalid("checkpoint-integrity")); }
            return Ok(status(&owner.ticket, &previous));
        }
        if previous.phase != Phase::Running { return Err(invalid("stale-owner")); }
        if let Some(execution) = &previous.execution {
            if execution.dispatch_id.is_none() { return Err(invalid("dispatch-required")); }
            // A decision admitted before this segment closes output; one admitted after it retains this output.
            let closed = match write {
                CheckpointWrite::Late(_) => execution.terminal.is_some(),
                CheckpointWrite::Partial { closing, .. } => !closing && (execution.cancel.is_some() || execution.terminal.is_some()),
                CheckpointWrite::Strict(_) => execution.cancel.is_some() || execution.terminal.is_some(),
            };
            if closed { return Err(invalid("execution-closed")); }
        }
        if previous.output_hash.as_deref() == Some(&empty_choices_hash()) { return Err(invalid("checkpoint-sequence")); }
        if !refresh && previous.checkpoint.checked_add(1) != Some(checkpoint.sequence) { return Err(invalid("checkpoint-sequence")); }
        if let Some(first) = first {
            if !matches!(self.generation_output_receipt(&previous, 1, &first.output_hash)?, ReceiptCheck::Verified(receipt) if receipt == *first) {
                return Err(invalid("output-evidence-unavailable"));
            }
        }
        let fields = effects.map(|plan| response_fields(&previous, plan)).transpose()?.unwrap_or_default()
            .with_tool_calls(info.map_or(&[], |info| &info.tool_calls));
        let mut retries = 0;
        let keys = send_effect_unit_keys(&previous.target)?;
        loop {
            let continuing = continues(&previous);
            let replacing = continuing || previous.checkpoint > 0;
            let Some((mut snapshot, existing, root)) = self.generation_fenced_output_view(&owner.ticket, &mut previous, replacing, &fields)?
                else { return self.checkpoint_stale(owner, &previous, closing) };
            // An edit of the text the reply is built on, or of the stored reply, stays and leaves the reply no place.
            if existing.as_ref().is_some_and(|row| !previous.keeps_text(row)) { return self.checkpoint_stale(owner, &previous, closing); }
            let index = output_index(&previous);
            // Retry from the displayed text so a Gallery edit can remove or restore a marker between attempts.
            let (mut text, mut variants) = (Cow::Borrowed(checkpoint.text.as_str()), Cow::Borrowed(variants));
            if let CheckpointWrite::Partial { prepared_inlays, .. } = write {
                self.missing_generation_markers(prepared_inlays, |marker| {
                    if text.contains(marker) { text = Cow::Owned(text.replace(marker, "")); }
                    if variants.iter().any(|text| text.contains(marker)) {
                        for text in variants.to_mut() { *text = text.replace(marker, ""); }
                    }
                    Ok(())
                })?;
            }
            let output_hash = match &text {
                Cow::Borrowed(_) => &output_hash,
                Cow::Owned(filtered) => &output.hash(filtered),
            };
            if igp_append && !existing.as_ref().and_then(|row| row["data"].as_str())
                .is_some_and(|text| checkpoint.text.starts_with(text)) {
                return self.checkpoint_stale(owner, &previous, closing);
            }
            // Choice writes can carry timings, candidates or listener effects even when the text stayed the same.
            if !replacing_choice && effects.is_none_or(PreparedVariablePlan::is_empty)
                && previous.output_hash.as_deref() == Some(output_hash.as_str()) {
                let mut next = previous.clone();
                next.checkpoint = checkpoint.sequence;
                self.generation_replace_record(&owner.ticket, &previous, &next)?;
                return Ok(status(&owner.ticket, &next));
            }
            let rerolling = previous.preparation.as_ref().is_some_and(|preparation| preparation.reroll_attempt.is_some());
            if rerolling && (continuing && previous.checkpoint == 0 || replacing_choice || igp_append)
                && !existing.as_ref().is_some_and(|row| previous.rerolls(&snapshot.conversation["rerollRecovery"], row)) {
                return self.checkpoint_stale(owner, &previous, closing);
            }
            let written = existing.as_ref().filter(|_| rerolling).cloned();
            let mut message = if let Some(row) = existing {
                let expected = if previous.checkpoint > 0 { Some(output_message_id(&previous)) }
                    else { previous.preparation.as_ref().and_then(|preparation| preparation.continued_message_id.as_deref()) };
                if expected.is_some_and(|id| row["chatId"].as_str() != Some(id)) { return Err(invalid("stale-output")); }
                row
            } else { json!({}) };
            if !empty_choices && streamed_tail(&previous).is_none()
                && (previous.checkpoint == 0 || matches!(output, CheckpointRows::FirstChoice { .. } | CheckpointRows::FinalChoices { .. })) {
                // An output trigger's role for the reply stays.
                let role = if previous.reply_place.is_some() { message["role"].clone() }
                    else { json!(if continuing { MessageRole::Char } else { role }) };
                let Value::Object(fields) = json!({ "role": role, "data": text, "chatId": previous.message_id,
                    "saying": previous.target.character_id, "time": previous.message_time }) else { unreachable!() };
                message.as_object_mut().expect("output row is an object").extend(fields);
                if let Some(info) = info {
                    let stage1 = previous.preparation.as_ref().and_then(|value| Some(value.ready_at?.saturating_sub(value.normalized_at?))).unwrap_or(0);
                    message["generationInfo"] = json!({ "model": info.model, "generationId": previous.message_id,
                        "inputTokens": info.input_tokens, "outputTokens": info.output_tokens, "maxContext": info.max_context,
                        "stageTiming": { "stage1": stage1, "stage2": 0, "stage3": info.stage3, "stage4": info.stage4_started.map(|start| u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)).unwrap_or(0) } });
                    if let Some(tokens) = &info.token_breakdown { message["generationInfo"]["tokenBreakdown"] = tokens.clone(); }
                    message["promptInfo"] = info.prompt_info.clone().unwrap_or_else(|| json!({}));
                }
                if !variants.is_empty() {
                    // Each candidate copies the row as the send appended it, before its stage timings were recorded.
                    let mut snapshot = message.clone();
                    if let Some(fields) = snapshot.as_object_mut() { fields.remove("responseVariants"); }
                    if let Some(timing) = snapshot.pointer_mut("/generationInfo/stageTiming") { timing["stage3"] = json!(0); timing["stage4"] = json!(0); }
                    let group = &previous.message_id;
                    let candidates: Vec<Value> = variants.iter().enumerate().map(|(index, text)| {
                        let mut row = snapshot.clone();
                        row["data"] = Value::String(text.clone());
                        json!({ "id": format!("{group}:{index}"), "messages": [row] })
                    }).collect();
                    message["responseVariants"] = json!({ "groupId": group, "selectedId": format!("{group}:0"), "candidates": candidates });
                }
            } else if !empty_choices {
                message["data"] = Value::String(text.into_owned());
                // A partial or provisional choice keeps the original timing until the completed reply.
                if let Some(info) = info.filter(|info| streamed_tail(&previous).is_some() && info.stage4_started.is_some()
                    && matches!(output, CheckpointRows::Reply { .. } | CheckpointRows::FinalChoices { .. })) {
                    update_output_timings(&mut message, info);
                }
            }
            let edits = match effects.and_then(|plan| plan.reply_edits.as_ref()) {
                Some(edits) => {
                    // The paid reply is stored first, so a refused edit cannot lose it.
                    if !replacing_choice && !empty_choices || effects.is_some_and(|plan| plan.messages.is_some()) { return Err(invalid("output-edits")); }
                    let Some(edits) = self.generation_edited_rows(&previous, edits, empty_choices)?
                        else { return self.checkpoint_stale(owner, &previous, closing); };
                    if let Some(role) = &edits.reply_role { message["role"] = role.clone(); }
                    Some(edits)
                }
                None => None,
            };
            let index = edits.as_ref().and_then(|edits| edits.place.index).unwrap_or(index);
            let reply_removed = edits.as_ref().is_some_and(|edits| edits.place.index.is_none());
            let before_count = history_count_before_output(&previous);
            let mut start = index;
            let mut delete_count = i64::from(replacing);
            let mut rows = Vec::new();
            let mut ranges = Vec::new();
            let range = |start, delete_count, messages| ConversationMutation::ReplaceRange {
                character_id: previous.target.character_id.clone(), conversation_id: previous.target.conversation_id.clone(),
                start, delete_count, messages, conversation: None, configured_index: None, patch: None,
            };
            let mut units = None;
            // Edits another writer's messages can follow, or that already hold the row of the reply.
            let mut placed: Option<(i64, Vec<Value>)> = None;
            if let Some(effects) = effects {
                match variable_mutation(&self.connection, &snapshot, root.as_ref(), effects, &keys, &previous, before_count)? {
                    EffectPlan::Settled => {}
                    EffectPlan::Stale => return self.checkpoint_stale(owner, &previous, closing),
                    EffectPlan::Mutations(mutations) => units = Some(mutations),
                    EffectPlan::Edits { units: mutations, messages: MessageEdits { range: Some(ConversationMutation::ReplaceRange {
                        start: first, messages, ..
                    }), count, joined: Some(_), .. } } if (previous.checkpoint == 0 || replacing_choice) && count == before_count => {
                        placed = Some((first, messages));
                        units = (!mutations.is_empty()).then_some(mutations);
                    }
                    EffectPlan::Edits { units: mutations, messages: MessageEdits { range: Some(ConversationMutation::ReplaceRange {
                        start: first, delete_count: replaced, messages, ..
                    }), count, joined: None, .. } } if (previous.checkpoint == 0 || replacing_choice) && count == before_count
                        && (first + replaced == before_count || refresh && first + replaced < before_count) => {
                        if previous.preparation.as_ref().and_then(|value| value.window)
                            .is_some_and(|window| usize::try_from(first).map_or(true, |first| first < window.start)) {
                            return Err(invalid("window-edits"));
                        }
                        if refresh && first + replaced < before_count {
                            // Equal-length edits leave the provisional choice at its original index.
                            ranges.push(range(first, replaced, messages));
                        } else {
                            start = first;
                            // A continued reply already occupies the original tail in this suffix.
                            delete_count = replaced + i64::from(replacing_choice && !continuing);
                            rows = messages;
                            if continuing && !empty_choices {
                                // The final response replaces the old tail, already included in the planned suffix.
                                rows.pop().ok_or_else(|| invalid("output-edits"))?;
                            }
                        }
                        units = (!mutations.is_empty()).then_some(mutations);
                    }
                    EffectPlan::Edits { .. } => return Err(invalid("output-edits")),
                }
            }
            // Only the mutations left after checking originals need adoption. Reroll and tool calls are added below.
            let records_written = units.iter().flatten().map(UnitMutation::key)
                .filter(|key| ![&keys.variables, &keys.note, &keys.note_preset].contains(key)).map(|key| key.as_str().to_owned()).collect();
            if !empty_choices && !reply_removed && rerolling {
                // The reply was stored before the messages its listeners had put in front of it.
                if let Some(ahead) = effects.and_then(|plan| plan.reply_edits.as_ref()?.ahead) {
                    let first = snapshot.conversation.pointer_mut("/rerollRecovery/firstOutput").filter(|first| first["id"] == message["chatId"]);
                    if let Some(first) = first { first["offset"] = json!(ahead); }
                }
                units.get_or_insert_with(Vec::new).push(reroll_mutation(&self.connection, &previous, &mut snapshot.conversation, &keys,
                    &mut message, index, written.as_ref())?);
            }
            let tools = info.filter(|info| previous.needs_tool_calls(&info.tool_calls));
            if let Some(info) = tools {
                units.get_or_insert_with(Vec::new).push(tool_calls_mutation(&keys, &snapshot, &info.tool_calls));
            }
            let reply_place = if let Some(EditedRows { start: first, delete_count: replaced, rows: mut edited, reply_at, place, .. }) = edits {
                match reply_at.map(|at| &mut edited[at]) {
                    Some(row) if empty_choices => update_output_timings(row, info.ok_or_else(|| invalid("output-info"))?),
                    Some(row) => *row = message,
                    None if !empty_choices && !reply_removed => rows.push(message),
                    None => {}
                }
                if replaced > 0 || !edited.is_empty() { ranges.push(range(first, replaced, edited)); }
                Some(place)
            } else {
                if let Some((first, mut edited)) = placed {
                    let end = first + edited.len() as i64;
                    if empty_choices {
                        if let Some(row) = edited.last_mut().filter(|_| end == previous.fence.count) {
                            update_output_timings(row, info.ok_or_else(|| invalid("output-info"))?);
                        }
                    } else if replacing && (first..end).contains(&index) {
                        edited[(index - first) as usize] = message;
                    } else { rows.push(message); }
                    ranges.push(range(first, end - first, edited));
                } else if empty_choices {
                    if let Some(row) = rows.last_mut() {
                        update_output_timings(row, info.ok_or_else(|| invalid("output-info"))?);
                    }
                } else {
                    rows.push(message);
                }
                None
            };
            if !rows.is_empty() { ranges.push(range(start, delete_count, rows)); }
            if let CheckpointWrite::Strict(inlays) | CheckpointWrite::Late(inlays) = write { self.validate_generation_inlays(inlays, &ranges)?; }
            // A receive refuses the commit, and an attempt it left behind could not resolve until the receive ends.
            if self.generation_blocking_receive()?.is_some() { return Err(StoreError::CommitBusy); }
            // Even a no-op needs a fenced request and its durable receipt for recovery.
            let request_id = uuid::Uuid::new_v4().to_string();
            let commit = WorkingSetCommit {
                expected_revision: snapshot.revision, request_id: Some(request_id.clone()), binding_authority: Some(previous.target.binding_authority),
                unit_mutations: units,
                conversations: (!ranges.is_empty()).then_some(ranges), ..Default::default()
            };
            let attempt = Attempt { request_id, intent_digest: super::lww::commit_intent_digest(&commit)?,
                kind: AttemptKind::Output { sequence: checkpoint.sequence, output_hash: output_hash.clone(), tool_calls: tools.is_some() },
                expected_revision: snapshot.revision,
                edited_count: None, edited_tail: None, reroll_rows: None, joined: None, continued_hash: None, settles_memory: false, supa_memory_written: false, hypa_v2_written: false, hypa_v3_written: false, records_written, reply_place };
            let mut issued = previous.clone();
            issued.staged_choices = staged_choices;
            issued.tool_variables |= (closing || tools.is_some()) && effects.is_some_and(|plan| !plan.assignments.is_empty());
            issued.attempt = Some(attempt.clone());
            self.generation_replace_record(&owner.ticket, &previous, &issued)?;
            #[cfg(test)]
            BEFORE_CHECKPOINT_COMMIT.with(|hook| hook.borrow_mut().take()).map(|hook| hook());
            let (result, resolution) = self.waiting_for_admission(|store| {
                let result = store.commit_holding(&commit, |store| store.generation_barrier(owner, &attempt));
                (result, store.generation_resolve_attempt(&owner.ticket, &issued))
            });
            let resolved = resolution?;
            // Refreshes reuse sequence one. The old receipt cannot acknowledge a rejected write.
            if resolved.checkpoint == checkpoint.sequence && (!refresh || resolved.execution.as_ref()
                .and_then(|run| run.output_receipt.as_ref()).is_some_and(|receipt| receipt.request_id == attempt.request_id)) {
                return Ok(status(&owner.ticket, &resolved));
            }
            // After a commit that landed since the snapshot, a new frozen request joins the conversation it left.
            if matches!(result, Err(StoreError::RevisionConflict { .. })) && resolved.phase == Phase::Running && retries < MAX_REVISION_RETRIES {
                retries += 1;
                previous = resolved;
                continue;
            }
            result?;
            return Err(invalid("receipt-missing"));
        }
    }

    fn checkpoint_stale(&mut self, owner: &Owner, previous: &Record, closing: bool) -> StoreResult<Status> {
        if closing { return Err(invalid("stale-target")); }
        self.generation_stale(&owner.ticket, previous)
    }

    #[cfg(test)]
    pub(super) fn generation_close_output_held(&mut self, owner: &Owner, previous: Record, output: &ClosingOutput) -> StoreResult<Record> {
        self.generation_close_output_with_effects_held(owner, previous, output, None)
    }

    // The per-ticket gate stays held across the partial write and the caller's decision.
    pub(super) fn generation_close_output_with_effects_held(&mut self, owner: &Owner, previous: Record, output: &ClosingOutput,
        variables: Option<&PreparedVariablePlan>) -> StoreResult<Record> {
        require_owner(&previous, owner)?;
        let open = previous.execution.as_ref().is_some_and(|execution| {
            execution.dispatch_id.is_some() && execution.cancel.is_none() && execution.terminal.is_none()
        });
        if !open || previous.phase != Phase::Running || previous.checkpoint != 0 {
            return Ok(previous);
        }
        let previous = if previous.attempt.is_some() {
            self.generation_resolve_attempt(&owner.ticket, &previous)
                .or_else(|_| self.generation_record(&owner.ticket))?
        } else { previous };
        if previous.phase != Phase::Running || previous.checkpoint != 0 || previous.attempt.is_some() {
            return Ok(previous);
        }
        let checkpoint = Checkpoint { sequence: 1, text: output.text.to_string() };
        // On an unavailable write, retain any issued attempt and still record the requested end. The owner writes the
        // output again when it settles.
        let _ = self.generation_write_checkpoint_held(owner, previous, &checkpoint, variables, Some(&output.info),
            CheckpointWrite::Partial { closing: true, prepared_inlays: output.prepared_inlays.as_deref().unwrap_or_default() });
        let resolved = self.generation_record(&owner.ticket)?;
        require_owner(&resolved, owner)?;
        Ok(resolved)
    }

    // The end is durable before its closing output, so a refused write leaves the text with the owner alone. A busy
    // store keeps the owner's obligation, and any other refusal ends the send without the output.
    pub(super) fn generation_retry_closing_output_held(&mut self, owner: &Owner, previous: Record, output: &ClosingOutput,
        variables: Option<&PreparedVariablePlan>) -> StoreResult<Record> {
        if rowless_dispatch(&previous).is_none() || previous.attempt.is_some() || previous.tool_unit_receipt().is_some()
            || !previous.execution.as_ref().is_some_and(|run| matches!(run.terminal, Some(TerminalDecision::Cancelled { .. } | TerminalDecision::Failed { .. }))) {
            return Ok(previous);
        }
        let checkpoint = Checkpoint { sequence: 1, text: output.text.to_string() };
        let write = CheckpointWrite::Partial { closing: true, prepared_inlays: output.prepared_inlays.as_deref().unwrap_or_default() };
        if let Err(StoreError::CommitBusy) = self.generation_write_checkpoint_held(owner, previous, &checkpoint, variables, Some(&output.info), write) {
            return Err(StoreError::CommitBusy);
        }
        self.generation_record(&owner.ticket)
    }
}

impl PersistentStore {
    // Accepted only for the exact offered sequence and hash with its retained receipt; uncommitted only once nothing is pending.
    pub(crate) fn generation_resolve_output(&mut self, owner: &Owner, sequence: u64, output_hash: &str) -> StoreResult<OutputResolution> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        self.generation_resolve_output_held(owner, sequence, output_hash)
    }

    pub(crate) fn generation_offer_stream_output(&mut self, owner: &Owner, checkpoint: &Checkpoint, output_hash: &str,
        effects: &PreparedVariablePlan, info: &OutputInfo, rows: CheckpointRows, inlays: &[String]) -> StoreResult<Option<OutputResolution>> {
        rows.validate_offer(checkpoint.sequence)?;
        if matches!(rows, CheckpointRows::EmptyChoices) { return Err(invalid("checkpoint-sequence")); }
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        let previous = match self.generation_resolve_attempt(&owner.ticket, &previous) {
            Ok(record) => record,
            Err(StoreError::CommitBusy) => return Ok(Some(OutputResolution::Unresolved)),
            Err(error) => return Err(error),
        };
        // Only the exact staged receipt permits replacing a terminal frame. A closing preview
        // may have the same sequence and text without a recorded cancellation.
        let replacing = rows.previous_choice().is_some();
        if previous.checkpoint != u64::from(replacing) || replacing && !previous.staged_choices
            || previous.execution.as_ref().is_some_and(|execution| execution.cancel.is_some() || execution.terminal.is_some()) {
            return Ok(None);
        }
        let written = self.generation_write_checkpoint_with_variants(owner, previous, checkpoint, Some(effects), Some(info), rows, CheckpointWrite::Strict(inlays));
        if matches!(written, Err(StoreError::CommitBusy)) { return Ok(Some(OutputResolution::Unresolved)); }
        // A rejected refresh can leave a valid receipt for the old text at sequence one. A stored write also ends the send
        // when its message edits removed the reply.
        if replacing {
            let written = written?;
            if written.phase != Phase::Running && (checkpoint.sequence == 1 || written.checkpoint.0 < checkpoint.sequence) {
                return Ok(Some(OutputResolution::Uncommitted));
            }
        }
        self.generation_resolve_output_held(owner, checkpoint.sequence, output_hash).map(Some)
    }

    pub(crate) fn generation_resolve_stream_output(&mut self, owner: &Owner, sequence: u64, output_hash: &str, first_choice: bool)
        -> StoreResult<Option<OutputResolution>> {
        let gate = segment_gate(&owner.ticket)?;
        let _segment = gate.lock().map_err(|_| invalid("segment-poisoned"))?;
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        // A lost acknowledgement may race the closing write, including a closing row with the same hash.
        let has_output = previous.checkpoint > 0
            || previous.attempt.as_ref().is_some_and(|attempt| matches!(attempt.kind, AttemptKind::Output { .. }));
        if sequence == 1 && has_output && previous.staged_choices != first_choice
            || previous.execution.as_ref().is_some_and(|execution| execution.cancel.is_some()) {
            return Ok(None);
        }
        self.generation_resolve_output_held(owner, sequence, output_hash).map(Some)
    }

    fn generation_resolve_output_held(&mut self, owner: &Owner, sequence: u64, output_hash: &str) -> StoreResult<OutputResolution> {
        let previous = self.generation_record(&owner.ticket)?;
        require_owner(&previous, owner)?;
        let execution = previous.execution.as_ref().ok_or_else(|| invalid("execution-evidence-lost"))?;
        if execution.dispatch_id.is_none() { return Err(invalid("dispatch-required")); }
        let record = match self.generation_resolve_attempt(&owner.ticket, &previous) {
            Ok(record) => record,
            Err(StoreError::CommitBusy) => return Ok(OutputResolution::Unresolved),
            Err(error) => return Err(error),
        };
        if record.attempt.is_some() { return Ok(OutputResolution::Unresolved); }
        if record.checkpoint < sequence { return Ok(OutputResolution::Uncommitted); }
        if record.checkpoint > sequence { return Err(invalid("checkpoint-sequence")); }
        if record.output_hash.as_deref() != Some(output_hash) { return Err(invalid("checkpoint-integrity")); }
        if self.library_identity()? != record.target.library_identity || self.lww_binding_authority()? != record.target.binding_authority {
            return Err(invalid("stale-target"));
        }
        match self.generation_output_receipt(&record, sequence, output_hash)? {
            ReceiptCheck::Verified(receipt) => Ok(OutputResolution::Committed(receipt)),
            ReceiptCheck::Missing => Err(invalid("output-evidence-unavailable")),
            ReceiptCheck::Mismatch => Err(invalid("receipt-integrity")),
        }
    }
}
