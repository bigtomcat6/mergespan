#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Refresh origin refs with the job token without persisting credentials.
#
# This is only for a private repository where an unauthenticated `git fetch`
# cannot reach origin. The token is supplied through the step environment, is
# masked in Actions logs, and is passed to Git through temporary GIT_CONFIG_*
# environment variables. Nothing is written to .git/config, the credential
# store or the command line.
#
# The default refspec refreshes every remote branch and tag so a release can
# revalidate the tag and its origin/main ancestry immediately before publishing.

set -euo pipefail

repo_dir=${REPO_DIR:-.}
token=${GITHUB_TOKEN:-}

refspecs=(
    '+refs/heads/*:refs/remotes/origin/*'
    '+refs/tags/*:refs/tags/*'
)

if [[ -n $token ]]; then
    if [[ -n ${GITHUB_ACTIONS:-} ]]; then
        printf '::add-mask::%s\n' "$token"
    fi
    # GitHub's token works as the password for the x-access-token user.
    # `tr` removes base64 line wrapping so the header stays one line.
    auth=$(printf 'x-access-token:%s' "$token" | base64 | tr -d '\r\n')
    if [[ -n ${GITHUB_ACTIONS:-} ]]; then
        printf '::add-mask::%s\n' "$auth"
    fi
    GIT_TERMINAL_PROMPT=0 \
    GIT_CONFIG_COUNT=1 \
    GIT_CONFIG_KEY_0='http.https://github.com/.extraheader' \
    GIT_CONFIG_VALUE_0="AUTHORIZATION: basic $auth" \
        git -C "$repo_dir" fetch --force --prune --prune-tags origin "${refspecs[@]}"
else
    GIT_TERMINAL_PROMPT=0 \
        git -C "$repo_dir" fetch --force --prune --prune-tags origin "${refspecs[@]}"
fi
