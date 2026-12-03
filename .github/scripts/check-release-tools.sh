#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Check the release-only tool prerequisites before any expensive build step.
#
# Required: Python 3.11+ (release evidence), sha256sum, tar, and a gh CLI that
# supports `gh api --paginate --slurp`. The full build also needs Node with
# module.registerHooks for dashboard tests, and Node 22.12+ with compatible
# npm for the pinned Miniflare Worker smoke.
#
# If gh is missing or too old, PROVISION_GH=1 installs the pinned official
# release into a job-local directory (RUNNER_TEMP) and adds it to GITHUB_PATH.
# If the PATH Node/npm pair is unusable, provision a pinned Node distribution
# with its bundled npm the same way. The archive checksums are pinned here;
# nothing is installed into a shared writable HOME or on the runner host.
#
# Exit status: 0 ready; 1 missing/unsupported tool; 2 BLOCKED provisioning
# (unsupported platform or download/checksum failure).

set -euo pipefail

skip_node=0
if [[ ${1:-} == --skip-node ]]; then
    skip_node=1
fi

GH_VERSION=2.106.0
NODE_VERSION=24.23.0
gh_pinned_sha256() {
    case "$1" in
        amd64) printf '%s' a476449fa9625413c54a3734eded62e9e480e49f421ff08e7f3b3879c059a033 ;;
        arm64) printf '%s' 5e8a0c51e1a8345f36bd0b8bb88604b6a5388df16f3ab3e3b9b6d794fa223a67 ;;
        *) return 1 ;;
    esac
}

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

blocked() {
    printf 'BLOCKED: %s\n' "$*" >&2
    exit 2
}

gh_supports_slurp() {
    # Drain the help output so pipefail doesn't mistake gh's SIGPIPE for failure.
    command -v gh >/dev/null 2>&1 &&
        gh api --help 2>/dev/null | grep -- '--slurp' >/dev/null
}

node_npm_ok() {
    node -e '
        const [major, minor] = process.versions.node.split(".").map(Number);
        if (!(major > 22 || (major === 22 && minor >= 12)) ||
            typeof require("node:module").registerHooks !== "function") process.exit(1);
    ' >/dev/null 2>&1 || return 1
    local npm
    npm=$(command -v npm) || return 1
    # Run the same CLI with the same Node as the install. npm can warn about
    # unsupported Node on stderr while still exiting zero for --version.
    npm_version=$(node "$npm" --version 2>&1) || return 1
    [[ $npm_version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
}

provision_node() {
    local arch expected
    case "$(uname -s)/$(uname -m)" in
        Linux/x86_64)
            arch=x64
            expected=87245483164e626bcc267117435d5642609c53df37a26cc51d9545cc9956b49a ;;
        Linux/aarch64 | Linux/arm64)
            arch=arm64
            expected=bf65da170e4379961830989f2ae8e56cc537797ff836568da955ea66a267a7fd ;;
        *) blocked "no pinned Node/npm archive for $(uname -s)/$(uname -m)" ;;
    esac
    [[ -n ${RUNNER_TEMP:-} && -n ${GITHUB_PATH:-} ]] ||
        blocked "RUNNER_TEMP and GITHUB_PATH are required to provision Node/npm"
    printf 'No compatible Node/npm pair on PATH; provisioning Node %s with bundled npm.\n' "$NODE_VERSION"
    local root dist actual
    root=$(mktemp -d "$RUNNER_TEMP/release-node.XXXXXX") || blocked "could not create a job-local Node directory"
    dist="node-v$NODE_VERSION-linux-$arch"
    curl -fsSL --retry 3 --connect-timeout 10 --max-time 90 \
        --output "$root/$dist.tar.gz" "https://nodejs.org/dist/v$NODE_VERSION/$dist.tar.gz" ||
        blocked "could not download pinned Node $NODE_VERSION"
    actual=$(sha256sum "$root/$dist.tar.gz" | awk '{ print $1 }')
    [[ $actual == "$expected" ]] || blocked "pinned Node $NODE_VERSION checksum mismatch (got $actual)"
    tar -xzf "$root/$dist.tar.gz" -C "$root" || blocked "could not extract pinned Node $NODE_VERSION"
    local bin="$root/$dist/bin"
    [[ -x $bin/node && -x $bin/npm ]] || blocked "pinned Node distribution lacks node or npm"
    export PATH="$bin:$PATH"
    node_npm_ok || blocked "pinned Node $NODE_VERSION and bundled npm did not pass the compatibility check"
    printf '%s\n' "$bin" >>"$GITHUB_PATH"
}

provision_gh() {
    [[ ${PROVISION_GH:-0} == 1 ]] ||
        blocked "gh CLI with 'gh api --slurp' is missing; set PROVISION_GH=1 or provide it on PATH"
    local arch
    case "$(uname -m)" in
        x86_64) arch=amd64 ;;
        aarch64 | arm64) arch=arm64 ;;
        *) blocked "no pinned gh archive for $(uname -m)" ;;
    esac
    local root="$RUNNER_TEMP/release-gh-$GH_VERSION"
    local tarball="gh_${GH_VERSION}_linux_${arch}.tar.gz"
    local url="https://github.com/cli/cli/releases/download/v${GH_VERSION}/${tarball}"
    mkdir -p "$root"
    curl -fsSL --retry 3 --output "$root/$tarball" "$url" ||
        blocked "could not download pinned gh $GH_VERSION"
    local actual expected
    expected=$(gh_pinned_sha256 "$arch") || blocked "no pinned gh checksum for $arch"
    actual=$(sha256sum "$root/$tarball" | awk '{ print $1 }')
    [[ $actual == "$expected" ]] ||
        blocked "pinned gh $GH_VERSION checksum mismatch (got $actual)"
    tar -xzf "$root/$tarball" -C "$root"
    local bin="$root/gh_${GH_VERSION}_linux_${arch}/bin"
    [[ -x $bin/gh ]] || blocked "pinned gh archive did not contain bin/gh"
    printf '%s\n' "$bin" >>"$GITHUB_PATH"
    export PATH="$bin:$PATH"
}

python3 - <<'PY' || die "Python 3.11+ is required for release evidence"
import sys
raise SystemExit(0 if sys.version_info >= (3, 11) else 1)
PY
command -v sha256sum >/dev/null 2>&1 || die "sha256sum is required"
command -v tar >/dev/null 2>&1 || die "tar is required"

if ! gh_supports_slurp; then
    provision_gh
    gh_supports_slurp || die "provisioned gh does not support 'gh api --slurp'"
fi

node_info=
if [[ $skip_node == 0 ]]; then
    node_npm_ok || provision_node
    node_info=", node $(node --version), npm $npm_version"
fi

printf 'release tools ready: gh %s, python %s%s\n' \
    "$(gh --version | awk 'NR == 1 { print $3 }')" \
    "$(python3 -c 'import platform; print(platform.python_version())')" \
    "$node_info"
