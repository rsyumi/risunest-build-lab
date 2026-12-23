#!/usr/bin/env bash
# Prepares an Ubuntu runner for Android builds, and with "emulator" for an x86_64 emulator as well.
# Adds ANDROID_HOME, NDK_HOME, JAVA_HOME and the compiler variables of cc and Cargo to the job's environment.
set -euo pipefail
want=${1:-build}
api=${ANDROID_EMULATOR_API:-34}
home=${ANDROID_HOME:-/usr/local/lib/android/sdk}
ndk=28.2.13676358
# Two Android targets and a system image need more room than the image leaves.
sudo rm -rf /usr/share/dotnet /opt/ghc /usr/local/.ghcup /usr/share/swift /opt/hostedtoolcache/CodeQL /usr/local/share/boost /usr/local/share/powershell/Modules/Az* || true
sudo chown "$USER" "$home"
sudo chown -R "$USER" "$home/licenses" "$home/platforms" "$home/build-tools" "$home/ndk" "$home/platform-tools" "$home/cmdline-tools" 2>/dev/null || true
manager=$home/cmdline-tools/latest/bin/sdkmanager
export JAVA_HOME=$JAVA_HOME_21_X64
packages=('platforms;android-36' 'build-tools;36.0.0' "ndk;$ndk" platform-tools)
if [ "$want" = emulator ]; then packages+=(emulator "system-images;android-$api;google_apis;x86_64"); fi
{ yes || true; } | "$manager" --licenses > /dev/null 2>&1 || true
for attempt in 1 2 3; do
  if "$manager" --install "${packages[@]}" > "$RUNNER_TEMP/sdkmanager.log" 2>&1; then break; fi
  tail -5 "$RUNNER_TEMP/sdkmanager.log"
  [ "$attempt" -lt 3 ] || exit 1
  sleep 10
done
bin=$home/ndk/$ndk/toolchains/llvm/prebuilt/linux-x86_64/bin
test -x "$bin/clang"
{
  echo "ANDROID_HOME=$home"
  echo "ANDROID_SDK_ROOT=$home"
  echo "NDK_HOME=$home/ndk/$ndk"
  echo "ANDROID_NDK_HOME=$home/ndk/$ndk"
  echo "JAVA_HOME=$JAVA_HOME"
  for target in aarch64 x86_64; do
    echo "CC_${target}_linux_android=$bin/$target-linux-android24-clang"
    echo "CXX_${target}_linux_android=$bin/$target-linux-android24-clang++"
    echo "AR_${target}_linux_android=$bin/llvm-ar"
    echo "RANLIB_${target}_linux_android=$bin/llvm-ranlib"
    echo "CARGO_TARGET_${target^^}_LINUX_ANDROID_LINKER=$bin/$target-linux-android24-clang"
  done
} >> "$GITHUB_ENV"
printf '%s\n' "$home/platform-tools" "$home/emulator" "$home/cmdline-tools/latest/bin" "$JAVA_HOME/bin" >> "$GITHUB_PATH"
rustup toolchain install "$RUST_TOOLCHAIN" --profile minimal
rustup default "$RUST_TOOLCHAIN"
rustup target add --toolchain "$RUST_TOOLCHAIN" aarch64-linux-android x86_64-linux-android
if [ "$want" = emulator ]; then
  sudo apt-get update -qq
  sudo apt-get install -y -qq libpulse0 libnss3 libxcursor1 libxdamage1 libxcomposite1 libxi6 libxtst6 libasound2t64 libxkbfile1 libgl1 > /dev/null
  echo 'KERNEL=="kvm", GROUP="kvm", MODE="0666", OPTIONS+="static_node=kvm"' | sudo tee /etc/udev/rules.d/99-kvm4all.rules > /dev/null
  sudo udevadm control --reload-rules
  sudo udevadm trigger --name-match=kvm
  "$home/emulator/emulator" -accel-check || true
  ! ldd "$home/emulator/qemu/linux-x86_64/qemu-system-x86_64" | grep "not found" | grep -v "lib64\|libQt\|libc++"
fi
df -h / | tail -1
