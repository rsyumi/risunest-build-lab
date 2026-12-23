//! The asset lists of a character and its modules. A long one stays out of the records an evaluation parses: the record
//! holds a reference, and the list is read, and its names are indexed, once something looks an asset up.

use crate::persistent_store::asset_lists::{long_list, member};
use crate::render_display_cbs::history::StoredConversation;
use risunest_cbs_experimental::cbs::processor::{AssetEntries, AssetReader};
use risunest_ir::stage::StageError;
use risunest_ir::{budget::Charge, json::{parse_json, stringify}, Budget, Limits, Text, Value};
use serde_json::value::RawValue;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The longest list a record holds itself.
pub(crate) const INLINE_BYTES: usize = 16 * 1024;
/// The longest list that is read, whose entries `u32` offsets reach.
const MAX_BYTES: usize = 256 << 20;
const REFERENCE: &str = "assetList";

/// The list a reference stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum AssetOwner {
    Additional,
    Emotions,
    /// Of the module at this position among the stored ones.
    Module(usize),
    /// The page sent it, at this position among those it sent.
    Unsaved(usize),
}

impl AssetOwner {
    /// The JSON a record holds in place of the list. It is an object, which no list is.
    pub(crate) fn reference(self) -> String {
        let (kind, position) = match self {
            Self::Additional => ("additional", 0),
            Self::Emotions => ("emotions", 0),
            Self::Module(position) => ("module", position),
            Self::Unsaved(position) => ("unsaved", position),
        };
        format!(r#"{{"{REFERENCE}":["{kind}",{position}]}}"#)
    }

    /// The list `value` refers to; `None` for a list the record holds itself and for any other value.
    pub(crate) fn of(value: Option<&Value>, budget: &Budget) -> Result<Option<Self>, StageError> {
        let Some(value @ Value::Object(_)) = value else { return Ok(None) };
        let Some([Value::Text(kind), Value::Number(position)]) = value.get(REFERENCE.as_bytes(), budget)?.and_then(Value::array) else { return Ok(None) };
        let position = *position as usize;
        Ok([("additional", Self::Additional), ("emotions", Self::Emotions), ("module", Self::Module(position)), ("unsaved", Self::Unsaved(position))]
            .into_iter().find(|(name, _)| kind.equals_ascii(name.as_bytes())).map(|(_, owner)| owner))
    }
}

fn invalid() -> StageError { StageError::Invalid("asset-list".into()) }

/// The name a lookup compares: `toLowerCase`, with a replacement character for an isolated surrogate.
fn lower(name: &Text) -> String {
    match name.as_unicode() {
        Some(value) => value.to_lowercase(),
        None => String::from_utf16_lossy(&name.units().collect::<Vec<_>>()).to_lowercase(),
    }
}

/// `normalizeFuzzyAssetName` of a name in lower case.
fn fuzzy_name(mut name: &str) -> Vec<u16> {
    for ext in [".webp", ".png", ".jpg", ".jpeg", ".gif", ".mp4", ".webm", ".avi", ".m4p", ".m4v", ".mp3", ".wav", ".ogg"] {
        if let Some(base) = name.strip_suffix(ext) { name = base; }
    }
    // normalizeFuzzyAssetName's /[_ -.]/ includes the ASCII range from space to period.
    name.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}').encode_utf16()
        .filter(|unit| *unit != 95 && !(32..=46).contains(unit)).collect()
}

fn distance(left: &[u16], right: &[u16], budget: &Budget) -> Result<usize, StageError> {
    let _charge = budget.reserve_owned((right.len() + 1) * size_of::<usize>())?;
    let mut row: Vec<_> = (0..=right.len()).collect();
    for (i, a) in left.iter().enumerate() {
        budget.work(right.len() + 1)?;
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, b) in right.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (diagonal + usize::from(a != b)).min(1 + above.min(row[j]));
            diagonal = above;
        }
    }
    Ok(row[right.len()])
}

/// A budget for the parts of a list that never reach an evaluation; `MAX_BYTES` bounds them.
fn scratch() -> Result<Budget, StageError> {
    Ok(Budget::new(Limits { max_owned_bytes: 1 << 30, max_json_bytes: MAX_BYTES, max_text_units: MAX_BYTES, max_values: usize::MAX,
        max_depth: 128, max_work: usize::MAX }, Arc::default())?)
}

