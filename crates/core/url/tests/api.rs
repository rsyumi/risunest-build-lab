//! The parts of the URL API the Node oracle (`oracle_url.rs`) does not record: the budget, the pathname setter on a
//! hostless URL whose path loses its leading empty segment, the scheme classes of the app's HTTP plugin,
//! `encodeURIComponent` and the string constructor of `URLSearchParams`.

use risunest_ir::{Budget, Error, Limits};
use risunest_url::{encode_uri_component, form_encode, form_parse, form_serialize, FetchTarget, Invalid, MalformedUri, SearchParams, Url};
use std::sync::{atomic::AtomicBool, Arc};

fn budget(max_owned_bytes: usize, max_work: usize) -> Budget {
    let limits = Limits { max_owned_bytes: Budget::context_bytes() + max_owned_bytes, max_json_bytes: 1 << 20, max_text_units: 1 << 20,
        max_values: 1 << 20, max_depth: 64, max_work };
    Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap()
}

#[test]
fn a_budgeted_parse_reserves_before_it_parses_and_holds_the_reservation() {
    let roomy = budget(1 << 20, 1 << 20);
    let before = roomy.owned_bytes();
    let url = Url::parse_in("https://auth.example/token", None, &roomy).unwrap().unwrap();
    assert_eq!(url.href(), "https://auth.example/token");
    assert!(roomy.owned_bytes() > before, "the parsed URL holds a reservation");
    let mut url = url;
    url.set_pathname("/.well-known/oauth-authorization-server").unwrap();
    assert_eq!(url.href(), "https://auth.example/.well-known/oauth-authorization-server");
    drop(url);
    assert_eq!(roomy.owned_bytes(), before, "dropping the URL releases its reservation");

    // A URL whose reservation does not fit fails before any parse, even one that would not parse.
    let tight = budget(4096, 1 << 20);
    let long = format!("https://auth.example/{}", "a".repeat(4096));
    assert_eq!(Url::parse_in(&long, None, &tight).unwrap_err(), Error::Limit("owned-bytes"));
    assert_eq!(Url::parse_in(&format!("{long}:not a port"), None, &tight).unwrap_err(), Error::Limit("owned-bytes"));
    assert_eq!(Url::parse_in("not a url", None, &tight).unwrap().err(), Some(Invalid));

    // A change that grows the URL past the budget fails; an unbudgeted URL takes it.
    let mut held = Url::parse_in("https://auth.example/", None, &tight).unwrap().unwrap();
    assert_eq!(held.set_pathname(&"b".repeat(4096)).unwrap_err(), Error::Limit("owned-bytes"));
    let mut free = Url::parse("https://auth.example/").unwrap();
    free.set_pathname(&"b".repeat(4096)).unwrap();
    assert_eq!(free.pathname().len(), 4097);

    // The work for the input's length is charged too.
    let idle = budget(1 << 20, 16);
    assert_eq!(Url::parse_in("https://auth.example/token", None, &idle).unwrap_err(), Error::Limit("work"));
}

#[test]
fn the_pathname_setter_drops_the_prefix_of_a_hostless_path_that_no_longer_needs_it() {
    // Node and whatwg-url give these; the `url` crate's setter alone leaves `/.` before the new path.
    for (href, pathname, expected_href, expected_pathname) in [("sc:/.//", "p", "sc:/p", "/p"), ("sc:/.//x?q#f", "/y", "sc:/y?q#f", "/y")] {
        let mut url = Url::parse(href).unwrap();
        url.set_pathname(pathname).unwrap();
        assert_eq!((url.href(), url.pathname()), (expected_href, expected_pathname), "{href}");
    }
}

#[test]
fn fetch_targets_follow_the_http_plugin() {
    for (input, target) in [
        ("https://auth.example/token", FetchTarget::Http), ("HTTP://auth.example/", FetchTarget::Http),
        ("data:,hello", FetchTarget::Data), ("DATA:text/plain;base64,aGk=", FetchTarget::Data),
        ("ws://auth.example/", FetchTarget::Refused), ("wss://auth.example/", FetchTarget::Refused), ("ftp://auth.example/", FetchTarget::Refused),
        ("file:///token", FetchTarget::Refused), ("blob:https://auth.example/id", FetchTarget::Refused), ("about:blank", FetchTarget::Refused),
        ("javascript:alert(1)", FetchTarget::Refused), ("myapp://auth/authorize", FetchTarget::Refused),
    ] {
        assert_eq!(Url::parse(input).unwrap().fetch_target(), target, "{input}");
    }
}

#[test]
fn encode_uri_component_follows_javascript() {
    let units = |text: &str| text.encode_utf16().collect::<Vec<_>>();
    assert_eq!(encode_uri_component(&units("AZaz09-_.!~*'()")).unwrap(), "AZaz09-_.!~*'()");
    assert_eq!(encode_uri_component(&units(" #$&+,/:;=?@[]^`{|}%\"<>\\")).unwrap(),
        "%20%23%24%26%2B%2C%2F%3A%3B%3D%3F%40%5B%5D%5E%60%7B%7C%7D%25%22%3C%3E%5C");
    assert_eq!(encode_uri_component(&units("é😀\u{0}")).unwrap(), "%C3%A9%F0%9F%98%80%00");
    assert_eq!(encode_uri_component(&[0x61, 0xd800]), Err(MalformedUri));
    assert_eq!(encode_uri_component(&[0xdc00, 0x61]), Err(MalformedUri));
}

#[test]
fn the_form_codec_and_the_string_constructor() {
    assert_eq!(form_encode("a b~*-._é&="), "a+b%7E*-._%C3%A9%26%3D");
    assert_eq!(form_serialize([("a b", "c+d"), ("", "")]), "a+b=c%2Bd&=");
    assert_eq!(form_parse("a+b=%41%zz&&c&=d&%FF=%E2%82"), [
        ("a b".to_owned(), "A%zz".to_owned()), ("c".to_owned(), String::new()), (String::new(), "d".to_owned()),
        ("\u{fffd}".to_owned(), "\u{fffd}".to_owned()),
    ]);
    // The constructor drops one leading `?`; `url.searchParams` reads the query as it is.
    assert_eq!(SearchParams::parse("??a=1").pairs(), [("?a".to_owned(), "1".to_owned())]);
    assert_eq!(Url::parse("https://auth.example/??a=1").unwrap().search_params().pairs(), [("?a".to_owned(), "1".to_owned())]);
    let mut params = SearchParams::from_pairs([("key", "1"), ("x", "2"), ("key", "3")]);
    params.set("key", "v w");
    assert_eq!(params.serialize(), "key=v+w&x=2");
    assert_eq!(params.get("x"), Some("2"));
}
