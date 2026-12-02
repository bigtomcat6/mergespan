#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Sandbox fixture check. The scenario controls it with files committed on the
# pull request:
#   .sandbox-e2e/fail   present -> fail the check (S3)
#   .sandbox-e2e/sleep  integer seconds, capped at 300 (S4/S5 observation)
# The cap and the integer validation keep a fixture from making the workflow
# hang beyond its own timeout.

set -euo pipefail

sleep_seconds=0
if [ -f .sandbox-e2e/sleep ]; then
    sleep_seconds=$(tr -d '[:space:]' < .sandbox-e2e/sleep)
fi
case "$sleep_seconds" in
    '' | *[!0-9]*) sleep_seconds=0 ;;
esac
if [ "$sleep_seconds" -gt 300 ]; then
    sleep_seconds=300
fi
if [ "$sleep_seconds" -gt 0 ]; then
    printf 'sandbox fixture sleeping for %s seconds\n' "$sleep_seconds"
    sleep "$sleep_seconds"
fi

if [ -e .sandbox-e2e/fail ]; then
    printf 'sandbox fixture forced failure: .sandbox-e2e/fail exists\n' >&2
    exit 1
fi

printf 'sandbox fixture ok on %s\n' "${GITHUB_SHA:-local}"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    {
        printf '### sandbox fixture\n\n'
        printf -- '- SHA: `%s`\n' "${GITHUB_SHA:-local}"
        printf -- '- Ref: `%s`\n' "${GITHUB_REF:-local}"
        printf -- '- Runner: `%s`\n' "${RUNNER_NAME:-local}"
    } >>"$GITHUB_STEP_SUMMARY"
fi
