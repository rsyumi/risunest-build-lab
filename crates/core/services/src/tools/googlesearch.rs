//! `GoogleSearchClient` of `src/ts/process/mcp/googlesearchclient.ts`: web and image search through the Google Custom
//! Search JSON API, or another address that speaks it. The first handshake takes the API key, engine ID and address the
//! database root stores, or asks for all three with prompts and stores them trimmed; the server keeps them until it is
//! closed. Every failure of a tool call is returned as text.

use super::{caught, destructure, joined_content, owned, text_content, Call, Flow, Outcome};
use crate::exchange::{HttpNeed, HttpResponse, Need, Reply, ServiceError, Setting, Transport};
use crate::js::{self, lossy, read, thrown, to_string, units, utf16, Fault, Js, Units};
use risunest_ir::provider::{HttpMethod, HttpRequestSpec, ResponseKind};
use risunest_ir::{json, Budget, Error, OwnedVec, Text, Value};
use risunest_url::form_serialize;

/// `serverInfo`: the `MCPClientLike` defaults with the name, version and instructions the constructor sets.
const SERVER_INFO: &str = r#"{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"Google Search Client","version":"1.0.0"},"instructions":"Provides Google Custom Search functionality using the Google Custom Search REST API to search the web and find images"}"#;

/// What `getToolList()` resolves with.
const TOOLS: &str = r#"[{"name":"google_search","description":"Search the web using Google Custom Search API. Returns web page results with titles, links, and snippets.","inputSchema":{"type":"object","properties":{"query":{"type":"string","description":"The search query to execute"},"num":{"type":"integer","description":"Number of search results to return (1-10, default: 10)","minimum":1,"maximum":10,"default":10},"start":{"type":"integer","description":"The index of the first result to return (default: 1)","minimum":1,"default":1},"dateRestrict":{"type":"string","description":"Restrict results to a specific time period (e.g., 'd1' for past day, 'w1' for past week)"},"siteSearch":{"type":"string","description":"Restrict search to a specific site (e.g., 'reddit.com')"},"fileType":{"type":"string","description":"Restrict search to specific file types (e.g., 'pdf', 'doc')"},"language":{"type":"string","description":"Language code for search results (e.g., 'en', 'es')"},"safe":{"type":"string","description":"SafeSearch setting","enum":["active","off"],"default":"active"}},"required":["query"]}},{"name":"google_search_images","description":"Search for images using Google Custom Search API. Returns image results with thumbnails, dimensions, and context.","inputSchema":{"type":"object","properties":{"query":{"type":"string","description":"The image search query to execute"},"num":{"type":"integer","description":"Number of image results to return (1-10, default: 10)","minimum":1,"maximum":10,"default":10},"start":{"type":"integer","description":"The index of the first result to return (default: 1)","minimum":1,"default":1},"imageSize":{"type":"string","description":"Size of images to search for","enum":["huge","icon","large","medium","small","xlarge","xxlarge"]},"imageType":{"type":"string","description":"Type of images to search for","enum":["clipart","face","lineart","stock","photo","animated"]},"imageColorType":{"type":"string","description":"Color type of images","enum":["color","gray","mono","trans"]},"safe":{"type":"string","description":"SafeSearch setting","enum":["active","off"],"default":"active"}},"required":["query"]}}]"#;

/// `DEFAULT_GOOGLE_SEARCH_BASE_URL`.
const ENDPOINT: &str = "https://customsearch.googleapis.com/customsearch/v1";

/// The largest search response a run accepts. A page holds at most ten results of a few kilobytes each.
pub(super) const MAX_RESPONSE_BYTES: u64 = 16 << 20;

const KEY_PROMPT: &str = "Please enter your Google Custom Search API Key:";
const ENGINE_PROMPT: &str = "Please enter your Google Custom Search Engine ID:";
const BASE_PROMPT: &str = "Custom Search API address (keep the default to use Google):";

pub(super) fn server_info(budget: &Budget) -> Result<Value, Error> { json::parse_json(SERVER_INFO, budget) }

/// `initialized`, `API_KEY`, `SEARCH_ENGINE_ID` and `BASE_URL` of the client; `None` is the empty string the first two
/// texts start with, and [`ENDPOINT`] for the address.
#[derive(Default)]
pub(super) struct Credentials {
    initialized: bool,
    key: Option<Text>,
    engine: Option<Text>,
    base: Option<Text>,
}

