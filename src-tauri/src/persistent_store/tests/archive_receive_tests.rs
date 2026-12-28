//! A sync receive that archives or restores a character on a device where the stored body it
//! reads is held by the Sync server, an external storage, or nobody.
use super::*;
use crate::asset_repository::PayloadCas;
use crate::external_storage::{
    connection_store::ConnectionStore,
    contract::{Cancellation, ErrorKind, ProviderError},
    lww_residency,
    lww_tests::CycleFixture,
    previous_storage_tests::receiver_connection,
};
use crate::persistent_store::archive::ArchivedObject;
use crate::persistent_store::device_store;
use crate::persistent_store::lww::{self, ApplyReceive, Change, StageReceive};
use crate::persistent_store::RootMutation;
use crate::server_sync::{
    lww_client::LwwClient,
    lww_tests::{drain_publications, header, local, receive_available, LocalServerFixture},
    SyncError,
};
use risunest_sync_wire::stamp::DecimalU64;
use std::collections::BTreeSet;
use std::sync::atomic::AtomicUsize;

const CHARACTER: &str = "char-receive";
const ASSET_KEY: &str = "assets/receive-extra.png";

/// Message text that does not compress, so the archive stays above the size a receive brings in
/// with its records.
fn incompressible() -> String {
    let mut seed = Sha256::digest(b"synthetic receive archive").to_vec();
    (0..8192)
        .map(|_| {
            seed = Sha256::digest(&seed).to_vec();
            hex::encode(&seed)
        })
        .collect()
}

fn detail() -> Value {
    json!({
        "chaId": CHARACTER, "type": "character", "name": "Synthetic receive",
        "additionalAssets": [["extra", ASSET_KEY, "png"]],
        "chats": [{"id": "receive-chat", "name": "Chat", "message": [
            {"role": "user", "data": incompressible(), "chatId": "synthetic-receive-message"}
        ]}],
    })
}

fn add_character(store: &mut PersistentStore) {
    store
        .commit(&WorkingSetCommit {
            add_character: Some(detail()),
            ..empty_working_set_commit(store.revision().expect("read revision"))
        })
        .expect("add the character");
}

/// The owner manifest of an imported character and the one asset only it lists.
struct Owned {
    manifest: String,
    manifest_bytes: Vec<u8>,
    asset: String,
}

/// Adds the character as an import stores it: its additional asset has no alias and only the
/// owner manifest lists it.
fn add_owned_character(store: &mut PersistentStore) -> Owned {
    use crate::asset_repository::{
        job_pins::{CasJobKind, CasJobOwner, CasObjectRole, CasReleaseOutcome, DurableCasJob},
        owner_manifest_codec::{encode_owner_manifest, OwnerManifestEntry},
    };
    let cas = PayloadCas::new(store.repository_root()).expect("open the CAS");
    let mut job = DurableCasJob::begin(
        store.repository_root(),
        "receive-owner",
        CasJobKind::CardOrModuleContentImport,
        CasJobOwner::for_test(),
        1,
    )
    .expect("begin the import");
    let asset = job
        .prepare_reader(&cas, &mut &b"synthetic receive asset"[..], CasObjectRole::DirectObject)
        .expect("store the asset")
        .content_hash;
    let manifest_bytes = encode_owner_manifest(&[OwnerManifestEntry {
        tuple: ["extra".into(), ASSET_KEY.into(), "png".into()],
        payload_hash: Some(hex::decode(&asset).unwrap().try_into().unwrap()),
    }])
    .expect("encode the owner manifest");
    let manifest = job
        .prepare_reader(&cas, &mut manifest_bytes.as_slice(), CasObjectRole::OwnerManifest)
        .expect("store the owner manifest")
        .content_hash;
    job.seal(store, 2).expect("seal the import");
    store
        .commit(&WorkingSetCommit {
            add_character: Some(detail()),
            asset_owner_heads: Some(vec![AssetOwnerHead::present(
                AssetOwnerLocator::CharacterAdditionalAssets { character_id: CHARACTER.into() },
                manifest.clone(),
                1,
            )]),
            ..empty_working_set_commit(store.revision().expect("read revision"))
        })
        .expect("add the character");
    job.release(CasReleaseOutcome::Committed).expect("release the import");
    Owned { manifest, manifest_bytes, asset }
}

fn character(store: &PersistentStore) -> Option<Value> {
    store.materialize(None).expect("materialize the library")["characters"]
        .as_array()
        .expect("characters")
        .iter()
        .find(|character| character["chaId"] == CHARACTER)
        .cloned()
}

/// The character without the fields each device keeps for itself.
fn synced(mut character: Value) -> Value {
    let fields = character.as_object_mut().expect("a character object");
    fields.remove("chatPage");
    fields.remove("lastInteraction");
    character
}

fn archived(store: &PersistentStore) -> Option<ArchivedObject> {
    let generation = active_generation(&store.connection).expect("read active generation");
    archive::read_archived_object(&store.connection, &generation, CHARACTER)
        .expect("read the archived character")
}

fn archive(store: &mut PersistentStore) -> ArchivedObject {
    store
        .archive_character(CHARACTER, store.revision().expect("read revision"), 10)
        .expect("archive the character");
    archived(store).expect("the character is archived")
}

fn restore(store: &mut PersistentStore) {
    store
        .restore_character(CHARACTER, store.revision().expect("read revision"))
        .expect("restore the character");
}

fn is_local(store: &PersistentStore, hash: &str) -> bool {
    PayloadCas::new(store.repository_root())
        .expect("open the CAS")
        .stat_object(hash)
        .expect("stat the body")
        .is_some()
}

/// Removes a body from this device and returns its bytes.
fn take_local_body(store: &PersistentStore, hash: &str) -> Vec<u8> {
    let cas = PayloadCas::new(store.repository_root()).expect("open the CAS");
    let bytes = cas.read_object(hash).expect("read the body").expect("the body is here");
    fs::remove_file(cas.object_path(hash).expect("object path").expect("object path"))
        .expect("remove the body");
    bytes
}

fn put_local_body(store: &PersistentStore, bytes: &[u8]) {
    PayloadCas::new(store.repository_root())
        .expect("open the CAS")
        .prepare_bytes(bytes)
        .expect("put the body back");
}

/// Everything an archive or a restore changes, what a receive stages, and the intents left open.
fn state(store: &PersistentStore) -> (i64, Option<String>, i64, i64, i64, i64) {
    let count = |sql: &str| -> i64 {
        store.connection.query_row(sql, [CHARACTER], |row| row.get(0)).expect("count rows")
    };
    (
        store.revision().expect("read revision"),
        store
            .connection
            .query_row(
                "SELECT archived_object FROM characters WHERE character_id = ?1",
                [CHARACTER],
                |row| row.get(0),
            )
            .expect("read the character row"),
        count("SELECT count(*) FROM conversations WHERE character_id = ?1"),
        count("SELECT count(*) FROM messages WHERE character_id = ?1"),
        store
            .connection
            .query_row("SELECT count(*) FROM lww_receive_rows WHERE status = 'staged'", [], |row| row.get(0))
            .expect("count staged rows"),
        store
            .device_store()
            .expect("open the device store")
            .connection()
            .query_row("SELECT count(*) FROM lww_intents WHERE complete = 0", [], |row| row.get(0))
            .expect("count open intents"),
    )
}

fn assert_clean(store: &mut PersistentStore, device: &str) {
    assert_eq!(
        data_health_tests::blocking(&data_health_tests::scan(store)),
        Vec::<&crate::data_health::Finding>::new(),
        "the data check on {device} is clean"
    );
}

/// The receiving device ends where the sending one is: the same character with its
/// conversations, or the same archive with the same asset references.
fn assert_converged(a: &mut PersistentStore, b: &mut PersistentStore) {
    match (archived(a), archived(b)) {
        (None, None) => {
            let restored = character(b).expect("the character is restored");
            assert_eq!(synced(restored), synced(character(a).expect("the character is on A")));
        }
        (Some(sender), Some(receiver)) => {
            assert_eq!(receiver.shared_object_hash, sender.shared_object_hash);
            assert_eq!(receiver.shared_asset_hashes, sender.shared_asset_hashes);
            assert_eq!(receiver.conversation_count, sender.conversation_count);
            assert_eq!(receiver.message_count, sender.message_count);
            assert!(character(b).is_none());
        }
        (sender, receiver) => panic!("archived on A {}, on B {}", sender.is_some(), receiver.is_some()),
    }
    assert_clean(a, "A");
    assert_clean(b, "B");
}

// ---- Sync server ----

struct Server {
    _server: LocalServerFixture,
    _ra: tempfile::TempDir,
    a: PersistentStore,
    ca: LwwClient,
    _rb: tempfile::TempDir,
    b: PersistentStore,
    cb: LwwClient,
}

impl Server {
    fn new() -> Self {
        Self::on(LocalServerFixture::new())
    }
    fn on(server: LocalServerFixture) -> Self {
        let (_ra, a) = local();
        let (_rb, b) = local();
        let ca = server.client(&a);
        let cb = server.client(&b);
        Self { _server: server, _ra, a, ca, _rb, b, cb }
    }
    fn publish_a(&mut self) {
        drain_publications(&self.ca, &mut self.a, &[]).expect("publish from A");
    }
    fn receive_b(&mut self) -> Result<(), SyncError> {
        receive_available(&self.cb, &mut self.b, &[])
    }
}

/// Wherever a receive stops, B holds a new character or chat either whole or not at all, also when its fields
/// came with an earlier page than the row that creates it.
#[test]
fn a_stopped_receive_leaves_no_character_or_chat_without_its_content() {
    use crate::persistent_store::{receive_batches::{kernel_test::Limits, *}, ConversationMutation};
    let chat = |id: &str| json!({"id": id, "name": id, "note": format!("note of {id}"), "localLore": [{"key": "k", "content": id}],
        "message": [{"role": "user", "data": format!("text of {id}"), "chatId": format!("{id}-message")}]});
    let listed = |store: &PersistentStore| -> std::collections::BTreeMap<String, Value> {
        store.materialize(None).unwrap()["characters"].as_array().unwrap().iter()
            .map(|character| (character["chaId"].as_str().unwrap().to_owned(), synced(character.clone()))).collect()
    };
    let mut f = Server::new();
    let known = json!({"chaId": "known", "type": "character", "name": "Known", "chats": [chat("old")]});
    f.a.commit(&WorkingSetCommit { add_character: Some(known), ..empty_working_set_commit(f.a.revision().unwrap()) }).unwrap();
    f.publish_a();
    f.receive_b().unwrap();

    crate::server_sync::lww_tests::put_asset(&mut f.a, ASSET_KEY, b"synthetic shared asset");
    let mut shared = detail();
    shared["desc"] = json!("Synthetic description");
    shared["chats"] = json!([chat("one"), chat("two")]);
    // The fields of these chats fill the first page, so the rows that create the characters come with the second.
    let many = json!({"chaId": "many", "type": "character", "name": "Many", "chats": (0..85).map(|index| chat(&format!("chat-{index}"))).collect::<Vec<_>>()});
    for character in [shared, many] {
        f.a.commit(&WorkingSetCommit { add_character: Some(character), ..empty_working_set_commit(f.a.revision().unwrap()) }).unwrap();
    }
    let mut conversation = chat("added");
    let messages = conversation.as_object_mut().unwrap().remove("message").unwrap().as_array().unwrap().clone();
    let added = ConversationMutation::ReplaceRange { character_id: "known".into(), conversation_id: "added".into(), start: 0, delete_count: 0,
        messages, conversation: Some(conversation), patch: None, configured_index: Some(1) };
    f.a.commit(&WorkingSetCommit { conversations: Some(vec![added]), ..empty_working_set_commit(f.a.revision().unwrap()) }).unwrap();
    f.publish_a();

    let sent = listed(&f.a);
    let _limits = Limits::set(1, 100_000);
    let (mut pages, mut stops) = (0, std::collections::BTreeSet::new());
    loop {
        let page = header(&f.b);
        let descriptor = f.cb.receive_descriptor(&mut f.b, &page).unwrap();
        f.cb.stage_stored_receive(&mut f.b, &descriptor.header).unwrap();
        let source = Source::Stored { header: descriptor.header.clone() };
        let request = BeginRequest { candidate: f.b.prepare_native_receive(&source).unwrap(), source, native_baseline: None };
        let BeginResult::Admitted { mut state } = f.b.begin_stored_native_receive(&f.cb.log.0, &request).unwrap() else { panic!("a fresh receive") };
        let mut revision = -1;
        while matches!(state.phase, Phase::Admitting | Phase::Producing) {
            if f.b.revision().unwrap() != revision {
                revision = f.b.revision().unwrap();
                let stop = listed(&f.b);
                stops.insert(stop.iter().map(|(id, held)| (id.clone(), held["chats"].as_array().unwrap().len())).collect::<Vec<_>>());
                for (id, held) in stop {
                    let whole = &sent[&id];
                    for (field, value) in whole.as_object().unwrap() {
                        if field != "chats" { assert_eq!(&held[field], value, "{id} without its {field}"); }
                    }
                    for chat in held["chats"].as_array().unwrap() {
                        assert!(whole["chats"].as_array().unwrap().contains(chat), "{id} has an incomplete chat {chat}");
                    }
                }
            }
            let advance = AdvanceRequest { capability: state.capability, expected_progress_token: state.progress_token, generating: vec![] };
            let AdvanceResult::Advanced { state: next, .. } = f.cb.advance_stored_receive(&mut f.b, &advance).unwrap() else { panic!("nothing else writes") };
            state = next;
        }
        pages += 1;
        if f.cb.receive_native_complete(&mut f.b, &descriptor.header, &[]).unwrap().received_units == 0 || pages == 20 { break; }
    }
    // More than the library before the first page and the one after the last.
    assert!(pages > 2 && stops.len() > 2, "{pages} pages, {stops:?}");
    assert_eq!(listed(&f.b), sent);
}

