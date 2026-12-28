//! The URL API of the WHATWG URL Standard as the app's JavaScript uses it: `new URL(input)` and `new URL(input, base)`,
//! the getters, the `pathname` and `search` setters, `searchParams`, the `application/x-www-form-urlencoded` codec and
//! `encodeURIComponent`. Parsing is the `url` crate's, which the app's HTTP transports also parse with, with fixups
//! where the engines the app runs in agree against it.
//!
//! Input is the USV string of the JavaScript text: the caller replaces each isolated surrogate with U+FFFD first, as
//! the conversion to `USVString` does.

use risunest_ir::{Budget, Charge, Error};
use url::Position;

/// `new URL` throws a `TypeError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Invalid;

/// What the app's HTTP plugin does with the URL of a request `new Request` accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchTarget {
    /// `http:` or `https:`: a network request.
    Http,
    /// `data:`: the plugin answers with the decoded body.
    Data,
    /// Any other scheme: the plugin refuses it and the call throws.
    Refused,
}

/// Owned bytes reserved per byte of a URL being parsed or changed, plus a fixed amount per operation. A serialization
/// holds at most three bytes per input byte (percent-encoding); the parser's own buffers (host decoding, IDNA) are opaque.
const RESERVED_PER_BYTE: usize = 8;
const RESERVED_PER_OPERATION: usize = 1024;

fn reserve(budget: &Budget, bytes: usize) -> Result<Charge, Error> {
    let reserved = bytes.checked_mul(RESERVED_PER_BYTE).and_then(|total| total.checked_add(RESERVED_PER_OPERATION))
        .ok_or(Error::Limit("owned-bytes"))?;
    let charge = budget.reserve_owned(reserved)?;
    budget.work(bytes)?;
    Ok(charge)
}

#[derive(Debug)]
struct Held {
    budget: Budget,
    charge: Charge,
}

/// A parsed URL. One made by [`Url::parse_in`] holds a reservation on its budget until it is dropped, and each change
/// reserves again for the grown URL.
#[derive(Debug)]
pub struct Url {
    inner: url::Url,
    held: Option<Held>,
}

impl Url {
    /// `new URL(input)`.
    pub fn parse(input: &str) -> Result<Self, Invalid> { Self::new(url::Url::parse(input), None) }

    /// `new URL(input, base)` with a base that parsed.
    pub fn parse_with_base(input: &str, base: &Url) -> Result<Self, Invalid> { Self::new(base.inner.join(input), None) }

    /// [`Url::parse`] or [`Url::parse_with_base`] for a URL of any size, such as one a server supplied: the work for its
    /// length is charged and owned bytes are reserved before it is parsed.
    pub fn parse_in(input: &str, base: Option<&Url>, budget: &Budget) -> Result<Result<Self, Invalid>, Error> {
        let charge = reserve(budget, input.len().saturating_add(base.map_or(0, |base| base.href().len())))?;
        let parsed = match base { Some(base) => base.inner.join(input), None => url::Url::parse(input) };
        Ok(Self::new(parsed, Some(Held { budget: budget.clone(), charge })))
    }

    fn new(parsed: Result<url::Url, url::ParseError>, held: Option<Held>) -> Result<Self, Invalid> {
        let mut inner = parsed.map_err(|_| Invalid)?;
        fixup(&mut inner);
        Ok(Self { inner, held })
    }

