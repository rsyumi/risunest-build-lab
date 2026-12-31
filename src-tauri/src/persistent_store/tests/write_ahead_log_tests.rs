use super::*;

/// Native jobs read through stores of their own while the renderer's store
/// commits. The log must fold back afterwards whichever form names the root.
#[test]
fn concurrent_job_store_reads_leave_the_log_foldable() {
    let directory = tempfile::tempdir().unwrap();
    let canonical = fs::canonicalize(directory.path()).unwrap();
    for root in [directory.path().join("plain"), canonical.join("canonical")] {
        fs::create_dir_all(&root).unwrap();
        let mut store = PersistentStore::open(&root).unwrap();
        let readers = (0..4)
            .map(|_| store.open_native_job_store().unwrap())
            .collect::<Vec<_>>();
        let readers = thread::scope(|scope| {
            let running = readers
                .into_iter()
                .map(|reader| {
                    scope.spawn(move || {
                        for _ in 0..300 {
                            reader.read_root(None).unwrap();
                        }
                        reader
                    })
                })
                .collect::<Vec<_>>();
            for index in 0..60 {
                let commit: WorkingSetCommit = serde_json::from_value(json!({
                    "expectedRevision": store.revision().unwrap(),
                    "rootMutations": [
                        { "type": "set", "key": "username", "value": format!("writer-{index}") }
                    ]
                }))
                .unwrap();
                store.commit(&commit).unwrap();
            }
            running
                .into_iter()
                .map(|reader| reader.join().unwrap())
                .collect::<Vec<_>>()
        });
        let (busy, log, checkpointed): (i64, i64, i64) = store
            .connection
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        assert_eq!(
            busy,
            0,
            "{}: log={log} checkpointed={checkpointed}",
            root.display()
        );
        drop(readers);
    }
}

