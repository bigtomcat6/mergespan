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
    local dir=$1 version=${2:-0.1.0}
    mkdir -p "$dir"
    git -C "$dir" init -q
    git -C "$dir" symbolic-ref HEAD refs/heads/main
    git -C "$dir" config user.name "MergeSpan release test"
    git -C "$dir" config user.email "release-test@example.invalid"
    git -C "$dir" config commit.gpgsign false
    git -C "$dir" config tag.gpgSign false
    git -C "$dir" config core.hooksPath /dev/null
    cat >"$dir/Cargo.toml" <<EOF
[workspace]
members = []

[workspace.package]
version = "$version"
edition = "2024"
EOF
    git -C "$dir" add Cargo.toml
    git -C "$dir" commit -q -m "test(release): initial"
    git -C "$dir" update-ref refs/remotes/origin/main HEAD
}

last_output=
expect_ok() {
    local name=$1 dir=$2
    shift 2
    if ! output=$(REPO_DIR="$dir" MAIN_REF=refs/remotes/origin/main "$@" "$checker"); then
        fail "$name: checker rejected valid fixture: $output"
    fi
    last_output=$output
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

rc="$tmp/rc"
new_repo "$rc"
git -C "$rc" tag -a v0.1.0-rc.1 -m "release candidate v0.1.0-rc.1"
expect_fail "RC tag fails closed until the workflow opts in" "$rc" 'not enabled' \
    env TAG=v0.1.0-rc.1 EVENT_NAME=push
expect_ok "annotated RC tag on main" "$rc" env TAG=v0.1.0-rc.1 EVENT_NAME=push \
    RELEASE_ALLOW_RC=1 \
    EXPECTED_COMMIT="$(git -C "$rc" rev-parse 'v0.1.0-rc.1^{commit}')"
grep -q '^channel=rc$' <<<"$last_output" ||
    fail "RC: expected channel=rc, got: $last_output"
grep -q '^prerelease=true$' <<<"$last_output" ||
    fail "RC: expected prerelease=true, got: $last_output"
grep -q '^rc_number=1$' <<<"$last_output" ||
    fail "RC: expected rc_number=1, got: $last_output"
grep -q '^version=0\.1\.0$' <<<"$last_output" ||
    fail "RC: expected the stable workspace version, got: $last_output"

rc_high="$tmp/rc-high"
new_repo "$rc_high"
git -C "$rc_high" tag v0.1.0-rc.12
expect_ok "multi-digit RC number" "$rc_high" env TAG=v0.1.0-rc.12 EVENT_NAME=push \
    RELEASE_ALLOW_RC=1
grep -q '^rc_number=12$' <<<"$last_output" ||
    fail "RC high: wrong rc_number: $last_output"

mismatch="$tmp/mismatch"
new_repo "$mismatch"
git -C "$mismatch" tag v0.1.1
expect_fail "tag version mismatch" "$mismatch" 'does not match workspace version' \
    env TAG=v0.1.1 EVENT_NAME=push

rc_mismatch="$tmp/rc-mismatch"
new_repo "$rc_mismatch"
git -C "$rc_mismatch" tag v0.1.1-rc.1
expect_fail "RC version mismatch" "$rc_mismatch" 'does not match workspace version' \
    env TAG=v0.1.1-rc.1 EVENT_NAME=push

for malformed in v0.1.0-rc.0 v0.1.0-rc.01 v0.1.0-rc v0.1.0-rc.1.2 v0.1.0-RC.1; do
    malformed_dir="$tmp/malformed-${malformed//[^A-Za-z0-9]/-}"
    new_repo "$malformed_dir"
    git -C "$malformed_dir" tag "$malformed"
    expect_fail "malformed RC $malformed" "$malformed_dir" 'must be vX\.Y\.Z or vX\.Y\.Z-rc\.N' \
        env TAG="$malformed" EVENT_NAME=push RELEASE_ALLOW_RC=1
done

prerelease_version="$tmp/prerelease-version"
new_repo "$prerelease_version" "0.1.0-rc.1"
git -C "$prerelease_version" tag v0.1.0-rc.1
expect_fail "workspace version must be plain X.Y.Z" "$prerelease_version" \
    'workspace version must be a plain X\.Y\.Z' \
    env TAG=v0.1.0-rc.1 EVENT_NAME=push RELEASE_ALLOW_RC=1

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
grep -q '^channel=stable$' <<<"$output" || fail "dispatch dry run: wrong channel: $output"
grep -q '^prerelease=false$' <<<"$output" || fail "dispatch dry run: must not be prerelease: $output"
grep -q '^tag_verified=false$' <<<"$output" || fail "dispatch dry run: tag must not be verified: $output"
if output=$(REPO_DIR="$dry_run" MAIN_REF=refs/remotes/origin/main EVENT_NAME=push "$checker" 2>&1); then
    fail "push without tag: checker accepted missing TAG: $output"
fi
pass "dispatch dry run"

printf 'all tag-checker tests passed\n'
