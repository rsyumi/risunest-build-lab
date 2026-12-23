use serde_json::{json, Value};
use std::collections::HashSet;

fn inactive(row: &Value) -> bool {
    row["isComment"] == true || row["disabled"] == true || row["disabled"] == "allBefore"
}

fn shown_reply(row: &Value) -> bool { !inactive(row) && row["role"] == "char" }

fn snapshot<'a>(rows: impl IntoIterator<Item = &'a Value>) -> Option<Vec<Value>> {
    rows.into_iter().map(|row| {
        let fields = row.as_object()?;
        Some(Value::Object(fields.iter().filter(|(key, _)| key.as_str() != "responseVariants")
            .map(|(key, value)| (key.clone(), value.clone())).collect()))
    }).collect()
}

fn selected(variants: &Value) -> Option<(usize, usize)> {
    let id = variants["selectedId"].as_str()?;
    let candidates = variants["candidates"].as_array()?;
    let index = candidates.iter().position(|candidate| candidate["id"] == id)?;
    let count = candidates[index]["messages"].as_array()?.len();
    (count > 0).then_some((index, count))
}

// A send may have added rows before or after its last response. Each new choice includes them.
fn generated_choices(rows: &[&Value]) -> Option<Vec<Vec<Value>>> {
    if !rows.iter().any(|row| shown_reply(row) && row["data"].as_str().is_some_and(|text| !text.is_empty())) { return None; }
    let Some(last) = rows.iter().rposition(|row| shown_reply(row) && !row["responseVariants"].is_null())
        else { return Some(vec![snapshot(rows.iter().copied())?]) };
    let variants = &rows[last]["responseVariants"];

    // Capture the live selected range, including edits made after precomputed choices were saved.
    let (current, count) = selected(variants)?;
    let end = last + 1;
    let start = end.saturating_sub(count);
    variants["candidates"].as_array()?.iter().enumerate().map(|(index, choice)| {
        if index == current { return snapshot(rows.iter().copied()); }
        let messages = choice["messages"].as_array()?;
        if messages.is_empty() { return None; }
        snapshot(rows[..start].iter().copied().chain(messages).chain(rows[end..].iter().copied()))
    }).collect()
}

pub(super) fn following_ids(recovery: &Value) -> Option<HashSet<&str>> {
    let mut following_ids = HashSet::new();
    if let Some(ids) = recovery.get("followingIds") {
        for id in ids.as_array()? { following_ids.insert(id.as_str()?); }
    }
    Some(following_ids)
}

/// Whether the record still answers for the paid row, whose text the caller verified. The record of a reply that goes on
/// from an edited row keeps the text from before the edit, and one from a row that is not a reply has none. A row that
/// differs in other fields only was changed afterwards.
pub(super) fn records_paid_row(recovery: &Value, id: &str, row: &Value) -> bool {
    recovery["outputs"].get(id).is_none_or(|output| output == row || output["data"] != row["data"])
}

