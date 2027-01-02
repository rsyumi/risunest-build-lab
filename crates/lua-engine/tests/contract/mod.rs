//! What every Lua engine does for the app and for the scripts, as tests. An engine's own crate takes this folder in as
//! `#[macro_use] mod contract` and calls `contract_tests!` with its engine.
pub mod calls;
pub mod functions;
pub mod json;
pub mod promises;
pub mod values;
use risunest_lua_engine::{Call, Cancellation, Engine, Function, Limits, MemoryBudget, Outcome, Runtime, Scalar, Services, Setup};
use std::{sync::{atomic::{AtomicUsize, Ordering}, Arc}, time::Duration};

macro_rules! contract_tests {
    ($engine:expr) => {
        contract_tests!($engine, calls: globals_stay_and_an_error_leaves_the_runtime_open, a_handler_gives_its_first_result,
            a_listener_gives_its_text, a_script_is_stopped_wherever_it_stays, a_wait_of_the_app_takes_no_time_from_the_script,
            a_source_is_refused_before_it_runs, the_compiler_says_what_it_refuses, a_panic_of_the_app_is_told_whatever_the_script_does,
            memory_ends_a_script_wherever_it_could_catch_the_error, garbage_makes_room_for_a_long_text,
            shared_memory_is_bounded_and_comes_back, what_packs_a_script_follows_the_setup, modules_and_the_clock_come_from_the_app);
        contract_tests!($engine, functions: a_protected_decline_ends_the_script_at_once, a_raised_message_can_be_caught,
            replies_share_the_timer_queue_and_settle_by_number, an_interaction_can_throw_or_refuse_after_it_read_its_arguments,
            a_script_gives_way_while_a_call_is_open, a_source_ends_with_the_answers_to_the_calls_it_left_open, a_cancelled_wait_ends_the_script,
            an_error_arrives_through_all_that_stands_between, lists_obey_one_byte_budget_after_the_key_check, an_async_text_stops_the_clock);
        contract_tests!($engine, values: scalars_cross_as_js_numbers_and_texts, a_text_cut_inside_a_character_reads_as_the_page_reads_it,
            numbers_of_a_reader_follow_js, a_reader_looks_at_all_its_arguments, large_arguments_end_the_script,
            tables_keep_their_shape_and_are_copies, prototypes_are_read_and_not_copied, null_is_the_page_s_null,
            an_error_in_a_key_can_be_caught, the_app_admits_what_it_holds, results_too_large_for_the_memory_end_the_script,
            keys_compare_as_js_does, texts_keep_their_units);
        contract_tests!($engine, json: the_engine_answers_ordinary_json_as_the_library_does, the_library_gets_all_other_json,
            json_by_chance_is_the_same, what_a_script_replaced_reaches_the_library, a_finalizer_can_change_what_is_encoded,
            a_finalizer_can_decode_in_a_decode, a_long_json_call_stops_in_its_middle, json_takes_no_more_memory_than_the_library,
            a_circle_behind_a_long_text_can_be_caught);
        contract_tests!($engine, promises: values_and_promises_act_as_the_recorded_scripts_did);
    };
    ($engine:expr, $part:ident: $($name:ident),*) => { $(#[test] fn $name() { contract::$part::$name($engine); })* };
}

pub const TIME: Duration = Duration::from_secs(20);

pub fn units(text: &str) -> Vec<u16> { text.encode_utf16().collect() }

pub fn text(value: &str) -> Scalar { Scalar::String(value.into()) }

/// An open runtime, and short ways to run it.
pub struct Script(pub Box<dyn Runtime>);

#[derive(Default)]
pub struct With {
    pub limits: Limits,
    pub services: Services,
    pub memory: Option<Arc<dyn MemoryBudget>>,
    pub modules: &'static [(&'static str, &'static str)],
}

/// Shared memory with a limit that a test can move.
#[derive(Default)]
pub struct Room { pub used: AtomicUsize, pub limit: AtomicUsize }

impl Room {
    pub fn used(&self) -> usize { self.used.load(Ordering::Relaxed) }
}

impl MemoryBudget for Room {
    fn try_reserve(&self, bytes: usize) -> bool {
        let limit = self.limit.load(Ordering::Relaxed);
        self.used.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| used.checked_add(bytes).filter(|used| *used <= limit)).is_ok()
    }
    fn release(&self, bytes: usize) { self.used.fetch_sub(bytes, Ordering::Relaxed); }
}

impl Script {
    pub fn open(engine: &dyn Engine, functions: Vec<(&str, Function)>) -> Self { Self::with(engine, functions, With::default()) }

    pub fn with(engine: &dyn Engine, functions: Vec<(&str, Function)>, with: With) -> Self {
        let With { limits, services, memory, modules } = with;
        Self(engine.open(Setup { limits, memory, modules, functions, packed: false, services }).unwrap())
    }

    pub fn load(&mut self, source: &str) {
        assert_eq!(self.0.run(Call::Source(source), TIME, &Cancellation::default()), Ok(Outcome::Loaded));
    }

    pub fn call(&mut self, name: &str, arguments: &[&str]) -> Outcome {
        let arguments = arguments.iter().map(|argument| units(argument)).collect::<Vec<_>>();
        let arguments = arguments.iter().map(Vec::as_slice).collect::<Vec<_>>();
        self.0.run(Call::Handler { name: &units(name), arguments: &arguments }, TIME, &Cancellation::default()).unwrap()
    }

    /// Loads `source` and calls its function `run`.
    pub fn run(&mut self, source: &str) -> Outcome {
        self.load(source);
        self.call("run", &[])
    }
}

pub fn done() -> Outcome { Outcome::Handler(Scalar::Boolean(true)) }
