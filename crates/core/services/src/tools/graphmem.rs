//! `GraphMemClient` of `src/ts/process/mcp/graphmem.ts`: memory entries kept as a JSON array in the chat variable
//! `graphmem_graph` of the selected chat. `writeMemory` appends an entry; `readMemory` searches the entry names for each
//! query term and follows the connections of what it finds. Every failure of a tool call is returned as text.

use super::{caught, destructure, joined_content, owned, text_content, Call, Flow, Outcome};
use crate::exchange::{Need, Reply, ServiceError};
use crate::js::{self, read, to_string, utf16, Fault, Js};
use risunest_ir::num::to_number;
use risunest_ir::{json, Budget, Error, OwnedVec, Text, Value};

/// `serverInfo`: the `MCPClientLike` defaults with the name, version and instructions the constructor sets.
const SERVER_INFO: &str = r#"{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"GraphMem","version":"1.0.0"},"instructions":"Memory management using graph database."}"#;

/// What `getToolList()` resolves with.
const TOOLS: &str = r#"[{"name":"writeMemory","description":"Write a memory entry to the graph database.","inputSchema":{"type":"object","properties":{"name":{"type":"string","description":"The name of the memory entry."},"summary":{"type":"string","description":"A brief summary of the memory entry."},"connections":{"type":"array","items":{"type":"string","description":"Names of related memory entries."},"description":"Connections to other memory entries."}},"required":["name","summary"]}},{"name":"readMemory","description":"Read a memory entry from the graph database.","inputSchema":{"type":"object","properties":{"query":{"type":"array","items":{"type":"string"},"description":"The query terms to search for memory entries."},"search_depth":{"type":"number","description":"The depth of connections to explore in the graph. default is 2."}},"required":["query"]}}]"#;

const VARIABLE: &str = "graphmem_graph";

/// A reading that follows many connections would otherwise return most of a large graph.
const MAX_ENTRIES_PER_TERM: usize = 30;

/// The search ranks every name, so only the closest ones belong to the answer.
const CLOSEST: usize = 3;

pub(super) fn server_info(budget: &Budget) -> Result<Value, Error> { json::parse_json(SERVER_INFO, budget) }

/// Where a run waits.
pub(super) enum Pending {
    /// `writeMemory` read the variable; `entry` is what it appends.
    Appending { entry: Value, name: Value },
    /// `writeMemory` stored the graph.
    Stored { name: Value },
    /// `readMemory` read the variable.
    Reading { query: Value, depth: Value },
    /// The search for the text is out.
    Searching(Search, Text),
}

/// A `readMemory` past its checks: the stored entries, a non-empty array, and the arguments.
pub(super) struct Search {
    graph: Value,
    query: Value,
    depth: f64,
    /// The name of each entry as a search embeds it.
    names: Vec<Text>,
    /// The answered searches, each with the entries of its closest names. The terms share them.
    searches: Vec<(Text, Vec<usize>)>,
    /// The entries of each finished term, as indices into the graph.
    results: Vec<Vec<usize>>,
}

