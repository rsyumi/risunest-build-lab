use super::{
    http, tool_driver, transport, wire_request, Budget, BuiltRequest, DiagnosticSecrets, Failure, FailureCategory, Finished, FollowUpSend,
    LoopOutcome, OpenAiConfig, Pending, Received, Stage, Text, ToolSession, TransportContext, TransportLimits, Value,
};
use risunest_ir::provider::BodyFailure;
use risunest_providers::openai_compatible::{
    responses_response::ResponsesRound,
    responses_tool_loop::{ResponsesLoopOptions, ResponsesToolLoop},
};

use std::sync::Arc;

struct ResponsesSend<'c> {
    config: &'c OpenAiConfig,
    limits: TransportLimits,
}

impl FollowUpSend<ResponsesToolLoop> for ResponsesSend<'_> {
    fn send<'a>(&'a mut self, machine: &'a mut ResponsesToolLoop, context: &'a TransportContext) -> Pending<'a, Result<(u16, Text), Failure>> {
        Box::pin(async move {
            let wire = wire(machine.request().spec.clone(), self.config, context).await?;
            http::fetch_refusal(machine.request().fetch_error)?;
            let opened = http::exchange(wire, self.limits, context, "native-generation-openai").await?;
            let status = opened.status;
            Ok((status, http::read_body_text(opened, self.limits, context).await?))
        })
    }
}

pub(super) async fn wire(spec: super::HttpRequestSpec, config: &OpenAiConfig, context: &TransportContext) -> Result<super::HttpRequestSpec, Failure> {
    // `toExternalResponsesBody` gives interceptors a fresh copy on every send, including retries.
    let mut wire = wire_request(spec, config);
    http::intercept(&mut wire, "openai_response_api", http::BodyForm::Object, context).await?;
    Ok(wire)
}

pub(super) fn machine(built: BuiltRequest, config: &OpenAiConfig, stream: bool, budget: &Budget,
    output_secrets: &Arc<DiagnosticSecrets>) -> Result<ResponsesToolLoop, Failure> {
    let at = |error| transport::at(Stage::Request, error);
    let mut tool_names = Vec::with_capacity(config.offered.len());
    for tool in &config.offered {
        if let Value::Text(name) = &tool.name { tool_names.push(name.copy(budget).map_err(at)?); }
    }
    let options = ResponsesLoopOptions {
        tool_names, remember_tool_usage: config.tool_loop.remember_tool_usage, simplified_tool_use: config.tool_loop.simplified_tool_use,
        request_retries: config.tool_loop.request_retries,
        extract_json: config.extract_json.as_ref().map(|key| key.copy(budget)).transpose().map_err(at)?,
        http_error_prefix: Text::from_str("", budget).map_err(at)?,
    };
    let mut machine = ResponsesToolLoop::new(built, options, stream, budget).map_err(at)?;
    machine.set_reply_filter(http::tool_reply_filter(output_secrets));
    if stream { machine.pace_stream(); }
    Ok(machine)
}

pub(super) async fn follow_up(built: BuiltRequest, config: &OpenAiConfig, session: &mut ToolSession, limits: TransportLimits,
    context: &TransportContext, secrets: &DiagnosticSecrets, output_secrets: &Arc<DiagnosticSecrets>, round: ResponsesRound) -> Result<Finished, Failure> {
    let budget = &context.budget;
    let mut machine = machine(built, config, false, budget, output_secrets)?;
    let mut sender = ResponsesSend { config, limits };
    let loop_budget = tool_driver::loop_budget(context)?;
    let response = machine.start_buffered_round(round, &loop_budget);
    match tool_driver::finish_buffered(&mut machine, response, session, &mut sender, context, loop_budget).await? {
        LoopOutcome::Success(text) => Ok((Received::Text(output_secrets.output(text, budget)?), Vec::new())),
        LoopOutcome::Fail { text, failure, .. } => {
            let status = failure.as_ref().and_then(|f| f.http_status);
            let (category, stage) = match failure.map(|f| (f.category, f.body_failure)) {
                // The parser's excerpt can end partway through an echoed credential.
                Some((_, Some(BodyFailure::Json))) => {
                    let message = http::quoted("The response is not valid JSON");
                    return Err(http::diagnostic("decode", Stage::BufferedJson, Some("invalid-json"), status, Some(message)));
                }
                Some((FailureCategory::Network, _)) => ("network", Stage::Request),
                Some((FailureCategory::Http, _)) => ("http", Stage::BufferedJson),
                _ => ("decode", Stage::BufferedJson),
            };
            Err(http::diagnostic(category, stage, None, status, Some(secrets.shown(&text, budget)?)))
        }
        _ => Err(Failure::Type { stage: Stage::BufferedJson, operation: "tool-loop" }),
    }
}
