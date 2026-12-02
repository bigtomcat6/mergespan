#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Prepare the one-time S1 cold start *before* the App is installed.
#
# Run this against the coldstart sandbox while the App is not installed there
# yet. It creates one branch and one PR (unlabeled, unmerged), prints the PR
# number and SHAs as a base64 state, and stops. It never adds queue, never
# installs the App and never touches Cloudflare. The prepared PR body carries
# the run marker that register-coldstart.sh later proves before cleanup.
#
# The operator then installs the App on this one repository, and the E2E run
# with run ID equal to the printed value adds `queue` as the first business
# event. Reusing the run ID is deliberate: it keeps cleanup scoped to exactly
# the objects this preparation created.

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

full_ci_require_command jq
full_ci_require_command gh
[ -n "${GH_TOKEN:-}" ] || full_ci_die "GH_TOKEN is not set"

role=coldstart
repo=$(full_ci_repo_for_role "$role") || full_ci_die "coldstart sandbox is not in the allowlist"
FULL_CI_REPO=$repo
export FULL_CI_REPO

if ! baseline=$(full_ci_baseline_role "$role" --no-rules 2>"${TMPDIR:-/tmp}/s1-baseline.err"); then
    full_ci_die "coldstart baseline failed: $(tr '\n' ' ' <"${TMPDIR:-/tmp}/s1-baseline.err")"
fi
base_sha=$(printf '%s' "$baseline" | jq -r '.base_sha')

state_dir=${FULL_CI_STATE_DIR:-$(mktemp -d "${TMPDIR:-/tmp}/full-ci-b-s1.XXXXXX")}
export FULL_CI_STATE_DIR=$state_dir
mkdir -p "$state_dir"
: >"$state_dir/created-prs.tsv"
: >"$state_dir/created-prs.all.tsv"
: >"$state_dir/created-refs.tsv"

# Verify no coordinator state is observable for this repository: no mergespan
# check, no App comment on any open PR. Any read failure is fatal: a cold
# sandbox that cannot be proven is not prepared.
opens=$(full_ci_list_open_pulls) || full_ci_die "could not list open pull requests in $repo"
for number in $(printf '%s' "$opens" | jq -r '.[].number'); do
    comments=$(full_ci_list_comments "$number") || full_ci_die "could not read comments on PR #$number"
    if printf '%s' "$comments" | jq -e --arg app "${SANDBOX_E2E_APP_ID:-}" \
        '.[] | select(((.performed_via_github_app.id? // 0) | tostring) == $app)' >/dev/null 2>&1; then
        full_ci_die "PR #$number already has a sandbox App comment; $repo is not a cold sandbox"
    fi
done
checks=$(full_ci_list_check_runs "$base_sha") || full_ci_die "could not read checks on main in $repo"
if printf '%s' "$checks" | jq -e '[.check_runs[] | select(.name == "mergespan")] | length > 0' >/dev/null; then
    full_ci_die "main already has a mergespan check; $repo is not a cold sandbox"
fi
rc=0
refs=$(full_ci_list_refs_prefix 'mergespan/queue/' 2>/dev/null) || rc=$?
if [ "$rc" -ne 0 ]; then
    full_ci_die "could not prove $repo has no mergespan/queue refs (rc=$rc)"
fi
if [ "$(printf '%s' "$refs" | jq 'length')" -gt 0 ]; then
    full_ci_die "$repo already has mergespan/queue refs; it is not a cold sandbox"
fi

files=$(jq -cn '{
    "coldstart.txt": "prepared before App installation\n",
    "README-coldstart.md": "One-time S1 fixture. Do not add queue before the App is installed.\n",
    ".sandbox-e2e/sleep": "0\n"
}')
created=$(full_ci_create_pr_with_files s1 coldstart "$files" "cold start fixture")
number=$(printf '%s' "$created" | jq -r '.number')
head_sha=$(printf '%s' "$created" | jq -r '.head_sha')
url=$(printf '%s' "$created" | jq -r '.url')

jq -cn \
    --arg repo "$repo" \
    --argjson number "$number" \
    --arg head_sha "$head_sha" \
    --arg base_sha "$base_sha" \
    --arg branch "$(printf '%s' "$created" | jq -r '.branch')" \
    --arg url "$url" \
    --arg run_id "$(full_ci_run_id)" \
    '{repo: $repo, number: $number, head_sha: $head_sha, base_sha: $base_sha, branch: $branch, url: $url, run_id: $run_id}' \
    >"$state_dir/s1-prepared.json"

printf 'prepared %s#%s (%s)\n' "$repo" "$number" "$url"
printf 'run id: %s\n' "$(full_ci_run_id)"
printf 'state dir: %s\n' "$state_dir"
printf 'pass FULL_CI_STATE_DIR=%s to a local coldstart suite so cleanup is scoped to this run\n' "$state_dir"
printf 'workflow dispatch inputs: suite=coldstart run_id=%s coldstart_state=%s\n' \
    "$(full_ci_run_id)" "$(base64 <"$state_dir/s1-prepared.json" | tr -d '\n')"
printf 'next: install the sandbox App on only %s, then run the E2E with FULL_CI_B_RUN_ID=%s\n' \
    "$repo" "$(full_ci_run_id)"
