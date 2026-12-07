//! `oauthLogin()`: the stored refresh token, then discovery, client registration and the authorization code flow.
//! The browser, the code prompt and the refresh token store are the owner's.

use super::client::{fetch, object, read_json, stringify, text_units, owned, url_form, Response};
use super::runtime::{Ctx, Delivery, State};
use super::{Action, RefreshRecord};
use crate::exchange::ServiceError;
use crate::js::{lossy, read, thrown, to_string, utf16, Fault, Js};
use crate::url::{href, Href};
use risunest_ir::provider::{HttpMethod, ResponseKind};
use risunest_ir::{Budget, Error, Value};

const REDIRECT: &str = "https://account.sionyw.com/oauthhelper";
const HELPER: &str = "https://account.sionyw.com/oauthhelper/api";
const FORM: &str = "application/x-www-form-urlencoded";
const JSON: &str = "application/json";
const REGISTRATION: &str = concat!(
    r#"{"client_name":"RS-MCP-CLIENT","redirect_uris":["https://account.sionyw.com/oauthhelper"],"response_types":["code"],"#,
    r#""grant_types":["authorization_code"],"token_endpoint_auth_method":"client_secret_basic"}"#,
);

fn protocol() -> Fault { ServiceError::Protocol("mcp-delivery").into() }

/// A URL `new URL` parsed, in the parts the client changes.
pub(super) struct UrlParts {
    pub(super) origin: String,
    path: String,
    query: Option<String>,
    fragment: Option<String>,
}

impl UrlParts {
    /// `new URL(String(value))`. A URL `new URL` accepts but the URL model does not cover ends the call that needs it
    /// ([`url_form`]).
    pub(super) fn parse(url: &[u16]) -> Result<Self, Fault> {
        match href(&lossy(url)) {
            Ok(Href::Valid(href)) => Ok(Self::split(&href)),
            Ok(Href::Invalid) => Err(thrown("TypeError: Invalid URL")),
            Ok(Href::Credentials | Href::Scheme) | Err(_) => Err(url_form()),
        }
    }

    /// The parts of an `http:` or `https:` href, whose path starts with `/` and holds no `?` or `#`, and whose query
    /// holds no `#`.
    fn split(href: &str) -> Self {
        let (rest, fragment) = match href.split_once('#') { Some((rest, fragment)) => (rest, Some(fragment.to_owned())), None => (href, None) };
        let (rest, query) = match rest.split_once('?') { Some((rest, query)) => (rest, Some(query.to_owned())), None => (rest, None) };
        let authority = rest.find("://").map_or(0, |index| index + 3);
        let path = rest[authority..].find('/').map_or(rest.len(), |index| authority + index);
        Self { origin: rest[..path].to_owned(), path: rest[path..].to_owned(), query, fragment }
    }

    pub(super) fn href(&self) -> String {
        let mut href = format!("{}{}", self.origin, self.path);
        if let Some(query) = &self.query { href.push('?'); href.push_str(query); }
        if let Some(fragment) = &self.fragment { href.push('#'); href.push_str(fragment); }
        href
    }
}

