use super::*;
use crate::{persistent_store::{commands::PersistentStoreState, CheckpointMode, DATABASE_FILE}, sqlite_open::OPENED};
use std::{path::PathBuf, sync::{atomic::{AtomicUsize, Ordering}, Barrier}};
use tempfile::TempDir;

fn library() -> (TempDir, PersistentStore) {
    let directory = tempfile::tempdir().unwrap();
    let mut store = PersistentStore::open(directory.path()).unwrap();
    store.keep_connections();
    (directory, store)
}

/// The idle job stores and readers.
fn idle(registry: &ActiveReaderRegistry) -> (usize, usize) {
    let idle = registry.kept.lock();
    (idle.stores.len(), idle.readers.len())
}

fn lease(store: &PersistentStore) -> snapshot::RevisionReadLease {
    snapshot::acquire_revision(&store.database_path, None, Arc::clone(&store.active_readers)).unwrap().1
}

/// Runs `work` and counts the databases that it opens on this thread.
fn opens<T>(work: impl FnOnce() -> T) -> (T, usize) {
    let before = OPENED.get();
    let result = work();
    (result, OPENED.get() - before)
}

fn put(db: &Connection, key: &str) { db.execute("INSERT INTO app_kv VALUES (?1, '1')", [key]).unwrap(); }

fn has(db: &Connection, key: &str) -> bool {
    db.query_row("SELECT EXISTS(SELECT 1 FROM app_kv WHERE key = ?1)", [key], |row| row.get(0)).unwrap()
}

/// SQLite removes the log and its index with the last connection of a database, after it has written them back.
fn assert_closed(root: &Path) {
    let persistent = root.join("persistent");
    let left = std::fs::read_dir(&persistent).unwrap().map(|entry| entry.unwrap().path())
        .filter(|path| ["-wal", "-shm"].iter().any(|end| path.to_string_lossy().ends_with(end))).collect::<Vec<PathBuf>>();
    assert_eq!(left, Vec::<PathBuf>::new());
    // Windows refuses this while any file below is open.
    std::fs::rename(&persistent, root.join("moved")).unwrap();
    std::fs::rename(root.join("moved"), &persistent).unwrap();
}

#[test]
fn stores_and_readers_that_follow_each_other_open_the_library_once() {
    let (_directory, store) = library();
    let first = store.job_store().unwrap();
    put(&first.connection, "first");
    let instance = first.instance().to_owned();
    drop(first);
    drop(lease(&store));
    assert_eq!(idle(&store.active_readers), (1, 1));

    let (second, opened) = opens(|| store.job_store().unwrap());
    assert_eq!(opened, 0);
    assert_ne!(second.instance(), instance);
    put(&second.connection, "second");
    let (reader, opened) = opens(|| lease(&store));
    assert_eq!(opened, 0);
    // The reader shows the library as it was at its own beginning.
    put(&second.connection, "third");
    assert_eq!(["first", "second", "third"].map(|key| has(&reader.connection, key)), [true, true, false]);

    drop(reader);
    assert_eq!(idle(&store.active_readers), (0, 1));
    store.connection.busy_timeout(std::time::Duration::ZERO).unwrap();
    snapshot::checkpoint(&store.connection, CheckpointMode::Truncate).expect("an idle reader holds no revision");
}

#[test]
fn several_sends_at_once_each_get_a_store_and_the_surplus_closes() {
    let (_directory, store) = library();
    let store = Mutex::new(store);
    for _ in 0..3 {
        let all = Barrier::new(IDLE_READERS + 1);
        std::thread::scope(|scope| for index in 0..=IDLE_READERS {
            let (store, all) = (&store, &all);
            scope.spawn(move || {
                let (job, reader) = { let store = store.lock().unwrap(); (store.job_store().unwrap(), lease(&store)) };
                all.wait();
                job.connection.execute("INSERT OR REPLACE INTO app_kv VALUES (?1, '1')", [format!("chat-{index}")]).unwrap();
                drop(reader);
                drop(job);
            });
        });
        assert_eq!(idle(&store.lock().unwrap().active_readers), (IDLE_STORES, IDLE_READERS));
    }
}

