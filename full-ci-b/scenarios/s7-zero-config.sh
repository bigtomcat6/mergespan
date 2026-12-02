#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Scenario S7 — fileless configuration, both outcomes.
#
# Two pre-provisioned sandboxes have no .github/mergespan.toml:
#   infer    one Actions-bound required check -> inference succeeds, a normal
#            candidate is built and merges;
#   noinfer  no usable required check -> MergeSpan must refuse to queue.
#
# The nightly run never edits a ruleset to make either case pass, and it does
# not invent a way to read the Worker. The noinfer refusal has two distinct
# parts:
#   1. GitHub-observable: after the label, no candidate, no mergespan gate and
#      no merge appear. This proves non-action, not why it refused;
#   2. the receipt/refusal reason: only a dedicated-environment, redacted
#      correlation record can prove that this delivery was received and refused.
# This harness has no such record source, so without an existing trusted
# evidence file it reports not_configured. Absence of a candidate alone is never
# reported as a verified refusal.

set -euo pipefail

root=${FULL_CI_B_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}
# shellcheck source=../lib/common.sh
source "$root/lib/common.sh"
# shellcheck source=../lib/api.sh
source "$root/lib/api.sh"
# shellcheck source=../lib/github.sh
source "$root/lib/github.sh"
# shellcheck source=../lib/evidence.sh
source "$root/lib/evidence.sh"
# shellcheck source=../lib/baseline.sh
source "$root/lib/baseline.sh"
# shellcheck source=../lib/scenario.sh
source "$root/lib/scenario.sh"
# shellcheck source=../lib/result.sh
source "$root/lib/result.sh"
# shellcheck source=../lib/suite.sh
source "$root/lib/suite.sh"

full_ci_scenario_title() { printf 'S7 零配置仓库（可推断 / 不可推断）'; }
full_ci_scenario_expectation() {
    printf 'The infer sandbox merges through inferred checks; the noinfer sandbox refuses instead of queueing with no checks.'
}

full_ci_scenario_init S7
trap full_ci_scenario_on_exit EXIT

full_ci_scenario_suite s7 nightly
full_ci_scenario_use_role infer || exit 0

# --- infer ------------------------------------------------------------------

infer_baseline=$FULL_CI_BASELINE
if [ "$(printf '%s' "$infer_baseline" | jq -r '.config')" != absent ]; then
    full_ci_scenario_fail "the infer sandbox has a configuration file" "$infer_baseline" '{}'
    exit 0
fi
if [ "$(printf '%s' "$infer_baseline" | jq -r '.inference')" != infer ]; then
    full_ci_scenario_fail "the infer sandbox is not inferable: $(printf '%s' "$infer_baseline" | jq -r '.inference')" "$infer_baseline" '{}'
    exit 0
fi
base_sha=$(printf '%s' "$infer_baseline" | jq -r '.base_sha')

created=$(full_ci_create_pr_with_files s7 infer \
    "$(jq -cn --arg run "$(full_ci_run_id)" '{".sandbox-e2e/s7-infer.txt": ("fileless inference fixture " + $run + "\n"), ".sandbox-e2e/sleep": "0\n"}')" \
    "fileless inference" "$base_sha")
number=$(printf '%s' "$created" | jq -r '.number')
url=$(printf '%s' "$created" | jq -r '.url')
head_sha=$(printf '%s' "$created" | jq -r '.head_sha')
# The inferred ruleset requires the fixture check on the PR head as well as on
# the candidate. Wait for that PR-head check before queueing so MergeSpan's
# merge cannot race a pending required check on the head.
full_ci_wait_check_completed "$head_sha" 'sandbox-verify / fast' 300 >/dev/null || {
    full_ci_scenario_timed_out "the PR-head required check never completed in the infer sandbox" "$infer_baseline" "{\"pr\":\"$url\"}"
    exit 0
}
full_ci_add_labels "$number" '["queue"]'
candidate=$(full_ci_wait_candidate "$number" 300) || {
    full_ci_scenario_timed_out "the infer sandbox produced no candidate" "$infer_baseline" "{\"pr\":\"$url\"}"
    exit 0
}
candidate_tree=$(printf '%s' "$candidate" | jq -r '.candidate_tree_sha')
base_sha=$(printf '%s' "$candidate" | jq -r '.base_sha')
full_ci_wait_pr_merged "$number" 900 >/dev/null || {
    full_ci_scenario_timed_out "the infer sandbox PR did not merge" "$infer_baseline" "{\"pr\":\"$url\"}"
    exit 0
}
if ! infer_verify=$(full_ci_verify_merge "$number" "$base_sha" "$candidate_tree"); then
    full_ci_scenario_fail "the inferred scenario merged with the wrong parent/tree" "$infer_baseline" "{\"pr\":\"$url\"}"
    exit 0
