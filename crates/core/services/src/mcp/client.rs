//! The steps of `MCPClient`: `request`, `connectSSE`, `handshake`, `getToolList`, `callTool` and `destroy`, and the
//! stdio start and output handler of `initializeMCPs`, each as the TS code runs it.

use super::runtime::{BodyItem, Boxed, Ctx, Delivery, Head, IdKey, State, WriteEnd, STOPPED};
use super::{oauth, Call};
use crate::exchange::{HttpNeed, ServiceError, Transport};
use crate::fetch::header_value;
use crate::js::{self, lossy, read, starts_with, thrown, to_string, trim, utf16, Fault, Js, Units};
use risunest_ir::budget::Charge;
use risunest_ir::provider::{HttpMethod, HttpRequestSpec, ResponseKind};
use risunest_ir::{json, Budget, Error, OwnedVec, Text, Utf8Decoder, Value};
use risunest_url::{FetchTarget, Url};

pub(super) const LATEST: &str = "2025-03-26";
const LEGACY: &str = "2024-11-05";

fn protocol() -> Fault { ServiceError::Protocol("mcp-delivery").into() }

pub(super) fn text(value: &str, budget: &Budget) -> Result<Value, Error> { Ok(Value::Text(Text::from_str(value, budget)?)) }

pub(super) fn text_units(value: &[u16], budget: &Budget) -> Result<Value, Error> { Ok(Value::Text(Text::from_units(value, budget)?)) }

/// An object literal: members in the order given, each key once.
pub(super) fn object(members: Vec<(&str, Value)>, budget: &Budget) -> Result<Value, Error> {
    let mut properties = OwnedVec::new(budget)?;
    for (key, value) in members { properties.push((Text::from_str(key, budget)?, value))?; }
    Ok(Value::Object(properties))
}

fn array(items: Vec<Value>, budget: &Budget) -> Result<Value, Error> {
    let mut values = OwnedVec::new(budget)?;
    for item in items { values.push(item)?; }
    Ok(Value::Array(values))
}

pub(super) fn copy(value: &Value, budget: &Budget) -> Result<Value, Error> { risunest_ir::chat::copy_value(value, 0, budget) }

/// The value a read gave, as one the client keeps.
pub(super) fn owned(value: Js<'_>, budget: &Budget) -> Result<Value, Error> {
    match value {
        Js::Undefined => Ok(Value::Undefined),
        Js::Value(value) => copy(value, budget),
        Js::Number(number) => Ok(Value::Number(number)),
        Js::Unit(unit) => text_units(&[unit], budget),
    }
}

/// `base?.[key]`.
pub(super) fn optional<'a>(base: Js<'a>, key: &str, budget: &Budget) -> Result<Js<'a>, Fault> {
    match base {
        Js::Undefined | Js::Value(Value::Undefined | Value::Null) => Ok(Js::Undefined),
        other => read(other, key, budget),
    }
}

/// `JSON.stringify(value)`.
pub(super) fn stringify(value: &Value, budget: &Budget) -> Result<Option<String>, Error> {
    Ok(json::stringify(value, budget)?.map(|text| lossy(&js::units(&text))))
}

/// A response head and the request it answers.
pub(super) struct Response {
    pub(super) request: u64,
    pub(super) status: u16,
    head: Head,
}

impl Response {
    /// `response.headers.get(name)`.
    fn header(&self, name: &str) -> Option<String> { self.head.headers.header(name) }
}

/// `fetchNative(url, { method, headers, body })` on the native client. `String(url)` is the URL; `new Request`
/// rejects a URL it cannot parse, one with credentials and a header value `fetch` refuses, and `fetch` a scheme the
/// HTTP plugin refuses, before anything is sent. A `data:` URL goes to the transport as it is.
pub(super) async fn fetch(ctx: &Ctx, url: &[u16], method: HttpMethod, headers: &[(&str, Units)], body: Option<Vec<u8>>, kind: ResponseKind) -> Result<Response, Fault> {
    let source = lossy(url);
    let (url, refused) = match Url::parse_in(&source, None, &ctx.budget())? {
        Err(_) => return Err(thrown(&format!("TypeError: Failed to parse URL from {source}"))),
        Ok(url) if url.has_credentials() => return Err(thrown(&format!("TypeError: Request cannot be constructed from a URL that includes credentials: {source}"))),
        Ok(url) => (url.href().to_owned(), url.fetch_target() == FetchTarget::Refused),
    };
    let mut wire = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        let Some(value) = header_value(value) else { return Err(thrown("TypeError: Invalid header value")) };
        wire.push(((*name).to_owned(), value));
    }
    if refused { return Err(thrown("TypeError: Unsupported URL scheme")); }
    let body = body.unwrap_or_default();
    ctx.budget().work(url.len() + body.len() + 1)?;
    let need = HttpNeed { request: HttpRequestSpec { method, url, headers: wire, body, response: kind }, transport: Transport::Native, max_response_bytes: u64::MAX, read_body: crate::exchange::ReadBody::Always, idle_timeout_ms: Some(crate::exchange::FETCH_NATIVE_IDLE_TIMEOUT_MS) };
    let (request, cell) = ctx.with(|state| state.send(need));
    match ctx.wait(cell).await {
        Delivery::Head(head) => Ok(Response { request, status: head.headers.status, head }),
        Delivery::Rejected(error) => Err(Fault::Thrown(error)),
        _ => Err(protocol()),
    }
}

