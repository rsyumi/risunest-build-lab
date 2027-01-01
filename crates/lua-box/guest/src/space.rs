//! The allocator of the guest. An idle engine puts its free areas aside, so that the app can give their pages back to the
//! system. They come back one by one when there is no other space.
use std::{alloc::{GlobalAlloc, Layout, System}, cell::UnsafeCell};

extern "C" {
    /// Tells the app of an area that nobody uses, or asks for it back. What is in it is lost. The answer is 0 when the app
    /// has done nothing.
    fn box_aside(start: *mut u8, count: usize, back: u32) -> u32;
}

/// The areas are powers of two, from 64 KiB to 64 MiB.
const SHIFTS: std::ops::RangeInclusive<u32> = 16..=26;
const MOST: usize = 64;
/// What the allocator may need around an allocation.
const AROUND: usize = 64;

#[derive(Clone, Copy)]
struct Area { start: *mut u8, shift: u32 }
impl Area { fn layout(self) -> Layout { layout(self.shift) } }
fn layout(shift: u32) -> Layout { Layout::from_size_align(1 << shift, 8).expect("the size of an area") }

struct Aside { areas: [Area; MOST], count: usize }
struct Space(UnsafeCell<Aside>);
// The guest has one thread, and nothing that runs inside one of these functions comes back to them.
unsafe impl Sync for Space {}

#[global_allocator]
static SPACE: Space = Space(UnsafeCell::new(Aside { areas: [Area { start: std::ptr::null_mut(), shift: 0 }; MOST], count: 0 }));

impl Aside {
    fn put(&mut self) {
        for shift in SHIFTS.rev() {
            while self.count < MOST {
                let area = Area { start: unsafe { System.alloc(layout(shift)) }, shift };
                if area.start.is_null() { break; }
                if unsafe { box_aside(area.start, 1 << shift, 0) } == 0 {
                    unsafe { System.dealloc(area.start, area.layout()) };
                    return;
                }
                self.areas[self.count] = area;
                self.count += 1;
            }
        }
    }

    /// Takes back the smallest area with so much space, or else the largest. Two that touch are one afterwards.
    fn back(&mut self, bytes: usize) -> bool {
        let fits = |area: &Area| 1 << area.shift >= bytes.saturating_add(AROUND);
        let areas = self.areas[..self.count].iter().copied().enumerate();
        let Some((at, area)) = areas.clone().filter(|(_, area)| fits(area)).min_by_key(|(_, area)| area.shift)
            .or_else(|| areas.max_by_key(|(_, area)| area.shift)) else { return false };
        if unsafe { box_aside(area.start, 1 << area.shift, 1) } == 0 { return false; }
        self.count -= 1;
        self.areas[at] = self.areas[self.count];
        unsafe { System.dealloc(area.start, area.layout()) };
        true
    }
}

/// Puts aside what is free.
pub(super) fn put_aside() { unsafe { (*SPACE.0.get()).put() } }

impl Space {
    #[cold]
    unsafe fn again(&self, bytes: usize, mut allocate: impl FnMut() -> *mut u8) -> *mut u8 {
        while (*self.0.get()).back(bytes) {
            let start = allocate();
            if !start.is_null() { return start; }
        }
        std::ptr::null_mut()
    }
}

unsafe impl GlobalAlloc for Space {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let start = System.alloc(layout);
        if start.is_null() { self.again(layout.size(), || System.alloc(layout)) } else { start }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let start = System.alloc_zeroed(layout);
        if start.is_null() { self.again(layout.size(), || System.alloc_zeroed(layout)) } else { start }
    }
    unsafe fn realloc(&self, old: *mut u8, layout: Layout, bytes: usize) -> *mut u8 {
        let start = System.realloc(old, layout, bytes);
        if start.is_null() { self.again(bytes, || System.realloc(old, layout, bytes)) } else { start }
    }
    unsafe fn dealloc(&self, start: *mut u8, layout: Layout) { System.dealloc(start, layout); }
}
