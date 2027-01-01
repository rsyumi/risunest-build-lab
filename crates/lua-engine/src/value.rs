//! Values that leave a script: scalars, and the graph that Wasmoon makes of a table.
use super::{js_number, units_are, Error};
use std::sync::Arc;

/// Per conversion boundary, including every repeated alias expansion and map key.
#[derive(Clone, Copy, Debug)]
pub struct ValueLimits {
    pub depth: usize,
    pub nodes: usize,
    pub utf8_bytes: usize,
}

impl Default for ValueLimits {
    fn default() -> Self { Self { depth: 128, nodes: 16_384, utf8_bytes: 8 * 1024 * 1024 } }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Scalar {
    Nil,
    Boolean(bool),
    Number(f64),
    String(String),
    /// An argument that is no scalar: a table, a function, a promise or a coroutine.
    Other,
}

/// A JS value of a [`VariableValue`].
#[derive(Clone, Debug)]
pub enum Js { Undefined, Null, Boolean(bool), Number(f64), Text(Vec<u16>),
    /// The node with this index. Values that share a node share its index, also in a cycle.
    Reference(usize),
    /// A function, and whatever else has no JS form.
    Function }

#[derive(Clone, Debug)]
pub enum Prototype { Builtin, Null, Value(Js) }

/// An array or an object, with its properties in their order.
#[derive(Clone, Debug)]
pub enum Node { Array(Vec<Js>), Object { own: Vec<(Vec<u16>, Js)>, prototype: Prototype } }

/// A bounded Wasmoon-converted argument. The existing graph preserves aliases and enumerable prototypes while
/// retained by the host; exporting own properties produces the tree the persistent JSON boundary writes.
#[derive(Clone)]
pub struct VariableValue { root: Js, graph: Arc<Vec<Node>>, limits: ValueLimits, lease:Option<Arc<dyn std::any::Any+Send+Sync>> }

impl std::fmt::Debug for VariableValue {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        f.debug_struct("VariableValue").field("root",&self.root).field("nodes",&self.graph.len()).finish()
    }
}

impl PartialEq for VariableValue {
    fn eq(&self, other: &Self) -> bool {
        match (&self.root, &other.root) {
            (Js::Undefined,Js::Undefined)|(Js::Null, Js::Null) => true,
            (Js::Boolean(a), Js::Boolean(b)) => a == b,
            (Js::Number(a), Js::Number(b)) => a == b,
            (Js::Text(a), Js::Text(b)) => a == b,
            (Js::Reference(a), Js::Reference(b)) => a == b && Arc::ptr_eq(&self.graph, &other.graph),
            _ => false,
        }
    }
}