/// `await response.json()`.
pub(super) async fn read_json(ctx: &Ctx, response: &Response) -> Result<Value, Fault> {
    let mut bytes = Vec::new();
    let mut held: Vec<Charge> = Vec::new();
    if ctx.with(|state| state.claim(response.request)) {
        loop {
            match ctx.body(response.request).await {
                BodyItem::Data(chunk, charge) => {
                    bytes.extend_from_slice(&chunk);
                    held.push(charge);
                }
                BodyItem::End => break,
                BodyItem::Failed(error) => return Err(Fault::Thrown(error)),
            }
        }
    }
    js::response_json(&bytes, &ctx.budget())
}

/// `this.connectSSE(response.body, abortController)`: the stream runs as its own task until it ends or fails. `false`
/// for a response without a body, whose stream is closed from the start.
fn connect_sse(ctx: &Ctx, request: u64) -> bool {
    let reader = ctx.clone();
    ctx.with(|state| {
        if !state.claim(request) { return false; }
        state.client.sses.push(request);
        state.spawn(Box::pin(async move {
            let result = read_stream(&reader, request).await;
            reader.with(|state| match result {
                Ok(()) | Err(Fault::Thrown(_)) => state.stream_closed(request),
                Err(Fault::Stop(error)) => state.fail(error),
            });
        }));
        true
    })
}

/// `buffer.replace(/\r\n/g, "\n").replace(/\r(?!$)/g, "\n")`: a line ends with CRLF, CR or LF, and a CR at the end of
/// the buffer stays until the next chunk shows whether an LF follows it.
fn join_line_ends(buffer: &mut Units) {
    let mut kept = 0;
    for index in 0..buffer.len() {
        let mut unit = buffer[index];
        if unit == 0x0d {
            match buffer.get(index + 1) {
                Some(&0x0a) => continue,
                Some(_) => unit = 0x0a,
                None => {}
            }
        }
        buffer[kept] = unit;
        kept += 1;
    }
    buffer.truncate(kept);
}

/// `buffer.split("\n\n")` with the last piece kept as the buffer.
fn take_parts(buffer: &mut Units) -> Vec<Units> {
    let mut parts = Vec::new();
    let (mut start, mut index) = (0, 0);
    while index + 1 < buffer.len() {
        if buffer[index] == 0x0a && buffer[index + 1] == 0x0a {
            parts.push(buffer[start..index].to_vec());
            index += 2;
            start = index;
        } else {
            index += 1;
        }
    }
    buffer.drain(..start);
    parts
}

/// The reader loop of `connectSSE`: the stream is decoded as UTF-8 and never flushed, and the text before the last
/// blank line is handled one event at a time, so a ping holds the events after it until its reply has been sent.
async fn read_stream(ctx: &Ctx, request: u64) -> Result<(), Fault> {
    let mut decoder = Utf8Decoder::new();
    let mut buffer: Units = Vec::new();
    // The buffer and the events taken from it, charged before the buffer grows.
    let mut _held: Option<Charge> = None;
    loop {
        let (bytes, chunk) = match ctx.body(request).await {
            BodyItem::Data(bytes, charge) => (bytes, charge),
            BodyItem::End => return Ok(()),
            BodyItem::Failed(error) => return Err(Fault::Thrown(error)),
        };
        let budget = ctx.budget();
        let decoded = decoder.decode(&bytes, false, &budget)?;
        drop((bytes, chunk));
        let grown = budget.reserve_owned((buffer.len() + decoded.len_units()) * 2)?;
        buffer.extend(decoded.units());
        drop(decoded);
        _held = Some(grown);
        budget.work(buffer.len() + 1)?;
        join_line_ends(&mut buffer);
        let parts = take_parts(&mut buffer);
        for part in parts { handle_event(ctx, part).await?; }
    }
}

