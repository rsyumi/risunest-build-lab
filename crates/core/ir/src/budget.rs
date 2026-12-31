use std::mem::size_of;
use std::sync::{atomic::{AtomicBool, AtomicUsize, Ordering}, Arc};

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_owned_bytes: usize,
    pub max_json_bytes: usize,
    pub max_text_units: usize,
    pub max_values: usize,
    pub max_depth: usize,
    pub max_work: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Syntax { byte: usize },
    Type { operation: &'static str },
    Limit(&'static str),
    Cancelled,
    Allocation,
    IsolatedUtf16,
    DecoderFinished,
    Invariant(&'static str),
}

#[derive(Debug)]
pub(crate) struct BudgetState {
    pub(crate) limits: Limits,
    cancel: Arc<AtomicBool>,
    owned: AtomicUsize,
    peak: AtomicUsize,
    values: AtomicUsize,
    work: AtomicUsize,
}

/// `work` and `json-values` charges assume one charger at a time: a parse or stringify leases blocks of them ahead of
/// use, so a concurrent one could hit a limit early. Tasks charged in parallel each need their own `Budget`.
#[derive(Debug, Clone)]
pub struct Budget(pub(crate) Arc<BudgetState>);

impl Budget {
    pub fn new(limits: Limits, cancel: Arc<AtomicBool>) -> Result<Self, Error> {
        if limits.max_owned_bytes < Self::context_bytes() || limits.max_json_bytes == 0 || limits.max_text_units == 0
            || limits.max_values == 0 || limits.max_work == 0 || limits.max_depth > 128 {
            return Err(Error::Limit("invalid-limits"));
        }
        Ok(Self(Arc::new(BudgetState { limits, cancel, owned: AtomicUsize::new(Self::context_bytes()), peak: AtomicUsize::new(Self::context_bytes()),
            values: AtomicUsize::new(0), work: AtomicUsize::new(0) })))
    }

    fn add(counter: &AtomicUsize, amount: usize, limit: usize, kind: &'static str) -> Result<usize, Error> {
        counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current|
            current.checked_add(amount).filter(|next| *next <= limit))
            .map(|previous| previous + amount).map_err(|_| Error::Limit(kind))
    }

    pub fn check(&self) -> Result<(), Error> {
        if self.0.cancel.load(Ordering::Relaxed) { Err(Error::Cancelled) } else { Ok(()) }
    }

    pub fn work(&self, amount: usize) -> Result<(), Error> {
        self.check()?;
        Self::add(&self.0.work, amount, self.0.limits.max_work, "work")?;
        Ok(())
    }


    /// Starts another interval of both the work and the JSON value counters on a budget dedicated to sequential calls.
    /// Every previous call, including its metering leases, must have returned. Owned memory and cancellation still
    /// apply; values parsed in an earlier interval and still held are no longer counted, so their holder keeps them
    /// charged as owned bytes.
    pub fn restart_interval(&mut self) -> Result<(), Error> {
        self.check()?;
        self.0.work.store(0, Ordering::Relaxed);
        self.0.values.store(0, Ordering::Relaxed);
        Ok(())
    }

    /// Runs `read` and forgets the work and the JSON values it was charged, for input that a caller reads again each
    /// time instead of holding it. Both limits apply to one call, and owned memory and cancellation as always. No
    /// metering lease may be held.
    pub fn uncounted<T>(&self, read: impl FnOnce() -> T) -> T {
        let (work, values) = (self.0.work.load(Ordering::Relaxed), self.0.values.load(Ordering::Relaxed));
        let result = read();
        self.0.work.store(work, Ordering::Relaxed);
        self.0.values.store(values, Ordering::Relaxed);
        result
    }

    // The reference parser's per-value charge, which `Meter::value` makes in blocks.
    #[cfg(test)]
    pub(crate) fn value(&self) -> Result<(), Error> {
        self.check()?;
        Self::add(&self.0.values, 1, self.0.limits.max_values, "json-values")?;
        Ok(())
    }

    fn charge(&self, bytes: usize) -> Result<Charge, Error> {
        self.check()?;
        // `owned` never exceeds its limit and `peak` never trails `owned`, so an empty charge changes neither.
        if bytes != 0 {
            let owned = Self::add(&self.0.owned, bytes, self.0.limits.max_owned_bytes, "owned-bytes")?;
            self.0.peak.fetch_max(owned, Ordering::Relaxed);
        }
        Ok(Charge { budget: self.clone(), bytes })
    }

    /// The charge a buffer growing from empty by `OwnedString`'s doubling ends with, made at once: its last growth held
    /// `previous` and `capacity` bytes together, the largest total any of its growths held, so that sum alone meets the
    /// limit and the peak. `None` where that growth would pass `max_owned_bytes`; nothing is charged then.
    pub(crate) fn grown(&self, previous: usize, capacity: usize) -> Result<Option<Charge>, Error> {
        self.check()?;
        let Some(held) = previous.checked_add(capacity) else { return Ok(None) };
        let limit = self.0.limits.max_owned_bytes;
        let Ok(before) = self.0.owned.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current|
            current.checked_add(held).filter(|next| *next <= limit).map(|_| current + capacity)) else { return Ok(None) };
        self.0.peak.fetch_max(before + held, Ordering::Relaxed);
        Ok(Some(Charge { budget: self.clone(), bytes: capacity }))
    }

    // Adds `need` or more, up to `block`, to `counter` without passing `limit`; returns the amount added.
    fn lease(counter: &AtomicUsize, need: usize, limit: usize, block: usize) -> Option<usize> {
        let mut taken = 0;
        counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            let available = limit.checked_sub(current)?;
            if need > available { return None; }
            taken = available.min(need.max(block));
            Some(current + taken)
        }).ok().map(|_| taken)
    }

    /// Whether both count the same.
    pub(crate) fn is(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
    pub fn context_bytes() -> usize { size_of::<BudgetState>() + 2 * size_of::<usize>() }
    pub fn reserve_owned(&self, bytes: usize) -> Result<Charge, Error> { self.charge(bytes) }
    pub fn owned_bytes(&self) -> usize { self.0.owned.load(Ordering::Relaxed) }
    pub fn peak_bytes(&self) -> usize { self.0.peak.load(Ordering::Relaxed) }
}

