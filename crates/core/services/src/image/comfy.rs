//! The `comfy` (legacy) and `comfyui` (workflow) branch of `generateAIImage`. The stored workflow, with the prompts put
//! in and, in workflow mode, a fresh seed for every numeric `seed` input, is posted to `/prompt` with `globalFetch`;
//! `/history` is then read with `fetchNative` once a second until it holds the prompt id or the configured timeout has
//! passed, and the first output image is read from `/view`. A timeout that is not a number never passes, so that call
//! polls until the host cancels it, as TypeScript polls until the page closes.

use super::wire::{base64, global_fetch, json_text, kept, Fetched, Request, MAX_RESPONSE_BYTES};
use super::{concat, stored_string, Finish, Flow, Generation, Session, Waiting};
use crate::exchange::{HttpNeed, Need, Reply, ServiceError, Transport};
use crate::js::{lossy, read, response_json, thrown, to_string, units, utf16, Fault, Held, Js, Units};
use crate::fetch::{fetch_url, FetchUrl};
use risunest_ir::budget::{Charge, OwnedVec};
use risunest_ir::num::to_number;
use risunest_ir::provider::{HttpMethod, HttpRequestSpec, ResponseKind};
use risunest_ir::rng::Rng;
use risunest_ir::{json, Budget, Error, Text, Value};
use risunest_url::Url;

/// The string-keyed properties of `Object.prototype`, which every prompt parsed from JSON inherits.
const OBJECT: &[&str] = &[
    "constructor", "__defineGetter__", "__defineSetter__", "hasOwnProperty", "__lookupGetter__", "__lookupSetter__",
    "isPrototypeOf", "propertyIsEnumerable", "toString", "valueOf", "__proto__", "toLocaleString",
];

/// What an array inherits from `Array.prototype` besides [`OBJECT`].
const ARRAY: &[&str] = &[
    "at", "concat", "copyWithin", "fill", "find", "findIndex", "findLast", "findLastIndex", "lastIndexOf", "pop", "push",
    "reverse", "shift", "unshift", "slice", "sort", "splice", "includes", "indexOf", "join", "keys", "entries", "values",
    "forEach", "filter", "flat", "flatMap", "map", "every", "some", "reduce", "reduceRight", "toReversed", "toSorted",
    "toSpliced", "with",
];

/// What a string inherits from `String.prototype` besides [`OBJECT`].
const STRING: &[&str] = &[
    "anchor", "at", "big", "blink", "bold", "charAt", "charCodeAt", "codePointAt", "concat", "endsWith", "fontcolor",
    "fontsize", "fixed", "includes", "indexOf", "isWellFormed", "italics", "lastIndexOf", "link", "localeCompare", "match",
    "matchAll", "normalize", "padEnd", "padStart", "repeat", "replace", "replaceAll", "search", "slice", "small", "split",
    "strike", "sub", "substr", "substring", "sup", "startsWith", "toWellFormed", "trim", "trimStart", "trimLeft", "trimEnd",
    "trimRight", "toLocaleLowerCase", "toLocaleUpperCase", "toLowerCase", "toUpperCase",
];

/// What a number inherits from `Number.prototype` besides [`OBJECT`].
const NUMBER: &[&str] = &["toExponential", "toFixed", "toPrecision"];

/// How `createUrl` builds a request URL from the stored `comfyUiUrl`, which `new URL` parsed.
enum Base {
    /// `new URL(pathname, baseUrl)`.
    Relative(String),
    /// `new URL(comfyUiUrl + pathname)`, for a stored URL that ends in `/api`.
    Api(String),
}

impl Base {
    fn new(source: &str) -> Self {
        if source.ends_with("/api") { Base::Api(source.to_owned()) } else { Base::Relative(source.to_owned()) }
    }