/// The page that brought a new character is lost with the transport log, and one of its chats is deleted before the
/// server sends the character again. Nothing covers the old rows of that chat then, and they hold nothing back.
#[test]
fn a_lost_page_leaves_with_the_next_one() {
    use crate::persistent_store::ConversationMutation;
    let stamp = risunest_sync_wire::stamp::Stamp { physical_ms: (device_store::now_ms().unwrap() as u64 - 60_000).into(), logical: 0,
        writer_id: "00000000-0000-4000-8000-000000000002".into() };
    let mut f = Server::new();
    let mut sent = detail();
    sent["chats"] = json!([{"id": "kept", "name": "Kept", "message": []}, {"id": "deleted", "name": "Deleted", "message": []}]);
    sent.as_object_mut().unwrap().remove("additionalAssets");
    f.a.commit(&WorkingSetCommit { add_character: Some(sent), ..empty_working_set_commit(f.a.revision().unwrap()) }).unwrap();
    f.publish_a();
    let gone = ConversationMutation::Delete { character_id: CHARACTER.into(), conversation_id: "deleted".into() };
    f.a.commit(&WorkingSetCommit { conversations: Some(vec![gone]), ..empty_working_set_commit(f.a.revision().unwrap()) }).unwrap();
    f.publish_a();

    let picture = json!({"kind": "asset", "key": ASSET_KEY, "objectHash": risunest_sync_wire::hash(b"never here"),
        "size": 10, "mime": "image/png", "name": "extra", "ext": "png", "inlayType": null});
    let changes = [(vec!["asset", ASSET_KEY], picture), (vec!["exists", "character", CHARACTER], json!({"type": "character"})),
        (vec!["character", CHARACTER, "name"], json!("Lost name")), (vec!["exists", "conversation", CHARACTER, "deleted"], json!(true)),
        (vec!["conversation", CHARACTER, "deleted", "name"], json!("Lost chat"))].into_iter()
        .map(|(key, value)| Change { key: risunest_sync_wire::unit::UnitKey::new(&key).unwrap(), stamp: stamp.clone(), value: lww::inline(&value).unwrap() }).collect();
    let lost = StageReceive { header: header(&f.b), changes, progress: lww::Progress { kind: "server".into(), cursor: 1.into(), writer_id: None },
        admitted_time_upper_ms: u64::MAX.into() };
    f.b.lww_stage_receive(&lost).unwrap();

    f.receive_b().unwrap();
    assert_eq!(synced(character(&f.b).expect("the character arrives with the next page")), synced(character(&f.a).unwrap()));
    for db in [&f.b.connection, f.b.device_store().unwrap().connection()] {
        let left: i64 = db.query_row("SELECT count(*) FROM lww_receive_rows WHERE status<>'done' OR request_id=?1", [&lost.header.request_id], |row| row.get(0)).unwrap();
        assert_eq!(left, 0);
    }
    assert!(!f.b.device_store().unwrap().connection().query_row("SELECT EXISTS(SELECT 1 FROM lww_receive WHERE finished=0)", [], |row| row.get::<_, bool>(0)).unwrap());
}

/// B holds the archive only as custody on the server: the character and its archive reached B
/// in one receive.
fn server_held_archive(f: &mut Server) -> ArchivedObject {
    add_character(&mut f.a);
    archive(&mut f.a);
    f.publish_a();
    f.receive_b().expect("receive the archive");
    let held = archived(&f.b).expect("the character is archived on B");
    assert!(!is_local(&f.b, &held.object_hash), "the archive stays on the server");
    held
}

/// B archived its own copy, so the archive it holds is one only it has.
fn own_archive(f: &mut Server) -> ArchivedObject {
    add_character(&mut f.a);
    f.publish_a();
    f.receive_b().expect("receive the character");
    archive(&mut f.a);
    f.publish_a();
    f.receive_b().expect("receive the archive");
    let own = archived(&f.b).expect("the character is archived on B");
    assert_ne!(own.object_hash, own.shared_object_hash, "B's archive is its own");
    assert!(is_local(&f.b, &own.object_hash));
    own
}

/// Adds the character with every field its row shows.
fn add_summarized_character(store: &mut PersistentStore) {
    let mut character = detail();
    let fields = character.as_object_mut().expect("a character object");
    fields.insert("image".into(), json!("assets/receive-image.png"));
    fields.insert("creatorNotes".into(), json!("Synthetic notes"));
    fields.insert("trashTime".into(), json!(1_700_000_000_000_i64));
    store
        .commit(&WorkingSetCommit {
            add_character: Some(character),
            ..empty_working_set_commit(store.revision().expect("read revision"))
        })
        .expect("add the character");
}

/// What the row shows of the character without its detail.
fn summary(store: &PersistentStore) -> Value {
    let summary = store
        .read_character_summary(CHARACTER, None)
        .expect("read the summary")
        .expect("the character is listed");
    json!([summary.name, summary.image, summary.creator_notes, summary.trashed, summary.trash_time])
}

fn save(store: &mut PersistentStore, field: &str, value: Value) {
    crate::server_sync::lww_tests::save(store, &["character", CHARACTER, field], value);
}

fn remove(store: &mut PersistentStore, field: &str) {
    let key = risunest_sync_wire::unit::UnitKey::new(&["character", CHARACTER, field]).unwrap();
    store
        .commit(&WorkingSetCommit {
            unit_mutations: Some(vec![lww::UnitMutation::Delete { key }]),
            ..empty_working_set_commit(store.revision().expect("read revision"))
        })
        .expect("remove the field");
}

#[test]
fn a_character_archived_before_it_was_received_keeps_its_summary() {
    let mut f = Server::new();
    add_summarized_character(&mut f.a);
    let sent = summary(&f.a);
    archive(&mut f.a);
    f.publish_a();
    f.receive_b().expect("receive the archive");
    assert_eq!(summary(&f.b), sent);
    assert_converged(&mut f.a, &mut f.b);
    restore(&mut f.b);
    assert_eq!(summary(&f.b), sent);
    assert_clean(&mut f.b, "B");
    archive(&mut f.b);
    assert_eq!(summary(&f.b), sent);
    assert_clean(&mut f.b, "B");
}

/// B holds the archive from before the change, so its row is ahead of its archive.
#[test]
fn a_character_changed_elsewhere_while_archived_here_shows_the_change_also_after_its_restore() {
    for own in [false, true] {
        let mut f = Server::new();
        add_summarized_character(&mut f.a);
        if own {
            f.publish_a();
            f.receive_b().expect("receive the character");
        }
        archive(&mut f.a);
        f.publish_a();
        f.receive_b().expect("receive the archive");
        restore(&mut f.a);
        save(&mut f.a, "name", json!("Renamed on A"));
        save(&mut f.a, "image", json!("assets/receive-other.png"));
        // Too long to be kept in the unit itself.
        save(&mut f.a, "creatorNotes", json!(incompressible()));
        remove(&mut f.a, "trashTime");
        let changed = summary(&f.a);
        assert_eq!(changed[3], json!(false));
        archive(&mut f.a);
        f.publish_a();
        f.receive_b().expect("receive the changed archive");
        assert_eq!(summary(&f.b), changed, "archived on B itself: {own}");
        assert_clean(&mut f.b, "B");

        restore(&mut f.b);
        assert_eq!(summary(&f.b), changed, "the archive B holds is the older one");
        assert_clean(&mut f.b, "B");
        drain_publications(&f.cb, &mut f.b, &[]).expect("publish the restore from B");
        f.receive_b().expect("apply what waited for the restore");
        assert_eq!(summary(&f.b), changed);
        assert_clean(&mut f.b, "B");
    }
}

/// The sidebar order the library holds.
fn sidebar(store: &PersistentStore) -> Value {
    store.materialize(None).expect("materialize the library")["characterOrder"].clone()
}

/// The time the trash expires from, and that of the value A holds.
fn trash_stamps(f: &Server) -> (Option<String>, Option<String>) {
    let key = lww::unit_key(&["character", CHARACTER, "trashTime"]).expect("a unit key");
    let sent = lww::read_unit(&f.a.connection, &key).expect("read the trash time on A");
    let summary = f.b.read_character_summary(CHARACTER, None).expect("read the summary").expect("the character is listed");
    (summary.trash_stamp_ms, sent.map(|(stamp, _)| stamp.physical_ms.0.to_string()))
}

/// B holds the character archived, and A trashes it. Nothing else arrives with the trash time.
fn trashed_while_archived(trashed_before: bool) -> Server {
    let mut f = Server::new();
    add_character(&mut f.a);
    crate::server_sync::lww_tests::save(&mut f.a, &["order", "characters"], json!([CHARACTER]));
    if trashed_before {
        save(&mut f.a, "trashTime", json!(1_700_000_000_000_i64));
    }
    f.publish_a();
    f.receive_b().expect("receive the character");
    archive(&mut f.b);
    assert_eq!(sidebar(&f.b), if trashed_before { json!([]) } else { json!([CHARACTER]) });
    if trashed_before {
        // The trash then expires from the later time.
        std::thread::sleep(std::time::Duration::from_millis(2));
        remove(&mut f.a, "trashTime");
    }
    save(&mut f.a, "trashTime", json!(1_800_000_000_000_i64));
    f.publish_a();
    f.receive_b().expect("receive the trash time");
    f
}

#[test]
fn a_character_trashed_elsewhere_while_archived_here_expires_from_the_time_it_shows() {
    for trashed_before in [false, true] {
        let mut f = trashed_while_archived(trashed_before);
        assert_eq!(summary(&f.b)[4], json!(1_800_000_000_000_i64));
        let (shown, sent) = trash_stamps(&f);
        assert!(sent.is_some());
        assert_eq!(shown, sent, "trashed before: {trashed_before}");
        restore(&mut f.b);
        let (shown, sent) = trash_stamps(&f);
        assert_eq!(shown, sent, "after the restore, trashed before: {trashed_before}");
        assert_clean(&mut f.b, "B");
    }
}

#[test]
fn the_sidebar_order_follows_a_character_trashed_elsewhere_while_archived_here() {
    let mut f = trashed_while_archived(false);
    assert_eq!(sidebar(&f.b), json!([]));
    remove(&mut f.a, "trashTime");
    f.publish_a();
    f.receive_b().expect("receive the recovery");
    assert_eq!(sidebar(&f.b), json!([CHARACTER]));
    assert_clean(&mut f.b, "B");
}

/// The archive B holds has the trash time that A removed.
#[test]
fn a_character_recovered_elsewhere_while_archived_here_stays_recovered_after_its_restore() {
    let mut f = trashed_while_archived(true);
    remove(&mut f.a, "trashTime");
    f.publish_a();
    f.receive_b().expect("receive the recovery");
    restore(&mut f.b);
    assert_eq!(summary(&f.b)[3], json!(false));
    assert_eq!(sidebar(&f.b), json!([CHARACTER]));
    assert_clean(&mut f.b, "B");
}

/// The edit packs the character again from the archive B holds, which knows nothing of what waits.
#[test]
fn an_edit_saved_into_an_archive_keeps_what_was_received_for_it() {
    use crate::persistent_store::archive_reconcile::{ArchiveReconcileRequest, ArchiveReconcileResult};
    let mut f = trashed_while_archived(false);
    save(&mut f.a, "name", json!("Renamed on A"));
    f.publish_a();
    f.receive_b().expect("receive the name");
    let shown = summary(&f.b);
    let binding = f.b.lww_binding_state().expect("read the binding");
    let request = ArchiveReconcileRequest {
        header: lww::Header { binding_authority: binding.target_authority, request_id: "edit-in-archive".into() },
        expected_revision: f.b.revision().expect("read revision"),
        selection_epoch: binding.selection_epoch,
        character_id: CHARACTER.into(),
        histories: vec![],
        unit_mutations: vec![lww::UnitMutation::Set {
            key: lww::unit_key(&["character", CHARACTER, "desc"]).expect("a unit key"), value: json!("Edited on B"),
        }],
        conversations: vec![],
        asset_owner_heads: vec![],
    };
    let result = f.b.reconcile_archived_character(&request, &|| false).expect("save the edit into the archive");
    assert!(matches!(result, ArchiveReconcileResult::Committed { archive, .. } if archive.archived && archive.name == "Renamed on A"));
    assert_eq!((summary(&f.b), sidebar(&f.b)), (shown.clone(), json!([])));
    restore(&mut f.b);
    assert_eq!((summary(&f.b), sidebar(&f.b)), (shown, json!([])));
    let detail = f.b.read_character(CHARACTER, None).expect("read the detail").expect("the character is stored");
    assert_eq!(detail.value["desc"], json!("Edited on B"));
    assert_clean(&mut f.b, "B");
}

/// A build that did not share a field kept no body for its large units.
#[test]
fn a_restore_passes_over_a_waiting_value_whose_body_is_not_stored() {
    let mut f = Server::new();
    add_summarized_character(&mut f.a);
    f.publish_a();
    f.receive_b().expect("receive the character");
    let before = summary(&f.b);
    archive(&mut f.b);
    save(&mut f.a, "creatorNotes", json!(incompressible()));
    f.publish_a();
    f.receive_b().expect("receive the notes");
    let removed = f.b.connection
        .execute("DELETE FROM message_page_objects WHERE hash IN (SELECT json_extract(value,'$.descriptor.objectHash') FROM lww_receive_rows WHERE status='held')", [])
        .expect("drop the body");
    assert_eq!(removed, 1);
    restore(&mut f.b);
    assert_eq!(summary(&f.b), before);
}

/// The archive B holds knows nothing of the trash time, which still waits here.
#[test]
fn a_character_trashed_elsewhere_while_archived_here_is_recovered_after_its_restore() {
    let mut f = trashed_while_archived(false);
    restore(&mut f.b);
    assert_eq!(summary(&f.b)[3], json!(true), "a restore alone leaves it in the trash");
    let detail = f.b.read_character(CHARACTER, None).expect("read the detail").expect("the character is stored");
    assert_eq!(detail.value["trashTime"], json!(1_800_000_000_000_i64), "a recovery has the trash time to remove");
    assert_eq!(sidebar(&f.b), json!([]));
    remove(&mut f.b, "trashTime");
    assert_eq!(sidebar(&f.b), json!([CHARACTER]));
    drain_publications(&f.cb, &mut f.b, &[]).expect("publish the recovery from B");
    f.receive_b().expect("receive after the recovery");
    assert_eq!(summary(&f.b)[3], json!(false), "it stays recovered");
    receive_available(&f.ca, &mut f.a, &[]).expect("receive the recovery on A");
    assert_eq!(summary(&f.a)[3], json!(false));
    assert_eq!(sidebar(&f.a), json!([CHARACTER]));
    assert_converged(&mut f.a, &mut f.b);
}

/// How earlier builds left the row of a character that arrived archived, or was edited while it was.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Unsummarized {
    Archived,
    Restored,
    ArchivedAgain,
    /// A catalog field was edited after the archive.
    CatalogFieldEdited,
    /// Another field was edited after the archive.
    FieldEdited,
}

