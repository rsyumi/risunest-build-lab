//! The conversation a Lua call reads and writes. [`Overlay`] is the stored records a preparation snapshot holds with the
//! request's view replayed over them; a write changes the overlay only, and the caller reports it as an effect.
use super::access::{FullMessage, HistorySelection, NumberArgument};
use super::lua_edit::copy_value;
use super::lua_variables::{assigned_from_ir, matches_ir, matches_json, BindingPolicy,
    RawOperation, RawVariables, ScopeKind, VariableFinish, VariableRead, VariableReader};
use super::lua_values::{HistoryOutput, HistoryText};
use crate::asset_lists::{AssetList, AssetLists, AssetOwner};
use crate::native_generation::{lua_lore::LoreRng, request_triggers::{RequestView, ViewRecords}};
use crate::persistent_store::script_access::owned_value_bytes;
use risunest_ir::chat::MessageRole;
use risunest_ir::history::{HistoryMask, HistoryRef, HistorySource, Projection};
use risunest_ir::stage::{Effect, LuaView, MessageEdit, ScopedTextProcessor, StageError, TextContext, TextScope, TextVariables};
use risunest_ir::{json, Budget, Charge, Error as IrError, OwnedVec, Text, Value};
use risunest_lorebook::{decorators, entry::LoreEntry, scan::{slice_start, LoreMessage}, selector::LoreInput};
use risunest_native_lua_experimental::{DateRead, Scalar, ValueLimits, VariableValue, ValueEvent, ValueVisitor};
use risunest_records::edits::{window_at_index, window_slice, window_splice_index};
use risunest_records::history::History;
use risunest_records::modules::strict_equals;
use serde_json::{Map, Value as Json};
use std::mem::size_of;
use std::{borrow::Cow, cell::{Cell, RefCell}, collections::{HashMap, HashSet}, sync::Arc, rc::Rc};

/// The stored records a Lua request reads, as the preparation snapshot holds them.
#[derive(Debug, Default)]
pub(crate) struct ConversationSnapshot {
    pub character: Json,
    /// The chat object. Its `message` is not read: `messages` holds the rows.
    pub conversation: Json,
    pub messages: Vec<Json>,
    pub history_start: usize,
    /// The entire visible history at capture, including any projected resident rows.
    pub lua_history: Option<HistoryRef>,
    pub root: Json,
    /// The `lorebook` of each selected module.
    pub module_lore: Arc<[Value]>,
    pub lore_rng: LoreRng,
    /// The `toggle_` variables that read `0` without a stored value.
    pub zero_toggles: Arc<HashSet<Vec<u16>>>,
    /// The stored texts a model call renders with the conversation when it is made.
    pub model_texts: Vec<Text>,
}

impl ConversationSnapshot {
    pub(crate) fn record_bytes(value: &Value, budget: &Budget) -> Result<usize, StageError> {
        fn saved_bytes(text: &Text) -> usize {
            text.as_unicode().map_or_else(|| text.len_units().saturating_mul(5), str::len)
        }

        budget.work(1)?;
        let mut bytes = size_of::<Json>();
        match value {
            Value::Text(text) => bytes = bytes.saturating_add(saved_bytes(text)),
            Value::Array(items) => for item in items.as_slice() {
                bytes = bytes.saturating_add(Self::record_bytes(item, budget)?);
            },
            Value::Object(entries) => for (key, item) in entries.as_slice() {
                bytes = bytes.saturating_add(size_of::<String>() + 8 * size_of::<usize>())
                    .saturating_add(saved_bytes(key))
                    .saturating_add(Self::record_bytes(item, budget)?);
            },
            _ => {}
        }
        Ok(bytes)
    }
}

/// The deepest a chat variable's value may nest for TS's next save, which refuses a value past `MAX_NATIVE_VALUE_DEPTH`
/// (100) counted from its commit envelope, where the variable's value is at depth 5 (`nativePersistenceValue.ts`).
const SAVED_DEPTH: usize = 95;

/// A value `setChatVar` stores, as TS holds it: a Lua `nil` reaches JS as `null`, a missing argument as `undefined`.
#[derive(Clone, Debug)]
pub(crate) enum Assigned {
    Undefined, Null, Bool(bool), Number(f64), Text(String),
    Structured { value: Arc<Value>, input: VariableValue, _charge: Arc<Charge> },
}

impl PartialEq for Assigned {
    fn eq(&self, other:&Self)->bool {
        match (self,other) {
            (Self::Undefined,Self::Undefined)|(Self::Null,Self::Null)=>true,
            (Self::Bool(a),Self::Bool(b))=>a==b,
            (Self::Number(a),Self::Number(b))=>a==b,
            (Self::Text(a),Self::Text(b))=>a==b,
            (Self::Structured {input:a,..},Self::Structured {input:b,..})=>a==b,
            _=>false,
        }
    }
}

impl From<&str> for Assigned { fn from(value: &str) -> Self { Self::Text(value.to_owned()) } }

impl From<String> for Assigned { fn from(value: String) -> Self { Self::Text(value) } }

impl Assigned {
    pub(super) fn argument(argument: Option<&Scalar>) -> Self {
        match argument {
            None | Some(Scalar::Other) => Self::Undefined,
            Some(Scalar::Nil) => Self::Null,
            Some(Scalar::Boolean(value)) => Self::Bool(*value),
            Some(Scalar::Number(value)) => Self::Number(*value),
            Some(Scalar::String(value)) => Self::Text(value.clone()),
        }
    }

    pub(crate) fn converted(value:Option<VariableValue>,budget:&Budget)->Result<Self,String> {
        let Some(value)=value else {return Ok(Self::Undefined)};
        if let Some(scalar)=value.as_scalar() {return Ok(Self::argument(Some(&scalar)));}
        if !value.is_structured() && value.text_units().is_none() {return Err("unsupported variable argument".into());}
        let charge=Arc::new(budget.reserve_owned(value.owned_bytes().saturating_add(std::mem::size_of::<Charge>()+std::mem::size_of::<Value>()+4*std::mem::size_of::<usize>())).map_err(ir_error)?);
        let value=value.retain(charge.clone());
        let _scratch=budget.reserve_owned(value.export_scratch_bound()).map_err(ir_error)?;
        let mut builder=VariableBuilder {budget,frames:Vec::new(),frames_charge:None,root:None};
        value.visit_own(&mut builder)?;
        if !builder.frames.is_empty() {return Err("variable tree is incomplete".into());}
        Ok(Self::Structured {value:Arc::new(builder.root.ok_or("variable tree is empty")?),input:value,_charge:charge})
    }

    /// `converted` for a value Lua writes as a chat variable, with the log code of what it dropped. A function, a cyclic
    /// table or a value nested past `SAVED_DEPTH` is dropped as `undefined`, which TS's next save cannot store or leaves
    /// out; a function inside a table becomes an `undefined` member, which that save leaves out of an object and writes as
    /// null in an array.
    pub(crate) fn variable(value:Option<VariableValue>,limits:ValueLimits,budget:&Budget)->Result<(Self,Option<&'static str>),String> {
        let Some(value)=value else {return Ok((Self::Undefined,None))};
        if value.is_function() {return Ok((Self::Undefined,Some("lua-variable-function")));}
        if !value.is_structured() {return Ok((Self::converted(Some(value),budget)?,None));}
        let charge=Arc::new(budget.reserve_owned(value.owned_bytes().saturating_add(std::mem::size_of::<Charge>()+std::mem::size_of::<Value>()+4*std::mem::size_of::<usize>())).map_err(ir_error)?);
        let value=value.retain(charge.clone());
        let _scratch=budget.reserve_owned(value.export_scratch_bound()).map_err(ir_error)?;
        let mut builder=VariableBuilder {budget,frames:Vec::new(),frames_charge:None,root:None};
        let leniency=value.visit_own_lenient(&mut builder)?;
        if leniency.cycle {return Ok((Self::Undefined,Some("lua-variable-cycle")));}
        if leniency.depth>SAVED_DEPTH {return Ok((Self::Undefined,Some("lua-variable-depth")));}
        if !builder.frames.is_empty() {return Err("variable tree is incomplete".into());}
        let root=builder.root.ok_or("variable tree is empty")?;
        if leniency.functions==0 {return Ok((Self::Structured {value:Arc::new(root),input:value,_charge:charge},None));}
        // A later read in the run returns the value without its functions, as it is stored.
        let input=variable_input(&root,limits,budget)?;
        let charge=Arc::new(budget.reserve_owned(input.owned_bytes().saturating_add(std::mem::size_of::<Charge>()+std::mem::size_of::<Value>()+4*std::mem::size_of::<usize>())).map_err(ir_error)?);
        Ok((Self::Structured {value:Arc::new(root),input:input.retain(charge.clone()),_charge:charge},Some("lua-variable-function")))
    }

    pub(super) fn value(&self, budget: &Budget) -> Result<Value, IrError> {
        Ok(match self {
            Self::Undefined => Value::Undefined,
            Self::Null => Value::Null,
            Self::Bool(value) => Value::Bool(*value),
            Self::Number(value) => Value::Number(*value),
            Self::Text(value) => Value::Text(Text::from_str(value, budget)?),
            Self::Structured { value, .. } => copy_value(value, budget)?,
        })
    }
}

struct VariableFrame { value:Value,key:Option<Text> }
struct VariableBuilder<'a> {budget:&'a Budget,frames:Vec<VariableFrame>,frames_charge:Option<Charge>,root:Option<Value>}

impl VariableBuilder<'_> {
    fn push(&mut self,frame:VariableFrame)->Result<(),String>{
        if self.frames.len()==self.frames.capacity(){
            let capacity=self.frames.capacity().saturating_mul(2).max(4);
            let charge=self.budget.reserve_owned(capacity.saturating_mul(std::mem::size_of::<VariableFrame>())).map_err(ir_error)?;
            let mut frames=Vec::new();
            frames.try_reserve_exact(capacity).map_err(|_|"variable frame allocation")?;
            frames.append(&mut self.frames);
            self.frames=frames;
            self.frames_charge=Some(charge);
        }
        self.frames.push(frame);
        Ok(())
    }

    fn append(&mut self,value:Value)->Result<(),String> {
        match self.frames.last_mut() {
            Some(VariableFrame {value:Value::Array(items),..})=>items.push(value).map_err(ir_error),
            Some(VariableFrame {value:object @ Value::Object(_),key,..})=>object.define(key.take().ok_or("variable object key is absent")?,value,self.budget).map_err(ir_error),
            Some(_)=>Err("invalid variable frame".into()),
            None=>{if self.root.replace(value).is_some(){return Err("duplicate variable root".into());} Ok(())},
        }
    }
}

impl ValueVisitor for VariableBuilder<'_> {
    fn visit(&mut self,event:ValueEvent<'_>)->Result<(),String> {
        self.budget.work(1).map_err(ir_error)?;
        let value=match event {
            ValueEvent::Undefined=>Value::Undefined,
            ValueEvent::Null=>Value::Null,
            ValueEvent::Boolean(v)=>Value::Bool(v),
            ValueEvent::Number(v)=>Value::Number(v),
            ValueEvent::Text(v)=>Value::Text(Text::from_units(v,self.budget).map_err(ir_error)?),
            ValueEvent::Array(_)|ValueEvent::Object(_)=>{
                let value=if matches!(event,ValueEvent::Array(_)){Value::Array(OwnedVec::new(self.budget).map_err(ir_error)?)}
                    else {Value::Object(OwnedVec::new(self.budget).map_err(ir_error)?)};
                return self.push(VariableFrame {value,key:None});
            }
            ValueEvent::Key(key)=>{
                self.frames.last_mut().ok_or("variable key outside object")?.key=Some(Text::from_units(key,self.budget).map_err(ir_error)?);
                return Ok(());
            }
            ValueEvent::End=>self.frames.pop().ok_or("variable container ended twice")?.value,
        };
        self.append(value)
    }
}