    /// `createUrl(pathname, params)`, where `search` is the serialized parameters; `None` where `new URL` throws.
    fn create(&self, pathname: &str, search: &str, budget: &Budget) -> Result<Option<String>, Error> {
        let parsed = match self {
            Base::Relative(source) => match Url::parse_in(source, None, budget)? {
                Ok(base) => Url::parse_in(pathname, Some(&base), budget)?,
                Err(invalid) => Err(invalid),
            },
            Base::Api(source) => Url::parse_in(&format!("{source}{pathname}"), None, budget)?,
        };
        let Ok(mut url) = parsed else { return Ok(None) };
        url.set_search(search)?;
        Ok(Some(url.href().to_owned()))
    }

    /// The bytes the base URL holds.
    fn bytes(&self) -> usize {
        match self { Base::Relative(text) | Base::Api(text) => text.len() }
    }
}

/// The `/history` polling state.
struct Poll {
    /// The prompt id as a property key.
    key: Units,
    start: f64,
}

enum Stage {
    Submit,
    History(Poll),
    Wait(Poll),
    View,
}

pub(super) struct Comfy {
    base: Base,
    /// The owned bytes of `base`, which the call keeps until it ends.
    _kept: Charge,
    /// `db.comfyConfig.timeout * 1000`.
    timeout: f64,
    stage: Stage,
}

/// A thrown error inside the `try` of a branch that alerts it and returns `false`.
pub(super) fn caught(flow: Result<Flow, Fault>) -> Result<Flow, Fault> {
    match flow {
        Err(Fault::Thrown(error)) => Ok(Flow::Done(Finish::falsy().error(error))),
        other => other,
    }
}

/// `JSON.parse(source)`. Text that is not JSON throws a `SyntaxError`, worded as `response.json()` words it here.
pub(super) fn json_parse(source: &[u16], budget: &Budget) -> Result<Value, Fault> {
    match json::parse_json_text(&Text::from_units(source, budget)?, budget) {
        Ok(value) => Ok(value),
        Err(Error::Syntax { byte }) => {
            // An isolated surrogate is three bytes both in the parser's input and as U+FFFD here.
            let source = lossy(source);
            let rest = source.get(byte..).unwrap_or("");
            Err(Fault::Thrown(utf16(&if rest.bytes().all(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r')) {
                "SyntaxError: Unexpected end of JSON input".to_owned()
            } else {
                format!("SyntaxError: Invalid JSON at position {}", source.get(..byte).map_or(0, |before| before.encode_utf16().count()))
            })))
        }
        Err(other) => Err(other.into()),
    }
}

/// A canonical array index, as a property key names one.
fn array_index(key: &[u16]) -> Option<usize> {
    let digits = String::from_utf16(key).ok()?;
    if digits.is_empty() || (digits.len() > 1 && digits.starts_with('0')) || !digits.bytes().all(|byte| byte.is_ascii_digit()) { return None; }
    digits.parse::<u32>().ok().filter(|&index| index != u32::MAX).map(|index| index as usize)
}

fn is_length(key: &[u16]) -> bool { key.iter().copied().eq("length".encode_utf16()) }

/// `base[key]` for a key of any text; a read on `null` or `undefined` throws.
fn property<'a>(base: Js<'a>, key: &[u16], budget: &Budget) -> Result<Js<'a>, Fault> {
    match base {
        Js::Undefined | Js::Value(Value::Undefined | Value::Null) => {
            let what = if matches!(base, Js::Value(Value::Null)) { "null" } else { "undefined" };
            Err(Fault::Thrown(concat(&[&utf16(&format!("TypeError: Cannot read properties of {what} (reading '")), key, &utf16("')")])))
        }
        Js::Value(Value::Object(members)) => {
            for (name, value) in members.as_slice() {
                budget.work(key.len().min(name.len_units()) + 1)?;
                if name.units().eq(key.iter().copied()) { return Ok(Js::Value(value)); }
            }
            Ok(Js::Undefined)
        }
        // A string or an array has only its indices and `length` among the keys JSON data can name.
        other => match String::from_utf16(key) {
            Ok(key) if key.is_ascii() => read(other, &key, budget),
            _ => Ok(Js::Undefined),
        },
    }
}

