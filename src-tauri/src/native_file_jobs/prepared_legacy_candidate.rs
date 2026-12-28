use super::card_mapping::{MAPPING_LIMITS, MAPPING_STACK_BYTES};
use super::error::{cancelled, io_error};
use super::restore::pocket_features::{self, Origin};
use super::restore::{self, HISTORICAL_RISU_PREFIX, LEGACY_RISU_SAVE_PREFIX};
use super::{JobControl, NativeJobError};
use flate2::bufread::{DeflateDecoder, GzDecoder, ZlibDecoder};
use risunest_formats::{appearance, database_defaults::Platform, ids::{Ids, RandomIds}, persistence, risusave};
use risunest_ir::{clock::{Clock, System}, json, rng::OsEntropy, stage::StageError, Budget, Limits, Value as Ir};
use rmp::Marker;
use rmpv::{decode, Value as Packed};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Write};

const CANDIDATE_BYTES: usize = 24 << 20;
const CANDIDATE_VALUES: usize = 1 << 19;
const CANDIDATE_LIMITS: Limits = Limits { max_work: 1 << 28, ..MAPPING_LIMITS };
const CHUNK_BYTES: usize = 64 << 10;
const COLD_CHAT_PREFIX: &str = "\u{ef01}COLDSTORAGE\u{ef01}";

/// `Some` is a detached candidate ready for staged replacement. `None` leaves
/// the source available for the renderer compatibility path.
pub(super) fn prepare(
    source: &mut File,
    total_bytes: u64,
    job: &JobControl,
) -> Result<Option<Value>, NativeJobError> {
    check_stop(job)?;
    if total_bytes > CANDIDATE_BYTES as u64 { return Ok(None); }
    let output = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("prepare-official-legacy".into())
            .stack_size(MAPPING_STACK_BYTES)
            .spawn_scoped(scope, || {
                let mut source_bytes = Vec::new();
                if !read_bounded(source, &mut source_bytes, job, io_error)?
                    || source_bytes.len() as u64 != total_bytes
                {
                    return Err(NativeJobError::new("invalid-source", "official legacy source length changed"));
                }
                let Some(database) = decode_source(&source_bytes, job)? else { return Ok(None) };
                drop(source_bytes);
                prepare_candidate(database, &System, &mut RandomIds(OsEntropy), job)
            })
            .map(|worker| worker.join())
    });
    check_stop(job)?;
    match output {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err(NativeJobError::new("job-error", "official legacy preparation worker failed")),
        Err(error) => Err(io_error(error)),
    }
}

fn check_stop(job: &JobControl) -> Result<(), NativeJobError> {
    if job.is_cancel_requested() {
        return Err(cancelled("official legacy restore cancelled"));
    }
    Ok(())
}

fn corrupt(message: &'static str) -> NativeJobError {
    NativeJobError::new("corrupt-input", message)
}

fn invalid_database() -> NativeJobError {
    NativeJobError::new("invalid-input", "invalid official legacy database snapshot")
}

fn read_bounded(
    mut reader: impl Read,
    output: &mut Vec<u8>,
    job: &JobControl,
    read_error: impl Fn(io::Error) -> NativeJobError,
) -> Result<bool, NativeJobError> {
    let mut chunk = [0; CHUNK_BYTES];
    loop {
        check_stop(job)?;
        match reader.read(&mut chunk) {
            Ok(0) => return Ok(true),
            Ok(read) if read > CANDIDATE_BYTES - output.len() => return Ok(false),
            Ok(read) => output.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(read_error(error)),
        }
    }
}

