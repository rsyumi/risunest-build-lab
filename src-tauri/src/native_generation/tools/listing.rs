//! The clients of a body preview, which lists tools and calls none.

use super::*;
use crate::native_generation::tool_entries::ToolSelection;
use risunest_ir::provider::ToolSpec;
use risunest_ir::rng::OsEntropy;

impl Listed {
    pub(in crate::native_generation) fn into_spec(self) -> ToolSpec {
        ToolSpec { name: self.name, description: self.description, input_schema: self.input_schema }
    }
}

impl Tools {
    /// The built-in clients list fixed tools, so Google Search asks for no key and the memory graph opens no store.
    pub(in crate::native_generation) fn for_preview(registry: McpOwner, selection: ToolSelection, port: Option<Arc<HostPort>>, cancel: Cancellation)
        -> Result<Self, ToolsError> {
        let ToolSelection { selected, call_only, entries } = selection;
        let slots = entries.into_iter().map(|Entry { key, kind }| {
            let builtin = |builtin| Box::new(BuiltinExecutor { server: Server::new(builtin, Box::new(OsEntropy)), graph: None });
            let executor: Box<dyn Executor> = match kind {
                Kind::Internal(Internal::GoogleSearch) => builtin(Builtin::GoogleSearch),
                Kind::Internal(Internal::Dice) => builtin(Builtin::Dice),
                Kind::Internal(Internal::GraphMem) => builtin(Builtin::GraphMem),
                Kind::Remote { .. } | Kind::StdioCommand | Kind::StdioInvalid => Box::new(McpExecutor {
                    owner: registry.clone(), entry: key.clone(), kind, denied: false, cancel: cancel.clone(),
                }),
                Kind::Plugin | Kind::Internal(Internal::Fs | Internal::RisuAi | Internal::AiAccess) => Box::new(PageExecutor {
                    port: port.clone().ok_or(ToolsError::Page("lost"))?, entry: key.clone(), cancel: cancel.clone(), in_round: false,
                }),
                Kind::UnknownInternal => return Err(ToolsError::Declined(key)),
            };
            Ok(Slot { key, executor, ready: false })
        }).collect::<Result<_, _>>()?;
        Ok(Self { registry, selected, call_only, slots, cancel })
    }
}