const UNSUMMARIZED: [Unsummarized; 5] = [
    Unsummarized::Archived,
    Unsummarized::Restored,
    Unsummarized::ArchivedAgain,
    Unsummarized::CatalogFieldEdited,
    Unsummarized::FieldEdited,
];

/// Brings B to the state an earlier build left, with a library that was not repaired yet.
fn unsummarized(state: Unsummarized) -> (Server, Value) {
    let mut f = Server::new();
    add_summarized_character(&mut f.a);
    crate::server_sync::lww_tests::save(&mut f.a, &["order", "characters"], json!([CHARACTER]));
    let sent = summary(&f.a);
    archive(&mut f.a);
    f.publish_a();
    f.receive_b().expect("receive the archive");
    if state != Unsummarized::Archived {
        restore(&mut f.b);
    }
    if matches!(state, Unsummarized::CatalogFieldEdited | Unsummarized::FieldEdited) {
        // The values that waited for the restore are applied before the character is archived again.
        drain_publications(&f.cb, &mut f.b, &[]).expect("publish the restore from B");
        f.receive_b().expect("apply what waited for the restore");
    }
    if !matches!(state, Unsummarized::Archived | Unsummarized::Restored) {
        archive(&mut f.b);
    }
    if state == Unsummarized::FieldEdited {
        // Such an edit was also recorded as a unit.
        let db = &f.b.connection;
        let key = |field: &str| lww::unit_key(&["character", CHARACTER, field]).expect("a unit key");
        let (stamp, _) = lww::read_unit(db, &key("name")).expect("read the name").expect("the name is applied");
        let value = lww::unit_value(db, &json!("Edited")).expect("encode the edit");
        lww::put_unit(db, &key("desc"), &stamp, &value, "earlier-build", None).expect("record the edit");
    }
    let row = match state {
        Unsummarized::Archived => "name = '', image = NULL, creator_notes = NULL, trashed = 0, trash_time = NULL, compact_detail = json_set(compact_detail, '$.name', '')",
        Unsummarized::Restored | Unsummarized::ArchivedAgain => "name = '', image = NULL, creator_notes = NULL, trashed = 0, trash_time = NULL",
        Unsummarized::CatalogFieldEdited => "image = NULL, trashed = 0, trash_time = NULL, compact_detail = json_set(compact_detail, '$.creatorNotes', creator_notes)",
        Unsummarized::FieldEdited => "compact_detail = json_set(compact_detail, '$.desc', 'Edited')",
    };
    f.b.connection
        .execute_batch(&format!("UPDATE characters SET {row}; DELETE FROM meta WHERE key = 'characterSummariesRepaired';"))
        .expect("leave the row as an earlier build did");
    let order = lww::unit_key(&["order", "characters"]).expect("a unit key");
    let tx = f.b.connection.transaction().expect("begin");
    lww::refresh_orders(&tx, &active_generation(&tx).expect("read active generation"), &[order]).expect("leave the order that followed the row");
    tx.commit().expect("commit");
    assert_eq!(sidebar(&f.b), if state == Unsummarized::FieldEdited { json!([]) } else { json!([CHARACTER]) }, "{state:?}");
    (f, sent)
}

fn start_again(store: &mut PersistentStore) {
    let root = store.repository_root().to_owned();
    let (_spare_root, spare) = local();
    drop(std::mem::replace(store, spare));
    *store = PersistentStore::open(&root).expect("start the store again");
}

#[test]
fn a_start_repairs_the_summary_an_earlier_build_left_without_publishing_it() {
    for state in UNSUMMARIZED {
        let (mut f, sent) = unsummarized(state);
        let content = |store: &PersistentStore| (archived(store), character(store));
        let before = content(&f.b);
        let outbox = |store: &PersistentStore| {
            let authority = store.lww_binding_authority().expect("read the authority");
            serde_json::to_value(store.lww_read_outbox(authority, 1000).expect("read the outbox").entries).expect("encode the outbox")
        };
        let waiting = outbox(&f.b);
        start_again(&mut f.b);
        assert_eq!(summary(&f.b), sent, "{state:?}");
        assert_eq!(sidebar(&f.b), json!([]), "{state:?}");
        assert_clean(&mut f.b, "B");
        assert_eq!(content(&f.b), before, "{state:?}: only the row changed");
        assert_eq!(outbox(&f.b), waiting, "{state:?}: nothing is published");
        let revision = f.b.revision().expect("read revision");
        start_again(&mut f.b);
        assert_eq!(f.b.revision().expect("read revision"), revision, "{state:?}: a later start changes nothing");
        if state == Unsummarized::FieldEdited {
            restore(&mut f.b);
            assert_eq!(character(&f.b).expect("the character is restored")["desc"], "Edited", "the edit returns with the restore");
        }
    }
}

/// Without the received rows, only the archive knows the rest of the summary.
#[test]
fn a_start_names_a_character_archived_again_when_nothing_waits_for_it() {
    let (mut f, sent) = unsummarized(Unsummarized::ArchivedAgain);
    f.b.connection.execute("DELETE FROM lww_receive_rows", []).expect("drop what waits");
    start_again(&mut f.b);
    assert_eq!(summary(&f.b)[0], sent[0]);
    assert_clean(&mut f.b, "B");
    restore(&mut f.b);
    assert_eq!(summary(&f.b), sent);
    assert_clean(&mut f.b, "B");
}

#[test]
fn a_snapshot_of_a_library_an_earlier_build_left_unsummarized_restores_repaired() {
    for state in UNSUMMARIZED {
        let (mut f, sent) = unsummarized(state);
        let snapshot = f.b.snapshot_create("unsummarized").expect("take a snapshot");
        start_again(&mut f.b);
        let stage = f.b.snapshot_restore_stage(&snapshot.id, "restore-unsummarized").unwrap_or_else(|error| panic!("{state:?}: {error:?}"));
        let authority = f.b.lww_binding_authority().expect("read the authority");
        let revision = f.b.revision().expect("read revision");
        f.b.snapshot_restore_activate(&stage.staging_id, revision, authority).expect("activate the snapshot");
        assert_eq!(summary(&f.b), sent, "{state:?}");
        assert_eq!(sidebar(&f.b), json!([]), "{state:?}");
        assert_clean(&mut f.b, "B");
    }
}

/// A working set that still holds the character keeps writing to it after the archive arrived.
#[test]
fn a_received_archive_takes_the_chats_out_and_refuses_the_whole_commit_of_a_later_row() {
    let mut f = Server::new();
    own_archive(&mut f);
    let summary = f.b.read_character_summary(CHARACTER, None).expect("read the summary").expect("the character stays listed");
    assert_eq!(summary.archived.expect("the summary names the archive").conversation_count, 1);
    assert_eq!(summary.conversation_count, 0);
    assert!(f.b.read_conversation_metadata(CHARACTER, "receive-chat", None).expect("read the chat").is_none());
    let message = |error: StoreError| match error {
        StoreError::Validation { message } => message,
        other => format!("{other:?}"),
    };
    let archived_message = format!("Character {CHARACTER} is archived");
    assert_eq!(message(f.b.read_character(CHARACTER, None).expect_err("the detail is in the archive")), archived_message);

    let row = |data: &str| json!({"role": "user", "data": data, "chatId": "synthetic-receive-message"});
    let range = |conversation_id: &str, delete_count, conversation| WorkingSetCommit {
        conversations: Some(vec![ConversationMutation::ReplaceRange {
            character_id: CHARACTER.into(),
            conversation_id: conversation_id.into(),
            start: 0,
            delete_count,
            messages: vec![row("edited")],
            conversation,
            patch: None,
            configured_index: None,
        }]),
        ..Default::default()
    };
    let unit = |parts: &[&str], value: Value| WorkingSetCommit {
        unit_mutations: Some(vec![lww::UnitMutation::Set {
            key: risunest_sync_wire::unit::UnitKey::new(parts).expect("a unit key"),
            value,
        }]),
        ..Default::default()
    };
    let commits = [
        ("row", range("receive-chat", 1, None)),
        ("whole chat", range("new-chat", 0, Some(json!({"id": "new-chat", "name": "New"})))),
        ("detail", WorkingSetCommit { character: Some(detail()), ..Default::default() }),
        ("chat field", unit(&["conversation", CHARACTER, "receive-chat", "note"], json!("edited"))),
        ("character field", unit(&["character", CHARACTER, "creatorNotes"], json!("edited"))),
        ("chat without rows", unit(&["exists", "conversation", CHARACTER, "new-chat"], json!(true))),
    ];
    let outcomes: Vec<(&str, String, bool)> = commits
        .into_iter()
        .map(|(name, commit)| {
            let outcome = f.b.commit(&WorkingSetCommit {
                expected_revision: f.b.revision().expect("read revision"),
                root_mutations: Some(vec![RootMutation::Set { key: "username".into(), value: json!(name) }]),
                ..commit
            });
            let stored = f.b.read_root(None).expect("read the root").value["username"] == json!(name);
            (name, outcome.map_or_else(message, |_| "stored".to_owned()), stored)
        })
        .collect();
    assert_eq!(
        outcomes,
        [
            ("row", archived_message.clone(), false),
            ("whole chat", archived_message.clone(), false),
            ("detail", archived_message.clone(), false),
            ("chat field", archived_message.clone(), false),
            ("character field", archived_message.clone(), false),
            ("chat without rows", archived_message, false),
        ]
    );
    assert_clean(&mut f.b, "B");
}

#[test]
fn a_server_receive_restores_an_archive_only_the_server_holds() {
    let mut f = Server::new();
    let held = server_held_archive(&mut f);
    restore(&mut f.a);
    f.publish_a();
    f.receive_b().expect("receive the restore");
    assert!(archived(&f.b).is_none());
    assert!(is_local(&f.b, &held.object_hash), "the restore read the archive from the server");
    assert_eq!(state(&f.b).5, 0);
    assert_converged(&mut f.a, &mut f.b);
}

#[test]
fn a_stored_server_page_brings_the_archive_again_when_it_left_before_the_apply() {
    let mut f = Server::new();
    let held = server_held_archive(&mut f);
    restore(&mut f.a);
    f.publish_a();
    let header = header(&f.b);
    f.cb.receive_page(&mut f.b, &header).expect("receive the page");
    take_local_body(&f.b, &held.object_hash);
    f.receive_b().expect("apply the stored page");
    assert!(archived(&f.b).is_none());
    assert_converged(&mut f.a, &mut f.b);
}

#[test]
fn a_server_receive_restores_an_archive_kept_here() {
    let mut f = Server::new();
    own_archive(&mut f);
    assert_converged(&mut f.a, &mut f.b);
    restore(&mut f.a);
    f.publish_a();
    f.receive_b().expect("receive the restore");
    assert_converged(&mut f.a, &mut f.b);
}

#[test]
fn a_server_receive_stops_before_anything_changes_when_no_storage_holds_the_archive() {
    let mut f = Server::new();
    let own = own_archive(&mut f);
    let bytes = take_local_body(&f.b, &own.object_hash);
    restore(&mut f.a);
    f.publish_a();
    let unchanged = state(&f.b);
    let error = f.receive_b().expect_err("nothing holds the archive");
    assert_eq!(error.code, "required-asset-unavailable");
    assert_eq!(state(&f.b), unchanged);

    // The receive goes on once the archive is back.
    put_local_body(&f.b, &bytes);
    f.receive_b().expect("receive the restore");
    assert_converged(&mut f.a, &mut f.b);
}

#[test]
fn a_server_receive_archives_with_the_assets_a_manifest_only_the_server_holds_lists() {
    let mut f = Server::new();
    let owned = add_owned_character(&mut f.a);
    assert_eq!(add_owned_character(&mut f.b).manifest, owned.manifest);
    f.publish_a();
    f.receive_b().expect("receive the character");
    take_local_body(&f.b, &owned.manifest);
    take_local_body(&f.b, &owned.asset);
    let sender = archive(&mut f.a);
    assert!(sender.asset_hashes.contains(&owned.asset));
    f.publish_a();
    f.receive_b().expect("receive the archive");
    let receiver = archived(&f.b).expect("the character is archived on B");
    assert_eq!(receiver.asset_hashes, sender.asset_hashes);
    assert!(is_local(&f.b, &owned.manifest), "the archive read the manifest from the server");
    assert!(!is_local(&f.b, &owned.asset), "the asset stays where it is held");
    assert_converged(&mut f.a, &mut f.b);
}

#[test]
fn a_server_receive_stops_before_anything_changes_when_no_storage_holds_the_manifest() {
    let mut f = Server::new();
    add_character(&mut f.a);
    let owned = add_owned_character(&mut f.b);
    f.publish_a();
    f.receive_b().expect("receive the character");
    take_local_body(&f.b, &owned.manifest);
    archive(&mut f.a);
    f.publish_a();
    let unchanged = state(&f.b);
    let error = f.receive_b().expect_err("nothing holds the manifest");
    assert_eq!(error.code, "required-asset-unavailable");
    assert_eq!(state(&f.b), unchanged);

    put_local_body(&f.b, &owned.manifest_bytes);
    f.receive_b().expect("receive the archive");
    let receiver = archived(&f.b).expect("the character is archived on B");
    assert!(receiver.asset_hashes.contains(&owned.asset));
    assert!(receiver.asset_hashes.contains(&owned.manifest));
}

fn owner_heads(store: &PersistentStore) -> Vec<AssetOwnerLocator> {
    store.list_asset_owner_heads(None).expect("list owner heads").value.into_iter().map(|head| head.owner).collect()
}

