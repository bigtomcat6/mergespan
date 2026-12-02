#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Credential preflight for the sandbox E2E.
#
# Read-only, and limited to the dedicated sandbox allowlist. It fails closed
# when:
#   - GH_TOKEN or SANDBOX_E2E_APP_ID is missing or invalid;
#   - gh/jq are missing;
#   - any allowlisted sandbox is unreadable, or GitHub returns a different
#     owner/name/visibility for it.
#
# It deliberately does not read /user, a classic-token scope header, or any
# repository outside the allowlist. Token breadth is the user's responsibility
# (a fine-grained token scoped to these four repositories); the harness cannot
# prove least privilege by probing a public/main repository without itself
# reaching outside the dedicated set. Every sandbox call is on the allowlist.
#
# A missing token records a not_configured result and summary, then exits 1.
# "Not configured" is never reported as a green run.

set -euo pipefail

root=${FULL_CI_B_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}
# shellcheck source=../lib/common.sh
source "$root/lib/common.sh"
# shellcheck source=../lib/result.sh
source "$root/lib/result.sh"

FULL_CI_STATE_DIR=${FULL_CI_STATE_DIR:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}/full-ci-b-state}
mkdir -p "$FULL_CI_STATE_DIR"
FULL_CI_RESULTS_JSONL="$FULL_CI_STATE_DIR/preflight-results.jsonl"
FULL_CI_RESULTS_JSON="$FULL_CI_STATE_DIR/results.json"
FULL_CI_SUMMARY_MD="$FULL_CI_STATE_DIR/summary.md"
export FULL_CI_RESULTS_JSONL FULL_CI_RESULTS_JSON FULL_CI_SUMMARY_MD
full_ci_result_init

fail_not_configured() {
    local reason=$1
    full_ci_record "harness" "Preflight" "not_configured" "$(full_ci_now_ms)" \
        "preflight: $reason" "Configure a dedicated sandbox token, App id and allowlisted repositories before running." \
        '{"writes_attempted": false}' '{}'
    jq -cn --arg reason "$reason" '{preflight: "not_configured", reason: $reason, writes_attempted: false}' \
        >"$FULL_CI_STATE_DIR/preflight.json"
    full_ci_finalize trial preflight || true
    printf 'preflight failed: %s\n' "$reason" >&2
    exit 1
}

if [ -z "${GH_TOKEN:-}" ]; then
    fail_not_configured "GH_TOKEN is empty; configure the dedicated sandbox token (see full-ci-b/README.md)"
fi
if [ -z "${SANDBOX_E2E_APP_ID:-}" ] || ! [[ ${SANDBOX_E2E_APP_ID:-} =~ ^[0-9]+$ ]]; then
    fail_not_configured "SANDBOX_E2E_APP_ID is missing or not numeric"
fi
if [ "$SANDBOX_E2E_APP_ID" = 5961926 ]; then
    fail_not_configured "SANDBOX_E2E_APP_ID is the development App id 5961926; refusing to run"
fi
if ! command -v gh >/dev/null 2>&1; then
    fail_not_configured "gh is not installed"
fi
if ! command -v jq >/dev/null 2>&1; then
    fail_not_configured "jq is not installed"
fi

readable=()
while IFS=$'\t' read -r role repo visibility; do
    if ! body=$(gh api --method GET --header 'Accept: application/vnd.github+json' "/repos/$repo" 2>/dev/null); then
        fail_not_configured "the token cannot read sandbox $repo ($role)"
    fi
    full_name=$(printf '%s' "$body" | jq -r '.full_name // empty')
    if [ "$full_name" != "$repo" ]; then
        fail_not_configured "GitHub returned '$full_name' for $repo"
    fi
    seen_visibility=$(printf '%s' "$body" | jq -r '.visibility // empty')
    if [ "$seen_visibility" != "$visibility" ]; then
        fail_not_configured "$repo visibility is '$seen_visibility', expected '$visibility' for role $role"
    fi
    readable+=("$repo")
done < <(full_ci_allowlist_entries)

jq -cn \
    --argjson readable "$(printf '%s\n' "${readable[@]}" | jq -R . | jq -sc .)" \
    '{configured: true, readable_sandboxes: $readable, writes_attempted: false}' \
    >"$FULL_CI_STATE_DIR/preflight.json"
printf 'preflight ok: %s dedicated sandbox repositories readable\n' "${#readable[@]}"