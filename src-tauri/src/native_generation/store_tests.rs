use super::*;
use super::test_rows::{add_unread, as_read};
use crate::persistent_store::{device_store, lww, RootMutation};
use crate::native_generation::service::{self, PreparedGeneration};
use std::{panic::{catch_unwind, AssertUnwindSafe}, path::Path, process::Command, sync::{mpsc, Barrier}, thread};

fn fixture() -> (tempfile::TempDir, PersistentStore) {
    fixture_with_conversations(1)
}

fn fixture_with_conversations(count: usize) -> (tempfile::TempDir, PersistentStore) {
    let directory = tempfile::tempdir().unwrap();
    let mut store = PersistentStore::open(directory.path()).unwrap();
    let mut database: Value = serde_json::from_str(include_str!("../../fixtures/persistent-fixture.json")).unwrap();
    database["characters"][0]["chats"][0]["futureMetadata"] = json!({"keep": [1, 2]});
    database["characters"][0]["chats"][0]["message"][0]["futureMessage"] = json!({"keep": true});
    let prototype = database["characters"][0]["chats"][0].clone();
    for index in 1..count {
        let mut conversation = prototype.clone();
        conversation["id"] = json!(format!("conv-native-{index}"));
        database["characters"][0]["chats"].as_array_mut().unwrap().push(conversation);
    }
    let characters = database.as_object_mut().unwrap().remove("characters").unwrap();
    let presets = database.as_object_mut().unwrap().remove("botPresets").unwrap();
    let stage = store.replace_begin().unwrap();
    store.replace_put_root(&stage.staging_id, &database).unwrap();
    store.replace_put_presets(&stage.staging_id, presets.as_array().unwrap()).unwrap();
    store.replace_add_characters(&stage.staging_id, characters.as_array().unwrap()).unwrap();
    store.replace_commit(&stage.staging_id, Some(0)).unwrap();
    (directory, store)
}

fn target(store: &PersistentStore) -> Target {
    Target { character_id: "char-b".into(), conversation_id: "conv-beta".into(),
        expected_revision: store.revision().unwrap(), library_identity: store.library_identity().unwrap(),
        binding_authority: store.lww_binding_authority().unwrap() }
}

fn start(store: &mut PersistentStore) -> (Owner, StoredHistory) {
    let ticket = store.generation_reserve(target(store)).unwrap();
    match store.generation_start(&ticket).unwrap() {
        Start::Started { owner, history, status } => {
            assert_eq!(status.phase, Phase::Running);
            (owner, history)
        }
        Start::Existing(_) => panic!("first start did not obtain ownership"),
    }
}

fn checkpoint(sequence: u64, text: &str) -> Checkpoint {
    Checkpoint { sequence, text: text.into() }
}

fn conversation(store: &PersistentStore) -> Value {
    store.read_conversation("char-b", "conv-beta", None).unwrap().unwrap().value
}

fn edit_message(store: &mut PersistentStore, data: &str) {
    let mut message = conversation(store)["message"][0].clone();
    message["data"] = json!(data);
    store.commit(&WorkingSetCommit {
        expected_revision: store.revision().unwrap(),
        conversations: Some(vec![ConversationMutation::ReplaceRange {
            character_id: "char-b".into(), conversation_id: "conv-beta".into(), start: 0, delete_count: 1,
            messages: vec![message], conversation: None, configured_index: None, patch: None,
        }]), ..Default::default()
    }).unwrap();
}

fn assert_error<T: std::fmt::Debug>(result: StoreResult<T>, code: &str) {
    assert!(matches!(result, Err(StoreError::Validation { ref message }) if message == &format!("native-generation:{code}")), "{result:?}");
}

fn protection_target() -> NativeGenerationTarget<'static> {
    NativeGenerationTarget::Conversation { character_id: "char-b", conversation_id: "conv-beta" }
}

fn journal_body(store: &PersistentStore) -> Option<String> {
    store.device_store().unwrap().connection().query_row(
        "SELECT value FROM device_settings WHERE key=?1", [JOURNAL_KEY], |row| row.get(0)).optional().unwrap()
}

fn with_protection_guards<T>(store: &PersistentStore, read: impl FnOnce(&Connection, &Connection) -> T) -> T {
    let device = rusqlite::Transaction::new_unchecked(store.device_store().unwrap().connection(), rusqlite::TransactionBehavior::Immediate).unwrap();
    let library = rusqlite::Transaction::new_unchecked(&store.connection, rusqlite::TransactionBehavior::Immediate).unwrap();
    read(&device, &library)
}

fn protected(store: &PersistentStore, target: NativeGenerationTarget<'_>) -> StoreResult<bool> {
    let before = journal_body(store);
    let revision = store.revision().unwrap();
    let changes = |connection: &Connection| connection.query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0)).unwrap();
    let device_changes = changes(store.device_store().unwrap().connection());
    let library_changes = changes(&store.connection);
    let result = with_protection_guards(store, |device, library| has_protected_target(device, library, target));
    assert_eq!(journal_body(store), before);
    assert_eq!(store.revision().unwrap(), revision);
    assert_eq!(changes(store.device_store().unwrap().connection()), device_changes);
    assert_eq!(changes(&store.connection), library_changes);
    result
}

#[test]
fn protected_target_tracks_native_lifecycle_and_parent_scope() {
    let (_directory, mut store) = fixture_with_conversations(2);
    assert!(!protected(&store, protection_target()).unwrap());
    let ticket = store.generation_reserve(target(&store)).unwrap();
    assert!(!protected(&store, protection_target()).unwrap());
    let Start::Started { owner, .. } = store.generation_start(&ticket).unwrap() else { panic!("not started") };
    assert!(protected(&store, protection_target()).unwrap());
    assert!(protected(&store, NativeGenerationTarget::Character { character_id: "char-b" }).unwrap());
    assert!(!protected(&store, NativeGenerationTarget::Conversation { character_id: "char-b", conversation_id: "conv-native-1" }).unwrap());
    assert!(!protected(&store, NativeGenerationTarget::Character { character_id: "other" }).unwrap());
    assert!(!protected(&store, NativeGenerationTarget::Character { character_id: &"x".repeat(513) }).unwrap());
    store.generation_finish(&owner, false).unwrap();
    assert!(!protected(&store, protection_target()).unwrap());
    let (owner, _) = start(&mut store);
    store.generation_finish(&owner, true).unwrap();
    assert!(!protected(&store, protection_target()).unwrap());

    let (_directory, mut failed, intent) = effects_fixture(json!({"preset":{"maxContext":1}}));
    let ticket = service::reserve_ollama(&mut failed, &intent).unwrap();
    assert!(matches!(service::prepare_reserved_ollama(&mut failed, &ticket).unwrap(), PreparedGeneration::Failed { .. }));
    assert!(!protected(&failed, NativeGenerationTarget::Character { character_id: "character" }).unwrap());
}

#[test]
fn protected_target_survives_runtime_restart_until_explicit_recovery() {
    const TEST: &str = "protected_target_survives_runtime_restart_until_explicit_recovery";
    if let Some(root) = restart_root(TEST) {
        let mut store = PersistentStore::open(&root).unwrap();
        let journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
        assert!(journal.records.values().all(|record| record.session.as_deref() != Some(runtime_session_id())));
        assert!(protected(&store, protection_target()).unwrap());
        assert_eq!(store.generation_reconcile_orphans().unwrap()[0].phase, Phase::Interrupted);
        assert!(!protected(&store, protection_target()).unwrap());
        return;
    }
    let (directory, mut store) = fixture();
    start(&mut store);
    drop(store);
    run_in_restarted_process(TEST, directory.path());
}

#[test]
fn protected_target_retains_pending_id_and_output_proof_across_phase_and_runtime() {
    for history_ids in [false, true] {
        for receipt_exists in [false, true] {
            let (_directory, mut store, owner) = if history_ids {
                let (directory, mut store, intent) = effects_fixture(json!({}));
                let owner = effects_owner(&mut store, &intent);
                if receipt_exists { lagging_id_journal(&mut store, &owner); }
                else { interrupt_ids_after_intent(&mut store, &owner); }
                (directory, store, owner)
            } else {
                let (directory, mut store) = fixture();
                let (owner, _) = start(&mut store);
                if receipt_exists { checkpoint_with_lagging_journal(&mut store, &owner); }
                else { interrupt_after_reservation(&mut store, &owner); }
                (directory, store, owner)
            };
            let query = if history_ids { NativeGenerationTarget::Character { character_id: "character" } } else { protection_target() };
            let record = store.generation_record(&owner.ticket).unwrap();
            let attempt = record.attempt.as_ref().unwrap();
            let actual_receipt: bool = store.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM lww_requests WHERE request_id=?1)", [&attempt.request_id], |row| row.get(0)).unwrap();
            assert_eq!(actual_receipt, receipt_exists);
            assert!(protected(&store, query).unwrap());
            let mut journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
            let pending = journal.records.get_mut(&owner.ticket.sequence.0).unwrap();
            pending.session = Some(uuid::Uuid::new_v4().to_string());
            // A terminal label cannot discard an unresolved persisted segment.
            pending.phase = Phase::Interrupted;
            write_journal(store.device_store().unwrap().connection(), &journal).unwrap();
            assert!(protected(&store, query).unwrap());
            assert_eq!(store.generation_record(&owner.ticket).unwrap().attempt, record.attempt);
        }
    }
}

// A dead session's record whose attempt can never resolve stays protected, and a native send elsewhere still begins:
// an Effect attempt without its receipt, or a HistoryIds attempt whose conversation is gone.
#[test]
fn a_stuck_record_of_a_dead_session_does_not_block_a_send_to_another_conversation() {
    for stuck_on in ["effect", "gone-history-ids"] {
        let mut database = super::preparation_tests::database(&json!({"messages": super::preparation_tests::cases()["effectMessages"].clone()}));
        let mut elsewhere = database["characters"][0]["chats"][0].clone();
        elsewhere["id"] = json!("other-conversation");
        database["characters"][0]["chats"].as_array_mut().unwrap().push(elsewhere);
        let (_directory, mut store, intent) = super::preparation_tests::stored(&database);
        let owner = effects_owner(&mut store, &intent);
        if stuck_on == "effect" {
            lww::AFTER_INTENT_RESERVED.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("synthetic kill after the reservation"))));
            assert!(catch_unwind(AssertUnwindSafe(|| store.generation_ensure_history_ids(&owner))).is_err());
        } else {
            interrupt_ids_after_intent(&mut store, &owner);
        }
        // The intent row removed outside the product, then its session ended.
        let attempt = store.generation_record(&owner.ticket).unwrap().attempt.unwrap();
        store.device_store().unwrap().connection().execute("DELETE FROM lww_intents WHERE request_id=?1", [&attempt.request_id]).unwrap();
        end_process(&store, &owner);
        if stuck_on == "effect" {
            assert_error(store.generation_recover(&owner.ticket), "receipt-missing");
        } else {
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
                conversations: Some(vec![ConversationMutation::Delete { character_id: "character".into(), conversation_id: "conversation".into() }]),
                ..Default::default() }).unwrap();
            assert!(matches!(store.generation_recover(&owner.ticket), Err(StoreError::Validation { .. })));
        }
        let stuck = store.generation_record(&owner.ticket).unwrap();
        let mut other = intent.clone();
        other.target.conversation_id = "other-conversation".into();
        other.target.expected_revision = store.revision().unwrap();
        let ticket = service::reserve_ollama(&mut store, &other).unwrap();
        let sender = Owner { ticket, session: runtime_session_id().into(), token: uuid::Uuid::new_v4().to_string() };
        assert!(matches!(store.generation_begin_preparing(&sender, &uuid::Uuid::new_v4().to_string()), Ok(Start::Started { .. })), "{stuck_on}");
        assert_eq!(store.generation_record(&owner.ticket).unwrap(), stuck, "{stuck_on}");
        assert!(protected(&store, NativeGenerationTarget::Conversation { character_id: "character", conversation_id: "conversation" }).unwrap());
    }
}

fn end_process(store: &PersistentStore, owner: &Owner) {
    let mut journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
    journal.records.get_mut(&owner.ticket.sequence.0).unwrap().session = Some(uuid::Uuid::new_v4().to_string());
    write_journal(store.device_store().unwrap().connection(), &journal).unwrap();
}

// The library refuses the rows of the first conversation, as a full disk refuses every write.
fn refuse_rows(store: &PersistentStore) {
    store.connection.execute_batch("CREATE TRIGGER synthetic_refusal BEFORE INSERT ON messages WHEN NEW.conversation_id='conversation'
        BEGIN SELECT RAISE(ABORT,'synthetic refusal'); END;").unwrap();
}

fn accept_rows(store: &PersistentStore) { store.connection.execute_batch("DROP TRIGGER synthetic_refusal").unwrap(); }

// A send of a process that ended after the library refused the commit of its reply three times, with the rows that the commit
// would have left.
fn given_up_reply(kind: &str) -> (tempfile::TempDir, PersistentStore, Vec<OllamaIntent>, Owner, String, Vec<Value>) {
    // The stream of a silent Continue ends without a value, so its message keeps the information it has.
    let silent = kind == "silent-continue";
    let streams = silent || matches!(kind, "stream" | "streamed-continue");
    let (directory, mut store, mut intents) = owned_fixture_with(2, &json!({"root":{"useStreaming":streams}, "messages":[
        {"role":"user","data":"Question.","chatId":"question"}, {"role":"char","data":"The","chatId":"reply"}]}));
    if kind.ends_with("continue") { intents[0].mode = SendMode::Continue { used_continue_tokens: 0 }; }
    let (owner, lifecycle) = issued(&mut store, &intents[0]);
    let mut info = OutputInfo { model: "Synthetic model".into(), input_tokens: 3.into(), output_tokens: 2.into(), max_context: 200.into(),
        stage3: 17, stage4_started: None, prompt_info: Some(json!({"synthetic":true})),
        tool_calls: if kind == "choices" { tool_output_info().tool_calls } else { Vec::new() }, finish: vec![Some("stop".into()), Some("length".into())], token_breakdown: None, empty: silent };
    let first = (kind == "later-choices").then(|| commit_first_choice(&mut store, &owner, &info));
    // More than the saved reply can hold.
    if kind == "oversized" { info.prompt_info = Some(json!({"promptText":"x".repeat(MAX_PROMPT_INFO_BYTES)})); }
    if streams && !silent { assert!(store.generation_save_stream_partial(&owner, &lifecycle, 1, &partial_output("The wh"), None).unwrap()); }
    let output = checkpoint(1 + u64::from(first.is_some()), "The whole reply.");
    let variants = if matches!(kind, "choices" | "later-choices") { vec![output.text.clone(), "Another reply.".into()] } else { Vec::new() };
    let rows = match first {
        Some(first) => CheckpointRows::FinalChoices { first, role: MessageRole::Char, variants },
        None if kind == "first-choice" => CheckpointRows::FirstChoice { first: None, role: MessageRole::Char, variants },
        None => CheckpointRows::Reply { role: MessageRole::Char, variants },
    };
    refuse_rows(&store);
    let effects = PreparedVariablePlan::default();
    let _ = if streams {
        store.generation_offer_stream_output(&owner, &output, &text_hash(&output.text), &effects, &info, rows, &[]).map(|_| ())
    } else { store.generation_output_commit_with_variants(&owner, &output, &effects, &info, rows).map(|_| ()) };
    let request = store.generation_record(&owner.ticket).unwrap().attempt.unwrap().request_id;
    for _ in 0..3 { let _ = store.lww_recover_intents(); }
    assert!(store.lww_intent_set_aside(&request).unwrap(), "{kind}");
    end_process(&store, &owner);
    let commit = store.lww_unfinished_commit(&request).unwrap().unwrap();
    let Some([ConversationMutation::ReplaceRange { start, delete_count, messages, .. }]) = commit.conversations.as_deref()
        else { panic!("no row of the reply") };
    let mut whole = stored_rows(&store);
    whole.splice(*start as usize..(start + delete_count) as usize, messages.iter().cloned());
    let reply = whole.iter().find(|row| row["data"] == "The whole reply.").unwrap_or_else(|| panic!("{kind}"));
    assert_eq!(reply.get("generationInfo").is_some(), !silent, "{kind}");
    (directory, store, intents, owner, request, whole)
}

// The next process tries the commit again. While the library still refuses it, the text stays and only its own conversation
// waits. Another writer's commit in between makes the old one useless, not the reply.
#[test]
fn a_given_up_reply_is_stored_whole_and_once_by_the_next_process() {
    for kind in ["stream", "choices", "first-choice", "later-choices", "continue", "streamed-continue", "silent-continue"] {
        for (moved, refusals) in [(false, 0), (true, 0), (false, 2), (true, 1)] {
            let case = format!("{kind}, moved {moved}, refused {refusals} times");
            let (directory, mut store, intents, owner, _, whole) = given_up_reply(kind);
            let before = stored_rows(&store);
            if moved {
                let revision = store.revision().unwrap();
                crate::persistent_store::commit::incremental_commit(&mut store.connection, revision, |_, _| Ok(()), |_, _, _| Ok(())).unwrap();
            }
            drop(store);
            for look in 0..refusals {
                let mut store = PersistentStore::open(directory.path()).unwrap();
                assert!(store.generation_recover(&owner.ticket).is_err(), "{case}");
                assert!(store.generation_left_open(&owner.ticket).unwrap(), "{case}");
                assert_eq!((stored_rows(&store), pending_intents(&store)), (before.clone(), 0), "{case}");
                let mut own = intents[0].clone();
                own.target.expected_revision = store.revision().unwrap();
                let own = service::reserve_ollama(&mut store, &own).unwrap();
                assert_error(store.generation_start_preparation(&own), "target-active");
                if look == 0 { ready_owned(&mut store, &intents[1]); }
            }
            let mut store = PersistentStore::open(directory.path()).unwrap();
            accept_rows(&store);
            let ended = store.generation_recover(&owner.ticket).unwrap();
            assert_eq!((&ended.phase, ended.pending_commit), (&Phase::Interrupted, false), "{case}");
            assert_eq!(store.generation_recover(&owner.ticket).unwrap(), ended, "{case}");
            assert_eq!((stored_rows(&store), pending_intents(&store)), (whole, 0), "{case}");
            let call = (kind == "choices").then(|| json!({"roll":tool_output_info().tool_calls[1].1}));
            assert_eq!(effects_conversation(&store).get("toolCalls"), call.as_ref(), "{case}");
            assert!(!store.generation_left_open(&owner.ticket).unwrap(), "{case}");
            ready_owned(&mut store, &intents[0]);
            if refusals == 0 { ready_owned(&mut store, &intents[1]); }
        }
    }
}

// A reply with more around it than can be saved keeps its text.
#[test]
fn a_given_up_reply_that_is_too_large_to_save_whole_keeps_its_text() {
    let (_directory, mut store, _, owner, _, whole) = given_up_reply("oversized");
    let rows = stored_rows(&store);
    assert!(store.generation_recover(&owner.ticket).is_err());
    assert_eq!((stored_rows(&store), pending_intents(&store)), (rows, 0));
    accept_rows(&store);
    assert_eq!(store.generation_recover(&owner.ticket).unwrap().phase, Phase::Interrupted);
    let (rows, reply) = (stored_rows(&store), whole.last().unwrap());
    assert_eq!(rows.len(), whole.len());
    for field in ["data", "chatId", "role", "time"] { assert_eq!(rows.last().unwrap()[field], reply[field], "{field}"); }
    assert_eq!(rows.last().unwrap()["generationInfo"]["stopReason"], "stop");
}

// Rows of a commit without its receipt show that the library has it. Nothing is written again, and both conversations go on.
#[test]
fn a_given_up_reply_that_the_library_shows_ends_with_the_stored_rows() {
    let (_directory, mut store, intents, owner, request, _) = given_up_reply("choices");
    assert_eq!(store.connection.execute("UPDATE lww_units SET version=?1 WHERE key=?2",
        params![request, r#"["messages","character","conversation"]"#]).unwrap(), 1);
    let before = stored_rows(&store);
    let ended = store.generation_recover(&owner.ticket).unwrap();
    assert_eq!((&ended.phase, ended.pending_commit), (&Phase::Interrupted, false));
    accept_rows(&store);
    assert_eq!(store.generation_recover(&owner.ticket).unwrap(), ended);
    assert_eq!(stored_rows(&store), before);
    ready_owned(&mut store, &intents[0]);
    ready_owned(&mut store, &intents[1]);
}

// Without the commit, only the text that was saved from the stream can still be stored.
#[test]
fn a_reply_is_kept_while_its_commit_or_its_saved_text_is_there() {
    for (kind, saved) in [("choices", false), ("stream", true)] {
        let (_directory, store, _, owner, request, _) = given_up_reply(kind);
        assert!(store.generation_keeps_reply(&owner.ticket).unwrap(), "{kind}");
        for table in ["lww_intent_failures", "lww_intents"] {
            store.device_store().unwrap().connection().execute(&format!("DELETE FROM {table} WHERE request_id=?1"), [&request]).unwrap();
        }
        assert_eq!(store.generation_keeps_reply(&owner.ticket).unwrap(), saved, "{kind}");
    }
    let (_directory, mut store) = fixture();
    let (owner, _) = start(&mut store);
    checkpoint_with_lagging_journal(&mut store, &owner);
    store.device_store().unwrap().connection().execute("DELETE FROM lww_intents", []).unwrap();
    assert!(store.generation_keeps_reply(&owner.ticket).unwrap());
}

// The page follows such a send without holding itself for it.
#[tokio::test]
async fn a_send_of_an_ended_process_is_listed_as_recovering_until_its_reply_is_stored() {
    use crate::native_generation::commands;
    use crate::persistent_store::commands::{with_store, with_store_mut, PersistentStoreState};
    use tauri::Manager;
    let (_directory, store, _, owner, _, whole) = given_up_reply("choices");
    let app = crate::test_app::mock_app();
    app.manage(PersistentStoreState::with_test_store(store));
    let look = || commands::status(app.handle().clone(), owner.ticket.clone(), None);
    for _ in 0..2 {
        let listed = commands::active(app.handle().clone()).await.unwrap();
        assert!(listed.len() == 1 && listed[0].recovering);
        let status = look().await.unwrap();
        assert_eq!((status.phase, status.recovering, status.reply_kept), (Phase::Running, true, true));
        assert_eq!(commands::proof(app.handle().clone(), owner.ticket.clone(), None).await.unwrap().at, "issued");
    }
    with_store_mut(app.state(), |store| { accept_rows(store); Ok(()) }).unwrap();
    let status = look().await.unwrap();
    assert_eq!((status.phase, status.recovering, status.reply_kept), (Phase::Interrupted, false, false));
    assert_eq!(with_store(app.state(), |store| Ok(stored_rows(store))).unwrap(), whole);
}

// A record that no pass can settle ends as an interrupted send, in its own process and in the next one. The library keeps its
// rows, a reply that was only saved is stored, and neither its conversation nor another one waits for it.
#[test]
fn a_record_that_cannot_settle_ends_with_what_is_stored_and_frees_every_send() {
    for (cause, restarted) in [("output", false), ("output", true), ("patch", false), ("patch", true), ("receipt", true), ("saved-text", true)] {
        let case = format!("{cause}, restarted {restarted}");
        let streams = matches!(cause, "patch" | "saved-text");
        let (_directory, mut store, intents) = owned_fixture_with(2, &json!({"root":{"useStreaming":streams}}));
        let (owner, lifecycle) = issued(&mut store, &intents[0]);
        let before = stored_rows(&store);
        if streams { assert!(store.generation_save_stream_partial(&owner, &lifecycle, 1, &partial_output("Saved text"), None).unwrap()); }
        match cause {
            "patch" => {
                let patch = metadata_patch(&store, Vec::new(), Some(json!({"$seen":true})));
                with_lagging_journal(&mut store, &owner, |store| store.generation_request_patch(&owner, patch).unwrap());
            }
            "saved-text" => { store.device_store().unwrap().connection().execute("UPDATE device_settings SET value='{' WHERE key=?1",
                [stream_partial_key(&owner.ticket)]).unwrap(); }
            _ => { checkpoint_with_lagging_journal(&mut store, &owner); }
        }
        let revision = store.revision().unwrap();
        let mut journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
        let record = journal.records.get_mut(&owner.ticket.sequence.0).unwrap();
        // The journal then refuses the receipt that the attempt waits for.
        if matches!(cause, "output" | "patch") { record.target.expected_revision = revision; }
        if cause == "receipt" {
            let request = &record.attempt.as_ref().unwrap().request_id;
            store.connection.execute("UPDATE lww_requests SET digest=?2 WHERE request_id=?1", params![request, "0".repeat(64)]).unwrap();
        }
        if restarted { record.session = Some(uuid::Uuid::new_v4().to_string()); }
        write_journal(store.device_store().unwrap().connection(), &journal).unwrap();
        assert!(protected(&store, NativeGenerationTarget::Character { character_id: "character" }).unwrap(), "{case}");
        // The next process settles it before it begins a send to another conversation.
        if restarted { ready_owned(&mut store, &intents[1]); }
        let ended = service::resolve_owner(&mut store, &owner.ticket).unwrap();
        assert_eq!((&ended.phase, ended.pending_commit), (&Phase::Interrupted, false), "{case}");
        if cause == "output" { assert_eq!(ended.committed_revision, Some(revision), "{case}"); }
        let rows = stored_rows(&store);
        assert_eq!(rows[..before.len()], before[..], "{case}");
        let reply: Vec<_> = rows[before.len()..].iter().map(|row| row["data"].as_str().unwrap()).collect();
        assert_eq!(reply, match cause { "output" | "receipt" => vec!["committed"], "patch" => vec!["Saved text"], _ => vec![] }, "{case}");
        assert!(!protected(&store, NativeGenerationTarget::Conversation { character_id: "character", conversation_id: "conversation" }).unwrap(), "{case}");
        ready_owned(&mut store, &intents[0]);
        if !restarted { ready_owned(&mut store, &intents[1]); }
    }
}

#[test]
fn protected_target_uses_guarded_library_and_binding_identity() {
    for replacement in [false, true] {
        let (_directory, mut store) = fixture();
        let (owner, _) = start(&mut store);
        checkpoint_with_lagging_journal(&mut store, &owner);
        let before = journal_body(&store);
        assert!(protected(&store, protection_target()).unwrap());
        if replacement {
            let mut database: Value = serde_json::from_str(include_str!("../../fixtures/persistent-fixture.json")).unwrap();
            let characters = database.as_object_mut().unwrap().remove("characters").unwrap();
            let presets = database.as_object_mut().unwrap().remove("botPresets").unwrap();
            let stage = store.replace_begin().unwrap();
            store.replace_put_root(&stage.staging_id, &database).unwrap();
            store.replace_put_presets(&stage.staging_id, presets.as_array().unwrap()).unwrap();
            store.replace_add_characters(&stage.staging_id, characters.as_array().unwrap()).unwrap();
            store.replace_commit(&stage.staging_id, Some(store.revision().unwrap())).unwrap();
            assert!(store.read_conversation("char-b", "conv-beta", None).unwrap().is_some());
        } else {
            let selection = super::super::sync_selection::read(&store.connection).unwrap();
            store.lww_switch_target(&lww::Header {
                binding_authority: store.lww_binding_authority().unwrap(), request_id: uuid::Uuid::new_v4().to_string(),
            }, &super::super::sync_selection::BindingSelectionChange {
                expected_epoch: selection.epoch, new_epoch: uuid::Uuid::new_v4().to_string(),
                target: super::super::sync_selection::SyncTarget::None,
                library_id: None, target_id: None, inspection_id: None, initial_publication: false,
            }).unwrap();
        }
        assert!(!protected(&store, protection_target()).unwrap());
        assert_eq!(journal_body(&store), before);
    }
}

#[test]
fn protected_target_refuses_missing_identity_or_device_access_even_without_journal() {
    for corruption in ["empty-library", "malformed-library", "authority", "device-table"] {
        let (_directory, store) = fixture();
        match corruption {
            "empty-library" => { store.connection.execute("UPDATE meta SET value='\"\"' WHERE key='activeGeneration'", []).unwrap(); }
            "malformed-library" => { store.connection.execute("UPDATE meta SET value='false' WHERE key='activeGeneration'", []).unwrap(); }
            "authority" => { store.device_store().unwrap().connection().execute("UPDATE lww_clock SET binding_authority='invalid'", []).unwrap(); }
            _ => { store.device_store().unwrap().connection().execute("DROP TABLE device_settings", []).unwrap(); }
        }
        assert!(with_protection_guards(&store, |device, library| has_protected_target(device, library, protection_target())).is_err());
    }
    let (_directory, store) = fixture();
    let unavailable = Connection::open_in_memory().unwrap();
    let device = rusqlite::Transaction::new_unchecked(&unavailable, rusqlite::TransactionBehavior::Immediate).unwrap();
    let library = rusqlite::Transaction::new_unchecked(&store.connection, rusqlite::TransactionBehavior::Immediate).unwrap();
    assert!(has_protected_target(&device, &library, protection_target()).is_err());
}

#[test]
fn protected_target_requires_both_existing_write_transactions() {
    let (_directory, store) = fixture();
    assert_error(has_protected_target(store.device_store().unwrap().connection(), &store.connection, protection_target()), "protection-write-guard");
    use rusqlite::TransactionBehavior::{Deferred, Immediate};
    for (device_behavior, library_behavior) in [(Deferred, Deferred), (Immediate, Deferred), (Deferred, Immediate), (Immediate, Immediate)] {
        let device = rusqlite::Transaction::new_unchecked(store.device_store().unwrap().connection(), device_behavior).unwrap();
        let library = rusqlite::Transaction::new_unchecked(&store.connection, library_behavior).unwrap();
        device.query_row("SELECT COUNT(*) FROM device_settings", [], |row| row.get::<_, i64>(0)).unwrap();
        library.query_row("SELECT COUNT(*) FROM meta", [], |row| row.get::<_, i64>(0)).unwrap();
        let result = has_protected_target(&device, &library, protection_target());
        if matches!(device_behavior, Immediate) && matches!(library_behavior, Immediate) { assert!(!result.unwrap()); }
        else { assert_error(result, "protection-write-guard"); }
    }
    assert_error(protected(&store, NativeGenerationTarget::Character { character_id: "" }), "invalid-target");
    assert_error(protected(&store, NativeGenerationTarget::Conversation { character_id: "char-b", conversation_id: "" }), "invalid-target");
}

#[test]
fn protected_target_rejects_malformed_present_journal_without_erasing_proof() {
    let (_directory, mut store) = fixture();
    let (owner, _) = start(&mut store);
    interrupt_after_reservation(&mut store, &owner);
    let original = journal_body(&store).unwrap();
    let original_value: Value = serde_json::from_str(&original).unwrap();
    let key = owner.ticket.sequence.0.to_string();
    let mut cases = vec!["{".to_owned()];
    for corruption in ["owner", "session", "attempt-missing", "digest", "request", "output-hash", "output-sequence", "library", "revision", "epoch", "sequence", "high-water"] {
        let mut value = original_value.clone();
        let record = &mut value["journal"]["records"][&key];
        match corruption {
            "owner" => record["owner"] = Value::Null,
            "session" => record["session"] = json!("missing-native-session"),
            "attempt-missing" => { record.as_object_mut().unwrap().remove("attempt"); record["phase"] = json!("completed"); }
            "digest" => record["attempt"]["intent_digest"] = json!("invalid"),
            "request" => record["attempt"]["request_id"] = json!("invalid"),
            "output-hash" => record["attempt"]["kind"]["Output"]["output_hash"] = json!("invalid"),
            "output-sequence" => record["attempt"]["kind"]["Output"]["sequence"] = json!(0),
            "library" => record["target"]["libraryIdentity"] = json!(""),
            "revision" => record["target"]["expectedRevision"] = json!(-1),
            "epoch" => value["journal"]["epoch"] = json!("invalid"),
            "sequence" => {
                let row = value["journal"]["records"].as_object_mut().unwrap().remove(&key).unwrap();
                value["journal"]["records"]["0"] = row;
            }
            _ => value["journal"]["high_water"] = json!(0),
        }
        cases.push(serde_json::to_string(&value).unwrap());
    }
    let record = serde_json::to_string(&original_value["journal"]["records"][&key]).unwrap();
    for second_key in [key.clone(), format!("0{key}")] {
        cases.push(format!("{{\"version\":{JOURNAL_VERSION},\"journal\":{{\"epoch\":{},\"high_water\":{},\"records\":{{\"{}\":{},\"{}\":{}}}}}}}",
            original_value["journal"]["epoch"], owner.ticket.sequence.0, key, record, second_key, record));
    }
    for body in cases {
        store.device_store().unwrap().connection().execute("UPDATE device_settings SET value=?2 WHERE key=?1", params![JOURNAL_KEY, body]).unwrap();
        assert!(protected(&store, NativeGenerationTarget::Character { character_id: "unrelated" }).is_err());
        assert_eq!(journal_body(&store).as_deref(), Some(body.as_str()));
    }
}

#[test]
fn protected_target_rejects_incomplete_history_id_proof() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let owner = effects_owner(&mut store, &intent);
    interrupt_ids_after_intent(&mut store, &owner);
    let original: Value = serde_json::from_str(&journal_body(&store).unwrap()).unwrap();
    let key = owner.ticket.sequence.0.to_string();
    for corruption in ["preparation", "assignments", "empty", "index", "order", "uuid", "hash"] {
        let mut value = original.clone();
        let preparation = &mut value["journal"]["records"][&key]["preparation"];
        match corruption {
            "preparation" => *preparation = Value::Null,
            "assignments" => preparation["normalization"]["Pending"]["assignments"] = Value::Null,
            "empty" => preparation["normalization"]["Pending"]["assignments"] = json!([]),
            other => {
                let assignments = &mut preparation["normalization"]["Pending"]["assignments"];
                match other {
                    "index" => assignments[0]["index"] = json!(4096),
                    "order" => assignments[1]["index"] = assignments[0]["index"].clone(),
                    "uuid" => assignments[0]["id"] = json!("invalid"),
                    _ => assignments[0]["original_hash"] = json!("invalid"),
                }
            }
        }
        store.device_store().unwrap().connection().execute("UPDATE device_settings SET value=?2 WHERE key=?1", params![JOURNAL_KEY, serde_json::to_string(&value).unwrap()]).unwrap();
        assert_error(protected(&store, NativeGenerationTarget::Character { character_id: "character" }), "protection-attempt");
    }
}

#[test]
fn protected_target_enforces_exact_byte_and_record_budgets_without_pruning() {
    let (_directory, mut store) = fixture();
    let (owner, _) = start(&mut store);
    let mut extended: Value = serde_json::from_str(&journal_body(&store).unwrap()).unwrap();
    extended["future"] = json!("한글");
    store.device_store().unwrap().connection().execute("UPDATE device_settings SET value=?2 WHERE key=?1", params![JOURNAL_KEY, serde_json::to_string(&extended).unwrap()]).unwrap();
    let body = journal_body(&store).unwrap();
    with_protection_guards(&store, |device, library| {
        assert!(has_protected_target_limited(device, library, protection_target(), body.len()).unwrap());
        assert_error(has_protected_target_limited(device, library, protection_target(), body.len() - 1), "protection-journal-limit");
    });
    assert_eq!(journal_body(&store).unwrap(), body);
    let record = store.generation_record(&owner.ticket).unwrap();
    for (phase, limit) in [(Phase::Reserved, MAX_RESERVED), (Phase::Running, MAX_ACTIVE), (Phase::Completed, MAX_TERMINAL)] {
        let mut journal = Journal::new();
        for sequence in 1..=limit as u64 {
            let mut row = record.clone(); row.phase = phase.clone();
            journal.records.insert(sequence, row);
        }
        journal.high_water = limit as u64;
        write_journal(store.device_store().unwrap().connection(), &journal).unwrap();
        assert_eq!(protected(&store, protection_target()).unwrap(), phase == Phase::Running);
        journal.high_water += 1;
        let mut row = record.clone(); row.phase = phase;
        journal.records.insert(journal.high_water, row);
        let before = journal_body(&store).unwrap();
        assert_error(write_journal(store.device_store().unwrap().connection(), &journal), "protection-journal-limit");
        assert_eq!(journal_body(&store).unwrap(), before);
        let corrupt = encode_journal(&journal).unwrap();
        write_body(&store, &corrupt);
        assert_error(protected(&store, protection_target()), "protection-journal-limit");
        assert_eq!(journal_body(&store).unwrap(), corrupt);
    }
    let mut journal = Journal::new();
    for (phase, count) in [(Phase::Reserved, MAX_RESERVED), (Phase::Running, MAX_ACTIVE), (Phase::Completed, MAX_TERMINAL)] {
        for _ in 0..count {
            journal.high_water += 1;
            let mut row = record.clone(); row.phase = phase.clone();
            journal.records.insert(journal.high_water, row);
        }
    }
    write_journal(store.device_store().unwrap().connection(), &journal).unwrap();
    assert!(protected(&store, protection_target()).unwrap());
    journal.high_water += 1;
    journal.records.insert(journal.high_water, record);
    let before = journal_body(&store).unwrap();
    assert_error(write_journal(store.device_store().unwrap().connection(), &journal), "protection-journal-limit");
    assert_eq!(journal_body(&store).unwrap(), before);
    let corrupt = encode_journal(&journal).unwrap();
    write_body(&store, &corrupt);
    assert_error(protected(&store, protection_target()), "journal-format");
    assert_eq!(journal_body(&store).unwrap(), corrupt);
}

#[test]
fn protected_target_holds_no_more_assignments_than_recorded_rows() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let owner = effects_owner(&mut store, &intent);
    interrupt_ids_after_intent(&mut store, &owner);
    let mut journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
    let record = journal.records.get_mut(&owner.ticket.sequence.0).unwrap();
    record.initial_count = 5000;
    let assignments: Vec<_> = (0..5000).map(|index| IdAssignment {
        index, original_hash: "0".repeat(64), id: uuid::Uuid::from_u128(index as u128 + 1).to_string(),
    }).collect();
    record.preparation.as_mut().unwrap().normalization = Normalization::Pending { assignments: Some(assignments) };
    write_journal(store.device_store().unwrap().connection(), &journal).unwrap();
    assert!(protected(&store, NativeGenerationTarget::Character { character_id: "character" }).unwrap());
    let Normalization::Pending { assignments: Some(assignments) } = &mut journal.records.get_mut(&owner.ticket.sequence.0).unwrap().preparation.as_mut().unwrap().normalization else { unreachable!() };
    assignments.push(IdAssignment { index: 5000, original_hash: "0".repeat(64), id: uuid::Uuid::new_v4().to_string() });
    let before = journal_body(&store).unwrap();
    assert_error(write_journal(store.device_store().unwrap().connection(), &journal), "protection-attempt");
    assert_eq!(journal_body(&store).unwrap(), before);
    let corrupt = encode_journal(&journal).unwrap();
    write_body(&store, &corrupt);
    assert_error(protected(&store, NativeGenerationTarget::Character { character_id: "character" }), "protection-attempt");
    assert_eq!(journal_body(&store).unwrap(), corrupt);
}

#[test]
fn receive_write_guards_exclude_native_start_and_attempt_admission() {
    let (_directory, mut store) = fixture_with_conversations(2);
    let ticket = store.generation_reserve(target(&store)).unwrap();
    let mut other = target(&store); other.conversation_id = "conv-native-1".into();
    let other_ticket = store.generation_reserve(other).unwrap();
    let Start::Started { owner, .. } = store.generation_start(&other_ticket).unwrap() else { panic!("not started") };
    let mut worker = store.open_native_job_store().unwrap();
    worker.device_store().unwrap().connection().busy_timeout(Duration::ZERO).unwrap();
    let before = journal_body(&store);
    let revision = store.revision().unwrap();
    {
        let device = rusqlite::Transaction::new_unchecked(store.device_store().unwrap().connection(), rusqlite::TransactionBehavior::Immediate).unwrap();
        let library = rusqlite::Transaction::new_unchecked(&store.connection, rusqlite::TransactionBehavior::Immediate).unwrap();
        assert!(!has_protected_target(&device, &library, protection_target()).unwrap());
        let busy = worker.device_store().unwrap().connection().execute_batch("BEGIN IMMEDIATE").unwrap_err();
        assert_eq!(busy.sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseBusy));
        assert_eq!(worker.generation_start(&ticket).unwrap_err().to_string(), busy.to_string());
        assert_eq!(worker.generation_checkpoint(&owner, &checkpoint(1, "after receive")).unwrap_err().to_string(), busy.to_string());
        assert_eq!(journal_body(&store), before);
        assert_eq!(store.revision().unwrap(), revision);
        assert!(!has_protected_target(&device, &library, protection_target()).unwrap());
        library.commit().unwrap();
        assert!(worker.device_store().unwrap().connection().execute_batch("BEGIN IMMEDIATE").is_err());
        device.commit().unwrap();
    }
    assert!(matches!(worker.generation_start(&ticket).unwrap(), Start::Started { .. }));
    worker.generation_checkpoint(&owner, &checkpoint(1, "after receive")).unwrap();
    assert!(protected(&store, protection_target()).unwrap());
    assert_eq!(worker.generation_status(&other_ticket).unwrap().checkpoint.0, 1);
}

#[test]
fn native_commit_barrier_excludes_receive_admission_until_segment_release() {
    let (_directory, mut store) = fixture();
    let (owner, _) = start(&mut store);
    let mut writer = store.open_native_job_store().unwrap();
    let receive = store.open_native_job_store().unwrap();
    receive.device_store().unwrap().connection().busy_timeout(Duration::ZERO).unwrap();
    let revision = store.revision().unwrap();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let writer_owner = owner.clone();
    let writing = thread::spawn(move || {
        lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
            entered_tx.send(()).unwrap(); release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        })));
        writer.generation_checkpoint(&writer_owner, &checkpoint(1, "barrier-protected output"))
    });
    entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let pending = journal_body(&receive);
    let admission = receive.device_store().unwrap().connection().execute_batch("BEGIN IMMEDIATE");
    let unchanged = journal_body(&receive) == pending && receive.revision().unwrap() == revision;
    release_tx.send(()).unwrap();
    let result = writing.join().unwrap().unwrap();
    assert_eq!(admission.unwrap_err().sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseBusy));
    assert!(unchanged);
    assert_eq!(result.checkpoint.0, 1);
    assert!(protected(&receive, protection_target()).unwrap());
    assert_eq!(conversation(&receive)["message"][3]["data"], "barrier-protected output");
    store.generation_finish(&owner, false).unwrap();
    assert!(!protected(&receive, protection_target()).unwrap());
}

fn restart_root(test: &str) -> Option<std::path::PathBuf> {
    (std::env::var("RISUNEST_NATIVE_GENERATION_RESTART_TEST").ok().as_deref() == Some(test))
        .then(|| std::env::var_os("RISUNEST_NATIVE_GENERATION_RESTART_ROOT").expect("child store path").into())
}

fn run_in_restarted_process(test: &str, root: &Path) {
    let module = module_path!().split_once("::").unwrap().1;
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
        .env("RISUNEST_NATIVE_GENERATION_RESTART_TEST", test)
        .env("RISUNEST_NATIVE_GENERATION_RESTART_ROOT", root)
        .status().expect("start isolated Rust test process");
    assert!(status.success(), "restarted process failed: {status}");
}

fn effects_fixture(patch: Value) -> (tempfile::TempDir, PersistentStore, OllamaIntent) {
    let mut case = patch;
    case["messages"] = super::preparation_tests::cases()["effectMessages"].clone();
    super::preparation_tests::stored(&super::preparation_tests::database(&case))
}

fn effects_conversation(store: &PersistentStore) -> Value {
    store.read_conversation("character", "conversation", None).unwrap().unwrap().value
}

fn effects_owner(store: &mut PersistentStore, intent: &OllamaIntent) -> Owner {
    let ticket = service::reserve_ollama(store, intent).unwrap();
    match store.generation_start_preparation(&ticket).unwrap() {
        Start::Started { owner, .. } => owner,
        other => panic!("{other:?}"),
    }
}

fn projection_lease(store: &mut PersistentStore) -> GenerationLease {
    let revision = store.revision().unwrap();
    GenerationLease { token: store.acquire_revision(revision).unwrap().lease, revision }
}

fn long_window_fixture() -> (tempfile::TempDir, PersistentStore, OllamaIntent, StoredWindow) {
    use crate::native_generation::inputs::HistoryWindowRequest;
    let prefix = 200;
    let mut messages: Vec<_> = (0..prefix).map(|index| json!({
        "role":"user", "data":format!("prefix {index}"), "futureMessage":{"keep":true}
    })).collect();
    messages[0]["chatId"] = json!("");
    messages.extend([
        json!({"role":"user","data":"reset","disabled":"allBefore","chatId":""}),
        json!({"role":"char","data":"recent response","chatId":"recent"}),
        json!({"role":"user","data":"recent question","chatId":null}),
    ]);
    let (directory, store, mut intent) = super::preparation_tests::stored(&super::preparation_tests::database(&json!({
        "messages":messages,
    })));
    intent.history_window = Some(HistoryWindowRequest { multiplier: 1.0 });
    (directory, store, intent, StoredWindow { start: prefix, ended_at_all_before: true })
}

fn stored_bytes(rows: &[Value]) -> usize { rows.iter().map(|row| serde_json::to_vec(row).unwrap().len()).sum() }

fn raw_window_prefix(store: &PersistentStore, target: &Target, end: usize) -> Vec<Vec<u8>> {
    let mut statement = store.connection.prepare("SELECT CAST(value AS BLOB) FROM messages
        WHERE generation=?1 AND character_id=?2 AND conversation_id=?3 AND message_index<?4 ORDER BY message_index").unwrap();
    let rows = statement.query_map(params![target.library_identity, target.character_id, target.conversation_id, end as i64], |row| row.get(0)).unwrap();
    rows.collect::<Result<Vec<_>, _>>().unwrap()
}

#[test]
fn windowed_reservation_pins_the_suffix_and_normalizes_only_absolute_suffix_rows() {
    let (directory, mut store, intent, expected) = long_window_fixture();
    let before = effects_conversation(&store);
    let rows = before["message"].as_array().unwrap();
    let raw_prefix = raw_window_prefix(&store, &intent.target, expected.start);
    assert_eq!(raw_prefix.len(), expected.start);

    let (ticket, ..) = store.generation_reserve_ollama(&intent, None).unwrap();
    drop(store);
    let mut store = PersistentStore::open(directory.path()).unwrap();
    let original = projection_lease(&mut store);
    let witness = service::capture_normalization_witness(&store, &ticket, &original, &[0, expected.start, expected.start + 2]).unwrap();
    assert_eq!(witness.original_count, rows.len());
    assert_eq!(witness.rows[0].original_index, 0);

    let Start::Started { owner, history, .. } = store.generation_resume_preparation(&ticket).unwrap() else {
        panic!("reopened reservation lost its history");
    };
    assert_eq!(history.window, Some(expected));
    assert_eq!(history.messages, rows[expected.start..]);
    store.generation_ensure_history_ids(&owner).unwrap();

    let after = effects_conversation(&store);
    let saved = after["message"].as_array().unwrap();
    assert_eq!(raw_window_prefix(&store, &intent.target, expected.start), raw_prefix);
    let current = projection_lease(&mut store);
    let mapping = mapped(projected(&store, &ticket, &witness, &original, &current));
    assert_eq!(mapping.rows.len(), 2);
    let mut suffix = rows[expected.start..].to_vec();
    for (delta, (offset, state)) in mapping.rows.iter().zip([(0, OriginalIdState::Present), (2, OriginalIdState::Null)]) {
        assert_eq!((delta.original_index, delta.current_index), (expected.start + offset, expected.start + offset));
        assert_eq!(delta.original_id_state, state);
        assert!(canonical_uuid(&delta.assigned_id));
        suffix[offset]["chatId"] = json!(delta.assigned_id);
    }
    assert_ne!(suffix[0]["chatId"], suffix[2]["chatId"]);
    assert_eq!(&saved[expected.start..], suffix);
}

#[test]
fn pending_window_normalization_rejects_an_assignment_into_the_prefix() {
    let (_directory, mut store, intent, expected) = long_window_fixture();
    let (ticket, ..) = store.generation_reserve_ollama(&intent, None).unwrap();
    let Start::Started { owner, .. } = store.generation_start_preparation(&ticket).unwrap() else {
        panic!("reservation refused to start");
    };
    let record = store.generation_record(&ticket).unwrap();
    store.generation_send_interaction(&owner, record, None).unwrap();
    let mut journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
    for issued in [false, true] {
        let row = journal.records.get_mut(&ticket.sequence.0).unwrap();
        row.preparation.as_mut().unwrap().normalization = Normalization::Pending { assignments: Some(vec![
            IdAssignment { index: expected.start, original_hash: "0".repeat(64), id: uuid::Uuid::new_v4().to_string() },
        ]) };
        row.attempt = issued.then(|| Attempt {
            request_id: uuid::Uuid::new_v4().to_string(), expected_revision: store.revision().unwrap(),
            intent_digest: "0".repeat(64), kind: AttemptKind::HistoryIds, edited_count: None, settles_memory: false, supa_memory_written: false, hypa_v2_written: false, hypa_v3_written: false,
            records_written: Vec::new(), reply_place: None, edited_tail: None, reroll_rows: None, joined: None, continued_hash: None,
        });
        validate_protection_journal(&journal).unwrap();
        let Normalization::Pending { assignments: Some(assignments) } = &mut journal.records.get_mut(&ticket.sequence.0)
            .unwrap().preparation.as_mut().unwrap().normalization else { unreachable!() };
        assignments[0].index = expected.start - 1;
        assert_error(validate_protection_journal(&journal), "protection-attempt");
    }
}

#[test]
fn windowed_reservation_follows_a_prefix_insert() {
    let (_directory, mut store, intent, expected) = long_window_fixture();
    let (ticket, ..) = store.generation_reserve_ollama(&intent, None).unwrap();
    let mut writer = store.open_native_job_store().unwrap();
    edit_effect_history(&mut writer, 0, 0, vec![json!({"role":"user","data":"concurrent prefix insert"})]);
    let owner = Owner { ticket: ticket.clone(), session: runtime_session_id().into(), token: uuid::Uuid::new_v4().to_string() };
    assert!(matches!(store.generation_begin_preparing(&owner, &uuid::Uuid::new_v4().to_string()).unwrap(), Start::Started { .. }));
    assert_eq!(store.generation_ensure_history_ids(&owner).unwrap().phase, Phase::Running);
    let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    let rows = stored_rows(&store);
    assert_eq!((snapshot.history.offset(), snapshot.history.total()), (expected.start, rows.len()));
    assert_eq!(rows[0]["data"], "concurrent prefix insert");
    assert_eq!(snapshot.history.messages, as_read(&rows, expected.start));
}

#[test]
fn bounded_history_walk_stops_at_token_budget_or_extension_reset() {
    use risunest_records::history_window::Selector;
    use risunest_tokenizer::tiktoken::Encoding;

    let (_directory, mut store, intent, expected) = long_window_fixture();
    // Valid JSON for SQLite, outside serde_json's finite number range. The walk never needs this body.
    assert_eq!(store.connection.execute("UPDATE messages SET value=?1 WHERE generation=?2 AND character_id=?3
        AND conversation_id=?4 AND message_index=?5",
        params![r#"{"role":"user","data":1e400}"#, intent.target.library_identity, intent.target.character_id,
            intent.target.conversation_id, (expected.start - 1) as i64]).unwrap(), 1);
    let lease = projection_lease(&mut store);
    let total = expected.start + 3;
    let mut selector = Selector::new(total, 1.0, 1.0);
    let walk = |selector: &Selector, max_bytes| store.generation_walk_history(&intent.target.character_id, &intent.target.conversation_id, &lease.token, selector.clone(),
        crate::native_tokenizer::GenerationCounter::Tiktoken(Encoding::Cl100kBase), max_bytes);
    let (window, rows) = walk(&selector, usize::MAX).unwrap();
    assert_eq!(window, StoredWindow { start: total - 1, ended_at_all_before: false });
    assert_eq!(rows[0]["data"], "recent question");
    // The tokens would take three rows, the bytes two.
    let two = stored_bytes(&[json!({"role":"char","data":"recent response","chatId":"recent"}),
        json!({"role":"user","data":"recent question","chatId":uuid::Uuid::nil().to_string()})]);
    let long = Selector::new(total, 1000.0, 1.0);
    assert_eq!(walk(&long, usize::MAX).unwrap().0, expected);
    let (window, rows) = walk(&long, two).unwrap();
    assert_eq!((window, rows.len()), (StoredWindow { start: total - 2, ended_at_all_before: false }, 2));
    assert_eq!(walk(&long, two - 1).unwrap().1.len(), 1);
    selector.extend_to(expected.start - 1);
    let (window, rows) = walk(&selector, usize::MAX).unwrap();
    assert_eq!(window, expected);
    assert_eq!(rows[0]["disabled"], "allBefore");
    // Rows without a summary are never left out to fit.
    assert!(matches!(walk(&selector, two), Err(GenerationError::Store(error)) if error == invalid("history-limit")));
}

#[test]
fn hypa_v3_window_reopens_with_real_memos_and_fences_the_summary_and_selection_settings() {
    use crate::native_generation::inputs::HistoryWindowRequest;
    use risunest_tokenizer::tiktoken::Encoding;

    let newest = "alpha ".repeat(192);
    let max_context = crate::native_tokenizer::count_generation_text(Encoding::Cl100kBase, &newest).unwrap();
    let settings = json!({
        "summarizationModel":"subModel", "memoryTokensRatio":0.2, "recentMemoryRatio":1,
        "similarMemoryRatio":0, "queryChatCount":1, "preserveOrphanedMemory":false,
    });
    let summary = json!({"summaries":[{
        "text":"Previous synthetic summary.", "chatMemos":["prefix-id", "boundary-id"], "isImportant":false,
    }]});
    for change in ["unchanged", "summary", "settings", "summary-after-prepare"] {
        let (directory, mut store, mut intent) = super::preparation_tests::stored(&super::preparation_tests::database(&json!({
            "root":{"hypaV3":true,"supaModelType":"subModel","hypaV3Settings":settings},
            "preset":{"maxContext":max_context,"maxResponse":16,"subModel":"ollama-hosted"},
            "character":{"supaMemory":true},
            "conversation":{"hypaV3Data":summary,"lastMemory":"old marker"},
            "messages":[
                {"role":"user","data":"Hidden without id"},
                {"role":"char","data":"Hidden with id","chatId":"prefix-id"},
                {"role":"user","data":"Disabled","chatId":"disabled-id","disabled":true},
                {"role":"char","data":"Boundary","chatId":"boundary-id"},
                {"role":"char","data":"Recent","chatId":"recent-id"},
                {"role":"user","data":newest,"chatId":null},
            ],
        })));
        intent.history_window = Some(HistoryWindowRequest { multiplier: 1.0 });
        let prefix = raw_window_prefix(&store, &intent.target, 3);
        let (reservation, _, _) = store.generation_reservation_snapshot(&intent, MAX_HISTORY_BYTES).unwrap();
        assert_eq!(reservation.history.offset(), 3);
        assert_eq!(reservation.hypa_v3_window.unwrap().effective_memos, ["prefix-id", "boundary-id", "recent-id"]);
        let (ticket, ..) = store.generation_reserve_ollama(&intent, None).unwrap();
        drop(store);
        let mut store = PersistentStore::open(directory.path()).unwrap();
        let owner = Owner { ticket, session: runtime_session_id().into(), token: uuid::Uuid::new_v4().to_string() };
        let lifecycle = uuid::Uuid::new_v4().to_string();
        assert!(matches!(store.generation_begin_preparing(&owner, &lifecycle).unwrap(), Start::Started { .. }));
        let change_summary = |store: &mut PersistentStore| {
            let key = send_effect_unit_keys(&intent.target).unwrap().hypa_v3_data;
            for value in [json!({"summaries":[]}), summary.clone()] {
                store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
                    unit_mutations: Some(vec![UnitMutation::Set { key: key.clone(), value }]), ..Default::default() }).unwrap();
            }
        };
        if change == "summary" {
            change_summary(&mut store);
        } else if change == "settings" {
            let mut updated = settings.clone();
            updated["queryChatCount"] = json!(2);
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
                root_mutations: Some(vec![super::super::RootMutation::Set { key: "hypaV3Settings".into(), value: updated }]),
                ..Default::default() }).unwrap();
        }
        let revision = store.revision().unwrap();
        let status = store.generation_ensure_history_ids(&owner).unwrap();
        if change == "summary" {
            // The summaries chose the window, so the send reads the whole conversation.
            assert_eq!(status.phase, Phase::Running);
            let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
            assert_eq!((snapshot.history.offset(), snapshot.history.total(), snapshot.hypa_v3_window.is_none()), (0, 6, true));
            continue;
        }
        if change == "settings" {
            assert_eq!(status.phase, Phase::Stale, "{change}");
            assert_eq!(store.revision().unwrap(), revision, "{change}");
            assert_eq!(raw_window_prefix(&store, &intent.target, 3), prefix);
            continue;
        }
        assert_eq!(status.phase, Phase::Running);
        let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
        assert_eq!(snapshot.history.offset(), 3);
        assert_eq!(snapshot.history.total(), 6);
        assert_eq!(snapshot.hypa_v3_window.as_ref().unwrap().boundary_memo, None);
        let generated = snapshot.history.messages[2]["chatId"].as_str().unwrap();
        assert!(canonical_uuid(generated));
        assert_eq!(snapshot.hypa_v3_window.as_ref().unwrap().effective_memos, ["prefix-id", "boundary-id", "recent-id", generated]);
        let mut updated_summary = summary.clone();
        updated_summary["summaries"][0]["text"] = json!("New synthetic summary.");
        let plan = PreparedVariablePlan {
            hypa_v3_data: Some(crate::native_generation::preparation_effects::PreparedMemory {
                value: Some(updated_summary.clone()), original: snapshot.history.conversation.get("hypaV3Data").cloned(),
            }),
            selected_preset_id: snapshot.selected_preset_id,
            ..Default::default()
        };
        if change == "summary-after-prepare" { change_summary(&mut store); }
        let revision = store.revision().unwrap();
        let status = store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Ready, &plan).unwrap();
        assert_eq!((status.phase, store.revision().unwrap()), (Phase::Running, revision + 1));
        let saved = effects_conversation(&store);
        assert_eq!(saved.get("hypaV3Data"), Some(&updated_summary));
        assert_eq!(saved["lastMemory"], "old marker");
        assert_eq!(raw_window_prefix(&store, &intent.target, 3), prefix);
        assert!(store.generation_promote_preparing(&owner, &lifecycle).unwrap().preparation_ready);
        let response = store.generation_owned_response_snapshot(&owner).unwrap().unwrap().0;
        assert_eq!(response.history.conversation["hypaV3Data"], updated_summary);
        assert_eq!(response.history.offset(), 3);
    }
}

fn hypa_v3_summary_case() -> Value {
    json!({
        "root":{"hypaV3":true,"supaModelType":"subModel","hypaV3Settings":{
            "summarizationModel":"subModel", "memoryTokensRatio":0.2, "recentMemoryRatio":1,
            "similarMemoryRatio":0, "queryChatCount":2, "preserveOrphanedMemory":false,
        }},
        "preset":{"subModel":"ollama-hosted"},
        "character":{"supaMemory":true},
        "conversation":{"hypaV3Data":{"summaries":[
            {"text":"First summary.","chatMemos":["first"],"isImportant":false},
            {"text":"Second summary.","chatMemos":["older","boundary"],"isImportant":false},
        ]}},
        "messages":[
            {"role":"user","data":"First","chatId":"first"},
            {"role":"char","data":"Earlier reply","chatId":"older"},
            {"role":"user","data":"Disabled","chatId":"disabled","disabled":true},
            {"role":"char","data":"Boundary","chatId":"boundary"},
            {"role":"char","data":"Recent","chatId":"recent"},
            {"role":"user","data":"Question","chatId":"question"},
        ],
    })
}

fn hypa_v3_summary_store(case: &Value) -> (tempfile::TempDir, PersistentStore, OllamaIntent) {
    let (directory, store, mut intent) = super::preparation_tests::stored(&super::preparation_tests::database(case));
    let mut host = HostCapture::new(vec![(0, 0)], 4_000_000_000_000);
    host.summary_aware_total = Some(case["messages"].as_array().unwrap().len());
    intent.host = Some(host);
    (directory, store, intent)
}

#[test]
fn hypa_v3_summary_reopens_the_uncovered_tail_with_the_original_memos() {
    for (start, boundary) in [(4, "boundary"), (1, "first")] {
        let mut case = hypa_v3_summary_case();
        if boundary == "first" {
            // The greeting and first message survive the orphaned second summary.
            case["conversation"]["hypaV3Data"]["summaries"][0]["chatMemos"] = json!([null, "first"]);
            case["conversation"]["hypaV3Data"]["summaries"][1]["chatMemos"][0] = json!("deleted");
        }
        let (directory, mut store, intent) = hypa_v3_summary_store(&case);
        let rows = case["messages"].as_array().unwrap();
        let before = raw_window_prefix(&store, &intent.target, rows.len());
        let preview = store.generation_preview_snapshot(&intent, false).unwrap();
        assert!(preview.history.window.is_none() && preview.hypa_v3_window.is_none());
        assert_eq!(preview.history.messages, *rows);
        let (ticket, ..) = store.generation_reserve_ollama_limited(&intent, None, stored_bytes(&rows[start..])).unwrap();
        drop(store);
        let mut store = PersistentStore::open(directory.path()).unwrap();
        let owner = Owner { ticket, session: runtime_session_id().into(), token: uuid::Uuid::new_v4().to_string() };
        let lifecycle = uuid::Uuid::new_v4().to_string();
        assert!(matches!(store.generation_begin_preparing(&owner, &lifecycle).unwrap(), Start::Started { .. }));
        assert_eq!(store.generation_ensure_history_ids(&owner).unwrap().phase, Phase::Running);
        let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
        assert_eq!(snapshot.history.offset(), start);
        assert_eq!(snapshot.history.total(), rows.len());
        assert_eq!(snapshot.history.messages, rows[start..]);
        let plan = snapshot.hypa_v3_window.unwrap();
        assert_eq!(plan.boundary_memo.as_deref(), Some(boundary));
        assert_eq!(plan.effective_memos, ["first", "older", "boundary", "recent", "question"]);
        assert_eq!(raw_window_prefix(&store, &intent.target, rows.len()), before);

        store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Ready, &PreparedVariablePlan::default()).unwrap();
        assert!(store.generation_promote_preparing(&owner, &lifecycle).unwrap().preparation_ready);
        let response = store.generation_owned_response_snapshot(&owner).unwrap().unwrap().0;
        assert_eq!(response.history.offset(), start);
        let mut preset = response.preset;
        preset["regex"] = json!([{"type":"editoutput","in":"x","out":"y"}]);
        store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), replace_presets: Some(vec![preset]),
            ..Default::default() }).unwrap();
        // The owner stores the reply unprocessed: the new rule may need the rows this send skipped.
        let response = store.generation_owned_response_snapshot(&owner).unwrap().unwrap().0;
        assert_eq!(response.history.offset(), start);
        assert!(!service::hypa_v3_boundary_response_allowed(&response).unwrap());
        assert_eq!(store.generation_status(&owner.ticket).unwrap().phase, Phase::Running);
    }
}

#[test]
fn hypa_v3_summary_rechecks_covered_history_and_selection_before_effects() {
    for change in ["summary", "settings", "prompt", "name-template", "depth", "stop", "schema", "summary-schema", "prefix"] {
        let mut case = hypa_v3_summary_case();
        if change == "stop" {
            case["preset"]["aiModel"] = json!("ooba");
            case["preset"]["textgenWebUIBlockingURL"] = json!("https://example.invalid/api");
            case["preset"]["instructChatTemplate"] = json!("chatml");
            case["preset"]["ooba"] = json!({"formating":{"userPrefix":"user:"}});
            case["preset"]["localStopStrings"] = json!(["END"]);
        } else if matches!(change, "schema" | "summary-schema") {
            case["root"]["openAIKey"] = json!("synthetic");
            case["preset"][if change == "schema" { "aiModel" } else { "subModel" }] = json!("gpt4o");
            case["preset"]["jsonSchemaEnabled"] = json!(true);
            case["preset"]["jsonSchema"] = json!("interface Reply {\nanswer: string;\n}");
        }
        let (_directory, mut store, intent) = hypa_v3_summary_store(&case);
        let (owner, _) = preparing_owner(&mut store, &intent);
        let mut writer = store.open_native_job_store().unwrap();
        let mut commit = WorkingSetCommit { expected_revision: writer.revision().unwrap(), ..Default::default() };
        match change {
            "summary" => {
                let key = send_effect_unit_keys(&intent.target).unwrap().hypa_v3_data;
                commit.unit_mutations = Some(vec![UnitMutation::Set { key, value: json!({"summaries":[]}) }]);
            }
            "settings" => {
                let mut settings = case["root"]["hypaV3Settings"].clone();
                settings["queryChatCount"] = json!(1);
                commit.root_mutations = Some(vec![RootMutation::Set { key: "hypaV3Settings".into(), value: settings }]);
            }
            "depth" => commit.unit_mutations = Some(vec![UnitMutation::Set {
                key: UnitKey::new(&["character", "character", "depth_prompt"]).unwrap(),
                value: json!({"depth":1,"prompt":"{{history}}"}),
            }]),
            "prompt" | "name-template" | "stop" | "schema" | "summary-schema" => {
                let mut preset = writer.read_preset("preset-a", None).unwrap().unwrap().value;
                if change == "stop" { preset["localStopStrings"] = json!(["END", "{{history}}"]); }
                else if matches!(change, "schema" | "summary-schema") { preset["jsonSchema"] = json!(HISTORY_SCHEMA); }
                else if change == "name-template" { preset["messageNameTemplate"] = json!("{{history}}"); }
                else { preset["mainPrompt"] = json!("{{history}}"); }
                commit.replace_presets = Some(vec![preset]);
            }
            "prefix" => commit.conversations = Some(vec![ConversationMutation::ReplaceRange {
                character_id: "character".into(), conversation_id: "conversation".into(), start: 0, delete_count: 1,
                messages: vec![json!({"role":"user","data":"Changed","chatId":"first"})], conversation: None, configured_index: None, patch: None,
            }]),
            _ => unreachable!(),
        }
        writer.commit(&commit).unwrap();
        let revision = store.revision().unwrap();
        let status = store.generation_ensure_history_ids(&owner).unwrap();
        if matches!(change, "summary" | "prefix") {
            assert_eq!(status.phase, Phase::Running, "{change}");
            let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
            assert_eq!((snapshot.history.offset(), snapshot.hypa_v3_window.is_none()), (0, true), "{change}");
            assert_eq!(snapshot.history.messages, stored_rows(&store), "{change}");
            continue;
        }
        assert_eq!(status.phase, Phase::Stale, "{change}");
        assert_eq!(store.revision().unwrap(), revision, "{change}");
    }
}

const HISTORY_SCHEMA: &str = "interface Reply {\n{{arrayelement::{{history::data}}::0}}: string;\n}";

#[test]
fn hypa_v3_summary_keeps_covered_rows_for_active_schema_history_reads() {
    // The first value is "First" in the complete conversation, "Recent" in the uncovered tail.
    let first = "{{arrayelement::{{history::data}}::0}}";
    let literal = r#"{"type":"object","description":"{{history}}","properties":{"answer":{"type":"string"}}}"#;
    for (id, model, schema, extract, start) in [
        ("interface", "gpt4o", HISTORY_SCHEMA, "", 0),
        ("summary", "ollama-hosted", HISTORY_SCHEMA, "", 0),
        ("fallback", "ollama-hosted", HISTORY_SCHEMA, "", 0),
        ("extract", "gpt-5.4-pro", literal, first, 0),
        ("claude-key", "claude-sonnet-4-6", literal, first, 0),
        ("claude-schema", "claude-sonnet-4-6", first, "answer", 4),
        ("claude-stream", "claude-sonnet-4-6", literal, first, 4),
        ("raw-json", "gpt4o", literal, "answer", 4),
        ("no-structured-output", "gpt-5.4-pro", HISTORY_SCHEMA, "", 4),
        ("disabled", "gpt4o", HISTORY_SCHEMA, first, 4),
        ("literal-interface", "gpt4o", "interface Reply {\nanswer: string;\n}", "answer", 4),
    ] {
        let mut case = hypa_v3_summary_case();
        case["root"]["openAIKey"] = json!("synthetic");
        case["root"]["useStreaming"] = json!(id == "claude-stream");
        case["preset"]["aiModel"] = json!(model);
        case["preset"]["jsonSchemaEnabled"] = json!(id != "disabled");
        case["preset"]["jsonSchema"] = json!(schema);
        case["preset"]["extractJson"] = json!(extract);
        if id == "summary" { case["preset"]["subModel"] = json!("gpt4o"); }
        if id == "fallback" { case["preset"]["fallbackModels"] = json!({"model":["","gemini-2.5-flash"]}); }
        let (_directory, mut store, intent) = hypa_v3_summary_store(&case);
        let (snapshot, ..) = store.generation_reservation_snapshot(&intent, MAX_HISTORY_BYTES).unwrap();
        assert_eq!(snapshot.history.messages, case["messages"].as_array().unwrap()[start..], "{id}");
        assert_eq!(snapshot.hypa_v3_window.is_some(), start != 0, "{id}");
    }
}

#[test]
fn hypa_v3_summary_ignores_unused_local_stop_strings() {
    let mut case = hypa_v3_summary_case();
    case["preset"]["aiModel"] = json!("gpt4o");
    case["preset"]["localStopStrings"] = json!(["{{history}}"]);
    let (_directory, mut store, intent) = hypa_v3_summary_store(&case);
    let tail = &case["messages"].as_array().unwrap()[4..];
    let (snapshot, ..) = store.generation_reservation_snapshot(&intent, stored_bytes(tail)).unwrap();
    assert_eq!(snapshot.history.messages, tail);
}

#[test]
fn hypa_v3_unproven_summary_reads_the_complete_history() {
    for reason in ["no-selection", "wrong-count", "no-summary", "trailing-null", "orphan", "duplicate", "missing",
        "ooba", "split-mancer", "fallback-ooba",
        "reserved-id", "parser", "user-shorthand", "reset", "short-tail", "all-queries"] {
        let mut case = hypa_v3_summary_case();
        let summaries = &mut case["conversation"]["hypaV3Data"]["summaries"];
        match reason {
            "no-summary" => *summaries = json!([]),
            "trailing-null" => summaries[0]["chatMemos"] = json!(["first", null]),
            "ooba" | "split-mancer" | "fallback-ooba" => {
                case["preset"]["localStopStrings"] = json!(["END", "{{history}}"]);
                if reason == "ooba" { case["preset"]["aiModel"] = json!("ooba"); }
                else if reason == "fallback-ooba" { case["preset"]["fallbackModels"] = json!({"model":["","ooba"]}); }
                else {
                    case["preset"]["aiModel"] = json!("gpt4o");
                    case["preset"]["seperateModelsForAxModels"] = json!(true);
                    case["preset"]["seperateModels"] = json!({"model":"mancer"});
                }
            }
            "orphan" => *summaries = json!([{"text":"Deleted turn","chatMemos":["deleted","boundary"],"isImportant":false}]),
            "duplicate" => case["messages"][2]["chatId"] = json!("boundary"),
            "missing" => case["messages"][2]["chatId"] = Value::Null,
            "reserved-id" => case["messages"][2]["chatId"] = json!("NewChat"),
            "parser" => case["messages"][0]["data"] = json!("{{history}}"),
            "user-shorthand" => {
                summaries[0]["chatMemos"] = json!([null, "first"]);
                case["messages"][0]["data"] = json!("Hello <UsEr>");
            }
            "reset" => case["messages"][0]["disabled"] = json!("allBefore"),
            "short-tail" => case["messages"][4]["disabled"] = json!(true),
            "all-queries" => case["root"]["hypaV3Settings"]["queryChatCount"] = json!(0),
            _ => {}
        }
        let (_directory, mut store, mut intent) = hypa_v3_summary_store(&case);
        if reason == "no-selection" { intent.host = None; }
        if reason == "wrong-count" { intent.host.as_mut().unwrap().summary_aware_total = Some(5); }
        let (snapshot, ..) = store.generation_reservation_snapshot(&intent, MAX_HISTORY_BYTES).unwrap();
        assert!(snapshot.history.window.is_none() && snapshot.hypa_v3_window.is_none(), "{reason}");
        assert_eq!(snapshot.history.messages, *case["messages"].as_array().unwrap(), "{reason}");
    }
}

// Past the byte limit a send reads its newest rows, back to the last one its memory has summarized.
#[test]
fn a_history_past_the_byte_limit_keeps_every_row_its_memory_needs() {
    for (memory, max_context, start) in [("none", 4000.0, Some(3)), ("none", 0.5, Some(5)), ("none", 0.0, None), ("summarized", 0.5, Some(3)),
        ("unsummarized", 0.5, None), ("hypaV2", 0.5, None), ("hanurai", 0.5, None), ("supa", 0.5, None)] {
        let mut case = hypa_v3_summary_case();
        case["preset"]["maxContext"] = json!(max_context);
        case["character"]["supaMemory"] = json!(memory != "none");
        case["root"]["hypaV3"] = json!(memory.ends_with("summarized"));
        case["root"]["hypaV3Settings"]["queryChatCount"] = json!(1);
        match memory {
            "unsummarized" => case["conversation"]["hypaV3Data"]["summaries"] = json!([{"text":"First summary.","chatMemos":["first"],"isImportant":false}]),
            "hypaV2" => case["root"]["hypav2"] = json!(true),
            "hanurai" => case["root"]["hanuraiEnable"] = json!(true),
            _ => {}
        }
        let (_directory, mut store, mut intent) = hypa_v3_summary_store(&case);
        intent.host = None;
        let rows = case["messages"].as_array().unwrap();
        let bound = stored_bytes(&rows[3..]);
        let result = store.generation_reservation_snapshot(&intent, bound);
        if let Some(start) = start {
            let (snapshot, _, record) = result.unwrap_or_else(|error| panic!("{memory}: {error:?}"));
            assert_eq!(snapshot.history.window, Some(StoredWindow { start, ended_at_all_before: false }), "{memory}");
            assert_eq!(snapshot.history.messages, rows[start..], "{memory}");
            assert_eq!((snapshot.hypa_v3_window.is_some(), record.is_some()), (memory != "none", memory != "none"), "{memory}");
        } else {
            assert!(matches!(&result, Err(GenerationError::Store(error)) if *error == invalid("history-limit")), "{memory}");
            let result = store.generation_reserve_ollama_limited(&intent, None, bound);
            assert!(matches!(&result, Err(GenerationError::Preparation(PreparationError::Invalid(name)))
                if name == "limit:history"), "{memory}: {result:?}");
            assert!(read_journal(store.device_store().unwrap().connection()).unwrap().is_none());
            assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
        }
        assert_eq!(effects_conversation(&store)["message"], case["messages"], "{memory}");
    }
}

// A stored prompt, the other candidates of a reply and what an import added are no part of what a send reads.
#[test]
fn stored_prompts_and_rerolls_count_for_no_history_limit() {
    for memory in ["none", "supa", "hypaV2", "hanurai", "hypaV3"] {
        let mut case = hypa_v3_summary_case();
        case["character"]["supaMemory"] = json!(memory != "none");
        for (setting, on) in [("hypaV3", "hypaV3"), ("hypav2", "hypaV2"), ("hanuraiEnable", "hanurai")] { case["root"][setting] = json!(memory == on); }
        case["conversation"]["hypaV3Data"]["summaries"] = json!([{"text":"First summary.","chatMemos":["first"],"isImportant":false}]);
        let bound = stored_bytes(case["messages"].as_array().unwrap());
        add_unread(&mut case["messages"]);
        let (_directory, mut store, mut intent) = hypa_v3_summary_store(&case);
        intent.host = None;
        let rows = case["messages"].as_array().unwrap();
        assert!(stored_bytes(rows) > 2 * bound);
        let (snapshot, ..) = store.generation_reservation_snapshot(&intent, bound).unwrap_or_else(|error| panic!("{memory}: {error:?}"));
        assert_eq!((snapshot.history.window, &snapshot.history.messages), (None, &as_read(rows, 0)), "{memory}");
        if memory != "none" {
            assert!(matches!(store.generation_reservation_snapshot(&intent, bound - 1), Err(GenerationError::Store(error))
                if error == invalid("history-limit")), "{memory}");
        }
        assert_eq!(effects_conversation(&store)["message"], case["messages"], "{memory}");
    }
}

// `{{history}}` and the like list the messages with every stored field.
#[test]
fn a_text_that_lists_stored_messages_reads_them_whole() {
    use crate::native_generation::inputs::HistoryWindowRequest;
    for (name, patch, whole) in [
        ("character", json!({"character":{"desc":"{{ History }}"}}), true),
        ("preset", json!({"preset":{"mainPrompt":"{{char_messages}}"}}), true),
        ("message", json!({"messages":[["user", "Quoted {{userhistory}}"], ["user", "Question"]]}), true),
        ("one field", json!({"character":{"desc":"{{history::role}}"}}), false),
        ("none", json!({}), false),
    ] {
        let mut case = patch;
        let last = case["messages"].take();
        let mut messages: Vec<_> = (0..4).map(|index| json!({"role":"user","data":format!("Message {index}."),"chatId":format!("row-{index}")})).collect();
        for (index, row) in last.as_array().into_iter().flatten().enumerate() {
            messages.push(json!({"role":row[0],"data":row[1],"chatId":format!("last-{index}")}));
        }
        case["messages"] = json!(messages);
        add_unread(&mut case["messages"]);
        let rows = case["messages"].as_array().unwrap();
        let (_directory, mut store, mut intent) = super::preparation_tests::stored(&super::preparation_tests::database(&case));
        for window in [None, Some(HistoryWindowRequest { multiplier: 1.0 })] {
            intent.history_window = window;
            let (snapshot, ..) = store.generation_reservation_snapshot(&intent, MAX_HISTORY_BYTES).unwrap();
            let offset = snapshot.history.offset();
            assert!(snapshot.history.messages.len() > 1);
            let expected = if whole { rows[offset..].to_vec() } else { as_read(rows, offset) };
            assert_eq!(snapshot.history.messages, expected, "{name} {window:?}");
        }
    }
}

// A macro that prints whole messages where they were read in part prints what was read and no mark.
#[test]
fn a_message_read_in_part_prints_only_its_own_fields() {
    let mut messages = json!([{"role":"user","data":"Message 0.","chatId":"row-0"},{"role":"user","data":"Question","chatId":"row-1"}]);
    add_unread(&mut messages);
    let (_directory, mut store, intent) = super::preparation_tests::stored(&super::preparation_tests::database(&json!({"messages":messages})));
    let mut snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    assert!(is_partial(&snapshot.history.messages[0]));
    snapshot.preset["mainPrompt"] = json!("{{history}}");
    let prepared = crate::native_generation::prepare::prepare_ollama(&snapshot).unwrap();
    let main = &prepared.messages[0].content;
    assert!(main.contains("Message 0.") && main.contains("row-0") && !main.contains("partial"), "{main}");
}

// A message read in part is never written as it is.
#[test]
fn a_message_read_in_part_cannot_replace_the_stored_one() {
    let mut case = hypa_v3_summary_case();
    add_unread(&mut case["messages"]);
    let (_directory, mut store, _) = hypa_v3_summary_store(&case);
    let mut rows = as_read(case["messages"].as_array().unwrap(), 0);
    let revision = store.revision().unwrap();
    let result = store.commit(&WorkingSetCommit { expected_revision: revision,
        conversations: Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(), conversation_id: "conversation".into(),
            start: 0, delete_count: 1, messages: vec![rows.swap_remove(0)], conversation: None, configured_index: None, patch: None }]), ..Default::default() });
    assert!(matches!(&result, Err(error) if *error == invalid("partial-message")), "{result:?}");
    assert_eq!((store.revision().unwrap(), &effects_conversation(&store)["message"]), (revision, &case["messages"]));
}

// Three old messages of 6 MiB pass the size up to which every send holds the whole conversation, two do not.
#[test]
fn a_large_history_is_read_whole_only_when_it_is_small_enough_or_a_record_needs_older_messages() {
    let lore = |content: &str| json!({"globalLore":[{"key":"amber","secondkey":"","insertorder":100,"comment":"amber","content":content,
        "mode":"normal","alwaysActive":false,"selective":false}],"loreSettings":{"tokenBudget":100,"scanDepth":1,"recursiveScanning":false}});
    let trigger = |effect: Value| json!({"triggerscript":[{"comment":"rows","type":"start","conditions":[],"effect":[effect]}]});
    for (name, large, character, window) in [
        ("small", 2, json!({}), false),
        ("window", 3, json!({}), true),
        ("memory", 3, json!({"supaMemory":true}), false),
        ("near lore", 3, lore("Amber lore."), true),
        ("deep lore", 3, lore("@@scan_depth 4\nAmber lore."), false),
        ("macro", 3, json!({"desc":"It began with {{ previous_chat_log::0 }}"}), false),
        ("message", 3, json!({}), false),
        ("trigger", 3, trigger(json!({"type":"v2GetMessageAtIndex","index":"0","indexType":"value","outputVar":"first","indent":0})), false),
        ("lua", 3, trigger(json!({"type":"triggerlua","code":"function onStart(id) getChat(id, 0) end"})), false),
    ] {
        let mut messages: Vec<_> = (0..large).map(|index| json!({"role":"user","data":"a".repeat(6 * 1024 * 1024),"chatId":format!("large-{index}")}))
            .chain((0..3).map(|index| json!({"role":"user","data":"A short question.","chatId":format!("small-{index}")}))).collect();
        if name == "message" { messages.last_mut().unwrap()["data"] = json!("{{user_history}}"); }
        let (_directory, mut store, intent) = super::preparation_tests::stored(&super::preparation_tests::database(&json!({
            "messages":messages, "preset":{"maxContext":1}, "character":character, "root":{"supaModelType":"subModel"},
        })));
        let (snapshot, ..) = store.generation_reservation_snapshot(&intent, MAX_HISTORY_BYTES).unwrap();
        assert_eq!(snapshot.history.window.is_some(), window, "{name}");
        assert_eq!(snapshot.history.total(), messages.len());
        assert!(snapshot.history.messages == messages[snapshot.history.offset()..], "{name}");
        assert_eq!(snapshot.history.offset() >= large, window, "{name}");
        if name != "lua" { continue; }
        // A script gets every message, or the send ends as a memory's does.
        let result = store.generation_reserve_ollama_limited(&intent, None, COMPLETE_HISTORY_BYTES);
        assert!(matches!(&result, Err(GenerationError::Preparation(PreparationError::Invalid(name))) if name == "limit:history"),
            "{result:?}");
    }
}

#[test]
fn reserve_window_uses_the_global_o200k_override_on_each_native_profile() {
    use crate::native_generation::inputs::HistoryWindowRequest;
    use crate::native_tokenizer::count_generation_text;
    use risunest_tokenizer::tiktoken::Encoding;

    let text = "\u{304a}\u{8a95}\u{751f}\u{65e5}\u{304a}\u{3081}\u{3067}\u{3068}\u{3046}";
    let cl100k = count_generation_text(Encoding::Cl100kBase, text).unwrap();
    let o200k = count_generation_text(Encoding::O200kBase, text).unwrap();
    assert!(cl100k > o200k);
    // Mistral counts the newest row as 12 tokens, past the budget, where o200k would also take the earlier row.
    for (model, configured, overridden, expected_start) in [
        ("ollama-hosted", "tik", false, 1),
        ("ollama-hosted", "tik", true, 0),
        ("reverse_proxy", "tik", false, 0),
        ("reverse_proxy", "mistral", false, 1),
        ("reverse_proxy", "mistral", true, 0),
    ] {
        let (_directory, mut store, mut intent) = super::preparation_tests::stored(&super::preparation_tests::database(&json!({
            "root":{"maxContext":4000,"googleClaudeTokenizing":overridden,"customTokenizer":configured},
            "preset":{"aiModel":model,"maxContext":cl100k},
            "messages":[{"role":"user","data":"earlier","chatId":"earlier"},{"role":"user","data":text,"chatId":"newest"}],
        })));
        intent.history_window = Some(HistoryWindowRequest { multiplier: 1.0 });
        let snapshot = store.generation_reservation_snapshot(&intent, MAX_HISTORY_BYTES);
        assert_eq!(snapshot.unwrap().0.history.offset(), expected_start, "{model} {configured}, override={overridden}");
    }
}

#[test]
fn reserve_window_counts_the_anthropic_capture_with_claude_unless_the_global_override_applies() {
    use crate::native_generation::inputs::HistoryWindowRequest;
    use crate::native_tokenizer::tests::{public_asset, with_generation_assets};

    let cases = include_str!("../../../tests/fixtures/rust-core/native-generation/anthropic/send.cases.json");
    let expected = include_str!("../../../tests/fixtures/rust-core/native-generation/anthropic/send.expected.json");
    let case = |source| {
        let parsed: Value = serde_json::from_str(source).unwrap();
        parsed["cases"].as_array().unwrap().iter().find(|entry| entry["id"] == "claude-token-budget").unwrap().clone()
    };
    let record = case(cases);
    let expected = case(expected);
    let history = &record["history"];
    let repetitions = history["repetitions"].as_u64().unwrap() as usize;
    let older = format!("Old question marker. {}", history["oldQuestion"].as_str().unwrap().repeat(repetitions));
    let newest = format!("Old reply marker. {}", history["oldReply"].as_str().unwrap().repeat(repetitions));
    let claude = expected["result"]["historyTokenizer"]["claude"][1].as_u64().unwrap();
    let o200k = crate::native_tokenizer::count_generation_text(risunest_tokenizer::tiktoken::Encoding::O200kBase, &newest).unwrap();
    assert!(claude > u64::from(o200k));
    for use_override in [false, true] {
        let (_directory, mut store, mut intent) = super::preparation_tests::stored(&super::preparation_tests::database(&json!({
            "root":{"googleClaudeTokenizing":use_override,"customTokenizer":"claude"},
            "preset":{"aiModel":"reverse_proxy","forceReplaceUrl":"http://127.0.0.1:1/v1/chat/completions","maxContext":claude},
            "messages":[{"role":"user","data":older,"chatId":"earlier"},{"role":"char","data":newest,"chatId":"newest"}],
        })));
        intent.history_window = Some(HistoryWindowRequest { multiplier: 1.0 });
        with_generation_assets(public_asset, || {
            let (snapshot, _, _) = store.generation_reservation_snapshot(&intent, MAX_HISTORY_BYTES).unwrap();
            assert_eq!(snapshot.history.offset(), usize::from(!use_override));
        });
    }
}

fn projection_reserved(patch: Value) -> (tempfile::TempDir, PersistentStore, Ticket, GenerationLease, NormalizationWitness) {
    let (directory, mut store, intent) = effects_fixture(patch);
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let original = projection_lease(&mut store);
    let witness = service::capture_normalization_witness(&store, &ticket, &original, &(0..8).collect::<Vec<_>>()).unwrap();
    (directory, store, ticket, original, witness)
}

fn projected(store: &PersistentStore, ticket: &Ticket, witness: &NormalizationWitness, original: &GenerationLease, current: &GenerationLease) -> NormalizationProjectionResult {
    let before = journal_body(store);
    let revision = store.revision().unwrap();
    let device_revision = store.device_store().unwrap().revision().unwrap();
    let readers = store.revision_leases.len();
    let result = service::project_normalization(store, ticket, witness, original, current).unwrap();
    assert_eq!(journal_body(store), before);
    assert_eq!(store.revision().unwrap(), revision);
    assert_eq!(store.device_store().unwrap().revision().unwrap(), device_revision);
    assert_eq!(store.revision_leases.len(), readers);
    result
}

fn mapped(result: NormalizationProjectionResult) -> NormalizationProjection {
    assert!(matches!(result.evidence, NormalizationEvidence::Verified(_)), "{result:?}");
    match result.mapping { NormalizationMapping::Mapped(value) => value, other => panic!("{other:?}") }
}

fn edit_effect_history(store: &mut PersistentStore, start: i64, delete_count: i64, messages: Vec<Value>) {
    store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), conversations: Some(vec![ConversationMutation::ReplaceRange {
        character_id: "character".into(), conversation_id: "conversation".into(), start, delete_count, messages,
        conversation: None, configured_index: None, patch: None,
    }]), ..Default::default() }).unwrap();
}

#[test]
fn normalization_projection_reconstructs_compacted_assignments_without_writes_or_history_payloads() {
    let (_directory, mut store, ticket, original, witness) = projection_reserved(json!({}));
    let before = effects_conversation(&store);
    assert!(matches!(service::prepare_reserved_ollama(&mut store, &ticket).unwrap(), PreparedGeneration::Ready { .. }));
    assert!(matches!(store.generation_record(&ticket).unwrap().preparation.unwrap().normalization, Normalization::Settled { receipt: Some(_) }));
    let current = projection_lease(&mut store);
    let result = projected(&store, &ticket, &witness, &original, &current);
    assert_eq!(projected(&store, &ticket, &witness, &original, &current), result);
    let value = mapped(result);
    let after = effects_conversation(&store);
    let ids = assert_nullish_effect(&before, &after);
    assert_eq!(value.rows.iter().map(|row| row.assigned_id.clone()).collect::<Vec<_>>(), ids);
    assert_eq!(value.rows.iter().map(|row| row.original_index).collect::<Vec<_>>(), vec![0, 1, 4, 6]);
    assert_eq!(value.rows.iter().map(|row| row.original_id_state.clone()).collect::<Vec<_>>(), vec![OriginalIdState::Missing, OriginalIdState::Null, OriginalIdState::Null, OriginalIdState::Missing]);
    for row in &value.rows {
        assert_eq!(row.current_index, row.original_index);
        assert_eq!(row.original_row_hash, row_hash(&before["message"][row.original_index]).unwrap());
    }
    assert_eq!((value.baseline_revision, value.receipt_revision, value.projected_revision), (original.revision, current.revision, current.revision));
    assert_eq!((value.original_count, value.current_count, value.prefix_count), (8, 8, 8));
    let subset = service::capture_normalization_witness(&store, &ticket, &original, &[4]).unwrap();
    assert_eq!(mapped(projected(&store, &ticket, &subset, &original, &current)).rows, vec![value.rows[2].clone()]);
    store.release_revision(&current.token).unwrap();
    store.release_revision(&original.token).unwrap();
    assert!(store.revision_leases.is_empty());
}

#[test]
fn normalization_projection_keeps_receipt_revision_distinct_from_metadata_and_output_progress() {
    let mut database = super::preparation_tests::database(&json!({"messages":super::preparation_tests::cases()["effectMessages"]}));
    let mut other = database["characters"][0]["chats"][0].clone(); other["id"] = json!("other");
    database["characters"][0]["chats"].as_array_mut().unwrap().push(other);
    let (_directory, mut store, intent) = super::preparation_tests::stored(&database);
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let original = projection_lease(&mut store);
    let witness = service::capture_normalization_witness(&store, &ticket, &original, &(0..8).collect::<Vec<_>>()).unwrap();
    let PreparedGeneration::Ready { owner, .. } = service::prepare_reserved_ollama(&mut store, &ticket).unwrap() else { panic!("not ready") };
    let receipt_revision = store.revision().unwrap();
    store.commit(&WorkingSetCommit { expected_revision: receipt_revision,
        unit_mutations: Some(vec![lww::UnitMutation::Set { key: UnitKey::new(&["root", "language"]).unwrap(), value: json!("ko") },
            lww::UnitMutation::Set { key: UnitKey::new(&["conversation", "character", "conversation", "note"]).unwrap(), value: json!("new metadata") },
            lww::UnitMutation::Set { key: UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap(), value: json!({"newer":"variable"}) }]),
        conversations: Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(), conversation_id: "other".into(),
            start: 0, delete_count: 1, messages: vec![json!({"role":"user","data":"Other conversation edit.","chatId":"other-edit"})],
            conversation: None, configured_index: None, patch: None }]),
        ..Default::default() }).unwrap();
    let metadata = projection_lease(&mut store);
    let value = mapped(projected(&store, &ticket, &witness, &original, &metadata));
    assert_eq!(value.receipt_revision, receipt_revision);
    assert!(value.projected_revision > receipt_revision);
    let status = store.generation_checkpoint(&owner, &checkpoint(1, "owned output")).unwrap();
    let output = projection_lease(&mut store);
    let value = mapped(projected(&store, &ticket, &witness, &original, &output));
    assert_eq!(value.receipt_revision, receipt_revision);
    assert_eq!(Some(value.projected_revision), status.committed_revision);
    assert_eq!((value.current_count, value.prefix_count), (9, 8));
    assert!(value.rows.iter().all(|row| row.current_index < 8));
    store.generation_checkpoint(&owner, &checkpoint(2, "owned output")).unwrap();
    assert_eq!(mapped(projected(&store, &ticket, &witness, &original, &output)), value);
    assert_eq!(effects_conversation(&store)["note"], "new metadata");
    assert_eq!(effects_conversation(&store)["scriptstate"], json!({"newer":"variable"}));
    assert_eq!(store.read_conversation("character", "other", None).unwrap().unwrap().value["message"][0]["data"], "Other conversation edit.");
}

#[test]
fn normalization_projection_rejects_foreign_duplicate_origin_and_same_value_aba() {
    for change in ["duplicate-insert", "append", "aba", "delete", "reorder", "owner-delete"] {
        let duplicate = json!({"role":"char","data":"Same disabled row.","chatId":"duplicate","disabled":true});
        let database = super::preparation_tests::database(&json!({"messages":[
            {"role":"user","data":"Question."}, duplicate, duplicate,
        ]}));
        let (_directory, mut store, intent) = super::preparation_tests::stored(&database);
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
        let original = projection_lease(&mut store);
        let witness = service::capture_normalization_witness(&store, &ticket, &original, &[0, 1, 2]).unwrap();
        service::prepare_reserved_ollama(&mut store, &ticket).unwrap();
        let before = effects_conversation(&store);
        let normalized = before["message"].as_array().unwrap().clone();
        let current = projection_lease(&mut store);
        assert_eq!(mapped(projected(&store, &ticket, &witness, &original, &current)).prefix_count, 3);
        match change {
            "duplicate-insert" => edit_effect_history(&mut store, 2, 0, vec![duplicate.clone()]),
            "append" => edit_effect_history(&mut store, 3, 0, vec![duplicate.clone()]),
            "aba" => {
                let mut row = normalized[0].clone(); row["data"] = json!("changed");
                edit_effect_history(&mut store, 0, 1, vec![row]);
                edit_effect_history(&mut store, 0, 1, vec![normalized[0].clone()]);
            }
            "delete" => edit_effect_history(&mut store, 0, 1, Vec::new()),
            "owner-delete" => {
                store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
                    conversations: Some(vec![ConversationMutation::Delete { character_id: "character".into(), conversation_id: "conversation".into() }]), ..Default::default() }).unwrap();
                let recreate = store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
                    conversations: Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(), conversation_id: "conversation".into(),
                        start: 0, delete_count: 0, messages: normalized.clone(), conversation: Some(before), configured_index: None, patch: None }]), ..Default::default() });
                assert!(matches!(recreate, Err(StoreError::Validation { message }) if message == "retired-record-id"));
            }
            _ => edit_effect_history(&mut store, 0, 3, vec![normalized[1].clone(), normalized[0].clone(), normalized[2].clone()]),
        }
        if change == "duplicate-insert" {
            assert_eq!(&effects_conversation(&store)["message"].as_array().unwrap()[..3], normalized);
        }
        let changed = projection_lease(&mut store);
        let result = projected(&store, &ticket, &witness, &original, &changed);
        assert!(matches!(result.evidence, NormalizationEvidence::Verified(_)), "{change}: {result:?}");
        assert_eq!(result.mapping, unavailable(if change == "owner-delete" { ProjectionUnavailable::HistoryChanged } else { ProjectionUnavailable::MessageFenceChanged }), "{change}");
    }
}

#[test]
fn normalization_projection_refuses_stale_or_foreign_leases_and_forged_resident_witnesses() {
    let (_directory, mut store, ticket, original, witness) = projection_reserved(json!({}));
    service::prepare_reserved_ollama(&mut store, &ticket).unwrap();
    let current = projection_lease(&mut store);
    let old = projected(&store, &ticket, &witness, &original, &original);
    assert!(matches!(old.evidence, NormalizationEvidence::Recorded(_)));
    assert_eq!(old.mapping, unavailable(ProjectionUnavailable::StaleLease));
    for field in ["hash", "index", "nullish", "count", "target", "identity"] {
        let mut bad = witness.clone();
        match field {
            "hash" => bad.rows[0].row_hash = "0".repeat(64),
            "index" => bad.rows[0].original_index = 1,
            "nullish" => bad.rows[0].id_state = OriginalIdState::Null,
            "count" => bad.original_count += 1,
            "target" => bad.target.conversation_id = "another".into(),
            _ => bad.identity.store_id = "another".into(),
        }
        let result = projected(&store, &ticket, &bad, &original, &current);
        assert!(matches!(result.mapping, NormalizationMapping::Unavailable(ProjectionUnavailable::InvalidWitness | ProjectionUnavailable::IdentityChanged)), "{field}: {result:?}");
    }
    let (_other_dir, mut other, _) = effects_fixture(json!({}));
    let foreign = projection_lease(&mut other);
    assert_eq!(projected(&store, &ticket, &witness, &foreign, &current).mapping, unavailable(ProjectionUnavailable::LeaseUnavailable));
    let wrong_revision = GenerationLease { revision: current.revision, ..original.clone() };
    assert_eq!(projected(&store, &ticket, &witness, &wrong_revision, &current).mapping, unavailable(ProjectionUnavailable::StaleLease));
    store.release_revision(&original.token).unwrap();
    let result = projected(&store, &ticket, &witness, &original, &current);
    assert!(matches!(result.evidence, NormalizationEvidence::Recorded(_)));
    assert_eq!(result.mapping, unavailable(ProjectionUnavailable::LeaseUnavailable));
}

#[test]
fn normalization_witness_requires_exact_reserved_baseline_revision() {
    let (_directory, mut store, mut intent) = effects_fixture(json!({}));
    let earlier = projection_lease(&mut store);
    store.commit(&WorkingSetCommit { expected_revision: earlier.revision,
        root_mutations: Some(vec![super::super::RootMutation::Set { key: "language".into(), value: json!("ko") }]), ..Default::default() }).unwrap();
    intent.target.expected_revision = store.revision().unwrap();
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    assert_error(service::capture_normalization_witness(&store, &ticket, &earlier, &[0]), "projection-stale-lease");
    let original = projection_lease(&mut store);
    let witness = service::capture_normalization_witness(&store, &ticket, &original, &[0]).unwrap();
    service::prepare_reserved_ollama(&mut store, &ticket).unwrap();
    let current = projection_lease(&mut store);
    assert_eq!(projected(&store, &ticket, &witness, &earlier, &current).mapping, unavailable(ProjectionUnavailable::StaleLease));
    assert_eq!(mapped(projected(&store, &ticket, &witness, &original, &current)).rows.len(), 1);
}

#[test]
fn normalization_projection_enforces_exact_small_history_and_resident_bounds() {
    let (_directory, mut store, ticket, original, witness) = projection_reserved(json!({}));
    service::prepare_reserved_ollama(&mut store, &ticket).unwrap();
    let current = projection_lease(&mut store);
    let bytes: usize = effects_conversation(&store)["message"].as_array().unwrap().iter().map(|row| serde_json::to_vec(row).unwrap().len()).sum();
    let exact = ProjectionLimits { history_bytes: bytes, resident_rows: 8 };
    assert_eq!(mapped(store.generation_project_normalization_limited(&ticket, &witness, &original, &current, exact).unwrap()).rows.len(), 4);
    for limits in [ProjectionLimits { history_bytes: bytes - 1, ..exact }, ProjectionLimits { resident_rows: 7, ..exact }] {
        assert_eq!(store.generation_project_normalization_limited(&ticket, &witness, &original, &current, limits).unwrap().mapping, unavailable(ProjectionUnavailable::Limit));
    }
    let before = journal_body(&store);
    assert_error(store.generation_capture_normalization_witness_limited(&ticket, &original, &[0, 1], ProjectionLimits { resident_rows: 1, ..exact }), "projection-limit");
    assert_error(service::capture_normalization_witness(&store, &ticket, &original, &[1, 1]), "projection-witness");
    assert_error(service::capture_normalization_witness(&store, &ticket, &original, &[8]), "projection-witness");
    assert_eq!(journal_body(&store), before);
}

#[test]
fn normalization_projection_requires_actual_receipt_and_exact_reconstructed_commit() {
    for corruption in ["missing", "digest", "revision", "reconstruction"] {
        let (_directory, mut store, ticket, original, witness) = projection_reserved(json!({}));
        service::prepare_reserved_ollama(&mut store, &ticket).unwrap();
        let previous = store.generation_record(&ticket).unwrap();
        let NormalizationEvidence::Recorded(receipt) = normalization_evidence(&previous).unwrap() else { panic!("no receipt") };
        match corruption {
            "missing" => { store.connection.execute("DELETE FROM lww_requests WHERE request_id=?1", [&receipt.request_id]).unwrap(); }
            "revision" => { store.connection.execute("UPDATE lww_requests SET revision=revision+1 WHERE request_id=?1", [&receipt.request_id]).unwrap(); }
            _ => {
                store.connection.execute("UPDATE lww_requests SET digest=?2 WHERE request_id=?1", params![receipt.request_id, "0".repeat(64)]).unwrap();
                if corruption == "reconstruction" {
                    let mut changed = previous.clone();
                    let Normalization::Settled { receipt: Some((_, digest, _)) } = &mut changed.preparation.as_mut().unwrap().normalization else { unreachable!() };
                    *digest = "0".repeat(64);
                    store.generation_replace_record(&ticket, &previous, &changed).unwrap();
                }
            }
        }
        let current = projection_lease(&mut store);
        let saved = effects_conversation(&store);
        let result = projected(&store, &ticket, &witness, &original, &current);
        assert_eq!(result.mapping, unavailable(ProjectionUnavailable::ReceiptIntegrity), "{corruption}: {result:?}");
        if corruption == "reconstruction" { assert!(matches!(result.evidence, NormalizationEvidence::Verified(_))); }
        else { assert!(matches!(result.evidence, NormalizationEvidence::Recorded(_))); }
        assert_eq!(effects_conversation(&store), saved);
    }
}

#[test]
fn normalization_service_resolves_real_lost_ack_without_preparing_or_reassigning() {
    let (_directory, mut store, ticket, original, witness) = projection_reserved(json!({}));
    let path = format!("$.journal.records.\"{}\".attempt", ticket.sequence.0);
    store.device_store().unwrap().connection().execute_batch(&format!(
        "CREATE TEMP TRIGGER projection_lost_ack BEFORE UPDATE ON device_settings
         WHEN OLD.key='native-generation-journal-v1'
          AND json_extract(OLD.value,'{path}.kind')='HistoryIds'
          AND json_type(NEW.value,'{path}')='null'
         BEGIN SELECT RAISE(ABORT,'synthetic projection lost acknowledgement'); END;"
    )).unwrap();
    assert!(service::prepare_reserved_ollama(&mut store, &ticket).is_err());
    let saved = effects_conversation(&store);
    let current = projection_lease(&mut store);
    assert_eq!(projected(&store, &ticket, &witness, &original, &current).mapping, unavailable(ProjectionUnavailable::Pending));
    store.device_store().unwrap().connection().execute_batch("DROP TRIGGER projection_lost_ack").unwrap();
    let resolved = service::resolve_normalization(&mut store, &ticket).unwrap();
    assert!(matches!(resolved.evidence, NormalizationEvidence::Verified(_)));
    assert!(!resolved.status.preparation_ready && !resolved.status.pending_commit);
    assert_eq!(resolved.status.checkpoint.0, 0);
    assert_eq!(mapped(projected(&store, &ticket, &witness, &original, &current)).rows.len(), 4);
    assert_eq!(service::resolve_normalization(&mut store, &ticket).unwrap(), resolved);
    assert_eq!(effects_conversation(&store), saved);
    assert_eq!(store.revision().unwrap(), current.revision);
}

#[test]
fn normalization_projection_distinguishes_no_effects_and_committed_failure_or_cancellation() {
    let (_directory, mut store, intent) = super::preparation_tests::stored(&super::preparation_tests::database(&json!({})));
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let original = projection_lease(&mut store);
    let witness = service::capture_normalization_witness(&store, &ticket, &original, &[0]).unwrap();
    assert_eq!(projected(&store, &ticket, &witness, &original, &original).mapping, unavailable(ProjectionUnavailable::Pending));
    service::prepare_reserved_ollama(&mut store, &ticket).unwrap();
    let result = projected(&store, &ticket, &witness, &original, &original);
    assert_eq!(result.evidence, NormalizationEvidence::NoIdEffects);
    assert_eq!(result.mapping, NormalizationMapping::NoIdEffects);
    // Only the interaction effect committed.
    assert_eq!(store.revision().unwrap(), original.revision + 1);
    for failed in [false, true] {
        let patch = if failed { json!({"preset":{"maxContext":1}}) } else { json!({}) };
        let (_directory, mut store, ticket, original, witness) = projection_reserved(patch);
        service::prepare_reserved_ollama(&mut store, &ticket).unwrap();
        if !failed { service::cancel_generation(&mut store, &ticket).unwrap(); }
        let current = projection_lease(&mut store);
        let result = projected(&store, &ticket, &witness, &original, &current);
        assert_eq!(result.status.as_ref().unwrap().phase, if failed { Phase::Failed } else { Phase::Cancelled });
        assert_eq!(mapped(result).rows.len(), 4);
    }
}

#[test]
fn normalization_resolution_distinguishes_terminal_nonissuance_from_active_or_unresolved_work() {
    for started in [false, true] {
        let (_directory, mut store, ticket, original, witness) = projection_reserved(json!({}));
        if started { assert!(matches!(store.generation_start_preparation(&ticket).unwrap(), Start::Started { .. })); }
        let before = effects_conversation(&store);
        let journal = journal_body(&store);
        let active = service::resolve_normalization(&mut store, &ticket).unwrap();
        assert_eq!(active.evidence, NormalizationEvidence::Pending);
        assert_eq!(active.status.phase, if started { Phase::Running } else { Phase::Reserved });
        assert!(!active.status.pending_commit);
        assert_eq!(journal_body(&store), journal);
        assert_eq!(projected(&store, &ticket, &witness, &original, &original).mapping, unavailable(ProjectionUnavailable::Pending));
        assert_eq!(service::cancel_generation(&mut store, &ticket).unwrap().phase, Phase::Cancelled);
        let journal = journal_body(&store);
        let terminal = service::resolve_normalization(&mut store, &ticket).unwrap();
        assert_eq!(terminal.evidence, NormalizationEvidence::NoIdEffects);
        assert_eq!(terminal.status.phase, Phase::Cancelled);
        assert!(!terminal.status.pending_commit);
        let projection = projected(&store, &ticket, &witness, &original, &original);
        assert_eq!(projection.evidence, NormalizationEvidence::NoIdEffects);
        assert_eq!(projection.mapping, NormalizationMapping::NoIdEffects);
        assert_eq!(service::resolve_normalization(&mut store, &ticket).unwrap(), terminal);
        assert_eq!(journal_body(&store), journal);
        assert_eq!(effects_conversation(&store), before);
        assert_eq!(store.revision().unwrap(), original.revision);
    }
    let (_directory, mut store, ticket, original, witness) = projection_reserved(json!({}));
    let Start::Started { owner, .. } = store.generation_start_preparation(&ticket).unwrap() else { panic!("not started") };
    let (attempt, _) = interrupt_ids_after_intent(&mut store, &owner);
    let issued = store.generation_record(&ticket).unwrap();
    assert_eq!(issued.attempt.as_ref(), Some(&attempt));
    let mut terminal = issued.clone(); terminal.phase = Phase::Cancelled;
    store.generation_replace_record(&ticket, &issued, &terminal).unwrap();
    let unresolved = projected(&store, &ticket, &witness, &original, &original);
    assert_eq!(unresolved.evidence, NormalizationEvidence::Pending);
    assert_eq!(unresolved.mapping, unavailable(ProjectionUnavailable::Pending));
    assert!(unresolved.status.unwrap().pending_commit);
    assert_eq!(store.generation_record(&ticket).unwrap().attempt, Some(attempt));
}

#[test]
fn normalization_resolution_restart_settles_unissued_preparation_without_id_effects() {
    const TEST: &str = "normalization_resolution_restart_settles_unissued_preparation_without_id_effects";
    if let Some(root) = restart_root(TEST) {
        let input: Value = serde_json::from_slice(&std::fs::read(root.join("unissued-restart.json")).unwrap()).unwrap();
        let ticket: Ticket = serde_json::from_value(input["ticket"].clone()).unwrap();
        let mut store = PersistentStore::open(&root).unwrap();
        let before = effects_conversation(&store);
        let revision = store.revision().unwrap();
        let resolved = service::resolve_normalization(&mut store, &ticket).unwrap();
        assert_eq!(resolved.status.phase, Phase::Interrupted);
        assert!(!resolved.status.pending_commit);
        assert_eq!(resolved.evidence, NormalizationEvidence::NoIdEffects);
        let journal = journal_body(&store);
        assert_eq!(service::resolve_normalization(&mut store, &ticket).unwrap(), resolved);
        assert_eq!(journal_body(&store), journal);
        assert_eq!(effects_conversation(&store), before);
        assert_eq!(store.revision().unwrap(), revision);
        assert_eq!(before["message"].as_array().unwrap().iter().filter(|row| row["chatId"].is_null()).count(), 4);
        assert_eq!(resolved.status.committed_revision, None);
        return;
    }
    let (directory, mut store, ticket, _original, _witness) = projection_reserved(json!({}));
    assert!(matches!(store.generation_start_preparation(&ticket).unwrap(), Start::Started { .. }));
    std::fs::write(directory.path().join("unissued-restart.json"), serde_json::to_vec(&json!({"ticket":ticket})).unwrap()).unwrap();
    drop(store);
    run_in_restarted_process(TEST, directory.path());
}

#[test]
fn normalization_projection_keeps_recorded_truth_after_library_or_binding_change() {
    for replacement in [false, true] {
        let (_directory, mut store, ticket, original, witness) = projection_reserved(json!({}));
        service::prepare_reserved_ollama(&mut store, &ticket).unwrap();
        let resolved = service::resolve_normalization(&mut store, &ticket).unwrap();
        let NormalizationEvidence::Verified(receipt) = resolved.evidence else { panic!("not verified") };
        if replacement {
            let stage = store.replace_begin().unwrap();
            store.replace_put_root(&stage.staging_id, &json!({"syntheticReplacement":true})).unwrap();
            store.replace_put_presets(&stage.staging_id, &[]).unwrap();
            store.replace_commit(&stage.staging_id, Some(store.revision().unwrap())).unwrap();
        } else {
            let selection = super::super::sync_selection::read(&store.connection).unwrap();
            store.lww_switch_target(&lww::Header { binding_authority: store.lww_binding_authority().unwrap(), request_id: uuid::Uuid::new_v4().to_string() },
                &super::super::sync_selection::BindingSelectionChange { expected_epoch: selection.epoch, new_epoch: uuid::Uuid::new_v4().to_string(),
                    target: super::super::sync_selection::SyncTarget::None, library_id: None, target_id: None, inspection_id: None, initial_publication: false }).unwrap();
        }
        let current = projection_lease(&mut store);
        let result = projected(&store, &ticket, &witness, &original, &current);
        assert_eq!(result.evidence, NormalizationEvidence::Recorded(receipt.clone()));
        assert_eq!(result.mapping, unavailable(ProjectionUnavailable::IdentityChanged));
        let before = journal_body(&store);
        assert_eq!(service::resolve_normalization(&mut store, &ticket).unwrap().evidence, NormalizationEvidence::Recorded(receipt));
        assert_eq!(journal_body(&store), before);
    }
}

#[test]
fn normalization_projection_uses_one_pinned_snapshot_across_a_real_output_commit() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let mut writer = store.open_native_job_store().unwrap();
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let original = projection_lease(&mut store);
    let witness = service::capture_normalization_witness(&store, &ticket, &original, &[0, 4]).unwrap();
    let PreparedGeneration::Ready { owner, .. } = service::prepare_reserved_ollama(&mut store, &ticket).unwrap() else { panic!("not ready") };
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let writing = thread::spawn(move || {
        lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
            entered_tx.send(()).unwrap(); release_rx.recv().unwrap();
        })));
        writer.generation_checkpoint(&owner, &checkpoint(1, "owned output")).unwrap()
    });
    entered_rx.recv().unwrap();
    let pinned_before_output = projection_lease(&mut store);
    release_tx.send(()).unwrap();
    let committed = writing.join().unwrap();
    let old = projected(&store, &ticket, &witness, &original, &pinned_before_output);
    assert!(matches!(old.evidence, NormalizationEvidence::Verified(_)));
    assert!(matches!(old.mapping, NormalizationMapping::Unavailable(ProjectionUnavailable::MessageFenceChanged | ProjectionUnavailable::StaleLease)));
    let current = projection_lease(&mut store);
    let value = mapped(projected(&store, &ticket, &witness, &original, &current));
    assert_eq!(Some(value.projected_revision), committed.committed_revision);
    assert_eq!(value.current_count, 9);
    assert!(value.rows.iter().all(|row| row.current_index < 8));
}

#[test]
fn normalization_projection_waits_for_a_pending_output_receipt_without_losing_id_evidence() {
    let (_directory, mut store, ticket, original, witness) = projection_reserved(json!({}));
    let PreparedGeneration::Ready { owner, .. } = service::prepare_reserved_ollama(&mut store, &ticket).unwrap() else { panic!("not ready") };
    let committed = checkpoint_with_lagging_journal(&mut store, &owner);
    let current = projection_lease(&mut store);
    let pending = projected(&store, &ticket, &witness, &original, &current);
    assert_eq!(pending.mapping, unavailable(ProjectionUnavailable::Pending));
    assert!(matches!(pending.evidence, NormalizationEvidence::Recorded(_)));
    let resolved = service::resolve_normalization(&mut store, &ticket).unwrap();
    assert_eq!(resolved.status, committed);
    let value = mapped(projected(&store, &ticket, &witness, &original, &current));
    assert!(value.receipt_revision < value.projected_revision);
    assert_eq!(value.rows.len(), 4);
}

#[test]
fn normalization_projection_restart_keeps_receipt_but_expires_original_lease() {
    const TEST: &str = "normalization_projection_restart_keeps_receipt_but_expires_original_lease";
    if let Some(root) = restart_root(TEST) {
        let input: Value = serde_json::from_slice(&std::fs::read(root.join("projection-restart.json")).unwrap()).unwrap();
        let ticket: Ticket = serde_json::from_value(input["ticket"].clone()).unwrap();
        let mut store = PersistentStore::open(&root).unwrap();
        let record = store.generation_record(&ticket).unwrap();
        let original = GenerationLease { token: input["token"].as_str().unwrap().into(), revision: input["revision"].as_i64().unwrap() };
        let witness = NormalizationWitness { ticket: ticket.clone(), target: record.target.clone(), identity: projection_identity(&store.connection).unwrap(),
            original_revision: original.revision, original_count: record.initial_count as usize, rows: Vec::new() };
        let resolved = service::resolve_normalization(&mut store, &ticket).unwrap();
        assert_eq!(resolved.status.phase, Phase::Interrupted);
        assert!(matches!(resolved.evidence, NormalizationEvidence::Verified(_)));
        let current = projection_lease(&mut store);
        let result = projected(&store, &ticket, &witness, &original, &current);
        assert_eq!(result.mapping, unavailable(ProjectionUnavailable::LeaseUnavailable));
        assert!(matches!(result.evidence, NormalizationEvidence::Recorded(_)));
        // The interaction effect and the ID commit.
        assert_eq!(current.revision, original.revision + 2);
        assert_eq!(effects_conversation(&store)["message"].as_array().unwrap().len(), 8);
        return;
    }
    let (directory, mut store, ticket, original, _witness) = projection_reserved(json!({}));
    service::prepare_reserved_ollama(&mut store, &ticket).unwrap();
    std::fs::write(directory.path().join("projection-restart.json"), serde_json::to_vec(&json!({"ticket":ticket,"token":original.token,"revision":original.revision})).unwrap()).unwrap();
    drop(store);
    run_in_restarted_process(TEST, directory.path());
}

#[test]
fn normalization_projection_ticket_pruning_does_not_reexecute_or_erase_known_commit() {
    let (_directory, mut store, ticket, original, witness) = projection_reserved(json!({}));
    service::prepare_reserved_ollama(&mut store, &ticket).unwrap();
    service::cancel_generation(&mut store, &ticket).unwrap();
    let known = service::resolve_normalization(&mut store, &ticket).unwrap();
    let current = projection_lease(&mut store);
    let before = effects_conversation(&store);
    for _ in 0..MAX_TERMINAL {
        let mut target = witness.target.clone(); target.expected_revision = current.revision;
        let later = store.generation_reserve(target).unwrap();
        service::cancel_generation(&mut store, &later).unwrap();
    }
    assert_eq!(projected(&store, &ticket, &witness, &original, &current).mapping, unavailable(ProjectionUnavailable::ExpiredTicket));
    assert!(matches!(known.evidence, NormalizationEvidence::Verified(_)));
    assert_eq!(effects_conversation(&store), before);
    assert_eq!(store.revision().unwrap(), current.revision);
}

fn assert_nullish_effect(before: &Value, after: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    let before = before["message"].as_array().unwrap();
    let after = after["message"].as_array().unwrap();
    assert_eq!(before.len(), after.len());
    for (old, new) in before.iter().zip(after) {
        let mut expected = old.clone();
        if old["chatId"].is_null() {
            let id = new["chatId"].as_str().unwrap();
            assert_eq!(uuid::Uuid::parse_str(id).unwrap().to_string(), id);
            ids.push(id.to_owned());
            expected["chatId"] = json!(id);
        }
        assert_eq!(&expected, new);
    }
    assert_eq!(ids.iter().collect::<std::collections::BTreeSet<_>>().len(), ids.len());
    ids
}

#[test]
fn native_service_persists_only_nullish_ids_then_prepares_and_checkpoints() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let before = effects_conversation(&store);
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let reserved = store.generation_status(&ticket).unwrap();
    let PreparedGeneration::Ready { owner, prepared, read_revision, status } = service::prepare_reserved_ollama(&mut store, &ticket).unwrap() else { panic!("not ready") };
    assert!(status.preparation_ready);
    assert_eq!(status.checkpoint.0, 0);
    assert_eq!(status.message_id, reserved.message_id);
    // The interaction effect commits first, then the ID commit.
    assert_eq!(status.committed_revision, Some(intent.target.expected_revision + 2));
    assert_eq!(read_revision, intent.target.expected_revision + 2);
    let normalized = effects_conversation(&store);
    assert_eq!(assert_nullish_effect(&before, &normalized).len(), 4);
    assert_eq!(normalized["futureConversation"], before["futureConversation"]);
    assert_eq!(normalized["scriptstate"], before["scriptstate"]);
    assert!(prepared.messages.iter().any(|message| message.content == "Selected missing ID."));
    assert!(matches!(service::prepare_reserved_ollama(&mut store, &ticket).unwrap(), PreparedGeneration::Existing(value) if value == status));
    assert_eq!(store.generation_ensure_history_ids(&owner).unwrap(), status);
    assert_eq!(effects_conversation(&store), normalized);
    store.generation_checkpoint(&owner, &checkpoint(1, "native output")).unwrap();
    let output = effects_conversation(&store);
    assert_eq!(&output["message"].as_array().unwrap()[..8], normalized["message"].as_array().unwrap());
    assert_eq!(output["message"][8]["chatId"], reserved.message_id);
    assert_eq!(store.generation_finish(&owner, false).unwrap().phase, Phase::Completed);
}

#[test]
fn supported_preparation_failure_keeps_ids_and_records_failed_without_output() {
    let (_directory, mut store, intent) = effects_fixture(json!({"preset":{"maxContext":1}}));
    let before = effects_conversation(&store);
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let PreparedGeneration::Failed { error, status } = service::prepare_reserved_ollama(&mut store, &ticket).unwrap() else { panic!("not failed") };
    assert_eq!(error, PreparationError::ContextLimit);
    assert_eq!(status.phase, Phase::Failed);
    assert_eq!(status.preparation_error, Some(error));
    assert!(!status.preparation_ready);
    assert_eq!(status.checkpoint.0, 0);
    let saved = effects_conversation(&store);
    assert_eq!(assert_nullish_effect(&before, &saved).len(), 4);
    assert_eq!(store.generation_recover(&ticket).unwrap(), status);
    assert_eq!(service::cancel_generation(&mut store, &ticket).unwrap(), status);
    let evidence = store.generation_effects_evidence(&ticket).unwrap().unwrap();
    assert_eq!(evidence.receipts.len(), 1);
    assert_eq!(evidence.affected_unit_keys, send_effect_unit_keys(&intent.target).unwrap().for_effect(SendEffect::Interaction).iter().map(|key| key.as_str().to_owned()).collect::<Vec<_>>());
    let mut retry = intent;
    retry.target.expected_revision = store.revision().unwrap();
    let retry = service::reserve_ollama(&mut store, &retry).unwrap();
    assert!(matches!(service::prepare_reserved_ollama(&mut store, &retry).unwrap(), PreparedGeneration::Failed { .. }));
    assert_eq!(effects_conversation(&store), saved);
}

#[test]
fn no_op_normalization_does_not_write_library_and_generic_methods_cannot_bypass_ready() {
    let (_directory, mut store, intent) = super::preparation_tests::stored(&super::preparation_tests::database(&json!({})));
    let owner = effects_owner(&mut store, &intent);
    let before = effects_conversation(&store);
    for settled in [false, true] {
        if settled { store.generation_ensure_history_ids(&owner).unwrap(); }
        assert_error(store.generation_checkpoint(&owner, &checkpoint(1, "must not write")), "preparation-pending");
        assert_error(store.generation_finish(&owner, false), "preparation-pending");
        // No ID commit: the interaction effect is the only write.
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision + i64::from(settled));
        assert_eq!(effects_conversation(&store), before);
    }
    let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    crate::native_generation::prepare::prepare_ollama(&snapshot).unwrap();
    assert!(store.generation_mark_prepared(&owner).unwrap().preparation_ready);
    assert_eq!(store.generation_finish(&owner, false).unwrap().phase, Phase::Completed);
}

#[test]
fn full_send_assigns_empty_ids_only_when_reached() {
    use crate::native_generation::inputs::HistoryWindowRequest;
    for (stop, window) in [(true, false), (true, true), (false, false)] {
        let mut patch = json!({"messages":[
            {"role":"char","data":"No ID."},
            {"role":"user","data":"Disabled.","disabled":true,"chatId":""},
            {"role":"user","data":"First.","chatId":"same"},
            {"role":"char","data":"Second.","chatId":"same"},
            {"role":"user","data":"Question.","chatId":"","extra":{"keep":true}}
        ]});
        if stop {
            patch["character"] = json!({"triggerscript":[{"type":"start","conditions":[],"comment":"",
                "effect":[{"type":"v2StopPromptSending","indent":0}]}]});
        } else {
            patch["preset"] = json!({"maxContext":1});
        }
        let (directory, mut store, mut intent) = super::preparation_tests::stored(&super::preparation_tests::database(&patch));
        intent.history_window = window.then_some(HistoryWindowRequest { multiplier: 1.0 });
        let mut expected = stored_rows(&store);
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
        assert_eq!(stored_rows(&store), expected);
        match service::prepare_reserved_ollama(&mut store, &ticket).unwrap() {
            PreparedGeneration::Existing(status) if stop => assert_eq!(status.phase, Phase::Cancelled),
            PreparedGeneration::Failed { error: PreparationError::ContextLimit, status } if !stop => assert_eq!(status.phase, Phase::Failed),
            other => panic!("stop={stop}, window={window}: {other:?}"),
        }
        drop(store);
        let reopened = PersistentStore::open(directory.path()).unwrap();
        let saved = stored_rows(&reopened);
        let mut ids = std::collections::BTreeSet::new();
        for (index, assigned) in [(0, true), (1, window), (4, window || !stop)] {
            if assigned {
                let id = saved[index]["chatId"].as_str().unwrap();
                assert!(canonical_uuid(id) && ids.insert(id));
                expected[index]["chatId"] = json!(id);
            }
        }
        assert_eq!(saved, expected, "stop={stop}, window={window}");
    }
}

#[test]
fn late_literals_fail_the_run() {
    // A macro the route declines, in the description or the greeting, is met by the run.
    let outcomes: Vec<_> = [json!({"preset":{"maxContext":1},"character":{"desc":"{{screenwidth}}"}}),
        json!({"character":{"firstMessage":"{{time}}"},"messages":[{"role":"user","data":"literal"}]})].iter().map(|patch| {
        let (_directory, mut store, intent) = super::preparation_tests::stored(&super::preparation_tests::database(patch));
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
        match service::prepare_reserved_ollama(&mut store, &ticket).unwrap() {
            PreparedGeneration::Failed { error, status } => Ok((error, status.phase)),
            _ => Err(patch.to_string()),
        }
    }).collect();
    assert_eq!(outcomes, [Ok((PreparationError::Invalid("cbs-declined:screenwidth".into()), Phase::Failed)),
        Ok((PreparationError::Invalid("cbs-local-time".into()), Phase::Failed))]);
}

#[test]
fn projected_uuid_bytes_admit_exact_bound_and_reject_one_over_before_reserving() {
    for (id, refuse) in [(None, false), (Some(Value::Null), false), (Some(json!("")), false), (None, true)] {
        let mut row = json!({"role":"user","data":"é🦊"});
        if let Some(id) = id { row["chatId"] = id; }
        let mut case = json!({"messages":[row]});
        if refuse { case["character"] = super::preparation_tests::dialog_start_card(); }
        let (_directory, mut store, intent) = super::preparation_tests::stored(&super::preparation_tests::database(&case));
        let before = effects_conversation(&store);
        let mut expected = before["message"][0].clone();
        expected["chatId"] = json!("00000000-0000-4000-8000-000000000000");
        let bound = serde_json::to_vec(&expected).unwrap().len();
        assert!(serde_json::to_vec(&before["message"][0]).unwrap().len() < bound - 1);
        assert!(matches!(store.generation_reserve_ollama_limited(&intent, None, bound - 1),
            Err(GenerationError::Preparation(PreparationError::Invalid(name))) if name == "limit:history"));
        assert!(read_journal(store.device_store().unwrap().connection()).unwrap().is_none());
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision);
        assert_eq!(effects_conversation(&store), before);
        let reservation = store.generation_reserve_ollama_limited(&intent, None, bound);
        if refuse {
            assert!(matches!(reservation, Err(GenerationError::Preparation(PreparationError::Invalid(name))) if name == "page-calls"));
            assert!(read_journal(store.device_store().unwrap().connection()).unwrap().is_none());
            continue;
        }
        let (ticket, ..) = reservation.unwrap();
        let Start::Started { owner, .. } = store.generation_resume_preparation(&ticket).unwrap() else { panic!("not started") };
        store.generation_ensure_history_ids(&owner).unwrap();
        let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
        let attempt = crate::native_generation::prepare::prepare_ollama_owned(&snapshot);
        attempt.result.unwrap().turn();
        let lifecycle = uuid::Uuid::new_v4().to_string();
        assert!(store.generation_mark_ready_owned(&owner, &lifecycle).unwrap().preparation_ready);
        store.generation_send_variables(&owner, &lifecycle, &attempt.variables).unwrap();
        let saved = effects_conversation(&store);
        assert_eq!(serde_json::to_vec(&saved["message"][0]).unwrap().len(), bound);
        assert!(canonical_uuid(saved["message"][0]["chatId"].as_str().unwrap()));
        expected["chatId"] = saved["message"][0]["chatId"].clone();
        assert_eq!(saved["message"], json!([expected]));
    }
}

#[test]
fn ticket_cancellation_before_start_and_during_token_preparation_is_reachable() {
    for during in [false, true] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let before = effects_conversation(&store);
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
        if !during {
            assert_eq!(service::cancel_generation(&mut store, &ticket).unwrap().phase, Phase::Cancelled);
            assert!(matches!(service::prepare_reserved_ollama(&mut store, &ticket).unwrap(), PreparedGeneration::Existing(Status { phase: Phase::Cancelled, .. })));
            assert_eq!(effects_conversation(&store), before);
            assert_eq!(store.generation_effects_evidence(&ticket).unwrap(), Some(EffectsEvidence { affected_unit_keys: vec![], receipts: vec![] }));
            continue;
        }
        let mut preparing = store.open_native_job_store().unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let preparing_ticket = ticket.clone();
        let job = thread::spawn(move || {
            service::BEFORE_PREPARATION.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
                entered_tx.send(()).unwrap(); release_rx.recv().unwrap();
            })));
            service::prepare_reserved_ollama(&mut preparing, &preparing_ticket).unwrap()
        });
        entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let duplicate = service::prepare_reserved_ollama(&mut store, &ticket).unwrap();
        assert!(matches!(duplicate, PreparedGeneration::Existing(Status { phase: Phase::Running, preparation_ready: false, .. })));
        // This returned cancellation proves gate acquisition before releasing preparation.
        let cancelled = service::cancel_generation(&mut store, &ticket).unwrap();
        assert_eq!(cancelled.phase, Phase::Cancelled);
        release_tx.send(()).unwrap();
        assert!(matches!(job.join().unwrap(), PreparedGeneration::Existing(status) if status == cancelled));
        assert_eq!(assert_nullish_effect(&before, &effects_conversation(&store)).len(), 4);
        assert_eq!(cancelled.checkpoint.0, 0);
        let evidence = store.generation_effects_evidence(&ticket).unwrap().unwrap();
        assert_eq!(evidence.receipts.len(), 1);
        assert_eq!(evidence.affected_unit_keys, send_effect_unit_keys(&intent.target).unwrap().for_effect(SendEffect::Interaction).iter().map(|key| key.as_str().to_owned()).collect::<Vec<_>>());
    }
}

#[test]
fn ticket_cancellation_waits_for_admitted_id_commit_and_retains_its_receipt() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let before = effects_conversation(&store);
    let owner = effects_owner(&mut store, &intent);
    let mut writer = store.open_native_job_store().unwrap();
    let mut cancellation = store.open_native_job_store().unwrap();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let writer_owner = owner.clone();
    let writing = thread::spawn(move || {
        after_interaction(Box::new(move || { entered_tx.send(()).unwrap(); release_rx.recv().unwrap(); }));
        writer.generation_ensure_history_ids(&writer_owner).unwrap()
    });
    entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let (waiting_tx, waiting_rx) = mpsc::channel();
    let ticket = owner.ticket.clone();
    let cancelling = thread::spawn(move || {
        FINISH_WAITING_FOR_SEGMENT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || waiting_tx.send(()).unwrap())));
        service::cancel_generation(&mut cancellation, &ticket).unwrap()
    });
    waiting_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    release_tx.send(()).unwrap();
    let committed = writing.join().unwrap();
    let cancelled = cancelling.join().unwrap();
    assert_eq!(cancelled.phase, Phase::Cancelled);
    assert_eq!(cancelled.committed_revision, committed.committed_revision);
    assert!(!cancelled.pending_commit);
    assert_eq!(assert_nullish_effect(&before, &effects_conversation(&store)).len(), 4);
    assert_eq!(store.generation_ensure_history_ids(&owner).unwrap(), cancelled);
}

fn frozen_assignments(store: &PersistentStore, ticket: &Ticket) -> Vec<IdAssignment> {
    match store.generation_record(ticket).unwrap().preparation.unwrap().normalization {
        Normalization::Pending { assignments: Some(assignments) } => assignments,
        other => panic!("expected frozen plan: {other:?}"),
    }
}

fn assert_stored_assignments(store: &PersistentStore, assignments: &[IdAssignment]) {
    let saved = effects_conversation(store);
    for assignment in assignments { assert_eq!(saved["message"][assignment.index]["chatId"], assignment.id); }
}

// Preparation commits the interaction effect before the ID commit, so a hook for the ID commit is armed by that commit.
fn after_interaction(hook: Box<dyn FnOnce()>) {
    lww::BEFORE_HELD_COMMIT.with(|slot| *slot.borrow_mut() = Some(Box::new(move || {
        lww::BEFORE_HELD_COMMIT.with(|slot| *slot.borrow_mut() = Some(hook));
    })));
}

fn interrupt_ids_after_intent(store: &mut PersistentStore, owner: &Owner) -> (Attempt, Vec<IdAssignment>) {
    after_interaction(Box::new(|| panic!("synthetic ID segment interruption")));
    assert!(catch_unwind(AssertUnwindSafe(|| store.generation_ensure_history_ids(owner))).is_err());
    let attempt = store.generation_record(&owner.ticket).unwrap().attempt.unwrap();
    assert!(matches!(attempt.kind, AttemptKind::HistoryIds));
    let digest: String = store.device_store().unwrap().connection().query_row(
        "SELECT digest FROM lww_intents WHERE request_id=?1", [&attempt.request_id], |row| row.get(0)).unwrap();
    assert_eq!(digest, attempt.intent_digest);
    (attempt, frozen_assignments(store, &owner.ticket))
}

#[test]
fn history_id_conflict_retains_assignments_and_preserves_later_variables() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let before = effects_conversation(&store);
    let owner = effects_owner(&mut store, &intent);
    let mut concurrent = store.open_native_job_store().unwrap();
    after_interaction(Box::new(move || {
        let revision = concurrent.revision().unwrap();
        crate::persistent_store::commit::incremental_commit(&mut concurrent.connection, revision, |_, _| Ok(()), |_, _, _| Ok(())).unwrap();
    }));
    assert!(matches!(store.generation_ensure_history_ids(&owner), Err(GenerationError::Store(StoreError::RevisionConflict { .. }))));
    let assignments = frozen_assignments(&store, &owner.ticket);
    assert_eq!(effects_conversation(&store), before);
    assert!(!store.generation_status(&owner.ticket).unwrap().pending_commit);
    let variables = json!({"newer":"value","unknown":[1,2]});
    store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
        unit_mutations: Some(vec![lww::UnitMutation::Set {
            key: UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap(), value: variables.clone(),
        }]), ..Default::default() }).unwrap();
    let normalized = store.generation_ensure_history_ids(&owner).unwrap();
    assert_eq!(normalized.phase, Phase::Running);
    assert_stored_assignments(&store, &assignments);
    assert_eq!(effects_conversation(&store)["scriptstate"], variables);
    let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    assert_eq!(snapshot.history.conversation["scriptstate"], variables);
    assert_eq!(snapshot.history.revision, normalized.committed_revision.unwrap());
}

#[test]
fn service_ticket_retry_resumes_a_definite_id_conflict_without_exposing_owner() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let before = effects_conversation(&store);
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let mut concurrent = store.open_native_job_store().unwrap();
    after_interaction(Box::new(move || {
        let revision = concurrent.revision().unwrap();
        crate::persistent_store::commit::incremental_commit(&mut concurrent.connection, revision, |_, _| Ok(()), |_, _, _| Ok(())).unwrap();
    }));
    assert!(matches!(service::prepare_reserved_ollama(&mut store, &ticket), Err(StoreError::RevisionConflict { .. })));
    let assignments = frozen_assignments(&store, &ticket);
    let owner_before = store.generation_record(&ticket).unwrap().owner;
    assert_eq!(effects_conversation(&store), before);
    let PreparedGeneration::Ready { status, .. } = service::prepare_reserved_ollama(&mut store, &ticket).unwrap() else { panic!("retry did not resume") };
    assert_stored_assignments(&store, &assignments);
    assert_eq!(store.generation_record(&ticket).unwrap().owner, owner_before);
    assert!(status.preparation_ready);
    let revision = store.revision().unwrap();
    assert!(matches!(service::prepare_reserved_ollama(&mut store, &ticket).unwrap(), PreparedGeneration::Existing(value) if value == status));
    assert_eq!(store.revision().unwrap(), revision);
    assert_eq!(assert_nullish_effect(&before, &effects_conversation(&store)).len(), 4);
}

#[test]
fn service_ticket_retry_resolves_lost_id_acknowledgement_before_preparing_once() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let path = format!("$.journal.records.\"{}\".attempt", ticket.sequence.0);
    // Fail the real journal write after the library receipt exists, not the preparation implementation.
    store.device_store().unwrap().connection().execute_batch(&format!(
        "CREATE TEMP TRIGGER synthetic_id_ack BEFORE UPDATE ON device_settings
         WHEN OLD.key='native-generation-journal-v1'
          AND json_extract(OLD.value,'{path}.kind')='HistoryIds'
          AND json_type(NEW.value,'{path}')='null'
         BEGIN SELECT RAISE(ABORT,'synthetic lost ID acknowledgement'); END;"
    )).unwrap();
    assert!(service::prepare_reserved_ollama(&mut store, &ticket).is_err());
    let pending = store.generation_status(&ticket).unwrap();
    assert!(pending.pending_commit);
    assert!(!pending.preparation_ready);
    let saved = effects_conversation(&store);
    let issued = store.generation_record(&ticket).unwrap();
    let attempt = issued.attempt.as_ref().unwrap();
    let receipt: (String, i64) = store.connection.query_row(
        "SELECT digest,revision FROM lww_requests WHERE request_id=?1", [&attempt.request_id], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
    assert_eq!(receipt, (attempt.intent_digest.clone(), attempt.expected_revision + 1));
    store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_id_ack;").unwrap();
    let mut retry = store.open_native_job_store().unwrap();
    let PreparedGeneration::Ready { status, .. } = service::prepare_reserved_ollama(&mut retry, &ticket).unwrap() else { panic!("lost acknowledgement was not recovered") };
    assert_eq!(status.committed_revision, Some(receipt.1));
    assert!(!status.pending_commit);
    assert!(status.preparation_ready);
    assert_eq!(retry.generation_record(&ticket).unwrap().owner, issued.owner);
    assert_eq!(effects_conversation(&retry), saved);
    assert_eq!(retry.revision().unwrap(), receipt.1);
    assert!(matches!(service::prepare_reserved_ollama(&mut retry, &ticket).unwrap(), PreparedGeneration::Existing(value) if value == status));
}

#[test]
fn history_id_unknown_outcome_replays_exact_frozen_ids_after_real_restart() {
    const TEST: &str = "history_id_unknown_outcome_replays_exact_frozen_ids_after_real_restart";
    if let Some(root) = restart_root(TEST) {
        let mut store = PersistentStore::open(&root).unwrap();
        let statuses = store.generation_reconcile_orphans().unwrap();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].phase, Phase::Interrupted);
        assert_eq!(statuses[0].checkpoint.0, 0);
        assert!(!statuses[0].preparation_ready);
        assert!(!statuses[0].pending_commit);
        assert!(matches!(service::prepare_reserved_ollama(&mut store, &statuses[0].ticket).unwrap(), PreparedGeneration::Existing(_)));
        return;
    }
    let (directory, mut store, intent) = effects_fixture(json!({}));
    let before = effects_conversation(&store);
    let owner = effects_owner(&mut store, &intent);
    let (attempt, assignments) = interrupt_ids_after_intent(&mut store, &owner);
    assert_eq!(effects_conversation(&store), before);
    drop(store);
    run_in_restarted_process(TEST, directory.path());
    let mut reopened = PersistentStore::open(directory.path()).unwrap();
    assert_stored_assignments(&reopened, &assignments);
    assert_eq!(assert_nullish_effect(&before, &effects_conversation(&reopened)).len(), 4);
    let receipt: (String, i64) = reopened.connection.query_row("SELECT digest,revision FROM lww_requests WHERE request_id=?1", [&attempt.request_id], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
    assert_eq!(receipt, (attempt.intent_digest, attempt.expected_revision + 1));
    let status = reopened.generation_recover(&owner.ticket).unwrap();
    assert_eq!(status.phase, Phase::Interrupted);
    assert_eq!(status.committed_revision, Some(receipt.1));
    assert_eq!(status.checkpoint.0, 0);
}

#[test]
fn history_id_journal_before_intent_retries_the_same_ids_in_the_same_runtime() {
    let (directory, mut store, intent) = effects_fixture(json!({}));
    let before = effects_conversation(&store);
    let owner = effects_owner(&mut store, &intent);
    let (attempt, assignments) = interrupt_ids_after_intent(&mut store, &owner);
    // Recreate the durable cut after journal freeze and before reserve_intent.
    store.device_store().unwrap().connection().execute("DELETE FROM lww_intents WHERE request_id=?1", [&attempt.request_id]).unwrap();
    drop(store);
    let mut reopened = PersistentStore::open(directory.path()).unwrap();
    let recovered = reopened.generation_recover(&owner.ticket).unwrap();
    assert_eq!(recovered.phase, Phase::Running);
    assert!(!recovered.pending_commit);
    assert_eq!(effects_conversation(&reopened), before);
    assert_eq!(frozen_assignments(&reopened, &owner.ticket), assignments);
    reopened.generation_ensure_history_ids(&owner).unwrap();
    assert_stored_assignments(&reopened, &assignments);
}

fn lagging_id_journal(store: &mut PersistentStore, owner: &Owner) -> (Attempt, Vec<IdAssignment>, Status) {
    let captured = Arc::new(Mutex::new(None));
    let during_commit = Arc::clone(&captured);
    let observer = store.open_native_job_store().unwrap();
    let ticket = owner.ticket.clone();
    after_interaction(Box::new(move || {
        *during_commit.lock().unwrap() = Some(observer.generation_record(&ticket).unwrap());
    }));
    let status = store.generation_ensure_history_ids(owner).unwrap();
    let issued = captured.lock().unwrap().take().unwrap();
    let settled = store.generation_record(&owner.ticket).unwrap();
    store.generation_replace_record(&owner.ticket, &settled, &issued).unwrap();
    (issued.attempt.unwrap(), frozen_assignments(store, &owner.ticket), status)
}

#[test]
fn same_runtime_id_receipt_recovery_never_reassigns_or_acknowledges_corrupt_provenance() {
    for corruption in ["none", "digest", "missing"] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let owner = effects_owner(&mut store, &intent);
        let (attempt, assignments, committed) = lagging_id_journal(&mut store, &owner);
        let before = effects_conversation(&store);
        match corruption {
            "digest" => { store.connection.execute("UPDATE lww_requests SET digest=?2 WHERE request_id=?1", params![attempt.request_id, "0".repeat(64)]).unwrap(); }
            "missing" => { store.connection.execute("DELETE FROM lww_requests WHERE request_id=?1", [&attempt.request_id]).unwrap(); }
            _ => {},
        }
        if corruption == "none" {
            assert_eq!(store.generation_recover(&owner.ticket).unwrap(), committed);
            assert_eq!(store.generation_ensure_history_ids(&owner).unwrap(), committed);
            assert_eq!(store.revision().unwrap(), committed.committed_revision.unwrap());
        } else {
            assert_error(store.generation_recover(&owner.ticket), if corruption == "digest" { "receipt-integrity" } else { "receipt-missing" });
            assert!(store.generation_ensure_history_ids(&owner).is_err());
            assert!(store.generation_status(&owner.ticket).unwrap().pending_commit);
        }
        assert_stored_assignments(&store, &assignments);
        assert_eq!(effects_conversation(&store), before);
    }
}

#[test]
fn pending_history_id_proof_settles_stale_after_binding_or_library_replacement_without_adoption() {
    for replacement in [false, true] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let owner = effects_owner(&mut store, &intent);
        let (attempt, _, _) = lagging_id_journal(&mut store, &owner);
        if replacement {
            let stage = store.replace_begin().unwrap();
            store.replace_put_root(&stage.staging_id, &json!({"replacement":true})).unwrap();
            store.replace_put_presets(&stage.staging_id, &[]).unwrap();
            store.replace_commit(&stage.staging_id, Some(store.revision().unwrap())).unwrap();
        } else {
            let selection = super::super::sync_selection::read(&store.connection).unwrap();
            store.lww_switch_target(&lww::Header {
                binding_authority: store.lww_binding_authority().unwrap(), request_id: uuid::Uuid::new_v4().to_string(),
            }, &super::super::sync_selection::BindingSelectionChange {
                expected_epoch: selection.epoch, new_epoch: uuid::Uuid::new_v4().to_string(),
                target: super::super::sync_selection::SyncTarget::None,
                library_id: None, target_id: None, inspection_id: None, initial_publication: false,
            }).unwrap();
        }
        let root = store.read_root(None).unwrap().value;
        let conversation = store.read_conversation("character", "conversation", None).unwrap().map(|value| value.value);
        let revision = store.revision().unwrap();
        // Receipts outlive the switch, so the attempt resolves exactly once and the record ends Stale.
        let recovered = store.generation_recover(&owner.ticket).unwrap();
        assert_eq!(recovered.phase, Phase::Stale);
        assert!(!recovered.pending_commit);
        assert!(!recovered.preparation_ready);
        let record = store.generation_record(&owner.ticket).unwrap();
        assert!(record.attempt.is_none());
        assert!(matches!(record.preparation.unwrap().normalization, Normalization::Settled { receipt: Some((id, _, _)) } if id == attempt.request_id));
        assert!(matches!(service::prepare_reserved_ollama(&mut store, &owner.ticket).unwrap(), PreparedGeneration::Existing(value) if value == recovered));
        assert_eq!(service::cancel_generation(&mut store, &owner.ticket).unwrap(), recovered);
        assert_eq!(store.revision().unwrap(), revision);
        assert_eq!(store.read_root(None).unwrap().value, root);
        assert_eq!(store.read_conversation("character", "conversation", None).unwrap().map(|value| value.value), conversation);
    }
}

#[test]
fn history_ids_join_a_foreign_edit_and_never_a_deleted_chat() {
    for action in ["edit", "aba", "delete"] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let owner = effects_owner(&mut store, &intent);
        let original = effects_conversation(&store)["message"][0].clone();
        if action == "delete" {
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
                conversations: Some(vec![ConversationMutation::Delete { character_id: "character".into(), conversation_id: "conversation".into() }]), ..Default::default() }).unwrap();
        } else {
            let mut changed = original.clone(); changed["data"] = json!("foreign edit");
            for row in std::iter::once(changed).chain((action == "aba").then(|| original.clone())) {
                store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
                    conversations: Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(), conversation_id: "conversation".into(),
                        start: 0, delete_count: 1, messages: vec![row], conversation: None, configured_index: None, patch: None }]), ..Default::default() }).unwrap();
            }
        }
        let before = store.read_conversation("character", "conversation", None).unwrap().map(|value| value.value);
        let revision = store.revision().unwrap();
        let status = store.generation_ensure_history_ids(&owner).unwrap();
        if action == "delete" {
            assert_eq!((status.phase, store.revision().unwrap()), (Phase::Stale, revision));
            assert!(before.is_none() && store.read_conversation("character", "conversation", None).unwrap().is_none());
            continue;
        }
        assert_eq!(status.phase, Phase::Running, "{action}");
        let rows = stored_rows(&store);
        assert_eq!(rows[0]["data"], if action == "edit" { json!("foreign edit") } else { original["data"].clone() });
        assert!(rows[6]["chatId"].as_str().is_some_and(|id| !id.is_empty()), "{action}: a message the request reads has its ID");
        let mut unnamed = rows;
        for (row, before) in unnamed.iter_mut().zip(before.unwrap()["message"].as_array().unwrap()) {
            match before.get("chatId") { Some(id) => row["chatId"] = id.clone(), None => { row.as_object_mut().unwrap().remove("chatId"); } }
            assert_eq!(row, before);
        }
    }
}

#[test]
fn owned_preparation_reads_current_configuration_and_preserves_other_conversations() {
    let mut data = super::preparation_tests::database(&json!({"messages":super::preparation_tests::cases()["effectMessages"]}));
    let mut other = data["characters"][0]["chats"][0].clone();
    other["id"] = json!("other-conversation");
    data["characters"][0]["chats"].as_array_mut().unwrap().push(other);
    let (_directory, mut store, intent) = super::preparation_tests::stored(&data);
    let owner = effects_owner(&mut store, &intent);
    store.generation_ensure_history_ids(&owner).unwrap();
    let normalized = effects_conversation(&store);
    let mut preset = store.read_preset("preset-a", None).unwrap().unwrap().value;
    preset["mainPrompt"] = json!("Current main.");
    store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
        root_mutations: Some(vec![super::super::RootMutation::Set { key: "futureRoot".into(), value: json!({"newer":true}) }]),
        replace_presets: Some(vec![preset]),
        conversations: Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(), conversation_id: "other-conversation".into(),
            start: 0, delete_count: 1, messages: vec![json!({"role":"user","data":"Other edit.","chatId":"other-message"})],
            conversation: None, configured_index: None, patch: None }]), ..Default::default() }).unwrap();
    let other = store.read_conversation("character", "other-conversation", None).unwrap().unwrap().value;
    let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    assert_eq!(snapshot.root["futureRoot"], json!({"newer":true}));
    assert_eq!(snapshot.preset["mainPrompt"], "Current main.");
    assert_eq!(snapshot.history.revision, store.revision().unwrap());
    assert_eq!(snapshot.history.messages, as_read(normalized["message"].as_array().unwrap(), 0));
    let prepared = crate::native_generation::prepare::prepare_ollama(&snapshot).unwrap();
    assert_eq!(prepared.messages[0].content, "Current main.");
    store.generation_mark_prepared(&owner).unwrap();
    store.generation_checkpoint(&owner, &checkpoint(1, "response")).unwrap();
    assert_eq!(store.read_conversation("character", "other-conversation", None).unwrap().unwrap().value, other);
    assert_eq!(store.read_root(None).unwrap().value["futureRoot"], json!({"newer":true}));
}

#[test]
fn pending_history_id_attempt_is_retained_and_settlement_discards_frozen_rows() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let owner = effects_owner(&mut store, &intent);
    let (_, assignments) = interrupt_ids_after_intent(&mut store, &owner);
    let target = Target { expected_revision: store.revision().unwrap(), ..intent.target.clone() };
    for _ in 0..MAX_RESERVED + 3 { store.generation_reserve(target.clone()).unwrap(); }
    assert!(store.generation_status(&owner.ticket).unwrap().pending_commit);
    assert_eq!(frozen_assignments(&store, &owner.ticket), assignments);
    let status = store.generation_recover(&owner.ticket).unwrap();
    assert!(!status.pending_commit);
    let record = store.generation_record(&owner.ticket).unwrap();
    assert!(matches!(record.preparation.unwrap().normalization, Normalization::Settled { receipt: Some(_) }));
    assert_stored_assignments(&store, &assignments);
    let journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
    assert_eq!(journal.records.len(), MAX_RESERVED + 1);
}

#[test]
fn native_snapshot_and_checkpoints_preserve_history_metadata_and_newer_variables() {
    let (_directory, mut store) = fixture();
    let before = conversation(&store);
    let (owner, history) = start(&mut store);
    assert_eq!(history.revision, store.revision().unwrap());
    assert_eq!(history.character["chaId"], "char-b");
    assert_eq!(history.messages, as_read(before["message"].as_array().unwrap(), 0));
    assert_eq!(history.conversation["futureMetadata"], before["futureMetadata"]);
    let first = store.generation_checkpoint(&owner, &checkpoint(1, "first")).unwrap();
    let variables = json!({"same": "newer", "other": 17});
    store.commit(&WorkingSetCommit {
        expected_revision: store.revision().unwrap(),
        unit_mutations: Some(vec![lww::UnitMutation::Set {
            key: UnitKey::new(&["conversation", "char-b", "conv-beta", "scriptstate"]).unwrap(), value: variables.clone(),
        }]), ..Default::default()
    }).unwrap();
    let second = store.generation_checkpoint(&owner, &checkpoint(2, "first second 🦊")).unwrap();
    assert_eq!(second.phase, Phase::Running);
    assert!(second.committed_revision > first.committed_revision);
    let after = conversation(&store);
    assert_eq!(&after["message"].as_array().unwrap()[..3], before["message"].as_array().unwrap());
    assert_eq!(after["futureMetadata"], before["futureMetadata"]);
    assert_eq!(after["scriptstate"], variables);
    assert_eq!(after["message"][3]["chatId"], second.message_id);
    assert_eq!(after["message"][3]["data"], "first second 🦊");
    assert_eq!(store.generation_finish(&owner, false).unwrap().phase, Phase::Completed);
}

#[test]
fn repeat_checkpoint_is_idempotent_and_changed_retry_is_rejected() {
    let (_directory, mut store) = fixture();
    let (owner, _) = start(&mut store);
    let first = store.generation_checkpoint(&owner, &checkpoint(1, "one")).unwrap();
    assert_eq!(store.generation_checkpoint(&owner, &checkpoint(1, "one")).unwrap(), first);
    assert_eq!(store.revision().unwrap(), first.committed_revision.unwrap());
    assert_error(store.generation_checkpoint(&owner, &checkpoint(1, "different")), "checkpoint-integrity");
    let unchanged = store.generation_checkpoint(&owner, &checkpoint(2, "one")).unwrap();
    assert_eq!(unchanged.committed_revision, first.committed_revision);
    assert_eq!(unchanged.checkpoint.0, 2);
    assert_eq!(conversation(&store)["message"].as_array().unwrap().len(), 4);
    assert_error(store.generation_checkpoint(&owner, &checkpoint(4, "gap")), "checkpoint-sequence");
}

#[test]
fn a_late_reply_follows_an_edited_or_restored_message() {
    for restore in [false, true] {
        let (_directory, mut store) = fixture();
        let original = conversation(&store)["message"][0]["data"].as_str().unwrap().to_owned();
        let (owner, _) = start(&mut store);
        edit_message(&mut store, "concurrent");
        if restore { edit_message(&mut store, &original); }
        let before = conversation(&store)["message"].as_array().unwrap().clone();
        let result = store.generation_checkpoint(&owner, &checkpoint(1, "late callback")).unwrap();
        assert_eq!((result.phase, result.checkpoint.0), (Phase::Running, 1));
        let after = conversation(&store)["message"].as_array().unwrap().clone();
        assert_eq!((&after[..before.len()], after.len()), (&before[..], before.len() + 1));
        assert_eq!((&after[before.len()]["chatId"], &after[before.len()]["data"]), (&json!(result.message_id), &json!("late callback")));
    }
}

#[test]
fn history_bytes_include_the_exact_limit_and_one_over_reads_the_newest_rows() {
    let (_directory, mut store, intent) = super::preparation_tests::stored(&super::preparation_tests::database(&json!({
        "messages": [
            {"role":"user","chatId":"row-a","data":"é🦊\n\""},
            {"role":"char","chatId":"row-b","data":"A synthetic reply."},
        ],
    })));
    let before = effects_conversation(&store);
    let messages = before["message"].as_array().unwrap();
    let bytes = stored_bytes(messages);
    let target = &intent.target;
    let readers = store.revision_leases.len();
    let result = store.generation_aux_messages_limited(&target.character_id, &target.conversation_id, target.expected_revision, false, bytes - 1);
    assert!(matches!(&result, Err(GenerationError::Preparation(PreparationError::Invalid(name))) if name == "limit:history"), "{result:?}");
    assert_eq!(store.revision_leases.len(), readers);
    assert_error(store.generation_snapshot_limited(&intent.target, true, bytes - 1), "history-limit");
    let (snapshot, ..) = store.generation_reservation_snapshot(&intent, bytes - 1).unwrap();
    assert_eq!((snapshot.history.offset(), &snapshot.history.messages[..]), (1, &messages[1..]));
    for max_bytes in [bytes, bytes + 1] {
        let rows = store.generation_aux_messages_limited(&target.character_id, &target.conversation_id, target.expected_revision, false, max_bytes).unwrap();
        assert_eq!(&rows, messages);
        assert_eq!(store.revision_leases.len(), readers);
        let (history, _) = store.generation_snapshot_limited(&intent.target, true, max_bytes).unwrap();
        assert_eq!(&history.messages, messages);
        let (snapshot, ..) = store.generation_reservation_snapshot(&intent, max_bytes).unwrap();
        assert_eq!((snapshot.history.window, &snapshot.history.messages), (None, messages));
    }

    let missing = OllamaIntent { effective_preset_id: "missing-preset".into(), ..intent.clone() };
    let result = store.generation_reserve_ollama_limited(&missing, None, bytes);
    assert!(matches!(result, Err(GenerationError::Store(StoreError::Validation { message })) if message == "native-generation:missing-preset"));
    assert!(read_journal(store.device_store().unwrap().connection()).unwrap().is_none());

    let (owner, _) = issued(&mut store, &intent);
    store.generation_checkpoint(&owner, &Checkpoint { sequence: 1, text: "A new reply.".into() }).unwrap();
    let record = store.generation_record(&owner.ticket).unwrap();
    let (snapshot, _) = store.generation_read_history(&intent.target, HistoryRead::AfterReply(&record), bytes).unwrap();
    assert_eq!(&snapshot.messages[..messages.len()], messages);
    assert_eq!(snapshot.messages.last().unwrap()["data"], "A new reply.");
    assert_error(store.generation_read_history(&intent.target, HistoryRead::AfterReply(&record), bytes - 1), "history-limit");
    assert_error(store.generation_snapshot_limited(&intent.target, true, bytes), "history-limit");
    assert!(matches!(store.generation_aux_messages(&target.character_id, &target.conversation_id, target.expected_revision, false),
        Err(GenerationError::Store(StoreError::RevisionConflict { .. }))));
    let rows = store.generation_aux_messages(&target.character_id, &target.conversation_id, store.revision().unwrap(), false).unwrap();
    assert_eq!(rows, snapshot.messages);
    assert_eq!(store.revision_leases.len(), readers);
}

#[test]
fn deleted_conversation_id_cannot_be_recreated_or_adopted_by_old_owner() {
    let (_directory, mut store) = fixture();
    let before = conversation(&store);
    let (owner, _) = start(&mut store);
    store.commit(&WorkingSetCommit {
        expected_revision: store.revision().unwrap(),
        conversations: Some(vec![ConversationMutation::Delete {
            character_id: "char-b".into(), conversation_id: "conv-beta".into(),
        }]), ..Default::default()
    }).unwrap();
    let recreate = store.commit(&WorkingSetCommit {
        expected_revision: store.revision().unwrap(),
        conversations: Some(vec![ConversationMutation::ReplaceRange {
            character_id: "char-b".into(), conversation_id: "conv-beta".into(), start: 0, delete_count: 0,
            messages: before["message"].as_array().unwrap().clone(), conversation: Some(before), configured_index: None, patch: None,
        }]), ..Default::default()
    });
    assert!(matches!(recreate, Err(StoreError::Validation { message }) if message == "retired-record-id"));
    let revision = store.revision().unwrap();
    assert_eq!(store.generation_checkpoint(&owner, &checkpoint(1, "late callback")).unwrap().phase, Phase::Stale);
    assert_eq!(store.revision().unwrap(), revision);
    assert!(store.read_conversation("char-b", "conv-beta", None).unwrap().is_none());
}

#[test]
fn another_conversation_edit_does_not_cancel_or_get_overwritten_by_generation() {
    let (_directory, mut store) = fixture_with_conversations(2);
    let before = conversation(&store);
    let (owner, _) = start(&mut store);
    let mut other = before["message"][0].clone();
    other["data"] = json!("different conversation edit");
    store.commit(&WorkingSetCommit {
        expected_revision: store.revision().unwrap(),
        conversations: Some(vec![ConversationMutation::ReplaceRange {
            character_id: "char-b".into(), conversation_id: "conv-native-1".into(), start: 0, delete_count: 1,
            messages: vec![other.clone()], conversation: None, configured_index: None, patch: None,
        }]), ..Default::default()
    }).unwrap();
    assert_eq!(store.generation_checkpoint(&owner, &checkpoint(1, "owned output")).unwrap().phase, Phase::Running);
    assert_eq!(&conversation(&store)["message"].as_array().unwrap()[..3], before["message"].as_array().unwrap());
    assert_eq!(conversation(&store)["message"][3]["data"], "owned output");
    let other_after = store.read_conversation("char-b", "conv-native-1", None).unwrap().unwrap().value;
    assert_eq!(other_after["message"][0], other);
    assert_eq!(store.generation_finish(&owner, false).unwrap().phase, Phase::Completed);
}

#[test]
fn cancellation_and_wrong_owner_reject_late_callbacks_without_new_writes() {
    let (_directory, mut store) = fixture();
    let (owner, _) = start(&mut store);
    let mut wrong = owner.clone();
    wrong.token = uuid::Uuid::new_v4().to_string();
    assert_error(store.generation_checkpoint(&wrong, &checkpoint(1, "wrong")), "stale-owner");
    let cancelled = store.generation_finish(&owner, true).unwrap();
    assert_eq!(cancelled.phase, Phase::Cancelled);
    assert_error(store.generation_checkpoint(&owner, &checkpoint(1, "late")), "stale-owner");
    assert_eq!(conversation(&store)["message"].as_array().unwrap().len(), 3);
}

#[test]
fn competing_connections_allocate_distinct_tickets_and_only_start_once() {
    let (_directory, mut store) = fixture();
    let barrier = Arc::new(Barrier::new(3));
    let mut workers = Vec::new();
    for _ in 0..2 {
        let mut worker = store.open_native_job_store().unwrap();
        let target = target(&store);
        let barrier = Arc::clone(&barrier);
        workers.push(thread::spawn(move || { barrier.wait(); worker.generation_reserve(target).unwrap() }));
    }
    barrier.wait();
    let tickets: Vec<_> = workers.into_iter().map(|worker| worker.join().unwrap()).collect();
    assert_ne!(tickets[0], tickets[1]);
    assert!(serde_json::to_value(&tickets[0]).unwrap()["sequence"].is_string());
    let barrier = Arc::new(Barrier::new(3));
    let mut workers = Vec::new();
    for _ in 0..2 {
        let mut worker = store.open_native_job_store().unwrap();
        let (ticket, barrier) = (tickets[0].clone(), Arc::clone(&barrier));
        workers.push(thread::spawn(move || { barrier.wait(); worker.generation_start(&ticket).unwrap() }));
    }
    barrier.wait();
    let results: Vec<_> = workers.into_iter().map(|worker| worker.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|result| matches!(result, Start::Started { .. })).count(), 1);
    assert_error(store.generation_start(&tickets[1]), "target-active");
}

#[test]
fn bounded_reservations_and_terminal_records_never_restart_expired_tickets() {
    let (_directory, mut store) = fixture();
    let expired = store.generation_reserve(target(&store)).unwrap();
    for _ in 0..MAX_RESERVED { store.generation_reserve(target(&store)).unwrap(); }
    assert_error(store.generation_start(&expired), "expired-ticket");
    let (active, _) = start(&mut store);
    for _ in 0..MAX_RESERVED + 1 { store.generation_reserve(target(&store)).unwrap(); }
    assert_eq!(store.generation_status(&active.ticket).unwrap().phase, Phase::Running);
    store.generation_finish(&active, false).unwrap();
    for _ in 0..MAX_TERMINAL {
        let (owner, _) = start(&mut store);
        store.generation_finish(&owner, true).unwrap();
    }
    assert_error(store.generation_start(&active.ticket), "expired-ticket");
    let journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
    assert!(journal.records.len() <= MAX_RESERVED + MAX_TERMINAL + MAX_ACTIVE);
    let old_epoch = Ticket { epoch: uuid::Uuid::new_v4().to_string(), sequence: journal.high_water.into() };
    assert_error(store.generation_status(&old_epoch), "expired-ticket");
}

#[test]
fn a_send_that_outlasts_a_full_terminal_history_still_reports_its_end() {
    let (_directory, mut store) = fixture();
    let (slow, _) = start(&mut store);
    for _ in 0..MAX_TERMINAL {
        let later = store.generation_reserve(target(&store)).unwrap();
        store.generation_cancel(&later).unwrap();
    }
    store.generation_finish(&slow, false).unwrap();
    assert_eq!(store.generation_status(&slow.ticket).unwrap().phase, Phase::Completed);
}

#[test]
fn reservation_overflow_is_rejected_without_reusing_a_ticket() {
    let (_directory, mut store) = fixture();
    let ticket = store.generation_reserve(target(&store)).unwrap();
    let mut journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
    journal.high_water = u64::MAX;
    write_journal(store.device_store().unwrap().connection(), &journal).unwrap();
    assert_error(store.generation_reserve(target(&store)), "ticket-overflow");
    assert_eq!(store.generation_status(&ticket).unwrap().phase, Phase::Reserved);
}

#[test]
fn restart_reclaims_all_slots_without_caller_tickets_and_reuses_target() {
    const TEST: &str = "restart_reclaims_all_slots_without_caller_tickets_and_reuses_target";
    if let Some(root) = restart_root(TEST) {
        let mut store = PersistentStore::open(&root).unwrap();
        let before = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
        assert_eq!(before.records.values().filter(|record| record.phase == Phase::Running).count(), MAX_ACTIVE);
        assert!(before.records.values().filter(|record| record.phase == Phase::Running)
            .all(|record| record.session.as_deref() != Some(runtime_session_id())));
        let (owner, _) = start(&mut store);
        let after = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
        assert_eq!(after.records.values().filter(|record| record.phase == Phase::Interrupted).count(), MAX_ACTIVE);
        assert_eq!(after.records.values().filter(|record| record.phase == Phase::Running).count(), 1);
        assert_eq!(owner.session, runtime_session_id());
        store.generation_finish(&owner, true).unwrap();
        return;
    }
    let (directory, mut store) = fixture_with_conversations(MAX_ACTIVE + 1);
    let mut owners = Vec::new();
    for index in 0..MAX_ACTIVE {
        let mut request = target(&store);
        if index > 0 { request.conversation_id = format!("conv-native-{index}"); }
        let ticket = store.generation_reserve(request).unwrap();
        let Start::Started { owner, .. } = store.generation_start(&ticket).unwrap() else { panic!("new operation not started") };
        owners.push(owner);
    }
    let mut extra = target(&store);
    extra.conversation_id = format!("conv-native-{MAX_ACTIVE}");
    let extra = store.generation_reserve(extra).unwrap();
    assert_error(store.generation_start(&extra), "active-limit");
    let mut peer = store.open_native_job_store().unwrap();
    assert!(peer.generation_reconcile_orphans().unwrap().is_empty());
    for owner in &owners {
        assert_eq!(owner.session, runtime_session_id());
        assert_eq!(peer.generation_recover(&owner.ticket).unwrap().phase, Phase::Running);
    }
    drop(peer);
    drop(store);
    run_in_restarted_process(TEST, directory.path());
    let mut reopened = PersistentStore::open(directory.path()).unwrap();
    for owner in owners {
        assert_eq!(reopened.generation_status(&owner.ticket).unwrap().phase, Phase::Interrupted);
        assert!(matches!(reopened.generation_start(&owner.ticket).unwrap(), Start::Existing(Status { phase: Phase::Interrupted, .. })));
        assert_error(reopened.generation_checkpoint(&owner, &checkpoint(1, "old callback")), "stale-owner");
    }
}

fn interrupt_after_reservation(store: &mut PersistentStore, owner: &Owner) -> Attempt {
    lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("synthetic process interruption"))));
    assert!(catch_unwind(AssertUnwindSafe(|| store.generation_checkpoint(owner, &checkpoint(1, "recovered native text")))).is_err());
    let attempt = store.generation_record(&owner.ticket).unwrap().attempt.unwrap();
    let digest: String = store.device_store().unwrap().connection().query_row(
        "SELECT digest FROM lww_intents WHERE request_id=?1", [&attempt.request_id], |row| row.get(0)).unwrap();
    assert_eq!(attempt.intent_digest, digest);
    attempt
}

#[test]
fn frozen_intent_replays_at_store_open_and_receipt_recovers_exactly_one_output() {
    const TEST: &str = "frozen_intent_replays_at_store_open_and_receipt_recovers_exactly_one_output";
    if let Some(root) = restart_root(TEST) {
        let mut store = PersistentStore::open(&root).unwrap();
        let recovered = store.generation_reconcile_orphans().unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].phase, Phase::Interrupted);
        assert_eq!(recovered[0].checkpoint.0, 1);
        assert!(!recovered[0].pending_commit);
        return;
    }
    let (directory, mut store) = fixture();
    let (owner, _) = start(&mut store);
    let attempt = interrupt_after_reservation(&mut store, &owner);
    drop(store);
    run_in_restarted_process(TEST, directory.path());
    let mut reopened = PersistentStore::open(directory.path()).unwrap();
    let receipt: (String, i64) = reopened.connection.query_row(
        "SELECT digest,revision FROM lww_requests WHERE request_id=?1", [&attempt.request_id], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
    assert_eq!(receipt.0, attempt.intent_digest);
    let result = reopened.generation_recover(&owner.ticket).unwrap();
    assert_eq!(result.phase, Phase::Interrupted);
    assert_eq!(result.committed_revision, Some(receipt.1));
    assert!(!result.pending_commit);
    assert_eq!(conversation(&reopened)["message"][3]["data"], "recovered native text");
    assert_eq!(conversation(&reopened)["message"].as_array().unwrap().len(), 4);
    assert_eq!(reopened.generation_recover(&owner.ticket).unwrap(), result);
}

#[test]
fn same_runtime_resolution_before_lww_reservation_preserves_owner_without_output() {
    let (directory, mut store) = fixture();
    let (owner, _) = start(&mut store);
    let attempt = interrupt_after_reservation(&mut store, &owner);
    // This is the durable state before reserve_intent begins its device transaction.
    store.device_store().unwrap().connection().execute("DELETE FROM lww_intents WHERE request_id=?1", [&attempt.request_id]).unwrap();
    drop(store);
    let mut reopened = PersistentStore::open(directory.path()).unwrap();
    let result = reopened.generation_recover(&owner.ticket).unwrap();
    assert_eq!(result.phase, Phase::Running);
    assert_eq!(result.committed_revision, None);
    assert_eq!(conversation(&reopened)["message"].as_array().unwrap().len(), 3);
}

fn checkpoint_with_lagging_journal(store: &mut PersistentStore, owner: &Owner) -> Status {
    checkpoint_with_lagging_journal_and_info(store, owner, &checkpoint(1, "committed"), None)
}

fn checkpoint_with_lagging_journal_and_info(store: &mut PersistentStore, owner: &Owner, checkpoint: &Checkpoint,
    info: Option<&OutputInfo>) -> Status {
    with_lagging_journal(store, owner, |store| store.generation_checkpoint_with(owner, checkpoint, info).unwrap())
}

fn with_lagging_journal<T>(store: &mut PersistentStore, owner: &Owner, commit: impl FnOnce(&mut PersistentStore) -> T) -> T {
    let captured = Arc::new(Mutex::new(None));
    let captured_at_commit = Arc::clone(&captured);
    let observer = store.open_native_job_store().unwrap();
    let ticket = owner.ticket.clone();
    lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
        *captured_at_commit.lock().unwrap() = Some(observer.generation_record(&ticket).unwrap());
    })));
    let committed = commit(store);
    let issued = captured.lock().unwrap().take().unwrap();
    let settled = store.generation_record(&owner.ticket).unwrap();
    store.generation_replace_record(&owner.ticket, &settled, &issued).unwrap();
    committed
}

#[test]
fn same_runtime_recovery_settles_a_lost_acknowledgment_before_reporting_running() {
    let (_directory, mut store) = fixture();
    let (owner, _) = start(&mut store);
    let committed = checkpoint_with_lagging_journal(&mut store, &owner);
    assert!(store.generation_status(&owner.ticket).unwrap().pending_commit);
    let mut peer = store.open_native_job_store().unwrap();
    let recovered = peer.generation_recover(&owner.ticket).unwrap();
    assert_eq!(recovered.phase, Phase::Running);
    assert_eq!(recovered.committed_revision, committed.committed_revision);
    assert_eq!(recovered.checkpoint.0, 1);
    assert!(!recovered.pending_commit);
    assert_eq!(peer.generation_recover(&owner.ticket).unwrap(), recovered);
    assert_eq!(peer.revision().unwrap(), committed.committed_revision.unwrap());
    assert_eq!(peer.generation_checkpoint(&owner, &checkpoint(2, "continued")).unwrap().phase, Phase::Running);
    assert_eq!(conversation(&peer)["message"].as_array().unwrap().len(), 4);
    assert_eq!(conversation(&peer)["message"][3]["data"], "continued");
}

#[test]
fn a_committed_receipt_settles_a_lagging_journal_after_a_later_writer() {
    let (directory, mut store) = fixture();
    let (owner, _) = start(&mut store);
    let committed = checkpoint_with_lagging_journal(&mut store, &owner);
    edit_message(&mut store, "later writer");
    drop(store);
    let mut reopened = PersistentStore::open(directory.path()).unwrap();
    let recovered = reopened.generation_recover(&owner.ticket).unwrap();
    assert_eq!(recovered.committed_revision, committed.committed_revision);
    assert_eq!((recovered.phase, recovered.checkpoint.0, recovered.pending_commit), (Phase::Running, 1, false));
    assert_eq!(reopened.generation_finish(&owner, false).unwrap().phase, Phase::Completed);
    assert_eq!(conversation(&reopened)["message"][0]["data"], "later writer");
    assert_eq!(conversation(&reopened)["message"][3]["data"], "committed");
}

#[test]
fn corrupted_receipt_never_acknowledges_or_reissues_the_checkpoint() {
    let (_directory, mut store) = fixture();
    let (owner, _) = start(&mut store);
    let attempt = interrupt_after_reservation(&mut store, &owner);
    store.lww_recover_intents().unwrap();
    store.connection.execute("UPDATE lww_requests SET digest=?2 WHERE request_id=?1", params![attempt.request_id, "0".repeat(64)]).unwrap();
    assert_error(store.generation_recover(&owner.ticket), "receipt-integrity");
    assert!(store.generation_status(&owner.ticket).unwrap().pending_commit);
    assert_eq!(conversation(&store)["message"].as_array().unwrap().len(), 4);
}

// Each held commit takes one library transaction that finishes after the snapshot and before the segment's CAS.
fn conflict_held_commits(mut concurrent: PersistentStore, count: usize) {
    if count == 0 { return; }
    lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
        let revision = concurrent.revision().unwrap();
        crate::persistent_store::commit::incremental_commit(&mut concurrent.connection, revision, |_, _| Ok(()), |_, _, _| Ok(())).unwrap();
        conflict_held_commits(concurrent, count - 1);
    })));
}

#[test]
fn definite_revision_conflict_retries_with_a_new_frozen_request_within_a_bound() {
    for conflicts in [MAX_REVISION_RETRIES, MAX_REVISION_RETRIES + 1] {
        let (_directory, mut store) = fixture();
        let (owner, _) = start(&mut store);
        conflict_held_commits(store.open_native_job_store().unwrap(), conflicts);
        let result = store.generation_checkpoint(&owner, &checkpoint(1, "retry"));
        lww::BEFORE_HELD_COMMIT.with(|hook| hook.borrow_mut().take());
        let status = if conflicts > MAX_REVISION_RETRIES {
            assert!(matches!(result, Err(StoreError::RevisionConflict { .. })));
            let pending = store.generation_status(&owner.ticket).unwrap();
            assert!(!pending.pending_commit);
            assert_eq!((pending.phase, pending.checkpoint.0, conversation(&store)["message"].as_array().unwrap().len()), (Phase::Running, 0, 3));
            store.generation_checkpoint(&owner, &checkpoint(1, "retry")).unwrap()
        } else { result.unwrap() };
        assert_eq!((status.phase, status.checkpoint.0, status.pending_commit), (Phase::Running, 1, false));
        assert_eq!(status.committed_revision, Some(store.revision().unwrap()));
        assert_eq!(conversation(&store)["message"].as_array().unwrap().len(), 4);
        assert_eq!(conversation(&store)["message"][3]["data"], "retry");
    }
}

#[test]
fn cancellation_acknowledges_the_in_flight_commit_before_stopping_later_segments() {
    let (_directory, store) = fixture();
    let mut generation = store.open_native_job_store().unwrap();
    let (owner, _) = start(&mut generation);
    let mut cancellation = store.open_native_job_store().unwrap();
    let (issued_tx, issued_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let writer_owner = owner.clone();
    let writing = thread::spawn(move || {
        lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
            issued_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        })));
        generation.generation_checkpoint(&writer_owner, &checkpoint(1, "issued before cancellation")).unwrap()
    });
    issued_rx.recv().unwrap();
    let cancel_owner = owner.clone();
    let (waiting_tx, waiting_rx) = mpsc::channel();
    let cancelling = thread::spawn(move || {
        FINISH_WAITING_FOR_SEGMENT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || waiting_tx.send(()).unwrap())));
        cancellation.generation_finish(&cancel_owner, true).unwrap()
    });
    waiting_rx.recv_timeout(Duration::from_secs(10)).expect("cancellation did not encounter the issued segment");
    release_tx.send(()).unwrap();
    let committed = writing.join().unwrap();
    let cancelled = cancelling.join().unwrap();
    assert_eq!(cancelled.phase, Phase::Cancelled);
    assert_eq!(cancelled.committed_revision, committed.committed_revision);
    assert!(!cancelled.pending_commit);
    let mut observer = store.open_native_job_store().unwrap();
    assert_error(observer.generation_checkpoint(&owner, &checkpoint(2, "late")), "stale-owner");
    assert_eq!(conversation(&observer)["message"][3]["data"], "issued before cancellation");
}

#[test]
fn replacement_preserves_receipts_and_invalidates_generation_ownership() {
    let (_directory, mut store) = fixture();
    let (owner, _) = start(&mut store);
    let committed = store.generation_checkpoint(&owner, &checkpoint(1, "old library")).unwrap();
    let receipts: i64 = store.connection.query_row("SELECT count(*) FROM lww_requests", [], |row| row.get(0)).unwrap();
    let stage = store.replace_begin().unwrap();
    store.replace_put_root(&stage.staging_id, &json!({})).unwrap();
    store.replace_put_presets(&stage.staging_id, &[]).unwrap();
    store.replace_commit(&stage.staging_id, Some(store.revision().unwrap())).unwrap();
    let after: i64 = store.connection.query_row("SELECT count(*) FROM lww_requests", [], |row| row.get(0)).unwrap();
    assert!(after > receipts);
    assert!(store.revision().unwrap() > committed.committed_revision.unwrap());
    assert_eq!(store.generation_checkpoint(&owner, &checkpoint(2, "wrong library")).unwrap().phase, Phase::Stale);
}

#[test]
fn snapshot_restore_keeps_receipts_but_does_not_revive_output_ownership() {
    let (_directory, mut store) = fixture();
    let snapshot = store.snapshot_create("synthetic-native-generation").unwrap();
    let (owner, _) = start(&mut store);
    let committed = store.generation_checkpoint(&owner, &checkpoint(1, "after snapshot")).unwrap();
    let receipts: i64 = store.connection.query_row("SELECT count(*) FROM lww_requests", [], |row| row.get(0)).unwrap();
    let stage = store.snapshot_restore_stage(&snapshot.id, &uuid::Uuid::new_v4().to_string()).unwrap();
    let restored = store.snapshot_restore_activate(&stage.staging_id, store.revision().unwrap(), store.lww_binding_authority().unwrap()).unwrap();
    assert!(restored.revision > committed.committed_revision.unwrap());
    let after: i64 = store.connection.query_row("SELECT count(*) FROM lww_requests", [], |row| row.get(0)).unwrap();
    assert!(after > receipts);
    assert_eq!(store.generation_finish(&owner, false).unwrap().phase, Phase::Stale);
    assert_eq!(conversation(&store)["message"].as_array().unwrap().len(), 3);
}

#[test]
fn reservation_uses_stored_reroll_and_declines_empty_continuation_without_mutation() {
    let recovery = json!({ "attemptId": "synthetic-reroll", "phase": "prepared", "startIndex": 1,
        "anchorId": "synthetic-user", "original": [{"role":"char","data":"Original.","chatId":"original"}], "responseCount": 1, "outputs": {} });
    let mut generating = recovery.clone();
    generating["phase"] = json!("generating");
    let mut malformed = generating.clone();
    malformed["responseCount"] = json!(0);
    let continuing = SendMode::Continue { used_continue_tokens: 0 };
    // A Send or Continue leaves a prepared or malformed record alone. A Send pins a generating one, streamed or buffered.
    for (patch, mode, attempt, streaming) in [
        (json!({ "conversation": { "rerollRecovery": recovery } }), SendMode::Ordinary, None, false),
        (json!({ "conversation": { "rerollRecovery": malformed } }), SendMode::Ordinary, None, false),
        (json!({ "conversation": { "rerollRecovery": recovery } }), continuing, None, false),
        (json!({ "conversation": { "rerollRecovery": malformed } }), continuing, None, false),
        (json!({ "root": { "useStreaming": true }, "conversation": { "rerollRecovery": recovery } }), SendMode::Ordinary, None, true),
        (json!({ "root": { "useStreaming": true }, "conversation": { "rerollRecovery": generating } }),
            SendMode::Ordinary, Some("synthetic-reroll"), true),
        (json!({ "root": { "useStreaming": true }, "preset": { "aiModel": "gpt-5-mini" },
            "conversation": { "rerollRecovery": generating } }), SendMode::Ordinary, Some("synthetic-reroll"), true),
    ] {
        let (_directory, mut store, mut intent) = super::preparation_tests::stored(&super::preparation_tests::database(&patch));
        intent.mode = mode;
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
        let preparation = store.generation_record(&ticket).unwrap().preparation.unwrap();
        assert_eq!((preparation.reroll_attempt.as_deref(), preparation.streaming), (attempt, streaming), "{patch}");
        assert_eq!(preparation.untracked_reroll.is_some(), attempt.is_none(), "{patch}");
    }
    let database = super::preparation_tests::database(&json!({ "messages": [], "preset": { "mainPrompt": "{{screenheight}}" } }));
    let (_directory, mut store, mut intent) = super::preparation_tests::stored(&database);
    intent.mode = continuing;
    let revision = store.revision().unwrap();
    let before = effects_conversation(&store);
    let reserved = store.generation_reserve(intent.target.clone()).unwrap();
    let journal = journal_body(&store);
    let result = service::reserve_ollama(&mut store, &intent);
    assert!(matches!(result, Err(GenerationError::Preparation(PreparationError::Invalid(ref field)))
        if field == "continue-empty-conversation"), "{result:?}");
    assert_eq!(journal_body(&store), journal);
    assert_eq!(store.generation_status(&reserved).unwrap().phase, Phase::Reserved);
    assert_eq!(store.revision().unwrap(), revision);
    assert_eq!(effects_conversation(&store), before);

    // The recovery unit can change between manual Continue admission and dispatch without moving the tail.
    let database = super::preparation_tests::database(&json!({"messages":[
        {"role":"user","data":"Question.","chatId":"synthetic-user"}, recovery["original"][0]
    ]}));
    let (_directory, mut store, mut intent) = super::preparation_tests::stored(&database);
    intent.mode = SendMode::Continue { used_continue_tokens: 0 };
    let (owner, lifecycle) = ready_owned(&mut store, &intent);
    store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
        unit_mutations: Some(vec![lww::UnitMutation::Set {
            key: UnitKey::new(&["conversation", "character", "conversation", "rerollRecovery"]).unwrap(), value: recovery,
        }]), ..Default::default() }).unwrap();
    assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(),
        DispatchClaim::Refused(Status { phase: Phase::Stale, .. })));
}

#[test]
fn an_untracked_reroll_record_must_stay_as_admitted_until_dispatch() {
    let record = |phase: &str| json!({ "attemptId": "synthetic-reroll", "phase": phase, "startIndex": 1, "anchorId": "synthetic-user",
        "original": [{"role":"char","data":"Original.","chatId":"original"}], "responseCount": 1, "outputs": {} });
    // An older build ignores the pin and drops it when it writes the journal again.
    let forget = |store: &PersistentStore| {
        let mut body: Value = serde_json::from_str(&journal_body(store).unwrap()).unwrap();
        let records = body["journal"]["records"].as_object_mut().unwrap();
        for record in records.values_mut() {
            let preparation = record["preparation"].as_object_mut().unwrap();
            assert!(preparation.remove("untracked_reroll").is_some());
            preparation.insert("synthetic_newer_field".into(), json!(true));
        }
        write_body(store, &body.to_string());
    };
    for (phase, change, issued) in [
        ("prepared", None, true), ("synthetic-unknown", None, true),
        ("prepared", Some(record("generating")), false), ("synthetic-unknown", Some(record("synthetic-other")), false),
        ("prepared", Some(Value::Null), false),
    ] {
        let (_directory, mut store, mut intent) = super::preparation_tests::stored(
            &super::preparation_tests::database(&json!({ "conversation": { "rerollRecovery": record(phase) } })));
        intent.mode = SendMode::Continue { used_continue_tokens: 0 };
        let (owner, lifecycle) = ready_owned(&mut store, &intent);
        let older = change.as_ref().is_some_and(Value::is_null);
        if older { forget(&store); } else if let Some(value) = change {
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![lww::UnitMutation::Set {
                key: UnitKey::new(&["conversation", "character", "conversation", "rerollRecovery"]).unwrap(), value,
            }]), ..Default::default() }).unwrap();
        }
        let before = effects_conversation(&store);
        let claim = store.generation_claim_dispatch(&owner, &lifecycle).unwrap();
        assert_eq!(matches!(claim, DispatchClaim::Issued { .. }), issued, "{phase}: {claim:?}");
        if !issued { assert!(matches!(claim, DispatchClaim::Refused(Status { phase: Phase::Stale, .. })), "{phase}: {claim:?}"); }
        assert_eq!(effects_conversation(&store), before, "{phase}");
    }
}

// TypeScript tracks a reroll output only while its record is generating.
#[test]
fn a_send_over_a_prepared_or_malformed_reroll_record_commits_without_tracking_the_reply() {
    let recovery = json!({ "attemptId": "synthetic-reroll", "phase": "prepared", "startIndex": 1,
        "anchorId": "synthetic-user", "original": [{"role":"char","data":"Original."}], "responseCount": 1, "outputs": {} });
    for recovery in [recovery, json!({ "phase": "generating" }), json!([]), json!("synthetic")] { untracked_send_commits(recovery); }
}

fn untracked_send_commits(recovery: Value) {
    let database = super::preparation_tests::database(&json!({ "conversation": { "rerollRecovery": recovery } }));
    let (directory, mut store, intent) = super::preparation_tests::stored(&database);
    let (owner, _) = issued(&mut store, &intent);
    let status = store.generation_status(&owner.ticket).unwrap();
    let before = effects_conversation(&store)["message"].as_array().unwrap().clone();
    let info = OutputInfo { model: "Synthetic model".into(), input_tokens: 3.into(), output_tokens: 2.into(),
        max_context: 200.into(), stage3: 0, stage4_started: None, prompt_info: None, tool_calls: Vec::new(), finish: Vec::new(), token_breakdown: None, empty: false };
    let output = checkpoint(1, "Synthetic reply.");
    assert_eq!(store.generation_output_commit(&owner, &output, &PreparedVariablePlan::default(), &info).unwrap().checkpoint.0, 1);
    assert_eq!(store.generation_settle_owned(&owner, normal(1, &output.text)).unwrap().phase, Phase::Completed);
    drop(store);
    let reopened = PersistentStore::open(directory.path()).unwrap();
    let saved = effects_conversation(&reopened);
    let rows = saved["message"].as_array().unwrap();
    assert_eq!(&rows[..before.len()], before.as_slice());
    assert_eq!(rows.len(), before.len() + 1);
    assert_eq!((rows[before.len()]["chatId"].as_str(), rows[before.len()]["data"].as_str()),
        (Some(status.message_id.as_str()), Some("Synthetic reply.")));
    assert_eq!(saved["rerollRecovery"], recovery);
    let evidence = reopened.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
    assert!(!evidence.affected_unit_keys.iter().any(|key| key == r#"["conversation","character","conversation","rerollRecovery"]"#));
}

#[test]
fn buffered_reroll_commits_the_exact_reply_and_protects_the_attempt_across_a_revision_race() {
    use crate::native_generation::inputs::HistoryWindowRequest;
    let recovery = json!({ "attemptId": "synthetic-reroll", "phase": "generating", "startIndex": 3,
        "anchorId": "anchor", "original": [{"role":"char","data":"Original.","chatId":"original","future":{"z":1,"a":false}}],
        "responseCount": 1, "outputs": {}, "followingIds": ["independent"] });
    let messages = json!([
        {"role":"user","data":"Earlier.","chatId":"earlier","future":{"z":1,"a":false}},
        {"role":"user","data":"Reset.","disabled":"allBefore","chatId":"reset"},
        {"role":"user","data":"Question.","chatId":"anchor"}
    ]);
    let info = OutputInfo { model: "Synthetic model".into(), input_tokens: 3.into(), output_tokens: 2.into(),
        max_context: 200.into(), stage3: 0, stage4_started: None, prompt_info: None, tool_calls: Vec::new(), finish: Vec::new(), token_breakdown: None, empty: false };
    let output = checkpoint(1, "Final candidate.");
    for (model, windowed, replaced) in [
        ("ollama-hosted", false, false), ("ollama-hosted", true, false), ("ollama-hosted", true, true),
        ("gpt-5-mini", false, false), ("gpt-5-mini-response-api", false, false), ("gemini-2.5-flash", false, false),
        ("openrouter", true, false), ("nanogpt", false, false), ("deepseek-chat", false, false),
    ] {
        let database = super::preparation_tests::database(&json!({
            "root": {"useStreaming":false, "google":{"accessToken":"synthetic"}, "nanogptRequestModel":"synthetic/model"},
            "preset": {"aiModel":model, "openrouterRequestModel":"openrouter/auto"},
            "conversation":{"rerollRecovery":recovery},"messages":messages
        }));
        let (directory, mut store, mut intent) = super::preparation_tests::stored(&database);
        if windowed { intent.history_window = Some(HistoryWindowRequest { multiplier: 1.0 }); }
        let (owner, _) = issued(&mut store, &intent);
        let status = store.generation_status(&owner.ticket).unwrap();
        let current = store.generation_owned_response_snapshot(&owner).unwrap().unwrap().0;
        assert_eq!(current.history.offset(), usize::from(windowed));
        let revision = store.revision().unwrap();
        let receipts = receipt_count(&store);
        let original_bytes = raw_window_prefix(&store, &intent.target, 3);
        let mut other_attempt = recovery.clone();
        other_attempt["attemptId"] = json!("other-reroll");
        if replaced {
            let mut concurrent = store.open_native_job_store().unwrap();
            let value = other_attempt.clone();
            BEFORE_CHECKPOINT_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
                concurrent.commit(&WorkingSetCommit { expected_revision: concurrent.revision().unwrap(),
                    unit_mutations: Some(vec![lww::UnitMutation::Set {
                        key: UnitKey::new(&["conversation", "character", "conversation", "rerollRecovery"]).unwrap(), value,
                    }]), ..Default::default() }).unwrap();
            })));
        }
        let plan = PreparedVariablePlan::default();
        let committed = store.generation_output_commit(&owner, &output, &plan, &info).unwrap();
        if replaced {
            assert_eq!(committed.phase, Phase::Stale);
            assert_eq!(committed.checkpoint.0, 0);
            assert!(execution(&store, &owner.ticket).output_receipt.is_none());
        } else {
            assert_eq!(committed.checkpoint.0, 1);
            assert_eq!(store.generation_output_commit(&owner, &output, &plan, &info).unwrap(), committed);
            assert_eq!(store.generation_settle_owned(&owner, normal(1, &output.text)).unwrap().phase, Phase::Completed);
        }
        assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + 1, receipts + 1));
        drop(store);
        let reopened = PersistentStore::open(directory.path()).unwrap();
        let saved = effects_conversation(&reopened);
        let rows = saved["message"].as_array().unwrap();
        assert_eq!(&rows[..3], messages.as_array().unwrap().as_slice());
        assert_eq!(raw_window_prefix(&reopened, &intent.target, 3), original_bytes);
        let evidence = reopened.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
        let recovery_key = r#"["conversation","character","conversation","rerollRecovery"]"#;
        if replaced {
            assert_eq!(rows.len(), 3);
            assert_eq!(saved["rerollRecovery"], other_attempt);
            assert!(!evidence.affected_unit_keys.iter().any(|key| key == recovery_key));
        } else {
            let mut expected = recovery.clone();
            expected["firstOutput"] = json!({"id":status.message_id,"offset":0});
            expected["outputs"][&status.message_id] = rows[3].clone();
            assert_eq!(rows.len(), 4);
            assert_eq!(rows[3]["generationInfo"]["generationId"], status.message_id);
            assert_eq!(saved["rerollRecovery"], expected);
            assert_eq!(serde_json::to_string(&saved["rerollRecovery"]["outputs"][&status.message_id]).unwrap(),
                serde_json::to_string(&rows[3]).unwrap());
            let receipt = execution(&reopened, &owner.ticket).output_receipt.unwrap();
            assert_eq!(receipt.receipt_revision, revision + 1);
            assert!(evidence.affected_unit_keys.iter().any(|key| key == recovery_key));
        }
    }
}

fn issued_reroll(store: &mut PersistentStore, intent: &OllamaIntent) -> Owner {
    let ticket = service::reserve_ollama(store, intent).unwrap();
    store.generation_bind_reroll(&ticket, "page").unwrap();
    let (owner, lifecycle) = ready_owned_ticket(store, &ticket);
    assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }));
    owner
}

fn completed_reroll(follow_up: Option<FollowUp>) -> (tempfile::TempDir, PersistentStore, Owner, Vec<OllamaIntent>) {
    let (directory, mut store, mut intents) = owned_fixture_with(2, &json!({
        "root":{"useStreaming":false,"autoContinueMinTokens":100},
        "messages":[{"role":"user","chatId":"anchor","data":"Question."},
            {"role":"user","chatId":"independent","data":"Later."}],
        "conversation":{"rerollRecovery":{
            "phase":"generating","attemptId":"synthetic-reroll","startIndex":1,"anchorId":"anchor",
            "original":[{"role":"char","data":"Original.","chatId":"original"},
                {"role":"user","isComment":true,"chatId":"note","data":"Keep."}],
            "responseCount":1,"outputs":{},"followingIds":["independent"]
        }}
    }));
    let owner = issued_reroll(&mut store, &intents[0]);
    let output = checkpoint(1, "First.");
    store.generation_output_commit(&owner, &output, &PreparedVariablePlan::default(), &partial_output("").info).unwrap();
    let status = store.generation_settle_owned(&owner, TerminalDecision::Normal {
        sequence: 1, output_hash: text_hash(&output.text), follow_up, resend_chat: false,
    }).unwrap();
    assert_eq!(status.phase, Phase::Completed);
    assert!(!status.pending_commit);
    for intent in &mut intents { intent.target.expected_revision = store.revision().unwrap(); }
    (directory, store, owner, intents)
}

#[test]
fn reroll_projection_survives_a_lost_acknowledgement_and_preserves_independent_edits() {
    let (directory, mut store, owner, intents) = completed_reroll(None);
    let ticket = &owner.ticket;
    assert!(store.generation_active().unwrap().iter().any(|entry| &entry.ticket == ticket));
    assert_eq!(store.generation_finish_reroll(ticket, RerollAction::Recover, "page").unwrap(), RerollDisposition::Pending);
    assert!(matches!(store.generation_reserve_ollama(&intents[0], None),
        Err(GenerationError::Store(StoreError::Validation { ref message })) if message == "native-generation:target-active"));
    let other = service::reserve_ollama(&mut store, &intents[1]).unwrap();
    store.generation_cancel(&other).unwrap();
    // Expiring ordinary terminal tickets must not discard a paid reply still awaiting presentation.
    for _ in 0..MAX_TERMINAL {
        let later = store.generation_reserve(intents[1].target.clone()).unwrap();
        store.generation_cancel(&later).unwrap();
    }
    assert_error(store.generation_status(&other), "expired-ticket");
    let receipt = execution(&store, ticket).output_receipt.unwrap();
    let before = effects_conversation(&store);
    let mut following = before["message"][1].clone();
    following["data"] = json!("Edited while presenting.");
    edit_effect_history(&mut store, 1, 1, vec![following.clone()]);
    let suffix = json!({"role":"user","chatId":"later","data":"Added after the reply."});
    edit_effect_history(&mut store, 3, 0, vec![suffix.clone()]);
    let revision = store.revision().unwrap();
    let receipts = receipt_count(&store);
    let proof = with_lagging_journal(&mut store, &owner, |store|
        store.generation_finish_reroll(ticket, RerollAction::Commit, "page").unwrap());
    assert!(matches!(&proof, RerollDisposition::Projected(effect) if effect.revision == revision + 1));
    assert_eq!(receipt_count(&store), receipts + 1);
    drop(store);
    let mut store = PersistentStore::open(directory.path()).unwrap();
    // The start forgets the receipts of the two edits and keeps the ones the record names.
    for _ in 0..2 {
        assert_eq!(store.generation_finish_reroll(ticket, RerollAction::Recover, "replacement").unwrap(), proof);
        assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + 1, receipts - 1));
    }
    assert_eq!(execution(&store, ticket).output_receipt.unwrap(), receipt);
    assert!(store.generation_active().unwrap().is_empty());
    let after = effects_conversation(&store);
    assert!(after.get("rerollRecovery").is_none());
    let original = &before["rerollRecovery"]["original"];
    let mut selected = before["message"][2].clone();
    selected["chatId"] = json!("original");
    let variants = &after["message"][1]["responseVariants"];
    let choices = variants["candidates"].as_array().unwrap();
    assert_eq!(choices.len(), 2);
    assert_eq!(variants["groupId"], "original");
    assert_eq!(variants["selectedId"], choices[1]["id"]);
    assert_eq!(choices[0]["messages"], json!([original[0]]));
    assert_eq!(choices[1]["messages"], json!([before["message"][2]]));
    selected["responseVariants"] = variants.clone();
    assert_eq!(after["message"], json!([before["message"][0], selected, original[1], following, suffix]));
}

#[test]
fn reroll_recovery_cannot_reclaim_a_release_or_change_another_binding_or_attempt() {
    for change in ["release", "binding", "attempt"] {
        let (directory, mut store, owner, _) = completed_reroll(None);
        let ticket = &owner.ticket;
        match change {
            "release" => assert_eq!(store.generation_finish_reroll(ticket, RerollAction::Release, "page").unwrap(), RerollDisposition::Released),
            "binding" => switch_binding(&mut store),
            _ => {
                let mut value = effects_conversation(&store)["rerollRecovery"].clone();
                value["attemptId"] = json!("other-reroll");
                store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
                    unit_mutations: Some(vec![UnitMutation::Set {
                        key: UnitKey::new(&["conversation", "character", "conversation", "rerollRecovery"]).unwrap(), value,
                    }]), ..Default::default() }).unwrap();
            }
        }
        let before = effects_conversation(&store);
        let revision = store.revision().unwrap();
        drop(store);
        let mut store = PersistentStore::open(directory.path()).unwrap();
        assert_eq!(store.generation_finish_reroll(ticket, RerollAction::Recover, "replacement").unwrap(), RerollDisposition::Released, "{change}");
        assert_eq!((store.revision().unwrap(), effects_conversation(&store)), (revision, before), "{change}");
        assert!(store.generation_active().unwrap().is_empty(), "{change}");
    }
}

#[test]
fn reroll_recovery_keeps_the_original_and_paid_reply_after_conflicting_edits() {
    for edit in ["insert", "metadata"] {
        let (directory, mut store, owner, _) = completed_reroll(None);
        let ticket = &owner.ticket;
        let id = store.generation_status(ticket).unwrap().message_id;
        if edit == "insert" {
            edit_effect_history(&mut store, 2, 0, vec![json!({"role":"user","chatId":"inserted","data":"New message."})]);
        } else {
            // The live row and recovery copy still agree on the text and ID, but the receipt covered different metadata.
            let mut recovery = effects_conversation(&store)["rerollRecovery"].clone();
            let mut output = stored_rows(&store)[2].clone();
            output["generationInfo"]["model"] = json!("Changed after settlement");
            recovery["outputs"][&id] = output.clone();
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
                conversations: Some(vec![ConversationMutation::ReplaceRange {
                    character_id: "character".into(), conversation_id: "conversation".into(), start: 2, delete_count: 1,
                    messages: vec![output], conversation: None, configured_index: None, patch: None,
                }]),
                unit_mutations: Some(vec![UnitMutation::Set {
                    key: UnitKey::new(&["conversation", "character", "conversation", "rerollRecovery"]).unwrap(), value: recovery,
                }]), ..Default::default() }).unwrap();
        }
        let before = effects_conversation(&store);
        assert_eq!(&before["rerollRecovery"]["outputs"][&id], before["message"].as_array().unwrap().last().unwrap());
        let revision = store.revision().unwrap();
        let receipts = receipt_count(&store);
        let proof = with_lagging_journal(&mut store, &owner, |store|
            store.generation_finish_reroll(ticket, RerollAction::Recover, "replacement").unwrap());
        assert!(matches!(&proof, RerollDisposition::Retained(effect) if effect.revision == revision + 1), "{edit}: {proof:?}");
        assert_eq!(receipt_count(&store), receipts + 1, "{edit}");
        drop(store);
        let mut store = PersistentStore::open(directory.path()).unwrap();
        // The start forgets the receipt of the edit and keeps the ones the record names.
        assert_eq!(store.generation_finish_reroll(ticket, RerollAction::Recover, "replacement").unwrap(), proof, "{edit}");
        assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + 1, receipts), "{edit}");
        assert!(!store.generation_reroll_pending(ticket).unwrap());
        let after = effects_conversation(&store);
        assert_eq!(after["message"], before["message"], "{edit}");
        assert_eq!(after["rerollRecovery"]["original"], before["rerollRecovery"]["original"], "{edit}");
        assert_eq!(after["rerollRecovery"]["outputs"], json!({}), "{edit}");
        assert_eq!(after["rerollRecovery"]["firstOutput"], json!({"id":id,"offset":1}), "{edit}");
        assert_eq!(after["rerollRecovery"]["startIndex"], if edit == "insert" { 2 } else { 1 }, "{edit}");
    }
}

#[test]
fn reroll_waiting_for_continue_only_finishes_after_a_live_no_child_decision() {
    for live in [false, true] {
        let (_directory, mut store, owner, _) = completed_reroll(Some(FollowUp::Continue { used_continue_tokens: 2, unfinished: false }));
        let before = effects_conversation(&store);
        if live {
            assert!(matches!(store.generation_finish_reroll(&owner.ticket, RerollAction::Commit, "page").unwrap(), RerollDisposition::Projected(_)));
            assert_eq!(stored_rows(&store)[1]["responseVariants"]["candidates"][1]["messages"][0], before["message"][2]);
        } else {
            assert_eq!(store.generation_finish_reroll(&owner.ticket, RerollAction::Recover, "replacement").unwrap(), RerollDisposition::Released);
            assert_eq!(effects_conversation(&store), before);
        }
    }
}

fn waiting_reroll(messages: Value, start: i64, anchor: Option<&str>) -> (tempfile::TempDir, PersistentStore, Owner, OllamaIntent) {
    let mut recovery = json!({"phase":"generating","attemptId":"synthetic-reroll","startIndex":start,
        "original":[{"role":"char","data":"Original.","chatId":"original"}],"responseCount":1,"outputs":{}});
    if let Some(anchor) = anchor { recovery["anchorId"] = json!(anchor); }
    let (directory, mut store, mut intents) = owned_fixture_with(1, &json!({
        "root":{"useStreaming":false,"autoContinueMinTokens":100}, "messages":messages, "conversation":{"rerollRecovery":recovery}
    }));
    let intent = intents.remove(0);
    let owner = issued_reroll(&mut store, &intent);
    (directory, store, owner, intent)
}

fn elsewhere(id: &str) -> Value { json!({"role":"user","chatId":id,"data":"Written elsewhere."}) }

/// The candidate a finished reroll added after the original.
fn rerolled(store: &mut PersistentStore, owner: &Owner) -> (Vec<Value>, Value) {
    let proof = store.generation_finish_reroll(&owner.ticket, RerollAction::Commit, "page").unwrap();
    assert!(matches!(proof, RerollDisposition::Projected(_)), "{proof:?}");
    let saved = effects_conversation(store);
    assert!(saved.get("rerollRecovery").is_none());
    let rows = saved["message"].as_array().unwrap().clone();
    let candidates = rows.last().unwrap()["responseVariants"]["candidates"].clone();
    assert_eq!((candidates.as_array().unwrap().len(), &candidates[0]["messages"][0]["data"]), (2, &json!("Original.")));
    (rows, candidates[1]["messages"].clone())
}

#[test]
fn a_reroll_replaces_from_the_present_place_of_its_anchor() {
    for (named, change) in [true, false].into_iter().flat_map(|named| ["none", "insert", "remove", "append", "delete"].map(|change| (named, change)))
        .chain([(true, "settled")]) {
        let case = format!("{change}, {named}");
        let mut messages = json!([{"role":"user","chatId":"first","data":"First."},
            {"role":"char","chatId":"second","data":"Second."}, {"role":"user","data":"Question."}]);
        if named { messages[2]["chatId"] = json!("anchor"); }
        let (_directory, mut store, owner, _) = waiting_reroll(messages, 3, named.then_some("anchor"));
        match change {
            "insert" => edit_effect_history(&mut store, 1, 0, vec![elsewhere("one"), elsewhere("two")]),
            "remove" => edit_effect_history(&mut store, 0, 1, Vec::new()),
            // The other writer wins the race for the commit of the reply.
            "append" => {
                let mut other = store.open_native_job_store().unwrap();
                BEFORE_CHECKPOINT_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move ||
                    edit_effect_history(&mut other, 3, 0, vec![elsewhere("later")]))));
            }
            "delete" => edit_effect_history(&mut store, 0, 3, Vec::new()),
            _ => {}
        }
        let before = effects_conversation(&store);
        let output = checkpoint(1, "Another.");
        let status = store.generation_output_commit(&owner, &output, &PreparedVariablePlan::default(), &partial_output("").info).unwrap();
        if matches!(change, "append" | "delete") {
            assert_eq!((status.phase, status.checkpoint.0), (Phase::Stale, 0), "{case}");
            let mut expected = before;
            if change == "append" { expected["message"].as_array_mut().unwrap().push(elsewhere("later")); }
            assert_eq!(effects_conversation(&store), expected, "{case}");
            continue;
        }
        assert_eq!(store.generation_settle_owned(&owner, normal(1, &output.text)).unwrap().phase, Phase::Completed, "{case}");
        let mut before = before["message"].as_array().unwrap().clone();
        if change == "settled" {
            edit_effect_history(&mut store, 0, 1, Vec::new());
            before.remove(0);
        }
        let (rows, candidate) = rerolled(&mut store, &owner);
        assert_eq!((rows.len(), &rows[..before.len()]), (before.len() + 1, &before[..]), "{case}");
        assert_eq!((candidate.as_array().unwrap().len(), &candidate[0]["data"]), (1, &json!("Another.")), "{case}");
    }
}

#[test]
fn a_streamed_reply_keeps_the_place_it_had_when_its_response_began() {
    for rerolls in [false, true] { for change in ["append", "both", "insert", "delete", "anchor"] { for ends in ["reply", "batch", "restart"] {
        let case = format!("{change}, {ends}, {rerolls}");
        let mut conversation = json!({});
        if rerolls { conversation["rerollRecovery"] = json!({"phase":"generating","attemptId":"synthetic-reroll","startIndex":2,"anchorId":"anchor",
            "original":[{"role":"char","data":"Original.","chatId":"original"}],"responseCount":1,"outputs":{}}); }
        let (directory, mut store, intents) = owned_fixture_with(1, &json!({"root":{"useStreaming":true}, "conversation":conversation,
            "messages":[{"role":"user","chatId":"first","data":"First."}, {"role":"user","chatId":"anchor","data":"Question."}]}));
        let (owner, lifecycle) = if rerolls {
            let owner = issued_reroll(&mut store, &intents[0]);
            let lifecycle = execution(&store, &owner.ticket).lifecycle_id;
            (owner, lifecycle)
        } else { issued(&mut store, &intents[0]) };
        // Only a message that is there when the response begins comes before the reply.
        if !rerolls { edit_effect_history(&mut store, 2, 0, vec![elsewhere("awaited")]); }
        let before = stored_rows(&store);
        if ends == "batch" {
            // Its empty row is there before anything reads the messages.
            assert!(store.generation_begin_batch_stream(&owner, &lifecycle, &partial_output("").info).unwrap(), "{case}");
        } else {
            let (read, _) = store.generation_live_response_snapshot(&owner, None).unwrap().unwrap();
            assert_eq!(read.history.messages, before, "{case}");
        }
        let mut later = Vec::new();
        let mut earlier = before.clone();
        let end = before.len() as i64;
        if matches!(change, "append" | "both") {
            edit_effect_history(&mut store, end, 0, vec![elsewhere("one"), elsewhere("two")]);
            later = vec![elsewhere("one"), elsewhere("two")];
        }
        match change {
            "insert" | "both" => { edit_effect_history(&mut store, 0, 0, vec![elsewhere("early")]); earlier.insert(0, elsewhere("early")); }
            "delete" => { edit_effect_history(&mut store, 0, 1, Vec::new()); earlier.remove(0); }
            "anchor" => { edit_effect_history(&mut store, 1, 1, Vec::new()); earlier.remove(1); }
            _ => {}
        }
        // What the next partial text and the output scripts read.
        let read = store.generation_live_response_snapshot(&owner, None).unwrap();
        if rerolls && change == "anchor" {
            assert!(read.is_none(), "{case}");
            assert_eq!((store.generation_status(&owner.ticket).unwrap().phase, stored_rows(&store)), (Phase::Stale, earlier), "{case}");
            continue;
        }
        assert_eq!(read.unwrap().0.history.messages, earlier, "{case}");
        let output = checkpoint(1, "Reply.");
        assert!(store.generation_save_stream_partial(&owner, &lifecycle, 2, &partial_output("Reply."), None).unwrap(), "{case}");
        if ends == "restart" {
            let mut journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
            journal.records.get_mut(&owner.ticket.sequence.0).unwrap().session = Some(uuid::Uuid::new_v4().to_string());
            write_journal(store.device_store().unwrap().connection(), &journal).unwrap();
            drop(store);
            store = PersistentStore::open(directory.path()).unwrap();
            assert_eq!(store.generation_recover(&owner.ticket).unwrap().phase, Phase::Interrupted, "{case}");
        } else {
            store.generation_output_commit(&owner, &output, &PreparedVariablePlan::default(), &partial_output("").info).unwrap();
            assert_eq!(store.generation_settle_owned(&owner, normal(1, &output.text)).unwrap().phase, Phase::Completed, "{case}");
            if rerolls {
                let proof = store.generation_finish_reroll(&owner.ticket, RerollAction::Commit, "page").unwrap();
                assert!(matches!(proof, RerollDisposition::Projected(_)), "{case}: {proof:?}");
            }
        }
        let rows = stored_rows(&store);
        let reply = &rows[earlier.len()];
        assert_eq!((&rows[..earlier.len()], &reply["data"], &rows[earlier.len() + 1..]), (&earlier[..], &json!("Reply."), &later[..]), "{case}");
        if rerolls && ends != "restart" {
            let candidates = reply["responseVariants"]["candidates"].as_array().unwrap();
            assert_eq!((candidates.len(), candidates[1]["messages"].as_array().unwrap().len()), (2, 1), "{case}");
        }
    } } }
}

#[test]
fn a_reroll_starts_after_nothing_but_the_messages_of_its_own_trigger() {
    use crate::native_generation::preparation_effects::PreparedMessages;
    // What others added while the start trigger waited belongs to it too.
    for (awaited, adds, change) in [(false, true), (true, true), (true, false)].into_iter()
        .flat_map(|(awaited, adds)| ["none", "insert", "between", "removed", "asked"].map(|change| (awaited, adds, change))) {
        let case = format!("{change}, {awaited}, {adds}");
        let (_directory, mut store, intents) = owned_fixture_with(1, &json!({"root":{"useStreaming":false},
            "conversation":{"rerollRecovery":{"phase":"generating","attemptId":"synthetic-reroll","startIndex":2,"anchorId":"anchor",
                "original":[{"role":"char","data":"Original.","chatId":"original"}],"responseCount":1,"outputs":{}}},
            "messages":[{"role":"user","chatId":"first","data":"First."}, {"role":"user","chatId":"anchor","data":"Question."}]}));
        let ticket = service::reserve_ollama(&mut store, &intents[0]).unwrap();
        store.generation_bind_reroll(&ticket, "page").unwrap();
        let Start::Started { owner, .. } = store.generation_start_preparation(&ticket).unwrap() else { panic!("preparation not started") };
        store.generation_ensure_history_ids(&owner).unwrap();
        if awaited {
            edit_effect_history(&mut store, 2, 0, vec![elsewhere("awaited")]);
            store.generation_waited(&owner, 0, Some(&WaitedMessages { start: 0, whole: true, known: None }), &[]).unwrap().unwrap();
        }
        let lifecycle = uuid::Uuid::new_v4().to_string();
        store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
        let mut base = stored_rows(&store);
        let base_count = base.len();
        let own = |id: &str| json!({"role":"user","chatId":id,"data":"Added by the trigger."});
        if !adds { base.truncate(1); }
        let mut rows = base.clone();
        let mut origins: Vec<_> = (0..base.len()).map(Some).collect();
        if adds { rows.extend([own("own-1"), own("own-2")]); origins.extend([None, None]); } else { rows[0]["data"] = json!("Edited."); }
        let plan = PreparedVariablePlan { messages: Some(PreparedMessages { base_count, start: 0, base, rows, origins, before: None }),
            selected_preset_id: Some("preset-a".into()), ..Default::default() };
        store.generation_send_variables(&owner, &lifecycle, &plan).unwrap();
        store.generation_send_memory(&owner, &lifecycle, None).unwrap();
        assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }), "{case}");
        match change {
            "insert" => edit_effect_history(&mut store, 1, 0, vec![elsewhere("early")]),
            "between" => edit_effect_history(&mut store, 2, 0, vec![elsewhere("foreign")]),
            "removed" => edit_effect_history(&mut store, 2, 1, Vec::new()),
            "asked" => edit_effect_history(&mut store, 1, 1, Vec::new()),
            _ => {}
        }
        let before = stored_rows(&store);
        let output = checkpoint(1, "Another.");
        let status = store.generation_output_commit(&owner, &output, &PreparedVariablePlan::default(), &partial_output("").info).unwrap();
        if matches!(change, "between" | "removed" | "asked") {
            assert_eq!((status.phase, status.checkpoint.0, stored_rows(&store)), (Phase::Stale, 0, before), "{case}");
            continue;
        }
        assert_eq!(store.generation_settle_owned(&owner, normal(1, &output.text)).unwrap().phase, Phase::Completed, "{case}");
        assert!(matches!(store.generation_finish_reroll(&owner.ticket, RerollAction::Commit, "page").unwrap(), RerollDisposition::Projected(_)), "{case}");
        let rows = stored_rows(&store);
        let anchor = rows.iter().position(|row| row["chatId"] == "anchor").unwrap();
        let mut candidate = vec!["Another."];
        if adds { candidate.splice(0..0, ["Added by the trigger."; 2]); }
        if awaited { candidate.insert(0, "Written elsewhere."); }
        assert_eq!(rows[anchor + 1..].iter().map(|row| row["data"].as_str().unwrap()).collect::<Vec<_>>(), candidate, "{case}");
        let saved = &rows.last().unwrap()["responseVariants"]["candidates"][1]["messages"];
        assert_eq!(saved.as_array().unwrap().len(), candidate.len(), "{case}");
    }
}

#[test]
fn an_automatic_continue_of_a_reroll_outlasts_harmless_changes() {
    for during in ["before", "request"] { for change in ["variable", "insert", "edit", "append"] {
        // A message after the reply is what the next Continue takes.
        if (during, change) == ("before", "append") { continue; }
        let case = format!("{change} {during}");
        let (_directory, mut store, owner, mut intent) = waiting_reroll(json!([{"role":"user","chatId":"first","data":"First."},
            {"role":"user","chatId":"anchor","data":"Question."}]), 2, Some("anchor"));
        store.generation_output_commit(&owner, &checkpoint(1, "Another."), &PreparedVariablePlan::default(), &partial_output("").info).unwrap();
        store.generation_settle_owned(&owner, TerminalDecision::Normal { sequence: 1, output_hash: text_hash("Another."),
            follow_up: Some(FollowUp::Continue { used_continue_tokens: 2, unfinished: false }), resend_chat: false }).unwrap();
        let apply = |store: &mut PersistentStore| match change {
            "variable" => variable_map(store, json!({"$mood":"elsewhere"})),
            "insert" => edit_effect_history(store, 0, 0, vec![elsewhere("one")]),
            "edit" => edit_effect_history(store, 0, 1, vec![elsewhere("first")]),
            _ => edit_effect_history(store, 3, 0, vec![elsewhere("later")]),
        };
        if during == "before" { apply(&mut store); }
        intent.target.expected_revision = store.revision().unwrap();
        intent.mode = SendMode::Continue { used_continue_tokens: 2 };
        let (ticket, ..) = store.generation_reserve_ollama(&intent, Some(&owner.ticket)).unwrap();
        store.generation_bind_reroll(&ticket, "page").unwrap();
        let (owner, lifecycle) = ready_owned_ticket(&mut store, &ticket);
        assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }), "{case}");
        if during == "request" { apply(&mut store); }
        let mut rows = stored_rows(&store);
        let output = checkpoint(1, "Another. More.");
        let read = store.generation_live_response_snapshot(&owner, None).unwrap();
        if change == "append" {
            assert!(read.is_none(), "{case}");
            assert_eq!((store.generation_status(&ticket).unwrap().phase, stored_rows(&store)), (Phase::Stale, rows), "{case}");
            continue;
        }
        store.generation_output_commit(&owner, &output, &PreparedVariablePlan::default(), &partial_output("").info).unwrap();
        assert_eq!(store.generation_settle_owned(&owner, normal(1, &output.text)).unwrap().phase, Phase::Completed, "{case}");
        let (saved, candidate) = rerolled(&mut store, &owner);
        rows.pop().unwrap();
        assert_eq!((saved.len(), &saved[..rows.len()]), (rows.len() + 1, &rows[..]), "{case}");
        assert_eq!((candidate.as_array().unwrap().len(), &candidate[0]["data"]), (1, &json!("Another. More.")), "{case}");
    } }
}

#[test]
fn a_reroll_that_goes_on_from_an_edited_reply_never_takes_the_edit_for_its_own() {
    use crate::native_generation::preparation_effects::PreparedMessages;
    for edited in [false, true] {
        let partial = json!({"role":"char","chatId":"partial","data":"Partial."});
        let mut shown = partial.clone();
        if edited { shown["data"] = json!("Edited."); }
        let database = super::preparation_tests::database(&json!({"root":{"useStreaming":true},
            "messages":[{"role":"user","chatId":"anchor","data":"Question."}, shown],
            "conversation":{"rerollRecovery":{"phase":"generating","attemptId":"synthetic-reroll","startIndex":1,"anchorId":"anchor",
                "original":[{"role":"char","data":"Original.","chatId":"original"}],"responseCount":1,
                "outputs":{"partial":partial},"firstOutput":{"id":"partial","offset":0}}}}));
        let (_directory, mut store, mut intent) = super::preparation_tests::stored(&database);
        intent.mode = SendMode::Continue { used_continue_tokens: 0 };
        // The record answers for the row, and only for text that no one else wrote.
        let recorded = |store: &PersistentStore, step: &str| {
            let saved = effects_conversation(store);
            let row = &saved["message"][1];
            let id = row["chatId"].as_str().unwrap();
            assert_eq!(saved["message"].as_array().unwrap().len(), 2, "{edited} {step}");
            assert_eq!(saved["rerollRecovery"]["firstOutput"], json!({"id":id,"offset":0}), "{edited} {step}");
            assert_eq!(saved["rerollRecovery"]["outputs"], json!({ id: if edited { &partial } else { row } }), "{edited} {step}");
            row.clone()
        };
        let owner = issued_reroll(&mut store, &intent);
        let mut tail = recorded(&store, "reserved");
        tail["__translation"] = json!({"text":"Translated."});
        let patch = metadata_patch(&store, vec![(1, tail.clone())], None);
        store.generation_request_patch(&owner, patch).unwrap();
        assert_eq!(recorded(&store, "patched"), tail);
        let base = stored_rows(&store);
        let mut rows = base.clone();
        rows[1]["data"] = json!(format!("{} Rewritten.", tail["data"].as_str().unwrap()));
        let text = rows[1]["data"].as_str().unwrap().to_owned();
        let plan = PreparedVariablePlan { messages: Some(PreparedMessages { base_count: 2, start: 0, base, rows, origins: vec![Some(0), Some(1)], before: None }),
            ..Default::default() };
        assert!(matches!(store.generation_commit_listener(&owner, &plan, None, &[], &[]).unwrap(), ListenerCommit::Applied(None)));
        assert_eq!(recorded(&store, "rewritten")["data"], text);
        let info = partial_output("").info;
        for (sequence, more) in [(1, " One"), (2, " One two"), (3, " One two three.")] {
            store.generation_checkpoint_with(&owner, &checkpoint(sequence, &format!("{text}{more}")), Some(&info)).unwrap();
            assert_eq!(recorded(&store, more)["data"], format!("{text}{more}"));
        }
        let text = format!("{text} One two three.");
        assert_eq!(store.generation_settle_owned(&owner, normal(3, &text)).unwrap().phase, Phase::Completed, "{edited}");
        let (rows, candidate) = rerolled(&mut store, &owner);
        assert_eq!((rows.len(), &rows[1]["data"], &candidate[0]["data"]), (2, &json!(text), &json!(text)), "{edited}");
    }
}

#[test]
fn a_reply_never_replaces_an_edit_of_the_text_it_goes_on_from() {
    use crate::native_generation::preparation_effects::PreparedMessages;
    for case in ["waiting", "received", "translated", "listener", "deleted"] {
        let database = super::preparation_tests::database(&json!({"root":{"useStreaming":true}, "messages":[
            {"role":"user","chatId":"first","data":"First."}, {"role":"char","chatId":"continued","data":"Start."}]}));
        let (_directory, mut store, mut intent) = super::preparation_tests::stored(&database);
        intent.mode = SendMode::Continue { used_continue_tokens: 0 };
        let (owner, _) = issued(&mut store, &intent);
        let mut row = stored_rows(&store)[1].clone();
        if matches!(case, "waiting" | "received") { row["data"] = json!("Edited."); }
        if case == "translated" { row["__translation"] = json!({"text":"Translated."}); }
        let edit = |store: &mut PersistentStore| match case {
            "listener" => edit_effect_history(store, 0, 0, vec![elsewhere("one")]),
            "deleted" => edit_effect_history(store, 0, 2, Vec::new()),
            _ => edit_effect_history(store, 1, 1, vec![row.clone()]),
        };
        if case == "waiting" { edit(&mut store); }
        let (read, _) = store.generation_live_response_snapshot(&owner, None).unwrap().unwrap();
        let base = read.history.messages.last().unwrap()["data"].as_str().unwrap().to_owned();
        if case != "waiting" { edit(&mut store); }
        if case == "listener" {
            // The response's own script changes the text it goes on from.
            let history = stored_rows(&store);
            let mut rows = history.clone();
            rows[2]["data"] = json!("Rewritten.");
            let plan = PreparedVariablePlan { messages: Some(PreparedMessages { base_count: 3, start: 0, base: history, rows, origins: (0..3).map(Some).collect(), before: None }),
                ..Default::default() };
            assert!(matches!(store.generation_commit_listener(&owner, &plan, None, &[], &[]).unwrap(), ListenerCommit::Applied(None)));
        }
        let before = stored_rows(&store);
        let text = format!("{} More.", if case == "listener" { "Rewritten." } else { &base });
        let status = store.generation_output_commit(&owner, &checkpoint(1, &text), &PreparedVariablePlan::default(), &partial_output("").info).unwrap();
        let rows = stored_rows(&store);
        if matches!(case, "received" | "deleted") {
            assert_eq!((status.phase, status.checkpoint.0, rows), (Phase::Stale, 0, before), "{case}");
            continue;
        }
        assert_eq!((status.phase, status.checkpoint.0, rows.len()), (Phase::Running, 1, before.len()), "{case}");
        let (reply, earlier) = rows.split_last().unwrap();
        assert_eq!((earlier, &reply["data"]), (&before[..before.len() - 1], &json!(text)), "{case}");
        assert_eq!(text.starts_with("Edited."), case == "waiting");
        assert_eq!(reply.get("__translation"), before.last().unwrap().get("__translation"), "{case}");
    }
    // A plain send needs no message to follow.
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let (owner, _) = issued(&mut store, &intent);
    let count = stored_rows(&store).len() as i64;
    edit_effect_history(&mut store, 0, count, Vec::new());
    store.generation_output_commit(&owner, &checkpoint(1, "Reply."), &PreparedVariablePlan::default(), &partial_output("").info).unwrap();
    let rows = stored_rows(&store);
    assert_eq!((rows.len(), &rows[0]["data"]), (1, &json!("Reply.")));
}

#[test]
fn a_script_commit_joins_a_running_send_and_waits_only_for_its_open_commit() {
    use crate::persistent_store::script_access::{Resolution, ScriptVariable, Splice, Target as ScriptTarget};
    let (_directory, mut store, intents) = owned_fixture(1);
    let (owner, _) = issued(&mut store, &intents[0]);
    let press = |store: &mut PersistentStore, id: &str| {
        let target = ScriptTarget { character_id: "character".into(), conversation_id: "conversation".into(),
            library_identity: store.library_identity().unwrap(), binding_authority: store.lww_binding_authority().unwrap() };
        let view = store.script_read_view(&target).unwrap();
        let (existence, fence) = (view.existence.clone(), view.messages.clone());
        view.close().unwrap();
        let added = [Splice { start: fence.count, delete_count: 0, messages: vec![elsewhere(id)] }];
        let attempt = store.script_prepare(&target, &existence, Some(&fence), &BTreeMap::new(), &added,
            &[("pressed".into(), ScriptVariable::Value(json!(id)))]).unwrap().attempt.unwrap();
        store.script_issue_unprotected(&attempt, &target, || Ok(()))
    };
    let count = stored_rows(&store).len();
    assert!(matches!(press(&mut store, "awaited").unwrap(), Resolution::Committed(_)));
    let output = checkpoint(1, "Reply.");
    with_lagging_journal(&mut store, &owner, |store|
        store.generation_output_commit(&owner, &output, &PreparedVariablePlan::default(), &partial_output("").info).unwrap());
    assert!(store.generation_status(&owner.ticket).unwrap().pending_commit);
    let revision = store.revision().unwrap();
    assert!(matches!(press(&mut store, "refused"), Err(StoreError::Validation { message }) if message == "native-script:protected-target"));
    assert_eq!(store.revision().unwrap(), revision);
    assert_eq!(store.generation_recover(&owner.ticket).unwrap().phase, Phase::Running);
    assert!(matches!(press(&mut store, "answered").unwrap(), Resolution::Committed(_)));
    assert_eq!(store.generation_settle_owned(&owner, normal(1, &output.text)).unwrap().phase, Phase::Completed);
    let saved = effects_conversation(&store);
    let rows = saved["message"].as_array().unwrap();
    assert_eq!((rows.len(), &rows[count], &rows[count + 1]["data"], &rows[count + 2]),
        (count + 3, &elsewhere("awaited"), &json!("Reply."), &elsewhere("answered")));
    assert_eq!(saved["scriptstate"]["$pressed"], "answered");
}

#[test]
fn a_variable_keeps_the_value_written_last() {
    for (own, foreign) in [("early", "late"), ("late", "early")] {
        let (_directory, mut store, intent) = effects_fixture(json!({"conversation":{"scriptstate":{"$mood":"old","$tone":"old","$other":"old"}}}));
        let (owner, _) = issued(&mut store, &intent);
        variable_map(&mut store, json!({"$mood":"elsewhere","$tone":"elsewhere","$other":"elsewhere"}));
        let names = ["mood", "tone"];
        let plan = PreparedVariablePlan { original: names.map(|name| (format!("${name}"), Some(json!("old")))).into(),
            assignments: names.map(|name| (name.to_owned(), json!("sent"))).into(),
            written_at: names.map(|name| (name.to_owned(), if own == "early" { 0 } else { u64::MAX })).into(), ..Default::default() };
        store.generation_output_commit(&owner, &checkpoint(1, "Reply."), &plan, &partial_output("").info).unwrap();
        let kept = if foreign == "late" { "elsewhere" } else { "sent" };
        assert_eq!(effects_conversation(&store)["scriptstate"], json!({"$mood":kept,"$tone":kept,"$other":"elsewhere"}), "{own}");
    }
}

// A model call of an output script writes to the graph through the page while the reply still holds its own entries.
#[test]
fn the_memory_graph_keeps_the_entries_of_the_reply_and_of_another_writer() {
    let graph = |names: &[&str]| json!(format!("[{}]", names.iter().map(|name| format!(r#"{{"name":"{name}","summary":"1.0"}}"#)).collect::<Vec<_>>().join(",")));
    for (read, written, stored, kept) in [
        (None, graph(&["reply"]), graph(&["script"]), graph(&["script", "reply"])),
        (Some(graph(&["old"])), graph(&["old", "reply"]), graph(&["old", "script"]), graph(&["old", "script", "reply"])),
        // The first of two writes was stored before the script added its own.
        (Some(json!("[]")), graph(&["reply", "again"]), graph(&["reply", "script"]), graph(&["reply", "script", "again"])),
        // An edit that took entries away is newer than the reply's.
        (Some(graph(&["old"])), graph(&["old", "reply"]), json!("[]"), json!("[]")),
        // A script of the reply that emptied the graph wrote before the other writer.
        (Some(graph(&["old"])), json!("[]"), graph(&["old", "script"]), graph(&["old", "script"])),
    ] {
        let state = |value: Option<&Value>| value.map_or_else(|| json!({}), |value| json!({"$graphmem_graph":value}));
        let (_directory, mut store, intent) = effects_fixture(json!({"conversation":{"scriptstate":state(read.as_ref())}}));
        let (owner, _) = issued(&mut store, &intent);
        variable_map(&mut store, state(Some(&stored)));
        let plan = PreparedVariablePlan { original: [("$graphmem_graph".into(), read)].into(),
            assignments: vec![("graphmem_graph".into(), written.clone())], written_at: [("graphmem_graph".into(), 0)].into(), ..Default::default() };
        store.generation_output_commit(&owner, &checkpoint(1, "Reply."), &plan, &partial_output("").info).unwrap();
        assert_eq!(effects_conversation(&store)["scriptstate"], state(Some(&kept)), "{written} beside {stored}");
    }
}

#[test]
fn automatic_continue_replaces_the_tracked_reroll_candidate_through_stop_and_lost_acknowledgement() {
    let recovery = json!({ "attemptId": "synthetic-reroll", "phase": "generating", "startIndex": 1,
        "anchorId": "anchor", "original": [{"role":"char","data":"Original.","chatId":"original","future":{"keep":1}}],
        "responseCount": 1, "outputs": {}, "followingIds": ["independent"] });
    let prefix = json!([
        {"role":"user","data":"Question.","chatId":"anchor"},
        {"role":"char","data":"Independent row.","chatId":"independent","future":{"keep":2}},
    ]);
    let database = super::preparation_tests::database(&json!({
        "root":{"autoContinueMinTokens":100},"conversation":{"rerollRecovery":recovery},"messages":prefix
    }));
    let (directory, mut store, mut intent) = super::preparation_tests::stored(&database);
    let info = OutputInfo { model: "Synthetic model".into(), input_tokens: 4.into(), output_tokens: 7.into(),
        max_context: 200.into(), stage3: 1, stage4_started: None, prompt_info: None, tool_calls: Vec::new(), finish: Vec::new(), token_breakdown: None, empty: false };
    let mut owner = issued_reroll(&mut store, &intent);
    let mut text = "Initial.";
    store.generation_checkpoint_with(&owner, &checkpoint(1, text), Some(&info)).unwrap();
    for (used_continue_tokens, replaced) in [(4, "Initial. More."), (7, "Initial. More. Last.")] {
        let follow_up = FollowUp::Continue { used_continue_tokens, unfinished: false };
        let settled = store.generation_settle_owned(&owner, TerminalDecision::Normal {
            sequence: 1, output_hash: text_hash(text), follow_up: Some(follow_up), resend_chat: false,
        }).unwrap();
        assert_eq!((settled.phase, settled.follow_up), (Phase::Completed, Some(follow_up)));
        let parent = owner.ticket.clone();
        intent.target.expected_revision = store.revision().unwrap();
        let prior_journal = journal_body(&store);
        intent.mode = SendMode::Continue { used_continue_tokens };
        // The attempt waits for its automatic Continue, so a Continue without that parent cannot take it.
        assert!(matches!(store.generation_reserve_ollama(&intent, None),
            Err(GenerationError::Store(StoreError::Validation { ref message })) if message == "native-generation:target-active"));
        intent.mode = SendMode::Continue { used_continue_tokens: used_continue_tokens + 1 };
        assert!(matches!(store.generation_reserve_ollama(&intent, Some(&parent)),
            Err(GenerationError::Store(StoreError::Validation { ref message })) if message == "native-generation:auto-continue-parent"));
        assert_eq!(journal_body(&store), prior_journal);
        intent.mode = SendMode::Continue { used_continue_tokens };

        // A reservation that never reached the page leaves the parent as it was.
        let (lost, ..) = store.generation_reserve_ollama(&intent, Some(&parent)).unwrap();
        store.generation_withdraw_reservation(&lost, Some(&parent)).unwrap();
        assert_error(store.generation_status(&lost), "expired-ticket");
        assert!(store.generation_reroll_pending(&parent).unwrap());

        let (ticket, ..) = store.generation_reserve_ollama(&intent, Some(&parent)).unwrap();
        store.generation_bind_reroll(&ticket, "page").unwrap();
        assert!(!store.generation_reroll_pending(&parent).unwrap());
        assert_eq!(store.generation_status(&ticket).unwrap().continued_message_id.as_deref(), Some(settled.message_id.as_str()));
        let frozen = journal_body(&store);
        assert!(matches!(store.generation_reserve_ollama(&intent, Some(&parent)),
            Err(GenerationError::Store(StoreError::Validation { ref message })) if message == "native-generation:auto-continue-parent"));
        assert_eq!(journal_body(&store), frozen);
        let (child, lifecycle) = ready_owned_ticket(&mut store, &ticket);
        owner = child;
        let DispatchClaim::Issued { dispatch_id, .. } = store.generation_claim_dispatch(&owner, &lifecycle).unwrap()
            else { panic!("child dispatch not issued") };

        // The replacer sees the parent's reply. The store alone updates its recovery copy.
        let mut tail = effects_conversation(&store)["message"][2].clone();
        tail["__translation"] = json!({"text":format!("Translated {text}")});
        let patch = metadata_patch(&store, vec![(2, tail.clone())], None);
        let revision = patch.expected_revision + 1;
        with_lagging_journal(&mut store, &owner, |store| {
            assert_eq!(store.generation_request_patch(&owner, patch.clone()).unwrap(), revision);
            store.generation_status(&ticket).unwrap()
        });
        assert_eq!(store.generation_request_patch(&owner, patch.clone()).unwrap(), revision);
        let saved = effects_conversation(&store);
        assert_eq!(saved["message"][2], tail);
        assert_eq!(saved["rerollRecovery"]["outputs"][&settled.message_id], tail);
        let evidence = store.generation_effects_evidence(&ticket).unwrap().unwrap();
        let keys = send_effect_unit_keys(&intent.target).unwrap();
        assert!(evidence.affected_unit_keys.iter().any(|key| key == keys.reroll_recovery.as_str()));
        assert_eq!(evidence.receipts.iter().filter(|receipt| receipt.request_id == patch.request_id).count(), 1);

        let mut changed = patch.clone();
        let ConversationMutation::ReplaceRange { messages, .. } = &mut changed.conversations[0] else { unreachable!() };
        messages[0]["__translation"]["text"] = json!("Different");
        assert_error(store.generation_request_patch(&owner, changed), "receipt-integrity");
        let mut forged = patch;
        forged.unit_mutations.push(UnitMutation::Set { key: keys.reroll_recovery, value: saved["rerollRecovery"].clone() });
        assert!(store.generation_request_patch(&owner, forged).is_err());
        assert_eq!(store.revision().unwrap(), revision);
        assert!(matches!(store.generation_claim_retry(&owner, &lifecycle, &dispatch_id).unwrap(), DispatchClaim::Issued { .. }));

        let output = checkpoint(1, replaced);
        let committed = if used_continue_tokens == 7 {
            let committed = checkpoint_with_lagging_journal_and_info(&mut store, &owner, &output, Some(&info));
            assert!(store.generation_status(&ticket).unwrap().pending_commit);
            drop(store);
            store = PersistentStore::open(directory.path()).unwrap();
            store.generation_cancel_for(&ticket, CancelReason::User).unwrap();
            let stopped = store.generation_settle_owned(&owner, normal(1, replaced)).unwrap();
            assert_eq!((stopped.phase, stopped.follow_up, stopped.committed_revision),
                (Phase::Cancelled, None, committed.committed_revision));
            assert!(!store.generation_reroll_pending(&ticket).unwrap());
            assert_eq!(store.generation_finish_reroll(&ticket, RerollAction::Recover, "replacement").unwrap(), RerollDisposition::Released);
            committed
        } else {
            let peer = store.open_native_job_store().unwrap();
            let admission = peer.acquire_intent_admission().unwrap();
            // Release the other writer after this output has actually encountered its lock.
            lww::ON_ADMISSION_CONTENTION.with(|hook| *hook.borrow_mut() = Some(Box::new(move || drop(admission))));
            store.generation_output_commit(&owner, &output, &PreparedVariablePlan::default(), &info).unwrap()
        };
        let revision = store.revision().unwrap();
        assert_eq!(committed.committed_revision, Some(revision));
        assert!(matches!(store.generation_resolve_output(&owner, 1, &text_hash(replaced)).unwrap(),
            OutputResolution::Committed(receipt) if receipt.receipt_revision == revision));
        assert_eq!(store.revision().unwrap(), revision);
        let saved = effects_conversation(&store);
        let rows = saved["message"].as_array().unwrap();
        assert_eq!(&rows[..2], prefix.as_array().unwrap().as_slice());
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2]["data"], replaced);
        assert_eq!(rows[2]["__translation"], tail["__translation"]);
        let mut expected = recovery.clone();
        expected["firstOutput"] = json!({"id":committed.message_id,"offset":1});
        expected["outputs"][&committed.message_id] = rows[2].clone();
        assert_eq!(saved["rerollRecovery"], expected);
        text = replaced;
    }
}

// A buffered output with response variants stores each as a copy of its row before the stage times, as TS precomputes
// them, and they survive a reopen. A single variant is not a variant set. A reply that was only saved stores the same
// row in the next process, without the images deleted meanwhile.
#[test]
fn output_commit_stores_response_variants_that_survive_a_reopen() {
    for saved in [false, true] {
        for finish in [[Some("MAX_TOKENS"), None], [None, Some("stop")]] { assert_response_variants(saved, finish); }
    }
}

fn assert_response_variants(saved: bool, finish: [Option<&str>; 2]) {
    let database = super::preparation_tests::database(&json!({"root":{"useStreaming":false}}));
    let (directory, mut store, intent) = super::preparation_tests::stored(&database);
    let (owner, lifecycle) = issued(&mut store, &intent);
    let info = OutputInfo { model: "Synthetic model".into(), input_tokens: 3.into(), output_tokens: 2.into(),
        max_context: 200.into(), stage3: 17, stage4_started: None, prompt_info: Some(json!({"synthetic":true})), tool_calls: Vec::new(),
        finish: finish.map(|reason| reason.map(str::to_owned)).to_vec(), token_breakdown: None, empty: false };
    let output = checkpoint(1, "First choice.");
    let plan = PreparedVariablePlan::default();
    let variants = ["First choice.".to_owned(), "Second choice.".to_owned()];
    let reply = |variants| CheckpointRows::Reply { role: MessageRole::User, variants };
    assert!(store.generation_output_commit_with_variants(&owner, &output, &plan, &info, reply(variants[..1].to_vec())).is_err());
    let committed = if saved {
        let variants = variants.iter().map(|text| format!("{text}{{{{inlayeddata::deleted}}}}")).collect::<Vec<_>>();
        let closing = ClosingOutput { text: variants[0].as_str().into(), info: info.clone(), prepared_inlays: Some(["deleted".to_string()].into()) };
        assert!(store.generation_save_reply(&owner, &lifecycle, &closing, None, Some((MessageRole::User, &variants))).unwrap());
        let mut journal: Value = serde_json::from_str(&journal_body(&store).unwrap()).unwrap();
        journal["journal"]["records"][owner.ticket.sequence.0.to_string()]["session"] = json!(uuid::Uuid::new_v4().to_string());
        store.device_store().unwrap().connection().execute("UPDATE device_settings SET value=?2 WHERE key=?1",
            params![JOURNAL_KEY, journal.to_string()]).unwrap();
        let recovered = store.generation_recover(&owner.ticket).unwrap();
        assert_eq!((recovered.phase.clone(), recovered.checkpoint.0), (Phase::Interrupted, 1));
        recovered
    } else {
        let commit = |store: &mut PersistentStore| store.generation_output_commit_with_variants(&owner, &output, &plan, &info, reply(variants.to_vec())).unwrap();
        let committed = with_lagging_journal(&mut store, &owner, commit);
        assert_eq!(store.generation_recover(&owner.ticket).unwrap(), committed);
        assert_eq!(commit(&mut store), committed);
        assert_eq!(committed.checkpoint.0, 1);
        assert_eq!(store.generation_settle_owned(&owner, normal(1, &output.text)).unwrap().phase, Phase::Completed);
        committed
    };
    drop(store);
    let reopened = PersistentStore::open(directory.path()).unwrap();
    let row = stored_rows(&reopened).last().unwrap().clone();
    let id = committed.message_id.clone();
    assert_eq!(row["role"], "user");
    assert_eq!((&row["data"], &row["chatId"], &row["generationInfo"]["stageTiming"]["stage3"]), (&json!("First choice."), &json!(id), &json!(17)));
    let mut snapshot = row.clone();
    snapshot.as_object_mut().unwrap().remove("responseVariants");
    snapshot["generationInfo"]["stageTiming"]["stage3"] = json!(0);
    snapshot["generationInfo"]["stageTiming"]["stage4"] = json!(0);
    let informed = |info: &Value, reason: Option<&str>| assert_eq!((info.get("stopReason"), info.get("truncated")),
        (reason.map(|reason| json!(reason)).as_ref(), reason.map(|reason| json!(reason == "MAX_TOKENS")).as_ref()));
    informed(&row["generationInfo"], finish[0]);
    let candidate = |index: usize, data: &str| {
        let mut message = snapshot.clone();
        message["data"] = json!(data);
        // Each result has its own reason, not that of the row.
        let info = message["generationInfo"].as_object_mut().unwrap();
        for field in ["stopReason", "truncated"] { info.shift_remove(field); }
        if let Some(reason) = finish[index] {
            info.insert("stopReason".into(), json!(reason));
            info.insert("truncated".into(), json!(reason == "MAX_TOKENS"));
        }
        json!({"id":format!("{id}:{index}"),"messages":[message]})
    };
    assert_eq!(row["responseVariants"], json!({"groupId":id,"selectedId":format!("{id}:0"),
        "candidates":[candidate(0, "First choice."), candidate(1, "Second choice.")]}));
}

#[test]
fn multigen_checkpoint_replaces_the_reroll_with_its_variants_and_history_edits() {
    use crate::native_generation::preparation_effects::PreparedMessages;
    let (directory, mut store, owner, mut info) = multigen_checkpoint_fixture();
    info.finish = vec![Some("max_tokens".into()), Some("stop".into())];
    let mut rows = stored_rows(&store);
    let history = rows.clone();
    let before = receipt_count(&store);
    let first = commit_first_choice(&mut store, &owner, &info);
    assert_error(store.generation_claim_igp(&owner, &first), "output-evidence-unavailable");
    let id = store.generation_status(&owner.ticket).unwrap().message_id;
    let partial = effects_conversation(&store);
    let selected = &partial["message"][1];
    assert_eq!(selected["data"], "A!");
    assert_eq!((&selected["generationInfo"]["stopReason"], &selected["generationInfo"]["truncated"]), (&json!("max_tokens"), &json!(true)));
    assert!(selected.get("responseVariants").is_none());
    assert_eq!(&partial["rerollRecovery"]["outputs"][&id], selected);

    rows[0]["data"] = json!("Edited by the output trigger.");
    let plan = PreparedVariablePlan {
        messages: Some(PreparedMessages { base_count: 1, start: 0, base: history.clone(), rows: rows.clone(), origins: vec![Some(0)], before: None }),
        original: [("$mood".into(), Some(json!("old")))].into(),
        assignments: vec![("mood".into(), json!("bright"))], ..Default::default()
    };
    info.stage3 = 17;
    let commit = |store: &mut PersistentStore, receipt| store.generation_output_commit_with_variants(&owner,
        &checkpoint(2, "A!"), &plan, &info, CheckpointRows::FinalChoices { first: receipt, role: MessageRole::Char, variants: vec!["A!".into(), "BA!".into()] });
    let mut wrong = first.clone();
    wrong.receipt_revision += 1;
    assert_error(commit(&mut store, wrong), "output-evidence-unavailable");
    let committed = commit(&mut store, first.clone()).unwrap();
    assert_eq!(committed.phase, Phase::Running);
    assert_eq!(committed.committed_revision, Some(first.receipt_revision + 1));
    let mut stale = execution(&store, &owner.ticket).output_receipt.unwrap();
    stale.receipt_revision += 1;
    assert_error(store.generation_claim_igp(&owner, &stale), "output-evidence-unavailable");
    assert_error(store.generation_append_igp(&owner, &checkpoint(3, "A![extra]"), &[]), "checkpoint-sequence");
    assert_eq!(commit(&mut store, first).unwrap(), committed);
    assert_eq!(store.generation_settle_owned(&owner, normal(2, "A!")).unwrap().phase, Phase::Completed);
    assert_eq!(receipt_count(&store), before + 2);
    drop(store);
    let reopened = PersistentStore::open(directory.path()).unwrap();
    let receipt = execution(&reopened, &owner.ticket).output_receipt.unwrap();
    assert_eq!((receipt.source_sequence, Some(receipt.receipt_revision)), (2, committed.committed_revision));
    let saved = effects_conversation(&reopened);
    assert_eq!(saved["scriptstate"]["$mood"], "bright");
    assert_eq!(saved["message"].as_array().unwrap().len(), 2);
    assert_eq!(saved["message"][0], rows[0]);
    let output = &saved["message"][1];
    assert_eq!(output["chatId"], id);
    assert_eq!(output["generationInfo"]["stageTiming"]["stage3"], 17);
    let mut alternative = selected.clone();
    alternative["data"] = json!("BA!");
    alternative["generationInfo"]["stopReason"] = json!("stop");
    alternative["generationInfo"]["truncated"] = json!(false);
    assert_eq!(output["responseVariants"], json!({"groupId":id, "selectedId":format!("{id}:0"),
        "candidates":[{"id":format!("{id}:0"),"messages":[selected]}, {"id":format!("{id}:1"),"messages":[alternative]}]}));
    assert_eq!(saved["rerollRecovery"]["firstOutput"], partial["rerollRecovery"]["firstOutput"]);
    assert_eq!(&saved["rerollRecovery"]["outputs"][&id], output);
}

fn multigen_checkpoint_fixture() -> (tempfile::TempDir, PersistentStore, Owner, OutputInfo) {
    let database = super::preparation_tests::database(&json!({
        "root":{"useStreaming":false,"genTime":2}, "preset":{"aiModel":"gpt-5-mini"},
        "messages":[{"role":"user","chatId":"anchor","data":"U"}],
        "conversation":{"scriptstate":{"$mood":"old"},"rerollRecovery":{
            "phase":"generating","attemptId":"synthetic-reroll","startIndex":1,"anchorId":"anchor",
            "original":[{"role":"char","data":"Original.","chatId":"original"}],"responseCount":1,"outputs":{}
        }}
    }));
    let (directory, mut store, intent) = super::preparation_tests::stored(&database);
    let (owner, _) = issued(&mut store, &intent);
    let info = OutputInfo { model: "Synthetic model".into(), input_tokens: 3.into(), output_tokens: 2.into(),
        max_context: 200.into(), stage3: 0, stage4_started: None, prompt_info: Some(json!({"synthetic":true})), tool_calls: Vec::new(), finish: Vec::new(), token_breakdown: None, empty: false };
    (directory, store, owner, info)
}

fn commit_first_choice(store: &mut PersistentStore, owner: &Owner, info: &OutputInfo) -> OutputReceipt {
    let commit = |store: &mut PersistentStore| store.generation_output_commit_with_variants(owner, &checkpoint(1, "A!"),
        &PreparedVariablePlan::default(), info, CheckpointRows::FirstChoice { first: None, role: MessageRole::Char, variants: Vec::new() }).unwrap();
    let committed = with_lagging_journal(store, owner, commit);
    let OutputResolution::Committed(receipt) = store.generation_resolve_output(owner, 1, &text_hash("A!")).unwrap()
        else { panic!("first choice was not committed") };
    assert_eq!(commit(store), committed);
    assert_eq!(store.generation_resolve_output(owner, 2, &text_hash("A!")).unwrap(), OutputResolution::Uncommitted);
    receipt
}

#[test]
fn multigen_checkpoint_needs_a_new_receipt_for_same_text_parser_edits() {
    let (_directory, mut store, owner, info) = multigen_checkpoint_fixture();
    let first = commit_first_choice(&mut store, &owner, &info);
    let before = effects_conversation(&store);
    let plan = PreparedVariablePlan {
        original: [("$mood".into(), Some(json!("old")))].into(),
        assignments: vec![("mood".into(), json!("bright"))], ..Default::default()
    };
    let refresh = |store: &mut PersistentStore| store.generation_output_commit_with_variants(&owner,
        &checkpoint(1, "A!"), &plan, &info, CheckpointRows::FirstChoice {
            first: Some(first.clone()), role: MessageRole::Char, variants: vec!["A!".into(), "BA!".into()],
        });
    lww::FAIL_INTENT_COMMIT.with(|slot| *slot.borrow_mut() = Some(Box::new(|| invalid("synthetic-rejection"))));
    assert_error(refresh(&mut store), "synthetic-rejection");
    assert_eq!(effects_conversation(&store), before);
    assert_eq!(store.generation_resolve_output(&owner, 1, &text_hash("A!")).unwrap(), OutputResolution::Committed(first.clone()));

    let committed = with_lagging_journal(&mut store, &owner, |store| refresh(store).unwrap());
    let OutputResolution::Committed(parsed) = store.generation_resolve_output(&owner, 1, &text_hash("A!")).unwrap()
        else { panic!("missing parser receipt") };
    assert_ne!(parsed.request_id, first.request_id);
    assert_eq!(Some(parsed.receipt_revision), committed.committed_revision);
    assert_error(refresh(&mut store), "output-evidence-unavailable");
    let saved = effects_conversation(&store);
    let row = &saved["message"][1];
    assert_eq!(row["chatId"], before["message"][1]["chatId"]);
    assert_eq!(row["responseVariants"]["candidates"][1]["messages"][0]["data"], "BA!");
    assert_eq!(saved["scriptstate"]["$mood"], "bright");
    assert_eq!(saved["rerollRecovery"]["firstOutput"], before["rerollRecovery"]["firstOutput"]);
    assert_eq!(&saved["rerollRecovery"]["outputs"][&committed.message_id], row);
}

#[test]
fn multigen_checkpoint_survives_interruption_and_protects_later_edits() {
    const TEST: &str = "multigen_checkpoint_survives_interruption_and_protects_later_edits";
    if let Some(root) = restart_root(TEST) {
        let mut store = PersistentStore::open(&root).unwrap();
        let before = receipt_count(&store);
        let recovered = store.generation_reconcile_orphans().unwrap();
        assert_eq!(recovered.len(), 1);
        let status = &recovered[0];
        assert_eq!((&status.phase, status.checkpoint.0), (&Phase::Interrupted, 1));
        let rows = stored_rows(&store);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["data"], "Edited history");
        assert_eq!(rows[1]["data"], "Edited first");
        assert!(rows[1].get("responseVariants").is_none());
        let saved = effects_conversation(&store);
        assert_eq!(saved["scriptstate"]["$mood"], "bright");
        assert_eq!(saved["rerollRecovery"]["outputs"][&status.message_id], rows[1]);
        let receipt = execution(&store, &status.ticket).output_receipt.unwrap();
        assert_eq!((receipt.source_sequence, receipt.output_hash), (1, text_hash("Edited first")));
        assert_eq!(Some(receipt.receipt_revision), status.committed_revision);
        assert_eq!(receipt_count(&store), before);
        return;
    }
    for change in ["restart", "row", "reroll", "same-fallback"] {
        let (directory, mut store, owner, info) = multigen_checkpoint_fixture();
        if change == "restart" {
            use crate::native_generation::preparation_effects::PreparedMessages;
            let mut rows = stored_rows(&store);
            let history = rows.clone();
            rows[0]["data"] = json!("Edited history");
            let plan = PreparedVariablePlan {
                messages: Some(PreparedMessages { base_count: 1, start: 0, base: history.clone(), rows: rows.clone(), origins: vec![Some(0)], before: None }),
                original: [("$mood".into(), Some(json!("old")))].into(),
                assignments: vec![("mood".into(), json!("bright"))], ..Default::default()
            };
            let committed = with_lagging_journal(&mut store, &owner, |store| {
                assert!(matches!(store.generation_commit_listener(&owner, &plan, None, &[], &[]).unwrap(), ListenerCommit::Applied(None)));
                store.generation_status(&owner.ticket).unwrap()
            });
            assert_eq!(store.generation_recover(&owner.ticket).unwrap(), committed);
            assert_eq!(committed.checkpoint.0, 0);
            assert_eq!(execution(&store, &owner.ticket).output_receipt, None);
            assert_eq!(stored_rows(&store), rows);
            let proof = store.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
            let keys = send_effect_unit_keys(&store.generation_target(&owner.ticket).unwrap()).unwrap();
            for key in [keys.messages, keys.variables] {
                assert!(proof.affected_unit_keys.iter().any(|affected| affected == key.as_str()));
            }
            assert!(proof.receipts.iter().any(|receipt| Some(receipt.revision) == committed.committed_revision));
        }
        let first = commit_first_choice(&mut store, &owner, &info);
        assert_error(store.generation_settle_owned(&owner, normal(1, "A!")), "output-evidence-unavailable");
        assert_eq!(execution(&store, &owner.ticket).terminal, None);
        if change == "restart" {
            let mut expected = stored_rows(&store)[1].clone();
            assert_eq!(expected["data"], "A!");
            expected["data"] = json!("Edited first");
            with_lagging_journal(&mut store, &owner, |store| {
                let ListenerCommit::Applied(Some(receipt)) = store.generation_commit_listener(&owner, &PreparedVariablePlan::default(),
                    Some((&first, "Edited first")), &[], &[]).unwrap() else { panic!("missing first-choice receipt") };
                assert_eq!((receipt.source_sequence, receipt.output_hash), (1, text_hash("Edited first")));
                assert!(receipt.receipt_revision > first.receipt_revision);
                assert_eq!(stored_rows(store)[1], expected);
                store.generation_status(&owner.ticket).unwrap()
            });
            drop(store);
            run_in_restarted_process(TEST, directory.path());
            continue;
        }
        let mut saved = effects_conversation(&store);
        let id = store.generation_status(&owner.ticket).unwrap().message_id;
        if change == "row" {
            saved["message"][1]["data"] = json!("My edit");
            edit_effect_history(&mut store, 1, 1, vec![saved["message"][1].clone()]);
        } else if change == "reroll" {
            saved["rerollRecovery"]["outputs"][&id]["data"] = json!("Other candidate");
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![lww::UnitMutation::Set {
                key: UnitKey::new(&["conversation", "character", "conversation", "rerollRecovery"]).unwrap(), value: saved["rerollRecovery"].clone(),
            }]), ..Default::default() }).unwrap();
        }
        let before = receipt_count(&store);
        let result = store.generation_output_commit_with_variants(&owner, &checkpoint(2, "A!"), &PreparedVariablePlan::default(),
            &info, CheckpointRows::FinalChoices { first, role: MessageRole::Char, variants: Vec::new() }).unwrap();
        // An edit of the stored reply stays. A record that differs from the stored row stays too, so recovery keeps the row.
        if change != "row" {
            assert_eq!(result.checkpoint.0, 2, "{change}");
            assert_eq!(store.generation_settle_owned(&owner, failure()).unwrap().phase, Phase::Failed);
            assert_eq!(receipt_count(&store), before + 1);
        } else {
            assert_eq!(result.phase, Phase::Stale, "{change}");
            assert_eq!(receipt_count(&store), before);
        }
        assert_eq!(effects_conversation(&store), saved, "{change}");
    }
}

#[test]
fn empty_choices_recover_a_noop_receipt_without_claiming_an_empty_message() {
    let database = super::preparation_tests::database(&json!({"root":{"useStreaming":false}}));
    let (directory, mut store, intent) = super::preparation_tests::stored(&database);
    let (owner, _) = issued(&mut store, &intent);
    let info = OutputInfo { model: "Synthetic model".into(), input_tokens: 3.into(), output_tokens: 2.into(),
        max_context: 200.into(), stage3: 17, stage4_started: None, prompt_info: None, tool_calls: Vec::new(), finish: Vec::new(), token_breakdown: None, empty: false };
    let rows = stored_rows(&store);
    let before = receipt_count(&store);
    let commit = |store: &mut PersistentStore| store.generation_output_commit_with_variants(&owner, &checkpoint(1, ""),
        &PreparedVariablePlan::default(), &info, CheckpointRows::EmptyChoices).unwrap();
    let committed = with_lagging_journal(&mut store, &owner, commit);
    assert!(store.generation_status(&owner.ticket).unwrap().pending_commit);
    let recovered = store.generation_recover(&owner.ticket).unwrap();
    assert_eq!(recovered, committed);
    assert_eq!(commit(&mut store), committed);
    assert_error(store.generation_checkpoint(&owner, &checkpoint(1, "")), "checkpoint-integrity");
    let normal = TerminalDecision::Normal { sequence: 1, output_hash: empty_choices_hash(), follow_up: None, resend_chat: false };
    assert_eq!(store.generation_settle_owned(&owner, normal).unwrap().phase, Phase::Completed);
    drop(store);
    let reopened = PersistentStore::open(directory.path()).unwrap();
    assert_eq!(receipt_count(&reopened), before + 1);
    assert_eq!(stored_rows(&reopened), rows);
    let evidence = reopened.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
    assert!(evidence.receipts.iter().any(|receipt| Some(receipt.revision) == committed.committed_revision));
}

#[test]
fn preparation_records_without_a_mode_are_ordinary() {
    let database = super::preparation_tests::database(&json!({ "conversation": { "rerollRecovery": null } }));
    let (directory, mut store, intent) = super::preparation_tests::stored(&database);
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let stored: Value = serde_json::from_str(&journal_body(&store).unwrap()).unwrap();
    assert_eq!(stored["version"], 1);
    let preparation = &stored["journal"]["records"][ticket.sequence.0.to_string()]["preparation"];
    assert!(preparation.get("preset_id").is_some());
    assert!(preparation.get("mode").is_none());
    drop(store);
    let reopened = PersistentStore::open(directory.path()).unwrap();
    assert_eq!(reopened.generation_status(&ticket).unwrap().phase, Phase::Reserved);
    assert_eq!(reopened.generation_record(&ticket).unwrap().preparation.unwrap().mode, SendMode::Ordinary);
}

#[test]
fn journal_uses_existing_schema_and_is_excluded_from_public_settings_backup_and_sync() {
    use risunest_external_storage_format::section::SectionKind;
    let (directory, mut store) = fixture();
    let before_units = store.lww_read_outbox(store.lww_binding_authority().unwrap(), 1000).unwrap().entries;
    let before_rows = store.device_store_mut().unwrap().read_local_setting_rows().unwrap();
    let ticket = store.generation_reserve(target(&store)).unwrap();
    assert!(store.device_store().unwrap().read_setting(JOURNAL_KEY).is_err());
    let after_rows = store.device_store_mut().unwrap().read_local_setting_rows().unwrap();
    assert_eq!(before_rows, after_rows);
    let scratch = tempfile::tempdir().unwrap();
    let sections = store.device_store_mut().unwrap().capture_backup_sections(&[SectionKind::LocalSettings], scratch.path()).unwrap();
    assert_eq!(sections[0].len(), before_rows.len() as u64);
    let after_units = store.lww_read_outbox(store.lww_binding_authority().unwrap(), 1000).unwrap().entries;
    assert_eq!(before_units, after_units);
    drop(store);
    let reopened = PersistentStore::open(directory.path()).unwrap();
    let legacy_device_reader = device_store::DeviceStore::open(&directory.path().join("persistent")).unwrap();
    assert!(legacy_device_reader.read_setting(JOURNAL_KEY).is_err());
    assert_eq!(reopened.generation_status(&ticket).unwrap().phase, Phase::Reserved);
}

#[test]
fn unsupported_or_stale_targets_and_oversized_output_fail_without_mutation() {
    let (_directory, mut store) = fixture();
    let before = store.revision().unwrap();
    let mut stale = target(&store);
    stale.expected_revision -= 1;
    assert!(matches!(store.generation_reserve(stale), Err(StoreError::RevisionConflict { .. })));
    let mut missing = target(&store);
    missing.conversation_id = "absent".into();
    assert_error(store.generation_reserve(missing), "missing-conversation");
    let mut binding = target(&store);
    binding.binding_authority = (binding.binding_authority.0 + 1).into();
    assert_error(store.generation_reserve(binding), "stale-target");
    let (owner, _) = start(&mut store);
    assert_error(store.generation_checkpoint(&owner, &checkpoint(0, "bad sequence")), "checkpoint-limit");
    assert_error(store.generation_checkpoint(&owner, &Checkpoint { sequence: 1, text: "x".repeat(MAX_OUTPUT_BYTES + 1) }), "checkpoint-limit");
    assert_eq!(store.revision().unwrap(), before);
}

fn write_body(store: &PersistentStore, body: &str) {
    store.device_store().unwrap().connection().execute("UPDATE device_settings SET value=?2 WHERE key=?1", params![JOURNAL_KEY, body]).unwrap();
}

fn receipt_count(store: &PersistentStore) -> i64 {
    store.connection.query_row("SELECT count(*) FROM lww_requests", [], |row| row.get(0)).unwrap()
}

// A reservation keeps the WebView's host capture until the preparation settles. An earlier capture can still supply
// local time, a record without a host capture prepares when it needs none, and a record that still carries the draws
// earlier releases replayed prepares with fresh ones.
#[test]
fn a_reservation_keeps_its_host_capture_until_preparation_and_a_record_without_it_prepares() {
    use crate::native_generation::cbs::{HostCapture, PluginCapture};
    let now = i64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()).unwrap();
    for removed in ["none", "plugins", "capture"] {
        let patch = if removed == "plugins" { json!({"preset":{"mainPrompt":"Today is {{date}}."}}) } else { json!({}) };
        let (_directory, mut store, mut intent) = super::preparation_tests::stored(&super::preparation_tests::database(&patch));
        let mut host = HostCapture::new(vec![(now - 86_400_000, 0)], now + 86_400_000);
        host.plugins = Some(PluginCapture { settled: true, ..Default::default() });
        intent.host = Some(host);
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
        let key = ticket.sequence.0.to_string();
        let mut body: Value = serde_json::from_str(&journal_body(&store).unwrap()).unwrap();
        let preparation = body["journal"]["records"][&key]["preparation"].as_object_mut().unwrap();
        assert_eq!(preparation["host"]["timeZone"]["transitions"], json!([[now - 86_400_000, 0]]), "{preparation:?}");
        assert_eq!(preparation["host"]["regexExcluded"], false);
        assert_eq!(preparation["host"]["plugins"]["settled"], true);
        if removed == "plugins" {
            preparation.get_mut("host").unwrap().as_object_mut().unwrap().remove("plugins");
        } else if removed == "capture" {
            preparation.remove("host");
        } else {
            preparation.insert("entropy".into(), json!({"now": 1_700_000_000_000f64.to_bits(), "draws": [0.5f64.to_bits()]}));
        }
        write_body(&store, &serde_json::to_string(&body).unwrap());
        assert!(matches!(service::prepare_reserved_ollama(&mut store, &ticket).unwrap(), PreparedGeneration::Ready { .. }), "{removed}");
        let settled: Value = serde_json::from_str(&journal_body(&store).unwrap()).unwrap();
        assert_eq!(settled["journal"]["records"][&key]["preparation"]["ready"], true);
        assert!(settled["journal"]["records"][&key]["preparation"].get("entropy").is_none(), "{settled}");
        assert!(settled["journal"]["records"][&key]["preparation"].get("host").is_none(), "{settled}");
    }
}

#[test]
fn journal_decoder_refuses_unknown_duplicate_and_malformed_bodies_without_changes() {
    let (_directory, mut store) = fixture();
    let (owner, _) = start(&mut store);
    interrupt_after_reservation(&mut store, &owner);
    let reserved = store.generation_reserve(target(&store)).unwrap();
    let envelope = journal_body(&store).unwrap();
    let value: Value = serde_json::from_str(&envelope).unwrap();
    let journal = serde_json::to_string(&value["journal"]).unwrap();
    assert!(envelope.starts_with("{\"version\":1,\"journal\":{"), "{envelope}");
    let key = owner.ticket.sequence.0.to_string();
    let record = serde_json::to_string(&value["journal"]["records"][&key]).unwrap();
    let with = |patch: &dyn Fn(&mut Value)| { let mut changed = value.clone(); patch(&mut changed); serde_json::to_string(&changed).unwrap() };
    let version = format!("\"version\":{JOURNAL_VERSION}");
    let revision = store.revision().unwrap();
    // An unknown member beside the version is read as that version and never rewritten by a read.
    let status = store.generation_status(&owner.ticket).unwrap();
    let extended = format!("{},\"future\":true}}", &envelope[..envelope.len() - 1]);
    write_body(&store, &extended);
    assert_eq!(read_journal(store.device_store().unwrap().connection()).unwrap().unwrap().records.len(), 2);
    assert_eq!(store.generation_status(&owner.ticket).unwrap(), status);
    assert!(protected(&store, protection_target()).unwrap());
    assert_eq!(store.generation_projection_record(&owner.ticket).unwrap(), store.generation_record(&owner.ticket).unwrap());
    assert_eq!(journal_body(&store).as_deref(), Some(extended.as_str()));
    assert_eq!(store.revision().unwrap(), revision);
    let cases: Vec<(String, &str)> = vec![
        (envelope.replacen(&version, "\"version\":0", 1), "journal-version"),
        (envelope.replacen(&version, &format!("\"version\":\"{JOURNAL_VERSION}\""), 1), "journal-version"),
        (envelope.replacen(&version, &format!("{version}.0"), 1), "journal-version"),
        (format!("{{\"journal\":{journal}}}"), "journal-shape"),
        (format!("{{{version}}}"), "journal-shape"),
        ("{}".into(), "journal-shape"),
        (format!("{{{version},{version},\"journal\":{journal}}}"), "journal-format"),
        (format!("{{{version},\"journal\":{journal},\"journal\":{journal}}}"), "journal-format"),
        (envelope.replacen(&format!("\"{key}\":"), &format!("\"0{key}\":{record},\"{key}\":"), 1), "journal-format"),
        (envelope.replacen("{\"target\":", "{\"phase\":\"reserved\",\"target\":", 1), "journal-format"),
        (with(&|value| { value["journal"]["records"][&key].as_object_mut().unwrap().remove("execution"); }), "journal-format"),
        ("[]".into(), "journal-format"),
        ("{".into(), "journal-format"),
    ];
    for (body, code) in cases {
        write_body(&store, &body);
        assert_error(read_journal(store.device_store().unwrap().connection()), code);
        assert_error(store.generation_status(&owner.ticket), code);
        assert_error(protected(&store, NativeGenerationTarget::Character { character_id: "unrelated" }), code);
        assert_error(store.generation_projection_record(&owner.ticket), code);
        assert_error(store.generation_reserve(target(&store)), code);
        assert_error(store.generation_cancel(&reserved), code);
        assert_error(store.generation_recover(&owner.ticket), code);
        assert_eq!(journal_body(&store).as_deref(), Some(body.as_str()), "{code}");
        assert_eq!(store.revision().unwrap(), revision);
    }
}

#[test]
fn newer_journal_stays_intact_protects_nothing_and_declines_native_sends() {
    let (directory, mut store, intent) = effects_fixture(json!({}));
    let owner = effects_owner(&mut store, &intent);
    let mut value: Value = serde_json::from_str(&journal_body(&store).unwrap()).unwrap();
    value["version"] = json!(JOURNAL_VERSION + 1);
    value["journal"]["laterMember"] = json!({"keep": [1, 2]});
    let body = serde_json::to_string(&value).unwrap();
    write_body(&store, &body);
    let revision = store.revision().unwrap();
    assert!(!protected(&store, NativeGenerationTarget::Character { character_id: "character" }).unwrap());
    assert!(protected_conversations(store.device_store().unwrap().connection(), &store.connection).unwrap().is_empty());
    assert!(store.generation_active().unwrap().is_empty());
    assert_error(store.generation_status(&owner.ticket), "journal-newer");
    assert_error(store.generation_cancel(&owner.ticket), "journal-newer");
    assert_error(store.generation_recover(&owner.ticket), "journal-newer");
    assert!(matches!(store.generation_ensure_history_ids(&owner), Err(GenerationError::Store(error)) if error == invalid("journal-newer")));
    assert!(matches!(service::reserve_ollama(&mut store, &intent),
        Err(GenerationError::Preparation(PreparationError::Unsupported(name))) if name == "generationJournalVersion"));
    assert_eq!((journal_body(&store).as_deref(), store.revision().unwrap()), (Some(body.as_str()), revision));
    drop(store);
    crate::persistent_store::commands::open_renderer_persistent_store(&fresh_process(), directory.path()).unwrap();
    let store = PersistentStore::open(directory.path()).unwrap();
    assert_eq!(journal_body(&store).as_deref(), Some(body.as_str()));
    // Over the byte cap no read of this build can use it, so the first open deletes it whatever its version.
    write_body(&store, &format!("{{\"version\":{},\"journal\":{{\"padding\":\"{}\"}}}}", JOURNAL_VERSION + 1, "x".repeat(MAX_PROTECTION_JOURNAL_BYTES)));
    drop(store);
    crate::persistent_store::commands::open_renderer_persistent_store(&fresh_process(), directory.path()).unwrap();
    assert_eq!(journal_body(&PersistentStore::open(directory.path()).unwrap()), None);
}

fn fresh_process() -> crate::persistent_store::commands::PersistentStoreState {
    crate::persistent_store::commands::PersistentStoreState::unopened_in_fresh_process(Box::leak(Box::new(AtomicBool::new(false))))
}

#[test]
fn first_renderer_open_of_a_process_resets_only_a_journal_that_does_not_decode() {
    for case in ["format", "version", "validation", "limit", "blob", "valid"] {
        let (directory, mut store) = fixture();
        let (owner, _) = start(&mut store);
        let partial = stream_partial_key(&owner.ticket);
        store.device_store().unwrap().connection().execute(
            "INSERT INTO device_settings(key,value) VALUES(?1,'{}'),('synthetic-unrelated-setting','kept')", [&partial]).unwrap();
        let envelope = journal_body(&store).unwrap();
        let body = match case {
            "format" => "{".to_owned(),
            "version" => envelope.replacen(&format!("\"version\":{JOURNAL_VERSION}"), "\"version\":0", 1),
            "validation" => envelope.replacen(&owner.ticket.epoch, "not-an-epoch", 1),
            "limit" => format!("{{\"padding\":\"{}\"}}", "x".repeat(MAX_PROTECTION_JOURNAL_BYTES)),
            _ => envelope.clone(),
        };
        write_body(&store, &body);
        if case == "blob" {
            // A valid envelope stored as a BLOB, which no reader takes as text.
            store.device_store().unwrap().connection().execute(
                "UPDATE device_settings SET value=CAST(value AS BLOB) WHERE key=?1", [JOURNAL_KEY]).unwrap();
        }
        let revision = store.revision().unwrap();
        drop(store);
        crate::persistent_store::commands::open_renderer_persistent_store(&fresh_process(), directory.path()).unwrap();
        let store = PersistentStore::open(directory.path()).unwrap();
        let setting = |key: &str| store.device_store().unwrap().connection().query_row(
            "SELECT CAST(value AS TEXT) FROM device_settings WHERE key=?1", [key], |row| row.get::<_, String>(0)).optional().unwrap();
        if case == "valid" {
            assert_eq!((journal_body(&store), setting(&partial)), (Some(envelope), Some("{}".to_owned())));
        } else {
            assert_eq!((setting(JOURNAL_KEY), setting(&partial)), (None, None), "{case}");
            assert!(store.generation_active().unwrap().is_empty());
            assert!(protected_conversations(store.device_store().unwrap().connection(), &store.connection).unwrap().is_empty());
        }
        assert_eq!(setting("synthetic-unrelated-setting").as_deref(), Some("kept"));
        assert_eq!(store.revision().unwrap(), revision);
    }
}

// Of the attempts an earlier process left, the first renderer open drops only one that can no longer resolve: of this
// library and binding, without an intent or a receipt, and an Effect attempt or a HistoryIds attempt whose target
// changed or no longer reads. Every other attempt stays, byte for byte, with normal recovery.
#[test]
fn the_first_renderer_open_drops_only_an_attempt_that_can_no_longer_resolve() {
    let cases = ["changed-history-ids", "gone-history-ids", "this-process", "intent", "output", "unchanged-history-ids",
        "other-library", "other-binding"];
    let mut dropped = Vec::new();
    for case in cases {
        let (directory, mut store, ticket) = if case == "output" {
            let (directory, mut store) = fixture();
            let (owner, _) = start(&mut store);
            interrupt_after_reservation(&mut store, &owner);
            (directory, store, owner.ticket)
        } else {
            let (directory, mut store, intent) = effects_fixture(json!({}));
            let owner = effects_owner(&mut store, &intent);
            if case.ends_with("history-ids") {
                interrupt_ids_after_intent(&mut store, &owner);
            } else {
                lww::AFTER_INTENT_RESERVED.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("synthetic kill after the reservation"))));
                assert!(catch_unwind(AssertUnwindSafe(|| store.generation_ensure_history_ids(&owner))).is_err());
            }
            (directory, store, owner.ticket)
        };
        let attempt = store.generation_record(&ticket).unwrap().attempt.unwrap();
        if case != "intent" {
            store.device_store().unwrap().connection().execute("DELETE FROM lww_intents WHERE request_id=?1", [&attempt.request_id]).unwrap();
        }
        let mut journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
        let record = journal.records.get_mut(&ticket.sequence.0).unwrap();
        if case != "this-process" { record.session = Some(uuid::Uuid::new_v4().to_string()); }
        match case {
            "other-library" => record.target.library_identity = "other-library".into(),
            "other-binding" => record.target.binding_authority = (record.target.binding_authority.0 + 1).into(),
            _ => {}
        }
        write_journal(store.device_store().unwrap().connection(), &journal).unwrap();
        let conversation = |store: &PersistentStore| store.read_conversation("character", "conversation", None).unwrap().map(|value| value.value);
        match case {
            "changed-history-ids" => {
                let mut row = conversation(&store).unwrap()["message"][0].clone();
                row["data"] = json!("edited after the interruption");
                store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
                    conversations: Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(), conversation_id: "conversation".into(),
                        start: 0, delete_count: 1, messages: vec![row], conversation: None, configured_index: None, patch: None }]), ..Default::default() }).unwrap();
            }
            "gone-history-ids" => {
                store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
                    conversations: Some(vec![ConversationMutation::Delete { character_id: "character".into(), conversation_id: "conversation".into() }]),
                    ..Default::default() }).unwrap();
            }
            _ => {}
        }
        if case.ends_with("history-ids") && case != "unchanged-history-ids" { assert!(store.generation_recover(&ticket).is_err(), "{case}"); }
        let (body, revision, rows) = (journal_body(&store), store.revision().unwrap(), conversation(&store));
        // Device admission held here keeps the open from replaying the intent, so its row is still there at the exit.
        let held = (case == "intent").then(|| store.acquire_intent_admission().unwrap());
        crate::persistent_store::commands::open_renderer_persistent_store(&fresh_process(), directory.path()).unwrap();
        drop(held);
        assert_eq!((store.revision().unwrap(), conversation(&store)), (revision, rows), "{case}");
        if case == "intent" { assert_eq!(pending_intents(&store), 1); }
        if journal_body(&store) != body {
            // A dropped attempt settles nothing, and the record that has not ended ends Stale.
            let record = store.generation_record(&ticket).unwrap();
            assert_eq!((record.attempt, record.phase), (None, Phase::Stale), "{case}");
            assert_eq!(store.generation_recover(&ticket).unwrap().phase, Phase::Stale, "{case}");
            dropped.push(case);
        }
    }
    assert_eq!(dropped, ["changed-history-ids", "gone-history-ids"]);
}

// A record whose drop fails stays as it was, and the next one is still dropped.
#[test]
fn dropping_unresolvable_attempts_goes_on_past_one_that_fails() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let owner = effects_owner(&mut store, &intent);
    lww::AFTER_INTENT_RESERVED.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("synthetic kill after the reservation"))));
    assert!(catch_unwind(AssertUnwindSafe(|| store.generation_ensure_history_ids(&owner))).is_err());
    let first = store.generation_record(&owner.ticket).unwrap().attempt.unwrap();
    store.device_store().unwrap().connection().execute("DELETE FROM lww_intents WHERE request_id=?1", [&first.request_id]).unwrap();
    // A second record of the same earlier process waits on another request that left nothing either.
    let mut journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
    let record = journal.records.get_mut(&owner.ticket.sequence.0).unwrap();
    record.session = Some(uuid::Uuid::new_v4().to_string());
    let mut second = record.clone();
    second.attempt.as_mut().unwrap().request_id = uuid::Uuid::new_v4().to_string();
    journal.high_water += 1;
    let sequence = journal.high_water;
    journal.records.insert(sequence, second);
    write_journal(store.device_store().unwrap().connection(), &journal).unwrap();
    // The device store refuses the write that drops the first attempt, and only that one. A device store that holds a
    // trigger of its own does not open, so the trigger lives on this connection and the drop that the first renderer
    // open runs is run on it.
    store.device_store().unwrap().connection().execute_batch(&format!(
        "CREATE TEMP TRIGGER synthetic_refused_drop BEFORE UPDATE ON device_settings WHEN NEW.key='{JOURNAL_KEY}' AND instr(OLD.value,'{id}')>0
            AND instr(NEW.value,'{id}')=0 BEGIN SELECT RAISE(ABORT,'synthetic device write failure'); END;", id = first.request_id)).unwrap();
    let kept = store.generation_record(&owner.ticket).unwrap();
    store.generation_drop_unresolvable_attempts().unwrap();
    store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_refused_drop").unwrap();
    assert_eq!(store.generation_record(&owner.ticket).unwrap(), kept);
    let next = store.generation_record(&Ticket { epoch: journal.epoch.clone(), sequence: sequence.into() }).unwrap();
    assert_eq!((next.attempt, next.phase), (None, Phase::Stale));
}

#[test]
fn journal_reset_waits_for_the_next_process_after_the_first_store_open() {
    use crate::persistent_store::commands::open_renderer_persistent_store;
    for first in ["renderer", "maintenance"] {
        let (directory, store) = fixture();
        drop(store);
        let state = fresh_process();
        let reopen = || {
            let maintenance = state.acquire_device_maintenance().unwrap();
            state.reopen_under_maintenance(&maintenance, directory.path()).unwrap();
        };
        if first == "maintenance" { reopen(); } else { open_renderer_persistent_store(&state, directory.path()).unwrap(); }
        let writer = PersistentStore::open(directory.path()).unwrap();
        writer.device_store().unwrap().connection().execute(
            "INSERT INTO device_settings(key,value) VALUES(?1,'{') ON CONFLICT(key) DO UPDATE SET value=excluded.value", [JOURNAL_KEY]).unwrap();
        // A page reload, a reopen after device maintenance, and a renderer open after the store closed.
        open_renderer_persistent_store(&state, directory.path()).unwrap();
        reopen();
        state.close_for_test();
        open_renderer_persistent_store(&state, directory.path()).unwrap();
        assert_eq!(journal_body(&writer).as_deref(), Some("{"), "{first}");
    }
}

fn owned_fixture(conversations: usize) -> (tempfile::TempDir, PersistentStore, Vec<OllamaIntent>) {
    owned_fixture_with(conversations, &json!({}))
}

fn owned_fixture_with(conversations: usize, configuration: &Value) -> (tempfile::TempDir, PersistentStore, Vec<OllamaIntent>) {
    let mut database = super::preparation_tests::database(configuration);
    let prototype = database["characters"][0]["chats"][0].clone();
    for index in 1..conversations {
        let mut conversation = prototype.clone();
        conversation["id"] = json!(format!("conversation-{index}"));
        database["characters"][0]["chats"].as_array_mut().unwrap().push(conversation);
    }
    let (directory, store, intent) = super::preparation_tests::stored(&database);
    let intents = (0..conversations).map(|index| {
        let mut intent = intent.clone();
        if index > 0 { intent.target.conversation_id = format!("conversation-{index}"); }
        intent
    }).collect();
    (directory, store, intents)
}

// The owner path: ID normalization, owned preparation, the ready mark with a lifecycle, then the memory effect
// the dispatch claim waits for.
fn ready_owned(store: &mut PersistentStore, intent: &OllamaIntent) -> (Owner, String) {
    let mut intent = intent.clone();
    intent.target.expected_revision = store.revision().unwrap();
    let ticket = service::reserve_ollama(store, &intent).unwrap();
    ready_owned_ticket(store, &ticket)
}

fn ready_owned_ticket(store: &mut PersistentStore, ticket: &Ticket) -> (Owner, String) {
    let Start::Started { owner, .. } = store.generation_start_preparation(ticket).unwrap() else { panic!("preparation not started") };
    store.generation_ensure_history_ids(&owner).unwrap();
    let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    crate::native_generation::prepare::prepare_ollama(&snapshot).unwrap();
    let lifecycle = uuid::Uuid::new_v4().to_string();
    let status = store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
    assert!(status.preparation_ready && status.phase == Phase::Running);
    assert_eq!(execution(store, &owner.ticket), Execution { lifecycle_id: lifecycle.clone(), dispatch_id: None, dispatch_attempts: 0, cancel: None, terminal: None, output_receipt: None, igp_claimed: false });
    store.generation_send_variables(&owner, &lifecycle, &PreparedVariablePlan::default()).unwrap();
    store.generation_send_memory(&owner, &lifecycle, None).unwrap();
    (owner, lifecycle)
}

fn issued(store: &mut PersistentStore, intent: &OllamaIntent) -> (Owner, String) {
    let (owner, lifecycle) = ready_owned(store, intent);
    let DispatchClaim::Issued { dispatch_id, status } = store.generation_claim_dispatch(&owner, &lifecycle).unwrap() else { panic!("dispatch not issued") };
    assert_eq!(status.phase, Phase::Running);
    let execution = execution(store, &owner.ticket);
    assert_eq!((execution.dispatch_id, execution.dispatch_attempts), (Some(dispatch_id), 1));
    (owner, lifecycle)
}

fn execution(store: &PersistentStore, ticket: &Ticket) -> Execution {
    store.generation_execution(ticket).unwrap().expect("execution member")
}

fn text_hash(text: &str) -> String {
    risunest_sync_wire::hash(text.as_bytes())
}

fn normal(sequence: u64, text: &str) -> TerminalDecision {
    TerminalDecision::Normal { sequence, output_hash: text_hash(text), follow_up: None, resend_chat: false }
}

fn failure() -> TerminalDecision {
    TerminalDecision::Failed { failure: FailureDescriptor { category: "http".into(), detail: None, stage: Some("response".into()), http_status: Some(503) } }
}

fn prepared_inlay(root: &Path, key: &str) -> PreparedInlay {
    use crate::native_media::{encode_generated_inlay, InlayEncodeOptions};
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgba8(2, 1).write_to(&mut png, image::ImageFormat::Png).unwrap();
    let (bytes, metadata) = encode_generated_inlay(&Default::default(), key, png.into_inner(),
        InlayEncodeOptions::for_generation(&json!({}), false)).unwrap();
    PreparedInlay::prepare(root, bytes, metadata).unwrap()
}

#[test]
fn generated_inlay_publication_checks_dispatch_cancellation_and_target() {
    for race in ["dispatch", "stop", "during-admission", "edit", "delete", "binding"] {
        let (_directory, mut store, intents) = owned_fixture_with(1, &json!({"root":{"useStreaming":false}}));
        let (owner, lifecycle) = issued(&mut store, &intents[0]);
        let dispatch = execution(&store, &owner.ticket).dispatch_id.unwrap();
        let root = store.generation_inlay_root(&owner, &lifecycle, &dispatch).unwrap();
        let key = uuid::Uuid::new_v4().to_string();
        let prepared = prepared_inlay(&root, &key);
        let cancelled = Arc::new(AtomicBool::new(false));
        match race {
            "dispatch" => assert!(matches!(store.generation_claim_retry(&owner, &lifecycle, &dispatch).unwrap(), DispatchClaim::Issued { .. })),
            "stop" => { store.generation_cancel(&owner.ticket).unwrap(); }
            "during-admission" => {
                let flag = cancelled.clone();
                lww::AFTER_INTENT_RESERVED.with(|hook| *hook.borrow_mut() = Some(Box::new(move || flag.store(true, Ordering::Release))));
            }
            "edit" => {
                let mut message = effects_conversation(&store)["message"][0].clone();
                message["data"] = json!("Edited before the image arrived.");
                edit_effect_history(&mut store, 0, 1, vec![message]);
            }
            "delete" => {
                store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), conversations: Some(vec![
                    ConversationMutation::Delete { character_id: "character".into(), conversation_id: "conversation".into() }]), ..Default::default() }).unwrap();
            }
            "binding" => switch_binding(&mut store),
            _ => unreachable!(),
        }
        let revision = store.revision().unwrap();
        let result = store.generation_publish_inlay(&owner, &lifecycle, &dispatch, &cancelled, prepared);
        if race == "edit" {
            // The reply still has its place, so it keeps its image.
            assert_eq!(result.unwrap(), revision + 1);
            assert!(store.read_asset_alias("inlay", &key, None).unwrap().is_some());
            continue;
        }
        assert!(result.is_err(), "an obsolete dispatch must not publish a generated image ({race})");
        if race == "during-admission" { assert!(cancelled.load(Ordering::Acquire)); }
        assert_eq!((store.revision().unwrap(), pending_intents(&store)), (revision, 0), "{race}");
        assert!(store.read_asset_alias("inlay", &key, None).unwrap().is_none(), "{race}");
        assert!(!DurableCasJob::journal_exists(&root, &key), "{race}");
    }
}

#[test]
fn generated_inlay_settles_once_and_fences_a_deleted_marker() {
    let (_directory, mut store, intents) = owned_fixture_with(2, &json!({"root":{"useStreaming":false}}));
    let (owner, lifecycle) = issued(&mut store, &intents[1]);
    let dispatch = execution(&store, &owner.ticket).dispatch_id.unwrap();
    let root = store.generation_inlay_root(&owner, &lifecycle, &dispatch).unwrap();
    let revision = store.revision().unwrap();
    let first = uuid::Uuid::new_v4().to_string();
    let second = uuid::Uuid::new_v4().to_string();
    let publish = |store: &mut PersistentStore, key: &str| store.generation_publish_inlay(
        &owner, &lifecycle, &dispatch, &AtomicBool::new(false), prepared_inlay(&root, key)).unwrap();
    let mut other = store.open_native_job_store().unwrap();
    BEFORE_GENERATION_LEASE.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
        let mut message = effects_conversation(&other)["message"][0].clone();
        message["data"] = json!("Other chat edit.");
        edit_effect_history(&mut other, 0, 1, vec![message]);
        conflict_held_commits(other, 1);
    })));
    assert_eq!(publish(&mut store, &first), revision + 3);
    assert_eq!(effects_conversation(&store)["message"][0]["data"], "Other chat edit.");

    // The alias landed, but the device store failed to remove its intent.
    store.device_store().unwrap().connection().execute_batch(
        "CREATE TRIGGER synthetic_failed_completion BEFORE DELETE ON lww_intents BEGIN SELECT RAISE(ABORT,'synthetic device store failure'); END;").unwrap();
    assert_eq!(publish(&mut store, &second), revision + 4);
    assert_eq!(pending_intents(&store), 1);
    store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_failed_completion").unwrap();
    store.lww_recover_intents().unwrap();
    assert_eq!(store.revision().unwrap(), revision + 4);
    assert_eq!(store.generation_status(&owner.ticket).unwrap().checkpoint.0, 0);
    for key in [&first, &second] {
        assert!(store.read_asset_alias("inlay", key, None).unwrap().is_some());
        assert!(!DurableCasJob::journal_exists(&root, key));
    }

    let mut gallery = store.open_native_job_store().unwrap();
    let deleted = second.clone();
    lww::BEFORE_COMMIT_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move |_| {
        gallery.delete_asset_alias("inlay", &deleted, gallery.revision().unwrap()).unwrap();
    })));
    let info = OutputInfo { model: "Synthetic model".into(), input_tokens: 3.into(), output_tokens: 2.into(),
        max_context: 200.into(), stage3: 17, stage4_started: None, prompt_info: None, tool_calls: Vec::new(), finish: Vec::new(), token_breakdown: None, empty: false };
    for marker in ["inlayeddata", "inlayed", "inlay"] {
        let output = checkpoint(1, &format!("{{{{{marker}::{second}}}}}"));
        let result = store.generation_output_commit_with_inlays(&owner, &output, &PreparedVariablePlan::default(), &info,
            CheckpointRows::Reply { role: MessageRole::Char, variants: Vec::new() }, &[first.clone(), second.clone()], false);
        assert!(matches!(result, Err(ref error) if *error == invalid("missing-inlay")),
            "a deleted generated image cannot leave a {marker} marker in the reply: {result:?}");
    }
    assert_eq!(store.revision().unwrap(), revision + 5);
    assert!(store.read_asset_alias("inlay", &first, None).unwrap().is_some());
    assert!(store.read_asset_alias("inlay", &second, None).unwrap().is_none());
    assert_eq!(store.generation_status(&owner.ticket).unwrap().checkpoint.0, 0);

    // A later listener edits the primary but carries the alternate forward unchanged.
    let variants = vec!["Primary".into(), format!("Other {{{{inlay::{first}}}}}")];
    let plan = PreparedVariablePlan::default();
    let rows = CheckpointRows::FirstChoice { first: None, role: MessageRole::Char, variants };
    let keys = [first.clone(), second];
    store.generation_output_commit_with_inlays(&owner, &checkpoint(1, "Primary"), &plan, &info, rows, &keys, false).unwrap();
    let receipt = execution(&store, &owner.ticket).output_receipt.unwrap();
    store.delete_asset_alias("inlay", &first, store.revision().unwrap()).unwrap();
    assert_error(store.generation_commit_listener(&owner, &plan, Some((&receipt, "Edited")), &[], &keys), "missing-inlay");
    assert_eq!(store.generation_resolve_output(&owner, 1, &text_hash("Primary")).unwrap(), OutputResolution::Committed(receipt));
}

#[test]
fn dispatch_claim_is_one_compare_and_replace_per_lifecycle() {
    let (_directory, mut store, intents) = owned_fixture(1);
    let query = NativeGenerationTarget::Character { character_id: "character" };
    let (owner, lifecycle) = ready_owned(&mut store, &intents[0]);
    assert!(protected(&store, query).unwrap());
    let revision = store.revision().unwrap();
    assert_error(store.generation_claim_dispatch(&owner, &uuid::Uuid::new_v4().to_string()), "stale-lifecycle");
    let compete = |previous: Option<&str>, rejected| {
        let barrier = Arc::new(Barrier::new(3));
        let workers: Vec<_> = (0..2).map(|_| {
            let mut worker = store.open_native_job_store().unwrap();
            let (owner, lifecycle, barrier) = (owner.clone(), lifecycle.clone(), Arc::clone(&barrier));
            let previous = previous.map(str::to_owned);
            thread::spawn(move || {
                barrier.wait();
                match previous {
                    Some(id) => worker.generation_claim_retry(&owner, &lifecycle, &id),
                    None => worker.generation_claim_dispatch(&owner, &lifecycle),
                }
            })
        }).collect();
        barrier.wait();
        let results: Vec<_> = workers.into_iter().map(|worker| worker.join().unwrap()).collect();
        let issued: Vec<_> = results.iter().filter_map(|result| match result {
            Ok(DispatchClaim::Issued { dispatch_id, .. }) => Some(dispatch_id.clone()), _ => None,
        }).collect();
        assert_eq!(issued.len(), 1, "{results:?}");
        assert!(results.iter().any(|result| matches!(result, Err(StoreError::Validation { message })
            if message == &format!("native-generation:{rejected}"))));
        issued.into_iter().next().unwrap()
    };
    let first = compete(None, "dispatch-claimed");
    let retry = compete(Some(&first), "stale-dispatch");
    assert_ne!(retry, first);
    let execution = execution(&store, &owner.ticket);
    assert_eq!((execution.dispatch_id.as_deref(), execution.dispatch_attempts), (Some(retry.as_str()), 2));
    let before = journal_body(&store);
    assert_error(store.generation_claim_retry(&owner, &lifecycle, &first), "stale-dispatch");
    assert_error(store.generation_claim_dispatch(&owner, &lifecycle), "dispatch-claimed");
    assert_eq!(journal_body(&store), before);
    assert_eq!(store.revision().unwrap(), revision);
    assert!(protected(&store, query).unwrap());
}

#[test]
fn retry_claim_follows_an_edit_and_refuses_an_output_offer() {
    for state in ["edited", "offered", "committed", "cancelled"] {
        let (_directory, mut store, intents) = owned_fixture(1);
        let (owner, lifecycle) = issued(&mut store, &intents[0]);
        let first = execution(&store, &owner.ticket).dispatch_id.unwrap();
        match state {
            "offered" => { interrupt_after_reservation(&mut store, &owner); }
            "committed" => { store.generation_checkpoint(&owner, &checkpoint(1, "Synthetic reply.")).unwrap(); }
            "cancelled" => { store.generation_cancel(&owner.ticket).unwrap(); }
            "edited" => {
                let mut message = effects_conversation(&store)["message"][0].clone();
                message["data"] = json!("Moved fence.");
                store.commit(&WorkingSetCommit {
                    expected_revision: store.revision().unwrap(),
                    conversations: Some(vec![ConversationMutation::ReplaceRange {
                        character_id: "character".into(), conversation_id: "conversation".into(), start: 0,
                        delete_count: 1, messages: vec![message], conversation: None, configured_index: None, patch: None,
                    }]), ..Default::default()
                }).unwrap();
            }
            _ => unreachable!(),
        }
        let before = journal_body(&store);
        let result = store.generation_claim_retry(&owner, &lifecycle, &first);
        match state {
            "edited" => assert!(matches!(result.unwrap(), DispatchClaim::Issued { .. })),
            "cancelled" => assert!(matches!(result.unwrap(), DispatchClaim::Refused(Status { phase: Phase::Running, .. }))),
            _ => assert_error(result, "retry-output-offered"),
        }
        let execution = execution(&store, &owner.ticket);
        if state == "edited" {
            assert_eq!((execution.dispatch_id.as_deref() == Some(first.as_str()), execution.dispatch_attempts), (false, 2));
            continue;
        }
        assert_eq!((execution.dispatch_id.as_deref(), execution.dispatch_attempts), (Some(first.as_str()), 1));
        assert_eq!(journal_body(&store), before, "{state}");
    }
}

#[test]
fn restart_settles_owned_records_by_dispatch_and_cancel_without_a_new_claim() {
    const TEST: &str = "restart_settles_owned_records_by_dispatch_and_cancel_without_a_new_claim";
    if let Some(root) = restart_root(TEST) {
        let input: Value = serde_json::from_slice(&std::fs::read(root.join("owned-restart.json")).unwrap()).unwrap();
        let owners: Vec<(Owner, String)> = input["owners"].as_array().unwrap().iter().map(|entry| (Owner {
            ticket: serde_json::from_value(entry["ticket"].clone()).unwrap(), session: entry["session"].as_str().unwrap().into(),
            token: entry["token"].as_str().unwrap().into(),
        }, entry["lifecycle"].as_str().unwrap().to_owned())).collect();
        let mut store = PersistentStore::open(&root).unwrap();
        let revision = store.revision().unwrap();
        let before: Vec<_> = owners.iter().map(|(owner, _)| execution(&store, &owner.ticket)).collect();
        let statuses = store.generation_reconcile_orphans().unwrap();
        assert_eq!(statuses.iter().map(|status| (status.ticket.clone(), status.phase.clone())).collect::<Vec<_>>(), vec![
            (owners[0].0.ticket.clone(), Phase::Cancelled), (owners[1].0.ticket.clone(), Phase::Interrupted),
            (owners[2].0.ticket.clone(), Phase::Interrupted)]);
        assert!(matches!(store.generation_claim_dispatch(&owners[0].0, &owners[0].1).unwrap(), DispatchClaim::Refused(Status { phase: Phase::Cancelled, .. })));
        for (owner, lifecycle) in &owners[1..] {
            assert_error(store.generation_claim_dispatch(owner, lifecycle), "dispatch-claimed");
            assert_error(store.generation_checkpoint(owner, &checkpoint(1, "after restart")), "stale-owner");
        }
        assert_eq!(before[2].dispatch_attempts, 2);
        assert!(matches!(store.generation_claim_retry(&owners[2].0, &owners[2].1, before[2].dispatch_id.as_deref().unwrap()).unwrap(),
            DispatchClaim::Refused(Status { phase: Phase::Interrupted, .. })));
        assert_eq!(owners.iter().map(|(owner, _)| execution(&store, &owner.ticket)).collect::<Vec<_>>(), before);
        assert_eq!(store.revision().unwrap(), revision);
        return;
    }
    let (directory, mut store, intents) = owned_fixture(3);
    let ready = ready_owned(&mut store, &intents[0]);
    let cancelled = issued(&mut store, &intents[1]);
    let running = issued(&mut store, &intents[2]);
    let first = execution(&store, &running.0.ticket).dispatch_id.unwrap();
    // Earlier version 1 journals had no attempt counter even when they had an issued dispatch.
    let mut legacy: Value = serde_json::from_str(&journal_body(&store).unwrap()).unwrap();
    legacy["journal"]["records"][running.0.ticket.sequence.0.to_string()]["execution"]
        .as_object_mut().unwrap().remove("dispatch_attempts").unwrap();
    store.device_store().unwrap().connection().execute("UPDATE device_settings SET value=?1 WHERE key=?2",
        params![legacy.to_string(), JOURNAL_KEY]).unwrap();
    assert_eq!(execution(&store, &running.0.ticket).dispatch_attempts, 0);
    assert!(matches!(store.generation_claim_retry(&running.0, &running.1, &first).unwrap(),
        DispatchClaim::Issued { dispatch_id, .. } if dispatch_id != first));
    store.generation_cancel(&ready.0.ticket).unwrap();
    store.generation_cancel(&cancelled.0.ticket).unwrap();
    // A live runtime leaves dispatched owners to settle themselves.
    for (owner, _) in [&cancelled, &running] {
        assert_eq!(store.generation_recover(&owner.ticket).unwrap().phase, Phase::Running);
    }
    let owners: Vec<_> = [&ready, &cancelled, &running].iter().map(|(owner, lifecycle)| json!({
        "ticket": owner.ticket, "session": owner.session, "token": owner.token, "lifecycle": lifecycle,
    })).collect();
    std::fs::write(directory.path().join("owned-restart.json"), serde_json::to_vec(&json!({"owners": owners})).unwrap()).unwrap();
    drop(store);
    run_in_restarted_process(TEST, directory.path());
}

#[test]
fn execution_owned_records_refuse_legacy_mutators_in_every_owned_state() {
    for state in ["ready", "issued", "offered"] {
        let (_directory, mut store, intents) = owned_fixture(1);
        let (owner, lifecycle) = if state == "ready" { ready_owned(&mut store, &intents[0]) } else { issued(&mut store, &intents[0]) };
        if state == "offered" { interrupt_after_reservation(&mut store, &owner); }
        let before = journal_body(&store);
        let revision = store.revision().unwrap();
        assert_error(store.generation_finish(&owner, false), "execution-owned");
        assert_error(store.generation_finish(&owner, true), "execution-owned");
        assert_error(store.generation_mark_prepared(&owner), "execution-owned");
        assert_error(store.generation_fail_preparation(&owner, PreparationError::ContextLimit), "execution-owned");
        assert_error(store.generation_mark_ready_owned(&owner, &uuid::Uuid::new_v4().to_string()), "execution-owned");
        let replay = store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
        assert_eq!((replay.phase, replay.pending_commit), (Phase::Running, state == "offered"));
        assert_eq!(journal_body(&store), before, "{state}");
        assert_eq!(store.revision().unwrap(), revision);
    }
}

#[test]
fn owned_cancel_persists_a_decision_and_leaves_settlement_to_owner_or_recovery() {
    // Before dispatch the decision blocks the claim, and recovery settles Cancelled without a request.
    let (_directory, mut store, intents) = owned_fixture(1);
    let (owner, lifecycle) = ready_owned(&mut store, &intents[0]);
    let revision = store.revision().unwrap();
    let cancelled = store.generation_cancel(&owner.ticket).unwrap();
    assert_eq!(cancelled.phase, Phase::Running);
    assert_eq!(store.generation_cancel_for(&owner.ticket, CancelReason::Edit).unwrap(), cancelled);
    assert_eq!(execution(&store, &owner.ticket).cancel, Some(CancelReason::User));
    assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Refused(Status { phase: Phase::Running, .. })));
    assert_error(store.generation_checkpoint(&owner, &checkpoint(1, "never sent")), "dispatch-required");
    assert_eq!(execution(&store, &owner.ticket).dispatch_id, None);
    assert_eq!(store.generation_recover(&owner.ticket).unwrap().phase, Phase::Cancelled);
    assert_eq!(store.revision().unwrap(), revision);

    // After dispatch the decision waits for the owner, whose settlement is final.
    let (_directory, mut store, intents) = owned_fixture(1);
    let (owner, _) = issued(&mut store, &intents[0]);
    assert_eq!(store.generation_cancel_for(&owner.ticket, CancelReason::Plugin).unwrap().phase, Phase::Running);
    assert_eq!(store.generation_recover(&owner.ticket).unwrap().phase, Phase::Running);
    assert_eq!(execution(&store, &owner.ticket).cancel, Some(CancelReason::Plugin));
    let settled = store.generation_settle_owned(&owner, TerminalDecision::Cancelled { reason: CancelReason::Plugin }).unwrap();
    assert_eq!((settled.phase.clone(), settled.checkpoint.0), (Phase::Cancelled, 0));
    let body = journal_body(&store);
    assert_eq!(store.generation_cancel(&owner.ticket).unwrap(), settled);
    assert_eq!(journal_body(&store), body);
}

fn tool_output_info() -> OutputInfo {
    let call = |text: &str| ("roll".to_owned(), json!({"call":{"id":"roll","name":"dice","arg":"{}"},
        "response":[{"type":"text","text":text}]}));
    OutputInfo { tool_calls: vec![call("first"), call("last")], ..partial_output("").info }
}

// The app sends variable edits as one keyed patch on the last range.
fn metadata_patch(store: &PersistentStore, rows: Vec<(i64, Value)>, variables: Option<Value>) -> GenerationRequestPatch {
    let mut ranges: Vec<_> = rows.into_iter().map(|(start, message)| (start, vec![message], None)).collect();
    if let Some(variables) = variables {
        let edits = match effects_conversation(store).get("scriptstate") {
            Some(Value::Object(stored)) => {
                let next = variables.as_object().unwrap();
                json!({"set":[],"delete":[],"scriptstate":{
                    "set":next.iter().filter(|(key, value)| stored.get(*key) != Some(*value)).collect::<Vec<_>>(),
                    "delete":stored.keys().filter(|key| !next.contains_key(*key)).collect::<Vec<_>>()}})
            }
            None => json!({"set":[],"delete":[],"scriptstate":{"set":variables.as_object().unwrap().iter().collect::<Vec<_>>(),"delete":[]}}),
            Some(_) => json!({"set":[["scriptstate",variables]],"delete":[]}),
        };
        if ranges.is_empty() { ranges.push((0, Vec::new(), None)); }
        ranges.last_mut().unwrap().2 = Some(serde_json::from_value(edits).unwrap());
    }
    GenerationRequestPatch {
        request_id: uuid::Uuid::new_v4().to_string(), expected_revision: store.revision().unwrap(),
        character_id: "character".into(), conversation_id: "conversation".into(), unit_mutations: Vec::new(),
        conversations: ranges.into_iter().map(|(start, messages, patch)| ConversationMutation::ReplaceRange {
            character_id: "character".into(), conversation_id: "conversation".into(), start,
            delete_count: messages.len() as i64, messages, conversation: None, configured_index: None, patch,
        }).collect(),
    }
}

#[test]
fn request_patch_replays_one_mixed_receipt_and_keeps_normalized_ids_through_retry_and_output() {
    let (_directory, mut store, ticket, original, witness) = projection_reserved(json!({"root":{"useStreaming":false}}));
    let (owner, lifecycle) = ready_owned_ticket(&mut store, &ticket);
    let DispatchClaim::Issued { dispatch_id, .. } = store.generation_claim_dispatch(&owner, &lifecycle).unwrap() else { panic!("dispatch not issued") };
    let revision = store.revision().unwrap();
    let mut rows = stored_rows(&store);
    rows[0]["__translation"] = json!({"text":"Earlier"});
    rows[6]["__translation"] = json!({"text":"Question"});
    let mut variables = effects_conversation(&store)["scriptstate"].clone();
    variables["$translated"] = json!(true);
    let patch = metadata_patch(&store, vec![(0, rows[0].clone()), (6, rows[6].clone())], Some(variables.clone()));
    with_lagging_journal(&mut store, &owner, |store| {
        assert_eq!(store.generation_request_patch(&owner, patch.clone()).unwrap(), revision + 1);
        store.generation_status(&ticket).unwrap()
    });
    assert_eq!(store.generation_effects_evidence(&ticket).unwrap(), None);
    assert_eq!(store.generation_request_patch(&owner, patch.clone()).unwrap(), revision + 1);
    let mut changed = patch.clone();
    changed.conversations.truncate(1);
    assert_error(store.generation_request_patch(&owner, changed), "receipt-integrity");
    assert_eq!((store.revision().unwrap(), stored_rows(&store)), (revision + 1, rows.clone()));
    assert_eq!(effects_conversation(&store)["scriptstate"], variables);
    let keys = send_effect_unit_keys(&store.generation_target(&ticket).unwrap()).unwrap();
    let evidence = store.generation_effects_evidence(&ticket).unwrap().unwrap();
    for key in [keys.messages, keys.variables] {
        assert!(evidence.affected_unit_keys.iter().any(|affected| affected == key.as_str()));
    }
    assert_eq!(evidence.receipts.iter().filter(|receipt| receipt.request_id == patch.request_id).count(), 1);
    assert!(matches!(store.generation_claim_retry(&owner, &lifecycle, &dispatch_id).unwrap(), DispatchClaim::Issued { .. }));

    variables["$translated"] = json!(2);
    let second = metadata_patch(&store, vec![], Some(variables.clone()));
    assert_eq!(store.generation_request_patch(&owner, second.clone()).unwrap(), revision + 2);
    let evidence = store.generation_effects_evidence(&ticket).unwrap().unwrap();
    for (id, expected) in [(patch.request_id, revision + 1), (second.request_id, revision + 2)] {
        assert!(evidence.receipts.iter().any(|receipt| receipt.request_id == id && receipt.revision == expected));
    }
    let current = projection_lease(&mut store);
    let mapping = mapped(projected(&store, &ticket, &witness, &original, &current));
    assert_eq!(mapping.rows.iter().map(|r| r.original_index).collect::<Vec<_>>(), [0, 1, 4, 6]);
    for row in &mapping.rows {
        assert_eq!(rows[row.current_index]["chatId"], row.assigned_id);
    }
    store.generation_checkpoint(&owner, &checkpoint(1, "One answer")).unwrap();
    assert_eq!(store.generation_settle_owned(&owner, normal(1, "One answer")).unwrap().phase, Phase::Completed);
    let output = projection_lease(&mut store);
    assert_eq!(mapped(projected(&store, &ticket, &witness, &original, &output)).rows, mapping.rows);
    let saved = stored_rows(&store);
    assert_eq!((&saved[..8], saved.len(), &saved[8]["data"]), (&rows[..], 9, &json!("One answer")));
    assert_eq!(effects_conversation(&store)["scriptstate"], variables);
}

#[test]
fn request_patch_requires_the_selected_variant_mirror_and_stop_keeps_only_the_admitted_edit() {
    let mut messages = json!([
        {"role":"char","data":"First","chatId":"first","__old":"remove"},
        {"role":"char","data":"Middle","chatId":"middle"},
        {"role":"char","data":"Last","chatId":"last"},
        {"role":"user","data":"Next","chatId":"next"}
    ]);
    let selected = json!([messages[0],messages[1],messages[2]]);
    messages[2]["responseVariants"] = json!({"groupId":"last","selectedId":"last:1","candidates":[
        {"id":"last:0","messages":[{"role":"char","data":"Other","chatId":"other"}]},
        {"id":"last:1","messages":selected}
    ]});
    let (directory, mut store, intents) = owned_fixture_with(1, &json!({"messages":messages,"root":{"useStreaming":true}}));
    let (owner, _) = issued(&mut store, &intents[0]);
    let mut rows = stored_rows(&store);
    let mut source = rows[0].clone();
    source.as_object_mut().unwrap().remove("__old");
    source["__translation"] = json!({"text":"Translated"});
    let mut carrier = rows[2].clone();
    carrier["responseVariants"]["candidates"][1]["messages"][0] = source.clone();
    let patch = metadata_patch(&store, vec![(0, source.clone()), (2, carrier.clone())], None);
    let mut missing = patch.clone();
    missing.conversations.truncate(1);
    assert_error(store.generation_request_patch(&owner, missing), "request-patch");
    let mut tampered = carrier.clone();
    tampered["responseVariants"]["candidates"][0]["messages"][0]["data"] = json!("Overwritten");
    let invalid = metadata_patch(&store, vec![(0, source.clone()), (2, tampered)], None);
    assert_error(store.generation_request_patch(&owner, invalid), "request-patch");
    assert_eq!(stored_rows(&store), rows);
    rows[0] = source;
    rows[2] = carrier;
    let revision = patch.expected_revision + 1;
    with_lagging_journal(&mut store, &owner, |store| {
        assert_eq!(store.generation_request_patch(&owner, patch).unwrap(), revision);
        store.generation_status(&owner.ticket).unwrap()
    });
    store.generation_cancel(&owner.ticket).unwrap();
    let late = metadata_patch(&store, vec![], Some(json!({"$late":true})));
    assert_error(store.generation_request_patch(&owner, late), "execution-closed");
    let status = store.generation_settle_stream_owned(&owner, TerminalDecision::Cancelled { reason: CancelReason::User }, None).unwrap();
    assert_eq!((status.phase, status.checkpoint.0), (Phase::Cancelled, 0));
    drop(store);
    let reopened = PersistentStore::open(directory.path()).unwrap();
    assert_eq!((reopened.revision().unwrap(), stored_rows(&reopened)), (revision, rows));
    assert!(effects_conversation(&reopened)["scriptstate"].get("$late").is_none());
}

#[test]
fn continued_script_patch_keeps_the_tail_reserved_and_replays_only_for_its_holder() {
    let mut messages = json!([
        {"role":"char","data":"Earlier","chatId":"shared"},
        {"role":"char","data":"Continue me","chatId":"shared","__keep":true}
    ]);
    let selected = messages.clone();
    messages[1]["responseVariants"] = json!({"groupId":"shared","selectedId":"shared:1","candidates":[
        {"id":"shared:0","messages":[{"role":"char","data":"Other","chatId":"other"}]},
        {"id":"shared:1","messages":selected}
    ]});
    for streaming in [false, true] {
        let database = super::preparation_tests::database(&json!({"root":{"useStreaming":streaming},"messages":messages}));
        let (_directory, mut store, mut intent) = super::preparation_tests::stored(&database);
        intent.mode = SendMode::Continue { used_continue_tokens: 0 };
        let (owner, _) = issued(&mut store, &intent);
        let mut script = GenerationScriptVariables::default();
        let mut rows = stored_rows(&store);
        rows[0]["__translation"] = json!("Earlier translation");
        rows[1]["responseVariants"]["candidates"][1]["messages"][0] = rows[0].clone();
        let variables = json!({"$seen":"Continue me"});
        let patch = metadata_patch(&store, vec![(0, rows[0].clone()), (1, rows[1].clone())], Some(variables.clone()));
        if !streaming {
            assert_error(store.generation_script_patch(&owner, patch, &mut script), "request-patch");
            continue;
        }
        let mut direct = patch.clone();
        let ConversationMutation::ReplaceRange { messages, .. } = &mut direct.conversations[1] else { unreachable!() };
        messages[0]["__keep"] = json!(false);
        messages[0]["responseVariants"]["candidates"][1]["messages"][1]["__keep"] = json!(false);
        assert_error(store.generation_script_patch(&owner, direct, &mut script), "request-patch");
        let mut foreign = patch.clone();
        foreign.conversation_id = "elsewhere".into();
        assert_error(store.generation_script_patch(&owner, foreign, &mut script), "stale-target");
        let revision = patch.expected_revision + 1;
        assert_eq!(store.generation_script_patch(&owner, patch.clone(), &mut script).unwrap(), revision);
        assert_eq!(store.generation_script_patch(&owner, patch.clone(), &mut script).unwrap(), revision);
        assert_error(store.generation_script_patch(&owner, patch.clone(), &mut GenerationScriptVariables::default()), "request-patch");
        store.generation_cancel(&owner.ticket).unwrap();
        assert_error(store.generation_script_patch(&owner, patch, &mut script), "execution-closed");
        assert_eq!(store.revision().unwrap(), revision);
        assert_eq!(stored_rows(&store), rows);
        assert_eq!(effects_conversation(&store)["scriptstate"], variables);
    }
}

#[test]
fn request_patch_rejects_protected_writes_and_an_older_revision_and_joins_a_foreign_edit() {
    let (_directory, mut store, intents) = owned_fixture(2);
    let (owner, _) = issued(&mut store, &intents[0]);
    let original = effects_conversation(&store);
    let mut row = original["message"][0].clone();
    row["__translation"] = json!("Translated");
    let valid = metadata_patch(&store, vec![(0, row.clone())], Some(json!({"$seen":true})));
    let set_patch = |request: &mut GenerationRequestPatch, index: usize, value: Option<Value>| {
        let ConversationMutation::ReplaceRange { patch, .. } = &mut request.conversations[index] else { unreachable!() };
        *patch = value.map(|value| serde_json::from_value(value).unwrap());
    };
    let mut overlap = valid.clone();
    overlap.conversations.insert(0, valid.conversations[0].clone());
    set_patch(&mut overlap, 0, None);
    let mut twice = metadata_patch(&store, vec![], Some(json!({"$seen":true})));
    twice.conversations.push(twice.conversations[0].clone());
    let mut field = valid.clone();
    set_patch(&mut field, 0, Some(json!({"set":[["note","Rewritten"]],"delete":[],"scriptstate":{"set":[["$seen",true]],"delete":[]}})));
    let mut removed = valid.clone();
    set_patch(&mut removed, 0, Some(json!({"set":[],"delete":["scriptstate"]})));
    let mut foreign = valid.clone();
    foreign.unit_mutations = vec![UnitMutation::Set {
        key: UnitKey::new(&["conversation","character","conversation-1","scriptstate"]).unwrap(), value: json!({"$seen":true}),
    }];
    let nested = metadata_patch(&store, vec![(0, row.clone())], Some(json!({"$seen":{"bad":true}})));
    let mut data = row.clone();
    data["data"] = json!("Rewritten");
    let rewrite = metadata_patch(&store, vec![(0, data)], None);
    for (case, invalid) in [("overlap", overlap), ("two patches", twice), ("other field", field), ("removed variables", removed),
        ("other chat", foreign), ("object variable", nested), ("message data", rewrite)] {
        let result = store.generation_request_patch(&owner, invalid);
        assert!(matches!(result, Err(StoreError::Validation { ref message }) if message == "native-generation:request-patch"), "{case}: {result:?}");
    }
    assert_eq!(effects_conversation(&store), original);
    assert_eq!(store.revision().unwrap(), valid.expected_revision);
    variable_map(&mut store, json!({"$foreign":"keep"}));
    assert!(matches!(store.generation_request_patch(&owner, valid), Err(StoreError::RevisionConflict { .. })));
    let mut edited = original["message"][0].clone();
    edited["data"] = json!("User edit");
    edit_effect_history(&mut store, 0, 1, vec![edited.clone()]);
    row["data"] = edited["data"].clone();
    let fresh = metadata_patch(&store, vec![(0, row)], None);
    let revision = store.revision().unwrap();
    assert_eq!(store.generation_request_patch(&owner, fresh).unwrap(), revision + 1);
    assert_eq!(store.generation_status(&owner.ticket).unwrap().phase, Phase::Running);
    edited["__translation"] = json!("Translated");
    assert_eq!(stored_rows(&store)[0], edited);
    assert_eq!(effects_conversation(&store)["scriptstate"], json!({"$foreign":"keep"}));
}

#[test]
fn tool_calls_recover_cancelled_without_output_and_keep_normalization() {
    let (_directory, mut store, ticket, original, witness) = projection_reserved(json!({
        "root":{"useStreaming":false}, "conversation":{"toolCalls":{"prior":{"response":[]}}}
    }));
    let (owner, lifecycle) = ready_owned_ticket(&mut store, &ticket);
    let records = tool_output_info().tool_calls;
    assert_error(store.generation_settle_owned_with_tools(&owner, failure(), &records), "dispatch-required");
    assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }));
    store.generation_cancel(&ticket).unwrap();
    let rows = stored_rows(&store);
    let revision = store.revision().unwrap();
    let cancel = TerminalDecision::Cancelled { reason: CancelReason::User };
    let committed = with_lagging_journal(&mut store, &owner, |store| {
        store.generation_settle_owned_with_tools(&owner, cancel.clone(), &records).unwrap()
    });
    assert_eq!(store.generation_effects_evidence(&ticket).unwrap(), None);
    assert_eq!(store.generation_recover(&ticket).unwrap(), committed);
    assert_eq!(store.generation_settle_owned_with_tools(&owner, cancel, &records).unwrap(), committed);
    assert_eq!((committed.phase, committed.checkpoint.0, committed.committed_revision), (Phase::Cancelled, 0, Some(revision + 1)));
    assert_eq!(execution(&store, &ticket).output_receipt, None);
    assert_eq!(stored_rows(&store), rows);
    assert_eq!(effects_conversation(&store)["toolCalls"], json!({"prior":{"response":[]}, "roll":records[1].1}), "cancelled tool records");
    let current = projection_lease(&mut store);
    assert_eq!(current.revision, revision + 1);
    assert_eq!(mapped(projected(&store, &ticket, &witness, &original, &current)).projected_revision, current.revision);
    let evidence = store.generation_effects_evidence(&ticket).unwrap().unwrap();
    let keys = send_effect_unit_keys(&store.generation_target(&ticket).unwrap()).unwrap();
    assert!(evidence.affected_unit_keys.contains(&keys.tool_calls.as_str().to_owned()), "cancelled tool proof");
    let receipt = evidence.receipts.iter().find(|receipt| receipt.revision == current.revision).unwrap();
    store.connection.execute("DELETE FROM lww_requests WHERE request_id=?1", [&receipt.request_id]).unwrap();
    assert_eq!(store.generation_effects_evidence(&ticket).unwrap(), None);
}

#[test]
fn tool_calls_cancel_after_unacknowledged_listener_write() {
    for (streaming, lost) in [(false, false), (true, false), (true, true)] {
        let (_directory, mut store, intent) = effects_fixture(json!({"root":{"useStreaming":streaming}}));
        let (owner, _) = issued(&mut store, &intent);
        let plan = variables_from_snapshot(&store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap(), &["seen"]);
        let records = tool_output_info().tool_calls;
        let revision = store.revision().unwrap();
        let rows = stored_rows(&store);
        with_lagging_journal(&mut store, &owner, |store| {
            assert!(matches!(store.generation_commit_listener(&owner, &plan, None, &records, &[]).unwrap(), ListenerCommit::Applied(None)));
            store.generation_status(&owner.ticket).unwrap()
        });
        let cancel = TerminalDecision::Cancelled { reason: CancelReason::Lifecycle };
        let settled = if lost {
            store.generation_settle_lost_with_tools(&owner, &records)
        } else if streaming {
            store.generation_settle_stream_owned_with_tools(&owner, cancel, None, &records)
        } else {
            store.generation_settle_owned_with_tools(&owner, cancel, &records)
        }.expect("settle with pending listener receipt");
        let phase = if lost { Phase::Interrupted } else { Phase::Cancelled };
        assert_eq!((settled.phase, settled.checkpoint.0, store.revision().unwrap()), (phase, 0, revision + 1));
        assert_eq!(execution(&store, &owner.ticket).output_receipt, None);
        let saved = effects_conversation(&store);
        assert_eq!(saved["message"], json!(rows));
        assert_eq!(saved["scriptstate"]["$seen"], "true");
        assert_eq!(saved["toolCalls"]["roll"], records[1].1);
        let proof = store.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
        let keys = send_effect_unit_keys(&intent.target).unwrap();
        for key in [keys.variables, keys.tool_calls] {
            assert!(proof.affected_unit_keys.iter().any(|affected| affected == key.as_str()));
        }
        assert_eq!(proof.receipts.iter().filter(|receipt| receipt.revision == revision + 1).count(), 1);
    }
}

#[test]
fn tool_calls_retry_a_rejected_write_and_recover_the_reserved_failure() {
    let (directory, mut store, intent) = effects_fixture(json!({"root":{"useStreaming":false}}));
    let (owner, _) = issued(&mut store, &intent);
    let records = tool_output_info().tool_calls;
    let before = effects_conversation(&store);
    let revision = store.revision().unwrap();
    lww::FAIL_INTENT_COMMIT.with(|slot| *slot.borrow_mut() = Some(Box::new(|| invalid("synthetic-rejection"))));
    assert_error(store.generation_settle_owned_with_tools(&owner, failure(), &records), "synthetic-rejection");
    assert_eq!((pending_intents(&store), effects_conversation(&store)), (0, before.clone()));
    assert!(!store.generation_status(&owner.ticket).unwrap().pending_commit);
    assert_eq!(store.generation_resolve_normalization(&owner.ticket).unwrap().status.phase, Phase::Running);
    assert_eq!(store.generation_effects_evidence(&owner.ticket).unwrap(), None);
    assert_eq!(store.generation_cancel(&owner.ticket).unwrap().phase, Phase::Running);

    lww::AFTER_INTENT_RESERVED.with(|slot| *slot.borrow_mut() = Some(Box::new(|| panic!("synthetic stop after reservation"))));
    assert!(catch_unwind(AssertUnwindSafe(|| store.generation_settle_owned_with_tools(&owner, failure(), &records))).is_err());
    assert!(store.generation_status(&owner.ticket).unwrap().pending_commit);
    assert_eq!(pending_intents(&store), 1);
    drop(store);
    let mut store = PersistentStore::open(directory.path()).unwrap();
    let settled = store.generation_recover(&owner.ticket).unwrap();
    assert_eq!(store.generation_recover(&owner.ticket).unwrap(), settled);
    assert_eq!((settled.phase, settled.checkpoint.0, store.revision().unwrap()), (Phase::Failed, 0, revision + 1));
    let after = effects_conversation(&store);
    assert_eq!(after["message"], before["message"]);
    assert_eq!(after["toolCalls"]["roll"], records[1].1, "failed tool records");
    let evidence = store.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
    let key = send_effect_unit_keys(&intent.target).unwrap().tool_calls;
    assert!(evidence.affected_unit_keys.contains(&key.as_str().to_owned()), "failed tool proof");
}

#[test]
fn tool_calls_share_the_staged_stream_receipt_through_stop_or_completion() {
    for stop in [true, false] {
        let (_directory, mut store, intents) = owned_fixture_with(1, &json!({"root":{"useStreaming":true}}));
        let (owner, _) = issued(&mut store, &intents[0]);
        let info = tool_output_info();
        let plan = PreparedVariablePlan::default();
        let revision = store.revision().unwrap();
        let offer = |store: &mut PersistentStore, sequence, rows| store.generation_offer_stream_output(
            &owner, &checkpoint(sequence, "Parsed."), &text_hash("Parsed."), &plan, &info, rows, &[]);
        let rows = CheckpointRows::FirstChoice { first: None, role: MessageRole::Char, variants: Vec::new() };
        let Some(OutputResolution::Committed(first)) = offer(&mut store, 1, rows).unwrap()
            else { panic!("uncommitted parser output") };
        assert_eq!(first.receipt_revision, revision + 1);
        assert_eq!(effects_conversation(&store)["toolCalls"]["roll"], info.tool_calls[1].1);
        let final_rows = |first| CheckpointRows::FinalChoices { first, role: MessageRole::Char, variants: Vec::new() };
        if stop {
            let closing = StreamClosing { variables: None, output: Some(partial_output("Preview.")), tool_calls: Vec::new() };
            store.generation_cancel_with_output(&owner.ticket, CancelReason::User, Some(&(owner.clone(), closing))).unwrap();
            assert_eq!(offer(&mut store, 2, final_rows(first.clone())).unwrap(), None);
        } else {
            let mut wrong = first.clone();
            wrong.receipt_revision += 1;
            assert_error(offer(&mut store, 2, final_rows(wrong)), "output-evidence-unavailable");
            let result = offer(&mut store, 2, final_rows(first.clone())).unwrap();
            assert!(matches!(result, Some(OutputResolution::Committed(receipt)) if receipt.source_sequence == 2));
        }
        let status = store.generation_settle_stream_owned_with_tools(&owner, normal(2, "Parsed."), None, &info.tool_calls).unwrap();
        let (phase, sequence) = if stop { (Phase::Cancelled, 1) } else { (Phase::Completed, 2) };
        assert_eq!((status.phase, status.checkpoint.0), (phase, sequence));
        assert_eq!(store.revision().unwrap(), revision + sequence as i64);
        assert_eq!(stored_rows(&store).last().unwrap()["data"], "Parsed.");
        let proof = store.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
        assert!(proof.affected_unit_keys.contains(&send_effect_unit_keys(&intents[0].target).unwrap().tool_calls.as_str().to_owned()));
        if !stop { assert!(proof.receipts.iter().any(|receipt| receipt.request_id == first.request_id)); }
    }
}

#[test]
fn tool_calls_survive_stop_while_the_streamed_tool_finishes() {
    for (preview, edit, existing) in [(true, false, false), (false, false, false), (true, true, false), (false, false, true)] {
        let mut calls = json!({"prior":{"response":[]}});
        if existing { calls["roll"] = tool_output_info().tool_calls.remove(0).1; }
        let (_directory, mut store, ticket, original, witness) = projection_reserved(json!({
            "root":{"useStreaming":true}, "conversation":{"toolCalls":calls}
        }));
        let (owner, lifecycle) = ready_owned_ticket(&mut store, &ticket);
        assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }));
        let mut info = tool_output_info();
        let records = info.tool_calls.clone();
        info.tool_calls.truncate(1);
        let output = preview.then(|| ClosingOutput { prepared_inlays: None, text: "Partial <tool_call>roll\u{f100}dice</tool_call>".into(), info });
        let closing = StreamClosing { variables: None, output, tool_calls: if preview { Vec::new() } else { records[..1].to_vec() } };
        let stopped = store.generation_cancel_with_output(&ticket, CancelReason::User, Some(&(owner.clone(), closing.clone()))).unwrap();
        assert_eq!((stopped.phase.clone(), stopped.checkpoint.0), (Phase::Running, u64::from(preview)));
        assert_eq!(effects_conversation(&store)["toolCalls"]["roll"], records[0].1, "acknowledged Stop record");
        let acknowledged = store.revision().unwrap();
        assert_eq!(store.generation_cancel_with_output(&ticket, CancelReason::User, Some(&(owner.clone(), closing.clone()))).unwrap(), stopped);
        assert_eq!(store.revision().unwrap(), acknowledged, "repeated Stop");
        assert_eq!(store.generation_resolve_normalization(&ticket).unwrap().status.phase, Phase::Running);
        let rows = stored_rows(&store);
        if edit {
            let key = send_effect_unit_keys(&store.generation_target(&ticket).unwrap()).unwrap().tool_calls;
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
                unit_mutations: Some(vec![UnitMutation::Set { key, value: json!({"edited":true}) }]), ..Default::default() }).unwrap();
        }
        let revision = store.revision().unwrap();
        let decision = TerminalDecision::Cancelled { reason: CancelReason::User };
        let status = store.generation_settle_stream_owned_with_tools(&owner, decision.clone(), closing.output.as_ref(), &records).unwrap();
        assert_eq!(stored_rows(&store), rows);
        let expected = if edit { json!({"edited":true, "roll":records[1].1}) } else { json!({"prior":{"response":[]}, "roll":records[1].1}) };
        assert_eq!(effects_conversation(&store)["toolCalls"], expected, "late Stop record");
        assert_eq!(store.generation_settle_stream_owned_with_tools(&owner, decision, closing.output.as_ref(), &records).unwrap(), status);
        assert_eq!((status.phase, store.revision().unwrap()), (Phase::Cancelled, revision + 1));
        let current = projection_lease(&mut store);
        assert_eq!(mapped(projected(&store, &ticket, &witness, &original, &current)).projected_revision, current.revision);
        let evidence = store.generation_effects_evidence(&ticket).unwrap().unwrap();
        assert!(evidence.receipts.iter().any(|receipt| receipt.revision == current.revision));
    }
}

#[test]
fn tool_calls_survive_lost_dispatch_with_or_without_a_preview() {
    for preview in [false, true] {
        let (directory, mut store, intents) = owned_fixture_with(1, &json!({"root":{"useStreaming":true}}));
        let (owner, lifecycle) = issued(&mut store, &intents[0]);
        let records = tool_output_info().tool_calls;
        if preview {
            let mut partial = partial_output("Earlier reply");
            assert!(store.generation_save_stream_partial(&owner, &lifecycle, 1, &partial, None).unwrap());
            partial.info.tool_calls = records[..1].to_vec();
            assert!(store.generation_save_stream_partial(&owner, &lifecycle, 2, &partial, None).unwrap());
        }
        let revision = store.revision().unwrap();
        let status = store.generation_settle_lost_with_tools(&owner, &records).unwrap();
        drop(store);
        let mut reopened = PersistentStore::open(directory.path()).unwrap();
        assert_eq!(reopened.generation_recover(&owner.ticket).unwrap(), status);
        assert_eq!((status.phase, status.checkpoint.0, reopened.revision().unwrap()), (Phase::Interrupted, u64::from(preview), revision + 1));
        assert_eq!(effects_conversation(&reopened)["toolCalls"]["roll"], records[1].1, "lost dispatch record");
        assert_eq!(execution(&reopened, &owner.ticket).dispatch_attempts, 1);
        if preview { assert_eq!(stored_rows(&reopened).last().unwrap()["data"], "Earlier reply"); }
    }
}

#[test]
fn tool_calls_join_an_intervening_edit_with_or_without_output() {
    let info = tool_output_info();
    for output in [false, true] {
        let (_directory, mut store, intent) = effects_fixture(json!({"root":{"useStreaming":false}}));
        let (owner, _) = issued(&mut store, &intent);
        let key = send_effect_unit_keys(&intent.target).unwrap().tool_calls;
        store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![
            UnitMutation::Set { key, value: json!({"other":{"edited":true}}) },
        ]), ..Default::default() }).unwrap();
        let revision = store.revision().unwrap();
        let status = if output {
            store.generation_checkpoint_with(&owner, &checkpoint(1, "reply"), Some(&info))
        } else {
            store.generation_settle_owned_with_tools(&owner, failure(), &info.tool_calls)
        }.unwrap();
        assert_eq!((status.phase, store.revision().unwrap()), (if output { Phase::Running } else { Phase::Failed }, revision + 1));
        let calls = &effects_conversation(&store)["toolCalls"];
        assert_eq!(calls["other"], json!({"edited":true}));
        // The second call has the same ID as the first.
        assert_eq!(calls["roll"], info.tool_calls[1].1);
    }
}

#[test]
fn journal_lagging_owned_output_resolves_once_from_its_receipt() {
    let (_directory, mut store, intents) = owned_fixture(1);
    let (owner, _) = issued(&mut store, &intents[0]);
    let rows = effects_conversation(&store)["message"].as_array().unwrap().len();
    let info = tool_output_info();
    let revision = store.revision().unwrap();
    let committed = checkpoint_with_lagging_journal_and_info(&mut store, &owner, &checkpoint(1, "committed"), Some(&info));
    let lagging = store.generation_record(&owner.ticket).unwrap();
    let attempt = lagging.attempt.clone().unwrap();
    assert_eq!(lagging.execution.unwrap().output_receipt, None);
    let receipts = receipt_count(&store);
    let expected = OutputReceipt { request_id: attempt.request_id, intent_digest: attempt.intent_digest,
        receipt_revision: committed.committed_revision.unwrap(), source_sequence: 1, output_hash: text_hash("committed") };
    assert_eq!(store.generation_resolve_output(&owner, 1, &text_hash("committed")).unwrap(), OutputResolution::Committed(expected.clone()));
    assert_eq!(execution(&store, &owner.ticket).output_receipt, Some(expected.clone()));
    let body = journal_body(&store);
    assert_eq!(store.generation_resolve_output(&owner, 1, &text_hash("committed")).unwrap(), OutputResolution::Committed(expected.clone()));
    assert_eq!(journal_body(&store), body);
    assert_eq!((store.revision().unwrap(), receipt_count(&store)), (committed.committed_revision.unwrap(), receipts));
    assert_eq!(effects_conversation(&store)["message"].as_array().unwrap().len(), rows + 1);
    // A retained tuple that disagrees with the actual receipt is an integrity failure, not evidence.
    store.connection.execute("UPDATE lww_requests SET digest=?2 WHERE request_id=?1", params![expected.request_id, "0".repeat(64)]).unwrap();
    assert_error(store.generation_resolve_output(&owner, 1, &text_hash("committed")), "receipt-integrity");
    assert_eq!(journal_body(&store), body);
    store.connection.execute("UPDATE lww_requests SET digest=?2 WHERE request_id=?1", params![expected.request_id, expected.intent_digest]).unwrap();
    assert_eq!(store.generation_settle_owned_with_tools(&owner, normal(1, "committed"), &info.tool_calls).unwrap().phase, Phase::Completed);
    assert_eq!(store.revision().unwrap(), revision + 1);
    assert_eq!(effects_conversation(&store)["toolCalls"]["roll"], info.tool_calls[1].1);
    let evidence = store.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
    let key = send_effect_unit_keys(&intents[0].target).unwrap().tool_calls;
    assert!(evidence.affected_unit_keys.contains(&key.as_str().to_owned()), "output tool proof");
    assert!(evidence.receipts.iter().all(|receipt| receipt.request_id != expected.request_id));

    // A normal decision admitted while its offer still lags is kept and completes once that offer resolves.
    let (_directory, mut store, intents) = owned_fixture(1);
    let (owner, _) = issued(&mut store, &intents[0]);
    checkpoint_with_lagging_journal(&mut store, &owner);
    assert!(store.generation_status(&owner.ticket).unwrap().pending_commit);
    assert_eq!(store.generation_settle_owned(&owner, normal(1, "committed")).unwrap().phase, Phase::Completed);
    assert_eq!(execution(&store, &owner.ticket).output_receipt.map(|receipt| receipt.source_sequence), Some(1));

    // A frozen output stays unresolved while its intent cannot replay, then is proven uncommitted once it never reached the library.
    let (_directory, mut store, intents) = owned_fixture(1);
    let (owner, _) = issued(&mut store, &intents[0]);
    let attempt = interrupt_after_reservation(&mut store, &owner);
    store.device_store().unwrap().connection().execute(
        "INSERT INTO lww_intent_failures(request_id,failures,error,quarantined) VALUES(?1,1,'synthetic',1)", [&attempt.request_id]).unwrap();
    let body = journal_body(&store);
    assert_eq!(store.generation_resolve_output(&owner, 1, &text_hash("recovered native text")).unwrap(), OutputResolution::Unresolved);
    assert_eq!(journal_body(&store), body);
    for table in ["lww_intent_failures", "lww_intents"] {
        store.device_store().unwrap().connection().execute(&format!("DELETE FROM {table} WHERE request_id=?1"), [&attempt.request_id]).unwrap();
    }
    // A decision admitted with a pending offer stays durable when that offer proves uncommitted, and recovery never completes it.
    assert_error(store.generation_settle_owned(&owner, normal(1, "recovered native text")), "output-evidence-unavailable");
    assert_eq!(execution(&store, &owner.ticket).terminal, Some(normal(1, "recovered native text")));
    assert!(!store.generation_status(&owner.ticket).unwrap().pending_commit);
    assert_eq!(store.generation_resolve_output(&owner, 1, &text_hash("recovered native text")).unwrap(), OutputResolution::Uncommitted);
    assert_eq!(execution(&store, &owner.ticket).output_receipt, None);
    assert_eq!(effects_conversation(&store)["message"].as_array().unwrap().len(), rows);
    assert_eq!(store.generation_recover(&owner.ticket).unwrap().phase, Phase::Running);
    let previous = store.generation_record(&owner.ticket).unwrap();
    let mut restarted = previous.clone();
    restarted.session = Some(uuid::Uuid::new_v4().to_string());
    store.generation_replace_record(&owner.ticket, &previous, &restarted).unwrap();
    assert_eq!(store.generation_recover(&owner.ticket).unwrap().phase, Phase::Interrupted);
}

#[test]
fn staged_continue_replaces_the_tail_once_with_output_history_edits() {
    use crate::native_generation::preparation_effects::PreparedMessages;
    let database = super::preparation_tests::database(&json!({
        "root":{"useStreaming":false}, "messages":[
            {"role":"user","chatId":"anchor","data":"Question."},
            {"role":"char","chatId":"original","data":"Original.","future":{"keep":true}}
        ]
    }));
    let (directory, mut store, mut intent) = super::preparation_tests::stored(&database);
    intent.mode = SendMode::Continue { used_continue_tokens: 0 };
    let (owner, _) = issued(&mut store, &intent);
    let mut rows = stored_rows(&store);
    let history = rows.clone();
    let info = partial_output("").info;
    let staged = store.generation_output_commit_with_variants(&owner, &checkpoint(1, "Original. More."),
        &PreparedVariablePlan::default(), &info, CheckpointRows::FirstChoice {
            first: None, role: MessageRole::Char, variants: Vec::new(),
        }).unwrap();
    let pending = stored_rows(&store);
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0], rows[0]);
    assert_eq!(pending[1]["chatId"], staged.message_id);
    assert_eq!(pending[1]["data"], "Original. More.");
    let first = execution(&store, &owner.ticket).output_receipt.unwrap();
    rows[0]["data"] = json!("Edited question.");
    rows[1]["data"] = json!("Original. Edited.");
    let plan = PreparedVariablePlan {
        messages: Some(PreparedMessages { base_count: 2, start: 0, base: history.clone(), rows: rows.clone(), origins: vec![Some(0), Some(1)], before: None }), ..Default::default()
    };
    store.generation_output_commit_with_variants(&owner, &checkpoint(2, "Original. Edited."), &plan, &info,
        CheckpointRows::FinalChoices { first, role: MessageRole::Char, variants: Vec::new() }).unwrap();
    assert_eq!(store.generation_settle_owned(&owner, normal(2, "Original. Edited.")).unwrap().phase, Phase::Completed);
    drop(store);
    let reopened = PersistentStore::open(directory.path()).unwrap();
    let saved = stored_rows(&reopened);
    assert_eq!(saved.len(), 2);
    assert_eq!(saved[0], rows[0]);
    assert_eq!(saved[1]["chatId"], staged.message_id);
    assert_eq!(saved[1]["generationInfo"]["generationId"], staged.message_id);
    assert_eq!(saved[1]["future"], rows[1]["future"]);
    assert_eq!(saved[1]["data"], "Original. Edited.");
}

#[test]
fn windowed_continue_recovers_the_replacement_and_only_maps_retained_normalized_ids() {
    use crate::native_generation::inputs::HistoryWindowRequest;
    let data = super::preparation_tests::database(&json!({ "messages": [
        {"role":"user","data":"Hidden.","chatId":"hidden","future":{"keep":true}},
        {"role":"char","data":"Reset.","chatId":"reset","disabled":"allBefore"},
        {"role":"user","data":"Question."},
        {"role":"char","data":"Original.","chatId":null,"future":{"row":"kept"}}
    ] }));
    let (directory, mut store, mut intent) = super::preparation_tests::stored(&data);
    intent.mode = SendMode::Continue { used_continue_tokens: 0 };
    intent.history_window = Some(HistoryWindowRequest { multiplier: 2.0 });
    let original = projection_lease(&mut store);
    let hidden = raw_window_prefix(&store, &intent.target, 2);
    let (owner, _) = issued(&mut store, &intent);
    let witness = service::capture_normalization_witness(&store, &owner.ticket, &original, &[2, 3]).unwrap();
    let dispatched = store.generation_status(&owner.ticket).unwrap();
    let continued = dispatched.continued_message_id.as_deref().unwrap();
    assert!(canonical_uuid(continued));
    let prior = effects_conversation(&store);
    assert_eq!(prior["message"][3]["chatId"], continued);
    let info = OutputInfo { model: "Synthetic model".into(), input_tokens: 4.into(), output_tokens: 7.into(),
        max_context: 200.into(), stage3: 1, stage4_started: None, prompt_info: None, tool_calls: Vec::new(), finish: Vec::new(), token_breakdown: None, empty: false };
    let output = checkpoint(1, "Original. More.");
    let committed = checkpoint_with_lagging_journal_and_info(&mut store, &owner, &output, Some(&info));
    assert!(store.generation_status(&owner.ticket).unwrap().pending_commit);
    let exact = store.generation_resolve_output(&owner, 1, &text_hash(&output.text)).unwrap();
    assert!(matches!(&exact, OutputResolution::Committed(receipt) if Some(receipt.receipt_revision) == committed.committed_revision));
    assert_eq!(store.generation_resolve_output(&owner, 1, &text_hash(&output.text)).unwrap(), exact);
    let settled = store.generation_settle_owned(&owner, normal(1, &output.text)).unwrap();
    assert_eq!(settled.phase, Phase::Completed);
    let current = projection_lease(&mut store);
    let proof = mapped(projected(&store, &owner.ticket, &witness, &original, &current));
    assert_eq!((proof.original_count, proof.current_count, proof.prefix_count), (4, 4, 3));
    assert_eq!(proof.rows.len(), 1);
    assert_eq!((proof.rows[0].original_index, proof.rows[0].current_index), (2, 2));
    assert_eq!(prior["message"][2]["chatId"], proof.rows[0].assigned_id);
    drop(store);
    let reopened = PersistentStore::open(directory.path()).unwrap();
    assert_eq!(reopened.generation_status(&owner.ticket).unwrap(), settled);
    assert_eq!(raw_window_prefix(&reopened, &intent.target, 2), hidden);
    let saved = effects_conversation(&reopened);
    let rows = saved["message"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[2], prior["message"][2]);
    assert_eq!(rows[3]["chatId"], settled.message_id);
    assert_eq!(rows[3]["generationInfo"]["generationId"], settled.message_id);
    assert_eq!(rows[3]["future"], prior["message"][3]["future"]);
    assert_eq!(rows[3]["data"], output.text);
}

#[test]
fn owned_cancel_and_output_linearize_at_segment_admission() {
    // An output segment admitted first commits, and the cancelled settlement retains it.
    let (_directory, mut store, intents) = owned_fixture(1);
    let (owner, _) = issued(&mut store, &intents[0]);
    let mut writer = store.open_native_job_store().unwrap();
    let mut cancellation = store.open_native_job_store().unwrap();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let writer_owner = owner.clone();
    let writing = thread::spawn(move || {
        lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
            entered_tx.send(()).unwrap(); release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        })));
        writer.generation_checkpoint(&writer_owner, &checkpoint(1, "admitted before cancel")).unwrap()
    });
    entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let (waiting_tx, waiting_rx) = mpsc::channel();
    let ticket = owner.ticket.clone();
    let cancelling = thread::spawn(move || {
        FINISH_WAITING_FOR_SEGMENT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || waiting_tx.send(()).unwrap())));
        cancellation.generation_cancel(&ticket).unwrap()
    });
    waiting_rx.recv_timeout(Duration::from_secs(10)).expect("cancellation did not wait for the admitted segment");
    release_tx.send(()).unwrap();
    let committed = writing.join().unwrap();
    let cancelled = cancelling.join().unwrap();
    assert_eq!((committed.checkpoint.0, cancelled.phase.clone(), cancelled.committed_revision), (1, Phase::Running, committed.committed_revision));
    assert_eq!(execution(&store, &owner.ticket).cancel, Some(CancelReason::User));
    assert!(matches!(store.generation_resolve_output(&owner, 1, &text_hash("admitted before cancel")).unwrap(), OutputResolution::Committed(_)));
    let settled = store.generation_settle_owned(&owner, normal(1, "admitted before cancel")).unwrap();
    assert_eq!((settled.phase, settled.committed_revision), (Phase::Cancelled, committed.committed_revision));
    assert_eq!(execution(&store, &owner.ticket).terminal, Some(TerminalDecision::Cancelled { reason: CancelReason::User }));
    assert_eq!(effects_conversation(&store)["message"].as_array().unwrap().last().unwrap()["data"], "admitted before cancel");

    // A decision admitted first closes the later output segment before any write.
    let (_directory, mut store, intents) = owned_fixture(1);
    let (owner, _) = issued(&mut store, &intents[0]);
    store.generation_cancel(&owner.ticket).unwrap();
    let (before, revision, saved) = (journal_body(&store), store.revision().unwrap(), effects_conversation(&store));
    assert_error(store.generation_checkpoint(&owner, &checkpoint(1, "after cancel")), "execution-closed");
    assert_eq!((journal_body(&store), store.revision().unwrap()), (before, revision));
    assert_eq!(store.generation_resolve_output(&owner, 1, &text_hash("after cancel")).unwrap(), OutputResolution::Uncommitted);
    assert_eq!(store.generation_settle_owned(&owner, normal(1, "after cancel")).unwrap().phase, Phase::Cancelled);
    assert_eq!(effects_conversation(&store), saved);
}

#[test]
fn streamed_closing_and_final_effects_follow_ticket_gate_order() {
    use crate::native_generation::preparation_effects::buffered_response_variables;
    use risunest_ir::{stage::Effect, Text, Value as Ir};
    use risunest_prompt::response::ResponseEffect;

    type Hold = (mpsc::Sender<()>, mpsc::Receiver<()>);
    for cancel_first in [true, false] {
        let (directory, mut store, intents) = owned_fixture(1);
        let (owner, _) = issued(&mut store, &intents[0]);
        let current = store.generation_owned_response_snapshot(&owner).unwrap().unwrap().0;
        let budget = plan_budget();
        let plan = buffered_response_variables(&current, vec![ResponseEffect::Conversation(Effect::ChatVariable {
            name: Text::from_str("streamCompleted", &budget).unwrap(),
            value: Ir::Text(Text::from_str("yes", &budget).unwrap()),
        })], Some(current.history.total())).unwrap();
        let revision = store.revision().unwrap();
        let before = effects_conversation(&store);
        let same_text = "Same visible text.";
        let info = OutputInfo { model: "Synthetic model".into(), input_tokens: 3.into(), output_tokens: 2.into(),
            max_context: 200.into(), stage3: 0, stage4_started: None, prompt_info: None, tool_calls: Vec::new(), finish: Vec::new(), token_breakdown: None, empty: false };
        let closing = StreamClosing { variables: None, output: Some(ClosingOutput { prepared_inlays: None, text: same_text.into(), info: info.clone() }), tool_calls: Vec::new() };
        let first_store = store.open_native_job_store().unwrap();
        let second_store = store.open_native_job_store().unwrap();
        let contender = {
            let owner = owner.clone();
            Arc::new(move |mut store: PersistentStore, cancel: bool, hold: Option<Hold>| {
                if let Some((entered, release)) = hold {
                    BEFORE_CHECKPOINT_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
                        entered.send(()).unwrap();
                        release.recv_timeout(Duration::from_secs(10)).unwrap();
                    })));
                }
                if cancel {
                    let status = store.generation_cancel_with_output(&owner.ticket, CancelReason::Plugin,
                        Some(&(owner.clone(), closing.clone()))).unwrap();
                    assert_eq!(status.checkpoint.0, 1);
                    None
                } else {
                    let checkpoint = checkpoint(1, same_text);
                    let terminal = OutputInfo { stage3: 7, finish: vec![Some("length".into())], ..info.clone() };
                    store.generation_offer_stream_output(&owner, &checkpoint, &text_hash(same_text), &plan, &terminal,
                        CheckpointRows::Reply { role: MessageRole::Char, variants: Vec::new() }, &[]).unwrap()
                }
            })
        };
        let (entered, waiting) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let first = {
            let contender = contender.clone();
            thread::spawn(move || contender(first_store, cancel_first, Some((entered, released))))
        };
        waiting.recv_timeout(Duration::from_secs(10)).expect("first contender did not enter its output write");
        let (started, ready) = mpsc::channel();
        let second = thread::spawn(move || {
            started.send(()).unwrap();
            contender(second_store, !cancel_first, None)
        });
        ready.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(store.revision().unwrap(), revision);
        release.send(()).unwrap();
        let first = first.join().unwrap();
        let second = second.join().unwrap();
        if cancel_first {
            assert!(first.is_none() && second.is_none(), "a closing receipt is not a terminal receipt");
        } else {
            assert!(matches!(first, Some(OutputResolution::Committed(_))));
            assert!(second.is_none());
        }
        let status = store.generation_settle_stream_owned(&owner, normal(1, same_text), None).unwrap();
        assert_eq!((status.phase, status.checkpoint.0, status.committed_revision), (Phase::Cancelled, 1, Some(revision + 1)));
        let reopened = PersistentStore::open(directory.path()).unwrap();
        let evidence = execution(&reopened, &owner.ticket);
        assert_eq!((evidence.dispatch_attempts, evidence.cancel, evidence.terminal),
            (1, Some(CancelReason::Plugin), Some(TerminalDecision::Cancelled { reason: CancelReason::Plugin })));
        let conversation = effects_conversation(&reopened);
        let rows = conversation["message"].as_array().unwrap();
        let earlier = before["message"].as_array().unwrap();
        assert_eq!(rows.len(), earlier.len() + 1);
        assert_eq!(&rows[..earlier.len()], earlier);
        assert_eq!(rows.last().unwrap()["data"], same_text);
        let info = &rows.last().unwrap()["generationInfo"];
        assert_eq!(info["stageTiming"]["stage3"], if cancel_first { 0 } else { 7 });
        // A partial reply does not say why it ended.
        assert_eq!([&info["stopReason"], &info["truncated"]].map(Value::clone),
            if cancel_first { [Value::Null, Value::Null] } else { [json!("length"), json!(true)] });
        assert_eq!(conversation["scriptstate"]["$streamCompleted"].as_str(), (!cancel_first).then_some("yes"));
        assert_eq!(reopened.revision().unwrap(), revision + 1);
    }
}

#[test]
fn streamed_closing_partial_receipt_alone_closes_the_late_terminal_offer() {
    for lost_acknowledgement in [false, true] {
        let (_directory, mut store, intents) = owned_fixture(1);
        let (owner, _) = issued(&mut store, &intents[0]);
        let revision = store.revision().unwrap();
        let same_text = "Same visible text.";
        let info = OutputInfo { model: "Synthetic model".into(), input_tokens: 3.into(), output_tokens: 2.into(),
            max_context: 200.into(), stage3: 0, stage4_started: None, prompt_info: None, tool_calls: Vec::new(), finish: Vec::new(), token_breakdown: None, empty: false };
        let closing = ClosingOutput { prepared_inlays: None, text: same_text.into(), info: info.clone() };
        let checkpoint = checkpoint(1, same_text);
        if lost_acknowledgement {
            checkpoint_with_lagging_journal_and_info(&mut store, &owner, &checkpoint, Some(&info));
            let pending = store.generation_status(&owner.ticket).unwrap();
            assert_eq!((pending.checkpoint.0, pending.pending_commit), (0, true));
        } else {
            // The preview record is durable and the cancel decision has not reached the journal.
            let gate = segment_gate(&owner.ticket).unwrap();
            let _segment = gate.lock().unwrap();
            let previous = store.generation_record(&owner.ticket).unwrap();
            assert_eq!(store.generation_close_output_held(&owner, previous, &closing).unwrap().checkpoint, 1);
        }
        assert_eq!(execution(&store, &owner.ticket).cancel, None);
        let terminal = OutputInfo { stage3: 7, ..info };
        for rows in [
            CheckpointRows::Reply { role: MessageRole::Char, variants: Vec::new() },
            CheckpointRows::FirstChoice { first: None, role: MessageRole::Char, variants: Vec::new() },
        ] {
            assert!(store.generation_offer_stream_output(&owner, &checkpoint, &text_hash(same_text),
                &PreparedVariablePlan::default(), &terminal, rows, &[]).unwrap().is_none(), "lost acknowledgement: {lost_acknowledgement}");
        }
        assert_eq!(store.generation_resolve_stream_output(&owner, 1, &text_hash(same_text), true).unwrap(), None);
        let status = store.generation_settle_stream_owned(&owner, TerminalDecision::Cancelled { reason: CancelReason::User }, Some(&closing)).unwrap();
        assert_eq!((status.phase, status.checkpoint.0, status.committed_revision), (Phase::Cancelled, 1, Some(revision + 1)));
        let conversation = effects_conversation(&store);
        let reply = conversation["message"].as_array().unwrap().last().unwrap();
        assert_eq!((&reply["data"], &reply["generationInfo"]["stageTiming"]["stage3"]), (&json!(same_text), &json!(0)));
        assert_eq!(store.revision().unwrap(), revision + 1);
    }
}

#[test]
fn streamed_closing_resolves_an_unsubmitted_terminal_attempt_before_saving() {
    let (_directory, mut store, intents) = owned_fixture(1);
    let (owner, _) = issued(&mut store, &intents[0]);
    let previous = store.generation_record(&owner.ticket).unwrap();
    let revision = store.revision().unwrap();
    let mut pending = previous.clone();
    let request_id = uuid::Uuid::new_v4().to_string();
    pending.attempt = Some(Attempt { request_id: request_id.clone(), intent_digest: text_hash("synthetic write"),
        expected_revision: revision, kind: AttemptKind::Output { sequence: 1, output_hash: text_hash("Never submitted."), tool_calls: false },
        edited_count: None, edited_tail: None, reroll_rows: None, joined: None, continued_hash: None, settles_memory: false, supa_memory_written: false, hypa_v2_written: false, hypa_v3_written: false, records_written: Vec::new(), reply_place: None });
    store.generation_replace_record(&owner.ticket, &previous, &pending).unwrap();

    let info = OutputInfo { model: "Synthetic model".into(), input_tokens: 3.into(), output_tokens: 2.into(),
        max_context: 200.into(), stage3: 0, stage4_started: None, prompt_info: None, tool_calls: Vec::new(), finish: Vec::new(), token_breakdown: None, empty: false };
    let preview = "Last published text.";
    let status = store.generation_cancel_with_output(&owner.ticket, CancelReason::Edit, Some(&(owner.clone(),
        StreamClosing { variables: None, output: Some(ClosingOutput { prepared_inlays: None, text: preview.into(), info }), tool_calls: Vec::new() }))).unwrap();
    assert_eq!((status.checkpoint.0, status.pending_commit, status.committed_revision), (1, false, Some(revision + 1)));
    let final_status = store.generation_settle_stream_owned(&owner, normal(1, "Never submitted."), None).unwrap();
    assert_eq!((final_status.phase, final_status.checkpoint.0), (Phase::Cancelled, 1));
    let evidence = execution(&store, &owner.ticket);
    let receipt = evidence.output_receipt.unwrap();
    assert_ne!(receipt.request_id, request_id);
    assert_eq!((receipt.output_hash, evidence.dispatch_attempts), (text_hash(preview), 1));
    assert_eq!(effects_conversation(&store)["message"].as_array().unwrap().last().unwrap()["data"], preview);
    assert_eq!(store.revision().unwrap(), revision + 1);
}

const FIRST_GRAPH: &str = r#"[{"name":"A","summary":"first","connections":[]}]"#;
const SECOND_GRAPH: &str = r#"[{"name":"A","summary":"first","connections":[]},{"name":"B","summary":"second","connections":[]}]"#;

fn graph_stream_closing(preview: bool, remember: bool, second: bool) -> StreamClosing {
    let mut tool_calls = Vec::new();
    if remember {
        let call = |id: &str, name: &str, summary: &str| (id.to_owned(), json!({
            "call":{"id":id,"name":"writeMemory","arg":json!({"name":name,"summary":summary}).to_string()},
            "response":[{"type":"text","text":format!("Memory entry \"{name}\" written successfully.")}]
        }));
        tool_calls.push(call("write_a", "A", "first"));
        if second { tool_calls.push(call("write_b", "B", "second")); }
    }
    let output = preview.then(|| {
        let mut output = partial_output("Saved before restart.");
        output.info.tool_calls = std::mem::take(&mut tool_calls);
        output
    });
    let graph = if second { SECOND_GRAPH } else { FIRST_GRAPH };
    let variables = PreparedVariablePlan {
        original: [("$graphmem_graph".into(), None)].into(),
        assignments: vec![("graphmem_graph".into(), json!(graph))], ..Default::default()
    };
    StreamClosing { output, tool_calls, variables: Some(Arc::new(variables)) }
}

#[test]
fn streamed_graph_stop_keeps_late_writes_without_replaying_or_overwriting_edits() {
    for (preview, remember, second, edit) in [
        (true, true, false, false), (false, true, false, false),
        (true, false, false, false), (false, false, false, false),
        (true, true, true, false), (false, false, true, false), (false, true, true, true),
    ] {
        let (_directory, mut store, intents) = owned_fixture_with(1, &json!({"root":{"useStreaming":true}}));
        let (owner, _) = issued(&mut store, &intents[0]);
        let closing = graph_stream_closing(preview, remember, false);
        store.generation_cancel_with_output(&owner.ticket, CancelReason::User, Some(&(owner.clone(), closing.clone()))).unwrap();
        let before = effects_conversation(&store);
        assert_eq!(before["scriptstate"]["$graphmem_graph"], FIRST_GRAPH);
        if edit {
            let key = send_effect_unit_keys(&intents[0].target).unwrap().variables;
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
                unit_mutations: Some(vec![UnitMutation::Set { key, value: json!({"$graphmem_graph":"[]"}) }]), ..Default::default() }).unwrap();
        }
        let revision = store.revision().unwrap();
        let late = graph_stream_closing(false, remember, second);
        let status = store.generation_settle_stream_tool_effects(&owner, TerminalDecision::Cancelled { reason: CancelReason::User },
            closing.output.as_ref(), late.records(), late.variables.as_deref()).unwrap();
        let after = effects_conversation(&store);
        assert_eq!(after["message"], before["message"]);
        assert_eq!(status.phase, Phase::Cancelled);
        assert_eq!(after["scriptstate"]["$graphmem_graph"], if edit { "[]" } else if second { SECOND_GRAPH } else { FIRST_GRAPH }, "late graph");
        if remember && second {
            assert_eq!(after["toolCalls"]["write_b"], late.records()[1].1);
        } else {
            assert_eq!(after["toolCalls"], before["toolCalls"]);
        }
        assert_eq!(store.revision().unwrap(), revision + i64::from(second), "Stop graph committed once");
    }

    // A listener resets the graph to the original value. A previously published snapshot still carries writeMemory.
    for (preview, remember) in [(true, true), (false, true), (true, false), (false, false)] {
        let (_directory, mut store, intent) = effects_fixture(json!({
            "root":{"useStreaming":true}, "conversation":{"scriptstate":{"$graphmem_graph":"[]"}}
        }));
        let (owner, _) = issued(&mut store, &intent);
        let mut closing = graph_stream_closing(preview, remember, false);
        let graph = Arc::make_mut(closing.variables.as_mut().unwrap());
        graph.original.insert("$graphmem_graph".into(), Some(json!("[]")));
        let mut listener = graph.clone();
        listener.assignments.push(("graphmem_graph".into(), json!("[]")));
        assert!(matches!(store.generation_commit_listener(&owner, &listener, None, closing.records(), &[]).unwrap(),
            ListenerCommit::Applied(None)));
        let revision = store.revision().unwrap();
        store.generation_cancel_with_output(&owner.ticket, CancelReason::User, Some(&(owner.clone(), closing.clone()))).unwrap();
        let settled = store.generation_settle_stream_tool_effects(&owner, TerminalDecision::Cancelled { reason: CancelReason::User },
            closing.output.as_ref(), closing.records(), closing.variables.as_deref()).unwrap();
        let saved = effects_conversation(&store);
        assert_eq!(saved["scriptstate"]["$graphmem_graph"], "[]", "listener reset, preview={preview}, remember={remember}");
        assert_eq!(saved["toolCalls"].get("write_a"), closing.records().first().map(|(_, call)| call));
        assert_eq!((settled.phase, settled.checkpoint.0, store.revision().unwrap()), (Phase::Cancelled, u64::from(preview), revision + i64::from(preview)));
    }
}

#[test]
fn streamed_closing_acknowledged_stop_recovers_cancelled_in_a_fresh_process() {
    const TEST: &str = "streamed_closing_acknowledged_stop_recovers_cancelled_in_a_fresh_process";
    // Preview, whether to remember the GraphMem call (None for plain text), and plugin stream opening.
    let cases = [
        (true, None, false), (false, None, false), (false, None, true),
        (true, Some(true), false), (false, Some(true), false),
        (true, Some(false), false), (false, Some(false), false),
    ];
    if let Some(root) = restart_root(TEST) {
        let mut store = PersistentStore::open(&root).unwrap();
        let revision = store.revision().unwrap();
        let journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
        assert_eq!(journal.records.len(), cases.len());
        let with_output = effects_conversation(&store);
        assert_eq!(with_output["message"].as_array().unwrap().last().unwrap()["data"], "Saved before restart.");
        for ((sequence, record), (preview, remember, _)) in journal.records.into_iter().zip(cases) {
            let ticket = Ticket { epoch: journal.epoch.clone(), sequence: sequence.into() };
            assert_ne!(record.session.as_deref(), Some(runtime_session_id()));
            let issued = record.execution.unwrap().dispatch_id.expect("the provider request was already issued");
            let status = store.generation_recover(&ticket).unwrap();
            assert_eq!((status.phase, status.checkpoint.0), (Phase::Cancelled, u64::from(preview)));
            let recovered = execution(&store, &ticket);
            assert_eq!((recovered.dispatch_id, recovered.dispatch_attempts, recovered.cancel),
                (Some(issued), 1, Some(CancelReason::User)));
            assert_eq!(recovered.output_receipt.is_some(), preview);
            let chat = store.read_conversation(&record.target.character_id, &record.target.conversation_id, None).unwrap().unwrap().value;
            if preview {
                assert_eq!(chat["message"].as_array().unwrap().last().unwrap()["data"], "Saved before restart.");
            }
            if let Some(remember) = remember {
                assert_eq!(chat["scriptstate"]["$graphmem_graph"], FIRST_GRAPH, "recovered Stop graph, preview={preview}");
                let evidence = store.generation_effects_evidence(&ticket).unwrap().unwrap();
                let keys = send_effect_unit_keys(&record.target).unwrap();
                if let Some(receipt) = recovered.output_receipt {
                    assert_eq!(Some(receipt.receipt_revision), status.committed_revision);
                } else {
                    assert!(evidence.receipts.iter().any(|receipt| Some(receipt.revision) == status.committed_revision));
                }
                if remember || !preview {
                    assert!(evidence.affected_unit_keys.contains(&keys.variables.as_str().to_owned()));
                }
                if remember {
                    assert_eq!(chat["toolCalls"]["write_a"], graph_stream_closing(false, true, false).records()[0].1);
                    assert!(evidence.affected_unit_keys.contains(&keys.tool_calls.as_str().to_owned()));
                } else {
                    assert!(chat["toolCalls"].get("write_a").is_none());
                }
            }
        }
        assert_eq!(store.revision().unwrap(), revision);
        return;
    }
    let (directory, mut store, intents) = owned_fixture_with(cases.len(), &json!({"root":{"useStreaming":true}}));
    for (intent, (preview, remember, plugin)) in intents.iter().zip(cases) {
        let (owner, lifecycle) = ready_owned(&mut store, intent);
        // Only the GraphMem cases start with a recorded stream. A plugin chooses delivery when it replies.
        let DispatchClaim::Issued { dispatch_id: dispatch, .. } =
            store.generation_claim_target(&owner, &lifecycle, None, remember.is_some(), false).unwrap() else { panic!("dispatch not issued") };
        let revision = store.revision().unwrap();
        let status = if plugin {
            // Stop after the plugin opened a stream but before the owner installed its live output.
            assert!(store.generation_mark_stream(&owner, &lifecycle, &dispatch).unwrap());
            store.generation_cancel(&owner.ticket).unwrap()
        } else {
            let closing = match remember {
                Some(remember) => graph_stream_closing(preview, remember, false),
                None => StreamClosing { output: preview.then(|| partial_output("Saved before restart.")), tool_calls: Vec::new(), variables: None },
            };
            store.generation_cancel_with_output(&owner.ticket, CancelReason::User, Some(&(owner.clone(), closing))).unwrap()
        };
        assert_eq!((status.phase, status.checkpoint.0), (Phase::Running, u64::from(preview)));
        assert_eq!(store.revision().unwrap(), revision + i64::from(preview || remember.is_some()));
    }
    drop(store);
    run_in_restarted_process(TEST, directory.path());
}

const SCRIPT_GRAPH: &str = r#"[{"name":"S","summary":"script","connections":[]}]"#;

fn graph_names(chat: &Value) -> Vec<String> {
    let graph: Value = serde_json::from_str(chat["scriptstate"]["$graphmem_graph"].as_str().unwrap()).unwrap();
    graph.as_array().unwrap().iter().map(|entry| entry["name"].as_str().unwrap().to_owned()).collect()
}

// Another writer stored an entry before the Stop. The settle after it writes the graph again, with what a running tool added.
#[test]
fn the_settle_after_a_stop_keeps_the_graph_entry_of_another_writer() {
    for (preview, second) in [(true, false), (false, false), (true, true), (false, true)] {
        let (_directory, mut store, intents) = owned_fixture_with(1, &json!({"root":{"useStreaming":true}}));
        let (owner, _) = issued(&mut store, &intents[0]);
        variable_map(&mut store, json!({"$graphmem_graph":SCRIPT_GRAPH}));
        let closing = graph_stream_closing(preview, true, false);
        store.generation_cancel_with_output(&owner.ticket, CancelReason::User, Some(&(owner.clone(), closing.clone()))).unwrap();
        assert_eq!(graph_names(&effects_conversation(&store)), ["S", "A"], "at the Stop, preview={preview}");
        let late = graph_stream_closing(false, true, second);
        store.generation_settle_stream_tool_effects(&owner, TerminalDecision::Cancelled { reason: CancelReason::User },
            closing.output.as_ref(), late.records(), late.variables.as_deref()).unwrap();
        assert_eq!(graph_names(&effects_conversation(&store)), if second { &["S", "A", "B"][..] } else { &["S", "A"] }, "preview={preview}");
    }
}

// The saved text of a stopped or lost stream carries the graph of its last save.
#[test]
fn a_restart_keeps_the_graph_entries_of_the_reply_and_what_another_writer_changed() {
    const TEST: &str = "a_restart_keeps_the_graph_entries_of_the_reply_and_what_another_writer_changed";
    let cases: [(bool, bool, &[&str]); 3] = [(false, false, &["S", "A", "B"]), (true, false, &["S", "A"]), (true, true, &[])];
    if let Some(root) = restart_root(TEST) {
        let mut store = PersistentStore::open(&root).unwrap();
        let journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
        for ((sequence, record), (stop, cleared, names)) in journal.records.into_iter().zip(cases) {
            store.generation_recover(&Ticket { epoch: journal.epoch.clone(), sequence: sequence.into() }).unwrap();
            let chat = store.read_conversation(&record.target.character_id, &record.target.conversation_id, None).unwrap().unwrap().value;
            assert_eq!(graph_names(&chat), names, "stop={stop}, cleared={cleared}");
            assert_eq!(chat["message"].as_array().unwrap().last().unwrap()["data"], "Saved before restart.");
        }
        return;
    }
    let (directory, mut store, intents) = owned_fixture_with(cases.len(), &json!({"root":{"useStreaming":true}}));
    for (intent, (stop, cleared, _)) in intents.iter().zip(cases) {
        let key = send_effect_unit_keys(&intent.target).unwrap().variables;
        let set_graph = |store: &mut PersistentStore, graph: &str| store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
            unit_mutations: Some(vec![UnitMutation::Set { key: key.clone(), value: json!({"$graphmem_graph":graph}) }]), ..Default::default() }).unwrap();
        let closing = |preview, second| {
            let mut closing = graph_stream_closing(preview, true, second);
            Arc::make_mut(closing.variables.as_mut().unwrap()).original.insert("$graphmem_graph".into(), Some(json!("[]")));
            closing
        };
        set_graph(&mut store, "[]");
        let (owner, lifecycle) = issued(&mut store, intent);
        let save = |store: &mut PersistentStore, sequence, saved: StreamClosing|
            assert!(store.generation_save_stream_partial(&owner, &lifecycle, sequence, saved.output.as_ref().unwrap(), saved.variables.as_deref()).unwrap());
        save(&mut store, 1, closing(true, false));
        set_graph(&mut store, SCRIPT_GRAPH);
        if stop { store.generation_cancel_with_output(&owner.ticket, CancelReason::User, Some(&(owner.clone(), closing(false, false)))).unwrap(); }
        else { save(&mut store, 2, closing(true, true)); }
        if cleared { set_graph(&mut store, "[]"); }
    }
    drop(store);
    run_in_restarted_process(TEST, directory.path());
}

// Another writer stored an entry before Stop, and a write that was in flight ends after it.
#[test]
fn review_stop_keeps_the_entry_of_another_writer_when_a_late_write_extends_the_graph() {
    let mut found = Vec::new();
    for preview in [true, false] {
        let (_directory, mut store, intents) = owned_fixture_with(1, &json!({"root":{"useStreaming":true}}));
        let (owner, _) = issued(&mut store, &intents[0]);
        variable_map(&mut store, json!({"$graphmem_graph":SCRIPT_GRAPH}));
        let closing = graph_stream_closing(preview, true, false);
        store.generation_cancel_with_output(&owner.ticket, CancelReason::User, Some(&(owner.clone(), closing.clone()))).unwrap();
        let first = graph_names(&effects_conversation(&store));
        let late = graph_stream_closing(false, true, true);
        store.generation_settle_stream_tool_effects(&owner, TerminalDecision::Cancelled { reason: CancelReason::User },
            closing.output.as_ref(), late.records(), late.variables.as_deref()).unwrap();
        found.push((preview, first, graph_names(&effects_conversation(&store))));
    }
    println!("REVIEW stop: {found:?}");
    for (preview, first, last) in found {
        assert_eq!(first, ["S", "A"], "at Stop, preview={preview}");
        assert_eq!(last, ["S", "A", "B"], "after the late write, preview={preview}");
    }
}

// The same late write settled again, as after a lost answer.
#[test]
fn review_a_repeated_settle_adds_no_entry_twice() {
    for preview in [true, false] {
        let (_directory, mut store, intents) = owned_fixture_with(1, &json!({"root":{"useStreaming":true}}));
        let (owner, _) = issued(&mut store, &intents[0]);
        variable_map(&mut store, json!({"$graphmem_graph":SCRIPT_GRAPH}));
        let closing = graph_stream_closing(preview, true, false);
        store.generation_cancel_with_output(&owner.ticket, CancelReason::User, Some(&(owner.clone(), closing.clone()))).unwrap();
        println!("REVIEW at stop: {:?}", graph_names(&effects_conversation(&store)));
        for _ in 0..2 {
            let _ = store.generation_settle_stream_tool_effects(&owner, TerminalDecision::Cancelled { reason: CancelReason::User },
                closing.output.as_ref(), closing.records(), closing.variables.as_deref());
        }
        assert_eq!(graph_names(&effects_conversation(&store)), ["S", "A"], "preview={preview}");
    }
}

// The process ends while the reply streams, after another writer stored an entry of its own.
#[test]
fn review_a_restart_keeps_the_entries_of_the_reply_and_of_another_writer() {
    const TEST: &str = "review_a_restart_keeps_the_entries_of_the_reply_and_of_another_writer";
    if let Some(root) = restart_root(TEST) {
        let mut store = PersistentStore::open(&root).unwrap();
        let journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
        for sequence in journal.records.into_keys() {
            let ticket = Ticket { epoch: journal.epoch.clone(), sequence: sequence.into() };
            for _ in 0..2 { store.generation_recover(&ticket).unwrap(); }
        }
        let chat = effects_conversation(&store);
        assert_eq!(graph_names(&chat), ["S", "A", "B"]);
        assert_eq!(chat["message"].as_array().unwrap().last().unwrap()["data"], "Saved before restart.");
        return;
    }
    let (directory, mut store, intents) = owned_fixture_with(1, &json!({"root":{"useStreaming":true}}));
    let (owner, lifecycle) = issued(&mut store, &intents[0]);
    let first = graph_stream_closing(true, true, false);
    assert!(store.generation_save_stream_partial(&owner, &lifecycle, 1, first.output.as_ref().unwrap(), first.variables.as_deref()).unwrap());
    variable_map(&mut store, json!({"$graphmem_graph":SCRIPT_GRAPH}));
    let second = graph_stream_closing(true, true, true);
    assert!(store.generation_save_stream_partial(&owner, &lifecycle, 2, second.output.as_ref().unwrap(), second.variables.as_deref()).unwrap());
    drop(store);
    run_in_restarted_process(TEST, directory.path());
}

fn review_graph(names: &str) -> Value {
    json!(format!("[{}]", names.chars().map(|name| {
        let summary = match name { 'A' => "first", 'B' => "second", _ => "script" };
        format!(r#"{{"name":"{name}","summary":"{summary}","connections":[]}}"#)
    }).collect::<Vec<_>>().join(",")))
}

// What another writer stored before the Stop, what it changed after it, and what a tool still running then added.
#[test]
fn review_every_change_around_a_stop() {
    let mut table = Vec::new();
    for (before, after, other, wanted) in [
        ("S", "", false, "SA"), ("ST", "", false, "STA"), ("A", "", false, "A"), ("SAT", "", false, "SAT"), ("AA", "", false, "AA"),
        ("S", "SAT", false, "SAT"), ("S", "S", false, "S"), ("S", "A", false, "A"), ("S", "-", false, "-"), ("S", "", true, "SA"),
        ("", "-", false, "-"), ("", "AT", false, "AT"), ("", "", true, "A"),
    ] {
        for preview in [true, false] {
            for second in [false, true] {
                let (_directory, mut store, intents) = owned_fixture_with(1, &json!({"root":{"useStreaming":true}}));
                let (owner, _) = issued(&mut store, &intents[0]);
                if !before.is_empty() { variable_map(&mut store, json!({"$graphmem_graph":review_graph(before)})); }
                let closing = graph_stream_closing(preview, true, false);
                store.generation_cancel_with_output(&owner.ticket, CancelReason::User, Some(&(owner.clone(), closing.clone()))).unwrap();
                let stop = graph_names(&effects_conversation(&store)).concat();
                if !after.is_empty() { variable_map(&mut store, json!({"$graphmem_graph":review_graph(after.trim_matches('-'))})); }
                if other {
                    let mut state = effects_conversation(&store)["scriptstate"].clone();
                    state["$other"] = json!("changed");
                    variable_map(&mut store, state);
                }
                let late = graph_stream_closing(false, true, second);
                for _ in 0..2 {
                    let _ = store.generation_settle_stream_tool_effects(&owner, TerminalDecision::Cancelled { reason: CancelReason::User },
                        closing.output.as_ref(), late.records(), late.variables.as_deref());
                }
                let chat = effects_conversation(&store);
                let last = graph_names(&chat).concat();
                let calls = chat["toolCalls"].as_object().map_or(0, serde_json::Map::len);
                table.push((before, after, other, preview, second, stop, last, calls, wanted));
            }
        }
    }
    for row in &table { println!("REVIEW around: {row:?}"); }
    for (before, after, other, preview, second, _, last, _, wanted) in table {
        let wanted = wanted.trim_matches('-');
        let own = last.strip_suffix('B').filter(|_| second).unwrap_or(&last);
        assert_eq!(own, wanted, "before={before} after={after} other={other} preview={preview} second={second}");
    }
}

// The process ends at every step, and the next one recovers each send twice.
#[test]
fn review_a_restart_at_every_step() {
    const TEST: &str = "review_a_restart_at_every_step";
    // Steps: 1 save of A, 2 another writer, 3 save of A and B, 4 Stop, 5 a change after the Stop, 6 settle.
    let cases: [(&str, u8, &str, &str); 13] = [
        ("ST", 2, "", "STA"), ("ST", 3, "", "STAB"), ("ST", 4, "", "STAB"), ("ST", 5, "STABU", "STABU"), ("ST", 5, "STB", "STB"),
        ("ST", 5, "-", ""), ("ST", 5, "=", "STAB"), ("ST", 6, "", "STAB"), ("ST", 6, "STABU", "STABU"), ("A", 3, "", "AB"), ("A", 4, "", "AB"),
        ("ABS", 4, "", "ABS"), ("", 5, "-", ""),
    ];
    if let Some(root) = restart_root(TEST) {
        let mut store = PersistentStore::open(&root).unwrap();
        let journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
        let mut table = Vec::new();
        for ((sequence, record), case) in journal.records.into_iter().zip(cases) {
            let ticket = Ticket { epoch: journal.epoch.clone(), sequence: sequence.into() };
            let mut phase = None;
            for _ in 0..2 { phase = Some(store.generation_recover(&ticket).unwrap().phase); }
            let chat = store.read_conversation(&record.target.character_id, &record.target.conversation_id, None).unwrap().unwrap().value;
            let text = chat["message"].as_array().unwrap().last().unwrap()["data"].clone();
            table.push((case, graph_names(&chat).concat(), phase, text));
        }
        for row in &table { println!("REVIEW restart: {row:?}"); }
        for ((before, step, after, wanted), found, _, text) in table {
            assert_eq!(found, wanted, "before={before} step={step} after={after}");
            assert_eq!(text, "Saved before restart.");
        }
        return;
    }
    let (directory, mut store, intents) = owned_fixture_with(cases.len(), &json!({"root":{"useStreaming":true}}));
    for (intent, (before, step, after, _)) in intents.iter().zip(cases) {
        let key = send_effect_unit_keys(&intent.target).unwrap().variables;
        let set = |store: &mut PersistentStore, value: Value| store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
            unit_mutations: Some(vec![UnitMutation::Set { key: key.clone(), value }]), ..Default::default() }).unwrap();
        let closing = |second| {
            let mut closing = graph_stream_closing(true, true, second);
            Arc::make_mut(closing.variables.as_mut().unwrap()).original.insert("$graphmem_graph".into(), Some(json!("[]")));
            closing
        };
        set(&mut store, json!({"$graphmem_graph":"[]"}));
        let (owner, lifecycle) = issued(&mut store, intent);
        let save = |store: &mut PersistentStore, sequence, saved: StreamClosing|
            assert!(store.generation_save_stream_partial(&owner, &lifecycle, sequence, saved.output.as_ref().unwrap(), saved.variables.as_deref()).unwrap());
        save(&mut store, 1, closing(false));
        if !before.is_empty() { set(&mut store, json!({"$graphmem_graph":review_graph(before)})); }
        if step >= 3 { save(&mut store, 2, closing(true)); }
        if step >= 4 { store.generation_cancel_with_output(&owner.ticket, CancelReason::User, Some(&(owner.clone(), closing(true)))).unwrap(); }
        if step >= 5 && !after.is_empty() {
            let graph = if after == "=" { review_graph("STAB") } else { review_graph(after.trim_matches('-')) };
            let mut value = json!({"$graphmem_graph":graph});
            if after == "=" { value["$other"] = json!("changed"); }
            set(&mut store, value);
        }
        if step >= 6 {
            let last = closing(true);
            store.generation_settle_stream_tool_effects(&owner, TerminalDecision::Cancelled { reason: CancelReason::User },
                last.output.as_ref(), last.records(), last.variables.as_deref()).unwrap();
        }
    }
    drop(store);
    run_in_restarted_process(TEST, directory.path());
}

fn partial_output(text: &str) -> ClosingOutput {
    ClosingOutput { prepared_inlays: None, text: text.into(), info: OutputInfo { model: "Synthetic stream model".into(),
        input_tokens: 3.into(), output_tokens: 2.into(), max_context: 200.into(), stage3: 13, stage4_started: None,
        prompt_info: Some(partial_prompt_info()), tool_calls: Vec::new(), finish: Vec::new(), token_breakdown: None, empty: false } }
}

fn partial_prompt_info() -> Value { json!({"promptName":"Synthetic preset","promptToggles":[{"key":"Flag","value":"ON"}]}) }

// A partial saved before these fields existed reads, and one without them is still written as it was.
#[test]
fn output_info_without_finish_reasons_and_a_token_breakdown_keeps_its_saved_form() {
    let saved = json!({"model":"Synthetic model","input_tokens":3,"output_tokens":2,"max_context":200,"stage3":1});
    let info: OutputInfo = serde_json::from_value(saved.clone()).unwrap();
    assert_eq!((info.finish.len(), info.token_breakdown.as_ref()), (0, None));
    assert_eq!(serde_json::to_value(&info).unwrap(), saved);
}

#[test]
fn streamed_continue_reopens_each_paid_round_and_accepts_one_child_per_request() {
    let mut rows = json!([
        {"role":"user","data":"Question.","chatId":"question"},
        {"role":"char","data":"First","chatId":"reply","time":123,"future":{"keep":true},
            "promptInfo":{"promptName":"Original"},"generationInfo":{"generationId":"original","model":"Earlier",
                "stageTiming":{"stage1":3,"stage2":5,"stage3":7,"stage4":9}}}
    ]);
    let database = super::preparation_tests::database(&json!({
        "root":{"useStreaming":true,"autoContinueMinTokens":100},"messages":rows
    }));
    let (directory, mut store, mut intent) = super::preparation_tests::stored(&database);
    intent.mode = SendMode::Continue { used_continue_tokens: 0 };
    let (mut owner, _) = issued(&mut store, &intent);
    let mut requests = std::collections::HashSet::new();
    for (text, carry, reason) in [("First one", Some(2), Some("length")), ("First one two", Some(4), None), ("First one two three.", None, Some("stop"))] {
        let start = std::time::Instant::now() - std::time::Duration::from_millis(100);
        let info = OutputInfo { stage4_started: Some(start), finish: vec![reason.map(str::to_owned)], ..partial_output(text).info };
        let hash = text_hash(text);
        assert!(matches!(store.generation_offer_stream_output(&owner, &checkpoint(1, text), &hash,
            &PreparedVariablePlan::default(), &info, CheckpointRows::Reply { role: MessageRole::Char, variants: Vec::new() }, &[]).unwrap(),
            Some(OutputResolution::Committed(_))));
        let follow_up = carry.map(|used_continue_tokens| FollowUp::Continue { used_continue_tokens, unfinished: false });
        let settled = store.generation_settle_stream_owned(&owner, TerminalDecision::Normal {
            sequence: 1, output_hash: hash, follow_up, resend_chat: false,
        }, None).unwrap();
        assert_eq!((settled.phase.clone(), settled.follow_up), (Phase::Completed, follow_up));
        assert_eq!(settled.continued_message_id.as_deref(), Some("reply"));
        assert!(canonical_uuid(&settled.message_id) && requests.insert(settled.message_id.clone()));
        drop(store);
        store = PersistentStore::open(directory.path()).unwrap();
        assert_eq!(store.generation_status(&owner.ticket).unwrap(), settled);
        // The message takes over the information of the reply that extends it, and keeps the rest.
        let saved = effects_conversation(&store);
        let timing = &saved["message"][1]["generationInfo"]["stageTiming"];
        assert!((100..=u64::try_from(start.elapsed().as_millis()).unwrap()).contains(&timing["stage4"].as_u64().unwrap()));
        rows[1]["data"] = json!(text);
        rows[1]["promptInfo"] = partial_prompt_info();
        rows[1]["generationInfo"] = json!({"model":"Synthetic stream model","generationId":settled.message_id,"inputTokens":3,"outputTokens":2,
            "maxContext":200,"stageTiming":{"stage1":timing["stage1"],"stage2":0,"stage3":13,"stage4":timing["stage4"]}});
        if let Some(reason) = reason {
            rows[1]["generationInfo"]["stopReason"] = json!(reason);
            rows[1]["generationInfo"]["truncated"] = json!(reason == "length");
        }
        assert_eq!(saved["message"], rows);

        let Some(used_continue_tokens) = carry else { break };
        intent.target.expected_revision = store.revision().unwrap();
        intent.mode = SendMode::Continue { used_continue_tokens };
        let (ticket, ..) = store.generation_reserve_ollama(&intent, Some(&owner.ticket)).unwrap();
        assert!(matches!(store.generation_reserve_ollama(&intent, Some(&owner.ticket)),
            Err(GenerationError::Store(StoreError::Validation { ref message })) if message == "native-generation:auto-continue-parent"));
        let (child, lifecycle) = ready_owned_ticket(&mut store, &ticket);
        assert!(matches!(store.generation_claim_dispatch(&child, &lifecycle).unwrap(), DispatchClaim::Issued { .. }));
        owner = child;
    }
}

#[test]
fn streamed_continue_recovers_only_the_current_user_tail_and_keeps_the_prefix_before_data() {
    const TEST: &str = "streamed_continue_recovers_only_the_current_user_tail_and_keeps_the_prefix_before_data";
    let rows = json!([{"role":"user","data":"Start","chatId":"prior","time":321,"future":{"keep":true},
        "generationInfo":{"generationId":"earlier","stopReason":"length","truncated":true,"stageTiming":{"stage1":1,"stage2":2,"stage3":3,"stage4":4}}}]);
    if let Some(root) = restart_root(TEST) {
        let mut store = PersistentStore::open(&root).unwrap();
        let journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
        assert_eq!(journal.records.len(), 5);
        for (sequence, record) in journal.records {
            let ticket = Ticket { epoch: journal.epoch.clone(), sequence: sequence.into() };
            let conversation = &record.target.conversation_id;
            let (phase, checkpoint, text) = match conversation.as_str() {
                // The message changed after the response read it.
                "conversation" | "conversation-4" => (Phase::Stale, 0, "Edited"),
                "conversation-1" => (Phase::Interrupted, 1, "Start partial"),
                "conversation-2" => (Phase::Cancelled, 1, "Start stopped"),
                "conversation-3" => (Phase::Interrupted, 0, "Start"),
                _ => panic!("unexpected conversation"),
            };
            let recovered = store.generation_recover(&ticket).unwrap();
            assert_eq!((recovered.phase, recovered.checkpoint.0), (phase, checkpoint));
            assert_eq!(recovered.continued_message_id.as_deref(), Some("prior"));
            assert!(store.generation_stream_partial(&ticket).unwrap().is_none());
            let stored = store.read_conversation("character", conversation, None).unwrap().unwrap().value["message"].clone();
            let mut expected = rows.clone();
            expected[0]["data"] = json!(text);
            // A saved part of the reply comes with the information of its generation.
            if checkpoint == 1 {
                expected[0]["promptInfo"] = partial_prompt_info();
                expected[0]["generationInfo"] = json!({"model":"Synthetic stream model","generationId":record.message_id,"inputTokens":3,"outputTokens":2,
                    "maxContext":200,"stageTiming":{"stage1":stored[0]["generationInfo"]["stageTiming"]["stage1"],"stage2":0,"stage3":13,"stage4":0}});
            }
            assert_eq!(stored, expected);
        }
        return;
    }
    let (directory, mut store, intents) = owned_fixture_with(5, &json!({"root":{"useStreaming":true},"messages":rows}));
    for (index, mut intent) in intents.into_iter().enumerate() {
        intent.mode = SendMode::Continue { used_continue_tokens: 0 };
        let (owner, lifecycle) = issued(&mut store, &intent);
        let partial = partial_output("Start partial");
        if index == 3 {
            assert!(!store.generation_begin_batch_stream(&owner, &lifecycle, &partial.info).unwrap());
            assert!(store.generation_stream_partial(&owner.ticket).unwrap().is_none());
            continue;
        }
        store.generation_live_response_snapshot(&owner, None).unwrap().unwrap();
        assert!(store.generation_save_stream_partial(&owner, &lifecycle, 1, &partial, None).unwrap());
        if matches!(index, 0 | 4) {
            let mut edited = rows[0].clone();
            edited["data"] = json!("Edited");
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
                conversations: Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(),
                    conversation_id: intent.target.conversation_id.clone(), start: 0, delete_count: 1, messages: vec![edited],
                    conversation: None, configured_index: None, patch: None }]), ..Default::default() }).unwrap();
            if index == 4 { assert!(store.generation_save_stream_partial(&owner, &lifecycle, 2, &partial_output("Start late"), None).unwrap()); }
        } else if index == 2 {
            let closing = StreamClosing { output: Some(partial_output("Start stopped")), tool_calls: Vec::new(), variables: None };
            store.generation_cancel_with_output(&owner.ticket, CancelReason::User, Some(&(owner.clone(), closing))).unwrap();
        }
    }
    drop(store);
    run_in_restarted_process(TEST, directory.path());
}

#[test]
fn a_restart_recovers_the_newest_saved_stream_output() {
    const TEST: &str = "a_restart_recovers_the_newest_saved_stream_output";
    const LATEST: &str = "Latest processed reply ✨\n안녕하세요\n<tool_call>roll\u{f100}dice</tool_call>";
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum GraphCase { Remember, Forget, Edited, Sibling, Delete, Replay }
    use GraphCase::*;
    let cases = [
        (Phase::Interrupted, Some(LATEST), None),
        (Phase::Interrupted, Some(""), None),
        (Phase::Interrupted, None, None),
        (Phase::Interrupted, Some("after edit"), None),
        (Phase::Interrupted, Some("already committed"), None),
        // The Stop kept no text of its own, so the last saved one stays.
        (Phase::Cancelled, Some("earlier preview"), None),
        (Phase::Interrupted, Some("Parsed reply."), None),
        (Phase::Interrupted, Some("Saved before restart."), Some(Remember)),
        (Phase::Interrupted, Some("Saved before restart."), Some(Forget)),
        (Phase::Interrupted, Some("Saved before restart."), Some(Edited)),
        (Phase::Interrupted, Some("Saved before restart."), Some(Sibling)),
        (Phase::Interrupted, Some("Saved before restart."), Some(Delete)),
        (Phase::Interrupted, Some("Saved before restart."), Some(Replay)),
        (Phase::Cancelled, None, None),
    ];
    let long_model = "x".repeat(64 * 1024 + 1);
    if let Some(root) = restart_root(TEST) {
        let mut store = PersistentStore::open(&root).unwrap();
        let revision = store.revision().unwrap();
        let journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
        let mut recovered = Vec::new();
        assert_eq!(journal.records.len(), cases.len());
        for ((sequence, record), (phase, text, case)) in journal.records.into_iter().zip(cases) {
            let ticket = Ticket { epoch: journal.epoch.clone(), sequence: sequence.into() };
            assert_ne!(record.session.as_deref(), Some(runtime_session_id()));
            let dispatch = record.execution.as_ref().unwrap().dispatch_id.clone();
            let status = if text == Some(LATEST) {
                service::cancel_generation(&mut store, &ticket).unwrap()
            } else {
                store.generation_recover(&ticket).unwrap()
            };
            assert_eq!((status.phase.clone(), status.checkpoint.0), (phase, u64::from(text.is_some())), "graph={case:?}");
            assert!(!status.pending_commit);
            assert!(store.generation_stream_partial(&ticket).unwrap().is_none());
            let execution = execution(&store, &ticket);
            assert_eq!((execution.dispatch_id, execution.dispatch_attempts), (dispatch, 1));
            assert_eq!(execution.terminal, record.execution.unwrap().terminal);
            let rows = store.read_conversation(&record.target.character_id, &record.target.conversation_id, None).unwrap().unwrap().value;
            if text == Some(LATEST) {
                assert_eq!(rows["toolCalls"]["roll"], tool_output_info().tool_calls[1].1, "interrupted marker record");
            } else if text == Some("Parsed reply.") {
                assert_eq!(rows["scriptstate"]["$listener"], "true");
                assert_eq!(rows["scriptstate"]["$parsed"], "true");
                assert_eq!(rows["toolCalls"]["roll"], tool_output_info().tool_calls[1].1);
                let receipt = execution.output_receipt.unwrap();
                assert_eq!((receipt.source_sequence, receipt.output_hash), (1, text_hash("Parsed reply.")));
                assert_eq!(Some(receipt.receipt_revision), status.committed_revision);
            }
            if let Some(case) = case {
                let remember = case != Forget;
                let graph = &rows["scriptstate"]["$graphmem_graph"];
                if matches!(case, Sibling | Delete | Replay) {
                    assert_eq!(rows["scriptstate"]["$plugin"], true);
                }
                if case == Edited {
                    assert_eq!(graph, "[]", "concurrent edit survives restart");
                } else if case == Delete {
                    assert!(rows["scriptstate"].get("$graphmem_graph").is_none(), "plugin deletion survives restart");
                } else {
                    assert_eq!(graph, SECOND_GRAPH, "recovered stream graph, case={case:?}");
                }
                if remember {
                    for (key, call) in graph_stream_closing(false, true, true).records() {
                        assert_eq!(&rows["toolCalls"][key.as_str()], call, "recovered {key}");
                    }
                } else {
                    assert!(rows["toolCalls"].get("write_a").is_none() && rows["toolCalls"].get("write_b").is_none());
                }
            }
            let rows = rows["message"].as_array().unwrap();
            if text == Some("after edit") { assert_eq!(rows[0]["data"], "edited before restart"); }
            assert_eq!(rows.len() as i64, record.fence.count + i64::from(record.checkpoint == 0 && text.is_some()));
            if let Some(text) = text {
                let row = rows.last().unwrap();
                assert_eq!((row["data"].as_str(), row["chatId"].as_str()), (Some(text), Some(status.message_id.as_str())));
                assert_eq!(row["role"], "char");
                if record.checkpoint == 0 {
                    let model = if record.target.conversation_id == "conversation" { &long_model } else { "Synthetic stream model" };
                    assert!(row["generationInfo"]["model"].as_str() == Some(model));
                    assert_eq!(row["generationInfo"]["inputTokens"], 3);
                    assert_eq!(row["generationInfo"]["outputTokens"], 2);
                    assert_eq!(row["generationInfo"]["maxContext"], 200);
                    assert_eq!(row["generationInfo"]["stageTiming"]["stage3"], 13);
                    assert_eq!(row["promptInfo"], partial_prompt_info());
                }
            }
            recovered.push((ticket, status));
        }
        assert_eq!(store.revision().unwrap(), revision + 10);
        drop(store);
        let mut reopened = PersistentStore::open(&root).unwrap();
        for (ticket, status) in recovered {
            assert_eq!(reopened.generation_recover(&ticket).unwrap(), status);
        }
        assert_eq!(reopened.revision().unwrap(), revision + 10);
        return;
    }

    let (directory, mut store, intents) = owned_fixture_with(cases.len(), &json!({"root":{"useStreaming":true}}));
    for (index, (intent, (_, text, case))) in intents.iter().zip(cases).enumerate() {
        let set_graph = |store: &mut PersistentStore, value: Value| {
            let key = send_effect_unit_keys(&intent.target).unwrap().variables;
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
                unit_mutations: Some(vec![UnitMutation::Set { key, value: json!({"$graphmem_graph":value}) }]), ..Default::default() }).unwrap();
        };
        let remember = case.map(|case| case != Forget);
        let original = if matches!(case, Some(Sibling | Delete | Replay)) { json!("[]") } else { Value::Null };
        if remember == Some(true) { set_graph(&mut store, original.clone()); }
        let (owner, lifecycle) = ready_owned(&mut store, intent);
        let revision = store.revision().unwrap();
        assert!(!store.generation_save_stream_partial(&owner, &lifecycle, 1, &partial_output("before dispatch"), None).unwrap());
        let DispatchClaim::Issued { .. } = store.generation_claim_dispatch(&owner, &lifecycle).unwrap() else { panic!("dispatch refused") };
        if index != 2 {
            let before_outbox = store.lww_read_outbox(store.lww_binding_authority().unwrap(), 1000).unwrap().entries;
            let before_device = store.device_store_mut().unwrap().read_local_setting_rows().unwrap();
            let before_chat = store.read_conversation(&intent.target.character_id, &intent.target.conversation_id, None).unwrap().unwrap().value;
            let partial = partial_output(if matches!(index, 1 | 13) { "" } else { "earlier preview" });
            let wrong_owner = Owner { token: uuid::Uuid::new_v4().to_string(), ..owner.clone() };
            assert!(!store.generation_save_stream_partial(&wrong_owner, &lifecycle, 1, &partial, None).unwrap());
            assert!(!store.generation_save_stream_partial(&owner, &uuid::Uuid::new_v4().to_string(), 1, &partial, None).unwrap());
            assert!(store.generation_save_stream_partial(&owner, &lifecycle, 1, &partial, None).unwrap());
            assert!(!store.generation_save_stream_partial(&owner, &lifecycle, 2, &partial, None).unwrap());
            if index == 0 {
                let mut latest = partial_output(LATEST);
                latest.info.model = long_model.clone();
                latest.info.tool_calls = tool_output_info().tool_calls;
                assert!(store.generation_save_stream_partial(&owner, &lifecycle, 3, &latest, None).unwrap());
                assert!(!store.generation_save_stream_partial(&owner, &lifecycle, 2, &partial, None).unwrap());
                assert_eq!(store.generation_stream_partial(&owner.ticket).unwrap(), Some((3, LATEST.into())));
                let scratch = tempfile::tempdir().unwrap();
                let sections = store.device_store_mut().unwrap().capture_backup_sections(
                    &[risunest_external_storage_format::section::SectionKind::LocalSettings], scratch.path(),
                ).unwrap();
                assert_eq!(sections[0].len(), before_device.len() as u64);
            } else if let Some(remember) = remember {
                // With tool history disabled, only the graph changes between the two checkpoints.
                for (sequence, second) in [(3, false), (4, true)] {
                    let mut snapshot = graph_stream_closing(true, remember, second);
                    if remember {
                        let plan = Arc::make_mut(snapshot.variables.as_mut().unwrap());
                        plan.original.insert("$graphmem_graph".into(), Some(original.clone()));
                    }
                    assert!(store.generation_save_stream_partial(&owner, &lifecycle, sequence,
                        snapshot.output.as_ref().unwrap(), snapshot.variables.as_deref()).unwrap());
                    if case == Some(Replay) { break; }
                }
            }
            assert_eq!(store.revision().unwrap(), revision);
            assert_eq!(store.lww_read_outbox(store.lww_binding_authority().unwrap(), 1000).unwrap().entries, before_outbox);
            assert_eq!(store.device_store_mut().unwrap().read_local_setting_rows().unwrap(), before_device);
            assert!(store.device_store().unwrap().read_setting(&stream_partial_key(&owner.ticket)).is_err());
            let mut peer = store.open_native_job_store().unwrap();
            let in_progress = peer.generation_recover(&owner.ticket).unwrap();
            assert_eq!((in_progress.phase, in_progress.checkpoint.0, peer.revision().unwrap()), (Phase::Running, 0, revision));
            assert_eq!(peer.read_conversation(&intent.target.character_id, &intent.target.conversation_id, None).unwrap().unwrap().value, before_chat);
        }
        if case == Some(Edited) {
            set_graph(&mut store, json!("[]"));
        } else if let Some(edit @ (Sibling | Delete | Replay)) = case {
            let mut value = json!({"$plugin":true});
            if edit == Sibling { value["$graphmem_graph"] = original; }
            if edit == Replay { value["$graphmem_graph"] = json!(FIRST_GRAPH); }
            let patch = GenerationRequestPatch {
                request_id: uuid::Uuid::new_v4().to_string(), expected_revision: revision,
                character_id: intent.target.character_id.clone(), conversation_id: intent.target.conversation_id.clone(),
                unit_mutations: vec![UnitMutation::Set { key: send_effect_unit_keys(&intent.target).unwrap().variables, value }],
                conversations: vec![],
            };
            assert_eq!(store.generation_request_patch(&owner, patch.clone()).unwrap(), revision + 1);
            if edit == Replay {
                // A replay of the first receipt must not retire a later writeMemory checkpoint.
                let mut newer = graph_stream_closing(true, true, true);
                let plan = Arc::make_mut(newer.variables.as_mut().unwrap());
                plan.original.insert("$graphmem_graph".into(), Some(json!(FIRST_GRAPH)));
                assert!(store.generation_save_stream_partial(&owner, &lifecycle, 4,
                    newer.output.as_ref().unwrap(), newer.variables.as_deref()).unwrap());
                assert_eq!(store.generation_request_patch(&owner, patch).unwrap(), revision + 1);
            }
        } else if index == 3 {
            let target = &intent.target;
            let mut row = store.read_conversation(&target.character_id, &target.conversation_id, None).unwrap().unwrap().value["message"][0].clone();
            row["data"] = json!("edited before restart");
            store.commit(&WorkingSetCommit { expected_revision: revision,
                conversations: Some(vec![ConversationMutation::ReplaceRange {
                    character_id: target.character_id.clone(), conversation_id: target.conversation_id.clone(),
                    start: 0, delete_count: 1, messages: vec![row], conversation: None, configured_index: None, patch: None,
                }]), ..Default::default() }).unwrap();
            assert!(store.generation_save_stream_partial(&owner, &lifecycle, 2, &partial_output("after edit"), None).unwrap());
        } else if index == 4 {
            store.generation_checkpoint(&owner, &checkpoint(1, "already committed")).unwrap();
            assert!(!store.generation_save_stream_partial(&owner, &lifecycle, 2, &partial_output("after output"), None).unwrap());
            let receipt = execution(&store, &owner.ticket).output_receipt.unwrap();
            let plan = PreparedVariablePlan::default();
            assert_error(store.generation_commit_listener(&owner, &plan, None, &[], &[]), "checkpoint-sequence");
            assert_error(store.generation_commit_listener(&owner, &plan, Some((&receipt, "late")), &[], &[]), "checkpoint-sequence");
        } else if matches!(index, 5 | 13) {
            store.generation_cancel_with_output(&owner.ticket, CancelReason::User, Some(&(owner.clone(), StreamClosing { variables: None, output: None, tool_calls: Vec::new() }))).unwrap();
            assert!(!store.generation_save_stream_partial(&owner, &lifecycle, 2, &partial_output("after stop"), None).unwrap());
            assert!(matches!(store.generation_commit_listener(&owner, &PreparedVariablePlan::default(), None, &[], &[]).unwrap(),
                ListenerCommit::Closed));
        } else if index == 6 {
            let snapshot = store.generation_owned_response_snapshot(&owner).unwrap().unwrap().0;
            let listener = variables_from_snapshot(&snapshot, &["listener"]);
            let info = tool_output_info();
            assert!(matches!(store.generation_commit_listener(&owner, &listener, None, &info.tool_calls, &[]).unwrap(), ListenerCommit::Applied(None)));
            let plan = variables_from_snapshot(&snapshot, &["parsed"]);
            let parsed = checkpoint(1, "Parsed reply.");
            let rows = CheckpointRows::FirstChoice { first: None, role: MessageRole::Char, variants: Vec::new() };
            let offered = store.generation_offer_stream_output(&owner, &parsed, &text_hash(&parsed.text), &plan, &info, rows, &[]).unwrap();
            assert!(matches!(offered, Some(OutputResolution::Committed(_))));
        }
    }
    drop(store);
    run_in_restarted_process(TEST, directory.path());
}

#[test]
fn stream_partial_is_pruned_with_its_ticket_and_after_live_settlement() {
    let (_directory, mut store, intents) = owned_fixture_with(2, &json!({
        "root":{"useStreaming":true,"mistralKey":"synthetic-mistral-key"},
        "preset":{"fallbackModels":{"model":["","mistral-small-latest","ollama-hosted"]}}
    }));
    let (owner, lifecycle) = issued(&mut store, &intents[0]);
    let partial = partial_output("preview");
    let first = execution(&store, &owner.ticket).dispatch_id.unwrap();
    let has_new_trigger = |card: &Value| card["triggerscript"][0]["comment"] == "Fallback";
    let (DispatchClaim::Issued { dispatch_id: buffered, .. }, active) =
        store.generation_claim_target_with_card(&owner, &lifecycle, Some(&first), false, false, has_new_trigger).unwrap()
        else { panic!("buffered fallback refused") };
    assert!(!active);
    assert!(!store.generation_save_stream_partial(&owner, &lifecycle, 1, &partial, None).unwrap());
    assert_error(store.generation_claim_target(&owner, &lifecycle, Some(&first), true, false), "stale-dispatch");
    store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(),
        unit_mutations: Some(vec![UnitMutation::Set {
            key: UnitKey::new(&["character", "character", "triggerscript"]).unwrap(),
            value: json!([{"type":"request","comment":"Fallback","conditions":[],"effect":[
                {"type":"v2SetRequestState","index":"0","indexType":"value","value":"Updated","valueType":"value","indent":0}
            ]}]),
        }]), ..Default::default() }).unwrap();
    let (DispatchClaim::Issued { dispatch_id: streamed, .. }, active) =
        store.generation_claim_target_with_card(&owner, &lifecycle, Some(&buffered), true, false, has_new_trigger).unwrap()
        else { panic!("streamed fallback refused") };
    assert!(active, "the switch must see the request trigger added after the preceding dispatch");
    assert!(store.generation_save_stream_partial(&owner, &lifecycle, 1, &partial, None).unwrap());
    assert_error(store.generation_claim_target(&owner, &lifecycle, Some(&streamed), false, false), "retry-output-offered");
    let orphan = Ticket { epoch: uuid::Uuid::new_v4().to_string(), sequence: owner.ticket.sequence };
    store.device_store().unwrap().connection().execute(
        "INSERT INTO device_settings(key,value) SELECT ?1,value FROM device_settings WHERE key=?2",
        [stream_partial_key(&orphan), stream_partial_key(&owner.ticket)],
    ).unwrap();
    let mut intent = intents[0].clone();
    intent.target.expected_revision = store.revision().unwrap();
    service::reserve_ollama(&mut store, &intent).unwrap();
    assert!(store.generation_stream_partial(&orphan).unwrap().is_none());
    assert_eq!(store.generation_stream_partial(&owner.ticket).unwrap(), Some((1, "preview".into())));

    let revision = store.revision().unwrap();
    store.generation_checkpoint(&owner, &checkpoint(1, "completed stream")).unwrap();
    let settled = store.generation_settle_stream_owned(&owner, normal(1, "completed stream"), None).unwrap();
    assert_eq!((settled.phase, store.revision().unwrap()), (Phase::Completed, revision + 1));
    assert!(store.generation_stream_partial(&owner.ticket).unwrap().is_none());
    assert!(!store.generation_save_stream_partial(&owner, &lifecycle, 2, &partial, None).unwrap());
    assert_eq!(stored_rows(&store).last().unwrap()["data"], "completed stream");

    let (abandoned, lifecycle) = issued(&mut store, &intents[1]);
    let revision = store.revision().unwrap();
    assert!(store.generation_save_stream_partial(&abandoned, &lifecycle, 1, &partial, None).unwrap());
    let interrupted = store.generation_settle_lost(&abandoned).unwrap();
    assert_eq!((interrupted.phase, interrupted.checkpoint.0, store.revision().unwrap()), (Phase::Interrupted, 0, revision));
    assert!(store.generation_stream_partial(&abandoned.ticket).unwrap().is_none());
}

#[test]
fn stream_partial_foreign_recovery_reuses_the_output_receipt_after_lost_acknowledgment() {
    const TEST: &str = "stream_partial_foreign_recovery_reuses_the_output_receipt_after_lost_acknowledgment";
    const DELETED: &str = "b69c6121-4756-4469-aab1-31b3c0728c45";
    const KEPT: &str = "b69c6121-4756-4469-aab1-31b3c0728c46";
    let preview = format!("Paid {{{{inlay::{DELETED}}}}}reply {{{{inlay::{KEPT}}}}} {{{{inlay::legacy}}}}");
    let expected = format!("Paid reply {{{{inlay::{KEPT}}}}} {{{{inlay::legacy}}}}");
    if let Some(root) = restart_root(TEST) {
        let mut store = PersistentStore::open(&root).unwrap();
        let journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
        let (&sequence, record) = journal.records.iter().next().unwrap();
        let ticket = Ticket { epoch: journal.epoch, sequence: sequence.into() };
        let revision = store.revision().unwrap();
        let receipts = receipt_count(&store);
        assert_eq!(store.generation_stream_partial(&ticket).unwrap(), Some((15, preview.clone())));
        if record.attempt.is_none() {
            let field = format!("$.journal.records.\"{sequence}\"");
            store.device_store().unwrap().connection().execute_batch(&format!(
                "CREATE TEMP TRIGGER synthetic_stream_partial_admission BEFORE UPDATE ON device_settings
                 WHEN OLD.key='{JOURNAL_KEY}' AND json_type(NEW.value,'{field}.attempt')='object'
                 BEGIN SELECT RAISE(ABORT,'synthetic stream recovery admission failure'); END;"
            )).unwrap();
            assert!(store.generation_recover(&ticket).is_err());
            let uncommitted = store.generation_status(&ticket).unwrap();
            assert_eq!((uncommitted.phase, uncommitted.checkpoint.0, uncommitted.pending_commit), (Phase::Running, 0, false));
            assert_eq!(store.revision().unwrap(), revision);
            assert_eq!(store.generation_stream_partial(&ticket).unwrap(), Some((15, preview.clone())));
            store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_stream_partial_admission").unwrap();
            store.device_store().unwrap().connection().execute_batch(&format!(
                "CREATE TEMP TRIGGER synthetic_stream_partial_ack BEFORE UPDATE ON device_settings
                 WHEN OLD.key='{JOURNAL_KEY}' AND json_extract(NEW.value,'{field}.checkpoint')=1
                 BEGIN SELECT RAISE(ABORT,'synthetic lost stream recovery acknowledgement'); END;"
            )).unwrap();
            // Gallery wins the first revision after recovery has already checked both images.
            let mut gallery = store.open_native_job_store().unwrap();
            BEFORE_CHECKPOINT_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
                gallery.delete_asset_alias("inlay", DELETED, gallery.revision().unwrap()).unwrap();
            })));
            assert!(store.generation_recover(&ticket).is_err());
            assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + 2, receipts + 2));
            assert!(store.generation_status(&ticket).unwrap().pending_commit);
            assert_eq!(store.generation_stream_partial(&ticket).unwrap(), Some((15, preview.clone())));
            drop(store);
            run_in_restarted_process(TEST, &root);
        } else {
            let status = store.generation_recover(&ticket).unwrap();
            assert_eq!((status.phase.clone(), status.checkpoint.0, status.committed_revision, status.pending_commit),
                (Phase::Interrupted, 1, Some(revision), false));
            let rows = stored_rows(&store);
            assert_eq!(rows.len() as i64, record.fence.count + 1);
            assert_eq!(rows.last().unwrap()["data"], expected);
            let receipt = execution(&store, &ticket).output_receipt.unwrap();
            assert_eq!(receipt.request_id, record.attempt.as_ref().unwrap().request_id);
            assert_eq!((receipt.source_sequence, receipt.receipt_revision, receipt.output_hash), (1, revision, text_hash(&expected)));
            assert_eq!(rows.last().unwrap()["chatId"], status.message_id);
            let saved = effects_conversation(&store);
            assert_eq!(saved["scriptstate"]["$seen"], "true");
            assert_eq!(saved["toolCalls"]["roll"], tool_output_info().tool_calls[1].1);
            let proof = store.generation_effects_evidence(&ticket).unwrap().unwrap();
            let keys = send_effect_unit_keys(&record.target).unwrap();
            for key in [keys.variables, keys.tool_calls] {
                assert!(proof.affected_unit_keys.iter().any(|affected| affected == key.as_str()));
            }
            assert_eq!(proof.receipts.iter().filter(|receipt| receipt.revision == revision - 2).count(), 1);
            assert!(store.generation_stream_partial(&ticket).unwrap().is_none());
            assert_eq!(store.generation_recover(&ticket).unwrap(), status);
            assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision, receipts));
        }
        return;
    }
    let (directory, mut store, intents) = owned_fixture_with(1, &json!({"root":{"useStreaming":true}}));
    let (owner, lifecycle) = issued(&mut store, &intents[0]);
    for key in [DELETED, KEPT] {
        let mut image = prepared_inlay(store.repository_root(), key);
        image.job.seal(&mut store, image.created_at).unwrap();
        store.commit_asset_alias(&image.alias, store.revision().unwrap()).unwrap();
        image.outcome = CasReleaseOutcome::Committed;
    }
    let mut partial = partial_output(&preview);
    partial.prepared_inlays = Some(Arc::from([DELETED.to_owned(), KEPT.to_owned()]));
    assert!(store.generation_save_stream_partial(&owner, &lifecycle, 15, &partial, None).unwrap());
    let plan = variables_from_snapshot(&store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap(), &["seen"]);
    let records = tool_output_info().tool_calls;
    let wrong_owner = Owner { token: uuid::Uuid::new_v4().to_string(), ..owner.clone() };
    assert_error(store.generation_commit_listener(&wrong_owner, &plan, None, &records, &[]), "stale-owner");
    let revision = store.revision().unwrap();
    assert!(matches!(store.generation_commit_listener(&owner, &plan, None, &records, &[]).unwrap(), ListenerCommit::Applied(None)));
    assert_eq!(store.revision().unwrap(), revision + 1);
    assert_eq!(execution(&store, &owner.ticket).output_receipt, None);
    drop(store);
    run_in_restarted_process(TEST, directory.path());
}

#[test]
fn owned_completion_requires_the_exact_retained_terminal_output_receipt() {
    // Equal text keeps the original receipt; a stripped receipt is unavailable evidence, never completion.
    let (_directory, mut store, intents) = owned_fixture(1);
    let (owner, _) = issued(&mut store, &intents[0]);
    let first = store.generation_checkpoint(&owner, &checkpoint(1, "one")).unwrap();
    let receipt = execution(&store, &owner.ticket).output_receipt.unwrap();
    assert_eq!((receipt.source_sequence, Some(receipt.receipt_revision), receipt.output_hash.clone()), (1, first.committed_revision, text_hash("one")));
    let second = store.generation_checkpoint(&owner, &checkpoint(2, "one")).unwrap();
    assert_eq!((second.checkpoint.0, second.committed_revision), (2, first.committed_revision));
    assert_eq!(execution(&store, &owner.ticket).output_receipt, Some(receipt.clone()));
    assert_eq!(store.generation_resolve_output(&owner, 2, &text_hash("one")).unwrap(), OutputResolution::Committed(receipt));
    assert_error(store.generation_checkpoint(&owner, &checkpoint(2, "two")), "checkpoint-integrity");
    let previous = store.generation_record(&owner.ticket).unwrap();
    let mut stripped = previous.clone();
    stripped.execution.as_mut().unwrap().output_receipt = None;
    store.generation_replace_record(&owner.ticket, &previous, &stripped).unwrap();
    assert_error(store.generation_resolve_output(&owner, 2, &text_hash("one")), "output-evidence-unavailable");
    let body = journal_body(&store);
    assert_error(store.generation_settle_owned(&owner, normal(2, "one")), "output-evidence-unavailable");
    assert_eq!(journal_body(&store), body);
    assert_eq!(execution(&store, &owner.ticket).terminal, None);
    assert_eq!(store.generation_recover(&owner.ticket).unwrap().phase, Phase::Running);
    // The refused decision leaves failure settlement available, and it retains the committed output.
    let failed = store.generation_settle_owned(&owner, failure()).unwrap();
    assert_eq!((failed.phase, failed.checkpoint.0, failed.committed_revision), (Phase::Failed, 2, first.committed_revision));
    assert_eq!(execution(&store, &owner.ticket).terminal, Some(failure()));
    assert_eq!(effects_conversation(&store)["message"].as_array().unwrap().last().unwrap()["data"], "one");

    // A normal transport end without an accepted output cannot complete.
    let (_directory, mut store, intents) = owned_fixture(1);
    let (owner, _) = issued(&mut store, &intents[0]);
    let body = journal_body(&store);
    assert_error(store.generation_settle_owned(&owner, normal(1, "")), "output-evidence-unavailable");
    assert_eq!(journal_body(&store), body);
    assert_eq!(execution(&store, &owner.ticket).terminal, None);
    // The ticket's only commit is the interaction effect; these history rows already carry IDs.
    let effect = store.generation_status(&owner.ticket).unwrap().committed_revision;
    assert_eq!(effect, Some(store.revision().unwrap()));
    let failed = store.generation_settle_owned(&owner, failure()).unwrap();
    assert_eq!((failed.phase, failed.checkpoint.0, failed.committed_revision), (Phase::Failed, 0, effect));

    // An empty terminal text is a real output, and a later cancel does not rewrite completion.
    let (_directory, mut store, intents) = owned_fixture(1);
    let (owner, _) = issued(&mut store, &intents[0]);
    store.generation_checkpoint(&owner, &checkpoint(1, "")).unwrap();
    let completed = store.generation_settle_owned(&owner, normal(1, "")).unwrap();
    assert_eq!(completed.phase, Phase::Completed);
    assert_eq!(effects_conversation(&store)["message"].as_array().unwrap().last().unwrap()["data"], "");
    let body = journal_body(&store);
    assert_eq!(store.generation_cancel(&owner.ticket).unwrap(), completed);
    assert_eq!(store.generation_settle_owned(&owner, TerminalDecision::Cancelled { reason: CancelReason::User }).unwrap(), completed);
    assert_eq!(journal_body(&store), body);
}

#[test]
fn protected_target_validates_execution_members_within_existing_bounds() {
    let (_directory, mut store, intents) = owned_fixture(1);
    let query = NativeGenerationTarget::Character { character_id: "character" };
    let (owner, lifecycle) = ready_owned(&mut store, &intents[0]);
    store.generation_claim_dispatch(&owner, &lifecycle).unwrap();
    store.generation_checkpoint(&owner, &checkpoint(1, "protected output")).unwrap();
    store.generation_cancel(&owner.ticket).unwrap();
    assert!(protected(&store, query).unwrap());
    let original: Value = serde_json::from_str(&journal_body(&store).unwrap()).unwrap();
    let key = owner.ticket.sequence.0.to_string();
    for corruption in ["lifecycle", "dispatch", "undispatched", "request", "digest", "revision", "sequence", "ahead", "hash", "decision", "failure", "detail-size", "detail-text", "unprepared", "reserved"] {
        let mut value = original.clone();
        let record = &mut value["journal"]["records"][&key];
        let expected_revision = record["target"]["expectedRevision"].clone();
        let execution = &mut record["execution"];
        match corruption {
            "lifecycle" => execution["lifecycle_id"] = json!("invalid"),
            "dispatch" => execution["dispatch_id"] = json!("invalid"),
            "undispatched" => execution["dispatch_id"] = Value::Null,
            "request" => execution["output_receipt"]["request_id"] = json!("invalid"),
            "digest" => execution["output_receipt"]["intent_digest"] = json!("invalid"),
            "revision" => execution["output_receipt"]["receipt_revision"] = expected_revision,
            "sequence" => execution["output_receipt"]["source_sequence"] = json!(0),
            "ahead" => execution["output_receipt"]["source_sequence"] = json!(2),
            "hash" => execution["output_receipt"]["output_hash"] = json!("0".repeat(64)),
            "decision" => execution["terminal"] = json!({"Normal": {"sequence": 0, "output_hash": "0".repeat(64)}}),
            "failure" => execution["terminal"] = json!({"Failed": {"failure": {"category": "x".repeat(MAX_DESCRIPTOR_BYTES + 1),
                "detail": null, "stage": null, "http_status": null}}}),
            "detail-size" | "detail-text" => {
                let detail = if corruption == "detail-size" { format!("lua-host:{}", "x".repeat(MAX_DESCRIPTOR_BYTES)) }
                    else { "lua-host:not a code".into() };
                execution["terminal"] = json!({"Failed": {"failure": {"category": "unsupported-output",
                    "detail": detail, "stage": "output", "http_status": null}}});
            }
            "unprepared" => record["preparation"]["ready"] = json!(false),
            _ => record["phase"] = json!("reserved"),
        }
        let body = serde_json::to_string(&value).unwrap();
        write_body(&store, &body);
        assert_error(protected(&store, NativeGenerationTarget::Character { character_id: "unrelated" }), "protection-execution");
        assert_eq!(journal_body(&store).as_deref(), Some(body.as_str()), "{corruption}");
    }
    write_body(&store, &serde_json::to_string(&original).unwrap());
    assert_eq!(store.generation_settle_owned(&owner, TerminalDecision::Cancelled { reason: CancelReason::User }).unwrap().phase, Phase::Cancelled);
    assert!(!protected(&store, query).unwrap());
    let mut record = store.generation_record(&owner.ticket).unwrap();
    record.phase = Phase::Running;
    record.execution.as_mut().unwrap().terminal = Some(TerminalDecision::Failed { failure: FailureDescriptor {
        category: "c".repeat(MAX_DESCRIPTOR_BYTES), detail: Some("d".repeat(MAX_DESCRIPTOR_BYTES)),
        stage: Some("s".repeat(MAX_DESCRIPTOR_BYTES)), http_status: Some(599) } });
    let mut journal = Journal::new();
    for _ in 0..MAX_ACTIVE {
        journal.high_water += 1;
        journal.records.insert(journal.high_water, record.clone());
    }
    write_journal(store.device_store().unwrap().connection(), &journal).unwrap();
    assert!(protected(&store, query).unwrap());
    journal.high_water += 1;
    journal.records.insert(journal.high_water, record);
    let before = journal_body(&store).unwrap();
    assert_error(write_journal(store.device_store().unwrap().connection(), &journal), "protection-journal-limit");
    assert_eq!(journal_body(&store).unwrap(), before);
    let corrupt = encode_journal(&journal).unwrap();
    write_body(&store, &corrupt);
    assert_error(protected(&store, query), "protection-journal-limit");
    assert_eq!(journal_body(&store).unwrap(), corrupt);
}

#[test]
fn send_effect_unit_keys_are_the_exact_root_character_and_conversation_units() {
    let (_directory, _store, intent) = effects_fixture(json!({}));
    let keys = send_effect_unit_keys(&intent.target).unwrap();
    let names = |effect| keys.for_effect(effect).into_iter().map(|key| key.as_str().to_owned()).collect::<Vec<_>>();
    assert_eq!(names(SendEffect::Interaction), [r#"["root","statics"]"#, r#"["character","character","lastInteraction"]"#]);
    assert_eq!(names(SendEffect::Variables), [r#"["conversation","character","conversation","scriptstate"]"#,
        r#"["conversation","character","conversation","note"]"#, r#"["conversation","character","conversation","authorNotePreset"]"#,
        r#"["conversation","character","conversation","lastMemory"]"#]);
    assert_eq!(names(SendEffect::Memory), [r#"["conversation","character","conversation","lastMemory"]"#]);
}

fn statics(store: &PersistentStore) -> Value { store.read_root(None).unwrap().value["statics"].clone() }

fn last_interaction(store: &PersistentStore) -> Option<u64> {
    store.read_character("character", None).unwrap().unwrap().value["lastInteraction"].as_u64()
}

#[test]
fn interaction_effect_commits_once_before_ids_and_keeps_the_fence_and_unknown_fields() {
    let (_directory, mut store, intent) = effects_fixture(json!({"root":{"statics":{"messages":41,"imports":2,"futureStat":{"keep":true}}}}));
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let reserved = store.generation_record(&ticket).unwrap();
    let since = now_millis().unwrap();
    let PreparedGeneration::Ready { status, .. } = service::prepare_reserved_ollama(&mut store, &ticket).unwrap() else { panic!("not ready") };
    assert_eq!(statics(&store), json!({"messages":42,"imports":2,"futureStat":{"keep":true}}));
    let interaction = last_interaction(&store).unwrap();
    assert!(interaction >= since && interaction <= now_millis().unwrap());
    let record = store.generation_record(&ticket).unwrap();
    let effects = &record.preparation.as_ref().unwrap().effects;
    let EffectState::Settled { receipt: Some((request_id, digest, revision)) } = &effects.interaction else { panic!("no interaction receipt") };
    let receipt: (String, i64) = store.connection.query_row(
        "SELECT digest,revision FROM lww_requests WHERE request_id=?1", [request_id], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
    assert_eq!(receipt, (digest.clone(), intent.target.expected_revision + 1));
    assert_eq!(*revision, receipt.1);
    assert_eq!(effects.memory, EffectState::Pending);
    // The ID commit follows the effect, which left the target's existence fences alone.
    assert_eq!(status.committed_revision, Some(receipt.1 + 1));
    assert_eq!((&record.fence.character, &record.fence.conversation), (&reserved.fence.character, &reserved.fence.conversation));
    assert!(matches!(service::prepare_reserved_ollama(&mut store, &ticket).unwrap(), PreparedGeneration::Existing(value) if value == status));
    assert_eq!((statics(&store)["messages"].clone(), last_interaction(&store)), (json!(42), Some(interaction)));
}

#[test]
fn interaction_conflict_retries_with_a_new_request_within_a_bound_and_counts_once() {
    for conflicts in [1, MAX_REVISION_RETRIES + 1] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
        conflict_held_commits(store.open_native_job_store().unwrap(), conflicts);
        let result = service::prepare_reserved_ollama(&mut store, &ticket);
        lww::BEFORE_HELD_COMMIT.with(|hook| hook.borrow_mut().take());
        if conflicts > MAX_REVISION_RETRIES {
            assert!(matches!(result, Err(StoreError::RevisionConflict { .. })));
            assert!(!store.generation_status(&ticket).unwrap().pending_commit);
            assert!(statics(&store).is_null());
            assert!(matches!(service::prepare_reserved_ollama(&mut store, &ticket).unwrap(), PreparedGeneration::Ready { .. }));
        } else {
            assert!(matches!(result.unwrap(), PreparedGeneration::Ready { .. }));
        }
        assert_eq!(statics(&store), json!({"messages":1,"imports":0}));
        // Each conflicting transaction took one revision; the effect and the ID commit took one each.
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision + conflicts as i64 + 2);
    }
}

#[test]
fn interaction_retry_counts_once_over_the_statics_a_local_commit_stored_while_it_planned() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let mut racer = store.open_native_job_store().unwrap();
    // The effect has read its view and planned; this commit lands before the effect's admission.
    lww::BEFORE_COMMIT_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move |commit| {
        assert!(commit.unit_mutations.as_ref().is_some_and(|units| units.iter().any(|unit| unit.key().as_str() == r#"["root","statics"]"#)));
        let expected_revision = racer.revision().unwrap();
        racer.commit(&WorkingSetCommit { expected_revision, root_mutations: Some(vec![RootMutation::Set {
            key: "statics".into(), value: json!({"messages":9,"imports":0}) }]), ..Default::default() }).unwrap();
    })));
    let result = service::prepare_reserved_ollama(&mut store, &ticket);
    lww::BEFORE_COMMIT_ADMISSION.with(|hook| hook.borrow_mut().take());
    assert!(matches!(result.unwrap(), PreparedGeneration::Ready { .. }));
    assert_eq!(statics(&store), json!({"messages":10,"imports":0}));
}

#[test]
fn rejected_effect_admission_leaves_no_unknown_attempt_and_retries_once() {
    // Refused at admission, or inside the reservation once the checks before it passed.
    for refusal in ["admission", "record-changed", "hard-cancel"] {
        let (directory, mut store, intent) = effects_fixture(json!({}));
        let owner = effects_owner(&mut store, &intent);
        let flag = Arc::new(AtomicBool::new(false));
        let locker = PersistentStore::open(directory.path()).unwrap();
        let held = (refusal == "admission").then(|| locker.acquire_intent_admission().unwrap());
        if refusal == "record-changed" {
            let path = store.device_store().unwrap().connection().path().unwrap().to_owned();
            let field = format!("$.journal.records.\"{}\".message_time", owner.ticket.sequence.0);
            lww::BEFORE_COMMIT_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move |_| {
                Connection::open(&path).unwrap().execute("UPDATE device_settings SET value=json_set(value,?2,json_extract(value,?2)+1) WHERE key=?1",
                    params![JOURNAL_KEY, field]).unwrap();
            })));
        } else if refusal == "hard-cancel" {
            let flag = flag.clone();
            lww::BEFORE_RESERVE_WRITE.with(|hook| *hook.borrow_mut() = Some(Box::new(move || flag.store(true, Ordering::Release))));
        }
        let ensure = |store: &mut PersistentStore| if refusal == "hard-cancel" { store.generation_ensure_history_ids_guarded(&owner, &flag) }
            else { store.generation_ensure_history_ids(&owner) };
        let result = ensure(&mut store);
        let refused = match refusal {
            "hard-cancel" => matches!(&result, Err(GenerationError::Store(error)) if *error == invalid("preparing-cancel-pending")),
            _ => matches!(&result, Err(GenerationError::Store(StoreError::CommitBusy))),
        };
        assert!(refused, "{refusal}: {result:?}");
        assert_eq!((store.generation_record(&owner.ticket).unwrap().attempt, pending_intents(&store)), (None, 0), "{refusal}");
        assert!(!store.generation_status(&owner.ticket).unwrap().pending_commit);
        assert!(statics(&store).is_null());
        drop(held);
        flag.store(false, Ordering::Release);
        ensure(&mut store).unwrap();
        assert_eq!(statics(&store), json!({"messages":1,"imports":0}));
        assert_eq!(store.revision().unwrap(), intent.target.expected_revision + 2);
    }
}

fn pending_intents(store: &PersistentStore) -> i64 {
    store.device_store().unwrap().connection().query_row("SELECT count(*) FROM lww_intents WHERE complete=0", [], |row| row.get(0)).unwrap()
}

type ReservationHook = std::thread::LocalKey<std::cell::RefCell<Option<Box<dyn FnOnce()>>>>;

// Arms `slot` for the ID commit's reservation, which follows the interaction effect's.
fn at_id_reservation(slot: &'static ReservationHook, hook: Box<dyn FnOnce()>) {
    slot.with(|cell| *cell.borrow_mut() = Some(Box::new(move || slot.with(|cell| *cell.borrow_mut() = Some(hook)))));
}

#[test]
fn effect_and_history_id_attempts_are_stored_with_their_intent_or_not_at_all() {
    for commit in ["interaction", "history-ids"] {
        for cut in ["before-reservation-commit", "after-reservation"] {
            let (_directory, mut store, intent) = effects_fixture(json!({}));
            let owner = effects_owner(&mut store, &intent);
            let revision = store.revision().unwrap();
            let (slot, kill): (&'static ReservationHook, Box<dyn FnOnce()>) = if cut == "after-reservation" {
                (&lww::AFTER_INTENT_RESERVED, Box::new(|| panic!("synthetic kill after the reservation")))
            } else {
                (&lww::BEFORE_INTENT_RESERVE_COMMIT, Box::new(|| panic!("synthetic kill inside the reservation")))
            };
            if commit == "history-ids" { at_id_reservation(slot, kill); } else { slot.with(|cell| *cell.borrow_mut() = Some(kill)); }
            assert!(catch_unwind(AssertUnwindSafe(|| store.generation_ensure_history_ids(&owner))).is_err());
            let attempt = store.generation_record(&owner.ticket).unwrap().attempt;
            assert_eq!((attempt.is_some(), pending_intents(&store)), if cut == "after-reservation" { (true, 1) } else { (false, 0) }, "{commit} {cut}");
            let kind = if commit == "history-ids" { AttemptKind::HistoryIds } else { AttemptKind::Effect { effect: SendEffect::Interaction } };
            assert!(attempt.is_none_or(|attempt| attempt.kind == kind));
            let interaction = if commit == "history-ids" { (revision + 1, json!({"messages":1,"imports":0})) } else { (revision, Value::Null) };
            assert_eq!((store.revision().unwrap(), statics(&store)), interaction);
            // Recovery applies a reserved commit once, and nothing waits on a reservation that never committed.
            assert!(!store.generation_recover(&owner.ticket).unwrap().pending_commit);
            store.generation_ensure_history_ids(&owner).unwrap();
            assert_eq!(statics(&store), json!({"messages":1,"imports":0}), "{commit} {cut}");
            assert_eq!(store.revision().unwrap(), revision + 2);
            assert!(stored_rows(&store).iter().all(|row| row["chatId"].is_string()));
        }
    }
}

#[test]
fn refused_hold_or_definitely_unapplied_effect_commit_clears_its_attempt_with_its_intent() {
    for refusal in ["hold", "commit"] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let owner = effects_owner(&mut store, &intent);
        let revision = store.revision().unwrap();
        if refusal == "hold" {
            // Another connection changes the reserved intent, so the barrier refuses the hold.
            let path = store.device_store().unwrap().connection().path().unwrap().to_owned();
            lww::AFTER_INTENT_RESERVED.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
                Connection::open(&path).unwrap().execute("UPDATE lww_intents SET digest='synthetic-changed' WHERE complete=0", []).unwrap();
            })));
        } else {
            lww::FAIL_INTENT_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(|| StoreError::Validation { message: "synthetic definite commit failure".into() })));
        }
        lww::AFTER_INTENT_COMPLETED.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("synthetic kill before the attempt resolves"))));
        assert!(catch_unwind(AssertUnwindSafe(|| store.generation_ensure_history_ids(&owner))).is_err());
        assert!(store.generation_record(&owner.ticket).unwrap().attempt.is_none(), "{refusal}");
        assert_eq!(pending_intents(&store), 0);
        assert_eq!((store.revision().unwrap(), statics(&store)), (revision, Value::Null));
        assert!(!store.generation_recover(&owner.ticket).unwrap().pending_commit);
        store.generation_ensure_history_ids(&owner).unwrap();
        assert_eq!(statics(&store), json!({"messages":1,"imports":0}));
    }
}

// A commit that failed definitively, or whose hold was refused, and whose completion then failed on the device store, is
// completed at the next replay as the live call would have: nothing applies and its attempt clears, whatever the revision.
#[test]
fn an_unapplied_commit_whose_completion_failed_clears_its_attempt_at_the_next_replay() {
    for case in ["effect", "history-ids", "hold"] {
        let mut database = super::preparation_tests::database(&json!({"messages": super::preparation_tests::cases()["effectMessages"].clone()}));
        let mut elsewhere = database["characters"][0]["chats"][0].clone();
        elsewhere["id"] = json!("other-conversation");
        database["characters"][0]["chats"].as_array_mut().unwrap().push(elsewhere);
        let (directory, mut store, intent) = super::preparation_tests::stored(&database);
        let owner = effects_owner(&mut store, &intent);
        let revision = store.revision().unwrap();
        let path = store.device_store().unwrap().connection().path().unwrap().to_owned();
        let sequence = owner.ticket.sequence.0;
        // The device store refuses the completion that removes the intent. For "hold", another owner takes the record
        // first, so the barrier refuses the hold.
        let refuse_completion: Box<dyn FnOnce()> = Box::new(move || {
            let db = Connection::open(&path).unwrap();
            if case == "hold" {
                db.execute(&format!("UPDATE device_settings SET value=json_set(value,'$.journal.records.\"{sequence}\".owner',?2) WHERE key=?1"),
                    params![JOURNAL_KEY, uuid::Uuid::new_v4().to_string()]).unwrap();
            }
            db.execute_batch("CREATE TRIGGER synthetic_failed_completion BEFORE DELETE ON lww_intents BEGIN SELECT RAISE(ABORT,'synthetic device store failure'); END;").unwrap();
        });
        // Another connection commits just before, so the commit meets a later revision: another conversation for the
        // interaction effect, its own target for the ID commit. It commits on its own thread, so the hooks armed on
        // this one stay for the owner's commit.
        let library = directory.path().to_owned();
        let moved = if case == "history-ids" { "conversation" } else { "other-conversation" };
        let move_revision = move |_: &WorkingSetCommit| thread::spawn(move || {
            let mut other = PersistentStore::open(&library).unwrap();
            let mut row = other.read_conversation("character", moved, None).unwrap().unwrap().value["message"][0].clone();
            row["data"] = json!("edited on another connection");
            other.commit(&WorkingSetCommit { expected_revision: other.revision().unwrap(),
                conversations: Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(), conversation_id: moved.into(),
                    start: 0, delete_count: 1, messages: vec![row], conversation: None, configured_index: None, patch: None }]), ..Default::default() }).unwrap();
        }).join().unwrap();
        match case {
            "effect" => {
                lww::BEFORE_COMMIT_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move_revision)));
                lww::AFTER_INTENT_RESERVED.with(|hook| *hook.borrow_mut() = Some(refuse_completion));
            }
            "history-ids" => {
                lww::BEFORE_COMMIT_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move |_| {
                    lww::BEFORE_COMMIT_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move_revision)));
                })));
                at_id_reservation(&lww::AFTER_INTENT_RESERVED, refuse_completion);
            }
            _ => lww::AFTER_INTENT_RESERVED.with(|hook| *hook.borrow_mut() = Some(refuse_completion)),
        }
        assert!(store.generation_ensure_history_ids(&owner).is_err(), "{case}");
        let attempt = store.generation_record(&owner.ticket).unwrap().attempt.expect(case);
        assert_eq!(pending_intents(&store), 1, "{case}");
        store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_failed_completion").unwrap();
        let status = store.generation_recover(&owner.ticket);
        assert!(status.as_ref().is_ok_and(|status| !status.pending_commit), "{case}: {status:?}");
        assert_eq!(store.generation_record(&owner.ticket).unwrap().attempt, None, "{case}");
        assert_eq!(pending_intents(&store), 0, "{case}");
        let receipt: bool = store.connection.query_row("SELECT EXISTS(SELECT 1 FROM lww_requests WHERE request_id=?1)",
            [&attempt.request_id], |row| row.get(0)).unwrap();
        assert!(!receipt, "{case}");
        // Only the other connection's commit and, before the ID commit, the interaction effect moved the revision.
        let moved_by = match case { "effect" => 1, "history-ids" => 2, _ => 0 };
        assert_eq!(store.revision().unwrap(), revision + moved_by, "{case}");
        if case == "effect" {
            assert_eq!(statics(&store), Value::Null);
            store.generation_ensure_history_ids(&owner).unwrap();
            assert_eq!(statics(&store), json!({"messages":1,"imports":0}));
        }
        if case == "hold" { assert_eq!(statics(&store), Value::Null); }
    }
}

// Clearing the attempt never fails the completion that removes its intent: a journal this build cannot use, or a
// record of another library, keeps the attempt while the refused hold's intent is still removed.
#[test]
fn a_refused_hold_completes_its_intent_over_a_journal_it_cannot_settle() {
    for journal in ["undecodable", "newer", "other-library"] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let owner = effects_owner(&mut store, &intent);
        let revision = store.revision().unwrap();
        let path = store.device_store().unwrap().connection().path().unwrap().to_owned();
        let change = match journal {
            "undecodable" => "UPDATE device_settings SET value=value||' trailing' WHERE key=?1".to_owned(),
            "newer" => format!("UPDATE device_settings SET value=json_set(value,'$.version',{}) WHERE key=?1", JOURNAL_VERSION + 1),
            _ => format!("UPDATE device_settings SET value=json_set(value,'$.journal.records.\"{}\".target.libraryIdentity','other-library') WHERE key=?1",
                owner.ticket.sequence.0),
        };
        let written = std::rc::Rc::new(std::cell::RefCell::new(None));
        let observed = written.clone();
        lww::AFTER_INTENT_RESERVED.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
            let db = Connection::open(&path).unwrap();
            db.execute("UPDATE lww_intents SET digest='synthetic-changed' WHERE complete=0", []).unwrap();
            db.execute(&change, [JOURNAL_KEY]).unwrap();
            *observed.borrow_mut() = db.query_row("SELECT value FROM device_settings WHERE key=?1", [JOURNAL_KEY], |row| row.get::<_, String>(0)).ok();
        })));
        lww::AFTER_INTENT_COMPLETED.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("synthetic kill after the completion"))));
        assert!(catch_unwind(AssertUnwindSafe(|| store.generation_ensure_history_ids(&owner))).is_err(), "{journal}");
        assert_eq!(pending_intents(&store), 0, "{journal}");
        assert_eq!((store.revision().unwrap(), statics(&store)), (revision, Value::Null));
        if journal == "other-library" {
            assert!(store.generation_record(&owner.ticket).unwrap().attempt.is_some());
        } else {
            assert_eq!(journal_body(&store), written.borrow().clone(), "{journal}");
        }
    }
}

#[test]
fn preparation_commits_wait_within_their_bound_for_device_admission_another_connection_holds() {
    use std::time::{Duration, Instant};
    fn hold(directory: &Path) -> (mpsc::Sender<()>, thread::JoinHandle<()>) {
        let locker = PersistentStore::open(directory).unwrap();
        let (held, holding) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let holder = thread::spawn(move || {
            let _admission = locker.acquire_intent_admission().unwrap();
            held.send(()).unwrap();
            let _ = released.recv();
        });
        holding.recv().unwrap();
        (release, holder)
    }
    let wait = |deadline| lww::AdmissionWait { deadline, first_pause: Duration::from_millis(5), max_pause: Duration::from_millis(20) };
    let (directory, mut store, intent) = effects_fixture(json!({}));
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();

    store.set_admission_wait(wait(Duration::from_millis(150)));
    let (release, holder) = hold(directory.path());
    let started = Instant::now();
    assert!(matches!(service::prepare_reserved_ollama(&mut store, &ticket), Err(StoreError::CommitBusy)));
    assert!(started.elapsed() >= Duration::from_millis(150));
    release.send(()).unwrap();
    holder.join().unwrap();
    assert!(!store.generation_status(&ticket).unwrap().pending_commit);
    assert!(statics(&store).is_null());

    store.set_admission_wait(wait(Duration::from_secs(10)));
    let (release, holder) = hold(directory.path());
    let releasing = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        release.send(()).unwrap();
    });
    assert!(matches!(service::prepare_reserved_ollama(&mut store, &ticket).unwrap(), PreparedGeneration::Ready { .. }));
    releasing.join().unwrap();
    holder.join().unwrap();
    assert_eq!(statics(&store), json!({"messages":1,"imports":0}));
    assert_eq!(store.revision().unwrap(), intent.target.expected_revision + 2);
}

#[test]
fn lost_interaction_acknowledgement_resolves_its_receipt_once() {
    const TEST: &str = "lost_interaction_acknowledgement_resolves_its_receipt_once";
    if let Some(root) = restart_root(TEST) {
        let input: Value = serde_json::from_slice(&std::fs::read(root.join("effect-receipt-loss.json")).unwrap()).unwrap();
        let ticket: Ticket = serde_json::from_value(input["ticket"].clone()).unwrap();
        // The first renderer open of a process keeps an attempt whose receipt exists and drops one without it.
        let renderer = input["renderer"] == json!(true);
        if renderer { crate::persistent_store::commands::open_renderer_persistent_store(&fresh_process(), &root).unwrap(); }
        let mut store = PersistentStore::open(&root).unwrap();
        assert_eq!(store.revision().unwrap(), input["revision"].as_i64().unwrap());
        let record = store.generation_record(&ticket).unwrap();
        if renderer && input["receipt"] == json!(false) {
            assert_eq!((record.attempt, record.phase), (None, Phase::Stale));
            assert!(store.generation_active().unwrap().is_empty());
            return;
        }
        assert_eq!(serde_json::to_value(record.attempt).unwrap(), input["attempt"]);
        if input["receipt"] == json!(true) { return; }
        assert_error(store.generation_recover(&ticket), "receipt-missing");
        assert!(store.generation_status(&ticket).unwrap().pending_commit);
        assert_eq!(store.generation_effects_evidence(&ticket).unwrap(), None);
        return;
    }
    for (loss, renderer) in [("none", true), ("receipt", false), ("overwritten", false), ("receipt", true)] {
        let (directory, mut store, intent) = effects_fixture(json!({}));
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
        let path = format!("$.journal.records.\"{}\".attempt", ticket.sequence.0);
        // Fail the journal write that clears the effect attempt after its library receipt exists.
        store.device_store().unwrap().connection().execute_batch(&format!(
            "CREATE TEMP TRIGGER synthetic_effect_ack BEFORE UPDATE ON device_settings
             WHEN OLD.key='native-generation-journal-v1'
              AND json_extract(OLD.value,'{path}.kind.Effect.effect')='Interaction'
              AND json_type(NEW.value,'{path}')='null'
             BEGIN SELECT RAISE(ABORT,'synthetic lost effect acknowledgement'); END;"
        )).unwrap();
        assert!(service::prepare_reserved_ollama(&mut store, &ticket).is_err());
        let attempt = store.generation_record(&ticket).unwrap().attempt.unwrap();
        assert!(matches!(attempt.kind, AttemptKind::Effect { effect: SendEffect::Interaction }));
        assert!(store.generation_status(&ticket).unwrap().pending_commit);
        assert_eq!(statics(&store), json!({"messages":1,"imports":0}));
        store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_effect_ack;").unwrap();
        if loss == "overwritten" {
            let keys = send_effect_unit_keys(&intent.target).unwrap();
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![
                UnitMutation::Set { key: keys.statics, value: json!({"messages":9,"imports":0}) },
                UnitMutation::Set { key: keys.interaction, value: json!(123) },
            ]), ..Default::default() }).unwrap();
        }
        let saved_statics = statics(&store);
        let revision = store.revision().unwrap();
        let receipt: (String, i64) = store.connection.query_row("SELECT digest,revision FROM lww_requests WHERE request_id=?1",
            [&attempt.request_id], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        if loss != "none" {
            store.connection.execute("DELETE FROM lww_requests WHERE request_id=?1", [&attempt.request_id]).unwrap();
            assert_error(store.generation_recover(&ticket), "receipt-missing");
            assert_eq!(store.generation_effects_evidence(&ticket).unwrap(), None);
        }
        if loss != "none" || renderer {
            std::fs::write(directory.path().join("effect-receipt-loss.json"), serde_json::to_vec(&json!({
                "ticket":ticket, "attempt":attempt, "revision":revision, "receipt": loss == "none", "renderer": renderer })).unwrap()).unwrap();
            run_in_restarted_process(TEST, directory.path());
        }
        if loss != "none" {
            // Restore only the actual receipt captured before the synthetic corruption.
            store.connection.execute("INSERT INTO lww_requests(request_id,digest,revision) VALUES(?1,?2,?3)",
                params![attempt.request_id, receipt.0, receipt.1]).unwrap();
        }
        let mut retry = store.open_native_job_store().unwrap();
        if renderer && loss != "none" {
            // A receipt that returns after the first open settles nothing, and the effect is not issued again.
            assert!(matches!(service::prepare_reserved_ollama(&mut retry, &ticket).unwrap(),
                PreparedGeneration::Existing(status) if status.phase == Phase::Stale && !status.pending_commit));
            assert_eq!((statics(&retry), retry.revision().unwrap()), (saved_statics, revision));
            assert_eq!(retry.generation_record(&ticket).unwrap().preparation.unwrap().effects.interaction, EffectState::Pending);
            continue;
        }
        let PreparedGeneration::Ready { status, .. } = service::prepare_reserved_ollama(&mut retry, &ticket).unwrap() else { panic!("lost acknowledgement was not recovered") };
        assert_eq!(statics(&retry), saved_statics);
        assert_eq!((retry.revision().unwrap(), status.committed_revision), (revision + 1, Some(revision + 1)));
        let EffectState::Settled { receipt: Some((id, _, revision)) } = retry.generation_record(&ticket).unwrap().preparation.unwrap().effects.interaction else { panic!("not settled") };
        assert_eq!((id, revision), (attempt.request_id, attempt.expected_revision + 1));
    }
}

// Models the cut after a library commit and before its intent completes.
fn keep_completed_intents(store: &PersistentStore) {
    store.device_store().unwrap().connection().execute_batch(
        "CREATE TEMP TRIGGER synthetic_kept_intent BEFORE DELETE ON lww_intents BEGIN SELECT RAISE(IGNORE); END;").unwrap();
}

#[test]
fn closed_effect_replay_clears_its_attempt_only_at_the_expected_revision() {
    for revision_moved in [false, true] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let owner = effects_owner(&mut store, &intent);
        let revision = store.revision().unwrap();
        if revision_moved {
            keep_completed_intents(&store);
            assert!(store.generation_ensure_history_ids(&owner).is_err());
            store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_kept_intent").unwrap();
        } else {
            lww::AFTER_INTENT_RESERVED.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("synthetic kill after the reservation"))));
            assert!(catch_unwind(AssertUnwindSafe(|| store.generation_ensure_history_ids(&owner))).is_err());
        }
        let attempt = store.generation_record(&owner.ticket).unwrap().attempt.unwrap();
        assert_eq!(pending_intents(&store), 1);
        if revision_moved {
            // A receipt removed outside the product: the replay meets a later revision, so it proves nothing.
            store.connection.execute("DELETE FROM lww_requests WHERE request_id=?1", [&attempt.request_id]).unwrap();
            assert_error(store.generation_recover(&owner.ticket), "receipt-missing");
            assert_eq!(store.generation_record(&owner.ticket).unwrap().attempt, Some(attempt));
            assert_eq!((store.revision().unwrap(), statics(&store)), (revision + 1, json!({"messages":1,"imports":0})));
        } else {
            lww::FAIL_INTENT_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(|| StoreError::Validation { message: "synthetic replay refusal".into() })));
            assert!(!store.generation_recover(&owner.ticket).unwrap().pending_commit);
            assert!(store.generation_record(&owner.ticket).unwrap().attempt.is_none());
            assert_eq!((store.revision().unwrap(), statics(&store)), (revision, Value::Null));
        }
        assert_eq!(pending_intents(&store), 0);
    }
}

#[test]
fn protected_target_rejects_an_effect_attempt_outside_its_phase() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let owner = effects_owner(&mut store, &intent);
    lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("synthetic effect interruption"))));
    assert!(catch_unwind(AssertUnwindSafe(|| store.generation_ensure_history_ids(&owner))).is_err());
    assert!(matches!(store.generation_record(&owner.ticket).unwrap().attempt.unwrap().kind, AttemptKind::Effect { effect: SendEffect::Interaction }));
    let query = NativeGenerationTarget::Character { character_id: "character" };
    assert!(protected(&store, query).unwrap());
    let original: Value = serde_json::from_str(&journal_body(&store).unwrap()).unwrap();
    let key = owner.ticket.sequence.0.to_string();
    for corruption in ["ready", "settled", "normalized", "memory"] {
        let mut value = original.clone();
        let record = &mut value["journal"]["records"][&key];
        match corruption {
            "ready" => record["preparation"]["ready"] = json!(true),
            "settled" => record["preparation"]["effects"]["interaction"] = json!({"Settled":{"receipt":null}}),
            "normalized" => record["preparation"]["normalization"] = json!({"Settled":{"receipt":null}}),
            _ => record["attempt"]["kind"] = json!({"Effect":{"effect":"Memory"}}),
        }
        store.device_store().unwrap().connection().execute("UPDATE device_settings SET value=?2 WHERE key=?1", params![JOURNAL_KEY, serde_json::to_string(&value).unwrap()]).unwrap();
        assert_error(protected(&store, query), "protection-attempt");
    }
}

// Ready with a lifecycle, before the memory effect.
fn marked_ready(store: &mut PersistentStore, intent: &OllamaIntent) -> (Owner, String, Option<Option<Value>>) {
    let owner = effects_owner(store, intent);
    store.generation_ensure_history_ids(&owner).unwrap();
    let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    let prepared = crate::native_generation::prepare::prepare_ollama(&snapshot).unwrap();
    let lifecycle = uuid::Uuid::new_v4().to_string();
    store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
    store.generation_send_variables(&owner, &lifecycle, &PreparedVariablePlan::default()).unwrap();
    (owner, lifecycle, prepared.last_memory)
}

#[test]
fn memory_effect_commits_after_ready_before_the_claim_and_only_once() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let (owner, lifecycle, memory) = marked_ready(&mut store, &intent);
    let memory = memory.expect("prepared memory effect").expect("prepared memory marker");
    assert_error(store.generation_claim_dispatch(&owner, &lifecycle), "effects-pending");
    let (revision, fence) = (store.revision().unwrap(), store.generation_record(&owner.ticket).unwrap().fence);
    assert_error(store.generation_send_memory(&owner, &uuid::Uuid::new_v4().to_string(), Some(Some(&memory))), "stale-lifecycle");
    let status = store.generation_send_memory(&owner, &lifecycle, Some(Some(&memory))).unwrap();
    assert_eq!((store.revision().unwrap(), status.committed_revision), (revision + 1, Some(revision + 1)));
    assert_eq!(effects_conversation(&store)["lastMemory"], json!(memory));
    assert_eq!(store.generation_record(&owner.ticket).unwrap().fence, fence);
    // Settled, it never writes again.
    assert_eq!(store.generation_send_memory(&owner, &lifecycle, Some(Some(&json!("Another marker.")))).unwrap(), status);
    assert_eq!(store.revision().unwrap(), revision + 1);
    assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }));
    assert_error(store.generation_send_memory(&owner, &lifecycle, Some(Some(&memory))), "dispatch-claimed");
    store.generation_settle_lost(&owner).unwrap();
    // Absence preserves, an unchanged write is a no-op, JSON null remains a value, and undefined deletes.
    for (next, expected, changes) in [
        (None, Some(&memory), false),
        (Some(Some(&memory)), Some(&memory), false),
        (Some(Some(&Value::Null)), Some(&Value::Null), true),
        (Some(None), None, true),
    ] {
        let mut intent = intent.clone();
        intent.target.expected_revision = store.revision().unwrap();
        let (owner, lifecycle, _) = marked_ready(&mut store, &intent);
        let revision = store.revision().unwrap();
        store.generation_send_memory(&owner, &lifecycle, next).unwrap();
        assert_eq!(store.revision().unwrap(), revision + i64::from(changes));
        let reopened = store.open_native_job_store().unwrap();
        assert_eq!(effects_conversation(&reopened).get("lastMemory"), expected);
        assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }));
        store.generation_settle_lost(&owner).unwrap();
    }
    // Current Variables writes settle Memory atomically, including no-op writes and recovered acknowledgements.
    for mode in ["written", "matching", "lost-ack"] {
        let saved = if mode == "written" { Value::Null } else { json!(71) };
        let patch = if mode == "matching" { json!({"conversation":{"lastMemory":71}}) } else { json!({}) };
        let (_directory, mut store, intent) = effects_fixture(patch);
        let (owner, plan) = trigger_plan(&mut store, &intent, &|budget| vec![risunest_ir::stage::Effect::ChatField {
            field: risunest_ir::Text::from_str("lastMemory", budget).unwrap(),
            value: crate::native_generation::prepare::record_value(&saved, budget).unwrap(),
        }]);
        let lifecycle = uuid::Uuid::new_v4().to_string();
        store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
        let revision = store.revision().unwrap();
        if mode == "lost-ack" {
            lose_variable_ack(&store, &owner.ticket);
            assert!(store.generation_send_variables(&owner, &lifecycle, &plan).is_err());
            store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_variable_ack").unwrap();
        } else { store.generation_send_variables(&owner, &lifecycle, &plan).unwrap(); }
        assert_eq!(store.revision().unwrap(), revision + i64::from(mode != "matching"));
        assert_eq!(effects_conversation(&store.open_native_job_store().unwrap()).get("lastMemory"), Some(&saved));
        // The durable proof survives a fresh store reader and does not replay over this later edit.
        store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![UnitMutation::Set {
            key: UnitKey::new(&["conversation", "character", "conversation", "lastMemory"]).unwrap(), value: json!("later marker"),
        }]), ..Default::default() }).unwrap();
        let revision = store.revision().unwrap();
        let mut resumed = store.open_native_job_store().unwrap();
        resumed.generation_send_memory(&owner, &lifecycle, Some(Some(&saved))).unwrap();
        assert_eq!(resumed.revision().unwrap(), revision);
        assert_eq!(effects_conversation(&resumed)["lastMemory"], "later marker");
        assert!(matches!(resumed.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }));
    }
}

#[test]
fn normal_send_persists_raw_history_identity_and_writes_into_malformed_containers() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    let case = json!({
        "root":{"statics":[],"personas":[{"id":"persona-a","name":true,"personaPrompt":""}]},
        "character":{"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[
            {"type":"v2SetVar","operator":"=","var":"tone","valueType":"value","value":"calm","indent":0}
        ]}]},
        "conversation":{"scriptstate":[],"lastMemory":"older"},
        "preset":{"maxContext":"4200.25","maxResponse":64.5,"promptSettings":{"trimStartNewChat":true},
            "promptTemplate":[{"type":"plain","type2":"main","role":"system","text":"Stay in character."},
                {"type":"chat","rangeStart":"0","rangeEnd":"end"}]},
        "messages":[false,["stored array"],null,{"role":"char","disabled":"allBefore","chatId":"reset","data":"Earlier."},
            {"role":7,"chatId":9,"data":42},{"role":"user","chatId":0,"data":"Continue."}]
    });
    let (_directory, mut store, intent) = super::preparation_tests::stored(&super::preparation_tests::database(&case));
    let original = effects_conversation(&store);
    assert_eq!(original["message"], case["messages"]);
    assert_eq!(original["scriptstate"], json!([]));
    assert_eq!(statics(&store), json!([]));
    let (owner, lifecycle) = preparing_owner(&mut store, &intent);
    assert_eq!(effects_conversation(&store), original);
    store.generation_ensure_history_ids(&owner).unwrap();
    assert_eq!(statics(&store), json!({"messages":1,"imports":0}));

    let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    let attempt = prepare_ollama_owned(&snapshot);
    let prepared = attempt.result.unwrap().turn();
    assert_eq!(attempt.variables.assignments, [("tone".to_owned(), json!("calm"))]);
    assert_eq!((prepared.character_name.as_str(), prepared.user_name.as_str()), ("Synthetic character", "true"));
    assert_eq!(prepared.max_context.as_f64(), Some(4200.25));
    assert_eq!(prepared.output_tokens.as_f64(), Some(64.5));
    assert_eq!(prepared.last_memory, Some(Some(json!(9))));
    let body: Value = serde_json::from_slice(&service::wire_body(&snapshot, &prepared)).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert!(messages.contains(&json!({"role":"assistant","content":"42"})));
    assert!(messages.contains(&json!({"role":"user","content":"Continue."})));

    lose_variable_ack(&store, &owner.ticket);
    let revision = store.revision().unwrap();
    assert!(store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Ready, &attempt.variables).is_err());
    store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_variable_ack").unwrap();
    let mut reopened = store.open_native_job_store().unwrap();
    let saved = effects_conversation(&reopened);
    assert_eq!(saved.get("lastMemory"), Some(&json!(9)));
    assert_eq!(saved["scriptstate"], json!({"$tone":"calm"}));
    assert_eq!(saved["message"], original["message"]);
    assert_eq!(reopened.read_root(None).unwrap().value["personas"], case["root"]["personas"]);
    assert_eq!(reopened.revision().unwrap(), revision + 1);
    reopened.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Ready, &attempt.variables).unwrap();
    reopened.generation_promote_preparing(&owner, &lifecycle).unwrap();
    reopened.generation_send_memory(&owner, &lifecycle, prepared.last_memory.as_ref().map(Option::as_ref)).unwrap();
    assert!(matches!(reopened.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }));
    assert_eq!(reopened.revision().unwrap(), revision + 1);
    assert_eq!(effects_conversation(&reopened), saved);
}

#[test]
fn normalization_projection_maps_after_the_memory_effect_at_checkpoint_zero() {
    let (_directory, mut store, ticket, original, witness) = projection_reserved(json!({}));
    let Start::Started { owner, .. } = store.generation_start_preparation(&ticket).unwrap() else { panic!("not started") };
    store.generation_ensure_history_ids(&owner).unwrap();
    let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    crate::native_generation::prepare::prepare_ollama(&snapshot).unwrap();
    let lifecycle = uuid::Uuid::new_v4().to_string();
    store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
    store.generation_send_variables(&owner, &lifecycle, &PreparedVariablePlan::default()).unwrap();
    let normalized = projection_lease(&mut store);
    let before = mapped(projected(&store, &ticket, &witness, &original, &normalized));
    let status = store.generation_send_memory(&owner, &lifecycle, Some(Some(&json!("Synthetic memory marker.")))).unwrap();
    let current = projection_lease(&mut store);
    let after = mapped(projected(&store, &ticket, &witness, &original, &current));
    assert_eq!(status.committed_revision, Some(current.revision));
    assert_eq!((after.receipt_revision, after.projected_revision), (before.receipt_revision, current.revision));
    assert_eq!(after.rows, before.rows);
}

fn switch_binding(store: &mut PersistentStore) {
    let selection = super::super::sync_selection::read(&store.connection).unwrap();
    store.lww_switch_target(&lww::Header { binding_authority: store.lww_binding_authority().unwrap(), request_id: uuid::Uuid::new_v4().to_string() },
        &super::super::sync_selection::BindingSelectionChange { expected_epoch: selection.epoch, new_epoch: uuid::Uuid::new_v4().to_string(),
            target: super::super::sync_selection::SyncTarget::None, library_id: None, target_id: None, inspection_id: None, initial_publication: false }).unwrap();
}

#[test]
fn retargeted_attempt_without_receipt_or_intent_ends_stale_without_writing() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let owner = effects_owner(&mut store, &intent);
    let (attempt, _) = interrupt_ids_after_intent(&mut store, &owner);
    // The durable cut after the journal freeze and before the intent: nothing can still apply.
    store.device_store().unwrap().connection().execute("DELETE FROM lww_intents WHERE request_id=?1", [&attempt.request_id]).unwrap();
    switch_binding(&mut store);
    let (revision, saved) = (store.revision().unwrap(), effects_conversation(&store));
    let recovered = store.generation_recover(&owner.ticket).unwrap();
    assert_eq!((recovered.phase, recovered.pending_commit), (Phase::Stale, false));
    let record = store.generation_record(&owner.ticket).unwrap();
    assert!(record.attempt.is_none());
    // Settlement discards the frozen rows, and no ID reached the library.
    assert_eq!(record.preparation.unwrap().normalization, Normalization::Pending { assignments: None });
    assert_eq!((store.revision().unwrap(), effects_conversation(&store)), (revision, saved.clone()));
    assert_eq!(saved["message"].as_array().unwrap().iter().filter(|row| row["chatId"].is_null()).count(), 4);
}

#[test]
fn retargeted_quarantined_attempt_resolves_only_proven_discardable_intents() {
    for uncertain in [false, true] {
        let (directory, mut store, intent) = effects_fixture(json!({}));
        let owner = effects_owner(&mut store, &intent);
        let (attempt, _) = interrupt_ids_after_intent(&mut store, &owner);
        store.device_store().unwrap().connection().execute(
            "INSERT INTO lww_intent_failures(request_id,failures,error,quarantined) VALUES(?1,3,'synthetic',1)", [&attempt.request_id]).unwrap();
        if uncertain {
            assert_eq!(store.connection.execute("UPDATE lww_units SET version=?1 WHERE key=?2",
                params![attempt.request_id, r#"["messages","character","conversation"]"#]).unwrap(), 1);
        }
        switch_binding(&mut store);
        let (revision, saved) = (store.revision().unwrap(), effects_conversation(&store));
        let recovered = store.generation_recover(&owner.ticket).unwrap();
        assert_eq!((recovered.phase.clone(), recovered.pending_commit), (Phase::Stale, uncertain));
        let retained = store.generation_record(&owner.ticket).unwrap();
        assert_eq!(retained.attempt.as_ref(), uncertain.then_some(&attempt));
        assert_eq!(store.generation_active().unwrap().iter().any(|active| active.ticket == owner.ticket), uncertain);
        // The retained attempt belongs to the old authority and never protects the retargeted one.
        assert!(!protected(&store, NativeGenerationTarget::Character { character_id: "character" }).unwrap());
        assert_eq!(store.generation_cancel(&owner.ticket).unwrap(), recovered);
        drop(store);
        let mut store = PersistentStore::open(directory.path()).unwrap();
        assert_eq!(store.generation_recover(&owner.ticket).unwrap(), recovered);
        assert_eq!(store.generation_record(&owner.ticket).unwrap().attempt, retained.attempt);
        assert_eq!((store.revision().unwrap(), effects_conversation(&store)), (revision, saved));
    }
}

#[test]
fn quarantine_discard_ends_an_unapplied_effect_stale_and_leaves_a_committed_one_to_its_receipt() {
    for committed in [false, true] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let owner = effects_owner(&mut store, &intent);
        let revision = store.revision().unwrap();
        if committed {
            keep_completed_intents(&store);
            assert!(store.generation_ensure_history_ids(&owner).is_err());
            store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_kept_intent").unwrap();
        } else {
            lww::AFTER_INTENT_RESERVED.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("synthetic kill after the reservation"))));
            assert!(catch_unwind(AssertUnwindSafe(|| store.generation_ensure_history_ids(&owner))).is_err());
        }
        let attempt = store.generation_record(&owner.ticket).unwrap().attempt.unwrap();
        store.device_store().unwrap().connection().execute(
            "INSERT INTO lww_intent_failures(request_id,failures,error,quarantined) VALUES(?1,3,'synthetic',1)", [&attempt.request_id]).unwrap();
        let quarantined = store.lww_quarantined_intents().unwrap().into_iter().find(|intent| intent.request_id == attempt.request_id).unwrap();
        assert!(quarantined.discardable);
        assert!(store.lww_discard_quarantined_intent(&attempt.request_id, &quarantined.token, store.revision().unwrap()).unwrap());
        assert_eq!(pending_intents(&store), 0);
        let record = store.generation_record(&owner.ticket).unwrap();
        if committed {
            // The receipt proves the effect, so the attempt settles from it as it would after a replay.
            assert_eq!(record.attempt, Some(attempt.clone()));
            assert!(!store.generation_recover(&owner.ticket).unwrap().pending_commit);
            let record = store.generation_record(&owner.ticket).unwrap();
            assert_eq!(record.phase, Phase::Running);
            assert_eq!(record.preparation.unwrap().effects.interaction, EffectState::Settled {
                receipt: Some((attempt.request_id, attempt.intent_digest, revision + 1)) });
            assert_eq!(statics(&store), json!({"messages":1,"imports":0}));
        } else {
            assert_eq!((record.phase, record.attempt), (Phase::Stale, None));
            assert!(protected_conversations(store.device_store().unwrap().connection(), &store.connection).unwrap().is_empty());
            assert_eq!((store.revision().unwrap(), statics(&store)), (revision, Value::Null));
        }
    }
}


#[test]
fn send_effect_evidence_requires_complete_original_receipts_and_preserves_target() {
    for memory in [None, Some("Synthetic marker.")] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let (owner, lifecycle, _) = marked_ready(&mut store, &intent);
        let interaction = store.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
        assert_eq!(interaction.affected_unit_keys, send_effect_unit_keys(&intent.target).unwrap().for_effect(SendEffect::Interaction)
            .iter().map(|key| key.as_str().to_owned()).collect::<Vec<_>>());
        let marker = memory.map(|text| json!(text));
        store.generation_send_memory(&owner, &lifecycle, marker.as_ref().map(Some)).unwrap();
        let evidence = store.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
        let keys = send_effect_unit_keys(&intent.target).unwrap();
        let mut expected = keys.for_effect(SendEffect::Interaction);
        if memory.is_some() { expected.extend(keys.for_effect(SendEffect::Memory)); }
        assert_eq!(evidence.affected_unit_keys, expected.into_iter().map(|key| key.as_str().to_owned()).collect::<Vec<_>>());
        assert_eq!(evidence.receipts.len(), if memory.is_some() { 2 } else { 1 });
        let revision = store.revision().unwrap();
        store.generation_send_memory(&owner, &lifecycle, Some(Some(&json!("Must never overwrite the settled marker.")))).unwrap();
        assert_eq!(store.generation_effects_evidence(&owner.ticket).unwrap(), Some(evidence.clone()));
        assert_eq!(store.revision().unwrap(), revision);
        let body = journal_body(&store).unwrap();
        let mut corrupt: Value = serde_json::from_str(&body).unwrap();
        corrupt["journal"]["records"][owner.ticket.sequence.0.to_string()]["preparation"]["effects"]["interaction"] = json!("Pending");
        write_body(&store, &serde_json::to_string(&corrupt).unwrap());
        assert_error(store.generation_effects_evidence(&owner.ticket), "protection-effects");
        write_body(&store, &body);
        let receipt = &evidence.receipts[0];
        for corruption in ["digest", "revision", "missing"] {
            store.connection.execute_batch("CREATE TEMP TABLE saved_effect_receipts AS SELECT * FROM lww_requests").unwrap();
            match corruption {
                "digest" => { store.connection.execute("UPDATE lww_requests SET digest=?2 WHERE request_id=?1", params![receipt.request_id, "0".repeat(64)]).unwrap(); }
                "revision" => { store.connection.execute("UPDATE lww_requests SET revision=revision+1 WHERE request_id=?1", [&receipt.request_id]).unwrap(); }
                _ => { store.connection.execute("DELETE FROM lww_requests WHERE request_id=?1", [&receipt.request_id]).unwrap(); }
            }
            assert_eq!(store.generation_effects_evidence(&owner.ticket).unwrap(), None, "{corruption}");
            store.connection.execute_batch("DELETE FROM lww_requests; INSERT INTO lww_requests SELECT * FROM saved_effect_receipts; DROP TABLE saved_effect_receipts").unwrap();
        }
        store.generation_settle_owned(&owner, TerminalDecision::Cancelled { reason: CancelReason::User }).unwrap();
        assert_eq!(store.generation_target(&owner.ticket).unwrap(), intent.target);
        let mut unknown = owner.ticket.clone(); unknown.sequence = 0.into();
        assert_error(store.generation_target(&unknown), "unknown-ticket");
        let before = journal_body(&store);
        let stage = store.replace_begin().unwrap();
        store.replace_put_root(&stage.staging_id, &json!({"syntheticReplacement":true})).unwrap();
        store.replace_put_presets(&stage.staging_id, &[]).unwrap();
        store.replace_commit(&stage.staging_id, Some(store.revision().unwrap())).unwrap();
        assert_eq!(store.generation_target(&owner.ticket).unwrap(), intent.target);
        assert_eq!(store.generation_effects_evidence(&owner.ticket).unwrap(), None);
        assert_eq!(journal_body(&store), before);
    }
}

#[test]
fn output_metadata_measures_completion_until_the_store_ownership_check() {
    let (_directory, mut store, intents) = owned_fixture(1);
    let (owner, _) = issued(&mut store, &intents[0]);
    let start = std::time::Instant::now() - Duration::from_millis(1234);
    let info = OutputInfo { model: "Synthetic timing model".into(), input_tokens: 3.into(), output_tokens: serde_json::Number::from_f64(7.5).unwrap(),
        max_context: serde_json::Number::from_f64(100.25).unwrap(),
        stage3: 17, stage4_started: Some(start), prompt_info: Some(json!({"promptName":7,"promptToggles":[{"key":"Mode","value":"High"},{"key":"Unset"}]})), tool_calls: Vec::new(), finish: Vec::new(),
        token_breakdown: Some(json!({"chat":2,"prompt":1})), empty: false };
    store.generation_checkpoint_with(&owner, &checkpoint(1, "Synthetic timing output."), Some(&info)).unwrap();
    let end = u64::try_from(start.elapsed().as_millis()).unwrap();
    let row = effects_conversation(&store)["message"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(row["promptInfo"], json!({"promptName":7,"promptToggles":[{"key":"Mode","value":"High"},{"key":"Unset"}]}));
    assert_eq!(row["generationInfo"]["inputTokens"], 3);
    assert_eq!(row["generationInfo"]["outputTokens"], 7.5);
    assert_eq!(row["generationInfo"]["maxContext"], 100.25);
    assert_eq!(row["generationInfo"]["tokenBreakdown"], json!({"chat":2,"prompt":1}));
    assert_eq!(row["generationInfo"]["stageTiming"]["stage3"], 17);
    let elapsed = row["generationInfo"]["stageTiming"]["stage4"].as_u64().unwrap();
    assert!((1234..=end).contains(&elapsed));
}

#[test]
fn retargeted_quarantined_output_preserves_unresolved_evidence_across_library_replacement() {
    let (directory, mut store, intents) = owned_fixture(1);
    let (owner, _) = issued(&mut store, &intents[0]);
    let original = store.generation_target(&owner.ticket).unwrap();
    let attempt = interrupt_after_reservation(&mut store, &owner);
    store.device_store().unwrap().connection().execute(
        "INSERT INTO lww_intent_failures(request_id,failures,error,quarantined) VALUES(?1,3,'synthetic',1)", [&attempt.request_id]).unwrap();
    let stage = store.replace_begin().unwrap();
    store.replace_put_root(&stage.staging_id, &json!({"syntheticReplacement":true})).unwrap();
    store.replace_put_presets(&stage.staging_id, &[]).unwrap();
    store.replace_commit(&stage.staging_id, Some(store.revision().unwrap())).unwrap();
    let revision = store.revision().unwrap();
    let status = store.generation_recover(&owner.ticket).unwrap();
    assert_eq!((status.phase.clone(), status.pending_commit), (Phase::Stale, true));
    assert_eq!(store.generation_resolve_output(&owner, 1, &text_hash("recovered native text")).unwrap(), OutputResolution::Unresolved);
    assert_eq!(store.generation_cancel(&owner.ticket).unwrap(), status);
    assert_eq!(store.generation_effects_evidence(&owner.ticket).unwrap(), None);
    assert_eq!(store.generation_active().unwrap()[0].library_identity, original.library_identity);
    drop(store);
    let mut store = PersistentStore::open(directory.path()).unwrap();
    assert_eq!(store.generation_recover(&owner.ticket).unwrap(), status);
    assert_eq!(store.generation_record(&owner.ticket).unwrap().attempt, Some(attempt));
    assert_eq!(store.generation_target(&owner.ticket).unwrap(), original);
    assert_eq!(store.revision().unwrap(), revision);
}

#[test]
fn retargeted_quarantined_committed_ids_keep_the_exact_receipt() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let owner = effects_owner(&mut store, &intent);
    let (attempt, assignments) = interrupt_ids_after_intent(&mut store, &owner);
    store.device_store().unwrap().connection().execute("CREATE TEMP TABLE saved_generation_intent AS SELECT * FROM lww_intents WHERE request_id=?1", [&attempt.request_id]).unwrap();
    store.lww_recover_intents().unwrap();
    assert_stored_assignments(&store, &assignments);
    // Recreate the real durable cut after the library commit but before device-side completion.
    store.device_store().unwrap().connection().execute_batch("INSERT INTO lww_intents SELECT * FROM saved_generation_intent").unwrap();
    store.device_store().unwrap().connection().execute(
        "INSERT INTO lww_intent_failures(request_id,failures,error,quarantined) VALUES(?1,3,'synthetic',1)", [&attempt.request_id]).unwrap();
    switch_binding(&mut store);
    let revision = store.revision().unwrap();
    let recovered = store.generation_recover(&owner.ticket).unwrap();
    assert_eq!((recovered.phase, recovered.pending_commit), (Phase::Stale, false));
    let record = store.generation_record(&owner.ticket).unwrap();
    assert_eq!(record.preparation.unwrap().normalization, Normalization::Settled {
        receipt: Some((attempt.request_id, attempt.intent_digest, attempt.expected_revision + 1)) });
    assert_stored_assignments(&store, &assignments);
    assert_eq!(store.revision().unwrap(), revision);
}

fn variable_plan(store: &mut PersistentStore, intent: &OllamaIntent, names: &[&str]) -> (Owner, PreparedVariablePlan) {
    let owner = effects_owner(store, intent);
    store.generation_ensure_history_ids(&owner).unwrap();
    let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    (owner, variables_from_snapshot(&snapshot, names))
}

fn variables_from_snapshot(snapshot: &PreparationSnapshot, names: &[&str]) -> PreparedVariablePlan {
    let budget = risunest_ir::Budget::new(risunest_ir::Limits { max_owned_bytes: 1 << 20, max_json_bytes: 1 << 20,
        max_text_units: 1 << 18, max_values: 1 << 16, max_depth: 128, max_work: 1 << 20 },
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))).unwrap();
    let effects: Vec<_> = names.iter().map(|name| risunest_ir::stage::Effect::ChatVariable {
        name: risunest_ir::Text::from_str(name, &budget).unwrap(),
        value: risunest_ir::Value::Text(risunest_ir::Text::from_str("true", &budget).unwrap()),
    }).collect();
    let (plan, result) = crate::native_generation::preparation_effects::preparation_variables(snapshot, &effects);
    result.unwrap();
    written_first(plan)
}

// The script wrote its variables before anything the test stores after it read the plan.
fn written_first(mut plan: PreparedVariablePlan) -> PreparedVariablePlan {
    plan.written_at = plan.assignments.iter().map(|(name, _)| (name.clone(), 0)).collect();
    plan
}

fn variables_ready(store: &mut PersistentStore, intent: &OllamaIntent, names: &[&str]) -> (Owner, String, PreparedVariablePlan) {
    let (owner, plan) = variable_plan(store, intent, names);
    let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    crate::native_generation::prepare::prepare_ollama(&snapshot).unwrap();
    let lifecycle = uuid::Uuid::new_v4().to_string();
    store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
    (owner, lifecycle, plan)
}

fn variable_map(store: &mut PersistentStore, value: Value) {
    store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![UnitMutation::Set {
        key: UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap(), value,
    }]), ..Default::default() }).unwrap();
}

#[test]
fn variables_merge_the_fresh_map_once_and_preserve_arbitrary_unwritten_keys() {
    let (_directory, mut store, mut intent) = effects_fixture(json!({}));
    variable_map(&mut store, json!({"$__internal_ka_first":null,"non-variable":{"old":1},"$other":"old"}));
    intent.target.expected_revision = store.revision().unwrap();
    let (owner, lifecycle, plan) = variables_ready(&mut store, &intent, &["__internal_ka_first", "__internal_da_second", "__internal_ka_first"]);
    assert_eq!(plan.assignments.len(), 3);
    assert_eq!(plan.original["$__internal_ka_first"], Some(Value::Null));
    assert_eq!(plan.original["$__internal_da_second"], None);
    assert_error(store.generation_send_memory(&owner, &lifecycle, Some(Some(&json!("not yet")))), "effects-pending");
    assert_error(store.generation_claim_dispatch(&owner, &lifecycle), "effects-pending");
    assert_error(store.generation_send_variables(&owner, &uuid::Uuid::new_v4().to_string(), &plan), "stale-lifecycle");
    variable_map(&mut store, json!({"$__internal_ka_first":null,"non-variable":{"fresh":2},"$other":"new","foreign":[1,2]}));
    let (revision, count, fence) = (store.revision().unwrap(), receipt_count(&store), store.generation_record(&owner.ticket).unwrap().fence);
    let settled = store.generation_send_variables(&owner, &lifecycle, &plan).unwrap();
    assert_eq!(effects_conversation(&store)["scriptstate"], json!({"$__internal_ka_first":"true","$__internal_da_second":"true",
        "non-variable":{"fresh":2},"$other":"new","foreign":[1,2]}));
    assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + 1, count + 1));
    let record = store.generation_record(&owner.ticket).unwrap();
    assert_eq!(record.fence, fence);
    let EffectState::Settled { receipt: Some(receipt) } = record.preparation.unwrap().effects.variables else { panic!("missing variable receipt") };
    let actual: (String, String, i64) = store.connection.query_row("SELECT request_id,digest,revision FROM lww_requests WHERE revision=?1", [revision + 1],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
    assert_eq!(receipt, actual);
    assert_eq!(settled.committed_revision, Some(receipt.2));
    // Settled effects never overwrite a later edit, including the written key.
    variable_map(&mut store, json!({"$__internal_ka_first":"foreign","keep":false}));
    let revision = store.revision().unwrap();
    assert_eq!(store.generation_send_variables(&owner, &lifecycle, &plan).unwrap(), settled);
    assert_eq!((store.revision().unwrap(), effects_conversation(&store)["scriptstate"].clone()), (revision, json!({"$__internal_ka_first":"foreign","keep":false})));
    store.generation_send_memory(&owner, &lifecycle, None).unwrap();
    assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }));
}

#[test]
fn variables_distinguish_missing_null_noop_and_edited_written_keys() {
    for initial in [None, Some(Value::Null), Some(json!({"$__internal_ka_a":"true","keep":7}))] {
        let (_directory, mut store, mut intent) = effects_fixture(json!({}));
        match initial.clone() {
            Some(value) => variable_map(&mut store, value),
            None => { store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![UnitMutation::Delete {
                key: UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap() }]), ..Default::default() }).unwrap(); }
        }
        intent.target.expected_revision = store.revision().unwrap();
        let (owner, lifecycle, plan) = variables_ready(&mut store, &intent, &["__internal_ka_a"]);
        let (revision, count) = (store.revision().unwrap(), receipt_count(&store));
        store.generation_send_variables(&owner, &lifecycle, &plan).unwrap();
        let changed = i64::from(initial.as_ref().is_none_or(|value| !value.is_object()));
        assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + changed, count + changed));
        let effects = store.generation_record(&owner.ticket).unwrap().preparation.unwrap().effects;
        assert!(matches!(effects.variables, EffectState::Settled { receipt } if receipt.is_some() == (changed == 1)));
        assert_eq!(effects_conversation(&store)["scriptstate"]["$__internal_ka_a"], "true");
    }
    for edited in [json!({"$__internal_ka_a":"true"}), json!({"$__internal_ka_a":null}), json!([]), json!("scalar")] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let (owner, lifecycle, plan) = variables_ready(&mut store, &intent, &["__internal_ka_a"]);
        variable_map(&mut store, edited.clone());
        let revision = store.revision().unwrap();
        assert_eq!(store.generation_send_variables(&owner, &lifecycle, &plan).unwrap().phase, Phase::Running);
        assert_eq!((store.revision().unwrap(), effects_conversation(&store)["scriptstate"].clone()), (revision, edited));
    }
}

#[test]
fn replacing_malformed_scriptstate_obeys_the_snapshot_fence() {
    let (_directory, mut store, intent) = effects_fixture(json!({"conversation":{"scriptstate":[]}}));
    let (owner, lifecycle, plan) = variables_ready(&mut store, &intent, &["tone"]);
    // The plan read an array. A later whole-field clear must not be replaced by the prepared write.
    variable_map(&mut store, Value::Null);
    let revision = store.revision().unwrap();
    assert_eq!(store.generation_send_variables(&owner, &lifecycle, &plan).unwrap().phase, Phase::Running);
    assert_eq!(effects_conversation(&store).get("scriptstate"), Some(&Value::Null));
    assert_eq!(store.revision().unwrap(), revision);
}

#[test]
fn cancellation_between_variable_and_memory_segments_preserves_only_admitted_effects() {
    for after_variables in [false, true] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let (owner, lifecycle, mut plan) = variables_ready(&mut store, &intent, &["__internal_da_a"]);
        let before = effects_conversation(&store);
        plan.last_memory = Some(crate::native_generation::preparation_effects::PreparedMemory {
            value: Some("prepared marker".into()), original: before.get("lastMemory").cloned(),
        });
        if after_variables { store.generation_send_variables(&owner, &lifecycle, &plan).unwrap(); }
        store.generation_cancel(&owner.ticket).unwrap();
        let revision = store.revision().unwrap();
        store.generation_send_variables(&owner, &lifecycle, &plan).unwrap();
        store.generation_send_memory(&owner, &lifecycle, Some(Some(&json!("must not be written")))).unwrap();
        assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Refused(_)));
        let after = effects_conversation(&store);
        assert_eq!(store.revision().unwrap(), revision);
        let memory = if after_variables { Some(json!("prepared marker")) } else { before.get("lastMemory").cloned() };
        assert_eq!(after.get("lastMemory"), memory.as_ref());
        assert_eq!(after["scriptstate"].get("$__internal_da_a").is_some(), after_variables);
        store.generation_settle_lost(&owner).unwrap();
        assert_eq!(store.generation_status(&owner.ticket).unwrap().phase, Phase::Cancelled);
    }
}

#[test]
fn variable_conflict_retry_uses_original_key_expectations_and_fresh_unrelated_values() {
    for same_key in [false, true] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let (owner, lifecycle, plan) = variables_ready(&mut store, &intent, &["__internal_ka_a"]);
        let mut concurrent = store.open_native_job_store().unwrap();
        let ticket = owner.ticket.clone();
        let first_attempt = Arc::new(Mutex::new(None));
        let captured = Arc::clone(&first_attempt);
        lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
            *captured.lock().unwrap() = concurrent.generation_record(&ticket).unwrap().attempt;
            let mutation = UnitMutation::Set {
                key: UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap(),
                value: if same_key { json!({"$__internal_ka_a":"later","foreign":1}) } else { json!({"foreign":1}) },
            };
            let revision = concurrent.revision().unwrap();
            // A competing library transaction changes the map after the first view and frozen attempt.
            // Device admission is already held, so use the real projection mutation inside this transaction.
            super::super::commit::incremental_commit(&mut concurrent.connection, revision, |_, _| Ok(()),
                |tx, generation, _| lww::apply_mutations(tx, generation, std::slice::from_ref(&mutation))).unwrap();
        })));
        let (revision, receipts) = (store.revision().unwrap(), receipt_count(&store));
        let status = store.generation_send_variables(&owner, &lifecycle, &plan).unwrap();
        lww::BEFORE_HELD_COMMIT.with(|hook| hook.borrow_mut().take());
        let first_attempt = first_attempt.lock().unwrap().take().expect("the first variable attempt reached the competing transaction");
        assert_eq!(first_attempt.kind, AttemptKind::Effect { effect: SendEffect::Variables });
        assert_eq!(status.phase, Phase::Running);
        assert_eq!(store.revision().unwrap(), revision + if same_key { 1 } else { 2 });
        assert_eq!(receipt_count(&store), receipts + i64::from(!same_key));
        assert_eq!(effects_conversation(&store)["scriptstate"], json!({"$__internal_ka_a": if same_key { "later" } else { "true" },"foreign":1}));
        let variables = store.generation_record(&owner.ticket).unwrap().preparation.unwrap().effects.variables;
        if same_key { assert_eq!(variables, EffectState::Settled { receipt: None }); }
        else {
            let EffectState::Settled { receipt: Some((request_id, _, settled_at)) } = variables else { panic!("missing retry receipt") };
            assert_ne!(request_id, first_attempt.request_id);
            assert_eq!(settled_at, revision + 2);
        }
        assert!(!status.pending_commit);
    }
}

fn lose_variable_ack(store: &PersistentStore, ticket: &Ticket) {
    let path = format!("$.journal.records.\"{}\".attempt", ticket.sequence.0);
    store.device_store().unwrap().connection().execute_batch(&format!(r#"
        CREATE TEMP TRIGGER synthetic_variable_ack BEFORE UPDATE ON device_settings
        WHEN OLD.key='native-generation-journal-v1'
            AND json_extract(OLD.value,'{path}.kind.Effect.effect')='Variables'
            AND json_type(NEW.value,'{path}')='null'
        BEGIN SELECT RAISE(ABORT,'synthetic lost variable acknowledgement'); END;
    "#)).unwrap();
}

#[test]
fn real_lore_failure_prefix_survives_lost_ack_without_repreparation() {
    use crate::native_generation::cbs::HostCapture;
    let now = i64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()).unwrap();
    for lost_ack in [false, true] {
        let mut case = json!({
            "character":{"loreSettings":{"recursiveScanning":false,"tokenBudget":1000,"scanDepth":10},"globalLore":[
                {"id":"flag","key":"","alwaysActive":true,"content":"@@keep_activate_after_match\nOwned lore.","insertorder":200},
                {"id":"failing","key":"","alwaysActive":true,"content":"@@keep_activate_after_match\n<|endoftext|>","insertorder":100}
            ]}
        });
        case["messages"] = super::preparation_tests::cases()["effectMessages"].clone();
        case["messages"][0]["name"] = json!("Synthetic foreign speaker");
        let (_directory, mut store, mut intent) = super::preparation_tests::stored(&super::preparation_tests::database(&case));
        intent.host = Some(HostCapture::new(vec![(now - 86_400_000, 0)], now + 86_400_000));
        let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
        let before = effects_conversation(&store);
        let error = PreparationError::Tokenizer("disallowed_special_token".into());
        if lost_ack { lose_variable_ack(&store, &ticket); }
        let prepared = service::prepare_reserved_ollama(&mut store, &ticket);
        if lost_ack {
            assert!(prepared.is_err());
        } else {
            assert!(matches!(prepared.unwrap(), PreparedGeneration::Failed { error: actual, status }
                if actual == error && status.phase == Phase::Failed));
        }
        let frozen = store.generation_record(&ticket).unwrap();
        assert_eq!(frozen.preparation.as_ref().unwrap().error, Some(error.clone()));
        assert_eq!((frozen.preparation.as_ref().unwrap().ready, frozen.execution), (false, None));
        assert_eq!(effects_conversation(&store)["scriptstate"]["$__internal_ka_flag"], "true");
        assert!(effects_conversation(&store)["scriptstate"].get("$__internal_ka_failing").is_none());
        assert_eq!(effects_conversation(&store).get("lastMemory"), before.get("lastMemory"));
        let attempt = frozen.attempt;
        if lost_ack {
            assert_eq!(attempt.as_ref().unwrap().kind, AttemptKind::Effect { effect: SendEffect::Variables });
            store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_variable_ack").unwrap();
        } else {
            assert!(attempt.is_none());
        }
        variable_map(&mut store, json!({"$__internal_ka_flag":"foreign","unrelated":{"keep":1}}));
        let revision = store.revision().unwrap();
        service::BEFORE_PREPARATION.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("must not reevaluate failed lore"))));
        let mut retry = store.open_native_job_store().unwrap();
        assert!(matches!(service::prepare_reserved_ollama(&mut retry, &ticket).unwrap(), PreparedGeneration::Existing(status) if status.phase == Phase::Failed));
        service::BEFORE_PREPARATION.with(|hook| hook.borrow_mut().take());
        let status = retry.generation_status(&ticket).unwrap();
        assert_eq!((status.phase, status.preparation_ready, status.preparation_error), (Phase::Failed, false, Some(error)));
        assert_eq!(store.revision().unwrap(), revision);
        assert_eq!(effects_conversation(&store)["scriptstate"], json!({"$__internal_ka_flag":"foreign","unrelated":{"keep":1}}));
        assert_eq!(effects_conversation(&store).get("lastMemory"), before.get("lastMemory"));
        let evidence = retry.generation_effects_evidence(&ticket).unwrap().unwrap();
        assert_eq!(evidence.receipts.len(), 2);
        if let Some(attempt) = attempt {
            assert!(evidence.receipts.iter().any(|receipt| receipt.request_id == attempt.request_id && receipt.revision == attempt.expected_revision + 1));
        }
        let record = retry.generation_record(&ticket).unwrap();
        assert!(record.attempt.is_none() && record.execution.is_none());
    }
}

#[test]
fn failed_preparation_pins_original_error_with_prefix_and_recovers_without_recomputing() {
    for recovery in ["resume", "cancel", "recover", "snapshot"] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let (owner, plan) = trigger_plan(&mut store, &intent, &|budget| vec![
            chat_variable("__internal_ka_a", text_value("true", budget), budget),
            risunest_ir::stage::Effect::ChatField { field: risunest_ir::Text::from_str("lastMemory", budget).unwrap(), value: text_value("prepared marker", budget) },
        ]);
        let error = PreparationError::ContextLimit;
        lose_variable_ack(&store, &owner.ticket);
        let revision = store.revision().unwrap();
        assert!(store.generation_fail_preparation_with_variables(&owner, error.clone(), &plan).is_err());
        let frozen = store.generation_record(&owner.ticket).unwrap();
        assert_eq!((frozen.phase, frozen.preparation.as_ref().unwrap().ready, frozen.execution), (Phase::Running, false, None));
        assert_eq!(frozen.preparation.unwrap().error, Some(error.clone()));
        let attempt = frozen.attempt.unwrap();
        assert_eq!(attempt.kind, AttemptKind::Effect { effect: SendEffect::Variables });
        assert_eq!(store.revision().unwrap(), revision + 1);
        assert_eq!(effects_conversation(&store)["lastMemory"], "prepared marker");
        store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_variable_ack").unwrap();
        variable_map(&mut store, json!({"$__internal_ka_a":"foreign","unrelated":42}));
        let revision = store.revision().unwrap();
        service::BEFORE_PREPARATION.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("must not recompute a pinned failure"))));
        let mut retry = store.open_native_job_store().unwrap();
        match recovery {
            "resume" => assert!(matches!(service::prepare_reserved_ollama(&mut retry, &owner.ticket).unwrap(), PreparedGeneration::Existing(status) if status.phase == Phase::Failed)),
            "cancel" => assert_eq!(retry.generation_cancel(&owner.ticket).unwrap().phase, Phase::Failed),
            "recover" => assert_eq!(retry.generation_recover(&owner.ticket).unwrap().phase, Phase::Failed),
            _ => assert!(retry.generation_owned_preparation_snapshot(&owner).unwrap().is_none()),
        }
        service::BEFORE_PREPARATION.with(|hook| hook.borrow_mut().take());
        let status = retry.generation_status(&owner.ticket).unwrap();
        assert_eq!((status.phase, status.preparation_ready, status.preparation_error), (Phase::Failed, false, Some(error)));
        assert_eq!(store.revision().unwrap(), revision);
        assert_eq!(effects_conversation(&store)["scriptstate"], json!({"$__internal_ka_a":"foreign","unrelated":42}));
        assert_eq!(effects_conversation(&store)["lastMemory"], "prepared marker");
        let evidence = retry.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
        assert!(evidence.receipts.iter().any(|receipt| receipt.request_id == attempt.request_id && receipt.revision == revision - 1));
    }
}

#[test]
fn cancelled_preparation_and_definitely_unapplied_failure_do_not_replay_a_variable_plan() {
    for cancel_first in [false, true] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let (owner, plan) = variable_plan(&mut store, &intent, &["__internal_da_a"]);
        let before = effects_conversation(&store);
        let revision = store.revision().unwrap();
        if cancel_first {
            store.generation_cancel(&owner.ticket).unwrap();
            assert_eq!(store.generation_fail_preparation_with_variables(&owner, PreparationError::ContextLimit, &plan).unwrap().phase, Phase::Cancelled);
        } else {
            let blocker = store.open_native_job_store().unwrap();
            let admission = blocker.acquire_intent_admission().unwrap();
            assert!(matches!(store.generation_fail_preparation_with_variables(&owner, PreparationError::ContextLimit, &plan), Err(StoreError::CommitBusy)));
            drop(admission);
            let pinned = store.generation_record(&owner.ticket).unwrap();
            assert!(pinned.attempt.is_none());
            assert_eq!(pinned.preparation.unwrap().error, Some(PreparationError::ContextLimit));
            assert!(matches!(store.generation_resume_preparation(&owner.ticket).unwrap(), Start::Existing(status)
                if status.phase == Phase::Failed && status.preparation_error == Some(PreparationError::ContextLimit)));
        }
        assert_eq!((store.revision().unwrap(), effects_conversation(&store)), (revision, before));
    }
}

#[test]
fn variables_follow_captured_preset_identity_and_canonical_gui_selection() {
    for change in ["equivalent", "same-preset", "override", "switch", "reorder", "removed"] {
        let (_directory, mut store, mut intent) = effects_fixture(json!({}));
        let original = store.read_preset("preset-a", None).unwrap().unwrap().value;
        let mut other = original.clone(); other["id"] = json!("preset-b");
        store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), replace_presets: Some(vec![original.clone(), other.clone()]),
            root_mutations: Some(vec![RootMutation::Delete { key: "botPresetsId".into() }]), ..Default::default() }).unwrap();
        if change == "override" { intent.effective_preset_id = "preset-b".into(); }
        intent.target.expected_revision = store.revision().unwrap();
        let (owner, lifecycle, plan) = variables_ready(&mut store, &intent, &["__internal_ka_a"]);
        assert_eq!(plan.selected_preset_id.as_deref(), Some("preset-a"));
        let mut captured = original.clone(); captured["temperature"] = json!(23);
        let (presets, selection) = match change {
            "switch" => (vec![original, other], json!("preset-b")),
            "reorder" => (vec![other, original], json!(0)),
            "removed" => (vec![other], json!(0)),
            _ => (vec![captured, other], json!("preset-a")),
        };
        store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), replace_presets: Some(presets),
            root_mutations: Some(vec![RootMutation::Set { key: "botPresetsId".into(), value: selection }]), ..Default::default() }).unwrap();
        let revision = store.revision().unwrap();
        let stale = matches!(change, "switch" | "reorder" | "removed");
        let status = store.generation_send_variables(&owner, &lifecycle, &plan).unwrap();
        assert_eq!(status.phase, if stale { Phase::Stale } else { Phase::Running }, "{change}");
        assert_eq!(store.revision().unwrap(), revision + i64::from(!stale));
        assert_eq!(effects_conversation(&store)["scriptstate"].get("$__internal_ka_a").is_some(), !stale);
    }
}

#[test]
fn variable_attempt_windows_preserve_frozen_identity_and_protection() {
    for failure in [false, true] {
        for window in ["before-intent", "durable-intent", "receipt"] {
            let (_directory, mut store, intent) = effects_fixture(json!({}));
            let (owner, mut plan) = variable_plan(&mut store, &intent, &["__internal_ka_a"]);
            // The author note is part of the same frozen write: both values land, or neither.
            plan.note = Some(crate::native_generation::preparation_effects::PreparedNote { value: json!("Trigger note."),
                original: Some(json!("Synthetic author note.")) });
            let lifecycle = uuid::Uuid::new_v4().to_string();
            if !failure { store.generation_mark_ready_owned(&owner, &lifecycle).unwrap(); }
            let revision = store.revision().unwrap();
            if window == "receipt" { lose_variable_ack(&store, &owner.ticket); }
            else { lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("synthetic variable intent interruption")))); }
            let write = catch_unwind(AssertUnwindSafe(|| if failure {
                store.generation_fail_preparation_with_variables(&owner, PreparationError::ContextLimit, &plan)
            } else { store.generation_send_variables(&owner, &lifecycle, &plan) }));
            assert!(if window == "receipt" { write.unwrap().is_err() } else { write.is_err() });
            let frozen = store.generation_record(&owner.ticket).unwrap();
            let attempt = frozen.attempt.clone().unwrap();
            assert_eq!(frozen.preparation.as_ref().unwrap().error, failure.then_some(PreparationError::ContextLimit));
            assert_eq!(attempt.kind, AttemptKind::Effect { effect: SendEffect::Variables });
            if window == "before-intent" {
                // Model an intent row removed outside the product: no receipt exists, and recovery has no known-unapplied proof.
                store.device_store().unwrap().connection().execute("DELETE FROM lww_intents WHERE request_id=?1", [&attempt.request_id]).unwrap();
                for _ in 0..2 { assert_error(store.generation_recover(&owner.ticket), "receipt-missing"); }
                assert_eq!(store.generation_record(&owner.ticket).unwrap().attempt, Some(attempt));
                assert!(store.generation_status(&owner.ticket).unwrap().pending_commit);
                assert!(protected(&store, NativeGenerationTarget::Character { character_id:"character" }).unwrap());
                assert!(store.generation_active().unwrap().iter().any(|active| active.ticket == owner.ticket));
                assert_eq!(store.revision().unwrap(), revision);
                assert_eq!(effects_conversation(&store)["note"], "Synthetic author note.");
                continue;
            }
            if window == "receipt" {
                store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_variable_ack").unwrap();
                variable_map(&mut store, json!({"$__internal_ka_a":"foreign","keep":1}));
            }
            let recovered = store.generation_recover(&owner.ticket).unwrap();
            assert_eq!(recovered.phase, if failure { Phase::Failed } else { Phase::Running });
            assert!(!recovered.pending_commit);
            let record = store.generation_record(&owner.ticket).unwrap();
            assert_eq!(record.preparation.as_ref().unwrap().error, failure.then_some(PreparationError::ContextLimit));
            assert_eq!(record.preparation.unwrap().effects.variables, EffectState::Settled {
                receipt: Some((attempt.request_id, attempt.intent_digest, revision + 1)) });
            assert_eq!(effects_conversation(&store)["scriptstate"]["$__internal_ka_a"], if window == "receipt" { "foreign" } else { "true" });
            assert_eq!(effects_conversation(&store)["note"], "Trigger note.");
            assert_eq!(store.revision().unwrap(), revision + if window == "receipt" { 2 } else { 1 });
        }
    }
}

#[test]
fn pinned_variable_failure_recovers_after_process_restart_with_its_original_receipt() {
    const TEST: &str = "pinned_variable_failure_recovers_after_process_restart_with_its_original_receipt";
    if let Some(root) = restart_root(TEST) {
        let saved: Value = serde_json::from_slice(&std::fs::read(root.join("variable-failure.json")).unwrap()).unwrap();
        let ticket: Ticket = serde_json::from_value(saved["ticket"].clone()).unwrap();
        let mut store = PersistentStore::open(&root).unwrap();
        service::BEFORE_PREPARATION.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("foreign recovery must not recompute"))));
        assert!(matches!(service::prepare_reserved_ollama(&mut store, &ticket).unwrap(), PreparedGeneration::Existing(status)
            if status.phase == Phase::Failed && status.preparation_error == Some(PreparationError::ContextLimit)));
        service::BEFORE_PREPARATION.with(|hook| hook.borrow_mut().take());
        let receipt = store.generation_record(&ticket).unwrap().preparation.unwrap().effects.variables;
        assert_eq!(serde_json::to_value(receipt).unwrap(), saved["receipt"]);
        assert_eq!(store.revision().unwrap(), saved["revision"].as_i64().unwrap());
        assert_eq!(effects_conversation(&store)["scriptstate"]["$__internal_ka_a"], "foreign");
        return;
    }
    let (directory, mut store, intent) = effects_fixture(json!({}));
    let (owner, plan) = variable_plan(&mut store, &intent, &["__internal_ka_a"]);
    lose_variable_ack(&store, &owner.ticket);
    assert!(store.generation_fail_preparation_with_variables(&owner, PreparationError::ContextLimit, &plan).is_err());
    let attempt = store.generation_record(&owner.ticket).unwrap().attempt.unwrap();
    store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_variable_ack").unwrap();
    variable_map(&mut store, json!({"$__internal_ka_a":"foreign"}));
    let receipt = EffectState::Settled { receipt: Some((attempt.request_id, attempt.intent_digest, attempt.expected_revision + 1)) };
    std::fs::write(directory.path().join("variable-failure.json"), serde_json::to_vec(&json!({"ticket":owner.ticket,"receipt":receipt,"revision":store.revision().unwrap()})).unwrap()).unwrap();
    run_in_restarted_process(TEST, directory.path());
}

#[test]
fn failed_variable_conflicts_retry_only_the_retained_live_plan_and_keep_original_error() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let (owner, plan) = variable_plan(&mut store, &intent, &["__internal_ka_a"]);
    let revision = store.revision().unwrap();
    conflict_held_commits(store.open_native_job_store().unwrap(), 2);
    let status = store.generation_fail_preparation_with_variables(&owner, PreparationError::ContextLimit, &plan).unwrap();
    assert_eq!((status.phase, status.preparation_error, status.pending_commit), (Phase::Failed, Some(PreparationError::ContextLimit), false));
    assert_eq!(store.revision().unwrap(), revision + 3);
    assert_eq!(effects_conversation(&store)["scriptstate"]["$__internal_ka_a"], "true");
}

fn preparing_owner(store: &mut PersistentStore, intent: &OllamaIntent) -> (Owner, String) {
    let ticket = service::reserve_ollama(store, intent).unwrap();
    let owner = Owner { ticket, session: runtime_session_id().into(), token: uuid::Uuid::new_v4().to_string() };
    let lifecycle = uuid::Uuid::new_v4().to_string();
    assert!(matches!(store.generation_begin_preparing(&owner, &lifecycle).unwrap(), Start::Started { .. }));
    (owner, lifecycle)
}

fn preparing_plan(store: &mut PersistentStore, intent: &OllamaIntent) -> (Owner, String, PreparedVariablePlan) {
    let (owner, lifecycle) = preparing_owner(store, intent);
    store.generation_ensure_history_ids(&owner).unwrap();
    let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    (owner, lifecycle, variables_from_snapshot(&snapshot, &["__internal_ka_a"]))
}

fn preparing_commit_cut(flag: Arc<AtomicBool>, admission: PersistentStore, skip: usize, before: bool,
    captured: std::rc::Rc<std::cell::RefCell<Option<WorkingSetCommit>>>) {
    lww::BEFORE_COMMIT_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move |commit| {
        if skip != 0 { preparing_commit_cut(flag, admission, skip - 1, before, captured); return; }
        captured.replace(Some(commit.clone()));
        if before {
            admission.holding_admission(|| flag.store(true, Ordering::Release)).unwrap();
        } else {
            lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || flag.store(true, Ordering::Release))));
        }
    })));
}

#[test]
fn preparing_begin_admits_only_the_acknowledged_owner_and_a_failed_admission_stays_reserved() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let ticket = service::reserve_ollama(&mut store, &intent).unwrap();
    let companion = service::reserve_ollama(&mut store, &intent).unwrap();
    let owner = Owner { ticket: ticket.clone(), session: runtime_session_id().into(), token: uuid::Uuid::new_v4().to_string() };
    let lifecycle = uuid::Uuid::new_v4().to_string();
    let before = journal_body(&store).unwrap();
    let (revision, receipts) = (store.revision().unwrap(), receipt_count(&store));
    assert_error(store.generation_begin_preparing(&owner, "missing"), "preparing-owner");
    assert_error(store.generation_begin_preparing_limited(&owner, &lifecycle, before.len()), "protection-journal-limit");
    assert_eq!(journal_body(&store).unwrap(), before);
    store.device_store().unwrap().connection().execute_batch(&format!(
        "CREATE TEMP TRIGGER preparing_admission_failure BEFORE UPDATE ON device_settings
         WHEN OLD.key='native-generation-journal-v1' AND json_extract(NEW.value,'$.journal.records.\"{}\".preparing') IS NOT NULL
         BEGIN SELECT RAISE(ABORT,'synthetic preparing admission failure'); END;", ticket.sequence.0)).unwrap();
    assert!(store.generation_begin_preparing(&owner, &lifecycle).is_err());
    assert_eq!(journal_body(&store).unwrap(), before);
    assert_eq!(store.generation_status(&ticket).unwrap().phase, Phase::Reserved);
    store.device_store().unwrap().connection().execute_batch("DROP TRIGGER preparing_admission_failure").unwrap();
    let companion_before = store.generation_record(&companion).unwrap();
    assert!(matches!(store.generation_begin_preparing(&owner, &lifecycle).unwrap(), Start::Started { owner: admitted, .. } if admitted.ticket == owner.ticket && admitted.session == owner.session && admitted.token == owner.token));
    assert_eq!(store.generation_record(&companion).unwrap(), companion_before);
    let competing = Owner { ticket: companion.clone(), ..owner.clone() };
    assert_error(store.generation_begin_preparing(&competing, &uuid::Uuid::new_v4().to_string()).map(|_| ()), "target-active");
    assert_eq!(store.generation_status(&companion).unwrap().phase, Phase::Reserved);
    assert!(matches!(store.generation_resume_preparation(&ticket).unwrap(), Start::Existing(status) if status.phase == Phase::Running));
    assert!(matches!(store.generation_begin_preparing(&owner, &lifecycle).unwrap(), Start::Existing(_)));
    assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision, receipts));
    assert_eq!(store.generation_settle_preparing_lost(&owner, &lifecycle).unwrap().phase, Phase::Interrupted);
}

#[test]
fn preparing_authority_members_and_completion_phases_fail_closed_without_writes() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let (owner, lifecycle) = preparing_owner(&mut store, &intent);
    let body = journal_body(&store).unwrap();
    let original: Value = serde_json::from_str(&body).unwrap();
    let key = owner.ticket.sequence.0.to_string();
    let revision = store.revision().unwrap();
    for missing in ["preparing", "session", "owner", "lifecycle_id", "cancel", "hard_cancel", "completion"] {
        let mut broken = original.clone();
        let record = &mut broken["journal"]["records"][&key];
        if matches!(missing, "preparing" | "session" | "owner") { record.as_object_mut().unwrap().remove(missing); }
        else { record["preparing"].as_object_mut().unwrap().remove(missing); }
        let bad = serde_json::to_string(&broken).unwrap();
        write_body(&store, &bad);
        assert!(store.generation_status(&owner.ticket).is_err(), "{missing}");
        assert!(store.generation_cancel(&owner.ticket).is_err(), "{missing}");
        assert_eq!(journal_body(&store).unwrap(), bad);
    }
    for corruption in ["uuid", "owner", "session", "reserved", "ready", "execution", "completion", "hard", "reason"] {
        let mut broken = original.clone();
        let record = &mut broken["journal"]["records"][&key];
        match corruption {
            "uuid" => record["preparing"]["lifecycle_id"] = json!("not-a-lifecycle"),
            "owner" | "session" => record[corruption] = Value::Null,
            "reserved" => record["phase"] = json!("reserved"),
            "ready" => record["preparation"]["ready"] = json!(true),
            "execution" => record["execution"] = json!({"lifecycle_id":lifecycle,"dispatch_id":null,"cancel":null,"terminal":null,"output_receipt":null}),
            "completion" => record["preparing"]["completion"] = json!("Ready"),
            "hard" => record["preparing"]["hard_cancel"] = json!(true),
            _ => record["preparing"]["cancel"] = json!(CancelReason::Edit),
        }
        write_body(&store, &serde_json::to_string(&broken).unwrap());
        if matches!(corruption, "reason" | "hard" | "completion") {
            assert_error(store.generation_status(&owner.ticket), "protection-preparing");
        } else { assert!(store.generation_status(&owner.ticket).is_err(), "{corruption}"); }
    }
    let duplicate = body.replacen("\"preparing\":", "\"preparing\":null,\"preparing\":", 1);
    write_body(&store, &duplicate);
    assert!(store.generation_status(&owner.ticket).is_err());
    write_body(&store, &body);
    assert_eq!(store.revision().unwrap(), revision);
    let wrong_owner = Owner { token: uuid::Uuid::new_v4().to_string(), ..owner.clone() };
    assert_error(store.generation_complete_preparing(&wrong_owner, &lifecycle, PreparingOutcome::Ready, &PreparedVariablePlan::default()), "stale-owner");
    let wrong = uuid::Uuid::new_v4().to_string();
    assert_error(store.generation_complete_preparing(&owner, &wrong, PreparingOutcome::Ready, &PreparedVariablePlan::default()), "stale-lifecycle");
    assert_error(store.generation_promote_preparing(&owner, &wrong), "stale-lifecycle");
    assert_error(store.generation_settle_preparing_lost(&owner, &wrong), "stale-lifecycle");
    assert_error(store.generation_mark_ready_owned(&owner, &lifecycle), "preparing-owned");
    assert_error(store.generation_finish(&owner, true), "preparing-owned");
    assert_eq!(journal_body(&store).unwrap(), body);
    // Corrupt a genuine successful pre-ready checkpoint, so normalization/receipts remain independently valid.
    store.generation_ensure_history_ids(&owner).unwrap();
    store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Ready, &PreparedVariablePlan::default()).unwrap();
    let checkpoint = journal_body(&store).unwrap();
    let valid: Value = serde_json::from_str(&checkpoint).unwrap();
    let (revision, conversation) = (store.revision().unwrap(), effects_conversation(&store));
    for corruption in ["soft-ready", "hard-ready", "authority-ready", "completed"] {
        let mut broken = valid.clone();
        let record = &mut broken["journal"]["records"][&key];
        match corruption {
            "completed" => record["phase"] = serde_json::to_value(Phase::Completed).unwrap(),
            reason => {
                record["preparing"]["cancel"] = serde_json::to_value(
                    if reason == "authority-ready" { CancelReason::Authority } else { CancelReason::User }).unwrap();
                record["preparing"]["hard_cancel"] = json!(reason != "soft-ready");
            }
        }
        let bad = serde_json::to_string(&broken).unwrap();
        write_body(&store, &bad);
        assert_error(store.generation_status(&owner.ticket), "protection-preparing");
        assert_error(protected(&store, NativeGenerationTarget::Character { character_id: "character" }), "protection-preparing");
        assert_error(store.generation_promote_preparing(&owner, &lifecycle), "protection-preparing");
        assert_error(store.generation_cancel(&owner.ticket), "protection-preparing");
        assert_eq!(journal_body(&store).unwrap(), bad);
        assert_eq!((store.revision().unwrap(), effects_conversation(&store)), (revision, conversation.clone()));
    }
    write_body(&store, &checkpoint);
    // A real cancellation normalizes Ready to Cancelled, preserving valid terminal Preparing evidence.
    store.generation_cancel(&owner.ticket).unwrap();
    assert_eq!(store.generation_promote_preparing(&owner, &lifecycle).unwrap().phase, Phase::Cancelled);
    assert_eq!(store.generation_status(&owner.ticket).unwrap().phase, Phase::Cancelled);
}

#[test]
fn preparing_terminal_phase_matrix_rejects_forged_ends_without_releasing_protection() {
    for producer in ["uncomputed", "ready", "failed", "stopped", "user-stopped", "hard-lost", "hard-cancelled"] {
        let (_directory, mut store, intent) = if producer == "stopped" { stopping_fixture() } else { effects_fixture(json!({})) };
        let (owner, lifecycle) = preparing_owner(&mut store, &intent);
        if matches!(producer, "ready" | "failed" | "stopped" | "user-stopped") {
            store.generation_ensure_history_ids(&owner).unwrap();
            let error = PreparationError::ContextLimit;
            if producer == "user-stopped" { store.generation_cancel(&owner.ticket).unwrap(); }
            let outcome = match producer {
                "failed" => PreparingOutcome::Failed(&error), "stopped" => PreparingOutcome::Stopped,
                "user-stopped" => PreparingOutcome::UserStopped, _ => PreparingOutcome::Ready,
            };
            store.generation_complete_preparing(&owner, &lifecycle, outcome, &PreparedVariablePlan::default()).unwrap();
        } else if producer.starts_with("hard-") {
            store.generation_cancel_for(&owner.ticket, CancelReason::Authority).unwrap();
            if producer == "hard-lost" { store.generation_settle_preparing_lost(&owner, &lifecycle).unwrap(); }
            else { store.generation_ensure_history_ids(&owner).unwrap(); }
        }
        let original = journal_body(&store).unwrap();
        let value: Value = serde_json::from_str(&original).unwrap();
        let key = owner.ticket.sequence.0.to_string();
        let (revision, conversation) = (store.revision().unwrap(), effects_conversation(&store));
        for phase in [Phase::Reserved, Phase::Running, Phase::Completed, Phase::Cancelled, Phase::Stale, Phase::Interrupted, Phase::Failed] {
            let allowed = match producer {
                "failed" => matches!(phase, Phase::Running | Phase::Failed | Phase::Stale),
                "stopped" | "user-stopped" => matches!(phase, Phase::Running | Phase::Cancelled | Phase::Stale),
                "hard-lost" | "hard-cancelled" => matches!(phase, Phase::Running | Phase::Cancelled | Phase::Interrupted | Phase::Stale),
                _ => matches!(phase, Phase::Running | Phase::Interrupted | Phase::Stale),
            };
            let mut changed = value.clone();
            changed["journal"]["records"][&key]["phase"] = serde_json::to_value(&phase).unwrap();
            let body = serde_json::to_string(&changed).unwrap();
            write_body(&store, &body);
            if allowed {
                assert_eq!(store.generation_status(&owner.ticket).unwrap().phase, phase, "{producer}");
            } else {
                let code = if phase == Phase::Reserved && matches!(producer, "failed" | "stopped") {
                    "protection-preparation"
                } else { "protection-preparing" };
                assert_error(store.generation_status(&owner.ticket), code);
                assert_error(protected(&store, NativeGenerationTarget::Character { character_id: "character" }), code);
                assert_error(store.generation_cancel(&owner.ticket), code);
                assert_error(store.generation_promote_preparing(&owner, &lifecycle), code);
                assert_eq!(journal_body(&store).unwrap(), body);
                assert_eq!((store.revision().unwrap(), effects_conversation(&store)), (revision, conversation.clone()));
            }
        }
        write_body(&store, &original);
        assert!(store.generation_status(&owner.ticket).is_ok(), "{producer}");
    }
}

#[test]
fn preparing_failure_before_normalization_rolls_back_and_retries_without_effects_or_replay() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let (owner, lifecycle) = preparing_owner(&mut store, &intent);
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let nonempty = variables_from_snapshot(&snapshot, &["__internal_ka_a"]);
    // The owner reports a failure before the Interaction and ID normalization.
    let error = PreparationError::Unsupported("triggers".into());
    let (before, revision, receipts, conversation) = (journal_body(&store).unwrap(), store.revision().unwrap(),
        receipt_count(&store), effects_conversation(&store));
    for outcome in [PreparingOutcome::Ready, PreparingOutcome::UserStopped, PreparingOutcome::Stopped] {
        assert_error(store.generation_complete_preparing(&owner, &lifecycle, outcome, &PreparedVariablePlan::default()), "normalization-pending");
    }
    assert_error(store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Failed(&error), &nonempty), "normalization-pending");
    assert_eq!(journal_body(&store).unwrap(), before);
    let phase_path = format!("$.journal.records.\"{}\".phase", owner.ticket.sequence.0);
    store.device_store().unwrap().connection().execute_batch(&format!(
        "CREATE TEMP TRIGGER early_preparing_failure BEFORE UPDATE ON device_settings
         WHEN OLD.key='native-generation-journal-v1' AND json_extract(NEW.value,'{phase_path}')='failed'
         BEGIN SELECT RAISE(ABORT,'synthetic early failure acknowledgement'); END;")).unwrap();
    assert!(store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Failed(&error), &PreparedVariablePlan::default()).is_err());
    assert_eq!(journal_body(&store).unwrap(), before);
    assert_eq!((store.revision().unwrap(), receipt_count(&store), effects_conversation(&store)), (revision, receipts, conversation.clone()));
    store.device_store().unwrap().connection().execute_batch("DROP TRIGGER early_preparing_failure").unwrap();
    let failed = store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Failed(&error), &PreparedVariablePlan::default()).unwrap();
    assert_eq!((failed.phase.clone(), failed.preparation_error.clone(), failed.pending_commit), (Phase::Failed, Some(error), false));
    let record = store.generation_record(&owner.ticket).unwrap();
    assert!(record.preparation.as_ref().unwrap().host.is_none());
    assert!(record.execution.is_none() && record.attempt.is_none());
    assert!(store.generation_effects_evidence(&owner.ticket).unwrap().unwrap().receipts.is_empty());
    assert_eq!(store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Failed(&PreparationError::ContextLimit), &PreparedVariablePlan::default()).unwrap(), failed);
    assert!(matches!(store.generation_resume_preparation(&owner.ticket).unwrap(), Start::Existing(status) if status == failed));
    assert_eq!((store.revision().unwrap(), receipt_count(&store), effects_conversation(&store)), (revision, receipts, conversation));
}

#[test]
fn preparing_early_failure_cannot_erase_an_unresolved_interaction_attempt() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let (owner, lifecycle) = preparing_owner(&mut store, &intent);
    lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("synthetic preparing Interaction cut"))));
    assert!(catch_unwind(AssertUnwindSafe(|| store.generation_ensure_history_ids(&owner))).is_err());
    let attempt = store.generation_record(&owner.ticket).unwrap().attempt.unwrap();
    assert_eq!(attempt.kind, AttemptKind::Effect { effect: SendEffect::Interaction });
    store.device_store().unwrap().connection().execute("DELETE FROM lww_intents WHERE request_id=?1", [&attempt.request_id]).unwrap();
    let (before, revision, conversation) = (journal_body(&store).unwrap(), store.revision().unwrap(), effects_conversation(&store));
    for _ in 0..2 {
        assert_error(store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Failed(&PreparationError::ContextLimit),
            &PreparedVariablePlan::default()), "receipt-missing");
        assert_eq!(journal_body(&store).unwrap(), before);
        assert!(protected(&store, NativeGenerationTarget::Character { character_id: "character" }).unwrap());
        assert_eq!((store.revision().unwrap(), effects_conversation(&store)), (revision, conversation.clone()));
    }
}


#[test]
fn preparing_prefix_settles_before_ready_and_modern_memory_keeps_sets_or_deletes() {
    use crate::native_generation::preparation_effects::{preparation_variables, PreparedMemory};
    for memory in ["keep", "set", "delete"] {
        let (_directory, mut store, intent) = effects_fixture(json!({"conversation":{"lastMemory":"old marker","supaMemoryData":"old summary"}}));
        let (owner, lifecycle, _) = preparing_plan(&mut store, &intent);
        let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
        let budget = plan_budget();
        let (mut plan, converted) = preparation_variables(&snapshot, &[
            chat_variable("__internal_ka_a", text_value("true", &budget), &budget),
            author_note("New note.", &budget),
            risunest_ir::stage::Effect::Message(risunest_ir::stage::MessageEdit::Cut { start: 2.0, end: None }),
            risunest_ir::stage::Effect::ChatField {
                field: risunest_ir::Text::from_str("supaMemoryData", &budget).unwrap(),
                value: text_value("new summary", &budget),
            },
        ]);
        converted.unwrap();
        if memory != "keep" {
            plan.last_memory = Some(PreparedMemory { value: (memory == "set").then(|| "new marker".into()),
                original: snapshot.history.conversation.get("lastMemory").cloned() });
        }
        let (revision, receipts) = (store.revision().unwrap(), receipt_count(&store));
        let (pending, unchanged) = (journal_body(&store).unwrap(), effects_conversation(&store));
        assert_error(store.generation_promote_preparing(&owner, &lifecycle), "preparation-pending");
        assert_eq!(journal_body(&store).unwrap(), pending);
        assert!(store.generation_execution(&owner.ticket).unwrap().is_none());
        assert_eq!(effects_conversation(&store), unchanged);
        assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision, receipts));
        let status = store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Ready, &plan).unwrap();
        assert_eq!((status.phase, status.preparation_ready, status.pending_commit), (Phase::Running, false, false));
        assert!(store.generation_execution(&owner.ticket).unwrap().is_none());
        let after = effects_conversation(&store);
        assert_eq!(after["scriptstate"]["$__internal_ka_a"], "true");
        assert_eq!(after["note"], "New note.");
        assert_eq!(after["message"].as_array().unwrap(), &unchanged["message"].as_array().unwrap()[2..]);
        assert_eq!(after["supaMemoryData"], "new summary");
        assert_eq!(after.get("lastMemory").cloned(), match memory { "keep" => Some(json!("old marker")), "set" => Some(json!("new marker")), _ => None });
        assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + 1, receipts + 1));
        assert!(store.generation_owned_preparation_snapshot(&owner).unwrap().is_none());
        assert_error(store.generation_claim_dispatch(&owner, &lifecycle).map(|_| ()), "execution-evidence-lost");
        // Lost completion acknowledgement consumes the existing receipt, not a changed replacement plan.
        let mut replaced = plan.clone();
        replaced.assignments[0].1 = json!("must not replay");
        replaced.supa_memory_data.as_mut().unwrap().value = Some(json!("must not replay"));
        let external_hard = AtomicBool::new(true);
        store.generation_complete_preparing_guarded(&owner, &lifecycle, PreparingOutcome::Ready, &replaced, &external_hard).unwrap();
        assert_eq!(store.revision().unwrap(), revision + 1);
        assert!(store.generation_promote_preparing(&owner, &lifecycle).unwrap().preparation_ready);
        let promoted = journal_body(&store).unwrap();
        assert!(store.generation_promote_preparing_guarded(&owner, &lifecycle, &external_hard).unwrap().preparation_ready);
        assert_eq!(journal_body(&store).unwrap(), promoted);
        assert!(store.generation_preparing(&owner.ticket).unwrap().is_none());
        assert_eq!(store.generation_execution(&owner.ticket).unwrap().unwrap().lifecycle_id, lifecycle);
        store.generation_send_variables(&owner, &lifecycle, &replaced).unwrap();
        store.generation_send_memory(&owner, &lifecycle, None).unwrap();
        assert_eq!(effects_conversation(&store), after);
        assert_eq!(store.revision().unwrap(), revision + 1);
        assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }));
        let proof = store.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
        assert!(proof.affected_unit_keys.contains(&r#"["conversation","character","conversation","supaMemoryData"]"#.into()));
    }
}

#[test]
fn preparing_user_stop_keeps_completed_prefix_but_later_hard_invalidation_blocks_fresh_writes() {
    for effect in ["Interaction", "Variables", "HistoryIds"] {
        for before in [false, true] {
            let (directory, mut store, intent) = effects_fixture(json!({}));
            let (owner, lifecycle, mut plan) = if effect == "Variables" { preparing_plan(&mut store, &intent) }
                else { let (owner, lifecycle) = preparing_owner(&mut store, &intent); (owner, lifecycle, PreparedVariablePlan::default()) };
            if effect == "Variables" {
                plan.supa_memory_data = Some(crate::native_generation::preparation_effects::PreparedMemory {
                    value: Some(json!("completed summary")), original: None,
                });
            }
            store.generation_cancel(&owner.ticket).unwrap();
            let flag = Arc::new(AtomicBool::new(false));
            let captured = std::rc::Rc::new(std::cell::RefCell::new(None));
            preparing_commit_cut(flag.clone(), store.open_native_job_store().unwrap(), usize::from(effect == "HistoryIds"), before, captured.clone());
            let (revision, receipts, unchanged, interactions) = (store.revision().unwrap(), receipt_count(&store), effects_conversation(&store), statics(&store));
            let result = if effect == "Variables" {
                store.generation_complete_preparing_guarded(&owner, &lifecycle, PreparingOutcome::Ready, &plan, &flag)
            } else {
                store.generation_ensure_history_ids_guarded(&owner, &flag).map_err(effect_error)
            };
            let terminal_variables = !before && effect == "Variables";
            if before || effect == "Interaction" { assert_error(result, "preparing-cancel-pending"); }
            else {
                let status = result.unwrap();
                assert_eq!((status.phase, status.stopped, status.pending_commit, status.preparation_error),
                    (if terminal_variables { Phase::Cancelled } else { Phase::Running }, false, false, None));
            }
            assert!(flag.load(Ordering::Acquire));
            let commit = captured.borrow_mut().take().expect("actual effect admission reached");
            let request = commit.request_id.as_deref().unwrap();
            let applied: bool = store.connection.query_row("SELECT EXISTS(SELECT 1 FROM lww_requests WHERE request_id=?1)", [request], |row| row.get(0)).unwrap();
            assert_eq!(applied, !before);
            let pending: i64 = store.device_store().unwrap().connection().query_row(
                "SELECT count(*) FROM lww_intents WHERE request_id=?1 AND complete=0", [request], |row| row.get(0)).unwrap();
            assert_eq!(pending, 0);
            if before {
                assert_eq!(store.device_store().unwrap().connection().query_row("SELECT count(*) FROM lww_intents WHERE request_id=?1", [request], |row| row.get::<_, i64>(0)).unwrap(), 0);
            }
            assert!(store.generation_record(&owner.ticket).unwrap().attempt.is_none());
            assert!(store.generation_execution(&owner.ticket).unwrap().is_none());
            let prior_interaction = i64::from(effect == "HistoryIds");
            assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + prior_interaction + i64::from(!before), receipts + prior_interaction + i64::from(!before)));
            if before { assert_eq!(effects_conversation(&store), unchanged); }
            else if effect == "Variables" {
                let conversation = effects_conversation(&store);
                assert_eq!(conversation["scriptstate"]["$__internal_ka_a"], "true");
                assert_eq!(conversation["supaMemoryData"], "completed summary");
            }
            else if effect == "Interaction" { assert_eq!(effects_conversation(&store), unchanged); }
            else { assert!(stored_rows(&store).iter().all(|row| row["chatId"].is_string())); }
            if effect == "Variables" || effect == "Interaction" && before { assert_eq!(statics(&store), interactions); }
            else { assert_eq!(statics(&store), json!({"messages":1,"imports":0})); }
            if !before {
                let acknowledged = (store.revision().unwrap(), receipt_count(&store), effects_conversation(&store));
                assert_eq!(store.commit_holding_checked(&commit, || require_preparing_admission(Some(&flag)), |_| Ok(())).unwrap().revision, commit.expected_revision + 1);
                assert_eq!((store.revision().unwrap(), receipt_count(&store), effects_conversation(&store)), acknowledged);
                if effect == "HistoryIds" { store.generation_ensure_history_ids_guarded(&owner, &flag).unwrap(); }
                if effect == "Variables" {
                    let terminal = store.generation_status(&owner.ticket).unwrap();
                    let journal = journal_body(&store).unwrap();
                    assert_eq!(terminal.phase, Phase::Cancelled);
                    assert_eq!(store.generation_promote_preparing_guarded(&owner, &lifecycle, &flag).unwrap(), terminal);
                    assert_eq!(journal_body(&store).unwrap(), journal);
                    assert!(store.generation_execution(&owner.ticket).unwrap().is_none());
                }
            }
            let prior_status = store.generation_status(&owner.ticket).unwrap();
            let prior = (journal_body(&store).unwrap(), store.revision().unwrap(), receipt_count(&store), effects_conversation(&store), statics(&store));
            let cancelled = store.generation_cancel_for(&owner.ticket, CancelReason::Authority).unwrap();
            let control = store.generation_preparing(&owner.ticket).unwrap().unwrap();
            assert_eq!((control.cancel, control.hard_cancel), (Some(CancelReason::User), !terminal_variables));
            if terminal_variables {
                assert_eq!(cancelled, prior_status);
                assert_eq!((journal_body(&store).unwrap(), store.revision().unwrap(), receipt_count(&store), effects_conversation(&store), statics(&store)), prior);
                assert!(store.generation_execution(&owner.ticket).unwrap().is_none());
            } else { assert_eq!(cancelled.phase, Phase::Running); }
            assert_eq!(store.generation_settle_preparing_hard(&owner, &lifecycle).unwrap().phase, Phase::Cancelled);
            let durable = (store.revision().unwrap(), receipt_count(&store), effects_conversation(&store), statics(&store));
            drop(store);
            let reopened = PersistentStore::open(directory.path()).unwrap();
            assert_eq!((reopened.revision().unwrap(), receipt_count(&reopened), effects_conversation(&reopened), statics(&reopened)), durable);
            assert!(reopened.generation_execution(&owner.ticket).unwrap().is_none());
        }
    }
    for reason in [CancelReason::User, CancelReason::Edit, CancelReason::Plugin, CancelReason::Authority, CancelReason::Lifecycle] {
        for after_prefix in [false, true] {
            let (_directory, mut store, intent) = effects_fixture(json!({}));
            let (owner, lifecycle, plan) = preparing_plan(&mut store, &intent);
            let revision = store.revision().unwrap();
            if after_prefix { store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Ready, &plan).unwrap(); }
            assert_eq!(store.generation_cancel(&owner.ticket).unwrap().phase, Phase::Running);
            assert_eq!(store.generation_cancel_for(&owner.ticket, reason).unwrap().phase, Phase::Running);
            let control = store.generation_preparing(&owner.ticket).unwrap().unwrap();
            assert_eq!((control.cancel, control.hard_cancel), (Some(CancelReason::User), reason != CancelReason::User));
            let status = if after_prefix { store.generation_promote_preparing(&owner, &lifecycle).unwrap() }
                else { store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::UserStopped, &plan).unwrap() };
            assert_eq!((status.phase, status.stopped, status.preparation_ready), (Phase::Cancelled, false, false));
            assert!(store.generation_execution(&owner.ticket).unwrap().is_none());
            let retained = after_prefix || reason == CancelReason::User;
            assert_eq!(effects_conversation(&store)["scriptstate"].get("$__internal_ka_a").cloned(), retained.then(|| json!("true")));
            assert_eq!(store.revision().unwrap(), revision + i64::from(retained));
            assert!(matches!(store.generation_resume_preparation(&owner.ticket).unwrap(), Start::Existing(status) if status.phase == Phase::Cancelled));
        }
    }
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let (owner, lifecycle, plan) = preparing_plan(&mut store, &intent);
    store.generation_cancel_for(&owner.ticket, CancelReason::Authority).unwrap();
    store.generation_cancel(&owner.ticket).unwrap();
    assert_eq!(store.generation_preparing(&owner.ticket).unwrap().unwrap().cancel, Some(CancelReason::Authority));
    assert_eq!(store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Ready, &plan).unwrap().phase, Phase::Cancelled);
}

#[test]
fn preparing_failure_conversion_prefix_and_stop_keep_their_original_end() {
    use crate::native_generation::preparation_effects::preparation_variables;
    for stopped in [false, true] {
        let (_directory, mut store, intent) = if stopped { stopping_fixture() } else { effects_fixture(json!({})) };
        let (owner, lifecycle, _) = preparing_plan(&mut store, &intent);
        let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
        let budget = plan_budget();
        // The author note is text only.
        let (plan, conversion) = preparation_variables(&snapshot, &[
            chat_variable("__internal_ka_a", text_value("true", &budget), &budget),
            risunest_ir::stage::Effect::ChatField { field: risunest_ir::Text::from_str("note", &budget).unwrap(), value: risunest_ir::Value::Undefined },
            chat_variable("__internal_ka_after", text_value("true", &budget), &budget),
        ]);
        assert_eq!(conversion, Err(PreparationError::Invalid("effect.note".into())));
        assert_eq!(plan.assignments, [("__internal_ka_a".to_owned(), json!("true"))]);
        let (revision, receipts) = (store.revision().unwrap(), receipt_count(&store));
        let error = PreparationError::Tokenizer("synthetic original".into());
        let status = store.generation_complete_preparing(&owner, &lifecycle,
            if stopped { PreparingOutcome::Stopped } else { PreparingOutcome::Failed(&error) }, &plan).unwrap();
        assert_eq!((status.phase.clone(), status.stopped, status.preparation_error.clone()),
            (if stopped { Phase::Cancelled } else { Phase::Failed }, stopped, (!stopped).then_some(error)));
        let conversation = effects_conversation(&store);
        let variables = &conversation["scriptstate"];
        assert_eq!(variables["$__internal_ka_a"], "true");
        assert_eq!(conversation.get("note"), snapshot.history.conversation.get("note"));
        assert!(variables.get("$__internal_ka_after").is_none());
        assert_eq!(store.generation_settle_preparing_hard(&owner, &lifecycle).unwrap(), status);
        assert_eq!(store.generation_cancel(&owner.ticket).unwrap(), status);
        assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + 1, receipts + 1));
        assert!(store.generation_execution(&owner.ticket).unwrap().is_none());
    }
}

#[test]
fn preparing_lost_owner_never_reissues_the_machine_and_recovery_resolves_exact_prefix_receipts() {
    {
        let (directory, mut store, intent) = effects_fixture(json!({}));
        let (owner, lifecycle, plan) = preparing_plan(&mut store, &intent);
        let flag = Arc::new(AtomicBool::new(false));
        let captured = std::rc::Rc::new(std::cell::RefCell::new(None));
        preparing_commit_cut(flag.clone(), store.open_native_job_store().unwrap(), 0, true, captured.clone());
        lose_variable_ack(&store, &owner.ticket);
        let unchanged = (store.revision().unwrap(), receipt_count(&store), effects_conversation(&store));
        // A refusal before the reservation leaves neither the attempt nor its intent, so no lost write can strand it.
        assert_error(store.generation_complete_preparing_guarded(&owner, &lifecycle, PreparingOutcome::Ready, &plan, &flag), "preparing-cancel-pending");
        let request = captured.borrow().as_ref().unwrap().request_id.clone().unwrap();
        assert!(store.generation_record(&owner.ticket).unwrap().attempt.is_none());
        assert!(!store.generation_status(&owner.ticket).unwrap().pending_commit);
        assert_eq!(store.device_store().unwrap().connection().query_row("SELECT count(*) FROM lww_intents WHERE request_id=?1", [&request], |row| row.get::<_, i64>(0)).unwrap(), 0);
        assert!(!store.connection.query_row("SELECT EXISTS(SELECT 1 FROM lww_requests WHERE request_id=?1)", [&request], |row| row.get::<_, bool>(0)).unwrap());
        assert_eq!((store.revision().unwrap(), receipt_count(&store), effects_conversation(&store)), unchanged);
        drop(store);
        let reopened = PersistentStore::open(directory.path()).unwrap();
        assert_eq!(reopened.generation_record(&owner.ticket).unwrap().attempt, None);
        assert_eq!((reopened.revision().unwrap(), receipt_count(&reopened), effects_conversation(&reopened)), unchanged);
    }
    let hypa_data = json!({
        "summaries": [{"text": "Completed summary.", "chatMemos": ["m1", null], "isImportant": true, "tags": ["synthetic"]}],
        "extension": {"enabled": true},
    });
    let original_v2 = json!({"lastMainChunkID": 0, "mainChunks": [], "chunks": []});
    let completed_v2 = json!({
        "lastMainChunkID": 1,
        "mainChunks": [{"id": 1, "text": "Completed summary.", "chatMemos": ["m1"], "lastChatMemo": "m1"}],
        "chunks": [{"mainChunkID": 1, "text": "Completed summary."}],
    });
    for hard in [false, true] {
        for window in ["uncomputed", "ready", "missing", "receipt", "cancelled-receipt", "failed-receipt",
            "hypa-v3-cancelled-receipt", "hypa-v2-cancelled-receipt", "hypa-v2-failure-after-stop-receipt"] {
            let hypa_cancelled = window == "hypa-v3-cancelled-receipt";
            let failed = window == "failed-receipt";
            let v2_completed = window == "hypa-v2-cancelled-receipt";
            let v2_stopped_failure = window == "hypa-v2-failure-after-stop-receipt";
            let mut conversation = json!({"lastMemory":"old marker","supaMemoryData":"old summary"});
            if hypa_cancelled { conversation.as_object_mut().unwrap().remove("lastMemory"); }
            if failed { conversation["hypaV3Data"] = json!({"summaries": [], "extension": {"enabled": true}}); }
            if v2_completed || v2_stopped_failure { conversation["hypaV2Data"] = original_v2.clone(); }
            let (directory, mut store, intent) = effects_fixture(json!({"conversation": conversation}));
            let (owner, lifecycle, mut plan) = preparing_plan(&mut store, &intent);
            if window == "cancelled-receipt" {
                plan = PreparedVariablePlan { supa_memory_data: Some(crate::native_generation::preparation_effects::PreparedMemory {
                    value: Some(json!("new summary")), original: Some(json!("old summary")),
                }), selected_preset_id: plan.selected_preset_id, ..Default::default() };
            }
            if hypa_cancelled || failed || v2_completed {
                let (field, data) = if v2_completed { ("hypaV2Data", &completed_v2) } else { ("hypaV3Data", &hypa_data) };
                let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
                let budget = plan_budget();
                let (hypa_plan, converted) = crate::native_generation::preparation_effects::preparation_variables(&snapshot, &[
                    risunest_ir::stage::Effect::ChatField {
                        field: risunest_ir::Text::from_str(field, &budget).unwrap(),
                        value: risunest_ir::json::parse_json(&data.to_string(), &budget).unwrap(),
                    },
                ]);
                converted.unwrap();
                plan = hypa_plan;
            }
            let revision = store.revision().unwrap();
            let error = PreparationError::Memory("Synthetic live failure details.".into());
            let cancelled = window == "cancelled-receipt" || hypa_cancelled || v2_completed || v2_stopped_failure;
            let outcome = if failed || hypa_cancelled || v2_stopped_failure { PreparingOutcome::StoppableMemoryFailure(&error) }
                else { PreparingOutcome::Ready };
            if cancelled {
                // The outcome was computed before another store acknowledged Stop.
                let mut caller = store.open_native_job_store().unwrap();
                assert_eq!(caller.generation_cancel(&owner.ticket).unwrap().phase, Phase::Running);
            }
            if window == "missing" {
                lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("synthetic preparing intent cut"))));
                assert!(catch_unwind(AssertUnwindSafe(|| store.generation_complete_preparing(&owner, &lifecycle, outcome, &plan))).is_err());
                let frozen = store.generation_record(&owner.ticket).unwrap().attempt.unwrap();
                store.device_store().unwrap().connection().execute("DELETE FROM lww_intents WHERE request_id=?1", [&frozen.request_id]).unwrap();
                if hard { assert_error(store.generation_cancel_for(&owner.ticket, CancelReason::Authority), "receipt-missing"); }
                let before = journal_body(&store).unwrap();
                let (unchanged, receipts) = (effects_conversation(&store), receipt_count(&store));
                assert_error(store.generation_promote_preparing(&owner, &lifecycle), "receipt-missing");
                let external_hard = AtomicBool::new(true);
                assert_error(store.generation_complete_preparing_guarded(&owner, &lifecycle, outcome, &plan, &external_hard), "receipt-missing");
                assert_error(store.generation_promote_preparing_guarded(&owner, &lifecycle, &external_hard), "receipt-missing");
                assert_eq!(journal_body(&store).unwrap(), before);
                assert!(store.generation_execution(&owner.ticket).unwrap().is_none());
                assert_eq!((effects_conversation(&store), receipt_count(&store)), (unchanged, receipts));
                for _ in 0..2 {
                    let result = if hard { store.generation_settle_preparing_hard(&owner, &lifecycle) }
                        else { store.generation_settle_preparing_lost(&owner, &lifecycle) };
                    assert_error(result, "receipt-missing");
                    assert_eq!(journal_body(&store).unwrap(), before);
                }
                assert_eq!(store.generation_record(&owner.ticket).unwrap().attempt, Some(frozen));
                assert_eq!(store.generation_effects_evidence(&owner.ticket).unwrap(), None);
                assert!(protected(&store, NativeGenerationTarget::Character { character_id: "character" }).unwrap());
                assert_eq!(store.revision().unwrap(), revision);
                continue;
            }
            if window.ends_with("receipt") {
                lose_variable_ack(&store, &owner.ticket);
                assert!(store.generation_complete_preparing(&owner, &lifecycle, outcome, &plan).is_err());
                let attempt = store.generation_record(&owner.ticket).unwrap().attempt.unwrap();
                if failed {
                    // A Stop entering after the failure attempt was pinned cannot replace that outcome.
                    assert!(store.generation_cancel(&owner.ticket).is_err());
                    assert_eq!(store.generation_preparing(&owner.ticket).unwrap().unwrap().cancel, Some(CancelReason::User));
                }
                if hard { assert!(store.generation_cancel_for(&owner.ticket, CancelReason::Authority).is_err()); }
                let unresolved = journal_body(&store).unwrap();
                let (unchanged, pending_revision, receipts) = (effects_conversation(&store), store.revision().unwrap(), receipt_count(&store));
                assert!(store.generation_promote_preparing(&owner, &lifecycle).is_err());
                assert!(store.generation_complete_preparing_guarded(&owner, &lifecycle, outcome, &plan, &AtomicBool::new(true)).is_err());
                assert_eq!(journal_body(&store).unwrap(), unresolved);
                assert!(store.generation_execution(&owner.ticket).unwrap().is_none());
                assert_eq!((effects_conversation(&store), store.revision().unwrap(), receipt_count(&store)), (unchanged.clone(), pending_revision, receipts));
                store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_variable_ack").unwrap();
                let acknowledged = store.generation_complete_preparing_guarded(&owner, &lifecycle, outcome, &plan, &AtomicBool::new(true)).unwrap();
                assert_eq!(acknowledged.phase, if failed { Phase::Failed }
                    else if hard || cancelled { Phase::Cancelled } else { Phase::Running });
                assert!(store.generation_record(&owner.ticket).unwrap().attempt.is_none());
                assert_eq!((effects_conversation(&store), store.revision().unwrap(), receipt_count(&store)), (unchanged, pending_revision, receipts));
                variable_map(&mut store, json!({"$__internal_ka_a":"foreign","untouched":42}));
                let status = if hard { store.generation_settle_preparing_hard(&owner, &lifecycle).unwrap() }
                    else { store.generation_settle_preparing_lost(&owner, &lifecycle).unwrap() };
                let expected = if failed { Phase::Failed }
                    else if cancelled || hard { Phase::Cancelled } else { Phase::Interrupted };
                assert_eq!(status.phase, expected);
                assert_eq!(effects_conversation(&store)["scriptstate"], json!({"$__internal_ka_a":"foreign","untouched":42}));
                assert_eq!(store.revision().unwrap(), revision + 2);
                assert!(store.generation_effects_evidence(&owner.ticket).unwrap().unwrap().receipts.iter()
                    .any(|receipt| receipt.request_id == attempt.request_id && receipt.digest == attempt.intent_digest && receipt.revision == revision + 1));
            } else {
                if window == "ready" { store.generation_complete_preparing(&owner, &lifecycle, outcome, &plan).unwrap(); }
                if hard { store.generation_cancel_for(&owner.ticket, CancelReason::Authority).unwrap(); }
                let status = if hard { store.generation_settle_preparing_hard(&owner, &lifecycle).unwrap() }
                    else { store.generation_settle_preparing_lost(&owner, &lifecycle).unwrap() };
                assert_eq!(status.phase, if hard { Phase::Cancelled } else { Phase::Interrupted });
            }
            let before = journal_body(&store).unwrap();
            assert!(matches!(store.generation_resume_preparation(&owner.ticket).unwrap(), Start::Existing(_)));
            assert_eq!(journal_body(&store).unwrap(), before);
            assert!(store.generation_execution(&owner.ticket).unwrap().is_none());
            if cancelled || failed {
                assert!(!before.contains("Synthetic live failure details."));
                drop(store);
                let reopened = PersistentStore::open(directory.path()).unwrap();
                let status = reopened.generation_status(&owner.ticket).unwrap();
                assert_eq!(status.phase, if failed { Phase::Failed } else { Phase::Cancelled });
                assert_eq!(status.preparation_error, failed.then_some(PreparationError::MemoryFailed));
                let stored = effects_conversation(&reopened);
                let wrote_supa = window == "cancelled-receipt";
                let wrote_hypa = hypa_cancelled || failed;
                assert_eq!(stored["supaMemoryData"], if wrote_supa { "new summary" } else { "old summary" });
                assert_eq!(stored.get("hypaV3Data"), wrote_hypa.then_some(&hypa_data));
                let expected_v2 = if v2_completed { Some(&completed_v2) }
                    else if v2_stopped_failure { Some(&original_v2) } else { None };
                assert_eq!(stored.get("hypaV2Data"), expected_v2);
                assert_eq!(stored.get("lastMemory"), conversation.get("lastMemory"));
                let evidence = reopened.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
                assert_eq!(evidence.affected_unit_keys.contains(&r#"["conversation","character","conversation","supaMemoryData"]"#.into()), wrote_supa);
                assert_eq!(evidence.affected_unit_keys.contains(&r#"["conversation","character","conversation","hypaV3Data"]"#.into()), wrote_hypa);
                assert_eq!(evidence.affected_unit_keys.contains(&r#"["conversation","character","conversation","hypaV2Data"]"#.into()), v2_completed);
            }
        }
    }
}

#[test]
fn preparing_conflicts_retry_only_the_live_plan_and_stale_target_or_original_values_write_nothing() {
    {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let (owner, lifecycle, plan) = preparing_plan(&mut store, &intent);
        let flag = Arc::new(AtomicBool::new(false));
        let captured = std::rc::Rc::new(std::cell::RefCell::new(None));
        preparing_commit_cut(flag.clone(), store.open_native_job_store().unwrap(), 1, true, captured.clone());
        conflict_held_commits(store.open_native_job_store().unwrap(), 1);
        let (revision, receipts, unchanged) = (store.revision().unwrap(), receipt_count(&store), effects_conversation(&store));
        assert_error(store.generation_complete_preparing_guarded(&owner, &lifecycle, PreparingOutcome::Ready, &plan, &flag), "preparing-cancel-pending");
        let commit = captured.borrow_mut().take().expect("fresh retry admission reached");
        assert_eq!(commit.expected_revision, revision + 1);
        assert_eq!(effects_conversation(&store), unchanged);
        assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + 1, receipts));
        assert!(store.generation_record(&owner.ticket).unwrap().attempt.is_none());
        assert_eq!(store.device_store().unwrap().connection().query_row("SELECT count(*) FROM lww_intents WHERE complete=0", [], |row| row.get::<_, i64>(0)).unwrap(), 0);
    }
    for change in ["unrelated", "variable", "note", "memory", "summary", "hypaV2Data", "hypaV3Data", "target", "aba", "authority"] {
        let (_directory, mut store, intent) = effects_fixture(json!({"conversation":{"lastMemory":"old marker","supaMemoryData":"old summary"}}));
        let (owner, lifecycle, mut plan) = preparing_plan(&mut store, &intent);
        let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
        plan.note = Some(crate::native_generation::preparation_effects::PreparedNote {
            value: json!("Prepared note."), original: snapshot.history.conversation.get("note").cloned() });
        plan.last_memory = Some(crate::native_generation::preparation_effects::PreparedMemory {
            value: Some("prepared marker".into()), original: snapshot.history.conversation.get("lastMemory").cloned() });
        plan.supa_memory_data = Some(crate::native_generation::preparation_effects::PreparedMemory {
            value: Some("prepared summary".into()), original: snapshot.history.conversation.get("supaMemoryData").cloned() });
        match change {
            "unrelated" => { conflict_held_commits(store.open_native_job_store().unwrap(), 2); }
            "variable" => variable_map(&mut store, json!({"$__internal_ka_a":"foreign"})),
            "note" => note_map(&mut store, json!("Changed note.")),
            "memory" => { store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![
                UnitMutation::Set { key: send_effect_unit_keys(&intent.target).unwrap().memory, value: json!("other marker") },
            ]), ..Default::default() }).unwrap(); }
            "summary" => { store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![
                UnitMutation::Set { key: send_effect_unit_keys(&intent.target).unwrap().supa_memory_data, value: json!("other summary") },
            ]), ..Default::default() }).unwrap(); }
            "hypaV2Data" | "hypaV3Data" => {
                let keys = send_effect_unit_keys(&intent.target).unwrap();
                let (key, memory, value) = if change == "hypaV2Data" {
                    (keys.hypa_v2_data, &mut plan.hypa_v2_data, json!({"lastMainChunkID": 0, "mainChunks": [], "chunks": []}))
                } else { (keys.hypa_v3_data, &mut plan.hypa_v3_data, json!({"summaries": []})) };
                *memory = Some(crate::native_generation::preparation_effects::PreparedMemory {
                    value: Some(value.clone()), original: snapshot.history.conversation.get(change).cloned(),
                });
                let mut foreign = value;
                foreign["extension"] = json!("updated");
                store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![
                    UnitMutation::Set { key, value: foreign },
                ]), ..Default::default() }).unwrap();
            }
            "authority" => switch_binding(&mut store),
            _ => { let original = stored_rows(&store)[0].clone(); let mut row = original.clone(); row["data"] = json!("Changed target.");
                edit_effect_history(&mut store, 0, 1, vec![row]);
                if change == "aba" { edit_effect_history(&mut store, 0, 1, vec![original]); } }
        }
        let before = effects_conversation(&store);
        let revision = store.revision().unwrap();
        let status = store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Ready, &plan).unwrap();
        if change == "unrelated" {
            assert_eq!(status.phase, Phase::Running);
            assert_eq!(effects_conversation(&store)["scriptstate"]["$__internal_ka_a"], "true");
            assert_eq!(store.revision().unwrap(), revision + 3);
        } else if matches!(change, "variable" | "note") {
            let after = effects_conversation(&store);
            assert_eq!((status.phase, store.revision().unwrap()), (Phase::Running, revision + 1), "{change}");
            assert_eq!(after["scriptstate"]["$__internal_ka_a"], if change == "variable" { "foreign" } else { "true" });
            assert_eq!(after["note"], if change == "note" { "Changed note." } else { "Prepared note." });
            assert_eq!((&after["lastMemory"], &after["supaMemoryData"]), (&json!("prepared marker"), &json!("prepared summary")));
        } else if change == "authority" {
            assert_eq!(status.phase, Phase::Stale, "{change}");
            assert_eq!(effects_conversation(&store), before, "{change}");
            assert_eq!(store.revision().unwrap(), revision, "{change}");
        } else {
            let after = effects_conversation(&store);
            assert_eq!((status.phase, store.revision().unwrap()), (Phase::Running, revision + 1), "{change}");
            assert_eq!((&after["scriptstate"]["$__internal_ka_a"], &after["note"]), (&json!("true"), &json!("Prepared note.")), "{change}");
            // The newer marker, summary or container stays.
            assert_eq!((&after["lastMemory"], &after["supaMemoryData"]),
                (&json!(if change == "memory" { "other marker" } else { "prepared marker" }),
                 &json!(if change == "summary" { "other summary" } else { "prepared summary" })), "{change}");
            for kept in ["hypaV2Data", "hypaV3Data", "message"] { assert_eq!(after.get(kept), before.get(kept), "{change}"); }
        }
    }
}

// A trigger or Lua record write lands as TS's next save stores it, in the write that carries the send's chat variables: a
// character field, the selected persona's prompt and the conversation's local lorebook, each a unit the reservation
// names. A unit the page changed after preparation read it keeps the page's value while the other writes land, and the
// evidence names only the units written.
#[test]
fn record_writes_store_what_ts_saves_and_a_unit_the_page_changed_keeps_the_live_value() {
    use crate::native_generation::preparation_effects::preparation_variables;
    use risunest_ir::{stage::Effect, OwnedVec, Text, Value as Ir};
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let card = json!({"character":{"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[
        {"type":"v2SetCharacterDesc","valueType":"value","value":"d","indent":0},
        {"type":"v2SetPersonaDesc","valueType":"value","value":"p","indent":0},
        {"type":"v2CreateLorebook","nameType":"value","name":"n","keyType":"value","key":"k","contentType":"value","content":"c",
            "insertOrderType":"value","insertOrder":"100","indent":0},
        {"type":"v2SetReplaceGlobalNote","valueType":"value","value":"g","indent":0},
        {"type":"triggerlua","code":"function onStart(id) setName(id, 'n') upsertLocalLoreBook(id, 'k', 'c', {}) setCharacterFirstMessage(id, 'f') \
            setBackgroundEmbedding(id, 'b') end"}]}]}});
    let budget = risunest_ir::Budget::new(risunest_ir::Limits { max_owned_bytes: 1 << 20, max_json_bytes: 1 << 20,
        max_text_units: 1 << 18, max_values: 1 << 16, max_depth: 128, max_work: 1 << 20 },
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))).unwrap();
    let text = |value: &str| Text::from_str(value, &budget).unwrap();
    let lore = |entries: Vec<(&str, Ir)>| {
        let mut object = OwnedVec::new(&budget).unwrap();
        for (key, value) in entries { object.push((text(key), value)).unwrap(); }
        let mut list = OwnedVec::new(&budget).unwrap();
        list.push(Ir::Object(object)).unwrap();
        Ir::Array(list)
    };
    let effects = vec![
        Effect::ChatVariable { name: text("__internal_ka_a"), value: Ir::Text(text("true")) },
        Effect::CharacterValue { field: text("desc"), value: Ir::Text(text("Written description.")) },
        // A lone surrogate is saved as U+FFFD, and an `undefined` member is left out.
        Effect::CharacterField { field: text("name"), value: Text::from_units(&[0x4E, 0xD800], &budget).unwrap() },
        Effect::CharacterValue { field: text("globalLore"), value: lore(vec![("key", Ir::Text(text("k"))), ("content", Ir::Undefined)]) },
        Effect::CharacterValue { field: text("replaceGlobalNote"), value: Ir::Text(text("Written note.")) },
        Effect::CharacterField { field: text("firstMessage"), value: text("Written greeting.") },
        Effect::CharacterField { field: text("backgroundHTML"), value: text("<div>Written</div>") },
        Effect::PersonaPrompt { value: Ir::Text(text("Written persona.")) },
        Effect::ChatField { field: text("localLore"), value: lore(vec![("key", Ir::Text(text("lk"))), ("content", Ir::Text(text("lc")))]) },
    ];
    let key = |parts: &[&str]| UnitKey::new(parts).unwrap().as_str().to_owned();
    let (desc, persona, global, name, local) = (key(&["character", "character", "desc"]), key(&["persona", "persona-a", "personaPrompt"]),
        key(&["character", "character", "globalLore"]), key(&["character", "character", "name"]),
        key(&["conversation", "character", "conversation", "localLore"]));
    let (note, first, background) = (key(&["character", "character", "replaceGlobalNote"]), key(&["character", "character", "firstMessage"]),
        key(&["character", "character", "backgroundHTML"]));
    for page_edit in [false, true] {
        let (_directory, mut store, intent) = effects_fixture(card.clone());
        let owner = effects_owner(&mut store, &intent);
        // The reservation names the units the start trigger and the card's Lua can write, which the page's guard holds.
        assert_eq!(store.generation_record_units(&owner.ticket).unwrap(), [&desc, &persona, &global, &note, &name, &local, &first, &background]
            .map(String::clone));
        store.generation_ensure_history_ids(&owner).unwrap();
        let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
        let (plan, result) = preparation_variables(&snapshot, &effects);
        result.unwrap();
        let lifecycle = uuid::Uuid::new_v4().to_string();
        store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
        if page_edit {
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![
                UnitMutation::Set { key: UnitKey::new(&["character", "character", "name"]).unwrap(), value: json!("Page name") },
            ]), ..Default::default() }).unwrap();
        }
        assert_eq!(store.generation_send_variables(&owner, &lifecycle, &plan).unwrap().phase, Phase::Running);
        store.generation_send_memory(&owner, &lifecycle, None).unwrap();
        let character = store.read_character("character", None).unwrap().unwrap().value;
        assert_eq!(character["desc"], "Written description.");
        assert_eq!(character["name"], if page_edit { "Page name" } else { "N\u{FFFD}" });
        assert_eq!(character["globalLore"], json!([{"key":"k"}]));
        assert_eq!([&character["replaceGlobalNote"], &character["firstMessage"], &character["backgroundHTML"]],
            [&json!("Written note."), &json!("Written greeting."), &json!("<div>Written</div>")]);
        assert_eq!(store.read_root(None).unwrap().value["personas"][0]["personaPrompt"], "Written persona.");
        let conversation = effects_conversation(&store);
        assert_eq!(conversation["localLore"], json!([{"key":"lk","content":"lc"}]));
        assert_eq!(conversation["scriptstate"]["$__internal_ka_a"], "true");
        let written: Vec<_> = [&desc, &name, &global, &note, &first, &background, &persona, &local].into_iter()
            .filter(|unit| !page_edit || **unit != name).cloned().collect();
        assert_eq!(store.generation_record(&owner.ticket).unwrap().preparation.unwrap().records_written, written);
        let affected = store.generation_effects_evidence(&owner.ticket).unwrap().unwrap().affected_unit_keys;
        assert!(written.iter().all(|unit| affected.contains(unit)) && affected.contains(&name) != page_edit, "{affected:?}");
    }
}

#[test]
fn preparing_empty_prefix_keeps_last_memory_and_hard_stop_before_normalization_admits_no_effects() {
    for promote in [false, true] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let (owner, lifecycle, _) = preparing_plan(&mut store, &intent);
        let empty = PreparedVariablePlan::default();
        if promote { store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Ready, &empty).unwrap(); }
        let flag = Arc::new(AtomicBool::new(false));
        let signal = flag.clone();
        BEFORE_PREPARING_JOURNAL_ADMISSION.with(|hook| *hook.borrow_mut() = Some(Box::new(move || signal.store(true, Ordering::Release))));
        let unchanged = (journal_body(&store).unwrap(), store.revision().unwrap(), receipt_count(&store), effects_conversation(&store));
        let result = if promote { store.generation_promote_preparing_guarded(&owner, &lifecycle, &flag) }
            else { store.generation_complete_preparing_guarded(&owner, &lifecycle, PreparingOutcome::Ready, &empty, &flag) };
        assert_error(result, "preparing-cancel-pending");
        assert!(flag.load(Ordering::Acquire));
        assert_eq!((journal_body(&store).unwrap(), store.revision().unwrap(), receipt_count(&store), effects_conversation(&store)), unchanged);
        assert!(store.generation_execution(&owner.ticket).unwrap().is_none());
    }
    for cut in ["ready", "hypa-empty", "hypa-unchanged", "before-interaction", "after-interaction", "history-guard", "lost", "edited", "deleted"] {
        let mut conversation = json!({"lastMemory":"old marker"});
        let empty_hypa = json!({"summaries": []});
        if cut == "hypa-unchanged" { conversation["hypaV3Data"] = empty_hypa.clone(); }
        let (_directory, mut store, intent) = effects_fixture(json!({"conversation": conversation}));
        let (owner, lifecycle) = preparing_owner(&mut store, &intent);
        let returns_hypa = matches!(cut, "hypa-empty" | "hypa-unchanged");
        if cut == "ready" || returns_hypa {
            store.generation_ensure_history_ids(&owner).unwrap();
            let revision = store.revision().unwrap();
            let plan = if returns_hypa {
                let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
                let budget = plan_budget();
                let (plan, converted) = crate::native_generation::preparation_effects::preparation_variables(&snapshot, &[
                    risunest_ir::stage::Effect::ChatField {
                        field: risunest_ir::Text::from_str("hypaV3Data", &budget).unwrap(),
                        value: risunest_ir::json::parse_json(&empty_hypa.to_string(), &budget).unwrap(),
                    },
                ]);
                converted.unwrap();
                plan
            } else { PreparedVariablePlan::default() };
            store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Ready, &plan).unwrap();
            store.generation_promote_preparing(&owner, &lifecycle).unwrap();
            let promoted = journal_body(&store).unwrap();
            assert_error(store.generation_settle_preparing_hard(&owner, &lifecycle), "preparing-evidence-lost");
            assert_eq!(journal_body(&store).unwrap(), promoted);
            store.generation_send_memory(&owner, &lifecycle, None).unwrap();
            let stored = effects_conversation(&store);
            assert_eq!(stored["lastMemory"], "old marker");
            assert_eq!(stored.get("hypaV3Data"), returns_hypa.then_some(&empty_hypa));
            let wrote_hypa = cut == "hypa-empty";
            assert_eq!(store.revision().unwrap(), revision + i64::from(wrote_hypa));
            let evidence = store.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
            assert_eq!(evidence.affected_unit_keys.contains(&r#"["conversation","character","conversation","hypaV3Data"]"#.into()), wrote_hypa);
            continue;
        }
        if cut == "after-interaction" {
            let path = format!("$.journal.records.\"{}\".preparation.normalization", owner.ticket.sequence.0);
            store.device_store().unwrap().connection().execute_batch(&format!(
                "CREATE TEMP TRIGGER preparing_normalization_cut BEFORE UPDATE ON device_settings
                 WHEN OLD.key='native-generation-journal-v1' AND json_extract(NEW.value,'{path}')<>json_extract(OLD.value,'{path}')
                 BEGIN SELECT RAISE(ABORT,'synthetic before normalization'); END;")).unwrap();
            assert!(store.generation_ensure_history_ids(&owner).is_err());
            store.device_store().unwrap().connection().execute_batch("DROP TRIGGER preparing_normalization_cut").unwrap();
            assert_eq!(statics(&store), json!({"messages":1,"imports":0}));
            assert!(matches!(store.generation_record(&owner.ticket).unwrap().preparation.unwrap().effects.interaction,
                EffectState::Settled { receipt: Some(_) }));
        }
        let guarded = (store.revision().unwrap(), receipt_count(&store), effects_conversation(&store), statics(&store));
        let before = journal_body(&store).unwrap();
        assert_error(store.generation_settle_preparing_hard(&owner, &lifecycle), "preparing-hard-cancel-required");
        assert_eq!(journal_body(&store).unwrap(), before);
        store.generation_cancel(&owner.ticket).unwrap();
        let soft = journal_body(&store).unwrap();
        assert_error(store.generation_settle_preparing_hard(&owner, &lifecycle), "preparing-hard-cancel-required");
        assert_eq!(journal_body(&store).unwrap(), soft);
        store.generation_cancel_for(&owner.ticket, CancelReason::Authority).unwrap();
        let hard = journal_body(&store).unwrap();
        for foreign in [Owner { token: uuid::Uuid::new_v4().to_string(), ..owner.clone() },
            Owner { session: uuid::Uuid::new_v4().to_string(), ..owner.clone() }] {
            assert_error(store.generation_settle_preparing_hard(&foreign, &lifecycle), "stale-owner");
        }
        assert_error(store.generation_settle_preparing_hard(&owner, &uuid::Uuid::new_v4().to_string()), "stale-lifecycle");
        assert_eq!(journal_body(&store).unwrap(), hard);
        assert_eq!((store.revision().unwrap(), receipt_count(&store), effects_conversation(&store), statics(&store)), guarded);
        let preparation = store.generation_record(&owner.ticket).unwrap().preparation.unwrap();
        if cut == "edited" {
            let mut row = stored_rows(&store)[0].clone(); row["data"] = json!("Changed target.");
            edit_effect_history(&mut store, 0, 1, vec![row]);
        } else if cut == "deleted" {
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), conversations: Some(vec![ConversationMutation::Delete {
                character_id: "character".into(), conversation_id: "conversation".into() }]), ..Default::default() }).unwrap();
        }
        let conversation = |store: &PersistentStore| store.read_conversation("character", "conversation", None).unwrap().map(|value| value.value);
        let before = conversation(&store);
        let (revision, receipts, interactions) = (store.revision().unwrap(), receipt_count(&store), statics(&store));
        let settled = if cut == "lost" { store.generation_settle_preparing_lost(&owner, &lifecycle).unwrap() }
            else if cut == "history-guard" { store.generation_ensure_history_ids(&owner).unwrap() }
            else { store.generation_settle_preparing_hard(&owner, &lifecycle).unwrap() };
        let phase = match cut { "lost" => Phase::Interrupted, "deleted" => Phase::Stale, _ => Phase::Cancelled };
        assert_eq!((settled.phase.clone(), settled.preparation_ready, settled.stopped), (phase, false, false), "{cut}");
        assert_eq!(store.generation_settle_preparing_hard(&owner, &lifecycle).unwrap(), settled);
        assert_eq!(store.generation_ensure_history_ids(&owner).unwrap().phase, settled.phase);
        let record = store.generation_record(&owner.ticket).unwrap();
        let retained = record.preparation.as_ref().unwrap();
        assert_eq!(retained.normalization, preparation.normalization);
        assert_eq!(retained.effects, preparation.effects);
        assert!(record.preparing.as_ref().unwrap().completion.is_none());
        assert!(record.attempt.is_none() && record.execution.is_none());
        assert_eq!(conversation(&store), before);
        assert_eq!((store.revision().unwrap(), receipt_count(&store), statics(&store)), (revision, receipts, interactions));
        let evidence = store.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
        if cut == "after-interaction" {
            let EffectState::Settled { receipt: Some((id, digest, revision)) } = &preparation.effects.interaction else { panic!("missing Interaction receipt") };
            assert_eq!(evidence.receipts.len(), 1);
            assert_eq!((&evidence.receipts[0].request_id, &evidence.receipts[0].digest, evidence.receipts[0].revision), (id, digest, *revision));
        } else { assert!(evidence.receipts.is_empty()); }
    }
}

#[test]
fn preparing_pinned_failure_and_stop_survive_hard_escalation_without_reissuing_unapplied_prefix() {
    for hard_only in [false, true] {
        for stopped in [false, true] {
            for committed in [false, true] {
                let (_directory, mut store, intent) = if stopped { stopping_fixture() } else { effects_fixture(json!({})) };
                let (owner, lifecycle, plan) = preparing_plan(&mut store, &intent);
                store.generation_cancel(&owner.ticket).unwrap();
                let error = PreparationError::ContextLimit;
                let outcome = if stopped { PreparingOutcome::Stopped } else { PreparingOutcome::Failed(&error) };
                if committed { lose_variable_ack(&store, &owner.ticket); }
                else { conflict_held_commits(store.open_native_job_store().unwrap(), MAX_REVISION_RETRIES + 1); }
                assert!(store.generation_complete_preparing(&owner, &lifecycle, outcome, &plan).is_err());
                lww::BEFORE_HELD_COMMIT.with(|hook| hook.borrow_mut().take());
                let before = effects_conversation(&store);
                let revision = store.revision().unwrap();
                let cancelled = store.generation_cancel_for(&owner.ticket, CancelReason::Edit);
                assert_eq!(cancelled.is_err(), committed);
                let preparing = store.generation_preparing(&owner.ticket).unwrap().unwrap();
                assert_eq!((preparing.cancel, preparing.hard_cancel), (Some(CancelReason::User), true));
                if committed { store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_variable_ack").unwrap(); }
                let status = if hard_only { store.generation_settle_preparing_hard(&owner, &lifecycle).unwrap() }
                    else { store.generation_complete_preparing_guarded(&owner, &lifecycle, outcome, &plan, &AtomicBool::new(true)).unwrap() };
                assert_eq!((status.phase, status.stopped, status.preparation_error),
                    (if stopped { Phase::Cancelled } else { Phase::Failed }, stopped, (!stopped).then_some(error)));
                assert_eq!(effects_conversation(&store), before);
                assert_eq!(store.revision().unwrap(), revision);
                assert_eq!(before["scriptstate"].get("$__internal_ka_a").cloned(), committed.then(|| json!("true")));
            }
        }
    }
}

#[test]
fn preparing_lost_ack_window_uses_the_exact_owner_without_reopening_an_unowned_job() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let owner = effects_owner(&mut store, &intent);
    let lifecycle = uuid::Uuid::new_v4().to_string();
    let wrong = Owner { token: uuid::Uuid::new_v4().to_string(), ..owner.clone() };
    let before = journal_body(&store).unwrap();
    assert_error(store.generation_settle_preparing_hard(&owner, &lifecycle), "preparing-evidence-lost");
    assert_eq!(journal_body(&store).unwrap(), before);
    assert_error(store.generation_settle_preparing_lost(&wrong, &lifecycle), "stale-owner");
    assert_eq!(journal_body(&store).unwrap(), before);
    assert_eq!(store.generation_settle_preparing_lost(&owner, &lifecycle).unwrap().phase, Phase::Interrupted);
    assert!(matches!(store.generation_resume_preparation(&owner.ticket).unwrap(), Start::Existing(status) if status.phase == Phase::Interrupted));
    assert!(store.generation_effects_evidence(&owner.ticket).unwrap().unwrap().receipts.is_empty());
}


#[test]
fn preparing_foreign_restart_keeps_committed_effects_but_cannot_promote_a_saved_ready_checkpoint() {
    const TEST: &str = "preparing_foreign_restart_keeps_committed_effects_but_cannot_promote_a_saved_ready_checkpoint";
    if let Some(root) = restart_root(TEST) {
        let saved: Value = serde_json::from_slice(&std::fs::read(root.join("preparing-restart.json")).unwrap()).unwrap();
        let mut store = PersistentStore::open(&root).unwrap();
        for row in saved["rows"].as_array().unwrap() {
            let ticket: Ticket = serde_json::from_value(row["ticket"].clone()).unwrap();
            assert_eq!(store.generation_recover(&ticket).unwrap().phase, Phase::Interrupted);
            assert!(matches!(store.generation_resume_preparation(&ticket).unwrap(), Start::Existing(status) if status.phase == Phase::Interrupted));
            assert!(store.generation_execution(&ticket).unwrap().is_none());
        }
        assert_eq!(store.revision().unwrap(), saved["revision"].as_i64().unwrap());
        assert_eq!(store.read_conversation("character", "conversation-1", None).unwrap().unwrap().value["scriptstate"]["$__internal_ka_a"], "true");
        return;
    }
    let (directory, mut store, intents) = owned_fixture(2);
    let mut rows = Vec::new();
    for (index, intent) in intents.into_iter().enumerate() {
        let mut intent = intent; intent.target.expected_revision = store.revision().unwrap();
        let (owner, lifecycle, plan) = preparing_plan(&mut store, &intent);
        if index == 1 { store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Ready, &plan).unwrap(); }
        rows.push(json!({"ticket":owner.ticket}));
    }
    std::fs::write(directory.path().join("preparing-restart.json"), serde_json::to_vec(&json!({"rows":rows,"revision":store.revision().unwrap()})).unwrap()).unwrap();
    run_in_restarted_process(TEST, directory.path());
}


#[test]
fn variable_failure_receipt_corruption_never_erases_attempt_or_releases_protection() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let (owner, plan) = variable_plan(&mut store, &intent, &["__internal_ka_a"]);
    lose_variable_ack(&store, &owner.ticket);
    assert!(store.generation_fail_preparation_with_variables(&owner, PreparationError::ContextLimit, &plan).is_err());
    store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_variable_ack").unwrap();
    let frozen = store.generation_record(&owner.ticket).unwrap();
    let attempt = frozen.attempt.clone().unwrap();
    let (revision, value) = (store.revision().unwrap(), effects_conversation(&store)["scriptstate"].clone());
    for mode in ["digest", "revision", "missing"] {
        store.connection.execute_batch("CREATE TEMP TABLE saved_variable_receipts AS SELECT * FROM lww_requests").unwrap();
        match mode {
            "digest" => { store.connection.execute("UPDATE lww_requests SET digest=?2 WHERE request_id=?1", params![attempt.request_id, "0".repeat(64)]).unwrap(); }
            "revision" => { store.connection.execute("UPDATE lww_requests SET revision=revision+1 WHERE request_id=?1", [&attempt.request_id]).unwrap(); }
            _ => { store.connection.execute("DELETE FROM lww_requests WHERE request_id=?1", [&attempt.request_id]).unwrap(); }
        }
        assert!(store.generation_recover(&owner.ticket).is_err());
        assert_eq!(store.generation_record(&owner.ticket).unwrap(), frozen);
        assert!(protected(&store, NativeGenerationTarget::Character { character_id:"character" }).unwrap());
        assert_eq!(store.generation_effects_evidence(&owner.ticket).unwrap(), None);
        assert_eq!((store.revision().unwrap(), effects_conversation(&store)["scriptstate"].clone()), (revision, value.clone()));
        store.connection.execute_batch("DELETE FROM lww_requests; INSERT INTO lww_requests SELECT * FROM saved_variable_receipts; DROP TABLE saved_variable_receipts").unwrap();
    }
    assert_eq!(store.generation_recover(&owner.ticket).unwrap().phase, Phase::Failed);
    assert_eq!(store.revision().unwrap(), revision);
}

// A preparation that chose its end keeps it when the receipt of its variables is damaged.
#[test]
fn a_failed_preparation_that_cannot_settle_keeps_its_end_after_a_restart() {
    let (_directory, mut store, intents) = owned_fixture(1);
    let (owner, lifecycle, plan) = preparing_plan(&mut store, &intents[0]);
    lose_variable_ack(&store, &owner.ticket);
    assert!(store.generation_complete_preparing(&owner, &lifecycle, PreparingOutcome::Failed(&PreparationError::ContextLimit), &plan).is_err());
    store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_variable_ack").unwrap();
    let stored = |store: &PersistentStore| store.read_conversation("character", &intents[0].target.conversation_id, None).unwrap().unwrap().value;
    let before = stored(&store);
    assert_eq!(before["scriptstate"]["$__internal_ka_a"], "true");
    let mut journal = read_journal(store.device_store().unwrap().connection()).unwrap().unwrap();
    let record = journal.records.get_mut(&owner.ticket.sequence.0).unwrap();
    store.connection.execute("UPDATE lww_requests SET digest=?2 WHERE request_id=?1",
        params![record.attempt.as_ref().unwrap().request_id, "0".repeat(64)]).unwrap();
    record.session = Some(uuid::Uuid::new_v4().to_string());
    write_journal(store.device_store().unwrap().connection(), &journal).unwrap();
    let ended = store.generation_recover(&owner.ticket).unwrap();
    assert_eq!((ended.phase, ended.pending_commit), (Phase::Failed, false));
    assert_eq!(stored(&store), before);
    ready_owned(&mut store, &intents[0]);
}

#[test]
fn variable_attempt_validation_rejects_impossible_combinations_and_prune_keeps_the_attempt() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let (owner, plan) = variable_plan(&mut store, &intent, &["__internal_ka_a"]);
    lww::BEFORE_HELD_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("partial failed variables"))));
    assert!(catch_unwind(AssertUnwindSafe(|| store.generation_fail_preparation_with_variables(&owner, PreparationError::ContextLimit, &plan))).is_err());
    let body = journal_body(&store).unwrap();
    let original: Value = serde_json::from_str(&body).unwrap();
    let key = owner.ticket.sequence.0.to_string();
    assert!(protected(&store, NativeGenerationTarget::Character { character_id:"character" }).unwrap());
    for corruption in ["ready", "error", "execution", "normalization", "interaction", "variables", "memory"] {
        let mut broken = original.clone();
        let record = &mut broken["journal"]["records"][&key];
        match corruption {
            "ready" => record["preparation"]["ready"] = json!(true),
            "error" => record["preparation"]["error"] = Value::Null,
            "execution" => record["execution"] = json!({"lifecycle_id":uuid::Uuid::new_v4().to_string(),"dispatch_id":null,"cancel":null,"terminal":null,"output_receipt":null}),
            "normalization" => record["preparation"]["normalization"] = json!({"Pending":{"assignments":null}}),
            "interaction" => record["preparation"]["effects"]["interaction"] = json!("Pending"),
            field => record["preparation"]["effects"][field] = json!({"Settled":{"receipt":null}}),
        }
        write_body(&store, &serde_json::to_string(&broken).unwrap());
        assert_error(protected(&store, NativeGenerationTarget::Character { character_id:"character" }), "protection-attempt");
    }
    write_body(&store, &body);
    let mut journal = decode_journal(&body).unwrap();
    journal.records.get_mut(&owner.ticket.sequence.0).unwrap().phase = Phase::Failed;
    let attempt = journal.records[&owner.ticket.sequence.0].attempt.clone();
    journal.prune();
    assert_eq!(journal.records[&owner.ticket.sequence.0].attempt, attempt);
    write_body(&store, &encode_journal(&journal).unwrap());
    assert!(protected(&store, NativeGenerationTarget::Character { character_id:"character" }).unwrap());
}

#[test]
fn dispatch_requires_variables_even_when_the_persisted_memory_state_is_settled() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let (owner, lifecycle, _) = variables_ready(&mut store, &intent, &["__internal_ka_a"]);
    // A receipt-free memory disposition cannot authorize bypassing a still-pending variable segment.
    let previous = store.generation_record(&owner.ticket).unwrap();
    let mut pending = previous.clone();
    pending.preparation.as_mut().unwrap().effects.memory = EffectState::Settled { receipt: None };
    store.generation_replace_record(&owner.ticket, &previous, &pending).unwrap();
    let (revision, body) = (store.revision().unwrap(), journal_body(&store));
    assert_error(store.generation_claim_dispatch(&owner, &lifecycle), "effects-pending");
    assert_eq!(execution(&store, &owner.ticket).dispatch_id, None);
    assert_eq!((store.revision().unwrap(), journal_body(&store)), (revision, body));
}

fn plan_budget() -> risunest_ir::Budget {
    risunest_ir::Budget::new(risunest_ir::Limits { max_owned_bytes: 1 << 20, max_json_bytes: 1 << 20, max_text_units: 1 << 18,
        max_values: 1 << 16, max_depth: 128, max_work: 1 << 20 },
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))).unwrap()
}

// The plan the owned run converts `effects` into without a failure, from a preparation with settled history IDs.
fn trigger_plan(store: &mut PersistentStore, intent: &OllamaIntent, effects: &dyn Fn(&risunest_ir::Budget) -> Vec<risunest_ir::stage::Effect>)
    -> (Owner, PreparedVariablePlan) {
    let owner = effects_owner(store, intent);
    store.generation_ensure_history_ids(&owner).unwrap();
    let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    let budget = plan_budget();
    let (plan, result) = crate::native_generation::preparation_effects::preparation_variables(&snapshot, &effects(&budget));
    result.unwrap();
    (owner, written_first(plan))
}

fn text_value(value: &str, budget: &risunest_ir::Budget) -> risunest_ir::Value {
    risunest_ir::Value::Text(risunest_ir::Text::from_str(value, budget).unwrap())
}

fn chat_variable(name: &str, value: risunest_ir::Value, budget: &risunest_ir::Budget) -> risunest_ir::stage::Effect {
    risunest_ir::stage::Effect::ChatVariable { name: risunest_ir::Text::from_str(name, budget).unwrap(), value }
}

fn author_note(value: &str, budget: &risunest_ir::Budget) -> risunest_ir::stage::Effect {
    risunest_ir::stage::Effect::ChatField { field: risunest_ir::Text::from_str("note", budget).unwrap(), value: text_value(value, budget) }
}

fn note_map(store: &mut PersistentStore, value: Value) {
    store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![UnitMutation::Set {
        key: UnitKey::new(&["conversation", "character", "conversation", "note"]).unwrap(), value,
    }]), ..Default::default() }).unwrap();
}

const NOTE_KEY: &str = r#"["conversation","character","conversation","note"]"#;

// Lore keep variables, then trigger writes: any name and scalar value in effect order, one scriptstate write in which
// the last write of a name wins, and a key edited since the preparation read it keeps the edit.
#[test]
fn variables_store_any_name_and_scalar_value_in_effect_order() {
    use risunest_ir::Value as Ir;
    for concurrent in [None, Some("$mood"), Some("$count")] {
        let (_directory, mut store, mut intent) = effects_fixture(json!({}));
        variable_map(&mut store, json!({"$mood":"calm","$__internal_ka_lore":null,"unrelated":[1]}));
        intent.target.expected_revision = store.revision().unwrap();
        let (owner, plan) = trigger_plan(&mut store, &intent, &|budget| vec![
            chat_variable("__internal_ka_lore", text_value("true", budget), budget), chat_variable("mood", text_value("bright", budget), budget),
            chat_variable("__internal_ka_lore", text_value("trigger", budget), budget), chat_variable("count", Ir::Number(3.0), budget),
            chat_variable("ratio", Ir::Number(0.1), budget), chat_variable("zero", Ir::Number(-0.0), budget),
            chat_variable("large", Ir::Number(1e21), budget), chat_variable("flag", Ir::Bool(false), budget),
            chat_variable("empty", Ir::Null, budget), chat_variable("\u{c774}\u{b984} {}", text_value("\u{1f98a}", budget), budget)]);
        assert_eq!(plan.assignments.len(), 10);
        assert_eq!(plan.original.len(), 9);
        assert_eq!(plan.original["$__internal_ka_lore"], Some(Value::Null));
        assert_eq!(plan.original["$mood"], Some(json!("calm")));
        assert_eq!(plan.original["$count"], None);
        let lifecycle = uuid::Uuid::new_v4().to_string();
        store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
        if let Some(key) = concurrent {
            let mut state = effects_conversation(&store)["scriptstate"].clone();
            state[key] = json!("concurrent");
            variable_map(&mut store, state.clone());
            let revision = store.revision().unwrap();
            assert_eq!(store.generation_send_variables(&owner, &lifecycle, &plan).unwrap().phase, Phase::Running, "{key}");
            let after = effects_conversation(&store)["scriptstate"].clone();
            assert_eq!((store.revision().unwrap(), &after[key], &after["$ratio"]), (revision + 1, &json!("concurrent"), &json!(0.1)));
            assert_eq!(after["$mood"], if key == "$mood" { "concurrent" } else { "bright" });
            continue;
        }
        let revision = store.revision().unwrap();
        store.generation_send_variables(&owner, &lifecycle, &plan).unwrap();
        assert_eq!(store.revision().unwrap(), revision + 1);
        let state = effects_conversation(&store)["scriptstate"].clone();
        assert_eq!(state, json!({"$mood":"bright","$__internal_ka_lore":"trigger","unrelated":[1],"$count":3,"$ratio":0.1,"$zero":0,
            "$large":serde_json::from_str::<Value>("1e+21").unwrap(),"$flag":false,"$empty":null,"$\u{c774}\u{b984} {}":"\u{1f98a}"}));
        // `JSON.stringify` writes a whole number without a fraction.
        assert_eq!(serde_json::to_string(&state["$count"]).unwrap(), "3");
        assert_eq!(serde_json::to_string(&state["$zero"]).unwrap(), "0");
        assert_eq!(effects_conversation(&store)["note"], "Synthetic author note.");
        store.generation_send_memory(&owner, &lifecycle, None).unwrap();
        assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }));
    }
}

// The trigger's chat variables and author note are one effect: one revision and receipt. A value changed since the
// preparation read it stays, and the other one is still written. A chat linked to a note preset keeps the link only with
// a note the trigger did not write.
#[test]
fn the_author_note_commits_with_the_variables_in_one_revision() {
    let link = json!({"id":"preset","fingerprint":crate::persistent_store::author_note::fingerprint("Synthetic author note.")});
    for (case, linked) in ["both", "note-only", "unchanged", "edited-note", "edited-variable"].into_iter().flat_map(|case| [(case, false), (case, true)]) {
        let (_directory, mut store, mut intent) = effects_fixture(json!({}));
        variable_map(&mut store, json!({"$mood":"calm","keep":1}));
        if linked {
            store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![UnitMutation::Set {
                key: UnitKey::new(&["conversation", "character", "conversation", "authorNotePreset"]).unwrap(), value: link.clone(),
            }]), ..Default::default() }).unwrap();
        }
        intent.target.expected_revision = store.revision().unwrap();
        let (mood, note) = if case == "unchanged" { ("calm", "Synthetic author note.") } else { ("bright", "Trigger note.") };
        let (owner, plan) = trigger_plan(&mut store, &intent, &|budget| {
            let mut effects = vec![author_note("First trigger note.", budget), author_note(note, budget)];
            if case != "note-only" { effects.insert(0, chat_variable("mood", text_value(mood, budget), budget)); }
            effects
        });
        assert_eq!(plan.note.as_ref().map(|planned| (&planned.value, &planned.original)), Some((&json!(note), &Some(json!("Synthetic author note.")))));
        let lifecycle = uuid::Uuid::new_v4().to_string();
        store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
        match case {
            "edited-note" => note_map(&mut store, json!("Edited during preparation.")),
            "edited-variable" => variable_map(&mut store, json!({"$mood":"edited","keep":1})),
            _ => {}
        }
        let (revision, receipts) = (store.revision().unwrap(), receipt_count(&store));
        assert_error(store.generation_send_memory(&owner, &lifecycle, None), "effects-pending");
        let status = store.generation_send_variables(&owner, &lifecycle, &plan).unwrap();
        if case.starts_with("edited") {
            let (mood, note) = if case == "edited-note" { ("bright", "Edited during preparation.") } else { ("edited", "Trigger note.") };
            assert_eq!((status.phase, store.revision().unwrap(), receipt_count(&store)), (Phase::Running, revision + 1, receipts + 1), "{case}");
            let after = effects_conversation(&store);
            assert_eq!((&after["scriptstate"], &after["note"]), (&json!({"$mood":mood,"keep":1}), &json!(note)), "{case}");
            assert_eq!(after.get("authorNotePreset"), (linked && case == "edited-note").then_some(&link), "{case}");
            continue;
        }
        let written = i64::from(case != "unchanged" || linked);
        assert_eq!((status.phase.clone(), store.revision().unwrap(), receipt_count(&store)), (Phase::Running, revision + written, receipts + written), "{case}");
        let conversation = effects_conversation(&store);
        assert_eq!((&conversation["note"], conversation.get("authorNotePreset")), (&json!(note), None), "{case}");
        assert_eq!(conversation["scriptstate"], json!({"$mood": if case == "both" { "bright" } else { "calm" }, "keep":1}));
        let effects = store.generation_record(&owner.ticket).unwrap().preparation.unwrap().effects;
        assert!(matches!(&effects.variables, EffectState::Settled { receipt } if receipt.is_some() == (written == 1)));
        // Settled, neither value is written again, even over a later edit.
        note_map(&mut store, json!("Edited after the send wrote."));
        let revision = store.revision().unwrap();
        assert_eq!(store.generation_send_variables(&owner, &lifecycle, &plan).unwrap(), status);
        assert_eq!((store.revision().unwrap(), effects_conversation(&store)["note"].clone()), (revision, json!("Edited after the send wrote.")));
        store.generation_send_memory(&owner, &lifecycle, None).unwrap();
        let evidence = store.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
        assert_eq!(evidence.affected_unit_keys.iter().any(|key| key == NOTE_KEY), written == 1);
        assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }));
    }
}

// Session metadata and the trigger's writes persist when a later preparation stage fails.
#[test]
fn a_failed_preparation_keeps_session_metadata_and_a_newer_memory_marker() {
    for fields in ["all", "note", "memory"] { for newer in [false, true] {
        for (original, next) in [(None, Some(json!("prepared marker"))), (Some(json!("old marker")), None),
            (Some(Value::Null), Some(json!("prepared marker"))), (Some(json!("old marker")), Some(Value::Null)), (None, None)] {
            let patch = original.as_ref().map_or_else(|| json!({}), |value| json!({"conversation":{"lastMemory":value}}));
            let (_directory, mut store, intent) = effects_fixture(patch);
            let (owner, plan) = trigger_plan(&mut store, &intent, &|budget| {
                let mut effects = Vec::new();
                if fields != "memory" { effects.push(author_note("Trigger note.", budget)); }
                if fields == "all" { effects.insert(0, chat_variable("mood", text_value("dark", budget), budget)); }
                // A later write keeps the original precondition while replacing the first value.
                let intermediate = json!("intermediate marker");
                for marker in [Some(&intermediate), next.as_ref()] {
                    effects.push(risunest_ir::stage::Effect::ChatField { field: risunest_ir::Text::from_str("lastMemory", budget).unwrap(),
                        value: marker.map_or(risunest_ir::Value::Undefined, |value| crate::native_generation::prepare::record_value(value, budget).unwrap()) });
                }
                effects
            });
            if newer {
                store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![UnitMutation::Set {
                    key: UnitKey::new(&["conversation", "character", "conversation", "lastMemory"]).unwrap(), value: json!("foreign marker"),
                }]), ..Default::default() }).unwrap();
            }
            let (revision, receipts, before) = (store.revision().unwrap(), receipt_count(&store), effects_conversation(&store));
            let status = store.generation_fail_preparation_with_variables(&owner, PreparationError::ContextLimit, &plan).unwrap();
            assert_eq!(status.phase, Phase::Failed);
            assert!(!status.pending_commit);
            let marked = !newer && (fields != "memory" || original != next);
            let written = fields != "memory" || marked;
            assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + i64::from(written), receipts + i64::from(written)));
            let conversation = effects_conversation(&store);
            assert_eq!(status.preparation_error, Some(PreparationError::ContextLimit));
            if fields != "memory" { assert_eq!(conversation["note"], "Trigger note."); }
            else { assert_eq!(conversation.get("note"), before.get("note")); }
            assert_eq!(conversation["scriptstate"].get("$mood").is_some(), fields == "all");
            assert_eq!(conversation.get("lastMemory"), if newer { before.get("lastMemory") } else { next.as_ref() });
            let evidence = store.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
            assert_eq!(evidence.affected_unit_keys.iter().any(|key| key == NOTE_KEY), written);
            if !newer { assert_eq!(evidence.affected_unit_keys.iter().any(|key| key == r#"["conversation","character","conversation","lastMemory"]"#), marked); }
            let record = store.generation_record(&owner.ticket).unwrap();
            assert!(record.attempt.is_none() && record.execution.is_none());
        }
    } }
}

const MESSAGES_KEY: &str = r#"["messages","character","conversation"]"#;

// A start trigger's message edits: the rows from index 2, the first of them given new data, and one appended row.
fn message_edits(budget: &risunest_ir::Budget, appended: &str) -> Vec<risunest_ir::stage::Effect> {
    use risunest_ir::stage::{Effect, MessageEdit};
    vec![chat_variable("mood", text_value("bright", budget), budget), author_note("Trigger note.", budget),
        Effect::Message(MessageEdit::Cut { start: 2.0, end: None }),
        Effect::Message(MessageEdit::SetData { index: 0.0, data: text_value("Edited by the trigger.", budget) }),
        Effect::Message(MessageEdit::Append { role: risunest_ir::chat::MessageRole::Char, data: text_value("Appended by the trigger.", budget),
            chat_id: risunest_ir::Text::from_str(appended, budget).unwrap() })]
}

fn edited_rows(rows: &[Value], appended: &str) -> Vec<Value> {
    let mut rows = rows[2..].to_vec();
    rows[0]["data"] = json!("Edited by the trigger.");
    rows.push(json!({"role":"char","data":"Appended by the trigger.","chatId":appended}));
    rows
}

/// The same edits and one of a message that has an ID.
fn placed_message_edits(budget: &risunest_ir::Budget, appended: &str) -> Vec<risunest_ir::stage::Effect> {
    use risunest_ir::stage::{Effect, MessageEdit};
    let mut effects = message_edits(budget, appended);
    effects.push(Effect::Message(MessageEdit::SetData { index: 2.0, data: text_value("Found by its ID.", budget) }));
    effects
}

/// Once another writer changed the messages, an edit of one without an ID has no place.
fn placed_rows(rows: &[Value], appended: &str, joined: bool) -> Vec<Value> {
    let mut edited = edited_rows(rows, appended);
    if joined { edited[0] = rows[2].clone(); }
    edited[2]["data"] = json!("Found by its ID.");
    edited
}

fn stored_rows(store: &PersistentStore) -> Vec<Value> { effects_conversation(store)["message"].as_array().unwrap().clone() }

// TS commits a start trigger's message edits with its variables and note (`ScriptConversationAccess.commit`): one revision
// and one receipt, after which the record fences the edited history and the output row follows it.
#[test]
fn message_edits_commit_with_the_variables_in_one_revision_and_the_output_follows_them() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let appended = uuid::Uuid::new_v4().to_string();
    let (owner, plan) = trigger_plan(&mut store, &intent, &|budget| message_edits(budget, &appended));
    let read = stored_rows(&store);
    let expected = edited_rows(&read, &appended);
    assert_eq!((read.len(), plan.messages.as_ref().map(crate::native_generation::preparation_effects::PreparedMessages::count)), (8, Some(7)));
    let lifecycle = uuid::Uuid::new_v4().to_string();
    store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
    assert!(!journal_body(&store).unwrap().contains("edited_count"));
    let (revision, receipts) = (store.revision().unwrap(), receipt_count(&store));
    assert_eq!(store.generation_send_variables(&owner, &lifecycle, &plan).unwrap().phase, Phase::Running);
    assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + 1, receipts + 1));
    let conversation = effects_conversation(&store);
    assert_eq!((&conversation["message"], &conversation["scriptstate"]["$mood"], &conversation["note"]),
        (&json!(expected), &json!("bright"), &json!("Trigger note.")));
    let record = store.generation_record(&owner.ticket).unwrap();
    let preparation = record.preparation.as_ref().unwrap();
    let EffectState::Settled { receipt: Some((request_id, _, written)) } = &preparation.effects.variables else { panic!("{preparation:?}") };
    assert_eq!((*written, record.fence.count, record.initial_count, preparation.edited_count), (revision + 1, 7, 8, Some(7)));
    assert_eq!(record.fence.messages.as_ref().map(|fence| &fence.version), Some(request_id));
    assert!(journal_body(&store).unwrap().contains("edited_count"));
    store.generation_send_memory(&owner, &lifecycle, None).unwrap();
    let evidence = store.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
    assert!(evidence.affected_unit_keys.iter().any(|key| key == MESSAGES_KEY));
    assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }));
    store.generation_checkpoint(&owner, &checkpoint(1, "Out")).unwrap();
    store.generation_checkpoint(&owner, &checkpoint(2, "Output.")).unwrap();
    assert_eq!(store.generation_settle_owned(&owner, normal(2, "Output.")).unwrap().phase, Phase::Completed);
    let rows = stored_rows(&store);
    assert_eq!((&rows[..7], rows.len()), (&expected[..], 8));
    assert_eq!((&rows[7]["data"], &rows[7]["chatId"]), (&json!("Output."), &json!(record.message_id)));
}

#[test]
fn output_records_reject_preparation_only_journal_keys() {
    let (_directory, mut store, intent) = effects_fixture(json!({"character":{"triggerscript":[
        {"comment":"","type":"start","conditions":[],"effect":[
            {"type":"v2SetCharacterDesc","valueType":"value","value":"d","indent":0},
            {"type":"v2SetPersonaDesc","valueType":"value","value":"p","indent":0}]}
    ]}}));
    let owner = effects_owner(&mut store, &intent);
    let desc = UnitKey::new(&["character", "character", "desc"]).unwrap();
    let persona = UnitKey::new(&["persona", "persona-a", "personaPrompt"]).unwrap();
    assert_eq!(store.generation_record_units(&owner.ticket).unwrap(), [desc.as_str(), persona.as_str()]);
    assert!(store.generation_output_record_units(&owner.ticket).unwrap().is_empty());
    let mut body: Value = serde_json::from_str(&journal_body(&store).unwrap()).unwrap();
    let key = owner.ticket.sequence.0.to_string();
    let name = UnitKey::new(&["character", "character", "name"]).unwrap();
    for invalid in [json!([name.as_str()]), json!([desc.as_str(), desc.as_str()])] {
        body["journal"]["records"][&key]["preparation"]["output_record_units"] = invalid;
        let encoded = serde_json::to_string(&body).unwrap();
        store.device_store().unwrap().connection().execute("UPDATE device_settings SET value=?2 WHERE key=?1", params![JOURNAL_KEY, encoded]).unwrap();
        assert_error(protected(&store, NativeGenerationTarget::Character { character_id: "character" }), "protection-preparation");
    }
}

#[test]
fn output_records_survive_a_choice_refresh_and_stop_without_reopening_retry() {
    use crate::native_generation::preparation_effects::buffered_response_variables;
    use risunest_ir::{stage::Effect, Text};
    use risunest_prompt::response::ResponseEffect;
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let (directory, mut store, intent) = effects_fixture(json!({
        "root":{"useStreaming":false},
        "character":{"triggerscript":[{"comment":"","type":"manual","conditions":[],"effect":[
            {"type":"triggerlua","code":"listenEdit('editOutput', function(id, s) if s == 'A' then setDescription(id, 'First') else setName(id, 'Next') end return s end)"}
        ]}]}
    }));
    let (owner, lifecycle) = issued(&mut store, &intent);
    let dispatch = execution(&store, &owner.ticket).dispatch_id.unwrap();
    let snapshot = store.generation_owned_response_snapshot(&owner).unwrap().unwrap().0;
    let budget = plan_budget();
    let text = |value| Text::from_str(value, &budget).unwrap();
    let edit = |field, value| buffered_response_variables(&snapshot, vec![
        ResponseEffect::Conversation(Effect::CharacterField { field: text(field), value: text(value) }),
    ], None).unwrap();
    let listener = with_lagging_journal(&mut store, &owner, |store| {
        assert!(matches!(store.generation_commit_listener(&owner, &edit("desc", "First"), None, &[], &[]).unwrap(), ListenerCommit::Applied(None)));
        store.generation_status(&owner.ticket).unwrap()
    });
    assert_eq!(store.generation_recover(&owner.ticket).unwrap(), listener);
    assert_error(store.generation_claim_retry(&owner, &lifecycle, &dispatch), "retry-output-offered");
    let first = commit_first_choice(&mut store, &owner, &partial_output("").info);
    let ListenerCommit::Applied(Some(refresh)) = store.generation_commit_listener(&owner, &edit("name", "Next"),
        Some((&first, "A!")), &[], &[]).unwrap() else { panic!("missing refresh") };
    assert!(refresh.receipt_revision > first.receipt_revision);
    assert_eq!(store.generation_settle_owned(&owner, TerminalDecision::Cancelled { reason: CancelReason::User }).unwrap().phase, Phase::Cancelled);
    drop(store);
    let reopened = PersistentStore::open(directory.path()).unwrap();
    let character = reopened.read_character("character", None).unwrap().unwrap().value;
    assert_eq!(character["desc"], "First");
    assert_eq!(character["name"], "Next");
    assert_eq!(stored_rows(&reopened).last().unwrap()["data"], "A!");
    let proof = reopened.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
    for field in ["desc", "name"] {
        let key = UnitKey::new(&["character", "character", field]).unwrap();
        assert!(proof.affected_unit_keys.iter().any(|unit| unit == key.as_str()));
    }
    assert!(proof.receipts.iter().any(|receipt| Some(receipt.revision) == listener.committed_revision));
}

#[test]
fn output_records_survive_lost_ack_and_later_checkpoint() {
    check_output_records(false);
}

#[test]
fn output_records_skip_reselected_persona() {
    check_output_records(true);
}

fn check_output_records(switch_persona: bool) {
    use crate::native_generation::inputs::HistoryWindowRequest;
    use crate::native_generation::preparation_effects::buffered_response_variables;
    use risunest_ir::{stage::Effect, Text, Value as Ir};
    use risunest_prompt::response::ResponseEffect;
    let (directory, mut store, mut intent) = effects_fixture(json!({
        "root":{"selectedPersona":"persona-a","personas":[
            {"id":"persona-a","name":"Original","personaPrompt":"Original persona"},
            {"id":"persona-b","name":"Other","personaPrompt":"Other persona"}]},
        "character":{"triggerscript":[
            {"comment":"","type":"output","conditions":[],"effect":[
                {"type":"v2SetCharacterDesc","valueType":"value","value":"Reply description","indent":0},
                {"type":"v2SetPersonaDesc","valueType":"value","value":"Reply persona","indent":0}]}
        ]}}));
    intent.history_window = switch_persona.then_some(HistoryWindowRequest { multiplier: 1.0 });
    let (owner, _) = issued(&mut store, &intent);
    let desc = UnitKey::new(&["character", "character", "desc"]).unwrap();
    let persona = UnitKey::new(&["persona", "persona-a", "personaPrompt"]).unwrap();
    assert_eq!(store.generation_output_record_units(&owner.ticket).unwrap(), [desc.as_str(), persona.as_str()]);
    let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    let budget = plan_budget();
    let text = |value| Text::from_str(value, &budget).unwrap();
    let plan = buffered_response_variables(&snapshot, vec![
        ResponseEffect::Conversation(Effect::CharacterValue { field: text("desc"), value: Ir::Text(text("Reply description")) }),
        ResponseEffect::Conversation(Effect::PersonaPrompt { value: Ir::Text(text("Reply persona")) }),
    ], Some(snapshot.history.total())).unwrap();
    store.generation_checkpoint(&owner, &checkpoint(1, "Reply")).unwrap();
    let page_edit = if switch_persona {
        UnitMutation::Set { key: UnitKey::new(&["root", "selectedPersona"]).unwrap(), value: json!("persona-b") }
    } else {
        UnitMutation::Set { key: desc.clone(), value: json!("Page description") }
    };
    store.commit(&WorkingSetCommit { expected_revision: store.revision().unwrap(), unit_mutations: Some(vec![page_edit]),
        ..Default::default() }).unwrap();
    // The final text matches the provisional row, but the output effects still need a receipt.
    let revision = store.revision().unwrap();
    let output = checkpoint(2, "Reply");
    let committed = with_lagging_journal(&mut store, &owner, |store| {
        store.generation_write_checkpoint(&owner, &output, Some(&plan), None).unwrap()
    });
    assert_eq!(committed.committed_revision, Some(revision + 1));
    let OutputResolution::Committed(receipt) = store.generation_resolve_output(&owner, 2, &text_hash("Reply")).unwrap()
        else { panic!("lost output acknowledgement") };
    assert_eq!(receipt.source_sequence, 2);
    assert_eq!(store.generation_write_checkpoint(&owner, &output, Some(&plan), None).unwrap(), committed);
    assert_eq!(store.revision().unwrap(), revision + 1);
    store.generation_checkpoint(&owner, &checkpoint(3, "Updated reply")).unwrap();
    assert_eq!(store.generation_settle_owned(&owner, normal(3, "Updated reply")).unwrap().phase, Phase::Completed);
    drop(store);
    let reopened = PersistentStore::open(directory.path()).unwrap();
    let root = reopened.read_root(None).unwrap().value;
    assert_eq!(root["personas"][0]["personaPrompt"], if switch_persona { "Original persona" } else { "Reply persona" });
    assert_eq!(root["personas"][1]["personaPrompt"], "Other persona");
    assert_eq!(root["selectedPersona"], if switch_persona { "persona-b" } else { "persona-a" });
    assert_eq!(reopened.read_character("character", None).unwrap().unwrap().value["desc"],
        if switch_persona { "Reply description" } else { "Page description" });
    let evidence = reopened.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
    assert_eq!(evidence.affected_unit_keys.iter().any(|key| key == persona.as_str()), !switch_persona);
    assert_eq!(evidence.affected_unit_keys.iter().any(|key| key == desc.as_str()), switch_persona);
    let expected = EffectReceipt { request_id: receipt.request_id, digest: receipt.intent_digest, revision: revision + 1, request_digest: None };
    assert_eq!(evidence.receipts.iter().filter(|entry| **entry == expected).count(), 1);
}

#[test]
fn buffered_output_rewrites_older_rows_and_variables_under_one_receipt() {
    use crate::native_generation::preparation_effects::buffered_response_variables;
    use risunest_ir::{stage::{Effect, MessageEdit}, Text, Value as Ir};
    use risunest_prompt::response::ResponseEffect;
    for (continuing, conflict) in [(false, false), (false, true), (true, false)] {
        let (directory, mut store, mut intent) = effects_fixture(json!({"conversation":{"scriptstate":{"$mood":"old"}}}));
        if continuing { intent.mode = SendMode::Continue { used_continue_tokens: 0 }; }
        let (owner, _) = issued(&mut store, &intent);
        let before = stored_rows(&store);
        let start = before.len() - 2;
        let mut edited = before[start..].to_vec();
        edited[0]["data"] = json!("Rewritten earlier row.");
        let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
        let budget = plan_budget();
        let text = |value| Text::from_str(value, &budget).unwrap();
        let mut effects = vec![
            ResponseEffect::Conversation(Effect::ChatVariable { name: text("mood"), value: Ir::Text(text("bright")) }),
            ResponseEffect::Conversation(Effect::Message(MessageEdit::SetData {
                index: start as f64, data: Ir::Text(text("Rewritten earlier row.")),
            })),
        ];
        if continuing {
            effects.push(ResponseEffect::Conversation(Effect::Message(MessageEdit::SetData {
                index: (before.len() - 1) as f64, data: Ir::Text(text("Visible reply.")),
            })));
        }
        let plan = written_first(buffered_response_variables(&snapshot, effects, Some(before.len() - usize::from(continuing))).unwrap());
        let mut concurrent = store.open_native_job_store().unwrap();
        BEFORE_CHECKPOINT_COMMIT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
            let variables = json!({"$mood": if conflict { "foreign" } else { "old" }, "$unrelated": "concurrent"});
            concurrent.commit(&WorkingSetCommit { expected_revision: concurrent.revision().unwrap(),
                unit_mutations: Some(vec![lww::UnitMutation::Set {
                    key: UnitKey::new(&["conversation", "character", "conversation", "scriptstate"]).unwrap(), value: variables,
                }]), ..Default::default() }).unwrap();
        })));
        let info = OutputInfo { model: "Synthetic model".into(), input_tokens: 3.into(), output_tokens: 2.into(),
            max_context: 200.into(), stage3: 0, stage4_started: None, prompt_info: None, tool_calls: Vec::new(), finish: Vec::new(), token_breakdown: None, empty: false };
        let checkpoint = checkpoint(1, "Visible reply.");
        let revision = store.revision().unwrap();
        let status = store.generation_output_commit(&owner, &checkpoint, &plan, &info).unwrap();
        assert_eq!(status.phase, Phase::Running);
        assert_eq!(store.revision().unwrap(), revision + 2);
        assert_eq!(store.generation_output_commit(&owner, &checkpoint, &plan, &info).unwrap(), status);
        assert_eq!(store.generation_settle_owned(&owner, normal(1, "Visible reply.")).unwrap().phase, Phase::Completed);
        let reopened = PersistentStore::open(directory.path()).unwrap();
        assert_eq!(reopened.revision().unwrap(), revision + 2);
        assert_eq!(effects_conversation(&reopened)["scriptstate"],
            json!({"$mood": if conflict { "foreign" } else { "bright" }, "$unrelated":"concurrent"}));
        let rows = stored_rows(&reopened);
        assert_eq!(&rows[..start], &before[..start]);
        let retained = edited.len() - usize::from(continuing);
        assert_eq!(&rows[start..start + retained], &edited[..retained]);
        assert_eq!(rows.len(), before.len() + usize::from(!continuing));
        assert_eq!(rows.last().unwrap()["data"], "Visible reply.");
    }
}

// A history edit after the preparation read the rows stays, and the trigger's edits and variables join it.
#[test]
fn message_edits_join_a_history_edit_since_the_preparation() {
    for foreign in ["edit", "aba", "append", "reorder"] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let appended = uuid::Uuid::new_v4().to_string();
        let (owner, plan) = trigger_plan(&mut store, &intent, &|budget| placed_message_edits(budget, &appended));
        let lifecycle = uuid::Uuid::new_v4().to_string();
        store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
        let read = stored_rows(&store);
        let mut expected = placed_rows(&read, &appended, true);
        if foreign == "append" {
            let row = json!({"role":"user","data":"Added elsewhere.","chatId":uuid::Uuid::new_v4().to_string()});
            edit_effect_history(&mut store, read.len() as i64, 0, vec![row.clone()]);
            expected.push(row);
        } else if foreign == "reorder" {
            edit_effect_history(&mut store, 6, 2, vec![read[7].clone(), read[6].clone()]);
            // The added message stays behind the one it was added to.
            expected[4..].rotate_left(1);
        } else {
            let mut row = read[7].clone();
            row["data"] = json!("Edited elsewhere.");
            edit_effect_history(&mut store, 7, 1, vec![row.clone()]);
            if foreign == "aba" { edit_effect_history(&mut store, 7, 1, vec![read[7].clone()]); } else { expected[5] = row; }
        }
        let (revision, receipts) = (store.revision().unwrap(), receipt_count(&store));
        assert_eq!(store.generation_send_variables(&owner, &lifecycle, &plan).unwrap().phase, Phase::Running, "{foreign}");
        assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + 1, receipts + 1), "{foreign}");
        assert_eq!((stored_rows(&store), &effects_conversation(&store)["scriptstate"]["$mood"]), (expected.clone(), &json!("bright")), "{foreign}");
        // The reply goes after the last message, whoever added it.
        store.generation_send_memory(&owner, &lifecycle, None).unwrap();
        assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }), "{foreign}");
        assert_eq!(store.generation_checkpoint(&owner, &checkpoint(1, "Reply.")).unwrap().checkpoint.0, 1, "{foreign}");
        let rows = stored_rows(&store);
        assert_eq!((&rows[..expected.len()], rows.len(), &rows[expected.len()]["data"]), (&expected[..], expected.len() + 1, &json!("Reply.")), "{foreign}");
    }
}

// A message without an ID gets one while the prompt is built. Beside another writer it cannot be found again.
#[test]
fn a_message_given_its_id_is_stored_once_beside_another_writer() {
    use risunest_ir::stage::{Effect, MessageEdit};
    let row = |role: &str, data: &str, id: &str| json!({"role":role,"data":data,"chatId":id});
    for case in ["id", "append", "text", "cut", "insert", "list", "list-text"] { for beside in [false, true] {
        let mut read = json!([row("user", "Zero.", "row-0"), row("char", "One.", ""), row("user", "Two.", "row-2"), row("user", "Three.", "row-3")]);
        add_unread(&mut read);
        let (_directory, mut store, intent) = super::preparation_tests::stored(&super::preparation_tests::database(&json!({"messages":read})));
        let added = row("char", "Added.", "added");
        let mut expected = read.as_array().unwrap().clone();
        expected[1]["chatId"] = json!("given");
        match case {
            "id" => {}
            "cut" => { expected.remove(0); expected.push(added.clone()); }
            "insert" => expected.insert(0, added.clone()),
            _ => expected.push(added.clone()),
        }
        if case.ends_with("text") { expected[1]["data"] = json!("Changed."); }
        if case == "list-text" { expected.pop(); }
        // A replaced list holds no more than the script gave it.
        if case.starts_with("list") {
            for row in &mut expected { row.as_object_mut().unwrap().retain(|field, _| matches!(field.as_str(), "role" | "data" | "chatId")); }
        }
        let list = expected.clone();
        let (owner, plan) = trigger_plan(&mut store, &intent, &|budget| {
            let text = |value: &str| risunest_ir::Text::from_str(value, budget).unwrap();
            if case.starts_with("list") {
                let messages = crate::native_generation::prepare::record_value(&json!(list), budget).unwrap();
                return vec![Effect::Message(MessageEdit::Replace { messages })];
            }
            let (role, data, chat_id) = (risunest_ir::chat::MessageRole::Char, text_value("Added.", budget), text("added"));
            let mut effects = vec![Effect::Message(MessageEdit::SetId { index: 1.0, chat_id: text("given") })];
            effects.extend(match case {
                "id" => None,
                "insert" => Some(MessageEdit::Insert { index: 0.0, role, data, chat_id }),
                _ => Some(MessageEdit::Append { role, data, chat_id }),
            }.map(Effect::Message));
            if case == "cut" { effects.push(Effect::Message(MessageEdit::Cut { start: 1.0, end: None })); }
            if case == "text" { effects.push(Effect::Message(MessageEdit::SetData { index: 1.0, data: text_value("Changed.", budget) })); }
            effects
        });
        let lifecycle = uuid::Uuid::new_v4().to_string();
        store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
        if beside {
            edit_effect_history(&mut store, 2, 1, vec![row("user", "Edited elsewhere.", "row-2")]);
            let given = expected.iter().position(|row| row["chatId"] == "given").unwrap();
            expected[given] = read[1].clone();
            expected[given + 1] = row("user", "Edited elsewhere.", "row-2");
        }
        assert_eq!(store.generation_send_variables(&owner, &lifecycle, &plan).unwrap().phase, Phase::Running, "{case} {beside}");
        assert_eq!(stored_rows(&store), expected, "{case} {beside}");
    } }
}

#[test]
fn an_edit_of_one_of_two_messages_with_the_same_id_never_reaches_the_other() {
    use risunest_ir::stage::{Effect, MessageEdit};
    let row = |data: &str, id: &str| json!({"role":"user","data":data,"chatId":id});
    let read = [row("Zero.", "row-0"), row("One.", "same"), row("Two.", "same"), row("Three.", "row-3")];
    let (_directory, mut store, intent) = super::preparation_tests::stored(&super::preparation_tests::database(&json!({"messages":read})));
    let (owner, plan) = trigger_plan(&mut store, &intent, &|budget| [1.0, 3.0].into_iter()
        .map(|index| Effect::Message(MessageEdit::SetData { index, data: text_value("Changed.", budget) })).collect());
    let lifecycle = uuid::Uuid::new_v4().to_string();
    store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
    edit_effect_history(&mut store, 1, 1, Vec::new());
    assert_eq!(store.generation_send_variables(&owner, &lifecycle, &plan).unwrap().phase, Phase::Running);
    assert_eq!(stored_rows(&store), [read[0].clone(), read[2].clone(), row("Changed.", "row-3")]);
}

// What the send did not read of a message stays on it, wherever another writer put the message.
#[test]
fn message_edits_keep_what_the_send_did_not_read_beside_another_writer() {
    use risunest_ir::stage::{Effect, MessageEdit};
    for foreign in ["none", "insert", "swap", "reroll", "remove"] {
        let mut messages: Value = (0..8).map(|index| json!({"role":if index % 2 == 0 { "user" } else { "char" },
            "data":format!("Message {index}."),"chatId":format!("row-{index}")})).collect();
        add_unread(&mut messages);
        let (_directory, mut store, intent) = super::preparation_tests::stored(&super::preparation_tests::database(&json!({"messages":messages})));
        let (owner, plan) = trigger_plan(&mut store, &intent, &|budget| vec![
            Effect::Message(MessageEdit::SetData { index: 1.0, data: text_value("First edit.", budget) }),
            Effect::Message(MessageEdit::Remove { index: 2.0 }),
            Effect::Message(MessageEdit::SetData { index: 3.0, data: text_value("Second edit.", budget) }),
            Effect::Message(MessageEdit::Insert { index: 1.0, role: risunest_ir::chat::MessageRole::Char, data: text_value("Inserted.", budget),
                chat_id: risunest_ir::Text::from_str("inserted", budget).unwrap() }),
        ]);
        let lifecycle = uuid::Uuid::new_v4().to_string();
        store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
        let mut rows = messages.as_array().unwrap().clone();
        match foreign {
            "insert" => {
                let row = json!({"role":"user","data":"Added elsewhere.","chatId":"elsewhere","promptInfo":{"promptName":"Elsewhere"}});
                edit_effect_history(&mut store, 0, 0, vec![row.clone()]);
                rows.insert(0, row);
            }
            "swap" => { rows.swap(4, 5); edit_effect_history(&mut store, 4, 2, rows[4..6].to_vec()); }
            "reroll" => { rows[4]["responseVariants"] = json!({"selectedId":"elsewhere"}); edit_effect_history(&mut store, 4, 1, vec![rows[4].clone()]); }
            "remove" => { rows.remove(4); edit_effect_history(&mut store, 4, 1, vec![]); }
            _ => {}
        }
        assert_eq!(store.generation_send_variables(&owner, &lifecycle, &plan).unwrap().phase, Phase::Running, "{foreign}");
        let at = |rows: &[Value], id: &str| rows.iter().position(|row| row["chatId"] == id);
        rows.remove(at(&rows, "row-2").unwrap());
        let edited = at(&rows, "row-1").unwrap();
        rows[edited]["data"] = json!("First edit.");
        rows.insert(edited, json!({"role":"char","data":"Inserted.","chatId":"inserted"}));
        if let Some(edited) = at(&rows, "row-4") { rows[edited]["data"] = json!("Second edit."); }
        assert_eq!(stored_rows(&store), rows, "{foreign}");
    }
}

// The rows and variables land in one revision before the journal acknowledges them; the receipt then resolves the
// frozen attempt with its edited count, without a second write.
#[test]
fn a_lost_acknowledgement_of_the_message_edits_resolves_from_their_receipt_without_rewriting() {
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let appended = uuid::Uuid::new_v4().to_string();
    let (owner, plan) = trigger_plan(&mut store, &intent, &|budget| message_edits(budget, &appended));
    let expected = edited_rows(&stored_rows(&store), &appended);
    let lifecycle = uuid::Uuid::new_v4().to_string();
    store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
    let revision = store.revision().unwrap();
    lose_variable_ack(&store, &owner.ticket);
    assert!(store.generation_send_variables(&owner, &lifecycle, &plan).is_err());
    let attempt = store.generation_record(&owner.ticket).unwrap().attempt.unwrap();
    assert_eq!((&attempt.kind, attempt.edited_count), (&AttemptKind::Effect { effect: SendEffect::Variables }, Some(7)));
    assert_eq!((store.revision().unwrap(), stored_rows(&store), effects_conversation(&store)["scriptstate"]["$mood"].clone()),
        (revision + 1, expected.clone(), json!("bright")));
    store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_variable_ack").unwrap();
    let mut retry = store.open_native_job_store().unwrap();
    assert_eq!(retry.generation_send_variables(&owner, &lifecycle, &plan).unwrap().phase, Phase::Running);
    assert_eq!((store.revision().unwrap(), stored_rows(&store)), (revision + 1, expected.clone()));
    let record = retry.generation_record(&owner.ticket).unwrap();
    assert_eq!((record.attempt.is_none(), record.fence.count, record.preparation.as_ref().unwrap().edited_count), (true, 7, Some(7)));
    assert_eq!(record.preparation.unwrap().effects.variables, EffectState::Settled {
        receipt: Some((attempt.request_id, attempt.intent_digest, revision + 1)) });
    retry.generation_send_memory(&owner, &lifecycle, None).unwrap();
    assert!(matches!(retry.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }));
    retry.generation_checkpoint(&owner, &checkpoint(1, "Output.")).unwrap();
    assert_eq!(retry.generation_settle_owned(&owner, normal(1, "Output.")).unwrap().phase, Phase::Completed);
    let rows = stored_rows(&store);
    assert_eq!((&rows[..7], &rows[7]["data"]), (&expected[..], &json!("Output.")));
}

#[test]
fn presend_history_increment_and_rewrite_share_one_receipt_after_lost_acknowledgement() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    let patch = json!({"conversation":{"scriptstate":{"$n":"2","preserve":"value"}},"messages":[
        {"role":"user","chatId":"question","data":"{{addvar::n::1}}Question {{getvar::n}}.","future":{"kept":true}}
    ]});
    let (_directory, mut store, intent) = super::preparation_tests::stored(&super::preparation_tests::database(&patch));
    let (owner, lifecycle) = preparing_owner(&mut store, &intent);
    store.generation_ensure_history_ids(&owner).unwrap();
    let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
    let prepared = prepare_ollama_owned(&snapshot);
    assert!(prepared.result.unwrap().turn().messages.iter().any(|message| message.content == "Question 3."));
    let (revision, receipts) = (store.revision().unwrap(), receipt_count(&store));
    let cancelled = AtomicBool::new(false);
    lose_variable_ack(&store, &owner.ticket);
    assert!(store.generation_complete_preparing_guarded(&owner, &lifecycle, PreparingOutcome::Ready, &prepared.variables, &cancelled).is_err());
    let after = effects_conversation(&store);
    assert_eq!(after["message"], json!([{"role":"user","chatId":"question","data":"Question 3.","future":{"kept":true}}]));
    assert_eq!(after["scriptstate"], json!({"$n":"3","preserve":"value"}));
    assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + 1, receipts + 1));
    store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_variable_ack").unwrap();
    let mut retry = store.open_native_job_store().unwrap();
    let ready = retry.generation_complete_preparing_guarded(&owner, &lifecycle, PreparingOutcome::Ready, &prepared.variables, &cancelled).unwrap();
    assert_eq!((ready.phase, ready.preparation_ready, ready.pending_commit), (Phase::Running, false, false));
    assert!(retry.generation_promote_preparing(&owner, &lifecycle).unwrap().preparation_ready);
    assert_eq!(effects_conversation(&retry), after);
    assert_eq!((retry.revision().unwrap(), receipt_count(&retry)), (revision + 1, receipts + 1));
}

// TS keeps a trigger's message edits with its variables when the send then fails at the context limit, whether or not
// the history needed new IDs first.
#[test]
fn a_failed_preparation_keeps_the_trigger_message_edits() {
    for normalized in [true, false] {
        let (_directory, mut store, intent) = if normalized { effects_fixture(json!({})) }
            else { super::preparation_tests::stored(&super::preparation_tests::database(&json!({}))) };
        let appended = uuid::Uuid::new_v4().to_string();
        let (owner, plan) = trigger_plan(&mut store, &intent, &|budget| message_edits(budget, &appended));
        let read = stored_rows(&store);
        let (revision, receipts) = (store.revision().unwrap(), receipt_count(&store));
        let status = store.generation_fail_preparation_with_variables(&owner, PreparationError::ContextLimit, &plan).unwrap();
        assert_eq!((status.phase, status.preparation_error), (Phase::Failed, Some(PreparationError::ContextLimit)), "{normalized}");
        assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + 1, receipts + 1), "{normalized}");
        assert_eq!(stored_rows(&store), edited_rows(&read, &appended), "{normalized}");
        assert_eq!(effects_conversation(&store)["note"], "Trigger note.");
        let record = store.generation_record(&owner.ticket).unwrap();
        assert_eq!(record.preparation.unwrap().edited_count, Some(i64::try_from(read.len()).unwrap() - 1), "{normalized}");
        let evidence = store.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
        assert!(evidence.affected_unit_keys.iter().any(|key| key == MESSAGES_KEY), "{normalized}");
    }
}

// Message edits without a variable or note write are the same single write, with no unit mutation.
#[test]
fn message_edits_alone_commit_in_one_revision() {
    use risunest_ir::stage::{Effect, MessageEdit};
    let (_directory, mut store, intent) = effects_fixture(json!({}));
    let (owner, plan) = trigger_plan(&mut store, &intent, &|_| vec![Effect::Message(MessageEdit::Cut { start: 2.0, end: None })]);
    assert!(plan.assignments.is_empty() && plan.note.is_none() && plan.messages.is_some());
    let (read, before) = (stored_rows(&store), effects_conversation(&store));
    let lifecycle = uuid::Uuid::new_v4().to_string();
    store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
    let (revision, receipts) = (store.revision().unwrap(), receipt_count(&store));
    assert_eq!(store.generation_send_variables(&owner, &lifecycle, &plan).unwrap().phase, Phase::Running);
    assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + 1, receipts + 1));
    let after = effects_conversation(&store);
    assert_eq!((&after["message"], &after["scriptstate"], &after["note"]), (&json!(read[2..]), &before["scriptstate"], &before["note"]));
    assert_eq!(store.generation_record(&owner.ticket).unwrap().preparation.unwrap().edited_count, Some(6));
    store.generation_send_memory(&owner, &lifecycle, None).unwrap();
    assert!(matches!(store.generation_claim_dispatch(&owner, &lifecycle).unwrap(), DispatchClaim::Issued { .. }));
}

// A start trigger that sets `stopSending`.
fn stopping_fixture() -> (tempfile::TempDir, PersistentStore, OllamaIntent) {
    effects_fixture(json!({"character":{"triggerscript":[{"comment":"","type":"start","conditions":[],
        "effect":[{"type":"v2StopPromptSending","indent":0}]}]}}))
}

// TS stores a stopping start trigger's writes and ends the send before Memory and the request: the variables, author
// note and message edits land in one revision under one receipt, as an ordinary send's do, and the send ends Cancelled
// with no error, no Memory write and nothing a dispatch can claim.
#[test]
fn a_stopped_send_commits_the_trigger_writes_in_one_revision_then_ends_cancelled_without_dispatch() {
    for edits in [false, true] {
        let (_directory, mut store, intent) = stopping_fixture();
        let appended = uuid::Uuid::new_v4().to_string();
        let (owner, plan) = trigger_plan(&mut store, &intent, &|budget| if edits { message_edits(budget, &appended) }
            else { vec![chat_variable("mood", text_value("bright", budget), budget), author_note("Trigger note.", budget)] });
        let read = stored_rows(&store);
        let (revision, receipts) = (store.revision().unwrap(), receipt_count(&store));
        let status = store.generation_stop_preparation_with_variables(&owner, &plan).unwrap();
        assert_eq!((status.phase, status.preparation_error, status.preparation_ready, status.pending_commit), (Phase::Cancelled, None, false, false), "{edits}");
        assert_eq!((store.revision().unwrap(), receipt_count(&store)), (revision + 1, receipts + 1), "{edits}");
        let conversation = effects_conversation(&store);
        assert_eq!((&conversation["scriptstate"]["$mood"], &conversation["note"]), (&json!("bright"), &json!("Trigger note.")), "{edits}");
        assert_eq!(stored_rows(&store), if edits { edited_rows(&read, &appended) } else { read.clone() }, "{edits}");
        let record = store.generation_record(&owner.ticket).unwrap();
        assert!(record.attempt.is_none() && record.execution.is_none(), "{edits}");
        let evidence = store.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
        assert_eq!(evidence.affected_unit_keys.iter().any(|key| key == MESSAGES_KEY), edits, "{edits}");
        assert!(evidence.affected_unit_keys.iter().any(|key| key == NOTE_KEY), "{edits}");
        // No lifecycle can claim a dispatch for it, and a later cancel leaves it as it ended.
        assert!(store.generation_claim_dispatch(&owner, &uuid::Uuid::new_v4().to_string()).is_err());
        assert_eq!(store.generation_cancel(&owner.ticket).unwrap().phase, Phase::Cancelled);
        assert_eq!(store.revision().unwrap(), revision + 1, "{edits}");
    }
}

// A stop with nothing to write ends the send under its fence without a write. The reservation does not read the start
// trigger, so any reserved send its run stops ends the same way, with its writes.
#[test]
fn a_stop_without_writes_ends_cancelled_and_any_reserved_send_stops_with_its_writes() {
    let (_directory, mut store, intent) = stopping_fixture();
    let (owner, plan) = variable_plan(&mut store, &intent, &[]);
    let (revision, before) = (store.revision().unwrap(), effects_conversation(&store));
    let status = store.generation_stop_preparation_with_variables(&owner, &plan).unwrap();
    assert_eq!((status.phase, status.preparation_error), (Phase::Cancelled, None));
    assert_eq!((store.revision().unwrap(), effects_conversation(&store)), (revision, before));
    assert!(store.generation_record(&owner.ticket).unwrap().preparation.unwrap().stopped);
    for names in [&[][..], &["mood"][..]] {
        let (_directory, mut store, intent) = effects_fixture(json!({}));
        let (owner, plan) = variable_plan(&mut store, &intent, names);
        let revision = store.revision().unwrap();
        let status = store.generation_stop_preparation_with_variables(&owner, &plan).unwrap();
        assert_eq!((status.phase, status.preparation_error), (Phase::Cancelled, None), "{names:?}");
        assert_eq!(store.revision().unwrap(), revision + i64::from(!names.is_empty()), "{names:?}");
        assert_eq!(effects_conversation(&store)["scriptstate"].get("$mood"), (!names.is_empty()).then_some(&json!("true")), "{names:?}");
    }
}

// An interruption between the stopped send's write and its end resolves from the frozen attempt: every recovery path
// ends the send Cancelled with the trigger's writes, without preparing it again or claiming a dispatch.
#[test]
fn a_stopped_send_interrupted_after_its_write_recovers_cancelled_without_recomputing() {
    for recovery in ["resume", "cancel", "recover", "snapshot"] {
        let (_directory, mut store, intent) = stopping_fixture();
        let (owner, plan) = variable_plan(&mut store, &intent, &["mood"]);
        lose_variable_ack(&store, &owner.ticket);
        let revision = store.revision().unwrap();
        assert!(store.generation_stop_preparation_with_variables(&owner, &plan).is_err());
        let frozen = store.generation_record(&owner.ticket).unwrap();
        let preparation = frozen.preparation.as_ref().unwrap();
        assert_eq!((&frozen.phase, preparation.ready, preparation.stopped, &preparation.error, &frozen.execution), (&Phase::Running, false, true, &None, &None));
        let attempt = frozen.attempt.clone().unwrap();
        assert_eq!(attempt.kind, AttemptKind::Effect { effect: SendEffect::Variables });
        assert_eq!(store.revision().unwrap(), revision + 1);
        store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_variable_ack").unwrap();
        service::BEFORE_PREPARATION.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("must not recompute a pinned stop"))));
        let mut retry = store.open_native_job_store().unwrap();
        match recovery {
            "resume" => assert!(matches!(service::prepare_reserved_ollama(&mut retry, &owner.ticket).unwrap(), PreparedGeneration::Existing(status) if status.phase == Phase::Cancelled)),
            "cancel" => assert_eq!(retry.generation_cancel(&owner.ticket).unwrap().phase, Phase::Cancelled),
            "recover" => assert_eq!(retry.generation_recover(&owner.ticket).unwrap().phase, Phase::Cancelled),
            _ => assert!(retry.generation_owned_preparation_snapshot(&owner).unwrap().is_none()),
        }
        service::BEFORE_PREPARATION.with(|hook| hook.borrow_mut().take());
        let status = retry.generation_status(&owner.ticket).unwrap();
        assert_eq!((status.phase, status.preparation_ready, status.preparation_error), (Phase::Cancelled, false, None), "{recovery}");
        assert_eq!((store.revision().unwrap(), effects_conversation(&store)["scriptstate"]["$mood"].clone()), (revision + 1, json!("true")), "{recovery}");
        assert!(retry.generation_execution(&owner.ticket).unwrap().is_none(), "{recovery}");
        let evidence = retry.generation_effects_evidence(&owner.ticket).unwrap().unwrap();
        assert!(evidence.receipts.iter().any(|receipt| receipt.request_id == attempt.request_id && receipt.revision == revision + 1), "{recovery}");
    }
}

// After a restart, in a foreign session, the frozen write of a stopped send resolves from its receipt and the send ends
// Cancelled, not Interrupted, with the writes kept and no request.
#[test]
fn a_stopped_send_interrupted_after_its_write_recovers_cancelled_after_process_restart() {
    const TEST: &str = "a_stopped_send_interrupted_after_its_write_recovers_cancelled_after_process_restart";
    if let Some(root) = restart_root(TEST) {
        let saved: Value = serde_json::from_slice(&std::fs::read(root.join("stopped.json")).unwrap()).unwrap();
        let ticket: Ticket = serde_json::from_value(saved["ticket"].clone()).unwrap();
        let mut store = PersistentStore::open(&root).unwrap();
        assert_eq!(store.generation_record(&ticket).unwrap().phase, Phase::Running);
        service::BEFORE_PREPARATION.with(|hook| *hook.borrow_mut() = Some(Box::new(|| panic!("foreign recovery must not recompute"))));
        let status = service::resolve_owner(&mut store, &ticket).unwrap();
        service::BEFORE_PREPARATION.with(|hook| hook.borrow_mut().take());
        assert_eq!((status.phase, status.preparation_error), (Phase::Cancelled, None));
        let receipt = store.generation_record(&ticket).unwrap().preparation.unwrap().effects.variables;
        assert_eq!(serde_json::to_value(receipt).unwrap(), saved["receipt"]);
        assert_eq!(store.revision().unwrap(), saved["revision"].as_i64().unwrap());
        assert_eq!(effects_conversation(&store)["scriptstate"]["$mood"], "true");
        assert!(store.generation_execution(&ticket).unwrap().is_none());
        return;
    }
    let (directory, mut store, intent) = stopping_fixture();
    let (owner, plan) = variable_plan(&mut store, &intent, &["mood"]);
    lose_variable_ack(&store, &owner.ticket);
    assert!(store.generation_stop_preparation_with_variables(&owner, &plan).is_err());
    let attempt = store.generation_record(&owner.ticket).unwrap().attempt.unwrap();
    store.device_store().unwrap().connection().execute_batch("DROP TRIGGER synthetic_variable_ack").unwrap();
    let receipt = EffectState::Settled { receipt: Some((attempt.request_id, attempt.intent_digest, attempt.expected_revision + 1)) };
    std::fs::write(directory.path().join("stopped.json"), serde_json::to_vec(&json!({"ticket":owner.ticket,"receipt":receipt,"revision":store.revision().unwrap()})).unwrap()).unwrap();
    run_in_restarted_process(TEST, directory.path());
}

// A history edit, or a write to a variable the trigger wrote, since the preparation read them, stays beside what a
// stopped send stores.
#[test]
fn a_stopped_send_joins_a_history_edit_since_the_preparation() {
    for foreign in ["edit", "aba", "variable"] {
        let (_directory, mut store, intent) = stopping_fixture();
        let appended = uuid::Uuid::new_v4().to_string();
        let (owner, plan) = trigger_plan(&mut store, &intent, &|budget| placed_message_edits(budget, &appended));
        let read = stored_rows(&store);
        let mut expected = placed_rows(&read, &appended, foreign != "variable");
        if foreign == "variable" { variable_map(&mut store, json!({"$mood":"elsewhere"})); } else {
            let mut row = read[7].clone();
            row["data"] = json!("Edited elsewhere.");
            edit_effect_history(&mut store, 7, 1, vec![row.clone()]);
            if foreign == "aba" { edit_effect_history(&mut store, 7, 1, vec![read[7].clone()]); } else { expected[5] = row; }
        }
        let (revision, receipts) = (store.revision().unwrap(), receipt_count(&store));
        let phase = store.generation_stop_preparation_with_variables(&owner, &plan).unwrap().phase;
        assert_eq!((phase, store.revision().unwrap(), receipt_count(&store)), (Phase::Cancelled, revision + 1, receipts + 1), "{foreign}");
        assert_eq!(effects_conversation(&store)["scriptstate"]["$mood"], if foreign == "variable" { "elsewhere" } else { "bright" }, "{foreign}");
        assert_eq!(stored_rows(&store), expected, "{foreign}");
    }
}


#[test]
fn author_note_preset_trigger_writes_keep_raw_guards_and_settled_retry() {
    use crate::native_generation::prepare::prepare_ollama_owned;
    for concurrent in [false, true] {
        let (_directory, mut store, intent) = effects_fixture(json!({
            "root":{"authorNotePresets":[{"id":"p","name":"Synthetic preset","text":"Current note."}]},
            "conversation":{"note":"\u{1f600}","authorNotePreset":{"id":"p","fingerprint":"2:cb31c4b8"}},
            "character":{"triggerscript":[{"comment":"","type":"start","conditions":[],"effect":[
                {"type":"v2GetAuthorNote","outputVar":"read","indent":0},
                {"type":"v2SetAuthorNote","valueType":"value","value":"Manual note.","indent":0}]}]}}));
        let owner = effects_owner(&mut store, &intent);
        store.generation_ensure_history_ids(&owner).unwrap();
        let snapshot = store.generation_owned_preparation_snapshot(&owner).unwrap().unwrap();
        let attempt = prepare_ollama_owned(&snapshot);
        attempt.result.unwrap();
        let plan = attempt.variables;
        assert_eq!(plan.assignments, [("read".into(), json!("Current note."))]);
        assert_eq!(plan.note.as_ref().unwrap().original, Some(json!("\u{1f600}")));
        let lifecycle = uuid::Uuid::new_v4().to_string();
        store.generation_mark_ready_owned(&owner, &lifecycle).unwrap();
        if concurrent { note_map(&mut store, json!("Concurrent note.")); }
        let status = store.generation_send_variables(&owner, &lifecycle, &plan).unwrap();
        assert_eq!(status.phase, Phase::Running);
        let saved = effects_conversation(&store);
        assert_eq!(saved["note"], if concurrent { "Concurrent note." } else { "Manual note." });
        assert_eq!(saved["scriptstate"]["$read"], "Current note.");
        note_map(&mut store, json!("Later edit."));
        let revision = store.revision().unwrap();
        assert_eq!(store.generation_send_variables(&owner, &lifecycle, &plan).unwrap(), status);
        assert_eq!((store.revision().unwrap(), effects_conversation(&store)["note"].clone()), (revision, json!("Later edit.")));
    }
}
