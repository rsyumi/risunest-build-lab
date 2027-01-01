//! The dynamic asset pass of `applyScriptRegex`, before the response parser.

use crate::native_generation::{modules::Evaluation, trigger_similarity::AssetSearch};
use risunest_ir::{stage::{ScriptOutput, StageError}, Budget, Charge, Text, TextBuilder, Value};
use risunest_prompt::machine::{pinned_assets, PromptAssetList};
use risunest_render::{asset_name_ranges, AssetTag};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

pub(in crate::native_generation) enum Source {
    Inline(Text),
    Pinned(Arc<dyn PromptAssetList>),
}

fn asset_name(asset: &Value, budget: &Budget) -> Result<Option<Text>, StageError> {
    budget.work(1)?;
    let Some(name) = asset.stored_list().first() else { return Ok(None) };
    Ok(name.stored_text(budget)?.filter(|name| name.len_units() != 0))
}

pub(in crate::native_generation) fn sources(evaluation: &Evaluation, budget: &Budget) -> Result<Option<Vec<Source>>, StageError> {
    if !evaluation.dynamic_assets { return Ok(None); }
    let mut sources = Vec::new();
    let mut collect = |record: &Value, key: &[u8]| -> Result<(), StageError> {
        let value = record.get(key, budget)?;
        if let Some(list) = pinned_assets(&evaluation.input.assets, value, budget)? {
            sources.push(Source::Pinned(list.clone()));
        } else {
            for asset in value.map_or(&[][..], Value::stored_list) {
                if let Some(name) = asset_name(asset, budget)? { sources.push(Source::Inline(name)); }
            }
        }
        Ok(())
    };
    collect(&evaluation.input.character, b"additionalAssets")?;
    for module in evaluation.modules.records() { collect(module, b"assets")?; }
    Ok((!sources.is_empty()).then_some(sources))
}

// One ticket can see the same name in previews, at the terminal pass and on both sides of Continue.
type Match = (Option<Arc<Text>>, Charge);

#[derive(Clone, Default)]
pub(in crate::native_generation) struct AssetMatches(Arc<Mutex<HashMap<[u8; 32], Match>>>);

pub(in crate::native_generation) struct DynamicAssets {
    sources: Vec<Source>,
    names: Vec<Text>,
    search: AssetSearch,
    cache: AssetMatches,
    identity: Sha256,
}

impl DynamicAssets {
    pub(in crate::native_generation) fn new(sources: Vec<Source>, search: AssetSearch, cache: AssetMatches) -> Self {
        let mut identity = Sha256::new();
        let (model, url, custom) = search.identity();
        for field in [model, url, custom] {
            identity.update(field.len().to_le_bytes());
            identity.update(field.as_bytes());
        }
        Self { sources, names: Vec::new(), search, cache, identity }
    }

    // Stream setup and plain replies need neither the ordered names nor their cache key.
    fn prepare(&mut self, budget: &Budget) -> Result<(), StageError> {
        let mut names = Vec::new();
        for source in std::mem::take(&mut self.sources) {
            match source {
                Source::Inline(name) => names.push(name),
                Source::Pinned(list) => {
                    let mut result = Ok(());
                    list.read(&mut |asset| {
                        result = asset_name(asset, budget).map(|name| names.extend(name));
                        result.is_ok()
                    })?;
                    result?;
                }
            }
        }
        self.identity.update(names.len().to_le_bytes());
        for name in &names {
            self.identity.update(name.len_units().to_le_bytes());
            for unit in name.units() { self.identity.update(unit.to_le_bytes()); }
        }
        self.names = names;
        Ok(())
    }

    fn best(&mut self, name: &[u16], budget: &Budget) -> Result<Option<Arc<Text>>, StageError> {
        if !self.sources.is_empty() { self.prepare(budget)?; }
        if self.names.is_empty() { return Ok(None); }
        budget.work(name.len())?;
        let mut digest = self.identity.clone();
        for unit in name { digest.update(unit.to_le_bytes()); }
        let key: [u8; 32] = digest.finalize().into();
        if let Some((best, _)) = self.cache.0.lock().unwrap_or_else(PoisonError::into_inner).get(&key) {
            return Ok(best.clone());
        }
        let query = Text::from_units(name, budget)?;
        budget.work(self.names.len())?;
        let best = if self.names.contains(&query) { None } else {
            self.search.best(&self.names, query)?.filter(|best| best.len_units() != 0).map(Arc::new)
        };
        budget.check()?;
        let charge = budget.reserve_owned(std::mem::size_of::<([u8; 32], Match)>())?;
        self.cache.0.lock().unwrap_or_else(PoisonError::into_inner).insert(key, (best.clone(), charge));
        Ok(best)
    }

    pub(super) fn run(&mut self, mut output: ScriptOutput, budget: &Budget) -> Result<ScriptOutput, StageError> {
        budget.work(output.text.len_units())?;
        if output.text.as_unicode().is_some_and(|text| !text.contains("{{")) { return Ok(output); }
        let _source = budget.reserve_owned(output.text.len_units().saturating_mul(2))?;
        let source: Vec<_> = output.text.units().collect();
        let mut result = TextBuilder::new(budget)?;
        let mut start = 0;
        for (tag, range) in asset_name_ranges(&source, budget)?.as_slice() {
            if matches!(tag, AssetTag::Emotion | AssetTag::Source) { continue; }
            let name = &source[range.clone()];
            // A broken opener can span intervening reply text up to another tag's closing braces.
            if name.first() == Some(&0x7d) || name.windows(2).any(|pair| pair == [0x7b, 0x7b]) { continue; }
            let Some(best) = self.best(name, budget)? else { continue };
            for unit in source[start..range.start].iter().copied().chain(best.units()) { result.unit(unit)?; }
            start = range.end;
        }
        if start != 0 {
            for &unit in &source[start..] { result.unit(unit)?; }
            output.text = result.finish()?;
        }
        Ok(output)
    }
}