fi
infer_evidence=$(jq -cn --arg url "$url" --argjson merge "$infer_verify" \
    --argjson baseline "$infer_baseline" \
    '{infer: {pr_url: $url, merge: $merge, baseline: $baseline}}')

# --- noinfer ----------------------------------------------------------------

full_ci_scenario_use_role noinfer || exit 0
noinfer_baseline=$FULL_CI_BASELINE
if [ "$(printf '%s' "$noinfer_baseline" | jq -r '.config')" != absent ]; then
    full_ci_scenario_fail "the noinfer sandbox has a configuration file" "$noinfer_baseline" '{}'
    exit 0
fi
case "$(printf '%s' "$noinfer_baseline" | jq -r '.inference')" in
    refuse:*) ;;
    *)
        full_ci_scenario_fail "the noinfer sandbox is unexpectedly usable" "$noinfer_baseline" '{}'
        exit 0
        ;;
esac
noinfer_base=$(printf '%s' "$noinfer_baseline" | jq -r '.base_sha')
created=$(full_ci_create_pr_with_files s7 noinfer \
    "$(jq -cn --arg run "$(full_ci_run_id)" '{".sandbox-e2e/s7-noinfer.txt": ("fileless refusal fixture " + $run + "\n")}')" \
    "fileless refusal" "$noinfer_base")
number=$(printf '%s' "$created" | jq -r '.number')
url=$(printf '%s' "$created" | jq -r '.url')
head_sha=$(printf '%s' "$created" | jq -r '.head_sha')
if ! pre_checks=$(full_ci_list_check_runs "$head_sha"); then
    full_ci_scenario_not_configured "could not read the noinfer PR-head checks; freshness is unproven"
    exit 0
fi
if printf '%s' "$pre_checks" | jq -e '[.check_runs[] | select(.name == "mergespan")] | length > 0' >/dev/null; then
    full_ci_scenario_not_configured "the noinfer sandbox already produced a mergespan check on this head; it is not a fresh refusal test"
    exit 0
fi
full_ci_add_labels "$number" '["queue"]'

# Bound the window. A refused queue must not build a candidate, publish a gate
# on the head or merge. A transient read race is tolerated by polling until the
# window ends; any of the three forbidden observations is a failure. A failure
# to *prove* absence (anything other than a 404) is recorded separately and can
# never be reported as a verified refusal.
deadline=$(full_ci_deadline_after "${FULL_CI_REFUSAL_TIMEOUT:-120}")
refusal_ok=1
refusal_api_error=
while [ "$(date -u '+%s')" -lt "$deadline" ]; do
    rc=0
    full_ci_get_ref_maybe "mergespan/queue/$number" >/dev/null 2>&1 || rc=$?
    case "$rc" in
        0)
            refusal_ok=0
            break
            ;;
        3) ;;
        *)
            refusal_api_error="candidate ref read failed with rc=$rc"
            break
            ;;
    esac
    if ! checks=$(full_ci_list_check_runs "$head_sha"); then
        refusal_api_error="check runs could not be read"
        break
    fi
    if printf '%s' "$checks" | jq -e '[.check_runs[] | select(.name == "mergespan")] | length > 0' >/dev/null; then
        refusal_ok=0
        break
    fi
    if ! pr_now=$(full_ci_pr_json "$number"); then
        refusal_api_error="pull request could not be read"
        break
    fi
    if printf '%s' "$pr_now" | jq -e '.merged == true' >/dev/null; then
        refusal_ok=0
        break
    fi
    full_ci_sleep
done
noinfer_evidence=$(jq -cn --arg url "$url" --argjson baseline "$noinfer_baseline" \
    '{noinfer: {pr_url: $url, baseline: $baseline, window_seconds: '"${FULL_CI_REFUSAL_TIMEOUT:-120}"'}}')
if [ -n "$refusal_api_error" ]; then
    full_ci_scenario_not_configured "could not prove noinfer non-action: $refusal_api_error" \
        "$(printf '%s' "$infer_evidence" | jq -c --argjson n "$noinfer_evidence" '. + $n')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