#[derive(Debug)]
pub struct Charge { budget: Budget, bytes: usize }
impl Charge {
    pub(crate) fn budget(&self) -> &Budget { &self.budget }
}
impl Drop for Charge {
    fn drop(&mut self) { if self.bytes != 0 { self.budget.0.owned.fetch_sub(self.bytes, Ordering::Relaxed); } }
}

/// `work` and `json-values` charges drawn from a [`Budget`] in leased blocks, so a hot loop pays no atomic operation per
/// charge. Each charge succeeds or fails exactly as the same direct charge would while no other thread charges the
/// budget, and the unspent lease returns on [`Meter::release_work`] and on drop, leaving the counters as direct charges
/// would. A direct `work` charge made while a lease is held must follow `release_work`. Cancellation is seen when a
/// block is leased, at least every `WORK_BLOCK` units or `VALUE_BLOCK` values.
pub(crate) struct Meter<'a> { budget: &'a Budget, work: usize, values: usize }
const WORK_BLOCK: usize = 1 << 16;
const VALUE_BLOCK: usize = 1 << 10;
impl<'a> Meter<'a> {
    pub(crate) fn new(budget: &'a Budget) -> Self { Self { budget, work: 0, values: 0 } }
    #[inline]
    pub(crate) fn work(&mut self, amount: usize) -> Result<(), Error> {
        if amount > self.work && !self.lease_work(amount)? { return Err(Error::Limit("work")); }
        self.work -= amount;
        Ok(())
    }
    /// Whether `work(amount)` would succeed now, leasing what it needs without spending it.
    #[inline]
    pub(crate) fn covers(&mut self, amount: usize) -> Result<bool, Error> {
        if amount <= self.work { return Ok(true); }
        self.lease_work(amount)
    }
    #[cold]
    fn lease_work(&mut self, amount: usize) -> Result<bool, Error> {
        self.budget.check()?;
        let Some(taken) = Budget::lease(&self.budget.0.work, amount - self.work, self.budget.0.limits.max_work, WORK_BLOCK) else { return Ok(false) };
        self.work += taken;
        Ok(true)
    }
    #[inline]
    pub(crate) fn value(&mut self) -> Result<(), Error> {
        if self.values == 0 {
            self.budget.check()?;
            self.values = Budget::lease(&self.budget.0.values, 1, self.budget.0.limits.max_values, VALUE_BLOCK).ok_or(Error::Limit("json-values"))?;
        }
        self.values -= 1;
        Ok(())
    }
    pub(crate) fn release_work(&mut self) { give_back(&self.budget.0.work, std::mem::take(&mut self.work)); }
}
impl Drop for Meter<'_> {
    fn drop(&mut self) {
        self.release_work();
        give_back(&self.budget.0.values, self.values);
    }
}

