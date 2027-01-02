//! How values cross between a script and the app.
use super::*;
use risunest_lua_engine::{js_string_units, Held, HistoryEvent, HistoryReader, HistoryReturn, NumberArgument, PreparedHistory, ScalarReturn, ValueEvent,
    ValueLimits, ValueVisitor, VariableReturn, VariableValue, LIMIT_LABEL, MEMORY_LABEL};
use std::{cell::{Cell, RefCell}, rc::Rc};

fn echo() -> Function { Function::scalars(|mut values| Ok(ScalarReturn::One(values.remove(0)).into())) }

/// Gives back the value of its first argument, and nothing without one.
fn copy() -> Function {
    Function::values(|values| Ok(values.into_iter().next().map_or(VariableReturn::NoValues, VariableReturn::One)))
}

/// Remembers what it was called with.
fn write() -> (Function, Rc<RefCell<Vec<Scalar>>>) {
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = seen.clone();
    (Function::scalars(move |values| { sink.borrow_mut().extend(values); Ok(ScalarReturn::NoValues.into()) }), seen)
}

/// Gives back how a reader of the chat took its number.
fn read(reader: HistoryReader) -> Function {
    Function::history(reader, |asked, rows| {
        rows.text(&match asked {
            PreparedHistory::One(NumberArgument::Value(value)) | PreparedHistory::Recent(NumberArgument::Value(value)) => value.to_string(),
            PreparedHistory::One(NumberArgument::Invalid) | PreparedHistory::Recent(NumberArgument::Invalid) => "coercion-error".into(),
            PreparedHistory::Full => "all".into(),
        });
        Ok(HistoryReturn::Written)
    })
}

fn boolean(value: bool) -> Result<VariableReturn, String> {
    Ok(VariableReturn::One(VariableValue::scalar(Scalar::Boolean(value), ValueLimits::default())))
}