/// Only the importing device holds the owner head, so what another device does to the character
/// must not leave it a head that its backup refuses.
#[test]
fn a_server_receive_keeps_the_owner_head_only_while_the_character_lists_its_assets() {
    for (case, archived_before, kept) in [
        ("deleted", false, false),
        ("deleted", true, false),
        ("assets changed", false, false),
        ("renamed", false, true),
        ("archived and restored", false, true),
        ("restored and renamed", true, true),
        ("restored with other assets", true, false),
        ("renamed and archived again", true, true),
        ("archived again with other assets", true, false),
    ] {
        let mut f = Server::new();
        add_owned_character(&mut f.a);
        f.publish_a();
        f.receive_b().expect("receive the character");
        if archived_before {
            archive(&mut f.a);
            f.publish_a();
            f.receive_b().expect("receive the archive");
        }
        let save = |store: &mut PersistentStore, field: &str, value: Value| {
            crate::server_sync::lww_tests::save(store, &["character", CHARACTER, field], value);
        };
        match case {
            "deleted" => {
                let revision = f.b.revision().expect("read revision");
                f.b.commit(&WorkingSetCommit {
                    delete_character_ids: Some(vec![CHARACTER.into()]),
                    ..empty_working_set_commit(revision)
                })
                .expect("delete the character on B");
            }
            "archived and restored" => {
                archive(&mut f.b);
                drain_publications(&f.cb, &mut f.b, &[]).expect("publish the archive from B");
                receive_available(&f.ca, &mut f.a, &[]).expect("receive the archive on A");
                assert_eq!(owner_heads(&f.a).len(), 1, "the archive keeps the head");
                assert_clean(&mut f.a, "A");
                restore(&mut f.b);
            }
            _ => {
                if archived_before {
                    restore(&mut f.b);
                }
                if case.contains("renamed") {
                    save(&mut f.b, "name", json!("Renamed on B"));
                } else {
                    save(&mut f.b, "additionalAssets", json!([["renamed", ASSET_KEY, "png"]]));
                }
                if case.contains("archived again") {
                    archive(&mut f.b);
                }
            }
        }
        drain_publications(&f.cb, &mut f.b, &[]).expect("publish from B");
        receive_available(&f.ca, &mut f.a, &[]).expect("receive on A");
        if case.contains("archived again") {
            // A restores the archive it made itself, and what B changed follows.
            restore(&mut f.a);
            assert_clean(&mut f.a, "A");
            drain_publications(&f.ca, &mut f.a, &[]).expect("publish the restore from A");
            receive_available(&f.ca, &mut f.a, &[]).expect("receive what B changed");
        }
        assert_eq!(owner_heads(&f.a).len(), usize::from(kept), "{case}, archived before: {archived_before}");
        assert_clean(&mut f.a, "A");
        assert_clean(&mut f.b, "B");
    }
}

/// An earlier build kept the head when another device changed the assets, and could archive the
/// character with it. Restoring the character is the first time its assets can be compared.
#[test]
fn restoring_a_character_releases_the_owner_head_an_earlier_build_left_it() {
    for (restored_by_b, manifest_here) in [(false, true), (true, true), (false, false)] {
        let mut f = Server::new();
        let owned = add_owned_character(&mut f.a);
        f.publish_a();
        f.receive_b().expect("receive the character");
        crate::server_sync::lww_tests::save(
            &mut f.b, &["character", CHARACTER, "additionalAssets"], json!([["renamed", ASSET_KEY, "png"]]),
        );
        drain_publications(&f.cb, &mut f.b, &[]).expect("publish the edit from B");
        receive_available(&f.ca, &mut f.a, &[]).expect("receive the edit on A");
        let generation = active_generation(&f.a.connection).expect("read active generation");
        f.a.connection
            .execute(
                "INSERT INTO asset_owner_heads VALUES(?1,'character-additional-assets',?2,1,?3,1)",
                params![generation, CHARACTER, owned.manifest],
            )
            .expect("leave the head an earlier build left");
        archive(&mut f.a);
        f.publish_a();
        assert_eq!(owner_heads(&f.a).len(), 1, "the archive keeps the head");
        let case = format!("restored by B: {restored_by_b}, manifest here: {manifest_here}");
        if restored_by_b {
            f.receive_b().expect("receive the archive on B");
            restore(&mut f.b);
            drain_publications(&f.cb, &mut f.b, &[]).expect("publish the restore from B");
            receive_available(&f.ca, &mut f.a, &[]).expect("receive the restore on A");
        } else {
            let away = (!manifest_here).then(|| take_local_body(&f.a, &owned.manifest));
            restore(&mut f.a);
            if let Some(manifest) = away {
                assert_eq!(owner_heads(&f.a).len(), 1, "a missing manifest proves nothing");
                PayloadCas::new(f.a.repository_root()).unwrap().prepare_bytes(&manifest).expect("bring the manifest back");
                f.a.release_stale_owner_heads().expect("check the heads as the next open does");
            }
        }
        assert_eq!(character(&f.a).expect("the character is restored")["additionalAssets"][0][0], "renamed", "{case}");
        assert_eq!(owner_heads(&f.a).len(), 0, "{case}");
        assert_clean(&mut f.a, "A");
    }
}

#[test]
fn cancelling_a_server_receive_while_it_fetches_the_archive_changes_nothing() {
    use std::sync::Mutex;
    let target = Arc::new(Mutex::new(None::<String>));
    let cancelled = Arc::new(AtomicBool::new(false));
    let server = {
        let (target, cancelled) = (target.clone(), cancelled.clone());
        LocalServerFixture::with_router(move |router| {
            router.layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let (target, cancelled) = (target.clone(), cancelled.clone());
                    async move {
                        let (parts, body) = request.into_parts();
                        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                        let fetching = target.lock().unwrap().as_ref().is_some_and(|hash| {
                            parts.uri.path().contains(hash.as_str())
                                || bytes.windows(hash.len()).any(|window| window == hash.as_bytes())
                        });
                        if fetching {
                            cancelled.store(true, AtomicOrdering::Release);
                        }
                        next.run(axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes)))
                            .await
                    }
                },
            ))
        })
    };
    let mut f = Server::on(server);
    let held = server_held_archive(&mut f);
    restore(&mut f.a);
    f.publish_a();
    let stored = f.b.server_stored_config().unwrap().expect("B is configured");
    let mut cancellable = LwwClient::with_cancellation(
        f.b.repository_root(),
        stored.resolve(f.b.repository_root()).unwrap(),
        Some(cancelled.clone()),
    )
    .unwrap();
    cancellable.access = Some(stored);
    let unchanged = state(&f.b);
    *target.lock().unwrap() = Some(held.object_hash.clone());
    let error = receive_available(&cancellable, &mut f.b, &[]).expect_err("the fetch is cancelled");
    assert_eq!(error.code, "cancelled");
    assert!(cancelled.load(AtomicOrdering::Acquire), "the cancellation came during the fetch");
    assert_eq!(state(&f.b), unchanged);

    *target.lock().unwrap() = None;
    cancelled.store(false, AtomicOrdering::Release);
    receive_available(&cancellable, &mut f.b, &[]).expect("receive once nothing cancels it");
    assert_converged(&mut f.a, &mut f.b);
}

/// What reaches B's stored rows first after B starts again.
#[derive(Clone, Copy, Debug)]
enum FirstApply {
    Drain,
    AnotherReceive,
}

/// Stores A's next page on B without applying it, starts B again as an app that ends there
/// does, which releases what it held, and lets `first` reach the stored rows before the
/// receive takes up its page.
fn apply_stored_page_after_restart(f: &mut Server, first: FirstApply) {
    let stored = header(&f.b);
    let page = f.cb.receive_page(&mut f.b, &stored).expect("receive the page");
    f.b.lww_stage_receive(&page).expect("store the page");
    let root = f.b.repository_root().to_owned();
    let (_spare_root, spare) = local();
    drop(std::mem::replace(&mut f.b, spare));
    f.b = PersistentStore::open(&root).expect("start B again");
    let header = header(&f.b);
    match first {
        FirstApply::Drain => {
            f.b.lww_drain_deferred(&ApplyReceive { header, generating: Vec::new() }).expect("drain");
        }
        FirstApply::AnotherReceive => {
            f.b.lww_stage_receive(&external_language_page(header.clone())).expect("store another receive");
            f.b.lww_apply_receive(&ApplyReceive { header: header.clone(), generating: Vec::new() })
                .expect("apply another receive");
            f.b.lww_finish_receive(&header).expect("finish another receive");
        }
    }
}

fn external_language_page(header: lww::Header) -> StageReceive {
    let writer = "00000000-0000-4000-8000-000000000002";
    let change = Change {
        key: risunest_sync_wire::unit::UnitKey::new(&["root", "language"]).unwrap(),
        stamp: risunest_sync_wire::stamp::Stamp {
            physical_ms: (device_store::now_ms().unwrap() as u64).into(),
            logical: 0,
            writer_id: writer.into(),
        },
        value: lww::inline(&json!("ja")).unwrap(),
    };
    StageReceive {
        header,
        changes: vec![change],
        progress: lww::Progress { kind: "external".into(), cursor: 1.into(), writer_id: Some(writer.into()) },
        admitted_time_upper_ms: u64::MAX.into(),
    }
}

/// A and B hold the same owned character, and B's copy has a field and a conversation only
/// B has.
fn shared_with_local_content(f: &mut Server) -> Owned {
    let owned = add_owned_character(&mut f.a);
    add_owned_character(&mut f.b);
    f.publish_a();
    f.receive_b().expect("receive the character");
    crate::server_sync::lww_tests::save(&mut f.b, &["character", CHARACTER, "privateOwn"], json!("retained"));
    crate::server_sync::lww_tests::save(&mut f.b, &["exists", "conversation", CHARACTER, "local-chat"], json!(true));
    owned
}

fn assert_local_only_content(store: &PersistentStore, owned: &Owned) {
    assert_eq!(character(store).expect("the character is here")["privateOwn"], "retained");
    assert!(store.read_conversation(CHARACTER, "local-chat", None).expect("read the conversation").is_some());
    assert!(is_local(store, &owned.asset));
}

#[test]
fn an_archive_a_drain_or_another_receive_reaches_first_after_a_restart_keeps_local_content() {
    for first in [FirstApply::Drain, FirstApply::AnotherReceive] {
        let mut f = Server::new();
        let owned = shared_with_local_content(&mut f);
        archive(&mut f.a);
        f.publish_a();
        apply_stored_page_after_restart(&mut f, first);
        let own = archived(&f.b).expect("the character is archived on B");
        assert_ne!(own.object_hash, own.shared_object_hash, "{first:?}: B archived its own copy");
        assert!(own.asset_hashes.contains(&owned.asset));
        f.receive_b().expect("take up the stored page");
        assert_eq!(archived(&f.b), Some(own));
        restore(&mut f.b);
        assert_local_only_content(&f.b, &owned);
    }
}

/// A drain and an external page can run while an older server page still awaits its media.
fn finish_competing_batch(store: &PersistentStore, first: FirstApply) {
    use crate::persistent_store::{commands::*, lww_commands, receive_batches::*};
    use tauri::Manager;
    let open = || {
        let app = crate::test_app::mock_app();
        app.manage(PersistentStoreState::with_test_store(PersistentStore::open(store.repository_root()).unwrap()));
        app
    };
    // At every step another connection's commit holds device admission for a moment.
    let commit = || {
        let admission = store.acquire_intent_admission().unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(admission);
        });
    };
    let app = open();
    let header = header(store);
    let source = match first {
        FirstApply::Drain => Source::Drain { binding_authority: header.binding_authority },
        FirstApply::AnotherReceive => {
            lww_commands::pds_lww_stage_receive(app.state(), external_language_page(header.clone())).unwrap();
            Source::Staged { header: header.clone() }
        }
    };
    let candidate = pds_native_receive_prepare(app.state(), source.clone(), None).unwrap().unwrap();
    let request = BeginRequest { candidate: candidate.clone(), source: source.clone(), native_baseline: None };
    commit();
    run(native_receive_begin(app.handle().clone(), request)).unwrap();
    drop(app); // Begin committed, but its caller never got the reply.

    let app = open();
    let recovered = pds_native_receive_recover(app.state()).unwrap();
    let [slot] = recovered.as_slice() else { panic!("one pending producer") };
    assert_eq!(slot.state.capability, candidate);
    assert_eq!(serde_json::to_value(&slot.source).unwrap(), serde_json::to_value(&source).unwrap());
    let mut state = slot.state.clone();
    let binding = crate::persistent_store::sync_selection::pds_lww_binding_state(app.state()).unwrap();
    assert_eq!(binding.target_authority, header.binding_authority);
    let lease = pds_acquire_revision(app.state(), Some(state.revision), None).expect("lease during receive recovery");
    pds_release_revision(app.state(), lease.lease).unwrap();
    // A commit that outlasts the wait refuses the step and leaves it to be asked for again.
    let mut impatient = PersistentStore::open(store.repository_root()).unwrap();
    let pause = std::time::Duration::from_millis(5);
    impatient.set_admission_wait(lww::AdmissionWait { deadline: 4 * pause, first_pause: pause, max_pause: pause });
    let refused = crate::test_app::mock_app();
    refused.manage(PersistentStoreState::with_test_store(impatient));
    let held = store.acquire_intent_admission().unwrap();
    let advance = AdvanceRequest { capability: candidate.clone(), expected_progress_token: state.progress_token.clone(), generating: vec![] };
    assert!(matches!(run(native_receive_advance(refused.handle().clone(), advance)), Err(ReceiveError::Store(StoreError::CommitBusy))));
    drop(held);
    drop(refused);
    for _ in 0..100 {
        if state.phase == Phase::Sealed { break; }
        let shown = crate::render_display_cbs::history::with_store(&crate::render_display::store_access(app.handle().clone()),
            |store| Ok(store.revision()?));
        assert!(shown.is_ok_and(|revision| revision == state.revision), "a message is displayed while the receive runs");
        let advance = AdvanceRequest { capability: candidate.clone(), expected_progress_token: state.progress_token, generating: vec![] };
        commit();
        let AdvanceResult::Advanced { state: next, .. } = run(native_receive_advance(app.handle().clone(), advance)).unwrap()
            else { panic!("the recovered producer owns the next step") };
        state = next;
    }
    assert_eq!(state.outcome, Some(Outcome::Processed));
    assert!(archived(store).is_none(), "{first:?} must leave the server archive pending");
    let roots = state.roots.unwrap();
    if let FirstApply::AnotherReceive = first {
        assert_eq!(store.read_root(None).unwrap().value["language"], "ja");
        let read = ReadPage { capability: candidate.clone(), partition: Partition::Library, kind: PageKind::Effects,
            ordinal: 0.into(), previous_digest: "0".repeat(64) };
        let HistoryPage::Effects { page, digest } = pds_native_receive_read_page(app.state(), read).unwrap()
            else { panic!("external effect page") };
        assert_eq!(digest, roots.library.root);
        assert_eq!(page.effects.len(), 1);
        assert_eq!(page.effects[0].key, r#"["root","language"]"#);
    }
    let lease = pds_acquire_revision(app.state(), Some(state.revision), None).unwrap();
    let projection = pds_read_native_receive_evidence(app.state(), lease.lease.clone()).unwrap();
    pds_release_revision(app.state(), lease.lease).unwrap();
    let delivery = DeliveryRequest { capability: candidate.clone(), roots: roots.clone(), projection };
    commit();
    pds_native_receive_acknowledge_delivery(app.state(), delivery).unwrap();
    if let FirstApply::AnotherReceive = first {
        let mut stale = candidate.clone();
        stale.nonce = uuid::Uuid::new_v4().to_string();
        assert!(lww_commands::pds_lww_finish_receive(app.state(), header.clone(), stale).is_err());
        lww_commands::pds_lww_finish_receive(app.state(), header, candidate.clone()).unwrap();
    }
    let retire = RetireRequest { capability: candidate.clone(), roots };
    commit();
    assert!(matches!(pds_native_receive_retire(app.state(), retire).unwrap(), RetireResult::Retired));
    assert!((0..100).any(|_| {
        commit();
        pds_native_receive_cleanup(app.state(), candidate.clone()).unwrap()
    }));
    assert!(pds_native_receive_recover(app.state()).unwrap().is_empty());
}

