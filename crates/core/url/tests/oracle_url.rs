//! Replays the URL oracle in `tests/fixtures/rust-core/url`: the cases of `benchmarks/rust-core-oracles/url.cases.mjs`
//! as Node and whatwg-url record them (`url.oracle.test.ts`) and as WebView2 records them (`url-webview.capture.mjs`).
//!
//! The wrapper must give what Node and WebView2 give where they agree, and what whatwg-url gives where they split. The
//! cases where it differs from one of them are pinned below, so that a change of the parser or of a fixup shows.

use risunest_url::Url;
use serde_json::{json, Map, Value as Json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

macro_rules! fixture {
    ($name:literal) => { include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../tests/fixtures/rust-core/url/", $name)) };
}

struct Case {
    id: String,
    family: String,
    input: String,
    base: Option<String>,
    ops: Vec<Vec<String>>,
    node: Json,
    spec: Json,
    node_request: Json,
    webview: Json,
    webview_request: Json,
}

/// The JavaScript string converted to the USV string `new URL` takes: each isolated surrogate becomes U+FFFD.
fn usv(value: &Json) -> String {
    match value {
        Json::String(text) => text.clone(),
        _ => String::from_utf16_lossy(&value["u"].as_array().unwrap().iter().map(|unit| unit.as_u64().unwrap() as u16).collect::<Vec<_>>()),
    }
}

fn load(set: &str, cases: &[u8], node: &[u8], webview: &[u8]) -> Vec<Case> {
    let digest = Sha256::digest(cases).iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    let cases: Json = serde_json::from_slice(cases).unwrap();
    let node: Json = serde_json::from_slice(node).unwrap();
    let webview: Json = serde_json::from_slice(webview).unwrap();
    for (name, file) in [("node", &node), ("webview", &webview)] {
        assert_eq!(file["fixtureSha256"].as_str(), Some(digest.as_str()), "{set}: the {name} recording is stale");
    }
    let (cases, node, webview) = (cases["cases"].as_array().unwrap(), node["cases"].as_array().unwrap(), webview["cases"].as_array().unwrap());
    assert!(cases.len() > 1 && cases.len() == node.len() && cases.len() == webview.len(), "{set}: case counts");
    let mut loaded = Vec::new();
    for ((case, node), webview) in cases.iter().zip(node).zip(webview) {
        assert!(case["id"] == node["id"] && case["id"] == webview["id"], "{set}: case order");
        if case["family"] == "engine" {
            println!("{set}: WebView recorded by {}", webview["result"]["userAgent"]);
            continue;
        }
        let ops = case["ops"].as_array().map_or_else(Vec::new, |ops| ops.iter().map(|op| op.as_array().unwrap().iter().map(usv).collect()).collect());
        loaded.push(Case {
            id: case["id"].as_str().unwrap().to_owned(),
            family: case["family"].as_str().unwrap().to_owned(),
            input: usv(&case["input"]),
            base: case.get("base").map(usv),
            ops,
            node: node["result"]["node"].clone(),
            spec: node["result"]["spec"].clone(),
            node_request: node["result"]["request"].clone(),
            webview: webview["result"]["webview"].clone(),
            webview_request: webview["result"]["request"].clone(),
        });
    }
    loaded
}

fn throws() -> Json { json!({ "throws": "TypeError" }) }

/// The wrapper's URL for a case, after its operations, with the operation results.
fn parse(case: &Case) -> Result<(Url, Vec<Json>), ()> {
    let mut url = match &case.base {
        None => Url::parse(&case.input),
        Some(base) => Url::parse(base).and_then(|base| Url::parse_with_base(&case.input, &base)),
    }.map_err(|_| ())?;
    let mut results = Vec::new();
    for op in &case.ops {
        results.push(match op[0].as_str() {
            "pathname" => { url.set_pathname(&op[1]).unwrap(); Json::Null }
            "search" => { url.set_search(&op[1]).unwrap(); Json::Null }
            "has" => Json::Bool(url.search_params().has(&op[1])),
            "set" => {
                let mut params = url.search_params();
                params.set(&op[1], &op[2]);
                url.set_search_params(&params).unwrap();
                Json::Null
            }
            "params" => {
                let params = url.search_params();
                json!([params.serialize(), params.pairs().iter().map(|(name, value)| json!([name, value])).collect::<Vec<_>>()])
            }
            other => panic!("{}: unknown op {other}", case.id),
        });
    }
    Ok((url, results))
}

fn getters(url: &Url) -> Map<String, Json> {
    let mut map = Map::new();
    for (name, value) in [
        ("href", url.href().to_owned()), ("origin", url.origin()), ("protocol", format!("{}:", url.scheme())),
        ("username", url.username().to_owned()), ("password", url.password().to_owned()), ("host", url.host().to_owned()),
        ("hostname", url.hostname().to_owned()), ("port", url.port().to_owned()), ("pathname", url.pathname().to_owned()),
        ("search", url.search().to_owned()), ("hash", url.hash().to_owned()),
    ] {
        map.insert(name.to_owned(), Json::String(value));
    }
    map
}

/// The wrapper's result in the recorded shape, and what `new Request` of the same target would do with it.
fn ours(case: &Case) -> (Json, Json) {
    match parse(case) {
        Ok((url, results)) => {
            let mut map = getters(&url);
            if !case.ops.is_empty() { map.insert("ops".to_owned(), Json::Array(results)); }
            let request = if url.has_credentials() { throws() } else { json!({ "url": url.href() }) };
            (Json::Object(map), request)
        }
        // The recordings pass the input itself to `new Request` when `new URL` threw.
        Err(()) => (throws(), match Url::parse(&case.input) {
            Ok(url) if !url.has_credentials() => json!({ "url": url.href() }),
            _ => throws(),
        }),
    }
}

/// What the HTTP plugin sends for a request URL: the `url` crate's parse of it.
fn wire(request: &Json) -> Option<String> {
    request["url"].as_str().map(|href| url::Url::parse(href).map_or_else(|_| format!("unparsable {href}"), |url| url.as_str().to_owned()))
}

#[derive(Default)]
struct Differences {
    target: Vec<String>,
    node: Vec<String>,
    webview: Vec<String>,
    spec: Vec<String>,
    request: Vec<String>,
    wire: Vec<String>,
    reparsed: Vec<String>,
    families: BTreeMap<String, usize>,
}

fn replay(set: &str, cases: &[Case]) -> Differences {
    let mut found = Differences::default();
    for case in cases {
        *found.families.entry(case.family.clone()).or_default() += 1;
        let (result, request) = ours(case);
        // Where the two engines the app runs on here agree, their result; where they split, the specification's.
        let target = if case.node == case.webview { &case.node } else { &case.spec };
        if &result != target { found.target.push(format!("{}: ours {result}, target {target}", case.id)); }
        if result != case.node { found.node.push(case.id.clone()); }
        if result != case.webview { found.webview.push(case.id.clone()); }
        if result != case.spec { found.spec.push(case.id.clone()); }
        if request != case.node_request || request != case.webview_request { found.request.push(case.id.clone()); }
        if wire(&request) != wire(&case.webview_request) { found.wire.push(case.id.clone()); }
        // Parsing a serialized href again gives the same href.
        if let Some(href) = result["href"].as_str() {
            let again = Url::parse(href).map(|url| url.href().to_owned());
            if again.as_deref() != Ok(href) { found.reparsed.push(format!("{}: {href} gives {again:?}", case.id)); }
        }
    }
    println!("{set}: {} cases by family {:?}", cases.len(), found.families);
    for (name, list) in [("target", &found.target), ("node", &found.node), ("webview", &found.webview), ("spec", &found.spec),
        ("request", &found.request), ("wire", &found.wire), ("reparsed", &found.reparsed)] {
        println!("{set}: {} differ from {name}", list.len());
        for entry in list { println!("  {name} {entry}"); }
    }
    found
}

/// The case ids where the wrapper differs, by what it is compared with.
struct Pins {
    /// What Node and WebView2 agree on, or whatwg-url where they split.
    unresolved: &'static [&'static str],
    node: &'static [&'static str],
    webview: &'static [&'static str],
    /// whatwg-url.
    spec: &'static [&'static str],
    /// `new Request` in Node or in WebView2.
    request: &'static [&'static str],
    /// The `url` crate's parse of the URL `new Request` gives in WebView2, which is what the HTTP plugin sends.
    wire: &'static [&'static str],
}

