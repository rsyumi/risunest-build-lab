//! `strongBan` (`src/ts/tokenizer.ts`): the logit bias that bans a word together with the tokens it forms next to
//! punctuation.
//!
//! TS keeps the banned tokens and the tokenizer they were computed for in `localStorage` under [`cache_key`], and
//! computes them again under another tokenizer. [`StrongBan`] accepts the kept entry for host replay. Native generation
//! uses [`local_ids`] with the active prompt tokenizer.

use super::encode::Encoder;
use risunest_ir::stage::{HostReply, StageError, Step};
use risunest_ir::{json, num, Budget, OwnedVec, Text, TextBuilder, Value};
use std::borrow::Cow;

/// `banChars`, iterated by code point.
pub const BAN_CHARACTERS: &str = " !\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~\u{201c}\u{201d}\u{2018}\u{2019}\u{ab}\u{bb}\u{300c}\u{300d}\u{2026}\u{2013}\u{2015}\u{203b}";

const PREFIX: &str = "strongBan_";
// `charAlt`: the text, trimmed, upper and lower case, and with its first unit in upper and lower case.
const ALTERNATES: usize = 6;

/// The `localStorage` key `strongBan` reads and writes: `'strongBan_' + data`.
pub fn cache_key(data: &Text, budget: &Budget) -> Result<Text, StageError> {
    let mut key = Text::from_str(PREFIX, budget)?;
    key.append(data)?;
    Ok(key)
}

/// What one `strongBan` call returns and stores.
#[derive(Debug)]
pub struct BanResult {
    /// The given bias with every banned ID set to -100.
    pub bias: Value,
    /// `JSON.stringify({tokenizer, tokens})`, which TS stores under [`cache_key`]; `None` when it used the kept tokens.
    pub store: Option<Text>,
}

struct Run {
    inputs: BanInputs,
    bias: Value,
    tokenizer: Text,
    // The `Set` of banned IDs in the order they were found.
    tokens: Vec<f64>,
}

/// `bias[token] = -100` for a token of a kept entry, which `JSON.parse` can make any value.
fn property(token: &Value, budget: &Budget) -> Result<Text, StageError> {
    match token {
        Value::Number(id) => Ok(num::number_to_text(*id, budget)?),
        Value::Text(id) => Ok(id.copy(budget)?),
        _ => Err(StageError::Unsupported(Cow::Borrowed("strong-ban-cache-token"))),
    }
}

struct BanInputs {
    characters: Vec<Text>,
    alternates: Vec<Text>,
    // The next text to encode, as an index into the sequence `texts` describes.
    next: usize,
    // `unbanChars`: the first ID of each ban character, `None` where it encodes to nothing.
    unban: Vec<Option<f64>>,
}

impl BanInputs {
    fn new(data: &Text, budget: &Budget) -> Result<Self, StageError> {
        budget.work(data.len_units().saturating_mul(ALTERNATES))?;
        let units: Vec<u16> = data.units().collect();
        let (first, rest) = (&units[..1], &units[1..]);
        let joined = |head: Vec<u16>| { let mut head = head; head.extend_from_slice(rest); head };
        let alternates = vec![
            data.copy(budget)?,
            data.trim(budget)?,
            Text::from_units(&map_case(&units, true), budget)?,
            Text::from_units(&map_case(&units, false), budget)?,
            Text::from_units(&joined(map_case(first, true)), budget)?,
            Text::from_units(&joined(map_case(first, false)), budget)?,
        ];
        let mut characters = Vec::new();
        for character in BAN_CHARACTERS.chars() {
            let mut builder = TextBuilder::new(budget)?;
            builder.character(character)?;
            characters.push(builder.finish()?);
        }
        Ok(Self { characters, alternates, next: 0, unban: Vec::new() })
    }

    fn len(&self) -> usize { self.characters.len() * (2 + 2 * self.alternates.len()) }
    // The texts `runJavaScript` encodes in order: each ban character, then for each one the character itself and,
    // for each alternate, the alternate before and after it.
    fn text(&self, index: usize, budget: &Budget) -> Result<Text, StageError> {
        let count = self.characters.len();
        if index < count { return Ok(self.characters[index].copy(budget)?); }
        let per = 1 + 2 * self.alternates.len();
        let (character, offset) = ((index - count) / per, (index - count) % per);
        let character = &self.characters[character];
        if offset == 0 { return Ok(character.copy(budget)?); }
        let alternate = &self.alternates[(offset - 1) / 2];
        let (mut text, last) = if offset % 2 == 1 { (alternate.copy(budget)?, character) } else { (character.copy(budget)?, alternate) };
        text.append(last)?;
        Ok(text)
    }
    fn banned<T: Copy + Into<f64>>(&mut self, first: Option<T>, budget: &Budget) -> Result<Option<T>, StageError> {
        let index = self.next;
        self.next += 1;
        if index < self.characters.len() {
            self.unban.push(first.map(Into::into));
            return Ok(None);
        }
        // `encoded.length > 0 && !unbanChars.includes(encoded[0])`, where includes compares by SameValueZero.
        let Some(id) = first else { return Ok(None) };
        let id: f64 = id.into();
        budget.work(self.unban.len())?;
        if self.unban.iter().flatten().any(|unban| *unban == id || (unban.is_nan() && id.is_nan())) { return Ok(None); }
        Ok(first)
    }
}

