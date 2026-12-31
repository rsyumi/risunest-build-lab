//! Folds the write-ahead log back into the library shortly after a revision was released.
//! The disk can take a tenth of a second and more to write the library file. A release that waits
//! for it holds up its caller, and every command behind the store.

use super::StoreResult;
use rusqlite::OpenFlags;
use std::any::Any;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
pub(crate) struct Pace {
    /// Releases that follow each other within this time share one checkpoint.
    pub(crate) pause: Duration,
    /// The longest time that further releases put a checkpoint off.
    pub(crate) longest: Duration,
    /// When a checkpoint that maintenance kept out, or a reader cut short, is tried again.
    pub(crate) again: Duration,
}

impl Pace {
    /// None runs the checkpoint inside the release. iOS ends an app that it suspends with a locked
    /// file, so nothing may be left there to run after the release.
    pub(crate) const PLATFORM: Option<Self> = if cfg!(target_os = "ios") { None } else {
        Some(Self { pause: Duration::from_secs(1), longest: Duration::from_secs(2), again: Duration::from_secs(5) })
    };
}

/// Admits a checkpoint unless maintenance keeps the library to itself. Maintenance waits for what it returns.
pub(crate) type Admit = Box<dyn Fn() -> Option<Box<dyn Any>> + Send + Sync>;

pub(crate) struct LaterCheckpoint {
    database_path: PathBuf,
    admit: Admit,
    pace: Option<Pace>,
    noted: Mutex<Noted>,
    changed: Condvar,
    /// Held while a checkpoint runs. Taken before `noted`.
    running: Mutex<()>,
}

#[derive(Default)]
struct Noted {
    /// When the first release that still waits for a checkpoint was noted.
    since: Option<Instant>,
    due: Option<Instant>,
    /// A thread waits for `due` or runs the checkpoint.
    thread: bool,
    closed: bool,
    /// How often a checkpoint was put off, as maintenance or a reader stood in its way.
    #[cfg(test)]
    put_off: usize,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl LaterCheckpoint {
    pub(crate) fn new(database_path: PathBuf, admit: Admit, pace: Option<Pace>) -> Self {
        Self { database_path, admit, pace, noted: Mutex::default(), changed: Condvar::new(), running: Mutex::default() }
    }

    pub(super) fn note(self: &Arc<Self>) {
        let mut noted = lock(&self.noted);
        if noted.closed { return; }
        let now = Instant::now();
        let since = *noted.since.get_or_insert(now);
        let Some(pace) = self.pace else {
            noted.due = Some(now);
            drop(noted);
            return self.run_admitted();
        };
        noted.due = Some((now + pace.pause).min(since + pace.longest));
        self.changed.notify_all();
        if !noted.thread {
            let later = Arc::clone(self);
            // Without a thread the note waits for the next release or the caller's own checkpoint.
            noted.thread = std::thread::Builder::new()
                .name("pds-checkpoint".to_owned())
                .spawn(move || later.work())
                .is_ok();
        }
    }

    /// Runs the caller's own checkpoint, after one under way and in place of a noted one.
    pub(super) fn replaced_by<T>(&self, checkpoint: impl FnOnce() -> T) -> T {
        let _running = lock(&self.running);
        self.take_note();
        checkpoint()
    }

    /// Ends a checkpoint under way and every later one, so nothing opens a library that its store closed.
    fn close(&self) {
        let _running = lock(&self.running);
        lock(&self.noted).closed = true;
        self.take_note();
    }

    fn take_note(&self) -> bool {
        let mut noted = lock(&self.noted);
        noted.since = None;
        let taken = noted.due.take().is_some();
        self.changed.notify_all();
        taken
    }

    fn work(&self) {
        let mut noted = lock(&self.noted);
        while let Some(due) = noted.due {
            let wait = due.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                noted = self.changed.wait_timeout(noted, wait).unwrap_or_else(PoisonError::into_inner).0;
                continue;
            }
            drop(noted);
            self.run_admitted();
            noted = lock(&self.noted);
        }
        noted.thread = false;
        self.changed.notify_all();
    }

    fn run_admitted(&self) {
        let Some(_admitted) = (self.admit)() else {
            let mut noted = lock(&self.noted);
            if noted.due.is_some() { noted.due = self.pace.map(|pace| Instant::now() + pace.again); }
            #[cfg(test)]
            { noted.put_off += 1; self.changed.notify_all(); }
            return;
        };
        let _running = lock(&self.running);
        if !self.take_note() { return; }
        match self.run() {
            Ok(true) => {}
            // The reader that cut it short may be one that no release follows.
            Ok(false) => if let Some(pace) = self.pace {
                let mut noted = lock(&self.noted);
                let now = Instant::now();
                noted.since.get_or_insert(now);
                noted.due.get_or_insert(now + pace.again);
                #[cfg(test)]
                { noted.put_off += 1; self.changed.notify_all(); }
            },
            // Every commit stays in the log, and the next release, hide or exit folds it back.
            Err(error) => crate::nlog!("warn", "the checkpoint after a released revision failed: {error}"),
        }
    }

    /// Returns whether the whole log is in the library file. The next commit then starts the log from its beginning.
    /// Any mode but passive holds the writer lock until the disk has written both files, and commits wait for it.
    fn run(&self) -> StoreResult<bool> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let connection = crate::sqlite_open::open_with_flags(&self.database_path, flags)?;
        connection.busy_timeout(Duration::ZERO)?;
        let (busy, log, copied): (i64, i64, i64) =
            connection.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        Ok(busy == 0 && copied >= log)
    }
}

/// Belongs to the store that the app holds open and ends its later checkpoints with it.
pub(super) struct ClosesLaterCheckpoint(pub(super) Arc<LaterCheckpoint>);

impl Drop for ClosesLaterCheckpoint {
    fn drop(&mut self) { self.0.close(); }
}

#[cfg(test)]
impl LaterCheckpoint {
    fn wait_until(&self, what: &str, mut reached: impl FnMut(&Noted) -> bool) {
        let (noted, _) = self.changed
            .wait_timeout_while(lock(&self.noted), Duration::from_secs(30), |noted| !reached(noted))
            .unwrap();
        assert!(reached(&noted), "{what}");
    }

    pub(super) fn is_noted(&self) -> bool { lock(&self.noted).due.is_some() }

    /// Waits until no checkpoint is noted or under way.
    pub(super) fn settled(&self) { self.wait_until("the noted checkpoint did not end", |noted| !noted.thread); }

    /// Waits until a checkpoint is put off once more.
    pub(super) fn put_off_again(&self) {
        let before = lock(&self.noted).put_off;
        self.wait_until("no checkpoint was put off", |noted| noted.put_off > before);
    }

    /// Stands for a checkpoint under way until it is dropped.
    pub(super) fn under_way(&self) -> MutexGuard<'_, ()> { lock(&self.running) }
}