pub enum ValueEvent<'a> { Undefined, Null, Boolean(bool), Number(f64), Text(&'a [u16]), Array(usize), Object(usize), Key(&'a [u16]), End }

pub trait ValueVisitor { fn visit(&mut self, event: ValueEvent<'_>) -> Result<(), String>; }

/// Property coercion streams through the caller's work and allocation budget, including temporary joins.
pub trait PropertyKeyVisitor: ValueVisitor {
    fn checkpoint(&mut self) -> Result<(), String>;
    fn reserve(&mut self, bytes: usize) -> Result<(), String>;
    fn number_units(&mut self, value: f64) -> Result<Vec<u16>, String>;
}

#[derive(Clone,Copy)]
enum Property<'a> { Value(&'a Js), Length(usize), ObjectText, ArrayText, ArrayJoin, ValueOf, Absent }

struct KeyConversion<'a,'b> {value:&'a VariableValue,visitor:&'b mut dyn PropertyKeyVisitor,nodes:usize,bytes:usize}

impl<'a,'b> KeyConversion<'a,'b> {
    fn tick(&mut self,depth:usize)->Result<(),String>{
        self.visitor.checkpoint()?;
        self.nodes=self.nodes.checked_add(1).filter(|n|*n<=self.value.limits.nodes).ok_or("variable key node limit exceeded")?;
        if depth>self.value.limits.depth{return Err("variable key depth limit exceeded".into());}
        Ok(())
    }
    fn reserve(&mut self,bytes:usize)->Result<(),String>{
        self.bytes=self.bytes.checked_add(bytes).filter(|n|*n<=self.value.limits.utf8_bytes).ok_or("variable key byte limit exceeded")?;
        self.visitor.reserve(bytes)
    }
    fn lookup(&mut self,mut id:usize,name:&str,depth:usize)->Result<Property<'a>,String>{
        for _ in 0..=self.value.graph.len(){
            self.tick(depth)?;
            match &self.value.graph[id]{
                Node::Object {own,prototype}=>{
                    for (key,value) in own{
                        self.tick(depth)?;
                        if units_are(key,name){return Ok(Property::Value(value));}
                    }
                    match prototype{
                        Prototype::Value(Js::Reference(next))=>id=*next,
                        Prototype::Value(Js::Function)=>return Err("unsupported variable key function".into()),
                        Prototype::Builtin=>return Ok(match name{"toString"=>Property::ObjectText,"valueOf"=>Property::ValueOf,_=>Property::Absent}),
                        _=>return Ok(Property::Absent),
                    }
                }
                Node::Array(items)=>{
                    if name=="length"{return Ok(Property::Length(items.len()));}
                    if let Ok(index)=name.parse::<usize>(){
                        if name.bytes().all(|value|value.is_ascii_digit())&&(name=="0"||!name.starts_with('0')){if let Some(value)=items.get(index){return Ok(Property::Value(value));}}
                    }
                    return Ok(match name{"toString"=>Property::ArrayText,"join"=>Property::ArrayJoin,"valueOf"=>Property::ValueOf,_=>Property::Absent});
                }
            }
        }
        Err("variable key prototype limit exceeded".into())
    }
    fn copy(&mut self,value:&Js)->Result<Js,String>{
        if let Js::Text(text)=value{self.reserve(text.len().saturating_mul(2))?;}
        Ok(value.clone())
    }
    fn text(&mut self,text:&str)->Result<Js,String>{
        self.reserve(text.len().saturating_mul(2))?;
        Ok(Js::Text(text.encode_utf16().collect()))
    }
    fn append(&mut self,output:&mut Vec<u16>,text:&[u16])->Result<(),String>{
        let length=output.len().checked_add(text.len()).ok_or("variable key byte limit exceeded")?;
        if length>output.capacity(){
            let capacity=output.capacity().saturating_mul(2).max(length).max(4);
            self.reserve(capacity.saturating_mul(2))?;
            output.reserve_exact(capacity-output.len());
        }
        output.extend_from_slice(text);
        Ok(())
    }
    fn units(&mut self,value:Js)->Result<Vec<u16>,String>{
        match value{
            Js::Text(text)=>Ok(text),
            Js::Undefined=>match self.text("undefined")?{Js::Text(text)=>Ok(text),_=>unreachable!()},
            Js::Null=>match self.text("null")?{Js::Text(text)=>Ok(text),_=>unreachable!()},
            Js::Boolean(value)=>match self.text(if value{"true"}else{"false"})?{Js::Text(text)=>Ok(text),_=>unreachable!()},
            Js::Number(value)=>{self.reserve(128)?;self.visitor.number_units(value)},
            _=>Err("unsupported variable key primitive".into()),
        }
    }
    fn number(&mut self,value:&Js,depth:usize)->Result<f64,String>{
        let primitive=self.primitive(value,false,depth+1)?;
        Ok(match primitive{
            Js::Undefined=>f64::NAN,Js::Null=>0.0,Js::Boolean(value)=>if value{1.0}else{0.0},
            Js::Number(value)=>value,Js::Text(text)=>{self.reserve(text.len())?;js_number(&text)},_=>return Err("unsupported variable key primitive".into()),
        })
    }
    fn join(&mut self,receiver:usize,depth:usize)->Result<Js,String>{
        self.tick(depth)?;
        match self.lookup(receiver,"join",depth)?{
            Property::ArrayJoin=>{},
            Property::Value(Js::Function)=>return Err("unsupported variable key function".into()),
            _=>return self.text(if matches!(self.value.graph[receiver],Node::Array(_)){"[object Array]"}else{"[object Object]"}),
        }
        let length=match self.lookup(receiver,"length",depth)?{
            Property::Length(length)=>length,
            Property::Value(value)=>{
                let value=self.copy(value)?;
                let number=self.number(&value,depth+1)?;
                if number.is_nan()||number<=0.0{0}else{number.floor().min(9_007_199_254_740_991.0) as usize}
            }
            Property::Absent=>0,
            _=>return Err("unsupported variable key length".into()),
        };
        let mut output=Vec::new();
        for index in 0..length{
            self.tick(depth)?;
            if index>0{self.append(&mut output,&[44])?;}
            self.reserve(32)?;
            let key=index.to_string();
            let value=match self.lookup(receiver,&key,depth)?{
                Property::Value(value)=>Some(self.copy(value)?),Property::Absent=>None,
                Property::Length(length)=>Some(Js::Number(length as f64)),
                _=>return Err("unsupported variable key element".into()),
            };
            if let Some(value)=value.filter(|value|!matches!(value,Js::Null|Js::Undefined)){
                let primitive=self.primitive(&value,true,depth+1)?;
                let text=self.units(primitive)?;
                self.append(&mut output,&text)?;
            }
        }
        Ok(Js::Text(output))
    }
    fn primitive(&mut self,value:&Js,string_hint:bool,depth:usize)->Result<Js,String>{
        self.tick(depth)?;
        let Js::Reference(id)=value else{
            if matches!(value,Js::Function){return Err("unsupported variable key function".into());}
            return self.copy(value);
        };
        for name in if string_hint{["toString","valueOf"]}else{["valueOf","toString"]}{
            match self.lookup(*id,name,depth)?{
                Property::ObjectText=>return self.text(if matches!(self.value.graph[*id],Node::Array(_)){"[object Array]"}else{"[object Object]"}),
                Property::ArrayText=>return self.join(*id,depth+1),
                Property::Value(Js::Function)=>return Err("unsupported variable key function".into()),
                _=>{},
            }
        }
        Err("lua-script-error:cannot convert data key to primitive".into())
    }
}

