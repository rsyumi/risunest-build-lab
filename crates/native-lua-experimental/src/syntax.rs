//! Compiles a chunk as Wasmoon's `loadString` does on a thread of its own, and never calls it.
use mlua::{ffi, Lua, LuaOptions, StdLib};

/// What Lua's compiler says about a chunk it refuses, or `None` for a chunk it takes. The bytes are the message alone.
pub fn compile_message(chunk: &[u8]) -> mlua::Result<Option<Vec<u8>>> {
    let lua = Lua::new_with(StdLib::NONE, LuaOptions::default())?;
    let mut answer = Ok(None);
    // The new thread keeps the nesting limit counting from the chunk, and its load reports every error by status.
    unsafe {
        lua.exec_raw::<()>((), |state| {
            let thread = ffi::lua_newthread(state);
            // Wasmoon names a chunk by its own text, and Lua shows only the first line of such a name.
            let name = c"\n".as_ptr();
            if ffi::luaL_loadbufferx(thread, chunk.as_ptr().cast(), chunk.len(), name, c"t".as_ptr()) == ffi::LUA_OK { return; }
            let mut length = 0;
            let text = ffi::lua_tolstring(thread, -1, &mut length);
            answer = if text.is_null() { Err(mlua::Error::runtime("the Lua compiler left no message")) }
                else { Ok(Some(std::slice::from_raw_parts(text.cast::<u8>(), length).to_vec())) };
        })?;
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::compile_message;

    #[test]
    fn a_chunk_is_compiled_and_not_run() {
        assert_eq!(compile_message(b"\nwhile true do end").unwrap(), None);
        assert_eq!(compile_message(b"\nerror('ran')").unwrap(), None);
        assert_eq!(compile_message(b"\nx = = 1").unwrap().unwrap(), br#"[string "..."]:2: unexpected symbol near '='"#);
    }

    #[test]
    fn compiled_bytecode_is_refused() {
        let message = compile_message(b"\x1bLuaT\0\x19\x93\r\n\x1a\n").unwrap().unwrap();
        assert_eq!(message, b"attempt to load a binary chunk (mode is 't')");
    }
}
