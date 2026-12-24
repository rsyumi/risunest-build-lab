//! What an auxiliary request is refused for.

use super::*;

pub(in crate::native_generation) fn screen_request(snapshot: &PreparationSnapshot, db: &Value) -> Result<(), PreparationError> {
    prepare::plugin_participation(db, snapshot.host.as_ref()).map(|_| ())
}
