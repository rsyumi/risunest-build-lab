//! Input runs that cross the native pre-tokenizers' regex limits.

#[cfg(feature = "huggingface")]
use std::sync::OnceLock;
#[cfg(feature = "huggingface")]
use tokenizers::utils::SysRegex;

/// The longest whitespace run a Hugging Face family encodes. fancy-regex 0.14.0 under tokenizers fails a search past
/// 1,000,000 stack entries or backtracks, which a whitespace run reaches from 999,984 code points; the bound keeps a
/// tenfold margin.
#[cfg(feature = "huggingface")]
const MAX_WHITESPACE_RUN: usize = 100_000;
/// The longest whitespace run tiktoken-rs encodes. Of 34 contexts measured with each of cl100k and o200k, tiktoken-rs
/// 0.12.1 (fancy-regex 0.19.2) panicked in 41 of the 68 from a run of 999,999 code points and in 8 from 1,000,000 (runs
/// mixing two kinds of whitespace, and spaces after a newline); the other 19 did not panic up to 1,200,000: runs that
/// contain CR or LF, runs followed by a newline, and in cl100k a run that ends the text. The bound keeps a 10% margin
/// below the first panic.
const MAX_TIKTOKEN_WHITESPACE_RUN: usize = 900_000;
/// The longest run of other (`\p{C}`) code points a Hugging Face family encodes. DeepSeek's pattern matches none of
/// them, so the search backtracks about nine times for each and exceeds the 1,000,000 limit from 111,112; the bound
/// keeps a tenfold margin.
#[cfg(feature = "huggingface")]
pub(crate) const MAX_OTHER_RUN: usize = 10_000;
/// The longest repeats of one character that are one token (1,024 spaces in Claude's vocabulary) have a power of two as
/// their length, so a piece of a cut run is a multiple of this many code points.
const PIECE_UNIT: usize = 1_024;

/// Where `text` is cut so that no run in `runs` is longer than `max` code points. A cut run falls into pieces of about
/// the same length, which keeps the cuts away from its ends, where the text around it decides how it splits.
pub(crate) fn cuts(text: &str, runs: impl Iterator<Item = (usize, usize)>, max: usize) -> Vec<usize> {
    let mut cuts = Vec::new();
    for (start, end) in runs {
        // A run has at least as many bytes as code points.
        if end - start <= max { continue; }
        let run = &text[start..end];
        let length = run.chars().count();
        if length <= max { continue; }
        let pieces = length.div_ceil(max / PIECE_UNIT * PIECE_UNIT);
        let piece = length.div_ceil(pieces).next_multiple_of(PIECE_UNIT);
        cuts.extend(run.char_indices().step_by(piece).skip(1).map(|(index, _)| start + index));
    }
    cuts
}

/// `text` split at `cuts`, which ascend.
pub(crate) fn pieces<'a>(text: &'a str, cuts: &'a [usize]) -> impl Iterator<Item = &'a str> {
    let starts = std::iter::once(0).chain(cuts.iter().copied());
    starts.zip(cuts.iter().copied().chain(std::iter::once(text.len()))).map(|(start, end)| &text[start..end])
}

fn whitespace_runs(text: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut position = 0;
    std::iter::from_fn(move || {
        let start = position + text[position..].find(char::is_whitespace)?;
        position = text[start..].find(|c: char| !c.is_whitespace()).map_or(text.len(), |length| start + length);
        Some((start, position))
    })
}

/// Where the tiktoken encoders need `text` cut.
pub(crate) fn tiktoken_cuts(text: &str) -> Vec<usize> { cuts(text, whitespace_runs(text), MAX_TIKTOKEN_WHITESPACE_RUN) }

/// Where every Hugging Face family with a pattern needs `text` cut, out of order.
#[cfg(feature = "huggingface")]
pub(crate) fn huggingface_cuts(text: &str) -> Vec<usize> {
    let mut found = cuts(text, whitespace_runs(text), MAX_WHITESPACE_RUN);
    // Use the same Unicode classes as the native pre-tokenizer.
    static OTHER_RUNS: OnceLock<SysRegex> = OnceLock::new();
    let runs = OTHER_RUNS.get_or_init(|| SysRegex::new(r"[\p{C}--\s]+").expect("other runs compile"));
    found.extend(cuts(text, runs.find_iter(text), MAX_OTHER_RUN));
    found
}