/// Where a run waits.
pub(super) enum Pending {
    /// The handshake read the stored key, then the stored engine ID, then the stored address.
    StoredKey,
    StoredEngine { key: Value },
    StoredBase,
    /// The handshake asked for the key, then the engine ID, then the address.
    AskedKey,
    AskedEngine { key: Text },
    AskedBase { key: Text, engine: Text },
    /// The handshake stored the trimmed key, then the trimmed engine ID, then the address.
    WroteKey { key: Text, engine: Text, base: Text },
    WroteEngine { key: Text, engine: Text, base: Text },
    WroteBase { key: Text, engine: Text, base: Text },
    Search(Search),
}

/// A search whose request is out.
pub(super) struct Search {
    image: bool,
    /// `query` as the arguments hold it.
    query: Text,
    /// `start`, which each result's position adds its index to.
    start: Value,
}

pub(super) fn start(call: Call, credentials: &mut Credentials, budget: &Budget) -> Result<Flow<Pending>, ServiceError> {
    Ok(match call {
        Call::Connect if credentials.initialized => Flow::Done(Outcome::Returned(server_info(budget)?)),
        Call::Connect => Flow::Ask(Pending::StoredKey, Need::ReadSetting(Setting::GoogleSearchApiKey)),
        Call::ListTools => Flow::Done(Outcome::Returned(json::parse_json(TOOLS, budget)?)),
        Call::CallTool { name, arguments } => call_tool(&name, arguments.as_ref(), credentials, budget)?,
        Call::Close => {
            *credentials = Credentials::default();
            Flow::Done(Outcome::Returned(Value::Undefined))
        }
    })
}

pub(super) fn resume(pending: Pending, reply: Reply, credentials: &mut Credentials, budget: &Budget) -> Result<Flow<Pending>, ServiceError> {
    Ok(match (pending, reply) {
        (Pending::StoredKey, Reply::Setting(key)) => Flow::Ask(Pending::StoredEngine { key }, Need::ReadSetting(Setting::GoogleSearchEngineId)),
        // Both stored values are used as they are when both are truthy.
        (Pending::StoredEngine { key }, Reply::Setting(engine)) if key.truthy() && engine.truthy() => {
            credentials.key = key.stored_text(budget)?;
            credentials.engine = engine.stored_text(budget)?;
            Flow::Ask(Pending::StoredBase, Need::ReadSetting(Setting::GoogleSearchBaseUrl))
        }
        // A refused address leaves the key and the engine ID set and the client not initialized.
        (Pending::StoredBase, Reply::Setting(base)) => {
            let base = match &base {
                Value::Undefined | Value::Null => None,
                Value::Text(base) => match address(base, budget)? {
                    Some(base) => Some(base),
                    None => return Ok(threw(BASE_REFUSED, budget)?),
                },
                _ => return Ok(threw("TypeError: baseUrl?.trim is not a function", budget)?),
            };
            credentials.base = base;
            credentials.initialized = true;
            Flow::Done(Outcome::Returned(server_info(budget)?))
        }
        (Pending::StoredEngine { .. }, Reply::Setting(_)) => Flow::Ask(Pending::AskedKey, Need::Prompt { message: KEY_PROMPT, default: None }),
        (Pending::AskedKey, Reply::Answer(key)) if blank(&key) => threw("Error: Google Custom Search API Key is required", budget)?,
        (Pending::AskedKey, Reply::Answer(key)) => Flow::Ask(Pending::AskedEngine { key }, Need::Prompt { message: ENGINE_PROMPT, default: None }),
        (Pending::AskedEngine { .. }, Reply::Answer(engine)) if blank(&engine) => threw("Error: Google Custom Search Engine ID is required", budget)?,
        (Pending::AskedEngine { key }, Reply::Answer(engine)) => {
            Flow::Ask(Pending::AskedBase { key, engine }, Need::Prompt { message: BASE_PROMPT, default: Some(ENDPOINT) })
        }
        (Pending::AskedBase { key, engine }, Reply::Answer(base)) => {
            let Some(base) = address(&base, budget)? else { return Ok(threw(BASE_REFUSED, budget)?) };
            let (key, engine) = (key.trim(budget)?, engine.trim(budget)?);
            let value = key.copy(budget)?;
            Flow::Ask(Pending::WroteKey { key, engine, base }, Need::WriteSetting { setting: Setting::GoogleSearchApiKey, value })
        }
        (Pending::WroteKey { key, engine, base }, Reply::Written) => {
            let value = engine.copy(budget)?;
            Flow::Ask(Pending::WroteEngine { key, engine, base }, Need::WriteSetting { setting: Setting::GoogleSearchEngineId, value })
        }
        (Pending::WroteEngine { key, engine, base }, Reply::Written) => {
            let value = base.copy(budget)?;
            Flow::Ask(Pending::WroteBase { key, engine, base }, Need::WriteSetting { setting: Setting::GoogleSearchBaseUrl, value })
        }
        (Pending::WroteBase { key, engine, base }, Reply::Written) => {
            *credentials = Credentials { initialized: true, key: Some(key), engine: Some(engine), base: Some(base) };
            Flow::Done(Outcome::Returned(server_info(budget)?))
        }
        (Pending::Search(search), Reply::Http(response)) => Flow::Done(Outcome::Returned(searched(&search, response, budget)?)),
        (Pending::Search(search), Reply::Failed { error }) => Flow::Done(Outcome::Returned(joined_content(search.failed(), &caught(&units(&error)), budget)?)),
        _ => return Err(ServiceError::Protocol("tools-reply")),
    })
}