fn member_mut<'a>(members: &'a mut [(Text, Value)], key: &[u16], budget: &Budget) -> Result<Option<&'a mut Value>, Error> {
    for (name, value) in members.iter_mut() {
        budget.work(key.len().min(name.len_units()) + 1)?;
        if name.units().eq(key.iter().copied()) { return Ok(Some(value)); }
    }
    Ok(None)
}

/// `items[key] = value` as JSON writes the array afterwards: an index past the end leaves holes, which JSON writes as
/// `null`, `length` resizes the array, and any other name is not written.
fn assign_item(items: &mut OwnedVec<Value>, key: &[u16], value: &[u16], budget: &Budget) -> Result<(), Fault> {
    let holes = |items: &mut OwnedVec<Value>, length: usize| -> Result<(), Error> {
        while items.as_slice().len() < length {
            budget.work(1)?;
            items.push(Value::Null)?;
        }
        Ok(())
    };
    if is_length(key) {
        let length = to_number(&Text::from_units(value, budget)?, budget)?;
        if length.fract() != 0.0 || !(0.0..=f64::from(u32::MAX)).contains(&length) { return Err(thrown("RangeError: Invalid array length")); }
        items.truncate(length as usize);
        return Ok(holes(items, length as usize)?);
    }
    let Some(index) = array_index(key) else { return Ok(()) };
    let value = Value::Text(Text::from_units(value, budget)?);
    holes(items, index)?;
    match items.as_mut_slice().get_mut(index) {
        Some(item) => *item = value,
        None => items.push(value)?,
    }
    Ok(())
}

/// `prompt[node].inputs[input] = value` in strict mode code.
fn assign(prompt: &mut Value, node: &[u16], input: &[u16], value: &[u16], budget: &Budget) -> Result<(), Fault> {
    let quoted = |text: &str, key: &[u16]| Fault::Thrown(concat(&[&utf16(text), key, &utf16("')")]));
    let unset = || quoted("TypeError: Cannot set properties of undefined (setting '", input);
    let inherited = match prompt {
        Value::Array(_) => ARRAY,
        Value::Text(_) => STRING,
        Value::Number(_) => NUMBER,
        _ => &[],
    };
    // `prompt[node]`, where a string's characters, a string's or an array's `length` and missing keys hold no `inputs`.
    let found: Option<&mut Value> = match prompt {
        Value::Undefined => return Err(quoted("TypeError: Cannot read properties of undefined (reading '", node)),
        Value::Null => return Err(quoted("TypeError: Cannot read properties of null (reading '", node)),
        Value::Object(members) => member_mut(members.as_mut_slice(), node, budget)?,
        Value::Array(items) => {
            let items = items.as_mut_slice();
            match array_index(node) {
                Some(index) if index < items.len() => Some(&mut items[index]),
                _ if is_length(node) => return Err(unset()),
                _ => None,
            }
        }
        Value::Text(text) => {
            if is_length(node) || array_index(node).is_some_and(|index| index < text.len_units()) { return Err(unset()); }
            None
        }
        Value::Bool(_) | Value::Number(_) => None,
    };
    // A missing node named like a property the prompt inherits is read from its prototype, which holds no `inputs`.
    if found.is_none() && OBJECT.iter().chain(inherited).any(|name| node.iter().copied().eq(name.encode_utf16())) { return Err(unset()); }
    let inputs = match found {
        None | Some(Value::Undefined) => return Err(thrown("TypeError: Cannot read properties of undefined (reading 'inputs')")),
        Some(Value::Null) => return Err(thrown("TypeError: Cannot read properties of null (reading 'inputs')")),
        Some(Value::Object(members)) => member_mut(members.as_mut_slice(), &utf16("inputs"), budget)?,
        Some(_) => None,
    };
    match inputs {
        None | Some(Value::Undefined) => Err(unset()),
        Some(Value::Null) => Err(quoted("TypeError: Cannot set properties of null (setting '", input)),
        Some(object @ Value::Object(_)) => {
            // Without an own `__proto__`, the inherited setter takes the string and does nothing.
            let proto = input.iter().copied().eq("__proto__".encode_utf16());
            if proto && object.get(b"__proto__", budget)?.is_none() { return Ok(()); }
            Ok(object.define(Text::from_units(input, budget)?, Value::Text(Text::from_units(value, budget)?), budget)?)
        }
        Some(Value::Array(items)) => assign_item(items, input, value, budget),
        Some(Value::Text(text)) => {
            let shown = units(text);
            let read_only = is_length(input) || array_index(input).is_some_and(|index| index < shown.len());
            let start = if read_only { "TypeError: Cannot assign to read only property '" } else { "TypeError: Cannot create property '" };
            let middle = if read_only { "' of string '" } else { "' on string '" };
            Err(Fault::Thrown(concat(&[&utf16(start), input, &utf16(middle), &shown, &utf16("'")])))
        }
        Some(primitive) => {
            let kind = if matches!(primitive, Value::Bool(_)) { "boolean" } else { "number" };
            let shown = to_string(Js::Value(primitive), budget)?;
            Err(Fault::Thrown(concat(&[&utf16("TypeError: Cannot create property '"), input, &utf16(&format!("' on {kind} '")), &shown, &utf16("'")])))
        }
    }
}