/// A looked-up asset. `ext` is undefined, as null is, when `None`.
pub(crate) struct Asset { pub(crate) path: Text, pub(crate) ext: Option<Text> }

/// A name of the list and the entry it is of.
type Name = (Box<str>, u32);
/// A name similar ones are compared with, by its position among the names.
type Similar = (u32, Box<[u16]>);

/// One asset list as JSON. Its entries are found and indexed by the first lookup that needs them, for the later ones too.
pub(crate) struct AssetList {
    json: String,
    /// Where each entry starts and ends.
    entries: Mutex<Option<Arc<[(u32, u32)]>>>,
    /// By name, and then in list order.
    names: Mutex<Option<Arc<[Name]>>>,
    /// The first entry of each name, in list order.
    similar: Mutex<Option<Arc<[Similar]>>>,
}

fn built<T: ?Sized>(index: &Mutex<Option<Arc<T>>>, build: impl FnOnce() -> Result<Arc<T>, StageError>) -> Result<Arc<T>, StageError> {
    // A row that waits here finds what the one before it built.
    let mut index = index.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(index) = &*index { return Ok(index.clone()); }
    let value = build()?;
    *index = Some(value.clone());
    Ok(value)
}

impl AssetList {
    pub(crate) fn new(json: String) -> Result<Self, StageError> {
        if json.len() > MAX_BYTES { return Err(StageError::Limit("asset-list".into())); }
        Ok(Self { json, entries: Mutex::default(), names: Mutex::default(), similar: Mutex::default() })
    }

    // A value that is no array reads as an empty list.
    fn entries(&self) -> Result<Arc<[(u32, u32)]>, StageError> {
        built(&self.entries, || {
            if !self.json.starts_with('[') { return Ok(Arc::default()); }
            let first = self.json.as_ptr() as usize;
            Ok(serde_json::from_str::<Vec<&RawValue>>(&self.json).map_err(|_| invalid())?.into_iter().map(|entry| {
                let start = entry.get().as_ptr() as usize - first;
                (start as u32, (start + entry.get().len()) as u32)
            }).collect())
        })
    }

    fn entry(&self, (start, end): (u32, u32)) -> &str { &self.json[start as usize..end as usize] }

    /// Passes the entries to `visit` in list order until it returns false.
    fn visit(&self, visit: &mut dyn FnMut(&Value) -> bool) -> Result<(), StageError> {
        let scratch = scratch()?;
        for entry in &*self.entries()? {
            if !visit(&parse_json(self.entry(*entry), &scratch)?) { break; }
        }
        Ok(())
    }

    // An entry without a name or a path, which null is too, is no asset.
    fn names(&self, budget: &Budget) -> Result<Arc<[Name]>, StageError> {
        built(&self.names, || {
            let scratch = scratch()?;
            let mut names = Vec::new();
            for (at, entry) in (0u32..).zip(&*self.entries()?) {
                if at % 256 == 0 { budget.check()?; }
                let entry = self.entry(*entry);
                if !entry.starts_with('[') { continue; }
                let parts: Vec<&RawValue> = serde_json::from_str(entry).map_err(|_| invalid())?;
                let [name, path, ..] = parts[..] else { continue };
                if path.get() == "null" { continue; }
                let Some(name) = parse_json(name.get(), &scratch)?.stored_text(&scratch)? else { continue };
                names.push((lower(&name).into_boxed_str(), at));
            }
            names.sort_unstable();
            Ok(names.into())
        })
    }

    /// The entries named `name`, given in lower case, in list order.
    fn named(&self, name: &str, budget: &Budget) -> Result<Vec<u32>, StageError> {
        let names = self.names(budget)?;
        let start = names.partition_point(|(known, _)| **known < *name);
        Ok(names[start..].iter().take_while(|(known, _)| **known == *name).map(|(_, at)| *at).collect())
    }

    fn parsed(&self, at: u32, budget: &Budget) -> Result<Value, StageError> {
        Ok(parse_json(self.entry(self.entries()?[at as usize]), budget)?)
    }

