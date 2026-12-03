#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Exercise reap-job-target.sh against synthetic job roots. No Cargo build and
# no real RUNNER_TEMP tree is touched.

set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
reaper="$script_dir/reap-job-target.sh"
tmp=$(mktemp -d "${RUNNER_TMP_DIR:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}}/mergespan-reap.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

pass() {
    printf 'ok: %s\n' "$*"
}

export RUNNER_TEMP="$tmp" GITHUB_RUN_ID=47006210396 GITHUB_RUN_ATTEMPT=1
job_root="$tmp/release-tools-47006210396-1"
target="$job_root/target"
mkdir -p \
    "$target/debug/deps" \
    "$target/release/deps" \
    "$target/wasm32-unknown-unknown/debug/deps" \
    "$target/wasm32-unknown-unknown/release/deps" \
    "$target/x86_64-unknown-linux-musl/release/deps" \
    "$target/aarch64-unknown-linux-musl/release/deps" \
    "$job_root/worker-target/release/deps" \
    "$job_root/worker-build-install-target/release/deps" \
    "$job_root/worker-cache/worker-build" \
    "$job_root/worker-build/bin"
printf 'disposable\n' >"$target/debug/deps/artifact"
printf 'host release intermediates\n' >"$target/release/deps/artifact"
printf 'disposable\n' >"$target/wasm32-unknown-unknown/release/deps/artifact"
printf 'disposable\n' >"$target/x86_64-unknown-linux-musl/release/deps/artifact"
printf 'disposable\n' >"$target/aarch64-unknown-linux-musl/release/deps/artifact"
printf 'disposable\n' >"$job_root/worker-target/release/deps/artifact"
printf 'install artifacts\n' >"$job_root/worker-build-install-target/release/deps/artifact"
printf 'downloaded tool\n' >"$job_root/worker-cache/worker-build/tool"
printf 'staged\n' >"$job_root/worker-build/bin/worker-build"
printf 'outside\n' >"$tmp/outside"

# Only the generated release target is in scope.
expect_keep() {
    local name=$1
    shift
    if ! out=$(env "$@" bash "$reaper" target/debug 2>&1); then
        fail "$name: reaper failed: $out"
    fi
    grep -q 'keeping target' <<<"$out" || fail "$name: expected a keep notice, got: $out"
    test -d "$target/debug/deps" || fail "$name: removed target/debug"
    pass "$name"
}

expect_keep "unset CARGO_TARGET_DIR" -u CARGO_TARGET_DIR
expect_keep "workspace target" CARGO_TARGET_DIR="$tmp/target"
export CARGO_TARGET_DIR="$target"

# The selected intermediates are removed while everything a later phase still
# consumes is retained.
bash "$reaper" target/x86_64-unknown-linux-musl target/aarch64-unknown-linux-musl \
    target/release
[[ ! -e $target/x86_64-unknown-linux-musl ]] || fail "kept x86_64 musl intermediates"
[[ ! -e $target/aarch64-unknown-linux-musl ]] || fail "kept aarch64 musl intermediates"
[[ ! -e $target/release ]] || fail "kept host release intermediates"
test -d "$target/wasm32-unknown-unknown" || fail "removed shared wasm32 directory"
test -f "$job_root/worker-build/bin/worker-build" || fail "removed worker-build binary"
pass "reaps staged native and host release target directories and keeps unrelated ones"

bash "$reaper" target/debug
[[ ! -e $target/debug ]] || fail "kept debug intermediates"
test -d "$target/wasm32-unknown-unknown" || fail "removed shared wasm32 directory"
pass "reaps debug intermediates only"

bash "$reaper" target/wasm32-unknown-unknown
[[ ! -e $target/wasm32-unknown-unknown ]] || fail "kept shared wasm32 tree"
pass "reaps the portable-check wasm tree"

bash "$reaper" worker-target worker-build-install-target worker-cache
[[ ! -e $job_root/worker-target ]] || fail "kept worker target"
[[ ! -e $job_root/worker-build-install-target ]] || fail "kept worker install target"
[[ ! -e $job_root/worker-cache ]] || fail "kept worker cache"
test -f "$job_root/worker-build/bin/worker-build" || fail "removed worker-build binary"
pass "reaps worker build targets and the downloaded tool cache"

# Nothing outside the job root can be removed: a symlink is unlinked, and an
# unknown path is refused before any deletion.
ln -s "$tmp/outside" "$target/debug"
bash "$reaper" target/debug
[[ ! -L $target/debug ]] || fail "kept the symlinked target/debug"
[[ -f $tmp/outside ]] || fail "followed a symlink out of the job root"
pass "unlinks a symlinked selected path without following it"

mkdir -p "$tmp/outside-target/debug/deps"
mv "$target" "$job_root/target.real"
ln -s "$tmp/outside-target" "$target"
out=$(bash "$reaper" target/debug 2>&1)
grep -q 'is a symlink' <<<"$out" || fail "symlinked target was not reported: $out"
test -d "$tmp/outside-target/debug/deps" || fail "reaped through a symlinked target root"
rm -f "$target"
mv "$job_root/target.real" "$target"
pass "keeps paths under a symlinked target root"

status=0
out=$(bash "$reaper" "target/../outside" 2>&1) || status=$?
[[ $status -eq 1 ]] || fail "unknown path exited $status, expected 1: $out"
grep -q 'refusing to remove non-disposable path' <<<"$out" ||
    fail "unknown path did not report a refusal: $out"
[[ -f $tmp/outside ]] || fail "removed a path outside the job root"
pass "refuses non-allowlisted paths"

status=0
out=$(bash "$reaper" 2>&1) || status=$?
[[ $status -eq 1 ]] || fail "empty selection exited $status, expected 1: $out"
pass "requires at least one selection"

printf 'all reap-job-target tests passed\n'