#[test]
fn a_local_archive_waits_for_custody_of_a_shared_image_only_the_sender_has() {
    let mut f = Server::new();
    add_character(&mut f.a);
    let bytes = vec![42; 128 * 1024];
    let image = crate::server_sync::lww_tests::put_asset(&mut f.a, ASSET_KEY, &bytes)
        .object_hash.unwrap();
    f.publish_a();
    f.receive_b().unwrap();
    assert!(character(&f.b).is_some());
    assert!(!is_local(&f.b, &image));
    let sender = archive(&mut f.a);
    assert!(sender.shared_asset_hashes.contains(&image));
    f.publish_a();
    let request = header(&f.b);
    let page = f.cb.receive_page(&mut f.b, &request).unwrap();
    f.b.lww_stage_receive(&page).unwrap();

    let remote = f._server.root().join("objects").join(&image[..2]).join(&image);
    std::fs::remove_file(&remote).unwrap();
    let request = ApplyReceive { header: header(&f.b), generating: vec![] };
    f.b.lww_drain_deferred(&request).unwrap();
    assert!(archived(&f.b).is_none());
    finish_competing_batch(&f.b, FirstApply::Drain);
    finish_competing_batch(&f.b, FirstApply::AnotherReceive);
    f.cb.client.retry_transient = false;
    assert_eq!(f.receive_b().unwrap_err().code, "storage-io");
    assert!(archived(&f.b).is_none());

    std::fs::write(remote, bytes).unwrap();
    f.receive_b().unwrap();
    assert!(archived(&f.b).unwrap().shared_asset_hashes.contains(&image));
}

#[test]
fn a_restore_a_drain_or_another_receive_reaches_first_after_a_restart_keeps_local_content() {
    for first in [FirstApply::Drain, FirstApply::AnotherReceive] {
        let mut f = Server::new();
        let owned = shared_with_local_content(&mut f);
        archive(&mut f.a);
        f.publish_a();
        f.receive_b().expect("receive the archive");
        restore(&mut f.a);
        f.publish_a();
        apply_stored_page_after_restart(&mut f, first);
        assert!(archived(&f.b).is_none(), "{first:?}: the character is restored on B");
        assert_local_only_content(&f.b, &owned);
        f.receive_b().expect("take up the stored page");
        assert_local_only_content(&f.b, &owned);
    }
}

#[test]
fn a_drain_leaves_a_restore_whose_archive_is_not_here_to_its_receive() {
    let mut f = Server::new();
    let owned = shared_with_local_content(&mut f);
    archive(&mut f.a);
    f.publish_a();
    f.receive_b().expect("receive the archive");
    let own = archived(&f.b).expect("the character is archived on B");
    restore(&mut f.a);
    f.publish_a();
    let stored = header(&f.b);
    let page = f.cb.receive_page(&mut f.b, &stored).expect("receive the page");
    f.b.lww_stage_receive(&page).expect("store the page");
    let bytes = take_local_body(&f.b, &own.object_hash);
    f.b.lww_drain_deferred(&ApplyReceive { header: header(&f.b), generating: Vec::new() }).expect("drain");
    assert_eq!(archived(&f.b), Some(own), "the restore waits for its archive");
    let status: String = f.b.connection.query_row(
        "SELECT status FROM lww_receive_rows WHERE request_id=?1 AND json_extract(key,'$[0]')='archive'",
        [&page.header.request_id],
        |row| row.get(0),
    )
    .expect("read the archive row");
    assert_eq!(status, "staged", "the row stays for its receive");
    put_local_body(&f.b, &bytes);
    f.receive_b().expect("take up the stored page");
    assert!(archived(&f.b).is_none());
    assert_local_only_content(&f.b, &owned);
}

// ---- External storage ----

fn run<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build a runtime")
        .block_on(future)
}

/// Lets B reach the synthetic external storage to fetch what it holds.
fn reach_external_storage(f: &CycleFixture) -> lww_residency::TestSourceConnection {
    let connection = receiver_connection(f);
    ConnectionStore::open(f.directory_b.path())
        .expect("open the connection store")
        .insert(&connection.stored)
        .expect("store the connection");
    lww_residency::install_test_source_connection(f.directory_b.path(), Arc::new(connection))
        .expect("install the connection")
}

fn receive_external(f: &mut CycleFixture, cancel: &Cancellation) -> Result<usize, ProviderError> {
    run(f.receiver.receive_and_apply(&mut f.b, DecimalU64(0), &[], cancel))
}

fn external_held_archive(f: &mut CycleFixture) -> ArchivedObject {
    add_character(&mut f.a);
    archive(&mut f.a);
    run(f.publish_a());
    run(f.receive_b());
    let held = archived(&f.b).expect("the character is archived on B");
    assert!(!is_local(&f.b, &held.object_hash), "the archive stays in the external storage");
    held
}

fn external_own_archive(f: &mut CycleFixture) -> ArchivedObject {
    add_character(&mut f.a);
    run(f.publish_a());
    run(f.receive_b());
    archive(&mut f.a);
    run(f.publish_a());
    run(f.receive_b());
    let own = archived(&f.b).expect("the character is archived on B");
    assert_ne!(own.object_hash, own.shared_object_hash, "B's archive is its own");
    assert!(is_local(&f.b, &own.object_hash));
    own
}

#[test]
fn an_external_receive_restores_an_archive_only_the_external_storage_holds() {
    let mut f = CycleFixture::new();
    let _reach = reach_external_storage(&f);
    let held = external_held_archive(&mut f);
    restore(&mut f.a);
    run(f.publish_a());
    receive_external(&mut f, &Cancellation::default()).expect("receive the restore");
    assert!(archived(&f.b).is_none());
    assert!(is_local(&f.b, &held.object_hash), "the restore read the archive from the external storage");
    assert_eq!(state(&f.b).5, 0);
    assert_converged(&mut f.a, &mut f.b);
}

#[test]
fn an_external_receive_restores_an_archive_kept_here() {
    let mut f = CycleFixture::new();
    let _reach = reach_external_storage(&f);
    external_own_archive(&mut f);
    assert_converged(&mut f.a, &mut f.b);
    restore(&mut f.a);
    run(f.publish_a());
    receive_external(&mut f, &Cancellation::default()).expect("receive the restore");
    assert_converged(&mut f.a, &mut f.b);
}

#[test]
fn an_external_receive_stops_before_anything_changes_when_no_storage_holds_the_archive() {
    let mut f = CycleFixture::new();
    let _reach = reach_external_storage(&f);
    let own = external_own_archive(&mut f);
    let bytes = take_local_body(&f.b, &own.object_hash);
    restore(&mut f.a);
    run(f.publish_a());
    let unchanged = state(&f.b);
    let error = receive_external(&mut f, &Cancellation::default()).expect_err("nothing holds the archive");
    assert_eq!(error.kind, ErrorKind::PreviousStorageUnavailable);
    assert_eq!(state(&f.b), unchanged);

    put_local_body(&f.b, &bytes);
    receive_external(&mut f, &Cancellation::default()).expect("receive the restore");
    assert_converged(&mut f.a, &mut f.b);
}

#[test]
fn an_external_receive_archives_with_the_assets_a_manifest_only_the_external_storage_holds_lists() {
    let mut f = CycleFixture::new();
    let _reach = reach_external_storage(&f);
    let owned = add_owned_character(&mut f.a);
    assert_eq!(add_owned_character(&mut f.b).manifest, owned.manifest);
    run(f.publish_a());
    run(f.receive_b());
    take_local_body(&f.b, &owned.manifest);
    take_local_body(&f.b, &owned.asset);
    let sender = archive(&mut f.a);
    assert!(sender.asset_hashes.contains(&owned.asset));
    run(f.publish_a());
    receive_external(&mut f, &Cancellation::default()).expect("receive the archive");
    let receiver = archived(&f.b).expect("the character is archived on B");
    assert_eq!(receiver.asset_hashes, sender.asset_hashes);
    assert!(is_local(&f.b, &owned.manifest), "the archive read the manifest from the external storage");
    assert!(!is_local(&f.b, &owned.asset), "the asset stays where it is held");
    assert_converged(&mut f.a, &mut f.b);
}

#[test]
fn an_external_receive_stops_before_anything_changes_when_no_storage_holds_the_manifest() {
    let mut f = CycleFixture::new();
    let _reach = reach_external_storage(&f);
    add_character(&mut f.a);
    let owned = add_owned_character(&mut f.b);
    run(f.publish_a());
    run(f.receive_b());
    take_local_body(&f.b, &owned.manifest);
    archive(&mut f.a);
    run(f.publish_a());
    let unchanged = state(&f.b);
    let error = receive_external(&mut f, &Cancellation::default()).expect_err("nothing holds the manifest");
    assert_eq!(error.kind, ErrorKind::PreviousStorageUnavailable);
    assert_eq!(state(&f.b), unchanged);

    put_local_body(&f.b, &owned.manifest_bytes);
    receive_external(&mut f, &Cancellation::default()).expect("receive the archive");
    let receiver = archived(&f.b).expect("the character is archived on B");
    assert!(receiver.asset_hashes.contains(&owned.asset));
    assert!(receiver.asset_hashes.contains(&owned.manifest));
}

#[test]
fn cancelling_an_external_receive_while_it_fetches_the_archive_changes_nothing() {
    let mut f = CycleFixture::new();
    let _reach = reach_external_storage(&f);
    let held = external_held_archive(&mut f);
    restore(&mut f.a);
    run(f.publish_a());
    let source = lww_residency::freeze_remote_body(f.directory_b.path(), &held.object_hash)
        .expect("read the registered source")
        .expect("the external storage holds the archive");
    let object = match source {
        lww_residency::FrozenBodySource::Standalone(source) => {
            source.body.locator.map_or(source.body.object_id, |locator| locator.object)
        }
        lww_residency::FrozenBodySource::Packed(source) => source.packs[0].locator.object.clone(),
    };
    let cancel = Cancellation::default();
    f.provider.cancel_after_read(&object, f.provider.read_attempts(&object) + 1, &cancel);
    let unchanged = state(&f.b);
    let error = receive_external(&mut f, &cancel).expect_err("the fetch is cancelled");
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert!(f.provider.read_attempts(&object) > 0, "the cancellation came during the fetch");
    assert_eq!(state(&f.b), unchanged);

    receive_external(&mut f, &Cancellation::default()).expect("receive once nothing cancels it");
    assert_converged(&mut f.a, &mut f.b);
}

// ---- A receive that ends in the middle ----

/// Fetches the next page and what storing it needs.
fn stage_next(f: &mut Server) -> lww::Header {
    let page = header(&f.b);
    let descriptor = f.cb.receive_descriptor(&mut f.b, &page).expect("fetch the page");
    f.cb.stage_stored_receive(&mut f.b, &descriptor.header).expect("stage the page");
    descriptor.header
}

fn begin_page(f: &mut Server, header: &lww::Header) -> crate::persistent_store::receive_batches::OperationState {
    use crate::persistent_store::receive_batches::*;
    let source = Source::Stored { header: header.clone() };
    let request = BeginRequest { candidate: f.b.prepare_native_receive(&source).unwrap(), source, native_baseline: None };
    let BeginResult::Admitted { state } = f.b.begin_stored_native_receive(&f.cb.log.0, &request).unwrap() else { panic!("a fresh receive") };
    state
}

fn step(f: &mut Server, state: crate::persistent_store::receive_batches::OperationState)
    -> Result<crate::persistent_store::receive_batches::OperationState, SyncError> {
    use crate::persistent_store::receive_batches::*;
    let advance = AdvanceRequest { capability: state.capability, expected_progress_token: state.progress_token, generating: vec![] };
    let AdvanceResult::Advanced { state, .. } = f.cb.advance_stored_receive(&mut f.b, &advance)? else { panic!("nothing else writes") };
    Ok(state)
}

/// Stores the next page up to `steps` single rows and leaves the receive open.
fn stop_after(f: &mut Server, steps: usize) -> (lww::Header, crate::persistent_store::receive_batches::OperationState) {
    let header = stage_next(f);
    let mut state = begin_page(f, &header);
    for _ in 0..steps {
        state = step(f, state).unwrap();
        if state.phase != crate::persistent_store::receive_batches::Phase::Producing { break; }
    }
    (header, state)
}

/// Shows what a sealed receive stored, as the page does before it retires the history.
fn deliver(store: &mut PersistentStore, state: crate::persistent_store::receive_batches::OperationState)
    -> crate::persistent_store::receive_batches::RetireRequest {
    use crate::persistent_store::receive_batches::*;
    let (capability, roots) = (state.capability, state.roots.unwrap());
    let lease = store.acquire_revision(store.revision().unwrap()).unwrap().lease;
    let projection = store.read_native_receive_evidence(&lease).unwrap();
    store.release_revision(&lease).unwrap();
    store.acknowledge_native_receive_delivery(&DeliveryRequest { capability: capability.clone(), roots: roots.clone(), projection }).unwrap();
    RetireRequest { capability, roots }
}

/// Ends an open receive where it stands, as the page does with one that cannot go on.
fn end_receive(store: &mut PersistentStore, log: &rusqlite::Connection, mut state: crate::persistent_store::receive_batches::OperationState) {
    use crate::persistent_store::receive_batches::*;
    while state.phase != Phase::Sealed {
        let release = ReleaseRequest { capability: state.capability, expected_progress_token: state.progress_token };
        let ReleaseResult::Advanced { state: next, .. } = store.release_native_receive(Some(log), &release).unwrap() else { panic!("nothing else writes") };
        state = next;
    }
    assert_eq!(state.outcome, Some(Outcome::Superseded));
    let retire = deliver(store, state);
    assert!(matches!(store.retire_native_receive(Some(log), &retire).unwrap(), RetireResult::Retired));
    while !store.cleanup_native_receive(&retire.capability).unwrap() {}
}

