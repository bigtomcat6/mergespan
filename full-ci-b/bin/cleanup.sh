#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Best-effort cleanup for a cancelled workflow. run-suite.sh already cleans up
# on normal exits; this entry point is safe to call again because the recorded
# files are emptied after processing. It never touches MergeSpan candidate
# refs, main, or another run's objects.

set -euo pipefail
root=${FULL_CI_B_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}
# shellcheck source=../lib/common.sh
source "$root/lib/common.sh"
# shellcheck source=../lib/api.sh
source "$root/lib/api.sh"
# shellcheck source=../lib/github.sh
source "$root/lib/github.sh"
# shellcheck source=../lib/cleanup.sh
source "$root/lib/cleanup.sh"

[ -n "${GH_TOKEN:-}" ] || exit 0
[ -n "${FULL_CI_STATE_DIR:-}" ] || exit 0
[ -d "$FULL_CI_STATE_DIR" ] || exit 0
# Report unverifiable objects but do not turn cleanup into a second failure;
# the suite summary and artifact remain the authoritative result. Nothing is
# deleted without a proven identity.
full_ci_cleanup_run || true
