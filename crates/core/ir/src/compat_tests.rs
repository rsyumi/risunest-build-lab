use crate::chat::Role;
use crate::chat_ml::parse_chat_ml;
use crate::provider::{HttpMethod, HttpRequestSpec, ResponseKind};
use crate::stage::HostRequest;
use crate::thoughts::{replace_thought_blocks, take_thoughts};
use crate::json::reparsed;
use crate::{parse_json, parse_json_text, Budget, Error, Limits, OwnedVec, Text, TextBuilder, Utf8Decoder, Value};
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};

fn limits() -> Limits {
    Limits { max_owned_bytes: 1024 * 1024, max_json_bytes: 128 * 1024, max_text_units: 64 * 1024,
        max_values: 4096, max_depth: 64, max_work: 2 * 1024 * 1024 }
}
fn budget() -> Budget { Budget::new(limits(), Arc::new(AtomicBool::new(false))).unwrap() }
fn text(value: &Value) -> &Text { match value { Value::Text(value) => value, _ => panic!("Expected text") } }
fn utf16(text: &str) -> Vec<u16> { text.encode_utf16().collect() }
fn lossy(units: &[u16]) -> String { String::from_utf16_lossy(units) }
fn output(input: &str) -> String {
    let budget = budget();
    let value = parse_json(input, &budget).unwrap();
    value.to_text(&budget).unwrap().as_unicode().unwrap().to_owned()
}

