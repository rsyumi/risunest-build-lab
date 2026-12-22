//! Requests of the views shown after a reply.

use super::*;

/// Post-commit views run after the preparation plugin port closes.
pub(in crate::native_generation) fn resolve_view(mode: &'static str, overrides: Overrides, snapshot: &PreparationSnapshot, db: &Value,
    user_agent: &str, budget: &Budget) -> Result<AuxPlan, PreparationError> {
    screen_request(snapshot, db, budget)?;
    let plan = resolve(mode, overrides, snapshot, db, snapshot.host.as_ref(), user_agent)?;
    if plan.needs_plugin_port() { return Err(unsupported("plugins")); }
    Ok(plan)
}
