#!/usr/bin/env bash
# usage: build.sh simulator|device <guest folder> <output folder>. macOS with Xcode, xcodegen and Rust.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); kind=$1; export LUA_WALL_GUEST=$(cd "$2" && pwd); mkdir -p "$3"; out=$(cd "$3" && pwd)
if [ "$kind" = simulator ]; then target=aarch64-apple-ios-sim; sdk=iphonesimulator; else target=aarch64-apple-ios; sdk=iphoneos; fi
export IPHONEOS_DEPLOYMENT_TARGET=16.4
bash "$here/../engine.sh" call
rustup target add "$target"
cargo rustc --release --locked --lib --crate-type staticlib --target "$target" --manifest-path "$here/../host/Cargo.toml" ${LUA_WALL_FEATURES:-}
library=$(dirname "$(find "${CARGO_TARGET_DIR:-$here/../host/target}/$target/release" -maxdepth 1 -name liblua_wall_host.a)")
work=$out/project-$kind; rm -rf "$work"; mkdir -p "$work"
cat > "$work/project.json" <<J
{"name": "LuaWall", "targets": {
  "LuaWall": {"type": "application", "platform": "iOS", "deploymentTarget": "16.4", "sources": ["$here/App.swift"],
    "settings": {"base": {"GENERATE_INFOPLIST_FILE": "YES", "INFOPLIST_KEY_UILaunchScreen_Generation": "YES", "INFOPLIST_KEY_UIFileSharingEnabled": "YES", "INFOPLIST_KEY_LSSupportsOpeningDocumentsInPlace": "YES", "PRODUCT_BUNDLE_IDENTIFIER": "io.github.rsyumi.risunest.ios.bench"}}},
  "LuaWallTests": {"type": "bundle.unit-test", "platform": "iOS", "deploymentTarget": "16.4", "sources": ["$here/WallTests.swift"], "dependencies": [{"target": "LuaWall"}],
    "settings": {"base": {"GENERATE_INFOPLIST_FILE": "YES", "PRODUCT_BUNDLE_IDENTIFIER": "io.github.rsyumi.risunest.ios.bench.tests",
      "OTHER_LDFLAGS": ["-L$library", "-llua_wall_host"]}}}},
 "schemes": {"LuaWall": {"build": {"targets": {"LuaWall": ["test", "run"], "LuaWallTests": ["test"]}}, "test": {"targets": ["LuaWallTests"]}}}}
J
command -v xcodegen > /dev/null || brew install --quiet xcodegen > /dev/null
cd "$work"; xcodegen generate --spec project.json > /dev/null
if [ "$kind" = simulator ]; then
  device=$(xcrun simctl list devices available -j | python3 -c 'import json,sys; print(next(d["udid"] for r in json.load(sys.stdin)["devices"].values() for d in r if d["name"].startswith("iPhone")))')
  xcodebuild test -project LuaWall.xcodeproj -scheme LuaWall -destination "id=$device" -derivedDataPath DerivedData > "$out/simulator.log" 2>&1 || true
  sed -n 's/^.*WALL {/{/p' "$out/simulator.log" > "$out/ios-simulator.jsonl"; tail -3 "$out/simulator.log"; exit 0
fi
xcodebuild build-for-testing -project LuaWall.xcodeproj -scheme LuaWall -sdk iphoneos -destination generic/platform=iOS -derivedDataPath DerivedData \
  CODE_SIGNING_ALLOWED=NO ARCHS=arm64 > "$out/device.log" 2>&1 || { tail -40 "$out/device.log"; exit 1; }
products=$work/DerivedData/Build/Products; app=$products/Debug-iphoneos/LuaWall.app
find "$app/PlugIns" -maxdepth 1 -name '*.xctest' -exec codesign --force --sign - {} \;
codesign --force --deep --sign - "$app"; codesign --verify --deep --strict "$app"
plutil -lint "$products"/*.xctestrun
(cd "$products" && rm -f "$out/RisuNest-ios-testlab.zip" && zip -qry "$out/RisuNest-ios-testlab.zip" Debug-iphoneos ./*.xctestrun)
ls -l "$out/RisuNest-ios-testlab.zip"
