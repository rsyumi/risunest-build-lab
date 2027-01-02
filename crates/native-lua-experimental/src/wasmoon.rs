//! The main-thread Wasmoon engine profile: its injected globals, the JS string crossing and the listener and handler
//! entries.
use mlua::{ffi, Function, Lua, MultiValue, TerminalReason, Value};
use risunest_lua_engine::{js_string_bytes, js_string_units, GateArgument, HostValue, InteractionReply, ValueLimits, LIMIT_LABEL, SCRIPT_ERROR};
use std::{cell::RefCell, ffi::c_int, rc::Rc, sync::OnceLock, time::Instant};

const PRELUDE: &str = include_str!("wasmoon_prelude.lua");
const LABEL_BYTES: usize = 96;

// luaL_newmetatable gives the table its `__name`, as Wasmoon's type extensions do.
unsafe extern "C-unwind" fn make_metatable(state: *mut ffi::lua_State) -> c_int {
    let name = ffi::luaL_checklstring(state, 1, std::ptr::null_mut());
    ffi::luaL_newmetatable(state, name);
    ffi::lua_pushstring(state, c"protected metatable".as_ptr());
    ffi::lua_setfield(state, -2, c"__metatable".as_ptr());
    1
}

unsafe extern "C-unwind" fn new_userdata(state: *mut ffi::lua_State) -> c_int {
    let name = ffi::luaL_checklstring(state, 1, std::ptr::null_mut());
    ffi::lua_newuserdatauv(state, 0, 0);
    ffi::luaL_setmetatable(state, name);
    1
}

// `new_array(n)`: lua_createtable(n, 0), as Wasmoon pushes a JS array.
unsafe extern "C-unwind" fn new_array(state: *mut ffi::lua_State) -> c_int {
    let count = ffi::luaL_checkinteger(state, 1).clamp(0, c_int::MAX as ffi::lua_Integer);
    ffi::lua_createtable(state, count as c_int, 0);
    1
}

pub(super) struct Profile {
    pub listen: Function,
    pub handle: Function,
    /// Runs after a source, within its limits.
    pub end_source: Function,
    pub host_promise: Function,
    pub interaction: Function,
    /// `timer(due)`: a pending promise the prelude settles with `true` once its wait for `due` returned.
    pub timer: Function,
    pub null:mlua::AnyUserData,
}

/// Records the first decline and retires the VM, so a protected call cannot continue past it.
pub(super) fn decline_error(lua: &Lua, slot: &Rc<RefCell<Option<String>>>, label: &str) -> mlua::Error {
    let mut end = label.len().min(LABEL_BYTES);
    while !label.is_char_boundary(end) { end -= 1; }
    let label = &label[..end];
    let mut current = slot.borrow_mut();
    if current.is_none() { *current = Some(label.to_owned()); }
    drop(current);
    lua.retire_terminal(TerminalReason::Cancelled);
    mlua::Error::runtime(format!("unsupported: {label}"))
}

/// An allocation failure under the VM memory limit, as a Rust callback or a resume reports it.
pub(super) fn is_memory_error(error: &mlua::Error) -> bool {
    match error {
        mlua::Error::MemoryError(_) => true,
        mlua::Error::CallbackError { cause, .. } | mlua::Error::WithContext { cause, .. } | mlua::Error::BadArgument { cause, .. } =>
            is_memory_error(cause),
        _ => false,
    }
}

/// The text of the error a host function raised, without the mark that a host puts before a script's own mistake.
fn host_message(error: &mlua::Error) -> String {
    match error {
        mlua::Error::CallbackError { cause, .. } | mlua::Error::WithContext { cause, .. } => host_message(cause),
        mlua::Error::RuntimeError(text) => text.strip_prefix(SCRIPT_ERROR).unwrap_or(text).to_owned(),
        error => risunest_lua_engine::diagnostic(error),
    }
}

static CLOCK_START: OnceLock<Instant> = OnceLock::new();

