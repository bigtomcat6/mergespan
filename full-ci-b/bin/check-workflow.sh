#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Offline static checks for the Full CI B harness.
#
#   - actionlint on the new workflow and on the sandbox fixture workflows;
#   - shellcheck -x on every script in full-ci-b/ and the fixture check;
#   - bash -n on every script (works without shellcheck);
#   - JSON validation of every fixture ruleset and the sandboxes allowlist;
#   - a check that the fixture file list matches the files on disk.
#
# No network and no token. Exit non-zero on the first tool failure after
# reporting all findings.

set -euo pipefail

root=${FULL_CI_B_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}
repo_root=$(cd "$root/.." && pwd)
# shellcheck source=../lib/common.sh
source "$root/lib/common.sh"
# shellcheck source=../lib/evidence.sh
source "$root/lib/evidence.sh"

failures=0
note_fail() {
    printf 'FAIL: %s\n' "$1" >&2
    failures=$((failures + 1))
}

scripts=()
while IFS= read -r file; do
    scripts+=("$file")
done < <(find "$root" -type f -name '*.sh' -not -path '*/fixtures/*/check.sh' | sort)
scripts+=("$root/fixtures/github/.sandbox-e2e/check.sh")

for file in "${scripts[@]}"; do
    if ! bash -n "$file"; then
        note_fail "bash -n $file"
    fi
done

if command -v shellcheck >/dev/null 2>&1; then
    # -x follows the sourced lib/ files. The fixture check is included because
    # it runs inside the sandbox repository.
    for file in "${scripts[@]}"; do
        if ! shellcheck -x -S warning -e SC1090,SC1091 "$file"; then
            note_fail "shellcheck $file"
        fi
    done
else
    printf 'note: shellcheck not installed; bash -n only\n'
fi

if command -v actionlint >/dev/null 2>&1; then
    workflow="$repo_root/.github/workflows/sandbox-e2e.yml"
    if ! actionlint "$workflow"; then
        note_fail "actionlint $workflow"
    fi
    # The fixture workflows live outside .github/workflows in this repository,
    # so stage them in a temporary checkout-shaped tree to let actionlint
    # resolve the reusable-workflow call.
    fixture_tmp=$(mktemp -d "${TMPDIR:-/tmp}/full-ci-b-fixture.XXXXXX")
    mkdir -p "$fixture_tmp/.github/workflows"
    cp "$root/fixtures/github/.github/workflows/"*.yml "$fixture_tmp/.github/workflows/"
    if ! actionlint "$fixture_tmp/.github/workflows/"*.yml; then
        note_fail "actionlint sandbox fixture workflows"
    fi
    rm -rf "$fixture_tmp"
else
    printf 'note: actionlint not installed; skipped\n'
fi

# The fixture workflows are copied into a sandbox repository, where the caller
# name and the required check name must agree.
caller="$root/fixtures/github/.github/workflows/sandbox-verify.yml"
called="$root/fixtures/github/.github/workflows/sandbox-verify-called.yml"
expected=$(full_ci_fixture_check_name)
if ! grep -q 'uses: ./\.github/workflows/sandbox-verify-called\.yml' "$caller"; then
    note_fail "sandbox-verify.yml does not call sandbox-verify-called.yml"
fi
if ! grep -q '^    name: sandbox-verify$' "$caller"; then
    note_fail "caller job is not named sandbox-verify (required checks are prefix-qualified)"
fi
if ! grep -q '^    name: fast$' "$called"; then
    note_fail "called job is not named fast"
fi
if ! grep -q 'created == false' "$caller"; then
    note_fail "sandbox-verify.yml lost the creation-push gate"
fi
if ! grep -q 'cancel-in-progress: true' "$caller"; then
    note_fail "sandbox-verify.yml lost cancellation of superseded candidates"
fi
grep -q "sandbox-verify / fast" "$root/fixtures/github/mergespan.toml" ||
    note_fail "mergespan.toml does not require $expected"
if grep -qE 'secrets\.' "$caller" "$called" "$root/fixtures/github/.github/workflows/hosted-runner-smoke.yml"; then
    note_fail "a sandbox fixture workflow references a repository secret"
fi

# Every fixture file in config/fixtures.sh must exist.
while IFS=$'\t' read -r target src; do
    [ -n "${target:-}" ] || continue
    if [ ! -f "$root/$src" ]; then
        note_fail "fixture source missing: $src"
    fi
done < <(
    # shellcheck source=../config/fixtures.sh
    source "$root/config/fixtures.sh"
    fixture_files
)
[ -f "$root/fixtures/github/mergespan.toml" ] || note_fail "fixtures/github/mergespan.toml missing"
[ -f "$root/fixtures/github/.sandbox-e2e/config.json" ] || note_fail "fixtures/github/.sandbox-e2e/config.json missing"

# JSON fixtures and the allowlist.
for file in "$root"/fixtures/rulesets/*.json; do
    jq -e 'type == "object"' "$file" >/dev/null || note_fail "invalid ruleset JSON: $file"
done
if jq -e 'type == "object"' "$root/fixtures/github/.sandbox-e2e/config.json" >/dev/null; then
    :
else
    note_fail "invalid .sandbox-e2e/config.json fixture"
fi
awk -F'\t' '
    /^[[:space:]]*(#|$)/ { next }
    NF != 3 { print "bad allowlist row: " $0; bad = 1 }
    END { exit bad }
' "$(full_ci_allowlist_file)" || note_fail "sandboxes.tsv has a malformed row"

# Duplicate role or repository entries would make the allowlist ambiguous.
dups=$(awk -F'\t' '!/^[[:space:]]*(#|$)/ { print $1 }' "$(full_ci_allowlist_file)" | sort | uniq -d)
[ -z "$dups" ] || note_fail "duplicate allowlist role(s): $dups"
dups=$(awk -F'\t' '!/^[[:space:]]*(#|$)/ { print $2 }' "$(full_ci_allowlist_file)" | sort | uniq -d)
[ -z "$dups" ] || note_fail "duplicate allowlist repo(s): $dups"

if [ "$failures" -gt 0 ]; then
    printf '\n%d static check(s) failed\n' "$failures" >&2
    exit 1
fi
printf 'static checks passed (%d scripts)\n' "${#scripts[@]}"
