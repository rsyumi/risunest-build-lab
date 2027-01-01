use super::*;
use risunest_lua_engine::*;
use std::{borrow::Cow, cell::Cell, fmt::Debug, time::Duration};

fn message<'t>(write: impl Fn(&mut Writer<'t, '_>)) -> Vec<u8> {
    let mut count = Writer::whole(&mut []);
    write(&mut count);
    let mut bytes = vec![0; count.length()];
    write(&mut Writer::whole(&mut bytes));
    bytes
}

/// The value comes back, a shorter or longer message is none, and no changed byte does more than give another value or an
/// error within the room.
fn same<'t, T: Debug>(value: &T, write: impl Fn(&mut Writer<'t, '_>), read: impl Fn(&mut Reader<'_>) -> Read<T>) {
    let bytes = message(write);
    assert_eq!(format!("{:?}", Reader::whole(&bytes).finish(&read).unwrap()), format!("{value:?}"));
    for end in 0..bytes.len() { assert!(Reader::whole(&bytes[..end]).finish(&read).is_err(), "{end} bytes of {value:?}"); }
    assert!(Reader::whole(&[&bytes[..], &[0]].concat()).finish(&read).is_err());
    for at in 0..bytes.len() {
        for byte in [0, 1, 3, 127, 128, 255] {
            let mut bytes = bytes.clone();
            bytes[at] = byte;
            let _ = Reader::whole(&bytes).finish(&read);
        }
    }
}

fn units(text: &str) -> Vec<u16> { text.encode_utf16().collect() }

#[test]
fn scalars_come_back_as_they_were() {
    let list = vec![Scalar::Nil, Scalar::Boolean(false), Scalar::Boolean(true), Scalar::Number(-0.0), Scalar::Number(f64::NAN),
        Scalar::Number(f64::NEG_INFINITY), Scalar::String(String::new()), Scalar::String("한\0a".into()), Scalar::Other];
    same(&list, |out| put_scalars(out, &list), scalars);
    for value in [Ok(ScalarReturn::NoValues), Ok(ScalarReturn::One(Scalar::String("a".into()))), Ok(ScalarReturn::Unsupported("b".into())), Err("c".into())] {
        same(&value, |out| put_scalar_return(out, &value), scalar_return);
    }
    let list = vec![GateArgument::Nil, GateArgument::Boolean(true), GateArgument::Number(1.5), GateArgument::String(vec![0xff, 0]), GateArgument::Other];
    same(&list, |out| put_gate_arguments(out, &list), gate_arguments);
}

#[test]
fn the_arguments_of_a_call_keep_what_they_share() {
    let limits = ValueLimits::default();
    let nodes = vec![Node::Array(vec![Js::Reference(1), Js::Reference(0), Js::Function, Js::Undefined]),
        Node::Object { own: vec![(vec![0xd800], Js::Null), (units("b"), Js::Text(vec![0xdc00, 0]))], prototype: Prototype::Value(Js::Reference(2)) },
        Node::Object { own: vec![], prototype: Prototype::Null }, Node::Object { own: vec![], prototype: Prototype::Builtin }];
    let shared = VariableValue::from_graph(vec![Js::Reference(0), Js::Boolean(true), Js::Number(2.0), Js::Reference(1)], nodes, limits).unwrap();
    let shape = |list: &[VariableValue]| list.iter().map(|value| (value.root().clone(), value.nodes().to_vec())).collect::<Vec<_>>();
    same(&shape(&shared), |out| put_values(out, &shared), |input| values(input, limits).map(|list| shape(&list)));

    // Values that were made apart share nothing, and keep their own nodes.
    let apart = [VariableValue::array(vec![VariableValue::scalar(Scalar::Nil, limits)], limits), VariableValue::undefined(limits),
        VariableValue::object(vec![(units("k"), shared[0].clone())], limits)];
    let bytes = message(|out| put_values(out, &apart));
    let read = Reader::whole(&bytes).finish(|input| values(input, limits)).unwrap();
    assert_eq!(read[0].items().unwrap().len(), 1);
    assert!(read[1].is_undefined());
    let inner = read[2].property("k").unwrap().unwrap().items().unwrap();
    assert!(matches!(inner[1].root(), Js::Reference(_)) && inner[1].items().unwrap().len() == 4);

    for value in [Ok(VariableReturn::NoValues), Ok(VariableReturn::One(shared[3].clone())), Ok(VariableReturn::Unsupported("a".into())), Err("b".into())] {
        same(&value, |out| put_variable_return(out, &value), |input| variable_return(input, limits));
    }
}

