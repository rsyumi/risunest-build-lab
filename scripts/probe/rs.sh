# What a row says it read, then the tests against broken lines.
set -uo pipefail
LOG="$RUNNER_TEMP/out.log"
(cd src-tauri && cargo test --lib --locked -- --nocapture --test-threads=1 review_reads) > "$LOG" 2>&1; echo "review_reads: exit $?"
sed -n '/REVIEW-READS/,/REVIEW-READS-END/p' "$LOG"; grep -E -A12 "^error|panicked" "$LOG" | head -60
run() { (cd src-tauri && cargo test --lib --locked -- --skip review_ native_script render_display native_lua older_rows interaction) > "$LOG" 2>&1; code=$?
  echo "== $1: exit $code, $(grep -E '^test result' "$LOG" | tail -1) at $SECONDS s"; grep -E "^test .*FAILED|^error" "$LOG" | sort -u | head -8; }
run "nothing broken"
mutate() {
  python3 - "$2" "$3" <<'PY' || { echo "$1: NOT APPLIED"; return; }
import sys
p, change = sys.argv[1], sys.argv[2]
s = open(p, encoding='utf-8', newline='').read()
old, new = change.split('=>>')
if '\r\n' in s: old, new = old.replace('\n', '\r\n'), new.replace('\n', '\r\n')
assert s.count(old) == 1, (s.count(old), old)
open(p, 'w', encoding='utf-8', newline='').write(s.replace(old, new))
PY
  run "$1"; git checkout -q -- "$2"; touch "$2"
}
L=crates/native-lua-experimental/src/history.lua; H=crates/native-lua-experimental/src/history.rs; D=src-tauri/src/render_display_history.rs
mutate lua-decode-override $L ' or json.decode ~= decode=>>'
mutate lua-originals $L 'if current[i] ~= originals[i] then return false end=>>'
mutate lua-env-meta $L ' or getmeta(env) ~= nil=>>'
mutate lua-scalar $L 'not scalar(id) or not scalar(arg) or =>>'
mutate lua-string-index $L "if not equal(getmeta(''), meta) or not equal(get(meta, '__index'), index) then return false end=>>"
mutate numbers-as-floats $H 'Ok(integer) => Value::Integer(integer),=>>Ok(integer) => Value::Number(integer as f64),'
mutate gc-not-stopped crates/native-lua-experimental/src/lib.rs 'if resume_gc { lua.gc_stop(); }=>>'
mutate lease-any-revision $D ' && store.revision()? == revision=>>'
mutate lease-released $D 'store.has_revision_lease(&lease.name) && store.revision()? == revision=>>store.revision()? == revision'
mutate lease-no-deadline $D '.filter(|(opened, _)| lent.is_none() && opened.elapsed() < self.row_gap)=>>.filter(|_| lent.is_none())'
mutate lease-never-reused $D 'let next = known.next.take()=>>known.next = None; let next = known.next.take()'
mutate release-keeps-lease $D 'known.epoch = known.epoch.wrapping_add(1);
        known.next = None;=>>known.epoch = known.epoch.wrapping_add(1);'
