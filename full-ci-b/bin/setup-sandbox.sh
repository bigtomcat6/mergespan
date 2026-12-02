#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Operator setup for the Full CI B sandboxes.
#
# PREVIEW IS THE DEFAULT. Nothing is changed unless --apply is given, and even
# then every target is checked before any write. This script never creates a
# repository, an initial branch or a ruleset namespace it did not verify:
# the operator creates the four dedicated repositories and their first `main`
# commit, including the dedicated `.sandbox-e2e/config.json` marker.
#
# This script is run by a human with an admin-scoped token. It is never run by
# CI and never invoked from the E2E harness.
#
# Stages (all require an existing dedicated repository with a `main` commit):
#   fixtures   add missing fixture files/labels to main (fast-forward only)
#   rulesets   create/verify the two standard rulesets (needs SANDBOX_E2E_APP_ID)
#   all        fixtures, then rulesets (default preview target)
#
# Every stage validates owner/name, visibility, default branch, archived state
# and the dedicated marker before its first write. A repository that is missing
# or does not match is refused; it is never initialized or overwritten.
#
# Manual steps it prints but cannot perform:
#   - create the sandbox GitHub App, set its webhook URL and secret;
#   - deploy a separate sandbox Worker/DO namespace;
#   - install it on exactly the four sandboxes;
#   - authorize the full-ci-sandbox-e2e Environment on the exact default branch
#     (no tags), then set its SANDBOX_E2E_GH_TOKEN and the repository variables.
#
# Options:
#   --apply                 perform the selected stage (otherwise preview only)
#   --stage <stage>         fixtures | rulesets | all (default all)
#   --role <list>           all (default) or comma-separated roles
#   --plan-native           print Docker/native public-webhook follow-up options
#
# Environment:
#   GH_TOKEN                      setup token (rulesets: Administration write)
#   SANDBOX_E2E_APP_ID            numeric sandbox App id (rulesets stage)
#   SANDBOX_E2E_WEBHOOK_URL       App webhook URL (printed in the checklist)

set -euo pipefail

root=${FULL_CI_B_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}
# shellcheck source=../lib/common.sh
source "$root/lib/common.sh"
# shellcheck source=../lib/github.sh
source "$root/lib/github.sh"
# shellcheck source=../lib/evidence.sh
source "$root/lib/evidence.sh"
# shellcheck source=../config/fixtures.sh
source "$root/config/fixtures.sh"

apply=0
stage=all
plan_native=0
role_filter=all
while [ "$#" -gt 0 ]; do
    case "$1" in
        --apply) apply=1 ;;
        --stage)
            shift
            stage=${1:-}
            ;;
        --plan-native) plan_native=1 ;;
        --role)
            shift
            role_filter=${1:-}
            ;;
        -h | --help)
            sed -n '2,38p' "$0"
            exit 0
            ;;
        *)
            printf 'unknown option: %s\n' "$1" >&2
            exit 2
            ;;
    esac
    shift
done
case "$stage" in
    fixtures | rulesets | all) ;;
    *)
        printf 'unknown stage: %s (repositories are created by the operator; there is no repos stage)\n' "$stage" >&2
        exit 2
        ;;
esac
case "$role_filter" in
    all) ;;
    primary | coldstart | infer | noinfer) role_filter=",$role_filter," ;;
    *)
        case ",$role_filter," in
            *,primary,* | *,coldstart,* | *,infer,* | *,noinfer,*) role_filter=",$role_filter," ;;
            *)
                printf 'unknown role filter: %s\n' "$role_filter" >&2
                exit 2
                ;;
        esac
        ;;
esac
setup_role_selected() {
    [ "$role_filter" = all ] && return 0
    case "$role_filter" in
        *",$1,"*) return 0 ;;
        *) return 1 ;;
    esac
}

full_ci_require_command gh
full_ci_require_command jq
[ -n "${GH_TOKEN:-}" ] || full_ci_die "GH_TOKEN is not set (admin token for the sandbox owner)"

mode=preview
[ "$apply" -eq 1 ] && mode=apply
printf '== Full CI B sandbox setup (%s, stage=%s) ==\n\n' "$mode" "$stage"

# Setup-only API helpers. They are intentionally separate from lib/api.sh: the
# E2E harness must never use them. Every call still asserts the target is one
# of the four dedicated sandboxes.
setup_assert_repo() {
    full_ci_allowlist_repo "$1" >/dev/null ||
        full_ci_die "refusing $1: not one of the dedicated Full CI B sandboxes"
}

