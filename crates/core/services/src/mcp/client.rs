//! The steps of `MCPClient`: `request`, `connectSSE`, `handshake`, `getToolList`, `callTool` and `destroy`, and the
//! stdio start and output handler of `initializeMCPs`, each as the TS code runs it.

use super::runtime::{BodyItem, Boxed, Ctx, Delivery, Head, IdKey, State};
use super::{oauth, Call};
use crate::exchange::{HttpNeed, ServiceError, Transport};
use crate::js::{self, lossy, read, starts_with, thrown, to_string, trim, utf16, Fault, Js, Units};
use crate::url::{href, Href, Unmodeled};
use risunest_ir::budget::Charge;
use risunest_ir::provider::{HttpMethod, HttpRequestSpec, ResponseKind};
use risunest_ir::{json, Budget, Error, OwnedVec, Text, Utf8Decoder, Value};

pub(super) const LATEST: &str = "2025-03-26";
const LEGACY: &str = "2024-11-05";

fn protocol() -> Fault { ServiceError::Protocol("mcp-delivery").into() }

/// What a call ends with when it needs a URL whose serialization the URL model does not cover.
const URL_FORM: &str = "Error: mcp-url-form";

/// A URL the URL model does not cover, met after the client's first request: it travels as a stop to the call that
/// needs it, which [`operation`] ends with [`URL_FORM`] instead of stopping the client.
pub(super) fn url_form() -> Fault { ServiceError::Unsupported("mcp-url-form").into() }

fn is_url_form(fault: &Fault) -> bool { matches!(fault, Fault::Stop(ServiceError::Unsupported("mcp-url-form"))) }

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

/// A header value as `fetch` takes it: leading and trailing HTTP whitespace removed; `None` is the `TypeError` `fetch`
/// throws for a value that is not a byte string or holds NUL, CR or LF.
fn header_value(value: &[u16]) -> Option<String> { crate::translation::header_value(value) }

/// `fetchNative(url, { method, headers, body })` on the native client. `String(url)` is the URL; `new Request`
/// rejects a URL it cannot parse, one with credentials and a header value `fetch` refuses before anything is sent.
pub(super) async fn fetch(ctx: &Ctx, url: &[u16], method: HttpMethod, headers: &[(&str, Units)], body: Option<Vec<u8>>, kind: ResponseKind) -> Result<Response, Fault> {
    let source = lossy(url);
    let url = match href(&source) {
        Err(Unmodeled) => return Err(url_form()),
        Ok(Href::Invalid) => return Err(thrown(&format!("TypeError: Failed to parse URL from {source}"))),
        Ok(Href::Credentials) => return Err(thrown(&format!("TypeError: Request cannot be constructed from a URL that includes credentials: {source}"))),
        Ok(Href::Scheme) => return Err(thrown("TypeError: Unsupported URL scheme")),
        Ok(Href::Valid(url)) => url,
    };
    let mut wire = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        let Some(value) = header_value(value) else { return Err(thrown("TypeError: Invalid header value")) };
        wire.push(((*name).to_owned(), value));
    }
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

/// `this.connectSSE(response.body, abortController)`, which TS never awaits: the stream runs as its own task, and a
/// failure is an unhandled rejection.
fn connect_sse(ctx: &Ctx, request: u64, abortable: bool) -> Result<(), Fault> {
    let reader = ctx.clone();
    ctx.with(|state| {
        if !state.claim(request) {
            // `null.getReader()` throws before the stream is listed.
            return state.unhandled(&utf16("TypeError: Cannot read properties of null (reading 'getReader')"));
        }
        state.client.sses.push(abortable.then_some(request));
        state.spawn(Box::pin(async move {
            let result = read_stream(&reader, request).await;
            let result = match result {
                Err(fault) if is_url_form(&fault) => Err(thrown(URL_FORM)),
                other => other,
            };
            reader.with(|state| match result {
                Ok(()) => {}
                Err(Fault::Thrown(error)) => if let Err(error) = state.unhandled(&error) { state.fail(error.into()) },
                Err(Fault::Stop(error)) => state.fail(error),
            });
        }));
        Ok(())
    })?;
    Ok(())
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
        let parts = take_parts(&mut buffer);
        for part in parts { handle_event(ctx, part).await?; }
    }
}

