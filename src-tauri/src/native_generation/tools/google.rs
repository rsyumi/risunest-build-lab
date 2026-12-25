//! The Google Search client stays in the MCP registry across sends, including after a cancelled handshake.

use super::{check_cancel, copy_value, json, service_error, Budget, Builtin, Call, Cancellation, Executor, Machine, McpOwner, Outcome, Pending,
    Run, Server, Settled, Step, Text, ToolsError, Value};
use crate::native_mcp::{GoogleClient, PageRequest};
use risunest_ir::rng::OsEntropy;
use risunest_services::exchange::{Need, Reply, Setting, Transport};

pub(super) struct GoogleExecutor {
    owner: McpOwner,
    // A late provider reply must never pick up the credentials of a replacement client.
    client: GoogleClient,
    cancel: Cancellation,
}

const GONE: ToolsError = ToolsError::Protocol("google-search-client");
const SETTINGS: ToolsError = ToolsError::Protocol("google-search-settings");

fn quoted(value: Text, budget: &Budget) -> Result<String, ToolsError> {
    let json = json::stringify(&Value::Text(value), budget)?.ok_or(SETTINGS)?;
    Ok(json.as_unicode().ok_or(SETTINGS)?.to_owned())
}

impl GoogleExecutor {
    pub(super) fn new(owner: McpOwner, cancel: Cancellation) -> Self {
        Self { client: owner.google_client(), owner, cancel }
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

    // One page read supplies both settings. Stage the first write until the machine gives the second, so neither
    // cancellation nor a page restart can save half a credential pair.
    async fn connect(&self, client: &GoogleClient, server: &mut Server, budget: &Budget) -> Result<Option<Text>, ToolsError> {
        let mut run = Run::new(Call::Connect);
        let mut step = run.start(server, budget).map_err(service_error)?;
        let mut loaded = None;
        let mut pending_key = None;
        loop {
            let need = match step {
                Step::Done(Outcome::Returned(_)) => return Ok(None),
                Step::Done(Outcome::Threw(message)) => return Ok(Some(message)),
                Step::Need(need) => need,
            };
            let reply = match need {
                Need::ReadSetting(Setting::GoogleSearchApiKey) => {
                    let (id, answer) = self.ask(client, PageRequest::LoadGoogleSearch).await?;
                    let pair = json::parse_json(&answer.ok_or(SETTINGS)?, budget)?;
                    let [key, engine] = pair.array().ok_or(SETTINGS)? else { return Err(SETTINGS) };
                    loaded = Some((id, copy_value(engine, 0, budget)?));
                    Reply::Setting(copy_value(key, 0, budget)?)
                }
                Need::ReadSetting(Setting::GoogleSearchEngineId) => {
                    let (_, engine) = loaded.as_mut().ok_or(SETTINGS)?;
                    Reply::Setting(std::mem::replace(engine, Value::Undefined))
                }
                Need::Prompt { message } => {
                    let (_, answer) = self.ask(client, PageRequest::Prompt { message }).await?;
                    let Value::Text(text) = json::parse_json(answer.as_deref().unwrap_or("\"\""), budget)? else { return Err(SETTINGS) };
                    Reply::Answer(text)
                }
                Need::WriteSetting { setting: Setting::GoogleSearchApiKey, value } => {
                    pending_key = Some(quoted(value, budget)?);
                    Reply::Written
                }
                Need::WriteSetting { setting: Setting::GoogleSearchEngineId, value } => {
                    let (load_id, _) = loaded.take().ok_or(SETTINGS)?;
                    let request = PageRequest::StoreGoogleSearch {
                        load_id, key: pending_key.take().ok_or(SETTINGS)?, engine: quoted(value, budget)?,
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
                    let url = reqwest::Url::parse(&http.request.url).map_err(|_| ToolsError::Protocol("google-search-url"))?;
                    check_cancel(&self.cancel)?;
                    let (mut reply, _held) = self.owner.google_http.send_private(http, budget).await?;
                    if let Reply::Http(response) = &mut reply {
                        if !(200..=299).contains(&response.status) {
                            mask_credentials(&url, &mut response.body, budget)?;
                        }
                    }
                    step = run.resume(self.lock(client).await?.as_mut().ok_or(GONE)?, reply, budget).map_err(service_error)?;
                }
                Step::Need(_) => return Err(ToolsError::Protocol("google-search-need")),
            }
        }
    }
}

// An HTTP error body is sent to the model and saved in the tool record. Mask both decoded and form-encoded
// credentials in place so even a repeated echo cannot inflate the response beyond the service limit.
fn mask_credentials(url: &reqwest::Url, body: &mut [u8], budget: &Budget) -> Result<(), ToolsError> {
    let raw = url.query().unwrap_or_default().split('&');
    for ((name, value), field) in url.query_pairs().zip(raw) {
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
    fn begin_calls(&mut self, hard_cancel: &Cancellation) { self.cancel = hard_cancel.clone(); }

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