#[test]
fn a_connection_that_its_user_changed_is_not_kept() {
    let (directory, store) = library();
    let other = directory.path().join("other.sqlite").to_string_lossy().into_owned();
    let mut changes: Vec<(String, Box<dyn Fn(&Connection)>)> = [
        "BEGIN", "CREATE TEMP TABLE mine(value)", "CREATE TEMP VIEW mine AS SELECT 1", "PRAGMA cache_size=-64", "PRAGMA cache_spill=OFF",
        "PRAGMA journal_size_limit=0", "PRAGMA locking_mode=EXCLUSIVE", "PRAGMA mmap_size=65536", "PRAGMA synchronous=OFF", "PRAGMA temp_store=FILE", "PRAGMA wal_autocheckpoint=0",
    ].map(|sql| (sql.to_owned(), Box::new(move |db: &Connection| db.execute_batch(sql).unwrap()) as Box<dyn Fn(&Connection)>)).into();
    for name in ["foreign_keys", "ignore_check_constraints", "query_only", "recursive_triggers", "trusted_schema", "writable_schema"] {
        changes.push((name.into(), Box::new(move |db| db.pragma_update(None, name, pragma::<i64>(db, name).unwrap() == 0).unwrap())));
    }
    changes.push(("attached".into(), Box::new(move |db| { db.execute("ATTACH DATABASE ?1 AS other", [&other]).unwrap(); })));
    changes.push(("busy timeout".into(), Box::new(|db| db.busy_timeout(std::time::Duration::from_millis(7)).unwrap())));
    changes.push(("busy handler".into(), Box::new(|db| db.busy_handler(Some(|_| false)).unwrap())));
    changes.push(("log hook".into(), Box::new(|db| db.wal_hook(Some(|_, _| Ok(()))))));
    for (name, change) in &changes {
        for which in [LIBRARY, DEVICE] {
            let job = store.job_store().unwrap();
            change(if which == LIBRARY { &job.connection } else { job.device_store().unwrap().connection() });
            drop(job);
            assert_eq!(idle(&store.active_readers).0, 0, "{name} on database {which}");
        }
        // A lease ends its transaction, creates nothing, and waits for nobody with or without a handler.
        if name == "BEGIN" || name == "busy handler" || name.starts_with("CREATE") { continue; }
        let reader = lease(&store);
        // Some of the changes are refused inside a transaction.
        reader.connection.execute_batch("ROLLBACK").unwrap();
        change(&reader.connection);
        drop(reader);
        assert_eq!(idle(&store.active_readers).1, 0, "{name} on a reader");
    }

    let job = store.job_store().unwrap();
    job.device_store().unwrap().connection().execute("INSERT INTO temp.plugin_remote_sequences VALUES ('a', 'b', 'c', 1)", []).unwrap();
    drop(job);
    assert_eq!(idle(&store.active_readers).0, 0, "a row in the table of the connection");
    let mut job = store.job_store().unwrap();
    job.pin_revision(None).unwrap();
    drop(job);
    assert_eq!(idle(&store.active_readers).0, 0, "an open lease");
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _held = (store.job_store().unwrap(), lease(&store));
        panic!("synthetic");
    })).unwrap_err();
    assert_eq!(idle(&store.active_readers).0, 0, "a panic");

    drop(store.job_store().unwrap());
    assert_eq!(idle(&store.active_readers).0, 1, "nothing changed");
}