async fn handle_event(ctx: &Ctx, part: Units) -> Result<(), Fault> {
    let budget = ctx.budget();
    let mut data: Units = Vec::new();
    let mut event: &[u16] = &[];
    for line in part.split(|&unit| unit == 0x0a) {
        if starts_with(line, "data:") {
            // One space after the colon belongs to the field.
            let value = &line[5..];
            data.extend_from_slice(if value.first() == Some(&0x20) { &value[1..] } else { value });
            data.push(0x0a);
        } else if starts_with(line, "event:") {
            event = trim(&line[6..]);
        }
    }
    let data = trim(&data);
    if data.is_empty() { return Ok(()); }
    if event == utf16("endpoint").as_slice() {
        let message = object(vec![
            ("jsonrpc", text("2.0", &budget)?), ("id", text("connected", &budget)?),
            ("result", object(vec![("endpoint", text_units(data, &budget)?)], &budget)?),
        ], &budget)?;
        ctx.with(|state| state.dispatch(message))?;
        return Ok(());
    }
    // `JSON.parse` and the `id` read run inside a `try` that ignores what they throw.
    let parsed = match json::parse_json_text(&Text::from_units(data, &budget)?, &budget) {
        Ok(parsed) => parsed,
        Err(Error::Syntax { .. }) => return Ok(()),
        Err(other) => return Err(other.into()),
    };
    if matches!(parsed, Value::Null) { return Ok(()); }
    let key = IdKey::of_message(&parsed, &budget)?;
    if ctx.with(|state| state.is_done(&key)) { return Ok(()); }
    let ping = matches!(read(Js::Value(&parsed), "method", &budget)?, Js::Value(Value::Text(method)) if method.equals_ascii(b"ping"));
    if ping {
        let id = owned(read(Js::Value(&parsed), "id", &budget)?, &budget)?;
        let result = object(Vec::new(), &budget)?;
        request(ctx.clone(), "response", result, Options { notifications: true, ..Options::default() }, Some(id)).await?;
        ctx.with(|state| state.done(key))?;
        return Ok(());
    }
    ctx.with(|state| {
        state.dispatch(parsed)?;
        state.done(key)
    })?;
    Ok(())
}

#[derive(Clone, Copy, Default)]
pub(super) struct Options {
    pub(super) notifications: bool,
    /// `initMethod: 'init'`.
    pub(super) init: bool,
    /// The client connected again for this message.
    reconnected: bool,
}

/// What `request` resolves with: the JSON-RPC message and `http.status`.
pub(super) struct Rpc {
    pub(super) rpc: Value,
    pub(super) status: u16,
}

fn internal_error(budget: &Budget) -> Result<Rpc, Fault> {
    let error = object(vec![("code", Value::Number(500.0)), ("message", text("Internal Error", budget)?)], budget)?;
    let rpc = object(vec![("jsonrpc", text("2.0", budget)?), ("id", text("", budget)?), ("error", error)], budget)?;
    Ok(Rpc { rpc, status: 500 })
}

/// The answer to a request whose event stream ended before it.
fn connection_closed(id: Value, status: u16, budget: &Budget) -> Result<Rpc, Fault> {
    let error = object(vec![("code", Value::Number(-32000.0)), ("message", text("Connection closed", budget)?)], budget)?;
    let rpc = object(vec![("jsonrpc", text("2.0", budget)?), ("id", id), ("error", error)], budget)?;
    Ok(Rpc { rpc, status })
}

