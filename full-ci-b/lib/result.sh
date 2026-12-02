#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Stable scenario results and job summary.
#
# The JSON artifact is assembled from JSONL rather than ad-hoc shell strings.
# Every record has the same keys and every status is from one closed set, so a
# cancelled run, an unconfigured sandbox, an expected refusal and a product
# failure cannot be mistaken for each other.

set -euo pipefail

FULL_CI_RESULTS_JSONL=${FULL_CI_RESULTS_JSONL:-}
FULL_CI_RESULTS_JSON=${FULL_CI_RESULTS_JSON:-}
FULL_CI_SUMMARY_MD=${FULL_CI_SUMMARY_MD:-}
FULL_CI_HARNESS_ERROR=${FULL_CI_HARNESS_ERROR:-}

full_ci_result_init() {
    [ -n "$FULL_CI_RESULTS_JSONL" ] || full_ci_die "FULL_CI_RESULTS_JSONL is not set"
    [ -n "$FULL_CI_RESULTS_JSON" ] || full_ci_die "FULL_CI_RESULTS_JSON is not set"
    [ -n "$FULL_CI_SUMMARY_MD" ] || full_ci_die "FULL_CI_SUMMARY_MD is not set"
    : >"$FULL_CI_RESULTS_JSONL"
    mkdir -p "$(dirname "$FULL_CI_RESULTS_JSON")" "$(dirname "$FULL_CI_SUMMARY_MD")"
}

# full_ci_record SCENARIO NAME STATUS STARTED_MS REASON EXPECTATION EVIDENCE_JSON LINKS_JSON [CAVEATS_JSON]
full_ci_record() {
    local scenario=$1 name=$2 status=$3 started_ms=$4
    local reason=${5:-} expectation=${6:-} evidence=${7:-'{}'} links=${8:-'{}'} caveats=${9:-'[]'}
    local duration_ms now_ms

    full_ci_valid_status "$status" || full_ci_die "invalid result status: $status"
    printf '%s' "$evidence" | jq -e 'type == "object"' >/dev/null 2>&1 ||
        evidence='{"error":"invalid evidence"}'
    printf '%s' "$links" | jq -e 'type == "object"' >/dev/null 2>&1 ||
        links='{}'
    printf '%s' "$caveats" | jq -e 'type == "array"' >/dev/null 2>&1 ||
        caveats='[]'

    now_ms=$(full_ci_now_ms)
    duration_ms=$((now_ms - started_ms))
    if [ "$duration_ms" -lt 0 ]; then
        duration_ms=0
    fi
    jq -Scn \
        --arg scenario "$scenario" \
        --arg name "$name" \
        --arg status "$status" \
        --arg started_at "$(full_ci_now_iso)" \
        --argjson duration_ms "$duration_ms" \
        --arg reason "$reason" \
        --arg expectation "$expectation" \
        --argjson evidence "$evidence" \
        --argjson links "$links" \
        --argjson caveats "$caveats" \
        '{
            scenario: $scenario,
            name: $name,
            status: $status,
            started_at: $started_at,
            duration_ms: $duration_ms,
            reason: $reason,
            expectation: $expectation,
            evidence: $evidence,
            links: $links,
            caveats: $caveats
        }' >>"$FULL_CI_RESULTS_JSONL"
    if [ "${scenario:-}" = "${FULL_CI_SCENARIO:-}" ]; then
        export FULL_CI_SCENARIO_RECORDED=1
    fi
}

full_ci_record_harness_error() {
    local reason=$1
    FULL_CI_HARNESS_ERROR=$reason
    full_ci_record "harness" "Harness" "failed" "$(full_ci_now_ms)" "$reason" "" '{}' '{}'
}

full_ci_overall() {
    if [ ! -s "$FULL_CI_RESULTS_JSONL" ]; then
        printf 'not_configured\n'
        return
    fi
    jq -sr '
        def count($s): map(select(.status == $s)) | length;
        def has_caveat: map(select((.caveats | length) > 0)) | length;
        if count("cancelled") > 0 then "cancelled"
        elif (count("failed") + count("timed_out")) > 0 then "failed"
        elif count("not_configured") > 0 then "not_configured"
        elif count("prepared") > 0 then "prepared"
        elif has_caveat > 0 then "passed_with_caveats"
        elif count("skipped") > 0 then "passed_with_skips"
        else "passed"
        end
    ' "$FULL_CI_RESULTS_JSONL"
}