#[test]
fn what_one_user_hooked_in_does_not_reach_the_next() {
    use rusqlite::hooks::AuthAction;
    let (_directory, store) = library();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = || { let calls = Arc::clone(&calls); move || { calls.fetch_add(1, Ordering::Relaxed); } };
    let job = store.job_store().unwrap();
    for db in [&job.connection, job.device_store().unwrap().connection()] {
        let (progress, authorized, updated, committed, rolled_back) = (count(), count(), count(), count(), count());
        db.progress_handler(1, Some(move || { progress(); true })).unwrap();
        db.authorizer(Some(move |context: AuthContext<'_>| {
            authorized();
            if matches!(context.action, AuthAction::Insert { .. }) { Authorization::Deny } else { Authorization::Allow }
        })).unwrap();
        db.update_hook(Some(move |_: Action, _: &str, _: &str, _| updated())).unwrap();
        db.commit_hook(Some(move || { committed(); true })).unwrap();
        db.rollback_hook(Some(move || rolled_back())).unwrap();
    }
    drop(job);

    let (job, opened) = opens(|| store.job_store().unwrap());
    assert_eq!(opened, 0);
    for (db, table) in [(&job.connection, "app_kv"), (job.device_store().unwrap().connection(), "plugin_remote_sequences")] {
        db.execute_batch("BEGIN; ROLLBACK; BEGIN IMMEDIATE").unwrap();
        db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get::<_, i64>(0)).unwrap();
        db.execute_batch("COMMIT").unwrap();
    }
    put(&job.connection, "after");
    assert!(has(&store.connection, "after"));
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[test]
fn a_known_schema_is_not_validated_again_and_a_changed_one_is() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = PersistentStore::open(directory.path()).unwrap();
    let persistent = directory.path().join("persistent");
    let other = Connection::open(persistent.join(DATABASE_FILE)).unwrap();
    let layout: i64 = pragma(&other, "user_version").unwrap();
    other.pragma_update(None, "user_version", 99).unwrap();
    store.keep_connections();
    assert!(matches!(store.job_store(), Err(StoreError::SchemaMismatch { .. })), "changed after the opening had validated it");
    other.pragma_update(None, "user_version", layout).unwrap();
    let device = Connection::open(persistent.join(device_store::DEVICE_DATABASE_FILE)).unwrap();
    let validations = |work: &dyn Fn()| { let before = VALIDATED.get(); work(); VALIDATED.get() - before };
    let two = || drop((store.job_store().unwrap(), store.job_store().unwrap()));
    assert_eq!(validations(&two), 2, "the first job store validates both files, the second neither");

    // A rewritten database has the schema it had, under a new number.
    other.execute_batch("VACUUM").unwrap();
    let (_, opened) = opens(|| assert_eq!(validations(&two), 1));
    assert_eq!(opened, 4, "neither idle store is handed out");
    assert_eq!(opens(two).1, 0);

    // A change that comes during a validation is left to the next one.
    other.execute_batch("VACUUM").unwrap();
    let mut opened = crate::sqlite_open::open(&store.database_path).unwrap();
    store.active_readers.kept.validate_once(LIBRARY, &store.connection, &mut opened, |_| Ok(other.execute_batch("VACUUM")?)).unwrap();
    assert_eq!(validations(&two), 1);

    // A newer app raises its number and may leave the schema as it is.
    for (db, refused) in [(&other, true), (&device, false)] {
        let layout: i64 = pragma(db, "user_version").unwrap();
        db.pragma_update(None, "user_version", 99).unwrap();
        match store.job_store() {
            Ok(job) => assert!(!refused && matches!(job.device_store(), Err(StoreError::SchemaMismatch { .. }))),
            Err(error) => assert!(refused && matches!(error, StoreError::SchemaMismatch { .. }), "{error}"),
        }
        db.pragma_update(None, "user_version", layout).unwrap();
        two();
    }

    // Another program alters a table and raises no number of its own.
    device.execute_batch("CREATE TABLE foreign_to_the_app(value)").unwrap();
    assert!(matches!(store.job_store().unwrap().device_store(), Err(StoreError::SchemaMismatch { .. })));
    other.execute_batch("DROP INDEX generations_active").unwrap();
    assert!(store.job_store().is_err());
}