/// `input.replaceAll(search, replacement)` for a nonempty ASCII `search`: with no capture groups, `$$`, `$&`, `` $` ``
/// and `$'` in `replacement` are expanded and every other `$` stays as written. `None` when nothing matches.
fn replace_all(input: &[u16], search: &str, replacement: &[u16], budget: &Budget) -> Result<Option<Units>, Error> {
    let search = utf16(search);
    budget.work(input.len() + 1)?;
    let mut positions = Vec::new();
    let mut at = 0;
    while at + search.len() <= input.len() {
        if input[at..at + search.len()] == search[..] { positions.push(at); at += search.len(); } else { at += 1; }
    }
    if positions.is_empty() { return Ok(None); }
    let dollar = u16::from(b'$');
    let mut output = Vec::new();
    let mut end = 0;
    for position in positions {
        output.extend_from_slice(&input[end..position]);
        let after = position + search.len();
        let mut index = 0;
        while index < replacement.len() {
            let expanded: Option<&[u16]> = if replacement[index] == dollar && index + 1 < replacement.len() {
                match replacement[index + 1] {
                    0x24 => Some(&[0x24]),
                    0x26 => Some(&input[position..after]),
                    0x60 => Some(&input[..position]),
                    0x27 => Some(&input[after..]),
                    _ => None,
                }
            } else {
                None
            };
            match expanded {
                Some(part) => {
                    budget.work(part.len() + 1)?;
                    output.extend_from_slice(part);
                    index += 2;
                }
                None => {
                    output.push(replacement[index]);
                    index += 1;
                }
            }
        }
        end = after;
    }
    output.extend_from_slice(&input[end..]);
    budget.work(output.len() + 1)?;
    Ok(Some(output))
}

