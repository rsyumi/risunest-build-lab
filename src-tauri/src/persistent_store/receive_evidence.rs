use super::{device_store::plugin_gc, lww, receive_batches::kernel_guard, sync_selection, PersistentStore, StoreError, StoreResult};
use risunest_sync_wire::stamp::DecimalU64;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DevicePluginFence {
    pub instance_id: String,
    pub revision: DecimalU64,
}

pub(super) fn device_fence(db: &Connection) -> StoreResult<DevicePluginFence> {
    let fence = plugin_gc::read_fence(db)?;
    Ok(DevicePluginFence { instance_id: fence.instance_id, revision: DecimalU64(fence.revision as u64) })
}

pub(super) fn device_revision(db: &Connection) -> StoreResult<DecimalU64> {
    let revision: i64 = db.query_row("SELECT revision FROM device_meta WHERE singleton=1", [], |row| row.get(0))?;
    Ok(DecimalU64(u64::try_from(revision).map_err(|_| StoreError::Validation {
        message: "receive evidence device revision is invalid".into(),
    })?))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NativeReceiveEvidence {
    pub identity: sync_selection::CaptureIdentity,
    pub binding_authority: DecimalU64,
    pub device_plugins: DevicePluginFence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_revision: Option<DecimalU64>,
}

impl PersistentStore {
    pub(crate) fn read_native_receive_evidence(&self, lease: &str) -> StoreResult<NativeReceiveEvidence> {
        let (source, _) = self.read_view(Some(lease))?;
        let identity = sync_selection::identity(source)?;
        // Job stores have independent connections. Hold both writer boundaries only while sampling.
        let device = kernel_guard(self.device_store()?.connection())?;
        let library = kernel_guard(&self.connection)?;
        let current = sync_selection::identity(&library)?;
        if identity.store_id != current.store_id || identity.library_epoch != current.library_epoch ||
            identity.generation != current.generation || identity.selection_epoch != current.selection_epoch {
            return Err(StoreError::Validation { message: "receive evidence library identity changed".into() });
        }
        if identity.revision != current.revision {
            return Err(StoreError::RevisionConflict { expected: identity.revision, actual: current.revision });
        }
        Ok(NativeReceiveEvidence { identity, binding_authority: lww::authority(&device)?, device_plugins: device_fence(&device)?, device_revision: Some(device_revision(&device)?) })
    }
}
