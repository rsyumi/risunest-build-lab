use std::{env, fs, path::PathBuf};

/// Compiles the translated guest of `LUA_WALL_GUEST` (the output folder of build-guest.sh) with the runtime beside it.
fn main() {
    println!("cargo:rerun-if-env-changed=LUA_WALL_GUEST");
    println!("cargo:rerun-if-changed=c");
    let guest = PathBuf::from(env::var_os("LUA_WALL_GUEST").expect("LUA_WALL_GUEST names the output of build-guest.sh"));
    println!("cargo:rerun-if-changed={}", guest.display());
    let mut build = cc::Build::new();
    println!("cargo:rerun-if-env-changed=LUA_WALL_CC");
    println!("cargo:rerun-if-env-changed=LUA_WALL_OPT");
    if let Some(compiler) = env::var_os("LUA_WALL_CC") { build.compiler(compiler); }
    for entry in fs::read_dir(&guest).expect("guest folder") {
        let path = entry.expect("entry").path();
        if path.extension().is_some_and(|kind| kind == "c") { build.file(path); }
    }
    let runtime = guest.join("runtime");
    for name in ["wasm-rt-impl.c", "wasm-rt-exceptions-impl.c"] { build.file(runtime.join(name)); }
    if env::var_os("CARGO_FEATURE_MOVING").is_some() { build.file("c/memory.c"); } else { build.file(runtime.join("wasm-rt-mem-impl.c")); }
    build.file("c/shim.c").include("c").include(&guest).include(&runtime).warnings(false);
    // Thread-local storage needs it on Apple systems. MSVC would want more for it.
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") { build.std("gnu11"); }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") { println!("cargo:rustc-link-lib=psapi"); }
    build.define("WASM_RT_USE_MMAP", if env::var_os("CARGO_FEATURE_MOVING").is_some() { "0" } else { "1" }).define("WASM_RT_NONCONFORMING_UNCHECKED_STACK_EXHAUSTION", "1");
    if env::var_os("CARGO_FEATURE_GUARD").is_some() {
        build.define("WASM_RT_MEMCHECK_GUARD_PAGES", "1");
    } else {
        build.define("WASM_RT_MEMCHECK_BOUNDS_CHECK", "1");
    }
    build.define("WALL_LOOP_CHECK", if env::var_os("CARGO_FEATURE_LOOPS").is_some() { "1" } else { "0" });
    println!("cargo:rerun-if-env-changed=LUA_WALL_PLAIN");
    println!("cargo:rerun-if-env-changed=LUA_WALL_FLAGS");
    if env::var_os("LUA_WALL_PLAIN").is_none() { for flag in ["-fno-optimize-sibling-calls", "-frounding-math", "-fsignaling-nans"] { build.flag_if_supported(flag); } }
    for flag in env::var("LUA_WALL_FLAGS").unwrap_or_default().split_whitespace() { build.flag(flag); }
    build.opt_level(env::var("LUA_WALL_OPT").ok().and_then(|level| level.parse().ok()).unwrap_or(2));
    build.compile("lua_wall_guest");
}
