//! Random numbers and message IDs.

use crate::budget::{Budget, Error};
use crate::text::Text;

/// A `Math.random()` source: each call yields a double in `[0, 1)`.
pub trait Rng {
    fn random(&mut self) -> Result<f64, Error>;
}

/// Replays recorded `Math.random()` values in order; running past the end is `Error::Limit("rng-tape")`.
#[derive(Debug, Clone)]
pub struct Tape { values: Vec<f64>, position: usize }
impl Tape {
    pub fn new(values: Vec<f64>) -> Self { Self { values, position: 0 } }
    /// How many values the consumer has drawn.
    pub fn consumed(&self) -> usize { self.position }
}
impl Rng for Tape {
    fn random(&mut self) -> Result<f64, Error> {
        let value = *self.values.get(self.position).ok_or(Error::Limit("rng-tape"))?;
        self.position += 1;
        Ok(value)
    }
}

/// Draws from operating-system entropy: 53 uniform bits per value, so every result is a multiple of 2^-53 in
/// `[0, 1)`. A failing entropy source is `Error::Invariant("rng-os-entropy")`.
#[derive(Debug, Clone, Copy, Default)]
pub struct OsEntropy;
impl Rng for OsEntropy {
    fn random(&mut self) -> Result<f64, Error> {
        let bits = getrandom::u64().map_err(|_| Error::Invariant("rng-os-entropy"))?;
        Ok((bits >> 11) as f64 / (1u64 << 53) as f64)
    }
}

/// UUID v4 for a chat message. Use a source independent of the script's `Math.random` sequence.
pub fn uuid_v4(rng: &mut impl Rng, budget: &Budget) -> Result<Text, Error> {
    // Each draw carries 53 uniform bits.
    let mut bits: u128 = 0;
    for _ in 0..3 { bits = (bits << 53) | (rng.random()? * (1u64 << 53) as f64) as u128; }
    let mut bytes = bits.to_be_bytes();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let id = format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32]);
    Text::from_str(&id, budget)
}
