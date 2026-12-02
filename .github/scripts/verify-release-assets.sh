#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Verify the six release assets: two static linux binaries, one Worker package,
# and one SHA-256 file per artifact. Run on Linux (the release workflow's
# runner) with readelf, sha256sum, GNU tar, and Python 3.11+ (tomllib).

set -euo pipefail

version=${VERSION:?VERSION is required}
dist=${DIST_DIR:-dist}

[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$ ]] || {
    printf 'error: invalid version: %s\n' "$version" >&2
    exit 1
}
[[ -d $dist ]] || {
    printf 'error: asset directory not found: %s\n' "$dist" >&2
    exit 1
}

worker="mergespan-worker-$version.tar.gz"
expected=(
    "mergespan-linux-amd64"
    "mergespan-linux-amd64.sha256"
    "mergespan-linux-arm64"
    "mergespan-linux-arm64.sha256"
    "$worker"
    "$worker.sha256"
)

actual=()
while IFS= read -r name; do
    actual+=("$name")
done < <(
    cd "$dist" && find . -maxdepth 1 -type f -exec basename {} \; | LC_ALL=C sort
)
[[ ${#actual[@]} -eq ${#expected[@]} ]] || {
    printf 'error: expected %d release assets, found %d: %s\n' \
        "${#expected[@]}" "${#actual[@]}" "${actual[*]}" >&2
    exit 1
}
expected_sorted=$(printf '%s\n' "${expected[@]}" | LC_ALL=C sort)
actual_sorted=$(printf '%s\n' "${actual[@]}")
[[ $actual_sorted == "$expected_sorted" ]] || {
    printf 'error: release asset set mismatch\nexpected:\n%s\nactual:\n%s\n' \
        "$expected_sorted" "$actual_sorted" >&2
    exit 1
}

for file in "${expected[@]}"; do
    [[ -s $dist/$file ]] || {
        printf 'error: empty release asset: %s\n' "$file" >&2
        exit 1
    }
done

# Every checksum file must cover exactly one artifact and pass.
for file in "${expected[@]}"; do
    [[ $file == *.sha256 ]] && continue
    checksum="$dist/$file.sha256"
    expected_hash=$(awk 'NR == 1 { print $1 }' "$checksum")
    [[ $expected_hash =~ ^[0-9a-f]{64}$ ]] || {
        printf 'error: malformed checksum file: %s\n' "$checksum" >&2
        exit 1
    }
    named=$(awk 'NR == 1 { print $2 }' "$checksum")
    [[ $named == "$file" ]] || {
        printf 'error: %s names %s, expected %s\n' "$checksum" "$named" "$file" >&2
        exit 1
    }
    (cd "$dist" && sha256sum -c --strict "$file.sha256" >/dev/null) || {
        printf 'error: checksum mismatch: %s\n' "$file" >&2
        exit 1
    }
done

# Both binaries are fully static ELF64 files, matching CI's build assertions.
for binary in mergespan-linux-amd64 mergespan-linux-arm64; do
    elf_header=$(readelf -h "$dist/$binary")
    case "$elf_header" in
        *"Class:"*"ELF64"*) ;;
        *)
            printf 'error: %s is not ELF64\n' "$binary" >&2
            exit 1
            ;;
    esac
    program_headers=$(readelf -l "$dist/$binary")
    case "$program_headers" in
        *INTERP*)
            printf 'error: %s contains PT_INTERP\n' "$binary" >&2
            exit 1
            ;;
    esac
    dynamic_section=$(readelf -d "$dist/$binary")
    case "$dynamic_section" in
        *NEEDED*)
            printf 'error: %s contains DT_NEEDED\n' "$binary" >&2
            exit 1
            ;;
    esac
done

# Inspect the Worker package before it can be published.
tmp=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/mergespan-release-verify.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
tar -tzf "$dist/$worker" >"$tmp/list"
prefix="mergespan-worker-$version/"
for required in \
    "build/index.js" \
    "build/index_bg.wasm" \
    "build/package.json" \
    "build/worker/shim.mjs" \
    "web/index.html" \
    "web/app.css" \
    "web/js/main.js" \
    "wrangler.toml" \
    "README.md"; do
    grep -Fxq "$prefix$required" "$tmp/list" || {
        printf 'error: Worker package is missing %s\n' "$required" >&2
        exit 1
    }
done
if grep -Eq '(^|/)(crates|runtimes|\.github|deploy)/|(^|/)(Cargo\.toml|Cargo\.lock)$' "$tmp/list"; then
    printf 'error: Worker package unexpectedly contains source-tree files\n' >&2
    exit 1
fi