pub fn scalars_cross_as_js_numbers_and_texts(engine: &dyn Engine) {
    let wide = Function::scalars(|values| Ok(ScalarReturn::One(Scalar::Number(match &values[0] {
        Scalar::String(key) if key == "edge" => 9_223_372_036_854_775_808.0,
        Scalar::String(key) if key == "mod" => 18_446_744_073_709_551_616.0,
        Scalar::String(key) if key == "tail" => 18_446_744_073_709_555_712.0,
        _ => -18_446_744_073_709_555_712.0,
    })).into()));
    let nothing = Function::scalars(|_| Ok(ScalarReturn::NoValues.into()));
    // A text that Lua gets back ends at its first NUL too, so what the app reads needs a look of its own.
    let length = Function::scalars(|values| Ok(ScalarReturn::One(match &values[0] {
        Scalar::String(text) => Scalar::Number(units(text).len() as f64),
        value => value.clone(),
    }).into()));
    assert_eq!(Script::open(engine, vec![("echo", echo()), ("wide", wide), ("nothing", nothing), ("length", length)]).run(r#"function run()
        assert(select('#', nothing()) == 0 and select('#', echo(nil)) == 1 and echo(nil) == null)
        assert(echo(true) == true and echo(false) == false)
        assert(echo(9007199254740993)==9007199254740992)
        assert(math.type(echo(3))=='integer' and math.type(echo(1.5))=='float')
        assert(echo(0/0)~=echo(0/0) and echo(math.huge)==math.huge)
        assert(math.type(echo(-0.0))=='integer' and echo(-0.0)==0)
        assert(wide('edge')==math.mininteger and wide('mod')==0)
        assert(wide('tail')==4096 and wide('negative')==-4096)
        assert(echo('')=='' and echo('한글 🦊')=='한글 🦊' and echo(string.rep('한글 🦊', 100))==string.rep('한글 🦊', 100))
        assert(echo('a'..string.char(0)..'b')=='a' and length('a'..string.char(0)..'b')==1)
        assert(length(string.rep('x',17)..string.char(0)..'b')==17 and length('한글 🦊')==5)
        assert(echo(string.char(239,187,191)..'x')==utf8.char(65279)..'x')
        assert(echo(string.char(239,187,191)..string.rep('x',17))==string.rep('x',17))
        assert(echo(string.char(194))==utf8.char(128))
        assert(echo(string.char(226,130))==utf8.char(8320))
        assert(echo(string.char(226,0,130))==utf8.char(8194))
        assert(echo(string.rep('x',17)..string.char(255))==string.rep('x',17)..utf8.char(65533))
        assert(echo(string.char(237,160,128))==utf8.char(65533))
        assert(echo(string.char(237)..' a')==utf8.char(65533))
        return true
    end"#), done());
}

pub fn a_text_cut_inside_a_character_reads_as_the_page_reads_it(engine: &dyn Engine) {
    let corpus: serde_json::Value = serde_json::from_str(include_str!("../../../../tests/fixtures/lua/native-values-cases.json")).unwrap();
    let mut texts = vec![b"\xc2".to_vec(), b"\xe2\x82".to_vec(), b"\xe2\x00\x82".to_vec()];
    for case in corpus["unknownTails"].as_array().unwrap() {
        let bytes = case["bytes"].as_array().unwrap().iter().map(|value| value.as_u64().unwrap() as u8).collect::<Vec<_>>();
        assert_eq!(js_string_units(&bytes), [0xfffd]);
        texts.extend([[b"a".as_slice(), &bytes].concat(), bytes]);
    }
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = seen.clone();
    let keep = Function::values(move |values| { sink.borrow_mut().extend(values.iter().map(|value| value.text_units().map(<[u16]>::to_vec))); Ok(VariableReturn::NoValues) });
    let calls = texts.iter().map(|text| format!("keep(string.char({}))", text.iter().map(u8::to_string).collect::<Vec<_>>().join(",")));
    let source = format!("function run() {} return true end", calls.collect::<Vec<_>>().join(" "));
    assert_eq!(Script::open(engine, vec![("keep", keep)]).run(&source), done());
    assert_eq!(*seen.borrow(), texts.iter().map(|text| Some(js_string_units(text))).collect::<Vec<_>>());
}

pub fn numbers_of_a_reader_follow_js(engine: &dyn Engine) {
    assert_eq!(Script::open(engine, vec![("read", read(HistoryReader::Recent))]).run(r#"function run()
        assert(read()== '0' and read(nil,nil)=='0' and read(nil,0/0)=='0')
        assert(read(nil,'bad')=='NaN' and read(nil,{})=='NaN')
        assert(read(nil,true)=='1' and read(nil,false)=='0' and read(nil,'  +2e0  ')=='2')
        assert(read(nil,{'0x2'})=='2' and read(nil,{{'0b10'}})=='2')
        assert(read(nil,'-0x2')=='NaN' and read(nil,'0o2')=='2')
        assert(read(nil,'0x20000000000001')=='9007199254740992')
        assert(read(nil,'0x20000000000003')=='9007199254740996')
        local cycle={}; cycle[1]=cycle; assert(read(nil,cycle)=='0')
        assert(read(nil,{toString=false})=='coercion-error')
        assert(read(nil,{valueOf=false})=='NaN')
        assert(read(nil,string.char(237,160,128))=='NaN')
        return true
    end"#), done());
}

pub fn a_reader_looks_at_all_its_arguments(engine: &dyn Engine) {
    assert_eq!(Script::open(engine, vec![("read", read(HistoryReader::Recent)), ("all", read(HistoryReader::Full))]).run(r#"function run()
        assert(all() == 'all')
        assert(not pcall(read,function() end,2))
        assert(not pcall(read,nil,2,function() end))
        assert(not pcall(read,nil,{valueOf=function() end}))
        assert(read(nil,{__proto__=function() end})=='NaN')
        assert(read(nil,{__proto__={toString=false}})=='NaN')
        local calls=0
        local key=setmetatable({}, {__tostring=function() calls=calls+1; return 'x' end})
        assert(read(nil,{[key]=2})=='NaN' and calls==2)
        return true
    end"#), done());
}

pub fn large_arguments_end_the_script(engine: &dyn Engine) {
    let wide = ValueLimits { depth: 64, nodes: 4096, utf8_bytes: 1 << 20 };
    for (tight, body) in [
        (ValueLimits { nodes: 32, ..wide }, "local t={} for i=1,100 do t[i]=i end read(nil,t)"),
        (ValueLimits { depth: 3, ..wide }, "local nodes={{}} for i=2,8 do nodes[i]={nodes[i-1]} end read(nil,nodes)"),
        (ValueLimits { depth: 3, ..wide }, "local nodes={{}} local root={{__proto__=nodes[1]}} for i=2,8 do nodes[i]={nodes[i-1]}
            root[i]={__proto__=nodes[i]} end root[9]=nodes[8] all(nil,root)"),
        (ValueLimits { nodes: 48, ..wide }, "local leaf={'2'} local a={leaf,leaf} local b={a,a} read(nil,{b,b})"),
        (ValueLimits { depth: 3, ..wide }, "copy({{{{{{}}}}}})"),
        (ValueLimits { utf8_bytes: 4096, ..wide }, "copy(string.rep('x', 8192))"),
    ] {
        for (values, expected) in [(wide, done()), (tight, Outcome::Stopped(LIMIT_LABEL.into()))] {
            let (write, seen) = write();
            let functions = vec![("write", write), ("copy", copy()), ("read", read(HistoryReader::Recent)), ("all", read(HistoryReader::Full))];
            let mut script = Script::with(engine, functions, With { limits: Limits { values, ..Limits::default() }, ..With::default() });
            // The script cannot go on past a limit, and what it did before stays.
            assert_eq!(script.run(&format!("function run() write('before') pcall(function() {body} end) write('after') return true end")), expected, "{body}");
            assert_eq!(seen.borrow().first(), Some(&text("before")));
            assert_eq!(seen.borrow().len(), if expected == done() { 2 } else { 1 }, "{body}");
        }
    }
}

pub fn tables_keep_their_shape_and_are_copies(engine: &dyn Engine) {
    let pending = Rc::new(RefCell::new(None::<VariableValue>));
    let (put, get) = (pending.clone(), pending);
    let put = Function::values(move |values| { *put.borrow_mut() = values.into_iter().next(); Ok(VariableReturn::NoValues) });
    let get = Function::values(move |_| Ok(VariableReturn::One(get.borrow().as_ref().unwrap().clone())));
    assert_eq!(Script::open(engine, vec![("put", put), ("get", get)]).run(r#"function run()
        local shared={n=1}
        local input={a=shared,b=shared,values={0/0,math.huge,-math.huge}}
        put(input)
        input.a.n=2
        local first=get()
        assert(first.a==first.b and first.a.n==1)
        assert(type(first.values[1])=='number' and first.values[1]~=first.values[1])
        assert(first.values[2]==math.huge and first.values[3]==-math.huge)
        first.a.n=7
        local second=get()
        assert(second.a==second.b and second.b.n==1 and first~=second)
        return true
    end"#), done());
}

pub fn prototypes_are_read_and_not_copied(engine: &dyn Engine) {
    struct Keys(Vec<String>);
    impl ValueVisitor for Keys {
        fn visit(&mut self, event: ValueEvent<'_>) -> Result<(), String> {
            if let ValueEvent::Key(key) = event { self.0.push(String::from_utf16(key).unwrap()); }
            Ok(())
        }
    }
    let own = Function::values(|values| {
        let value = values.into_iter().next().unwrap();
        let mut keys = Keys(Vec::new());
        value.visit_own(&mut keys)?;
        assert_eq!(keys.0, ["own"]);
        Ok(VariableReturn::One(value))
    });
    let has = Function::values(|values| boolean(values[0].has_nonnull_property("var")?));
    let has_near = Function::values(|values| {
        let mut remaining = 2_usize;
        boolean(values[0].has_nonnull_property_checked("var", || {
            remaining = remaining.checked_sub(1).ok_or("query work limit")?;
            Ok(())
        })?)
    });
    assert_eq!(Script::open(engine, vec![("own", own), ("has", has), ("hasNear", has_near)]).run(r#"function run()
        local value=own({own=1,__proto__={inherited='yes'}})
        assert(value.own==1 and value.inherited=='yes' and value.__proto__==nil)
        assert(has({var={}}) and has({__proto__={var={}}}) and has({var=false,__proto__={var={}}}))
        assert(not has({var=null,__proto__={var={}}}))
        assert(not has({__proto__={var=null}}))
        assert(not has({child={var={}}}))
        local chain={var={}}
        for i=1,32 do chain={__proto__=chain} end
        assert(has(chain))
        local ok,err=pcall(hasNear,chain)
        assert(not ok and tostring(err):find('query work limit',1,true))
        return true
    end"#), done());
}

pub fn null_is_the_page_s_null(engine: &dyn Engine) {
    assert_eq!(Script::open(engine, vec![("copy", copy()), ("echo", echo())]).run(r#"function run()
        local original=null
        null=false
        assert(copy(nil)==original and type(copy(nil))=='userdata' and tostring(copy(nil))=='null')
        assert(copy(original)==original and echo(original)==original)
        assert(copy()==nil and select('#',copy())==0)
        local array=copy({original,{flag=original}})
        assert(array[1]==original and array[2].flag==original)
        return true
    end"#), done());
}

pub fn an_error_in_a_key_can_be_caught(engine: &dyn Engine) {
    let (write, seen) = write();
    let functions = vec![("write", write), ("copy", copy()), ("read", read(HistoryReader::Recent))];
    // A script may raise the very words an engine ends with.
    assert_eq!(Script::open(engine, functions).run(r#"function run()
        for _,message in ipairs({'bad key','lua-host-limit','lua-memory','values input byte limit exceeded'}) do
            local key=setmetatable({}, {__tostring=function() write('before');error(message) end})
            for _,call in ipairs({function() copy({[key]=1}) end, function() read(nil,{[key]=1}) end}) do
                local ok,err=pcall(call)
                assert(not ok and tostring(err):find(message,1,true))
            end
        end
        return copy({after='kept'}).after=='kept'
    end"#), done());
    assert_eq!(*seen.borrow(), vec![text("before"); 8]);
}

pub fn the_app_admits_what_it_holds(engine: &dyn Engine) {
    struct Held { used: Rc<Cell<usize>>, bytes: usize }
    impl Drop for Held { fn drop(&mut self) { self.used.set(self.used.get() - self.bytes); } }
    for (call, limit) in ["take, {string.rep('x', 200000)}", "give"].into_iter().flat_map(|call| [(call, usize::MAX), (call, 100_000)]) {
        let expected = if limit == usize::MAX { done() } else { Outcome::Stopped("no room".into()) };
        let (used, most) = (Rc::new(Cell::new(0_usize)), Rc::new(Cell::new(0_usize)));
        let (own, high) = (used.clone(), most.clone());
        let services = Services { reserve: Box::new(move |bytes| {
            let next = own.get().checked_add(bytes).filter(|next| *next <= limit).ok_or("no room")?;
            own.set(next);
            high.set(high.get().max(next));
            Ok(Box::new(Held { used: own.clone(), bytes }))
        }), ..Services::default() };
        let (write, seen) = write();
        let take = Function::values(|_| Ok(VariableReturn::NoValues));
        let give = Function::values(|_| Ok(VariableReturn::One(VariableValue::scalar(text(&"x".repeat(200_000)), ValueLimits::default()))));
        let mut script = Script::with(engine, vec![("write", write), ("take", take), ("give", give)], With { services, ..With::default() });
        assert_eq!(script.run(&format!("function run() write('before') pcall({call}) write('after') return true end")), expected, "{call}");
        assert_eq!(seen.borrow().len(), if limit == usize::MAX { 2 } else { 1 });
        assert!(limit != usize::MAX || most.get() >= 200_000, "{}", most.get());
        drop(script);
        assert_eq!(used.get(), 0);
    }
}

pub fn results_too_large_for_the_memory_end_the_script(engine: &dyn Engine) {
    let large = || "x".repeat(6 << 20);
    let rows = |row: String| ("__fullValues", Function::history(HistoryReader::Full, move |_, rows| {
        let _ = rows.emit(HistoryEvent::Array(0)) && (0..(6 << 20) / row.len()).all(|_| rows.emit(HistoryEvent::Text(&row)));
        Ok(HistoryReturn::Written)
    }));
    for (name, function) in [
        ("large", Function::scalars(move |_| Ok(ScalarReturn::One(Scalar::String(large())).into()))),
        ("large", Function::values(move |_| Ok(VariableReturn::One(VariableValue::scalar(Scalar::String(large()), ValueLimits::default()))))),
        ("large", Function::history(HistoryReader::Full, move |_, rows| { rows.text(&large()); Ok(HistoryReturn::Written) })),
        rows("x".repeat(100)),
        rows("x".repeat(1 << 20)),
    ] {
        let (write, seen) = write();
        let limits = Limits { memory_bytes: 4 << 20, values: ValueLimits { utf8_bytes: 64 << 20, ..ValueLimits::default() }, ..Limits::default() };
        let mut script = Script::with(engine, vec![("write", write), ("large", function)], With { limits, ..With::default() });
        assert_eq!(script.run(&format!("function run() write('before') pcall({name}) write('after') return true end")), Outcome::Stopped(MEMORY_LABEL.into()));
        assert_eq!(*seen.borrow(), [text("before")]);
    }
}

pub fn keys_compare_as_js_does(engine: &dyn Engine) {
    let at = |values: &[VariableValue], index: usize| values.get(index).cloned().unwrap_or_else(|| VariableValue::undefined(ValueLimits::default()));
    let previous = RefCell::new(None::<VariableValue>);
    let functions = vec![
        ("keySame", Function::values(move |values| boolean(at(&values, 0).same_value_zero(&at(&values, 1))))),
        ("valueSame", Function::values(move |values| boolean(at(&values, 0) == at(&values, 1)))),
        ("sameAsBefore", Function::values(move |values| {
            let key = values.into_iter().next().unwrap();
            boolean(previous.replace(Some(key.clone())).is_some_and(|old| old.same_value_zero(&key)))
        })),
    ];
    assert_eq!(Script::open(engine, functions).run(r#"function run()
        assert(keySame(0/0,0/0) and not valueSame(0/0,0/0))
        assert(keySame(0,-0.0) and valueSame(0,-0.0))
        assert(not keySame(7,'7') and not keySame(false,'false') and not keySame(false,0))
        assert(keySame() and keySame(nil,nil) and not keySame(nil))
        local key={nested={'value'}}
        assert(not keySame(key,key) and not valueSame(key,key))
        assert(not sameAsBefore(key) and not sameAsBefore(key))
        local unit=string.char(237,160,128)
        assert(keySame(unit,unit) and valueSame(unit,unit) and not keySame(unit,utf8.char(65533)))
        return true
    end"#), done());
}

// Also shows that what a function holds goes when its runtime closes.
pub fn texts_keep_their_units(engine: &dyn Engine) {
    let held = Rc::new(());
    let (owner, lease) = (held.clone(), held.clone());
    let give = |units: Vec<u16>| Function::values(move |_| Ok(VariableReturn::One(VariableValue::text(units.clone(), ValueLimits::default()))));
    let half = Function::values(move |values| {
        let _ = &owner;
        assert_eq!(values[0].text_units(), Some([0xd800].as_slice()));
        Ok(VariableReturn::One(VariableValue::text(vec![0xd800], ValueLimits::default())))
    });
    let long = Function::scalars(move |_| Ok(Held { value: ScalarReturn::One(text(&"retained".repeat(4096))), lease: Some(Box::new(lease.clone())) }));
    let mut script = Script::open(engine, vec![("half", half), ("pair", give(vec![0xd83d, 0xde00])), ("nfd", give(vec![101, 769])), ("long", long)]);
    assert_eq!(script.run(r#"function run()
        local value=half(string.char(237,160,128))
        assert(#value==4 and string.byte(value,1)==240 and string.byte(value,2)==144
            and string.byte(value,3)==128 and string.byte(value,4)==128)
        assert(pair()==utf8.char(128512))
        assert(nfd()=='e' .. utf8.char(769))
        return long()==string.rep('retained',4096)
    end"#), done());
    assert_eq!(Rc::strong_count(&held), 3);
    drop(script);
    assert_eq!(Rc::strong_count(&held), 1);
}
