//! Text translation with the non-LLM translators of `translator.ts` (Google, its experimental page, DeepL, DeepLX)
//! through `risunest_services::translation`, behind three commands. `translation_start` runs a `runTranslator` call to
//! its result or to a need the WebView answers, `translation_resume` takes that answer, and `translation_cancel` drops a
//! session the page gave up.
//!
//! The session cache and the Google client that answered last live here for the main page. A page start replaces both,
//! and a runtime performance profile change, which the page reports as a new cache generation, replaces the cache. The
//! page reads its own session cache, which it fills with the same live translations.

use super::{http::NativeHttp, Caps, Driver, Pool, ServiceResponse, Shared, WireReply, WireText};
use risunest_ir::budget::Budget;
use risunest_services::translation::{ByteBudgetCache, Call, Entry, ErrorMode, Outcome, Session, Settings, Translation, TranslationCache};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The largest session cache the page may ask for.
const MAX_CACHE_BYTES: usize = 64 << 20;

/// A session holds one text, its chunks and results, and one response of up to `response_bytes` with its parse. The
/// page runs fewer translations at once than `sessions`.
pub(crate) const CAPS: Caps = Caps { sessions: 16, session_bytes: 16 << 20, response_bytes: 2 << 20 };

/// The database fields a translation reads, and `navigator.userAgent`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireSettings {
    translator_type: WireText,
    translator: WireText,
    input_language: WireText,
    ai_model: WireText,
    deepl_key: WireText,
    deepl_free_api: bool,
    deeplx_url: Option<WireText>,
    deeplx_token: WireText,
    experimental_google: bool,
    user_agent: WireText,
}

impl WireSettings {
    pub(super) fn settings(&self, budget: &Budget) -> Result<Settings, risunest_ir::Error> {
        Ok(Settings {
            translator_type: self.translator_type.text(budget)?,
            translator: self.translator.text(budget)?,
            input_language: self.input_language.text(budget)?,
            ai_model: self.ai_model.text(budget)?,
            deepl_key: self.deepl_key.text(budget)?,
            deepl_free_api: self.deepl_free_api,
            deeplx_url: self.deeplx_url.as_ref().map(|url| url.text(budget)).transpose()?,
            deeplx_token: self.deeplx_token.text(budget)?,
            experimental_google: self.experimental_google,
            user_agent: self.user_agent.text(budget)?,
        })
    }
}

/// The page's cache generation, which moves on when the page drops its cache, and the byte budget of a new cache.
#[derive(Debug, Deserialize)]
pub struct WireCache {
    generation: u64,
    bytes: usize,
}

impl WireCache {
    pub(super) fn capacity(&self) -> usize { self.bytes.min(MAX_CACHE_BYTES) }
}

/// `runTranslator(text, reverse, from, target)` with the database the call reads.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranslationRequest {
    settings: WireSettings,
    text: WireText,
    reverse: bool,
    from: WireText,
    target: WireText,
    /// Whether the text is the live chat's, whose translations the session cache keeps.
    live: bool,
    /// The `throw` error mode.
    throws: bool,
    cache: WireCache,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(untagged)]
pub enum WireOutcome {
    /// The returned text, and the message `alertError` shows, in which case the text is the original.
    Returned { returned: WireText, alert: Option<WireText> },
    /// `String(error)` of what the call threw.
    Threw { threw: WireText },
}

fn outcome(outcome: Outcome) -> WireOutcome {
    match outcome {
        Outcome::Returned { text, alert } => WireOutcome::Returned { returned: WireText::of(&text), alert: alert.as_ref().map(WireText::of) },
        Outcome::Threw(message) => WireOutcome::Threw { threw: WireText::of(&message) },
    }
}

pub type TranslationResponse = ServiceResponse<WireOutcome>;

#[derive(Default)]
struct CacheState {
    /// Moves on with every page start, so the contexts of an earlier page no longer reach the cache.
    epoch: u64,
    generation: u64,
    cache: Option<ByteBudgetCache>,
}

#[derive(Clone, Default)]
struct SharedCache(Arc<Mutex<CacheState>>);

impl SharedCache {
    fn lock(&self) -> MutexGuard<'_, CacheState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A new cache when there is none or the page has dropped its own since the last call, as TS makes one.
    fn prepare(&self, wire: &WireCache) {
        let mut state = self.lock();
        if state.cache.is_none() || wire.generation > state.generation {
            state.generation = wire.generation;
            state.cache = Some(ByteBudgetCache::new(wire.capacity()));
        }
    }

