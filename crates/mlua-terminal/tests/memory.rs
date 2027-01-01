use std::sync::Arc;

use mlua::state::{GcIncParams, GcMode};
use mlua::{Error, Function, Lua, MultiValue, Result, Table, UserData};

#[cfg(any(feature = "lua54", feature = "lua55"))]
use mlua::state::GcGenParams;

#[test]
fn test_memory_limit() -> Result<()> {
    let lua = Lua::new();

    let initial_memory = lua.used_memory();
    assert!(
        initial_memory > 0,
        "used_memory reporting is wrong, lua uses memory for stdlib"
    );

    let f = lua
        .load("local t = {}; for i = 1,10000 do t[i] = i end")
        .into_function()?;
    f.call::<()>(()).expect("should trigger no memory limit");

    if cfg!(feature = "luajit") && lua.set_memory_limit(0).is_err() {
        // seems this luajit version does not support memory limit
        return Ok(());
    }

    lua.set_memory_limit(initial_memory + 10000)?;
    match f.call::<()>(()) {
        Err(Error::MemoryError(_)) => {}
        something_else => panic!("did not trigger memory error: {:?}", something_else),
    };

    lua.set_memory_limit(0)?;
    f.call::<()>(()).expect("should trigger no memory limit");

    // Test memory limit during chunk loading
    lua.set_memory_limit(1024)?;
    match lua.load(format!("return '{}'", "x".repeat(4096))).into_function() {
        Err(Error::MemoryError(_)) => {}
        _ => panic!("did not trigger memory error"),
    };

    // Callback cleanup must not panic if the reference stack cannot grow under a memory limit.
    for nrefs in 0..64 {
        let lua = Lua::new();
        let f = lua.create_function(|lua, value: i32| {
            lua.set_memory_limit(1)?;
            Ok(value)
        })?;
        let _refs: Vec<_> = (0..nrefs).map(|_| lua.globals()).collect();
        assert_eq!(f.call::<i32>(42)?, 42);
        lua.set_memory_limit(0)?;
    }

    Ok(())
}

#[cfg(all(feature = "lua54", target_pointer_width = "64"))]
#[test]
fn test_memory_refused_by_the_system() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Account(AtomicUsize);
    impl mlua::MemoryBudget for Account {
        fn try_reserve(&self, bytes: usize) -> bool {
            self.0.fetch_add(bytes, Ordering::SeqCst);
            true
        }
        fn release(&self, bytes: usize) {
            self.0.fetch_sub(bytes, Ordering::SeqCst);
        }
    }

    let (lua, account) = (Lua::new(), Arc::new(Account::default()));
    lua.set_memory_limit(isize::MAX as usize)?;
    lua.attach_memory_budget(account.clone())?;
    let used = lua.used_memory();
    unsafe {
        lua.exec_raw::<()>((), |state| {
            let mut data = std::ptr::null_mut();
            let allocate = mlua::ffi::lua_getallocf(state, &mut data);
            // No address space has as much.
            let refused = 1_usize << 50;
            assert!(allocate(data, std::ptr::null_mut(), 0, refused).is_null());
            let block = allocate(data, std::ptr::null_mut(), 0, 16) as *mut u8;
            block.write_bytes(7, 16);
            assert!(allocate(data, block as _, 16, refused).is_null());
            assert_eq!(std::slice::from_raw_parts(block, 16), [7; 16]);
            allocate(data, block as _, 16, 0);
        })?;
    }
    assert_eq!(lua.used_memory(), used);
    assert_eq!(account.0.load(Ordering::SeqCst), used);
    Ok(())
}

#[test]
fn test_result_reference_exhaustion() -> Result<()> {
    let lua = Lua::new();
    if cfg!(feature = "luajit") && lua.set_memory_limit(0).is_err() {
        return Ok(());
    }
    let f: Function = lua
        .load("local t = {}; return function() return t, t end")
        .eval()?;
    f.call::<MultiValue>(())?; // Warm the call stack before limiting allocations.
    lua.gc_stop();
    lua.set_memory_limit(1)?;

    let mut refs = Vec::new();
    loop {
        match f.call::<Table>(()) {
            Ok(table) => refs.push(table),
            Err(Error::StackError) => break,
            Err(err) => return Err(err),
        }
    }

    // The first result can be retained, but the second must fail and release the first.
    drop(refs.pop().unwrap());
    assert!(matches!(f.call::<MultiValue>(()), Err(Error::StackError)));
    f.call::<Table>(())?;
    lua.set_memory_limit(0)?;
    assert_eq!(f.call::<MultiValue>(())?.len(), 2);
    Ok(())
}

