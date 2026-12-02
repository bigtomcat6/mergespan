#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# The sandbox baseline gate.
#
# This script only reads GitHub. It verifies that the selected repository is a
# dedicated Full CI B sandbox (marker, fixture workflow, configuration mode and
# rulesets) and prints a JSON snapshot. It never edits a ruleset, never resets
# main, never creates or deletes a ref, and never reads a secret.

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

role=${1:-}
case "$role" in
    primary | coldstart | infer | noinfer) ;;
    *)
        printf 'usage: %s <primary|coldstart|infer|noinfer>\n' "$0" >&2
        exit 2
        ;;
esac

full_ci_require_command jq
full_ci_require_command gh
[ -n "${GH_TOKEN:-}" ] || full_ci_die "GH_TOKEN is not set"

out=${FULL_CI_BASELINE_OUT:-}
if ! baseline=$(full_ci_baseline_role "$role"); then
    printf 'baseline: not configured for role %s\n' "$role" >&2
    exit 3
fi
if [ -n "$out" ]; then
    printf '%s\n' "$baseline" >"$out"
fi
printf '%s\n' "$baseline"