/// Returns an unspent lease. The counter can have restarted since the lease was taken, and it never goes below zero.
fn give_back(counter: &AtomicUsize, unspent: usize) {
    if unspent != 0 {
        let _ = counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| Some(current.saturating_sub(unspent)));
    }
}

#[derive(Debug)]
pub struct OwnedVec<T> { pub(crate) data: Vec<T>, charge: Charge }
impl<T> OwnedVec<T> {
    pub fn new(budget: &Budget) -> Result<Self, Error> { Ok(Self { data: Vec::new(), charge: budget.charge(0)? }) }
    pub(crate) fn budget(&self) -> &Budget { &self.charge.budget }
    pub fn as_slice(&self) -> &[T] { &self.data }
    pub fn as_mut_slice(&mut self) -> &mut [T] { &mut self.data }
    fn ensure(&mut self, additional: usize) -> Result<(), Error> {
        let needed = self.data.len().checked_add(additional).ok_or(Error::Limit("owned-bytes"))?;
        if needed <= self.data.capacity() { return self.budget().check(); }
        let target = needed.checked_next_power_of_two().unwrap_or(needed);
        let requested = target.checked_mul(size_of::<T>()).ok_or(Error::Limit("owned-bytes"))?;
        let mut charge = self.budget().charge(requested)?;
        let mut next = Vec::new();
        next.try_reserve_exact(target).map_err(|_| Error::Allocation)?;
        let actual = next.capacity().checked_mul(size_of::<T>()).ok_or(Error::Limit("owned-bytes"))?;
        if actual > charge.bytes {
            let mut extra = self.budget().charge(actual - charge.bytes)?;
            charge.bytes += extra.bytes;
            extra.bytes = 0;
        }
        next.append(&mut self.data);
        let previous = std::mem::replace(&mut self.data, next);
        let old_charge = std::mem::replace(&mut self.charge, charge);
        drop(previous);
        drop(old_charge);
        Ok(())
    }
    pub fn push(&mut self, value: T) -> Result<(), Error> { self.ensure(1)?; self.data.push(value); Ok(()) }
    /// Drops the elements from `len` on and keeps the capacity.
    pub fn truncate(&mut self, len: usize) { self.data.truncate(len); }
    pub(crate) fn reserve(&mut self, additional: usize) -> Result<(), Error> { self.ensure(additional) }
}

/// The charges an [`OwnedVec`] of `size`-byte elements makes as it is pushed onto one element at a time, made while its
/// elements are kept elsewhere: [`Growth::push`] is `OwnedVec::push`'s accounting (the same limit check, peak and
/// release at the same point), and [`Growth::finish`] builds the vector with the capacity it would have.
pub(crate) struct Growth<'a> { budget: &'a Budget, size: usize, capacity: usize, charged: usize }
impl<'a> Growth<'a> {
    /// `OwnedVec::new`.
    pub(crate) fn new(budget: &'a Budget, size: usize) -> Result<Self, Error> {
        budget.check()?;
        Ok(Self { budget, size, capacity: 0, charged: 0 })
    }
    /// The accounting of a push onto a vector of `length` elements.
    pub(crate) fn push(&mut self, length: usize) -> Result<(), Error> {
        let needed = length.checked_add(1).ok_or(Error::Limit("owned-bytes"))?;
        if needed <= self.capacity { return self.budget.check(); }
        let target = needed.checked_next_power_of_two().unwrap_or(needed);
        let requested = target.checked_mul(self.size).ok_or(Error::Limit("owned-bytes"))?;
        self.budget.check()?;
        // The new buffer is charged while the old one is still held, then the old one is released.
        let (limit, charged) = (self.budget.0.limits.max_owned_bytes, self.charged);
        let before = self.budget.0.owned.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current|
            current.checked_add(requested).filter(|next| *next <= limit).map(|next| next - charged)).map_err(|_| Error::Limit("owned-bytes"))?;
        self.budget.0.peak.fetch_max(before + requested, Ordering::Relaxed);
        self.capacity = target;
        self.charged = requested;
        Ok(())
    }
    pub(crate) fn finish<T>(mut self, elements: impl Iterator<Item = T>) -> Result<OwnedVec<T>, Error> {
        debug_assert_eq!(size_of::<T>(), self.size);
        let mut data = Vec::new();
        data.try_reserve_exact(self.capacity).map_err(|_| Error::Allocation)?;
        data.extend(elements);
        debug_assert_eq!(data.capacity(), self.capacity);
        let bytes = std::mem::take(&mut self.charged);
        Ok(OwnedVec { data, charge: Charge { budget: self.budget.clone(), bytes } })
    }
}
impl Drop for Growth<'_> {
    fn drop(&mut self) { if self.charged != 0 { self.budget.0.owned.fetch_sub(self.charged, Ordering::Relaxed); } }
}