#[test]
fn test_memory_limit_thread() -> Result<()> {
    let lua = Lua::new();

    let f = lua
        .load("local t = {}; for i = 1,10000 do t[i] = i end")
        .into_function()?;

    if cfg!(feature = "luajit") && lua.set_memory_limit(0).is_err() {
        // seems this luajit version does not support memory limit
        return Ok(());
    }

    let thread = lua.create_thread(f)?;
    lua.set_memory_limit(lua.used_memory() + 10000)?;
    match thread.resume::<()>(()) {
        Err(Error::MemoryError(_)) => {}
        something_else => panic!("did not trigger memory error: {:?}", something_else),
    };

    Ok(())
}

#[test]
fn test_gc_control() -> Result<()> {
    let lua = Lua::new();
    let globals = lua.globals();

    #[cfg(any(feature = "lua55", feature = "lua54"))]
    {
        assert!(matches!(
            lua.gc_set_mode(GcMode::Generational(GcGenParams::default())),
            GcMode::Incremental(_)
        ));
        assert!(matches!(
            lua.gc_set_mode(GcMode::Incremental(GcIncParams::default())),
            GcMode::Generational(_)
        ));
    }

    #[cfg(any(
        feature = "lua55",
        feature = "lua54",
        feature = "lua53",
        feature = "lua52",
        feature = "luau"
    ))]
    {
        assert!(lua.gc_is_running());
        lua.gc_stop();
        assert!(!lua.gc_is_running());
        lua.gc_restart();
        assert!(lua.gc_is_running());
    }

    assert!(matches!(
        lua.gc_set_mode(GcMode::Incremental({
            let p = GcIncParams::default().step_multiplier(100);
            #[cfg(not(feature = "luau"))]
            let p = p.pause(200);
            #[cfg(feature = "luau")]
            let p = p.goal(200);
            p
        })),
        GcMode::Incremental(_)
    ));

    struct MyUserdata(#[allow(unused)] Arc<()>);
    impl UserData for MyUserdata {}

    let rc = Arc::new(());
    globals.set("userdata", lua.create_userdata(MyUserdata(rc.clone()))?)?;
    globals.raw_remove("userdata")?;

    assert_eq!(Arc::strong_count(&rc), 2);
    lua.gc_collect()?;
    lua.gc_collect()?;
    assert_eq!(Arc::strong_count(&rc), 1);

    Ok(())
}

#[cfg(any(feature = "lua54", feature = "lua55"))]
#[test]
fn test_gc_set_mode_in_finalizer() -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};

    let lua = Lua::new();

    // While finalizers are running, the GC is internally stopped and `lua_gc` rejects all
    // options
    let switched = Arc::new(AtomicBool::new(false));
    let switched2 = switched.clone();
    let finalizer = lua.create_function(move |lua, ()| {
        let mode = lua.gc_set_mode(GcMode::Generational(GcGenParams::default()));
        switched2.store(matches!(mode, GcMode::Generational(_)), Ordering::Relaxed);
        Ok(())
    })?;
    lua.globals().set("finalizer", finalizer)?;
    lua.load("setmetatable({}, { __gc = finalizer })").exec()?;
    lua.globals().raw_remove("finalizer")?;

    lua.gc_collect()?;
    lua.gc_collect()?;
    assert!(
        switched.load(Ordering::Relaxed),
        "gc_set_mode did not complete in finalizer"
    );

    Ok(())
}

#[cfg(any(feature = "lua53", feature = "lua52"))]
#[test]
fn test_gc_error() {
    use mlua::Error;

    let lua = Lua::new();
    match lua
        .load(
            r#"
            val = nil
            table = {}
            setmetatable(table, {
                __gc = function()
                    error("gcwascalled")
                end
            })
            table = nil
            collectgarbage("collect")
    "#,
        )
        .exec()
    {
        Err(Error::GarbageCollectorError(_)) => {}
        Err(e) => panic!("__gc error did not result in correct error, instead: {}", e),
        Ok(()) => panic!("__gc error did not result in error"),
    }
}
