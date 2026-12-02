#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Shared scenario plumbing: one sandbox role, one result record, a total-budget
# guard and a timeout wrapper that keeps a cancelled run distinct from a
# product timeout.

set -euo pipefail

FULL_CI_TOTAL_BUDGET_SECONDS=${FULL_CI_TOTAL_BUDGET_SECONDS:-4200}

full_ci_budget_deadline() {
    printf '%s\n' $(( ${FULL_CI_SUITE_STARTED_EPOCH:-$(date -u '+%s')} + FULL_CI_TOTAL_BUDGET_SECONDS ))
}

full_ci_budget_exceeded() {
    [ "$(date -u '+%s')" -ge "$(full_ci_budget_deadline)" ]
}

# full_ci_scenario_suite SUITE [SUITE...]
# A scenario can belong to more than one suite (S2-S6 are in primary and
# nightly). The suite runner sets FULL_CI_SUITE; only a listed suite runs it.
full_ci_scenario_suite() {
    local candidate
    for candidate in "$@"; do
        if [ "${FULL_CI_SUITE:-}" = "$candidate" ]; then
            return 0
        fi
    done
    printf 'suite %s is not selected (allowed: %s)\n' "${FULL_CI_SUITE:-<unset>}" "$*" >&2
    exit 0
}

full_ci_scenario_init() {
    local scenario=$1
    FULL_CI_SCENARIO=$scenario
    FULL_CI_SCENARIO_STARTED_MS=$(full_ci_now_ms)
    FULL_CI_SCENARIO_CAVEATS='[]'
    FULL_CI_SCENARIO_DIR="$FULL_CI_STATE_DIR/$scenario"
    mkdir -p "$FULL_CI_SCENARIO_DIR"
}

# full_ci_scenario_use_role ROLE
# Selects the one sandbox for this scenario and verifies its baseline. A
# missing or drifted sandbox records not_configured and returns non-zero so the
# caller stops without touching the repository.
full_ci_scenario_use_role() {
    local wanted=$1 role repo baseline_file="$FULL_CI_SCENARIO_DIR/baseline.json"
    repo=$(full_ci_repo_for_role "$wanted" || true)
    if [ -z "$repo" ]; then
        full_ci_scenario_not_configured "role '$wanted' is not in the sandbox allowlist"
        return 1
    fi
    role=$(full_ci_allowlist_repo "$repo" || true)
    if [ -z "$role" ]; then
        full_ci_scenario_not_configured "repository '$repo' is not in the sandbox allowlist"
        return 1
    fi
    FULL_CI_ROLE=$role
    FULL_CI_REPO=$repo
    if ! full_ci_baseline_role "$role" >"$baseline_file" 2>"$FULL_CI_SCENARIO_DIR/baseline.err"; then
        full_ci_scenario_not_configured "baseline check failed: $(tr '\n' ' ' <"$FULL_CI_SCENARIO_DIR/baseline.err")"
        return 1
    fi
    FULL_CI_BASELINE=$(cat "$baseline_file")
    FULL_CI_BASE_SHA=$(printf '%s' "$FULL_CI_BASELINE" | jq -r '.base_sha')
    export FULL_CI_REPO FULL_CI_ROLE FULL_CI_BASE_SHA
    return 0
}

# A scenario that cannot run because setup is incomplete is not green and not
# a product failure; it is recorded so it stays visible.
full_ci_scenario_not_configured() {
    local reason=$1 evidence=${2:-${FULL_CI_BASELINE:-{\}}} links=${3:-'{}'}
    full_ci_record "$FULL_CI_SCENARIO" "$(full_ci_scenario_title)" not_configured \
        "$FULL_CI_SCENARIO_STARTED_MS" "$reason" "$(full_ci_scenario_expectation)" \
        "$evidence" "$links" "${FULL_CI_SCENARIO_CAVEATS:-[]}"
}

full_ci_scenario_pass() {
    local reason=$1 evidence=${2:-'{}'} links=${3:-'{}'}
    full_ci_record "$FULL_CI_SCENARIO" "$(full_ci_scenario_title)" passed \
        "$FULL_CI_SCENARIO_STARTED_MS" "$reason" "$(full_ci_scenario_expectation)" \
        "$evidence" "$links" "${FULL_CI_SCENARIO_CAVEATS:-[]}"
}

full_ci_scenario_fail() {
    local reason=$1 evidence=${2:-'{}'} links=${3:-'{}'}
    full_ci_record "$FULL_CI_SCENARIO" "$(full_ci_scenario_title)" failed \
        "$FULL_CI_SCENARIO_STARTED_MS" "$reason" "$(full_ci_scenario_expectation)" \
        "$evidence" "$links" "${FULL_CI_SCENARIO_CAVEATS:-[]}"
}

full_ci_scenario_timed_out() {
    local reason=$1 evidence=${2:-'{}'} links=${3:-'{}'}
    full_ci_record "$FULL_CI_SCENARIO" "$(full_ci_scenario_title)" timed_out \
        "$FULL_CI_SCENARIO_STARTED_MS" "$reason" "$(full_ci_scenario_expectation)" \
        "$evidence" "$links" "${FULL_CI_SCENARIO_CAVEATS:-[]}"
}

full_ci_scenario_caveat() {
    local message=$1
    FULL_CI_SCENARIO_CAVEATS=$(printf '%s' "${FULL_CI_SCENARIO_CAVEATS:-[]}" |
        jq -c --arg message "$message" '. + [$message]')
}

# A scenario that fails a GitHub wait gets timed_out, not failed. Every
# scenario arms this as its EXIT trap; it records at most once, and only when
# the scenario exited without a verdict.
full_ci_scenario_on_exit() {
    local rc=$?
    if [ "${FULL_CI_SCENARIO_RECORDED:-0}" = 1 ]; then
        return 0
    fi
    if [ -s "${FULL_CI_RESULTS_JSONL:-/dev/null}" ] &&
        jq -e --arg s "${FULL_CI_SCENARIO:-}" 'select(.scenario == $s)' \
            "$FULL_CI_RESULTS_JSONL" >/dev/null 2>&1; then
        FULL_CI_SCENARIO_RECORDED=1
        return 0
    fi
    if [ "$rc" -eq 130 ] || [ "$rc" -eq 143 ]; then
        full_ci_record "$FULL_CI_SCENARIO" "$(full_ci_scenario_title)" cancelled \
            "$FULL_CI_SCENARIO_STARTED_MS" "scenario interrupted by a cancellation signal" \
            "$(full_ci_scenario_expectation)" "${FULL_CI_SCENARIO_EVIDENCE:-{}}" '{}' \
            "${FULL_CI_SCENARIO_CAVEATS:-[]}"
        return 0
    fi
    full_ci_scenario_timed_out "scenario interrupted before recording a verdict (exit $rc)" \
        "${FULL_CI_SCENARIO_EVIDENCE:-{}}" '{}'
}