/// `os.clock()`: the seconds since its first call in the process, as every engine of the page shares one Wasm module.
fn elapsed() -> f64 { CLOCK_START.get_or_init(Instant::now).elapsed().as_millis() as f64 / 1000.0 }

/// Lets `os.clock()` count from `at`, for a process that is not the only one with engines. The first start stays.
pub fn start_clock(at: Instant) { let _ = CLOCK_START.set(at); }

pub(super) fn install(lua: &Lua, slot: &Rc<RefCell<Option<String>>>, entry: &Rc<std::cell::Cell<usize>>,
    panicked: &Rc<std::cell::Cell<bool>>, modules: &[(&str, &str)], wait_until: Function, engine_ms: Function,
    read_date: Function) -> mlua::Result<Profile> {
    let decline_slot = slot.clone();
    let decline_panicked = panicked.clone();
    let decline = lua.create_function(move |lua, label: mlua::LuaString| -> mlua::Result<()> {
        super::guarded(lua, &decline_panicked, || Err(decline_error(lua, &decline_slot, &String::from_utf8_lossy(&label.as_bytes()))))
    })?;
    let entry = entry.clone();
    let entry_panicked = panicked.clone();
    let is_entry = lua.create_function(move |lua, ()| {
        super::guarded(lua, &entry_panicked, || Ok(lua.current_thread().to_pointer() as usize == entry.get()))
    })?;
    let (make, create, array, json) = unsafe {
        (lua.create_c_function(make_metatable)?, lua.create_c_function(new_userdata)?, lua.create_c_function(new_array)?,
            lua.create_c_function(ffi::lua_risu_json)?)
    };
    let prepare_json = json.call::<Function>(())?;
    // A Lua string after a trip through a JS string.
    let text_panicked = panicked.clone();
    let js_text = lua.create_function(move |lua, text: mlua::LuaString| {
        super::guarded(lua, &text_panicked, || lua.create_string(js_string_bytes(&js_string_units(&text.as_bytes()))))
    })?;
    // Whether an error value is an allocation failure, and the text of one a host function raised. Lua raises an
    // allocation failure as its preallocated message, a Rust callback as an error value.
    let error_panicked = panicked.clone();
    let host_error = lua.create_function(move |lua, value: Value| super::guarded(lua, &error_panicked, || Ok(match &value {
        Value::String(text) => (&*text.as_bytes() == b"not enough memory".as_slice(), None),
        Value::Error(error) if is_memory_error(error) => (true, None),
        Value::Error(error) => (false, Some(lua.create_string(host_message(error))?)),
        _ => (false, None),
    })))?;
    let clock = lua.create_function(|_, _: mlua::Variadic<Value>| Ok(elapsed()))?;
    let packed = lua.globals().get::<mlua::Table>("string")?.raw_get::<Value>("dump")? != Value::Nil;
    let traceback = lua.create_function(|lua, level: i64| lua.traceback(None, usize::try_from(level).unwrap_or(0)))?;
    let used_memory = lua.create_function(|lua, ()| Ok(lua.used_memory() as f64))?;
    let loaders = lua.create_table()?;
    for (name, source) in modules { loaders.raw_set(*name, lua.load(*source).set_name(format!("@{name}.lua")).into_function()?)?; }
    let (listen, handle, end_source, host_promise, timer, interaction) = lua.load(PRELUDE).set_name("wasmoon")
        .call::<(Function, Function, Function, Function, Function, Function)>((make, create, array, js_text, decline, is_entry, host_error, loaders, wait_until,
            engine_ms, read_date, clock, traceback, used_memory, packed, prepare_json))?;
    let null=lua.globals().raw_get::<mlua::AnyUserData>("null")?;
    Ok(Profile { listen, handle, end_source, host_promise, timer, interaction, null })
}

