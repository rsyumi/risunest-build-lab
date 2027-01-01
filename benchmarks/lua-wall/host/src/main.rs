fn main() {
    let mut arguments = std::env::args().skip(1);
    let label = arguments.next().unwrap_or_else(|| "local".into());
    let out: Box<dyn std::io::Write + Send> = match arguments.next() {
        Some(path) => Box::new({
            if let Some(folder) = std::path::Path::new(&path).parent() { let _ = std::fs::create_dir_all(folder); }
            std::fs::File::create(path).expect("result file")
        }),
        None => Box::new(std::io::stdout()),
    };
    std::process::exit(lua_wall_host::bench::run(out, &label, arguments.next().as_deref() == Some("brief")));
}