pub(super) fn variable_input(value:&Value,limits:ValueLimits,budget:&Budget)->Result<VariableValue,String> {
    fn convert(value:&Value,limits:ValueLimits,budget:&Budget,nodes:&mut usize,depth:usize)->Result<VariableValue,String> {
        budget.work(1).map_err(ir_error)?;
        *nodes=nodes.checked_add(1).filter(|n|*n<=limits.nodes).ok_or("variable output node limit exceeded")?;
        if depth>limits.depth {return Err("variable output depth limit exceeded".into());}
        Ok(match value {
            Value::Undefined=>VariableValue::undefined(limits),
            Value::Null=>VariableValue::scalar(Scalar::Nil,limits),
            Value::Bool(v)=>VariableValue::scalar(Scalar::Boolean(*v),limits),
            Value::Number(v)=>VariableValue::scalar(Scalar::Number(*v),limits),
            Value::Text(v)=>VariableValue::text(v.units().collect(),limits),
            Value::Array(items)=>VariableValue::array(items.as_slice().iter().map(|v|convert(v,limits,budget,nodes,depth+1)).collect::<Result<_,_>>()?,limits),
            Value::Object(items)=>VariableValue::object(items.as_slice().iter().map(|(key,v)| {
                Ok((key.units().collect(),convert(v,limits,budget,nodes,depth+1)?))
            }).collect::<Result<_,String>>()?,limits),
        })
    }
    fn bound(value:&Value,budget:&Budget,limits:ValueLimits,nodes:&mut usize,depth:usize)->Result<usize,String>{
        budget.work(1).map_err(ir_error)?;
        *nodes=nodes.checked_add(1).filter(|n|*n<=limits.nodes).ok_or("variable output node limit exceeded")?;
        if depth>limits.depth{return Err("variable output depth limit exceeded".into());}
        let mut bytes=256usize;
        match value{
            Value::Text(text)=>bytes=bytes.saturating_add(text.len_units().saturating_mul(8)),
            Value::Array(items)=>for item in items.as_slice(){bytes=bytes.saturating_add(bound(item,budget,limits,nodes,depth+1)?);},
            Value::Object(items)=>for(key,item)in items.as_slice(){bytes=bytes.saturating_add(key.len_units().saturating_mul(2)).saturating_add(bound(item,budget,limits,nodes,depth+1)?);},
            _=>{}
        }
        if bytes>limits.utf8_bytes{return Err("variable output byte limit exceeded".into());}
        Ok(bytes)
    }
    let charge=Arc::new(budget.reserve_owned(bound(value,budget,limits,&mut 0,0)?.saturating_add(std::mem::size_of::<Charge>()+2*std::mem::size_of::<usize>())).map_err(ir_error)?);
    let value=convert(value,limits,budget,&mut 0,0)?.retain(charge);
    if value.owned_bytes()>limits.utf8_bytes {return Err("variable output byte limit exceeded".into());}
    Ok(value)
}

pub(super) type PersonaProcessor = Rc<RefCell<Box<dyn ScopedTextProcessor + Send>>>;

/// What the host functions read and write. Each invocation runs between `begin` and `end`.
pub(super) trait RecordValues {
    fn field(&self, record: &str, field: &str) -> Result<Option<Value>, String>;
    /// Whether the global variable `key` reads `0` without a stored value.
    fn zero_toggle(&self, _key: &Text) -> bool { false }
}

