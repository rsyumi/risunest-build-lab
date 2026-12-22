//! Token counting of the preparation.

use super::*;

pub(super) type TokenizerFailure = Arc<Mutex<Option<String>>>;

/// `tokenizeChat` under the profile's counter; a tokenizer error leaves its code in `failure`. A run whose lore, start
/// trigger or memory reads the counts also screens the counter's input limits. Text counts have no message overhead, and
/// supported tokenizer failures retain their production-boundary identity.
pub(in crate::native_generation) struct Tokens {
    pub(super) accounting: risunest_tokenizer::counter::ChatAccounting,
    pub(super) counter: GenerationCounter,
    pub(super) screen: bool,
    pub(in crate::native_generation) failure: TokenizerFailure,
    pub(super) google: Option<GoogleCount>,
}

/// `tokenizeGoogleCloud`: each text the session's answers do not cover asks the count API, and a reply other than 200
/// counts that text with the profile's Gemma counter. `waiting` tells the owner the machine's request is this count.
pub(super) struct GoogleCount { pub(super) cloud: Arc<GoogleCloud>, pub(super) pending: Option<CountQueue>, pub(super) waiting: Arc<AtomicBool> }

// The texts of one count, each with the tokens TS adds after it; the front one is with the host once requested. `media`
// holds the `tokenizeMultiModal` terms TS adds after the text counts.
pub(super) struct CountQueue { texts: VecDeque<(Text, u32)>, total: u32, media: Vec<f64> }

// Lua and v2Tokenize count raw text with the base model, cloud memo and Gemma fallback of the prompt.
pub(in crate::native_generation) fn script_counter(snapshot: &PreparationSnapshot, budget: &Budget) -> Result<Tokens, PreparationError> {
    let google = profile::google_count(snapshot, &snapshot.root, budget)?
        .map(|cloud| GoogleCount { cloud: Arc::new(cloud), pending: None, waiting: Arc::default() });
    Ok(Tokens { accounting: Default::default(), counter: profile::snapshot_counter(snapshot, budget)?, screen: true,
        failure: TokenizerFailure::default(), google })
}

fn tokenizer_failure(failure: &TokenizerFailure, code: String) -> StageError {
    *failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(code);
    invalid("tokenizer")
}

// `total` with the `media` terms added in f64, in order, as TS adds them. A total a count cannot hold, below 0 or above
// `u32::MAX`, is `Invalid("token-count")`.
fn with_media(total: u32, media: impl IntoIterator<Item = f64>) -> Result<u32, StageError> {
    let total = media.into_iter().fold(f64::from(total), |total, term| total + term);
    if (0.0..=f64::from(u32::MAX)).contains(&total) { Ok(total as u32) } else { Err(invalid("token-count")) }
}

impl Tokens {
    fn failed(&self, error: GenerationCountError) -> StageError {
        match error {
            GenerationCountError::Stage(error) => error,
            GenerationCountError::Tokenizer(code) => tokenizer_failure(&self.failure, code),
        }
    }

    fn encode(&self, text: &Text, budget: &Budget) -> Result<u32, StageError> {
        self.counter.evaluate(text, budget, self.screen).map_err(|error| self.failed(error))
    }

    /// The count of one text for a task that must not hold its thread while the page counts.
    pub(in crate::native_generation) async fn count_text(&mut self, text: &Text, budget: &Budget) -> Result<Step<u32>, StageError> {
        if !self.counter.in_page() { return self.count(TokenInput::Text(text), budget); }
        let ids = self.counter.model_ids_async(text, budget).await.map_err(|error| self.failed(error))?;
        Ok(Step::Done(ids.len() as u32))
    }

    // `tokenizeMultiModal` of each of the message's `multimodals`, in order.
    fn media<'a>(&'a self, message: &'a PromptMessage) -> impl Iterator<Item = f64> + 'a {
        message.multimodals.iter().flatten().map(move |data| risunest_tokenizer::counter::multimodal_tokens(&self.accounting, data))
    }

    // Counts the queued texts until one needs the count API.
    fn advance(&mut self, mut queue: CountQueue, budget: &Budget) -> Result<Step<u32>, StageError> {
        let google = self.google.as_mut().ok_or_else(|| invalid("resume"))?;
        while let Some((text, extra)) = queue.texts.front() {
            budget.work(1)?;
            let Some(total) = google.cloud.cached(text, budget)? else {
                let request = google.cloud.request(text, budget)?;
                google.pending = Some(queue);
                google.waiting.store(true, Ordering::Release);
                return Ok(Step::NeedsHost(request));
            };
            let count = u32::try_from(total.length()?).map_err(|_| invalid("token-count"))?;
            queue.total = queue.total.saturating_add(count).saturating_add(*extra);
            queue.texts.pop_front();
        }
        with_media(queue.total, queue.media).map(Step::Done)
    }
}
impl TokenCounter for Tokens {
    fn count(&mut self, input: TokenInput<'_>, budget: &Budget) -> Result<Step<u32>, StageError> {
        if let Some(google) = &self.google {
            if google.pending.is_some() { return Err(invalid("token-counter-busy")); }
            let mut queue = CountQueue { texts: VecDeque::new(), total: 0, media: Vec::new() };
            match input {
                TokenInput::Text(text) => queue.texts.push_back((text.copy(budget)?, 0)),
                TokenInput::Message(message) => {
                    queue.total = self.accounting.additional_tokens;
                    queue.texts.push_back((message.content.copy(budget)?, 0));
                    if let Some(name) = message.name.as_ref().filter(|name| self.accounting.use_name && name.len_units() != 0) {
                        queue.texts.push_back((name.copy(budget)?, 1));
                    }
                    queue.media = self.media(message).collect();
                }
                TokenInput::Messages(_) => return Err(invalid("token-input")),
            }
            return self.advance(queue, budget);
        }
        let message = match input {
            TokenInput::Text(text) => return self.encode(text, budget).map(Step::Done),
            TokenInput::Message(message) => message,
            TokenInput::Messages(_) => return Err(invalid("token-input")),
        };
        let mut total = self.accounting.additional_tokens.saturating_add(self.encode(&message.content, budget)?);
        if let Some(name) = message.name.as_ref().filter(|name| self.accounting.use_name && name.len_units() != 0) {
            total = total.saturating_add(self.encode(name, budget)?).saturating_add(1);
        }
        with_media(total, self.media(message)).map(Step::Done)
    }
    fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<u32>, StageError> {
        let google = self.google.as_mut().ok_or_else(|| invalid("resume"))?;
        let mut queue = google.pending.take().ok_or_else(|| invalid("resume"))?;
        google.waiting.store(false, Ordering::Release);
        let (text, extra) = queue.texts.pop_front().ok_or_else(|| invalid("resume"))?;
        let count = match google.cloud.answer(&text, reply, budget) {
            Ok(Answer::Api(total)) => u32::try_from(total.length()?).map_err(|_| invalid("token-count"))?,
            Ok(Answer::Gemma) => self.encode(&text, budget)?,
            // A failed `fetch` throws out of `encode`.
            Err(StageError::Host(_)) => return Err(tokenizer_failure(&self.failure, "google_count_failed".into())),
            Err(error) => return Err(error),
        };
        queue.total = queue.total.saturating_add(count).saturating_add(extra);
        self.advance(queue, budget)
    }
}
