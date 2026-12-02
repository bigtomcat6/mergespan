#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Fixture file list for the sandbox repositories. The role-specific setup
# sources this and iterates over the output of `fixture_files`.

fixture_files() {
    cat <<'EOF'
.github/workflows/sandbox-verify.yml	fixtures/github/.github/workflows/sandbox-verify.yml
.github/workflows/sandbox-verify-called.yml	fixtures/github/.github/workflows/sandbox-verify-called.yml
.github/workflows/hosted-runner-smoke.yml	fixtures/github/.github/workflows/hosted-runner-smoke.yml
.sandbox-e2e/check.sh	fixtures/github/.sandbox-e2e/check.sh
.sandbox-e2e/README.md	fixtures/github/.sandbox-e2e/README.md
EOF
}

fixture_marker_path() {
    printf '.sandbox-e2e/config.json\n'
}

fixture_config_path() {
    printf '.github/mergespan.toml\n'
}

fixture_role_has_explicit_config() {
    case "$1" in
        primary | coldstart) return 0 ;;
        *) return 1 ;;
    esac
}

fixture_role_needs_inferable_rules() {
    case "$1" in
        primary | coldstart | infer) return 0 ;;
        *) return 1 ;;
    esac
}

fixture_main_ruleset_for_role() {
    case "$1" in
        infer) printf 'fixtures/rulesets/sandbox-main-ruleset-infer.json\n' ;;
        noinfer) printf 'fixtures/rulesets/sandbox-main-ruleset-noinfer.json\n' ;;
        *) printf 'fixtures/rulesets/sandbox-main-ruleset.json\n' ;;
    esac
}