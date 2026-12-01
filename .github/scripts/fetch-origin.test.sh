#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Exercise the authenticated-fetch helper against a throwaway local origin. The
# job token is fake and the remote is a local path, so this never performs a
# network write or needs a real credential.

set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
helper="$script_dir/fetch-origin.sh"
tmp=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/mergespan-fetch-origin.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

origin="$tmp/origin"
work="$tmp/work"
mkdir -p "$origin"
git -C "$origin" init -q
git -C "$origin" symbolic-ref HEAD refs/heads/main
git -C "$origin" config user.name "MergeSpan fetch test"
git -C "$origin" config user.email "fetch-test@example.invalid"
git -C "$origin" config commit.gpgsign false
git -C "$origin" config tag.gpgSign false
git -C "$origin" config core.hooksPath /dev/null
printf '[workspace]\nmembers = []\n' >"$origin/Cargo.toml"
git -C "$origin" add Cargo.toml
git -C "$origin" commit -q -m "test(fetch): initial"
git -C "$origin" tag v0.1.0
git clone -q "$origin" "$work"

# Advance origin after the clone so the helper must really fetch.
printf '# moved\n' >>"$origin/Cargo.toml"
git -C "$origin" add Cargo.toml
git -C "$origin" commit -q -m "test(fetch): advance main"
git -C "$origin" tag -a v0.2.0 -m "release v0.2.0"
origin_main=$(git -C "$origin" rev-parse refs/heads/main)

test "$(GIT_CONFIG_COUNT=1 \
    GIT_CONFIG_KEY_0=test.mergespan \
    GIT_CONFIG_VALUE_0=ok \
    git -C "$work" config --get test.mergespan)" = "ok"

GITHUB_TOKEN=fake-token-for-local-test \
REPO_DIR="$work" \
    bash "$helper"

test "$(git -C "$work" rev-parse refs/remotes/origin/main)" = "$origin_main"
test "$(git -C "$work" rev-parse 'refs/tags/v0.2.0^{commit}')" = "$origin_main"
test -z "$(git -C "$work" config --local --get-regexp '^http\..*\.extraheader$' || true)"
if git -C "$work" config --local --list | grep -q 'fake-token-for-local-test'; then
    echo "FAIL: token was written to the repository config" >&2
    exit 1
fi

printf 'all fetch-origin tests passed\n'
