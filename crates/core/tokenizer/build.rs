//! Lays out the tiktoken vocabularies that `src/tiktoken.rs` embeds.

#[allow(dead_code)]
#[path = "src/vocabulary.rs"]
mod vocabulary;

use std::{env, fs, path::Path};

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=src/vocabulary.rs");
    let out = env::var_os("OUT_DIR").expect("OUT_DIR");
    for (name, encoding, count) in [("cl100k_base", tiktoken_rs::cl100k_base(), 100_256), ("o200k_base", tiktoken_rs::o200k_base(), 199_998)] {
        let encoding = encoding.expect("a bundled encoding");
        let tokens: Vec<_> = (0..count).map(|rank| encoding.decode_bytes(&[rank]).expect("every rank is a token")).collect();
        fs::write(Path::new(&out).join(name), vocabulary::write(&tokens)).expect("OUT_DIR is writable");
    }
}