#[cfg(unix)]
#[test]
fn a_replaced_library_is_opened_and_validated() {
    let (directory, store) = library();
    let (replacing, replacement) = library();
    put(&replacement.connection, "replaced");
    drop(replacement);
    drop((store.job_store().unwrap(), lease(&store)));
    std::fs::rename(replacing.path().join("persistent").join(DATABASE_FILE), &store.database_path).unwrap();
    for end in ["-wal", "-shm"] { let _ = std::fs::remove_file(format!("{}{end}", store.database_path.display())); }

    let before = VALIDATED.get();
    assert!(has(&lease(&store).connection, "replaced"));
    assert!(has(&store.job_store().unwrap().connection, "replaced"));
    assert_eq!(VALIDATED.get() - before, 1);
    drop((store, directory));
}

/// A send that is stopped, or cut off by the exit, can come back when the library is closed already.
#[test]
fn what_comes_back_after_the_library_closed_is_closed() {
    let (directory, store) = library();
    let registry = Arc::clone(&store.active_readers);
    let late_reader = lease(&store);
    drop(lease(&store));
    let state = PersistentStoreState::with_test_store(store);
    let permit = state.admit_native_job_operation().unwrap();
    let late = state.open_admitted_native_job_store(&permit).unwrap();
    drop(state.open_admitted_native_job_store(&permit).unwrap());
    put(&late.connection, "late");
    drop(permit);
    let maintenance = state.acquire_device_maintenance().unwrap();
    assert_eq!(idle(&registry), (0, 0));
    drop(late_reader);
    drop(late);
    assert_eq!(idle(&registry), (0, 0));
    assert_closed(directory.path());

    // The next opening of the app keeps connections of its own.
    state.reopen_under_maintenance(&maintenance, directory.path()).unwrap();
    drop(maintenance);
    let permit = state.admit_native_job_operation().unwrap();
    let job = || state.open_admitted_native_job_store(&permit).unwrap();
    assert_eq!(opens(|| has(&job().connection, "late")), (true, 2));
    assert_eq!(opens(|| has(&job().connection, "late")), (true, 0));
}

#[test]
fn maintenance_finds_the_library_closed_while_sends_end() {
    for cleanup in [false, true, false, true] {
        let (directory, store) = library();
        // What outlives the library, such as a detached reader, holds on to this.
        let _registry = Arc::clone(&store.active_readers);
        let state = PersistentStoreState::with_test_store(store);
        let started = Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    let segment = || -> StoreResult<()> {
                        let permit = state.admit_native_job_operation()?;
                        let mut job = state.open_admitted_native_job_store(&permit)?;
                        let lease = job.pin_revision(None)?.lease;
                        job.release_revision(&lease)
                    };
                    segment().unwrap();
                    started.wait();
                    while segment().is_ok() {}
                });
            }
            started.wait();
            let maintenance = if cleanup { state.acquire_cleanup_maintenance(std::time::Duration::from_secs(30)) } else { state.acquire_device_maintenance() }.unwrap();
            assert_closed(directory.path());
            drop(maintenance);
        });
    }
}

#[test]
fn an_idle_connection_gives_back_the_pages_it_read() {
    fn used(db: &Connection) -> i32 {
        use rusqlite::ffi;
        let (mut current, mut highest) = (0, 0);
        // SAFETY: the handle is open while `db` is borrowed, and the call writes two ints.
        unsafe { ffi::sqlite3_db_status(db.handle(), ffi::SQLITE_DBSTATUS_CACHE_USED, &mut current, &mut highest, 0) };
        current
    }
    let (_directory, store) = library();
    store.connection.execute("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000)
        INSERT INTO app_kv SELECT 'row-' || i, hex(zeroblob(1500)) FROM n", []).unwrap();
    let job = store.job_store().unwrap();
    let reader = lease(&store);
    for db in [&job.connection, &*reader.connection] {
        db.query_row("SELECT count(*) FROM app_kv WHERE value LIKE '%1%'", [], |row| row.get::<_, i64>(0)).unwrap();
        assert!(used(db) > 1_000_000, "{}", used(db));
    }
    drop((job, reader));
    let kept = store.active_readers.kept.lock();
    for db in kept.stores[0].both.iter().chain([&kept.readers[0].0]) { assert!(used(db) < 64 * 1024, "{}", used(db)); }
}