/// `request(method, params, options)`. `supplied` is `options.id`; without one, or with `null`, the id is a fresh
/// `v4()`.
pub(super) fn request(ctx: Ctx, method: &'static str, params: Value, options: Options, supplied: Option<Value>) -> Boxed<Result<Rpc, Fault>> {
    Box::pin(async move {
        let budget = ctx.budget();
        let (url, endpoint, stream, session, token, stdio) = ctx.with(|state| {
            let client = &state.client;
            (client.sse_endpoint.clone().unwrap_or_else(|| client.url.clone()), client.sse_endpoint.clone(), client.sse_endpoint_stream,
                client.session_id.clone(), client.access_token.clone(), client.stdio.is_some())
        });
        let legacy = endpoint.is_some();
        let id = match &supplied {
            Some(id) if !matches!(id, Value::Undefined | Value::Null) => copy(id, &budget)?,
            _ => text_units(&ctx.with(State::uuid)?, &budget)?,
        };
        let response = method == "response";
        let id_json = stringify(&id, &budget)?.unwrap_or_default();
        let mut body = String::from("{\"jsonrpc\":\"2.0\"");
        if response {
            body.push_str(",\"id\":");
            body.push_str(&id_json);
            if let Some(result) = stringify(&params, &budget)? {
                body.push_str(",\"result\":");
                body.push_str(&result);
            }
        } else {
            if !options.notifications {
                body.push_str(",\"id\":");
                body.push_str(&id_json);
            }
            body.push_str(",\"method\":\"");
            body.push_str(method);
            body.push('"');
            if !options.notifications && params.truthy() {
                if let Some(params) = stringify(&params, &budget)? {
                    body.push_str(",\"params\":");
                    body.push_str(&params);
                }
            }
        }
        body.push('}');
        budget.work(body.len() + 1)?;
        // `body.id` after a notification's id was deleted.
        let sent_id = !(options.notifications && !response);
        let key = if sent_id { IdKey::of(&id) } else { IdKey::Undefined };

        if stdio {
            if ctx.with(|state| state.client.destroyed) { return Err(thrown(STOPPED)); }
            body.push('\n');
            if !sent_id {
                // A notification has no reply. The write itself completes the handshake.
                return match stdio_write(&ctx, body.into_bytes()).await {
                    Ok(()) => Ok(Rpc { rpc: Value::Undefined, status: 200 }),
                    Err(Fault::Thrown(_)) => Err(thrown("Error: Failed to send stdio MCP notification")),
                    Err(stop) => Err(stop),
                };
            }
            let cell = ctx.with(|state| state.listen_stdio(key))?;
            ctx.with(|state| state.write(body.into_bytes(), WriteEnd::Reject(cell)));
            return match ctx.wait(cell).await {
                Delivery::Message(rpc) => Ok(Rpc { rpc, status: 200 }),
                Delivery::Rejected(error) => Err(Fault::Thrown(error)),
                _ => Err(protocol()),
            };
        }

        let accept = if legacy { "*/*" } else { "application/json, text/event-stream" };
        let mut headers = vec![("Content-Type", utf16("application/json")), ("Accept", utf16(accept))];
        let in_session = session.as_ref().is_some_and(|session| !session.is_empty());
        if let Some(session) = session.clone().filter(|_| in_session) { headers.push(("Mcp-Session-Id", session)); }
        if let Some(token) = &token {
            let mut authorization = utf16("Bearer ");
            authorization.extend(token);
            headers.push(("Authorization", authorization));
        }
        let waiter = if legacy && !options.notifications { Some(ctx.with(|state| state.listen(key.clone(), stream))?) } else { None };
        let fetched = match fetch(&ctx, &url, HttpMethod::Post, &headers, Some(body.into_bytes()), ResponseKind::Sse).await {
            Ok(fetched) => fetched,
            Err(fault) => {
                if let Some(cell) = waiter { ctx.with(|state| state.forget(cell)); }
                return match fault {
                    Fault::Thrown(_) => internal_error(&ctx.budget()),
                    stop => Err(stop),
                };
            }
        };
        let budget = ctx.budget();
        let status = fetched.status;
        if options.notifications && ctx.with(|state| state.client.sse_endpoint.is_some()) {
            // No caller reads the message of a notification.
            let rpc = object(vec![("jsonrpc", text("2.0", &budget)?), ("id", if sent_id { copy(&id, &budget)? } else { Value::Undefined }), ("result", Value::Null)], &budget)?;
            return Ok(Rpc { rpc, status });
        }
        if waiter.is_some() && status > 299 {
            let data = object(vec![("method", text(method, &budget)?), ("params", copy(&params, &budget)?)], &budget)?;
            let error = object(vec![("code", Value::Number(f64::from(status))), ("message", text_units(&fetched.head.status_text, &budget)?), ("data", data)], &budget)?;
            let message = object(vec![("jsonrpc", text("2.0", &budget)?), ("id", copy(&id, &budget)?), ("error", error)], &budget)?;
            ctx.with(|state| state.dispatch(message))?;
        }
        let refused = ((in_session || legacy) && status == 404) || (token.is_some() && status == 401);
        if refused && !options.reconnected && !(legacy && options.init) {
            ctx.with(|state| {
                if let Some(cell) = waiter { state.forget(cell); }
                // Another request may already have started over.
                let client = &state.client;
                if client.session_id == session && client.access_token == token && client.sse_endpoint == endpoint { reset(state); }
            });
            // A new session or access token comes from a new handshake.
            if !options.init && !options.notifications {
                match check_handshake(&ctx).await {
                    Ok(()) => {}
                    Err(Fault::Thrown(_)) => return internal_error(&ctx.budget()),
                    Err(stop) => return Err(stop),
                }
            }
            return request(ctx, method, params, Options { reconnected: true, ..options }, supplied).await;
        }
        if let Some(cell) = waiter {
            return match ctx.wait(cell).await {
                Delivery::Message(rpc) => Ok(Rpc { rpc, status: 200 }),
                Delivery::Closed => connection_closed(id, 200, &ctx.budget()),
                _ => Err(protocol()),
            };
        }
        if options.init {
            if let Some(session) = fetched.header("Mcp-Session-Id") {
                ctx.with(|state| state.client.session_id = Some(utf16(&session)));
            }
        }
        let content_type = fetched.header("Content-Type").unwrap_or_default();
        if content_type.contains("text/event-stream") {
            let id = if sent_id { id } else { Value::Undefined };
            if !connect_sse(&ctx, fetched.request) { return connection_closed(id, status, &budget); }
            let cell = ctx.with(|state| state.listen(key, Some(fetched.request)))?;
            return match ctx.wait(cell).await {
                Delivery::Message(rpc) => Ok(Rpc { rpc, status }),
                Delivery::Closed => connection_closed(id, status, &ctx.budget()),
                _ => Err(protocol()),
            };
        }
        if !content_type.contains("application/json") {
            let data = object(vec![("contentType", text(&content_type, &budget)?)], &budget)?;
            let error = object(vec![("code", Value::Number(-32603.0)), ("message", text("Invalid Content-Type", &budget)?), ("data", data)], &budget)?;
            let id = if sent_id { copy(&id, &budget)? } else { Value::Undefined };
            let rpc = object(vec![("jsonrpc", text("2.0", &budget)?), ("id", id), ("error", error)], &budget)?;
            return Ok(Rpc { rpc, status });
        }
        match read_json(&ctx, &fetched).await {
            Ok(rpc) => Ok(Rpc { rpc, status }),
            Err(Fault::Thrown(_)) => internal_error(&ctx.budget()),
            Err(stop) => Err(stop),
        }
    })
}