pub(super) trait Conversation {
    fn bind_variable_budget(&self, _budget: &Budget) -> Result<(), String> { Ok(()) }
    fn begin(&self) -> Result<(), String>;
    /// Runs after every invocation, whatever ended it.
    fn end(&self) -> Result<(), String>;
    /// What `getVar(key)` returns, or `None` for a value this host cannot pass to Lua.
    fn variable(&self, key: &str) -> Result<Option<Scalar>, String>;
    /// `setVar(key, value)`; whether it changed what `getVar` reads.
    fn set_variable(&self, key: &str, value: &Assigned) -> Result<bool, String>;
    fn variable_input(&self,key:&str,limits:ValueLimits)->Result<VariableValue,String> {
        Ok(VariableValue::scalar(self.variable(key)?.ok_or("unsupported variable value")?,limits))
    }
    fn raw_variable_input(&self, key: &VariableValue, limits: ValueLimits) -> Result<VariableValue, String>;
    fn set_raw_variable(&self, key: VariableValue, value: Assigned,
        prepare: &mut dyn FnMut(&RawOperation) -> Result<(), String>) -> Result<bool, String>;
    /// `set_raw_variable`, which records the write even where it leaves what `getVar` reads as it was.
    fn set_raw_variable_forced(&self, key: VariableValue, value: Assigned,
        prepare: &mut dyn FnMut(&RawOperation) -> Result<(), String>) -> Result<bool, String> {
        self.set_raw_variable(key, value, prepare)
    }
    fn open_variable_scope(&self, kind: ScopeKind) -> Result<(), String>;
    fn finish_variables(&self, finish: VariableFinish) -> Result<Vec<Effect>, String>;
    fn record_field(&self, record: &str, field: &str) -> Result<Option<Json>, String>;
    fn read_records(&self, budget: &Budget, read: &mut dyn FnMut(&dyn RecordValues) -> Result<(), String>) -> Result<(), String>;
    /// Whether the source takes Lua's character and local lorebook writes, which only a send's preparation stores.
    fn writes_records(&self) -> bool { false }
    /// A Lua write of `character` `field` or of the conversation's `localLore`, which later reads of the call see.
    fn set_record_field(&self, _record: &str, _field: &str, _value: Value, _effect: &Effect) -> Result<(), String> { Err("lua-view-record".into()) }
    fn refresh_persona_history(&self, _processor: &PersonaProcessor, _budget: &Budget) -> Result<(), String> { Ok(()) }
    fn has_processor(&self) -> bool { false }
    /// Passes the lorebook entries of the chat, the character and the modules to `visit`.
    fn visit_lore(&self, _budget: &Budget, _visit: &mut dyn FnMut(&Value) -> Result<(), String>) -> Result<(), String> {
        Err("lua-host-capability:getLoreBooksMain".into())
    }
    fn model_texts(&self) -> &[Text] { &[] }
    /// The stored conversation as the request triggers of a model call read it: with the variables and records written
    /// so far, and without message edits, which are stored when the script ends.
    fn request_view(&self, _budget: &Budget) -> Result<Option<RequestView>, String> { Ok(None) }
    fn lore_input(&self, _budget: &Budget) -> Result<(LoreInput, f64, LoreRng, Charge), String> {
        Err("lua-host-capability:loadLoreBooksMain".into())
    }
    fn apply_lore(&self, _write: &Effect, _prepare: &mut dyn FnMut(&RawOperation) -> Result<(), String>) -> Result<(), String> {
        Err("lua-host-capability:loadLoreBooksMain".into())
    }
    fn expand_lore_count(&self, _input: &Text, _budget: &Budget) -> Result<Text, String> {
        Err("lua-host-capability:loadLoreBooksMain".into())
    }
    fn expand_cbs(&self, _input: &Text, _budget: &Budget) -> Result<Text, String> { Err("lua-host-capability:cbs".into()) }
    fn persona_description(&self, _budget: &Budget) -> Result<Option<Value>, String> { Err("lua-host-capability:getPersonaDescription".into()) }
    /// Reads what another writer stored while the script waited: a chat variable, the global variables, a record that
    /// scripts write, or the whole message list, after which come the call's own edits where they stand in that list.
    /// `cloned` as in [`super::lua_edit::HostAnswer::Stored`].
    fn observe(&self, _stored: &Effect, _cloned: bool) -> Result<(), String> { Err("lua-view-observe".into()) }
    /// Whether another writer gave `field` of the character another value than the call captured or wrote.
    fn taken(&self, _field: &str) -> bool { false }
    /// The clock and zone of `os.time` and `os.date`, which the CBS of the call reads too.
    fn date(&self, _read: DateRead) -> Option<f64> { None }
    fn cut(&self, start: f64, end: Option<f64>) -> Result<(), String>;
    fn length(&self) -> Result<i64, String>;
    fn first_loaded_index(&self) -> i64 { 0 }
    /// `field` of the message `at(index)` finds.
    fn message_field(&self, index: f64, field: &str) -> Result<Option<Json>, String>;
    fn message_value(&self, index: f64, field: &str, budget: &Budget) -> Result<Option<Value>, String>;
    fn history(&self, selection: HistorySelection, output: HistoryOutput<'_>) -> Result<Option<HistoryText>, String>;
    /// `message[field] = value` on the message `at(index)` finds, and no edit when it finds none.
    fn set_message(&self, index: f64, field: &'static str, value: String) -> Result<(), String>;
    /// `message.splice(index, 1)`.
    fn remove(&self, index: f64) -> Result<(), String>;
    /// `message.splice(index, 0, message)`.
    fn insert(&self, index: f64, message: Json) -> Result<(), String>;
    /// `appendMessage`'s `message.push(message)`, which opens the message edits unless an operation is open.
    fn append(&self, message: Json) -> Result<(), String>;
    /// `setFullChatMain`'s assignment after its `chatId` merge; returns the rows.
    /// Reserves the complete merged rows before publishing the replacement.
    fn replace_prepared(&self, messages: Vec<FullMessage>, prepare: &mut dyn FnMut(&[Json]) -> Result<(), String>) -> Result<Vec<Json>, String>;
}

fn ir_error(error: IrError) -> String { format!("ir: {error:?}") }

fn unicode(text: &Text, label: &str) -> Result<String, String> { text.as_unicode().map(str::to_owned).ok_or_else(|| label.to_owned()) }

// A variable name of an earlier write as it is stored, each isolated surrogate one U+FFFD.
fn stored_name(text: &Text) -> String { String::from_utf16_lossy(&text.units().collect::<Vec<_>>()) }

/// A stored JSON value as the IR reads it.
pub(super) fn ir_value(value: &Json, budget: &Budget) -> Result<Value, String> {
    let _scratch=budget.reserve_owned(owned_value_bytes(value).saturating_mul(6).saturating_add(256)).map_err(ir_error)?;
    json::parse_json(&value.to_string(), budget).map_err(ir_error)
}

pub(super) fn message_ir_value(value: &Json, budget: &Budget) -> Result<Value, String> {
    match value {
        Json::String(text) => Text::from_str(text, budget).map(Value::Text).map_err(ir_error),
        _ => ir_value(value, budget),
    }
}

/// The stored form of a value TS keeps in the working copy: `undefined` leaves an object member out and reads as `null`
/// in an array. A value JSON cannot hold declines.
fn stored(value: &Value) -> Result<Option<Json>, String> {
    Ok(Some(match value {
        Value::Undefined => return Ok(None),
        Value::Null => Json::Null,
        Value::Bool(value) => Json::Bool(*value),
        Value::Number(value) => Json::Number(serde_json::Number::from_f64(*value).ok_or("lua-view-number")?),
        Value::Text(text) => Json::String(unicode(text, "lua-view-text")?),
        Value::Array(items) => Json::Array(items.as_slice().iter().map(|item| Ok(stored(item)?.unwrap_or(Json::Null)))
            .collect::<Result<_, String>>()?),
        Value::Object(entries) => {
            let mut object = Map::new();
            for (key, item) in entries.as_slice() {
                if let Some(item) = stored(item)? { object.insert(unicode(key, "lua-view-text")?, item); }
            }
            Json::Object(object)
        }
    }))
}

/// The value as Lua receives it from JS: `null` and `undefined` as `nil`; an array, an object or a string Lua cannot
/// hold is `None`.
fn given(value: &Value) -> Option<Scalar> {
    match value {
        Value::Undefined | Value::Null => Some(Scalar::Nil),
        Value::Bool(value) => Some(Scalar::Boolean(*value)),
        Value::Number(value) => Some(Scalar::Number(*value)),
        Value::Text(text) => text.as_unicode().map(|text| Scalar::String(text.to_owned())),
        Value::Array(_) | Value::Object(_) => None,
    }
}

fn upsert(variables: &mut Vec<(String, Value)>, key: String, value: Value) {
    match variables.iter_mut().find(|(name, _)| *name == key) {
        Some(entry) => entry.1 = value,
        None => variables.push((key, value)),
    }
}

#[derive(Clone)]
enum Row { Stored(usize), Owned(Arc<(Json, Charge)>) }

#[derive(Default)]
struct State {
    /// A projected or paged snapshot keeps the committed view and its uncommitted edits apart.
    history: Option<History>,
    draft: Option<History>,
    /// `None` while the rows are the snapshot's, in order.
    rows: Option<Vec<Row>>,
    rows_charge: Option<Charge>,
    committed_rows: Option<(Vec<Row>, Charge)>,
    history_generation: u64,
    /// Local row positions since the last scoped CBS read. Structural edits and rollback invalidate the generation.
    data_edits: Option<OwnedVec<usize>>,
    /// An edit listener's view variables, which TS reads from the stored chat after the earlier commit.
    stored: Vec<(String, Value)>,
    /// `pendingVariables`: this request's writes and, for trigger Lua, the view's variables, which TS still holds in the
    /// trigger's access.
    pending: Vec<(String, Value)>,
    /// The trigger locals `getVar` reads first.
    locals: Vec<(String, Value)>,
    defaults: Option<Vec<(String, String)>>,
    defaults_charge: Option<Charge>,
    raw: Option<RawVariables>,
    chat_fields: Vec<(String, Value)>,
    character_fields: Vec<(String, Value)>,
    /// The persona prompt a trigger stored in the root and the selected persona (`v2SetPersonaDesc`).
    persona: Option<Value>,
    /// The root's `globalChatVariables` once another writer changed them.
    globals: Option<Value>,
    /// The character fields another writer changed during this call, with the value the call captured or wrote.
    taken: Vec<(String, Option<Json>)>,
}

impl State {
    fn logical(&self) -> Option<&History> { self.draft.as_ref().or(self.history.as_ref()) }

    fn adopt(&mut self, source: HistoryRef) {
        self.rows = None;
        self.rows_charge = None;
        self.committed_rows = None;
        self.history = Some(History::new(source));
        self.draft = None;
        self.data_edits = None;
        self.history_generation = self.history_generation.wrapping_add(1);
    }

    fn edit(&mut self, edit: &MessageEdit, budget: &Budget) -> Result<(), String> {
        if self.draft.is_none() {
            self.draft = Some(self.history.as_ref().ok_or("lua-view-rows")?.fork(budget).map_err(history_error)?);
        }
        self.draft.as_mut().ok_or("lua-view-rows")?.apply(edit, budget).map_err(history_error)?;
        self.history_generation = self.history_generation.wrapping_add(1);
        Ok(())
    }

    fn commit_rows(&mut self) -> Result<(), String> {
        if let Some(history) = self.draft.take() { self.history = Some(history); }
        if let Some(rows) = self.rows.take() {
            let charge = self.rows_charge.take().ok_or("lua-view-rows")?;
            self.committed_rows = Some((rows, charge));
        }
        Ok(())
    }
}

fn history_error(error: StageError) -> String {
    match error {
        StageError::Cancelled => "lua-host-cancelled".into(),
        StageError::Limit(_) => "lua-host-limit".into(),
        // The script cannot catch it. Going on would treat an unread message as missing.
        _ => "lua-history-read".into(),
    }
}

fn history_at(history: &History, index: f64) -> Option<usize> {
    let floor = history.floor();
    window_at_index(index, floor, history.len() - floor).map(|local| floor + local)
}

fn projected_row<T>(history: &History, index: usize, budget: &Budget,
    visit: impl FnOnce(&Json) -> Result<T, String>) -> Result<T, String> {
    let value = history.row(index, Projection::Prompt, budget).map_err(history_error)?;
    let bytes = ConversationSnapshot::record_bytes(&value, budget).map_err(history_error)?;
    let _held = budget.reserve_owned(bytes).map_err(|error| history_error(error.into()))?;
    visit(&stored(&value)?.unwrap_or(Json::Null))
}

enum StoredVariable<'a> { Missing, Value(&'a Value), Json(&'a Json) }

/// The snapshot with the view's effects and this request's writes.
pub(super) struct Overlay<P = PersonaProcessor> {
    snapshot: Arc<ConversationSnapshot>,
    budget: RefCell<Budget>,
    state: RefCell<State>,
    processor: Option<P>,
    processor_generation: Cell<u64>,
    record_writes: bool,
    /// The lists the snapshot refers to.
    lists: Option<AssetLists>,
}

// An edit batch moves between engine threads only between listeners. At that point the batch owns the
// processor outright and no VM still borrows its overlay.
pub(super) type OwnedOverlay = Overlay<Box<dyn ScopedTextProcessor + Send>>;

impl<P> Overlay<P> {
    fn map_processor<T>(self, processor: Option<T>) -> Overlay<T> {
        Overlay { snapshot: self.snapshot, budget: self.budget, state: self.state, processor,
            processor_generation: self.processor_generation, record_writes: self.record_writes, lists: self.lists }
    }
}

impl OwnedOverlay {
    pub(super) fn bind(mut self) -> Overlay {
        let processor = self.processor.take().map(|processor| Rc::new(RefCell::new(processor)));
        self.map_processor(processor)
    }
}

impl Overlay {
    pub(super) fn into_owned(mut self) -> Result<OwnedOverlay, String> {
        let processor = self.processor.take().map(|processor| Rc::try_unwrap(processor)
            .map(RefCell::into_inner).map_err(|_| "lua-processor-busy".to_owned())).transpose()?;
        Ok(self.map_processor(processor))
    }

    fn budget(&self) -> Budget { self.budget.borrow().clone() }

    fn read_variable(&self, key: &VariableValue, limits: ValueLimits, scope: VariableRead) -> Result<VariableValue, String> {
        let mut state = self.state.borrow_mut();
        let State { raw, stored, defaults, defaults_charge, chat_fields, character_fields, .. } = &mut *state;
        let raw = raw.as_ref().ok_or("variable scope missing")?;
        let mut reader = OverlayVariables { snapshot: &self.snapshot, budget: &self.budget(), stored, defaults,
            defaults_charge, chat_fields, character_fields };
        raw.input_for(key, limits, &mut reader, scope)
    }

    fn write_raw_variable(&self, key: VariableValue, value: Assigned, force: bool,
        prepare: &mut dyn FnMut(&RawOperation) -> Result<(), String>) -> Result<bool, String> {
        let mut state = self.state.borrow_mut();
        let State { raw, stored, defaults, defaults_charge, chat_fields, character_fields, .. } = &mut *state;
        let raw = raw.as_mut().ok_or("variable scope missing")?;
        let mut reader = OverlayVariables { snapshot: &self.snapshot, budget: &self.budget(), stored, defaults,
            defaults_charge, chat_fields, character_fields };
        let limits = crate::native_script::lua_edit::LIMITS.values;
        let prepared = raw.prepare(key, value, force, |name| assigned_from_ir(&reader.stored(name)?, limits, &self.budget()))?;
        let Some(prepared) = prepared else { return Ok(false); };
        prepare(prepared.operation())?;
        raw.publish(prepared);
        Ok(true)
    }
    /// Replays `view` over `snapshot` in list order: within each kind of effect that is the order the send made them.
    pub(super) fn new(snapshot: Arc<ConversationSnapshot>, view: &LuaView, trigger: bool, budget: &Budget) -> Result<Self, String> {
        let overlay = Self { snapshot, budget: RefCell::new(budget.clone()), state: RefCell::new(State::default()), processor: None,
            processor_generation: Cell::new(0), record_writes: false, lists: None };
        {
            let mut state = overlay.state.borrow_mut();
            if let Some(source) = &overlay.snapshot.lua_history { state.adopt(source.clone()); }
            for effect in &view.effects {
                match effect {
                    Effect::ObservedHistory { source } => state.adopt(source.clone()),
                    Effect::ChatVariable { name, value } => {
                        let value = copy_value(value, budget).map_err(ir_error)?;
                        let layer = if trigger { &mut state.pending } else { &mut state.stored };
                        upsert(layer, stored_name(name), value);
                    }
                    Effect::ChatField { field, value } if field.equals_ascii(b"message") => {
                        overlay.apply(&mut state, &MessageEdit::Replace { messages: copy_value(value, budget).map_err(ir_error)? })?;
                    }
                    Effect::ChatField { field, value } => {
                        if field.equals_ascii(b"scriptstate") { state.stored.clear(); state.pending.clear(); }
                        // A written note is the chat's own, so the chat no longer reads a preset.
                        if field.equals_ascii(b"note") { upsert(&mut state.chat_fields, "authorNotePreset".into(), Value::Undefined); }
                        upsert(&mut state.chat_fields, unicode(field, "lua-view-field")?, copy_value(value, budget).map_err(ir_error)?);
                    }
                    Effect::CharacterField { field, value } => {
                        upsert(&mut state.character_fields, unicode(field, "lua-view-field")?, Value::Text(value.copy(budget).map_err(ir_error)?));
                    }
                    // A trigger's write of the stored character, which the Lua getters read.
                    Effect::CharacterValue { field, value } => {
                        upsert(&mut state.character_fields, unicode(field, "lua-view-field")?, copy_value(value, budget).map_err(ir_error)?);
                    }
                    Effect::PersonaPrompt { value } => state.persona = Some(copy_value(value, budget).map_err(ir_error)?),
                    Effect::Message(edit) => overlay.apply(&mut state, edit)?,
                    _ => return Err("lua-view-effect".into()),
                }
            }
            if trigger {
                for (name, value) in &view.locals {
                    let value = copy_value(value, budget).map_err(ir_error)?;
                    upsert(&mut state.locals, stored_name(name), value);
                }
            }
        }
        {
            let mut state = overlay.state.borrow_mut();
            let mut raw = RawVariables::new(budget, BindingPolicy::AccessScope, 1);
            let limits = crate::native_script::lua_edit::LIMITS.values;
            for (name, value) in std::mem::take(&mut state.pending) {
                let key = super::lua_variables::string_key(&name, budget)?;
                let value = assigned_from_ir(&value, limits, budget)?;
                if let Some(prepared) = raw.prepare(key, value, true, |_| Ok(Assigned::Undefined))? { raw.publish(prepared); }
            }
            for (name, value) in std::mem::take(&mut state.locals) {
                raw.seed_local(Text::from_str(&name, budget).map_err(ir_error)?, assigned_from_ir(&value, limits, budget)?)?;
            }
            state.raw = Some(raw);
            state.commit_rows()?;
            state.history_generation = 0;
        }
        Ok(overlay)
    }

    #[cfg(test)]
    pub(super) fn with_binding_policy(self, policy: BindingPolicy) -> Result<Self, String> {
        {
            let mut state = self.state.borrow_mut();
            let raw = state.raw.as_mut().ok_or("variable scope missing")?;
            if raw.len() != 0 { return Err("binding policy must be selected before pending writes".into()); }
            raw.policy = policy;
        }
        Ok(self)
    }

    /// The processor already reflects the effective records after this request's view; replaying the view here would
    /// apply inserts and cuts twice. Later history changes refresh it from the current source.
    pub(super) fn with_processor(mut self, processor: PersonaProcessor) -> Self {
        self.processor_generation.set(self.state.borrow().history_generation);
        self.processor = Some(processor);
        self
    }

    /// Takes Lua's character and local lorebook writes, as a send's preparation stores them.
    pub(super) fn with_record_writes(mut self) -> Self {
        self.record_writes = true;
        self
    }

    pub(super) fn with_lists(mut self, lists: AssetLists) -> Self {
        self.lists = Some(lists);
        self
    }

    fn len(&self, state: &State) -> usize {
        state.rows.as_ref().or_else(|| state.committed_rows.as_ref().map(|(rows, _)| rows))
            .map_or(self.snapshot.messages.len(), Vec::len)
    }

    fn row<'a>(&'a self, state: &'a State, index: usize) -> &'a Json {
        match state.rows.as_ref().or_else(|| state.committed_rows.as_ref().map(|(rows, _)| rows)).map(|rows| &rows[index]) {
            None => &self.snapshot.messages[index],
            Some(Row::Stored(stored)) => &self.snapshot.messages[*stored],
            Some(Row::Owned(row)) => &row.0,
        }
    }

    fn total(&self, state: &State) -> usize {
        state.logical().map_or_else(|| self.snapshot.history_start + self.len(state), History::len)
    }

    fn read_one<T>(&self, index: f64, read: impl FnOnce(Option<&Json>) -> Result<T, String>) -> Result<T, String> {
        let state = self.state.borrow();
        if let Some(history) = state.logical() {
            let Some(at) = history_at(history, index) else { return read(None) };
            return projected_row(history, at, &self.budget(), |row| read(Some(row)));
        }
        let at = window_at_index(index, self.snapshot.history_start, self.len(&state));
        read(at.map(|at| self.row(&state, at)))
    }

    fn visit_rows(&self, state: &State, start: usize, mut visit: impl FnMut(&Json) -> Result<(), String>) -> Result<(), String> {
        if let Some(history) = state.logical() {
            let budget = self.budget();
            for at in start..history.len() { projected_row(history, at, &budget, &mut visit)?; }
        } else {
            for at in start - self.snapshot.history_start..self.len(state) { visit(self.row(state, at))?; }
        }
        Ok(())
    }

    fn owned(&self, row: Json) -> Result<Row, String> {
        let charge = self.budget().reserve_owned(owned_value_bytes(&row).saturating_add(std::mem::size_of::<Charge>() + 2 * std::mem::size_of::<usize>())).map_err(ir_error)?;
        Ok(Row::Owned(Arc::new((row, charge))))
    }

    /// Materializes and grows the row references only after their new allocation fits the budget.
    fn prepare_rows(&self, state: &mut State, additional: usize) -> Result<(), String> {
        let length = self.len(state);
        let needed = length.checked_add(additional).ok_or("lua-view-row-limit")?;
        if state.rows.as_ref().is_some_and(|rows| rows.capacity() >= needed) { return Ok(()); }
        let capacity = needed.max(state.rows.as_ref().map_or(0, |rows| rows.capacity().saturating_mul(2)));
        let charge = self.budget().reserve_owned(capacity.saturating_mul(std::mem::size_of::<Row>())).map_err(ir_error)?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(capacity).map_err(|_| "lua-view-row-allocation")?;
        match state.rows.take() {
            Some(mut previous) => rows.append(&mut previous),
            None => match &state.committed_rows {
                Some((committed, _)) => rows.extend(committed.iter().cloned()),
                None => rows.extend((0..self.snapshot.messages.len()).map(Row::Stored)),
            },
        }
        state.rows = Some(rows);
        state.rows_charge = Some(charge);
        Ok(())
    }

    fn restructure(&self, state: &mut State, additional: usize, change: impl FnOnce(&mut Vec<Row>) -> Result<(), String>) -> Result<(), String> {
        self.prepare_rows(state, additional)?;
        change(state.rows.as_mut().ok_or("lua-view-rows")?)?;
        state.history_generation = state.history_generation.wrapping_add(1);
        Ok(())
    }

    fn assign_rows(&self, state: &mut State, rows: Vec<Row>) -> Result<(), String> {
        let charge = self.budget().reserve_owned(rows.capacity().saturating_mul(std::mem::size_of::<Row>())).map_err(ir_error)?;
        state.rows = Some(rows);
        state.rows_charge = Some(charge);
        state.history_generation = state.history_generation.wrapping_add(1);
        Ok(())
    }

    fn set_field(&self, state: &mut State, index: f64, field: &str, value: Option<Json>) -> Result<(), String> {
        let Some(at) = window_at_index(index, self.snapshot.history_start, self.len(state)) else { return Ok(()); };
        let mut message = self.row(state, at).clone();
        let Json::Object(object) = &mut message else { return Err("message is not an object".into()) };
        match value { Some(value) => { object.insert(field.to_owned(), value); } None => { object.remove(field); } }
        let row = self.owned(message)?;
        self.prepare_rows(state, 0)?;
        if field == "data" && self.processor.is_some() && self.processor_generation.get() == state.history_generation {
            if state.data_edits.is_none() { state.data_edits = Some(OwnedVec::new(&self.budget()).map_err(ir_error)?); }
            state.data_edits.as_mut().ok_or("lua-view-rows")?.push(at).map_err(ir_error)?;
        } else {
            state.history_generation = state.history_generation.wrapping_add(1);
        }
        state.rows.as_mut().ok_or("lua-view-rows")?[at] = row;
        Ok(())
    }

    fn remove_at(&self, state: &mut State, index: f64) -> Result<(), String> {
        let Some(at) = window_splice_index(index, self.snapshot.history_start, self.len(state)) else { return Ok(()); };
        self.restructure(state, 0, |rows| { if at < rows.len() { rows.remove(at); } Ok(()) })
    }

    fn insert_at(&self, state: &mut State, index: f64, message: Json) -> Result<(), String> {
        let Some(at) = window_splice_index(index, self.snapshot.history_start, self.len(state)) else { return Ok(()); };
        let row = self.owned(message)?;
        self.restructure(state, 1, |rows| { rows.insert(at, row); Ok(()) })
    }

    fn add_row(&self, index: Option<f64>, message: Json) -> Result<(), String> {
        let mut state = self.state.borrow_mut();
        if state.history.is_some() {
            let budget = self.budget();
            let role = if message["role"] == "user" { MessageRole::User } else { MessageRole::Char };
            let data = message_ir_value(&message["data"], &budget)?;
            let chat_id = Text::from_str(message["chatId"].as_str().ok_or("lua-view-rows")?, &budget).map_err(ir_error)?;
            let edit = match index {
                Some(index) => MessageEdit::Insert { index, role, data, chat_id },
                None => MessageEdit::Append { role, data, chat_id },
            };
            return state.edit(&edit, &budget);
        }
        if let Some(index) = index { return self.insert_at(&mut state, index, message); }
        let row = self.owned(message)?;
        self.restructure(&mut state, 1, |rows| { rows.push(row); Ok(()) })
    }

    /// One view edit, by the rule `risunest_records::edits::edit_messages` applies it.
    fn apply(&self, state: &mut State, edit: &MessageEdit) -> Result<(), String> {
        if state.history.is_some() { return state.edit(edit, &self.budget()); }
        let role = |role: MessageRole| Json::String(match role { MessageRole::User => "user", MessageRole::Char => "char" }.into());
        let message = |role: MessageRole, data: &Value, chat_id: &Text| -> Result<Json, String> {
            let mut message = Map::new();
            message.insert("role".into(), Json::String(match role { MessageRole::User => "user", MessageRole::Char => "char" }.into()));
            if let Some(data) = stored(data)? { message.insert("data".into(), data); }
            message.insert("chatId".into(), Json::String(unicode(chat_id, "lua-view-text")?));
            Ok(Json::Object(message))
        };
        match edit {
            MessageEdit::SetData { index, data } => self.set_field(state, *index, "data", stored(data)?),
            MessageEdit::SetId { index, chat_id } => self.set_field(state, *index, "chatId", Some(Json::String(unicode(chat_id, "lua-view-text")?))),
            MessageEdit::SetRole { index, role: name } => self.set_field(state, *index, "role", Some(role(*name))),
            MessageEdit::Cut { start, end } => {
                let range = window_slice(*start, *end, self.snapshot.history_start, self.len(state));
                self.restructure(state, 0, |rows| { rows.truncate(range.end); rows.drain(..range.start); Ok(()) })
            }
            MessageEdit::Remove { index } => self.remove_at(state, *index),
            MessageEdit::Append { role, data, chat_id } => {
                let row = self.owned(message(*role, data, chat_id)?)?;
                self.restructure(state, 1, |rows| { rows.push(row); Ok(()) })
            }
            MessageEdit::Insert { index, role, data, chat_id } => self.insert_at(state, *index, message(*role, data, chat_id)?),
            MessageEdit::Replace { messages } => {
                let Value::Array(items) = messages else { return Err("lua-view-message-replace".into()) };
                let rows = items.as_slice().iter().map(|item| self.owned(stored(item)?.unwrap_or(Json::Null))).collect::<Result<Vec<_>, _>>()?;
                self.assign_rows(state, rows)
            }
            _ => Err("lua-view-message-edit".into()),
        }
    }

    fn variable_value(&self, key: &str) -> Result<Value, String> {
        let limits = crate::native_script::lua_edit::LIMITS.values;
        let value = self.variable_input(key, limits)?;
        assigned_from_ir_input(value, limits, &self.budget())?.value(&self.budget()).map_err(ir_error)
    }

    fn stored_variable<'a>(&'a self, state: &'a State, key: &str) -> StoredVariable<'a> {
        if let Some((_, value)) = state.stored.iter().find(|(name, _)| name == key) { return StoredVariable::Value(value); }
        if let Some((_, scriptstate)) = state.chat_fields.iter().find(|(name, _)| name == "scriptstate") {
            return match scriptstate {
                Value::Object(entries) => entries.as_slice().iter().find(|(name, _)| name.as_unicode() == Some(format!("${key}").as_str()))
                    .map_or(StoredVariable::Missing, |(_, value)| StoredVariable::Value(value)),
                _ => StoredVariable::Missing,
            };
        }
        match self.snapshot.conversation.get("scriptstate").and_then(|variables| variables.get(format!("${key}"))) {
            Some(value) => StoredVariable::Json(value),
            None => StoredVariable::Missing,
        }
    }
}

pub(super) fn with_records<T>(source: &dyn Conversation, budget: &Budget,
    mut read: impl FnMut(&dyn RecordValues) -> Result<T, String>) -> Result<T, String> {
    let mut value = None;
    source.read_records(budget, &mut |records| { value = Some(read(records)?); Ok(()) })?;
    value.ok_or_else(|| "lua-record-read".into())
}

pub(super) fn record_value(source: &dyn Conversation, record: &str, field: &str, budget: &Budget) -> Result<Option<Value>, String> {
    with_records(source, budget, |records| records.field(record, field))
}

/// Object keys compare by UTF-16 units, including non-ASCII variable names.
pub(super) fn property<'a>(value: &'a Value, key: &Text, budget: &Budget) -> Result<Option<&'a Value>, String> {
    if let Value::Object(entries) = value {
        for (name, value) in entries.as_slice() {
            budget.work(name.len_units().min(key.len_units()).saturating_add(1)).map_err(ir_error)?;
            if name == key { return Ok(Some(value)); }
        }
    }
    Ok(None)
}