/// What `VariableValue::visit_own_lenient` met: the functions it visited as `undefined`, a cycle that ended it, and the
/// depth of the deepest value it visited.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Leniency { pub functions: usize, pub cycle: bool, pub depth: usize }

impl VariableValue {
    /// The values `roots` over the nodes they share, as an engine reads the arguments of one call. A reference to a node
    /// that does not exist is a fault of that engine.
    pub fn from_graph(roots: Vec<Js>, nodes: Vec<Node>, limits: ValueLimits) -> Result<Vec<Self>, Error> {
        let known = |value: &Js| !matches!(value, Js::Reference(id) if *id >= nodes.len());
        let whole = roots.iter().all(known) && nodes.iter().all(|node| match node {
            Node::Array(items) => items.iter().all(known),
            Node::Object { own, prototype } => own.iter().all(|(_, value)| known(value))
                && !matches!(prototype, Prototype::Value(value) if !known(value)),
        });
        if !whole { return Err(Error::Fault("a value refers to a node that does not exist".into())); }
        let graph = Arc::new(nodes);
        Ok(roots.into_iter().map(|root| Self { root, graph: graph.clone(), limits, lease: None }).collect())
    }

    pub fn root(&self) -> &Js { &self.root }

    /// The nodes that [`Js::Reference`] counts.
    pub fn nodes(&self) -> &[Node] { &self.graph }