    fn view(&self) -> CacheView {
        CacheView { shared: self.clone(), epoch: self.lock().epoch }
    }

    fn reset(&self) {
        let mut state = self.lock();
        state.epoch += 1;
        state.generation = 0;
        state.cache = None;
    }
}

/// The cache as the contexts of one page see it.
struct CacheView {
    shared: SharedCache,
    epoch: u64,
}

impl TranslationCache for CacheView {
    fn get(&mut self, key: &[u16]) -> Option<Vec<u16>> {
        let mut state = self.shared.lock();
        if state.epoch != self.epoch {
            return None;
        }
        state.cache.as_mut()?.get(key)
    }

    fn set(&mut self, key: Vec<u16>, value: Vec<u16>) {
        let mut state = self.shared.lock();
        if state.epoch != self.epoch {
            return;
        }
        if let Some(cache) = state.cache.as_mut() {
            cache.set(key, value);
        }
    }
}

/// The translation sessions of the main page and the context they share.
pub struct TranslationState {
    driver: Driver<Translation>,
    cache: SharedCache,
}

impl Default for TranslationState {
    fn default() -> Self {
        Self::new(NativeHttp::default())
    }
}

impl TranslationState {
    pub(crate) fn new(http: NativeHttp) -> Self {
        let cache = SharedCache::default();
        let driver = Driver::new(Session::new(Box::new(cache.view())), http, CAPS, Pool::new(CAPS.sessions * CAPS.session_bytes));
        Self { driver, cache }
    }

    /// Ends every session over the translation context, the sessions of a family that shares it included, and drops
    /// the cache and the remembered Google client, for a page that starts again.
    pub(crate) fn reset(&self) {
        self.cache.reset();
        self.driver.reset(Session::new(Box::new(self.cache.view())));
    }

    /// The context translations run over, for the driver of a family that shares it.
    pub(crate) fn context(&self) -> &Arc<Shared<Session>> {
        self.driver.shared()
    }

    pub(super) fn prepare_cache(&self, cache: &WireCache) {
        self.cache.prepare(cache);
    }

    pub(crate) async fn start(&self, request: TranslationRequest) -> TranslationResponse {
        self.prepare_cache(&request.cache);
        let driven = self.driver.start(move |budget| {
            let settings = request.settings.settings(budget)?;
            let call = Call {
                entry: Entry::RunTranslator { from: request.from.text(budget)?, target: request.target.text(budget)? },
                text: request.text.text(budget)?,
                reverse: request.reverse,
                live: request.live,
                error_mode: if request.throws { ErrorMode::Throw } else { ErrorMode::Alert },
            };
            Translation::new(&settings, call, budget)
        }).await;
        driven.respond(outcome)
    }

    pub(crate) async fn resume(&self, session: u32, reply: WireReply) -> TranslationResponse {
        self.driver.resume(session, reply).await.respond(outcome)
    }

    pub(crate) fn cancel(&self, session: u32) {
        self.driver.cancel(session);
    }
}

// The commands answer every outcome in band. An invoke rejects only when the command never ran: its arguments did not
// deserialize, or the IPC call did not reach it.
#[tauri::command]
pub async fn translation_start(state: tauri::State<'_, TranslationState>, request: TranslationRequest) -> Result<TranslationResponse, String> { let _command = risunest_ir::wait_span!("cmd:translation_start");
    Ok(Box::pin(state.start(request)).await.logged("translation_start"))
}

#[tauri::command]
pub async fn translation_resume(state: tauri::State<'_, TranslationState>, session: u32, reply: WireReply) -> Result<TranslationResponse, String> { let _command = risunest_ir::wait_span!("cmd:translation_resume");
    Ok(Box::pin(state.resume(session, reply)).await.logged("translation_resume"))
}

/// Dropping a session cannot fail, so there is nothing to log.
#[tauri::command]
pub async fn translation_cancel(state: tauri::State<'_, TranslationState>, session: u32) -> Result<(), String> { let _command = risunest_ir::wait_span!("cmd:translation_cancel");
    state.cancel(session);
    Ok(())
}

#[cfg(test)]
#[path = "translation_tests.rs"]
mod tests;
