use super::{CacheKey, EmbeddingTarget, KeyIndex};
use risunest_ir::{Budget, OwnedVec, Text};
use risunest_ir::stage::StageError;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use unicode_normalization::{char::decompose_canonical, UnicodeNormalization};

fn encoded(hash: &mut Sha256, ch: char, budget: &Budget) -> Result<(), StageError> {
    let mut bytes = [0; 4];
    let bytes = ch.encode_utf8(&mut bytes).as_bytes();
    budget.work(bytes.len())?;
    hash.update(bytes);
    Ok(())
}

fn text(hash: &mut Sha256, value: &Text, budget: &Budget) -> Result<(), StageError> {
    for ch in char::decode_utf16(value.units()) { encoded(hash, ch.unwrap_or(char::REPLACEMENT_CHARACTER), budget)?; }
    Ok(())
}

fn normalized_content(hash: &mut Sha256, value: &Text, budget: &Budget) -> Result<usize, StageError> {
    // Preflight the trusted iterator's maximum decomposition and stable-sort storage.
    // Replacement characters are inert starters, preserving isolated-surrogate NFC barriers.
    let mut count = 0usize;
    let mut run = 0usize;
    for ch in char::decode_utf16(value.units()) {
        budget.work(1)?;
        let mut failure = None;
        decompose_canonical(ch.unwrap_or(char::REPLACEMENT_CHARACTER), |part| {
            if failure.is_some() { return; }
            let result = (|| -> Result<(), StageError> {
                budget.work(1)?;
                count = count.checked_add(1).ok_or_else(|| StageError::Limit("work".into()))?;
                if unicode_normalization::char::canonical_combining_class(part) == 0 {
                    // This bounds the iterator's uninterruptible stable sort of a full run.
                    budget.work(run.checked_mul(run).ok_or_else(|| StageError::Limit("work".into()))?)?;
                    run = 0;
                } else { run = run.checked_add(1).ok_or_else(|| StageError::Limit("work".into()))?; }
                Ok(())
            })();
            if let Err(error) = result { failure = Some(error); }
        });
        if let Some(error) = failure { return Err(error); }
    }
    budget.work(run.checked_mul(run).ok_or_else(|| StageError::Limit("work".into()))?)?;
    // TinyVec grows by doubling. Cover both old/new buffers, recomposition, and full stable-sort scratch.
    let capacity = count.max(8).checked_next_power_of_two().ok_or_else(|| StageError::Limit("owned-bytes".into()))?;
    let _scratch = budget.reserve_owned(capacity.checked_mul(64).ok_or_else(|| StageError::Limit("owned-bytes".into()))?)?;
    let failure = RefCell::new(None);
    let source = char::decode_utf16(value.units()).scan((), |_, ch| {
        if let Err(error) = budget.work(1) { *failure.borrow_mut() = Some(error); return None; }
        Some(ch.unwrap_or(char::REPLACEMENT_CHARACTER))
    });
    let mut bytes = 0usize;
    for ch in source.nfc() {
        if let Some(error) = failure.borrow_mut().take() { return Err(error.into()); }
        encoded(hash, ch, budget)?;
        bytes = bytes.saturating_add(ch.len_utf8());
    }
    if let Some(error) = failure.into_inner() { return Err(error.into()); }
    budget.check()?;
    Ok(bytes)
}

fn prefix(producer: &[u8], content: &Text, target: &EmbeddingTarget, budget: &Budget) -> Result<(Sha256, usize), StageError> {
    budget.work(producer.len() + 6)?;
    let mut hash = Sha256::new();
    hash.update(producer);
    hash.update([0]);
    let bytes = normalized_content(&mut hash, content, budget)?;
    hash.update([0]);
    text(&mut hash, &target.identity_model, budget)?;
    hash.update([0]);
    text(&mut hash, &target.identity_endpoint, budget)?;
    hash.update(b"\x001\0");
    Ok((hash, bytes))
}

pub(super) fn key(content: &Text, target: &EmbeddingTarget, budget: &Budget) -> Result<(CacheKey, usize), StageError> {
    let (hash, bytes) = prefix(target.text_producer().as_bytes(), content, target, budget)?;
    Ok((CacheKey(hash.finalize().into()), bytes))
}

