//! What the app does with an engine that its script has broken: one that calls any function with anything at any time, and
//! that says what it likes about the run.
use super::*;
use super::super::lua_edit::{Call as Job, CallOutcome, CallStatus, NestedCall, OwnerCalls, PANICKED, TEST_KEY};
use super::super::lua_view::Overlay;
use risunest_lua_engine::{About, AsyncText, Call, Engine, Error, Function, GateArgument, Interaction, InteractionReply, Language, MemoryCount,
    Outcome, Runtime, Scalar, Services, Setup, Terminal, TimerCall, VariableReturn, VariableValue, Wait};
use std::{cell::Cell, sync::{atomic::{AtomicUsize, Ordering}, mpsc, Mutex}, time::Instant};

/// The functions of the app in the hands of a script.
struct Hands { functions: Vec<(String, Function)>, services: Services, runs: usize, spent: Cell<bool> }

/// What a broken engine does in the run of a handler or listener, with the access key it got.
type Act = dyn Fn(&Hands, &str) -> Result<Outcome, Error> + Send + Sync;

struct Broken {
    act: Arc<Act>, opened: AtomicUsize,
    /// So many of the first runtimes end with the code they load, which runs well.
    short: usize,
}

impl Broken {
    fn new(act: impl Fn(&Hands, &str) -> Result<Outcome, Error> + Send + Sync + 'static) -> &'static Self {
        Self::short(0, act)
    }
    fn short(short: usize, act: impl Fn(&Hands, &str) -> Result<Outcome, Error> + Send + Sync + 'static) -> &'static Self {
        Box::leak(Box::new(Self { act: Arc::new(act), opened: AtomicUsize::new(0), short }))
    }
}

impl Engine for Broken {
    fn about(&self) -> About {
        About { name: "broken", language: Language::Lua54, isolated: true, bytecode: false, memory: MemoryCount::Whole }
    }
    fn open(&self, setup: Setup<'_>) -> Result<Box<dyn Runtime>, Error> {
        let spent = Cell::new(self.opened.fetch_add(1, Ordering::Relaxed) < self.short);
        let functions = setup.functions.into_iter().map(|(name, function)| (name.to_owned(), function)).collect();
        Ok(Box::new(Open { act: self.act.clone(), hands: Hands { functions, services: setup.services, runs: 0, spent } }))
    }
    fn check_syntax(&self, _: &[u8]) -> Result<Option<Vec<u8>>, Error> { Ok(None) }
}

struct Open { act: Arc<Act>, hands: Hands }

impl Runtime for Open {
    fn run(&mut self, call: Call<'_>, _: Duration, _: &Cancellation) -> Result<Outcome, Error> {
        let key = match call {
            Call::Source(_) => {
                for (name, function) in &self.hands.functions {
                    if name == "__registerEditListener" { ask(function, &[text("editOutput")]); }
                }
                return Ok(Outcome::Loaded);
            }
            Call::Listener(arguments) => arguments[1],
            Call::Handler { arguments, .. } => arguments[0],
        };
        self.hands.runs += 1;
        (self.act)(&self.hands, &String::from_utf16(key).unwrap())
    }
    fn spent(&self) -> bool { self.hands.spent.get() }
}

fn text(value: &str) -> GateArgument { GateArgument::String(value.into()) }

/// Calls a function of the app without asking for its key first. Returns whether it took the call.
fn ask(function: &Function, arguments: &[GateArgument]) -> bool {
    let scalar = |argument: &GateArgument| match argument {
        GateArgument::String(value) => Scalar::String(String::from_utf8(value.clone()).unwrap()),
        GateArgument::Number(value) => Scalar::Number(*value),
        _ => Scalar::Nil,
    };
    let limits = Limits::default().values;
    match function {
        Function::Scalars(call) => call(arguments.iter().map(scalar).collect()).is_ok(),
        Function::Values(call) => call(arguments.iter().map(|argument| VariableValue::scalar(scalar(argument), limits)).collect()).is_ok(),
        Function::History { .. } => false,
        Function::Gated { call, .. } => { call(arguments); true }
        Function::Timer(call) => !matches!(call(arguments), TimerCall::Refused),
        Function::Interaction { call, .. } => !matches!(call(arguments, Some(&[text("item")])), Interaction::Refused),
        Function::AsyncText { call, .. } => !matches!(call(arguments, &VariableValue::undefined(limits)), AsyncText::Refused),
    }
}

/// Runs the start handler of `code` with an owner that takes every call and answers none. Gives what the owner was asked.
fn handled(host: &mut LuaHost, code: &str, low_level: bool, deadline: LuaDeadline, cancellation: &Cancellation)
    -> (Result<CallOutcome, EditFailure>, Vec<String>) {
    let budget = budget();
    let (calls, asked) = mpsc::sync_channel::<NestedCall>(4);
    host.calls = Some(OwnerCalls { calls, interactions: true, reread: false });
    let owner = std::thread::spawn(move || asked.into_iter().map(|asked| format!("{:?}", asked.call)).collect::<Vec<_>>());
    let source: Rc<dyn Conversation> = Rc::new(Overlay::new(one_row(), &LuaView::default(), true, &budget).unwrap().with_record_writes());
    let outcome = host.call(Job { owner: "char-b", code, entry: "start", low_level, deadline, source: &source, cancellation, budget: &budget });
    host.calls = None;
    (outcome, owner.join().unwrap())
}

fn broken(host: &mut LuaHost, engine: &'static Broken, low_level: bool) -> (Result<CallOutcome, EditFailure>, Vec<String>) {
    host.engine = engine;
    handled(host, "", low_level, LuaDeadline::Listener, &Cancellation::default())
}

#[test]
fn every_function_checks_the_access_key_in_the_call_itself() {
    // What needs no key at all, here and in TypeScript.
    const OPEN: [&str; 18] = ["getCharacterImageMain", "getPersonaImageMain", "hash", "logMain", "cbs", "getGlobalVar", "getName",
        "getCharacterFirstMessage", "getPersonaName", "getPersonaDescription", "getAuthorsNote", "getLoreBooksMain", "getCharacterLastMessage",
        "getUserLastMessage", "getChatVar", "getChatLength", "getChatData", "getChatRole"];
    let run = |low_level: bool, key: Option<&'static str>| {
        let taken = Arc::new(Mutex::new(Vec::new()));
        let seen = taken.clone();
        let engine = Broken::new(move |hands, given| {
            let key = text(key.unwrap_or(given));
            for (name, function) in &hands.functions {
                if OPEN.contains(&name.as_str()) || name.starts_with("risunestTest") || name.starts_with("__") { continue; }
                // Neither too few arguments nor none may break the app.
                ask(function, &[]);
                ask(function, &[text("another key")]);
                // The prompt is the argument `LLMMain` reads before the key.
                let value = if name.contains("LLMMain") { text("[]") } else { text("0") };
                if ask(function, &[key.clone(), value, text("text"), text("text")]) { seen.lock().unwrap().push(name.clone()); }
                // What only reads shows its refusal in what it gives back.
                if let ("getDescription" | "getBackgroundEmbedding", Function::Values(call)) = (name.as_str(), function) {
                    let given = call(vec![VariableValue::scalar(Scalar::String("another key".into()), Limits::default().values)]);
                    assert!(matches!(given, Ok(VariableReturn::NoValues)), "{name}");
                }
            }
            Ok(Outcome::Handler(Scalar::Nil))
        });
        let (outcome, asked) = broken(&mut host(), engine, low_level);
        let outcome = outcome.unwrap();
        assert_eq!(outcome.status, CallStatus::Returned);
        let taken = taken.lock().unwrap().clone();
        (asked, outcome.edits.len(), outcome.stop, taken)
    };
    for low_level in [false, true] {
        let (asked, edits, stop, _) = run(low_level, Some("no key"));
        assert!(asked.is_empty() && edits == 0 && !stop, "{asked:?}, {edits} edits");
    }
    let low = ["similarity", "request", "LLMMain", "simpleLLM", "axLLMMain", "loadLoreBooksMain", "generateImage"];
    let served = |taken: &[String]| taken.iter().filter(|name| low.contains(&name.as_str())).count();
    let (asked, edits, stop, taken) = run(false, None);
    assert!(edits > 0 && stop && taken.iter().any(|name| name == "getTokens"), "{edits} edits, {taken:?}");
    assert_eq!(served(&taken), 0, "{taken:?}");
    for kind in ["Similarity", "Request(", "Model(", "Image"] { assert!(!asked.iter().any(|call| call.contains(kind)), "{kind}: {asked:?}"); }
    let (asked, _, _, taken) = run(true, None);
    assert_eq!(served(&taken), low.len(), "{taken:?}");
    for kind in ["Similarity", "Request(", "Model(", "Image"] { assert!(asked.iter().any(|call| call.contains(kind)), "{kind}: {asked:?}"); }
}

#[test]
fn top_level_code_has_no_access_key() {
    let budget = budget();
    let code = format!("loading = tostring(({TEST_KEY}())) function onStart(id) return loading .. '|' .. tostring({TEST_KEY}() == id) end");
    let reply = run_trigger(&mut host(), &one_row(), trigger_request(&code, "start", false, LuaDeadline::Listener, LuaView::default(), &budget), &budget);
    assert!(matches!(&reply, Ok(HostReply::Lua(LuaReply { value, .. })) if text_of(value) == Some("nil|true")), "{reply:?}");
}

/// An engine whose first run ends with `end` after a write. Later runs answer their number in the runtime.
fn ending(end: impl Fn(&Hands) -> Result<Outcome, Error> + Send + Sync + 'static) -> &'static Broken {
    let broke = AtomicUsize::new(0);
    Broken::new(move |hands, key| {
        if broke.fetch_add(1, Ordering::Relaxed) > 0 { return Ok(Outcome::Handler(Scalar::Number(hands.runs as f64))); }
        for (name, function) in &hands.functions {
            if name == "setChatVar" { assert!(ask(function, &[text(key), text("before"), text("kept")])); }
        }
        end(hands)
    })
}

#[test]
fn a_broken_engine_ends_its_script_alone_and_the_next_call_gets_a_new_one() {
    let stopped = || CallStatus::Stopped("lua-engine-fault".into());
    let cases = [
        ("fault", ending(|_| Err(Error::Fault("memory access out of bounds".into()))), stopped()),
        ("memory", ending(|_| Err(Error::Memory)), CallStatus::Stopped("lua-memory".into())),
        // Nobody stopped the send, and the time is not over.
        ("cancelled", ending(|_| Ok(Outcome::Terminal(Terminal::Cancelled))), stopped()),
        ("deadline", ending(|_| Ok(Outcome::Terminal(Terminal::Deadline))), stopped()),
        ("nothing to wait for", ending(|hands| {
            assert_eq!((hands.services.wait)(Wait::Interaction(None)), InteractionReply::Cancelled);
            Ok(Outcome::Terminal(Terminal::Cancelled))
        }), stopped()),
        ("another answer", ending(|_| Ok(Outcome::Loaded)), stopped()),
        // The owner is gone, which the app itself knows.
        ("owner", ending(|hands| {
            assert_eq!((hands.services.wait)(Wait::Timer(Instant::now())), InteractionReply::Cancelled);
            Ok(Outcome::Terminal(Terminal::Cancelled))
        }), CallStatus::Cancelled),
    ];
    for (name, engine, status) in cases {
        let mut host = host();
        let outcome = broken(&mut host, engine, false).0.unwrap();
        assert_eq!(outcome.status, status, "{name}");
        assert_eq!(outcome.edits, [Edit::Variable { key: "before".into(), value: "kept".into() }], "{name}");
        assert!(!host.cached(), "{name}");
        assert!(matches!(broken(&mut host, engine, false).0.unwrap().value, Value::Number(1.0)), "{name}");
        assert_eq!(engine.opened.load(Ordering::Relaxed), 2, "{name}");
    }
    let stopped = Cancellation::default();
    let stop = stopped.clone();
    let mut host = host();
    host.engine = ending(move |_| { stop.cancel(); Ok(Outcome::Terminal(Terminal::Cancelled)) });
    assert_eq!(handled(&mut host, "", false, LuaDeadline::Listener, &stopped).0.unwrap().status, CallStatus::Cancelled);
    // A panic of the app's own code ends the request.
    assert_eq!(broken(&mut host, ending(|_| Err(Error::Panic)), false).0.unwrap_err().reason, PANICKED);
}

#[test]
fn a_call_gets_a_new_engine_when_the_last_one_ended_after_a_good_run() {
    let number = |outcome: Result<CallOutcome, EditFailure>| match outcome.unwrap() {
        CallOutcome { value: Value::Number(number), status: CallStatus::Returned, .. } => number,
        other => panic!("{:?}", other.status),
    };
    let engine = ending(|hands| { hands.spent.set(true); Ok(Outcome::Handler(Scalar::Number(7.0))) });
    let mut host = host();
    assert_eq!(number(broken(&mut host, engine, false).0), 7.0);
    assert!(!host.cached());
    assert_eq!((number(broken(&mut host, engine, false).0), engine.opened.load(Ordering::Relaxed)), (1.0, 2));
    // The same after the code of the card has loaded. An engine that always ends there cannot run the card.
    let act = |hands: &Hands, _: &str| Ok(Outcome::Handler(Scalar::Number(hands.runs as f64)));
    let engine = Broken::short(1, act);
    let mut host = super::host();
    assert_eq!((number(broken(&mut host, engine, false).0), engine.opened.load(Ordering::Relaxed), host.cached()), (1.0, 2, true));
    let engine = Broken::short(usize::MAX, act);
    let status = broken(&mut super::host(), engine, false).0.unwrap().status;
    assert_eq!(status, CallStatus::InitFailed("the Lua engine crashed while it ran the script".into()));
    assert_eq!(engine.opened.load(Ordering::Relaxed), 2);
}

#[test]
fn an_engine_that_breaks_while_it_opens_leaves_its_reason_in_the_log() {
    struct Closed;
    impl Engine for Closed {
        fn about(&self) -> About {
            About { name: "closed", language: Language::Lua54, isolated: true, bytecode: false, memory: MemoryCount::Whole }
        }
        fn open(&self, _: Setup<'_>) -> Result<Box<dyn Runtime>, Error> { Err(Error::Fault("synthetic fault of an opening engine".into())) }
        fn check_syntax(&self, _: &[u8]) -> Result<Option<Vec<u8>>, Error> { Ok(None) }
    }
    let mut host = host();
    host.engine = &Closed;
    let status = handled(&mut host, "", false, LuaDeadline::Listener, &Cancellation::default()).0.unwrap().status;
    assert_eq!(status, CallStatus::InitFailed("the Lua engine crashed while it ran the script".into()));
    assert!(crate::native_log::global_state().tail(None).iter()
        .any(|entry| entry.message == "lua-engine-fault synthetic fault of an opening engine"));
}

#[test]
fn the_listeners_behind_a_broken_engine_still_run() {
    let broke = AtomicUsize::new(0);
    let mut host = host();
    host.engine = Broken::new(move |_, _| match broke.fetch_add(1, Ordering::Relaxed) {
        0 => Err(Error::Fault("unreachable".into())),
        _ => Ok(Outcome::Listener(Some("\"edited\"".encode_utf16().collect()))),
    });
    let budget = budget();
    let triggers = ["first".to_owned(), "second".to_owned()];
    let shown = Arc::new(Mutex::new(Vec::new()));
    let sink = shown.clone();
    let notice: RequestListenerNoticeSink = Arc::new(move |kind| sink.lock().unwrap().push(kind));
    let reply = answer_with_notice(&mut host, request(LuaMode::Script(ScriptMode::EditOutput), Value::Text(Text::from_str("a", &budget).unwrap())),
        Context { owner: "char-b", triggers: &triggers, records: Records::Snapshot(&one_row()), cancellation: &Cancellation::default(), budget: &budget },
        Some(&notice), false).unwrap();
    assert!(matches!(&reply, HostReply::Lua(LuaReply { value, .. }) if text_of(value) == Some("edited")), "{reply:?}");
    assert_eq!(shown.lock().unwrap().as_slice(), [RequestListenerNotice::Error {
        message: "the Lua engine crashed while it ran the script".into(), script: Some("first".into()) }]);
}

#[test]
fn an_engine_says_why_it_ended_in_few_words() {
    let outcome = broken(&mut host(), ending(|_| Ok(Outcome::Stopped("x".repeat(1 << 20)))), false).0.unwrap();
    assert!(matches!(&outcome.status, CallStatus::Stopped(label) if label.len() == 4096));
}

#[test]
fn a_loop_of_notices_ends_and_a_long_text_names_no_message() {
    let run = |body: &str| {
        let code = format!("function onStart(id) {body} end");
        let (outcome, asked) = handled(&mut host(), &code, false, LuaDeadline::UserStarted, &Cancellation::default());
        (asked.len(), outcome.unwrap().status)
    };
    assert_eq!(run("for _ = 1, 4096 do alertNormal(id, 'x') end"), (4096, CallStatus::Returned));
    assert_eq!(run("for _ = 1, 4097 do alertNormal(id, 'x') end"), (4096, CallStatus::Stopped("lua-too-many-notices".into())));
    assert_eq!(run("reloadChat(id, '12')"), (1, CallStatus::Returned));
    assert_eq!(run("reloadChat(id, string.rep('1', 33))"), (0, CallStatus::Returned));
}

#[test]
fn an_index_too_long_for_the_run_edits_no_message() {
    check_native_failure_keeps_writes("setChat(id, string.rep(' ', 65) .. '0', 'wrong') return value",
        risunest_ir::Limits { max_text_units: 64, ..ir_limits() }, "a value of the script is too large");
}
