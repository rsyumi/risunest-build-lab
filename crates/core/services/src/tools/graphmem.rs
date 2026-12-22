//! `GraphMemClient` of `src/ts/process/mcp/graphmem.ts`: memory entries kept as a JSON array in the chat variable
//! `graphmem_graph` of the selected chat. `writeMemory` appends an entry; `readMemory` embeds the entry names and the
//! query terms. Every failure of a tool call is returned as text.

use super::{caught, destructure, joined_content, owned, text_content, Call, Flow, Outcome};
use crate::exchange::{EmbedInput, EmbedPurpose, Need, Reply, ServiceError};
use crate::js::{self, read, to_string, utf16, Fault, Js};
use risunest_ir::num::to_number;
use risunest_ir::{json, Budget, Error, OwnedVec, Text, Value};

/// `serverInfo`: the `MCPClientLike` defaults with the name, version and instructions the constructor sets.
const SERVER_INFO: &str = r#"{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"GraphMem","version":"1.0.0"},"instructions":"Memory management using graph database."}"#;

/// What `getToolList()` resolves with.
const TOOLS: &str = r#"[{"name":"writeMemory","description":"Write a memory entry to the graph database.","inputSchema":{"type":"object","properties":{"name":{"type":"string","description":"The name of the memory entry."},"summary":{"type":"string","description":"A brief summary of the memory entry."},"connections":{"type":"array","items":{"type":"string","description":"Names of related memory entries."},"description":"Connections to other memory entries."}},"required":["name","summary"]}},{"name":"readMemory","description":"Read a memory entry from the graph database.","inputSchema":{"type":"object","properties":{"query":{"type":"array","items":{"type":"string"},"description":"The query terms to search for memory entries."},"search_depth":{"type":"number","description":"The depth of connections to explore in the graph. default is 2."}},"required":["query"]}}]"#;

const VARIABLE: &str = "graphmem_graph";

/// `embedDocuments` embeds the names in batches of this many.
const BATCH: usize = 50;

pub(super) fn server_info(budget: &Budget) -> Result<Value, Error> { json::parse_json(SERVER_INFO, budget) }

/// Where a run waits.
pub(super) enum Pending {
    /// `writeMemory` read the variable; `entry` is what it appends.
    Appending { entry: Value, name: Value },
    /// `writeMemory` stored the graph.
    Stored { name: Value },
    /// `readMemory` read the variable.
    Reading { query: Value, depth: Value },
    /// A batch of names is out; the names from the index on follow.
    Documents(Search, usize),
    /// The embedding of the query term at the index is out.
    Query(Search, usize),
}

/// A `readMemory` past its checks: the stored entries, a non-empty array, and the arguments.
pub(super) struct Search {
    graph: Value,
    query: Value,
    depth: Value,
}

impl Search {
    fn entries(&self) -> &[Value] { self.graph.stored_list() }
    fn terms(&self) -> &[Value] { self.query.stored_list() }
}

pub(super) fn start(call: Call, budget: &Budget) -> Result<Flow<Pending>, ServiceError> {
    Ok(match call {
        Call::Connect => Flow::Done(Outcome::Returned(server_info(budget)?)),
        Call::ListTools => Flow::Done(Outcome::Returned(json::parse_json(TOOLS, budget)?)),
        Call::CallTool { name, arguments } => {
            let args = arguments.as_ref().map_or(Js::Undefined, Js::Value);
            let flow = if name.equals_ascii(b"writeMemory") {
                write_memory(args, budget)
            } else if name.equals_ascii(b"readMemory") {
                read_memory(args, budget)
            } else {
                return Ok(Flow::Done(Outcome::Returned(joined_content("Unknown tool: ", &js::units(&name), budget)?)));
            };
            settle(flow, budget)?
        }
        Call::Close => Flow::Done(Outcome::Returned(Value::Undefined)),
    })
}

