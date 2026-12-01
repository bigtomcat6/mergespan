#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Tag-checker tests use throwaway Git checkouts. They never create tags or refs in
# the MergeSpan project checkout.

set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
checker="$script_dir/check-release-tag.sh"
tmp=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/mergespan-release-tag.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

pass() {
    printf 'ok: %s\n' "$*"
}

new_repo() {
    local dir=$1
    mkdir -p "$dir"
    git -C "$dir" init -q
    git -C "$dir" symbolic-ref HEAD refs/heads/main
    git -C "$dir" config user.name "MergeSpan release test"
    git -C "$dir" config user.email "release-test@example.invalid"
    git -C "$dir" config commit.gpgsign false
    git -C "$dir" config tag.gpgSign false
    git -C "$dir" config core.hooksPath /dev/null
    cat >"$dir/Cargo.toml" <<'EOF'
[workspace]
members = []

[workspace.package]
version = "0.1.0"
edition = "2024"
EOF
    git -C "$dir" add Cargo.toml
    git -C "$dir" commit -q -m "test(release): initial"
    git -C "$dir" update-ref refs/remotes/origin/main HEAD
}

expect_ok() {
    local name=$1 dir=$2
    shift 2
    if ! output=$(REPO_DIR="$dir" MAIN_REF=refs/remotes/origin/main "$@" "$checker"); then
        fail "$name: checker rejected valid fixture: $output"
    fi
    grep -q '^tag_verified=true$' <<<"$output" ||
        fail "$name: expected tag_verified=true, got: $output"
    grep -q '^version=0\.1\.0$' <<<"$output" ||
        fail "$name: expected workspace version, got: $output"
    pass "$name"
}

expect_fail() {
    local name=$1 dir=$2 pattern=$3
    shift 3
    if output=$(REPO_DIR="$dir" MAIN_REF=refs/remotes/origin/main "$@" "$checker" 2>&1); then
        fail "$name: checker accepted invalid fixture: $output"
    fi
    grep -q "$pattern" <<<"$output" ||
        fail "$name: expected error matching $pattern, got: $output"
    pass "$name"
}

lightweight="$tmp/lightweight"
new_repo "$lightweight"
git -C "$lightweight" tag v0.1.0
expect_ok "lightweight tag on main" "$lightweight" env TAG=v0.1.0 EVENT_NAME=push

annotated="$tmp/annotated"
new_repo "$annotated"
git -C "$annotated" tag -a v0.1.0 -m "release v0.1.0"
expect_ok "annotated tag on main" "$annotated" env TAG=v0.1.0 EVENT_NAME=push \
    EXPECTED_COMMIT="$(git -C "$annotated" rev-parse 'v0.1.0^{commit}')"

mismatch="$tmp/mismatch"
new_repo "$mismatch"
git -C "$mismatch" tag v0.1.1
expect_fail "tag version mismatch" "$mismatch" 'does not match workspace version' \
    env TAG=v0.1.1 EVENT_NAME=push

off_main="$tmp/off-main"
new_repo "$off_main"
git -C "$off_main" switch -q -c side
printf '\n# side branch only\n' >>"$off_main/Cargo.toml"
git -C "$off_main" add Cargo.toml
git -C "$off_main" commit -q -m "test(release): side commit"
git -C "$off_main" tag v0.1.0
expect_fail "tag commit off main" "$off_main" 'is not on refs/remotes/origin/main' \
    env TAG=v0.1.0 EVENT_NAME=push

missing="$tmp/missing"
new_repo "$missing"
expect_fail "missing tag" "$missing" 'not present' env TAG=v0.1.0 EVENT_NAME=push

stale="$tmp/stale"
new_repo "$stale"
git -C "$stale" tag v0.1.0
expect_fail "build commit mismatch" "$stale" 'not the built commit' \
    env TAG=v0.1.0 EVENT_NAME=push EXPECTED_COMMIT=1111111111111111111111111111111111111111

dry_run="$tmp/dry-run"
new_repo "$dry_run"
if ! output=$(REPO_DIR="$dry_run" MAIN_REF=refs/remotes/origin/main EVENT_NAME=workflow_dispatch "$checker"); then
    fail "dispatch dry run: checker rejected fixture: $output"
fi
grep -q '^tag=v0\.1\.0$' <<<"$output" || fail "dispatch dry run: wrong computed tag: $output"
grep -q '^tag_verified=false$' <<<"$output" || fail "dispatch dry run: tag must not be verified: $output"
if output=$(REPO_DIR="$dry_run" MAIN_REF=refs/remotes/origin/main EVENT_NAME=push "$checker" 2>&1); then
    fail "push without tag: checker accepted missing TAG: $output"
fi
pass "dispatch dry run"

printf 'all tag-checker tests passed\n'