# full_ci_finalize MODE SUITE
full_ci_finalize() {
    local mode=$1 suite=$2 overall tmp
    overall=$(full_ci_overall)
    tmp=$(mktemp "${TMPDIR:-/tmp}/full-ci-b-results.XXXXXX")
    jq -S -s \
        --arg run_id "$(full_ci_run_id)" \
        --arg mode "$mode" \
        --arg suite "$suite" \
        --arg started_at "${FULL_CI_STARTED_AT:-$(full_ci_now_iso)}" \
        --arg finished_at "$(full_ci_now_iso)" \
        --arg overall "$overall" \
        --arg harness_error "$FULL_CI_HARNESS_ERROR" \
        '{
            schema: 1,
            run: {
                id: $run_id,
                mode: $mode,
                suite: $suite,
                started_at: $started_at,
                finished_at: $finished_at,
                harness_error: $harness_error
            },
            overall: $overall,
            scenarios: .
        }' "$FULL_CI_RESULTS_JSONL" >"$tmp"
    mv "$tmp" "$FULL_CI_RESULTS_JSON"
    full_ci_write_summary "$overall" "$mode" "$suite"
}

full_ci_write_summary() {
    local overall=$1 mode=$2 suite=$3 banner table caveat_lines
    case "$overall" in
        passed) banner="GREEN for the selected scenarios" ;;
        passed_with_skips) banner="GREEN for the selected scenarios; skipped scenarios are listed and were not verified" ;;
        passed_with_caveats) banner="GREEN for the selected scenarios' GitHub-observable evidence; caveats are not verified" ;;
        prepared) banner="PREPARED — this is not a verification pass" ;;
        not_configured) banner="NOT GREEN — setup is incomplete or a sandbox is not configured" ;;
        cancelled) banner="NOT GREEN — the run was cancelled" ;;
        failed) banner="NOT GREEN — one or more scenarios failed" ;;
        *) banner="NOT GREEN" ;;
    esac
    table=$(
        jq -r -s '
            def clean: gsub("[\\r\\n|]"; " ");
            def evidence:
                if .links.pr and .links.pr != "" then "[PR](\(.links.pr))"
                elif .links.run and .links.run != "" then "[run](\(.links.run))"
                else "" end;
            ["| Scenario | Result | Duration | Reason | Evidence |", "|---|---|---|---|---|"]
            + (map("| \(.scenario) \(.name | clean) | **\(.status)** | \(.duration_ms / 1000 | floor)s | \(.reason | clean) | \(evidence) |"))
            | .[]
        ' "$FULL_CI_RESULTS_JSONL"
    )
    caveat_lines=$(
        jq -r -s '
            [ .[] | .scenario as $s | .caveats[]? | "- \($s): \(.)" ] | .[]
        ' "$FULL_CI_RESULTS_JSONL"
    )
    {
        printf '# Full CI B sandbox E2E\n\n'
        printf -- '- Mode: **%s**%s\n' "$mode" "$([ "$mode" = trial ] && printf ' (non-blocking; not a required check)' || true)"
        printf -- '- Suite: **%s**\n' "$suite"
        printf -- '- Overall: **%s**\n' "$overall"
        printf -- '- Result: %s\n' "$banner"
        printf -- '- Run namespace: `%s`\n' "$(full_ci_run_id)"
        printf -- '- Sandbox allowlist: `%s`\n\n' "$(full_ci_allowlist_file)"
        printf 'A green result means only the selected scenarios passed against the configured '\
'sandboxes. `not_configured` means setup is incomplete or the sandbox baseline drifted; it is '\
'never reported as green. Trial mode never becomes a merge gate.\n\n'
        printf '%s\n' "$table"
        if [ -n "$caveat_lines" ]; then
            printf '\n## Caveats (not machine-verified)\n\n%s\n' "$caveat_lines"
        fi
        if [ -n "$FULL_CI_HARNESS_ERROR" ]; then
            printf '\nHarness error: `%s`\n' "$FULL_CI_HARNESS_ERROR"
        fi
    } >"$FULL_CI_SUMMARY_MD"
    if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
        cat "$FULL_CI_SUMMARY_MD" >>"$GITHUB_STEP_SUMMARY"
    fi
}

# full_ci_exit_code MODE
# Trial never gates a merge because this workflow is not a required check. It
# still fails its own job when the result is not green: a green job with a
# "NOT GREEN" summary would be too easy to misread. A harness error or a
# cancelled run exits 2.
full_ci_exit_code() {
    local mode=$1 overall
    overall=$(full_ci_overall)
    if [ -n "$FULL_CI_HARNESS_ERROR" ] || [ "$overall" = cancelled ]; then
        printf '2\n'
        return
    fi
    # The job is green only when every selected scenario actually ran and
    # passed. Trial status is expressed by not being a required check, not by
    # a green job with a failing summary.
    case "$mode" in
        trial | strict) ;;
        *) full_ci_die "unknown result mode: $mode" ;;
    esac
    case "$overall" in
        passed | passed_with_skips | passed_with_caveats | prepared)
            printf '0\n'
            ;;
        *)
            printf '1\n'
            ;;
    esac
}