fn decode_source(bytes: &[u8], job: &JobControl) -> Result<Option<Value>, NativeJobError> {
    let (kind, payload) = if let Some(payload) = bytes.strip_prefix(HISTORICAL_RISU_PREFIX) {
        (7, payload)
    } else if let Some((&kind @ (7 | 8 | 9), payload)) =
        bytes.strip_prefix(LEGACY_RISU_SAVE_PREFIX).and_then(<[u8]>::split_first)
    {
        (kind, payload)
    } else {
        return Err(corrupt("invalid official legacy RisuSave header"));
    };

    let mut decoded = Vec::new();
    let mut remaining = payload;
    let packed_bytes = if kind == 7 {
        payload
    } else {
        let complete = {
            let mut inflater: Box<dyn Read + '_> = if kind == 9 || payload.starts_with(&[0x1f, 0x8b]) {
                Box::new(GzDecoder::new(&mut remaining))
            } else if restore::is_zlib_header(payload) {
                Box::new(ZlibDecoder::new(&mut remaining))
            } else {
                Box::new(DeflateDecoder::new(&mut remaining))
            };
            read_bounded(&mut inflater, &mut decoded, job, |_| corrupt("invalid official legacy compression"))?
        };
        if !complete { return Ok(None); }
        if !remaining.is_empty() { return Err(corrupt("extra bytes after official legacy compression")); }
        decoded.as_slice()
    };
    // The historical decoder also accepts compressed JSON. Let the existing
    // path handle this alternate payload after checking its syntax.
    if kind == 8 && packed_bytes.iter().copied().find(|byte| !byte.is_ascii_whitespace()) == Some(b'{') {
        serde_json::from_slice::<&serde_json::value::RawValue>(packed_bytes)
            .map_err(|_| corrupt("invalid compressed official legacy JSON"))?;
        return Ok(None);
    }
    if !preflight_messagepack(packed_bytes, kind == 8, job)? { return Ok(None); }

    let mut input = packed_bytes;
    let packed = match decode::read_value_with_max_depth(&mut input, MAPPING_LIMITS.max_depth * 3) {
        Ok(value) => value,
        Err(decode::Error::DepthLimitExceeded) => return Ok(None),
        Err(_) => return Err(corrupt("invalid official legacy MessagePack")),
    };
    check_stop(job)?;
    if !supported_values(&packed) { return Ok(None); }
    restore::prepared_legacy_json(packed, job)?.ok_or_else(invalid_database).map(Some)
}