/// The workflow mode walk: every string input with `{{risu_prompt}}` and then `{{risu_neg}}` replaced, and every
/// numeric `seed` input set to `Math.floor(Math.random() * 1000000000)`, node by node and input by input in key order.
fn fill(prompt: &mut Value, positive: &[u16], negative: &[u16], rng: &mut dyn Rng, budget: &Budget) -> Result<(), Fault> {
    let convert = || thrown("TypeError: Cannot convert undefined or null to object");
    let nodes: Vec<&mut Value> = match prompt {
        Value::Undefined | Value::Null => return Err(convert()),
        Value::Bool(_) | Value::Number(_) => return Ok(()),
        // A character of a string has no `inputs`.
        Value::Text(text) => return if text.len_units() == 0 { Ok(()) } else { Err(convert()) },
        Value::Array(items) => items.as_mut_slice().iter_mut().collect(),
        Value::Object(members) => members.as_mut_slice().iter_mut().map(|(_, node)| node).collect(),
    };
    for node in nodes {
        budget.work(1)?;
        let inputs = match node {
            Value::Null => return Err(thrown("TypeError: Cannot read properties of null (reading 'inputs')")),
            Value::Object(members) => member_mut(members.as_mut_slice(), &utf16("inputs"), budget)?,
            _ => None,
        };
        match inputs {
            None | Some(Value::Undefined | Value::Null) => return Err(convert()),
            Some(Value::Bool(_) | Value::Number(_)) => {}
            Some(Value::Text(text)) => {
                if text.len_units() != 0 {
                    // Writing a character back to the string throws.
                    let shown = units(text);
                    return Err(Fault::Thrown(concat(&[&utf16("TypeError: Cannot assign to read only property '0' of string '"), &shown, &utf16("'")])));
                }
            }
            Some(Value::Array(items)) => {
                for item in items.as_mut_slice() {
                    if let Value::Text(text) = item { *text = substituted(text, positive, negative, budget)?; }
                }
            }
            Some(Value::Object(members)) => {
                for (name, item) in members.as_mut_slice() {
                    budget.work(1)?;
                    match item {
                        Value::Text(text) => *text = substituted(text, positive, negative, budget)?,
                        Value::Number(_) if name.equals_ascii(b"seed") => *item = Value::Number((rng.random()? * 1_000_000_000.0).floor()),
                        _ => {}
                    }
                }
            }
        }
    }
    Ok(())
}

fn substituted(text: &Text, positive: &[u16], negative: &[u16], budget: &Budget) -> Result<Text, Error> {
    let mut current = units(text);
    let mut changed = false;
    for (search, replacement) in [("{{risu_prompt}}", positive), ("{{risu_neg}}", negative)] {
        if let Some(replaced) = replace_all(&current, search, replacement, budget)? {
            current = replaced;
            changed = true;
        }
    }
    if changed { Text::from_units(&current, budget) } else { text.copy(budget) }
}

/// `new URLSearchParams(params).toString()` of string values, each converted to a USV string first.
fn form_urlencoded(pairs: &[(&str, Units)]) -> String {
    let values: Vec<String> = pairs.iter().map(|(_, value)| lossy(value)).collect();
    risunest_url::form_serialize(pairs.iter().zip(&values).map(|((name, _), value)| (*name, value.as_str())))
}

/// `Object.values(value)`, each value passed to `visit` in order with a work charge, which also checks cancellation.
fn each_value<'a>(value: Js<'a>, budget: &Budget, mut visit: impl FnMut(Js<'a>) -> Result<(), Fault>) -> Result<(), Fault> {
    let mut each = |item: Js<'a>| -> Result<(), Fault> {
        budget.work(1)?;
        visit(item)
    };
    match value {
        Js::Undefined | Js::Value(Value::Undefined | Value::Null) => Err(thrown("TypeError: Cannot convert undefined or null to object")),
        Js::Value(Value::Object(members)) => members.as_slice().iter().try_for_each(|(_, member)| each(Js::Value(member))),
        Js::Value(Value::Array(items)) => items.as_slice().iter().try_for_each(|item| each(Js::Value(item))),
        Js::Value(Value::Text(text)) => text.units().try_for_each(|unit| each(Js::Unit(unit))),
        Js::Unit(unit) => each(Js::Unit(unit)),
        Js::Value(Value::Bool(_) | Value::Number(_)) | Js::Number(_) => Ok(()),
    }
}