/// `reset()`: forgets the session, so that the next use connects again.
fn reset(state: &mut State) {
    state.client.initialized = false;
    state.client.session_id = None;
    state.client.access_token = None;
    state.client.sse_endpoint = None;
    state.client.sse_endpoint_stream = None;
    for request in std::mem::take(&mut state.client.sses) { state.abort(request); }
    state.client.sse_id_done.clear();
}

/// `destroy()`.
fn destroy(state: &mut State) {
    state.client.destroyed = true;
    reset(state);
    state.abort_open();
    state.stop_stdio();
}

fn initialize_params(ctx: &Ctx, budget: &Budget) -> Result<Value, Error> {
    let version = ctx.with(|state| state.client.protocol_version);
    let client_info = object(vec![("name", text("RS-MCP-CLIENT", budget)?), ("version", text("1.0.0", budget)?)], budget)?;
    object(vec![("protocolVersion", text(version, budget)?), ("capabilities", object(Vec::new(), budget)?), ("clientInfo", client_info)], budget)
}

/// `new URL(url).origin`.
pub(super) fn origin(url: &[u16], budget: &Budget) -> Result<String, Fault> {
    match Url::parse_in(&lossy(url), None, budget)? {
        Ok(url) => Ok(url.origin()),
        Err(_) => Err(thrown("TypeError: Invalid URL")),
    }
}

/// `checkHandshake()`: runs a handshake unless the client is initialized. Calls that come while one runs share it.
fn check_handshake(ctx: &Ctx) -> Boxed<Result<(), Fault>> {
    let ctx = ctx.clone();
    Box::pin(async move {
        if ctx.with(|state| state.client.initialized) { return Ok(()); }
        let joined = ctx.with(|state| {
            if state.client.connecting.is_none() {
                state.client.connecting = Some(Vec::new());
                return None;
            }
            let cell = state.cell();
            if let Some(waiting) = state.client.connecting.as_mut() { waiting.push(cell); }
            Some(cell)
        });
        if let Some(cell) = joined {
            return match ctx.wait(cell).await {
                Delivery::Connected(None) => Ok(()),
                Delivery::Connected(Some(error)) => Err(Fault::Thrown(error)),
                _ => Err(protocol()),
            };
        }
        let result = handshake(ctx.clone(), false).await;
        let error = match &result {
            Ok(()) => None,
            Err(Fault::Thrown(error)) => Some(error.clone()),
            Err(Fault::Stop(_)) => return result,
        };
        ctx.with(|state| {
            for cell in state.client.connecting.take().unwrap_or_default() { state.fill(cell, Delivery::Connected(error.clone())); }
        });
        result
    })
}

