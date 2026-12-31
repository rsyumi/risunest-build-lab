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
