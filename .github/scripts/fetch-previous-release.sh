#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Download and verify the exact previous-stable release assets used by the
# old -> new continuation. The filenames come from the tag's plain X.Y.Z
# version; never a glob, never a sidecar for another file.
#
# Inputs (environment):
#   REPOSITORY   owner/repo. Required.
#   TAG          previous stable tag vX.Y.Z. Required.
#   ARCH         native asset name: mergespan-linux-amd64 or -arm64. Required.
#   DEST         download directory. Required.
#   GH_TOKEN     token with contents:read. Required.
#
# Outputs (stdout): previous_version, native_asset, worker_asset, native_path,
# worker_path, native_checksum, worker_checksum.
#
# Exit status: 0 verified; 1 malformed input/checksum; 2 BLOCKED (missing
# release asset, missing checksum, or a checksum that names another file).

set -euo pipefail

repository=${REPOSITORY:?REPOSITORY is required}
tag=${TAG:?TAG is required}
arch=${ARCH:?ARCH is required}
dest=${DEST:?DEST is required}
: "${GH_TOKEN:?GH_TOKEN is required}"
for tool in gh sha256sum; do
    command -v "$tool" >/dev/null 2>&1 || {
        printf 'BLOCKED: %s is required\n' "$tool" >&2
        exit 2
    }
done

[[ $tag =~ ^v((0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*))$ ]] || {
    printf 'error: previous stable tag is not vX.Y.Z: %s\n' "$tag" >&2
    exit 1
}
version=${BASH_REMATCH[1]}
case "$arch" in
    mergespan-linux-amd64 | mergespan-linux-arm64) ;;
    *)
        printf 'error: unsupported native asset: %s\n' "$arch" >&2
        exit 1
        ;;
esac

worker="mergespan-worker-$version.tar.gz"
mkdir -p "$dest"

if ! gh release download "$TAG" --repo "$repository" --dir "$dest" \
    --pattern "$arch" --pattern "$arch.sha256" \
    --pattern "$worker" --pattern "$worker.sha256"; then
    printf 'BLOCKED: previous stable %s could not be downloaded from %s\n' "$tag" "$repository" >&2
    exit 2
fi

verify_one() {
    local file=$1
    local path="$dest/$file"
    local checksum="$dest/$file.sha256"
    [[ -f $path ]] || {
        printf 'BLOCKED: previous stable %s has no %s\n' "$tag" "$file" >&2
        exit 2
    }
    [[ -f $checksum ]] || {
        printf 'BLOCKED: previous stable %s has no %s.sha256\n' "$tag" "$file" >&2
        exit 2
    }
    local count line digest named actual extra
    count=$(sed '/^[[:space:]]*$/d' "$checksum" | wc -l | tr -d ' ')
    [[ $count -eq 1 ]] || {
        printf 'error: %s must contain exactly one checksum line\n' "$checksum" >&2
        exit 1
    }
    line=$(sed '/^[[:space:]]*$/d' "$checksum")
    read -r digest named extra <<<"$line"
    named=${named#\*}
    [[ -z ${extra:-} ]] || {
        printf 'error: %s has extra fields\n' "$checksum" >&2
        exit 1
    }
    [[ $digest =~ ^[0-9a-f]{64}$ ]] || {
        printf 'error: %s does not start with a SHA-256\n' "$checksum" >&2
        exit 1
    }
    [[ $named == "$file" ]] || {
        printf 'BLOCKED: %s names %s, expected %s\n' "$checksum" "$named" "$file" >&2
        exit 2
    }
    actual=$(sha256sum "$path" | awk '{ print $1 }')
    [[ $actual == "$digest" ]] || {
        printf 'error: %s does not match its published checksum\n' "$file" >&2
        exit 1
    }
    printf '%s' "$digest"
}

native_checksum=$(verify_one "$arch")
worker_checksum=$(verify_one "$worker")

printf 'previous_version=%s\n' "$version"
printf 'native_asset=%s\n' "$arch"
printf 'worker_asset=%s\n' "$worker"
printf 'native_path=%s\n' "$dest/$arch"
printf 'worker_path=%s\n' "$dest/$worker"
printf 'native_checksum=%s\n' "$native_checksum"
printf 'worker_checksum=%s\n' "$worker_checksum"