tar -C "$tmp" -xzf "$dist/$worker"
package="$tmp/mergespan-worker-$version"
grep -Eq '"type"[[:space:]]*:[[:space:]]*"module"' "$package/build/package.json"
grep -Eq '^main = "build/worker/shim.mjs"[[:space:]]*$' "$package/wrangler.toml"
grep -Eq '^directory = "web"[[:space:]]*$' "$package/wrangler.toml"
if grep -Eq '^\[build\][[:space:]]*$|^[[:space:]]*command[[:space:]]*=' "$package/wrangler.toml"; then
    printf 'error: packaged Wrangler config still runs worker-build\n' >&2
    exit 1
fi
# The release package must keep the full named-environment configuration so
# `wrangler deploy -e production` from an extracted copy targets the separate
# production Worker, its own Durable Object namespace, and its schema. Parse
# TOML so the default binding or migration cannot mask a broken production one.
python3 - "$package/wrangler.toml" <<'PY'
import sys

if sys.version_info < (3, 11):
    sys.exit("error: Python 3.11+ (tomllib) is required to verify the Worker package")

import tomllib

try:
    with open(sys.argv[1], "rb") as config_file:
        config = tomllib.load(config_file)
except (OSError, ValueError) as exc:
    sys.exit(f"error: cannot parse Worker package wrangler.toml: {exc}")

env = config.get("env")
production = env.get("production") if isinstance(env, dict) else None
if not isinstance(production, dict):
    sys.exit("error: Worker package dropped the production environment")

name = production.get("name")
if name != "mergespan-prod":
    sys.exit(
        "error: Worker package production Worker name is "
        f"{name!r}, expected 'mergespan-prod'"
    )

durable_objects = production.get("durable_objects")
bindings = durable_objects.get("bindings", []) if isinstance(durable_objects, dict) else []
if not isinstance(bindings, list):
    sys.exit("error: Worker package production Durable Object bindings are not a list")
repository_bindings = [
    binding
    for binding in bindings
    if isinstance(binding, dict) and binding.get("name") == "REPOSITORY"
]
if len(repository_bindings) != 1:
    sys.exit(
        "error: Worker package must define exactly one production "
        "REPOSITORY Durable Object binding"
    )
repository = repository_bindings[0]
if repository.get("class_name") != "RepositoryObject":
    sys.exit(
        "error: Worker package production REPOSITORY class is "
        f"{repository.get('class_name')!r}, expected 'RepositoryObject'"
    )
if "script_name" in repository:
    sys.exit("error: Worker package production REPOSITORY binding must be local (no script_name)")

migrations = production.get("migrations", [])
if not isinstance(migrations, list):
    sys.exit("error: Worker package production Durable Object migrations are not a list")
v1_migrations = [
    migration
    for migration in migrations
    if isinstance(migration, dict) and migration.get("tag") == "v1"
]
if len(v1_migrations) != 1:
    sys.exit(
        "error: Worker package must define exactly one production v1 "
        "Durable Object migration"
    )
v1 = v1_migrations[0]
if v1.get("new_sqlite_classes") != ["RepositoryObject"]:
    sys.exit(
        "error: Worker package production v1 new_sqlite_classes is "
        f"{v1.get('new_sqlite_classes')!r}, expected ['RepositoryObject']"
    )
new_classes = v1.get("new_classes", [])
if not isinstance(new_classes, list) or "RepositoryObject" in new_classes:
    sys.exit("error: Worker package production v1 must not create RepositoryObject in new_classes")
PY
grep -Fq "MergeSpan Worker package v$version" "$package/README.md"
grep -Fq "not the MergeSpan source" "$package/README.md"
grep -Fq 'wrangler deploy -e production' "$package/README.md" || {
    printf 'error: Worker package README does not deploy the production environment\n' >&2
    exit 1
}

# Compile-time identity is part of the artifact, not just the release notes.
# The release workflow passes the validated tag commit; both Rust binaries and
# the Worker wasm must contain that exact full SHA.
expected_commit=${SOURCE_COMMIT:-}
if [[ -n $expected_commit ]]; then
    [[ $expected_commit =~ ^[0-9a-f]{40}([0-9a-f]{24})?$ ]] || {
        printf 'error: SOURCE_COMMIT is not a full Git commit: %s\n' "$expected_commit" >&2
        exit 1
    }
    for artifact in \
        "$dist/mergespan-linux-amd64" \
        "$dist/mergespan-linux-arm64" \
        "$package/build/index_bg.wasm"; do
        grep -aqF "$expected_commit" "$artifact" || {
            printf 'error: %s does not contain build commit %s\n' \
                "${artifact#"$dist/"}" "$expected_commit" >&2
            exit 1
        }
    done
    grep -Fq "$expected_commit" "$package/README.md"
fi

printf 'verified %d release assets for v%s\n' "${#expected[@]}" "$version"
for file in "${expected[@]}"; do
    [[ $file == *.sha256 ]] && continue
    printf '%s  %s\n' "$(awk 'NR == 1 { print $1 }' "$dist/$file.sha256")" "$file"
done
