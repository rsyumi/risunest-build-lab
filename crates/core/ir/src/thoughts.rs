//! `replaceThoughtBlocks` (`src/ts/parser/thoughts.ts`) on UTF-16 units.

use crate::budget::{Budget, Error};

const OPEN: &str = "<Thoughts>";
const CLOSE: &str = "</Thoughts>";

/// Replaces each `<Thoughts>...</Thoughts>` block of `text` with what `replacer` writes for its content.
///
/// Nested tags count: a block ends at the closing tag that balances its opening tag, or at the first closing tag when
/// none does. A block without any closing tag stays, as does everything after it. With `strip_trailing_newlines` the
/// line feeds right after a block go with it.
pub fn replace_thought_blocks<E: From<Error>>(text: &[u16], strip_trailing_newlines: bool,
    mut replacer: impl FnMut(&[u16], &mut Vec<u16>) -> Result<(), E>, budget: &Budget) -> Result<Vec<u16>, E> {
    budget.work(text.len())?;
    let (open, close): (Vec<u16>, Vec<u16>) = (OPEN.encode_utf16().collect(), CLOSE.encode_utf16().collect());
    // Each opening tag in order, with the closing tag that balances it, and each closing tag.
    let mut blocks: Vec<(usize, Option<usize>)> = Vec::new();
    let mut closes: Vec<usize> = Vec::new();
    let mut unbalanced: Vec<usize> = Vec::new();
    let mut at = 0;
    while let Some(next) = text[at..].iter().position(|unit| *unit == u16::from(b'<')).map(|offset| at + offset) {
        let rest = &text[next..];
        if rest.starts_with(&open) {
            unbalanced.push(blocks.len());
            blocks.push((next, None));
            at = next + open.len();
        } else if rest.starts_with(&close) {
            if let Some(block) = unbalanced.pop() { blocks[block].1 = Some(next); }
            closes.push(next);
            at = next + close.len();
        } else { at = next + 1; }
    }
    let mut output = Vec::with_capacity(text.len());
    let mut copied = 0;
    for (start, balanced) in blocks {
        if start < copied { continue; }
        let content = start + open.len();
        let Some(end) = balanced.or_else(|| closes.get(closes.partition_point(|close| *close < content)).copied()) else { break };
        output.extend_from_slice(&text[copied..start]);
        replacer(&text[content..end], &mut output)?;
        copied = end + close.len();
        if strip_trailing_newlines { while text.get(copied) == Some(&0x0a) { copied += 1; } }
    }
    output.extend_from_slice(&text[copied..]);
    Ok(output)
}

/// The text without its thought blocks, and the content of each block that has any.
pub fn take_thoughts(text: &[u16], strip_trailing_newlines: bool, budget: &Budget) -> Result<(Vec<u16>, Vec<Vec<u16>>), Error> {
    let mut thoughts = Vec::new();
    let rest = replace_thought_blocks(text, strip_trailing_newlines, |content, _| {
        if !content.is_empty() { thoughts.push(content.to_vec()); }
        Ok::<_, Error>(())
    }, budget)?;
    Ok((rest, thoughts))
}
