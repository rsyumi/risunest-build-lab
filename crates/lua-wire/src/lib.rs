//! The bytes that the app and a Lua engine outside its memory send each other. Little endian, a length is a `u32`.
//! A reader takes nothing for granted: whatever it meets is a value or [`Malformed`].
mod call;
mod function;
mod value;
pub use call::*;
pub use function::*;
pub use value::*;
use std::marker::PhantomData;

/// Bytes that are not what this crate writes, or more than the reader may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Malformed;
pub type Read<T> = Result<T, Malformed>;

/// Marks the length of a text that is not in the message itself.
const AWAY: u32 = 1 << 31;

/// Writes a message as far as the space reaches, and counts the rest. So one run over a value tells how long its message
/// is, and a second run over the same value writes it.
///
/// Long texts can stay where they are: the message then holds their address, for a reader that sees the memory of the
/// writer. They live as long as `'t`.
pub struct Writer<'t, 's> { space: &'s mut [u8], length: usize, longest: usize, texts: PhantomData<&'t [u8]> }

impl<'t, 's> Writer<'t, 's> {
    /// Writes every text into the message.
    pub fn whole(space: &'s mut [u8]) -> Self { Self::pointing(space, usize::MAX) }

    /// Leaves texts of more than `longest` bytes where they are.
    pub fn pointing(space: &'s mut [u8], longest: usize) -> Self { Self { space, length: 0, longest, texts: PhantomData } }

    /// The length of the message, also of one that did not fit.
    pub fn length(&self) -> usize { self.length }

    fn place(&mut self, count: usize) -> Option<&mut [u8]> {
        let start = self.length;
        self.length = start.saturating_add(count);
        self.space.get_mut(start..self.length)
    }
    fn put(&mut self, bytes: &[u8]) { if let Some(place) = self.place(bytes.len()) { place.copy_from_slice(bytes); } }

    /// What another writer wrote whole.
    pub fn raw(&mut self, message: &[u8]) { self.put(message); }

    pub fn u8(&mut self, value: u8) { self.put(&[value]); }
    pub fn flag(&mut self, value: bool) { self.u8(u8::from(value)); }
    pub fn u32(&mut self, value: u32) { self.put(&value.to_le_bytes()); }
    pub fn i64(&mut self, value: i64) { self.put(&value.to_le_bytes()); }
    pub fn f64(&mut self, value: f64) { self.put(&value.to_le_bytes()); }

    /// A number of things, or a limit. What is too large becomes a number that no reader takes for a count.
    pub fn count(&mut self, value: usize) { self.u32(u32::try_from(value).unwrap_or(u32::MAX)); }

    fn away(&mut self, count: usize, bytes: usize, start: usize) -> bool {
        if bytes <= self.longest { return false; }
        let (Ok(count), Ok(start)) = (u32::try_from(count), u32::try_from(start)) else { return false };
        if count >= AWAY { return false; }
        self.u32(count | AWAY);
        self.u32(start);
        true
    }

    fn here(&mut self, count: usize, bytes: usize) -> Option<&mut [u8]> {
        self.u32(u32::try_from(count).ok().filter(|count| *count < AWAY).unwrap_or(u32::MAX));
        self.place(bytes)
    }

    /// Bytes that stay until the reader is done.
    pub fn bytes(&mut self, value: &'t [u8]) { if !self.away(value.len(), value.len(), value.as_ptr() as usize) { self.copy(value); } }

    /// Bytes that only live now.
    pub fn copy(&mut self, value: &[u8]) { if let Some(place) = self.here(value.len(), value.len()) { place.copy_from_slice(value); } }

    pub fn text(&mut self, value: &'t str) { self.bytes(value.as_bytes()); }

    /// UTF-16 units. Their number counts units.
    pub fn units(&mut self, value: &'t [u16]) {
        let bytes = size_of_val(value);
        if cfg!(target_endian = "little") && self.away(value.len(), bytes, value.as_ptr() as usize) { return; }
        if let Some(place) = self.here(value.len(), bytes) {
            for (to, unit) in place.chunks_exact_mut(2).zip(value) { to.copy_from_slice(&unit.to_le_bytes()); }
        }
    }
}

/// Reads a message, and the memory its writer pointed into. Before it makes a value it takes the bytes of that value from
/// its room, and asks for more when the room is used up.
pub struct Reader<'a> { bytes: &'a [u8], memory: &'a [u8], room: usize, more: Option<&'a dyn Fn(usize) -> Option<usize>>, trusted: bool }

impl<'a> Reader<'a> {
    /// A message whose texts are all in it. What it becomes is not bounded.
    pub fn whole(bytes: &'a [u8]) -> Self { Self { bytes, memory: &[], room: usize::MAX, more: None, trusted: false } }

    /// As [`Reader::whole`], without a look at the texts.
    ///
    /// # Safety
    /// A [`Writer`] wrote the message, so its texts are UTF-8.
    pub unsafe fn trusted(bytes: &'a [u8]) -> Self { Self { trusted: true, ..Self::whole(bytes) } }

    /// `more` gets the bytes that are missing and gives as many or more, or `None`, which ends the reading.
    pub fn pointing(bytes: &'a [u8], memory: &'a [u8], more: &'a dyn Fn(usize) -> Option<usize>) -> Self {
        Self { bytes, memory, room: 0, more: Some(more), trusted: false }
    }

    fn take(&mut self, count: usize) -> Read<&'a [u8]> {
        let (head, rest) = self.bytes.split_at_checked(count).ok_or(Malformed)?;
        self.bytes = rest;
        Ok(head)
    }
    fn array<const N: usize>(&mut self) -> Read<[u8; N]> { self.take(N)?.try_into().map_err(|_| Malformed) }

    pub fn u8(&mut self) -> Read<u8> { Ok(self.array::<1>()?[0]) }
    pub fn flag(&mut self) -> Read<bool> { match self.u8()? { 0 => Ok(false), 1 => Ok(true), _ => Err(Malformed) } }
    pub fn u32(&mut self) -> Read<u32> { self.array().map(u32::from_le_bytes) }
    pub fn i64(&mut self) -> Read<i64> { self.array().map(i64::from_le_bytes) }
    pub fn f64(&mut self) -> Read<f64> { self.array().map(f64::from_le_bytes) }

    fn charge(&mut self, bytes: usize) -> Read<()> {
        if bytes > self.room {
            let missing = bytes - self.room;
            let more = self.more.and_then(|more| more(missing)).filter(|more| *more >= missing).ok_or(Malformed)?;
            self.room = self.room.checked_add(more).ok_or(Malformed)?;
        }
        self.room -= bytes;
        Ok(())
    }
    /// The bytes of a list or text and what its allocation costs beside them.
    fn allocate(&mut self, count: usize, size: usize) -> Read<()> {
        self.charge(count.checked_mul(size).and_then(|bytes| bytes.checked_add(32)).ok_or(Malformed)?)
    }

    /// Reads a list. Each item takes a byte of the message or more, so its length is never more than the message.
    pub fn list<T>(&mut self, mut read: impl FnMut(&mut Self) -> Read<T>) -> Read<Vec<T>> {
        let count = self.u32()? as usize;
        if count > self.bytes.len() { return Err(Malformed); }
        self.allocate(count, size_of::<T>())?;
        let mut list = Vec::with_capacity(count);
        for _ in 0..count { list.push(read(self)?); }
        Ok(list)
    }

    fn part(&mut self, width: usize) -> Read<&'a [u8]> {
        let count = self.u32()?;
        let bytes = ((count & !AWAY) as usize).checked_mul(width).ok_or(Malformed)?;
        if count & AWAY == 0 { return self.take(bytes); }
        let start = self.u32()? as usize;
        self.memory.get(start..start.checked_add(bytes).ok_or(Malformed)?).ok_or(Malformed)
    }

    /// Bytes as they lie there, without a copy.
    pub fn bytes(&mut self) -> Read<&'a [u8]> { self.part(1) }
    pub fn str(&mut self) -> Read<&'a str> {
        let bytes = self.bytes()?;
        if self.trusted { return Ok(unsafe { std::str::from_utf8_unchecked(bytes) }); }
        std::str::from_utf8(bytes).map_err(|_| Malformed)
    }

    pub fn owned_bytes(&mut self) -> Read<Vec<u8>> { let bytes = self.bytes()?; self.allocate(bytes.len(), 1)?; Ok(bytes.to_vec()) }
    pub fn text(&mut self) -> Read<String> { let text = self.str()?; self.allocate(text.len(), 1)?; Ok(text.to_owned()) }
    pub fn units(&mut self) -> Read<Vec<u16>> {
        let bytes = self.part(2)?;
        self.allocate(bytes.len(), 1)?;
        Ok(bytes.chunks_exact(2).map(|unit| u16::from_le_bytes([unit[0], unit[1]])).collect())
    }

    /// Whether the whole message has been read.
    pub fn is_empty(&self) -> bool { self.bytes.is_empty() }
    /// What `read` makes of the whole message. One that goes on after its last value is no message.
    pub fn finish<T>(mut self, read: impl FnOnce(&mut Self) -> Read<T>) -> Read<T> {
        let value = read(&mut self)?;
        if self.is_empty() { Ok(value) } else { Err(Malformed) }
    }
}

#[cfg(test)]
mod tests;
