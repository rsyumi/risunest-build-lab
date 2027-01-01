use std::{env, fs, path::PathBuf};

/// Compiles the translated guest of `LUA_WALL_GUEST` (the output folder of build-guest.sh) with the runtime beside it.
fn main() {
    println!("cargo:rerun-if-env-changed=LUA_WALL_GUEST");
    println!("cargo:rerun-if-changed=c/shim.c");
    let guest = PathBuf::from(env::var_os("LUA_WALL_GUEST").expect("LUA_WALL_GUEST names the output of build-guest.sh"));
    println!("cargo:rerun-if-changed={}", guest.display());
    let mut build = cc::Build::new();
    for entry in fs::read_dir(&guest).expect("guest folder") {
        let path = entry.expect("entry").path();
        if path.extension().is_some_and(|kind| kind == "c") { build.file(path); }
    }
    let runtime = guest.join("runtime");
    for name in ["wasm-rt-impl.c", "wasm-rt-mem-impl.c", "wasm-rt-exceptions-impl.c"] { build.file(runtime.join(name)); }
    build.file("c/shim.c").include(&guest).include(&runtime).warnings(false).std("c11");
    build.define("WASM_RT_USE_MMAP", "1").define("WASM_RT_MAX_CALL_STACK_DEPTH", "6000");
    if env::var_os("CARGO_FEATURE_GUARD").is_some() {
        build.define("WASM_RT_MEMCHECK_GUARD_PAGES", "1");
    } else {
        build.define("WASM_RT_MEMCHECK_BOUNDS_CHECK", "1").define("WASM_RT_STACK_DEPTH_COUNT", "1");
    }
    for flag in ["-fno-optimize-sibling-calls", "-frounding-math", "-fsignaling-nans"] { build.flag_if_supported(flag); }
    build.opt_level(env::var("LUA_WALL_OPT").ok().and_then(|level| level.parse().ok()).unwrap_or(2));
    build.compile("lua_wall_guest");
}
