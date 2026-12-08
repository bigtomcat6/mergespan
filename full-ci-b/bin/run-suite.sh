#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# One suite of the Full CI B sandbox E2E. Suites run in a single hosted job and
# in this fixed order:
#
#   smoke       hosted-runner availability, no queue mutation
#   primary     S2 normal merge, S3 required failure, S4 push while running,
#               S5 urgent waits behind active, S6 conflict, S8 status-comment lifecycle
#   s7          infer and noinfer fileless sandboxes
#   coldstart   the one-time S1 acceptance (never part of nightly)
#
# Scenario scripts run sequentially and each records its own verdict. A script
# that dies without a verdict is a harness error, not a product failure.
#
# Environment: GH_TOKEN, SANDBOX_E2E_APP_ID, FULL_CI_B_RUN_ID, FULL_CI_SUITE,
# FULL_CI_MODE and FULL_CI_STATE_DIR. No browser cookie, console URL or other
# diagnostics input is used.

set -euo pipefail

root=${FULL_CI_B_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}
# shellcheck source=../lib/common.sh
source "$root/lib/common.sh"
# shellcheck source=../lib/api.sh
source "$root/lib/api.sh"
# shellcheck source=../lib/github.sh
source "$root/lib/github.sh"
# shellcheck source=../lib/evidence.sh
source "$root/lib/evidence.sh"
# shellcheck source=../lib/baseline.sh
source "$root/lib/baseline.sh"
# shellcheck source=../lib/scenario.sh
source "$root/lib/scenario.sh"
# shellcheck source=../lib/cleanup.sh
source "$root/lib/cleanup.sh"
# shellcheck source=../lib/result.sh
source "$root/lib/result.sh"
# shellcheck source=../lib/suite.sh
source "$root/lib/suite.sh"

suite=${1:-nightly}
case "$suite" in
    nightly | primary | s7 | coldstart | smoke) ;;
    *)
        printf 'usage: %s <nightly|primary|s7|coldstart|smoke>\n' "$0" >&2
        exit 2
        ;;
esac

full_ci_require_command jq
full_ci_require_command gh
[ -n "${GH_TOKEN:-}" ] || full_ci_die "GH_TOKEN is not set"
[ -n "${SANDBOX_E2E_APP_ID:-}" ] || full_ci_die "SANDBOX_E2E_APP_ID is not set"

FULL_CI_SUITE=$suite
export FULL_CI_SUITE
FULL_CI_MODE=${FULL_CI_MODE:-trial}
export FULL_CI_MODE
FULL_CI_STARTED_AT=$(full_ci_now_iso)
export FULL_CI_STARTED_AT
FULL_CI_SUITE_STARTED_EPOCH=${FULL_CI_SUITE_STARTED_EPOCH:-$(date -u '+%s')}
export FULL_CI_SUITE_STARTED_EPOCH

FULL_CI_STATE_DIR=${FULL_CI_STATE_DIR:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}/full-ci-b-state}
export FULL_CI_STATE_DIR
mkdir -p "$FULL_CI_STATE_DIR"
FULL_CI_RESULTS_JSONL="$FULL_CI_STATE_DIR/results.jsonl"
FULL_CI_RESULTS_JSON="$FULL_CI_STATE_DIR/results.json"
FULL_CI_SUMMARY_MD="$FULL_CI_STATE_DIR/summary.md"
export FULL_CI_RESULTS_JSONL FULL_CI_RESULTS_JSON FULL_CI_SUMMARY_MD
full_ci_result_init
# Never truncate: prepare-coldstart.sh may have recorded the S1 PR and branch
# in this same state directory, and cleanup must still know about them.
touch "$FULL_CI_STATE_DIR/created-prs.tsv" "$FULL_CI_STATE_DIR/created-prs.all.tsv" \
    "$FULL_CI_STATE_DIR/created-refs.tsv"

finish() {
    local rc=$?
    local overall
    trap - EXIT INT TERM
    if [ "$rc" -ne 0 ] && [ "$rc" -ne 130 ] && [ "$rc" -ne 143 ] &&
        [ -z "$FULL_CI_HARNESS_ERROR" ]; then
        full_ci_record_harness_error "suite $suite exited with status $rc"
    fi
    # Cleanup only this run's recorded objects. A cleanup failure is reported
    # in the log but never triggers a force-reset fallback.
    full_ci_cleanup_run || true
    full_ci_finalize "$FULL_CI_MODE" "$suite" || rc=2
    overall=$(full_ci_overall)
    full_ci_log "overall: $overall"
    if [ "$rc" -eq 0 ] || [ "$rc" -eq 2 ]; then
        rc=$(full_ci_exit_code "$FULL_CI_MODE")
    fi
    exit "$rc"
}
on_signal() {
    full_ci_record "harness" "Harness" "cancelled" "$(full_ci_now_ms)" \
        "run interrupted by a cancellation signal" "" '{}' '{}'
    exit 130
}
trap finish EXIT
trap on_signal INT TERM

run_one() {
    local scenario=$1 script=$2
    local before after rc
    if full_ci_budget_exceeded; then
        full_ci_record "$scenario" "$scenario" "timed_out" "$(full_ci_now_ms)" \
            "the suite's total budget was exhausted before this scenario started" "" '{}' '{}'
        return 0
    fi
    full_ci_log "starting $scenario"
    before=$(wc -l <"$FULL_CI_RESULTS_JSONL" | tr -d ' ')
    set +e
    bash "$script"
    rc=$?
    set -e
    after=$(wc -l <"$FULL_CI_RESULTS_JSONL" | tr -d ' ')
    if [ "$rc" -ne 0 ] && [ "$before" = "$after" ]; then
        full_ci_record "$scenario" "$scenario" "failed" "$(full_ci_now_ms)" \
            "scenario script exited $rc without recording a verdict" "" '{}' '{}'
    fi
    full_ci_log "finished $scenario (script exit $rc)"
}

case "$suite" in
    nightly)
        run_one S0 "$root/scenarios/s0-hosted-smoke.sh"
        ;;
esac
case "$suite" in
    nightly | primary)
        run_one S2 "$root/scenarios/s2-normal-merge.sh"
        run_one S3 "$root/scenarios/s3-required-check-failure.sh"
        run_one S4 "$root/scenarios/s4-push-while-running.sh"
        run_one S5 "$root/scenarios/s5-urgent-behind-active.sh"
        run_one S6 "$root/scenarios/s6-merge-conflict.sh"
        run_one S8 "$root/scenarios/s8-status-comment-lifecycle.sh"
        ;;
esac
case "$suite" in
    nightly | s7)
        run_one S7 "$root/scenarios/s7-zero-config.sh"
        ;;
esac
case "$suite" in
    smoke)
        run_one S0 "$root/scenarios/s0-hosted-smoke.sh"
        ;;
esac
case "$suite" in
    coldstart)
        run_one S1 "$root/scenarios/s1-coldstart.sh"
        ;;
esac
if [ "$suite" = nightly ]; then
    full_ci_record "S1" "S1 冷启动（一次性）" "skipped" "$(full_ci_now_ms)" \
        "one-time cold start is manual (bin/prepare-coldstart.sh then suite=coldstart); a nightly run never claims it" \
        "A PR prepared before App installation is queued by its first \`queue\` event and merges without Reconcile." \
        '{}' '{}'
fi

full_ci_log "all selected scenarios finished"