/// The `application/x-www-form-urlencoded` byte serializer `URLSearchParams` uses.
fn form_encode(value: &str, output: &mut String) {
    for byte in value.bytes() {
        match byte {
            b' ' => output.push('+'),
            b'*' | b'-' | b'.' | b'_' => output.push(byte as char),
            _ if byte.is_ascii_alphanumeric() => output.push(byte as char),
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
}

/// `new URLSearchParams(pairs).toString()`.
pub(crate) fn form(pairs: &[(String, String)]) -> String {
    let mut output = String::new();
    for (index, (name, value)) in pairs.iter().enumerate() {
        if index != 0 { output.push('&'); }
        form_encode(name, &mut output);
        output.push('=');
        form_encode(value, &mut output);
    }
    output
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let hex = |at: usize| bytes.get(at).and_then(|byte| (*byte as char).to_digit(16));
        match (byte, hex(index + 1), hex(index + 2)) {
            (b'%', Some(high), Some(low)) => {
                output.push((high * 16 + low) as u8);
                index += 3;
            }
            (b'+', ..) => { output.push(b' '); index += 1; }
            _ => { output.push(byte); index += 1; }
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

/// The pairs `url.searchParams` reads from a query.
fn parse_query(query: &str) -> Vec<(String, String)> {
    query.split('&').filter(|pair| !pair.is_empty()).map(|pair| {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        (percent_decode(name), percent_decode(value))
    }).collect()
}

/// `searchParams.set(name, value)`: the first pair named `name` takes the value and the others are removed, or the
/// pair is appended.
fn set(pairs: &mut Vec<(String, String)>, name: &str, value: String) {
    match pairs.iter().position(|(candidate, _)| candidate == name) {
        Some(first) => {
            pairs[first].1 = value;
            let mut index = 0;
            pairs.retain(|(candidate, _)| { index += 1; index - 1 == first || candidate != name });
        }
        None => pairs.push((name.to_owned(), value)),
    }
}

const ROUND: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01,
    0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc,
    0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147,
    0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08,
    0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
    0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256, which `crypto.subtle.digest` computes for the code challenge.
fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hash: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 { message.push(0); }
    message.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in message.chunks(64) {
        let mut words = [0u32; 64];
        for (index, word) in block.chunks(4).enumerate() { words[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]); }
        for index in 16..64 {
            let s0 = words[index - 15].rotate_right(7) ^ words[index - 15].rotate_right(18) ^ (words[index - 15] >> 3);
            let s1 = words[index - 2].rotate_right(17) ^ words[index - 2].rotate_right(19) ^ (words[index - 2] >> 10);
            words[index] = words[index - 16].wrapping_add(s0).wrapping_add(words[index - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = hash;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ (!e & g);
            let first = h.wrapping_add(s1).wrapping_add(choice).wrapping_add(ROUND[index]).wrapping_add(words[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let second = s0.wrapping_add(majority);
            h = g; g = f; f = e; e = d.wrapping_add(first); d = c; c = b; b = a; a = first.wrapping_add(second);
        }
        for (slot, value) in hash.iter_mut().zip([a, b, c, d, e, f, g, h]) { *slot = slot.wrapping_add(value); }
    }
    let mut digest = [0u8; 32];
    for (bytes, word) in digest.chunks_mut(4).zip(hash) { bytes.copy_from_slice(&word.to_be_bytes()); }
    digest
}

/// Base64 with `-` and `_` and without padding.
fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut output = String::new();
    for chunk in bytes.chunks(3) {
        let value = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        for index in 0..=chunk.len() { output.push(ALPHABET[(value >> (18 - 6 * index)) as usize & 63] as char); }
    }
    output
}

/// `String(value)` as a USV string, which `URLSearchParams` and `fetch` take.
fn string(value: Js<'_>, budget: &Budget) -> Result<String, Fault> { Ok(lossy(&to_string(value, budget)?)) }

/// `this.accessToken = value`, kept as the string a header would carry while it is truthy.
fn set_token(ctx: &Ctx, value: Js<'_>) -> Result<(), Fault> {
    let token = if value.truthy() { Some(to_string(value, &ctx.budget())?) } else { None };
    ctx.with(|state| state.client.access_token = token);
    Ok(())
}

async fn post_form(ctx: &Ctx, url: &[u16], pairs: &[(String, String)]) -> Result<Response, Fault> {
    let body = form(pairs);
    fetch(ctx, url, HttpMethod::Post, &[("Content-Type", utf16(FORM))], Some(body.into_bytes()), ResponseKind::Buffered).await
}

fn pair(name: &str, value: String) -> (String, String) { (name.to_owned(), value) }

/// `oauthLogin()`.
pub(super) async fn login(ctx: &Ctx) -> Result<(), Fault> {
    let cell = ctx.with(State::load);
    let Delivery::Record(record) = ctx.wait(cell).await else { return Err(protocol()) };
    if let Some(record) = record.filter(Value::truthy) {
        let budget = ctx.budget();
        let base = Js::Value(&record);
        let token_url = to_string(read(base, "tokenUrl", &budget)?, &budget)?;
        let pairs = [
            pair("grant_type", "refresh_token".to_owned()),
            pair("refresh_token", string(read(base, "refreshToken", &budget)?, &budget)?),
            pair("client_id", string(read(base, "clientId", &budget)?, &budget)?),
            pair("client_secret", string(read(base, "clientSecret", &budget)?, &budget)?),
        ];
        let response = post_form(ctx, &token_url, &pairs).await?;
        // TS takes the token from an answer that is not `200` and starts over after one that is.
        if response.status != 200 {
            let data = read_json(ctx, &response).await?;
            return set_token(ctx, read(Js::Value(&data), "access_token", &ctx.budget())?);
        }
    }

    let mut discovery = UrlParts::parse(&ctx.with(|state| state.client.url.clone()))?;
    discovery.path = "/.well-known/oauth-authorization-server".to_owned();
    let response = fetch(ctx, &utf16(&discovery.href()), HttpMethod::Get, &[("Accept", utf16(JSON))], None, ResponseKind::Buffered).await?;
    let urls = if response.status == 200 {
        read_json(ctx, &response).await?
    } else {
        let budget = ctx.budget();
        let endpoint = |path: &str| text_units(&utf16(&format!("{}{path}", discovery.origin)), &budget);
        object(vec![("authorization_endpoint", endpoint("/authorize")?), ("token_endpoint", endpoint("/token")?), ("registration_endpoint", endpoint("/register")?)], &budget)?
    };

    let budget = ctx.budget();
    let registration = to_string(read(Js::Value(&urls), "registration_endpoint", &budget)?, &budget)?;
    let headers = [("Content-Type", utf16(JSON)), ("Accept", utf16(JSON))];
    let response = fetch(ctx, &registration, HttpMethod::Post, &headers, Some(REGISTRATION.as_bytes().to_vec()), ResponseKind::Buffered).await?;
    if response.status != 201 { return Err(thrown("Error: Failed to register client with OAuth server")); }
    let client = read_json(ctx, &response).await?;

    let budget = ctx.budget();
    let verifier = ctx.with(|state| -> Result<String, Error> {
        let first = state.uuid()?;
        let second = state.uuid()?;
        Ok(format!("{}{}", lossy(&first), lossy(&second)).replace('-', ""))
    })?;
    let challenge = base64url(&sha256(verifier.as_bytes()));
    let mut authorization = UrlParts::parse(&to_string(read(Js::Value(&urls), "authorization_endpoint", &budget)?, &budget)?)?;
    let mut pairs = authorization.query.as_deref().map(parse_query).unwrap_or_default();
    set(&mut pairs, "client_id", string(read(Js::Value(&client), "client_id", &budget)?, &budget)?);
    set(&mut pairs, "response_type", "code".to_owned());
    set(&mut pairs, "redirect_uri", REDIRECT.to_owned());
    set(&mut pairs, "scope", String::new());
    set(&mut pairs, "state", lossy(&ctx.with(State::uuid)?));
    set(&mut pairs, "code_challenge", challenge);
    set(&mut pairs, "code_challenge_method", "S256".to_owned());
    authorization.query = Some(form(&pairs));
    let url = authorization.href();
    budget.work(url.len() + 1)?;
    let cell = ctx.with(|state| {
        state.act(Action::OpenUrl { url });
        state.prompt("Input Authorization Code")
    });
    let Delivery::Answer(code) = ctx.wait(cell).await else { return Err(protocol()) };

    let budget = ctx.budget();
    let body = stringify(&object(vec![("code", text_units(&code, &budget)?)], &budget)?, &budget)?.unwrap_or_default();
    let response = fetch(ctx, &utf16(HELPER), HttpMethod::Post, &[("Accept", utf16(JSON))], Some(body.into_bytes()), ResponseKind::Buffered).await?;
    let helper = read_json(ctx, &response).await?;
    let budget = ctx.budget();
    if !matches!(read(Js::Value(&helper), "success", &budget)?, Js::Value(Value::Bool(true))) {
        return Err(thrown("Error: Failed to get authorization code from helper"));
    }
    let payload = read(Js::Value(&helper), "payload", &budget)?;
    let token_endpoint = read(Js::Value(&urls), "token_endpoint", &budget)?;
    let token_url = to_string(token_endpoint, &budget)?;
    let code = read(payload, "code", &budget)?;
    let pairs = [
        pair("grant_type", "authorization_code".to_owned()),
        pair("code", if code.truthy() { string(code, &budget)? } else { String::new() }),
        pair("redirect_uri", REDIRECT.to_owned()),
        pair("client_id", string(read(Js::Value(&client), "client_id", &budget)?, &budget)?),
        pair("client_secret", string(read(Js::Value(&client), "client_secret", &budget)?, &budget)?),
        pair("code_verifier", verifier),
    ];
    let response = post_form(ctx, &token_url, &pairs).await?;
    if response.status != 200 { return Err(thrown("Error: Failed to exchange authorization code for access token")); }
    let token = read_json(ctx, &response).await?;

    let budget = ctx.budget();
    let base = Js::Value(&token);
    let record = RefreshRecord {
        client_id: owned(read(Js::Value(&client), "client_id", &budget)?, &budget)?,
        client_secret: owned(read(Js::Value(&client), "client_secret", &budget)?, &budget)?,
        refresh_token: owned(read(base, "refresh_token", &budget)?, &budget)?,
        token_url: owned(read(Js::Value(&urls), "token_endpoint", &budget)?, &budget)?,
    };
    ctx.with(|state| state.act(Action::StoreRefresh(record)));
    set_token(ctx, read(base, "access_token", &budget)?)
}

#[cfg(test)]
mod tests {
    use super::{base64url, form, parse_query, set, sha256};
    use sha2::Digest;

    #[test]
    fn sha256_matches_the_reference() {
        let samples: [&[u8]; 5] = [b"", b"abc", &[0x61; 55], &[0x62; 64], &[0xff; 1000]];
        for sample in samples {
            assert_eq!(sha256(sample).as_slice(), sha2::Sha256::digest(sample).as_slice(), "{} bytes", sample.len());
        }
    }

    #[test]
    fn base64url_drops_padding() {
        assert_eq!(base64url(b""), "");
        assert_eq!(base64url(b"f"), "Zg");
        assert_eq!(base64url(b"fo"), "Zm8");
        assert_eq!(base64url(b"foo"), "Zm9v");
        assert_eq!(base64url(&[0xfb, 0xff, 0xbf]), "-_-_");
    }

    // `new URLSearchParams(query)`, `set` and `toString()` as V8 runs them.
    #[test]
    fn search_params_round_trip() {
        let mut pairs = parse_query("a=1&b=x+y%20z&a=2&&c&%zz=%E2%82%AC");
        assert_eq!(pairs.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>(), ["a=1", "b=x y z", "a=2", "c=", "%zz=\u{20ac}"]);
        set(&mut pairs, "a", "new value".to_owned());
        set(&mut pairs, "d", "~*'!".to_owned());
        assert_eq!(form(&pairs), "a=new+value&b=x+y+z&c=&%25zz=%E2%82%AC&d=%7E*%27%21");
    }
}
