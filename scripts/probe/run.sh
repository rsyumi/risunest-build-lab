# Builds the library tests of the change and of the base optimized as a release, and runs the probes of both by turns.
set -eo pipefail
name=$1; shift
export PROBE_OUT="$EXEC_OUT"
build() {
  (cd src-tauri && cargo test --lib --release --locked --no-run --message-format=json --config 'profile.release.package.risunest.codegen-units=64' 2> "$EXEC_OUT/build-$1.log" > "$RUNNER_TEMP/build-$1.json") || { grep -E -A14 "^error" "$EXEC_OUT/build-$1.log" | head -90; tail -5 "$EXEC_OUT/build-$1.log"; exit 1; }
  exe=$(python3 -c "import json,sys
for line in open(sys.argv[1], encoding='utf-8'):
    if not line.startswith('{'): continue
    m = json.loads(line)
    if m.get('executable') and m.get('profile', {}).get('test'): print(m['executable'])" "$RUNNER_TEMP/build-$1.json" | tail -1 | tr -d '\r')
  mkdir -p "$RUNNER_TEMP/probe"; cp "$exe" "$RUNNER_TEMP/scripts/probe/$1.exe"
  echo "$1 built after $SECONDS s"
}
build new
git apply --whitespace=nowarn scripts/probe/base.patch
git diff --stat | tail -1
build base
cd src-tauri
for turn in 1 2; do for which in base new; do
  PROBE_NAME=$which-$turn "$RUNNER_TEMP/scripts/probe/$which.exe" review_probe --nocapture --test-threads=1 2>&1 | grep -E "^test |panicked|result" || true
  echo "$which $turn at $SECONDS s"
done; done
cd "$EXEC_OUT"; (lscpu 2>/dev/null | grep "Model name" || true)
for f in values.jsonl limits.txt pairs.txt speed.tsv display.tsv; do ls -la *-$f || true; done
