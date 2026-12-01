#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Build the deployable Worker release package from worker-build output and the
# dashboard assets. This is a deployment artifact, not a source tree: it does
# not contain crates/, Cargo.toml/Cargo.lock, runtimes/, or the CI config.
#
# Inputs:
#   VERSION        Workspace version, already validated by check-release-tag.
#   OUT_DIR        Destination directory. Defaults to dist.
#   ROOT           Repository root. Defaults to the parent of .github/.
#   SOURCE_COMMIT  Optional full commit embedded in the package README.

set -euo pipefail

root=${ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)}
version=${VERSION:?VERSION is required}
out_dir=${OUT_DIR:-dist}
source_commit=${SOURCE_COMMIT:-unknown}

[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$ ]] || {
    printf 'error: invalid package version: %s\n' "$version" >&2
    exit 1
}

build_dir="$root/runtimes/cloudflare/build"
web_dir="$root/web"
wrangler_src="$root/runtimes/cloudflare/wrangler.toml"
for required in \
    "$build_dir/index.js" \
    "$build_dir/index_bg.wasm" \
    "$build_dir/package.json" \
    "$build_dir/worker/shim.mjs" \
    "$web_dir/index.html" \
    "$web_dir/app.css" \
    "$web_dir/js/main.js" \
    "$wrangler_src"; do
    [[ -f $required ]] || {
        printf 'error: missing Worker package input: %s\n' "$required" >&2
        exit 1
    }
done

tmp=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/mergespan-worker-package.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

stage="$tmp/mergespan-worker-$version"
mkdir -p "$stage/build/worker" "$stage/web"
cp "$build_dir/index.js" "$stage/build/index.js"
cp "$build_dir/index_bg.wasm" "$stage/build/index_bg.wasm"
cp "$build_dir/package.json" "$stage/build/package.json"
cp "$build_dir/worker/shim.mjs" "$stage/build/worker/shim.mjs"

# Copy the dashboard exactly as Workers Static Assets expects it.
cp -R "$web_dir/." "$stage/web/"

# The checked-in wrangler.toml runs worker-build in [build]. A deployment
# artifact must not try to compile, so remove that table and point assets at
# the package-local web/ directory.
awk '
    /^\[build\][[:space:]]*$/ { skip = 1; next }
    /^\[/ { skip = 0 }
    skip { next }
    { print }
' "$wrangler_src" |
    sed 's|directory = "\.\./\.\./web"|directory = "web"|' >"$stage/wrangler.toml"

grep -Eq '^main = "build/worker/shim.mjs"[[:space:]]*$' "$stage/wrangler.toml" || {
    printf 'error: generated Worker config has the wrong entry point\n' >&2
    exit 1
}
grep -Eq '^directory = "web"[[:space:]]*$' "$stage/wrangler.toml" || {
    printf 'error: generated Worker config has the wrong assets directory\n' >&2
    exit 1
}
if grep -Eq '^\[build\][[:space:]]*$|^[[:space:]]*command[[:space:]]*=' "$stage/wrangler.toml"; then
    printf 'error: generated Worker config still runs a source build\n' >&2
    exit 1
fi

cat >"$stage/README.md" <<EOF
# MergeSpan Worker package v$version

Source commit: \`$source_commit\`

This directory is a **built deployment artifact**, not the MergeSpan source
tree. It contains:

- \`build/index.js\` — esbuild-bundled JS glue.
- \`build/index_bg.wasm\` — compiled Cloudflare Worker.
- \`build/package.json\` — module metadata for the build output.
- \`build/worker/shim.mjs\` — Worker entry point.
- \`web/\` — dashboard static assets (HTML, CSS, JS, mock fixtures, favicon).
- \`wrangler.toml\` — copy of \`runtimes/cloudflare/wrangler.toml\` with the
  \`[build]\` table removed and \`[assets] directory\` set to \`web\`.

It intentionally has no \`Cargo.toml\`, \`Cargo.lock\`, \`crates/\`, \`runtimes/\`
or CI files. Do not treat it as a source checkout.

Deploy from an extracted copy with the pinned Wrangler CLI:

\`\`\`sh
wrangler deploy
\`\`\`

The target Worker name and bindings come from the included \`wrangler.toml\`;
\`--tag\`/\`--message\` are version metadata only. Configure the Worker's vars and
secrets first as described in the repository deployment documentation.
EOF

mkdir -p "$out_dir"
tarball="$out_dir/mergespan-worker-$version.tar.gz"
rm -f "$tarball"
tar -C "$tmp" -czf "$tarball" "mergespan-worker-$version"
printf '%s\n' "$tarball"
