#!/usr/bin/env bash
# Builds what runs the app checks on a phone without Node.js and puts the key of this run on the apps.
# usage: build.sh <output> <abi: aarch64 or x86_64> [<name>=<agent APK> ...]      Needs cargo, a JDK, `pnpm install`, ANDROID_HOME and NDK_HOME.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); out=$(mkdir -p "$1" && cd "$1" && pwd); abi=$2; shift 2
tools=$(ls -d "$ANDROID_HOME"/build-tools/* | sort -V | tail -1); platform=$(ls -d "$ANDROID_HOME"/platforms/android-[0-9]* | sort -V | tail -1)
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT

chain=$NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64; target=$abi-linux-android
rustup target add "$target"
upper=$(echo "$target" | tr 'a-z-' 'A-Z_')
env "CARGO_TARGET_${upper}_LINKER=$chain/bin/${target}28-clang" "CC_${target//-/_}=$chain/bin/${target}28-clang" "AR_${target//-/_}=$chain/bin/llvm-ar" \
  LIBCLANG_PATH="${LIBCLANG_PATH:-$(dirname "$(ls /usr/lib/llvm-*/lib/libclang*.so* "$chain"/lib/libclang.so* 2>/dev/null | head -1)")}" \
  BINDGEN_EXTRA_CLANG_ARGS="--sysroot=$chain/sysroot" cargo build --locked --release --target "$target" --manifest-path "$here/host/Cargo.toml" --target-dir "$work/target"
cp "$work/target/$target/release/app-run-host" "$out/app-run-host"

for entry in run device/measure regexMeasure device/selftest; do node "$here/bundle.mjs" "$here/../$entry.mjs" "$out/$(basename "$entry").js"; done

mkdir -p "$work/classes" "$work/dex"
javac --release 11 -cp "$platform/android.jar" -d "$work/classes" "$here/relay/Relay.java"
"$tools/d8" --release --min-api 26 --lib "$platform/android.jar" --output "$work/dex" $(find "$work/classes" -name '*.class')
"$tools/aapt2" link -I "$platform/android.jar" --manifest "$here/relay/AndroidManifest.xml" -o "$work/relay.apk"
(cd "$work/dex" && zip -q "$work/relay.apk" classes.dex)
key=$work/key.jks
keytool -genkeypair -keystore "$key" -storepass app-run -keypass app-run -alias app-run -keyalg RSA -validity 30 -dname CN=app-run
"$tools/zipalign" -f -p 4 "$work/relay.apk" "$work/aligned.apk"
for app in "relay=$work/aligned.apk" "$@"; do
  "$tools/apksigner" sign --ks "$key" --ks-pass pass:app-run --key-pass pass:app-run --out "$out/${app%%=*}.apk" "${app#*=}"
done
ls -l "$out"
