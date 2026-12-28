//! The Google Search client stays in the MCP registry across sends, including after a cancelled handshake.

use super::{check_cancel, copy_value, json, service_error, Budget, Builtin, Call, Cancellation, Executor, Machine, McpOwner, Outcome, Pending,
    Run, Server, Settled, Step, StopWait, Text, ToolsError, Value};
use crate::native_mcp::{GoogleClient, PageRequest};
use risunest_ir::rng::OsEntropy;
use risunest_services::exchange::{Need, Reply, Setting, Transport};
use std::time::Duration;

pub(super) struct GoogleExecutor {
    owner: McpOwner,
    // A late provider reply must never pick up the credentials of a replacement client.
    client: GoogleClient,
    cancel: Cancellation,
    stop: StopWait,
}

const GONE: ToolsError = ToolsError::Protocol("google-search-client");
const SETTINGS: ToolsError = ToolsError::Protocol("google-search-settings");

fn quoted(value: Text, budget: &Budget) -> Result<String, ToolsError> {
    let json = json::stringify(&Value::Text(value), budget)?.ok_or(SETTINGS)?;
    Ok(json.as_unicode().ok_or(SETTINGS)?.to_owned())
}

impl GoogleExecutor {
    pub(super) fn new(owner: McpOwner, cancel: Cancellation) -> Self {
        Self { client: owner.google_client(), owner, stop: StopWait::new(cancel.clone(), Duration::ZERO), cancel }
    }

    async fn lock<'a>(&self, client: &'a GoogleClient) -> Result<tokio::sync::MutexGuard<'a, Option<Server>>, ToolsError> {
        let slot = client.lock().await;
        if !self.owner.current_google(client) { return Err(GONE); }
        Ok(slot)
    }

    async fn ask(&self, client: &GoogleClient, request: PageRequest) -> Result<(u64, Option<String>), ToolsError> {
        check_cancel(&self.cancel)?;
        let (id, answer) = self.owner.ask_google(client, request).ok_or(GONE)?;
        Ok((id, answer.await.map_err(|_| GONE)?))
    }

    // One page read supplies the three settings. Stage the writes until the machine gives the last, so neither
    // cancellation nor a page restart can save a part of them.
    async fn connect(&self, client: &GoogleClient, server: &mut Server, budget: &Budget) -> Result<Option<Text>, ToolsError> {
        let mut run = Run::new(Call::Connect);
        let mut step = run.start(server, budget).map_err(service_error)?;
        let mut loaded = None;
        let (mut key_write, mut engine_write) = (None, None);
        loop {
            let need = match step {
                Step::Done(Outcome::Returned(_)) => return Ok(None),
                Step::Done(Outcome::Threw(message)) => return Ok(Some(message)),
                Step::Need(need) => need,
            };
            let reply = match need {
                Need::ReadSetting(Setting::GoogleSearchApiKey) => {
                    let (id, answer) = self.ask(client, PageRequest::LoadGoogleSearch).await?;
                    let settings = json::parse_json(&answer.ok_or(SETTINGS)?, budget)?;
                    let [key, engine, base] = settings.array().ok_or(SETTINGS)? else { return Err(SETTINGS) };
                    loaded = Some((id, copy_value(engine, 0, budget)?, copy_value(base, 0, budget)?));
                    Reply::Setting(copy_value(key, 0, budget)?)
                }
                Need::ReadSetting(setting @ (Setting::GoogleSearchEngineId | Setting::GoogleSearchBaseUrl)) => {
                    let (_, engine, base) = loaded.as_mut().ok_or(SETTINGS)?;
                    Reply::Setting(std::mem::replace(if setting == Setting::GoogleSearchEngineId { engine } else { base }, Value::Undefined))
                }
                Need::Prompt { message, default } => {
                    let (_, answer) = self.ask(client, PageRequest::Prompt { message, default }).await?;
                    let Value::Text(text) = json::parse_json(answer.as_deref().unwrap_or("\"\""), budget)? else { return Err(SETTINGS) };
                    Reply::Answer(text)
                }
                Need::WriteSetting { setting: Setting::GoogleSearchApiKey, value } => {
                    key_write = Some(quoted(value, budget)?);
                    Reply::Written
                }
                Need::WriteSetting { setting: Setting::GoogleSearchEngineId, value } => {
                    engine_write = Some(quoted(value, budget)?);
                    Reply::Written
                }
                Need::WriteSetting { setting: Setting::GoogleSearchBaseUrl, value } => {
                    let (load_id, ..) = loaded.take().ok_or(SETTINGS)?;
                    let request = PageRequest::StoreGoogleSearch {
                        load_id, key: key_write.take().ok_or(SETTINGS)?, engine: engine_write.take().ok_or(SETTINGS)?, base: quoted(value, budget)?,
                    };
                    let (_, answer) = self.ask(client, request).await?;
                    // The page keeps malformed originals intact (false). A stale snapshot has no answer.
                    if !matches!(answer.as_deref(), Some("true" | "false")) {
                        let message = Text::from_str("Error: Google Custom Search settings changed", budget)?;
                        return Err(ToolsError::Handshake(message));
                    }
                    Reply::Written
                }
                _ => return Err(SETTINGS),
            };
            step = run.resume(server, reply, budget).map_err(service_error)?;
        }
    }

    async fn run(&self, call: Call, budget: &Budget) -> Result<Settled, ToolsError> {
        let client = &self.client;
        let mut run = Run::new(call);
        let mut step = run.start(self.lock(client).await?.as_mut().ok_or(GONE)?, budget).map_err(service_error)?;
        loop {
            match step {
                Step::Done(Outcome::Returned(value)) => return Ok(Ok(value)),
                Step::Done(Outcome::Threw(text)) => return Ok(Err(text)),
                Step::Need(Need::Http(http)) if http.transport == Transport::Native => {
                    check_cancel(&self.cancel)?;
                    let (reply, _held) = match refused(&http.request.url) {
                        Some(error) => (Reply::Failed { error: Text::from_str(error, budget)? }, None),
                        None => {
                            // The parameters follow the last `?`, whatever the address holds.
                            let query = http.request.url.rsplit_once('?').map(|(_, query)| query.to_owned()).unwrap_or_default();
                            let (mut reply, held) = self.stop.answer(self.owner.google_http.send_private(http, budget)).await??;
                            if let Reply::Http(response) = &mut reply {
                                if !(200..=299).contains(&response.status) {
                                    mask_credentials(&query, &mut response.body, budget)?;
                                }
                            }
                            (reply, held)
                        }
                    };
                    step = run.resume(self.lock(client).await?.as_mut().ok_or(GONE)?, reply, budget).map_err(service_error)?;
                }
                Step::Need(_) => return Err(ToolsError::Protocol("google-search-need")),
            }
        }
    }
}