/// `handshake(refreshed)`.
fn handshake(ctx: Ctx, refreshed: bool) -> Boxed<Result<(), Fault>> {
    Box::pin(async move {
        if ctx.with(|state| state.client.destroyed) { return Err(thrown(STOPPED)); }
        ctx.with(|state| state.client.protocol_version = LATEST);
        let params = initialize_params(&ctx, &ctx.budget())?;
        let Rpc { mut rpc, mut status } = request(ctx.clone(), "initialize", params, Options { init: true, ..Options::default() }, None).await?;
        if status == 404 || status == 405 {
            let (url, session, token) = ctx.with(|state| {
                state.client.protocol_version = LEGACY;
                (state.client.url.clone(), state.client.session_id.clone(), state.client.access_token.clone())
            });
            let mut headers = vec![("Accept", utf16("text/event-stream"))];
            if let Some(session) = session.filter(|session| !session.is_empty()) { headers.push(("Mcp-Session-Id", session)); }
            if let Some(token) = token {
                let mut authorization = utf16("Bearer ");
                authorization.extend(token);
                headers.push(("Authorization", authorization));
            }
            let connection = fetch(&ctx, &url, HttpMethod::Get, &headers, None, ResponseKind::Sse).await?;
            if connection.status != 200 {
                return Err(thrown(&format!("Error: Failed to connect to MCP server: {} {}", connection.status, lossy(&connection.head.status_text))));
            }
            let ended = || thrown("Error: MCP server closed the event stream");
            if !connect_sse(&ctx, connection.request) { return Err(ended()); }
            let cell = ctx.with(|state| {
                state.client.sse_endpoint_stream = Some(connection.request);
                state.listen(IdKey::Text(utf16("connected")), Some(connection.request))
            })?;
            let connected = match ctx.wait(cell).await {
                Delivery::Message(connected) => connected,
                Delivery::Closed => return Err(ended()),
                _ => return Err(protocol()),
            };
            let budget = ctx.budget();
            let endpoint = read(read(Js::Value(&connected), "result", &budget)?, "endpoint", &budget)?;
            if !endpoint.truthy() { return Err(thrown("Error: Failed to get endpoint from MCP server")); }
            let mut endpoint_url = utf16(&origin(&url, &budget)?);
            endpoint_url.extend(to_string(endpoint, &budget)?);
            budget.work(endpoint_url.len() + 1)?;
            ctx.with(|state| state.client.sse_endpoint = Some(endpoint_url));
            let params = initialize_params(&ctx, &budget)?;
            let next = request(ctx.clone(), "initialize", params, Options { init: true, ..Options::default() }, None).await?;
            rpc = next.rpc;
            status = next.status;
        }
        if status == 401 {
            let renewed = !refreshed && oauth::refresh(&ctx).await?;
            if !renewed {
                if !ctx.with(|state| state.client.may_login) { return Err(thrown("Error: The MCP server requires a login")); }
                oauth::login(&ctx).await?;
            }
            return handshake(ctx, renewed).await;
        }
        let budget = ctx.budget();
        let result = optional(Js::Value(&rpc), "result", &budget)?;
        if !optional(result, "serverInfo", &budget)?.truthy() { return Err(Fault::Thrown(utf16("MCP Handshake Failed"))); }
        let version = match read(result, "protocolVersion", &budget)? {
            Js::Value(Value::Text(version)) if version.equals_ascii(LATEST.as_bytes()) => Some(LATEST),
            Js::Value(Value::Text(version)) if version.equals_ascii(LEGACY.as_bytes()) => Some(LEGACY),
            _ => None,
        };
        let info = owned(result, &budget)?;
        ctx.with(|state| state.client.server_info = Some(info));
        request(ctx.clone(), "notifications/initialized", Value::Null, Options { notifications: true, ..Options::default() }, None).await?;
        ctx.with(|state| {
            if let Some(version) = version { state.client.protocol_version = version; }
            state.client.initialized = true;
        });
        Ok(())
    })
}

/// `this.serverInfo`.
fn server_info(ctx: &Ctx) -> Result<Value, Fault> {
    Ok(ctx.with(|state| state.client.server_info.as_ref().map_or(Ok(Value::Undefined), |info| copy(info, &state.budget)))?)
}

/// `this.serverInfo.capabilities?.tools`, as a truth value.
fn has_tools(state: &mut State) -> Result<bool, Fault> {
    let info = state.client.server_info.as_ref().map_or(Js::Undefined, Js::Value);
    let capabilities = read(info, "capabilities", &state.budget)?;
    Ok(optional(capabilities, "tools", &state.budget)?.truthy())
}

/// `tools.push(...listed)`.
fn spread(listed: Js<'_>, tools: &mut Vec<Value>, budget: &Budget) -> Result<(), Fault> {
    match listed {
        Js::Value(Value::Array(items)) => {
            for item in items.as_slice() { tools.push(copy(item, budget)?); }
        }
        Js::Value(Value::Text(listed)) => {
            let units: Units = listed.units().collect();
            let mut index = 0;
            while index < units.len() {
                let pair = (0xd800..0xdc00).contains(&units[index]) && units.get(index + 1).is_some_and(|next| (0xdc00..0xe000).contains(next));
                let width = if pair { 2 } else { 1 };
                tools.push(text_units(&units[index..index + width], budget)?);
                index += width;
            }
        }
        Js::Unit(unit) => tools.push(text_units(&[unit], budget)?),
        _ => return Err(thrown("TypeError: Spread syntax requires ...iterable[Symbol.iterator] to be a function")),
    }
    Ok(())
}