/// Scan the ordinary MessagePack frame before allocating decoded values. Packed
/// zero-byte values and bin-to-JSON expansion cost considerably more than their
/// wire size. Standard extensions with a self-contained body are scanned to
/// the end even when they require compatibility.
fn preflight_messagepack(
    mut source: &[u8],
    default_numbers: bool,
    job: &JobControl,
) -> Result<bool, NativeJobError> {
    let mut pending = 1u64;
    let mut values = 0usize;
    let mut binary = 0usize;
    let mut supported = true;
    while pending != 0 {
        if values & 4095 == 0 { check_stop(job)?; }
        if pending > source.len() as u64 { return Err(corrupt("truncated official legacy MessagePack")); }
        pending -= 1;
        values += 1;
        let marker = Marker::from_u8(take(&mut source, 1)?[0]);
        match marker {
            Marker::FixMap(size) => pending += u64::from(size) * 2,
            Marker::Map16 => pending += length::<2>(&mut source)? as u64 * 2,
            Marker::Map32 => pending += length::<4>(&mut source)? as u64 * 2,
            Marker::FixArray(size) => pending += u64::from(size),
            Marker::Array16 => pending += length::<2>(&mut source)? as u64,
            Marker::Array32 => pending += length::<4>(&mut source)? as u64,
            Marker::FixPos(_) | Marker::FixNeg(_) | Marker::Null | Marker::False | Marker::True => {}
            Marker::Reserved => supported = false,
            Marker::U8 | Marker::I8 => { take(&mut source, 1)?; }
            Marker::U16 | Marker::I16 => { take(&mut source, 2)?; }
            Marker::U32 | Marker::I32 | Marker::F32 => { take(&mut source, 4)?; }
            Marker::U64 | Marker::I64 | Marker::F64 => {
                take(&mut source, 8)?;
                if default_numbers && marker != Marker::F64 { supported = false; }
            }
            Marker::FixStr(size) => { take(&mut source, size.into())?; }
            Marker::Str8 => { take_sized::<1>(&mut source)?; }
            Marker::Str16 => { take_sized::<2>(&mut source)?; }
            Marker::Str32 => { take_sized::<4>(&mut source)?; }
            Marker::Bin8 => binary += take_sized::<1>(&mut source)?.len(),
            Marker::Bin16 => binary += take_sized::<2>(&mut source)?.len(),
            Marker::Bin32 => binary += take_sized::<4>(&mut source)?.len(),
            ext => {
                let size = match ext {
                    Marker::FixExt1 => 1, Marker::FixExt2 => 2, Marker::FixExt4 => 4,
                    Marker::FixExt8 => 8, Marker::FixExt16 => 16,
                    Marker::Ext8 => length::<1>(&mut source)?,
                    Marker::Ext16 => length::<2>(&mut source)?,
                    Marker::Ext32 => length::<4>(&mut source)?,
                    _ => unreachable!("other MessagePack markers handled above"),
                };
                let code = take(&mut source, 1)?[0];
                let data = take(&mut source, size)?;
                // These msgpackr extensions can consume subsequent values as
                // part of their own grammar. Only msgpackr can validate that
                // grammar during compatibility restore.
                match code {
                    0x62 | 0x65 | 0x69 | 0x72 | 0x73 | 0x78 => return Ok(false),
                    0x00 if data == [0] => {}
                    0x00 | 0x42 | 0x70 | 0x74 | 0xff => supported = false,
                    _ => return Err(corrupt("unknown official legacy MessagePack extension")),
                }
            }
        }
    }
    check_stop(job)?;
    if !source.is_empty() { return Err(corrupt("extra bytes after official legacy MessagePack")); }
    Ok(supported && values.saturating_add(binary) <= CANDIDATE_VALUES)
}

fn take<'a>(source: &mut &'a [u8], size: usize) -> Result<&'a [u8], NativeJobError> {
    let (head, tail) = source.split_at_checked(size)
        .ok_or_else(|| corrupt("truncated official legacy MessagePack"))?;
    *source = tail;
    Ok(head)
}

fn length<const N: usize>(source: &mut &[u8]) -> Result<usize, NativeJobError> {
    let mut bytes = [0u8; 4];
    bytes[4 - N..].copy_from_slice(take(source, N)?);
    Ok(u32::from_be_bytes(bytes) as usize)
}

fn take_sized<'a, const N: usize>(source: &mut &'a [u8]) -> Result<&'a [u8], NativeJobError> {
    let size = length::<N>(source)?;
    take(source, size)
}

fn supported_values(value: &Packed) -> bool {
    match value {
        Packed::Array(items) => items.iter().all(supported_values),
        Packed::Map(items) => items.iter().all(|(key, value)| key.as_str().is_some() && supported_values(value)),
        Packed::String(value) => value.as_str().is_some(),
        _ => true,
    }
}

fn prepare_candidate(
    database: Value,
    clock: &dyn Clock,
    ids: &mut dyn Ids,
    job: &JobControl,
) -> Result<Option<Value>, NativeJobError> {
    let budget = Budget::new(CANDIDATE_LIMITS, job.cancellation_flag()).map_err(|_| worker_failed())?;
    match run_candidate(database, clock, ids, &budget) {
        Ok(candidate) => Ok(candidate),
        Err(StageError::Cancelled) => Err(cancelled("official legacy restore cancelled")),
        Err(StageError::Invalid(reason)) if reason == "officialDatabaseShape" => Err(invalid_database()),
        Err(StageError::Limit(_) | StageError::Unsupported(_)) => Ok(None),
        Err(_) => Err(worker_failed()),
    }
}

fn worker_failed() -> NativeJobError {
    NativeJobError::new("job-error", "official legacy database preparation failed")
}