/// `fetchNative(url, { headers: { 'Content-Type': 'application/json' }, method: 'GET' })`, which on Tauri always goes
/// through the HTTP plugin.
fn native_get(url: Option<String>, budget: &Budget) -> Result<Need, Fault> {
    let Some(url) = url else { return Err(thrown("TypeError: Invalid URL")) };
    let url = match fetch_url(&url, budget)? {
        FetchUrl::Send(url) => url,
        FetchUrl::Failed(error) => return Err(thrown(error)),
        FetchUrl::Refused => return Err(thrown("TypeError: Unsupported URL scheme")),
    };
    let request = HttpRequestSpec {
        method: HttpMethod::Get,
        url,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: Vec::new(),
        response: ResponseKind::Buffered,
    };
    Ok(Need::Http(HttpNeed { request, transport: Transport::Native, max_response_bytes: MAX_RESPONSE_BYTES, read_body: crate::exchange::ReadBody::Always, idle_timeout_ms: Some(crate::exchange::FETCH_NATIVE_IDLE_TIMEOUT_MS) }))
}

/// `db.comfyConfig.timeout * 1000`; an array or object reads as empty text.
fn timeout_ms(value: Js<'_>, budget: &Budget) -> Result<f64, Fault> {
    let seconds = match value {
        Js::Undefined | Js::Value(Value::Undefined) => f64::NAN,
        Js::Value(Value::Null | Value::Array(_) | Value::Object(_)) => 0.0,
        Js::Value(Value::Bool(flag)) => f64::from(u8::from(*flag)),
        Js::Value(Value::Number(number)) => *number,
        Js::Number(number) => number,
        Js::Value(Value::Text(text)) => to_number(text, budget)?,
        Js::Unit(unit) => to_number(&Text::from_units(&[unit], budget)?, budget)?,
    };
    Ok(seconds * 1000.0)
}

impl Generation {
    pub(super) fn comfy(&mut self, session: &mut Session, legacy: bool, budget: &Budget) -> Result<Flow, Fault> {
        let config = self.settings.get("comfyConfig", budget)?;
        // The destructuring of `db.comfyConfig` and `new URL(db.comfyUiUrl)` come before the `try`.
        if let Js::Undefined | Js::Value(Value::Undefined | Value::Null) = config {
            let what = if matches!(config, Js::Value(Value::Null)) { "null" } else { "undefined" };
            return Err(thrown(&format!("TypeError: Cannot destructure property 'workflow' of 'db.comfyConfig' as it is {what}.")));
        }
        let source = lossy(&stored_string(self.settings.get("comfyUiUrl", budget)?, budget)?);
        if Url::parse_in(&source, None, budget)?.is_err() { return Err(thrown("TypeError: Invalid URL")); }
        let base = Base::new(&source);
        let base_bytes = budget.reserve_owned(base.bytes())?;
        let workflow = stored_string(read(config, "workflow", budget)?, budget)?;
        let mut names: [Units; 4] = Default::default();
        if legacy {
            for (slot, key) in names.iter_mut().zip(["posNodeID", "posInputName", "negNodeID", "negInputName"]) {
                *slot = stored_string(read(config, key, budget)?, budget)?;
            }
        }
        let timeout = timeout_ms(read(config, "timeout", budget)?, budget)?;
        let state = Comfy { base, _kept: base_bytes, timeout, stage: Stage::Submit };
        caught(self.comfy_prompt(session, state, &workflow, legacy.then_some(names), budget))
    }

    fn comfy_prompt(&mut self, session: &mut Session, state: Comfy, workflow: &[u16], legacy: Option<[Units; 4]>, budget: &Budget) -> Result<Flow, Fault> {
        let mut prompt = json_parse(workflow, budget)?;
        match legacy {
            Some([positive_node, positive_input, negative_node, negative_input]) => {
                assign(&mut prompt, &positive_node, &positive_input, &self.prompt, budget)?;
                assign(&mut prompt, &negative_node, &negative_input, &self.negative, budget)?;
            }
            None => fill(&mut prompt, &self.prompt, &self.negative, session.rng.as_mut(), budget)?,
        }
        let Some(url) = state.base.create("/prompt", "", budget)? else { return Err(thrown("TypeError: Invalid URL")) };
        let mut body = utf16("{");
        if let Some(text) = json::stringify(&prompt, budget)? {
            body.extend(utf16("\"prompt\":"));
            body.extend(text.units());
        }
        body.push(u16::from(b'}'));
        budget.work(url.len() + body.len() + 1)?;
        let plain_fetch = self.settings.get("usePlainFetch", budget)?.truthy();
        match global_fetch(&url, &[("Content-Type", utf16("application/json"))], &body, plain_fetch, budget)? {
            Request::Need(need) => {
                self.waiting = Waiting::Comfy(Box::new(state));
                Ok(Flow::Need(need))
            }
            Request::Failed(data) => {
                let data = Value::Text(Text::from_units(&data, budget)?);
                self.comfy_submitted(session, state, Fetched { ok: false, data }, budget)
            }
        }
    }

