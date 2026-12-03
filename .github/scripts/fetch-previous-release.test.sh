#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Exercise fetch-previous-release.sh with a fake `gh` on PATH. It serves only
# the exact release files the script asks for; nothing is downloaded from a
# real repository.

set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
fetcher="$script_dir/fetch-previous-release.sh"
tmp=$(mktemp -d "${RUNNER_TMP_DIR:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}}/mergespan-fetch-previous.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

REPO=acme/demo

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

pass() {
    printf 'ok: %s\n' "$*"
}

make_release() {
    local version=$1 checksum_name=${2:-exact}
    local dir="$tmp/assets"
    rm -rf "$dir"
    mkdir -p "$dir"
    printf 'binary-%s\n' "$version" >"$dir/mergespan-linux-amd64"
    printf 'worker-%s\n' "$version" >"$dir/mergespan-worker-$version.tar.gz"
    for file in \
        mergespan-linux-amd64 \
        "mergespan-worker-$version.tar.gz"; do
        local digest
        digest=$(sha256sum "$dir/$file" | awk '{ print $1 }')
        local named=$file
        if [[ $checksum_name == wrong-name && $file == mergespan-linux-amd64 ]]; then
            named=mergespan-linux-arm64
        fi
        printf '%s  %s\n' "$digest" "$named" >"$dir/$file.sha256"
    done
    sha256sum "$dir/mergespan-linux-amd64" | awk '{ print $1 }' >"$tmp/expected-native.digest"
}

fake_dir="$tmp/bin"
mkdir -p "$fake_dir"
cat >"$fake_dir/gh" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
state=${FAKE_STATE:?FAKE_STATE is required}
args=("$@")
[[ ${args[0]:-} == release && ${args[1]:-} == download ]] || {
    printf 'fake gh: unsupported command: %s\n' "${args[*]}" >&2
    exit 1
}
tag=${args[2]:?tag required}
dir=
patterns=()
index=3
while [[ $index -lt ${#args[@]} ]]; do
    case "${args[$index]}" in
        --repo) index=$((index + 2)) ;;
        --dir) dir=${args[$((index + 1))]:-}; index=$((index + 2)) ;;
        --pattern) patterns+=("${args[$((index + 1))]:-}"); index=$((index + 2)) ;;
        *) printf 'fake gh: unknown argument %s\n' "${args[$index]}" >&2; exit 1 ;;
    esac
done
[[ -n $dir ]] || { printf 'fake gh: missing --dir\n' >&2; exit 1; }
[[ $tag == "${FAKE_TAG:-v0.0.9}" ]] || {
    printf 'fake gh: unexpected tag %s\n' "$tag" >&2
    exit 1
}
mkdir -p "$dir"
for pattern in "${patterns[@]}"; do
    source_file="$state/assets/$pattern"
    if [[ ! -f $source_file ]]; then
        printf 'fake gh: release has no %s\n' "$pattern" >&2
        exit 1
    fi
    if [[ -n ${FAKE_SKIP:-} && $pattern == "${FAKE_SKIP}" ]]; then
        continue
    fi
    cp "$source_file" "$dir/$pattern"
done
SH
chmod +x "$fake_dir/gh"

run_fetch() {
    local dest=$1
    shift
    env PATH="$fake_dir:$PATH" \
        FAKE_STATE="$tmp" \
        FAKE_TAG=v0.0.9 \
        "$@" \
        REPOSITORY="$REPO" \
        TAG=v0.0.9 \
        ARCH=mergespan-linux-amd64 \
        DEST="$dest" \
        GH_TOKEN=fake \
        bash "$fetcher"
}

last_output=
expect_pass() {
    local name=$1
    shift
    if ! last_output=$("$@" 2>&1); then
        fail "$name: command failed: $last_output"
    fi
    pass "$name"
}

expect_blocked() {
    local name=$1 pattern=$2
    shift 2
    local status=0
    last_output=$("$@" 2>&1) || status=$?
    if [[ $status -ne 2 ]]; then
        fail "$name: expected exit 2 (BLOCKED), got $status: $last_output"
    fi
    grep -q '^BLOCKED: ' <<<"$last_output" ||
        fail "$name: expected a BLOCKED line, got: $last_output"
    grep -Eq "$pattern" <<<"$last_output" ||
        fail "$name: expected BLOCKED matching $pattern, got: $last_output"
    pass "$name"
}

expect_error() {
    local name=$1 pattern=$2
    shift 2
    local status=0
    last_output=$("$@" 2>&1) || status=$?
    if [[ $status -ne 1 ]]; then
        fail "$name: expected exit 1, got $status: $last_output"
    fi
    grep -Eq "$pattern" <<<"$last_output" ||
        fail "$name: expected error matching $pattern, got: $last_output"
    pass "$name"
}

make_release 0.0.9
expect_pass "downloads the exact versioned previous assets" run_fetch "$tmp/ok"
grep -q '^previous_version=0.0.9$' <<<"$last_output" ||
    fail "previous: wrong version: $last_output"
grep -q '^worker_asset=mergespan-worker-0.0.9.tar.gz$' <<<"$last_output" ||
    fail "previous: wrong worker name: $last_output"
grep -q "^native_checksum=$(cat "$tmp/expected-native.digest")$" <<<"$last_output" ||
    fail "previous: checksum not reported: $last_output"

make_release 0.0.9
rm "$tmp/assets/mergespan-worker-0.0.9.tar.gz"
expect_blocked "a missing versioned Worker package is BLOCKED" \
    'could not be downloaded' run_fetch "$tmp/missing-worker"

make_release 0.0.9
rm "$tmp/assets/mergespan-linux-amd64.sha256"
expect_blocked "a missing native checksum is BLOCKED" \
    'could not be downloaded' run_fetch "$tmp/missing-checksum"

make_release 0.0.9 wrong-name
expect_blocked "a checksum naming another file is BLOCKED" \
    'expected mergespan-linux-amd64' run_fetch "$tmp/wrong-name"

make_release 0.0.9
printf 'corrupt\n' >>"$tmp/assets/mergespan-linux-amd64"
expect_error "tampered previous bytes fail their checksum" \
    'does not match its published checksum' run_fetch "$tmp/tampered"

make_release 0.0.9
expect_error "a non-stable previous tag is rejected" 'not vX.Y.Z' \
    env PATH="$fake_dir:$PATH" FAKE_STATE="$tmp" FAKE_TAG=v0.0.9-rc.1 \
    REPOSITORY="$REPO" TAG=v0.0.9-rc.1 ARCH=mergespan-linux-amd64 \
    DEST="$tmp/rc-tag" GH_TOKEN=fake bash "$fetcher"

printf 'all fetch-previous-release tests passed\n'