    fn asset(&self, at: u32, budget: &Budget) -> Result<Asset, StageError> {
        let entry = self.parsed(at, budget)?;
        let [_, path, rest @ ..] = entry.stored_list() else { return Err(invalid()) };
        Ok(Asset { path: path.stored_text(budget)?.ok_or_else(invalid)?, ext: rest.first().unwrap_or(&Value::Undefined).stored_text(budget)? })
    }

    /// The assets named `name` in any case, in list order.
    pub(crate) fn assets(&self, name: &str, budget: &Budget) -> Result<Vec<Asset>, StageError> {
        self.named(name, budget)?.into_iter().map(|at| self.asset(at, budget)).collect()
    }

    /// The path of the first entry whose name is exactly `name`, both being text.
    pub(crate) fn image(&self, name: &Text, budget: &Budget) -> Result<Option<Text>, StageError> {
        for at in self.named(&lower(name), budget)? {
            let entry = self.parsed(at, budget)?;
            if let [Value::Text(known), Value::Text(path), ..] = entry.stored_list() {
                if known.equals(name) { return Ok(Some(path.copy(budget)?)); }
            }
        }
        Ok(None)
    }

    /// The path of the emotion `name` names in any case, the last of several.
    pub(crate) fn emotion(&self, name: &Text, budget: &Budget) -> Result<Option<Text>, StageError> {
        let last = self.named(&lower(name), budget)?.pop();
        Ok(last.map(|at| self.asset(at, budget)).transpose()?.map(|asset| asset.path))
    }

    fn similar(&self, names: &[Name], budget: &Budget) -> Result<Arc<[Similar]>, StageError> {
        built(&self.similar, || {
            budget.check()?;
            let mut first: Vec<u32> = (0..names.len() as u32).filter(|&at| at == 0 || names[at as usize - 1].0 != names[at as usize].0).collect();
            first.sort_unstable_by_key(|&at| names[at as usize].1);
            Ok(first.into_iter().map(|at| (at, fuzzy_name(&names[at as usize].0).into_boxed_slice())).collect())
        })
    }

    /// The name closest to `name` within `limit` edits, the first of several as close.
    fn closest(&self, name: &str, mut limit: usize, budget: &Budget) -> Result<Option<String>, StageError> {
        let names = self.names(budget)?;
        let target = fuzzy_name(name);
        let mut closest = None;
        for (at, candidate) in &*self.similar(&names, budget)? {
            budget.work(1)?;
            if candidate.len().abs_diff(target.len()) > limit { continue; }
            let d = distance(&target, candidate, budget)?;
            if d <= limit {
                closest = Some(*at);
                if d == 0 { break; }
                limit = d - 1;
            }
        }
        Ok(closest.map(|at| names[at as usize].0.to_string()))
    }
}

/// The lists that were looked up for a character, with the revision each was read at.
struct KnownCharacter {
    id: Option<String>,
    lists: HashMap<AssetOwner, (i64, Arc<AssetList>)>,
    /// The revision looked up last, and the lists that lost their place to another one there. A module can move.
    replaced: (i64, Vec<Arc<AssetList>>),
}

/// The lists that were looked up for the characters whose records were opened last. The displays and the texts that open
/// them again, at this or a later revision, share the index of each list that is still the same.
#[derive(Default)]
pub(crate) struct KnownLists(Mutex<VecDeque<KnownCharacter>>);

impl KnownLists {
    const CHARACTERS: usize = 2;

    fn lock(&self) -> MutexGuard<'_, VecDeque<KnownCharacter>> { self.0.lock().unwrap_or_else(PoisonError::into_inner) }

    /// Notes that records of the character `id` were opened, which ends the lists of the one before the last.
    pub(crate) fn open(&self, id: Option<&str>) {
        let mut known = self.lock();
        let character = known.iter().position(|known| known.id.as_deref() == id).and_then(|at| known.remove(at))
            .unwrap_or_else(|| KnownCharacter { id: id.map(str::to_owned), lists: HashMap::new(), replaced: Default::default() });
        known.push_front(character);
        known.truncate(Self::CHARACTERS);
    }

