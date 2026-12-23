use super::{http, transport, Budget, Error, Failure, HttpRequestSpec, OpenAiConfig, Stage, Text, TransportContext, TransportLimits, Value};
use risunest_ir::provider::{HttpMethod, ResponseKind};

const CATALOG: &str = "https://openrouter.ai/api/v1/models";

fn number(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(value)) => Some(*value),
        Some(Value::Text(value)) => value.as_unicode()?.trim().parse().ok(),
        _ => None,
    }
}

fn select(data: &Value, budget: &Budget) -> Result<Option<Text>, Error> {
    let mut longest = 0.0;
    let mut winner = None;
    for model in data.get(b"data", budget)?.and_then(Value::array).unwrap_or_default() {
        let Some(pricing) = model.get(b"pricing", budget)? else { continue };
        // The TS display name ends in "Free" at zero weighted price. Both costs must be valid and nonnegative.
        if number(pricing.get(b"prompt", budget)?) != Some(0.0) || number(pricing.get(b"completion", budget)?) != Some(0.0) {
            continue;
        }
        let Some(context_length) = number(model.get(b"context_length", budget)?) else { continue };
        let Some(Value::Text(id)) = model.get(b"id", budget)? else { continue };
        let Some(name) = id.as_unicode() else { continue };
        if name.is_empty() || name.contains(char::is_whitespace) || matches!(name, "risu/free" | "openrouter/auto") { continue; }
        if context_length.is_finite() && context_length > longest {
            longest = context_length;
            winner = Some(id);
        }
    }
    winner.map(|id| id.copy(budget)).transpose()
}

pub(super) async fn lookup(config: &OpenAiConfig, limits: TransportLimits, context: &TransportContext) -> Result<Text, Failure> {
    let key = config.projected.settings.openrouter_key.as_unicode()
        .ok_or(Failure::Type { stage: Stage::Request, operation: "header-value" })?;
    let url = CATALOG.to_owned();
    #[cfg(test)]
    let url = {
        let mut target = reqwest::Url::parse(config.direct_test_url.as_deref().expect("the test must own the catalog loopback")).unwrap();
        target.set_path(reqwest::Url::parse(&url).unwrap().path());
        target.into()
    };
    let request = HttpRequestSpec {
        method: HttpMethod::Get, url,
        headers: vec![("Authorization".into(), format!("Bearer {key}")), ("Content-Type".into(), "application/json".into())],
        body: Vec::new(), response: ResponseKind::Buffered,
    };
    let opened = http::exchange(request, limits, context, http::OPENROUTER_CATALOG).await?;
    let status = opened.status;
    let failure = |category, stage, message: &str| http::diagnostic(category, stage, Some("openrouter-catalog"), Some(status),
        Some(message.encode_utf16().collect()));
    if !(200..300).contains(&status) {
        return Err(failure("http", Stage::Headers, "OpenRouter model lookup failed."));
    }
    let http::BufferedResponse::Json { data, .. } = http::read_buffered(opened, limits, context).await? else {
        return Err(failure("decode", Stage::BufferedJson, "Invalid OpenRouter model catalog."));
    };
    select(&data, &context.budget).map_err(|error| transport::at(Stage::BufferedJson, error))?
        .ok_or_else(|| failure("decode", Stage::BufferedJson, "No free OpenRouter model is available."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openrouter_ignores_invalid_prices_and_unresolved_ids() {
        let budget = Budget::new(crate::native_generation::prepare::PREPARATION_LIMITS, std::sync::Arc::default()).unwrap();
        let data = risunest_ir::json::parse_json(r#"{"data":[
            {"id":"invalid","pricing":{"prompt":"invalid","completion":0},"context_length":32000},
            {"id":"missing","pricing":{"completion":0},"context_length":32000},
            {"id":"negative","pricing":{"prompt":-1,"completion":3},"context_length":32000},
            {"id":"risu/free","pricing":{"prompt":0,"completion":0},"context_length":32000},
            {"id":"openrouter/auto","pricing":{"prompt":0,"completion":0},"context_length":32000},
            {"id":" ","pricing":{"prompt":0,"completion":0},"context_length":32000},
            {"id":"synthetic/valid","pricing":{"prompt":0,"completion":"0.000"},"context_length":8192}
        ]}"#, &budget).unwrap();
        assert!(select(&data, &budget).unwrap().unwrap().equals_ascii(b"synthetic/valid"));
    }
}
