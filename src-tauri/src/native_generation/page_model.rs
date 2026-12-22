//! Hugging Face models (`hf:::`), which run in the page. Native code asks the page for the token ids of a text and for a
//! model's reply.

use super::{
    ollama_transport::{self as transport, Failure, Stage, TransportContext},
    provider_http as http,
};
use crate::{native_mcp::{McpOwner, PageQueue, PageRequest}, native_tokenizer::GenerationCountError};
use risunest_ir::{json, Budget, Error, Text, Value};
use std::{sync::{Arc, OnceLock}, time::Duration};

/// How long a request waits for a page to start serving. The page starts when it captures a selection with such a model.
const PAGE_START: Duration = Duration::from_secs(5);

static APP_PAGE: OnceLock<Arc<PageQueue>> = OnceLock::new();

/// The page of the app's MCP owner also serves the models.
pub(crate) fn initialize(owner: &McpOwner) { let _ = APP_PAGE.set(owner.page()); }

#[cfg_attr(not(test), allow(unused_variables))]
fn page(model: &str) -> Option<Arc<PageQueue>> {
    #[cfg(test)]
    if let Some(page) = tests::page(model) { return Some(page); }
    APP_PAGE.get().cloned()
}

enum Refusal {
    Budget(Error),
    /// The page is gone, or its answer has another form.
    Lost,
    Thrown(Text),
}

impl From<Error> for Refusal {
    fn from(error: Error) -> Self { Self::Budget(error) }
}

fn text_json(text: &Text, budget: &Budget) -> Result<String, Error> {
    let json = json::stringify(&Value::Text(text.copy(budget)?), budget)?.expect("a text has JSON");
    Ok(json.as_unicode().expect("JSON escapes lone surrogates").to_owned())
}

async fn ask(model: &str, request: PageRequest, budget: &Budget) -> Result<Value, Refusal> {
    let page = page(model).ok_or(Refusal::Lost)?;
    let answer = page.ask_serving(request, PAGE_START).await.ok_or(Refusal::Lost)?;
    let mut answer = json::parse_json(&answer, budget)?;
    if let Some(value) = answer.take(b"value", budget)? { return Ok(value); }
    match answer.take(b"error", budget)? {
        Some(Value::Text(message)) => Err(Refusal::Thrown(message)),
        _ => Err(Refusal::Lost),
    }
}

