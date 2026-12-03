#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Exercise check-release-tools.sh with fake tools on PATH. No download is
# performed here; the pinned provisioning branch is covered only by its
# platform/checksum guards, not by a live GitHub download.

set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
checker="$script_dir/check-release-tools.sh"
tmp=$(mktemp -d "${RUNNER_TMP_DIR:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}}/mergespan-release-tools.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

pass() {
    printf 'ok: %s\n' "$*"
}

system_path="$tmp/system"
mkdir -p "$system_path"
for tool in bash awk grep mktemp; do
    ln -s "$(command -v "$tool")" "$system_path/$tool"
done
export RUNNER_TEMP="$tmp" GITHUB_PATH="$tmp/github-path"
fake_dir="$tmp/bin"
mkdir -p "$fake_dir"
real_python=$(python3 -c 'import sys; print(sys.executable)')
real_sha=$(command -v sha256sum)
real_tar=$(command -v tar)

make_path() {
    local include_gh=$1 gh_slurp=$2 node_ok=$3 npm_case=$4
    rm -rf "$fake_dir"
    mkdir -p "$fake_dir"
    ln -s "$real_python" "$fake_dir/python3"
    ln -s "$real_sha" "$fake_dir/sha256sum"
    ln -s "$real_tar" "$fake_dir/tar"
    cat >"$fake_dir/uname" <<'EOF'
#!/usr/bin/env bash
case $1 in -s) echo Linux ;; -m) echo x86_64 ;; esac
EOF
    printf '#!/usr/bin/env bash\nexit 1\n' >"$fake_dir/curl"
    chmod +x "$fake_dir/"{uname,curl}
    if [[ $include_gh == 1 ]]; then
        cat >"$fake_dir/gh" <<EOF
#!/usr/bin/env bash
if [[ \$1 == api && \$2 == --help ]]; then
  echo '--paginate'
  if [[ $gh_slurp != 0 ]]; then echo '--slurp'; fi
  if [[ $gh_slurp == long ]]; then printf '%131072s\\n' 'other help'; fi
  exit 0
fi
if [[ \$1 == --version ]]; then echo 'gh version 2.106.0 (test)'; exit 0; fi
exit 1
EOF
        chmod +x "$fake_dir/gh"
    fi
    cat >"$fake_dir/node" <<EOF
#!/usr/bin/env bash
if [[ \$1 == -e ]]; then
  exit $([[ $node_ok == 1 ]] && echo 0 || echo 1)
fi
if [[ \$1 == */npm ]]; then
  CHECKED_NODE=1 exec "\$@"
fi
echo v24.23.0
EOF
    chmod +x "$fake_dir/node"
    if [[ $npm_case != missing ]]; then
        cat >"$fake_dir/npm" <<EOF
#!/usr/bin/env bash
case $npm_case in
  broken) exit 1 ;;
  unsupported) echo 'npm does not support this Node.js version' >&2 ;;
  working) [[ \${CHECKED_NODE:-} == 1 ]] || exit 1 ;;
esac
echo 10.0.0
EOF
        chmod +x "$fake_dir/npm"
    fi
}

last_output=
expect_pass() {
    local name=$1
    shift
    if ! last_output=$(PATH="$fake_dir:$system_path" PROVISION_GH=0 "$@" 2>&1); then
        fail "$name: command failed: $last_output"
    fi
    pass "$name"
}

expect_blocked() {
    local name=$1 pattern=$2
    shift 2
    local status=0
    last_output=$(PATH="$fake_dir:$system_path" PROVISION_GH=0 "$@" 2>&1) || status=$?
    if [[ $status -ne 2 ]]; then
        fail "$name: expected exit 2 (BLOCKED), got $status: $last_output"
    fi
    grep -q '^BLOCKED: ' <<<"$last_output" ||
        fail "$name: expected a BLOCKED line, got: $last_output"
    grep -Eq "$pattern" <<<"$last_output" ||
        fail "$name: expected BLOCKED matching $pattern, got: $last_output"
    pass "$name"
}

make_path 1 1 1 broken
expect_blocked "npm that cannot run triggers pinned pair provisioning" 'could not download pinned Node' bash "$checker"

make_path 1 1 1 unsupported
expect_blocked "npm warning despite exit zero triggers pinned pair provisioning" 'could not download pinned Node' bash "$checker"

make_path 1 1 1 working
expect_pass "compatible npm is tested using the selected Node" bash "$checker"
[[ $last_output == *'npm 10.0.0'* ]] || fail "selected npm version was not reported: $last_output"

make_path 1 1 0 working
expect_blocked "older Node triggers pinned pair provisioning" 'could not download pinned Node' bash "$checker"

make_path 1 1 1 missing
expect_blocked "Node without npm triggers pinned pair provisioning" 'could not download pinned Node' bash "$checker"

make_path 1 1 0 missing
expect_pass "the verify-only tool check does not need Node or npm" bash "$checker" --skip-node

make_path 1 long 0 missing
expect_pass "gh with long help output and --slurp is accepted" bash "$checker" --skip-node

make_path 1 0 1 working
expect_blocked "gh without --slurp is BLOCKED before a durable check" 'gh CLI' bash "$checker"

make_path 0 1 1 working
expect_blocked "missing gh is BLOCKED before a durable check" 'gh CLI' bash "$checker"

printf 'all check-release-tools tests passed\n'