fn run_candidate(
    mut database: Value,
    clock: &dyn Clock,
    ids: &mut dyn Ids,
    budget: &Budget,
) -> Result<Option<Value>, StageError> {
    let invalid = || StageError::Invalid("officialDatabaseShape".into());
    let root = database.as_object_mut().ok_or_else(invalid)?;
    pocket_features::root(root);
    if let Some(Value::Array(personas)) = root.get_mut("personas") {
        let mut existing = HashSet::new();
        for persona in personas.iter_mut().filter_map(Value::as_object_mut) {
            budget.check()?;
            let Some(id) = persona.get_mut("id") else { continue };
            if id.as_str() == Some("") { continue; }
            if id.as_str().is_none_or(|id| !existing.insert(id.to_owned())) {
                let new = ids.next_id(budget)?;
                let new = new.as_unicode().ok_or_else(|| StageError::Invalid("personaId".into()))?.to_owned();
                existing.insert(new.clone());
                *id = Value::String(new);
            }
        }
    }
    let characters = root.get_mut("characters").and_then(Value::as_array_mut).ok_or_else(invalid)?;
    for character in characters.iter() {
        budget.check()?;
        if !character.get("chaId").and_then(Value::as_str).is_some_and(|id| !id.is_empty())
            || !character.get("chats").is_some_and(Value::is_array)
        {
            return Err(invalid());
        }
    }
    bound_pocket_conversion(characters, budget)?;
    for (index, character) in characters.iter_mut().enumerate() {
        budget.check()?;
        pocket_features::character(character, &format!("character:{index}"), Origin::External);
    }

    let mut serialized = BoundedJson(Vec::new());
    serde_json::to_writer(&mut serialized, &database).map_err(|_| StageError::Limit("officialDatabaseJson".into()))?;
    drop(database);
    let serialized = std::str::from_utf8(&serialized.0).map_err(|_| invalid())?;
    let mut database = json::parse_json(serialized, budget)?;
    // Another app edits the settings of the root, so they are read before the defaults fill those it left out.
    appearance::restore_appearance(&mut database, ids, budget)?;
    let mut candidate = persistence::prepare_for_persistence(&database, Platform::Tauri, clock, ids, budget)?;
    drop(database);
    if !remove_cold_indexes(&mut candidate, budget)? { return Ok(None); }
    let external = risusave::prepare_external_import(&candidate, budget)?;
    drop(candidate);
    let upstream = risusave::prepare_upstream_import(&external, ids, budget)?;
    drop(external);
    let prepared = persistence::prepare_for_persistence(&upstream, Platform::Tauri, clock, ids, budget)?;
    drop(upstream);
    let output = json::stringify(&prepared, budget)?
        .ok_or_else(invalid)?;
    let output = output.as_unicode().ok_or_else(invalid)?;
    if output.len() > CANDIDATE_BYTES { return Ok(None); }
    let mut deserialize = serde_json::Deserializer::from_str(output);
    deserialize.disable_recursion_limit();
    Ok(Some(Value::deserialize(&mut deserialize).map_err(|_| invalid())?))
}