    pub fn href(&self) -> &str { self.inner.as_str() }
    /// The ASCII serialization, `null` for an opaque origin.
    pub fn origin(&self) -> String {
        // The `url` crate gives a blob URL whose path is another blob URL the origin of the innermost URL; the
        // engines give an opaque origin.
        if self.inner.scheme() == "blob" && url::Url::parse(self.inner.path()).is_ok_and(|inner| inner.scheme() == "blob") {
            return "null".to_owned();
        }
        url::quirks::origin(&self.inner)
    }
    /// The scheme without its `:`.
    pub fn scheme(&self) -> &str { self.inner.scheme() }
    pub fn username(&self) -> &str { self.inner.username() }
    pub fn password(&self) -> &str { url::quirks::password(&self.inner) }
    /// `new Request(url)` throws for a URL with credentials.
    pub fn has_credentials(&self) -> bool { !self.username().is_empty() || !self.password().is_empty() }
    pub fn host(&self) -> &str { url::quirks::host(&self.inner) }
    pub fn hostname(&self) -> &str { url::quirks::hostname(&self.inner) }
    /// Empty for the scheme's default port and for no port.
    pub fn port(&self) -> &str { url::quirks::port(&self.inner) }
    pub fn pathname(&self) -> &str { url::quirks::pathname(&self.inner) }
    /// `?` and the query, or empty for an empty or absent query.
    pub fn search(&self) -> &str { url::quirks::search(&self.inner) }
    /// `#` and the fragment, or empty for an empty or absent fragment.
    pub fn hash(&self) -> &str { url::quirks::hash(&self.inner) }

    pub fn fetch_target(&self) -> FetchTarget {
        match self.scheme() {
            "http" | "https" => FetchTarget::Http,
            "data" => FetchTarget::Data,
            _ => FetchTarget::Refused,
        }
    }

    /// `url.pathname = value`, which leaves an opaque path alone.
    pub fn set_pathname(&mut self, value: &str) -> Result<(), Error> {
        self.change(value.len(), |url| url::quirks::set_pathname(url, value))
    }

    /// `url.search = value`.
    pub fn set_search(&mut self, value: &str) -> Result<(), Error> {
        self.change(value.len(), |url| url::quirks::set_search(url, value))
    }

    /// `url.searchParams`, read from the current query.
    pub fn search_params(&self) -> SearchParams { SearchParams { pairs: form_parse(self.inner.query().unwrap_or("")) } }

    /// The update steps a change through `url.searchParams` runs: the query becomes the serialized list, or none when
    /// the list serializes to nothing.
    pub fn set_search_params(&mut self, params: &SearchParams) -> Result<(), Error> {
        let serialized = params.serialize();
        self.change(serialized.len(), |url| url.set_query((!serialized.is_empty()).then_some(serialized.as_str())))
    }

    fn change(&mut self, added: usize, apply: impl FnOnce(&mut url::Url)) -> Result<(), Error> {
        if let Some(held) = &mut self.held {
            // The new reservation is made before the old one is released.
            held.charge = reserve(&held.budget, self.inner.as_str().len().saturating_add(added))?;
        }
        apply(&mut self.inner);
        fixup(&mut self.inner);
        Ok(())
    }
}

/// Where the engines the app runs in agree against the `url` crate, the URL they produce. Runs after every parse and
/// every change.
fn fixup(url: &mut url::Url) {
    // A URL with no authority and a path that starts with an empty segment serializes with `/.` before the path, which
    // the `url` crate's path setter neither adds nor removes: `sc:/a` with the pathname `//b` would serialize as
    // `sc://b`. An empty host (`sc://`) is an authority.
    if !url.cannot_be_a_base() && !url[..Position::BeforePath][url.scheme().len() + 1..].starts_with("//") {
        let separator = if url.path().starts_with("//") { "/." } else { "" };
        let serialized = format!("{}:{separator}{}", url.scheme(), &url[Position::BeforePath..]);
        if serialized != url.as_str() {
            if let Ok(reparsed) = url::Url::parse(&serialized) {
                *url = reparsed;
            }
        }
    }
    // The path percent-encode set has `^`, which the `url` crate leaves raw in a path that is not opaque. The
    // serialization with the path re-encoded parses to the same URL otherwise.
    if !url.cannot_be_a_base() && url.path().contains('^') {
        let encoded = format!("{}{}{}", &url[..Position::BeforePath], url.path().replace('^', "%5E"), &url[Position::AfterPath..]);
        if let Ok(reparsed) = url::Url::parse(&encoded) {
            *url = reparsed;
        }
    }
}

