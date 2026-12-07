#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Exercise check-worker-proof.py with synthetic Worker smoke logs. These are
# unit fixtures: no workerd, package or network is involved. The checker must
# accept exactly one expected marker per level for the requested mode, and
# must fail closed on a missing, duplicated, malformed or wrong-mode marker.

set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
checker="$script_dir/check-worker-proof.py"
tmp=$(mktemp -d "${RUNNER_TMP_DIR:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}}/mergespan-worker-proof.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

pass() {
    printf 'ok: %s\n' "$*"
}

levels=(resume I1 I2 I3 I4 legacy-v1)

write_log() {
    local mode=$1 out=$2
    : >"$out"
    local level
    for level in "${levels[@]}"; do
        printf 'WORKER_PROOF %s %s PASS\n' "$mode" "$level" >>"$out"
    done
}

add_noise() {
    printf 'ok: %s handoff-correct\n' "$1" >>"$2"
    printf 'some unrelated harness output\n' >>"$2"
}

drop_level() {
    local level=$1 source=$2 out=$3
    grep -v "WORKER_PROOF .* $level PASS\$" "$source" >"$out" || true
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

check() {
    python3 "$checker" --log "$1" --mode "$2"
}

# ---------------------------------------------------------------------------
# Both legitimate modes are accepted, with unrelated output ignored.
# ---------------------------------------------------------------------------
write_log upgrade "$tmp/upgrade.log"
add_noise upgrade "$tmp/upgrade.log"
expect_pass "a complete upgrade proof log passes" check "$tmp/upgrade.log" upgrade
grep -q '^WORKER_PROOF_VERIFIED=upgrade$' <<<"$last_output" ||
    fail "upgrade proof: wrong verification summary: $last_output"

write_log same-version "$tmp/same-version.log"
add_noise same-version "$tmp/same-version.log"
expect_pass "a complete same-version proof log passes" check "$tmp/same-version.log" same-version
grep -q '^WORKER_PROOF_VERIFIED=same-version$' <<<"$last_output" ||
    fail "same-version proof: wrong verification summary: $last_output"

# ---------------------------------------------------------------------------
# A missing level blocks even when every other level is green.
# ---------------------------------------------------------------------------
drop_level I3 "$tmp/upgrade.log" "$tmp/no-i3.log"
expect_blocked "a missing runtime I3 marker is BLOCKED" 'missing expected level.*I3' \
    check "$tmp/no-i3.log" upgrade

drop_level I4 "$tmp/upgrade.log" "$tmp/no-i4.log"
expect_blocked "a missing runtime I4 marker is BLOCKED" 'missing expected level.*I4' \
    check "$tmp/no-i4.log" upgrade

drop_level resume "$tmp/upgrade.log" "$tmp/no-resume.log"
expect_blocked "a missing resume marker is BLOCKED" 'missing expected level.*resume' \
    check "$tmp/no-resume.log" upgrade

drop_level legacy-v1 "$tmp/upgrade.log" "$tmp/no-legacy.log"
expect_blocked "a missing legacy-v1 marker is BLOCKED" 'missing expected level.*legacy-v1' \
    check "$tmp/no-legacy.log" upgrade

: >"$tmp/empty.log"
expect_blocked "a log with no proof markers is BLOCKED" 'missing expected level' \
    check "$tmp/empty.log" upgrade

# ---------------------------------------------------------------------------
# Duplicates and wrong modes cannot borrow or overstate another run's result.
# ---------------------------------------------------------------------------
cp "$tmp/upgrade.log" "$tmp/duplicate.log"
printf 'WORKER_PROOF upgrade I2 PASS\n' >>"$tmp/duplicate.log"
expect_blocked "a duplicated level is BLOCKED" 'repeats level.*I2' \
    check "$tmp/duplicate.log" upgrade

write_log same-version "$tmp/wrong-mode.log"
expect_blocked "a same-version log cannot prove upgrade evidence" \
    "proves mode 'same-version', not 'upgrade'" check "$tmp/wrong-mode.log" upgrade

cp "$tmp/upgrade.log" "$tmp/mixed-mode.log"
printf 'WORKER_PROOF same-version resume PASS\n' >>"$tmp/mixed-mode.log"
expect_blocked "a wrong-mode marker contaminates an otherwise complete log" \
    "proves mode 'same-version', not 'upgrade'" check "$tmp/mixed-mode.log" upgrade

write_log upgrade "$tmp/wrong-mode-upgrade.log"
expect_blocked "an upgrade log cannot prove same-version evidence" \
    "proves mode 'upgrade', not 'same-version'" \
    check "$tmp/wrong-mode-upgrade.log" same-version

# ---------------------------------------------------------------------------
# Malformed markers fail closed instead of being ignored.
# ---------------------------------------------------------------------------
cp "$tmp/upgrade.log" "$tmp/malformed.log"
printf 'WORKER_PROOF upgrade I1 yes\n' >>"$tmp/malformed.log"
expect_blocked "a malformed result token is BLOCKED" 'malformed WORKER_PROOF marker' \
    check "$tmp/malformed.log" upgrade

cp "$tmp/upgrade.log" "$tmp/trailing.log"
printf 'WORKER_PROOF upgrade I1 PASS \n' >>"$tmp/trailing.log"
expect_blocked "trailing whitespace is not an exact marker" 'malformed WORKER_PROOF marker' \
    check "$tmp/trailing.log" upgrade

cp "$tmp/upgrade.log" "$tmp/prefixed.log"
printf 'note: WORKER_PROOF upgrade I1 PASS\n' >>"$tmp/prefixed.log"
expect_blocked "a prefixed marker is not an exact line" 'malformed WORKER_PROOF marker' \
    check "$tmp/prefixed.log" upgrade

cp "$tmp/upgrade.log" "$tmp/unknown-level.log"
printf 'WORKER_PROOF upgrade I5 PASS\n' >>"$tmp/unknown-level.log"
expect_blocked "an unknown level is BLOCKED" 'malformed WORKER_PROOF marker' \
    check "$tmp/unknown-level.log" upgrade

# ---------------------------------------------------------------------------
# A missing file is BLOCKED, never an implicit pass.
# ---------------------------------------------------------------------------
expect_blocked "a missing log file is BLOCKED" 'cannot read Worker proof log' \
    check "$tmp/does-not-exist.log" upgrade

printf 'all check-worker-proof tests passed\n'