/// Swipe conversion clones a message snapshot for every candidate, including
/// fields that are later stripped from unselected candidates. Bound the copy
/// cost on the original rows before creating any variant.
fn bound_pocket_conversion(characters: &[Value], budget: &Budget) -> Result<(), StageError> {
    let mut copied = 0usize;
    for character in characters {
        for chat in json_array(&character["chats"]) {
            budget.work(1)?;
            let messages = json_array(&chat["message"]);
            let fallback_id_bytes = chat["id"].as_str().map_or(64, |id| id.len().saturating_add(32));
            copied = copied.saturating_add(fallback_id_bytes.saturating_mul(messages.len()));
            for message in messages {
                budget.work(1)?;
                let Some(record) = message.as_object().filter(|value| !value.contains_key("responseVariants")) else { continue; };
                let Some(swipes) = record.get("swipes").and_then(Value::as_array) else { continue; };
                let mut candidates = 1usize;
                let mut max_body = 0usize;
                let mut swipe_text = 0usize;
                for swipe in swipes.iter().filter_map(Value::as_str) {
                    candidates += 1;
                    max_body = max_body.max(swipe.len());
                    swipe_text = swipe_text.saturating_add(swipe.len());
                }
                let mut snapshot = 512usize.saturating_add(record.get("chatId").and_then(Value::as_str)
                    .filter(|id| !id.is_empty()).map_or(fallback_id_bytes, str::len));
                for (key, value) in record {
                    if key != "swipes" && key != "swipeId" {
                        snapshot = snapshot.saturating_add(key.len()).saturating_add(copied_value_bytes(value, budget)?);
                    }
                }
                if record.get("data").and_then(Value::as_str).is_none() {
                    snapshot = snapshot.saturating_add(max_body);
                }
                copied = copied.saturating_add(snapshot.saturating_mul(candidates)).saturating_add(swipe_text);
                if copied > CANDIDATE_BYTES { return Err(StageError::Limit("officialLegacySwipeCopies".into())); }
            }
        }
    }
    if copied > CANDIDATE_BYTES { return Err(StageError::Limit("officialLegacySwipeCopies".into())); }
    Ok(())
}

fn copied_value_bytes(value: &Value, budget: &Budget) -> Result<usize, StageError> {
    budget.work(1)?;
    // Include per-entry allocations, rather than counting just serialized text.
    let entry = 96usize;
    match value {
        Value::Array(values) => values.iter().try_fold(entry, |size, value|
            Ok(size.saturating_add(copied_value_bytes(value, budget)?))),
        Value::Object(fields) => fields.iter().try_fold(entry, |size, (key, value)|
            Ok(size.saturating_add(key.len()).saturating_add(copied_value_bytes(value, budget)?))),
        Value::String(value) => Ok(entry.saturating_add(value.len())),
        _ => Ok(entry),
    }
}

fn json_array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// This is the no-remote-reads case of cold expansion. The compatibility
/// owner's cold checks run before external import excludes group and temp rows.
fn remove_cold_indexes(database: &mut Ir, budget: &Budget) -> Result<bool, StageError> {
    let invalid = || StageError::Invalid("officialDatabaseShape".into());
    let Ir::Object(root) = database else { return Err(invalid()); };
    let characters = root.as_mut_slice().iter_mut().find(|(key, _)| key.equals_ascii(b"characters"));
    let Some((_, Ir::Array(characters))) = characters else { return Err(invalid()); };
    for character in characters.as_mut_slice() {
        if !matches!(character.get(b"chaId", budget)?, Some(Ir::Text(id)) if id.len_units() != 0) {
            return Err(invalid());
        }
        let Some(Ir::Array(chats)) = character.get(b"chats", budget)? else { return Err(invalid()); };
        if character.get(b"coldstorage", budget)?.is_some_and(Ir::truthy) { return Ok(false); }
        for chat in chats.as_slice() {
            let first = match chat.get(b"message", budget)? {
                Some(Ir::Array(messages)) => messages.as_slice().first(),
                Some(object @ Ir::Object(_)) => object.get(b"0", budget)?,
                _ => None,
            };
            if let Some(first) = first {
                if matches!(first.get(b"data", budget)?, Some(Ir::Text(data))
                    if data.as_unicode().is_some_and(|data| data.strip_prefix(COLD_CHAT_PREFIX).is_some_and(|key| !key.is_empty())))
                {
                    return Ok(false);
                }
            }
        }
        character.take(b"coldStoragedChats", budget)?;
    }
    let storage = root.as_mut_slice().iter_mut().find(|(key, _)| key.equals_ascii(b"pluginCustomStorage"));
    if let Some((_, storage @ Ir::Object(_))) = storage {
        // Null markers and an empty legacy map need neither a read nor an omission warning.
        if !matches!(storage.get(b"_coldpluginIndex", budget)?, None | Some(Ir::Null | Ir::Undefined)) {
            return Ok(false);
        }
        match storage.get(b"_coldplugin", budget)? {
            None | Some(Ir::Null | Ir::Undefined) => {}
            Some(Ir::Object(entries)) if entries.as_slice().is_empty() => {}
            _ => return Ok(false),
        }
        storage.take(b"_coldpluginIndex", budget)?;
        storage.take(b"_coldplugin", budget)?;
    }
    Ok(true)
}

