//! `new URL(url).href` for the `http` and `https` URLs a service sends to, and the URLs `new URL`, `new Request` or
//! `fetch` throw for. Valid forms whose serialization depends on more of the WHATWG algorithm than this models (a
//! special scheme without `//`, IPv6 hosts, numeric hosts other than canonical dotted-decimal IPv4, non-ASCII hosts,
//! dot segments, empty user info, schemes `fetch` reads itself) are [`Unmodeled`].

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Unmodeled;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Href {
    Valid(String),
    /// `new URL(url)` throws.
    Invalid,
    /// `new Request(url)` throws: the URL includes credentials.
    Credentials,
    /// `fetch` throws: the scheme is not one it fetches.
    Scheme,
}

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

/// `source` is the URL as a JS string converts to one: an isolated surrogate already replaced by U+FFFD.
pub(crate) fn href(source: &str) -> Result<Href, Unmodeled> {
    let cleaned: String = source.trim_matches(|c: char| c <= ' ').chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
    let Some(colon) = cleaned.find(':') else { return Ok(Href::Invalid) };
    let scheme = cleaned[..colon].to_ascii_lowercase();
    let valid_scheme = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'));
    // Without a base, a URL needs a scheme.
    if !valid_scheme { return Ok(Href::Invalid); }
    let rest = &cleaned[colon + 1..];
    let default_port = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        // `fetch` reads these itself, and the other special schemes parse a host.
        "data" | "blob" | "about" | "file" | "ftp" | "ws" | "wss" => return Err(Unmodeled),
        // Any other scheme parses as an opaque path, which `fetch` refuses.
        _ if !rest.starts_with("//") => return Ok(Href::Scheme),
        _ => return Err(Unmodeled),
    };
    let Some(rest) = rest.strip_prefix("//").filter(|rest| !rest.starts_with(['/', '\\'])) else { return Err(Unmodeled) };
    let authority_end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    let (credentials, authority) = match authority.rsplit_once('@') {
        Some((user_info, host_port)) => {
            if user_info.chars().all(|c| c == ':') { return Err(Unmodeled); }
            (true, host_port)
        }
        None => (false, authority),
    };
    if authority.starts_with('[') { return Err(Unmodeled); }
    let (host, port) = match authority.rsplit_once(':') { Some((host, port)) => (host, Some(port)), None => (authority, None) };
    if host.is_empty() { return Ok(Href::Invalid); }
    if !host.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')) { return Err(Unmodeled); }
    if ends_in_number(host) && !canonical_ipv4(host) { return Err(Unmodeled); }
    let host = host.to_ascii_lowercase();
    let port = match port {
        None | Some("") => None,
        Some(digits) => {
            if !digits.bytes().all(|byte| byte.is_ascii_digit()) { return Ok(Href::Invalid); }
            let significant = digits.trim_start_matches('0');
            if significant.len() > 5 { return Ok(Href::Invalid); }
            let value: u32 = if significant.is_empty() { 0 } else { significant.parse().map_err(|_| Unmodeled)? };
            if value > 65535 { return Ok(Href::Invalid); }
            (value != default_port).then_some(value)
        }
    };
    let (before_fragment, fragment) = match tail.split_once('#') { Some((head, fragment)) => (head, Some(fragment)), None => (tail, None) };
    let (path, query) = match before_fragment.split_once('?') { Some((path, query)) => (path, Some(query)), None => (before_fragment, None) };
    let path = path.replace('\\', "/");
    if path.split('/').any(is_dot_segment) { return Err(Unmodeled); }
    if credentials { return Ok(Href::Credentials); }
    let mut output = format!("{scheme}://{host}");
    if let Some(port) = port { output.push_str(&format!(":{port}")); }
    if path.is_empty() { output.push('/'); } else {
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
    Ok(Href::Valid(output))
}

#[cfg(test)]
mod tests {
    use super::{href, Href, Unmodeled};

    fn valid(source: &str) -> String {
        match href(source) { Ok(Href::Valid(url)) => url, other => panic!("{source}: {other:?}") }
    }

    #[test]
    fn canonical_ipv4_hosts_pass_through() {
        for (source, expected) in [
            ("http://127.0.0.1:8080/v1/chat/completions", "http://127.0.0.1:8080/v1/chat/completions"),
            ("https://10.0.0.1:443/v1", "https://10.0.0.1/v1"),
            ("http://0.0.0.0", "http://0.0.0.0/"),
            ("HTTP://255.255.255.255:00080/a", "http://255.255.255.255/a"),
            ("http://192.168.1.20:08080/x", "http://192.168.1.20:8080/x"),
        ] {
            assert_eq!(valid(source), expected, "{source}");
        }
    }

    #[test]
    fn other_numeric_hosts_are_unmodeled() {
        for source in [
            "http://1.2.3/", "http://010.0.0.1/", "http://127.0.0.1./", "http://1.2.3.4.5/", "http://256.0.0.1/", "http://0x7f.0.0.1/",
            "http://127.1/", "http://a.0x1/", "http://a.0X/", "http://a.1/", "http://1.2.3.04/",
        ] {
            assert_eq!(href(source), Err(Unmodeled), "{source}");
        }
        // A label that only looks hexadecimal is a domain label.
        assert_eq!(valid("http://a.0xg/"), "http://a.0xg/");
    }

    #[test]
    fn ports_new_url_rejects_are_invalid() {
        assert_eq!(href("http://host.example:65536/"), Ok(Href::Invalid));
        assert_eq!(href("http://host.example:99999999999/"), Ok(Href::Invalid));
        assert_eq!(valid("http://host.example:000/"), "http://host.example:0/");
        assert_eq!(valid("http://host.example:0000065535/"), "http://host.example:65535/");
    }
}
