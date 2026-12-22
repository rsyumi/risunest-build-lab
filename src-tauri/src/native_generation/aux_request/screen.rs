//! What an auxiliary request is refused for.

use super::*;

// The setting a compatible request reads that its native build does not reproduce.
pub(super) fn screen(profile: Profile, id: &str, snapshot: &PreparationSnapshot, db: &Value) -> Result<(), PreparationError> {
    let host = snapshot.host.as_ref();
    if profile == Profile::OpenAiCompatible && id != "reverse_proxy" && truth(&db["cipherChat"])
        && !profile::uses_responses(id, &snapshot.preset, &snapshot.root, host) {
        return Err(unsupported("cipherChat"));
    }
    Ok(())
}

pub(in crate::native_generation) fn screen_request(snapshot: &PreparationSnapshot, db: &Value) -> Result<(), PreparationError> {
    prepare::plugin_participation(db, snapshot.host.as_ref()).map(|_| ())
}