/// The bound persona takes precedence; the effective root mirrors supply the selected persona otherwise.
pub(super) fn persona_field(source: &dyn Conversation, field: &str, fallback: &str, budget: &Budget) -> Result<Option<Value>, String> {
    with_records(source, budget, |records| {
        if let Some(bound) = records.field("conversation", "bindedPersona")?.filter(Value::truthy) {
            if let Some(Value::Array(personas)) = records.field("root", "personas")? {
                for persona in personas.as_slice() {
                    if matches!(persona, Value::Null) { break; }
                    if persona.get(b"id", budget).map_err(ir_error)?.is_some_and(|id| strict_equals(id, &bound)) {
                        return persona.get(field.as_bytes(), budget).map_err(ir_error)?.map(|value| copy_value(value, budget).map_err(ir_error)).transpose();
                    }
                }
            }
        }
        Ok(Some(match records.field("root", if field == "name" { "username" } else { field })? {
            None | Some(Value::Null | Value::Undefined) => Value::Text(Text::from_str(fallback, budget).map_err(ir_error)?),
            Some(value) => value,
        }))
    })
}

/// Resolve a read against the current raw fields without changing the records used by write guards.
pub(super) fn author_note(source: &dyn Conversation, budget: &Budget) -> Result<Value, String> {
    with_records(source, budget, |records| {
        let mut conversation = Value::Object(OwnedVec::new(budget).map_err(ir_error)?);
        for field in ["note", "authorNotePreset"] {
            if let Some(value) = records.field("conversation", field)? {
                conversation.define(Text::from_str(field, budget).map_err(ir_error)?, value, budget).map_err(ir_error)?;
            }
        }
        let attached = risunest_records::author_note::matching_id(&conversation, budget).map_err(note_error)?.is_some();
        let mut root = Value::Object(OwnedVec::new(budget).map_err(ir_error)?);
        let binding = if attached {
            if let Some(value) = records.field("root", "authorNotePresets")? {
                root.define(Text::from_str("authorNotePresets", budget).map_err(ir_error)?, value, budget).map_err(ir_error)?;
            }
            risunest_records::author_note::Binding::from_records(&root, &conversation, budget).map_err(note_error)?
        } else { None };
        drop(root);
        let raw = conversation.get(b"note", budget).map_err(ir_error)?;
        let value = risunest_records::author_note::resolve(binding.as_ref(), raw, budget).map_err(note_error)?;
        let text = match value.unwrap_or(&Value::Undefined).stored_text(budget).map_err(ir_error)? {
            Some(text) => text,
            None => Text::from_str("", budget).map_err(ir_error)?,
        };
        Ok(Value::Text(text))
    })
}

fn note_error(error: StageError) -> String { format!("lua-author-note: {error:?}") }



fn assigned_from_ir_input(value: VariableValue, _: ValueLimits, budget: &Budget) -> Result<Assigned, String> {
    if value.is_undefined() { Ok(Assigned::Undefined) } else { Assigned::converted(Some(value), budget) }
}

struct OverlayVariables<'a> {
    snapshot: &'a ConversationSnapshot,
    budget: &'a Budget,
    stored: &'a [(String, Value)],
    defaults: &'a mut Option<Vec<(String, String)>>,
    defaults_charge: &'a mut Option<Charge>,
    chat_fields: &'a [(String, Value)],
    character_fields: &'a [(String, Value)],
}

impl VariableReader for OverlayVariables<'_> {
    fn character_available(&mut self) -> Result<bool, String> { Ok(!self.snapshot.character.is_null()) }

    fn defaults_available(&mut self) -> Result<bool, String> {
        if self.defaults.is_none() {
            let character = self.character_fields.iter().find(|(name, _)| name == "defaultVariables");
            let character = match character {
                Some((_, Value::Text(value))) => value.as_unicode(),
                Some(_) => None,
                None => self.snapshot.character.get("defaultVariables").and_then(Json::as_str),
            };
            let template = self.snapshot.root.get("templateDefaultVariables").and_then(Json::as_str);
            let sources = [character, template];
            let bytes = sources.iter().flatten().map(|source| source.len()).sum::<usize>();
            self.budget.work(bytes.saturating_mul(3).saturating_add(1)).map_err(ir_error)?;
            let charge = self.budget.reserve_owned(bytes.saturating_mul(40).saturating_add(128)).map_err(ir_error)?;
            let mut values = Vec::<(String, String)>::new();
            for source in sources.into_iter().flatten() {
                for line in source.split('\n') {
                    let mut parts = line.split('=');
                    if let (Some(key), Some(value)) = (parts.next(), parts.next()) {
                        if !key.is_empty() && !value.is_empty() {
                            let mut present = false;
                            for (name, _) in &values {
                                self.budget.work(name.len().min(key.len()).saturating_add(1)).map_err(ir_error)?;
                                if name == key { present = true; break; }
                            }
                            if !present { values.push((key.into(), value.into())); }
                        }
                    }
                }
            }
            *self.defaults = Some(values);
            *self.defaults_charge = Some(charge);
        }
        Ok(true)
    }

    fn stored(&mut self, name: &Text) -> Result<Value, String> {
        for (candidate, value) in self.stored {
            self.budget.work(candidate.len().min(name.len_units()).saturating_add(1)).map_err(ir_error)?;
            if name.units().eq(candidate.encode_utf16()) { return copy_value(value, self.budget).map_err(ir_error); }
        }
        let mut key = risunest_ir::TextBuilder::new(self.budget).map_err(ir_error)?;
        key.unit(b'$' as u16).map_err(ir_error)?;
        for unit in name.units() { key.unit(unit).map_err(ir_error)?; }
        let key = key.finish().map_err(ir_error)?;
        if let Some((_, state)) = self.chat_fields.iter().find(|(name, _)| name == "scriptstate") {
            return property(state, &key, self.budget)?.map(|value| copy_value(value, self.budget).map_err(ir_error))
                .unwrap_or(Ok(Value::Undefined));
        }
        match key.as_unicode().and_then(|key| self.snapshot.conversation.get("scriptstate").and_then(|state| state.get(key))) {
            Some(value) => ir_value(value, self.budget),
            None => Ok(Value::Undefined),
        }
    }

    fn default(&mut self, key: Option<&[u16]>) -> Result<Value, String> {
        self.defaults_available()?;
        if let Some(key) = key {
            for (name, value) in self.defaults.as_ref().into_iter().flatten() {
                self.budget.work(key.len().min(name.len()).saturating_add(1)).map_err(ir_error)?;
                if key.iter().copied().eq(name.encode_utf16()) {
                    return Text::from_str(value, self.budget).map(Value::Text).map_err(ir_error);
                }
            }
        }
        Text::from_str("null", self.budget).map(Value::Text).map_err(ir_error)
    }
}

