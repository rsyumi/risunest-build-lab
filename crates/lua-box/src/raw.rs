//! The only unsafe code of the host side: the calls into the shim, the calls back, and the view of the guest's memory.
use super::{host::Host, watch::Stop};
use std::{cell::Cell, ffi::{c_char, c_void, CStr}, ptr::NonNull};

mod ffi {
    use super::{c_char, c_void};
    #[repr(C)]
    pub struct LuaBox { _private: [u8; 0] }
    extern "C" {
        pub static lua_box_full_stack: u32;
        pub fn lua_box_new(host: *const c_void) -> *mut LuaBox;
        pub fn lua_box_start(own: *mut LuaBox) -> u32;
        pub fn lua_box_alloc(own: *mut LuaBox, count: u32, start: *mut u32) -> u32;
        pub fn lua_box_call(own: *mut LuaBox, operation: u32, count: u32, answer: *mut u64) -> u32;
        pub fn lua_box_memory(own: *mut LuaBox, bytes: *mut usize) -> *mut u8;
        pub fn lua_box_part(own: *mut LuaBox, start: usize, count: usize) -> usize;
        pub fn lua_box_reason(trap: u32) -> *const c_char;
        pub fn lua_box_stop(own: *mut LuaBox);
        pub fn lua_box_close(own: *mut LuaBox);
        #[cfg(test)]
        pub fn lua_box_probe_table(own: *mut LuaBox);
        #[cfg(test)]
        pub fn lua_box_probe_stack() -> usize;
        #[cfg(test)]
        pub fn lua_box_probe_clock(own: *mut LuaBox, out: u32) -> u32;
    }
}

/// The guest stopped with this trap. It may never be entered again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Trap(pub(super) u32);

impl Trap {
    /// Whether the guest used up its part of the stack.
    pub(super) fn is_full_stack(self) -> bool { self.0 == unsafe { ffi::lua_box_full_stack } }

    pub(super) fn reason(self) -> String {
        // The shim has a text for every number.
        unsafe { CStr::from_ptr(ffi::lua_box_reason(self.0)) }.to_string_lossy().into_owned()
    }
}

/// An instance of the guest and what it calls. It stays on its thread.
pub(super) struct Guest {
    raw: NonNull<ffi::LuaBox>,
    /// From a box. The instance calls the host back through this pointer, so nothing else may own it.
    host: *mut Host,
}

/// The instance as its host functions see it, which run while the guest stands in a call.
#[derive(Clone, Copy)]
pub(super) struct Entered(NonNull<ffi::LuaBox>);

/// Ends a view of the memory also when the code that has it panics.
struct Lent<'a>(&'a Cell<bool>);
impl Drop for Lent<'_> { fn drop(&mut self) { self.0.set(false); } }

impl Guest {
    /// An instance before its first instruction, or `None` without memory for it.
    pub(super) fn new(host: Host) -> Option<Self> {
        let host = Box::into_raw(Box::new(host));
        let Some(raw) = NonNull::new(unsafe { ffi::lua_box_new(host.cast()) }) else {
            drop(unsafe { Box::from_raw(host) });
            return None;
        };
        let guest = Self { raw, host };
        guest.host().guest.set(Some(Entered(raw)));
        Some(guest)
    }

    // It lives as long as this, and nobody takes it mutably before the end.
    pub(super) fn host(&self) -> &Host { unsafe { &*self.host } }
    pub(super) fn entered(&self) -> Entered { Entered(self.raw) }

    /// Gives the guest its memory and runs its constructors.
    pub(super) fn start(&self) -> Result<(), Trap> { self.entered().enter(self.host(), |raw| unsafe { ffi::lua_box_start(raw) }) }

    /// What ends this instance from another thread. It must not outlive the instance.
    pub(super) fn flag(&self) -> Box<dyn Stop> { Box::new(Flag(self.raw)) }

    #[cfg(test)]
    pub(super) fn empty_table(&self) { unsafe { ffi::lua_box_probe_table(self.raw.as_ptr()) } }

    /// Whether the time can be written to an address of the guest.
    #[cfg(test)]
    pub(super) fn time_at(&self, out: u32) -> bool { unsafe { ffi::lua_box_probe_clock(self.raw.as_ptr(), out) == 0 } }
}

impl Drop for Guest {
    fn drop(&mut self) {
        // The watch has the address of the instance until its run ends.
        self.host().run.take();
        // The host is still there and takes the memory back.
        unsafe { ffi::lua_box_close(self.raw.as_ptr()) }
        drop(unsafe { Box::from_raw(self.host) });
    }
}

/// Where the stack of this thread ends. A system may give a thread a larger one than it asked for.
#[cfg(test)]
pub(super) fn end_of_stack() -> usize { unsafe { ffi::lua_box_probe_stack() } }

