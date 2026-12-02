#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Read-only baseline validation. A run never repairs a sandbox, resets main or
# rewrites rulesets. If the dedicated marker, fixture files, configuration mode
# or effective rules do not match the selected role, the affected scenarios are
# reported as not_configured and the repository is not touched.
#
# Effective branch rules (`GET /rules/branches/main`) are the same input
# MergeSpan uses for fileless inference, so they are required. The ruleset list
# adds names and bypass actors; it needs a token that can read rulesets. If that
# read is refused, the missing detail is recorded as a caveat instead of
# failing a suite that can still verify the GitHub-observable behavior.

set -euo pipefail

full_ci_baseline_fail() {
    printf '%s\n' "$1" >&2
    return 1
}

full_ci_require_dedicated_marker() {
    local role=$1 body marker_role
    if ! body=$(full_ci_get_file_maybe '.sandbox-e2e/config.json' 'main'); then
        full_ci_baseline_fail "missing .sandbox-e2e/config.json; repository is not a dedicated Full CI B sandbox"
        return 1
    fi
    body=$(printf '%s' "$body" | jq -r '.content' | tr -d '\n' | base64 --decode) || {
        full_ci_baseline_fail "invalid .sandbox-e2e/config.json"
        return 1
    }
    marker_role=$(printf '%s' "$body" | jq -r '.role // empty' 2>/dev/null) || {
        full_ci_baseline_fail "invalid .sandbox-e2e/config.json"
        return 1
    }
    if [ "$marker_role" != "$role" ]; then
        full_ci_baseline_fail "dedicated marker role '$marker_role' does not match selected role '$role'"
        return 1
    fi
}

full_ci_require_file() {
    local path=$1
    if ! full_ci_get_file_maybe "$path" 'main' >/dev/null; then
        full_ci_baseline_fail "missing fixture file $path on main"
        return 1
    fi
}

# Prints the effective main rules JSON, or fails closed.
full_ci_effective_main_rules() {
    local out
    if out=$(full_ci_api_get_maybe "$(full_ci_repo_api '/rules/branches/main')"); then
        printf '%s\n' "$out" | jq -e 'type == "array"' >/dev/null || {
            full_ci_baseline_fail "effective branch rules are not an array"
            return 1
        }
        printf '%s\n' "$out"
        return 0
    fi
    full_ci_baseline_fail "effective branch rules for main could not be read"
    return 1
}

# Prints the ruleset details. Ruleset details are required: they prove the App
# is the only queue-branch bypass, which cannot be inferred from main rules.
full_ci_collect_rulesets() {
    local list ids id details='[]' one
    list=$(full_ci_list_rulesets) || return 1
    ids=$(printf '%s' "$list" | jq -r '.[].id') || return 1
    for id in $ids; do
        one=$(full_ci_get_ruleset "$id") || return 1
        details=$(printf '%s' "$details" | jq -c --argjson one "$one" '. + [$one]') || return 1
    done
    printf '%s\n' "$details"
}

