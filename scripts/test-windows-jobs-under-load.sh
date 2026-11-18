#!/usr/bin/env bash
# Run the compiled test directly so Cargo's build lock cannot serialize the stress run.
set -euo pipefail
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-D:/harness-tmp/tgt-clock}"
export TMP="${TMP:-D:/harness-tmp/clock}"
export TEMP="${TEMP:-$TMP}"
mkdir -p "$TMP" "$TEMP"
log=$(mktemp -d "$TMP/windows-jobs-load.XXXXXX")
cargo test -p harness-tools --test windows_jobs --no-run 2>&1 | tee "$log/test-build.log"
exe=$(tr '\\' '/' < "$log/test-build.log" | sed -n 's/.*Executable tests\/windows_jobs.rs (\(.*\.exe\))/\1/p')
if [[ ! -f "$exe" ]]; then
    printf 'Cannot locate windows_jobs executable: %s\n' "$exe" >&2
    exit 1
fi
# Keep build load sustained without letting Cargo occupy every worker on the host.
CARGO_TARGET_DIR="$log/build-target" CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 \
    cargo build --workspace --jobs "${WINDOWS_JOBS_BUILD_JOBS:-4}" > "$log/load-build.log" 2>&1 &
build=$!
trap 'wait "$build" || true' EXIT
printf 'Background cargo build PID: %s; logs: %s\n' "$build" "$log"
passed=0
for ((i=1; i<=10; ++i)); do
    printf '\n=== windows_jobs run %d/10 ===\n' "$i"
    if "$exe" 2>&1 | tee "$log/run-$i.log"; then
        passed=$((passed + 1))
    fi
done
build_status=0
wait "$build" || build_status=$?
trap - EXIT
printf '\n=== background cargo build (exit %d) ===\n' "$build_status"
cat "$log/load-build.log"
printf '\nwindows_jobs: %d/10 passed\n' "$passed"
[[ "$passed" == 10 && "$build_status" == 0 ]]
