//! Lua values as Wasmoon reads them into JS, and back.
use super::{Budget, Conversion, ScalarConversion};
use mlua::{Function, Lua, MultiValue, Value};
use risunest_lua_engine::{js_number, js_string_bytes, js_string_units, js_unchanged, units_are, HistoryReader, Js, Lease, Node, NumberArgument, PreparedHistory,
    Prototype, Scalar, ValueLimits, VariableValue};
use std::{cell::{Cell, RefCell}, rc::Rc};

pub(super) struct Input<'a> {
    lua: &'a Lua,
    control: Conversion<'a>,
    limits: ValueLimits,
    nodes: Cell<usize>,
    bytes: Cell<usize>,
    key_string: Option<Function>,
    graph: Vec<Node>,
    null:Option<mlua::AnyUserData>,
    reserve:Option<&'a dyn Fn(usize)->Result<Lease,String>>,
    leased:Cell<usize>,
    output_precharged:Cell<bool>,
    leases:RefCell<Vec<Lease>>,
}

#[derive(Debug)]
enum AdmissionFailure {Limit(&'static str),Quota(String)}
impl std::fmt::Display for AdmissionFailure {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        match self{Self::Limit(v)=>f.write_str(v),Self::Quota(v)=>f.write_str(v)}
    }
}
impl std::error::Error for AdmissionFailure {}
pub(super) fn limit(message:&'static str)->mlua::Error{mlua::Error::external(AdmissionFailure::Limit(message))}
fn admission(error:&mlua::Error)->Option<&AdmissionFailure>{
    match error{
        mlua::Error::ExternalError(error)=>error.downcast_ref::<AdmissionFailure>(),
        mlua::Error::CallbackError {cause,..}|mlua::Error::WithContext {cause,..}|mlua::Error::BadArgument {cause,..}=>admission(cause),
        _=>None,
    }
}
pub(super) fn quota_label(error:&mlua::Error)->Option<&str>{match admission(error){Some(AdmissionFailure::Quota(v))=>Some(v),_=>None}}
pub(super) fn is_limit(error:&mlua::Error)->bool{matches!(admission(error),Some(AdmissionFailure::Limit(_)))}

fn error(message: &'static str) -> mlua::Error { mlua::Error::runtime(message) }

impl<'a> Input<'a> {
    pub(super) fn new(lua: &'a Lua, budget: &'a Rc<RefCell<Option<Budget>>>, limits: ValueLimits, key_string: Option<Function>) -> Self {
        Self { lua, control: Conversion::new(lua, budget, limits), limits, nodes: Cell::new(0),
            bytes: Cell::new(0), key_string, graph: Vec::new(),null:None,reserve:None,leased:Cell::new(0),output_precharged:Cell::new(false),leases:RefCell::new(Vec::new()) }
    }

    pub(super) fn with_null(mut self,null:Option<mlua::AnyUserData>)->Self{self.null=null;self}

    pub(super) fn with_reserver(mut self,reserve:&'a dyn Fn(usize)->Result<Lease,String>)->Self{self.reserve=Some(reserve);self}

    /// The caller holds the complete output scratch lease until encoding returns.
    pub(super) fn precharged_output(&self){self.output_precharged.set(true);}

    pub(super) fn check(&self) -> mlua::Result<()> { self.control.check() }

    pub(super) fn max_text(&self) -> usize { self.limits.utf8_bytes }

    fn charge(&self, bytes: usize) -> mlua::Result<()> {
        self.control.step(bytes)?;
        let next=self.bytes.get().checked_add(bytes).filter(|bytes|*bytes<=self.limits.utf8_bytes)
            .ok_or_else(||limit("values input byte limit exceeded"))?;
        if let Some(reserve)=self.reserve.filter(|_|!self.output_precharged.get()) {
            if next>self.leased.get(){
                let target=next.checked_add(4095).map(|v|v/4096*4096).ok_or_else(||limit("values input byte limit exceeded"))?;
                let overhead=4*std::mem::size_of::<Lease>();
                let lease=reserve(target-self.leased.get()+overhead).map_err(|label|mlua::Error::external(AdmissionFailure::Quota(label)))?;
                self.leases.borrow_mut().push(lease);
                self.leased.set(target);
            }
        }
        self.bytes.set(next);
        Ok(())
    }

    fn node(&self, depth: usize) -> mlua::Result<()> {
        self.control.step(0)?;
        if depth > self.limits.depth { return Err(limit("values input depth limit exceeded")); }
        self.nodes.set(self.nodes.get().checked_add(1).filter(|nodes| *nodes <= self.limits.nodes)
            .ok_or_else(|| limit("values input node limit exceeded"))?);
        self.charge(std::mem::size_of::<Js>())
    }

    /// Monotonic admission includes vector capacity and overlapping UTF-8/UTF-16 copies.
    fn charge_text(&self, bytes: usize) -> mlua::Result<()> {
        self.charge(bytes.checked_mul(8).and_then(|n| n.checked_add(64)).ok_or_else(|| limit("values input byte limit exceeded"))?)
    }

    fn text(&self, bytes: &[u8]) -> mlua::Result<Vec<u16>> {
        self.charge_text(bytes.len())?;
        let result = js_string_units(bytes);
        self.control.step(0)?;
        Ok(result)
    }

    pub(super) fn scalar(&self, value: Value) -> mlua::Result<Scalar> { self.converted_scalar(value, false) }

    /// `scalar` for a host argument: each isolated surrogate the text holds becomes one U+FFFD, as TS's next save stores it.
    pub(super) fn scalar_argument(&self, value: Value) -> mlua::Result<Scalar> { self.converted_scalar(value, true) }

    fn converted_scalar(&self, value: Value, lossy: bool) -> mlua::Result<Scalar> {
        self.node(0)?;
        Ok(match value {
            Value::Nil => Scalar::Nil,
            Value::UserData(value) if self.null.as_ref().is_some_and(|null|null.to_pointer()==value.to_pointer())=>Scalar::Nil,
            Value::Boolean(value) => Scalar::Boolean(value),
            Value::Integer(value) => Scalar::Number(value as f64),
            Value::Number(value) => Scalar::Number(value),
            Value::String(value) => {
                let bytes = value.as_bytes();
                if let Some(text) = js_unchanged(&bytes) {
                    self.charge_text(bytes.len())?;
                    return Ok(Scalar::String(text.to_owned()));
                }
                let units = self.text(&bytes)?;
                Scalar::String(if lossy { String::from_utf16_lossy(&units) } else { String::from_utf16(&units)
                    .map_err(|_| error("values compatibility: unpaired UTF-16 store string"))? })
            }
            // The Wasmoon profile leaves it to the host function what such an argument means.
            _ if lossy && self.null.is_some() => Scalar::Other,
            _ => return Err(error("unsupported scalar value")),
        })
    }

    pub(super) fn encode_scalar(&self, value: &Scalar, budget: &'a Rc<RefCell<Option<Budget>>>) -> mlua::Result<Value> {
        self.control.step(0)?;
        match value {
            Scalar::Nil if self.null.is_some()=>Ok(Value::UserData(self.null.as_ref().ok_or_else(||error("missing null value"))?.clone())),
            Scalar::String(text) => {
                self.node(0)?;
                self.charge(text.len())?;
                let prefix = text.split('\0').next().unwrap_or("");
                Ok(Value::String(self.lua.create_string(prefix.as_bytes())?))
            }
            _ => ScalarConversion::new(self.lua, budget, self.limits).encode(value),
        }
    }

    fn stringify_key(&self, key: Value) -> mlua::Result<Vec<u16>> {
        self.node(0)?;
        let value: mlua::LuaString = self.key_string.as_ref().ok_or_else(|| error("missing key converter"))?.call(key)?;
        self.text(&value.as_bytes())
    }

    fn convert(&mut self, value: Value, depth: usize, seen: &mut Vec<(usize, usize)>) -> mlua::Result<Js> {
        self.node(depth)?;
        Ok(match value {
            Value::Nil => Js::Null,
            Value::Boolean(value) => Js::Boolean(value),
            Value::Integer(value) => Js::Number(value as f64),
            Value::Number(value) => Js::Number(value),
            Value::String(value) => Js::Text(self.text(&value.as_bytes())?),
            Value::Function(_) => Js::Function,
            Value::UserData(value) if self.null.as_ref().is_some_and(|null|null.to_pointer()==value.to_pointer())=>Js::Null,
            Value::Table(table) => {
                if let Some(meta) = table.metatable() {
                    match meta.raw_get::<Value>("__name")? {
                        Value::Nil => (),
                        Value::String(name) => { self.text(&name.as_bytes())?; }
                        _ => (),
                    }
                }
                let identity = table.to_pointer() as usize;
                if let Some((_, id)) = seen.iter().find(|(pointer, _)| *pointer == identity) { return Ok(Js::Reference(*id)); }
                let mut sequential = true;
                let mut count = 0_usize;
                // Wasmoon classifies before registering the table in its seen map.
                for pair in table.clone().pairs::<Value, Value>() {
                    let (key, _) = pair?;
                    count = count.checked_add(1).ok_or_else(|| limit("values input node limit exceeded"))?;
                    let key = self.stringify_key(key)?;
                    self.charge(64)?;
                    sequential &= units_are(&key, &count.to_string());
                }
                self.charge(4 * (std::mem::size_of::<Node>() + 2 * std::mem::size_of::<usize>()))?;
                let id = self.graph.len();
                self.graph.push(if sequential && count > 0 { Node::Array(Vec::new()) }
                    else { Node::Object { own: Vec::new(), prototype: Prototype::Builtin } });
                seen.push((identity, id));
                // A second live traversal is observable through key __tostring.
                for pair in table.pairs::<Value, Value>() {
                    let (key, value) = pair?;
                    let key = self.stringify_key(key)?;
                    let value = self.convert(value, depth + 1, seen)?;
                    self.assign(id, key, value)?;
                }
                Js::Reference(id)
            }
            // A promise, an Error or a coroutine cannot be stored either.
            _ => Js::Function,
        })
    }

    fn proto_setter(&self, id: usize, key: &[u16]) -> mlua::Result<bool> {
        let Node::Object { own, prototype } = &self.graph[id] else { return Ok(false); };
        if own.iter().any(|(name, _)| name == key) { return Ok(false); }
        let mut prototype = prototype;
        for _ in 0..=self.graph.len() {
            self.check()?;
            match prototype {
                Prototype::Builtin => return Ok(units_are(key, "__proto__")),
                Prototype::Null => return Ok(false),
                Prototype::Value(Js::Function) => {
                    if ["name", "length", "caller", "arguments"].iter().any(|name| units_are(key, name)) {
                        return Err(error("cannot assign inherited function property"));
                    }
                    return Ok(units_are(key, "__proto__"));
                }
                Prototype::Value(Js::Reference(next)) => match &self.graph[*next] {
                    Node::Object { own, prototype: next } => {
                        if own.iter().any(|(name, _)| name == key) { return Ok(false); }
                        prototype = next;
                    }
                    Node::Array(_) => return Ok(units_are(key, "__proto__")),
                },
                Prototype::Value(_) => return Ok(false),
            }
        }
        Err(error("cyclic object prototype"))
    }

    fn assign(&mut self, id: usize, key: Vec<u16>, value: Js) -> mlua::Result<()> {
        if matches!(&self.graph[id], Node::Array(_)) {
            self.charge(4 * std::mem::size_of::<Js>())?;
            if let Node::Array(items) = &mut self.graph[id] { items.push(value); }
            return Ok(());
        }
        if self.proto_setter(id, &key)? {
            let next = match &value {
                Js::Null => Prototype::Null,
                Js::Reference(_) | Js::Function => Prototype::Value(value.clone()),
                _ => return Ok(()),
            };
            let mut cursor = &next;
            for _ in 0..=self.graph.len() {
                self.check()?;
                match cursor {
                    Prototype::Value(Js::Reference(next)) => {
                        if *next == id { return Err(error("cyclic object prototype")); }
                        if let Node::Object { prototype, .. } = &self.graph[*next] { cursor = prototype; } else { break; }
                    }
                    _ => break,
                }
            }
            if let Node::Object { prototype, .. } = &mut self.graph[id] { *prototype = next; }
            return Ok(());
        }
        self.charge(4 * std::mem::size_of::<(Vec<u16>, Js)>())?;
        if let Node::Object { own, .. } = &mut self.graph[id] {
            if let Some((_, previous)) = own.iter_mut().find(|(name, _)| name == &key) { *previous = value; }
            else { own.push((key, value)); }
        }
        Ok(())
    }

    fn cloneable(&self, value: &Js, seen: &mut Vec<bool>, depth: usize) -> mlua::Result<()> {
        self.node(depth)?;
        match value {
            Js::Function => Err(error("values input could not be cloned")),
            Js::Reference(id) if !seen[*id] => {
                seen[*id] = true;
                match &self.graph[*id] {
                    Node::Array(items) => for value in items { self.cloneable(value, seen, depth + 1)?; },
                    Node::Object { own, .. } => for (_, value) in own { self.cloneable(value, seen, depth + 1)?; },
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn truthy(value: &Js) -> bool {
        match value { Js::Undefined|Js::Null => false, Js::Boolean(value) => *value,
            Js::Number(value) => *value != 0.0 && !value.is_nan(), Js::Text(value) => !value.is_empty(), _ => true }
    }

    fn append_text(&self, output: &mut Vec<u16>, text: &[u16]) -> mlua::Result<()> {
        self.charge(text.len().checked_mul(4).and_then(|n| n.checked_add(16)).ok_or_else(|| limit("values input byte limit exceeded"))?)?;
        output.extend_from_slice(text);
        Ok(())
    }

    fn primitive_text(&self, value: &Js, output: &mut Vec<u16>, arrays: &mut Vec<usize>, depth: usize) -> mlua::Result<bool> {
        self.node(depth)?;
        match value {
            Js::Undefined=>self.append_text(output,&[117,110,100,101,102,105,110,101,100])?,
            Js::Null => self.append_text(output, &[110,117,108,108])?,
            Js::Boolean(value) => self.append_text(output, if *value { &[116,114,117,101] } else { &[102,97,108,115,101] })?,
            Js::Number(value) => {
                self.charge(2048)?;
                let text = if value.is_nan() { "NaN".into() } else if *value == f64::INFINITY { "Infinity".into() }
                    else if *value == f64::NEG_INFINITY { "-Infinity".into() } else if *value == 0.0 { "0".into() } else { value.to_string() };
                self.append_text(output, &text.encode_utf16().collect::<Vec<_>>())?;
            }
            Js::Text(value) => self.append_text(output, value)?,
            Js::Reference(id) => match &self.graph[*id] {
                Node::Object { own, .. } => {
                    if own.iter().any(|(key, _)| units_are(key, "toString")) { return Ok(false); }
                    self.append_text(output, &[91,111,98,106,101,99,116,32,79,98,106,101,99,116,93])?;
                }
                Node::Array(items) => {
                    if arrays.contains(id) { return Ok(true); }
                    self.charge(4 * std::mem::size_of::<usize>())?;
                    arrays.push(*id);
                    for (index, value) in items.iter().enumerate() {
                        if index > 0 { self.append_text(output, &[44])?; }
                        if !matches!(value, Js::Null) && !self.primitive_text(value, output, arrays, depth + 1)? { arrays.pop(); return Ok(false); }
                    }
                    arrays.pop();
                }
            },
            Js::Function => return Ok(false),
        }
        Ok(true)
    }

    fn number(&self, value: Option<&Js>) -> mlua::Result<NumberArgument> {
        let number = match value {
            None|Some(Js::Undefined) => f64::NAN,
            Some(Js::Null) => 0.0,
            Some(Js::Boolean(value)) => if *value { 1.0 } else { 0.0 },
            Some(Js::Number(value)) => *value,
            Some(Js::Text(value)) => { self.charge(value.len())?; js_number(value) },
            Some(value) => {
                let mut text = Vec::new();
                if !self.primitive_text(value, &mut text, &mut Vec::new(), 0)? { return Ok(NumberArgument::Invalid); }
                self.charge(text.len())?;
                js_number(&text)
            }
        };
        self.check()?;
        Ok(NumberArgument::Value(number))
    }

    pub(super) fn variables(&mut self, arguments: MultiValue) -> mlua::Result<Vec<VariableValue>> {
        let mut roots = Vec::new();
        for value in arguments {
            self.charge(4 * std::mem::size_of::<Js>())?;
            roots.push(self.convert(value, 0, &mut Vec::new())?);
        }
        self.check()?;
        VariableValue::from_graph(roots, std::mem::take(&mut self.graph), self.limits).map_err(mlua::Error::external)
    }

    pub(super) fn variable_scratch(&self,value:&VariableValue)->mlua::Result<usize> {
        let mut bytes=value.nodes().len().checked_mul(4*std::mem::size_of::<Option<mlua::Table>>()).ok_or_else(||limit("values output scratch limit exceeded"))?;
        bytes=bytes.saturating_add(value.nodes().len().min(self.limits.depth).saturating_mul(256)).saturating_add(512);
        let text_bytes=|v:&Js|match v{Js::Text(v)=>v.len().saturating_mul(8).saturating_add(64),_=>0};
        bytes=bytes.saturating_add(text_bytes(value.root()));
        for (id,node) in value.nodes().iter().enumerate() {
            self.node(0)?;
            match node {
                Node::Array(items)=>for item in items{bytes=bytes.saturating_add(text_bytes(item));},
                Node::Object {..}=>{
                    let mut cursor=Some(id);
                    for _ in 0..=value.nodes().len(){
                        self.node(0)?;
                        let Some(id)=cursor.take() else{break};
                        match &value.nodes()[id]{
                            Node::Object {own,prototype}=>{
                                for (key,item) in own{
                                    self.node(0)?;
                                    bytes=bytes.saturating_add(key.len().saturating_mul(8).saturating_add(192)).saturating_add(text_bytes(item));
                                }
                                if let Prototype::Value(Js::Reference(next))=prototype{cursor=Some(*next);}
                            }
                            Node::Array(items)=>bytes=bytes.saturating_add(items.len().saturating_mul(256)),
                        }
                    }
                }
            }
        }
        self.check()?;
        Ok(bytes)
    }

    pub(super) fn encode_variable(&self, value: &VariableValue, budget: &'a Rc<RefCell<Option<Budget>>>) -> mlua::Result<Value> {
        fn encode(input:&Input<'_>, value:&VariableValue, current:&Js, memo:&mut [Option<mlua::Table>], depth:usize,
            budget:&Rc<RefCell<Option<Budget>>>) -> mlua::Result<Value> {
            input.node(depth)?;
            Ok(match current {
                Js::Undefined=>Value::Nil,
                Js::Null => input.null.as_ref().map_or(Value::Nil,|null|Value::UserData(null.clone())),
                Js::Boolean(v) => Value::Boolean(*v),
                Js::Number(v) => ScalarConversion::new(input.lua,budget,input.limits).encode(&Scalar::Number(*v))?,
                Js::Text(v) => {
                    input.charge(v.len().saturating_mul(8).saturating_add(64))?;
                    Value::String(input.lua.create_string(js_string_bytes(v))?)
                }
                Js::Function => return Err(error("unsupported values-profile function")),
                Js::Reference(id) => {
                    if let Some(table) = &memo[*id] { return Ok(Value::Table(table.clone())); }
                    let table=input.lua.create_table()?;
                    memo[*id]=Some(table.clone());
                    match &value.nodes()[*id] {
                        Node::Array(items) => for (index,item) in items.iter().enumerate() {
                            table.raw_set(index+1,encode(input,value,item,memo,depth+1,budget)?)?;
                        },
                        Node::Object {..} => {
                            let mut cursor=Some(*id);
                            let mut seen=std::collections::BTreeSet::new();
                            for _ in 0..=value.nodes().len() {
                                let Some(id)=cursor.take() else {break};
                                match &value.nodes()[id] {
                                    Node::Object {own,prototype} => {
                                        for (key,item) in own {
                                            input.node(depth)?;
                                            input.charge(key.len().saturating_mul(4).saturating_add(64))?;
                                            if seen.insert(key.clone()) {
                                                table.raw_set(input.lua.create_string(js_string_bytes(key))?,encode(input,value,item,memo,depth+1,budget)?)?;
                                            }
                                        }
                                        if let Prototype::Value(Js::Reference(next))=prototype {cursor=Some(*next);}
                                    }
                                    Node::Array(items) => for (index,item) in items.iter().enumerate() {
                                        let key=index.to_string().encode_utf16().collect::<Vec<_>>();
                                        input.node(depth)?;
                                        input.charge(key.len().saturating_mul(4).saturating_add(64))?;
                                        if seen.insert(key.clone()) {table.raw_set(input.lua.create_string(js_string_bytes(&key))?,encode(input,value,item,memo,depth+1,budget)?)?;}
                                    },
                                }
                            }
                        }
                    }
                    Value::Table(table)
                }
            })
        }
        self.charge(value.nodes().len().saturating_mul(4*std::mem::size_of::<Option<mlua::Table>>()))?;
        let mut memo=vec![None;value.nodes().len()];
        let result=encode(self,value,value.root(),&mut memo,0,budget)?;
        self.check()?;
        Ok(result)
    }

    pub(super) fn history(&mut self, arguments: MultiValue, reader: HistoryReader) -> mlua::Result<PreparedHistory> {
        let mut converted = Vec::new();
        for value in arguments {
            // getStackValues starts a new Wasmoon seen map for every argument.
            self.charge(4 * std::mem::size_of::<Js>())?;
            converted.push(self.convert(value, 0, &mut Vec::new())?);
        }
        self.charge(self.graph.len())?;
        let mut seen = vec![false; self.graph.len()];
        for value in &converted { self.cloneable(value, &mut seen, 0)?; }
        let result = match reader {
            HistoryReader::Full => PreparedHistory::Full,
            HistoryReader::One => PreparedHistory::One(self.number(converted.get(1))?),
            HistoryReader::Recent => {
                let number = if converted.get(1).is_none_or(|value| !Self::truthy(value)) { NumberArgument::Value(0.0) }
                    else { self.number(converted.get(1))? };
                PreparedHistory::Recent(match number {
                    NumberArgument::Value(value) if !value.is_nan() => NumberArgument::Value(value.floor().max(0.0)),
                    value => value,
                })
            }
        };
        self.check()?;
        Ok(result)
    }
}
