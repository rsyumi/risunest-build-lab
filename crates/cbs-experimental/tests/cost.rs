// What a run allocates, counted for the thread that runs it.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use risunest_cbs_experimental::cbs::processor::{Character, Database, Processor, Snapshot, Source};
use risunest_ir::rng::Tape;
use risunest_ir::stage::{StageError, TextContext, TextProcessor};
use risunest_ir::{Budget, Limits, Text};

struct Counting;
thread_local! {
    // Bytes held, the most held at once, and all bytes ever asked for.
    static HELD: Cell<(isize, isize, usize)> = const { Cell::new((0, 0, 0)) };
}
fn count(freed: usize, taken: usize) {
    let _ = HELD.try_with(|held| {
        let (now, peak, total) = held.get();
        let now = now - freed as isize + taken as isize;
        held.set((now, peak.max(now), total + taken));
    });
}
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 { count(0, layout.size()); System.alloc(layout) }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) { count(layout.size(), 0); System.dealloc(at, layout) }
    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 { count(layout.size(), size); System.realloc(at, layout, size) }
}
#[global_allocator]
static COUNTING: Counting = Counting;

const TEXT_UNITS: usize = 1 << 20;

// The result with the most bytes the run held at once and all it asked for.
fn run(source: &str) -> (Result<(usize, usize), StageError>, usize, usize) {
    let limits = Limits { max_owned_bytes: 1 << 26, max_json_bytes: 1 << 20, max_text_units: TEXT_UNITS, max_values: 1 << 16, max_depth: 64, max_work: 1 << 28 };
    let budget = Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
    let database = Database { character: Some(Character::default()), ..Database::default() };
    let snapshot = Snapshot { source: Source::Database(Box::new(database)), ..Snapshot::default() };
    let mut processor = Processor::new(snapshot, Tape::new(Vec::new()));
    let input = Text::from_str(source, &budget).unwrap();
    let context = TextContext { run_var: true, ..TextContext::default() };
    let (before, _, asked) = HELD.get();
    HELD.set((before, before, asked));
    let result = processor.process(&input, &context, &budget).map(|output| (output.text.len_units(), output.effects.len()));
    let (_, peak, total) = HELD.get();
    (result, (peak - before) as usize, total - asked)
}

#[test]
fn a_list_takes_memory_with_the_text_limit_and_not_with_its_length() {
    // Texts at the limit with as many elements as they can hold, which take 12 MiB and more as a list of slices.
    let pieces = "a".repeat(TEXT_UNITS - 100);
    let list = format!("[{}1]", "1,".repeat((TEXT_UNITS - 100) / 2));
    let sections = "\u{a7}".repeat(TEXT_UNITS - 100);
    let mut sources = vec![format!("{{{{split::{pieces}::a}}}}"), format!("{{{{split::{pieces}::}}}}"), format!("{{{{replace::{pieces}::a::}}}}"),
        format!("{{{{#when{}}}}}y{{{{/when}}}}", "::".repeat(TEXT_UNITS / 2 - 100))];
    for list in [&list, &sections] {
        for tag in ["arraypush::L::x", "arraypop::L", "arrayshift::L", "arraysplice::L::1::1::x", "arrayassert::L::1::x", "filter::L", "join::L::",
            "spread::L", "any::L", "sum::L", "arrayelement::L::1", "range::L", "random::L"] {
            sources.push(format!("{{{{{}}}}}", tag.replace('L', list)));
        }
        sources.push(format!("{{{{#each {list} as x}}}}{{{{/each}}}}"));
    }
    for source in sources {
        let (result, peak, _) = run(&source);
        let tag = source.chars().take(24).collect::<String>();
        assert!(peak < 11 * TEXT_UNITS, "{tag}: {peak} bytes, {result:?}");
    }
}

#[test]
fn writing_a_variable_again_keeps_one_value() {
    let value = "v".repeat(TEXT_UNITS / 4);
    let (result, peak, _) = run(&format!("{{{{settempvar::t::{value}}}}}{}", "{{setvar::a::{{gettempvar::t}}}}".repeat(64)));
    assert_eq!(result, Ok((0, 1)));
    assert!(peak < 8 * TEXT_UNITS, "{peak} bytes");
}

#[test]
fn nested_objects_that_change_their_order_cost_with_their_size() {
    for open in ["{\"1\":0,\"0\":", "{\"a\":0,\"a\":"] {
        let cost = |depth: usize| {
            let (result, _, total) = run(&format!("{{{{arraypush::[{}0{}]::x}}}}", open.repeat(depth), "} ".repeat(depth)));
            assert!(result.unwrap().0 > depth);
            total
        };
        let (one, two) = (cost(4_000), cost(8_000));
        assert!(two < 3 * one, "{open}: {one} bytes, then {two}");
    }
}
