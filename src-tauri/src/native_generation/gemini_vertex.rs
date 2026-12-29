use super::{http, provider_error, transport, BuildError, DiagnosticSecrets, Failure, GeminiConfig, Stage, Text, TransportContext, TransportLimits};
use risunest_ir::clock::{Clock, System};
use risunest_providers::google::{project::VertexCredentials, token::{self, TokenPlan}};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};

struct CachedToken {
    value: String,
    expires_ms: i64,
}

type Slot = Arc<tokio::sync::Mutex<Option<CachedToken>>>;

// Keep only the current account. Concurrent sends share its mint without blocking a different account.
fn slot(config: &GeminiConfig, credentials: &VertexCredentials) -> Slot {
    static CACHE: Mutex<Option<([u8; 32], Slot)>> = Mutex::new(None);
    let mut digest = Sha256::new();
    for field in [&credentials.client_email, &credentials.private_key, &config.projected.settings.project_id] {
        digest.update(field.len_units().to_le_bytes());
        for unit in field.units() { digest.update(unit.to_le_bytes()); }
    }
    #[cfg(test)]
    if let Some(origin) = &config.origin { digest.update(origin.as_bytes()); }
    let identity: [u8; 32] = digest.finalize().into();
    let mut cache = CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((key, slot)) = &*cache {
        if *key == identity { return slot.clone(); }
    }
    let slot = Slot::default();
    *cache = Some((identity, slot.clone()));
    slot
}

impl GeminiConfig {
    #[cfg(test)]
    pub(in crate::native_generation) fn set_test_time_ms(&mut self, now_ms: i64) { self.test_time_ms = Some(now_ms); }

    fn now_ms(&self) -> i64 {
        #[cfg(test)]
        if let Some(now_ms) = self.test_time_ms { return now_ms; }
        System.now_ms() as i64
    }

    pub(super) async fn bearer(&self, credentials: &VertexCredentials, limits: TransportLimits, context: &TransportContext,
        allow_retry: &mut bool) -> Result<Text, Failure> {
        let budget = &context.budget;
        let at = |error| transport::at(Stage::Request, error);
        let failure = |message: &str| http::diagnostic("decode", Stage::Request, None, None, Some(message.encode_utf16().collect()));
        let slot = slot(self, credentials);
        let mut cached = tokio::select! { biased;
            _ = context.cancel.cancelled() => return Err(Failure::Cancelled),
            guard = slot.lock() => guard,
        };
        let expires = cached.as_ref().map_or(f64::NEG_INFINITY, |token| token.expires_ms as f64);
        match token::plan(expires, self.now_ms(), &credentials.client_email, &credentials.private_key) {
            TokenPlan::Cached => {
                let token = cached.as_ref().expect("only a minted token has an expiry");
                return Text::from_str(&token.value, budget).map_err(at);
            }
            TokenPlan::Missing => {
                *allow_retry = true;
                return Err(failure(token::MISSING_CREDENTIALS));
            }
            TokenPlan::Mint => {}
        }

        let spec = token::token_request(&credentials.client_email, &credentials.private_key, self.now_ms(), budget)
            .map_err(|error| match error {
                BuildError::Budget(error) => at(error),
                BuildError::Thrown(text) => failure(text.as_unicode().unwrap_or("Invalid Vertex credentials")),
                _ => failure("Failed to sign the Vertex token request. Check the private key."),
            })?;
        let assertion = std::str::from_utf8(&spec.body).ok().and_then(|form| form.split_once("&assertion="))
            .map(|(_, jwt)| jwt).ok_or_else(|| failure("Invalid Vertex token request"))?;
        let secrets = DiagnosticSecrets::for_credential(Some(assertion), budget)?;
        #[cfg(test)]
        let spec = self.test_target(spec);
        let opened = http::exchange(spec, limits, context, http::VERTEX_TOKEN_SOURCE).await?;
        let status = opened.status;
        let body = http::read_body_text(opened, limits, context).await?;
        let bytes = body.as_unicode().expect("the network UTF-8 decoder produces Unicode").as_bytes();
        let minted = token::read_token(Ok((status, bytes)), self.now_ms(), budget)
            .map_err(|error| match error {
                BuildError::Unsupported(_) => failure("Invalid Vertex access token response"),
                other => provider_error(other, Stage::BufferedJson, Some(status), &secrets, budget),
            })?;
        let value = minted.token.as_unicode().ok_or_else(|| failure("Invalid Vertex access token response"))?;
        if value.len() <= limits.decode.max_header_bytes {
            *cached = Some(CachedToken { value: value.to_owned(), expires_ms: minted.expires_ms });
        }
        Ok(minted.token)
    }
}