    pub fn undefined(limits:ValueLimits)->Self {Self {root:Js::Undefined,graph:Arc::new(Vec::new()),limits,lease:None}}
    pub fn is_undefined(&self)->bool {matches!(self.root,Js::Undefined)}
    pub fn is_function(&self)->bool {matches!(self.root,Js::Function)}

    /// Map keys use SameValueZero; assignment equality still uses strict equality.
    pub fn same_value_zero(&self,other:&Self)->bool {
        self==other || matches!((&self.root,&other.root),(Js::Number(a),Js::Number(b)) if a.is_nan() && b.is_nan())
    }

    pub fn key_comparison_work(&self,other:&Self)->usize {
        match (&self.root,&other.root) {(Js::Text(a),Js::Text(b))=>a.len().min(b.len()).saturating_add(1),_=>1}
    }

    pub fn text_units(&self)->Option<&[u16]> {
        match &self.root {Js::Text(text)=>Some(text),_=>None}
    }

    /// Takes caller-admitted UTF-16 text without normalizing its code units.
    pub fn text(units:Vec<u16>,limits:ValueLimits)->Self {
        Self {root:Js::Text(units),graph:Arc::new(Vec::new()),limits,lease:None}
    }

    pub fn scalar(value: Scalar, limits: ValueLimits) -> Self {
        let root = match value { Scalar::Nil => Js::Null, Scalar::Boolean(v) => Js::Boolean(v), Scalar::Number(v) => Js::Number(v),
            Scalar::String(v) => Js::Text(v.encode_utf16().collect()), Scalar::Other => Js::Function };
        Self { root, graph: Arc::new(Vec::new()), limits, lease:None }
    }

    pub fn as_scalar(&self) -> Option<Scalar> {
        Some(match &self.root { Js::Null => Scalar::Nil, Js::Boolean(v) => Scalar::Boolean(*v), Js::Number(v) => Scalar::Number(*v),
            Js::Text(v) => Scalar::String(String::from_utf16(v).ok()?), _ => return None })
    }

    pub fn retain(mut self,lease:Arc<dyn std::any::Any+Send+Sync>)->Self {self.lease=Some(lease);self}

    pub fn is_structured(&self) -> bool { matches!(self.root, Js::Reference(_)) }

    pub fn export_scratch_bound(&self)->usize {
        if !self.is_structured(){return 0;}
        4*self.graph.len().min(self.limits.depth.saturating_add(1)).max(1)*std::mem::size_of::<usize>()
    }

    pub fn visit_property_key(&self,visitor:&mut dyn PropertyKeyVisitor)->Result<(),String>{
        self.visit_key(visitor,true)
    }

    /// Storage concatenation uses the default primitive hint, separately from property lookup.
    pub fn visit_storage_key(&self,visitor:&mut dyn PropertyKeyVisitor)->Result<(),String>{
        self.visit_key(visitor,false)
    }

    fn visit_key(&self,visitor:&mut dyn PropertyKeyVisitor,string_hint:bool)->Result<(),String>{
        let mut conversion=KeyConversion {value:self,visitor,nodes:0,bytes:0};
        let primitive=conversion.primitive(&self.root,string_hint,0)?;
        conversion.visitor.visit(match &primitive{
            Js::Undefined=>ValueEvent::Undefined,Js::Null=>ValueEvent::Null,Js::Boolean(value)=>ValueEvent::Boolean(*value),
            Js::Number(value)=>ValueEvent::Number(*value),Js::Text(text)=>ValueEvent::Text(text),
            _=>return Err("unsupported variable key primitive".into()),
        })
    }

    /// Looks up one effective object property without flattening prototypes or changing the stored own-property tree.
    pub fn has_nonnull_property(&self,name:&str)->Result<bool,String>{
        self.has_nonnull_property_checked(name,||Ok(()))
    }