    /// The list of `owner` for the character `id` at `revision`, whose JSON `read` gives.
    pub(crate) fn list(&self, id: Option<&str>, owner: AssetOwner, revision: i64, read: impl FnOnce() -> Result<String, StageError>)
        -> Result<Arc<AssetList>, StageError> {
        let list = self.lock().iter().find(|known| known.id.as_deref() == id).and_then(|known| known.lists.get(&owner).cloned());
        if let Some((_, list)) = list.filter(|(at, _)| *at == revision) { return Ok(list); }
        // Whoever opens records holds the store and waits for this lock, so it is free while the store is read.
        let json = read()?;
        let list = match self.same(&json) { Some(list) => list, None => Arc::new(AssetList::new(json)?) };
        if let Some(known) = self.lock().iter_mut().find(|known| known.id.as_deref() == id) {
            if known.replaced.0 != revision { known.replaced = (revision, Vec::new()); }
            let former = known.lists.insert(owner, (revision, list.clone()));
            known.replaced.1.extend(former.map(|(_, former)| former).filter(|former| !Arc::ptr_eq(former, &list)));
        }
        Ok(list)
    }

    fn same(&self, json: &str) -> Option<Arc<AssetList>> {
        self.lock().iter().flat_map(|known| known.lists.values().map(|(_, list)| list).chain(&known.replaced.1))
            .find(|list| list.json == json).cloned()
    }
}

/// The lists an additional asset is looked up in: the character's and then those of its modules.
pub(crate) struct AssetIndex {
    pub(crate) character: Option<Arc<AssetList>>,
    pub(crate) modules: Vec<Arc<AssetList>>,
    /// How many edits a name of the character may be away; `None` finds only the name itself.
    pub(crate) threshold: Option<usize>,
    /// The names found by similarity. TypeScript puts the asset it found in place of all assets of that name.
    pub(crate) replaced: Vec<String>,
}

impl AssetIndex {
    // The first asset of a name gives the extension, and later ones of the same extension add their paths.
    fn exact(&self, name: &str, budget: &Budget) -> Result<Option<(Vec<Text>, Option<Text>)>, StageError> {
        let mut found: Option<(Vec<Text>, Option<Text>)> = None;
        for list in self.character.iter().chain(&self.modules) {
            for Asset { path, ext } in list.assets(name, budget)? {
                match &mut found {
                    None => {
                        found = Some((vec![path], ext));
                        if self.replaced.iter().any(|replaced| replaced == name) { return Ok(found); }
                    }
                    Some((paths, first)) if *first == ext => paths.push(path),
                    Some(_) => {}
                }
            }
        }
        Ok(found)
    }

    /// The paths and the extension of the asset `name` names.
    pub(crate) fn find(&mut self, name: &Text, budget: &Budget) -> Result<Option<(Vec<Text>, Option<Text>)>, StageError> {
        let name = lower(name);
        if let Some(found) = self.exact(&name, budget)? { return Ok(Some(found)); }
        let (Some(limit), Some(list)) = (self.threshold, &self.character) else { return Ok(None) };
        let Some(name) = list.closest(&name, limit, budget)? else { return Ok(None) };
        if !self.replaced.contains(&name) { self.replaced.push(name.clone()); }
        self.exact(&name, budget)
    }
}

/// Where the lists that the records of one evaluation refer to are read.
#[derive(Clone)]
pub(crate) struct AssetLists { stored: Arc<StoredConversation>, unsaved: Arc<Vec<Arc<AssetList>>> }

impl AssetLists {
    pub(crate) fn new(stored: Arc<StoredConversation>, unsaved: Vec<Arc<AssetList>>) -> Self { Self { stored, unsaved: Arc::new(unsaved) } }

    pub(crate) fn list(&self, owner: AssetOwner) -> Result<Arc<AssetList>, StageError> {
        match owner {
            AssetOwner::Unsaved(position) => self.unsaved.get(position).cloned().ok_or_else(invalid),
            owner => self.stored.assets(owner),
        }
    }
}

struct Reader { lists: AssetLists, owner: AssetOwner }

impl fmt::Debug for Reader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{:?}", self.owner) }
}