struct Flag(NonNull<ffi::LuaBox>);
unsafe impl Send for Flag {}
impl Stop for Flag { fn stop(&self) { unsafe { ffi::lua_box_stop(self.0.as_ptr()) } } }

impl Entered {
    /// Runs the guest. Its memory may move meanwhile, so nobody may have a view of it.
    fn enter(self, host: &Host, run: impl FnOnce(*mut ffi::LuaBox) -> u32) -> Result<(), Trap> {
        assert!(!host.lent.get(), "the guest ran while its memory was lent");
        match run(self.0.as_ptr()) { 0 => Ok(()), trap => Err(Trap(trap)) }
    }

    /// Space in the guest for the next message, or 0 when it has no memory left.
    pub(super) fn alloc(self, host: &Host, count: u32) -> Result<u32, Trap> {
        let mut start = 0;
        self.enter(host, |raw| unsafe { ffi::lua_box_alloc(raw, count, &mut start) })?;
        Ok(start)
    }

    /// Lets the guest work on the message in the space it gave last. Gives the start and the length of its answer.
    pub(super) fn call(self, host: &Host, operation: u32, count: u32) -> Result<(u32, u32), Trap> {
        let mut answer = 0;
        self.enter(host, |raw| unsafe { ffi::lua_box_call(raw, operation, count, &mut answer) })?;
        Ok((answer as u32, (answer >> 32) as u32))
    }

    fn view<T>(self, host: &Host, see: impl FnOnce(&mut [u8]) -> T) -> T {
        assert!(!host.lent.replace(true), "the memory of a guest was lent twice");
        let _lent = Lent(&host.lent);
        let mut bytes = 0;
        // The guest stands still, and there is no other view. An instance without memory has no bytes.
        let memory = unsafe {
            match NonNull::new(ffi::lua_box_memory(self.0.as_ptr(), &mut bytes)) {
                Some(start) => std::slice::from_raw_parts_mut(start.as_ptr(), bytes),
                None => &mut [],
            }
        };
        see(memory)
    }

    /// The memory of the guest to read.
    pub(super) fn read<T>(self, host: &Host, see: impl FnOnce(&[u8]) -> T) -> T { self.view(host, |memory| see(memory)) }

    /// Gives the whole pages of a part of the memory back to the system. Gives their bytes, or `None` when the part is not
    /// all there.
    pub(super) fn discard(self, host: &Host, start: u32, count: u32) -> Option<usize> {
        self.write(host, start, count, |_| ())?;
        // The part is there, and nobody has a view of it.
        match unsafe { ffi::lua_box_part(self.0.as_ptr(), start as usize, count as usize) } { usize::MAX => None, bytes => Some(bytes) }
    }

    /// A part of the memory to write, or `None` when it is not all there.
    pub(super) fn write<T>(self, host: &Host, start: u32, count: u32, see: impl FnOnce(&mut [u8]) -> T) -> Option<T> {
        self.view(host, |memory| {
            let start = start as usize;
            memory.get_mut(start..start.checked_add(count as usize)?).map(see)
        })
    }
}

/// The host of a call back. The shim only passes what [`Guest::new`] gave it.
unsafe fn host<'a>(host: *const c_void) -> &'a Host { &*host.cast::<Host>() }

const ENDED: u64 = u64::MAX;

#[no_mangle]
unsafe extern "C" fn lua_box_host_serve(own: *const c_void, id: u32, start: u32, count: u32, out: u32, room: u32) -> u64 {
    host(own).serve(id, (start, count), (out, room)).map_or(ENDED, u64::from)
}
#[no_mangle]
unsafe extern "C" fn lua_box_host_take(own: *const c_void, out: u32, count: u32) -> u32 { u32::from(host(own).take(out, count)) }
#[no_mangle]
unsafe extern "C" fn lua_box_host_aside(own: *const c_void, start: u32, count: u32, back: u32, done: *mut u32) -> u32 {
    let Some(answer) = host(own).aside(start, count, back != 0) else { return 0 };
    *done = u32::from(answer);
    1
}
#[no_mangle]
unsafe extern "C" fn lua_box_host_clock(own: *const c_void, id: u32, nanoseconds: *mut u64) -> u32 {
    let Some(now) = host(own).clock(id) else { return 0 };
    *nanoseconds = now;
    1
}
#[no_mangle]
unsafe extern "C" fn lua_box_host_admit(own: *const c_void, bytes: usize) -> u32 { u32::from(host(own).admit(bytes)) }
#[no_mangle]
unsafe extern "C" fn lua_box_host_refund(own: *const c_void, bytes: usize, unused: u32) { host(own).refund(bytes, unused != 0); }
