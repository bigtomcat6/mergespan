#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Regression test for site/build.sh output ownership. Runs against an isolated
# fixture so the repository's dist/ artifacts are never touched: dist/ must
# survive even with an mdBook destination override, unowned and symlinked
# _site/ must be refused, and an owned rebuild must remove stale output.
# A standalone mdBook build must leave _site/ alone.

set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "${HERE}/../.." && pwd)"
MDBOOK_BIN="${MDBOOK:-mdbook}"
PYTHON_BIN="${PYTHON:-python3}"

fail() {
  printf 'site build test: FAIL: %s\n' "$*" >&2
  exit 1
}

MDBOOK_BIN="$(command -v "${MDBOOK_BIN}")" || fail "mdbook is required; set MDBOOK=/path/to/mdbook"
PYTHON_BIN="$(command -v "${PYTHON_BIN}")" || fail "python3 is required"
unset MDBOOK_BUILD__BUILD_DIR

TMP="$(mktemp -d "${TMPDIR:-/tmp}/mergespan-site-build.XXXXXX")"
trap 'rm -rf -- "${TMP}"' EXIT
FIXTURE="${TMP}/fixture"
mkdir -p "${FIXTURE}/site"

cp "${ROOT}/book.toml" "${FIXTURE}/book.toml"
cp -R "${ROOT}/docs" "${FIXTURE}/docs"
cp "${ROOT}/site/build.sh" "${FIXTURE}/site/build.sh"
cp "${ROOT}/site/check_links.py" "${FIXTURE}/site/check_links.py"
cp -R "${ROOT}/site/landing" "${FIXTURE}/site/landing"
cp -R "${ROOT}/site/assets" "${FIXTURE}/site/assets"
cp -R "${ROOT}/site/theme" "${FIXTURE}/site/theme"
cp -R "${ROOT}/site/tests" "${FIXTURE}/site/tests"

mkdir -p "${FIXTURE}/dist"
printf 'native release artifact\n' >"${FIXTURE}/dist/mergespan-linux-amd64"

build() {
  (
    cd "${FIXTURE}"
    MDBOOK="${MDBOOK_BIN}" PYTHON="${PYTHON_BIN}" bash ./site/build.sh
  )
}

run_build() {
  build >"$1" 2>&1
}

assert_dist() {
  [[ -f "${FIXTURE}/dist/mergespan-linux-amd64" ]] ||
    fail "dist/mergespan-linux-amd64 disappeared"
  [[ "$(<"${FIXTURE}/dist/mergespan-linux-amd64")" == "native release artifact" ]] ||
    fail "dist/mergespan-linux-amd64 changed"
}

if ! run_build "${TMP}/build-first.log"; then
  cat "${TMP}/build-first.log" >&2
  fail "first build failed"
fi
[[ -f "${FIXTURE}/_site/index.html" ]] || fail "landing page missing from _site"
[[ -f "${FIXTURE}/_site/docs/index.html" ]] || fail "docs missing from _site/docs"
[[ -f "${FIXTURE}/_site/.mergespan-site-output" ]] || fail "ownership marker missing"
assert_dist

printf 'stale\n' >"${FIXTURE}/_site/stale.html"
printf 'stale\n' >"${FIXTURE}/_site/docs/stale.html"
if ! MDBOOK_BUILD__BUILD_DIR=dist run_build "${TMP}/build-second.log"; then
  cat "${TMP}/build-second.log" >&2
  assert_dist
  fail "repeated build failed with MDBOOK_BUILD__BUILD_DIR=dist"
fi
[[ -f "${FIXTURE}/_site/docs/index.html" ]] || fail "docs missing from _site/docs after rebuild"
[[ ! -e "${FIXTURE}/_site/stale.html" ]] || fail "stale page survived repeated build"
[[ ! -e "${FIXTURE}/_site/docs/stale.html" ]] || fail "stale docs page survived repeated build"
assert_dist

rm -rf -- "${FIXTURE}/_site"
mkdir -p "${FIXTURE}/_site/docs"
keep="${FIXTURE}/_site/docs/keep.txt"
printf 'unrelated\n' >"${keep}"
if run_build "${TMP}/build-unowned.log"; then
  fail "build replaced a non-owned _site without an ownership marker"
fi
[[ -f "${keep}" ]] || fail "non-owned _site contents were deleted"
grep -F -q "without .mergespan-site-output" "${TMP}/build-unowned.log" ||
  fail "non-owned _site rejection did not name the ownership marker"
assert_dist

if ! (cd "${FIXTURE}" && "${MDBOOK_BIN}" build) >"${TMP}/build-standalone.log" 2>&1; then
  cat "${TMP}/build-standalone.log" >&2
  fail "standalone mdBook build failed"
fi
[[ -f "${keep}" && "$(<"${keep}")" == "unrelated" ]] ||
  fail "standalone mdBook build changed non-owned _site/docs contents"
[[ -f "${FIXTURE}/book/index.html" ]] || fail "standalone docs missing from book/"

rm -rf -- "${FIXTURE}/_site"
mkdir -p "${TMP}/symlink-target"
printf 'unrelated\n' >"${TMP}/symlink-target/keep.txt"
ln -s "${TMP}/symlink-target" "${FIXTURE}/_site"
if run_build "${TMP}/build-symlink.log"; then
  fail "build followed a symlinked _site"
fi
[[ -L "${FIXTURE}/_site" ]] || fail "symlinked _site was removed"
[[ -f "${TMP}/symlink-target/keep.txt" ]] || fail "symlink target contents were deleted"
grep -F -q "symlinked _site" "${TMP}/build-symlink.log" ||
  fail "symlinked _site rejection was not reported"
assert_dist

printf 'site build test: ok (stale output removed; dist preserved with destination override; standalone book/ isolated; non-owned and symlinked _site rejected)\n'