// Wasmoon reads an array of choices or search texts. Ignore table metamethods and reject sparse or keyed lists.
pub(super) fn interaction_list(table: &mlua::Table, mut convert: impl FnMut(&Value) -> mlua::Result<GateArgument>)
    -> mlua::Result<Option<Vec<GateArgument>>> {
    let length = table.raw_len();
    let mut items = Vec::with_capacity(length);
    items.resize_with(length, || GateArgument::Nil);
    let mut count = 0;
    for pair in table.pairs::<Value, Value>() {
        let (Value::Integer(index), value) = pair? else { return Ok(None); };
        if index < 1 || index > length as i64 { return Ok(None); }
        items[index as usize - 1] = convert(&value)?;
        count += 1;
    }
    Ok((count == length).then_some(items))
}

pub(super) fn interaction_reply(lua: &Lua, slot: &Rc<RefCell<Option<String>>>, limits: ValueLimits, reply: InteractionReply)
    -> mlua::Result<(Option<u32>, Value, Option<&'static str>)> {
    let limit = || decline_error(lua, slot, LIMIT_LABEL);
    let mut room = limits.utf8_bytes;
    if let InteractionReply::Value(id, value) = reply {
        let mut room = limits;
        return Ok((Some(id), host_value(lua, value, &mut room, &limit)?, None));
    }
    let mut text = |units: Vec<u16>| {
        let bytes = js_string_bytes(&units);
        room = room.checked_sub(bytes.len()).ok_or_else(limit)?;
        lua.create_string(bytes).map(Value::String)
    };
    Ok(match reply {
        InteractionReply::Text(id, value) => (Some(id), text(value)?, None),
        InteractionReply::Boolean(id, value) => (Some(id), Value::Boolean(value), None),
        InteractionReply::Integer(id, value) => (Some(id), Value::Integer(value), None),
        InteractionReply::List(id, items) => {
            if items.len() >= limits.nodes { return Err(limit()); }
            let table = lua.create_table_with_capacity(items.len(), 0)?;
            for (index, item) in items.into_iter().enumerate() {
                table.raw_set(index + 1, text(item)?)?;
            }
            (Some(id), Value::Table(table), None)
        }
        InteractionReply::Rejected(id, message) => (Some(id), text(message)?, Some("value")),
        InteractionReply::Error(id, message) => (Some(id), text(message)?, Some("error")),
        InteractionReply::Value(..) => unreachable!("a value has returned"),
        InteractionReply::Timer => (None, Value::Nil, None),
        InteractionReply::Cancelled => unreachable!("a cancelled wait retires the VM"),
    })
}

fn host_value(lua: &Lua, value: HostValue, room: &mut ValueLimits, limit: &impl Fn() -> mlua::Error) -> mlua::Result<Value> {
    room.nodes = room.nodes.checked_sub(1).ok_or_else(limit)?;
    Ok(match value {
        HostValue::Boolean(value) => Value::Boolean(value),
        HostValue::Text(units) => {
            let bytes = js_string_bytes(&units);
            room.utf8_bytes = room.utf8_bytes.checked_sub(bytes.len()).ok_or_else(limit)?;
            Value::String(lua.create_string(bytes)?)
        }
        HostValue::List(items) => {
            let table = lua.create_table()?;
            for (index, item) in items.into_iter().enumerate() {
                table.raw_set(index + 1, host_value(lua, item, room, limit)?)?;
            }
            Value::Table(table)
        }
        HostValue::Fields(fields) => {
            let table = lua.create_table()?;
            for (name, value) in fields { table.raw_set(&*name, host_value(lua, value, room, limit)?)?; }
            Value::Table(table)
        }
    })
}

pub(super) fn gate_arguments(arguments: &MultiValue) -> Vec<GateArgument> {
    arguments.iter().map(gate_argument).collect()
}

pub(super) fn gate_argument(value: &Value) -> GateArgument {
    match value {
        Value::Nil => GateArgument::Nil,
        Value::Boolean(value) => GateArgument::Boolean(*value),
        Value::Integer(value) => GateArgument::Number(*value as f64),
        Value::Number(value) => GateArgument::Number(*value),
        Value::String(text) => GateArgument::String(text.as_bytes().to_vec()),
        _ => GateArgument::Other,
    }
}