const BASE_REFUSED: &str = "Error: Custom Search API address must start with http:// or https://";

/// `resolveGoogleSearchBaseUrl(value)`: the trimmed address, [`ENDPOINT`] for a blank one, `None` where it throws
/// [`BASE_REFUSED`].
fn address(value: &Text, budget: &Budget) -> Result<Option<Text>, Error> {
    let trimmed = value.trim(budget)?;
    if trimmed.len_units() == 0 { return Ok(Some(Text::from_str(ENDPOINT, budget)?)); }
    let scheme = |prefix: &str| {
        let mut units = trimmed.units();
        prefix.bytes().all(|byte| units.next().and_then(|unit| u8::try_from(unit).ok()).is_some_and(|unit| unit.eq_ignore_ascii_case(&byte)))
    };
    Ok((scheme("http://") || scheme("https://")).then_some(trimmed))
}

/// `!value || value.trim() === ''`.
fn blank(value: &Text) -> bool { js::trim(&units(value)).is_empty() }

fn threw(message: &str, budget: &Budget) -> Result<Flow<Pending>, Error> { Ok(Flow::Done(Outcome::Threw(Text::from_str(message, budget)?))) }

fn returned(text: &str, budget: &Budget) -> Result<Flow<Pending>, Error> {
    Ok(Flow::Done(Outcome::Returned(text_content(Text::from_str(text, budget)?, budget)?)))
}

fn call_tool(name: &Text, arguments: Option<&Value>, credentials: &Credentials, budget: &Budget) -> Result<Flow<Pending>, ServiceError> {
    let image = if name.equals_ascii(b"google_search") {
        false
    } else if name.equals_ascii(b"google_search_images") {
        true
    } else {
        return Ok(Flow::Done(Outcome::Returned(joined_content("Unknown tool: ", &units(name), budget)?)));
    };
    match search(image, arguments.map_or(Js::Undefined, Js::Value), credentials, budget) {
        Ok(flow) => Ok(flow),
        Err(Fault::Thrown(error)) => Ok(Flow::Done(Outcome::Returned(joined_content("Error: ", &caught(&error), budget)?))),
        Err(Fault::Stop(error)) => Err(error),
    }
}

/// The names of the optional arguments and the parameters they set, in the order they are added.
const WEB_OPTIONS: [(&str, &str); 4] = [("dateRestrict", "dateRestrict"), ("siteSearch", "siteSearch"), ("fileType", "fileType"), ("language", "hl")];
const IMAGE_OPTIONS: [(&str, &str); 3] = [("imageSize", "imgSize"), ("imageType", "imgType"), ("imageColorType", "imgColorType")];

/// `performWebSearch(args)` or `performImageSearch(args)` up to its request. What it throws before `extraParams` is
/// built reaches `callTool`'s catch; from there on it is returned after `Search failed: `.
fn search(image: bool, args: Js<'_>, credentials: &Credentials, budget: &Budget) -> Result<Flow<Pending>, Fault> {
    destructure(args, "query")?;
    let query = read(args, "query", budget)?;
    if !query.truthy() { return Ok(returned("Search query cannot be empty.", budget)?); }
    let Some(query) = query.string() else { return Err(thrown("TypeError: query.trim is not a function")) };
    if js::trim(&query).is_empty() { return Ok(returned("Search query cannot be empty.", budget)?); }
    let (Some(key), Some(engine)) = (credentials.key.as_ref().filter(|key| key.len_units() != 0), credentials.engine.as_ref().filter(|engine| engine.len_units() != 0)) else {
        return Ok(returned("Google Custom Search API key and Search Engine ID must be configured.", budget)?);
    };
    let search = Search { image, query: js::text(&query, budget)?, start: Value::Undefined };
    match request(search, args, key, engine, credentials.base.as_ref(), budget) {
        Ok((search, need)) => Ok(Flow::Ask(Pending::Search(search), need)),
        Err(Fault::Thrown(error)) => Ok(Flow::Done(Outcome::Returned(joined_content(search_failed(image), &caught(&error), budget)?))),
        Err(stop) => Err(stop),
    }
}