// What `new Request(url)` throws for an address it does not take. The error is sent to the model, so it leaves the URL,
// which carries the key, out.
fn refused(url: &str) -> Option<&'static str> {
    match reqwest::Url::parse(url) {
        Err(_) => Some("TypeError: Failed to parse URL"),
        Ok(url) if !url.username().is_empty() || url.password().is_some() => Some("TypeError: Request cannot be constructed from a URL that includes credentials"),
        Ok(_) => None,
    }
}

// An HTTP error body is sent to the model and saved in the tool record. Mask both decoded and form-encoded
// credentials in place so even a repeated echo cannot inflate the response beyond the service limit.
fn mask_credentials(query: &str, body: &mut [u8], budget: &Budget) -> Result<(), ToolsError> {
    for ((name, value), field) in url::form_urlencoded::parse(query.as_bytes()).zip(query.split('&')) {
        if !matches!(name.as_ref(), "key" | "cx") { continue; }
        let Some((_, encoded)) = field.split_once('=') else { continue };
        for needle in [encoded, value.as_ref(), value.trim()] {
            if needle.is_empty() { continue; }
            let mut rest = &mut *body;
            while rest.len() >= needle.len() {
                budget.work(1)?;
                if rest[0] == needle.as_bytes()[0] {
                    budget.work(needle.len())?;
                    if rest.starts_with(needle.as_bytes()) {
                        rest[..needle.len()].fill(b'*');
                        rest = &mut rest[needle.len()..];
                        continue;
                    }
                }
                rest = &mut rest[1..];
            }
        }
    }
    Ok(())
}

impl Executor for GoogleExecutor {
    fn begin_calls(&mut self, hard_cancel: &Cancellation, stop: &StopWait) {
        self.cancel = hard_cancel.clone();
        self.stop = stop.clone();
    }

    fn initialize<'a>(&'a mut self, budget: &'a Budget) -> Pending<'a, Result<bool, ToolsError>> {
        Box::pin(async move {
            let mut slot = self.lock(&self.client).await?;
            if slot.is_none() {
                let server = slot.insert(Server::new(Builtin::GoogleSearch, Box::new(OsEntropy)));
                match self.connect(&self.client, server, budget).await {
                    Ok(None) => {}
                    // A cancelled prompt leaves the client unconfigured, as in the page registry.
                    Ok(Some(message)) => return Err(ToolsError::Handshake(message)),
                    // A stale page edit or a lost answer must not block the next send from reading fresh settings.
                    Err(error) => {
                        *slot = None;
                        return Err(error);
                    }
                }
            }
            Ok(true)
        })
    }