/// `getToolList()`.
async fn list_tools(ctx: Ctx) -> Result<Value, Fault> {
    check_handshake(&ctx).await?;
    let budget = ctx.budget();
    if !ctx.with(has_tools)? { return Ok(array(Vec::new(), &budget)?); }
    if let Some(cached) = ctx.with(|state| state.client.cached_tools.as_ref().filter(|tools| tools.array().is_some_and(|tools| !tools.is_empty())).map(|tools| copy(tools, &budget))) {
        return Ok(cached?);
    }
    let mut tools = Vec::new();
    let mut cursor = Value::Undefined;
    loop {
        let budget = ctx.budget();
        let params = if cursor.truthy() { object(vec![("cursor", copy(&cursor, &budget)?)], &budget)? } else { object(Vec::new(), &budget)? };
        let Rpc { rpc, .. } = request(ctx.clone(), "tools/list", params, Options::default(), None).await?;
        let budget = ctx.budget();
        let result = read(Js::Value(&rpc), "result", &budget)?;
        let listed = optional(result, "tools", &budget)?;
        if !listed.truthy() { break; }
        spread(listed, &mut tools, &budget)?;
        let next = read(result, "nextCursor", &budget)?;
        if !next.truthy() { break; }
        cursor = owned(next, &budget)?;
    }
    let budget = ctx.budget();
    let tools = array(tools, &budget)?;
    let kept = copy(&tools, &budget)?;
    ctx.with(|state| state.client.cached_tools = Some(kept));
    Ok(tools)
}

/// `callTool(name, arguments)`, which gives a failure to the model as the text of the result.
async fn call_tool(ctx: Ctx, name: Text, arguments: Option<Value>) -> Result<Value, Fault> {
    let error = match call_server(&ctx, &name, arguments).await {
        Err(Fault::Thrown(error)) => error,
        Err(stop) => return Err(stop),
        Ok(Rpc { rpc, status }) => {
            let budget = ctx.budget();
            let error = optional(Js::Value(&rpc), "error", &budget)?;
            let content = optional(optional(Js::Value(&rpc), "result", &budget)?, "content", &budget)?;
            if !error.truthy() && content.truthy() { return Ok(owned(content, &budget)?); }
            let error = match owned(error, &budget)? {
                Value::Undefined | Value::Null => object(vec![("code", Value::Number(f64::from(status))), ("message", text("No result", &budget)?)], &budget)?,
                error => error,
            };
            utf16(&stringify(&error, &budget)?.unwrap_or_default())
        }
    };
    let budget = ctx.budget();
    let mut message = utf16("Error calling ");
    message.extend(name.units());
    message.extend(utf16(": "));
    message.extend(error);
    let part = object(vec![("type", text("text", &budget)?), ("text", text_units(&message, &budget)?)], &budget)?;
    Ok(array(vec![part], &budget)?)
}

async fn call_server(ctx: &Ctx, name: &Text, arguments: Option<Value>) -> Result<Rpc, Fault> {
    check_handshake(ctx).await?;
    if !ctx.with(has_tools)? { return Err(thrown("Error: MCP Server does not support tools")); }
    let budget = ctx.budget();
    let params = object(vec![("name", Value::Text(name.copy(&budget)?)), ("arguments", arguments.unwrap_or(Value::Undefined))], &budget)?;
    request(ctx.clone(), "tools/call", params, Options::default(), None).await
}

async fn stdio_write(ctx: &Ctx, bytes: Vec<u8>) -> Result<(), Fault> {
    let cell = ctx.with(|state| {
        let cell = state.cell();
        state.write(bytes, WriteEnd::Report(cell));
        cell
    });
    match ctx.wait(cell).await {
        Delivery::Written(None) => Ok(()),
        Delivery::Written(Some(error)) | Delivery::Rejected(error) => Err(Fault::Thrown(error)),
        _ => Err(protocol()),
    }
}