    fn comfy_submitted(&mut self, session: &mut Session, mut state: Comfy, fetched: Fetched, budget: &Budget) -> Result<Flow, Fault> {
        if !fetched.ok {
            // `fetchWrapper` throws `new Error(JSON.stringify(response.data))`.
            return Err(Fault::Thrown(concat(&[&utf16("Error: "), &json_text(&mut self.held, &fetched.data, budget)?])));
        }
        if matches!(fetched.data, Value::Null) {
            return Err(thrown("TypeError: Cannot destructure property 'prompt_id' of '(intermediate value)' as it is null."));
        }
        // `` console.log(`prompt id: ${id}`) `` converts the id before the first `/history` request.
        let key = kept(&mut self.held, &[], read(Js::Value(&fetched.data), "prompt_id", budget)?, budget)?;
        state.stage = Stage::History(Poll { key, start: session.clock.now_ms() });
        self.comfy_history(state, budget)
    }

    fn comfy_history(&mut self, state: Comfy, budget: &Budget) -> Result<Flow, Fault> {
        let need = native_get(state.base.create("/history", "", budget)?, budget)?;
        self.waiting = Waiting::Comfy(Box::new(state));
        Ok(Flow::Need(need))
    }

    pub(super) fn comfy_replied(&mut self, session: &mut Session, state: Comfy, reply: Reply, budget: &Budget) -> Result<Flow, Fault> {
        caught(self.comfy_step(session, state, reply, budget))
    }

    fn comfy_step(&mut self, session: &mut Session, mut state: Comfy, reply: Reply, budget: &Budget) -> Result<Flow, Fault> {
        match std::mem::replace(&mut state.stage, Stage::Submit) {
            Stage::Submit => {
                let fetched = super::wire::fetched(reply, budget)?;
                self.comfy_submitted(session, state, fetched, budget)
            }
            Stage::History(poll) => {
                let history = match reply {
                    Reply::Http(response) => response_json(&response.body, budget)?,
                    Reply::Failed { error } => return Ok(Flow::Done(native_failed(&error))),
                    _ => return Err(ServiceError::Protocol("image-reply").into()),
                };
                let item = property(Js::Value(&history), &poll.key, budget)?;
                if item.truthy() {
                    let search = view_search(&mut self.held, item, budget)?;
                    let need = native_get(state.base.create("/view", &search, budget)?, budget)?;
                    state.stage = Stage::View;
                    self.waiting = Waiting::Comfy(Box::new(state));
                    return Ok(Flow::Need(need));
                }
                if session.clock.now_ms() - poll.start >= state.timeout {
                    return Ok(Flow::Done(Finish::falsy().message(utf16("Error: Image generation took longer than expected."))));
                }
                state.stage = Stage::Wait(poll);
                self.waiting = Waiting::Comfy(Box::new(state));
                Ok(Flow::Need(Need::Wait { ms: 1000.0 }))
            }
            Stage::Wait(poll) => {
                if !matches!(reply, Reply::Waited) { return Err(ServiceError::Protocol("image-reply").into()); }
                state.stage = Stage::History(poll);
                self.comfy_history(state, budget)
            }
            Stage::View => {
                // The bytes are the image whatever the status is.
                let body = match reply {
                    Reply::Http(response) => response.body,
                    Reply::Failed { error } => return Ok(Flow::Done(native_failed(&error))),
                    _ => return Err(ServiceError::Protocol("image-reply").into()),
                };
                let prefix = utf16("data:image/png;base64,");
                let length = prefix.len() + body.len().div_ceil(3) * 4;
                self.held.charge(length, budget)?;
                let mut image = Vec::with_capacity(length);
                image.extend_from_slice(&prefix);
                base64(&body, &mut image);
                Ok(Flow::Done(if self.inlay { Finish::returned(image) } else { self.emotion(session, image) }))
            }
        }
    }
}

