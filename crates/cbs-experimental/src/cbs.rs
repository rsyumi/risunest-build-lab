// CBS templates over captured records. `processor` is the interface, `host` holds the records, their edits and the
// template engine's reads of them.
#[cfg(test)]
mod fixtures;
mod host;
mod json;
mod local_time;
pub mod parser;
pub mod processor;

pub type Units = Vec<u16>;
pub fn units(s: &str) -> Units {
    s.encode_utf16().collect()
}
pub fn ws(c: u16) -> bool {
    matches!(c, 9..=13 | 32 | 160 | 5760 | 8192..=8202 | 8232 | 8233 | 8239 | 8287 | 12288 | 65279)
}
fn number_string(n: f64) -> Units {
    units(ryu_js::Buffer::new().format(n))
}
