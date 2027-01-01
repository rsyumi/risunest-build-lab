pub mod bench;
pub mod wall;

/// For a harness that is not Rust: runs the whole program and writes its lines to `path`.
///
/// # Safety
/// Both are C strings.
#[no_mangle]
pub unsafe extern "C" fn lua_wall_run(path: *const std::ffi::c_char, label: *const std::ffi::c_char) -> i32 {
    let (path, label) = (std::ffi::CStr::from_ptr(path).to_string_lossy(), std::ffi::CStr::from_ptr(label).to_string_lossy());
    match std::fs::File::create(&*path) { Ok(file) => bench::run(Box::new(file), &label, false), Err(_) => 2 }
}