    fn tools<'a>(&'a mut self, budget: &'a Budget) -> Pending<'a, Result<Settled, ToolsError>> {
        Box::pin(async move { self.run(Call::ListTools, budget).await })
    }

    fn call<'a>(&'a mut self, name: &'a Text, arguments: &'a Value, budget: &'a Budget) -> Pending<'a, Result<Settled, ToolsError>> {
        Box::pin(async move {
            let call = Call::CallTool { name: name.copy(budget)?, arguments: Some(copy_value(arguments, 0, budget)?) };
            self.run(call, budget).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_generation::prepare::PREPARATION_LIMITS;
    use crate::native_mcp::tests::{google_settings_page, SearchServer};
    use serde_json::{json, Value as Json};

    fn string(text: &Text) -> String { String::from_utf16_lossy(&text.units().collect::<Vec<_>>()) }

    /// One search of a send whose page has `settings` and gives `answers`: the text of the tool, or the handshake's
    /// error, and what the page stored.
    async fn search(settings: Json, answers: &[&str]) -> (Result<String, String>, Vec<[Json; 3]>) {
        let owner = McpOwner::default();
        let budget = Budget::new(PREPARATION_LIMITS, Default::default()).unwrap();
        let mut executor = GoogleExecutor::new(owner.clone(), Cancellation::new());
        let mut stored = Vec::new();
        let result = {
            let sending = async {
                match executor.initialize(&budget).await {
                    Ok(true) => {}
                    Err(ToolsError::Handshake(error)) => return Err(string(&error)),
                    _ => panic!("the handshake did not finish"),
                }
                let name = Text::from_str("google_search", &budget).unwrap();
                let arguments = json::parse_json(r#"{"query":"moon"}"#, &budget).unwrap();
                let content = executor.call(&name, &arguments, &budget).await.ok().expect("a tool result").unwrap();
                let content: Json = serde_json::from_str(&string(&json::stringify(&content, &budget).unwrap().unwrap())).unwrap();
                Ok(content[0]["text"].as_str().unwrap().to_owned())
            };
            tokio::select! {
                result = tokio::time::timeout(Duration::from_secs(60), sending) => result.expect("the search ends"),
                () = google_settings_page(&owner, &settings, answers, |settings| { stored.push(settings); true }) => unreachable!(),
            }
        };
        (result, stored)
    }

    #[tokio::test]
    async fn a_typed_address_is_stored_and_searched_and_its_errors_hide_the_key() {
        let server = SearchServer::start(403, "denied: secret-key").await;
        let address = format!("{}/v1?tenant=1", server.origin());
        let (result, stored) = search(json!([null, null, null]), &[" secret-key ", "engine", &format!(" {address} ")]).await;
        assert_eq!(result.unwrap(), "Search API error (403): denied: **********");
        assert_eq!(stored, [[json!("secret-key"), json!("engine"), json!(address)]]);
        assert_eq!(server.paths(), ["/v1?tenant=1?key=secret-key&cx=engine&q=moon&num=10&start=1&safe=active"]);
    }

    #[tokio::test]
    async fn a_stored_address_is_searched_and_another_scheme_is_refused() {
        const REFUSED: &str = "Error: Custom Search API address must start with http:// or https://";
        let server = SearchServer::start(200, "{}").await;
        let (result, stored) = search(json!(["key", "engine", format!("{}/v1", server.origin())]), &[]).await;
        assert_eq!(result.unwrap(), "No search results found for query: \"moon\"");
        assert!(stored.is_empty());
        assert_eq!(server.paths(), ["/v1?key=key&cx=engine&q=moon&num=10&start=1&safe=active"]);

        assert_eq!(search(json!(["key", "engine", "ftp://search.synthetic.test"]), &[]).await, (Err(REFUSED.to_owned()), vec![]));
        assert_eq!(search(json!([null, null, null]), &["key", "engine", "localhost:8080"]).await, (Err(REFUSED.to_owned()), vec![]));
    }

    #[tokio::test]
    async fn an_address_no_request_takes_fails_the_search_without_the_key() {
        let server = SearchServer::start(200, "{}").await;
        let with_credentials = format!("{}/v1", server.origin()).replace("//", "//user:password@");
        for (address, error) in [
            ("http://[", "Search failed: Failed to parse URL"),
            (with_credentials.as_str(), "Search failed: Request cannot be constructed from a URL that includes credentials"),
        ] {
            let (result, _) = search(json!(["secret-key", "engine", address]), &[]).await;
            assert_eq!(result.unwrap(), error);
        }
        assert!(server.paths().is_empty());
    }
}
