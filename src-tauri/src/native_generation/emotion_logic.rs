use super::{
    aux_request::{self, AuxContext, AuxPlan, Overrides},
    emotion::{self, Failure},
    host_port::HostPort,
    inputs::{unsupported, PreparationError, PreparationSnapshot},
    memory_http::{Executor, Operation},
    memory_retrieval::terminal_failure,
    owner::OwnerLimits,
    preparation_effects::saved_text,
    preparation_owner, prepare, profile,
};
use crate::native_tokenizer::{GenerationCountError, GenerationCounter};
use risunest_ir::{
    chat::{PromptMessage, Role},
    provider::{FailureCategory, ProviderFailure},
    rng::Rng,
    stage::{HostReply, HostRequest, StageError, SubRequest},
    Budget, Text, Value as Ir,
};
use risunest_tokenizer::counter::google::{Answer, GoogleCloud};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};

const DEFAULT_PROMPT: &str = "From the list below, choose a word that best represents a character's outfit description, action, or emotion in their dialogue. Prioritize selecting words related to outfit first, then action, and lastly emotion. Print out the chosen word.";

pub(super) struct Plan {
    aux: AuxPlan,
    counter: GenerationCounter,
    cloud: Option<GoogleCloud>,
    prompt: String,
    user_name: Text,
    character_name: Text,
}

pub(super) fn screen(snapshot: &PreparationSnapshot, db: &Value, user_agent: &str) -> Result<Plan, PreparationError> {
    let refused = |_| unsupported("requestBudget");
    let budget = Budget::new(prepare::PREPARATION_LIMITS, Arc::default()).map_err(refused)?;
    let overrides = Overrides { max_tokens: Some(30.0), has_current_char: true, ..Default::default() };
    let aux = emotion::request_plan("emotion", overrides, snapshot, db, user_agent, &budget)?;
    let counter = profile::snapshot_counter(snapshot, &budget)?;
    let cloud = profile::google_count(snapshot, db, &budget)?;
    let prompt = prepare::stored_scalar(&db["emotionPrompt2"], &budget).and_then(|value| value.stored_text(&budget))
        .map_err(refused)?.filter(|text| text.len_units() != 0).as_ref().map_or_else(|| DEFAULT_PROMPT.to_owned(), saved_text);
    let names = prepare::names(snapshot, db, &budget)?;
    let user_name = Text::from_str(&names.user_name, &budget).map_err(refused)?;
    let character_name = Text::from_str(&names.character_name, &budget).map_err(refused)?;
    Ok(Plan { aux, counter, cloud, prompt, user_name, character_name })
}

