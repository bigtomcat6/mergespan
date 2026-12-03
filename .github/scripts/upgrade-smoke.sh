#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Release-upgrade harness. Keep the two kinds of evidence separate:
#
#   native-checkpoint  Same binary + same data directory restart smoke. It
#                      proves a durable receipt, persisted queue work, restart
#                      recovery and exact-delivery deduplication. It does NOT
#                      prove merge-queue invariants I1-I4.
#
#   historical         Frozen v1 state fixtures are read by the current engine
#                      and through a real native SQLite checkpoint. This is a
#                      storage-format compatibility check, not a restart smoke.
#
#   worker             Load an extracted release package in local
#                      Miniflare/workerd with persistent Durable Object SQLite
#                      storage, a signed synthetic webhook, a local-only
#                      outbound adapter, restart/dedupe and merge-effect
#                      deduplication. I3/I4 remain BLOCKED in that harness.
#
#   MINIFLARE_MODULE can point at an installed Miniflare package.
#   WORKER_TARBALL points at dist/mergespan-worker-X.Y.Z.tar.gz;
#   WORKER_PACKAGE_DIR points at an already extracted package.
#
# Usage:
#   NATIVE_BIN=/path/to/mergespan .github/scripts/upgrade-smoke.sh native-checkpoint
#   NATIVE_BIN=old/mergespan NEXT_BIN=new/mergespan .github/scripts/upgrade-smoke.sh native-checkpoint
#   .github/scripts/upgrade-smoke.sh historical
#   .github/scripts/upgrade-smoke.sh worker
#   .github/scripts/upgrade-smoke.sh all
#
# NEXT_BIN is the binary that reopens the checkpoint after restart. Setting it
# to a previous release's binary and NATIVE_BIN to the new one is the
# upgrade-direction variant; running both binaries from all releases is the
# compatibility matrix.
#
# Exit status: 0 for all requested runnable checks passing; 1 for a failed
# check; 2 when a requested check is blocked by missing local tooling/evidence.

set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
root=$(cd "$script_dir/../.." && pwd)

die() {
    printf 'error: %s\n' "$*" >&2
    exit 2
}

run_native_checkpoint() {
    [[ -n ${NATIVE_BIN:-} ]] ||
        die "native-checkpoint needs NATIVE_BIN; build with cargo build --locked -p mergespan-runtime-native"
    if [[ -n ${NEXT_BIN:-} ]]; then
        bash "$script_dir/checkpoint-smoke.sh" --binary "$NATIVE_BIN" --next-binary "$NEXT_BIN"
    else
        bash "$script_dir/checkpoint-smoke.sh" --binary "$NATIVE_BIN"
    fi
}

run_historical() {
    (
        cd "$root"
        cargo test --locked -p mergespan-engine --lib upgrade
        cargo test --locked -p mergespan-runtime-native --test runtime historical_v1_checkpoint
    )
}

run_worker() {
    local args=()
    if [[ -n ${WORKER_TARBALL:-} ]]; then
        args+=(--tarball "$WORKER_TARBALL")
    elif [[ -n ${WORKER_PACKAGE_DIR:-} ]]; then
        args+=(--package-dir "$WORKER_PACKAGE_DIR")
    else
        printf 'BLOCKED: worker needs WORKER_TARBALL (dist/mergespan-worker-X.Y.Z.tar.gz) or WORKER_PACKAGE_DIR.\n' >&2
        printf 'Build one with: cd runtimes/cloudflare && worker-build --release && cd ../.. && VERSION=x.y.z bash .github/scripts/package-worker.sh\n' >&2
        return 2
    fi
    command -v node >/dev/null 2>&1 || {
        printf 'BLOCKED: worker needs Node.js for the Miniflare harness.\n' >&2
        return 2
    }
    node "$script_dir/worker-checkpoint-smoke.mjs" "${args[@]}"
}

case=${1:-all}
case "$case" in
    native-checkpoint)
        run_native_checkpoint
        ;;
    historical)
        run_historical
        ;;
    worker)
        run_worker
        ;;
    all)
        run_native_checkpoint
        run_historical
        run_worker || exit 2
        ;;
    -h | --help)
        sed -n '1,28p' "$0"
        ;;
    *)
        printf 'error: unknown case: %s (expected native-checkpoint, historical, worker, all)\n' "$case" >&2
        exit 2
        ;;
esac