/// A lock of SQLite arrives as an error of its own. Code that compares with `CommitBusy` takes it for a failed store and
/// gives up what it should keep or repeat, so it asks `StoreError::is_busy`, which knows both.
#[test]
fn product_code_asks_is_busy_instead_of_comparing_with_commit_busy() {
    fn scan(root: &Path, directory: &Path, found: &mut Vec<String>) {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            if name.contains("tests") { continue; }
            if path.is_dir() { scan(root, &path, found); continue; }
            if !name.ends_with(".rs") { continue; }
            for line in fs::read_to_string(&path).unwrap().lines().filter(|line| !line.contains("assert")) {
                let Some((before, after)) = line.split_once("CommitBusy") else { continue };
                let after = after.trim_start_matches([')', ' ']);
                let mut depth = 1;
                let compared = before.rsplit_once("matches!(").is_some_and(|(_, inside)| inside.chars().all(|next| {
                    depth += match next { '(' => 1, ')' => -1, _ => 0 };
                    depth > 0
                }));
                if compared || before.trim_start().starts_with('|') || ["=>", "|", "if ", "= "].iter().any(|next| after.starts_with(next)) {
                    found.push(name.clone());
                }
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = Vec::new();
    scan(&root, &root, &mut found);
    found.sort();
    assert_eq!(found, [
        // These only name the error.
        "generation_diagnostics.rs", "native_file_jobs/error.rs",
        "persistent_store/mod.rs", "persistent_store/mod.rs", "persistent_store/mod.rs", "persistent_store/mod.rs",
        // Opening a connection only reads, so no lock of a writer reaches these two.
        "server_sync/commands.rs", "server_sync/commands.rs",
        // The sync repeats a lock under its own code.
        "server_sync/mod.rs",
    ], "ask StoreError::is_busy instead");
}

mod later_checkpoint_tests {
    use super::*;
    use crate::persistent_store::{later_checkpoint::{LaterCheckpoint, Pace}, StoreResult};
    use std::{sync::{mpsc, Barrier}, time::Instant};

    const NEVER: Duration = Duration::from_secs(3600);
    const SOON: Pace = Pace { pause: Duration::ZERO, longest: NEVER, again: Duration::from_millis(1) };

    /// A store as the app holds it. Checkpoints are admitted while the flag is set.
    fn open_later(root: &Path, pace: Pace) -> (PersistentStore, Arc<LaterCheckpoint>, Arc<AtomicBool>) {
        let mut store = PersistentStore::open(root).unwrap();
        // Only the checkpoints under test touch the log.
        store.connection.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        let admitted = Arc::new(AtomicBool::new(true));
        let gate = Arc::clone(&admitted);
        store.run_checkpoints_later(Box::new(move || gate.load(AtomicOrdering::SeqCst).then(|| Box::new(()) as _)), pace);
        let later = Arc::clone(store.active_readers.later_checkpoint.get().unwrap());
        (store, later, admitted)
    }

    fn write(store: &PersistentStore, value: &str) {
        store.connection.execute("INSERT OR REPLACE INTO app_kv VALUES('synthetic',?1)", [value]).unwrap();
    }

    fn release_one(store: &mut PersistentStore) -> StoreResult<()> {
        let lease = store.acquire_revision(store.revision()?)?;
        store.release_revision(&lease.lease)
    }

    /// The value in the library file alone, as left when its log is lost.
    fn folded(root: &Path, later: &LaterCheckpoint) -> Option<String> {
        use rusqlite::OptionalExtension;
        let copy = tempfile::tempdir().unwrap();
        let path = copy.path().join("library.sqlite");
        let between_checkpoints = later.under_way();
        fs::copy(root.join("persistent/persistent.sqlite"), &path).unwrap();
        drop(between_checkpoints);
        Connection::open(path).unwrap()
            .query_row("SELECT value FROM app_kv WHERE key='synthetic'", [], |row| row.get(0)).optional().unwrap()
    }

    fn log_bytes(root: &Path) -> u64 { fs::metadata(root.join("persistent/persistent.sqlite-wal")).unwrap().len() }

    #[test]
    fn releases_at_once_answer_before_the_checkpoint_that_serves_them() {
        let directory = tempfile::tempdir().unwrap();
        let (store, later, admitted) = open_later(directory.path(), SOON);
        admitted.store(false, AtomicOrdering::SeqCst);
        write(&store, "first");
        let together = Barrier::new(2);
        thread::scope(|scope| for _ in 0..2 {
            let mut job = store.open_native_job_store().unwrap();
            let together = &together;
            scope.spawn(move || {
                let lease = job.acquire_revision(job.revision().unwrap()).unwrap();
                together.wait();
                job.release_revision(&lease.lease).unwrap();
            });
        });
        later.put_off_again();
        write(&store, "second");
        assert_eq!(folded(directory.path(), &later), None, "a release ran the checkpoint itself");

        // Maintenance is over, and no further release follows. A commit under way does not hold the checkpoint up.
        store.connection.execute_batch("BEGIN IMMEDIATE").unwrap();
        admitted.store(true, AtomicOrdering::SeqCst);
        later.settled();
        store.connection.execute_batch("COMMIT").unwrap();
        assert_eq!(folded(directory.path(), &later).as_deref(), Some("second"));
    }

    #[test]
    fn the_log_starts_again_after_each_later_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        // Releases without a pause between them put it off no longer than this.
        let (mut store, later, _) = open_later(directory.path(), Pace { pause: NEVER, longest: Duration::from_millis(1), again: NEVER });
        let mut first = 0;
        for round in 0..6 {
            write(&store, &round.to_string().repeat(400_000));
            release_one(&mut store).unwrap();
            later.settled();
            if round == 0 { first = log_bytes(directory.path()); }
        }
        assert!(log_bytes(directory.path()) < 2 * first, "{} after {first}", log_bytes(directory.path()));
    }

    #[test]
    fn a_checkpoint_that_a_reader_cut_short_ends_without_another_release() {
        let directory = tempfile::tempdir().unwrap();
        let (mut store, later, _) = open_later(directory.path(), SOON);
        let reader = crate::sqlite_open::open(&store.database_path).unwrap();
        reader.execute_batch("BEGIN; SELECT count(*) FROM app_kv;").unwrap();
        write(&store, "stored");
        release_one(&mut store).unwrap();
        later.put_off_again();
        assert_eq!(folded(directory.path(), &later), None);
        reader.execute_batch("ROLLBACK").unwrap();
        later.settled();
        assert_eq!(folded(directory.path(), &later).as_deref(), Some("stored"));
    }

    #[test]
    fn hide_and_exit_fold_the_log_themselves_and_leave_nothing_to_run() {
        let directory = tempfile::tempdir().unwrap();
        let (mut store, later, _) = open_later(directory.path(), Pace { pause: NEVER, longest: NEVER, again: NEVER });
        write(&store, "stored");
        release_one(&mut store).unwrap();
        assert_eq!(folded(directory.path(), &later), None);

        store.checkpoint_or_passive(CheckpointMode::Truncate).unwrap();
        assert_eq!(folded(directory.path(), &later).as_deref(), Some("stored"));
        assert_eq!(log_bytes(directory.path()), 0);
        later.settled();
    }

    #[test]
    fn hide_and_exit_wait_for_a_later_checkpoint_under_way() {
        let directory = tempfile::tempdir().unwrap();
        let (mut store, later, _) = open_later(directory.path(), SOON);
        write(&store, "stored");
        let (begun, under_way) = mpsc::channel();
        let (go_on, waiting) = mpsc::channel::<()>();
        later.during_next(move || { let _ = begun.send(()); let _ = waiting.recv(); });
        release_one(&mut store).unwrap();
        under_way.recv_timeout(Duration::from_secs(30)).unwrap();
        let _store = thread::scope(|scope| {
            let hiding = scope.spawn(move || { store.checkpoint_or_passive(CheckpointMode::Truncate).unwrap(); store });
            // Dropped before the store when nobody waited, because closing the store waits for this run.
            let go_on = go_on;
            later.waited_for();
            drop(go_on);
            hiding.join().unwrap()
        });
        assert_eq!(folded(directory.path(), &later).as_deref(), Some("stored"));
        assert_eq!(log_bytes(directory.path()), 0);
        later.settled();
    }

    #[test]
    fn a_release_after_a_checkpoint_that_was_put_off_begins_a_new_pause() {
        let directory = tempfile::tempdir().unwrap();
        let (mut store, later, admitted) = open_later(directory.path(), Pace { pause: 2 * NEVER, longest: NEVER, again: NEVER });
        later.by_hand();
        let reader = crate::sqlite_open::open(&store.database_path).unwrap();
        for cut_short in [false, true] {
            if cut_short { reader.execute_batch("BEGIN; SELECT count(*) FROM app_kv;").unwrap(); }
            admitted.store(cut_short, AtomicOrdering::SeqCst);
            write(&store, "first");
            release_one(&mut store).unwrap();
            later.run_by_hand();
            assert!(later.is_noted(), "cut short: {cut_short}");
            write(&store, "second");
            let before = Instant::now();
            release_one(&mut store).unwrap();
            assert!(later.due().unwrap() >= before + NEVER, "cut short: {cut_short}");
            later.replaced_by(|| ());
        }
    }

    #[test]
    fn a_closed_store_ends_its_later_checkpoints() {
        let directory = tempfile::tempdir().unwrap();
        let (mut store, later, admitted) = open_later(directory.path(), SOON);
        admitted.store(false, AtomicOrdering::SeqCst);
        release_one(&mut store).unwrap();
        later.put_off_again();
        let readers = Arc::clone(&store.active_readers);
        let database = store.database_path.clone();
        drop(store);
        later.settled();
        // A reader that outlives the store, as an export does, opens the library no more.
        admitted.store(true, AtomicOrdering::SeqCst);
        fs::write(&database, b"a restored library").unwrap();
        crate::persistent_store::checkpoint_after_detached_release(&database, &readers).unwrap();
        assert!(!later.is_noted());
        later.settled();
        fs::rename(&database, database.with_extension("replaced")).unwrap();
    }
}