/// The fields of the character that the macros of a trigger read from the trigger's own copy.
pub(crate) fn cloned_field(field: &Text) -> bool { field.equals_ascii(b"desc") || field.equals_ascii(b"globalLore") }

/// `upsertLocalLoreBook`: `entry` goes to the end in place of the entries with its `comment ?? ''`.
pub(crate) fn put_lore(lore: &mut Vec<Json>, entry: Json) {
    fn comment(entry: &Json) -> Option<&str> {
        match entry.get("comment") { None | Some(Json::Null) => Some(""), Some(comment) => comment.as_str() }
    }
    lore.retain(|held| { let held = comment(held); held.is_none() || held != comment(&entry) });
    lore.push(entry);
}

// A trigger writes the selected persona, even when the conversation reads a different one.
pub(crate) fn bound_elsewhere(root: &Json, conversation: &Json) -> bool {
    let Some(id) = conversation.get("bindedPersona").and_then(Json::as_str).filter(|id| !id.is_empty()) else { return false };
    let Some(Json::Array(personas)) = root.get("personas") else { return false };
    let bound = personas.iter().take_while(|persona| !persona.is_null()).position(|persona| persona["id"] == id);
    bound.is_some() && bound != selected_persona(root, personas)
}

/// Replay only the processor's inputs. TextScope reads variables directly from the live overlay.
pub(crate) fn apply_cbs_view(processor: &mut dyn ScopedTextProcessor, view: &LuaView, budget: &Budget,
    snapshot: &ConversationSnapshot) -> Result<(), StageError> {
    budget.check()?;
    for effect in &view.effects {
        match effect {
            Effect::ChatField { field, value } if field.equals_ascii(b"message") => {
                let messages = copy_value(value, budget)?;
                processor.apply(&Effect::Message(MessageEdit::Replace { messages }), budget)?;
            }
            Effect::ChatVariable { .. } => {}
            Effect::ChatField { field, .. } if !field.equals_ascii(b"note") && !field.equals_ascii(b"localLore") => {}
            Effect::PersonaPrompt { .. } if bound_elsewhere(&snapshot.root, &snapshot.conversation) => {}
            _ => processor.apply(effect, budget)?,
        }
    }
    Ok(())
}

struct PersonaVariables<'a>(&'a dyn Fn(&VariableValue, ValueLimits) -> Result<VariableValue, String>);

impl TextVariables for PersonaVariables<'_> {
    fn get(&mut self, key: Option<&Text>, budget: &Budget) -> Result<Text, StageError> {
        self.get_value(key, budget)?.to_text(budget).map_err(StageError::from)
    }

    fn get_value(&mut self, key: Option<&Text>, budget: &Budget) -> Result<Value, StageError> {
        let limits = crate::native_script::lua_edit::LIMITS.values;
        let key = match key {
            Some(key) => {
                let held = Arc::new(budget.reserve_owned(key.len_units().saturating_mul(2).saturating_add(128))?);
                VariableValue::text(key.units().collect(), limits).retain(held)
            },
            None => super::lua_variables::string_key("undefined", budget).map_err(|_| StageError::Limit("lua-persona-variable".into()))?,
        };
        let input = (self.0)(&key, limits).map_err(|error| if error.contains("Limit") || error.contains("limit") {
            StageError::Limit("lua-persona-variable".into())
        } else { StageError::Unsupported("lua-persona-variable".into()) })?;
        if input.is_structured() {
            let mut quota_error = None;
            let has_var = input.has_nonnull_property_checked("var", || budget.work(1).map_err(|error| {
                quota_error = Some(error); "variable query work limit".into()
            }));
            if let Some(error) = quota_error { return Err(error.into()); }
            if has_var.map_err(|_| StageError::Unsupported("lua-persona-variable".into()))? {
                return Err(StageError::Unsupported("matcher-result-var".into()));
            }
        }
        assigned_from_ir_input(input, limits, budget).map_err(|_| StageError::Unsupported("lua-persona-variable".into()))?
            .value(budget).map_err(StageError::from)
    }

    fn set(&mut self, _: Option<&Text>, _: Option<&Text>, _: &Budget) -> Result<(), StageError> {
        Err(StageError::Unsupported("lua-persona-write".into()))
    }
}

fn process_cbs(source: &dyn Conversation, processor: Option<&PersonaProcessor>, input: &Text, budget: &Budget,
    read: impl Fn(&VariableValue, ValueLimits) -> Result<VariableValue, String>) -> Result<Text, String> {
    let processor = processor.ok_or("lua-host-capability:cbs")?;
    source.refresh_persona_history(processor, budget)?;
    let mut variables = PersonaVariables(&read);
    processor.borrow_mut().process_scoped(input, &TextContext::default(),
        TextScope { variables: &mut variables, trigger_id: None }, budget)
        .map_err(|error| match error {
            StageError::Invalid(_) => "lua-script-error:CBS matcher result".to_owned(),
            StageError::History(_) | StageError::Limit(_) | StageError::Cancelled => history_error(error),
            error => format!("lua-cbs: {error:?}"),
        })
}

fn process_persona(source: &dyn Conversation, budget: &Budget) -> Result<Option<Value>, String> {
    if !source.has_processor() { return Err("lua-host-capability:getPersonaDescription".into()); }
    let input = match persona_field(source, "personaPrompt", "", budget)? {
        Some(Value::Text(text)) => text,
        value => match value.unwrap_or(Value::Undefined).stored_text(budget).map_err(ir_error)? {
            Some(text) => text,
            None => Text::from_str("", budget).map_err(ir_error)?,
        },
    };
    source.expand_cbs(&input, budget).map(|text| Some(Value::Text(text)))
}

// The persona a root without a usable `selectedPersona` selects, as a load selects it (`inputs::selected_persona`).
fn selected_persona(root: &Json, personas: &[Json]) -> Option<usize> {
    let index = match root.get("selectedPersona") {
        None | Some(Json::Null) => Some(0),
        Some(Json::String(id)) => Some(personas.iter().position(|persona| persona["id"] == *id).unwrap_or(0)),
        Some(Json::Number(index)) => index.as_f64().filter(|value| *value >= 0.0 && value.fract() == 0.0).map(|value| value as usize),
        _ => None,
    };
    index.filter(|&index| personas.get(index).is_some_and(Json::is_object))
}

// A root field as the send's `v2SetPersonaDesc` left it: `personaPrompt` and the selected persona's prompt hold the value.
fn root_field<'a>(snapshot: &'a ConversationSnapshot, persona: Option<&Value>, field: &str) -> Result<Option<Cow<'a, Json>>, String> {
    let stored_field = || snapshot.root.get(field).map(Cow::Borrowed);
    let Some(persona) = persona.filter(|_| field == "personaPrompt" || field == "personas") else { return Ok(stored_field()) };
    let prompt = stored(persona)?;
    if field == "personaPrompt" { return Ok(prompt.map(Cow::Owned)); }
    let Some(Json::Array(personas)) = snapshot.root.get("personas") else { return Ok(stored_field()) };
    let mut personas = personas.clone();
    if let Some(Json::Object(entry)) = selected_persona(&snapshot.root, &personas).and_then(|index| personas.get_mut(index)) {
        match prompt { Some(prompt) => { entry.insert("personaPrompt".into(), prompt); } None => { entry.remove("personaPrompt"); } }
    }
    Ok(Some(Cow::Owned(Json::Array(personas))))
}

struct OverlayRecords<'a> { snapshot: &'a ConversationSnapshot, state: &'a State, lists: Option<&'a AssetLists>, budget: &'a Budget }

// The entries of the lorebook that the stored `value` refers to.
fn stored_lorebook(lists: Option<&AssetLists>, value: Option<&Json>) -> Result<Option<Arc<AssetList>>, String> {
    let (Some(lists), Some(value)) = (lists, value) else { return Ok(None) };
    lists.lorebook(value).map_err(lore_error)
}

fn lore_error(error: StageError) -> String { format!("lua-lore: {error:?}") }

impl OverlayRecords<'_> {
    fn visit_lorebook(&self, record: &str, field: &str, visit: &mut dyn FnMut(&Value) -> Result<(), String>) -> Result<(), String> {
        let (changes, stored) = match record {
            "character" => (&self.state.character_fields, &self.snapshot.character),
            _ => (&self.state.chat_fields, &self.snapshot.conversation),
        };
        if let Some((_, value)) = changes.iter().find(|(name, _)| name == field) { return value.stored_list().iter().try_for_each(visit); }
        let stored = stored.get(field);
        if let Some(list) = stored_lorebook(self.lists, stored)? { return list.values().map_err(lore_error)?.iter().try_for_each(visit); }
        for entry in stored.and_then(Json::as_array).into_iter().flatten() { visit(&ir_value(entry, self.budget)?)?; }
        Ok(())
    }

    fn visit_module_lore(&self, visit: &mut dyn FnMut(&Value) -> Result<(), String>) -> Result<(), String> {
        for lorebook in self.snapshot.module_lore.iter() {
            let owner = match self.lists { Some(_) => AssetOwner::of(Some(lorebook), self.budget).map_err(lore_error)?, None => None };
            match owner.zip(self.lists) {
                Some((owner, lists)) => lists.list(owner).and_then(|list| list.values()).map_err(lore_error)?.iter().try_for_each(&mut *visit)?,
                None => lorebook.stored_list().iter().try_for_each(&mut *visit)?,
            }
        }
        Ok(())
    }

    fn project(&self, record: &str, fields: &[&str]) -> Result<Value, String> {
        let mut projected = Value::Object(OwnedVec::new(self.budget).map_err(ir_error)?);
        for field in fields {
            if let Some(value) = self.field(record, field)? {
                projected.define(Text::from_str(field, self.budget).map_err(ir_error)?, value, self.budget).map_err(ir_error)?;
            }
        }
        Ok(projected)
    }

    fn lore(&self) -> Result<LoreInput, String> {
        let budget = self.budget;
        let root = self.project("root", &["username", "templateDefaultVariables", "loreBookDepth", "loreBookToken"])?;
        let character = self.project("character", &["globalLore", "loreSettings", "defaultVariables", "firstMsgIndex"])?;
        let mut chat = self.project("conversation", &["localLore", "fmIndex"])?;
        let mut variables = match self.field("conversation", "scriptstate")? {
            Some(value @ Value::Object(_)) => value,
            _ => Value::Object(OwnedVec::new(budget).map_err(ir_error)?),
        };
        for (name, value) in &self.state.stored {
            let key = Text::from_str(&format!("${name}"), budget).map_err(ir_error)?;
            variables.define(key, copy_value(value, budget).map_err(ir_error)?, budget).map_err(ir_error)?;
        }
        for (name, value) in self.state.raw.as_ref().ok_or("variable scope missing")?.chat_values() {
            let mut key = Text::from_str("$", budget).map_err(ir_error)?;
            key.append(name).map_err(ir_error)?;
            variables.define(key, value.value(budget).map_err(ir_error)?, budget).map_err(ir_error)?;
        }
        chat.define(Text::from_str("scriptstate", budget).map_err(ir_error)?, variables, budget).map_err(ir_error)?;
        let error = |error: StageError| format!("lua-lore: {error:?}");
        let mut input = LoreInput::from_records(&root, &character, &chat, budget).map_err(error)?;
        self.visit_module_lore(&mut |entry| input.entries.push(LoreEntry::from_value(entry, budget).map_err(error)?).map_err(ir_error))?;
        Ok(input)
    }
}