/// What following one term gives.
enum Walk {
    Found(Vec<usize>),
    /// The walk needs this search. It starts over with the answer among `searches`.
    Search(Text),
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
        (Pending::Searching(mut search, query), Reply::Ranked(names)) => {
            let closest = search.closest(&names, budget)?;
            search.searches.push((query, closest));
            search.advance(budget)
        }
        (Pending::Searching(..), Reply::SearchFailed(message)) => {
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

/// The checks of `handleReadMemory` on the arguments and the stored graph, and `graph.map(g => g.name)`.
fn checked(query: Value, depth: Value, stored: &Text, budget: &Budget) -> Result<Flow<Pending>, Fault> {
    let graph = parse(stored, budget)?;
    if query.array().is_none_or(<[Value]>::is_empty) { return returned("Query must be a non-empty array of strings.", budget); }
    let Some(graph) = graph.filter(|graph| graph.array().is_some_and(|entries| !entries.is_empty())) else {
        return returned("No memory entries found in the graph database.", budget);
    };
    budget.work(graph.stored_list().len())?;
    let names = graph.stored_list().iter()
        .map(|entry| Ok(embedded_text(read(Js::Value(entry), "name", budget)?, budget)?)).collect::<Result<_, Fault>>()?;
    let depth = search_depth(&depth, budget)?;
    Search { graph, query, depth, names, searches: Vec::new(), results: Vec::new() }.advance(budget)
}

/// `search_depth` as the comparisons convert it, which throws for an object with its own `toString`.
fn search_depth(depth: &Value, budget: &Budget) -> Result<f64, Fault> {
    Ok(match depth {
        Value::Number(number) => *number,
        Value::Bool(value) => f64::from(u8::from(*value)),
        Value::Null => 0.0,
        Value::Undefined => f64::NAN,
        Value::Text(text) => to_number(text, budget)?,
        other => to_number(&js::text(&to_string(Js::Value(other), budget)?, budget)?, budget)?,
    })
}

/// A string where an embedding takes one: the string itself, anything else as a stored value reads, and an absent or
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

/// `a === b` for values of parsed JSON. Two arrays or objects are never the same reference.
fn same(a: Js<'_>, b: Js<'_>) -> bool {
    match (a, b) {
        (Js::Value(Value::Text(a)), Js::Value(Value::Text(b))) => a.equals(b),
        (Js::Value(Value::Number(a)), Js::Value(Value::Number(b))) => a == b,
        (Js::Value(Value::Bool(a)), Js::Value(Value::Bool(b))) => a == b,
        (Js::Value(Value::Null), Js::Value(Value::Null)) | (Js::Undefined, Js::Undefined) => true,
        _ => false,
    }
}

impl Search {
    fn entries(&self) -> &[Value] { self.graph.stored_list() }
    fn terms(&self) -> &[Value] { self.query.stored_list() }

    /// The entries of the closest names a search ranked.
    fn closest(&self, names: &[Option<Text>], budget: &Budget) -> Result<Vec<usize>, Error> {
        let mut found = Vec::new();
        for name in names.iter().take(CLOSEST).flatten() {
            budget.work(self.names.len())?;
            found.extend((0..self.names.len()).filter(|index| self.names[*index].equals(name)));
        }
        Ok(found)
    }

    /// Follows the terms that are left until one needs a search, or gives the results.
    fn advance(mut self, budget: &Budget) -> Result<Flow<Pending>, Fault> {
        while let Some(term) = self.terms().get(self.results.len()) {
            budget.work(1)?;
            match self.walk(term, budget)? {
                Walk::Found(entries) => self.results.push(entries),
                Walk::Search(text) => {
                    let need = Need::Search { documents: self.documents(budget)?, query: text.copy(budget)? };
                    return Ok(Flow::Ask(Pending::Searching(self, text), need));
                }
            }
        }
        results(&self, budget)
    }

    /// `[...new Set(names)]`.
    fn documents(&self, budget: &Budget) -> Result<Vec<Text>, Error> {
        let mut seen = std::collections::HashSet::new();
        let mut documents = Vec::new();
        for name in &self.names {
            budget.work(name.len_units().saturating_add(1))?;
            if seen.insert(js::units(name)) { documents.push(name.copy(budget)?); }
        }
        Ok(documents)
    }

    /// The entries an earlier search for the same text found, or the text to search for.
    fn searched(&self, term: Js<'_>, budget: &Budget) -> Result<Result<&[usize], Text>, Error> {
        let text = embedded_text(term, budget)?;
        budget.work(self.searches.len())?;
        Ok(match self.searches.iter().find(|(query, _)| query.equals(&text)) {
            Some((_, found)) => Ok(found),
            None => Err(text),
        })
    }

    /// The entries of one term: those a search finds, then those their connections name, level by level.
    fn walk(&self, term: &Value, budget: &Budget) -> Result<Walk, Fault> {
        let mut entries = Vec::new();
        let mut found = Vec::new();
        if self.depth > 0.0 {
            match self.searched(Js::Value(term), budget)? {
                Ok(closest) => found.extend_from_slice(closest),
                Err(text) => return Ok(Walk::Search(text)),
            }
        }
        let mut depth = 1.0;
        while !found.is_empty() {
            budget.work(found.len())?;
            found.retain(|entry| !entries.contains(entry));
            for entry in found.iter().take(MAX_ENTRIES_PER_TERM - entries.len()) {
                if !entries.contains(entry) { entries.push(*entry); }
            }
            if depth >= self.depth || entries.len() == MAX_ENTRIES_PER_TERM { break; }
            depth += 1.0;

            let mut connections = Vec::new();
            for entry in &found {
                let value = read(Js::Value(&self.entries()[*entry]), "connections", budget)?;
                let listed = match value {
                    Js::Undefined | Js::Value(Value::Null) => continue,
                    Js::Value(Value::Array(listed)) => listed.as_slice().iter().map(Js::Value).collect(),
                    value => vec![value],
                };
                for connection in listed {
                    budget.work(connections.len().saturating_add(1))?;
                    if !connections.iter().any(|known| same(*known, connection)) { connections.push(connection); }
                }
            }
            found.clear();
            for connection in connections {
                let before = found.len();
                budget.work(self.entries().len())?;
                for (index, entry) in self.entries().iter().enumerate() {
                    if same(read(Js::Value(entry), "name", budget)?, connection) { found.push(index); }
                }
                if found.len() > before { continue; }
                match self.searched(connection, budget)? {
                    Ok(closest) => found.extend_from_slice(closest),
                    Err(text) => return Ok(Walk::Search(text)),
                }
            }
        }
        Ok(Walk::Found(entries))
    }
}

/// `JSON.stringify(results, null, 2)`.
fn results(search: &Search, budget: &Budget) -> Result<Flow<Pending>, Fault> {
    let mut results = OwnedVec::new(budget)?;
    for (term, found) in search.terms().iter().zip(&search.results) {
        let mut entries = OwnedVec::new(budget)?;
        for index in found { entries.push(owned(Js::Value(&search.entries()[*index]), budget)?)?; }
        let mut result = Value::Object(OwnedVec::new(budget)?);
        result.define(Text::from_str("queryTerm", budget)?, owned(Js::Value(term), budget)?, budget)?;
        result.define(Text::from_str("entries", budget)?, Value::Array(entries), budget)?;
        results.push(result)?;
    }
    let text = js::stringify_indented(&Value::Array(results), budget)?.ok_or(Error::Invariant("graphmem-results"))?;
    Ok(Flow::Done(Outcome::Returned(text_content(text, budget)?)))
}
