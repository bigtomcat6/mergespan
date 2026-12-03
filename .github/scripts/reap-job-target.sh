#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Reclaim disposable intermediates from the generated job-local release target.
#
# The uncached release build keeps its tool and build output inside
# "$RUNNER_TEMP/release-tools-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT". Each phase
# only needs the target subdirectories named here until its consumer has
# finished: the staged native binaries are copied to dist/, the Worker build
# consumes its own target output into runtimes/cloudflare/build, and packaging
# never re-enters Cargo. Reaping those directories keeps the next phase from
# inheriting every earlier phase's peak.
#
# This is not a general cleanup tool. It accepts only the allowlisted relative
# paths below, and does nothing unless CARGO_TARGET_DIR is exactly the
# generated release target. Standard CI (cache: true) therefore keeps its
# workspace target and caches unchanged.

set -euo pipefail

job_root=
if [[ -n ${RUNNER_TEMP:-} && -n ${GITHUB_RUN_ID:-} && -n ${GITHUB_RUN_ATTEMPT:-} ]]; then
    job_root="$RUNNER_TEMP/release-tools-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT"
fi
if [[ -z $job_root || ${CARGO_TARGET_DIR:-} != "$job_root/target" ]]; then
    printf 'reap: keeping target: CARGO_TARGET_DIR is not the generated release target\n'
    exit 0
fi
if [[ ! -d $job_root || -L $job_root ]]; then
    printf 'reap: keeping target: %s is not a real generated directory\n' "$job_root"
    exit 0
fi
if (( $# == 0 )); then
    printf 'usage: %s <relative-path>...\n' "${0##*/}" >&2
    exit 1
fi

for rel in "$@"; do
    case $rel in
        target/debug | \
            target/release | \
            target/wasm32-unknown-unknown | \
            target/x86_64-unknown-linux-musl | \
            target/aarch64-unknown-linux-musl | \
            worker-build-install-target | \
            worker-target | \
            worker-cache) ;;
        *)
            printf 'error: refusing to remove non-disposable path: %s\n' "$rel" >&2
            exit 1
            ;;
    esac

    top=${rel%%/*}
    top_path="$job_root/$top"
    if [[ -L $top_path ]]; then
        printf 'reap: keeping %s: %s is a symlink\n' "$rel" "$top"
        continue
    fi

    candidate="$job_root/$rel"
    if [[ -L $candidate ]]; then
        rm -f -- "$candidate"
        printf 'reaped link: %s\n' "$rel"
    elif [[ -e $candidate ]]; then
        rm -rf -- "$candidate"
        printf 'reaped: %s\n' "$rel"
    fi
done