impl<T: Copy> OwnedVec<T> {
    pub fn extend(&mut self, values: &[T]) -> Result<(), Error> {
        self.budget().work(values.len())?;
        self.ensure(values.len())?;
        self.data.extend_from_slice(values);
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct OwnedString { pub(crate) data: String, charge: Charge }
/// The bytes from which the first room of a text has no spare.
const LONG_TEXT: usize = 1 << 20;

impl OwnedString {
    pub(crate) fn new(budget: &Budget) -> Result<Self, Error> { Ok(Self { data: String::new(), charge: budget.charge(0)? }) }
    pub(crate) fn budget(&self) -> &Budget { &self.charge.budget }
    /// An empty string with room for `capacity` bytes and no more.
    pub(crate) fn with_capacity(capacity: usize, budget: &Budget) -> Result<Self, Error> {
        let mut empty = Self::new(budget)?;
        empty.grow(capacity)?;
        Ok(empty)
    }
    pub(crate) fn reserve(&mut self, additional: usize) -> Result<(), Error> { self.ensure(additional) }
    /// Makes room for `bytes` in an empty string at once, and no more than that.
    pub(crate) fn reserve_exact(&mut self, bytes: usize) -> Result<(), Error> {
        debug_assert_eq!(self.data.capacity(), 0);
        let charge = self.budget().charge(bytes)?;
        let mut data = String::new();
        data.try_reserve_exact(bytes).map_err(|_| Error::Allocation)?;
        *self = Self { data, charge };
        Ok(())
    }
    /// `data` as it is, with a charge for its capacity.
    pub(crate) fn adopt(data: String, budget: &Budget) -> Result<Self, Error> {
        let charge = budget.charge(data.capacity())?;
        Ok(Self { data, charge })
    }
    /// The string with its charge, which leaves an empty one behind.
    pub(crate) fn take(&mut self) -> Result<Self, Error> {
        let empty = Self::new(self.budget())?;
        Ok(std::mem::replace(self, empty))
    }
    /// `data` with the charge for its capacity, as [`Budget::grown`] made it.
    pub(crate) fn charged(data: String, charge: Charge) -> Self {
        debug_assert_eq!(data.capacity(), charge.bytes);
        Self { data, charge }
    }
    pub(crate) fn from_utf8(value: OwnedVec<u8>) -> Result<Self, Error> {
        value.budget().work(value.data.len())?;
        let OwnedVec { data, charge } = value;
        let data = String::from_utf8(data).map_err(|_| Error::Invariant("utf8-decoder-output"))?;
        Ok(Self { data, charge })
    }
    fn ensure(&mut self, additional: usize) -> Result<(), Error> {
        let needed = self.data.len().checked_add(additional).ok_or(Error::Limit("owned-bytes"))?;
        if needed <= self.data.capacity() { return self.budget().check(); }
        self.budget().work(self.data.len())?;
        // A long text is mostly only read after it is made.
        if self.data.is_empty() && needed >= LONG_TEXT { return self.grow(needed); }
        self.grow(needed.checked_next_power_of_two().unwrap_or(needed))
    }
    fn grow(&mut self, target: usize) -> Result<(), Error> {
        let mut charge = self.budget().charge(target)?;
        let mut next = String::new();
        next.try_reserve_exact(target).map_err(|_| Error::Allocation)?;
        if next.capacity() > charge.bytes {
            let mut extra = self.budget().charge(next.capacity() - charge.bytes)?;
            charge.bytes += extra.bytes;
            extra.bytes = 0;
        }
        next.push_str(&self.data);
        let previous = std::mem::replace(&mut self.data, next);
        let old_charge = std::mem::replace(&mut self.charge, charge);
        drop(previous);
        drop(old_charge);
        Ok(())
    }
    pub(crate) fn extend(&mut self, value: &str) -> Result<(), Error> {
        self.budget().work(value.len())?;
        self.ensure(value.len())?;
        self.data.push_str(value);
        Ok(())
    }
}

/// The shared cancellation flag a [`Budget`] observes; storing `true` fails every later check and charge.
pub type Cancel = Arc<AtomicBool>;

impl Budget {
    pub fn limits(&self) -> &Limits { &self.0.limits }
    /// The `work` and `json-values` counters, which nothing outside tests reads.
    #[cfg(test)]
    pub(crate) fn counters(&self) -> (usize, usize) { (self.0.work.load(Ordering::Relaxed), self.0.values.load(Ordering::Relaxed)) }
}

#[cfg(test)]
#[test]
fn restarting_work_intervals_keeps_allocations_and_cancellation() {
    let cancel = Arc::new(AtomicBool::new(false));
    let baseline = Budget::context_bytes();
    let mut budget = Budget::new(Limits { max_owned_bytes: baseline + 16, max_json_bytes: 16, max_text_units: 16,
        max_values: 2, max_depth: 2, max_work: 3 }, cancel.clone()).unwrap();
    let retained = budget.reserve_owned(12).unwrap();
    for _ in 0..4 {
        budget.work(3).unwrap();
        assert_eq!(budget.work(1), Err(Error::Limit("work")));
        assert_eq!(budget.owned_bytes(), baseline + 12);
        assert_eq!(budget.reserve_owned(5).unwrap_err(), Error::Limit("owned-bytes"));
        budget.restart_interval().unwrap();
    }
    drop(retained);
    assert_eq!(budget.owned_bytes(), baseline);
    assert_eq!(budget.peak_bytes(), baseline + 12);
    cancel.store(true, Ordering::Relaxed);
    assert_eq!(budget.restart_interval(), Err(Error::Cancelled));
}

#[cfg(test)]
#[test]
fn a_lease_outlived_by_its_interval_leaves_the_next_one_whole() {
    let mut budget = Budget::new(Limits { max_owned_bytes: 4096, max_json_bytes: 16, max_text_units: 16,
        max_values: 4, max_depth: 2, max_work: 8 }, Arc::default()).unwrap();
    let other = budget.clone();
    let mut meter = Meter::new(&other);
    meter.work(1).unwrap();
    meter.value().unwrap();
    budget.restart_interval().unwrap();
    drop(meter);
    assert_eq!(budget.counters(), (0, 0));
    budget.work(8).unwrap();
}

#[cfg(test)]
#[test]
fn restarting_intervals_counts_values_again_and_keeps_allocations() {
    let cancel = Arc::new(AtomicBool::new(false));
    let baseline = Budget::context_bytes();
    // `[0,0]` is three values.
    let mut budget = Budget::new(Limits { max_owned_bytes: baseline + 4096, max_json_bytes: 64, max_text_units: 64,
        max_values: 3, max_depth: 4, max_work: 1 << 20 }, cancel.clone()).unwrap();
    let mut kept = Vec::new();
    for _ in 0..3 {
        kept.push(crate::json::parse_json("[0,0]", &budget).unwrap());
        assert_eq!(crate::json::parse_json("[0,0]", &budget).unwrap_err(), Error::Limit("json-values"));
        budget.restart_interval().unwrap();
    }
    assert_eq!(budget.counters(), (0, 0));
    let owned = budget.owned_bytes();
    assert!(owned > baseline, "the parsed values stay charged");
    drop(kept);
    assert_eq!(budget.owned_bytes(), baseline);
    cancel.store(true, Ordering::Relaxed);
    assert_eq!(budget.restart_interval(), Err(Error::Cancelled));
}