fn check(found: &Differences, pins: &Pins) {
    let ids = |list: &[String]| list.iter().map(|entry| entry.split(':').next().unwrap().to_owned()).collect::<Vec<_>>();
    assert_eq!(found.reparsed, Vec::<String>::new(), "cases whose href parses to another href");
    assert!(found.families.values().sum::<usize>() > 0, "no cases replayed");
    assert_eq!(ids(&found.target), pins.unresolved, "cases where the wrapper differs from the engines that agree, or from the specification");
    assert_eq!(found.node, pins.node, "cases where the wrapper differs from Node");
    assert_eq!(found.webview, pins.webview, "cases where the wrapper differs from WebView2");
    assert_eq!(found.spec, pins.spec, "cases where the wrapper differs from whatwg-url");
    assert_eq!(found.request, pins.request, "cases where new Request differs");
    assert_eq!(found.wire, pins.wire, "cases where the URL the HTTP plugin sends differs");
}

const URL_PINS: Pins = Pins {
    // Node and whatwg-url encode the space that ends an opaque path before `?` or `#`, where WebView2 and the `url`
    // crate keep it (and the crate strips it when the search setter removes the query); WebView2 and the crate give
    // a blob URL of an ftp URL that URL's origin, where the standard makes it opaque.
    unresolved: &[
        "mcp-authorize-sets-opaque-space-fragment", "setter-search-strips-opaque-spaces",
        "setter-search-keeps-opaque-spaces-before-fragment", "params-set-opaque-space-fragment", "origin-blob-ftp",
    ],
    // The cases above, and a bidi label Node accepts without the bidi rule.
    node: &[
        "mcp-authorize-sets-opaque-space-fragment", "idn-rtl-leading-digit", "setter-search-strips-opaque-spaces",
        "setter-search-keeps-opaque-spaces-before-fragment", "params-set-opaque-space-fragment", "origin-blob-ftp",
    ],
    // WebView2 percent-encodes forbidden or unusual host code points instead of failing, does not validate `xn--`
    // labels, accepts a leading zero in an embedded IPv4 address, encodes `|` in a path and `'` in a non-special
    // query, drops an emptied query, keeps the old opaque path space rules and gives file URLs a `file://` origin.
    webview: &[
        "token-host-star", "token-file", "provider-vertex-region-space", "scheme-file", "scheme-file-host", "host-space",
        "xn-empty", "xn-empty-label", "xn-decodes-to-c1", "xn-decodes-to-ascii", "xn-zwj", "xn-invalid-digits",
        "xn-short", "ipv6-embedded-ipv4-leading-zero", "path-pipe", "query-apostrophe-non-special",
        "setter-search-question-only", "setter-search-non-special-apostrophe", "setter-search-strips-opaque-spaces",
        "origin-blob-file", "origin-file",
    ],
    spec: &[
        "mcp-authorize-sets-opaque-space-fragment", "setter-search-strips-opaque-spaces",
        "setter-search-keeps-opaque-spaces-before-fragment", "params-set-opaque-space-fragment", "origin-blob-ftp",
    ],
    request: &[
        "mcp-authorize-sets-opaque-space-fragment", "token-host-star", "provider-vertex-region-space", "host-space",
        "xn-empty", "xn-empty-label", "xn-decodes-to-c1", "xn-decodes-to-ascii", "xn-zwj", "xn-invalid-digits",
        "xn-short", "idn-rtl-leading-digit", "ipv6-embedded-ipv4-leading-zero", "path-pipe",
        "query-apostrophe-non-special", "setter-search-question-only", "setter-search-non-special-apostrophe",
        "setter-search-strips-opaque-spaces", "setter-search-keeps-opaque-spaces-before-fragment",
        "params-set-opaque-space-fragment",
    ],
    wire: &[
        "provider-vertex-region-space", "host-space", "xn-empty", "xn-empty-label", "xn-decodes-to-c1",
        "xn-decodes-to-ascii", "xn-zwj", "xn-invalid-digits", "xn-short", "ipv6-embedded-ipv4-leading-zero",
        "path-pipe", "query-apostrophe-non-special", "setter-search-question-only",
        "setter-search-non-special-apostrophe",
    ],
};

#[test]
fn url_cases_follow_the_engines() {
    let cases = load("url", fixture!("url.cases.json"), fixture!("url.expected.json"), fixture!("url-webview.expected.json"));
    let found = replay("url", &cases);
    check(&found, &URL_PINS);
}

const RECENT_PINS: Pins = Pins {
    unresolved: &[],
    // Node's IDNA data predates Unicode 17; whatwg-url, WebView2 and the `url` crate map these code points.
    node: &[
        "recent-u17-tolong-siki", "recent-u17-tai-yo", "recent-u17-latin-small", "recent-u17-latin-capital",
        "recent-u17-beria-erfe-capital",
    ],
    webview: &[],
    spec: &[],
    request: &[
        "recent-u17-tolong-siki", "recent-u17-tai-yo", "recent-u17-latin-small", "recent-u17-latin-capital",
        "recent-u17-beria-erfe-capital",
    ],
    wire: &[],
};

#[test]
fn recent_code_points_follow_the_engines() {
    let cases = load("url-recent", fixture!("url-recent.cases.json"), fixture!("url-recent.expected.json"), fixture!("url-recent-webview.expected.json"));
    let found = replay("url-recent", &cases);
    check(&found, &RECENT_PINS);
}
