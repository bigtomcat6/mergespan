#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Verify a prepared S1 cold-start object, then register it for cleanup.
#
# This runs only for suite=coldstart, after the credential preflight, and
# before the scenario can add the first `queue` label. It proves that the
# decoded state names exactly the allowlist `coldstart` repository, this
# workflow run's run id, and an open PR whose head repository/ref/SHA and body
# marker match the state, and that the prepared branch still points at the
# prepared SHA. If any identity cannot be proven, nothing is registered, the
# step fails, and the scenario does not run against an object this run cannot
# clean up.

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
# shellcheck source=../lib/scenario.sh
source "$root/lib/scenario.sh"

full_ci_require_command jq
command -v gh >/dev/null 2>&1 || full_ci_die "gh is not installed"
[ -n "${GH_TOKEN:-}" ] || full_ci_die "GH_TOKEN is not set"
[ -n "${FULL_CI_STATE_DIR:-}" ] || full_ci_die "FULL_CI_STATE_DIR is not set (the workflow must export it)"
[ -n "${COLDSTART_STATE:-}" ] || full_ci_die "coldstart_state is empty; pass the base64 printed by prepare-coldstart.sh"

repo=$(full_ci_repo_for_role coldstart) || full_ci_die "coldstart role is not in the sandbox allowlist"
FULL_CI_REPO=$repo
export FULL_CI_REPO

state_file="$FULL_CI_STATE_DIR/s1-prepared.json"
printf '%s' "$COLDSTART_STATE" | base64 --decode >"$state_file"

if ! reason=$(full_ci_register_prepared_coldstart "$state_file" 2>&1); then
    printf 'cold-start registration refused: %s\n' "$reason" >&2
    exit 1
fi
printf 'registered prepared %s#%s (%s) for cleanup\n' \
    "$repo" "$(jq -r '.number' "$state_file")" "$(jq -r '.branch' "$state_file")"