full_ci_require_main_rules() {
    local rules_json=$1 app_id=$2
    printf '%s' "$rules_json" | jq -e --arg app "$app_id" '
        ([ .[] | select(.type == "pull_request") ] | length >= 1)
        and
        ([ .[] | select(.type == "pull_request")
           | .parameters.allowed_merge_methods // []
           | index("squash") ] | length >= 1)
        and
        ([ .[] | select(.type == "required_status_checks")
           | .parameters.required_status_checks[]
           | select(.context == "mergespan" and ((.integration_id // 0) | tostring) == $app) ]
         | length == 1)
        and
        (([ .[] | select(.type == "required_status_checks")
            | .parameters.strict_required_status_checks_policy // false ]
          | any(. == true)) | not)' >/dev/null ||
        full_ci_baseline_fail "main rules do not require a pull request and the mergespan gate from this App with strict off"
}

full_ci_require_queue_ruleset() {
    local rulesets_json=$1 app_id=$2
    printf '%s' "$rulesets_json" | jq -e --arg app "$app_id" '
        [ .[] | select(.name == "sandbox-e2e queue branches" and .target == "branch" and .enforcement == "active") ]
        | length == 1
        and (
          [ .[0].bypass_actors[]? | select(((.actor_id // 0) | tostring) == $app and .bypass_mode == "always") ]
          | length == 1
        )' >/dev/null ||
        full_ci_baseline_fail "queue ruleset is missing or does not grant this App the only bypass"
}

# full_ci_baseline_role ROLE
# Prints one JSON object. All API operations are reads.
full_ci_baseline_role() {
    local role=$1 skip_rules=${2:-}
    local repo app_id repo_json default_branch archived base_sha body
    local config_mode rules rulesets
    local rules_fingerprint rulesets_fingerprint inference contexts visibility expected

    repo=$(full_ci_repo_for_role "$role") || {
        full_ci_baseline_fail "role '$role' is not in the allowlist"
        return 1
    }
    app_id=${SANDBOX_E2E_APP_ID:-}
    case "$app_id" in
        '' | *[!0-9]*)
            full_ci_baseline_fail "SANDBOX_E2E_APP_ID is missing or not numeric"
            return 1
            ;;
    esac
    if [ "$app_id" = 5961926 ]; then
        full_ci_baseline_fail "refusing to use the development App id 5961926 for sandbox evidence"
        return 1
    fi
    # shellcheck disable=SC2034 # consumed by lib/api.sh via the global
    FULL_CI_REPO=$repo
    repo_json=$(full_ci_get_repo) || {
        full_ci_baseline_fail "repository $repo could not be read"
        return 1
    }
    printf '%s' "$repo_json" | jq -e --arg repo "$repo" '.full_name == $repo' >/dev/null ||
        {
            full_ci_baseline_fail "API returned a different repository than $repo"
            return 1
        }
    default_branch=$(printf '%s' "$repo_json" | jq -r '.default_branch')
    archived=$(printf '%s' "$repo_json" | jq -r '.archived')
    visibility=$(printf '%s' "$repo_json" | jq -r '.visibility // "unknown"')
    expected=$(full_ci_allowlist_entries | awk -F'\t' -v role="$role" '$1 == role { print $3 }')
    [ "$default_branch" = main ] || {
        full_ci_baseline_fail "default branch is '$default_branch', expected main"
        return 1
    }
    [ "$archived" = false ] || {
        full_ci_baseline_fail "repository is archived"
        return 1
    }
    if [ -n "$expected" ] && [ "$expected" != "$visibility" ]; then
        full_ci_baseline_fail "visibility is '$visibility', expected '$expected' for role $role"
        return 1
    fi

    full_ci_require_dedicated_marker "$role" || return 1
    full_ci_require_file '.github/workflows/sandbox-verify.yml' || return 1
    full_ci_require_file '.github/workflows/sandbox-verify-called.yml' || return 1
    full_ci_require_file '.github/workflows/hosted-runner-smoke.yml' || return 1
    full_ci_require_file '.sandbox-e2e/check.sh' || return 1

    base_sha=$(full_ci_get_base_sha) || {
        full_ci_baseline_fail "main ref for $repo could not be read"
        return 1
    }
    [ -n "$base_sha" ] || {
        full_ci_baseline_fail "main has no commit"
        return 1
    }

    case "$role" in
        primary | coldstart)
            if ! body=$(full_ci_get_file_maybe '.github/mergespan.toml' 'main'); then
                full_ci_baseline_fail "missing explicit .github/mergespan.toml on main"
                return 1
            fi
            body=$(printf '%s' "$body" | jq -r '.content' | tr -d '\n' | base64 --decode) || {
                full_ci_baseline_fail "could not decode .github/mergespan.toml"
                return 1
            }
            printf '%s' "$body" | grep -q 'base = "main"' || {
                full_ci_baseline_fail "explicit mergespan.toml does not set base = \"main\""
                return 1
            }
            printf '%s' "$body" | grep -q 'sandbox-verify / fast' || {
                full_ci_baseline_fail "explicit mergespan.toml does not require the fixture check"
                return 1
            }
            printf '%s' "$body" | grep -q 'same_repo_only = true' || {
                full_ci_baseline_fail "explicit mergespan.toml does not set same_repo_only = true"
                return 1
            }
            config_mode=explicit
            ;;
        infer | noinfer)
            local absent_rc=0
            full_ci_file_absent '.github/mergespan.toml' 'main' || absent_rc=$?
            case "$absent_rc" in
                0) config_mode=absent ;;
                1)
                    full_ci_baseline_fail "S7 sandbox must not contain .github/mergespan.toml"
                    return 1
                    ;;
                *)
                    full_ci_baseline_fail "could not prove .github/mergespan.toml absent on main"
                    return 1
                    ;;
            esac
            ;;
        *)
            full_ci_baseline_fail "unknown sandbox role '$role'"
            return 1
            ;;
    esac

    rules='[]'
    rulesets='[]'
    rules_fingerprint=''
    rulesets_fingerprint=''
    inference='unchecked'
    if [ "$skip_rules" != --no-rules ]; then
        rules=$(full_ci_effective_main_rules) || return 1
        full_ci_require_main_rules "$rules" "$app_id" || return 1
        rules_fingerprint=$(printf '%s' "$rules" | jq -Sc '.')
        inference=$(full_ci_inference_decision "$rules") || {
            full_ci_baseline_fail "could not evaluate the effective rules"
            return 1
        }

        rulesets=$(full_ci_collect_rulesets) || {
            full_ci_baseline_fail "ruleset details could not be read (administration read is required)"
            return 1
        }
        full_ci_require_queue_ruleset "$rulesets" "$app_id" || return 1
        rulesets_fingerprint=$(full_ci_rulesets_fingerprint "$rulesets") || {
            full_ci_baseline_fail "could not fingerprint the rulesets"
            return 1
        }

        case "$role" in
            infer)
                [ "$inference" = infer ] || {
                    full_ci_baseline_fail "S7 infer sandbox does not expose a usable GitHub Actions check: $inference"
                    return 1
                }
                ;;
            noinfer)
                case "$inference" in
                    refuse:*) ;;
                    *)
                        full_ci_baseline_fail "S7 noinfer sandbox unexpectedly has a usable check: $inference"
                        return 1
                        ;;
                esac
                ;;
            *)
                # primary and coldstart carry an explicit configuration file;
                # their branch rules are not the source of the candidate check
                # list, so they only need the MergeSpan gate.
                ;;
        esac
    fi
    contexts=$(full_ci_required_contexts "$rules") || {
        full_ci_baseline_fail "could not read required status check contexts"
        return 1
    }
    jq -cn \
        --arg role "$role" \
        --arg repo "$repo" \
        --arg base_sha "$base_sha" \
        --arg visibility "$visibility" \
        --arg config "$config_mode" \
        --arg inference "$inference" \
        --arg rules_fingerprint "$rules_fingerprint" \
        --arg rulesets_fingerprint "$rulesets_fingerprint" \
        --argjson rules "$rules" \
        --argjson contexts "$contexts" \
        '{
            role: $role,
            repo: $repo,
            base_sha: $base_sha,
            visibility: $visibility,
            config: $config,
            inference: $inference,
            rules_fingerprint: $rules_fingerprint,
            rulesets_fingerprint: $rulesets_fingerprint,
            required_contexts: $contexts,
            effective_rules: $rules
        }'
}