/// The stdio start: pings until one is answered, then `checkHandshake()`. The host limits the whole start.
async fn stdio_start(ctx: &Ctx) -> Result<(), Fault> {
    let answered = || ctx.with(|state| state.client.stdio.as_ref().is_some_and(|stdio| stdio.got_pong));
    let mut sent = 0;
    while !answered() {
        let id = ctx.with(|state| -> Result<Units, Error> {
            let id = state.uuid()?;
            if let Some(stdio) = state.client.stdio.as_mut() { stdio.ping_ids.push(id.clone()); }
            Ok(id)
        })?;
        let line = format!("{{\"jsonrpc\":\"2.0\",\"id\":\"{}\",\"method\":\"ping\"}}\n", lossy(&id));
        stdio_write(ctx, line.into_bytes()).await?;
        if answered() { break; }
        // The server may still be installed.
        let cell = ctx.with(|state| {
            let cell = state.timer(if sent < 10 { 1000.0 } else { 10_000.0 });
            if let Some(stdio) = state.client.stdio.as_mut() { stdio.ping_wait = Some(cell); }
            cell
        });
        if let Delivery::Rejected(error) = ctx.wait(cell).await { return Err(Fault::Thrown(error)); }
        sent += 1;
    }
    check_handshake(ctx).await
}

/// One line the stdio server printed, with its line break: a line that is not UTF-8 never reaches the handler, and one
/// that is not JSON, or is `null`, is dropped.
pub(super) fn stdio_line(state: &mut State, line: &[u8]) -> Result<(), Error> {
    let Ok(line) = std::str::from_utf8(line) else { return Ok(()) };
    let budget = state.budget.clone();
    let message = match json::parse_json(line, &budget) {
        Ok(message) => message,
        Err(Error::Syntax { .. }) => return Ok(()),
        Err(other) => return Err(other),
    };
    if matches!(message, Value::Null) { return Ok(()); }
    let key = IdKey::of_message(&message, &budget)?;
    if let (IdKey::Text(id), Some(stdio)) = (&key, state.client.stdio.as_mut()) {
        if stdio.ping_ids.iter().any(|ping| ping == id) {
            stdio.got_pong = true;
            if let Some(cell) = stdio.ping_wait.take() { state.fill(cell, Delivery::Fired); }
            return Ok(());
        }
    }
    state.dispatch_stdio(message, &key)
}

/// A call the owner started, which ends with its [`super::Action::Settled`].
pub(super) fn operation(ctx: Ctx, op: u64, call: Call) -> Boxed<()> {
    Box::pin(async move {
        // The first Connect of a stdio client runs the start.
        let start = matches!(call, Call::Connect)
            && ctx.with(|state| state.client.stdio.as_mut().is_some_and(|stdio| !std::mem::replace(&mut stdio.started, true)));
        let result = match call {
            Call::Connect if start => match stdio_start(&ctx).await {
                Ok(()) => server_info(&ctx),
                Err(Fault::Thrown(error)) => {
                    ctx.with(destroy);
                    let mut message = utf16("Error: Failed to initialize stdio MCP: ");
                    message.extend(error);
                    Err(Fault::Thrown(message))
                }
                Err(stop) => Err(stop),
            },
            Call::Connect => match check_handshake(&ctx).await {
                Ok(()) => server_info(&ctx),
                Err(fault) => Err(fault),
            },
            Call::ListTools => list_tools(ctx.clone()).await,
            Call::CallTool { name, arguments } => call_tool(ctx.clone(), name, arguments).await,
            Call::Close => {
                ctx.with(destroy);
                Ok(Value::Undefined)
            }
        };
        ctx.with(|state| state.settle(op, result));
    })
}

#[cfg(test)]
mod tests {
    use super::{join_line_ends, take_parts};
    use crate::js::{lossy, utf16};

    // `buffer.split("\n\n")`, with `parts.pop() || ""` left as the buffer.
    #[test]
    fn parts_split_as_split_does() {
        for (source, parts, rest) in [
            ("a\n\nb", vec!["a"], "b"),
            ("a\n\n\nb\n\n", vec!["a", "\nb"], ""),
            ("\n\n\n\n", vec!["", ""], ""),
            ("x\n", vec![], "x\n"),
        ] {
            let mut buffer = utf16(source);
            let taken: Vec<String> = take_parts(&mut buffer).iter().map(|part| lossy(part)).collect();
            assert_eq!(taken, parts, "{source:?}");
            assert_eq!(lossy(&buffer), rest, "{source:?}");
        }
    }

    #[test]
    fn line_ends_are_joined_across_chunks() {
        for (chunks, joined) in [
            (vec!["a\r\n\r\nb"], "a\n\nb"),
            (vec!["a\r", "\n\r", "\nb"], "a\n\nb"),
            (vec!["\ra", "\n", "\r"], "\na\n\r"),
            (vec!["a\r\rb"], "a\n\nb"),
            (vec!["a\r", "\rb\r"], "a\n\nb\r"),
            (vec!["a\r\r\nb"], "a\n\nb"),
        ] {
            let mut buffer = utf16("");
            for chunk in &chunks {
                buffer.extend(utf16(chunk));
                join_line_ends(&mut buffer);
            }
            assert_eq!(lossy(&buffer), joined, "{chunks:?}");
        }
    }
}
