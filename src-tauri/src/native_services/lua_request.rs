//! The `request` call of low-level Lua scripts, whose limit all scripts of the app share.
use super::{lock, off_runtime, NativeHttp, Policy, Stop};
use risunest_ir::provider::{HttpMethod, HttpRequestSpec, ResponseKind};
use risunest_ir::{json, Budget, Limits, OwnedVec, Text, Utf8Decoder, Value};
use risunest_native_lua_experimental::ValueLimits;
use risunest_services::exchange::{HttpNeed, ReadBody, Reply, Transport, FETCH_NATIVE_IDLE_TIMEOUT_MS};
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Manager, Runtime};
use tokio::time::Instant;

#[derive(Default)]
struct Window {
    start: Option<Instant>,
    attempts: u8,
}

/// The script API allows six attempts including invalid URLs, despite its five-request diagnostic.
fn admit<R: Runtime>(app: &AppHandle<R>) -> bool {
    if app.try_state::<Mutex<Window>>().is_none() {
        app.manage(Mutex::new(Window::default()));
    }
    let state = app.state::<Mutex<Window>>();
    let mut window = lock(&state);
    let now = Instant::now();
    if window.start.is_none_or(|start| now.duration_since(start).as_millis() > 60_000) {
        window.start = Some(now);
        window.attempts = 0;
    }
    if window.attempts >= 6 { return false; }
    window.attempts += 1;
    true
}

#[cfg(test)]
pub(crate) fn set_http<R: Runtime>(app: &AppHandle<R>, http: NativeHttp) {
    assert!(app.manage(http));
}

fn error(status: u16, data: &str) -> String {
    serde_json::json!({ "status": status, "data": data }).to_string()
}

/// Debit when Lua calls request, even if the handler returns without awaiting its promise.
/// Dropping the future drops any ongoing exchange.
pub(crate) fn request<R: Runtime>(app: &AppHandle<R>, url: Option<String>) -> impl Future<Output = String> + Send + 'static {
    let allowed = admit(app);
    #[cfg(not(test))]
    let http = NativeHttp::default();
    #[cfg(test)]
    let http = app.try_state::<NativeHttp>().map(|state| state.inner().clone())
        .unwrap_or_else(|| NativeHttp::resolving(|_| panic!("missing Lua request test transport")));
    async move {
        if !allowed { return error(429, "Too many requests. you can request 5 times per minute"); }
        let Some(url) = url else { return error(400, "internal error"); };
        if url.encode_utf16().take(121).count() > 120 {
            return error(413, "URL to large. max is 120 characters");
        }
        if !url.starts_with("https://") {
            return error(400, "Only https requests are allowed");
        }
        for prefix in ["https://realm.risuai.net", "https://risuai.net", "https://risuai.xyz"] {
            if url.starts_with(prefix) {
                return error(400, &format!("request to {url} is not allowed"));
            }
        }
        // The plugin's Request constructor rejects userinfo. reqwest would turn it into an Authorization header.
        if !reqwest::Url::parse(&url).is_ok_and(|url| url.username().is_empty() && url.password().is_none()) {
            return error(400, "internal error");
        }
        fetch(http, url, ValueLimits::default().utf8_bytes).await.unwrap_or_else(|| error(400, "internal error"))
    }
}

