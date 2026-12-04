#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Sandbox fixture check. The scenario controls it with files committed on the
# pull request:
#   .sandbox-e2e/fail   present -> fail the check (S3/S8)
#   .sandbox-e2e/sleep  integer seconds, capped at 300 (S4/S5/S8 observation)
# A workflow may also pass the trusted FAIL=1 / SLEEP=N environment variables,
# for local fixture checks and future explicit dispatch. Candidate content
# cannot set the environment; a file can only add to it.
# The cap and the integer validation keep a fixture from making the workflow
# hang beyond its own timeout.

set -euo pipefail

sleep_seconds=${SLEEP:-0}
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

fail=0
case "${FAIL:-0}" in
    0) ;;
    1) fail=1 ;;
    *)
        printf 'sandbox fixture invalid trusted FAIL: expected 0 or 1\n' >&2
        exit 2
        ;;
esac
if [ -e .sandbox-e2e/fail ]; then
    fail=1
fi
if [ "$fail" -eq 1 ]; then
    if [ -e .sandbox-e2e/fail ]; then
        printf 'sandbox fixture forced failure: .sandbox-e2e/fail exists and FAIL=%s\n' "${FAIL:-0}" >&2
    else
        printf 'sandbox fixture forced failure: trusted FAIL=%s\n' "${FAIL:-0}" >&2
    fi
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