/// The caller verifies the generated rows against the native owner's final snapshot.
pub(super) fn project_reroll_tail(
    recovery: &Value, tail: &[Value], paid_id: &str, mut create_id: impl FnMut() -> String,
) -> Option<Vec<Value>> {
    if recovery["phase"] != "generating" { return None; }
    let outputs = recovery["outputs"].as_object()?;
    let following_ids = following_ids(recovery)?;
    let mut seen = HashSet::new();
    let mut generated = Vec::new();
    let mut following = Vec::new();
    for row in tail {
        if let Some(id) = row["chatId"].as_str() {
            if id == paid_id || outputs.contains_key(id) {
                // Later native rounds may edit an earlier reply without rewriting its rollback copy.
                if id == paid_id && !records_paid_row(recovery, id, row) || following_ids.contains(id) || !seen.insert(id) { return None; }
            } else if following_ids.contains(id) {
                following.push(row);
                continue;
            }
        }
        generated.push(row);
    }
    if !seen.contains(paid_id) || outputs.keys().any(|id| !seen.contains(id.as_str())) { return None; }
    // A script can answer the finished reply or put a comment behind it. Such rows follow the candidate.
    let behind = generated.split_off(generated.iter().rposition(|row| shown_reply(row))? + 1);
    following.splice(..0, behind);

    let original = recovery["original"].as_array()?;
    let count = usize::try_from(recovery["responseCount"].as_u64()?).ok()?;
    let (response, trailing) = original.split_at_checked(count)?;
    let carrier = response.last()?;
    if !shown_reply(carrier) || !trailing.iter().all(inactive) { return None; }
    let mut variants = carrier["responseVariants"].clone();
    if variants.is_null() {
        let id = create_id();
        let group = carrier["chatId"].as_str().filter(|id| !id.is_empty())
            .map(str::to_owned).unwrap_or_else(&mut create_id);
        variants = json!({"groupId":group,"selectedId":id,"candidates":[{"id":id,"messages":snapshot(response)?}]});
    } else if selected(&variants)?.1 != count {
        return None;
    }

    // Preparation already captured the original selection. Preserve its snapshot and all forward choices.
    let group = variants["groupId"].as_str()?.to_owned();
    let candidates = variants["candidates"].as_array_mut()?;
    let first = candidates.len();
    for messages in generated_choices(&generated)? {
        let id = create_id();
        if candidates.iter().any(|candidate| candidate["id"] == id.as_str()) { return None; }
        let mut candidate = json!({"id":id});
        candidate["messages"] = Value::Array(messages);
        candidates.push(candidate);
    }
    let chosen = candidates.get(first)?;
    let mut projected = chosen["messages"].as_array()?.clone();
    let (last, prefix) = projected.split_last_mut()?;
    if prefix.iter().chain(trailing).chain(following.iter().copied()).any(|row| row["chatId"] == group.as_str()) { return None; }
    last["chatId"] = Value::String(group);
    let selected_id = chosen["id"].clone();
    variants["selectedId"] = selected_id;
    last["responseVariants"] = variants;
    projected.extend_from_slice(trailing);
    projected.extend(following.into_iter().cloned());
    Some(projected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reroll_appends_choices_with_live_ranges_and_preserves_the_original_selection_and_following_rows() {
        let old = json!({"role":"char","data":"old","chatId":"original-id"});
        let older = json!({"role":"char","data":"earlier","chatId":"earlier"});
        let previous = json!({"id":"old","messages":[older,old]});
        let forward = json!({"id":"forward","messages":[{"role":"char","data":"same"}]});
        let mut original = old.clone();
        original["chatId"] = json!("group");
        original["responseVariants"] = json!({"groupId":"group","selectedId":"old","candidates":[previous,forward]});
        let note = json!({"role":"user","data":"original note","isComment":true});
        let disabled = json!({"role":"char","data":"hidden","disabled":true});
        let following = json!({"role":"user","chatId":"following","data":"edited by plugin","future":true});
        let prefix = json!({"role":"char","chatId":"prefix","data":"generated prefix"});
        let part = json!({"role":"char","chatId":"part","data":"edited first part"});
        let live = json!({"role":"char","chatId":"output","data":"edited last part","generationInfo":{"stage":4}});
        let alternative = json!({"role":"char","chatId":"output","data":"same","future":[1]});
        let mut output = live.clone();
        output["responseVariants"] = json!({"groupId":"output","selectedId":"second","candidates":[
            {"id":"first","messages":[alternative]},
            {"id":"second","messages":[{"role":"char","data":"stale"},{"role":"char","data":"stale"}]}
        ]});
        let added = json!({"role":"char","data":"added by a trigger","chatId":"added"});
        let suffix = json!({"role":"user","data":"reset","chatId":"reset","disabled":"allBefore"});
        let recovery = json!({"phase":"generating","original":[older,original,note,disabled],"responseCount":2,
            "followingIds":["following"],"outputs":{"part":{"role":"char","chatId":"part","data":"first part"},"output":output}});
        let tail = [prefix.clone(), following.clone(), part.clone(), output, added.clone(), suffix.clone()];
        let mut ids = ["new-a", "new-b"].into_iter();
        let projected = project_reroll_tail(&recovery, &tail, "output", || ids.next().unwrap().into()).unwrap();

        let mut carrier = added.clone();
        carrier["chatId"] = json!("group");
        carrier["responseVariants"] = json!({"groupId":"group","selectedId":"new-a","candidates":[previous,forward,
            {"id":"new-a","messages":[prefix,alternative,added]},
            {"id":"new-b","messages":[prefix,part,live,added]}
        ]});
        assert_eq!(projected, vec![prefix, alternative, carrier, note, disabled, suffix, following]);
    }

    #[test]
    fn reroll_selects_the_new_reply_under_the_original_group_without_changing_its_snapshot_id() {
        let old = json!({"role":"char","chatId":"group","data":"same"});
        let reply = json!({"role":"char","chatId":"reply","data":"same","promptInfo":{"keep":true}});
        let recovery = json!({"phase":"generating","original":[old],"responseCount":1,"outputs":{"reply":reply}});
        let mut ids = ["old", "new"].into_iter();
        let projected = project_reroll_tail(&recovery, std::slice::from_ref(&reply), "reply", || ids.next().unwrap().into()).unwrap();
        let mut expected = reply.clone();
        expected["chatId"] = json!("group");
        expected["responseVariants"] = json!({"groupId":"group","selectedId":"new","candidates":[
            {"id":"old","messages":[old]}, {"id":"new","messages":[reply]}
        ]});
        assert_eq!(projected, vec![expected]);
    }

    #[test]
    fn reroll_leaves_conflicting_or_unusable_outputs_for_recovery() {
        let reply = json!({"role":"char","chatId":"reply","data":"done"});
        let mut recovery = json!({"phase":"generating","responseCount":1,
            "original":[{"role":"char","chatId":"group","data":"before"}],"outputs":{"reply":reply}});
        let project = |record: &Value, rows: &[Value]| {
            let mut serial = 0;
            project_reroll_tail(record, rows, "reply", || { serial += 1; serial.to_string() })
        };
        let mut changed = reply.clone();
        changed["promptInfo"] = json!({"changed":"afterwards"});
        assert!(project(&recovery, &[changed]).is_none());
        assert!(project(&recovery, &[reply.clone(), reply.clone()]).is_none());
        let mut following = recovery.clone();
        following["followingIds"] = json!(["reply"]);
        assert!(project(&following, std::slice::from_ref(&reply)).is_none());
        following["followingIds"] = json!(["group"]);
        assert!(project(&following, &[reply.clone(), json!({"chatId":"group","role":"user","data":"edit"})]).is_none());
        recovery["outputs"]["prior"] = json!({"role":"char","chatId":"prior","data":"absent"});
        assert!(project(&recovery, std::slice::from_ref(&reply)).is_none());
        for unusable in [
            json!({"role":"char","chatId":"reply","data":""}),
            json!({"role":"char","chatId":"reply","data":"note","isComment":true}),
            json!({"role":"char","chatId":"reply","data":"hidden","disabled":true}),
        ] {
            recovery["outputs"] = json!({"reply":unusable});
            assert!(project(&recovery, &[unusable]).is_none());
        }
    }
}