#[test]
fn a_reference_to_a_missing_node_is_no_value() {
    let bytes = message(|out| { out.count(1); out.u8(0); out.count(0); out.count(1); out.u8(6); out.u32(1); });
    assert!(Reader::whole(&bytes).finish(|input| values(input, ValueLimits::default())).is_err());
}

#[test]
fn answers_of_the_app_come_back_as_they_were() {
    for value in [Gated::Refused, Gated::Declined, Gated::Raised("a".into())] { same(&value, |out| put_gated(out, &value), gated); }
    for value in [TimerCall::Refused, TimerCall::Declined, TimerCall::Start(Duration::from_millis(2_147_483_647))] { same(&value, |out| put_timer(out, value), timer); }
    for value in [Interaction::Done, Interaction::Pending(7), Interaction::Resolved(units("a")), Interaction::Rejected(vec![0xd800]), Interaction::Thrown(vec![]),
        Interaction::Refused, Interaction::Limit, Interaction::Declined, Interaction::Cancelled] {
        same(&value, |out| put_interaction(out, &value), interaction);
    }
    for value in [AsyncText::Refused, AsyncText::Declined, AsyncText::Cancelled, AsyncText::Resolved(units("a")), AsyncText::Rejected(units("b"))] {
        same(&value, |out| put_async_text(out, &value), async_text);
    }
    let nested = HostValue::Fields(vec![(Cow::Borrowed("success"), HostValue::Boolean(true)),
        (Cow::Borrowed("items"), HostValue::List(vec![HostValue::Text(units("x")), HostValue::List(vec![])]))]);
    for value in [InteractionReply::Text(1, units("a")), InteractionReply::Value(2, nested), InteractionReply::Boolean(3, false), InteractionReply::Integer(4, i64::MIN),
        InteractionReply::List(5, vec![units("a"), vec![]]), InteractionReply::Rejected(6, units("b")), InteractionReply::Error(u32::MAX, units("c")),
        InteractionReply::Timer, InteractionReply::Cancelled] {
        same(&value, |out| put_reply(out, &value), reply);
    }
    for value in [Ok(HistoryReturn::Written), Ok(HistoryReturn::Unsupported("a".into())), Err("b".into())] {
        same(&value, |out| put_history_return(out, &value), history_return);
    }
    for value in [None, Some(-1.5)] { same(&value, |out| put_date_answer(out, value), date_answer); }
}

#[test]
fn questions_of_an_engine_come_back_as_they_were() {
    for value in [DateRead::Now, DateRead::Offset(1.0), DateRead::Instant(f64::NAN)] { same(&value, |out| put_date(out, value), date); }
    for value in [(true, None), (true, Some(Duration::ZERO)), (false, Some(Duration::from_nanos(u64::MAX >> 1)))] {
        same(&value, |out| put_wait(out, value.0, value.1), wait);
    }
    for value in [PreparedHistory::One(NumberArgument::Invalid), PreparedHistory::Recent(NumberArgument::Value(3.0)), PreparedHistory::Full] {
        same(&value, |out| put_prepared(out, value), prepared);
    }
    // A wait for nothing would never end.
    assert!(Reader::whole(&message(|out| { out.flag(false); out.flag(false); })).finish(wait).is_err());
}