/// A failed `fetchNative` request: the plugin rejects with a string, which the `catch` alerts whole.
fn native_failed(error: &Text) -> Finish { Finish::falsy().message(units(error)) }

/// The parameters of the `/view` request: `Object.values(item.outputs).flatMap(output => output.images)[0]` and its
/// `filename`, `subfolder` and `type`. `flatMap` reads `images` of every output, so one after the first image still
/// throws for `null`.
fn view_search<'a>(held: &mut Held, item: Js<'a>, budget: &Budget) -> Result<String, Fault> {
    let mut first = None;
    each_value(read(item, "outputs", budget)?, budget, |output| {
        match read(output, "images", budget)? {
            Js::Value(Value::Array(images)) => {
                if let Some(image) = images.as_slice().first() { first.get_or_insert(Js::Value(image)); }
            }
            other => { first.get_or_insert(other); }
        }
        Ok(())
    })?;
    let info = first.unwrap_or(Js::Undefined);
    let fields = [read(info, "filename", budget)?, read(info, "subfolder", budget)?, read(info, "type", budget)?];
    let mut pairs = Vec::with_capacity(3);
    for (name, value) in ["filename", "subfolder", "type"].into_iter().zip(fields) {
        pairs.push((name, kept(held, &[], value, budget)?));
    }
    Ok(form_urlencoded(&pairs))
}

#[cfg(test)]
mod tests {
    use super::{form_urlencoded, replace_all};
    use crate::js::{lossy, utf16};
    use risunest_ir::{Budget, Limits};
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    fn budget() -> Budget {
        Budget::new(Limits { max_owned_bytes: 1 << 24, max_json_bytes: 1 << 20, max_text_units: 1 << 20, max_values: 1 << 16, max_depth: 64, max_work: 1 << 30 },
            Arc::new(AtomicBool::new(false))).unwrap()
    }

    // What `input.replaceAll(search, replacement)` returns in Node 24.12.0.
    #[test]
    fn replace_all_expands_dollar_patterns() {
        let b = budget();
        for (input, replacement, expected) in [
            ("a{{x}}b", "[$&]", "a[{{x}}]b"),
            ("a{{x}}b", "[$`|$']", "a[a|b]b"),
            ("{{x}}{{x}}", "$$1$1$01$<n>$", "$1$1$01$<n>$$1$1$01$<n>$"),
            ("p{{x}}q{{x}}r", "<$'>", "p<q{{x}}r>q<r>r"),
            ("{{x}}}", "y", "y}"),
        ] {
            let replaced = replace_all(&utf16(input), "{{x}}", &utf16(replacement), &b).unwrap().unwrap();
            assert_eq!(lossy(&replaced), expected, "{input} {replacement}");
        }
        assert!(replace_all(&utf16("{{x"), "{{x}}", &utf16("y"), &b).unwrap().is_none());
    }

    // What `new URLSearchParams(params).toString()` returns in Node 24.12.0.
    #[test]
    fn search_params_serialize_as_form_data() {
        let mut lone = utf16("a");
        lone.push(0xd800);
        let pairs = [("filename", utf16("A b+c&d=e/~*-._!'()한")), ("subfolder", utf16("")), ("type", lone)];
        assert_eq!(form_urlencoded(&pairs), "filename=A+b%2Bc%26d%3De%2F%7E*-._%21%27%28%29%ED%95%9C&subfolder=&type=a%EF%BF%BD");
    }
}
