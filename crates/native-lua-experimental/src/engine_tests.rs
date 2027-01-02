//! [`NATIVE`] against the contract, and what only this engine has.
use super::*;
use risunest_lua_engine::{About, Call, Engine, Error, Function, Outcome, Setup, VariableReturn};

#[macro_use]
#[path = "../../lua-engine/tests/contract/mod.rs"]
mod contract;

contract_tests!(NATIVE);

/// The entry for a build inside walls of its own.
struct Packed;

impl Engine for Packed {
    fn about(&self) -> About { About { isolated: true, bytecode: true, ..NATIVE.about() } }
    fn open(&self, setup: Setup<'_>) -> Result<Box<dyn risunest_lua_engine::Runtime>, Error> {
        open_packed(setup).map(|runtime| Box::new(runtime) as _)
    }
    fn check_syntax(&self, chunk: &[u8]) -> Result<Option<Vec<u8>>, Error> { NATIVE.check_syntax(chunk) }
}

#[test]
fn the_entry_for_packed_scripts_keeps_to_the_setup() { contract::calls::what_packs_a_script_follows_the_setup(&Packed); }

fn finish(runtime: &mut Runtime) -> Step {
    for _ in 0..1_000_000 {
        let step = runtime.step();
        if step != Step::Suspended { return step; }
    }
    panic!("Wasmoon profile test did not finish within its bound of yields");
}

#[test]
fn the_catching_functions_name_their_argument_errors_as_the_standard_ones_do() {
    let source = "local messages = {}
        for _, call in ipairs({ function() return pcall() end, function() return xpcall() end,
            function() return coroutine.resume() end, function() return load() end }) do
            local ok, message = pcall(call)
            -- The position names the prelude here.
            messages[#messages + 1] = tostring(ok) .. ' ' .. message:gsub('^.-:%d+: ', '')
        end
        return table.concat(messages, '|')";
    let run = |wasmoon: bool| {
        let mut runtime = Runtime::new(Limits::default()).unwrap();
        if wasmoon { runtime.install_wasmoon_profile(&[]).unwrap(); }
        runtime.start(source, Duration::from_secs(5), Cancellation::default()).unwrap();
        finish(&mut runtime)
    };
    let standard = run(false);
    assert!(matches!(&standard, Step::Complete(Json::String(text)) if text.matches("false bad argument").count() == 4), "{standard:?}");
    assert_eq!(run(true), standard);
}

#[test]
fn card_code_has_no_bytecode_dump_and_a_collect_only_collector() {
    let mut runtime = Runtime::new(Limits::default()).unwrap();
    runtime.start("assert(string.dump == nil)
        for _, option in ipairs({ 'stop', 'restart', 'count', 'step', 'isrunning', 'incremental', 'generational', 'setpause' }) do
            assert(not pcall(collectgarbage, option), option)
        end
        assert(collectgarbage() == 0 and collectgarbage('collect') == 0)", Duration::from_secs(5), Cancellation::default()).unwrap();
    assert_eq!(finish(&mut runtime), Step::Complete(Json::Null));
}

// A key that calls the function again while its table is read shares the allowance of the outer call.
#[test]
fn reentrant_variable_conversion_shares_one_quota_and_releases_its_input_leases() {
    struct Lease { used: Rc<Cell<usize>>, bytes: usize }
    impl Drop for Lease { fn drop(&mut self) { self.used.set(self.used.get() - self.bytes); } }
    let (used, writes) = (Rc::new(Cell::new(0_usize)), Rc::new(Cell::new(0)));
    let (quota, seen) = (used.clone(), writes.clone());
    let services = Services { reserve: Box::new(move |bytes| {
        quota.set(quota.get().checked_add(bytes).filter(|used| *used <= 7000).ok_or("lua-host-limit")?);
        Ok(Box::new(Lease { used: quota.clone(), bytes }))
    }), ..Services::default() };
    let functions = vec![
        ("write", Function::scalars(move |_| { seen.set(seen.get() + 1); Ok(ScalarReturn::NoValues.into()) })),
        ("copy", Function::values(|values| Ok(VariableReturn::One(values.into_iter().next().unwrap())))),
    ];
    let mut runtime = NATIVE.open(Setup { limits: Limits::default(), memory: None, modules: &[], functions, packed: false, services }).unwrap();
    let source = "copy({inner=1}) write('one call fits')
        local key=setmetatable({}, {__tostring=function() copy({inner=1}) return 'key' end})
        pcall(copy,{[key]=1})
        write('after')";
    assert_eq!(runtime.run(Call::Source(source), Duration::from_secs(5), &Cancellation::default()), Ok(Outcome::Stopped("lua-host-limit".into())));
    assert_eq!((writes.get(), used.get()), (1, 0));
}

// Every function of the app runs under a guard. This is a panic that no guard sees.
#[test]
fn a_panic_beside_the_vm_ends_the_runtime() {
    let mut runtime = NATIVE.open(Setup { limits: Limits::default(), memory: None, modules: &[], functions: Vec::new(), packed: false,
        services: Services::default() }).unwrap();
    let mut run = |source| runtime.run(Call::Source(source), Duration::from_secs(5), &Cancellation::default());
    assert_eq!(run("count = 1"), Ok(Outcome::Loaded));
    engine::BREAKS.set(true);
    assert_eq!(run("count = 2"), Err(Error::Panic));
    assert_eq!(run("count = 3"), Ok(Outcome::Terminal(Terminal::Cancelled)));
}
