//! `new URL(url).href` for the `http` and `https` URLs a buffered request is sent to (`globalFetch` passes
//! `new URL(url)` to `fetch`). Forms whose serialization depends on more of the WHATWG algorithm than this models
//! (credentials, IPv6 hosts, numeric hosts other than canonical dotted-decimal IPv4, non-ASCII hosts, dot segments, a
//! lone surrogate) are declined.

use super::BuildError;

const DECLINED: BuildError = BuildError::Unsupported("url-form");

fn encode(byte: u8, set: fn(u8) -> bool, output: &mut String) {
    if set(byte) { output.push_str(&format!("%{byte:02X}")); } else { output.push(byte as char); }
}

fn path_set(byte: u8) -> bool { byte <= 0x20 || byte >= 0x7f || matches!(byte, b'"' | b'<' | b'>' | b'`' | b'{' | b'}' | b'#' | b'?') }
fn query_set(byte: u8) -> bool { byte <= 0x20 || byte >= 0x7f || matches!(byte, b'"' | b'<' | b'>' | b'#' | b'\'') }
fn fragment_set(byte: u8) -> bool { byte <= 0x20 || byte >= 0x7f || matches!(byte, b'"' | b'<' | b'>' | b'`') }

/// A path segment that `new URL` would resolve away.
fn is_dot_segment(segment: &str) -> bool {
    let lower = segment.to_ascii_lowercase().replace("%2e", ".");
    lower == "." || lower == ".."
}

/// The WHATWG "ends in a number" check, which sends a host to the IPv4 parser: after one trailing empty label is
/// dropped, the last label is all decimal digits, or `0x` followed by hex digits.
fn ends_in_number(host: &str) -> bool {
    let mut labels: Vec<&str> = host.split('.').collect();
    if labels.last() == Some(&"") {
        if labels.len() == 1 { return false; }
        labels.pop();
    }
    let last = labels.last().copied().unwrap_or("");
    if !last.is_empty() && last.bytes().all(|byte| byte.is_ascii_digit()) { return true; }
    last.strip_prefix("0x").or_else(|| last.strip_prefix("0X")).is_some_and(|digits| digits.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// An IPv4 host the parser serializes unchanged: four decimal labels from 0 to 255 without a leading zero, and no
/// trailing dot. Shorter, octal, hex or out-of-range forms are rewritten or rejected by `new URL`.
fn canonical_ipv4(host: &str) -> bool {
    let labels: Vec<&str> = host.split('.').collect();
    labels.len() == 4 && labels.iter().all(|label| {
        (1..=3).contains(&label.len()) && label.bytes().all(|byte| byte.is_ascii_digit())
            && (label.len() == 1 || !label.starts_with('0')) && label.parse::<u16>().is_ok_and(|value| value <= 255)
    })
}

pub(crate) fn href(source: &str) -> Result<String, BuildError> {
    let cleaned: String = source.trim_matches(|c: char| c <= ' ').chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
    let (scheme, rest) = cleaned.split_once("://").ok_or(DECLINED)?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() { "http" => 80, "https" => 443, _ => return Err(DECLINED) };
    let authority_end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    if authority.contains('@') || authority.starts_with('[') { return Err(DECLINED); }
    let (host, port) = match authority.rsplit_once(':') { Some((host, port)) => (host, Some(port)), None => (authority, None) };
    if host.is_empty() || !host.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')) { return Err(DECLINED); }
    if ends_in_number(host) && !canonical_ipv4(host) { return Err(DECLINED); }
    let host = host.to_ascii_lowercase();
    let port = match port {
        None | Some("") => None,
        Some(digits) => {
            if !digits.bytes().all(|byte| byte.is_ascii_digit()) { return Err(DECLINED); }
            let significant = digits.trim_start_matches('0');
            if significant.len() > 5 { return Err(DECLINED); }
            let value: u32 = if significant.is_empty() { 0 } else { significant.parse().map_err(|_| DECLINED)? };
            if value > 65535 { return Err(DECLINED); }
            (value != default_port).then_some(value)
        }
    };
    let (before_fragment, fragment) = match tail.split_once('#') { Some((head, fragment)) => (head, Some(fragment)), None => (tail, None) };
    let (path, query) = match before_fragment.split_once('?') { Some((path, query)) => (path, Some(query)), None => (before_fragment, None) };
    let path = path.replace('\\', "/");
    let mut output = format!("{scheme}://{host}");
    if let Some(port) = port { output.push_str(&format!(":{port}")); }
    if path.is_empty() { output.push('/'); } else {
        if path.split('/').any(is_dot_segment) { return Err(DECLINED); }
        for byte in path.bytes() { encode(byte, path_set, &mut output); }
    }
    if let Some(query) = query {
        output.push('?');
        for byte in query.bytes() { encode(byte, query_set, &mut output); }
    }
    if let Some(fragment) = fragment {
        output.push('#');
        for byte in fragment.bytes() { encode(byte, fragment_set, &mut output); }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::href;
    use crate::common::BuildError;

    fn declined(source: &str) -> bool { matches!(href(source), Err(BuildError::Unsupported("url-form"))) }

    #[test]
    fn canonical_ipv4_hosts_pass_through() {
        for (source, expected) in [
            ("http://127.0.0.1:8080/v1/chat/completions", "http://127.0.0.1:8080/v1/chat/completions"),
            ("https://10.0.0.1:443/v1", "https://10.0.0.1/v1"),
            ("http://0.0.0.0", "http://0.0.0.0/"),
            ("HTTP://255.255.255.255:00080/a", "http://255.255.255.255/a"),
            ("http://192.168.1.20:08080/x", "http://192.168.1.20:8080/x"),
        ] {
            assert_eq!(href(source).unwrap(), expected, "{source}");
        }
    }

    #[test]
    fn other_numeric_hosts_decline() {
        for source in [
            "http://1.2.3/", "http://010.0.0.1/", "http://127.0.0.1./", "http://1.2.3.4.5/", "http://256.0.0.1/", "http://0x7f.0.0.1/",
            "http://127.1/", "http://a.0x1/", "http://a.0X/", "http://a.1/", "http://1.2.3.04/",
        ] {
            assert!(declined(source), "{source} must decline");
        }
        // A label that only looks hexadecimal is a domain label.
        assert_eq!(href("http://a.0xg/").unwrap(), "http://a.0xg/");
    }

    #[test]
    fn ports_new_url_rejects_decline() {
        assert!(declined("http://host.example:65536/"));
        assert!(declined("http://host.example:99999999999/"));
        assert_eq!(href("http://host.example:000/").unwrap(), "http://host.example:0/");
        assert_eq!(href("http://host.example:0000065535/").unwrap(), "http://host.example:65535/");
    }
}