impl Run {
    fn record(&mut self, ids: Vec<f64>, budget: &Budget) -> Result<(), StageError> {
        let Some(id) = self.inputs.banned(ids.first().copied(), budget)? else { return Ok(()) };
        self.bias.define(num::number_to_text(id, budget)?, Value::Number(-100.0), budget)?;
        budget.work(self.tokens.len())?;
        if !self.tokens.iter().any(|token| *token == id || (token.is_nan() && id.is_nan())) { self.tokens.push(id); }
        Ok(())
    }

    fn kept(&self, budget: &Budget) -> Result<Text, StageError> {
        let mut tokens = OwnedVec::new(budget)?;
        for token in &self.tokens { tokens.push(Value::Number(*token))?; }
        let mut kept = json::parse("{}", budget)?;
        kept.define(Text::from_str("tokenizer", budget)?, Value::Text(self.tokenizer.copy(budget)?), budget)?;
        kept.define(Text::from_str("tokens", budget)?, Value::Array(tokens), budget)?;
        json::stringify(&kept, budget)?.ok_or(StageError::Invalid(Cow::Borrowed("strong-ban-store")))
    }
}

/// First-token bans for a local, deterministic tokenizer. No plugin calls or cached bias maps.
pub fn local_ids<E: From<StageError>>(
    data: &Text, budget: &Budget, mut encode: impl FnMut(&Text) -> Result<Vec<u32>, E>,
) -> Result<Vec<u32>, E> {
    if data.len_units() == 0 { return Err(StageError::Invalid(Cow::Borrowed("strong-ban-text")).into()); }
    let mut inputs = BanInputs::new(data, budget)?;
    for i in (1..inputs.alternates.len()).rev() {
        if inputs.alternates[..i].contains(&inputs.alternates[i]) { inputs.alternates.remove(i); }
    }
    let mut ids = Vec::new();
    while inputs.next < inputs.len() {
        let text = inputs.text(inputs.next, budget)?;
        let first = encode(&text)?.first().copied();
        if let Some(id) = inputs.banned(first, budget)? {
            if !ids.contains(&id) { ids.push(id); }
        }
    }
    Ok(ids)
}

/// One `strongBan(data, bias)` call over an [`Encoder`] for the active tokenizer. With a plugin tokenizer every text
/// reaches the host in TS order, 630 of them unless the encoder's memo answers repeats.
pub struct StrongBan {
    encoder: Encoder,
    run: Option<Run>,
}

impl StrongBan {
    pub fn new(encoder: Encoder) -> Self { Self { encoder, run: None } }
    pub fn into_encoder(self) -> Encoder { self.encoder }

    /// `tokenizer` names the active tokenizer as TS spells it, and `cached` is `localStorage.getItem(cache_key(data))`,
    /// whose tokens count for that tokenizer only.
    /// The case alternates map with Rust's root tables, where TS's `toLocaleUpperCase` and `toLocaleLowerCase` follow
    /// the WebView engine's tables and default locale. A `bias` that is not an object is declined as
    /// `strong-ban-bias`: TS writes the bans into an array as indices and, on a primitive, throws at the first ban.
    pub fn start(&mut self, data: &Text, mut bias: Value, tokenizer: &Text, cached: Option<&Text>, budget: &Budget)
        -> Result<Step<BanResult>, StageError> {
        if self.run.is_some() || self.encoder.is_pending() { return Err(StageError::Invalid(Cow::Borrowed("strong-ban-busy"))); }
        if !matches!(bias, Value::Object(_)) { return Err(StageError::Unsupported(Cow::Borrowed("strong-ban-bias"))); }
        if let Some(cached) = cached {
            budget.work(cached.len_units())?;
            let source = String::from_utf16(&cached.units().collect::<Vec<_>>())
                .map_err(|_| StageError::Unsupported(Cow::Borrowed("strong-ban-cache-utf16")))?;
            let kept = json::parse(&source, budget)?;
            if matches!(&kept, Value::Object(_)) && matches!(kept.get(b"tokenizer", budget)?, Some(Value::Text(kept)) if kept.equals(tokenizer)) {
                if let Some(Value::Array(tokens)) = kept.get(b"tokens", budget)? {
                    budget.work(tokens.as_slice().len())?;
                    for token in tokens.as_slice() { bias.define(property(token, budget)?, Value::Number(-100.0), budget)?; }
                    return Ok(Step::Done(BanResult { bias, store: None }));
                }
            }
        }
        // `data[0].toLocaleUpperCase()` throws a TypeError on the empty string.
        if data.len_units() == 0 { return Err(StageError::Invalid(Cow::Borrowed("strong-ban-text"))); }
        self.run = Some(Run { inputs: BanInputs::new(data, budget)?, bias, tokenizer: tokenizer.copy(budget)?, tokens: Vec::new() });
        let step = self.advance(budget);
        self.settle(step)
    }