setup_gh() {
    gh api --method "$1" --header 'Accept: application/vnd.github+json' "${@:2}"
}

setup_repo_info() {
    setup_gh GET "/repos/$1"
}

setup_main_sha() {
    local repo=$1 sha
    sha=$(setup_gh GET "/repos/$repo/git/ref/heads/main" 2>/dev/null | jq -r '.object.sha // empty') ||
        return 1
    full_ci_is_commit_sha "$sha" || return 1
    printf '%s\n' "$sha"
}

setup_marker_role() {
    local repo=$1 base_sha=$2 content marker
    content=$(setup_gh GET "/repos/$repo/contents/.sandbox-e2e/config.json?ref=$base_sha" 2>/dev/null) || return 1
    marker=$(printf '%s' "$content" | jq -r '.content' | tr -d '\n' | base64 --decode 2>/dev/null) || return 1
    printf '%s' "$marker" | jq -e '.harness == "full-ci-b" and .schema == 1 and (.role | type) == "string"' >/dev/null 2>&1 || return 1
    printf '%s' "$marker" | jq -r '.role'
}

# require_dedicated_repo ROLE REPO EXPECTED_VISIBILITY
# Every setup stage calls this before its first write. It proves the exact
# owner/name, visibility, default branch, non-archived state, dedicated marker
# role and an existing main commit. Prints the verified main SHA.
require_dedicated_repo() {
    local role=$1 repo=$2 expected_visibility=$3 info full_name visibility branch archived base_sha marker
    setup_assert_repo "$repo"
    info=$(setup_repo_info "$repo") || full_ci_die "$repo does not exist; create the dedicated repository and its first main commit manually"
    full_name=$(printf '%s' "$info" | jq -r '.full_name // empty')
    [ "$full_name" = "$repo" ] || full_ci_die "GitHub returned '$full_name' for $repo; refusing a different owner/name"
    visibility=$(printf '%s' "$info" | jq -r '.visibility // empty')
    [ "$visibility" = "$expected_visibility" ] ||
        full_ci_die "$repo visibility is '$visibility', expected '$expected_visibility' for role $role"
    branch=$(printf '%s' "$info" | jq -r '.default_branch // empty')
    [ "$branch" = main ] || full_ci_die "$repo default branch is '$branch', expected main; fix it manually"
    archived=$(printf '%s' "$info" | jq -r '.archived // false')
    [ "$archived" = false ] || full_ci_die "$repo is archived"
    base_sha=$(setup_main_sha "$repo") ||
        full_ci_die "$repo has no verified main commit; create the first main commit manually if absent"
    marker=$(setup_marker_role "$repo" "$base_sha") ||
        full_ci_die "$repo is not a dedicated Full CI B sandbox: missing or invalid .sandbox-e2e/config.json on main (role=$role)"
    [ "$marker" = "$role" ] ||
        full_ci_die "$repo marker role is '$marker', expected '$role'"
    printf '%s\n' "$base_sha"
}

fixture_files_json() {
    local role=$1 path src content entries='{}'
    while IFS=$'\t' read -r path src; do
        [ -n "$path" ] || continue
        content=$(cat "$root/$src")
        entries=$(printf '%s' "$entries" | jq -c --arg path "$path" --arg content "$content" '. + {($path): $content}')
    done < <(fixture_files)
    if fixture_role_has_explicit_config "$role"; then
        content=$(cat "$root/fixtures/github/mergespan.toml")
        entries=$(printf '%s' "$entries" | jq -c \
            --arg path "$(fixture_config_path)" --arg content "$content" '. + {($path): $content}')
    fi
    printf '%s\n' "$entries"
}

