//! Only active aliases are readable here. Provider settings never grant a
//! service command access to an arbitrary file on disk.

use crate::persistent_store::{commands::with_store_mut_admitted, PersistentStoreState};
use crate::server_sync::{residency::HydrationSession, SyncError};
use risunest_ir::Budget;
use std::io::Read;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
use tauri::{AppHandle, Manager, Runtime};

pub(super) fn read_asset<R: Runtime>(app: &AppHandle<R>, key: &str, max_bytes: u64, budget: &Budget) -> Result<Vec<u8>, String> {
    let missing = || format!("Error: Missing asset: {key}");
    let kind = if key.starts_with("assets/") || key.starts_with("assets\\") { "asset" } else { "inlay" };
    let state = app.state::<PersistentStoreState>();
    let operation = state.admit_renderer_operation().map_err(|_| missing())?;
    let cancel = Arc::new(AtomicBool::new(false));
    state.cancel_on_renderer_maintenance(&cancel).map_err(|_| missing())?;
    let (root, alias) = with_store_mut_admitted(state, &operation, |store| {
        Ok((store.repository_root().to_path_buf(), store.read_asset_alias(kind, key, None)?))
    }).map_err(|_| missing())?;
    let alias = alias.ok_or_else(missing)?.value;
    let hash = alias.object_hash.ok_or_else(missing)?;
    let size = u64::try_from(alias.size).map_err(|_| missing())?;
    if size > max_bytes {
        return Err(format!("Error: Asset exceeds {max_bytes} bytes"));
    }
    let check = || {
        if cancel.load(Ordering::Acquire) || budget.check().is_err() {
            Err(SyncError::new("cancelled", 499))
        } else {
            Ok(())
        }
    };
    let mut session = HydrationSession::new(&root, Some(cancel.clone())).map_err(|_| missing())?;
    let mut file = session.open(&hash, &check).map_err(|_| missing())?.ok_or_else(missing)?;
    if file.metadata().map_err(|_| missing())?.len() != size {
        return Err(missing());
    }
    let mut bytes = vec![0; usize::try_from(size).map_err(|_| missing())?];
    for chunk in bytes.chunks_mut(1 << 20) {
        check().map_err(|_| missing())?;
        file.read_exact(chunk).map_err(|_| missing())?;
    }
    Ok(bytes)
}
