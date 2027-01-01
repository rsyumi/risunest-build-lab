//! Every SQLite database the application opens is named through here, so all
//! connections to one file agree on the path SQLite sees.

use rusqlite::{Connection, OpenFlags, Result, Transaction, TransactionBehavior};
use std::path::Path;

#[cfg(test)]
thread_local! {
    /// The databases that this thread has opened.
    pub(crate) static OPENED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn open(path: impl AsRef<Path>) -> Result<Connection> {
    #[cfg(test)]
    OPENED.set(OPENED.get() + 1);
    let connection = Connection::open(sqlite_path(path.as_ref()))?;
    #[cfg(test)]
    crate::test_process::watch_commits(&connection);
    Ok(connection)
}

pub(crate) fn open_with_flags(path: impl AsRef<Path>, flags: OpenFlags) -> Result<Connection> {
    #[cfg(test)]
    OPENED.set(OPENED.get() + 1);
    Connection::open_with_flags(sqlite_path(path.as_ref()), flags)
}

/// Whether the path of an open database names another file by now, or none. Windows keeps an open database in its place.
pub(crate) fn has_moved(connection: &Connection) -> bool {
    use rusqlite::ffi;
    let mut moved: std::ffi::c_int = 0;
    // SAFETY: the handle is open while `connection` is borrowed, and this file control writes one int.
    unsafe {
        ffi::sqlite3_file_control(connection.handle(), std::ptr::null(), ffi::SQLITE_FCNTL_HAS_MOVED, (&raw mut moved).cast());
    }
    moved != 0
}

/// A transaction that reads before it writes. It takes the write lock at its start: a transaction that has read
/// already gets no wait for that lock, but fails at once when another connection has saved since.
pub(crate) fn write_transaction(connection: &Connection) -> Result<Transaction<'_>> {
    Transaction::new_unchecked(connection, TransactionBehavior::Immediate)
}

/// Lets another connection save when the next write of `connection` is prepared. A transaction that reads first has
/// read by then. The answer tells whether there was such a write.
#[cfg(test)]
pub(crate) fn save_beside_next_write(connection: &Connection) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::atomic::{AtomicBool, Ordering};
    let other = open(connection.path().unwrap()).unwrap();
    other.busy_timeout(std::time::Duration::ZERO).unwrap();
    let reached = std::sync::Arc::new(AtomicBool::new(false));
    let first = reached.clone();
    connection.authorizer(Some(move |context: AuthContext<'_>| {
        let writes = matches!(context.action, AuthAction::Insert { .. } | AuthAction::Update { .. } | AuthAction::Delete { .. });
        if writes && !first.swap(true, Ordering::AcqRel) {
            // The same number again is a commit of its own. It is refused when the transaction holds the write lock.
            let version: i64 = other.pragma_query_value(None, "user_version", |row| row.get(0)).unwrap();
            let _ = other.pragma_update(None, "user_version", version);
        }
        Authorization::Allow
    })).unwrap();
    reached
}

/// Free pages one pass of `free_pages` returns to the file system.
pub(crate) const FREE_PAGES_PER_PASS: u32 = 4096;

/// Returns up to `limit` free pages of an incrementally vacuumed database to
/// the file system. The pragma frees one page per step, so it runs until it
/// ends.
pub(crate) fn free_pages(connection: &Connection, limit: u32) -> Result<()> {
    let mut vacuum = connection.prepare(&format!("PRAGMA incremental_vacuum({limit})"))?;
    let mut steps = vacuum.query([])?;
    while steps.next()?.is_some() {}
    Ok(())
}

/// SQLite's Windows VFS treats a path starting with `\\` as a network share and
/// takes the shared-memory locks of every connection in the process through one
/// handle. Two connections reading at once there can leave a read lock behind
/// that no checkpoint passes, so a database is opened by its plain drive path
/// whenever that path names the same file.
#[cfg(windows)]
pub(crate) fn sqlite_path(path: &Path) -> &Path {
    let plain = path
        .to_str()
        .and_then(|path| path.strip_prefix(r"\\?\"))
        .filter(|rest| {
            let bytes = rest.as_bytes();
            // The log and shared-memory names add four characters to MAX_PATH.
            bytes.len() > 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1..3] == *b":\\"
                && rest.encode_utf16().count() + 4 < 260
        })
        .map(Path::new);
    match plain {
        Some(plain) if names_same_file(path, plain) => plain,
        _ => path,
    }
}

#[cfg(not(windows))]
pub(crate) fn sqlite_path(path: &Path) -> &Path {
    path
}

/// A database that does not exist yet is named by its directory, so the open
/// that creates it agrees with every later one.
#[cfg(windows)]
fn names_same_file(verbatim: &Path, plain: &Path) -> bool {
    use std::fs::canonicalize;
    let same = |left: &Path, right: &Path| {
        canonicalize(left).is_ok_and(|left| canonicalize(right).is_ok_and(|right| left == right))
    };
    // Win32 normalization has to leave the plain form as it is; otherwise it
    // names something else, such as a name with a trailing dot.
    std::path::absolute(plain).is_ok_and(|absolute| absolute == plain)
        && if verbatim.exists() {
            same(verbatim, plain)
        } else {
            matches!((verbatim.parent(), plain.parent()), (Some(left), Some(right)) if same(left, right))
        }
}

#[cfg(test)]
mod tests;