pub(super) fn resume(pending: Pending, reply: Reply, budget: &Budget) -> Result<Flow<Pending>, ServiceError> {
    let flow = match (pending, reply) {
        (Pending::Appending { entry, name }, Reply::ChatVariable(stored)) => append(entry, name, &stored, budget),
        (Pending::Stored { name }, Reply::Written) => {
            let mut text = utf16("Memory entry \"");
            match to_string(Js::Value(&name), budget) {
                Ok(name) => text.extend(name),
                Err(fault) => return settle(Err(fault), budget),
            }
            text.extend(utf16("\" written successfully."));
            budget.work(text.len())?;
            Ok(Flow::Done(Outcome::Returned(text_content(js::text(&text, budget)?, budget)?)))
        }
        (Pending::Reading { query, depth }, Reply::ChatVariable(stored)) => checked(query, depth, &stored, budget),
        (Pending::Documents(search, next), Reply::Embedded(_)) if next < search.entries().len() => documents(search, next, budget),
        (Pending::Documents(search, _), Reply::Embedded(_)) => queries(search, budget),
        (Pending::Query(search, index), Reply::Embedded(_)) => query(search, index + 1, budget),
        (Pending::Documents(..) | Pending::Query(..), Reply::EmbedFailed(message)) => {
            let message = message.map_or_else(|| utf16("Unknown error occurred"), |message| js::units(&message));
            return Ok(Flow::Done(Outcome::Returned(joined_content("Error: ", &message, budget)?)));
        }
        _ => return Err(ServiceError::Protocol("tools-reply")),
    };
    settle(flow, budget)
}

/// `callTool`'s catch: what a tool throws is returned as `Error: ` and its message.
fn settle(flow: Result<Flow<Pending>, Fault>, budget: &Budget) -> Result<Flow<Pending>, ServiceError> {
    match flow {
        Ok(flow) => Ok(flow),
        Err(Fault::Thrown(error)) => Ok(Flow::Done(Outcome::Returned(joined_content("Error: ", &caught(&error), budget)?))),
        Err(Fault::Stop(error)) => Err(error),
    }
}

fn returned(text: &str, budget: &Budget) -> Result<Flow<Pending>, Fault> {
    Ok(Flow::Done(Outcome::Returned(text_content(Text::from_str(text, budget)?, budget)?)))
}

fn variable() -> Need { Need::ReadChatVariable { key: VARIABLE } }

/// `JSON.parse(getChatVar("graphmem_graph"))`, `None` where it throws.
fn parse(stored: &Text, budget: &Budget) -> Result<Option<Value>, Error> {
    match json::parse_json_text(stored, budget) {
        Ok(value) => Ok(Some(value)),
        Err(Error::Syntax { .. }) => Ok(None),
        Err(other) => Err(other),
    }
}

/// `handleWriteMemory(args)` up to the read of the variable.
fn write_memory(args: Js<'_>, budget: &Budget) -> Result<Flow<Pending>, Fault> {
    destructure(args, "name")?;
    let name = owned(read(args, "name", budget)?, budget)?;
    let summary = owned(read(args, "summary", budget)?, budget)?;
    let connections = match read(args, "connections", budget)? {
        Js::Undefined => Value::Array(OwnedVec::new(budget)?),
        connections => owned(connections, budget)?,
    };
    let mut entry = Value::Object(OwnedVec::new(budget)?);
    entry.define(Text::from_str("name", budget)?, owned(Js::Value(&name), budget)?, budget)?;
    entry.define(Text::from_str("summary", budget)?, summary, budget)?;
    entry.define(Text::from_str("connections", budget)?, connections, budget)?;
    Ok(Flow::Ask(Pending::Appending { entry, name }, variable()))
}

/// The stored array, or an empty one when the variable holds anything else, with `entry` pushed, written back as JSON.
fn append(entry: Value, name: Value, stored: &Text, budget: &Budget) -> Result<Flow<Pending>, Fault> {
    let mut graph = match parse(stored, budget)? {
        Some(Value::Array(graph)) => graph,
        _ => OwnedVec::new(budget)?,
    };
    graph.push(entry)?;
    let value = json::stringify(&Value::Array(graph), budget)?.ok_or(Error::Invariant("graphmem-graph"))?;
    Ok(Flow::Ask(Pending::Stored { name }, Need::WriteChatVariable { key: VARIABLE, value }))
}

/// `handleReadMemory(args)` up to the read of the variable.
fn read_memory(args: Js<'_>, budget: &Budget) -> Result<Flow<Pending>, Fault> {
    destructure(args, "query")?;
    let query = owned(read(args, "query", budget)?, budget)?;
    let depth = match read(args, "search_depth", budget)? {
        Js::Undefined => Value::Number(2.0),
        depth => owned(depth, budget)?,
    };
    Ok(Flow::Ask(Pending::Reading { query, depth }, variable()))
}