impl Plan {
    pub(super) fn set_character_name(&mut self, name: &Text, budget: &Budget) -> Result<(), PreparationError> {
        self.character_name = name.copy(budget).map_err(|_| unsupported("requestBudget"))?;
        self.aux.set_template_names(&saved_text(name), &saved_text(&self.user_name));
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn aux_mut(&mut self) -> &mut AuxPlan { &mut self.aux }

    pub(super) fn page_calls(&self) -> bool { self.aux.needs_plugin_port() }

    pub(super) async fn run(&mut self, result: &Text, names: &[String], recent: &[String], rng: &mut (dyn Rng + Send),
        operation: &Operation, plugin_port: Option<Arc<HostPort>>) -> Result<Option<String>, Failure> {
        let (budget, cancel) = (operation.budget(), operation.cancel());
        if cancel.is_cancelled() { return Err(StageError::Cancelled.into()); }
        let bias = token_bias(&self.counter, self.cloud.as_ref(), names, recent, operation).await?;
        self.aux.set_bias(&bias, budget)?;
        let request = request(&self.prompt, names, result, rng, budget)?;
        let context = AuxContext { limits: OwnerLimits::production().transport, budget, user_name: &self.user_name,
            character_name: Some(&self.character_name), hypa_v3: false, plugin_port };
        let reply = aux_request::run(&mut self.aux, &request, context, cancel).await?;
        if cancel.is_cancelled() { return Err(StageError::Cancelled.into()); }
        match reply {
            HostReply::Llm(Ok(output)) => {
                let text = emotion::answer_text(&output).ok_or_else(|| Failure::Returned("Unexpected response type".into()))?;
                Ok(select(names, &saved_text(text)))
            }
            HostReply::Cancelled | HostReply::Llm(Err(ProviderFailure { category: FailureCategory::Cancelled, .. })) =>
                Err(StageError::Cancelled.into()),
            HostReply::Llm(Err(ProviderFailure { sdk_message: Some(message), .. })) => Err(Failure::Returned(saved_text(&message))),
            HostReply::Failed { message } => Err(StageError::Host(message.units().collect()).into()),
            HostReply::Unsupported(name) => Err(StageError::Unsupported(name).into()),
            _ => Err(StageError::Invalid("emotion-output".into()).into()),
        }
    }
}

async fn token_bias(counter: &GenerationCounter, cloud: Option<&GoogleCloud>, names: &[String], recent: &[String],
    operation: &Operation) -> Result<BTreeMap<u32, f64>, StageError> {
    let (budget, cancel) = (operation.budget(), operation.cancel());
    let mut bias = BTreeMap::new();
    let mut executor: Option<Executor> = None;
    for (index, name) in names.iter().chain(recent).enumerate() {
        if cancel.is_cancelled() { return Err(StageError::Cancelled); }
        budget.work(name.len())?;
        let mut update = |id: u32, count: u64| {
            if count == 0 { return; }
            if index < names.len() {
                bias.insert(id, 10.0);
            } else {
                let age = names.len() + recent.len() - index - 1;
                let modifier = 20.0 - age as f64 * 5.0;
                // A token belonging only to a past emotion serializes as null in logit_bias.
                let value = bias.entry(id).or_insert(f64::NAN);
                *value -= modifier * count as f64;
                if *value < -100.0 { *value = -100.0; }
            }
        };
        let text = Text::from_str(name, budget)?;
        if let Some(cloud) = cloud {
            // A count API answer represents a zero-filled array. A non-200 response uses Gemma IDs instead.
            let answer = if let Some(total) = cloud.cached(&text, budget)? { Answer::Api(total) } else {
                let HostRequest::Http(request) = cloud.request(&text, budget)? else {
                    return Err(StageError::Invalid("emotion-tokenizer".into()));
                };
                let http = match &mut executor {
                    Some(http) => http,
                    None => {
                        let limits = preparation_owner::http_limits(OwnerLimits::production().transport);
                        executor.insert(Executor::new(operation.clone(), limits).map_err(terminal_failure)?)
                    }
                };
                let reply = http.execute(request, Some(cancel)).await.map_err(terminal_failure)?;
                http.resume(reply, |reply| cloud.answer(&text, reply, budget)).map_err(terminal_failure)??
            };
            if let Answer::Api(total) = answer {
                update(0, total.length()?);
                continue;
            }
        }
        let ids = counter.model_ids(&text, budget).map_err(|error| match error {
            GenerationCountError::Stage(error) => error,
            GenerationCountError::Tokenizer(code) => StageError::Invalid(code.into()),
        })?;
        for id in ids { update(id, 1); }
    }
    Ok(bias)
}

fn request(prompt: &str, names: &[String], result: &Text, rng: &mut dyn Rng, budget: &Budget) -> Result<SubRequest, StageError> {
    let mut shuffled: Vec<_> = names.iter().map(String::as_str).collect();
    for i in (1..shuffled.len()).rev() {
        let j = (rng.random()? * (i + 1) as f64) as usize;
        shuffled.swap(i, j);
    }
    let system = format!("{prompt}\n\n list: {} \noutput only one word.", shuffled.join(", "));
    let messages = vec![
        PromptMessage::new(Role::System, Text::from_str(&system, budget)?),
        PromptMessage::new(Role::User, Text::from_str(r#""Good morning, Master! Is there anything I can do for you today?""#, budget)?),
        PromptMessage::new(Role::Assistant, Text::from_str("happy", budget)?),
        PromptMessage::new(Role::User, result.copy(budget)?),
    ];
    Ok(SubRequest { mode: Text::from_str("emotion", budget)?, messages, options: Ir::Undefined, collect_plugin_stream: false })
}

fn select(names: &[String], answer: &str) -> Option<String> {
    let whitespace = |c: char| u16::try_from(c as u32).is_ok_and(risunest_ir::text::is_whitespace);
    let comparable = |text: &str| text.replace([' ', '\n'], "").trim_matches(whitespace).to_lowercase();
    let answer = comparable(answer);
    names.iter().find(|name| comparable(name) == answer)
        .or_else(|| names.iter().find(|name| {
            let name = comparable(name);
            !name.is_empty() && answer.contains(&name)
        }))
        .or_else(|| names.iter().find(|name| *name == "neutral")).cloned()
}

#[cfg(test)]
#[tokio::test]
async fn emotion_bias_uses_google_token_ids_and_repeated_penalties() {
    use crate::native_generation::{
        inputs::effective_settings, memory_http::OPENAI_MEMORY_LOOPBACK, owner::CompatibleProvider,
        ollama_transport_tests::generation::loopback::{respond, serve, End},
    };
    use crate::persistent_store::generation::preparation_tests::{database, stored};
    use risunest_ir::rng::Tape;
    use serde_json::json;

    let data = database(&json!({
        "root": {"googleClaudeTokenizing":true, "openAIKey":"synthetic"},
        "preset": {"aiModel":"gemini-2.0-flash", "subModel":"gpt35_0125"}
    }));
    let (_directory, mut store, intent) = stored(&data);
    let snapshot = store.generation_preparation_snapshot(&intent).unwrap();
    let mut plan = screen(&snapshot, &effective_settings(&snapshot).unwrap(), "Synthetic").unwrap();
    let counts = serve(|_, _| vec![respond("200 OK", &[], vec![br#"{"totalTokens":3}"#.to_vec()], End::Finish)]).await;
    let model = serve(|_, _| vec![respond("200 OK", &[("Content-Type", "application/json")],
        vec![br#"{"choices":[{"message":{"role":"assistant","content":"unknown"}}]}"#.to_vec()], End::Finish)]).await;
    let CompatibleProvider::OpenAiCompatible(config) = plan.aux_mut().provider_mut().unwrap() else { panic!("emotion model") };
    config.set_direct_test_url(format!("{}/v1/chat/completions", model.origin));
    let operation = preparation_owner::admit(Arc::new(())).unwrap();
    let result = Text::from_str("Hello!", operation.budget()).unwrap();
    let names = [String::from("synthetic-pensive")];
    let mut rng = Tape::new(Vec::new());
    let selected = OPENAI_MEMORY_LOOPBACK.scope(url::Url::parse(&counts.origin).unwrap(),
        plan.run(&result, &names, &names, &mut rng, &operation, None)).await.unwrap();
    let body: Value = serde_json::from_slice(&model.requests()[0].body).unwrap();
    assert_eq!(body["logit_bias"], json!({"0":-50}), "Google counts supply one zero ID per token");
    assert_eq!(selected, None, "no matching emotion or neutral image");
}

#[cfg(test)]
#[test]
fn emotion_names_match_without_spaces_and_case() {
    let names = ["Very Happy", "Sad", " ", "neutral"].map(String::from);
    let chosen = |answer: &str| select(&names, answer);
    assert_eq!(chosen("very happy\n").as_deref(), Some("Very Happy"));
    assert_eq!(chosen("The emotion is SAD.").as_deref(), Some("Sad"));
    assert_eq!(chosen("unknown").as_deref(), Some("neutral"), "a blank name matches no answer");
    // An equal name wins over an earlier name that the answer only contains.
    let names = ["Sad", "Very Sad"].map(String::from);
    assert_eq!(select(&names, "Very Sad").as_deref(), Some("Very Sad"));
}