#[test]
fn json_preserves_isolated_units_and_pairs_without_lossy_conversion() {
    let budget = budget();
    let isolated = parse_json(r#""\ud800""#, &budget).unwrap();
    assert_eq!(text(&isolated).units().collect::<Vec<_>>(), vec![0xd800]);
    assert!(text(&isolated).as_unicode().is_none());
    assert_eq!(text(&isolated).unicode_copy(&budget).unwrap_err(), Error::IsolatedUtf16);
    assert_eq!(text(&isolated).utf8_accounting_len(&budget).unwrap(), 3);
    let pair = parse_json(r#""\ud800\udc00""#, &budget).unwrap();
    assert_eq!(text(&pair).as_unicode(), Some("\u{10000}"));
    let mut joined = text(&isolated).copy(&budget).unwrap();
    joined.append(&Text::from_units(&[0xdc00], &budget).unwrap()).unwrap();
    assert_eq!(joined.as_unicode(), Some("\u{10000}"));
    assert_eq!(text(&isolated).units().collect::<Vec<_>>(), vec![0xd800]);
}

#[test]
fn utf8_decoder_handles_fragmented_bom_unicode_and_incomplete_eof() {
    let budget = budget();
    let mut decoder = Utf8Decoder::new();
    let mut decoded = Text::from_str("", &budget).unwrap();
    let bytes = [b"\xef\xbb\xbf".as_slice(), "합성🐿️".as_bytes()].concat();
    for byte in bytes { decoded.append(&decoder.decode(&[byte], false, &budget).unwrap()).unwrap(); }
    decoded.append(&decoder.decode(&[0xe2, 0x82], true, &budget).unwrap()).unwrap();
    assert_eq!(decoded.as_unicode(), Some("합성🐿️\u{fffd}"));
    assert_eq!(decoder.decode(&[], true, &budget).unwrap_err(), Error::DecoderFinished);
    let mut decoder = Utf8Decoder::new();
    assert_eq!(decoder.decode(b"\xff\xfe", true, &budget).unwrap().as_unicode(), Some("\u{fffd}\u{fffd}"));
}

#[test]
fn utf8_replacement_and_json_escape_surrogates_are_distinct() {
    let budget = budget();
    let mut decoder = Utf8Decoder::new();
    let decoded = decoder.decode(b"\"\xff\"", true, &budget).unwrap();
    let replaced = parse_json(decoded.as_unicode().unwrap(), &budget).unwrap();
    assert_eq!(text(&replaced).as_unicode(), Some("\u{fffd}"));
    let escaped = parse_json(r#""\udfff""#, &budget).unwrap();
    assert_eq!(text(&escaped).units().collect::<Vec<_>>(), vec![0xdfff]);
    assert!(text(&escaped).as_unicode().is_none());
}

#[test]
fn binary64_numbers_use_javascript_string_conventions() {
    assert_eq!(output("-0"), "0");
    assert_eq!(output("9007199254740993"), "9007199254740992");
    assert_eq!(output("1e21"), "1e+21");
    assert_eq!(output("1e1000"), "Infinity");
    assert_eq!(output("-1e1000"), "-Infinity");
    assert_eq!(output("1e-1000"), "0");
    let budget = budget();
    assert!(!parse_json("-0", &budget).unwrap().truthy());
    assert!(parse_json("1e1000", &budget).unwrap().truthy());
}

#[test]
fn json_array_and_object_coercion_uses_ordinary_json_value_semantics() {
    assert_eq!(output(r#"[1,null,{"x":1},[true,null],[]]"#), "1,,[object Object],true,,");
    assert_eq!(output(r#"{"valueOf":null}"#), "[object Object]");
    let budget = budget();
    assert!(parse_json("[]", &budget).unwrap().truthy());
    assert!(parse_json("{}", &budget).unwrap().truthy());
    let value = parse_json(r#"{"toString":null}"#, &budget).unwrap();
    assert_eq!(value.to_text(&budget).unwrap_err(), Error::Type { operation: "object-to-primitive" });
    let array = parse_json(r#"[{"toString":0}]"#, &budget).unwrap();
    assert_eq!(array.to_text(&budget).unwrap_err(), Error::Type { operation: "object-to-primitive" });
}

#[test]
fn public_error_values_are_not_replaced_by_their_message_text() {
    let budget = budget();
    let mut value = parse_json(r#"{"error":[1,null,{"x":true}],"status":500}"#, &budget).unwrap();
    let error = value.take(b"error", &budget).unwrap().unwrap();
    assert_eq!(error.to_text(&budget).unwrap().as_unicode(), Some("1,,[object Object]"));
    assert_eq!(error.array().unwrap().len(), 3);
    assert!(matches!(error.array().unwrap()[2].get(b"x", &budget).unwrap(), Some(Value::Bool(true))));
    assert!(value.get(b"error", &budget).unwrap().is_none());
}

#[test]
fn duplicate_keys_keep_last_value_and_proto_name_is_an_ordinary_key() {
    let budget = budget();
    let value = parse_json(r#"{"error":false,"error":42,"__proto__":{"error":"other"}}"#, &budget).unwrap();
    assert!(matches!(value.get(b"error", &budget).unwrap(), Some(Value::Number(number)) if *number == 42.0));
    assert_eq!(value.get(b"__proto__", &budget).unwrap().unwrap().get(b"error", &budget).unwrap().unwrap().to_text(&budget).unwrap().as_unicode(), Some("other"));
    let no_error = parse_json(r#"{"__proto__":{"error":"not inherited"}}"#, &budget).unwrap();
    assert!(no_error.get(b"error", &budget).unwrap().is_none());
}

#[test]
fn string_search_and_trim_preserve_javascript_units_and_whitespace() {
    let budget = budget();
    let value = Text::from_str("🐿 before Prompt alias: earlier system: later", &budget).unwrap();
    let first = value.index_of(&Text::from_str("Prompt alias:", &budget).unwrap(), &budget).unwrap().unwrap();
    let later = value.index_of(&Text::from_str("system:", &budget).unwrap(), &budget).unwrap().unwrap();
    assert!(first < later);
    assert_eq!(value.prefix(first, &budget).unwrap().trim(&budget).unwrap().as_unicode(), Some("🐿 before"));
    assert_eq!(Text::from_str("\u{feff} keep \u{85} ", &budget).unwrap().trim(&budget).unwrap().as_unicode(), Some("keep \u{85}"));
    assert_eq!(Text::from_str("🐿", &budget).unwrap().prefix(1, &budget).unwrap().units().collect::<Vec<_>>(), vec![0xd83d]);
}

#[test]
fn aggregate_owned_budget_counts_simultaneously_live_values_and_failed_growth() {
    let mut limits = limits();
    limits.max_owned_bytes = Budget::context_bytes() + 8;
    let budget = Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
    let mut first = Text::from_str("abcd", &budget).unwrap();
    let second = Text::from_str("efgh", &budget).unwrap();
    assert_eq!(budget.owned_bytes(), Budget::context_bytes() + 8);
    assert_eq!(first.append(&second).unwrap_err(), Error::Limit("owned-bytes"));
    assert_eq!(first.as_unicode(), Some("abcd"));
    assert_eq!(second.as_unicode(), Some("efgh"));
    assert_eq!(budget.owned_bytes(), Budget::context_bytes() + 8);
    assert!(budget.peak_bytes() <= limits.max_owned_bytes);
    drop(first);
    drop(second);
    assert_eq!(budget.owned_bytes(), Budget::context_bytes());
}

#[test]
fn syntax_resource_and_cancellation_failures_remain_distinct_and_release_values() {
    let budget = budget();
    assert!(matches!(parse_json(r#"{"unfinished":[1,]}"#, &budget), Err(Error::Syntax { .. })));
    assert_eq!(budget.owned_bytes(), Budget::context_bytes());
    let mut limits = limits();
    limits.max_values = 2;
    let limited = Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(parse_json("[1,2]", &limited).unwrap_err(), Error::Limit("json-values"));
    assert_eq!(limited.owned_bytes(), Budget::context_bytes());
    limits.max_depth = 0;
    let shallow = Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(parse_json("[0]", &shallow).unwrap_err(), Error::Limit("json-depth"));
    let cancel = Arc::new(AtomicBool::new(true));
    let cancelled = Budget::new(limits, cancel.clone()).unwrap();
    assert_eq!(parse_json("{}", &cancelled).unwrap_err(), Error::Cancelled);
    let mut decoder = Utf8Decoder::new();
    assert_eq!(decoder.decode(b"x", false, &cancelled).unwrap_err(), Error::Cancelled);
    cancel.store(false, Ordering::Relaxed);
    assert_eq!(decoder.decode(b"x", true, &cancelled).unwrap_err(), Error::DecoderFinished);
}

#[test]
fn json_grammar_and_depth_configuration_cannot_bypass_limits() {
    for invalid in ["01", "+1", "1.", "1e", "[true,]", "{1:2}", r#""\uZZZZ""#, "true false"] {
        assert!(matches!(parse_json(invalid, &budget()), Err(Error::Syntax { .. })), "{invalid}");
    }
    let mut limits = limits();
    limits.max_depth = 129;
    assert!(matches!(Budget::new(limits, Arc::new(AtomicBool::new(false))), Err(Error::Limit("invalid-limits"))));
}

#[test]
fn object_property_order_matches_javascript_integer_indices_then_insertion() {
    let budget = budget();
    let mut value = parse_json(r#"{"2":"old","a":1,"1":"one","0":"zero","2":"new","01":"ordinary","4294967295":"ordinary"}"#, &budget).unwrap();
    let keys = value.object().unwrap().iter().map(|(key, _)| key.as_unicode().unwrap()).collect::<Vec<_>>();
    assert_eq!(keys, ["0", "1", "2", "a", "01", "4294967295"]);
    value.take(b"0", &budget).unwrap().unwrap();
    assert_eq!(value.object().unwrap().iter().map(|(key, _)| key.as_unicode().unwrap()).collect::<Vec<_>>(), ["1", "2", "a", "01", "4294967295"]);
    assert_eq!(value.get(b"2", &budget).unwrap().unwrap().to_text(&budget).unwrap().as_unicode(), Some("new"));
}

#[test]
fn trim_charges_the_scanned_source_even_when_the_result_is_empty_or_one_unit() {
    let rich = budget();
    let spaces = Text::from_str(&" ".repeat(64), &rich).unwrap();
    let mut units = vec![32; 64];
    units.push(0xd800);
    let isolated = Text::from_units(&units, &rich).unwrap();
    let mut limits = limits();
    limits.max_work = 1;
    for value in [&spaces, &isolated] {
        let limited = Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(value.trim(&limited).unwrap_err(), Error::Limit("work"));
        assert_eq!(limited.owned_bytes(), Budget::context_bytes());
    }
}

#[test]
fn isolated_unit_upgrade_charges_the_existing_unicode_prefix_copy() {
    let mut limits = limits();
    limits.max_work = 48;
    let limited = Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
    let mut units = vec![97; 16];
    units.push(0xd800);
    let built = (|| {
        let mut builder = TextBuilder::new(&limited)?;
        for &unit in &units { builder.unit(unit)?; }
        builder.finish()
    })();
    assert_eq!(built.unwrap_err(), Error::Limit("work"));
    assert_eq!(limited.owned_bytes(), Budget::context_bytes());
}

#[test]
fn object_string_coercion_charges_own_property_lookup_work() {
    let rich = budget();
    let fields = (0..64).map(|index| format!("\"field{index}\":0")).collect::<Vec<_>>().join(",");
    let value = parse_json(&format!("{{{fields}}}"), &rich).unwrap();
    let mut limits = limits();
    limits.max_work = 32;
    let limited = Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(value.to_text(&limited).unwrap_err(), Error::Limit("work"));
    assert_eq!(limited.owned_bytes(), Budget::context_bytes());
}

#[test]
fn accessor_limits_are_errors_and_failed_removal_preserves_the_value() {
    let rich = budget();
    let mut value = parse_json(r#"{"x":0,"a":1,"b":2}"#, &rich).unwrap();
    let mut limits = limits();
    limits.max_work = 3;
    let limited = Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(value.take(b"x", &limited).unwrap_err(), Error::Limit("work"));
    assert!(matches!(value.get(b"x", &rich).unwrap(), Some(Value::Number(number)) if *number == 0.0));
    let limited = Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(value.get(b"absent", &limited).unwrap_err(), Error::Limit("work"));
    let isolated = Text::from_units(&[0xd800; 16], &rich).unwrap();
    let limited = Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(isolated.utf8_accounting_len(&limited).unwrap_err(), Error::Limit("work"));
}

#[test]
fn unicode_borrows_and_empty_prefix_are_constant_work_but_copy_and_search_are_charged() {
    let rich = budget();
    let source = Text::from_str(&"a".repeat(64), &rich).unwrap();
    let needle = Text::from_str("z", &rich).unwrap();
    let mut limits = limits();
    limits.max_work = 1;
    let limited = || Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(source.prefix(0, &limited()).unwrap().as_unicode(), Some(""));
    assert_eq!(source.utf8_accounting_len(&limited()).unwrap(), 64);
    assert_eq!(source.prefix(1, &limited()).unwrap_err(), Error::Limit("work"));
    assert_eq!(source.copy(&limited()).unwrap_err(), Error::Limit("work"));
    assert_eq!(source.index_of(&needle, &limited()).unwrap_err(), Error::Limit("work"));
    let empty = Text::from_str("", &rich).unwrap();
    assert_eq!(source.index_of(&empty, &limited()).unwrap(), Some(0));
    let longer = Text::from_str(&"z".repeat(65), &rich).unwrap();
    assert_eq!(source.index_of(&longer, &limited()).unwrap(), None);
}

#[test]
fn a_file_is_held_once_by_its_copies_and_parts_and_a_change_of_one_reaches_no_other() {
    let budget = budget();
    // Longer than a text may be.
    let url = format!("data:image/png;base64,{}", "A".repeat(limits().max_text_units));
    let file = Text::from_file(url.clone(), &budget).unwrap();
    let held = budget.owned_bytes();
    let copy = file.copy(&budget).unwrap();
    let data = copy.part(22..url.len(), &budget).unwrap();
    let trimmed = data.trim(&budget).unwrap();
    assert_eq!(budget.owned_bytes(), held);
    assert_eq!([&copy, &data, &trimmed].map(|text| text.as_unicode().unwrap()), [&url[..], &url[22..], &url[22..]]);
    // The body of a request has a limit of its own.
    let request = Budget::new(Limits { max_text_units: 2 * limits().max_text_units, ..limits() }, Arc::new(AtomicBool::new(false))).unwrap();
    let body = crate::json::stringify_bytes(&Value::Text(copy), &request).unwrap().unwrap();
    assert_eq!(body, format!("\"{url}\"").into_bytes());
    assert!(body.capacity() < url.len() * 17 / 16, "{} bytes hold {}", body.capacity(), body.len());
    drop((file, data, trimmed));
    assert_eq!(budget.owned_bytes(), Budget::context_bytes());

    let long = "가".repeat(limits().max_text_units / 2);
    let mut text = Text::from_str(&long, &budget).unwrap();
    let copy = text.copy(&budget).unwrap();
    text.append(&Text::from_str("!", &budget).unwrap()).unwrap();
    assert_eq!((text.as_unicode().unwrap(), copy.as_unicode().unwrap()), (format!("{long}!").as_str(), long.as_str()));
    let start = "가".len();
    let mut part = copy.part(start..long.len(), &budget).unwrap();
    drop(copy);
    part.append(&Text::from_str("!", &budget).unwrap()).unwrap();
    assert_eq!(part.as_unicode().unwrap(), format!("{}!", &long[start..]));
}

#[test]
fn a_text_that_another_budget_holds_counts_against_that_budget() {
    let (source, holder) = (budget(), budget());
    let empty = Budget::context_bytes();
    let long = "A".repeat(limits().max_text_units);
    let text = Text::from_str(&long, &source).unwrap();
    let mut held = text.copy(&holder).unwrap();
    let again = held.copy(&holder).unwrap();
    // The string is there once, so it counts once.
    let part = text.part(0..long.len(), &holder).unwrap();
    assert_eq!((source.owned_bytes(), holder.owned_bytes()), (empty + long.len(), empty + long.len()));
    let back = held.copy(&source).unwrap();
    assert_eq!(source.owned_bytes(), empty + long.len());
    drop((text, back, part));

    let limited = |change: fn(&mut Limits)| {
        let mut limits = limits();
        change(&mut limits);
        Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap()
    };
    let small = limited(|limits| limits.max_owned_bytes = 64 * 1024);
    assert_eq!(held.copy(&small).unwrap_err(), Error::Limit("owned-bytes"));
    let short = limited(|limits| limits.max_text_units -= 1);
    assert_eq!(held.copy(&short).unwrap_err(), Error::Limit("text-units"));
    let file = Text::from_file(long.repeat(2), &source).unwrap();
    assert_eq!(file.copy(&holder).unwrap().len_units(), 2 * long.len());
    drop(file);

    // A change is made where the text is held.
    let wide = limited(|limits| limits.max_text_units *= 2);
    let mut other = held.copy(&wide).unwrap();
    other.append(&Text::from_str("!", &wide).unwrap()).unwrap();
    assert_eq!(source.owned_bytes(), empty + long.len());
    assert!(wide.owned_bytes() > empty + long.len());
    assert_eq!((other.len_units(), held.append(&again).unwrap_err()), (long.len() + 1, Error::Limit("text-units")));
    drop((held, again, other));
    assert_eq!([&source, &holder, &wide].map(|budget| budget.owned_bytes()), [empty; 3]);
}

#[test]
fn a_reparsed_value_is_what_its_json_text_holds_and_keeps_its_files_held_once() {
    let budget = budget();
    let list = |values: Vec<Value>| {
        let mut list = OwnedVec::new(&budget).unwrap();
        for value in values { list.push(value).unwrap(); }
        Value::Array(list)
    };
    let word = |value: &str| Text::from_str(value, &budget).unwrap();
    let mut members = OwnedVec::new(&budget).unwrap();
    for (key, value) in [("dropped", Value::Undefined), ("null", Value::Null), ("yes", Value::Bool(true)), ("zero", Value::Number(-0.0)),
        ("lost", Value::Number(f64::NAN)), ("endless", Value::Number(f64::NEG_INFINITY)), ("half", Value::Number(1.5)),
        ("text", Value::Text(Text::from_units(&[0xd800, 0x22, 0xac00], &budget).unwrap())),
        ("list", list(vec![Value::Undefined, Value::Number(f64::INFINITY), list(Vec::new())]))] { members.push((word(key), value)).unwrap(); }
    let value = Value::Object(members);
    // JSON text would hide an undefined member and the sign of a zero.
    fn read(value: &Value) -> String {
        match value {
            Value::Text(value) => format!("{:?}", value.units().collect::<Vec<_>>()),
            Value::Number(value) => format!("{value:?}"),
            Value::Array(values) => values.as_slice().iter().map(|value| read(value) + ",").collect(),
            Value::Object(values) => values.as_slice().iter().map(|(key, value)| format!("{}={};", key.as_unicode().unwrap(), read(value))).collect(),
            other => format!("{other:?}"),
        }
    }
    let text = crate::json::stringify(&value, &budget).unwrap().unwrap();
    assert_eq!(read(&reparsed(&value, &budget).unwrap().unwrap()), read(&parse_json_text(&text, &budget).unwrap()));
    assert!(reparsed(&Value::Undefined, &budget).unwrap().is_none());

    // Longer than the JSON of a value may be.
    let file = Text::from_file("A".repeat(2 * limits().max_json_bytes), &budget).unwrap();
    let files = list(vec![Value::Text(file.copy(&budget).unwrap()), Value::Text(file.copy(&budget).unwrap())]);
    assert!(crate::json::stringify(&files, &budget).is_err());
    let held = budget.owned_bytes();
    let copy = reparsed(&files, &budget).unwrap().unwrap();
    assert!(budget.owned_bytes() - held < 1024, "{} bytes more", budget.owned_bytes() - held);
    assert_eq!(copy.array().unwrap().iter().map(|value| table_text(value).unwrap().len()).collect::<Vec<_>>(), [2 * limits().max_json_bytes; 2]);
    let mut nested = Value::Null;
    for _ in 0..=limits().max_depth { nested = list(vec![nested]); }
    assert_eq!(reparsed(&nested, &budget).unwrap_err(), Error::Limit("json-depth"));
}

#[test]
fn json_text_counts_an_isolated_unit_as_three_bytes_like_a_bmp_character() {
    let mut limits = limits();
    limits.max_json_bytes = 5;
    let exact = Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
    // `"`, U+D800, `"` is five WTF-8 bytes, as `"一"` is five UTF-8 bytes.
    let isolated = Text::from_units(&[34, 0xd800, 34], &exact).unwrap();
    assert_eq!(text(&parse_json_text(&isolated, &exact).unwrap()).units().collect::<Vec<_>>(), vec![0xd800]);
    assert!(parse_json("\"一\"", &exact).is_ok());
    limits.max_json_bytes = 4;
    let short = Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(parse_json_text(&Text::from_units(&[34, 0xd800, 34], &short).unwrap(), &short).unwrap_err(), Error::Limit("json-bytes"));
    assert_eq!(parse_json("\"一\"", &short).unwrap_err(), Error::Limit("json-bytes"));
    // The syntax error offset counts the same bytes, and the failed parse releases its WTF-8 copy.
    let budget = budget();
    let invalid = Text::from_units(&[91, 34, 0xd800, 34, 44, 120, 93], &budget).unwrap();
    let before = budget.owned_bytes();
    assert_eq!(parse_json_text(&invalid, &budget).unwrap_err(), Error::Syntax { byte: 7 });
    assert_eq!(parse_json("[\"一\",x]", &budget).unwrap_err(), Error::Syntax { byte: 7 });
    assert_eq!(budget.owned_bytes(), before);
}

// The cases of `src/ts/parser/tests/thoughts.test.ts`, and unbalanced tags before and after a balanced block.
#[test]
fn thought_blocks_are_replaced_one_by_one_and_an_unclosed_one_stays() {
    let budget = budget();
    let replaced = |text: &str, strip: bool| {
        let output = replace_thought_blocks(&utf16(text), strip, |content, output| {
            output.extend(utf16("["));
            output.extend_from_slice(content);
            output.extend(utf16("]"));
            Ok::<_, Error>(())
        }, &budget).unwrap();
        lossy(&output)
    };
    for (text, expected) in [
        ("pre <Thoughts>a</Thoughts> post", "pre [a] post"),
        ("<Thoughts>a</Thoughts><Thoughts>b</Thoughts>", "[a][b]"),
        ("<Thoughts>outer<Thoughts>inner</Thoughts>tail</Thoughts>", "[outer<Thoughts>inner</Thoughts>tail]"),
        ("<Thoughts>use <Thoughts> tag as told</Thoughts>", "[use <Thoughts> tag as told]"),
        ("<Thoughts>a <Thoughts>b</Thoughts> c <Thoughts>d</Thoughts>\ne", "[a <Thoughts>b] c [d]\ne"),
        ("</Thoughts>a<Thoughts>b</Thoughts></Thoughts>c", "</Thoughts>a[b]</Thoughts>c"),
        ("a <Thoughts>no close", "a <Thoughts>no close"),
        ("<Thoughts>a</Thoughts> <Thoughts>no close", "[a] <Thoughts>no close"),
        ("<Thoughts>use <tool_call>x</tool_call></Thoughts>", "[use <tool_call>x</tool_call>]"),
        ("a <Thoughts></Thoughts> b", "a [] b"),
        ("<Thoughts>a</Thoughts>\n\nB", "[a]\n\nB"),
    ] { assert_eq!(replaced(text, false), expected, "{text}"); }
    for (text, expected) in [
        ("A <Thoughts>a</Thoughts>\n<Thoughts>b</Thoughts>\n\nC", "A [a][b]C"),
        ("<Thoughts>a</Thoughts>  \n\nB", "[a]  \n\nB"),
    ] { assert_eq!(replaced(text, true), expected, "{text}"); }
    let (rest, thoughts) = take_thoughts(&utf16("a<Thoughts>x</Thoughts>b<Thoughts></Thoughts>c<Thoughts>y</Thoughts>d"), false, &budget).unwrap();
    assert_eq!((lossy(&rest), thoughts.iter().map(|thought| lossy(thought)).collect::<Vec<_>>()), ("abcd".into(), vec!["x".into(), "y".into()]));
}

#[test]
fn chat_ml_reads_roles_separators_and_enders() {
    let budget = budget();
    let parts = parse_chat_ml(&utf16(" <|im_start|>system<|im_sep|>A<|im_end|><|im_start|>assistant\n B <|im_end|>\n<|im_start|>x"), &budget)
        .unwrap().unwrap();
    let view: Vec<_> = parts.iter().map(|part| (part.role, lossy(&part.content))).collect();
    assert_eq!(view, vec![(Role::System, "A".into()), (Role::Assistant, "B ".into()), (Role::User, "x".into())]);
    assert!(parse_chat_ml(&utf16("plain"), &budget).unwrap().is_none());
    let parts = parse_chat_ml(&utf16("<|im_start|>assistant\n<Thoughts>x</Thoughts>A<Thoughts>y</Thoughts>\nB"), &budget).unwrap().unwrap();
    assert_eq!((lossy(&parts[0].content), parts[0].thoughts.iter().map(|thought| lossy(thought)).collect::<Vec<_>>()),
        ("A\nB".into(), vec!["x".into(), "y".into()]));
}

#[test]
fn http_request_debug_leaves_out_credentials_header_values_query_and_body() {
    let spec = HttpRequestSpec {
        method: HttpMethod::Post,
        url: "https://name:pass-word@api.example.test/v1/chat?key=query-key#fragment-key".to_owned(),
        headers: vec![("Authorization".to_owned(), "Bearer header-key".to_owned()), ("Content-Type".to_owned(), "application/json".to_owned())],
        body: br#"{"prompt":"body-text"}"#.to_vec(),
        response: ResponseKind::Sse,
    };
    let body = format!("{:?}", spec.body);
    let mut noncanonical = spec.clone();
    noncanonical.url = "https:////user:secret@host/".to_owned();
    for shown in [format!("{noncanonical:?}"), format!("{:?}", HostRequest::Http(noncanonical.clone()))] {
        assert!(!shown.contains("user:secret"), "raw endpoint credential in {shown}");
    }
    // A stage's own call reaches the owner as `HostRequest::Http`, whose `Debug` shows the spec the same way.
    for shown in [format!("{spec:?}"), format!("{:?}", HostRequest::Http(spec.clone()))] {
        for hidden in ["pass-word", "name:", "api.example.test", "/v1/chat", "query-key", "fragment-key", "header-key", "application/json", "body-text", body.as_str()] {
            assert!(!shown.contains(hidden), "{hidden} in {shown}");
        }
        for kept in ["Post", "url: \"<redacted>\"", "\"Authorization\"", "\"Content-Type\"", "body_bytes: 22", "Sse"] {
            assert!(shown.contains(kept), "{kept} not in {shown}");
        }
    }
}

/// The stored-value reader table, shared with the readers over other representations (`serde_json::Value`, a stage
/// crate's own JSON), which run the same file. It is a contract of the malformed-value rule, not a TypeScript oracle:
/// TypeScript reads such values differently from field to field, and every native reader returns these instead.
const STORED_CASES: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../tests/fixtures/rust-core/stored-values/cases.json"));

// Exhaustive, so that a new variant needs rows.
fn variant(value: &Value) -> usize {
    match value {
        Value::Undefined => 0,
        Value::Null => 1,
        Value::Bool(_) => 2,
        Value::Number(_) => 3,
        Value::Text(_) => 4,
        Value::Array(_) => 5,
        Value::Object(_) => 6,
    }
}

/// A table text: `null` for none.
fn table_text(value: &Value) -> Option<&str> {
    match value {
        Value::Null => None,
        Value::Text(text) => Some(text.as_unicode().unwrap()),
        _ => panic!("a table text is a string or null"),
    }
}

/// A table number: `null` for absent, a JSON number, or `NaN` and the infinities by name.
fn table_number(value: &Value) -> Option<f64> {
    match value {
        Value::Null => None,
        Value::Number(number) => Some(*number),
        Value::Text(name) => Some(match name.as_unicode().unwrap() {
            "NaN" => f64::NAN,
            "Infinity" => f64::INFINITY,
            "-Infinity" => f64::NEG_INFINITY,
            other => panic!("table number {other}"),
        }),
        _ => panic!("a table number is a number, a name or null"),
    }
}

#[test]
fn stored_value_readers_follow_the_case_table_for_every_variant() {
    let budget = budget();
    let table = parse_json(STORED_CASES, &budget).unwrap();
    let rows = table.get(b"cases", &budget).unwrap().and_then(Value::array).unwrap();
    assert_eq!(rows.len(), 24);
    let mut seen = [false; 7];
    for row in rows {
        let field = |key: &str| row.get(key.as_bytes(), &budget).unwrap().unwrap();
        let count = |key: &str| match field(key) { Value::Number(count) => *count as usize, _ => panic!("{key} is a count") };
        let input = table_text(field("input"));
        let value = input.map_or(Value::Undefined, |json| parse_json(json, &budget).unwrap());
        let label = input.unwrap_or("undefined");
        seen[variant(&value)] = true;
        let read = value.stored_text(&budget).unwrap();
        assert_eq!(read.as_ref().map(|text| text.as_unicode().unwrap()), table_text(field("text")), "stored_text of {label}");
        let number = value.stored_number(&budget).unwrap();
        let expected = table_number(field("number"));
        let same = match (number, expected) { (Some(found), Some(expected)) if expected.is_nan() => found.is_nan(), (found, expected) => found == expected };
        assert!(same, "stored_number of {label}: {number:?}, expected {expected:?}");
        assert_eq!(value.stored_list().len(), count("list"), "stored_list of {label}");
        assert_eq!(value.stored_fields().len(), count("fields"), "stored_fields of {label}");
    }
    assert_eq!(seen, [true; 7]);
}

/// Cases `serde_json` cannot hold, so they stay out of the shared table.
#[test]
fn stored_value_readers_keep_stored_units_and_slices() {
    let budget = budget();
    let isolated = parse_json(r#""a\ud800""#, &budget).unwrap();
    assert_eq!(isolated.stored_text(&budget).unwrap().unwrap().units().collect::<Vec<_>>(), vec![0x61, 0xd800]);
    assert!(isolated.stored_number(&budget).unwrap().unwrap().is_nan());
    let infinite = parse_json("-1e1000", &budget).unwrap();
    assert_eq!(infinite.stored_text(&budget).unwrap().unwrap().as_unicode(), Some("-Infinity"));
    assert_eq!(infinite.stored_number(&budget).unwrap(), Some(f64::NEG_INFINITY));
    let array = parse_json(r#"[{"x":1},"y"]"#, &budget).unwrap();
    assert!(std::ptr::eq(array.stored_list(), array.array().unwrap()));
    let object = parse_json(r#"{"b":[1],"a":2}"#, &budget).unwrap();
    assert!(std::ptr::eq(object.stored_fields(), object.object().unwrap()));
    assert_eq!(object.stored_fields().iter().map(|(key, _)| key.as_unicode().unwrap()).collect::<Vec<_>>(), ["b", "a"]);
}

#[test]
fn review_reparsed_equals_the_round_trip() {
    struct Random(u64);
    impl Random { fn next(&mut self, below: usize) -> usize { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; (self.0 % below as u64) as usize } }
    fn word(random: &mut Random, budget: &Budget) -> Text {
        const UNITS: [u16; 12] = [0x22, 0x5c, 0x0a, 0x00, 0x41, 0x7f, 0xac00, 0x2028, 0xd83d, 0xde00, 0xdc00, 0xfeff];
        let units: Vec<u16> = (0..random.next(6)).map(|_| UNITS[random.next(UNITS.len())]).collect();
        Text::from_units(&units, budget).unwrap()
    }
    fn make(random: &mut Random, depth: usize, budget: &Budget) -> Value {
        const NUMBERS: [f64; 12] = [0.0, -0.0, 1.0, -7.25, 1e21, 5e-324, f64::MAX, f64::NAN, f64::INFINITY, 9007199254740993.0, 0.1, -1e-7];
        const KEYS: [&str; 11] = ["role", "content", "10", "2", "0", "01", "4294967295", "4294967294", "__proto__", "", "toJSON"];
        match random.next(if depth > 4 { 5 } else { 8 }) {
            0 => Value::Undefined, 1 => Value::Null, 2 => Value::Bool(random.next(2) == 0),
            3 => Value::Number(NUMBERS[random.next(NUMBERS.len())]), 4 => Value::Text(word(random, budget)),
            5 => { let mut list = OwnedVec::new(budget).unwrap(); for _ in 0..random.next(4) { list.push(make(random, depth + 1, budget)).unwrap(); } Value::Array(list) }
            _ => {
                let mut object = Value::Object(OwnedVec::new(budget).unwrap());
                for _ in 0..random.next(6) {
                    let key = if random.next(4) == 0 { word(random, budget) } else { Text::from_str(KEYS[random.next(KEYS.len())], budget).unwrap() };
                    let value = make(random, depth + 1, budget);
                    object.define(key, value, budget).unwrap();
                }
                object
            }
        }
    }
    fn read(value: &Value) -> String {
        match value {
            Value::Text(value) => format!("{:?}", value.units().collect::<Vec<_>>()),
            Value::Number(value) => format!("n{:x}", value.to_bits()),
            Value::Array(values) => format!("[{}]", values.as_slice().iter().map(|value| read(value) + ",").collect::<String>()),
            Value::Object(values) => format!("{{{}}}", values.as_slice().iter().map(|(key, value)| format!("{:?}={};", key.units().collect::<Vec<_>>(), read(value))).collect::<String>()),
            other => format!("{other:?}"),
        }
    }
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let (mut same, mut none) = (0, 0);
    for _ in 0..40_000 {
        let budget = Budget::new(Limits { max_owned_bytes: 1 << 26, max_json_bytes: 1 << 24, max_text_units: 1 << 24, max_values: 1 << 20, max_depth: 64,
            max_work: 1 << 30 }, Arc::new(AtomicBool::new(false))).unwrap();
        let value = make(&mut random, 0, &budget);
        let direct = reparsed(&value, &budget).unwrap();
        match crate::json::stringify(&value, &budget).unwrap() {
            None => { assert!(direct.is_none()); none += 1; }
            Some(text) => { assert_eq!(read(&direct.unwrap()), read(&parse_json_text(&text, &budget).unwrap()), "{}", read(&value)); same += 1; }
        }
    }
    println!("REVIEW reparsed same={same} none={none}");
}

#[test]
fn review_charges_come_back_once_from_many_threads() {
    let make = |owned: usize| Budget::new(Limits { max_owned_bytes: owned, max_json_bytes: 1 << 24, max_text_units: 1 << 24, max_values: 1 << 20, max_depth: 64,
        max_work: usize::MAX }, Arc::new(AtomicBool::new(false))).unwrap();
    let empty = Budget::context_bytes();
    const SIZE: usize = 80_000;
    let source = make(1 << 26);
    // Room for two different strings, never for three.
    let holders: Arc<Vec<Budget>> = Arc::new((0..3).map(|_| make(empty + 2 * SIZE + 100)).collect());
    let texts: Arc<Vec<Text>> = Arc::new((0..4).map(|at| Text::from_str(&char::from(b'a' + at).to_string().repeat(SIZE), &source).unwrap()).collect());
    let results: Vec<_> = (0..8u64).map(|seed| {
        let (holders, texts) = (holders.clone(), texts.clone());
        std::thread::spawn(move || {
            let mut state = seed * 7919 + 1;
            let mut next = |below: usize| { state ^= state << 13; state ^= state >> 7; state ^= state << 17; (state % below as u64) as usize };
            let mut held: Vec<Text> = Vec::new();
            let (mut copied, mut refused, mut over) = (0u32, 0u32, 0u32);
            for _ in 0..20_000 {
                let budget = &holders[next(3)];
                let from = if held.is_empty() || next(2) == 0 { &texts[next(4)] } else { &held[next(held.len())] };
                let made = if next(3) == 0 { from.part(0..SIZE - 1000, budget) } else { from.copy(budget) };
                match made { Ok(text) => { held.push(text); copied += 1; } Err(Error::Limit("owned-bytes")) => refused += 1, Err(error) => panic!("{error:?}") }
                over += u32::from(budget.owned_bytes() > empty + 2 * SIZE + 100);
                while held.len() > 3 || !held.is_empty() && next(3) == 0 { held.swap_remove(next(held.len())); }
            }
            (copied, refused, over)
        })
    }).collect::<Vec<_>>().into_iter().map(|thread| thread.join().unwrap()).collect();
    println!("REVIEW threads {results:?} left={:?} source={}", holders.iter().map(|budget| budget.owned_bytes() - empty).collect::<Vec<_>>(), source.owned_bytes() - empty);
    drop(texts);
    println!("REVIEW source after={}", source.owned_bytes() - empty);
}