/// Keep only searchable rows. Include every possible fallback decorator, even when a preceding one
/// may suppress it in the actual selection.
pub(crate) fn lore_start(input: &LoreInput, total: usize, budget: &Budget) -> Result<usize, String> {
    if input.entries.as_slice().is_empty() { return Ok(total); }
    let mut start = slice_start(total, input.settings.scan_depth);
    for entry in input.entries.as_slice() {
        if start == 0 { break; }
        budget.work(entry.content.len_units()).map_err(ir_error)?;
        if entry.content.as_unicode().is_some_and(|text| !text.contains("@@scan_depth")) { continue; }
        decorators::parse(&entry.content, budget, |name, args| {
            if name.iter().copied().eq("scan_depth".encode_utf16()) {
                start = start.min(slice_start(total, decorators::parse_int(args.first())));
            }
            Ok(false)
        }).map_err(|error| format!("lua-lore: {error:?}"))?;
    }
    Ok(start)
}

fn lore_text(value: &Json, budget: &Budget) -> Result<Text, String> {
    match value {
        Json::String(text) => Text::from_str(text, budget).map_err(ir_error),
        Json::Bool(_) | Json::Number(_) => ir_value(value, budget)?.to_text(budget).map_err(ir_error),
        _ => Text::from_str("", budget).map_err(ir_error),
    }
}

impl RecordValues for OverlayRecords<'_> {
    fn zero_toggle(&self, key: &Text) -> bool {
        !self.snapshot.zero_toggles.is_empty() && self.snapshot.zero_toggles.contains(&key.units().collect::<Vec<_>>())
    }
    fn field(&self, record: &str, field: &str) -> Result<Option<Value>, String> {
        let (changes, record) = match record {
            "character" => (&self.state.character_fields, &self.snapshot.character),
            "conversation" => (&self.state.chat_fields, &self.snapshot.conversation),
            "root" => {
                if let Some(globals) = self.state.globals.as_ref().filter(|_| field == "globalChatVariables") {
                    return copy_value(globals, self.budget).map(Some).map_err(ir_error);
                }
                return root_field(self.snapshot, self.state.persona.as_ref(), field)?
                    .map(|value| ir_value(value.as_ref(), self.budget)).transpose();
            }
            _ => return Err("lua-view-record".into()),
        };
        match changes.iter().find(|(name, _)| name == field) {
            Some((_, value)) => copy_value(value, self.budget).map(Some).map_err(ir_error),
            None => match stored_lorebook(self.lists, record.get(field))? {
                Some(list) => json::parse_json(list.json(), self.budget).map(Some).map_err(ir_error),
                None => record.get(field).map(|value| ir_value(value, self.budget)).transpose(),
            },
        }
    }
}

impl Conversation for Overlay {
    fn bind_variable_budget(&self, budget: &Budget) -> Result<(), String> {
        *self.budget.borrow_mut() = budget.clone();
        if let Some(raw) = self.state.borrow_mut().raw.as_mut() { raw.rebind_budget(budget); }
        Ok(())
    }
    fn begin(&self) -> Result<(), String> {
        self.state.borrow_mut().taken.clear();
        Ok(())
    }

    fn end(&self) -> Result<(), String> { Ok(()) }

    // `getVar` (`triggers.ts:1338-1343`) then `ScriptConversationAccess.getVariable`.
    fn variable(&self, key: &str) -> Result<Option<Scalar>, String> { Ok(given(&self.variable_value(key)?)) }

    // `setVar` (`triggers.ts:1361-1373`), whose local write is `setLocalVar`, then `ScriptConversationAccess.setVariable`.
    fn set_variable(&self, key: &str, value: &Assigned) -> Result<bool, String> {
        self.set_raw_variable(super::lua_variables::string_key(key, &self.budget())?, value.clone(), &mut |_| Ok(()))
    }

    fn variable_input(&self, key: &str, limits: ValueLimits) -> Result<VariableValue, String> {
        self.raw_variable_input(&super::lua_variables::string_key(key, &self.budget())?, limits)
    }

    fn raw_variable_input(&self, key: &VariableValue, limits: ValueLimits) -> Result<VariableValue, String> {
        self.read_variable(key, limits, VariableRead::Script)
    }

    fn set_raw_variable(&self, key: VariableValue, value: Assigned,
        prepare: &mut dyn FnMut(&RawOperation) -> Result<(), String>) -> Result<bool, String> {
        self.write_raw_variable(key, value, false, prepare)
    }

    fn set_raw_variable_forced(&self, key: VariableValue, value: Assigned,
        prepare: &mut dyn FnMut(&RawOperation) -> Result<(), String>) -> Result<bool, String> {
        self.write_raw_variable(key, value, true, prepare)
    }

    fn open_variable_scope(&self, kind: ScopeKind) -> Result<(), String> {
        let mut state = self.state.borrow_mut();
        let raw = state.raw.as_mut().ok_or("variable scope missing")?;
        match kind { ScopeKind::None => {}, ScopeKind::Edits => raw.open_edits(), ScopeKind::Operation => raw.open_operation() }
        Ok(())
    }

    fn finish_variables(&self, finish: VariableFinish) -> Result<Vec<Effect>, String> {
        let mut state = self.state.borrow_mut();
        let raw = state.raw.as_ref().ok_or("variable scope missing")?;
        let selected = raw.select(finish, |entry| {
            let Some(name) = entry.name.as_unicode() else { return false; };
            match self.stored_variable(&state, name) {
                StoredVariable::Missing => matches_ir(&entry.operation.value, None),
                StoredVariable::Value(value) => matches_ir(&entry.operation.value, Some(value)),
                StoredVariable::Json(value) => matches_json(&entry.operation.value, Some(value)),
            }
        });
        let effects = state.raw.as_mut().ok_or("variable scope missing")?.finish(&selected, true, finish)?;
        match finish {
            VariableFinish::Variables => {},
            VariableFinish::Finish => state.commit_rows()?,
            VariableFinish::WithoutMessages | VariableFinish::Failure => {
                if state.draft.take().is_some() || state.rows.take().is_some() {
                    state.rows_charge = None;
                    state.history_generation = state.history_generation.wrapping_add(1);
                }
            },
        }
        Ok(effects)
    }

    fn record_field(&self, record: &str, field: &str) -> Result<Option<Json>, String> {
        let state = self.state.borrow();
        let (changes, record) = match record {
            "character" => (&state.character_fields, &self.snapshot.character),
            "conversation" => (&state.chat_fields, &self.snapshot.conversation),
            "root" => return Ok(root_field(&self.snapshot, state.persona.as_ref(), field)?.map(Cow::into_owned)),
            _ => return Err("lua-view-record".into()),
        };
        match changes.iter().find(|(name, _)| name == field) {
            Some((_, value)) => stored(value),
            None => match stored_lorebook(self.lists.as_ref(), record.get(field))? {
                Some(list) => serde_json::from_str(list.json()).map(Some).map_err(|_| "lua-view-record".into()),
                None => Ok(record.get(field).cloned()),
            },
        }
    }

    fn read_records(&self, budget: &Budget, read: &mut dyn FnMut(&dyn RecordValues) -> Result<(), String>) -> Result<(), String> {
        let state = self.state.borrow();
        read(&OverlayRecords { snapshot: &self.snapshot, state: &state, lists: self.lists.as_ref(), budget })
    }

    fn writes_records(&self) -> bool { self.record_writes }

    fn set_record_field(&self, record: &str, field: &str, value: Value, effect: &Effect) -> Result<(), String> {
        if !self.record_writes { return Err("lua-view-record".into()); }
        let mut state = self.state.borrow_mut();
        let fields = match record { "character" => &mut state.character_fields, "conversation" => &mut state.chat_fields, _ => return Err("lua-view-record".into()) };
        if let Some(processor) = &self.processor {
            processor.borrow_mut().apply(effect, &self.budget()).map_err(|error| format!("lua-cbs: {error:?}"))?;
        }
        upsert(fields, field.to_owned(), value);
        state.taken.retain(|(name, _)| name != field);
        Ok(())
    }

    fn refresh_persona_history(&self, processor: &PersonaProcessor, budget: &Budget) -> Result<(), String> {
        let mut state = self.state.borrow_mut();
        let generation = state.history_generation;
        if let Some(history) = state.logical() {
            if generation != self.processor_generation.get() {
                let source = history.as_source(budget).map_err(history_error)?;
                drop(state);
                processor.borrow_mut().apply(&Effect::ObservedHistory { source }, budget).map_err(history_error)?;
                self.processor_generation.set(generation);
            }
            return Ok(());
        }
        if generation == self.processor_generation.get() {
            if let Some(edits) = &mut state.data_edits { edits.as_mut_slice().sort_unstable(); }
            let Some(edits) = &state.data_edits else { return Ok(()) };
            let mut processor = processor.borrow_mut();
            for group in edits.as_slice().chunk_by(|a, b| a == b) {
                let at = group[0];
                let data = self.row(&state, at)["data"].as_str().ok_or("lua-view-text")?;
                let edit = MessageEdit::SetData { index: (self.snapshot.history_start + at) as f64,
                    data: Value::Text(Text::from_str(data, budget).map_err(ir_error)?) };
                processor.apply(&Effect::Message(edit), budget).map_err(|error| format!("lua-persona: {error:?}"))?;
            }
            state.data_edits = None;
            return Ok(());
        }
        state.data_edits = None;
        let mut messages = OwnedVec::new(budget).map_err(ir_error)?;
        for index in 0..self.len(&state) { messages.push(ir_value(self.row(&state, index), budget)?).map_err(ir_error)?; }
        drop(state);
        processor.borrow_mut().apply(&Effect::Message(MessageEdit::Replace { messages: Value::Array(messages) }), budget)
            .map_err(|error| format!("lua-persona: {error:?}"))?;
        self.processor_generation.set(generation);
        Ok(())
    }

    fn has_processor(&self) -> bool { self.processor.is_some() }

    fn visit_lore(&self, budget: &Budget, visit: &mut dyn FnMut(&Value) -> Result<(), String>) -> Result<(), String> {
        let state = self.state.borrow();
        let records = OverlayRecords { snapshot: &self.snapshot, state: &state, lists: self.lists.as_ref(), budget };
        records.visit_lorebook("conversation", "localLore", visit)?;
        records.visit_lorebook("character", "globalLore", visit)?;
        records.visit_module_lore(visit)
    }

    fn model_texts(&self) -> &[Text] { &self.snapshot.model_texts }

    fn request_view(&self, budget: &Budget) -> Result<Option<RequestView>, String> {
        let state = self.state.borrow();
        let mut writes = state.stored.iter().map(|(name, value)| Ok(Effect::ChatVariable { name: Text::from_str(name, budget)?, value: copy_value(value, budget)? }))
            .collect::<Result<Vec<_>, IrError>>().map_err(ir_error)?;
        if let Some(raw) = &state.raw { writes.extend(raw.writes(budget).map_err(ir_error)?); }
        for (field, value) in &state.character_fields {
            let (name, value) = (Text::from_str(field, budget).map_err(ir_error)?, copy_value(value, budget).map_err(ir_error)?);
            writes.push(match value {
                Value::Text(value) if field != "replaceGlobalNote" => Effect::CharacterField { field: name, value },
                value => Effect::CharacterValue { field: name, value },
            });
        }
        if let Some(value) = &state.persona { writes.push(Effect::PersonaPrompt { value: copy_value(value, budget).map_err(ir_error)? }); }
        let variables = state.chat_fields.iter().find(|(field, _)| field == "scriptstate").map(|(_, value)| copy_value(value, budget))
            .transpose().map_err(ir_error)?;
        Ok(Some(RequestView { records: Some(ViewRecords::Script { records: Arc::clone(&self.snapshot), variables }), writes, in_trigger: false }))
    }

    fn lore_input(&self, budget: &Budget) -> Result<(LoreInput, f64, LoreRng, Charge), String> {
        let state = self.state.borrow();
        let records = OverlayRecords { snapshot: &self.snapshot, state: &state, lists: self.lists.as_ref(), budget };
        let mut input = records.lore()?;
        let max = self.snapshot.root["maxContext"].as_f64().unwrap_or(f64::NAN);
        let character = records.field("character", "name")?.unwrap_or(Value::Undefined);
        let speaker = character.stored_text(budget).map_err(ir_error)?.unwrap_or(Text::from_str("", budget).map_err(ir_error)?);
        let id = records.field("character", "chaId")?.unwrap_or(Value::Undefined);
        if let Some(history) = state.logical() {
            input.set_history(history.as_source(budget).map_err(history_error)?, id, speaker);
            return Ok((input, max, self.snapshot.lore_rng.clone(), budget.reserve_owned(0).map_err(ir_error)?));
        }
        let total = self.total(&state);
        input.history_start = lore_start(&input, total, budget)?.max(self.snapshot.history_start);
        let count = total - input.history_start;
        let rows = budget.reserve_owned(count.saturating_mul(std::mem::size_of::<LoreMessage>())).map_err(ir_error)?;
        input.messages.try_reserve_exact(count).map_err(|_| "lua-view-row-allocation")?;
        self.visit_rows(&state, input.history_start, |row| {
            budget.work(1).map_err(ir_error)?;
            let data = lore_text(&row["data"], budget)?;
            let user = row["role"] == "user";
            let name = if user {
                Text::from_str("", budget).map_err(ir_error)?
            } else if !row["name"].is_null() {
                lore_text(&row["name"], budget)?
            } else if !row["saying"].is_null() {
                let saying = ir_value(&row["saying"], budget)?;
                if saying.truthy() && !strict_equals(&id, &saying) {
                    Text::from_str("Unknown Character", budget).map_err(ir_error)?
                } else { speaker.copy(budget).map_err(ir_error)? }
            } else { speaker.copy(budget).map_err(ir_error)? };
            input.messages.push(LoreMessage { data, user, name });
            Ok(())
        })?;
        Ok((input, max, self.snapshot.lore_rng.clone(), rows))
    }

