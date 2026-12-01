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

fn screen_whitespace(text: &str, max: usize) -> Result<(), &'static str> {
    let mut run = 0;
    for c in text.chars() {
        run = if c.is_whitespace() { run + 1 } else { 0 };
        if run > max { return Err("tokenizer-regex-limit"); }
    }
    Ok(())
}

pub(crate) fn screen_tiktoken(text: &str) -> Result<(), &'static str> {
    screen_whitespace(text, MAX_TIKTOKEN_WHITESPACE_RUN)
}

#[cfg(feature = "huggingface")]
pub(crate) fn screen_huggingface(text: &str) -> Result<(), &'static str> {
    screen_whitespace(text, MAX_WHITESPACE_RUN)?;
    // Use the same Unicode classes as the native pre-tokenizer.
    static OTHER_RUNS: OnceLock<SysRegex> = OnceLock::new();
    let runs = OTHER_RUNS.get_or_init(|| SysRegex::new(r"[\p{C}--\s]+").expect("other runs compile"));
    if runs.find_iter(text).any(|(start, end)| end - start > MAX_OTHER_RUN
        && text[start..end].chars().take(MAX_OTHER_RUN + 1).count() > MAX_OTHER_RUN) {
        return Err("tokenizer-regex-limit");
    }
    Ok(())
}
