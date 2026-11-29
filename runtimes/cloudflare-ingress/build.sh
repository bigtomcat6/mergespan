#!/bin/sh
# Build the ingress-only artifact from the existing Cloudflare runtime crate.
#
# worker-build resolves `--out-dir` relative to the crate it builds, so this
# keeps the split artifact under runtimes/cloudflare-ingress/build instead of
# overwriting the default Worker's runtimes/cloudflare/build.
set -eu
here=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
cd "$here/../cloudflare"
exec worker-build --release -d "$here/build" --features ingress-only