    fn apply_lore(&self, write: &Effect, prepare: &mut dyn FnMut(&RawOperation) -> Result<(), String>) -> Result<(), String> {
        let Effect::ChatVariable { name, value } = write else { return Err("lua-lore-write".into()) };
        let budget = self.budget();
        let limits = crate::native_script::lua_edit::LIMITS.values;
        let held = Arc::new(budget.reserve_owned(name.len_units().saturating_mul(2).saturating_add(128)).map_err(ir_error)?);
        let key = VariableValue::text(name.units().collect(), limits).retain(held);
        let mut state = self.state.borrow_mut();
        let raw = state.raw.as_mut().ok_or("variable scope missing")?;
        let prepared = raw.prepare_chat(key, assigned_from_ir(value, limits, &budget)?)?;
        prepare(prepared.operation())?;
        raw.publish(prepared);
        Ok(())
    }

    fn expand_lore_count(&self, input: &Text, budget: &Budget) -> Result<Text, String> {
        process_cbs(self, self.processor.as_ref(), input, budget, |key, limits| self.read_variable(key, limits, VariableRead::Chat))
    }

    fn expand_cbs(&self, input: &Text, budget: &Budget) -> Result<Text, String> {
        process_cbs(self, self.processor.as_ref(), input, budget, |key, limits| self.raw_variable_input(key, limits))
    }

    fn persona_description(&self, budget: &Budget) -> Result<Option<Value>, String> {
        process_persona(self, budget)
    }

    fn taken(&self, field: &str) -> bool {
        let captured = self.state.borrow().taken.iter().find(|(name, _)| name == field).map(|(_, value)| value.clone());
        captured.is_some_and(|captured| self.record_field("character", field).map_or(true, |live| live != captured))
    }

    fn observe(&self, stored: &Effect, cloned: bool) -> Result<(), String> {
        let read = |effect: &Effect| match &self.processor {
            Some(processor) => processor.borrow_mut().apply(effect, &self.budget()).map_err(|error| format!("lua-cbs: {error:?}")),
            None => Ok(()),
        };
        if let Effect::CharacterField { field, .. } | Effect::CharacterValue { field, .. } = stored {
            let name = unicode(field, "lua-view-field")?;
            let captured = self.record_field("character", &name)?;
            let value = match stored {
                Effect::CharacterField { value, .. } => Value::Text(value.copy(&self.budget()).map_err(ir_error)?),
                Effect::CharacterValue { value, .. } => copy_value(value, &self.budget()).map_err(ir_error)?,
                _ => return Err("lua-view-observe".into()),
            };
            let mut state = self.state.borrow_mut();
            if !state.taken.iter().any(|(held, _)| *held == name) { state.taken.push((name.clone(), captured)); }
            upsert(&mut state.character_fields, name, value);
            drop(state);
            return if cloned && cloned_field(field) { Ok(()) } else { read(stored) };
        }
        let mut state = self.state.borrow_mut();
        match stored {
            Effect::ChatVariable { name, value } => {
                let value = copy_value(value, &self.budget()).map_err(ir_error)?;
                state.raw.as_mut().ok_or("variable scope missing")?.forget(name);
                upsert(&mut state.stored, stored_name(name), value);
                Ok(())
            }
            Effect::ObservedHistory { source } => {
                read(stored)?;
                state.adopt(source.clone());
                self.processor_generation.set(state.history_generation);
                Ok(())
            }
            Effect::Message(edit) => {
                self.apply(&mut state, edit)?;
                if matches!(edit, MessageEdit::Replace { .. }) { state.commit_rows()?; }
                Ok(())
            }
            Effect::GlobalVariables { shared, own } => {
                state.globals = Some(copy_value(shared, &self.budget()).map_err(ir_error)?);
                upsert(&mut state.chat_fields, "GLGlobalVariables".into(), copy_value(own, &self.budget()).map_err(ir_error)?);
                read(stored)
            }
            Effect::ChatField { field, value } if field.equals_ascii(b"note") || field.equals_ascii(b"localLore") => {
                // The note comes as the chat shows it, whether it is the chat's own or that of a preset.
                if field.equals_ascii(b"note") { upsert(&mut state.chat_fields, "authorNotePreset".into(), Value::Undefined); }
                upsert(&mut state.chat_fields, unicode(field, "lua-view-field")?, copy_value(value, &self.budget()).map_err(ir_error)?);
                read(stored)
            }
            Effect::PersonaPrompt { value } => {
                state.persona = Some(copy_value(value, &self.budget()).map_err(ir_error)?);
                if bound_elsewhere(&self.snapshot.root, &self.snapshot.conversation) { Ok(()) } else { read(stored) }
            }
            _ => Err("lua-view-observe".into()),
        }
    }

    fn date(&self, read: DateRead) -> Option<f64> {
        let processor = self.processor.as_ref()?.borrow();
        let date = processor.local_date()?;
        match read {
            DateRead::Now => Some(date.now_ms()),
            DateRead::Offset(instant) => date.offset(instant),
            DateRead::Instant(local) => date.instant(local),
        }
    }

    fn cut(&self, start: f64, end: Option<f64>) -> Result<(), String> {
        self.open_variable_scope(ScopeKind::Operation)?;
        self.apply(&mut self.state.borrow_mut(), &MessageEdit::Cut { start, end })
    }

    fn length(&self) -> Result<i64, String> {
        i64::try_from(self.total(&self.state.borrow())).map_err(|_| "history length exceeds the index range".into())
    }

    fn first_loaded_index(&self) -> i64 {
        self.state.borrow().logical().map_or(self.snapshot.history_start, History::floor) as i64
    }

    fn message_field(&self, index: f64, field: &str) -> Result<Option<Json>, String> {
        if self.state.borrow().history.is_some() {
            return match self.message_value(index, field, &self.budget())? { Some(value) => stored(&value), None => Ok(None) };
        }
        self.read_one(index, |row| Ok(row.and_then(|row| row.get(field)).cloned()))
    }

    fn message_value(&self, index: f64, field: &str, budget: &Budget) -> Result<Option<Value>, String> {
        if let Some(history) = self.state.borrow().logical() {
            let Some(at) = history_at(history, index) else { return Ok(None) };
            let key = match field {
                "role" => "role",
                "data" => "data",
                _ => {
                    let row = history.row(at, Projection::Full, budget).map_err(history_error)?;
                    return row.get(field.as_bytes(), budget).map_err(ir_error)?
                        .map(|value| copy_value(value, budget)).transpose().map_err(ir_error);
                }
            };
            let value = history.row(at, Projection::Field(key), budget).map_err(history_error)?;
            return Ok((!matches!(value, Value::Undefined)).then_some(value));
        }
        self.read_one(index, |row| row.and_then(|row| row.get(field)).map(|value| message_ir_value(value, budget)).transpose())
    }

    fn history(&self, selection: HistorySelection, output: HistoryOutput<'_>) -> Result<Option<HistoryText>, String> {
        let budget = self.budget();
        let state = self.state.borrow();
        let first = self.first_loaded_index() as usize;
        let total = self.total(&state);
        let start = match selection {
            HistorySelection::One(NumberArgument::Invalid) | HistorySelection::Recent(NumberArgument::Invalid) =>
                return Err("script access: HistoryCoercion".into()),
            HistorySelection::One(NumberArgument::Value(index)) => return self.read_one(index, |row| output.one(row, &budget)),
            HistorySelection::Recent(NumberArgument::Value(count)) => {
                // The count already holds JS max(0, floor(count || 0)); NaN reaches slice as zero.
                if count.is_nan() || count >= (total - first) as f64 { first } else if count <= 0.0 { total } else { total - count as usize }
            }
            HistorySelection::FullExposed => first,
        };
        output.many(total - start, &budget, |write| self.visit_rows(&state, start, write))
    }

    fn set_message(&self, index: f64, field: &'static str, value: String) -> Result<(), String> {
        self.open_variable_scope(ScopeKind::Edits)?;
        let mut state = self.state.borrow_mut();
        if state.history.is_some() {
            let budget = self.budget();
            let edit = match field {
                "role" => MessageEdit::SetRole { index, role: if value == "user" { MessageRole::User } else { MessageRole::Char } },
                "data" => MessageEdit::SetData { index, data: Value::Text(Text::from_str(&value, &budget).map_err(ir_error)?) },
                _ => return Err("lua-view-field".into()),
            };
            return state.edit(&edit, &budget);
        }
        self.set_field(&mut state, index, field, Some(Json::String(value)))
    }

    fn remove(&self, index: f64) -> Result<(), String> {
        self.open_variable_scope(ScopeKind::Operation)?;
        self.apply(&mut self.state.borrow_mut(), &MessageEdit::Remove { index })
    }

    fn insert(&self, index: f64, message: Json) -> Result<(), String> {
        self.open_variable_scope(ScopeKind::Operation)?;
        self.add_row(Some(index), message)
    }

    fn append(&self, message: Json) -> Result<(), String> {
        self.open_variable_scope(ScopeKind::Edits)?;
        self.add_row(None, message)
    }

    // A stored id is kept for as many messages as the history holds it, and a message keeps its stored fields when its id
    // names one message on both sides (`setFullChatMain`, `scriptings.ts:600-633`).
    fn replace_prepared(&self, messages: Vec<FullMessage>, prepare: &mut dyn FnMut(&[Json]) -> Result<(), String>) -> Result<Vec<Json>, String> {
        self.open_variable_scope(ScopeKind::Operation)?;
        let mut state = self.state.borrow_mut();
        let budget = self.budget();
        #[derive(Default)]
        struct Matches { requested: usize, stored: usize, kept: usize, index: usize }
        let bytes = size_of::<Json>() + 3 * (size_of::<(&str, Matches)>() + 1);
        let _containers = budget.reserve_owned(messages.len().saturating_mul(bytes)).map_err(ir_error)?;
        let mut ids = HashMap::<&str, Matches>::new();
        ids.try_reserve(messages.len()).map_err(|_| "lua-host-limit")?;
        for id in messages.iter().filter_map(|message| message.chat_id.as_deref()).filter(|id| !id.is_empty()) {
            ids.entry(id).or_default().requested += 1;
        }
        // Only an ID unique on both sides needs its original record. Unrelated bodies can stay on disk.
        if !ids.is_empty() {
            let mut count = |id: &str, at| {
                if let Some(entry) = ids.get_mut(id) { entry.stored += 1; entry.index = at; }
            };
            if let Some(history) = state.logical() {
                for at in history.floor()..history.len() {
                    if let Value::Text(id) = history.row(at, Projection::Field("chatId"), &budget).map_err(history_error)? {
                        if let Some(id) = id.as_unicode() { count(id, at); }
                    }
                }
            } else {
                for at in 0..self.len(&state) {
                    budget.work(1).map_err(ir_error)?;
                    if let Some(Json::String(id)) = self.row(&state, at).get("chatId") { count(id, at); }
                }
            }
        }
        let mut charges = OwnedVec::new(&budget).map_err(ir_error)?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(messages.len()).map_err(|_| "lua-host-limit")?;
        for message in &messages {
            budget.work(1).map_err(ir_error)?;
            let held = message.chat_id.as_deref().and_then(|id| ids.get_mut(id).map(|entry| (id, entry)))
                .filter(|(_, entry)| entry.kept < entry.stored);
            let (id, original) = match held {
                Some((id, entry)) => {
                    entry.kept += 1;
                    (id.to_owned(), (entry.requested == 1 && entry.stored == 1).then_some(entry.index))
                }
                None => (uuid::Uuid::new_v4().to_string(), None),
            };
            let mut row = match original {
                Some(at) => {
                    let original = if let Some(history) = state.logical() {
                        // The message names its role, text and ID anew. Their old values keep only their place.
                        let mut value = history.read_masked(at, Projection::Full, HistoryMask { role: true, data: true, chat_id: true }, &budget)
                            .map_err(history_error)?;
                        if let Value::Object(fields) = &mut value {
                            for (name, value) in fields.as_mut_slice() {
                                if ["role", "data", "chatId"].iter().any(|key| name.equals_ascii(key.as_bytes())) { *value = Value::Null; }
                            }
                        }
                        let bytes = ConversationSnapshot::record_bytes(&value, &budget).map_err(history_error)?;
                        charges.push(budget.reserve_owned(bytes).map_err(ir_error)?).map_err(ir_error)?;
                        stored(&value)?.ok_or("lua-view-rows")?
                    } else {
                        let value = self.row(&state, at);
                        charges.push(budget.reserve_owned(owned_value_bytes(value)).map_err(ir_error)?).map_err(ir_error)?;
                        value.clone()
                    };
                    let Json::Object(row) = original else { return Err("lua-view-rows".into()) };
                    row
                }
                None => Map::new(),
            };
            let bytes = message.role.len() + message.data.len() + id.len() + 3 * (size_of::<Json>() + size_of::<String>() + 8 * size_of::<usize>());
            charges.push(budget.reserve_owned(bytes).map_err(ir_error)?).map_err(ir_error)?;
            row.insert("role".into(), Json::String(message.role.clone()));
            row.insert("data".into(), Json::String(message.data.clone()));
            row.insert("chatId".into(), Json::String(id));
            rows.push(Json::Object(row));
        }
        prepare(&rows)?;
        if let Some(history) = state.logical() {
            let mut values = OwnedVec::new(&budget).map_err(ir_error)?;
            for row in &rows { values.push(ir_value(row, &budget)?).map_err(ir_error)?; }
            let source = risunest_records::history::stored(Value::Array(values), history.floor());
            state.draft = Some(History::new(source));
            state.history_generation = state.history_generation.wrapping_add(1);
        } else {
            let owned = rows.iter().map(|row| self.owned(row.clone())).collect::<Result<Vec<_>, _>>()?;
            self.assign_rows(&mut state, owned)?;
        }
        Ok(rows)
    }
}