#[test]
fn a_call_and_its_end_come_back_as_they_were() {
    let (name, argument) = (units("onStart"), vec![0xd800, 0]);
    let arguments = [&argument[..], &[]];
    for call in [Call::Source("return 1"), Call::Listener([&name, &argument, &[], &name]), Call::Handler { name: &name, arguments: &arguments }] {
        let bytes = message(|out| put_call(out, call, Duration::from_millis(1500)));
        let Running { time, what } = Reader::whole(&bytes).finish(Running::read).unwrap();
        assert_eq!(time, Duration::from_millis(1500));
        assert!(match (call, what) {
            (Call::Source(a), Work::Source(b)) => a == b,
            (Call::Listener(a), Work::Listener(b)) => a[..] == b.each_ref().map(|units| &units[..])[..],
            (Call::Handler { name, arguments }, Work::Handler { name: other, arguments: others }) => name == other && arguments == others,
            _ => false,
        });
    }
    for value in [Ok(Outcome::Loaded), Ok(Outcome::Listener(None)), Ok(Outcome::Listener(Some(argument.clone()))), Ok(Outcome::Handler(Scalar::Boolean(false))),
        Ok(Outcome::Failed("a".into())), Ok(Outcome::Stopped("b".into())), Ok(Outcome::Terminal(Terminal::Cancelled)), Ok(Outcome::Terminal(Terminal::Deadline)),
        Err(Error::Syntax("c".into())), Err(Error::Memory), Err(Error::Stack), Err(Error::Message("d".into())), Err(Error::Fault("e".into())), Err(Error::Panic)] {
        same(&value, |out| put_answer(out, &value, put_outcome), |input| answer(input, outcome));
    }
}

#[test]
fn an_opening_names_the_functions_in_their_order() {
    let setup = Setup { limits: Limits::default(), memory: None, packed: true, modules: &[("json", "return {}")], services: Services::default(), functions: vec![
        ("a", Function::scalars(|_| Ok(ScalarReturn::NoValues.into()))), ("b", Function::values(|_| Ok(VariableReturn::NoValues))),
        ("c", Function::history(HistoryReader::Recent, |_, _| Ok(HistoryReturn::Written))), ("d", Function::gated(true, |_| Gated::Refused)),
        ("e", Function::timer(|_| TimerCall::Refused)), ("f", Function::interaction(false, 3, true, |_| false, |_, _| Interaction::Done)),
        ("g", Function::async_text(2, |_, _| AsyncText::Refused))] };
    let bytes = message(|out| put_setup(out, &setup, Duration::from_millis(1500)));
    let opening = Reader::whole(&bytes).finish(Opening::read).unwrap();
    assert_eq!(format!("{:?}", opening.limits), format!("{:?}", setup.limits));
    assert!(opening.packed);
    assert_eq!(opening.clock, Duration::from_millis(1500));
    assert_eq!(opening.modules, [("json", "return {}")]);
    assert_eq!(opening.functions, [("a", Shape::Scalars), ("b", Shape::Values), ("c", Shape::History(HistoryReader::Recent)),
        ("d", Shape::Gated { asynchronous: true }), ("e", Shape::Timer), ("f", Shape::Interaction { asynchronous: false, positional: 3, list: true }),
        ("g", Shape::AsyncText { positional: 2 })]);
}

