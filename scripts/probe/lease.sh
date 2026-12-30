# Builds the library tests as a release and compares rows with and without the lease between them.
set -eo pipefail
cd src-tauri
cargo test --lib --release --locked --no-run --config 'profile.release.package.risunest.codegen-units=64' 2> "$EXEC_OUT/build.log" || { grep -E -A14 "^error" "$EXEC_OUT/build.log" | head -90; tail -5 "$EXEC_OUT/build.log"; exit 1; }
echo "built after $SECONDS s"
for turn in 1 2; do cargo test --lib --release --locked --config 'profile.release.package.risunest.codegen-units=64' review_lease_pair -- --nocapture --test-threads=1 2>&1 | sed -n '/REVIEW-LEASE/,/REVIEW-LEASE-END/p;/^test result/p;/panicked/p'; done