/// The search request: `extraParams`, then `buildSearchUrl`, whose `URLSearchParams` converts each value with
/// `String` and each isolated surrogate to U+FFFD.
fn request(mut search: Search, args: Js<'_>, key: &Text, engine: &Text, base: Option<&Text>, budget: &Budget) -> Result<(Search, Need), Fault> {
    let num = read(args, "num", budget)?;
    let num = if matches!(num, Js::Undefined) { utf16("10") } else { method_to_string(num, "num", budget)? };
    let start = read(args, "start", budget)?;
    search.start = match start { Js::Undefined => Value::Number(1.0), start => owned(start, budget)? };
    let start = method_to_string(Js::Value(&search.start), "start", budget)?;
    let mut pairs = vec![
        ("key".to_owned(), lossy(&units(key))),
        ("cx".to_owned(), lossy(&units(engine))),
        ("q".to_owned(), lossy(js::trim(&search.query.units().collect::<Units>()))),
        ("num".to_owned(), lossy(&num)),
        ("start".to_owned(), lossy(&start)),
    ];
    if search.image { pairs.push(("searchType".to_owned(), "image".to_owned())); }
    let safe = read(args, "safe", budget)?;
    let safe = if matches!(safe, Js::Undefined) { utf16("active") } else { to_string(safe, budget)? };
    pairs.push(("safe".to_owned(), lossy(&safe)));
    for (argument, parameter) in if search.image { &IMAGE_OPTIONS[..] } else { &WEB_OPTIONS[..] } {
        let value = read(args, argument, budget)?;
        if value.truthy() { pairs.push(((*parameter).to_owned(), lossy(&to_string(value, budget)?))); }
    }
    let base = base.map_or_else(|| ENDPOINT.to_owned(), |base| lossy(&units(base)));
    let url = format!("{base}?{}", form_serialize(pairs.iter().map(|(name, value)| (name.as_str(), value.as_str()))));
    budget.work(url.len())?;
    let request = HttpRequestSpec {
        method: HttpMethod::Get,
        url,
        headers: vec![("Accept".to_owned(), "application/json".to_owned())],
        body: Vec::new(),
        response: ResponseKind::Buffered,
    };
    Ok((search, Need::Http(HttpNeed { request, transport: Transport::Native, max_response_bytes: MAX_RESPONSE_BYTES, read_body: crate::exchange::ReadBody::Always, idle_timeout_ms: Some(crate::exchange::FETCH_NATIVE_IDLE_TIMEOUT_MS) })))
}

/// `value.toString()` of an argument named `name`.
fn method_to_string(value: Js<'_>, name: &str, budget: &Budget) -> Result<Units, Fault> {
    match value {
        Js::Value(Value::Null) => Err(thrown("TypeError: Cannot read properties of null (reading 'toString')")),
        Js::Value(object @ Value::Object(_)) if object.get(b"toString", budget)?.is_some() => Err(thrown(&format!("TypeError: {name}.toString is not a function"))),
        value => to_string(value, budget),
    }
}

fn search_failed(image: bool) -> &'static str { if image { "Image search failed: " } else { "Search failed: " } }

impl Search {
    fn failed(&self) -> &'static str { search_failed(self.image) }
}

/// The content a completed response gives.
fn searched(search: &Search, response: HttpResponse, budget: &Budget) -> Result<Value, ServiceError> {
    match summary(search, &response, budget) {
        Ok(content) => Ok(content),
        Err(Fault::Thrown(error)) => Ok(joined_content(search.failed(), &caught(&error), budget)?),
        Err(Fault::Stop(error)) => Err(error),
    }
}