# After checking the allowlisted repo and its marker, decide file presence on
# that exact commit. Neither an ambiguous failure nor malformed data is absence.
fixture_missing_files() {
    local repo=$1 base_sha=$2 files_json=$3 path response rc proto status json missing='{}'
    while IFS= read -r path; do
        rc=0
        response=$(setup_gh GET --include "/repos/$repo/contents/$path?ref=$base_sha") || rc=$?
        read -r proto status _ <<<"${response%%$'\r'*}"
        json=$(awk 'body { print } /^\r?$/ { body=1 }' <<<"$response")
        if [[ ! $proto =~ ^HTTP/[0-9.]+$ ]]; then
            full_ci_die "could not verify HTTP status for $repo:$path at $base_sha; no fixtures written"
        elif [ "$rc" -eq 0 ] && [ "$status" = 200 ] && jq -es --arg path "$path" '
            length == 1 and (.[0] | .type == "file" and .path == $path and
            (.sha | strings | test("^([a-fA-F0-9]{40}|[a-fA-F0-9]{64})$")))' <<<"$json" >/dev/null; then
            continue
        elif [ "$rc" -eq 0 ] || [ "$status" != 404 ] ||
            ! jq -es 'length == 1 and .[0].message == "Not Found"' <<<"$json" >/dev/null; then
            full_ci_die "could not verify presence or absence of $repo:$path at $base_sha (HTTP $status); no fixtures written"
        fi
        missing=$(printf '%s' "$missing" | jq -c \
            --arg path "$path" --arg content "$(printf '%s' "$files_json" | jq -r --arg p "$path" '.[$p]')" \
            '. + {($path): $content}') || return 1
    done < <(printf '%s' "$files_json" | jq -r 'keys[]')
    printf '%s\n' "$missing"
}

# Adds one fast-forward commit on main with only the proven-missing paths.
install_fixtures() {
    local repo=$1 base_sha=$2 missing=$3 base_tree tree_sha commit path
    if [ "$(printf '%s' "$missing" | jq 'length')" -eq 0 ]; then
        printf 'fixtures already present: %s\n' "$repo"
        return 0
    fi
    jq -r 'keys[] | "  add \(.)"' <<<"$missing"
    if [ "$apply" -ne 1 ]; then
        printf 'would commit fixtures to %s main (fast-forward)\n' "$repo"
        return 0
    fi

    base_tree=$(setup_gh GET "/repos/$repo/git/commits/$base_sha" | jq -r '.tree.sha')
    local entries='[]' blob
    while IFS= read -r path; do
        blob=$(setup_gh POST "/repos/$repo/git/blobs" --input - <<<"$(printf '%s' "$missing" | jq -c --arg p "$path" '{content: .[$p], encoding: "utf-8"}')" | jq -r '.sha')
        entries=$(printf '%s' "$entries" | jq -c --arg path "$path" --arg sha "$blob" \
            '. + [{path: $path, mode: "100644", type: "blob", sha: $sha}]')
    done < <(printf '%s' "$missing" | jq -r 'keys[]')
    tree_sha=$(setup_gh POST "/repos/$repo/git/trees" --input - \
        <<<"$(jq -cn --arg base "$base_tree" --argjson entries "$entries" '{base_tree: $base, tree: $entries}')" | jq -r '.sha')
    commit=$(setup_gh POST "/repos/$repo/git/commits" --input - <<<"$(jq -cn \
        --arg message "sandbox: install Full CI B fixtures" --arg tree "$tree_sha" \
        --arg parent "$base_sha" \
        '{message: $message, tree: $tree, parents: [$parent]}')" | jq -r '.sha')
    setup_gh PATCH "/repos/$repo/git/refs/heads/main" --input - \
        <<<"$(jq -cn --arg sha "$commit" '{sha: $sha, force: false}')" >/dev/null
    printf 'committed fixtures: %s %s\n' "$repo" "$commit"
}

create_labels() {
    local repo=$1 label color body
    for label in queue urgent; do
        case "$label" in
            queue) color=1d76db ;;
            urgent) color=d93f0b ;;
        esac
        if setup_gh GET "/repos/$repo/labels/$label" >/dev/null 2>&1; then
            continue
        fi
        if [ "$apply" -ne 1 ]; then
            printf 'would create label %s in %s\n' "$label" "$repo"
            continue
        fi
        body=$(jq -cn --arg name "$label" --arg color "$color" '{name: $name, color: $color}')
        printf '%s' "$body" | setup_gh POST "/repos/$repo/labels" --input - >/dev/null
        printf 'created label %s in %s\n' "$label" "$repo"
    done
}

render_ruleset() {
    local file=$1 app_id=$2
    jq --argjson app "$app_id" --arg check "$(full_ci_fixture_check_name)" \
        'walk(if type == "string"
              then (if . == "__CHECK_NAME__" then $check else . end)
              else . end)
         | walk(if type == "object"
                then with_entries(if .value == "__APP_ID__" then .value = $app else . end)
                else . end)' "$root/$file"
}

