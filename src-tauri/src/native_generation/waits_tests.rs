//! What a send reads and keeps open once its scripts have waited.
use super::{loopback, plugin_editoutput::{answer, next_call, show_dialog}, serve, service, Harness, Phase, ReadyPreparation, Ticket};
use crate::{
    native_generation::{host_port::HostPort, inputs::PreparationError},
    persistent_store::{ConversationMutation, WorkingSetCommit},
};
use serde_json::{json, Value};
use std::sync::Arc;

type Preparing = tokio::task::JoinHandle<service::PreparationServiceResult<ReadyPreparation>>;

fn chat(count: usize) -> Vec<Value> {
    (0..count).map(|index| json!({ "role": if index % 2 == 0 { "user" } else { "char" }, "data": format!("Row {index}."),
        "chatId": format!("row-{index}") })).collect()
}

fn scripted(server: &loopback::Server, script: &str, messages: Vec<Value>, paged: bool) -> Harness {
    crate::native_generation::commands::host_init("Mozilla/5.0 (Synthetic) RisuNest-command-test").unwrap();
    let mut harness = super::output_harness(&server.origin, &json!({ "messages": messages, "character": { "triggerscript": [
        { "comment": "", "type": "manual", "conditions": [], "effect": [{ "type": "triggerlua", "code": script }] }] } }));
    if paged { harness.page_history(); }
    harness
}

fn prepare(harness: &Harness, ticket: Ticket, port: &Arc<HostPort>) -> Preparing {
    tokio::spawn(service::prepare_ready_ollama_async(ticket, harness.host.clone(), harness.access.clone(), Arc::default(), None, Some(port.clone())))
}

fn replace(harness: &mut Harness, start: i64, delete_count: i64, messages: Vec<Value>) {
    harness.commit(WorkingSetCommit { conversations: Some(vec![ConversationMutation::ReplaceRange { character_id: "character".into(),
        conversation_id: "conversation".into(), start, delete_count, messages, conversation: None, configured_index: None, patch: None }]),
        ..Default::default() });
}

/// A chat that is gone after a wait gives the script nothing new, and the send ends as one whose chat changed. Messages of
/// another writer that cannot be read end it with an error, which the script cannot catch.
#[tokio::test]
async fn a_wait_fails_the_send_only_over_new_messages_that_cannot_be_read() {
    let script = r#"onStart = async(function(id)
        pcall(function() alertInput(id, "?"):await() end)
        setChatVar(id, "after", getChatData(id, 0))
    end)"#;
    for (paged, gone) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("paged {paged}, gone {gone}");
        let server = serve(Vec::new()).await;
        let mut harness = scripted(&server, script, chat(40), paged);
        let ticket = harness.reserve();
        let port = Arc::<HostPort>::default();
        let task = prepare(&harness, ticket, &port);
        let (consumer, mut delivered) = (uuid::Uuid::new_v4(), None);
        let (id, _) = next_call(&port, consumer, &mut delivered).await;
        show_dialog(&port, consumer, id).await;
        if gone {
            harness.commit(WorkingSetCommit { conversations: Some(vec![ConversationMutation::Delete { character_id: "character".into(),
                conversation_id: "conversation".into() }]), ..Default::default() });
        } else {
            replace(&mut harness, 0, 1, vec![json!({ "role": "user", "data": "Theirs.", "chatId": "row-0" })]);
            let database = harness.store.repository_root().join("persistent").join(crate::persistent_store::DATABASE_FILE);
            let changed = rusqlite::Connection::open(database).unwrap()
                .execute("UPDATE messages SET value = '{' WHERE conversation_id = 'conversation' AND message_index = 39", []).unwrap();
            assert_eq!(changed, 1, "{case}");
        }
        answer(&port, consumer, id, r#"{"ok":true,"value":"yes"}"#).await;
        match super::prepared(task).await {
            Ok(ReadyPreparation::Existing(status)) if gone => assert_eq!(status.phase, Phase::Stale, "{case}"),
            Ok(ReadyPreparation::Failed { error: PreparationError::Invalid(name), status }) if !gone =>
                assert_eq!((name.as_str(), status.phase), ("history-wait", Phase::Failed), "{case}"),
            prepared => panic!("{case}: {prepared:?}"),
        }
        assert!(server.requests().is_empty(), "{case}");
        assert_eq!(harness.store.active_revision_readers(), 0, "{case}");
        if !gone { assert_eq!(harness.store.read_conversation_metadata("character", "conversation", None).unwrap().unwrap().value.conversation["scriptstate"].get("$after"), None); }
    }
}