#[test]
fn the_rows_of_a_chat_are_played_until_the_sink_has_enough() {
    struct Sink(Vec<String>, usize);
    impl HistorySink for Sink {
        fn direct(&self) -> bool { true }
        fn emit(&mut self, event: HistoryEvent<'_>) -> bool { self.0.push(format!("{event:?}")); self.0.len() < self.1 }
        fn text(&mut self, _: &str) -> bool { false }
    }
    let events = [HistoryEvent::Array(2), HistoryEvent::Object, HistoryEvent::Key("k"), HistoryEvent::Text("v"), HistoryEvent::Number("1e+21"), HistoryEvent::Boolean(true),
        HistoryEvent::Null, HistoryEvent::Checkpoint, HistoryEvent::End];
    let bytes = message(|out| for event in events { put_event(out, event); });
    let mut sink = Sink(Vec::new(), usize::MAX);
    assert_eq!(Reader::whole(&bytes).finish(|input| play_events(input, &mut sink)), Ok(true));
    assert_eq!(sink.0, events.map(|event| format!("{event:?}")));
    let mut sink = Sink(Vec::new(), 3);
    assert_eq!(play_events(&mut Reader::whole(&bytes), &mut sink), Ok(false));
    assert_eq!(sink.0.len(), 3);
}

/// The memory of a writer whose addresses begin at 0.
fn pointing(memory: &[u8], count: u32, start: u32) -> Vec<u8> {
    let mut bytes = (count | 1 << 31).to_le_bytes().to_vec();
    bytes.extend(start.to_le_bytes());
    assert!(memory.len() < 1 << 20);
    bytes
}

#[test]
fn a_far_text_is_read_only_inside_the_memory_of_its_writer() {
    let memory = b"0123\x01\x02\x03\x04".to_vec();
    let free = |missing| Some(missing);
    let read = |count, start| Reader::pointing(&pointing(&memory, count, start), &memory, &free).finish(Reader::text).ok();
    assert_eq!(read(4, 0).as_deref(), Some("0123"));
    assert_eq!(read(0, 8).as_deref(), Some(""));
    for (count, start) in [(1, 8), (9, 0), (1, u32::MAX), (i32::MAX as u32, 1)] { assert_eq!(read(count, start), None, "{count} bytes at {start}"); }
    let units = |count, start| Reader::pointing(&pointing(&memory, count, start), &memory, &free).finish(Reader::units).ok();
    assert_eq!(units(2, 4), Some(vec![0x0201, 0x0403]));
    assert_eq!(units(3, 4), None);
    assert!(Reader::whole(&pointing(&memory, 4, 0)).finish(Reader::text).is_err());
}

#[test]
fn a_long_text_stays_where_it_is_and_a_short_one_travels() {
    let (short, long, wide) = ("a".repeat(8), "b".repeat(9), vec![7_u16; 5]);
    let mut bytes = [0; 64];
    let mut out = Writer::pointing(&mut bytes, 8);
    out.text(&short);
    let before = out.length();
    out.text(&long);
    // Tests run where an address may need more than 32 bits. The text then travels.
    let far = u32::try_from(long.as_ptr() as usize).is_ok();
    assert_eq!((before, out.length() - before), (12, if far { 8 } else { 13 }));
    out.units(&wide);
    out.copy(&[9; 9]);
    assert_eq!(out.length() - before - if far { 16 } else { 27 }, 13);
}

#[test]
fn a_value_takes_its_bytes_before_it_is_made() {
    let asked = Cell::new(0);
    let most = |limit: usize| { asked.set(0); let asked = &asked; move |missing: usize| { asked.set(asked.get() + missing); (asked.get() <= limit).then_some(missing) } };
    // A single byte of the message stands for a whole value of the app.
    let list = message(|out| { out.count(10_000); for _ in 0..10_000 { out.u8(0); } });
    let needed = 10_000 * size_of::<Scalar>() + 32;
    assert!(Reader::pointing(&list, &[], &most(needed)).finish(scalars).is_ok());
    assert!(Reader::pointing(&list, &[], &most(needed - 1)).finish(scalars).is_err());
    assert_eq!(asked.get(), needed);
    // The same far text may stand in a message many times, and counts each time.
    let memory = vec![b'a'; 1000];
    let text = pointing(&memory, 1000, 0);
    let mut twice = 2_u32.to_le_bytes().to_vec();
    for _ in 0..2 { twice.push(4); twice.extend(&text); }
    let needed = 2 * size_of::<Scalar>() + 2 * 1000 + 3 * 32;
    assert!(Reader::pointing(&twice, &memory, &most(needed)).finish(scalars).is_ok());
    assert!(Reader::pointing(&twice, &memory, &most(needed - 1)).finish(scalars).is_err());
    // A count larger than the message never asks.
    let _ = most(0);
    assert!(Reader::pointing(&u32::MAX.to_le_bytes(), &[], &most(usize::MAX)).finish(scalars).is_err());
    assert_eq!(asked.get(), 0);
}