async fn handle_event(ctx: &Ctx, part: Units) -> Result<(), Fault> {
    let budget = ctx.budget();
    let mut data: Units = Vec::new();
    let mut event: &[u16] = &[];
    for line in part.split(|&unit| unit == 0x0a) {
        if starts_with(line, "data: ") {
            data.extend_from_slice(&line[6..]);
            data.push(0x0a);
        } else if starts_with(line, "event: ") {
            event = trim(&line[7..]);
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
        match request(ctx.clone(), "response", result, Options { notifications: true, init: false }, Some(id)).await {
            Ok(_) => {}
            // As the `try` around the reply catches a throw: no reply, the ping is not marked done, and the stream
            // goes on.
            Err(fault) if is_url_form(&fault) => return Ok(()),
            Err(fault) => return Err(fault),
        }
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

/// `request(method, params, options)`. `supplied` is `options.id`; without one, or with `null`, the id is a fresh
/// `v4()`.
pub(super) fn request(ctx: Ctx, method: &'static str, params: Value, options: Options, supplied: Option<Value>) -> Boxed<Result<Rpc, Fault>> {
    Box::pin(async move {
        let budget = ctx.budget();
        let (url, legacy, session, token, stdio) = ctx.with(|state| {
            let client = &state.client;
            (client.sse_endpoint.clone().unwrap_or_else(|| client.url.clone()), client.sse_endpoint.is_some(), client.session_id.clone(),
                client.access_token.clone(), client.stdio.is_some())
        });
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
            let cell = ctx.with(|state| state.listen_stdio(key))?;
            body.push('\n');
            // A failed send is ignored, and the request waits on.
            ctx.with(|state| state.write(body.into_bytes(), false));
            return match ctx.wait(cell).await {
                Delivery::Message(rpc) => Ok(Rpc { rpc, status: 200 }),
                _ => Err(protocol()),
            };
        }

        let accept = if legacy { "*/*" } else { "application/json, text/event-stream" };
        let mut headers = vec![("Content-Type", utf16("application/json")), ("Accept", utf16(accept))];
        if let Some(session) = session.filter(|session| !session.is_empty()) { headers.push(("Mcp-Session-Id", session)); }
        if let Some(token) = token {
            let mut authorization = utf16("Bearer ");
            authorization.extend(token);
            headers.push(("Authorization", authorization));
        }
        let waiter = if legacy && !options.notifications { Some(ctx.with(|state| state.listen(key.clone()))?) } else { None };
        let fetched = match fetch(&ctx, &url, HttpMethod::Post, &headers, Some(body.into_bytes()), ResponseKind::Sse).await {
            Ok(fetched) => fetched,
            Err(Fault::Thrown(_)) => return internal_error(&ctx.budget()),
            Err(stop) => {
                if let Some(cell) = waiter { ctx.with(|state| state.forget(cell)); }
                return Err(stop);
            }
        };
        let budget = ctx.budget();
        let status = fetched.status;
        if options.notifications && ctx.with(|state| state.client.sse_endpoint.is_some()) {
            // No caller reads the message of a notification.
            let rpc = object(vec![("jsonrpc", text("2.0", &budget)?), ("id", if sent_id { copy(&id, &budget)? } else { Value::Undefined }), ("result", Value::Null)], &budget)?;
            return Ok(Rpc { rpc, status });
        }
        if let Some(cell) = waiter {
            if status > 299 {
                let data = object(vec![("method", text(method, &budget)?), ("params", copy(&params, &budget)?)], &budget)?;
                let error = object(vec![("code", Value::Number(f64::from(status))), ("message", text_units(&fetched.head.status_text, &budget)?), ("data", data)], &budget)?;
                let message = object(vec![("jsonrpc", text("2.0", &budget)?), ("id", copy(&id, &budget)?), ("error", error)], &budget)?;
                ctx.with(|state| state.dispatch(message))?;
            }
            return match ctx.wait(cell).await {
                Delivery::Message(rpc) => Ok(Rpc { rpc, status: 200 }),
                _ => Err(protocol()),
            };
        }
        let retry = ctx.with(|state| {
            let client = &state.client;
            (client.session_id.as_ref().is_some_and(|session| !session.is_empty()) && status == 404) || (client.access_token.is_some() && status == 401)
        });
        if retry {
            ctx.with(destroy);
            return request(ctx, method, params, options, supplied).await;
        }
        let content_type = fetched.header("Content-Type").unwrap_or_default();
        if content_type.contains("text/event-stream") {
            connect_sse(&ctx, fetched.request, true)?;
            let cell = ctx.with(|state| state.listen(key))?;
            return match ctx.wait(cell).await {
                Delivery::Message(rpc) => Ok(Rpc { rpc, status }),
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
        if options.init {
            if let Some(session) = fetched.header("Mcp-Session-Id") {
                ctx.with(|state| state.client.session_id = Some(utf16(&session)));
            }
        }
        match read_json(&ctx, &fetched).await {
            Ok(rpc) => Ok(Rpc { rpc, status }),
            Err(Fault::Thrown(_)) => internal_error(&ctx.budget()),
            Err(stop) => Err(stop),
        }
    })
}

/// `destroy()`.
pub(super) fn destroy(state: &mut State) {
    state.client.initialized = false;
    state.client.session_id = None;
    state.client.access_token = None;
    state.client.sse_endpoint = None;
    for request in std::mem::take(&mut state.client.sses).into_iter().flatten() { state.abort(request); }
    state.client.sse_id_done.clear();
    // `onDestroy`: the stdio server is ended and its listeners removed, so what they wait for never comes.
    if let Some(stdio) = state.client.stdio.as_mut() {
        stdio.listeners.clear();
        state.act(super::Action::Kill);
    }
}

fn initialize_params(ctx: &Ctx, budget: &Budget) -> Result<Value, Error> {
    let version = ctx.with(|state| state.client.protocol_version);
    let client_info = object(vec![("name", text("RS-MCP-CLIENT", budget)?), ("version", text("1.0.0", budget)?)], budget)?;
    object(vec![("protocolVersion", text(version, budget)?), ("capabilities", object(Vec::new(), budget)?), ("clientInfo", client_info)], budget)
}

/// `new URL(url).origin`.
pub(super) fn origin(url: &[u16]) -> Result<String, Fault> { Ok(oauth::UrlParts::parse(url)?.origin) }

/// `checkHandshake()`: the server info, after a handshake unless the client is initialized.
pub(super) fn check_handshake(ctx: &Ctx) -> Boxed<Result<Value, Fault>> {
    let ctx = ctx.clone();
    Box::pin(async move {
        let budget = ctx.budget();
        let known = ctx.with(|state| {
            if !state.client.initialized { return Ok(None); }
            state.client.server_info.as_ref().map_or(Ok(Value::Undefined), |info| copy(info, &budget)).map(Some)
        })?;
        match known {
            Some(info) => Ok(info),
            None => handshake(ctx).await,
        }
    })
}

/// `handshake()`.
fn handshake(ctx: Ctx) -> Boxed<Result<Value, Fault>> {
    Box::pin(async move {
        ctx.with(|state| state.client.protocol_version = LATEST);
        let params = initialize_params(&ctx, &ctx.budget())?;
        let Rpc { mut rpc, mut status } = request(ctx.clone(), "initialize", params, Options { notifications: false, init: true }, None).await?;
        if status == 404 {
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
            connect_sse(&ctx, connection.request, false)?;
            let cell = ctx.with(|state| state.listen(IdKey::Text(utf16("connected"))))?;
            let Delivery::Message(connected) = ctx.wait(cell).await else { return Err(protocol()) };
            let budget = ctx.budget();
            let endpoint = read(read(Js::Value(&connected), "result", &budget)?, "endpoint", &budget)?;
            if !endpoint.truthy() { return Err(thrown("Error: Failed to get endpoint from MCP server")); }
            let mut endpoint_url = utf16(&origin(&url)?);
            endpoint_url.extend(to_string(endpoint, &budget)?);
            budget.work(endpoint_url.len() + 1)?;
            ctx.with(|state| state.client.sse_endpoint = Some(endpoint_url));
            let params = initialize_params(&ctx, &budget)?;
            let next = request(ctx.clone(), "initialize", params, Options { notifications: false, init: true }, None).await?;
            rpc = next.rpc;
            status = next.status;
        }
        if status == 401 {
            oauth::login(&ctx).await?;
            return handshake(ctx).await;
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
        request(ctx.clone(), "notifications/initialized", Value::Null, Options { notifications: true, init: false }, None).await?;
        // `return this.serverInfo`, which a handshake that ran meanwhile may have replaced.
        let info = ctx.with(|state| {
            if let Some(version) = version { state.client.protocol_version = version; }
            state.client.initialized = true;
            state.client.server_info.as_ref().map_or(Ok(Value::Undefined), |info| copy(info, &state.budget))
        })?;
        Ok(info)
    })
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

/// `callTool(name, arguments)`.
async fn call_tool(ctx: Ctx, name: Text, arguments: Option<Value>) -> Result<Value, Fault> {
    check_handshake(&ctx).await?;
    if !ctx.with(has_tools)? { return Err(thrown("Error: MCP Server does not support tools")); }
    let budget = ctx.budget();
    let params = object(vec![("name", Value::Text(name.copy(&budget)?)), ("arguments", arguments.unwrap_or(Value::Undefined))], &budget)?;
    let Rpc { rpc, .. } = request(ctx.clone(), "tools/call", params, Options::default(), None).await?;
    let budget = ctx.budget();
    let error = read(Js::Value(&rpc), "error", &budget)?;
    if error.truthy() {
        let mut message = utf16("Error calling ");
        message.extend(name.units());
        message.extend(utf16(": "));
        message.extend(utf16(&stringify(&owned(error, &budget)?, &budget)?.unwrap_or_default()));
        let part = object(vec![("type", text("text", &budget)?), ("text", text_units(&message, &budget)?)], &budget)?;
        return Ok(array(vec![part], &budget)?);
    }
    let content = optional(optional(Js::Value(&rpc), "result", &budget)?, "content", &budget)?;
    Ok(owned(content, &budget)?)
}

/// The stdio start: up to ten pings a second apart until one is answered, then `checkHandshake()`.
async fn stdio_start(ctx: &Ctx) -> Result<Value, Fault> {
    for _ in 0..10 {
        let id = ctx.with(|state| -> Result<Units, Error> {
            let id = state.uuid()?;
            if let Some(stdio) = state.client.stdio.as_mut() { stdio.ping_ids.push(id.clone()); }
            Ok(id)
        })?;
        let line = format!("{{\"jsonrpc\":\"2.0\",\"id\":\"{}\",\"method\":\"ping\"}}\n", lossy(&id));
        let cell = ctx.with(|state| state.write(line.into_bytes(), true)).ok_or_else(protocol)?;
        match ctx.wait(cell).await {
            Delivery::Written(None) => {}
            Delivery::Written(Some(error)) => return Err(Fault::Thrown(error)),
            _ => return Err(protocol()),
        }
        let cell = ctx.with(|state| state.timer(1000.0));
        ctx.wait(cell).await;
        if ctx.with(|state| state.client.stdio.as_ref().is_some_and(|stdio| stdio.got_pong)) { break; }
    }
    if !ctx.with(|state| state.client.stdio.as_ref().is_some_and(|stdio| stdio.got_pong)) { return Err(thrown("Error: MCP did not respond")); }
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
                Err(Fault::Thrown(error)) => {
                    let mut message = utf16("Error: Failed to initialize stdio MCP: ");
                    message.extend(error);
                    Err(Fault::Thrown(message))
                }
                other => other,
            },
            Call::Connect => check_handshake(&ctx).await,
            Call::ListTools => list_tools(ctx.clone()).await,
            Call::CallTool { name, arguments } => call_tool(ctx.clone(), name, arguments).await,
            Call::Close => {
                ctx.with(destroy);
                Ok(Value::Undefined)
            }
        };
        let result = match result {
            Err(fault) if is_url_form(&fault) => Err(thrown(URL_FORM)),
            other => other,
        };
        ctx.with(|state| state.settle(op, result));
    })
}

#[cfg(test)]
mod tests {
    use super::take_parts;
    use crate::js::{lossy, utf16};

    // `buffer.split("\n\n")`, with `parts.pop() || ""` left as the buffer.
    #[test]
    fn parts_split_as_split_does() {
        for (source, parts, rest) in [
            ("a\n\nb", vec!["a"], "b"),
            ("a\n\n\nb\n\n", vec!["a", "\nb"], ""),
            ("\n\n\n\n", vec!["", ""], ""),
            ("a\r\n\r\nb", vec![], "a\r\n\r\nb"),
            ("x\n", vec![], "x\n"),
        ] {
            let mut buffer = utf16(source);
            let taken: Vec<String> = take_parts(&mut buffer).iter().map(|part| lossy(part)).collect();
            assert_eq!(taken, parts, "{source:?}");
            assert_eq!(lossy(&buffer), rest, "{source:?}");
        }
    }
}