/// A `URLSearchParams` list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchParams {
    pairs: Vec<(String, String)>,
}

impl SearchParams {
    /// `new URLSearchParams(init)` for a string, whose leading `?` is dropped.
    pub fn parse(init: &str) -> Self { Self { pairs: form_parse(init.strip_prefix('?').unwrap_or(init)) } }

    /// `new URLSearchParams(pairs)`.
    pub fn from_pairs<N: Into<String>, V: Into<String>>(pairs: impl IntoIterator<Item = (N, V)>) -> Self {
        Self { pairs: pairs.into_iter().map(|(name, value)| (name.into(), value.into())).collect() }
    }

    pub fn pairs(&self) -> &[(String, String)] { &self.pairs }
    pub fn has(&self, name: &str) -> bool { self.pairs.iter().any(|(candidate, _)| candidate == name) }
    pub fn get(&self, name: &str) -> Option<&str> { self.pairs.iter().find(|(candidate, _)| candidate == name).map(|(_, value)| value.as_str()) }
    pub fn append(&mut self, name: &str, value: &str) { self.pairs.push((name.to_owned(), value.to_owned())); }

    /// `set(name, value)`: the first pair named `name` takes the value and the others are removed, or the pair is
    /// appended.
    pub fn set(&mut self, name: &str, value: &str) {
        match self.pairs.iter().position(|(candidate, _)| candidate == name) {
            Some(first) => {
                value.clone_into(&mut self.pairs[first].1);
                let mut index = 0;
                self.pairs.retain(|(candidate, _)| {
                    index += 1;
                    index - 1 == first || candidate != name
                });
            }
            None => self.append(name, value),
        }
    }

    /// `toString()`.
    pub fn serialize(&self) -> String { form_serialize(self.pairs.iter().map(|(name, value)| (name.as_str(), value.as_str()))) }
}

/// The `application/x-www-form-urlencoded` parser: `+` is a space, percent-encoded bytes are decoded, and the bytes of
/// each name and value are read as UTF-8 with each invalid sequence replaced by U+FFFD. Empty sequences are skipped.
pub fn form_parse(input: &str) -> Vec<(String, String)> { url::form_urlencoded::parse(input.as_bytes()).into_owned().collect() }

/// The `application/x-www-form-urlencoded` serializer `URLSearchParams.toString()` uses.
pub fn form_serialize<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    url::form_urlencoded::Serializer::new(String::new()).extend_pairs(pairs).finish()
}

/// The byte serializer of one name or value: ASCII letters, digits and `*-._` stay, a space becomes `+` and every other
/// byte of the UTF-8 is percent-encoded.
pub fn form_encode(value: &str) -> String { url::form_urlencoded::byte_serialize(value.as_bytes()).collect() }

/// `encodeURIComponent` throws `URIError: URI malformed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MalformedUri;

/// `encodeURIComponent(value)` of a JavaScript string: ASCII letters, digits and ``-_.!~*'()`` stay, and every other
/// code point is percent-encoded as UTF-8. An isolated surrogate throws.
pub fn encode_uri_component(value: &[u16]) -> Result<String, MalformedUri> {
    let mut output = String::with_capacity(value.len());
    let mut buffer = [0u8; 4];
    for item in char::decode_utf16(value.iter().copied()) {
        let character = item.map_err(|_| MalformedUri)?;
        if character.is_ascii_alphanumeric() || "-_.!~*'()".contains(character) {
            output.push(character);
        } else {
            for byte in character.encode_utf8(&mut buffer).bytes() {
                output.push('%');
                output.push(char::from(b"0123456789ABCDEF"[usize::from(byte >> 4)]));
                output.push(char::from(b"0123456789ABCDEF"[usize::from(byte & 15)]));
            }
        }
    }
    Ok(output)
}