fn summary(search: &Search, response: &HttpResponse, budget: &Budget) -> Result<Value, Fault> {
    let kind = if search.image { "image" } else { "search" };
    if !(200..=299).contains(&response.status) {
        let body = js::response_text(&response.body, budget)?;
        let prefix = if search.image { "Image search API error" } else { "Search API error" };
        return Ok(joined_content(&format!("{prefix} ({}): ", response.status), &utf16(&body), budget)?);
    }
    let data = js::response_json(&response.body, budget)?;
    let data = Js::Value(&data);
    let items = read(data, "items", budget)?;
    let empty = !items.truthy() || match read(items, "length", budget)? {
        Js::Number(length) => length == 0.0,
        Js::Value(Value::Number(length)) => *length == 0.0,
        _ => false,
    };
    if empty {
        let mut text = utf16(&format!("No {kind} results found for query: \""));
        text.extend(search.query.units());
        text.push(u16::from(b'"'));
        budget.work(text.len())?;
        return Ok(text_content(js::text(&text, budget)?, budget)?);
    }
    let Js::Value(Value::Array(items)) = items else { return Err(thrown("TypeError: data.items.map is not a function")) };
    let mut results = OwnedVec::new(budget)?;
    for (index, item) in items.as_slice().iter().enumerate() {
        results.push(result(search, Js::Value(item), index, budget)?)?;
    }
    let search_information = read(data, "searchInformation", budget)?;
    // `data.searchInformation?.[key] || "unknown"`.
    let information = |key: &str| -> Result<Value, Fault> {
        let value = if matches!(search_information, Js::Undefined | Js::Value(Value::Null)) { Js::Undefined } else { read(search_information, key, budget)? };
        or(value, "unknown", budget)
    };
    let mut summary = Value::Object(OwnedVec::new(budget)?);
    let count = results.as_slice().len() as f64;
    define(&mut summary, "query", Value::Text(search.query.copy(budget)?), budget)?;
    define(&mut summary, "totalResults", information("totalResults")?, budget)?;
    define(&mut summary, "searchTime", information("searchTime")?, budget)?;
    define(&mut summary, "resultsCount", Value::Number(count), budget)?;
    define(&mut summary, "results", Value::Array(results), budget)?;
    let text = js::stringify_indented(&summary, budget)?.ok_or(Error::Invariant("search-summary"))?;
    Ok(text_content(text, budget)?)
}

/// One entry of `results`, as the `map` callback builds it.
fn result(search: &Search, item: Js<'_>, index: usize, budget: &Budget) -> Result<Value, Fault> {
    let mut result = Value::Object(OwnedVec::new(budget)?);
    define(&mut result, "position", position(&search.start, index, budget)?, budget)?;
    define(&mut result, "title", or(read(item, "title", budget)?, "No title", budget)?, budget)?;
    define(&mut result, "link", owned(read(item, "link", budget)?, budget)?, budget)?;
    if search.image {
        define(&mut result, "displayLink", owned(read(item, "displayLink", budget)?, budget)?, budget)?;
        let image = read(item, "image", budget)?;
        for (key, field) in [("thumbnail", "thumbnailLink"), ("contextLink", "contextLink"), ("width", "width"), ("height", "height"), ("size", "byteSize")] {
            let value = if matches!(image, Js::Undefined | Js::Value(Value::Null)) { Js::Undefined } else { read(image, field, budget)? };
            define(&mut result, key, owned(value, budget)?, budget)?;
        }
        define(&mut result, "snippet", or(read(item, "snippet", budget)?, "No snippet available", budget)?, budget)?;
    } else {
        define(&mut result, "snippet", or(read(item, "snippet", budget)?, "No snippet available", budget)?, budget)?;
        define(&mut result, "displayLink", owned(read(item, "displayLink", budget)?, budget)?, budget)?;
    }
    Ok(result)
}

fn define(object: &mut Value, key: &str, value: Value, budget: &Budget) -> Result<(), Error> {
    object.define(Text::from_str(key, budget)?, value, budget)
}

/// `value || fallback`.
fn or(value: Js<'_>, fallback: &str, budget: &Budget) -> Result<Value, Fault> {
    Ok(if value.truthy() { owned(value, budget)? } else { Value::Text(Text::from_str(fallback, budget)?) })
}

/// `start + index`: a sum when `start` is a number or a boolean, else the text of `start` followed by the index.
fn position(start: &Value, index: usize, budget: &Budget) -> Result<Value, Fault> {
    let index = index as f64;
    Ok(match start {
        Value::Number(number) => Value::Number(number + index),
        Value::Bool(value) => Value::Number(f64::from(u8::from(*value)) + index),
        Value::Null => Value::Number(index),
        other => {
            let mut text = to_string(Js::Value(other), budget)?;
            text.extend(units(&Value::Number(index).to_text(budget)?));
            Value::Text(js::text(&text, budget)?)
        }
    })
}
