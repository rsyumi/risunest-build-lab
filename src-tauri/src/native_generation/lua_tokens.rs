use super::{
    inputs::PreparationSnapshot, memory_http::Executor, memory_retrieval::terminal_failure,
    ollama_decode::Cancellation, ollama_transport::TransportLimits, preparation_owner, prepare,
};
use crate::native_script::lua_thread::HostAnswer;
use risunest_ir::{stage::{HostRequest, StageError, Step, TokenCounter}, Budget, Text};
#[cfg(test)]
use risunest_ir::stage::TokenInput;
use std::sync::Arc;

/// Both `getTokens` and active lore count raw text. Only a Google cache miss needs an HTTP exchange.
pub(super) async fn count(snapshot: &PreparationSnapshot, text: Text, budget: &Budget, cancel: &Cancellation,
    transport: TransportLimits) -> Result<HostAnswer, StageError> {
    if cancel.is_cancelled() { return Err(StageError::Cancelled); }
    let failed = || Ok(HostAnswer::TokensError(Text::from_str("Token count failed", budget)?));
    let Ok(mut counter) = prepare::script_counter(snapshot, budget) else { return failed() };
    let result = match counter.count_text(&text, budget).await {
        Ok(Step::NeedsHost(HostRequest::Http(request))) => {
            // Dropping this promise must cancel only its exchange, never the enclosing Send.
            let operation = preparation_owner::admit(Arc::new(())).map_err(terminal_failure)?;
            let mut http = Executor::new(operation, preparation_owner::http_limits(transport)).map_err(terminal_failure)?;
            let envelope = http.execute(request, Some(cancel)).await.map_err(terminal_failure)?;
            http.resume(envelope, |reply| counter.resume(reply, budget)).map_err(terminal_failure)?
        }
        step => step,
    };
    if cancel.is_cancelled() { return Err(StageError::Cancelled); }
    match result {
        Ok(Step::Done(total)) => Ok(HostAnswer::Tokens(total)),
        Ok(Step::NeedsHost(_)) => Err(StageError::Invalid("lua-tokenizer-host".into())),
        Err(StageError::Invalid(_) | StageError::Host(_)) => failed(),
        Err(error) => Err(error),
    }
}

/// The synchronous preparation fixtures have no transport. A cloud count needs a separate owned test.
#[cfg(test)]
pub(super) fn count_local(snapshot: &PreparationSnapshot, text: &Text, budget: &Budget) -> HostAnswer {
    let mut counter = prepare::script_counter(snapshot, budget).unwrap();
    match counter.count(TokenInput::Text(text), budget).unwrap() {
        Step::Done(total) => HostAnswer::Tokens(total),
        Step::NeedsHost(_) => panic!("unexpected tokenizer host call in local Lua preparation"),
    }
}
