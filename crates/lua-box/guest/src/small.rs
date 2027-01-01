//! The allocator of the guest. Blocks of up to 256 bytes come from one list for each size: nearly all that Lua asks for is
//! small, and whoever frees a block names its size. The guest has one thread, and its memory never gets smaller.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;
use std::ptr;

struct Small(UnsafeCell<Lists>);
struct Lists { free: [*mut u8; 17], next: *mut u8, left: usize }
unsafe impl Sync for Small {}
#[global_allocator]
static SMALL: Small = Small(UnsafeCell::new(Lists { free: [ptr::null_mut(); 17], next: ptr::null_mut(), left: 0 }));
const BLOCK: usize = 64 * 1024;

fn class(layout: Layout) -> Option<usize> { (layout.size() <= 256 && layout.align() <= 16).then(|| layout.size().div_ceil(16)) }

unsafe impl GlobalAlloc for Small {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let Some(class) = class(layout) else { return System.alloc(layout) };
        let lists = &mut *self.0.get();
        let first = lists.free[class];
        if !first.is_null() { lists.free[class] = *first.cast(); return first; }
        let size = class * 16;
        if lists.left < size {
            let block = System.alloc(Layout::from_size_align_unchecked(BLOCK, 16));
            if block.is_null() { return block; }
            (lists.next, lists.left) = (block, BLOCK);
        }
        let own = lists.next;
        (lists.next, lists.left) = (own.add(size), lists.left - size);
        own
    }
    unsafe fn dealloc(&self, own: *mut u8, layout: Layout) {
        let Some(class) = class(layout) else { return System.dealloc(own, layout) };
        let lists = &mut *self.0.get();
        *own.cast() = lists.free[class];
        lists.free[class] = own;
    }
    unsafe fn realloc(&self, own: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let next = Layout::from_size_align_unchecked(size, layout.align());
        match (class(layout), class(next)) {
            (None, None) => System.realloc(own, layout, size),
            (before, after) if before == after => own,
            _ => {
                let moved = self.alloc(next);
                if !moved.is_null() { ptr::copy_nonoverlapping(own, moved, layout.size().min(size)); self.dealloc(own, layout); }
                moved
            }
        }
    }
}