/// The checks of `handleReadMemory` on the arguments and the stored graph, and `graph.map(g => g.name)`, which reads
/// every entry before the first batch goes out.
fn checked(query: Value, depth: Value, stored: &Text, budget: &Budget) -> Result<Flow<Pending>, Fault> {
    let graph = parse(stored, budget)?;
    if query.array().is_none_or(<[Value]>::is_empty) { return returned("Query must be a non-empty array of strings.", budget); }
    let Some(graph) = graph.filter(|graph| graph.array().is_some_and(|entries| !entries.is_empty())) else {
        return returned("No memory entries found in the graph database.", budget);
    };
    budget.work(graph.stored_list().len())?;
    for entry in graph.stored_list() { read(Js::Value(entry), "name", budget)?; }
    documents(Search { graph, query, depth }, 0, budget)
}

/// A string where `getEmbeds` takes one: the string itself, anything else as a stored value reads, and an absent or
/// null value as empty text.
fn embedded_text(value: Js<'_>, budget: &Budget) -> Result<Text, Error> {
    match value {
        Js::Value(value) => match value.stored_text(budget)? {
            Some(text) => Ok(text),
            None => Text::from_str("", budget),
        },
        Js::Unit(unit) => js::text(&[unit], budget),
        Js::Number(number) => Value::Number(number).to_text(budget),
        Js::Undefined => Text::from_str("", budget),
    }
}

/// The batch of names that starts at `from`.
fn documents(search: Search, from: usize, budget: &Budget) -> Result<Flow<Pending>, Fault> {
    let entries = search.entries();
    let end = entries.len().min(from + BATCH);
    let mut names = Vec::with_capacity(end - from);
    for entry in &entries[from..end] { names.push(embedded_text(read(Js::Value(entry), "name", budget)?, budget)?); }
    Ok(Flow::Ask(Pending::Documents(search, end), Need::Embed { purpose: EmbedPurpose::Document, input: EmbedInput::Batch(names) }))
}

// `embedDocuments` returns the vectors without adding them to the processor, so each `similaritySearch` compares the
// query vector with no stored vector and finds nothing: every term is embedded once (when `0 < search_depth`), its
// vector is discarded, the later depths have nothing to search for, and every term ends with no entries. The run asks
// for the same embeddings and returns the same empty entries.

/// The loop over the query terms, after the names: `depth < search_depth` converts `search_depth` to a number on its
/// first test, which throws for an object with its own `toString`.
fn queries(search: Search, budget: &Budget) -> Result<Flow<Pending>, Fault> {
    let depth = match &search.depth {
        Value::Number(number) => *number,
        Value::Bool(value) => f64::from(u8::from(*value)),
        Value::Null => 0.0,
        Value::Undefined => f64::NAN,
        Value::Text(text) => to_number(text, budget)?,
        other => to_number(&js::text(&to_string(Js::Value(other), budget)?, budget)?, budget)?,
    };
    if 0.0 < depth { query(search, 0, budget) } else { results(&search, budget) }
}

/// The embedding of the term at `index`, or the results after the last.
fn query(search: Search, index: usize, budget: &Budget) -> Result<Flow<Pending>, Fault> {
    budget.work(1)?;
    let Some(term) = search.terms().get(index) else { return results(&search, budget) };
    let term = embedded_text(Js::Value(term), budget)?;
    Ok(Flow::Ask(Pending::Query(search, index), Need::Embed { purpose: EmbedPurpose::Query, input: EmbedInput::One(term) }))
}

/// `JSON.stringify(results, null, 2)`, each term with no entries.
fn results(search: &Search, budget: &Budget) -> Result<Flow<Pending>, Fault> {
    let mut results = OwnedVec::new(budget)?;
    for term in search.terms() {
        budget.work(1)?;
        let mut result = Value::Object(OwnedVec::new(budget)?);
        result.define(Text::from_str("queryTerm", budget)?, owned(Js::Value(term), budget)?, budget)?;
        result.define(Text::from_str("entries", budget)?, Value::Array(OwnedVec::new(budget)?), budget)?;
        results.push(result)?;
    }
    let text = js::stringify_indented(&Value::Array(results), budget)?.ok_or(Error::Invariant("graphmem-results"))?;
    Ok(Flow::Done(Outcome::Returned(text_content(text, budget)?)))
}