    pub fn has_nonnull_property_checked(&self,name:&str,checkpoint:impl FnMut()->Result<(),String>)->Result<bool,String>{
        Ok(self.lookup(name,checkpoint)?.is_some_and(|value|!matches!(value,Js::Null|Js::Undefined)))
    }

    fn lookup(&self,name:&str,mut checkpoint:impl FnMut()->Result<(),String>)->Result<Option<&Js>,String>{
        let Js::Reference(mut id)=self.root else{return Ok(None)};
        for _ in 0..=self.graph.len(){
            checkpoint()?;
            let Node::Object {own,prototype}=&self.graph[id] else{return Ok(None)};
            for (key,value) in own{
                checkpoint()?;
                if units_are(key,name){return Ok(Some(value));}
            }
            match prototype{
                Prototype::Value(Js::Reference(next))=>id=*next,
                _=>return Ok(None),
            }
        }
        Err("variable prototype bound exceeded".into())
    }

    fn shared(&self,root:&Js)->Self {Self {root:root.clone(),graph:self.graph.clone(),limits:self.limits,lease:self.lease.clone()}}

    /// `value?.[name]` of an object. None is `undefined`, which any other value gives too.
    pub fn property(&self,name:&str)->Result<Option<Self>,String>{
        Ok(self.lookup(name,||Ok(()))?.filter(|value|!matches!(value,Js::Undefined)).map(|value|self.shared(value)))
    }

    /// The items of an array, and None of any other value.
    pub fn items(&self)->Option<Vec<Self>>{
        let Js::Reference(id)=self.root else{return None};
        let Node::Array(items)=&self.graph[id] else{return None};
        Some(items.iter().map(|item|self.shared(item)).collect())
    }

    /// Whether this is an object without a property of its own, which an empty table arrives as.
    pub fn is_empty_object(&self)->bool{
        matches!(self.root,Js::Reference(id) if matches!(&self.graph[id],Node::Object {own,..} if own.is_empty()))
    }

    pub fn owned_bytes(&self) -> usize {
        let js = |value: &Js| match value { Js::Text(v) => v.capacity().saturating_mul(2), _ => 0 };
        std::mem::size_of::<Self>() + 2*std::mem::size_of::<usize>() + std::mem::size_of::<Vec<Node>>() + js(&self.root) + self.graph.capacity().saturating_mul(std::mem::size_of::<Node>())
            + self.graph.iter().map(|node| match node {
                Node::Array(values) => values.capacity().saturating_mul(std::mem::size_of::<Js>()) + values.iter().map(js).sum::<usize>(),
                Node::Object { own, .. } => own.capacity().saturating_mul(std::mem::size_of::<(Vec<u16>,Js)>())
                    + own.iter().map(|(key,value)| key.capacity().saturating_mul(2) + js(value)).sum::<usize>(),
            }).sum::<usize>()
    }

    fn shifted(value: &mut Js, offset: usize) { if let Js::Reference(id) = value { *id += offset; } }

    fn append(graph: &mut Vec<Node>, value: Self) -> Js {
        let offset = graph.len();
        let mut root = value.root;
        let mut nodes = Arc::try_unwrap(value.graph).unwrap_or_else(|shared| (*shared).clone());
        for node in &mut nodes {
            match node {
                Node::Array(items) => for value in items { Self::shifted(value, offset); },
                Node::Object { own, prototype } => {
                    for (_, value) in own { Self::shifted(value, offset); }
                    if let Prototype::Value(value) = prototype { Self::shifted(value, offset); }
                }
            }
        }
        Self::shifted(&mut root, offset);
        graph.extend(nodes);
        root
    }

    pub fn array(values: Vec<Self>, limits: ValueLimits) -> Self {
        let mut graph = Vec::new();
        let values = values.into_iter().map(|value| Self::append(&mut graph, value)).collect();
        let root = Js::Reference(graph.len());
        graph.push(Node::Array(values));
        Self { root, graph: Arc::new(graph), limits, lease:None }
    }