/// Stops a receive of the next page after `steps` single rows and ends it there. False once the page was complete.
fn release_after(f: &mut Server, steps: usize) -> bool {
    let progress = received(&f.b);
    let (header, state) = stop_after(f, steps);
    if state.phase != crate::persistent_store::receive_batches::Phase::Producing { return false; }
    end_receive(&mut f.b, &f.cb.log.0, state);
    assert!(f.cb.finish_stored_receive(&f.b, &header, None).is_err(), "the server is not told that the page arrived");
    assert_eq!(received(&f.b), progress, "earlier pages stay received, this one does not count");
    true
}

fn received(store: &PersistentStore) -> serde_json::Value {
    serde_json::to_value(store.lww_receive_progress(store.lww_binding_authority().unwrap()).unwrap()).unwrap()
}

fn outbox(store: &PersistentStore) -> Vec<String> {
    let mut keys: Vec<_> = store.lww_read_outbox(0.into(), 256).unwrap().entries.iter().map(|entry| entry.key.as_str().to_owned()).collect();
    keys.sort();
    keys
}

fn chat_ids(store: &PersistentStore) -> BTreeSet<String> {
    character(store).map_or_else(BTreeSet::new, |character| character["chats"].as_array().unwrap().iter()
        .map(|chat| chat["id"].as_str().unwrap().to_owned()).collect())
}

/// Opening a record stores a default for every field that it does not have.
fn fill_defaults(store: &mut PersistentStore) {
    use crate::server_sync::lww_tests::save;
    let library = store.materialize(None).unwrap();
    let mut fill = |key: &[&str], record: &Value, fields: &[&str]| for field in fields.iter().filter(|field| record.get(**field).is_none()) {
        save(store, &[key, &[*field]].concat(), json!(""));
    };
    for preset in library["botPresets"].as_array().into_iter().flatten() {
        fill(&["preset", preset["id"].as_str().unwrap()], preset, &["mainPrompt"]);
    }
    for character in library["characters"].as_array().unwrap() {
        let id = character["chaId"].as_str().unwrap();
        fill(&["character", id], character, &["desc", "firstMessage", "personality"]);
        for chat in character["chats"].as_array().unwrap() { fill(&["conversation", id, chat["id"].as_str().unwrap()], chat, &["note"]); }
    }
}

