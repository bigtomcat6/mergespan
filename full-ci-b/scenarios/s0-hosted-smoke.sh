#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Scenario S0 — public sandbox hosted-runner smoke.
#
# Dispatches the credential-free `hosted-runner-smoke.yml` on the primary
# sandbox's main branch and requires the job to succeed on a runner named
# `GitHub Actions ...`. This checks the account/hosted-runner availability that
# the rest of the suite assumes; it does not involve MergeSpan.
#
# No repository setting, workflow file or branch is changed.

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
# shellcheck source=../lib/result.sh
source "$root/lib/result.sh"
# shellcheck source=../lib/suite.sh
source "$root/lib/suite.sh"

full_ci_scenario_title() { printf 'S0 托管 runner smoke'; }
full_ci_scenario_expectation() {
    printf 'The public sandbox can run a credential-free job on a GitHub-hosted runner.'
}

full_ci_scenario_init S0
FULL_CI_SCENARIO_EVIDENCE='{}'
trap full_ci_scenario_on_exit EXIT

full_ci_scenario_suite smoke nightly
full_ci_scenario_use_role primary || exit 0

before=$(full_ci_api GET "$(full_ci_repo_api '/actions/workflows/hosted-runner-smoke.yml/runs?branch=main&event=workflow_dispatch&per_page=20')")
before_max=$(printf '%s' "$before" | jq -r '[.workflow_runs[].id] | max // 0')
full_ci_api POST "$(full_ci_repo_api '/actions/workflows/hosted-runner-smoke.yml/dispatches')" '{"ref":"main"}' >/dev/null

run=
deadline=$(full_ci_deadline_after 180)
while [ "$(date -u '+%s')" -lt "$deadline" ]; do
    runs=$(full_ci_api GET "$(full_ci_repo_api '/actions/workflows/hosted-runner-smoke.yml/runs?branch=main&event=workflow_dispatch&per_page=20')")
    run=$(printf '%s' "$runs" | jq -c --argjson max "$before_max" \
        '[.workflow_runs[] | select(.id > $max)] | sort_by(.id) | first // empty')
    [ -n "$run" ] && break
    full_ci_sleep
done
if [ -z "$run" ]; then
    full_ci_scenario_timed_out "the smoke workflow did not start" "$FULL_CI_SCENARIO_EVIDENCE" '{}'
    exit 0
fi
run_id=$(printf '%s' "$run" | jq -r '.id')
url=$(printf '%s' "$run" | jq -r '.html_url')
FULL_CI_SCENARIO_EVIDENCE=$(jq -cn --argjson id "$run_id" --arg url "$url" '{run_id: $id, run_url: $url}')

deadline=$(full_ci_deadline_after 300)
status=
while [ "$(date -u '+%s')" -lt "$deadline" ]; do
    current=$(full_ci_get_workflow_run "$run_id")
    status=$(printf '%s' "$current" | jq -r '.status')
    [ "$status" = completed ] && break
    full_ci_sleep
done
current=$(full_ci_get_workflow_run "$run_id")
conclusion=$(printf '%s' "$current" | jq -r '.conclusion // ""')
if [ "$status" != completed ]; then
    full_ci_scenario_timed_out "the smoke run did not complete" "$FULL_CI_SCENARIO_EVIDENCE" "{\"run\":\"$url\"}"
    exit 0
fi
if [ "$conclusion" != success ]; then
    full_ci_scenario_fail "the smoke run concluded '$conclusion'" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg c "$conclusion" '. + {conclusion: $c}')" \
        "{\"run\":\"$url\"}"
    exit 0
fi
jobs=$(full_ci_list_run_jobs "$run_id")
if ! full_ci_runner_name_is_hosted "$jobs"; then
    full_ci_scenario_fail "the smoke job did not run on a GitHub-hosted runner" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --argjson jobs "$jobs" '. + {jobs: [ $jobs.jobs[] | {name, runner_name} ]}')" \
        "{\"run\":\"$url\"}"
    exit 0
fi
runner=$(printf '%s' "$jobs" | jq -r '[.jobs[].runner_name | select(startswith("GitHub Actions"))][0]')
trap - EXIT
full_ci_scenario_pass "hosted runner smoke succeeded on $runner" \
    "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg runner "$runner" '. + {runner_name: $runner, conclusion: "success"}')" \
    "{\"run\":\"$url\"}"