struct BoundedJson(Vec<u8>);
impl Write for BoundedJson {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > CANDIDATE_BYTES - self.0.len() {
            return Err(io::Error::other("official legacy JSON limit exceeded"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_file_jobs::{JobKind, JobPhase, JobRegistry};
    use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
    use flate2::Compression;
    use serde_json::json;

    fn run(wire: &[u8], job: &JobControl) -> Result<Option<Value>, NativeJobError> {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(wire).unwrap();
        use std::io::Seek as _;
        file.rewind().unwrap();
        prepare(&mut file, wire.len() as u64, job)
    }

    fn raw(database: &Value) -> Vec<u8> {
        restore::tests::legacy_wire_for_database(database)
    }

    fn frame(kind: u8, body: &[u8]) -> Vec<u8> {
        [LEGACY_RISU_SAVE_PREFIX, &[kind], body].concat()
    }

    #[test]
    fn prepared_official_candidate_decodes_each_legacy_compression_and_preserves_messages() {
        let database = json!({
            "formatversion": 4,
            "characters": [{
                "chaId": "wire-character",
                "chats": [{
                    "id": "wire-chat",
                    "message": [{"role": "char", "chatId": "wire-message", "data": "선택", "swipeId": 0, "swipes": ["선택", "이전"]}]
                }]
            }]
        });
        let original = raw(&database);
        let payload = &original[LEGACY_RISU_SAVE_PREFIX.len() + 1..];
        let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
        gzip.write_all(payload).unwrap();
        let gzip = gzip.finish().unwrap();
        let mut zlib = ZlibEncoder::new(Vec::new(), Compression::fast());
        zlib.write_all(payload).unwrap();
        let mut deflate = DeflateEncoder::new(Vec::new(), Compression::fast());
        deflate.write_all(payload).unwrap();
        for wire in [
            original.clone(),
            [HISTORICAL_RISU_PREFIX, payload].concat(),
            frame(8, &gzip),
            frame(8, &zlib.finish().unwrap()),
            frame(8, &deflate.finish().unwrap()),
            frame(9, &gzip),
        ] {
            let job = JobRegistry::default().create(JobKind::RestoreOfficialAccountSnapshot).unwrap();
            let candidate = run(&wire, &job).unwrap().unwrap();
            let character = &candidate["characters"][0];
            assert_eq!(character["chaId"], "wire-character");
            assert_eq!(character["chats"][0]["id"], "wire-chat");
            let message = &character["chats"][0]["message"][0];
            assert_eq!(message["chatId"], "wire-message");
            assert_eq!(message["responseVariants"]["selectedId"], "wire-message:0");
            assert_eq!(message["responseVariants"]["candidates"][1]["messages"][0]["data"], "이전");
        }
    }

    #[test]
    fn prepared_official_candidate_checks_cold_groups_before_excluding_them() {
        let mut database = json!({
            "characters": [
                {"type": "character", "chaId": "inline", "chats": [], "coldStoragedChats": ["obsolete"]},
                {"type": "group", "chaId": "external", "chats": [{"message": [{"data": format!("{COLD_CHAT_PREFIX}remote")}]}]},
            ],
        });
        let job = JobRegistry::default().create(JobKind::RestoreOfficialAccountSnapshot).unwrap();
        assert!(run(&raw(&database), &job).unwrap().is_none());
        database["characters"][1]["chats"] = json!([]);
        database["characters"][1]["coldstorage"] = json!("remote-character");
        assert!(run(&raw(&database), &job).unwrap().is_none());
        database["characters"][1]["coldstorage"] = Value::Null;
        for storage in [
            json!({"_coldpluginIndex": ""}),
            json!({"_coldpluginIndex": false}),
            json!({"_coldplugin": {"needs-remote": "remote-plugin"}}),
            json!({"_coldplugin": []}),
        ] {
            database["pluginCustomStorage"] = storage;
            assert!(run(&raw(&database), &job).unwrap().is_none());
        }
        let inline = json!({"inline": "available", "inline-null": null});
        for mut markers in [json!({}), json!({"_coldpluginIndex": null, "_coldplugin": null}),
            json!({"_coldpluginIndex": null, "_coldplugin": {}})
        ] {
            markers.as_object_mut().unwrap().extend(inline.as_object().unwrap().clone());
            database["pluginCustomStorage"] = markers;
            let accepted = run(&raw(&database), &job).unwrap().unwrap();
            assert_eq!(accepted["characters"].as_array().unwrap().len(), 1);
            assert!(accepted["characters"][0].get("coldStoragedChats").is_none());
            assert_eq!(accepted["pluginCustomStorage"], inline);
        }
    }

    #[test]
    fn prepared_official_candidate_distinguishes_caps_from_corruption_and_stop() {
        let job = JobRegistry::default().create(JobKind::RestoreOfficialAccountSnapshot).unwrap();
        let valid = raw(&json!({"characters": []}));
        assert_eq!(run(&valid[..valid.len() - 1], &job).unwrap_err().code, "corrupt-input");
        assert_eq!(run(&[valid.as_slice(), &[0xc0]].concat(), &job).unwrap_err().code, "corrupt-input");
        assert_eq!(run(&raw(&json!({"characters": [{"chats": []}]})), &job).unwrap_err().code, "invalid-input");
        let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
        gzip.write_all(&valid[LEGACY_RISU_SAVE_PREFIX.len() + 1..]).unwrap();
        let mut gzip = gzip.finish().unwrap();
        gzip.pop();
        assert_eq!(run(&frame(9, &gzip), &job).unwrap_err().code, "corrupt-input");

        let mut too_many = valid.clone();
        too_many[LEGACY_RISU_SAVE_PREFIX.len() + 1] = 0x82;
        too_many.extend_from_slice(&[0xa1, b'x', Marker::Array32.to_u8()]);
        too_many.extend_from_slice(&(CANDIDATE_VALUES as u32).to_be_bytes());
        too_many.resize(too_many.len() + CANDIDATE_VALUES, Marker::Null.to_u8());
        assert!(run(&too_many, &job).unwrap().is_none());
        let mut unknown_extension = valid.clone();
        // A whole, unsupported Date value is eligible for compatibility.
        unknown_extension[LEGACY_RISU_SAVE_PREFIX.len() + 1] = 0x82;
        unknown_extension.extend_from_slice(&[0xa1, b'x', 0xd6, 0xff, 0, 0, 0, 0]);
        assert!(run(&unknown_extension, &job).unwrap().is_none());
        unknown_extension.pop();
        assert_eq!(run(&unknown_extension, &job).unwrap_err().code, "corrupt-input");

        job.start(JobPhase::ReadingSource).unwrap();
        job.request_cancel().unwrap();
        assert_eq!(run(&valid, &job).unwrap_err().code, "cancelled");
    }

    #[test]
    fn prepared_official_candidate_bounds_pocket_swipe_duplication_before_mapping() {
        let database = json!({
            "characters": [{
                "chaId": "large-variants",
                "chats": [{"id": "thread", "message": [{
                    "data": "selected",
                    "promptInfo": "x".repeat(128 << 10),
                    "swipes": vec!["previous"; 256],
                }]}]
            }],
        });
        let job = JobRegistry::default().create(JobKind::RestoreOfficialAccountSnapshot).unwrap();
        assert!(run(&raw(&database), &job).unwrap().is_none());
    }
}