/// What a half-stored page brought is no change of the receiving device, and what is still missing is not
/// taken for deleted or empty: after its own edits are sent, both devices hold everything.
#[test]
fn a_receive_released_at_any_row_sends_only_local_edits_and_shortens_nothing() {
    use crate::persistent_store::{asset_alias_orphans::OrphanAliasScope, lww::UnitMutation, receive_batches::kernel_test::Limits, ConversationMutation};
    use crate::server_sync::lww_tests::{put_asset, save};
    let mut arrived = BTreeSet::new();
    for steps in (0..).step_by(3) {
        let mut f = Server::new();
        save(&mut f.a, &["root", "language"], json!("ja"));
        f.publish_a();
        f.receive_b().expect("receive an earlier page");
        // Both edits wait to be sent when the page arrives.
        save(&mut f.b, &["root", "askRemoval"], json!(false));
        save(&mut f.b, &["root", "additionalPrompt"], json!("Before the receive"));

        put_asset(&mut f.a, ASSET_KEY, b"synthetic shared asset");
        let chat = |id: &str| json!({"id": id, "name": id, "note": format!("note of {id}"), "message": [{"role": "user", "data": format!("text of {id}"), "chatId": format!("{id}-message")}]});
        let mut shared = detail();
        shared["chats"] = json!([chat("one"), chat("two"), chat("three")]);
        for field in ["desc", "firstMessage", "personality"] { shared[field] = json!(format!("synthetic {field}")); }
        f.a.commit(&WorkingSetCommit { add_character: Some(shared), ..empty_working_set_commit(f.a.revision().unwrap()) }).unwrap();
        let preset = json!({"id": "style", "name": "Style", "mainPrompt": "Synthetic prompt"});
        f.a.commit(&WorkingSetCommit { replace_presets: Some(vec![preset]), ..empty_working_set_commit(f.a.revision().unwrap()) }).unwrap();
        save(&mut f.a, &["root", "language"], json!("en"));
        f.publish_a();

        let limits = Limits::set(1, 100_000);
        let released = release_after(&mut f, steps);
        drop(limits);
        if !released { break; }
        let waiting = [r#"["root","additionalPrompt"]"#, r#"["root","askRemoval"]"#];
        assert_eq!(outbox(&f.b), waiting, "after {steps} rows only the edits of this device wait to be sent");
        let later = OrphanAliasScope::Cleanup { now_ms: i64::MAX / 2 };
        assert!(f.b.delete_orphaned_asset_aliases(&later).unwrap().is_empty(), "a file whose owner is still missing is kept");

        // An edit of a unit of the page, and the chat list as this device knows it.
        save(&mut f.b, &["root", "language"], json!("ko"));
        fill_defaults(&mut f.b);
        let known = chat_ids(&f.b);
        arrived.insert(known.len());
        if known.contains("one") {
            let typed = ConversationMutation::ReplaceRange { character_id: CHARACTER.into(), conversation_id: "one".into(), start: 1, delete_count: 0,
                messages: vec![json!({"role": "user", "data": "typed in one", "chatId": "added-to-one"})], conversation: None, patch: None, configured_index: None };
            f.b.commit(&WorkingSetCommit { conversations: Some(vec![typed]), ..empty_working_set_commit(f.b.revision().unwrap()) }).unwrap();
        }
        if character(&f.b).is_some() {
            let mut ids = vec!["added".to_owned()];
            ids.extend(known.iter().cloned());
            let add = ConversationMutation::ReplaceRange { character_id: CHARACTER.into(), conversation_id: "added".into(), start: 0, delete_count: 0,
                messages: vec![json!({"role": "user", "data": "typed on B", "chatId": "added-message"})],
                conversation: Some(json!({"id": "added", "name": "added"})), patch: None, configured_index: Some(0) };
            f.b.commit(&WorkingSetCommit { conversations: Some(vec![add]), ..empty_working_set_commit(f.b.revision().unwrap()) }).unwrap();
            let order = ConversationMutation::Reorder { character_id: CHARACTER.into(), conversation_ids: ids };
            f.b.commit(&WorkingSetCommit { conversations: Some(vec![order]), ..empty_working_set_commit(f.b.revision().unwrap()) }).unwrap();
        }
        let sent = outbox(&f.b);
        assert!(sent.contains(&r#"["root","language"]"#.to_owned()));
        assert_eq!(sent.contains(&r#"["messages","char-receive","one"]"#.to_owned()), known.contains("one"));
        assert!(sent.iter().all(|key| waiting.contains(&key.as_str()) || key.contains("language") || key.contains("added") ||
            key == r#"["messages","char-receive","one"]"# || key.starts_with(r#"["order""#)),
            "after {steps} rows: {sent:?}");
        drain_publications(&f.cb, &mut f.b, &[]).expect("publish from B");

        let mut expected: BTreeSet<String> = ["one", "two", "three"].map(str::to_owned).into();
        if sent.iter().any(|key| key.contains("added")) { expected.insert("added".into()); }
        for round in 0..2 {
            receive_available(&f.ca, &mut f.a, &[]).expect("receive on A");
            assert_eq!(chat_ids(&f.a), expected, "A keeps every chat after {steps} rows, round {round}");
            f.receive_b().expect("receive the rest of the page on B");
            assert_eq!(chat_ids(&f.b), expected, "B has every chat after {steps} rows, round {round}");
            drain_publications(&f.cb, &mut f.b, &[]).expect("publish from B again");
            f.publish_a();
        }
        assert_eq!(synced(character(&f.b).unwrap()), synced(character(&f.a).unwrap()), "after {steps} rows");
        assert_eq!(character(&f.a).unwrap()["additionalAssets"], json!([["extra", ASSET_KEY, "png"]]));
        for store in [&f.a, &f.b] {
            let root = store.read_root(None).unwrap().value;
            assert_eq!((&root["language"], &root["askRemoval"], &root["additionalPrompt"]), (&json!("ko"), &json!(false), &json!("Before the receive")));
            assert!(outbox(store).is_empty());
            let library = store.materialize(None).unwrap();
            assert_eq!(library["botPresets"][0]["mainPrompt"], "Synthetic prompt", "after {steps} rows");
            let shared = character(store).unwrap();
            for field in ["desc", "firstMessage", "personality"] { assert_eq!(shared[field], format!("synthetic {field}"), "after {steps} rows"); }
            for chat in shared["chats"].as_array().unwrap() {
                let id = chat["id"].as_str().unwrap();
                let mut texts = vec![if id == "added" { "typed on B".to_owned() } else { format!("text of {id}") }];
                if id == "one" && known.contains(id) { texts.push("typed in one".into()); }
                assert_eq!(chat["message"].as_array().unwrap().iter().map(|message| message["data"].as_str().unwrap()).collect::<Vec<_>>(), texts, "{id} after {steps} rows");
                if id != "added" { assert_eq!(chat["note"], format!("note of {id}"), "after {steps} rows"); }
            }
        }
        assert_clean(&mut f.a, "A");
        assert_clean(&mut f.b, "B");
    }
    assert_eq!(arrived, BTreeSet::from([0, 3]), "the stops cover a missing and a complete character");
}

/// Devices with a server that stops answering when told so. The count is of the requests that it leaves unanswered.
fn silent_on_demand() -> (Server, Arc<AtomicBool>, Arc<AtomicUsize>) {
    let (lost, unanswered) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
    let (now, count) = (lost.clone(), unanswered.clone());
    let server = LocalServerFixture::with_router(move |router| router.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let silent = now.load(AtomicOrdering::Relaxed);
            if silent { count.fetch_add(1, AtomicOrdering::Relaxed); }
            async move {
                if silent { std::future::pending::<()>().await; }
                next.run(request).await
            }
        },
    )));
    (Server::on(server), lost, unanswered)
}

/// One page from A: a new character with a chat, a setting and, with `image`, a file that B does not hold.
fn publish_new_character(f: &mut Server, image: bool) {
    let shared = json!({"chaId": CHARACTER, "type": "character", "name": "New",
        "chats": [{"id": "chat", "name": "Chat", "message": [{"role": "user", "data": "Synthetic text", "chatId": "message"}]}]});
    f.a.commit(&WorkingSetCommit { add_character: Some(shared), ..empty_working_set_commit(f.a.revision().unwrap()) }).unwrap();
    crate::server_sync::lww_tests::save(&mut f.a, &["root", "language"], json!("ko"));
    if image { crate::server_sync::lww_tests::put_asset(&mut f.a, ASSET_KEY, b"synthetic new image"); }
    f.publish_a();
}

fn type_prompt(store: &mut PersistentStore, value: &str) -> crate::persistent_store::StoreResult<()> {
    let mutations = vec![RootMutation::Set { key: "additionalPrompt".into(), value: json!(value) }];
    store.commit(&WorkingSetCommit { root_mutations: Some(mutations), ..empty_working_set_commit(store.revision().unwrap()) }).map(drop)
}

fn image_shown(store: &PersistentStore) -> bool {
    store.read_asset_alias("asset", ASSET_KEY, None).unwrap().is_some()
}

/// Both devices sync until nothing is left and hold the page of A and what was typed on B.
fn assert_synced(f: &mut Server, image: bool, typed: &str, case: &str) {
    drain_publications(&f.cb, &mut f.b, &[]).expect("publish from B");
    f.receive_b().expect("receive the rest on B");
    receive_available(&f.ca, &mut f.a, &[]).expect("receive on A");
    for store in [&f.a, &f.b] {
        let root = store.read_root(None).unwrap().value;
        assert_eq!((&root["language"], &root["additionalPrompt"]), (&json!("ko"), &json!(typed)), "{case}");
        assert_eq!(image_shown(store), image, "{case}");
        assert!(outbox(store).is_empty(), "{case}");
    }
    assert!(character(&f.a).is_some());
    assert_eq!(synced(character(&f.b).unwrap()), synced(character(&f.a).unwrap()), "{case}");
}

/// Runs the open receive to its end without a server and saves an edit right after it.
fn finish_without_server(f: &mut Server, header: &lww::Header, mut state: crate::persistent_store::receive_batches::OperationState, typed: &str)
    -> crate::persistent_store::receive_batches::Capability {
    use crate::persistent_store::receive_batches::*;
    while state.phase != Phase::Sealed { state = step(f, state).expect("no step asks the server"); }
    assert_eq!(state.outcome, Some(Outcome::Processed));
    type_prompt(&mut f.b, typed).expect("an edit is saved as soon as the page is stored");
    let request = deliver(&mut f.b, state);
    f.b.lww_finish_native_receive(header, &request.capability).unwrap();
    assert!(matches!(f.b.retire_native_receive(Some(&f.cb.log.0), &request).unwrap(), RetireResult::Pending), "the server was not told yet");
    request.capability
}

/// Files are fetched after the page that names them, so the server can be gone while the page is stored. Every commit
/// waits for the steps, which therefore ask nothing.
#[test]
fn a_page_with_a_new_image_is_stored_without_the_server_once_it_was_staged() {
    use crate::persistent_store::receive_batches::kernel_test::Limits;
    let (mut f, lost, unanswered) = silent_on_demand();
    publish_new_character(&mut f, true);
    let limits = Limits::set(1, 100_000);
    let (header, state) = stop_after(&mut f, 0);
    lost.store(true, AtomicOrdering::Relaxed);
    let capability = finish_without_server(&mut f, &header, state, "Typed without the server");
    drop(limits);
    assert_eq!(unanswered.load(AtomicOrdering::Relaxed), 0);
    assert!(image_shown(&f.b) && character(&f.b).is_some());

    lost.store(false, AtomicOrdering::Relaxed);
    f.cb.finish_stored_receive(&f.b, &header, Some(&capability)).expect("tell the server later");
    while !f.b.cleanup_native_receive(&capability).unwrap() {}
    assert_synced(&mut f, true, "Typed without the server", "a lost server");
}

/// A clean-up beside the receive can take back what staging left for a file. The file is not shown then, the receive
/// ends, and the next one asks for the file again.
#[test]
fn a_page_whose_file_lost_its_grant_ends_and_arrives_with_the_next_receive() {
    for gone in ["grant", "catalog row"] {
        let mut f = Server::new();
        publish_new_character(&mut f, true);
        let header = stage_next(&mut f);
        match gone {
            "grant" => f.b.asset_residency_release_unused(|| Ok(())).unwrap(),
            _ => assert_eq!(f.b.connection.execute("DELETE FROM asset_objects", []).unwrap(), 1),
        }
        let mut state = begin_page(&mut f, &header);
        let error = loop {
            assert_ne!(state.phase, crate::persistent_store::receive_batches::Phase::Sealed, "{gone}: a file that cannot be had was stored");
            match step(&mut f, state.clone()) {
                Ok(next) => state = next,
                Err(error) => break error,
            }
        };
        assert_eq!((error.code.as_str(), error.retryable), ("receive-needs-custody", true), "{gone}: the next sync tries again");
        assert!(!image_shown(&f.b), "{gone}");
        assert!(matches!(type_prompt(&mut f.b, "refused"), Err(StoreError::CommitBusy)), "{gone}");
        end_receive(&mut f.b, &f.cb.log.0, state);
        type_prompt(&mut f.b, "Typed after the end").unwrap();
        assert_synced(&mut f, true, "Typed after the end", gone);
    }
}

/// The app is closed after any row of a page and starts while the server does not answer. It goes on with what is here
/// or ends the receive, saves at once either way and takes the rest when the server is back.
#[test]
fn a_start_inside_a_page_waits_for_no_server_and_loses_nothing() {
    use crate::persistent_store::receive_batches::{kernel_test::Limits, *};
    for image in [true, false] {
        let mut ended = BTreeSet::new();
        for steps in 0.. {
            let case = format!("image {image}, closed after {steps} rows");
            let (mut f, lost, unanswered) = silent_on_demand();
            publish_new_character(&mut f, image);
            let limits = Limits::set(1, 100_000);
            let (header, state) = stop_after(&mut f, steps);
            drop(limits);
            if state.phase != Phase::Producing { break; }
            lost.store(true, AtomicOrdering::Relaxed);

            let Server { _server, _ra, a, ca, _rb, b, cb } = f;
            let config = cb.client.config();
            drop((b, cb));
            let b = PersistentStore::open(_rb.path()).unwrap();
            let cb = LwwClient::new(_rb.path(), config).unwrap();
            let mut f = Server { _server, _ra, a, ca, _rb, b, cb };
            let state = f.b.read_native_receive_state(&state.capability).unwrap();
            assert!(matches!(type_prompt(&mut f.b, "refused"), Err(StoreError::CommitBusy)), "{case}");
            let staged = f.cb.log.stage_open_receive(&mut f.b, &header, || Ok(()));
            assert_eq!(staged.is_ok(), !image || image_shown(&f.b), "{case}: only a missing file needs the server");
            ended.insert(staged.is_err());
            let finished = match staged {
                Ok(()) => Some(finish_without_server(&mut f, &header, state, &case)),
                Err(error) => {
                    assert_eq!(error.code, "receive-needs-custody");
                    end_receive(&mut f.b, &f.cb.log.0, state);
                    assert!(f.b.generation_blocking_receive().unwrap().is_none(), "{case}: a message can be sent");
                    type_prompt(&mut f.b, &case).unwrap();
                    None
                }
            };
            assert_eq!(unanswered.load(AtomicOrdering::Relaxed), 0, "{case}");

            lost.store(false, AtomicOrdering::Relaxed);
            if let Some(capability) = finished {
                f.cb.finish_stored_receive(&f.b, &header, Some(&capability)).unwrap();
                while !f.b.cleanup_native_receive(&capability).unwrap() {}
            }
            assert_synced(&mut f, image, &case, &case);
        }
        assert_eq!(ended, if image { BTreeSet::from([false, true]) } else { BTreeSet::from([false]) });
    }
}

/// A transport log that cannot be read stops the sync, but not the end of an open receive, which holds back every save.
#[test]
fn an_open_receive_ends_without_its_transport_log() {
    use crate::persistent_store::{commands::{release_receive, retire_receive}, receive_batches::{kernel_test::{self, Limits}, *}};
    use crate::server_sync::{lww_client::OperationLog, lww_tests::save};
    for stop in ["begun", "partly stored", "stored in the library"] {
        let mut f = Server::new();
        f.a.commit(&WorkingSetCommit { add_character: Some(detail()), ..empty_working_set_commit(f.a.revision().unwrap()) }).unwrap();
        f.publish_a();
        let limits = Limits::set(1, 100_000);
        let (_, mut state) = stop_after(&mut f, if stop == "begun" { 0 } else { 2 });
        drop(limits);
        assert_eq!(state.phase, Phase::Producing);
        if stop == "stored in the library" {
            let phases = |store: &PersistentStore, cap: &Capability| (
                read_manifest(&store.connection, Partition::Library, cap).unwrap().unwrap().phase,
                read_manifest(store.device_store().unwrap().connection(), Partition::Device, cap).unwrap().unwrap().phase);
            loop {
                if phases(&f.b, &state.capability) == (Phase::Finalizing, Phase::Finalizing) { kernel_test::hook(7, || {}); }
                let advance = AdvanceRequest { capability: state.capability.clone(), expected_progress_token: state.progress_token.clone(), generating: vec![] };
                match f.cb.advance_stored_receive(&mut f.b, &advance) {
                    Ok(AdvanceResult::Advanced { state: next, .. }) => state = next,
                    Ok(_) => panic!("nothing else writes"),
                    Err(_) => break,
                }
            }
            assert_eq!(phases(&f.b, &state.capability), (Phase::Sealed, Phase::Finalizing));
            state = f.b.read_native_receive_state(&state.capability).unwrap();
        }

        let Server { b: mut store, cb, _rb, .. } = f;
        drop(cb);
        let log = OperationLog::path(store.repository_root());
        for part in ["-wal", "-shm"] { let _ = fs::remove_file(format!("{}{part}", log.display())); }
        fs::write(&log, [b'x'; 8192]).unwrap();
        assert!(OperationLog::open(store.repository_root()).is_err());
        while state.phase != Phase::Sealed {
            let release = ReleaseRequest { capability: state.capability, expected_progress_token: state.progress_token };
            let ReleaseResult::Advanced { state: next, .. } = release_receive(&store, &release).unwrap() else { panic!("nothing else writes") };
            state = next;
        }
        assert_eq!(state.outcome, Some(Outcome::Superseded), "{stop}: the page counts as not received");
        let retire = deliver(&mut store, state);
        assert!(matches!(retire_receive(&store, &retire).unwrap(), RetireResult::Retired), "{stop}");
        while !store.cleanup_native_receive(&retire.capability).unwrap() {}
        save(&mut store, &["root", "language"], json!("ko"));
        assert_eq!(store.read_root(None).unwrap().value["language"], "ko");
    }
}

/// The records of an open receive are damaged, so it can go neither on nor back. It is given up without them:
/// every edit of this device goes out with the next send, and the page arrives again.
#[test]
fn an_open_receive_with_damaged_records_is_given_up_and_loses_no_edit() {
    // A record that begins the history, one that is missing and one that only the validation before the seal reads.
    for damage in [
        ("device_settings", "%:manifest", "UPDATE device_settings SET value='{}' WHERE key LIKE ?1"),
        ("app_kv", "%:manifest", "DELETE FROM app_kv WHERE key LIKE ?1"),
        ("app_kv", "%:effect:%", "UPDATE app_kv SET value=substr(value,1,length(value)-40) WHERE key LIKE ?1"),
    ] {
        let given_up = (1..).map_while(|steps| give_up_damaged_after(steps, damage)).filter(|damaged| *damaged).count();
        assert!(given_up > 1, "{damage:?} {given_up}");
    }
}

/// Damages an open receive after `steps` single rows. False while the record is not there yet, none once the page was complete.
fn give_up_damaged_after(steps: usize, (table, record, change): (&str, &str, &str)) -> Option<bool> {
    use crate::persistent_store::{receive_batches::{kernel_test::Limits, *}, RootMutation};
    use crate::server_sync::lww_tests::save;
    let mut f = Server::new();
    save(&mut f.a, &["root", "language"], json!("en"));
    save(&mut f.a, &["root", "additionalPrompt"], json!("From A"));
    f.a.commit(&WorkingSetCommit { add_character: Some(detail()), ..empty_working_set_commit(f.a.revision().unwrap()) }).unwrap();
    f.publish_a();
    // The page also holds the first of these two units.
    save(&mut f.b, &["root", "language"], json!("ko"));
    save(&mut f.b, &["root", "askRemoval"], json!(false));
    let waiting = [r#"["root","askRemoval"]"#, r#"["root","language"]"#];
    assert_eq!(outbox(&f.b), waiting);

    let limits = Limits::set(1, 100_000);
    let (header, state) = stop_after(&mut f, steps);
    if state.phase != Phase::Producing { return None; }
    let connection = if table == "app_kv" { &f.b.connection } else { f.b.device_store().unwrap().connection() };
    if connection.execute(change, [format!("%{}{record}", state.capability.sequence.0)]).unwrap() == 0 { return Some(false); }
    if record == "%:effect:%" {
        // As after a change beside the receive, what it has stored so far is validated again.
        let tx = connection.unchecked_transaction().unwrap();
        let mut manifest = read_manifest(&tx, Partition::Library, &state.capability).unwrap().unwrap();
        manifest.validated = None;
        write_manifest(&tx, Partition::Library, &manifest).unwrap();
        tx.commit().unwrap();
    }
    let edit = |store: &mut PersistentStore, value: &str| {
        let mutations = vec![RootMutation::Set { key: "additionalPrompt".into(), value: json!(value) }];
        store.commit(&WorkingSetCommit { root_mutations: Some(mutations), ..empty_working_set_commit(store.revision().unwrap()) })
    };
    assert!(edit(&mut f.b, "refused").is_err());
    assert!(!f.b.lww_recover_intents_at_open().unwrap(), "the library still opens");
    let kept = f.b.recover_native_receive().unwrap();
    assert_eq!(kept.iter().map(|entry| (&entry.state.capability, entry.damaged)).collect::<Vec<_>>(),
        [(&state.capability, record == "%:manifest")]);
    let rows = |store: &PersistentStore| -> (i64, i64) { store.device_store().unwrap().connection()
        .query_row("SELECT count(*),total(length(value)) FROM lww_receive_rows", [], |row| Ok((row.get(0)?, row.get::<_, f64>(1)? as i64))).unwrap() };
    let (revision, before) = (f.b.revision().unwrap(), rows(&f.b));

    let mut release = ReleaseRequest { capability: state.capability.clone(), expected_progress_token: kept[0].state.progress_token.clone() };
    while let ReleaseResult::Advanced { state, .. } = f.b.release_native_receive(Some(&f.cb.log.0), &release).unwrap() {
        assert_ne!(state.phase, Phase::Sealed, "{table} {record} {steps}");
        assert_ne!(state.progress_token, release.expected_progress_token);
        release.expected_progress_token = state.progress_token;
    }
    assert!(f.b.recover_native_receive().unwrap().is_empty());
    assert_eq!((f.b.revision().unwrap(), rows(&f.b)), (revision, before), "nothing stored is changed");
    assert!(f.b.release_native_receive(Some(&f.cb.log.0), &release).is_err(), "a history is given up once");
    assert!(f.cb.finish_stored_receive(&f.b, &header, None).is_err(), "the server is not told that the page arrived");
    assert_eq!(outbox(&f.b), waiting, "the edits still wait to be sent");
    drop(limits);

    edit(&mut f.b, "Typed after the loss").unwrap();
    drain_publications(&f.cb, &mut f.b, &[]).expect("publish from B");
    assert!(outbox(&f.b).is_empty());
    for _ in 0..2 {
        f.receive_b().expect("receive the page again on B");
        receive_available(&f.ca, &mut f.a, &[]).expect("receive on A");
    }
    for store in [&f.a, &f.b] {
        let root = store.read_root(None).unwrap().value;
        assert_eq!((&root["language"], &root["askRemoval"], &root["additionalPrompt"]), (&json!("ko"), &json!(false), &json!("Typed after the loss")));
    }
    assert_eq!(synced(character(&f.b).unwrap()), synced(character(&f.a).unwrap()));
    Some(true)
}

/// The records of a closed receive are damaged. The page reads the library before it can give the receive up, so the
/// library opens and can be read although it refuses every commit until then.
#[test]
fn a_library_with_a_damaged_closed_receive_opens_and_saves_once_it_is_given_up() {
    use crate::persistent_store::{commands::*, receive_batches::*, RootMutation};
    use tauri::Manager;
    for closed in [Phase::Sealed, Phase::Delivered, Phase::Settled] {
        let mut f = Server::new();
        crate::server_sync::lww_tests::save(&mut f.a, &["root", "language"], json!("ko"));
        f.publish_a();
        let (header, mut state) = stop_after(&mut f, usize::MAX);
        while state.phase != Phase::Sealed {
            let advance = AdvanceRequest { capability: state.capability, expected_progress_token: state.progress_token, generating: vec![] };
            let AdvanceResult::Advanced { state: next, .. } = f.cb.advance_stored_receive(&mut f.b, &advance).unwrap() else { panic!("nothing else writes") };
            state = next;
        }
        let capability = state.capability.clone();
        if closed != Phase::Sealed {
            let retire = deliver(&mut f.b, state);
            if closed == Phase::Settled {
                f.b.lww_finish_native_receive(&header, &capability).unwrap();
                f.cb.finish_stored_receive(&f.b, &header, Some(&capability)).unwrap();
                assert!(matches!(f.b.retire_native_receive(Some(&f.cb.log.0), &retire).unwrap(), RetireResult::Retired));
            }
        }
        assert_eq!(f.b.recover_native_receive().unwrap()[0].state.phase, closed);
        assert_eq!(f.b.connection.execute("DELETE FROM app_kv WHERE key LIKE ?1", [format!("%{}%:manifest", capability.sequence.0)]).unwrap(), 1);
        let Server { b, cb, _rb, .. } = f;
        drop((b, cb));

        let app = crate::test_app::mock_app();
        app.manage(PersistentStoreState::default());
        open_renderer_persistent_store(&app.state::<PersistentStoreState>(), _rb.path()).unwrap();
        let language = || {
            let revision = pds_read_revision(app.state()).unwrap();
            let lease = pds_acquire_revision(app.state(), Some(revision), None).unwrap_or_else(|error| panic!("{closed:?}: {error:?}")).lease;
            let root = with_store(app.state(), |store| store.read_root(Some(&lease))).unwrap().value;
            pds_release_revision(app.state(), lease).unwrap();
            root["language"].clone()
        };
        let edit = |value: &str| pds_commit(app.state(), WorkingSetCommit {
            root_mutations: Some(vec![RootMutation::Set { key: "language".into(), value: json!(value) }]),
            ..empty_working_set_commit(pds_read_revision(app.state()).unwrap())
        }, Vec::new());
        assert_eq!(language(), "ko");
        assert!(edit("refused").is_err(), "{closed:?}");
        let kept = pds_native_receive_recover(app.state()).unwrap();
        assert_eq!(kept.iter().map(|entry| (&entry.state.capability, entry.damaged)).collect::<Vec<_>>(), [(&capability, true)]);
        let release = ReleaseRequest { capability, expected_progress_token: kept[0].state.progress_token.clone() };
        assert!(matches!(pds_native_receive_release(app.state(), release).unwrap(), ReleaseResult::Abandoned), "{closed:?}");
        assert!(pds_native_receive_recover(app.state()).unwrap().is_empty());
        edit("en").unwrap();
        assert_eq!(language(), "en");
    }
}

/// The list of what a complete receive changed is damaged. The receive is finished without it and does not stay in the way.
#[test]
fn a_complete_receive_with_a_damaged_list_of_changes_is_finished() {
    use crate::persistent_store::receive_batches::*;
    use crate::server_sync::lww_tests::save;
    for damage in ["UPDATE app_kv SET value=substr(value,1,length(value)-40) WHERE key LIKE ?1", "DELETE FROM app_kv WHERE key LIKE ?1"] {
        let mut f = Server::new();
        save(&mut f.a, &["root", "language"], json!("ko"));
        f.publish_a();
        let (header, mut state) = stop_after(&mut f, usize::MAX);
        while state.phase != Phase::Sealed {
            let advance = AdvanceRequest { capability: state.capability, expected_progress_token: state.progress_token, generating: vec![] };
            let AdvanceResult::Advanced { state: next, .. } = f.cb.advance_stored_receive(&mut f.b, &advance).unwrap() else { panic!("nothing else writes") };
            state = next;
        }
        assert!(f.b.connection.execute(damage, [format!("%{}%:effect:%", state.capability.sequence.0)]).unwrap() > 0);

        let retire = deliver(&mut f.b, state);
        f.b.lww_finish_native_receive(&header, &retire.capability).unwrap();
        f.cb.finish_stored_receive(&f.b, &header, Some(&retire.capability)).unwrap();
        assert!(matches!(f.b.retire_native_receive(Some(&f.cb.log.0), &retire).unwrap(), RetireResult::Retired));
        while !f.b.cleanup_native_receive(&retire.capability).unwrap() {}
        assert!(f.b.recover_native_receive().unwrap().is_empty());

        save(&mut f.b, &["root", "askRemoval"], json!(false));
        save(&mut f.a, &["root", "additionalPrompt"], json!("From A"));
        f.publish_a();
        f.receive_b().expect("receive the next page");
        let root = f.b.read_root(None).unwrap().value;
        assert_eq!((&root["language"], &root["askRemoval"], &root["additionalPrompt"]), (&json!("ko"), &json!(false), &json!("From A")));
    }
}

// ---- Review: throwaway ----

fn review_drain(store: &mut PersistentStore) {
    use crate::persistent_store::receive_batches::*;
    let source = Source::Drain { binding_authority: store.lww_binding_authority().unwrap() };
    let request = BeginRequest { candidate: store.prepare_native_receive(&source).unwrap(), source, native_baseline: None };
    let BeginResult::Admitted { mut state } = store.begin_local_native_receive(&request).unwrap() else { panic!("a fresh drain") };
    while state.phase != Phase::Sealed {
        let advance = AdvanceRequest { capability: state.capability, expected_progress_token: state.progress_token, generating: vec![] };
        let AdvanceResult::Advanced { state: next, .. } = store.advance_local_native_receive(&advance).unwrap() else { panic!("nothing else writes") };
        state = next;
    }
    assert_eq!(state.outcome, Some(Outcome::Processed));
    let retire = deliver(store, state);
    assert!(matches!(store.retire_native_receive(None, &retire).unwrap(), RetireResult::Retired));
    while !store.cleanup_native_receive(&retire.capability).unwrap() {}
}

fn review_texts(store: &PersistentStore) -> Vec<String> {
    let library = store.materialize(None).unwrap();
    let known = library["characters"].as_array().unwrap().iter().find(|value| value["chaId"] == "known").unwrap().clone();
    known["chats"][0]["message"].as_array().unwrap().iter().map(|message| message["data"].as_str().unwrap().to_owned()).collect()
}

fn review_append(store: &mut PersistentStore, start: i64, text: &str) {
    use crate::persistent_store::ConversationMutation;
    let edit = ConversationMutation::ReplaceRange { character_id: "known".into(), conversation_id: "old".into(), start, delete_count: 0,
        messages: vec![json!({"role": "user", "data": text, "chatId": text})], conversation: None, patch: None, configured_index: None };
    store.commit(&WorkingSetCommit { conversations: Some(vec![edit]), ..empty_working_set_commit(store.revision().unwrap()) }).unwrap();
}

fn review_reopen(f: Server) -> Server {
    let Server { _server, _ra, a, ca, _rb, b, cb } = f;
    let config = cb.client.config();
    drop((b, cb));
    let b = PersistentStore::open(_rb.path()).unwrap();
    let cb = LwwClient::new(_rb.path(), config).unwrap();
    Server { _server, _ra, a, ca, _rb, b, cb }
}

fn review_characters(store: &PersistentStore) -> Vec<Value> {
    let mut all: Vec<Value> = store.materialize(None).unwrap()["characters"].as_array().unwrap().iter().cloned().map(synced).collect();
    all.sort_by_key(|value| value["chaId"].as_str().unwrap().to_owned());
    all
}

/// An earlier page left the messages of a chat waiting. The app is closed inside the next page and starts without a
/// server: the open page ends or finishes, the drain shows the waiting messages, the person writes below them.
#[test]
fn review_waiting_messages_survive_a_start_inside_the_next_page() {
    use crate::persistent_store::receive_batches::{kernel_test::Limits, *};
    let mut ended = BTreeSet::new();
    for steps in 0.. {
        let case = format!("closed after {steps} rows");
        let (mut f, lost, unanswered) = silent_on_demand();
        let known = json!({"chaId": "known", "type": "character", "name": "Known",
            "chats": [{"id": "old", "name": "Old", "message": [{"role": "user", "data": "First", "chatId": "First"}]}]});
        f.a.commit(&WorkingSetCommit { add_character: Some(known), ..empty_working_set_commit(f.a.revision().unwrap()) }).unwrap();
        f.publish_a();
        f.receive_b().unwrap();
        review_append(&mut f.a, 1, "From A");
        f.publish_a();
        let generating = [lww::MessageLocator { character_id: "known".into(), conversation_id: "old".into(), start: None }];
        let page = header(&f.b);
        let received = f.cb.receive_native_complete(&mut f.b, &page, &generating).unwrap();
        assert!(!received.result.deferred_keys.is_empty(), "the messages wait");
        assert_eq!(review_texts(&f.b), ["First"], "{case}");

        publish_new_character(&mut f, true);
        let limits = Limits::set(1, 100_000);
        let (header, state) = stop_after(&mut f, steps);
        drop(limits);
        if state.phase != Phase::Producing { eprintln!("REVIEW waiting: {steps} stops"); break; }
        lost.store(true, AtomicOrdering::Relaxed);
        let mut f = review_reopen(f);
        let state = f.b.read_native_receive_state(&state.capability).unwrap();
        let before = received_rows(&f.b);
        let finished = match f.cb.log.stage_open_receive(&mut f.b, &header, || Ok(())) {
            Ok(()) => { ended.insert(false); Some(finish_without_server(&mut f, &header, state, &case)) }
            Err(_) => {
                ended.insert(true);
                end_receive(&mut f.b, &f.cb.log.0, state);
                let shown = image_shown(&f.b);
                review_drain(&mut f.b);
                assert_eq!(image_shown(&f.b), shown, "{case}: a drain shows no file that only the page may ask for");
                type_prompt(&mut f.b, &case).unwrap();
                None
            }
        };
        assert_eq!(review_texts(&f.b), ["First", "From A"], "{case}: shown before the person can write, rows before {before}");
        review_append(&mut f.b, 2, "From B");
        assert_eq!(unanswered.load(AtomicOrdering::Relaxed), 0, "{case}");
        lost.store(false, AtomicOrdering::Relaxed);
        if let Some(capability) = finished {
            f.cb.finish_stored_receive(&f.b, &header, Some(&capability)).unwrap();
            while !f.b.cleanup_native_receive(&capability).unwrap() {}
        }
        assert_synced(&mut f, true, &case, &case);
        assert_eq!(review_texts(&f.a), ["First", "From A", "From B"], "{case}");
        assert_eq!(review_characters(&f.a), review_characters(&f.b), "{case}");
        assert_eq!(received_rows(&f.b), 0, "{case}: nothing waits for ever");
    }
    assert_eq!(ended, BTreeSet::from([false, true]));
}

fn received_rows(store: &PersistentStore) -> i64 {
    store.connection.query_row("SELECT count(*) FROM lww_receive_rows WHERE status<>'done'", [], |row| row.get(0)).unwrap()
}

/// Two devices at once: B edits what the ended page brought or would bring, A goes on or deletes the character.
#[test]
fn review_newer_edits_beside_an_ended_page_win_on_both_devices() {
    use crate::persistent_store::receive_batches::{kernel_test::Limits, *};
    for delete in [false, true] {
        let (mut stops, mut edited) = (0, 0);
        for steps in 0.. {
            let case = format!("delete {delete}, closed after {steps} rows");
            let (mut f, lost, _) = silent_on_demand();
            publish_new_character(&mut f, true);
            let limits = Limits::set(1, 100_000);
            let (header, state) = stop_after(&mut f, steps);
            drop(limits);
            if state.phase != Phase::Producing { break; }
            stops += 1;
            lost.store(true, AtomicOrdering::Relaxed);
            let mut f = review_reopen(f);
            let state = f.b.read_native_receive_state(&state.capability).unwrap();
            let finished = match f.cb.log.stage_open_receive(&mut f.b, &header, || Ok(())) {
                Ok(()) => Some(finish_without_server(&mut f, &header, state, &case)),
                Err(_) => { end_receive(&mut f.b, &f.cb.log.0, state); review_drain(&mut f.b); type_prompt(&mut f.b, &case).unwrap(); None }
            };
            crate::server_sync::lww_tests::save(&mut f.b, &["root", "language"], json!("en"));
            let here = character(&f.b).is_some();
            if here { edited += 1; crate::server_sync::lww_tests::save(&mut f.b, &["character", CHARACTER, "name"], json!("Renamed on B")); }
            lost.store(false, AtomicOrdering::Relaxed);
            if delete {
                f.a.commit(&WorkingSetCommit { delete_character_ids: Some(vec![CHARACTER.into()]), ..empty_working_set_commit(f.a.revision().unwrap()) }).unwrap();
            } else {
                crate::server_sync::lww_tests::save(&mut f.a, &["character", CHARACTER, "desc"], json!("Later on A"));
            }
            f.publish_a();
            if let Some(capability) = finished {
                f.cb.finish_stored_receive(&f.b, &header, Some(&capability)).unwrap();
                while !f.b.cleanup_native_receive(&capability).unwrap() {}
            }
            for _ in 0..2 {
                f.receive_b().expect("receive on B");
                drain_publications(&f.cb, &mut f.b, &[]).expect("publish from B");
                receive_available(&f.ca, &mut f.a, &[]).expect("receive on A");
                f.publish_a();
            }
            for store in [&f.a, &f.b] {
                let root = store.read_root(None).unwrap().value;
                assert_eq!((&root["language"], &root["additionalPrompt"]), (&json!("en"), &json!(case)), "{case}");
                assert!(outbox(store).is_empty(), "{case}");
                assert!(image_shown(store), "{case}");
                assert_eq!(received_rows(store), 0, "{case}");
            }
            assert_eq!(review_characters(&f.a), review_characters(&f.b), "{case}");
            match (delete, character(&f.a)) {
                (false, Some(value)) => assert_eq!((&value["name"], &value["desc"]),
                    (&json!(if here { "Renamed on B" } else { "New" }), &json!("Later on A")), "{case}"),
                (false, None) => panic!("{case}: the character is gone"),
                (true, value) => assert!(value.is_none(), "{case}: deleted"),
            }
        }
        eprintln!("REVIEW devices: delete {delete}, {stops} stops, {edited} with an edit of the new character");
    }
}

/// The server loses the file after staging. What is stored, what a download says, and whether it heals.
#[test]
fn review_a_file_lost_after_staging() {
    use crate::persistent_store::receive_batches::*;
    use crate::server_sync::residency::HydrationSession;
    let mut f = Server::new();
    // The server keeps small bodies in its database.
    crate::server_sync::lww_tests::put_asset(&mut f.a, ASSET_KEY, &vec![42; 128 * 1024]);
    publish_new_character(&mut f, false);
    let header = stage_next(&mut f);
    let hash = f.a.read_asset_alias("asset", ASSET_KEY, None).unwrap().unwrap().value.object_hash.unwrap();
    let remote = f._server.root().join("objects").join(&hash[..2]).join(&hash);
    let bytes = std::fs::read(&remote).unwrap();
    std::fs::remove_file(&remote).unwrap();
    let state = begin_page(&mut f, &header);
    let capability = finish_without_server(&mut f, &header, state, "typed");
    f.cb.finish_stored_receive(&f.b, &header, Some(&capability)).expect("the page is acknowledged");
    while !f.b.cleanup_native_receive(&capability).unwrap() {}
    assert!(image_shown(&f.b));
    let fetch = |store: &PersistentStore| HydrationSession::new(store.repository_root(), None).unwrap()
        .hydrate_many(std::slice::from_ref(&hash), &|| Ok(())).map_err(|error| (error.code, error.status, error.retryable));
    let started = std::time::Instant::now();
    eprintln!("REVIEW lost file: first download {:?} after {:?}", fetch(&f.b), started.elapsed());
    crate::server_sync::lww_tests::save(&mut f.a, &["root", "language"], json!("ja"));
    f.publish_a();
    f.receive_b().expect("later pages still arrive");
    assert_eq!(f.b.read_root(None).unwrap().value["language"], "ja");
    std::fs::write(&remote, bytes).unwrap();
    let healed = fetch(&f.b);
    eprintln!("REVIEW lost file: with the file back {healed:?}, local {}", is_local(&f.b, &hash));
    assert_eq!(healed, Ok(vec![]));
    assert!(is_local(&f.b, &hash));
}