fn context_hash(group: &[Text], budget: &Budget) -> Result<u32, StageError> {
    // Context uses the original UTF-16 units joined with NUL, before per-chunk NFC.
    let mut hash = 0x811c9dc5u32;
    for (position, chunk) in group.iter().enumerate() {
        budget.work(1)?;
        if position != 0 { hash = hash.wrapping_mul(0x01000193); }
        for unit in chunk.units() {
            budget.work(1)?;
            hash = (hash ^ u32::from(unit)).wrapping_mul(0x01000193);
        }
    }
    Ok(hash)
}

fn number(hash: &mut Sha256, mut value: usize, radix: usize, budget: &Budget) -> Result<(), StageError> {
    let mut digits = [0u8; 20]; // Decimal usize or base-36 u32.
    let mut start = digits.len();
    loop {
        start -= 1;
        digits[start] = b"0123456789abcdefghijklmnopqrstuvwxyz"[value % radix];
        value /= radix;
        if value == 0 { break; }
    }
    budget.work(digits.len() - start)?;
    hash.update(&digits[start..]);
    Ok(())
}

pub(super) fn group_keys(group: &[Text], target: &EmbeddingTarget, budget: &Budget) -> Result<OwnedVec<(CacheKey, usize)>, StageError> {
    let context = if group.len() > 1 { Some(context_hash(group, budget)?) } else { None };
    let derive = |chunk: &Text, index: Option<usize>| -> Result<(CacheKey, usize), StageError> {
        let (mut hash, bytes) = prefix(target.producer().as_bytes(), chunk, target, budget)?;
        budget.work(1)?;
        hash.update(b"|");
        text(&mut hash, &target.identity_model, budget)?;
        if let Some(context) = context {
            budget.work(5)?;
            hash.update(b"|ctx:");
            number(&mut hash, context as usize, 36, budget)?;
        }
        if let Some(index) = index {
            budget.work(7)?;
            hash.update(b"|index:");
            number(&mut hash, index, 10, budget)?;
        }
        Ok((CacheKey(hash.finalize().into()), bytes))
    };
    let mut keys = OwnedVec::new(budget)?;
    let mut seen = KeyIndex::new();
    for (index, chunk) in group.iter().enumerate() {
        let item = derive(chunk, None)?;
        if seen.get(&item.0, budget)?.is_some() {
            // A collision makes every position in this group part of its cache identity.
            drop(seen);
            for (position, key) in keys.as_mut_slice().iter_mut().enumerate() {
                *key = derive(&group[position], Some(position))?;
            }
            for (position, chunk) in group.iter().enumerate().skip(index) { keys.push(derive(chunk, Some(position))?)?; }
            return Ok(keys);
        }
        if index + 1 < group.len() { seen.insert(item.0, index, budget)?; }
        keys.push(item)?;
    }
    Ok(keys)
}

#[test]
fn contextual_keys_match_positional_and_plain_voyage_groups() {
    use risunest_ir::Limits;
    let b = Budget::new(Limits { max_owned_bytes: 1 << 20, max_json_bytes: 1 << 20, max_text_units: 1 << 20,
        max_values: 10000, max_depth: 128, max_work: 100_000 }, Default::default()).unwrap();
    let text = |value: &str| Text::from_str(value, &b).unwrap();
    let check = |model: &str, chunks: &[&str], expected: &[(&str, &str)]| {
        let target = EmbeddingTarget::capture(&text("auto"), Some(&text(model)), &text("unused"), &text(""), &b)
            .unwrap().for_summary_chunks();
        let group = chunks.iter().map(|chunk| text(chunk)).collect::<Vec<_>>();
        let keys = group_keys(&group, &target, &b).unwrap();
        assert_eq!(keys.as_slice().len(), expected.len());
        for (actual, &(normalized, suffix)) in keys.as_slice().iter().zip(expected) {
            let input = ["hypa-v3-group", normalized, model, "", "1", suffix].join("\0");
            assert_eq!(*actual, (CacheKey(Sha256::digest(input.as_bytes()).into()), normalized.len()));
        }
    };
    check("voyageContext3", &["한", "\u{1112}\u{1161}\u{11ab}", "🌕"], &[
        ("한", "|voyageContext3|ctx:ro3izk|index:0"),
        ("한", "|voyageContext3|ctx:ro3izk|index:1"),
        ("🌕", "|voyageContext3|ctx:ro3izk|index:2"),
    ]);
    check("voyageContext4", &["beta one", "beta two"], &[
        ("beta one", "|voyageContext4|ctx:1l84fip"), ("beta two", "|voyageContext4|ctx:1l84fip"),
    ]);
    check("voyageContext4", &["solo"], &[("solo", "|voyageContext4")]);
}