    pub fn resume(&mut self, reply: HostReply, budget: &Budget) -> Result<Step<BanResult>, StageError> {
        if self.run.is_none() || !self.encoder.is_pending() { return Err(StageError::Invalid(Cow::Borrowed("strong-ban-resume"))); }
        let step = match self.encoder.resume(reply, budget) {
            Ok(Step::Done(ids)) => self.run.as_mut().expect("strong ban run").record(ids, budget).and_then(|()| self.advance(budget)),
            Ok(Step::NeedsHost(request)) => Ok(Step::NeedsHost(request)),
            Err(error) => Err(error),
        };
        self.settle(step)
    }

    fn settle(&mut self, step: Result<Step<BanResult>, StageError>) -> Result<Step<BanResult>, StageError> {
        if !matches!(step, Ok(Step::NeedsHost(_))) { self.run = None; }
        step
    }

    fn advance(&mut self, budget: &Budget) -> Result<Step<BanResult>, StageError> {
        let run = self.run.as_mut().expect("strong ban run");
        while run.inputs.next < run.inputs.len() {
            let text = run.inputs.text(run.inputs.next, budget)?;
            match self.encoder.encode(&text, budget)? {
                Step::Done(ids) => run.record(ids, budget)?,
                Step::NeedsHost(request) => return Ok(Step::NeedsHost(request)),
            }
        }
        let run = self.run.take().expect("strong ban run");
        let store = run.kept(budget)?;
        Ok(Step::Done(BanResult { bias: run.bias, store: Some(store) }))
    }
}

// `toUpperCase` or `toLowerCase` under the root locale: each well-formed run maps with full Unicode case mapping,
// including the final sigma rule, and an isolated surrogate stays as it is.
fn map_case(units: &[u16], upper: bool) -> Vec<u16> {
    let mut out = Vec::with_capacity(units.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut Vec<u16>| {
        if run.is_empty() { return; }
        let mapped = if upper { run.to_uppercase() } else { run.to_lowercase() };
        out.extend(mapped.encode_utf16());
        run.clear();
    };
    for unit in char::decode_utf16(units.iter().copied()) {
        match unit {
            Ok(character) => run.push(character),
            Err(error) => {
                flush(&mut run, &mut out);
                out.push(error.unpaired_surrogate());
            }
        }
    }
    flush(&mut run, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::TokenizerId;
    use risunest_ir::stage::HostRequest;
    use risunest_ir::Limits;
    use std::sync::{atomic::AtomicBool, Arc};

    /// The case alternates map with Rust's root tables: U+A7D3 upper-cases to U+A7D2 (new in Unicode 17), and `i` to
    /// `I` whatever the default locale.
    #[test]
    fn case_alternates_follow_the_root_mapping_of_rust_tables() {
        let limits = Limits { max_owned_bytes: 16 << 20, max_json_bytes: 1 << 20, max_text_units: 1 << 20, max_values: 1 << 16,
            max_depth: 64, max_work: 1 << 32 };
        let budget = Budget::new(limits, Arc::new(AtomicBool::new(false))).unwrap();
        let data = Text::from_str("\u{a7d3}i", &budget).unwrap();
        let mut ban = StrongBan::new(Encoder::new(TokenizerId::Plugin));
        let tokenizer = Text::from_str("synthetic", &budget).unwrap();
        let mut step = ban.start(&data, json::parse("{}", &budget).unwrap(), &tokenizer, None, &budget);
        let mut texts = Vec::new();
        while let Ok(Step::NeedsHost(HostRequest::PluginTokenizer { text })) = &step {
            texts.push(String::from_utf16_lossy(&text.units().collect::<Vec<_>>()));
            step = ban.resume(HostReply::Tokens(vec![texts.len() as f64]), &budget);
        }
        assert!(matches!(step, Ok(Step::Done(BanResult { store: Some(_), .. }))), "{step:?}");
        for alternate in ["\u{a7d2}I", "\u{a7d2}i"] {
            assert!(texts.iter().any(|text| text.starts_with(alternate)), "{alternate:?} in {texts:?}");
        }
    }
}