async fn fetch(http: NativeHttp, url: String, limit: usize) -> Option<String> {
    let request = HttpRequestSpec { method: HttpMethod::Get, url, headers: Vec::new(), body: Vec::new(), response: ResponseKind::Buffered };
    let need = HttpNeed {
        request, transport: Transport::Native, max_response_bytes: limit as u64, read_body: ReadBody::Always,
        idle_timeout_ms: Some(FETCH_NATIVE_IDLE_TIMEOUT_MS),
    };
    let stop = Stop::new();
    // Hold the body, decoded data and growing JSON envelope within one request budget.
    let limits = Limits { max_json_bytes: limit, max_text_units: limit, ..Policy::FIXED_IDLE.limits(4 * limit) };
    let budget = Budget::new(limits, stop.flag.clone()).ok()?;
    let timeout = Duration::from_millis(FETCH_NATIVE_IDLE_TIMEOUT_MS);
    let http = http.for_lua();
    let (Reply::Http(response), held) = tokio::time::timeout(timeout, http.send(need, Some(timeout), &stop, &budget)).await.ok()?.ok()? else {
        return None;
    };
    off_runtime(move || {
        let data = Utf8Decoder::new().decode(&response.body, true, &budget).ok()?;
        drop(response.body);
        drop(held);
        let mut answer = Value::Object(OwnedVec::new(&budget).ok()?);
        answer.define(Text::from_str("status", &budget).ok()?, Value::Number(response.status.into()), &budget).ok()?;
        answer.define(Text::from_str("data", &budget).ok()?, Value::Text(data), &budget).ok()?;
        let encoded = json::stringify(&answer, &budget).ok()??;
        let text = encoded.as_unicode()?;
        (text.len() <= limit).then(|| text.to_owned())
    }).await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_services::tests::{Answer, Server};

    #[tokio::test(start_paused = true)]
    async fn unawaited_attempts_count_toward_the_fixed_window() {
        let app = crate::test_app::mock_app();
        let handle = app.handle();
        drop(request(handle, None));
        tokio::time::advance(Duration::from_secs(50)).await;
        for _ in 0..4 { drop(request(handle, None)); }
        assert_eq!(request(handle, None).await, r#"{"status":400,"data":"internal error"}"#);
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(request(handle, None).await,
            r#"{"status":429,"data":"Too many requests. you can request 5 times per minute"}"#);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(request(handle, None).await, r#"{"status":400,"data":"internal error"}"#);
    }

    #[tokio::test]
    async fn prefix_checks_are_literal_and_userinfo_cannot_supply_authorization() {
        let app = crate::test_app::mock_app();
        for url in ["https://realm.risuai.net.invalid", "https://risuai.net.invalid", "https://risuai.xyz.invalid"] {
            assert_eq!(request(app.handle(), Some(url.to_owned())).await,
                format!(r#"{{"status":400,"data":"request to {url} is not allowed"}}"#));
        }
        assert_eq!(request(app.handle(), Some("HTTPS://unit.invalid".into())).await,
            r#"{"status":400,"data":"Only https requests are allowed"}"#);
        assert_eq!(request(app.handle(), Some("https://user@unit.invalid".into())).await,
            r#"{"status":400,"data":"internal error"}"#);
    }

    #[tokio::test]
    async fn the_longest_allowed_url_gets_the_utf8_body_even_when_the_server_rejects_it() {
        let app = crate::test_app::mock_app();
        let server = Server::start(|request| match request.target.as_str() {
            "/body" => Answer::Respond { status: 418, body: b"\xef\xbb\xbf\"\xff\n".to_vec() },
            _ => Answer::Close,
        });
        let port = server.port;
        let base = "https://unit.invalid/";
        let url = format!("{base}{}😀", "x".repeat(118 - base.len()));
        let target = url.clone();
        set_http(app.handle(), NativeHttp::resolving(move |url| {
            let path = if url == target { "body" } else { "close" };
            format!("http://127.0.0.1:{port}/{path}")
        }));
        assert_eq!(request(app.handle(), Some(format!("{url}x"))).await,
            r#"{"status":413,"data":"URL to large. max is 120 characters"}"#);
        assert_eq!(request(app.handle(), Some(url)).await, r#"{"status":418,"data":"\"�\n"}"#);
        let received = server.received();
        let [sent] = &received[..] else { panic!("expected only the permitted request"); };
        assert_eq!(sent.method, "GET");
        assert!(sent.body.is_empty());
        assert!(!sent.headers.iter().any(|(name, _)| matches!(name.as_str(), "authorization" | "cookie" | "content-type")));
        assert_eq!(request(app.handle(), Some(base.to_owned())).await, r#"{"status":400,"data":"internal error"}"#);
    }

    #[tokio::test]
    async fn the_lua_value_limit_counts_utf8_bytes_of_the_json_reply() {
        let server = Server::start(|_| Answer::Respond { status: 200, body: "é".repeat(3492).into_bytes() });
        let port = server.port;
        let http = NativeHttp::resolving(move |_| format!("http://127.0.0.1:{port}/"));
        let url = "https://unit.invalid/";
        let encoded = fetch(http.clone(), url.into(), 7100).await.unwrap();
        assert!(encoded.len() > 7000);
        assert_eq!(fetch(http, url.into(), 7000).await, None);
    }
}
