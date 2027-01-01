//! Connections that stay open between two uses. An opening reads and checks the whole schema, and one send
//! needs dozens of job stores and revision readers. The store that the app holds open owns what is kept and
//! closes it before itself, so whoever needs the files alone only has to close that store.
//!
//! Kept are connections, never what their user built on them. Nothing waits for one in use: without an idle
//! one a new one is opened, and what comes back beyond the limit is closed.

use super::{device_store::{self, DeviceStore}, schema, snapshot, PersistentStore, StoreError, StoreResult};
use crate::sqlite_open::has_moved;
use rusqlite::{hooks::{Action, AuthContext, Authorization}, types::{FromSql, Value}, Connection, OptionalExtension};
use snapshot::ActiveReaderRegistry;
use std::{
    ops::{Deref, DerefMut},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// A send works in one store at a time, beside the status reads of its page.
const IDLE_STORES: usize = 2;
const IDLE_READERS: usize = 2;

#[cfg(test)]
thread_local! {
    /// How often this thread has validated a schema.
    static VALIDATED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

const LIBRARY: usize = 0;
const DEVICE: usize = 1;

/// The lock is the last one that anyone takes. Under it no SQL runs and no connection closes.
#[derive(Default)]
pub(super) struct KeptConnections(Mutex<Idle>);

#[derive(Default)]
struct Idle {
    /// Set while the app holds the library open. Before and after that nothing is kept.
    open: bool,
    stores: Vec<JobConnections>,
    readers: Vec<(Connection, Setup)>,
    /// The library and the device database as their schemas were validated last.
    validated: [Option<SchemaVersion>; 2],
}

/// The library and the device connection of a job store.
struct JobConnections {
    both: [Connection; 2],
    setup: [Setup; 2],
}

/// Names a validated schema. SQLite raises `changes` itself with every change of the schema, whoever makes it,
/// so an altered table is validated again. `layout` is the number that the app gives its layouts: a newer app
/// can raise it without changing the schema, and this one has to refuse the file then.
#[derive(Clone, Copy, PartialEq, Eq)]
struct SchemaVersion {
    changes: i64,
    layout: i64,
}

impl SchemaVersion {
    fn read(connection: &Connection) -> rusqlite::Result<Self> {
        Ok(Self { changes: pragma(connection, "schema_version")?, layout: pragma(connection, "user_version")? })
    }
}

/// What one user of a connection can leave behind for the next. A foreign `wal_hook` shows as an autocheckpoint
/// of 0, a foreign busy handler as a timeout of 0.
const SETTINGS: [&str; 15] = [
    "busy_timeout", "cache_size", "cache_spill", "foreign_keys", "ignore_check_constraints", "journal_size_limit",
    "locking_mode", "mmap_size", "query_only", "recursive_triggers", "synchronous", "temp_store", "trusted_schema",
    "wal_autocheckpoint", "writable_schema",
];

/// How a connection was set up by its opening.
#[derive(PartialEq)]
struct Setup {
    settings: [Option<Value>; SETTINGS.len()],
    temporary_objects: i64,
}

impl Setup {
    fn read(connection: &Connection) -> rusqlite::Result<Self> {
        let mut settings = [const { None }; SETTINGS.len()];
        // A platform without memory mapping has no answer for it.
        for (value, name) in settings.iter_mut().zip(SETTINGS) { *value = pragma(connection, name).optional()?; }
        let temporary_objects = connection.query_row("SELECT count(*) FROM temp.sqlite_master", [], |row| row.get(0))?;
        Ok(Self { settings, temporary_objects })
    }

    /// Whether `connection` is again as its opening left it, without the pages it has read.
    fn is_restored(&self, connection: &Connection) -> bool {
        // A hook could answer the questions that follow.
        remove_hooks(connection).is_ok()
            && connection.is_autocommit()
            && is_alone(connection)
            && Self::read(connection).is_ok_and(|now| now == *self)
            && connection.release_memory().is_ok()
    }
}

/// Whether nothing is attached beside the database itself and its temporary objects.
fn is_alone(connection: &Connection) -> bool {
    connection.query_row("SELECT count(*) FROM pragma_database_list WHERE seq > 1", [], |row| row.get::<_, i64>(0)).is_ok_and(|attached| attached == 0)
}

/// SQLite does not tell whether one of these is set, so they always go. Functions, collations and limits cannot
/// be changed: the features of `rusqlite` for them are not built.
fn remove_hooks(connection: &Connection) -> rusqlite::Result<()> {
    connection.progress_handler(0, None::<fn() -> bool>)?;
    connection.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
    connection.update_hook(None::<fn(Action, &str, &str, i64)>)?;
    connection.commit_hook(None::<fn() -> bool>)?;
    connection.rollback_hook(None::<fn()>)
}

fn pragma<T: FromSql>(connection: &Connection, name: &str) -> rusqlite::Result<T> {
    connection.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
}

impl JobConnections {
    fn is_restored(&self) -> bool {
        self.both.iter().zip(&self.setup).all(|(connection, setup)| setup.is_restored(connection))
            && device_store::has_no_remote_sequences(&self.both[DEVICE])
    }

    fn is_current(&self, validated: &[Option<SchemaVersion>; 2]) -> bool {
        self.both.iter().zip(validated).all(|(connection, validated)| !has_moved(connection)
            && validated.is_some_and(|validated| SchemaVersion::read(connection).is_ok_and(|now| now == validated)))
    }
}

impl KeptConnections {
    fn lock(&self) -> MutexGuard<'_, Idle> { self.0.lock().unwrap_or_else(PoisonError::into_inner) }

    fn is_open(&self) -> bool { self.lock().open }

    fn close(&self) {
        let idle = std::mem::take(&mut *self.lock());
        drop(idle);
    }

    fn take_store(&self) -> Option<JobConnections> {
        loop {
            let (store, validated) = { let mut idle = self.lock(); (idle.stores.pop()?, idle.validated) };
            if store.is_current(&validated) { return Some(store); }
        }
    }

    fn take_reader(&self) -> Option<(Connection, Setup)> {
        loop {
            let reader = self.lock().readers.pop()?;
            if !has_moved(&reader.0) { return Some(reader); }
        }
    }

    fn keep_store(&self, store: JobConnections) {
        if !self.is_open() || !store.is_restored() { return; }
        let _surplus = self.put(store, IDLE_STORES, |idle| &mut idle.stores);
    }

    fn keep_reader(&self, connection: Connection, setup: Setup) {
        if !self.is_open() || !setup.is_restored(&connection) { return; }
        let _surplus = self.put((connection, setup), IDLE_READERS, |idle| &mut idle.readers);
    }

    /// Returns what it did not keep, for the caller to close without the lock.
    fn put<T>(&self, one: T, limit: usize, of: impl FnOnce(&mut Idle) -> &mut Vec<T>) -> Option<T> {
        let mut idle = self.lock();
        let open = idle.open;
        let kept = of(&mut idle);
        if !open || kept.len() >= limit { return Some(one); }
        kept.push(one);
        None
    }

    /// Runs `validate` on a connection that was just `opened`, unless it has the same file as `own` and the schema
    /// that was validated last.
    fn validate_once(&self, which: usize, own: &Connection, opened: &mut Connection,
        validate: impl FnOnce(&mut Connection) -> StoreResult<()>) -> StoreResult<()> {
        // Read before the validation, so a change that comes during it is validated by the next opening.
        let version = SchemaVersion::read(opened)?;
        let same_file = !has_moved(own) && !has_moved(opened);
        if same_file && self.lock().validated[which] == Some(version) { return Ok(()); }
        #[cfg(test)]
        VALIDATED.set(VALIDATED.get() + 1);
        validate(opened)?;
        let mut idle = self.lock();
        if same_file && idle.open { idle.validated[which] = Some(version); }
        Ok(())
    }
}

/// Belongs to the store that the app holds open.
pub(super) struct ClosesKept(Arc<ActiveReaderRegistry>);

impl Drop for ClosesKept {
    fn drop(&mut self) { self.0.kept.close(); }
}

/// A job store whose connections are kept for the next one. Drop it before the permit it was opened under:
/// maintenance waits for the permit and then closes what is kept.
pub(crate) struct JobStore {
    store: Option<PersistentStore>,
    setup: Option<[Setup; 2]>,
}

impl Deref for JobStore {
    type Target = PersistentStore;
    fn deref(&self) -> &PersistentStore { self.store.as_ref().expect("the store is there until the drop") }
}

impl DerefMut for JobStore {
    fn deref_mut(&mut self) -> &mut PersistentStore { self.store.as_mut().expect("the store is there until the drop") }
}

impl Drop for JobStore {
    fn drop(&mut self) {
        let (Some(store), Some(setup)) = (self.store.take(), self.setup.take()) else { return };
        if std::thread::panicking() || !store.revision_leases.is_empty() { return; }
        let PersistentStore { connection, device_store, active_readers, .. } = store;
        let Ok(device) = device_store else { return };
        active_readers.kept.keep_store(JobConnections { both: [connection, device.connection], setup });
    }
}

/// The connection of a revision lease, kept for the next lease. An idle one is outside a transaction, so it holds
/// back neither a checkpoint nor the removal of a generation.
pub(crate) struct ReaderConnection {
    connection: Option<(Connection, Option<Setup>)>,
    registry: Arc<ActiveReaderRegistry>,
}

impl ReaderConnection {
    /// Begins a transaction that reads the library as it is at its first read.
    pub(super) fn begin(database_path: &Path, registry: &Arc<ActiveReaderRegistry>) -> StoreResult<Self> {
        let connection = loop {
            match registry.kept.take_reader() {
                Some((connection, setup)) if connection.execute_batch("BEGIN DEFERRED").is_ok() => break (connection, Some(setup)),
                Some(_) => {}
                None => {
                    let connection = snapshot::open_revision_reader(database_path)?;
                    let setup = registry.kept.is_open().then(|| Setup::read(&connection)).transpose()?;
                    break (connection, setup);
                }
            }
        };
        Ok(Self { connection: Some(connection), registry: Arc::clone(registry) })
    }
}

impl Deref for ReaderConnection {
    type Target = Connection;
    fn deref(&self) -> &Connection { &self.connection.as_ref().expect("the connection is there until the drop").0 }
}

impl Drop for ReaderConnection {
    fn drop(&mut self) {
        let Some((connection, Some(setup))) = self.connection.take() else { return };
        if !std::thread::panicking() { self.registry.kept.keep_reader(connection, setup); }
    }
}

impl PersistentStore {
    /// Keeps connections from now on until this store closes. Only the store that the app holds open does.
    pub(super) fn keep_connections(&mut self) {
        let Ok(device) = &self.device_store else { return };
        // This store validated both when it opened.
        let validated = [&self.connection, device.connection()].map(|connection| SchemaVersion::read(connection).ok());
        *self.active_readers.kept.lock() = Idle { open: true, validated, ..Idle::default() };
        self.closes_kept = Some(ClosesKept(Arc::clone(&self.active_readers)));
    }

    /// A job store like `open_native_job_store`, on kept connections where there are idle ones.
    pub(super) fn job_store(&self) -> StoreResult<JobStore> {
        let kept = &self.active_readers.kept;
        if let (Ok(own), Some(JobConnections { both: [library, device], setup })) = (&self.device_store, kept.take_store()) {
            let device = DeviceStore::on(device, Arc::clone(&own.ever_connected));
            return Ok(JobStore { store: Some(self.job_store_on(library, Ok(device))), setup: Some(setup) });
        }
        let store = self.open_native_job_store()?;
        let setup = match &store.device_store {
            Ok(device) if kept.is_open() => Some([Setup::read(&store.connection)?, Setup::read(device.connection())?]),
            _ => None,
        };
        Ok(JobStore { store: Some(store), setup })
    }

    pub(super) fn open_library_connection(&self) -> StoreResult<Connection> {
        let mut connection = crate::sqlite_open::open(&self.database_path)?;
        schema::configure(&connection)?;
        self.active_readers.kept.validate_once(LIBRARY, &self.connection, &mut connection, schema::create_or_validate)?;
        Ok(connection)
    }

    pub(super) fn open_device_connection(&self) -> Result<DeviceStore, StoreError> {
        super::open_device_store(&self.repository_root.join("persistent"), |connection| match &self.device_store {
            Ok(own) => self.active_readers.kept.validate_once(DEVICE, own.connection(), connection, device_store::create_or_validate),
            Err(_) => device_store::create_or_validate(connection),
        })
    }
}

#[cfg(test)]
#[path = "kept_tests.rs"]
mod tests;