if [ "$refusal_ok" -ne 1 ]; then
    full_ci_scenario_fail "the noinfer sandbox built a candidate, published a gate or merged despite unusable inference" \
        "$(printf '%s' "$infer_evidence" | jq -c --argjson n "$noinfer_evidence" '. + $n')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
# The label may remain by design (nothing dequeues an unbuildable PR). Capture
# the exact state for the report instead of asserting a particular outcome.
if ! issue=$(full_ci_get_issue "$number"); then
    full_ci_scenario_not_configured "could not read the noinfer PR labels after the observation window"
    exit 0
fi
labels=$(full_ci_labels_json "$issue")
label_kept=false
full_ci_has_label "$labels" queue && label_kept=true
noinfer_evidence=$(printf '%s' "$noinfer_evidence" | jq -c \
    --argjson kept "$label_kept" \
    '. + {queue_label_kept: $kept, merged: false, candidate: false, gate: false}')

# Prove this scenario did not edit either sandbox's rules. Re-read both and
# compare the canonical fingerprints captured before the scenario ran.
unchanged=1
rules_read_error=
for role in infer noinfer; do
    if ! after=$(full_ci_baseline_role "$role" 2>"$FULL_CI_SCENARIO_DIR/$role-after.err"); then
        rules_read_error="$role rules could not be re-read: $(tr '\n' ' ' <"$FULL_CI_SCENARIO_DIR/$role-after.err")"
        break
    fi
    case "$role" in
        infer) before=$infer_baseline ;;
        noinfer) before=$noinfer_baseline ;;
    esac
    if [ "$(printf '%s' "$before" | jq -r '.rules_fingerprint')" != "$(printf '%s' "$after" | jq -r '.rules_fingerprint')" ] ||
        [ "$(printf '%s' "$before" | jq -r '.rulesets_fingerprint')" != "$(printf '%s' "$after" | jq -r '.rulesets_fingerprint')" ]; then
        unchanged=0
        break
    fi
done
if [ -n "$rules_read_error" ]; then
    full_ci_scenario_not_configured "$rules_read_error"
    exit 0
fi
if [ "$unchanged" -ne 1 ]; then
    full_ci_scenario_fail "a sandbox rules/ruleset fingerprint changed during S7; nightly must not modify them" \
        "$(printf '%s' "$infer_evidence" | jq -c --argjson n "$noinfer_evidence" '. + $n + {rulesets_unchanged: false}')" \
        "{}"
    exit 0
fi
noinfer_evidence=$(printf '%s' "$noinfer_evidence" | jq -c '. + {rulesets_unchanged: true}')

# Without a dedicated redacted delivery record, non-action is all GitHub can
# show. Report not_configured; never claim the refusal itself was verified.
worker_record=$(full_ci_worker_refusal_evidence "$FULL_CI_STATE_DIR/s7-noinfer-delivery.json" "$FULL_CI_REPO" "$number" "$head_sha") || {
    noinfer_evidence=$(printf '%s' "$noinfer_evidence" | jq -c '.noinfer += {refusal_evidence: "not_configured"}')
    trap - EXIT
    full_ci_scenario_not_configured "infer passed and noinfer showed no candidate/gate/merge, but this harness has no dedicated redacted Worker delivery record proving the refusal; place one in \$FULL_CI_STATE_DIR/s7-noinfer-delivery.json to verify it" \
        "$(printf '%s' "$infer_evidence" | jq -c --argjson n "$noinfer_evidence" '. + $n')" \
        "{\"pr\":\"$(printf '%s' "$infer_evidence" | jq -r '.infer.merge.pr.html_url // empty')\"}"
    exit 0
}
noinfer_evidence=$(printf '%s' "$noinfer_evidence" | jq -c --argjson record "$worker_record" \
    '.noinfer += {refusal_evidence: "verified", delivery_record: $record}')
trap - EXIT
full_ci_scenario_pass "infer merged through inferred checks; noinfer showed no candidate/gate/merge and a dedicated redacted delivery record proves the refusal" \
    "$(printf '%s' "$infer_evidence" | jq -c --argjson n "$noinfer_evidence" '. + $n')" \
    "{\"pr\":\"$(printf '%s' "$infer_evidence" | jq -r '.infer.merge.pr.html_url // empty')\"}"