#[cfg(test)]
pub(super) use store::StoreSource;

#[cfg(test)]
mod store {
    use super::super::access::{Error as AccessError, InvocationPermit, ScriptStoreAccess};
    use super::*;
    use crate::persistent_store::PersistentStore;
    use std::rc::Rc;

    fn failure(error: AccessError) -> String { format!("script access: {error:?}") }

    /// The store path: reads and writes through a `ScriptStoreAccess` scope, one invocation permit at a time.
    pub(in super::super) struct StoreSource {
        access: Rc<ScriptStoreAccess>,
        store: Rc<RefCell<PersistentStore>>,
        permit: RefCell<Option<InvocationPermit>>,
        budget: RefCell<Budget>,
        configured: Cell<bool>,
        policy: BindingPolicy,
        locals: Vec<(Text, Assigned)>,
        _locals_charge: Option<Charge>,
        processor: Option<PersonaProcessor>,
        processor_version: RefCell<Option<super::super::access::ReadResult<super::super::access::PersonaVersion>>>,
    }

    impl StoreSource {
        fn budget(&self) -> Budget { self.budget.borrow().clone() }
        pub(in super::super) fn new(access: Rc<ScriptStoreAccess>, store: Rc<RefCell<PersistentStore>>, budget: Budget) -> Self {
            Self { access, store, permit: RefCell::new(None), budget: RefCell::new(budget), configured: Cell::new(false), policy: BindingPolicy::AccessScope,
                locals: Vec::new(), _locals_charge: None, processor: None, processor_version: RefCell::new(None) }
        }

        pub(in super::super) fn with_processor(mut self, processor: PersonaProcessor) -> Result<Self, String> {
            let version = {
                let store = self.store.try_borrow().map_err(|_| "Lua store is busy".to_owned())?;
                self.access.capture_persona_version(&store, &self.budget()).map_err(failure)?
            };
            *self.processor_version.borrow_mut() = Some(version);
            self.processor = Some(processor);
            Ok(self)
        }

        pub(in super::super) fn with_binding_policy(mut self, policy: BindingPolicy) -> Self { self.policy = policy; self }

        pub(in super::super) fn with_locals(mut self, locals: &[(Text, Value)]) -> Result<Self, String> {
            let mut values = Vec::new();
            let limits = crate::native_script::lua_edit::LIMITS.values;
            let bytes = locals.len().saturating_mul(4 * std::mem::size_of::<(Text, Assigned)>());
            self._locals_charge = Some(self.budget().reserve_owned(bytes).map_err(ir_error)?);
            for (name, value) in locals {
                values.push((name.copy(&self.budget()).map_err(ir_error)?, assigned_from_ir(value, limits, &self.budget())?));
            }
            self.locals = values;
            Ok(self)
        }

        pub(in super::super) fn open(&self, already_aborted: bool) -> Result<(), AccessError> {
            let permit = self.access.begin_invocation(already_aborted)?;
            if let Err(error) = self.access.rebind_raw_budget(&permit, &self.budget()) {
                let _ = self.access.end_invocation(&permit); return Err(error);
            }
            if !self.configured.get() {
                let result = self.access.configure_raw_variables(&permit, &self.budget(), self.policy, &self.locals);
                match result {
                    Ok(Ok(())) => self.configured.set(true),
                    Ok(Err(_)) => { let _ = self.access.end_invocation(&permit); return Err(AccessError::Limit("raw-variable-preparation")); }
                    Err(error) => { let _ = self.access.end_invocation(&permit); return Err(error); }
                }
            }
            *self.permit.borrow_mut() = Some(permit);
            Ok(())
        }

        /// Ends the invocation; whether its owner aborted it.
        pub(in super::super) fn close(&self) -> Result<bool, AccessError> {
            match self.permit.borrow_mut().take() { Some(permit) => self.access.end_invocation(&permit), None => Ok(false) }
        }

        pub(in super::super) fn abort(&self) -> Result<(), AccessError> {
            match self.permit.borrow().as_ref() { Some(permit) => self.access.abort_invocation(permit), None => Ok(()) }
        }

        fn with<T>(&self, run: impl FnOnce(&ScriptStoreAccess, &PersistentStore, &InvocationPermit) -> Result<T, AccessError>) -> Result<T, String> {
            let permit = self.permit.borrow();
            let permit = permit.as_ref().ok_or_else(|| "Lua invocation ended".to_owned())?;
            let store = self.store.try_borrow().map_err(|_| "Lua store is busy".to_owned())?;
            run(&self.access, &store, permit).map_err(failure)
        }
    }

    struct StoreRecords<'a, 'b> { read: &'a super::super::access::RecordRead<'b>, budget: &'a Budget }

    impl RecordValues for StoreRecords<'_, '_> {
        fn field(&self, record: &str, field: &str) -> Result<Option<Value>, String> {
            self.read.field(record, field, |value| value.map(|value| ir_value(value, self.budget)).transpose()).map_err(failure)?
        }
    }

    impl Conversation for StoreSource {
            fn bind_variable_budget(&self, budget: &Budget) -> Result<(), String> {
            *self.budget.borrow_mut() = budget.clone();
            Ok(())
        }
        fn begin(&self) -> Result<(), String> { self.open(false).map_err(failure) }

        fn end(&self) -> Result<(), String> { self.close().map(|_| ()).map_err(failure) }

        fn variable(&self, key: &str) -> Result<Option<Scalar>, String> {
            let limits = crate::native_script::lua_edit::LIMITS.values;
            let value = self.variable_input(key, limits)?;
            let value = assigned_from_ir_input(value, limits, &self.budget())?;
            Ok(given(&value.value(&self.budget()).map_err(ir_error)?))
        }

        fn set_variable(&self, key: &str, value: &Assigned) -> Result<bool, String> {
            self.set_raw_variable(super::super::lua_variables::string_key(key, &self.budget())?, value.clone(), &mut |_| Ok(()))
        }

        fn variable_input(&self, key: &str, limits: ValueLimits) -> Result<VariableValue, String> {
            self.raw_variable_input(&super::super::lua_variables::string_key(key, &self.budget())?, limits)
        }

        fn raw_variable_input(&self, key: &VariableValue, limits: ValueLimits) -> Result<VariableValue, String> {
            self.with(|access, store, permit| access.raw_variable_input(store, permit, key, limits))?
        }

        fn set_raw_variable(&self, key: VariableValue, value: Assigned,
            prepare: &mut dyn FnMut(&RawOperation) -> Result<(), String>) -> Result<bool, String> {
            self.with(|access, store, permit| access.set_raw_variable(store, permit, key, value, prepare))?
        }

        fn open_variable_scope(&self, kind: ScopeKind) -> Result<(), String> {
            self.with(|access, _, permit| access.open_raw_scope(permit, kind))
        }

        fn finish_variables(&self, finish: VariableFinish) -> Result<Vec<Effect>, String> {
            let id = self.access.next_segment().map_err(failure)?;
            let mut store = self.store.try_borrow_mut().map_err(|_| "Lua store is busy".to_owned())?;
            let outcome = self.access.commit_raw(&mut store, &id, finish).map_err(failure)?;
            if let Some(error) = outcome.error { return Err(failure(error)); }
            match outcome.status {
                super::super::access::SegmentStatus::Committed(_) | super::super::access::SegmentStatus::NoChange => Ok(Vec::new()),
                status => Err(format!("script access settlement: {status:?}")),
            }
        }

        fn record_field(&self, record: &str, field: &str) -> Result<Option<Json>, String> {
            self.with(|access, store, permit| access.read_record_field(store, permit, record, field)).map(|value| value.value().clone())
        }

        fn read_records(&self, budget: &Budget, read: &mut dyn FnMut(&dyn RecordValues) -> Result<(), String>) -> Result<(), String> {
            self.with(|access, store, permit| access.with_record_view(store, permit, |records| read(&StoreRecords { read: records, budget })))?
        }

        fn message_value(&self, index: f64, field: &str, budget: &Budget) -> Result<Option<Value>, String> {
            self.with(|access, store, permit| access.with_message_field(store, permit, index, field,
                |value| value.map(|value| message_ir_value(value, budget)).transpose()))?
        }

        fn refresh_persona_history(&self, processor: &PersonaProcessor, budget: &Budget) -> Result<(), String> {
            let update = {
                let previous = self.processor_version.borrow();
                let previous = previous.as_ref().ok_or("lua-persona-version")?;
                self.with(|access, store, permit| access.read_persona_history(store, permit, budget, previous.value()))??
            };
            let Some((version, messages)) = update else { return Ok(()); };
            processor.borrow_mut().apply(&Effect::Message(MessageEdit::Replace { messages }), budget)
                .map_err(|error| format!("lua-persona: {error:?}"))?;
            *self.processor_version.borrow_mut() = Some(version);
            Ok(())
        }

        fn has_processor(&self) -> bool { self.processor.is_some() }

        fn expand_cbs(&self, input: &Text, budget: &Budget) -> Result<Text, String> {
            process_cbs(self, self.processor.as_ref(), input, budget, |key, limits| self.raw_variable_input(key, limits))
        }

        fn persona_description(&self, budget: &Budget) -> Result<Option<Value>, String> {
            process_persona(self, budget)
        }

        fn cut(&self, start: f64, end: Option<f64>) -> Result<(), String> {
            self.with(|access, store, permit| access.cut_messages(store, permit, start, end))
        }

        fn length(&self) -> Result<i64, String> { self.with(|access, store, permit| access.history_length(store, permit)) }

        fn message_field(&self, index: f64, field: &str) -> Result<Option<Json>, String> {
            let message = self.with(|access, store, permit| access.read_message(store, permit, index))?;
            Ok(message.value().as_ref().and_then(|row| row.get(field)).cloned())
        }

        fn history(&self, selection: HistorySelection, output: HistoryOutput<'_>) -> Result<Option<HistoryText>, String> {
            let rows = self.with(|access, store, permit| access.read_history(store, permit, selection))?;
            output.project(&rows).map_err(failure)
        }

        fn set_message(&self, index: f64, field: &'static str, value: String) -> Result<(), String> {
            self.with(|access, store, permit| match field {
                "data" => access.set_message_data(store, permit, index, value),
                _ => access.set_message_role(store, permit, index, &value),
            })
        }

        fn remove(&self, index: f64) -> Result<(), String> { self.with(|access, store, permit| access.remove_message(store, permit, index)) }

        fn insert(&self, index: f64, message: Json) -> Result<(), String> {
            self.with(|access, store, permit| access.insert_message(store, permit, index, message))
        }

        fn append(&self, message: Json) -> Result<(), String> {
            self.with(|access, store, permit| access.append_message(store, permit, message))
        }

        fn replace_prepared(&self, messages: Vec<FullMessage>, prepare: &mut dyn FnMut(&[Json]) -> Result<(), String>) -> Result<Vec<Json>, String> {
            let mut failure = None;
            let result = self.with(|access, store, permit| access.replace_messages_prepared(store, permit, messages, &mut |rows| {
                prepare(rows).map_err(|error| { failure = Some(error); AccessError::Limit("lua-edits") })
            }));
            match failure { Some(error) => Err(error), None => result }
        }
    }
}
