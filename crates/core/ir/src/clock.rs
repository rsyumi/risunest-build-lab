//! `Date.now()` sources.

use std::time::{SystemTime, UNIX_EPOCH};

/// Milliseconds since the Unix epoch, as `Date.now()` returns them.
pub trait Clock {
    fn now_ms(&self) -> f64;
}

/// `Date` in the time zone of the host. Times and offsets are milliseconds.
pub trait LocalDate: Clock {
    /// How far local time is ahead of UTC at an instant. None without a captured zone.
    fn offset(&self, instant: f64) -> Option<f64>;
    /// The instant `new Date(year, month, ...)` gives for a local time, which is written as the UTC time with the same
    /// fields. NaN outside the range of a Date.
    fn instant(&self, local: f64) -> Option<f64>;
}

#[derive(Debug, Clone, Copy)]
pub struct Fixed(pub f64);
impl Clock for Fixed {
    fn now_ms(&self) -> f64 { self.0 }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct System;
impl Clock for System {
    fn now_ms(&self) -> f64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(elapsed) => elapsed.as_millis() as f64,
            Err(before) => -(before.duration().as_millis() as f64),
        }
    }
}