install_ruleset() {
    local repo=$1 file=$2 app_id=$3 name rendered existing fingerprint desired id
    rendered=$(render_ruleset "$file" "$app_id")
    name=$(printf '%s' "$rendered" | jq -r '.name')
    existing=$(setup_gh GET "/repos/$repo/rulesets?per_page=100" 2>/dev/null |
        jq -c --arg name "$name" '[.[] | select(.name == $name)][0] // empty' || true)
    if [ -n "$existing" ]; then
        id=$(printf '%s' "$existing" | jq -r '.id')
        fingerprint=$(setup_gh GET "/repos/$repo/rulesets/$id" | jq -Sc '.')
        desired=$(printf '%s' "$rendered" | jq -Sc '.')
        # Compare only the fields this script owns; GitHub adds ids/timestamps.
        if ! diff -q <(printf '%s' "$fingerprint" | jq -Sc '{name, target, enforcement, conditions, rules: [.rules[] | {type, parameters: (.parameters // {})}], bypass_actors}') \
            <(printf '%s' "$desired" | jq -Sc '{name, target, enforcement, conditions, rules: [.rules[] | {type, parameters: (.parameters // {})}], bypass_actors}') >/dev/null; then
            full_ci_die "refusing to overwrite drifted ruleset '$name' in $repo; inspect it manually"
        fi
        printf 'ruleset present and matching: %s / %s\n' "$repo" "$name"
        return 0
    fi
    if [ "$apply" -ne 1 ]; then
        printf 'would create ruleset %s in %s\n' "$name" "$repo"
        return 0
    fi
    printf '%s' "$rendered" | setup_gh POST "/repos/$repo/rulesets" --input - >/dev/null
    printf 'created ruleset %s in %s\n' "$name" "$repo"
}

fixture_repos=() fixture_bases=() fixture_missing=()
for role_repo in $(full_ci_allowlist_entries | cut -f1-2 | tr '\t' ':'); do
    role=${role_repo%%:*}
    repo=${role_repo#*:}
    setup_role_selected "$role" || continue
    visibility=$(awk -F'\t' -v role="$role" '$1 == role { print $3 }' "$(full_ci_allowlist_file)")
    printf '\n-- %s: %s (%s) --\n' "$role" "$repo" "$visibility"
    # Required before *any* write in this stage, including labels and rulesets.
    base_sha=$(require_dedicated_repo "$role" "$repo" "$visibility") || exit 1
    case "$stage" in
        fixtures | all)
            files_json=$(fixture_files_json "$role")
            missing=$(fixture_missing_files "$repo" "$base_sha" "$files_json") || exit 1
            fixture_repos+=("$repo")
            fixture_bases+=("$base_sha")
            fixture_missing+=("$missing")
            ;;
    esac
done
for index in "${!fixture_repos[@]}"; do
    repo=${fixture_repos[index]}
    printf '\n-- fixtures: %s --\n' "$repo"
    install_fixtures "$repo" "${fixture_bases[index]}" "${fixture_missing[index]}"
    create_labels "$repo"
done

