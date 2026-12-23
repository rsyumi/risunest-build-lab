//! The cl100k and o200k encoders.

use crate::bpe::Bpe;
use crate::id::{CL100K_FINGERPRINT, O200K_FINGERPRINT};
use crate::unicode;
use std::sync::LazyLock;

/// The patterns of tiktoken-rs, which split a text as `@dqbd/tiktoken` does.
const CL100K_PATTERN: &str = r"'(?i:[sdmt]|ll|ve|re)|[^\r\n\p{L}\p{N}]?+\p{L}++|\p{N}{1,3}+| ?[^\s\p{L}\p{N}]++[\r\n]*+|\s++$|\s*[\r\n]|\s+(?!\S)|\s";
const O200K_PATTERN: &str = concat!(
    r"[^\r\n\p{L}\p{N}]?[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]*[\p{Ll}\p{Lm}\p{Lo}\p{M}]+(?i:'s|'t|'re|'ve|'m|'ll|'d)?|",
    r"[^\r\n\p{L}\p{N}]?[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]+[\p{Ll}\p{Lm}\p{Lo}\p{M}]*(?i:'s|'t|'re|'ve|'m|'ll|'d)?|",
    r"\p{N}{1,3}| ?[^\s\p{L}\p{N}]+[\r\n/]*|\s*[\r\n]+|\s+(?!\S)|\s+");

/// A `@dqbd/tiktoken` encoding, encoded the way `Tiktoken.encode(text)` does with its default arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Encoding { Cl100kBase, O200kBase }

/// `Tiktoken.encode` rejects text that contains a special token (its default `disallowed_special` is `"all"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisallowedSpecial {
    /// The special token that starts first in the text.
    pub token: &'static str,
}

/// Why [`Encoding::encode`] or [`Encoding::count`] returns no tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// `Tiktoken.encode` throws for this text.
    DisallowedSpecial(DisallowedSpecial),
    /// The `Unsupported` name of text tiktoken-rs cannot finish: `tokenizer-regex-limit` for a whitespace run longer
    /// than 900,000 code points (tiktoken-rs panics from 999,999).
    Declined(&'static str),
}

impl Encoding {
    fn bpe(self) -> &'static Bpe {
        static CL100K: LazyLock<Bpe> = LazyLock::new(|| Bpe::new(include_bytes!(concat!(env!("OUT_DIR"), "/cl100k_base")), 100_256, CL100K_PATTERN));
        static O200K: LazyLock<Bpe> = LazyLock::new(|| Bpe::new(include_bytes!(concat!(env!("OUT_DIR"), "/o200k_base")), 199_998, O200K_PATTERN));
        match self {
            Self::Cl100kBase => &CL100K,
            Self::O200kBase => &O200K,
        }
    }
    pub fn fingerprint(self) -> &'static str {
        match self {
            Self::Cl100kBase => CL100K_FINGERPRINT,
            Self::O200kBase => O200K_FINGERPRINT,
        }
    }
    pub fn special_tokens(self) -> &'static [&'static str] {
        match self {
            Self::Cl100kBase => &["<|endoftext|>", "<|fim_prefix|>", "<|fim_middle|>", "<|fim_suffix|>", "<|endofprompt|>"],
            Self::O200kBase => &["<|endoftext|>", "<|endofprompt|>"],
        }
    }
    /// The special token `Tiktoken.encode` rejects `text` for.
    pub fn check(self, text: &str) -> Result<(), DisallowedSpecial> {
        let first = self.special_tokens().iter().copied()
            .filter_map(|token| text.find(token).map(|position| (position, token)))
            .min_by_key(|(position, _)| *position);
        match first { Some((_, token)) => Err(DisallowedSpecial { token }), None => Ok(()) }
    }
    /// The decline [`Encoding::encode`] and [`Encoding::count`] return for `text`, found in one pass without encoding.
    pub fn screen(self, text: &str) -> Result<(), Refusal> {
        if unicode::tiktoken_cuts(text).is_empty() { Ok(()) } else { Err(Refusal::Declined("tokenizer-regex-limit")) }
    }
    // Text the encoder cannot finish is declined before the special-token check, as the stage has always done.
    fn admit(self, text: &str) -> Result<(), Refusal> {
        self.screen(text)?;
        self.check(text).map_err(Refusal::DisallowedSpecial)
    }
    /// Token IDs of `text`. A JS string with an isolated surrogate reaches the WASM encoder as U+FFFD, so callers
    /// convert such text lossily first.
    pub fn encode(self, text: &str) -> Result<Vec<u32>, Refusal> {
        self.admit(text)?;
        Ok(self.bpe().encode(text))
    }
    /// `encode(text).length`.
    pub fn count(self, text: &str) -> Result<usize, Refusal> {
        self.admit(text)?;
        Ok(self.bpe().encode(text).len())
    }
    /// [`Encoding::count`] of text at any length. Text it declines is counted in pieces, which can add a few tokens at
    /// each cut.
    pub fn count_in_pieces(self, text: &str) -> Result<usize, DisallowedSpecial> {
        self.check(text)?;
        Ok(unicode::pieces(text, &unicode::tiktoken_cuts(text)).map(|piece| self.bpe().encode(piece).len()).sum())
    }
}