    pub fn object(values: Vec<(Vec<u16>, Self)>, limits: ValueLimits) -> Self {
        let mut graph = Vec::new();
        let own = values.into_iter().map(|(key,value)| (key,Self::append(&mut graph,value))).collect();
        let root = Js::Reference(graph.len());
        graph.push(Node::Object {own,prototype:Prototype::Builtin});
        Self { root, graph:Arc::new(graph), limits, lease:None }
    }

    pub fn visit_own(&self, visitor: &mut dyn ValueVisitor) -> Result<(), String> { self.visit_with(visitor, &mut None) }

    /// `visit_own`, except that a function is visited as `undefined` and a cycle ends the visit, each reported instead of
    /// refused. Every value still counts toward the node, depth and byte limits.
    pub fn visit_own_lenient(&self, visitor: &mut dyn ValueVisitor) -> Result<Leniency, String> {
        let mut leniency = Leniency::default();
        match self.visit_with(visitor, &mut Some(&mut leniency)) {
            Err(_) if leniency.cycle => Ok(leniency),
            result => result.map(|()| leniency),
        }
    }

    fn visit_with(&self, visitor: &mut dyn ValueVisitor, lenient: &mut Option<&mut Leniency>) -> Result<(), String> {
        fn visit(value:&VariableValue, current:&Js, visitor:&mut dyn ValueVisitor, path:&mut Vec<usize>, count:&mut usize, bytes:&mut usize,
            depth:usize, lenient:&mut Option<&mut Leniency>) -> Result<(),String> {
            *count = count.checked_add(1).filter(|n| *n <= value.limits.nodes).ok_or("values export node limit exceeded")?;
            if depth > value.limits.depth { return Err("values export depth limit exceeded".into()); }
            if let Some(lenient) = lenient.as_deref_mut() { lenient.depth = lenient.depth.max(depth); }
            match current {
                Js::Undefined=>visitor.visit(ValueEvent::Undefined),
                Js::Null => visitor.visit(ValueEvent::Null),
                Js::Boolean(v) => visitor.visit(ValueEvent::Boolean(*v)),
                Js::Number(v) => visitor.visit(ValueEvent::Number(*v)),
                Js::Text(v) => {
                    *bytes = bytes.checked_add(v.len().saturating_mul(2)).filter(|n| *n <= value.limits.utf8_bytes).ok_or("values export byte limit exceeded")?;
                    visitor.visit(ValueEvent::Text(v))
                }
                Js::Function => match lenient.as_deref_mut() {
                    Some(lenient) => { lenient.functions += 1; visitor.visit(ValueEvent::Undefined) }
                    None => Err("unsupported values-profile function".into()),
                },
                Js::Reference(id) => {
                    if path.contains(id) {
                        if let Some(lenient) = lenient.as_deref_mut() { lenient.cycle = true; }
                        return Err("unsupported values-profile cycle".into());
                    }
                    path.push(*id);
                    match &value.graph[*id] {
                        Node::Array(items) => {
                            visitor.visit(ValueEvent::Array(items.len()))?;
                            for item in items { visit(value,item,visitor,path,count,bytes,depth+1,lenient)?; }
                        }
                        Node::Object {own,..} => {
                            visitor.visit(ValueEvent::Object(own.len()))?;
                            for (key,item) in own {
                                *bytes = bytes.checked_add(key.len().saturating_mul(2)).filter(|n| *n <= value.limits.utf8_bytes).ok_or("values export byte limit exceeded")?;
                                visitor.visit(ValueEvent::Key(key))?;
                                visit(value,item,visitor,path,count,bytes,depth+1,lenient)?;
                            }
                        }
                    }
                    path.pop();
                    visitor.visit(ValueEvent::End)
                }
            }
        }
        visit(self,&self.root,visitor,&mut Vec::new(),&mut 0,&mut 0,0,lenient)
    }
}