/// `tokenizeTransformers(text, model)`.
pub(crate) async fn token_ids(model: &str, text: &Text, budget: &Budget) -> Result<Vec<u32>, GenerationCountError> {
    let failed = || GenerationCountError::Tokenizer("page_model_failed".into());
    let request = PageRequest::TokenizeLocal { model: model.to_owned(), text: text_json(text, budget)? };
    // A budget carries the Stop of its run as a flag only.
    let stopped = async {
        loop {
            if let Err(error) = budget.check() { return error; }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let ids = tokio::select! { biased;
        error = stopped => return Err(error.into()),
        answer = ask(model, request, budget) => match answer {
            Ok(Value::Array(ids)) => ids,
            Err(Refusal::Budget(error)) => return Err(error.into()),
            Ok(_) | Err(Refusal::Lost | Refusal::Thrown(_)) => return Err(failed()),
        },
    };
    let ids = ids.as_slice();
    budget.work(ids.len())?;
    ids.iter().map(|id| match id { Value::Number(id) => Ok(*id as u32), _ => Err(failed()) }).collect()
}

/// [`token_ids`] for a worker thread, which waits here for the page.
pub(crate) fn token_ids_blocking(model: &str, text: &Text, budget: &Budget) -> Result<Vec<u32>, GenerationCountError> {
    let runtime = tokio::runtime::Handle::try_current().map_err(|_| GenerationCountError::Tokenizer("page_model_failed".into()))?;
    runtime.block_on(token_ids(model, text, budget))
}

/// The `generated_text` of `runTransformers(prompt, model, config)`. The page finishes a run that Stop leaves behind.
pub(super) async fn generate(model: &str, prompt: &Text, config: String, context: &TransportContext) -> Result<Text, Failure> {
    let at = |error| transport::at(Stage::Request, error);
    let thrown = |message: Vec<u16>| http::diagnostic("type", Stage::Request, Some("thrown"), None, Some(message));
    let request = PageRequest::GenerateLocal { model: model.to_owned(), prompt: text_json(prompt, &context.budget).map_err(at)?, config };
    let answer = tokio::select! { biased;
        _ = context.cancel.cancelled() => return Err(Failure::Cancelled),
        answer = ask(model, request, &context.budget) => answer,
    };
    match answer {
        Ok(Value::Text(text)) => Ok(text),
        Err(Refusal::Budget(error)) => Err(at(error)),
        Err(Refusal::Thrown(message)) => Err(thrown(message.units().collect())),
        Ok(_) | Err(Refusal::Lost) => Err(thrown("Local model request failed".encode_utf16().collect())),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use std::{collections::HashMap, sync::Mutex};
    use tokio::sync::watch;
    use uuid::Uuid;

    static PAGES: Mutex<Option<HashMap<String, Arc<PageQueue>>>> = Mutex::new(None);

    pub(super) fn page(model: &str) -> Option<Arc<PageQueue>> { PAGES.lock().unwrap().as_ref()?.get(model).cloned() }

    /// A page that serves one synthetic repository until it is dropped or its queue starts again.
    pub(crate) struct ModelPage {
        model: String,
        pub(crate) queue: Arc<PageQueue>,
        consumer: Uuid,
        requests: watch::Receiver<Vec<serde_json::Value>>,
        serving: tokio::task::JoinHandle<()>,
    }

    impl ModelPage {
        /// `answer` gets each request as the page does and returns the page's answer; `None` leaves it unanswered.
        pub(crate) fn serve(model: &str, answer: impl Fn(&serde_json::Value) -> Option<serde_json::Value> + Send + 'static) -> Self {
            let queue = Arc::new(PageQueue::default());
            assert!(PAGES.lock().unwrap().get_or_insert_default().insert(model.to_owned(), queue.clone()).is_none(), "one page for each model");
            let (page, consumer) = (queue.clone(), Uuid::new_v4());
            let (seen, requests) = watch::channel(Vec::new());
            let serving = tokio::spawn(async move {
                let mut after = 0;
                loop {
                    let batch = serde_json::to_value(page.next(consumer, after, Duration::from_secs(25)).await).unwrap();
                    match batch["state"].as_str().unwrap() { "requests" => {} "idle" => continue, _ => return }
                    after = batch["through"].as_u64().unwrap();
                    for request in batch["requests"].as_array().unwrap() {
                        seen.send_modify(|requests: &mut Vec<serde_json::Value>| requests.push(request.clone()));
                        if let Some(answer) = answer(request) { page.answer(consumer, request["id"].as_u64().unwrap(), Some(answer.to_string())); }
                    }
                }
            });
            Self { model: model.to_owned(), queue, consumer, requests, serving }
        }

        /// Answers the requests that the page has left open.
        pub(crate) fn answer_open(&self, answer: impl Fn(&serde_json::Value) -> Option<serde_json::Value>) {
            for request in self.requests.borrow().iter() {
                self.queue.answer(self.consumer, request["id"].as_u64().unwrap(), answer(request).map(|answer| answer.to_string()));
            }
        }

        /// The requests so far, without their ids.
        pub(crate) fn requests(&self) -> Vec<serde_json::Value> {
            self.requests.borrow().iter().cloned().map(|mut request| {
                request.as_object_mut().unwrap().remove("id");
                request
            }).collect()
        }

        /// Waits until the page has a request of `kind`.
        pub(crate) async fn until_asked(&self, kind: &str) {
            let mut requests = self.requests.clone();
            let asked = requests.wait_for(|requests| requests.iter().any(|request| request["kind"] == kind));
            tokio::time::timeout(Duration::from_secs(30), asked).await.expect("the page gets the request").unwrap();
        }
    }

    impl Drop for ModelPage {
        fn drop(&mut self) {
            self.serving.abort();
            PAGES.lock().unwrap().as_mut().unwrap().remove(&self.model);
        }
    }

    /// Counts a text as its words, as a synthetic page tokenizer does.
    pub(crate) fn word_ids(request: &serde_json::Value) -> Option<serde_json::Value> {
        let words = request["text"].as_str()?.split_whitespace().count();
        Some(json!({"value": (0..words).collect::<Vec<_>>()}))
    }

    #[tokio::test]
    async fn a_request_waits_for_a_page_and_leaves_with_its_run() {
        let budget = Budget::new(super::super::prepare::PREPARATION_LIMITS, Arc::default()).unwrap();
        let queue = PageQueue::default();
        let ids = |text: &[u16]| PageRequest::TokenizeLocal {
            model: "synthetic/waiting".into(), text: text_json(&Text::from_units(text, &budget).unwrap(), &budget).unwrap() };
        let page = Uuid::new_v4();
        let poll = |wait| queue.next(page, 0, wait);
        assert_eq!(queue.ask_serving(ids(&[0x61]), Duration::from_millis(1)).await, None);
        let shown = |batch| serde_json::to_string(&batch).unwrap();
        assert_eq!(shown(poll(Duration::ZERO).await), r#"{"state":"idle"}"#, "a page that starts later gets no request of before");

        // A lone surrogate reaches the page as the text has it.
        let asked = queue.ask_serving(ids(&[0x61, 0xd83d]), PAGE_START);
        let served = async {
            let batch = shown(poll(PAGE_START).await);
            queue.answer(page, 1, Some("[1]".into()));
            batch
        };
        let (answer, batch) = tokio::join!(asked, served);
        assert_eq!((answer.as_deref(), batch.as_str()), (Some("[1]"),
            r#"{"state":"requests","requests":[{"kind":"tokenizeLocal","id":1,"model":"synthetic/waiting","text":"a\ud83d"}],"through":1}"#));

        let dropped = tokio::time::timeout(Duration::from_millis(1), queue.ask_serving(ids(&[0x62]), PAGE_START)).await;
        assert!(dropped.is_err());
        assert_eq!(shown(queue.next(page, 1, Duration::ZERO).await), r#"{"state":"idle"}"#, "a stopped run leaves no request behind");
    }
}
