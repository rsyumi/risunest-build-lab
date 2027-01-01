use std::io::Read;
use std::path::{Path, PathBuf};
use std::{env, fs};

/// Writes the files of the packed guest to `folder`. Its first line names them with their lengths.
fn unpack(packed: &str, folder: &Path) {
    let mut bytes = Vec::new();
    let file = fs::File::open(packed).unwrap_or_else(|error| panic!("{packed}: {error}"));
    brotli_decompressor::Decompressor::new(file, 1 << 16).read_to_end(&mut bytes).expect("packed guest");
    let line = bytes.iter().position(|byte| *byte == b'\n').expect("list of the packed guest");
    let (names, mut rest) = bytes.split_at(line + 1);
    let mut names = std::str::from_utf8(names).expect("names of the packed guest").split_whitespace();
    let _ = fs::remove_dir_all(folder);
    fs::create_dir_all(folder).unwrap();
    while let (Some(name), Some(length)) = (names.next(), names.next()) {
        let (file, next) = rest.split_at(length.parse().expect("length in the packed guest"));
        fs::write(folder.join(name), file).unwrap();
        rest = next;
    }
}

fn c_files(folder: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = fs::read_dir(folder).unwrap().map(|entry| entry.unwrap().path()).collect();
    files.retain(|path| path.extension().is_some_and(|extension| extension == "c"));
    files.sort();
    files
}

/// Microsoft's compiler makes plain computing in the guest about half as fast, so clang-cl is taken where it is installed.
fn clang_cl(target: &str) -> Option<PathBuf> {
    let runs = |path: &PathBuf| std::process::Command::new(path).arg("--version").output().is_ok_and(|output| output.status.success());
    let installed = env::var_os("ProgramFiles").map(|folder| Path::new(&folder).join(r"LLVM\bin\clang-cl.exe"));
    let studio = cc::windows_registry::find_tool(target, "clang-cl.exe").map(|tool| tool.path().to_owned());
    [Some("clang-cl".into()), installed, studio].into_iter().flatten().find(runs)
}

fn main() {
    for path in ["build.rs", "c", "guest/packed/guest.br"] {
        println!("cargo:rerun-if-changed={path}");
    }
    println!("cargo:rerun-if-env-changed=RISUNEST_LUA_BOX_REQUIRE_CLANG");
    let guest = Path::new(&env::var_os("OUT_DIR").unwrap()).join("guest");
    unpack("guest/packed/guest.br", &guest);

    let mut build = cc::Build::new();
    // The guest is always optimized: the tests of a debug build run it too.
    build.opt_level(2).debug(false).define("NDEBUG", None).warnings(false);
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        match clang_cl(&env::var("TARGET").unwrap()) {
            Some(path) => { build.compiler(path); }
            None if env::var_os("RISUNEST_LUA_BOX_REQUIRE_CLANG").is_some() => panic!("clang-cl was not found"),
            None => println!("cargo:warning=Lua cards run slower in this build. Install clang-cl (LLVM, or the C++ Clang tools of Visual Studio) for the usual speed."),
        }
    } else {
        // Thread-local storage needs it on Apple systems.
        build.std("gnu11");
    }
    // The translator asks for these, so that the arithmetic and the use of the stack stay those of WebAssembly.
    for flag in ["-fno-optimize-sibling-calls", "-frounding-math", "-fsignaling-nans"] {
        build.flag_if_supported(flag);
    }
    // One pass of GCC takes minutes for the largest functions and makes nothing faster that is optimized already.
    if build.get_compiler().is_like_gnu() {
        build.flag("-fno-tree-ccp");
    }
    // Memory moves when it grows, and the code reads its address again after that. Every access is checked, without guard pages.
    build.define("WASM_RT_USE_MMAP", "0").define("WASM_RT_MEMCHECK_BOUNDS_CHECK", "1");
    if env::var_os("CARGO_FEATURE_MOVING_MEMORY").is_some() {
        build.define("LUA_BOX_MOVING_MEMORY", None);
    }
    // c/generated.h looks at the depth of the stack.
    build.define("WASM_RT_NONCONFORMING_UNCHECKED_STACK_EXHAUSTION", "1");
    build.include("c").include(&guest).files(c_files(Path::new("c"))).files(c_files(&guest));
    build.compile("risunest_lua_box");
}
