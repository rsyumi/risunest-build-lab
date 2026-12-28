# usage: ios.sh <rounds> <version>...
set -u; set +e; mkdir -p "$EXEC_OUT"; rounds=$1; shift; versions="$*"
: "${DEVELOPER_DIR:=/Applications/Xcode_26.3.app/Contents/Developer}"; export DEVELOPER_DIR; [ -d "$DEVELOPER_DIR" ] || export DEVELOPER_DIR=$(xcode-select -p)
python3 tests/browser/zzSetup.py || exit 1
for v in $versions; do
  cp tests/browser/zzv/$v.txt src/lib/ChatScreens/Chats.svelte
  ( cd tests/browser && pnpm exec vite build --mode agent --config zz.vite.config.ts ) > "$EXEC_OUT/build-$v.log" 2>&1 || { tail -30 "$EXEC_OUT/build-$v.log"; exit 1; }
  rm -rf "$RUNNER_TEMP/$v"; cp -R .tmp/test-results/browser/dist "$RUNNER_TEMP/$v"
done
app=$RUNNER_TEMP/zz.app; rm -rf "$app"; mkdir "$app"; cp tests/browser/zzIos.plist "$app/Info.plist"
xcrun --sdk iphonesimulator clang -target arm64-apple-ios16.4-simulator -fobjc-arc -framework UIKit -framework WebKit tests/browser/zzIos.m -o "$app/zz" || exit 1
codesign --force --sign - "$app"
git checkout -q -- src/lib/ChatScreens/Chats.svelte; rm -f tests/browser/zz.vite.config.ts
runtime=$(xcrun simctl list runtimes -j | python3 -c 'import json,sys;print([r["identifier"] for r in json.load(sys.stdin)["runtimes"] if r["isAvailable"] and r["platform"]=="iOS"][-1])')
type=$(xcrun simctl list devicetypes -j | python3 -c 'import json,sys;print([d["identifier"] for d in json.load(sys.stdin)["devicetypes"] if d["name"]=="iPhone 16"][0])')
echo "$runtime $type"; pkill -f http.server; : > "$RUNNER_TEMP/devices"
port=4391
for v in $versions; do
  ( cd "$RUNNER_TEMP/$v" && exec python3 -m http.server $port --bind 127.0.0.1 ) > /dev/null 2>&1 &
  xcrun simctl delete "zz-$v" 2> /dev/null
  device=$(xcrun simctl create "zz-$v" "$type" "$runtime"); xcrun simctl boot "$device"; xcrun simctl bootstatus "$device" -b | tail -1
  xcrun simctl install "$device" "$app"
  echo "$device $v $port" >> "$RUNNER_TEMP/devices"; port=$((port+1))
done
sleep 5; pids=
while read device v port; do
  ( for round in $(seq 1 $rounds); do
      out=$EXEC_OUT/$v-$round.txt; : > "$out"
      SIMCTL_CHILD_ZZ_URL="http://127.0.0.1:$port/zzIos.html?n=0" xcrun simctl launch --console --terminate-running-process "$device" test.synthetic.list > "$out" 2>&1 < /dev/null &
      for i in $(seq 1 2400); do grep -q '"done"' "$out" && break; sleep 1; done
      xcrun simctl terminate "$device" test.synthetic.list
    done; xcrun simctl shutdown "$device" ) < /dev/null &
  pids="$pids $!"
done < "$RUNNER_TEMP/devices"
wait $pids
wc -l "$EXEC_OUT"/*.txt; grep -c stuck "$EXEC_OUT"/*.txt; pkill -f http.server; true