impl AssetReader for Reader {
    fn read(&self, visit: &mut dyn FnMut(&Value) -> bool) -> Result<(), StageError> { self.lists.list(self.owner)?.visit(visit) }
}

fn lists_of(lists: Option<&AssetLists>) -> Result<&AssetLists, StageError> { lists.ok_or(StageError::Unsupported("asset-list".into())) }

/// The list a record's `value` refers to, still unread.
pub(crate) fn stored_entries(value: Option<&Value>, lists: Option<&AssetLists>, budget: &Budget) -> Result<Option<AssetEntries>, StageError> {
    let Some(owner) = AssetOwner::of(value, budget)? else { return Ok(None) };
    Ok(Some(AssetEntries::Stored(Arc::new(Reader { lists: lists_of(lists)?.clone(), owner }))))
}

/// A record's list, still unread when the record only refers to it.
pub(crate) enum AssetSource {
    Stored(AssetOwner),
    Held { list: Arc<AssetList>, _charge: Charge },
}

impl AssetSource {
    pub(crate) fn of(value: Option<&Value>, budget: &Budget) -> Result<Option<Self>, StageError> {
        if let Some(owner) = AssetOwner::of(value, budget)? { return Ok(Some(Self::Stored(owner))); }
        let Some(value @ Value::Array(_)) = value else { return Ok(None) };
        let json = stringify(value, budget)?.ok_or_else(invalid)?;
        let json = json.as_unicode().ok_or_else(invalid)?;
        // The text and about twice its size for the indexes.
        let _charge = budget.reserve_owned(json.len().saturating_mul(3))?;
        Ok(Some(Self::Held { list: Arc::new(AssetList::new(json.to_owned())?), _charge }))
    }

    pub(crate) fn list(&self, lists: Option<&AssetLists>) -> Result<Arc<AssetList>, StageError> {
        match self {
            Self::Stored(owner) => lists_of(lists)?.list(*owner),
            Self::Held { list, .. } => Ok(list.clone()),
        }
    }
}

/// The object text `json` with a reference in place of a long list in `field`, which joins `unsaved`. The page also sends
/// the lists it did not change, whose index is one of `known`.
fn apart(json: &str, field: &str, known: &KnownLists, unsaved: &mut Vec<Arc<AssetList>>) -> Result<Option<String>, StageError> {
    let Some(list) = long_list(json, field) else { return Ok(None) };
    let owner = AssetOwner::Unsaved(unsaved.len());
    unsaved.push(match known.same(&json[list.clone()]) { Some(list) => list, None => Arc::new(AssetList::new(json[list.clone()].to_owned())?) });
    Ok(Some([&json[..list.start], &owner.reference(), &json[list.end..]].concat()))
}

/// The unsaved character fields `json` without its long asset lists.
pub(crate) fn unsaved_character(json: &str, known: &KnownLists, unsaved: &mut Vec<Arc<AssetList>>) -> Result<Option<String>, StageError> {
    let character = apart(json, "additionalAssets", known, unsaved)?;
    let emotions = apart(character.as_deref().unwrap_or(json), "emotionImages", known, unsaved)?;
    Ok(emotions.or(character))
}

/// The unsaved settings `json` without the long asset lists of its modules.
pub(crate) fn unsaved_settings(json: &str, known: &KnownLists, unsaved: &mut Vec<Arc<AssetList>>) -> Result<Option<String>, StageError> {
    if json.len() <= INLINE_BYTES { return Ok(None); }
    let Some(range) = member(json, "modules") else { return Ok(None) };
    let Ok(modules) = serde_json::from_str::<Vec<&RawValue>>(&json[range.clone()]) else { return Ok(None) };
    let before = unsaved.len();
    let mut texts = Vec::with_capacity(modules.len());
    for module in modules { texts.push(apart(module.get(), "assets", known, unsaved)?.unwrap_or_else(|| module.get().to_owned())); }
    Ok((unsaved.len() > before).then(|| [&json[..range.start], "[", &texts.join(","), "]", &json[range.end..]].concat()))
}

#[cfg(test)]
#[path = "asset_lists_tests.rs"]
mod tests;