if [ "$stage" = rulesets ] || [ "$stage" = all ]; then
    app_id=${SANDBOX_E2E_APP_ID:-}
    case "$app_id" in
        '' | *[!0-9]*)
            printf '\nNo SANDBOX_E2E_APP_ID: skipping rulesets.\n' >&2
            printf 'Create the sandbox App first, install it on the four repositories, then re-run:\n' >&2
            printf '  SANDBOX_E2E_APP_ID=<id> %s --stage rulesets --apply\n' "$0" >&2
            ;;
        *)
            if [ "$app_id" = 5961926 ]; then
                full_ci_die "refusing the development App id 5961926"
            fi
            for role_repo in $(full_ci_allowlist_entries | cut -f1-2 | tr '\t' ':'); do
                role=${role_repo%%:*}
                repo=${role_repo#*:}
                setup_role_selected "$role" || continue
                visibility=$(awk -F'\t' -v role="$role" '$1 == role { print $3 }' "$(full_ci_allowlist_file)")
                # Rulesets re-prove the same identity/marker before writing.
                require_dedicated_repo "$role" "$repo" "$visibility" >/dev/null
                # Every role gets the main ruleset plus the queue ruleset. The
                # noinfer main ruleset has no usable candidate check on purpose.
                install_ruleset "$repo" "$(fixture_main_ruleset_for_role "$role")" "$app_id"
                install_ruleset "$repo" "fixtures/rulesets/sandbox-queue-ruleset.json" "$app_id"
            done
            ;;
    esac
fi

cat <<'CHECKLIST'

== Manual prerequisites (not performed by this script) ==

1. Create the four dedicated repositories yourself, with the visibility in
   config/sandboxes.tsv. Do not point an entry at an existing repository.
   Each first `main` commit must contain `.sandbox-e2e/config.json`:
     primary    {"role":"primary","harness":"full-ci-b","schema":1}
     coldstart  {"role":"coldstart","harness":"full-ci-b","schema":1}
     infer      {"role":"infer","harness":"full-ci-b","schema":1}
     noinfer    {"role":"noinfer","harness":"full-ci-b","schema":1}
   The script validates owner/name, visibility, default branch `main` and this
   marker before every write. It never creates a repository or first branch.

2. Private repositories consume GitHub Actions minutes. Confirm the account's
   Actions billing/quota before relying on the private noinfer sandbox; without
   it S7 cannot run and must report not_configured, never green.
   Separately, verify the GitHub plan supports rulesets on private repositories.
   Use a separate setup token with Administration write to apply rulesets.

3. Create a NEW GitHub App for the sandboxes (do not reuse development App
   5961926 and do not install it on MergeSpan or any other repository):
   - Webhook URL: ${SANDBOX_E2E_WEBHOOK_URL:-https://<sandbox-worker-host>/webhook}
   - Webhook secret: a new value stored only in the sandbox Worker.
   - Permissions: Metadata read; Contents read/write; Pull requests read/write;
     Issues read/write; Checks read/write; Actions read/write. No
     Administration, Members or organization permissions.
   - Events: push, pull_request, check_run, check_suite, workflow_run,
     issue_comment.
   - Install it on exactly the four sandboxes. For S1, install on coldstart
     only after prepare-coldstart.sh has created the PR.

4. Deploy a SEPARATE sandbox Worker with:
   - a distinct Worker name (for example `mergespan-sandbox-e2e`), never the
     existing `mergespan` name;
   - its own Durable Object binding/namespace and storage (the same class in a
     different Worker script is a different namespace and does not read the dev
     data);
   - only the sandbox App's id, private key and webhook secret.
   Never run plain `wrangler deploy` from runtimes/cloudflare: that targets the
   existing development Worker. This harness does not deploy anything.

5. On bigtomcat6/mergespan, the sandbox operator must first restrict the
   full-ci-sandbox-e2e Environment to the exact default branch and no tags.
   If the plan or visibility does not support these protections and Environment
   secrets, leave the trial disabled and do not onboard the token. Once active:
     gh secret set SANDBOX_E2E_GH_TOKEN --env full-ci-sandbox-e2e --repo bigtomcat6/mergespan
   No same-name repository secret fallback. Use a fine-grained runtime token
   scoped ONLY to the four sandboxes: Contents, Pull requests, Issues and Actions
   read/write; Checks, Administration and Metadata read. Set SANDBOX_E2E_APP_ID
   to the new App id; leave SANDBOX_E2E_ENABLED unset or false by default.

6. Run the workflow manually (suite=smoke, then primary, then s7). Only after
   those pass, enable the nightly schedule.
7. S1: run bin/prepare-coldstart.sh, install the App on coldstart, then dispatch
   suite=coldstart with the printed run id and base64 state. The workflow
   verifies the PR/branch identity before registering it for cleanup.
CHECKLIST

if [ "$plan_native" -eq 1 ]; then
    cat <<'NATIVE'

== Docker / native public-webhook E2E (follow-up options only) ==

This suite does not run it. Two options, both separate from this PR:

A. Public webhook on an existing host
   - Expose the native runtime behind TLS (Cloudflare Tunnel or a reverse
     proxy) with an unrouted domain; do not open 127.0.0.1:8080 directly.
   - Point a *separate* sandbox App's webhook at it. Never repoint the
     development App.
   - Keep the key and webhook secret in LoadCredential= files; never in the
     environment or the repository.
   - Run the same S1-S7 scenarios against that repository set by changing only
     the allowlist and SANDBOX_E2E_APP_ID.

B. Dedicated App and Docker container in CI
   - Build the distroless image from deploy/Dockerfile with the prebuilt musl
     binary, then run it on a runner that has a Docker daemon (the current
     self-hosted host does not).
   - Use a dedicated App and a fine-grained token; do not reuse the Worker's
     credentials.
   - Expose the container's port through a tunnel for the duration of the run;
     never publish it unauthenticated.
NATIVE
fi
