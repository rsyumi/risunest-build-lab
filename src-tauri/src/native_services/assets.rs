//! Only active aliases are readable here. Provider settings never grant a
//! service command access to an arbitrary file on disk.

use crate::persistent_store::{commands::{with_store_mut_admitted, RendererOperationGuard}, AssetAlias, PersistentStoreState};
use crate::server_sync::{residency::HydrationSession, SyncError};
use risunest_ir::Budget;
use std::{fs::File, io::Read, path::PathBuf};
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
use tauri::{AppHandle, Manager, Runtime, State};

pub(super) fn read_asset<R: Runtime>(app: &AppHandle<R>, key: &str, max_bytes: u64, budget: &Budget) -> Result<Vec<u8>, String> {
    let missing = || format!("Error: Missing asset: {key}");
    let kind = if key.starts_with("assets/") || key.starts_with("assets\\") { "asset" } else { "inlay" };
    let state = app.state::<PersistentStoreState>();
    let operation = state.admit_renderer_operation().map_err(|_| missing())?;
    let cancel = Arc::new(AtomicBool::new(false));
    state.cancel_on_renderer_maintenance(&cancel).map_err(|_| missing())?;
    let source = AssetSource::lookup(state, &operation, kind, key, budget, cancel)
        .map_err(|_| missing())?.ok_or_else(missing)?;
    if source.size > max_bytes {
        return Err(format!("Error: Asset exceeds {max_bytes} bytes"));
    }
    let file = source.open().map_err(|_| missing())?.ok_or_else(missing)?;
    source.read(file).map_err(|_| missing())
}

/// Both renderer services and native jobs read under their own operation permit.
/// Open the object separately so hydration never waits inside the image encoder.
pub(crate) struct AssetSource<'a> {
    pub(crate) alias: AssetAlias,
    pub(crate) size: u64,
    root: PathBuf,
    cancel: Arc<AtomicBool>,
    budget: &'a Budget,
    _operation: &'a RendererOperationGuard,
}

impl<'a> AssetSource<'a> {
    pub(crate) fn lookup(
        state: State<'_, PersistentStoreState>, operation: &'a RendererOperationGuard,
        kind: &str, key: &str, budget: &'a Budget, cancel: Arc<AtomicBool>,
    ) -> Result<Option<Self>, String> {
        let (root, alias) = with_store_mut_admitted(state, operation, |store| {
            Ok((store.repository_root().to_path_buf(), store.read_asset_alias(kind, key, None)?))
        }).map_err(|error| error.to_string())?;
        let Some(alias) = alias.map(|row| row.value).filter(|alias| alias.object_hash.is_some()) else {
            return Ok(None);
        };
        let size = u64::try_from(alias.size).map_err(|_| "invalid asset size")?;
        Ok(Some(Self { alias, size, root, cancel, budget, _operation: operation }))
    }

    fn check(&self) -> Result<(), SyncError> {
        if self.cancel.load(Ordering::Acquire) || self.budget.check().is_err() {
            Err(SyncError::new("cancelled", 499))
        } else {
            Ok(())
        }
    }

    pub(crate) fn open(&self) -> Result<Option<File>, String> {
        let Some(hash) = self.alias.object_hash.as_deref() else { return Ok(None) };
        let mut session = HydrationSession::new(&self.root, Some(self.cancel.clone())).map_err(|error| error.code)?;
        let Some(file) = session.open(hash, &|| self.check()).map_err(|error| error.code)? else { return Ok(None) };
        if file.metadata().map_err(|error| error.to_string())?.len() != self.size {
            return Err("asset size mismatch".into());
        }
        Ok(Some(file))
    }

    pub(crate) fn read(&self, mut file: File) -> Result<Vec<u8>, String> {
        self.check().map_err(|error| error.code)?;
        let mut bytes = vec![0; usize::try_from(self.size).map_err(|_| "invalid asset size")?];
        for chunk in bytes.chunks_mut(1 << 20) {
            self.check().map_err(|error| error.code)?;
            file.read_exact(chunk).map_err(|error| error.to_string())?;
        }
        Ok(bytes)
    }
}
