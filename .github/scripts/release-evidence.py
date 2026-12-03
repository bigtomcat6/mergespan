#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Write and verify MergeSpan release evidence.

The release workflow exchanges two things:

* a canonical ``release-evidence.json`` manifest that binds a release identity,
  the Actions run that produced it, and the SHA-256 of every one of the six
  release assets; and
* an independent ``release-evidence.json.sha256`` digest of that manifest.

The manifest is not a signature. Trust comes from cross-checking it against the
Actions run metadata fetched from this repository's API (workflow path, event,
head ref, head commit, conclusion and run attempt) and from the independent
digest. Both records are retained by Actions for seven days, so evidence older
than the configured retention window is rejected.

Subcommands:

``write``    Create the manifest from a release build and a six-asset
             directory. A plain tag push records event push; a workflow_dispatch
             build records validation-only dispatch evidence.
``verify``   Verify a completed manifest, its digest, its run metadata and
             optionally the asset bytes. A no-tag dispatch is a dry run and is
             never eligible for a real release; a tagged dispatch is a
             validation source only.
``bundle``   Verify the just-built bundle before its own run completes. It
             still requires every qualification gate for a tagged RC.
``baseline`` Check the complete release list for a previous published stable
             release. ``SKIP(no previous stable)`` is only emitted after a
             complete, paginated query; a query error never skips the RC gate.
``upgrade-gate`` After a previous stable release, require a real upgrade
             artifact (previous release, native and Worker checkpoint resume,
             and I1-I4). Missing or failed proof is BLOCKED, never a pass.
``resolve-rc`` Locate the unique successful RC tag-push run for one commit and
             its exact attempt. Ambiguous/expired/missing RC evidence is
             BLOCKED.
``promotion`` Verify one consumed RC evidence/bundle pair before a stable
             release reuses it without rebuilding. A dry run is never valid.

Only Python 3.11+ standard-library modules are used. This file never talks to
the network: callers pass the JSON returned by the GitHub API.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any

SCHEMA = 3
DEFAULT_WORKFLOW_PATH = ".github/workflows/release.yml"
DEFAULT_MAX_AGE_DAYS = 7
SHA_RE = re.compile(r"^[0-9a-f]{40}([0-9a-f]{24})?$")
VERSION_RE = re.compile(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$")
STABLE_TAG_RE = re.compile(r"^v((?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*))$")
RC_TAG_RE = re.compile(
    r"^v((?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*))-rc\.([1-9][0-9]*)$"
)
HASH_RE = re.compile(r"^[0-9a-f]{64}$")
DIGEST_LINE_RE = re.compile(r"^([0-9a-f]{64}) [ *](.+)$")
PROVENANCE_TAG_PUSH = "tag-push"
PROVENANCE_DISPATCH = "dispatch-validation"
PROVENANCE_DRY_RUN = "dry-run"
# Only these exact same-repository branches may run a read-only dispatch
# validation besides the repository default branch. They are never release
# provenance: a real publish requires tag-push provenance.
ALLOWED_DISPATCH_BRANCHES = ("ci/full-ci-c",)
MANIFEST_KEYS = {
    "schema",
    "repository",
    "workflow_path",
    "run_id",
    "run_attempt",
    "event",
    "tag",
    "version",
    "channel",
    "commit",
    "generated_at",
    "assets",
    "qualification",
    "provenance",
    "head_branch",
}
QUALIFICATION_KEYS = {"long_tests", "native_checkpoint", "worker_checkpoint"}
UPGRADE_SCHEMA = 3
UPGRADE_KEYS = {
    "schema",
    "previous_stable",
    "candidate_version",
    "candidate_commit",
    "native_resume",
    "worker_resume",
    "i1",
    "i2",
    "i3",
    "i4",
    "generated_at",
    "source_run_id",
    "source_run_attempt",
    "runtime_i1",
    "runtime_i2",
    "runtime_i3",
    "runtime_i4",
}
UPGRADE_RUNTIME_KEYS = ("runtime_i1", "runtime_i2", "runtime_i3", "runtime_i4")


class EvidenceError(Exception):
    """A failure that must reject the evidence, never silently degrade it."""


class BlockedError(EvidenceError):
    """A fail-closed policy gate, distinct from malformed evidence."""


class DuplicateKeyError(EvidenceError):
    """A JSON object repeated a key; reject ambiguous bytes."""


def _object_without_duplicates(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise DuplicateKeyError(f"duplicate JSON key: {key}")
        result[key] = value
    return result


def read_json(path: Path, what: str) -> Any:
    try:
        raw = path.read_bytes()
    except OSError as error:
        raise EvidenceError(f"cannot read {what} {path}: {error}") from error
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as error:
        raise EvidenceError(f"{what} {path} is not UTF-8: {error}") from error
    try:
        return json.loads(text, object_pairs_hook=_object_without_duplicates)
    except EvidenceError:
        raise
    except json.JSONDecodeError as error:
        raise EvidenceError(f"{what} {path} is not valid JSON: {error}") from error


def parse_time(value: Any, field: str) -> datetime:
    if not isinstance(value, str) or not value:
        raise EvidenceError(f"{field} must be a non-empty timestamp")
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError as error:
        raise EvidenceError(f"{field} is not an ISO-8601 timestamp: {value}") from error
    if parsed.tzinfo is None:
        raise EvidenceError(f"{field} must include a timezone: {value}")
    return parsed.astimezone(timezone.utc)


def now_utc() -> datetime:
    return datetime.now(timezone.utc)


def parse_hex_commit(value: Any, field: str) -> str:
    if not isinstance(value, str) or not SHA_RE.fullmatch(value):
        raise EvidenceError(f"{field} must be a full lowercase Git commit: {value!r}")
    return value


def parse_version(value: Any) -> str:
    if not isinstance(value, str) or not VERSION_RE.fullmatch(value):
        raise EvidenceError(f"version must be plain X.Y.Z (no pre-release/build): {value!r}")
    return value


def parse_tag(tag: Any, version: str | None = None) -> tuple[str, str, int | None]:
    """Return ``(version, channel, rc_number)`` for a stable or RC tag."""
    if not isinstance(tag, str) or not tag:
        raise EvidenceError(f"tag must be a non-empty string: {tag!r}")
    stable = STABLE_TAG_RE.fullmatch(tag)
    if stable:
        found_version = stable.group(1)
        if version is not None and found_version != version:
            raise EvidenceError(f"tag {tag} does not match version {version}")
        return found_version, "stable", None
    candidate = RC_TAG_RE.fullmatch(tag)
    if candidate:
        found_version = candidate.group(1)
        if version is not None and found_version != version:
            raise EvidenceError(f"tag {tag} does not match version {version}")
        return found_version, "rc", int(candidate.group(2))
    raise EvidenceError(f"tag {tag} must be vX.Y.Z or vX.Y.Z-rc.N")


def expected_assets(version: str) -> list[str]:
    worker = f"mergespan-worker-{version}.tar.gz"
    return [
        "mergespan-linux-amd64",
        "mergespan-linux-amd64.sha256",
        "mergespan-linux-arm64",
        "mergespan-linux-arm64.sha256",
        worker,
        f"{worker}.sha256",
    ]


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    try:
        with path.open("rb") as handle:
            for chunk in iter(lambda: handle.read(1024 * 1024), b""):
                digest.update(chunk)
    except OSError as error:
        raise EvidenceError(f"cannot read {path}: {error}") from error
    return digest.hexdigest()


def read_digest(path: Path, evidence_path: Path, evidence_bytes: bytes) -> str:
    try:
        text = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as error:
        raise EvidenceError(f"cannot read evidence digest {path}: {error}") from error
    lines = [line for line in text.splitlines() if line.strip()]
    if len(lines) != 1:
        raise EvidenceError("evidence digest must contain exactly one line")
    match = DIGEST_LINE_RE.fullmatch(lines[0])
    if not match:
        raise EvidenceError("evidence digest must use the sha256sum format: <hash>  <file>")
    digest, named = match.groups()
    if os.path.basename(named) != evidence_path.name:
        raise EvidenceError(
            f"evidence digest names {os.path.basename(named)!r}, expected {evidence_path.name!r}"
        )
    actual = sha256_bytes(evidence_bytes)
    if digest != actual:
        raise EvidenceError(
            f"evidence digest mismatch: digest says {digest}, actual {actual}"
        )
    return actual


def require_positive_int(value: Any, field: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value < 1:
        raise EvidenceError(f"{field} must be a positive integer: {value!r}")
    return value


def validate_manifest_shape(manifest: Any) -> dict[str, Any]:
    if not isinstance(manifest, dict):
        raise EvidenceError("release evidence must be a JSON object")
    keys = set(manifest)
    missing = MANIFEST_KEYS - keys
    extra = keys - MANIFEST_KEYS
    if missing:
        raise EvidenceError(f"release evidence is missing keys: {sorted(missing)}")
    if extra:
        raise EvidenceError(f"release evidence has unknown keys: {sorted(extra)}")
    if isinstance(manifest["schema"], bool) or manifest["schema"] != SCHEMA:
        raise EvidenceError(
            f"release evidence schema is {manifest['schema']!r}, expected {SCHEMA}"
        )
    qualification = manifest["qualification"]
    if not isinstance(qualification, dict):
        raise EvidenceError("release evidence qualification must be an object")
    if set(qualification) != QUALIFICATION_KEYS:
        raise EvidenceError(
            "release evidence qualification must contain exactly "
            f"{sorted(QUALIFICATION_KEYS)}"
        )
    for name in sorted(QUALIFICATION_KEYS):
        if not isinstance(qualification[name], bool):
            raise EvidenceError(f"qualification {name} must be boolean")
    return manifest


def validate_asset_map(manifest: dict[str, Any], version: str) -> dict[str, str]:
    expected = expected_assets(version)
    assets = manifest["assets"]
    if not isinstance(assets, dict):
        raise EvidenceError("release evidence assets must be an object")
    names = set(assets)
    if names != set(expected):
        missing = sorted(set(expected) - names)
        extra = sorted(names - set(expected))
        raise EvidenceError(
            f"release asset set mismatch: missing={missing}, extra={extra}"
        )
    checked: dict[str, str] = {}
    for name in expected:
        value = assets[name]
        if not isinstance(value, str) or not HASH_RE.fullmatch(value):
            raise EvidenceError(f"asset digest for {name} is not a lowercase SHA-256")
        checked[name] = value
    return checked


def check_checksum_files(
    dist: Path, version: str, assets: dict[str, str]
) -> None:
    """Check that each artifact's .sha256 names it and carries its manifest hash."""
    for name in expected_assets(version):
        if name.endswith(".sha256"):
            continue
        checksum_path = dist / f"{name}.sha256"
        try:
            lines = [
                line
                for line in checksum_path.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
        except (OSError, UnicodeDecodeError) as error:
            raise EvidenceError(f"cannot read {checksum_path}: {error}") from error
        if len(lines) != 1:
            raise EvidenceError(f"{checksum_path} must contain exactly one checksum line")
        match = DIGEST_LINE_RE.fullmatch(lines[0])
        if not match:
            raise EvidenceError(f"{checksum_path} is not in sha256sum format")
        digest, named = match.groups()
        if os.path.basename(named) != name:
            raise EvidenceError(
                f"{checksum_path} names {os.path.basename(named)!r}, expected {name!r}"
            )
        if digest != assets[name]:
            raise EvidenceError(
                f"{checksum_path} digest does not match the manifest digest for {name}"
            )


def validate_dist(dist: Path, version: str, assets: dict[str, str]) -> None:
    if not dist.is_dir():
        raise EvidenceError(f"asset directory not found: {dist}")
    try:
        present = {entry.name for entry in dist.iterdir()}
    except OSError as error:
        raise EvidenceError(f"cannot list {dist}: {error}") from error
    expected = set(expected_assets(version))
    if present != expected:
        missing = sorted(expected - present)
        extra = sorted(present - expected)
        raise EvidenceError(f"asset directory mismatch: missing={missing}, extra={extra}")
    for name in expected:
        path = dist / name
        if not path.is_file():
            raise EvidenceError(f"release asset is not a regular file: {name}")
        if path.stat().st_size == 0:
            raise EvidenceError(f"release asset is empty: {name}")
        actual = sha256_file(path)
        if actual != assets[name]:
            raise EvidenceError(
                f"release asset digest mismatch for {name}: manifest says "
                f"{assets[name]}, actual {actual}"
            )
    check_checksum_files(dist, version, assets)


def validate_manifest_identity(
    manifest: dict[str, Any],
    *,
    repository: str,
    workflow_path: str,
    commit: str,
    tag: str | None,
    expected_branch: str | None,
    now: datetime,
    max_age_days: int,
) -> tuple[str, str, str]:
    if manifest["repository"] != repository:
        raise EvidenceError(
            f"release evidence repository {manifest['repository']!r} is not {repository!r}"
        )
    if manifest["workflow_path"] != workflow_path:
        raise EvidenceError(
            f"release evidence workflow {manifest['workflow_path']!r} is not "
            f"{workflow_path!r}"
        )
    manifest_commit = parse_hex_commit(manifest["commit"], "evidence commit")
    if manifest_commit != commit:
        raise EvidenceError(
            f"release evidence commit {manifest_commit} is not the expected commit {commit}"
        )
    generated_at = parse_time(manifest["generated_at"], "generated_at")
    if generated_at > now + timedelta(minutes=5):
        raise EvidenceError(f"release evidence is timestamped in the future: {generated_at}")
    if now - generated_at > timedelta(days=max_age_days):
        raise EvidenceError(
            f"release evidence is older than the {max_age_days}-day Actions retention window"
        )

    provenance = manifest["provenance"]
    if provenance not in (
        PROVENANCE_TAG_PUSH,
        PROVENANCE_DISPATCH,
        PROVENANCE_DRY_RUN,
    ):
        raise EvidenceError(
            f"release evidence provenance {provenance!r} is not a known value"
        )
    head_branch = manifest["head_branch"]
    if not isinstance(head_branch, str) or not head_branch:
        raise EvidenceError("release evidence head_branch must be a non-empty string")

    if tag is None:
        if manifest["event"] != "workflow_dispatch":
            raise EvidenceError("a dry run must come from a workflow_dispatch run")
        if manifest["tag"] is not None:
            raise EvidenceError("a dry run must not claim a release tag")
        if manifest["channel"] != "dry-run":
            raise EvidenceError("a dry run must use channel dry-run")
        if provenance != PROVENANCE_DRY_RUN:
            raise EvidenceError("a dry run must carry dry-run provenance")
        if expected_branch is not None and head_branch != expected_branch:
            raise EvidenceError(
                f"dry-run evidence branch {head_branch!r} is not {expected_branch!r}"
            )
        version = parse_version(manifest["version"])
        return version, "dry-run", "DRY_RUN"

    version = parse_version(manifest["version"])
    found_version, channel, _ = parse_tag(tag, version)
    if found_version != version:
        raise EvidenceError(f"tag {tag} does not match evidence version {version}")
    if manifest["tag"] != tag:
        raise EvidenceError(
            f"release evidence tag {manifest['tag']!r} is not the expected tag {tag!r}"
        )
    if manifest["channel"] != channel:
        raise EvidenceError(
            f"release evidence channel {manifest['channel']!r} is not {channel!r}"
        )
    if manifest["event"] not in ("push", "workflow_dispatch"):
        raise EvidenceError(
            f"release evidence event {manifest['event']!r} is not a release build"
        )
    expected_provenance = (
        PROVENANCE_TAG_PUSH
        if manifest["event"] == "push"
        else PROVENANCE_DISPATCH
    )
    if provenance != expected_provenance:
        raise EvidenceError(
            f"release evidence provenance {provenance!r} is not {expected_provenance!r}"
        )
    if manifest["event"] == "push":
        if head_branch != tag:
            raise EvidenceError(
                f"tag-push evidence branch {head_branch!r} is not the tag {tag!r}"
            )
    elif expected_branch is not None and head_branch != expected_branch:
        raise EvidenceError(
            f"dispatch evidence branch {head_branch!r} is not {expected_branch!r}"
        )
    if manifest["event"] == "workflow_dispatch":
        return version, channel, "DISPATCH_VALIDATION"
    return version, channel, "RC" if channel == "rc" else "RELEASE"


def validate_run(
    run: Any,
    *,
    repository: str,
    workflow_path: str,
    commit: str,
    tag: str | None,
    default_branch: str,
    expected_branch: str | None,
    manifest: dict[str, Any],
    now: datetime,
    max_age_days: int,
) -> None:
    if not isinstance(run, dict):
        raise EvidenceError("workflow run metadata must be a JSON object")
    run_id = require_positive_int(run.get("id"), "run id")
    if run_id != require_positive_int(manifest["run_id"], "evidence run_id"):
        raise EvidenceError(
            f"workflow run id {run_id} does not match evidence run id {manifest['run_id']}"
        )
    attempt = require_positive_int(run.get("run_attempt"), "run_attempt")
    if attempt != require_positive_int(manifest["run_attempt"], "evidence run_attempt"):
        raise EvidenceError(
            f"run attempt {attempt} does not match evidence attempt {manifest['run_attempt']}"
        )
    if run.get("path") != workflow_path:
        raise EvidenceError(
            f"workflow path {run.get('path')!r} is not the designated {workflow_path!r}"
        )
    if run.get("status") != "completed":
        raise EvidenceError(f"workflow run is not completed: {run.get('status')!r}")
    if run.get("conclusion") != "success":
        raise EvidenceError(f"workflow run did not succeed: {run.get('conclusion')!r}")

    for field in ("repository", "head_repository"):
        source = run.get(field)
        name = source.get("full_name") if isinstance(source, dict) else None
        if not isinstance(name, str) or name.casefold() != repository.casefold():
            raise EvidenceError(
                f"workflow run {field} {name!r} is not the same repository {repository!r}"
            )

    head_sha = parse_hex_commit(run.get("head_sha"), "run head_sha")
    if head_sha != commit:
        raise EvidenceError(f"workflow run head {head_sha} is not the expected commit {commit}")

    # The manifest is the claim; the API metadata must agree exactly. A tagged
    # workflow_dispatch validation is allowed, but it never publishes.
    expected_event = manifest["event"]
    if expected_event not in ("push", "workflow_dispatch"):
        raise EvidenceError(f"unexpected evidence event {expected_event!r}")
    if run.get("event") != expected_event:
        raise EvidenceError(
            f"workflow run event {run.get('event')!r} is not {expected_event!r}"
        )
    branch = tag if expected_event == "push" else (expected_branch or default_branch)
    if run.get("head_branch") != branch:
        raise EvidenceError(
            f"workflow run branch {run.get('head_branch')!r} is not {branch!r}"
        )
    if manifest["head_branch"] != branch:
        raise EvidenceError(
            f"release evidence branch {manifest['head_branch']!r} is not {branch!r}"
        )
    if expected_event == "push":
        if manifest["provenance"] != PROVENANCE_TAG_PUSH:
            raise EvidenceError("a tag-push run must carry tag-push provenance")
    elif manifest["provenance"] not in (PROVENANCE_DISPATCH, PROVENANCE_DRY_RUN):
        raise EvidenceError(
            "a workflow_dispatch run must carry validation-only provenance"
        )

    created = parse_time(run.get("created_at"), "run created_at")
    updated = parse_time(run.get("updated_at") or run.get("created_at"), "run updated_at")
    for field, value in (("created_at", created), ("updated_at", updated)):
        if value > now + timedelta(minutes=5):
            raise EvidenceError(f"workflow run {field} is in the future: {value}")
        if now - value > timedelta(days=max_age_days):
            raise EvidenceError(
                f"workflow run {field} is older than the {max_age_days}-day "
                "Actions retention window"
            )


def verify_bundle(
    *,
    run_json: Path,
    evidence: Path,
    digest: Path,
    repository: str,
    workflow_path: str,
    commit: str,
    tag: str | None,
    default_branch: str,
    expected_branch: str | None,
    dist: Path | None,
    now: datetime,
    max_age_days: int,
    decision: str,
) -> dict[str, str]:
    try:
        evidence_bytes = evidence.read_bytes()
    except OSError as error:
        raise EvidenceError(f"cannot read release evidence {evidence}: {error}") from error
    evidence_sha = read_digest(digest, evidence, evidence_bytes)
    manifest = validate_manifest_shape(read_json(evidence, "release evidence"))
    version, channel, manifest_decision = validate_manifest_identity(
        manifest,
        repository=repository,
        workflow_path=workflow_path,
        commit=commit,
        tag=tag,
        expected_branch=expected_branch,
        now=now,
        max_age_days=max_age_days,
    )
    assets = validate_asset_map(manifest, version)
    validate_run(
        read_json(run_json, "workflow run"),
        repository=repository,
        workflow_path=workflow_path,
        commit=commit,
        tag=tag,
        default_branch=default_branch,
        expected_branch=expected_branch,
        manifest=manifest,
        now=now,
        max_age_days=max_age_days,
    )
    if dist is not None:
        validate_dist(dist, version, assets)
    if decision == "DRY_RUN" and manifest_decision not in (
        "DRY_RUN",
        "DISPATCH_VALIDATION",
    ):
        raise EvidenceError("a dry run must not consume tag-push release evidence")
    if decision == "RELEASE" and manifest_decision not in (
        "RELEASE",
        "RC",
        "DISPATCH_VALIDATION",
    ):
        raise EvidenceError("a real release must not consume dry-run evidence")
    if decision == "RELEASE" and manifest_decision in ("RELEASE", "RC"):
        require_qualified(manifest, "release evidence")
    if decision == "RELEASE" and manifest_decision == "DISPATCH_VALIDATION":
        require_qualified(manifest, "dispatch validation evidence")
    return {
        "version": version,
        "channel": channel,
        "tag": tag or "",
        "event": manifest["event"],
        "commit": commit,
        "run_id": str(manifest["run_id"]),
        "run_attempt": str(manifest["run_attempt"]),
        "evidence_sha256": evidence_sha,
    }


def load_releases(path: Path) -> list[dict[str, Any]]:
    """Load only a complete ``gh api --paginate --slurp`` result.

    A flat array is rejected: it can be a single truncated page. A slurp result
    is a list of pages, so the caller had to follow every ``Link`` header.
    """
    data = read_json(path, "release list")
    if isinstance(data, dict):
        message = data.get("message")
        raise EvidenceError(
            "release query failed"
            + (f": {message}" if isinstance(message, str) and message else "")
        )
    if not isinstance(data, list):
        raise EvidenceError("release query must be a JSON array from gh api --slurp")
    if not data:
        raise EvidenceError(
            "release query returned no pages; an empty document cannot prove completeness"
        )
    if not all(isinstance(page, list) for page in data):
        raise EvidenceError(
            "release query must be a paginated --slurp array; a flat array cannot "
            "prove the query was complete"
        )
    releases: list[dict[str, Any]] = []
    for page in data:
        for release in page:
            if not isinstance(release, dict):
                raise EvidenceError("release query contains a non-object release")
            if "message" in release:
                message = release.get("message")
                raise EvidenceError(
                    "release query failed"
                    + (f": {message}" if isinstance(message, str) and message else "")
                )
            if not isinstance(release.get("tag_name"), str) or not release["tag_name"]:
                raise EvidenceError("release entry is missing tag_name")
            if not isinstance(release.get("draft"), bool):
                raise EvidenceError("release entry is missing boolean draft")
            if not isinstance(release.get("prerelease"), bool):
                raise EvidenceError("release entry is missing boolean prerelease")
            releases.append(release)
    return releases


def published_stable(releases: list[dict[str, Any]]) -> list[dict[str, Any]]:
    return [
        release
        for release in releases
        if not release["draft"] and not release["prerelease"]
    ]


def load_workflow_runs(path: Path) -> list[dict[str, Any]]:
    """Load a complete run list.

    ``gh api --paginate --slurp .../actions/runs`` yields a list of page
    objects with ``workflow_runs``; tests use a flat list. Both are accepted,
    but an empty or malformed document is rejected so a failed query cannot
    look like "no RC exists".
    """
    data = read_json(path, "workflow runs")
    if isinstance(data, dict):
        message = data.get("message")
        raise EvidenceError(
            "workflow runs query failed"
            + (f": {message}" if isinstance(message, str) and message else "")
        )
    if not isinstance(data, list) or not data:
        raise EvidenceError("workflow runs query returned no pages")
    runs: list[dict[str, Any]] = []
    for page in data:
        if isinstance(page, dict):
            if "message" in page:
                message = page.get("message")
                raise EvidenceError(
                    "workflow runs query failed"
                    + (f": {message}" if isinstance(message, str) and message else "")
                )
            page_runs = page.get("workflow_runs")
            if not isinstance(page_runs, list):
                raise EvidenceError("workflow runs page has no workflow_runs list")
            entries = page_runs
        elif isinstance(page, list):
            entries = page
        else:
            raise EvidenceError("workflow runs query contains an invalid page")
        for run in entries:
            if not isinstance(run, dict):
                raise EvidenceError("workflow runs query contains a non-object run")
            runs.append(run)
    if not runs:
        raise EvidenceError("workflow runs query returned zero runs")
    return runs


def latest_published_stable(releases: list[dict[str, Any]]) -> dict[str, Any] | None:
    stable = published_stable(releases)
    if not stable:
        return None

    def published_key(release: dict[str, Any]) -> datetime:
        for field in ("published_at", "created_at"):
            value = release.get(field)
            if isinstance(value, str) and value:
                return parse_time(value, field)
        return datetime.min.replace(tzinfo=timezone.utc)

    return max(stable, key=published_key)


def run_is_fresh(
    run: dict[str, Any], now: datetime, max_age_days: int, field_prefix: str = "run"
) -> bool:
    created = parse_time(run.get("created_at"), f"{field_prefix} created_at")
    updated = parse_time(
        run.get("updated_at") or run.get("created_at"), f"{field_prefix} updated_at"
    )
    for field, value in (("created_at", created), ("updated_at", updated)):
        if value > now + timedelta(minutes=5):
            raise EvidenceError(f"{field_prefix} {field} is in the future: {value}")
        if now - value > timedelta(days=max_age_days):
            return False
    return True


def ensure_published_prerelease(
    releases: list[dict[str, Any]], tag: str, version: str
) -> None:
    published = [
        release
        for release in releases
        if release["tag_name"] == tag
        and not release["draft"]
        and release["prerelease"]
    ]
    if len(published) != 1:
        raise EvidenceError(
            f"RC {tag} is not exactly one published prerelease (found {len(published)})"
        )
    parse_tag(published[0]["tag_name"], version)


def validate_upgrade_evidence(
    path: Path,
    *,
    version: str,
    commit: str,
    previous: dict[str, Any],
    now: datetime,
    max_age_days: int,
) -> dict[str, Any]:
    evidence = read_json(path, "upgrade evidence")
    if not isinstance(evidence, dict):
        raise EvidenceError("upgrade evidence must be a JSON object")
    keys = set(evidence)
    missing = UPGRADE_KEYS - keys
    extra = keys - UPGRADE_KEYS
    if missing:
        raise EvidenceError(f"upgrade evidence is missing keys: {sorted(missing)}")
    if extra:
        raise EvidenceError(f"upgrade evidence has unknown keys: {sorted(extra)}")
    if isinstance(evidence["schema"], bool) or evidence["schema"] != UPGRADE_SCHEMA:
        raise EvidenceError(
            f"upgrade evidence schema is {evidence['schema']!r}, expected {UPGRADE_SCHEMA}"
        )
    if evidence["previous_stable"] != previous["tag_name"]:
        raise EvidenceError(
            f"upgrade evidence is for {evidence['previous_stable']!r}, "
            f"expected the latest stable {previous['tag_name']!r}"
        )
    if evidence["candidate_version"] != version:
        raise EvidenceError(
            f"upgrade evidence candidate version {evidence['candidate_version']!r} "
            f"is not {version}"
        )
    if evidence["candidate_commit"] != commit:
        raise EvidenceError("upgrade evidence is not for the candidate commit")
    for name in UPGRADE_RUNTIME_KEYS:
        if not isinstance(evidence[name], bool):
            raise EvidenceError(f"upgrade evidence {name} must be boolean")
    required = ("native_resume", "worker_resume", "i1", "i2", "i3", "i4")
    missing_proof = [name for name in required if evidence[name] is not True]
    runtime_missing = [name for name in UPGRADE_RUNTIME_KEYS if evidence[name] is not True]
    if missing_proof or runtime_missing:
        # A's long suite (i1..i4) is not the runtime harness result. The real
        # Worker/native evidence for I1-I4 is recorded separately and may be
        # partial/BLOCKED; that is never reported as PROVEN.
        parts = []
        if missing_proof:
            parts.append("A-suite proof missing: " + ", ".join(missing_proof))
        if runtime_missing:
            parts.append(
                "real runtime I1-I4 partial or BLOCKED: " + ", ".join(runtime_missing)
            )
        raise BlockedError("upgrade evidence is incomplete: " + "; ".join(parts))
    generated = parse_time(evidence["generated_at"], "upgrade generated_at")
    if generated > now + timedelta(minutes=5):
        raise EvidenceError(f"upgrade evidence is timestamped in the future: {generated}")
    if now - generated > timedelta(days=max_age_days):
        raise BlockedError(
            f"upgrade evidence is older than the {max_age_days}-day retention window"
        )
    require_positive_int(evidence["source_run_id"], "upgrade source_run_id")
    require_positive_int(evidence["source_run_attempt"], "upgrade source_run_attempt")
    return evidence


def upgrade_gate(
    releases_path: Path,
    *,
    version: str,
    commit: str,
    evidence_path: Path | None,
    now: datetime,
    max_age_days: int,
    expected_source_run_id: int | None = None,
    expected_source_run_attempt: int | None = None,
) -> dict[str, str]:
    releases = load_releases(releases_path)
    previous = latest_published_stable(releases)
    if previous is None:
        return {
            "first_release": "true",
            "previous_stable": "",
            "upgrade_decision": "SKIP(no previous stable)",
            "upgrade_evidence_run_id": "",
        }
    if evidence_path is None:
        raise BlockedError(
            f"previous stable {previous['tag_name']} requires a real upgrade-evidence "
            "artifact; none was supplied"
        )
    evidence = validate_upgrade_evidence(
        evidence_path,
        version=version,
        commit=commit,
        previous=previous,
        now=now,
        max_age_days=max_age_days,
    )
    source_run_id = require_positive_int(
        evidence["source_run_id"], "upgrade source_run_id"
    )
    source_run_attempt = require_positive_int(
        evidence["source_run_attempt"], "upgrade source_run_attempt"
    )
    if expected_source_run_id is not None and source_run_id != expected_source_run_id:
        raise BlockedError(
            f"upgrade evidence was produced by run {source_run_id}, not the expected "
            f"release-candidate run {expected_source_run_id}"
        )
    if (
        expected_source_run_attempt is not None
        and source_run_attempt != expected_source_run_attempt
    ):
        raise BlockedError(
            f"upgrade evidence was produced by attempt {source_run_attempt}, not the "
            f"expected release-candidate attempt {expected_source_run_attempt}"
        )
    return {
        "first_release": "false",
        "previous_stable": previous["tag_name"],
        "upgrade_decision": "PROVEN",
        "upgrade_evidence_run_id": str(evidence["source_run_id"]),
    }


def baseline_decision(
    releases_path: Path, version: str, tag: str | None
) -> tuple[bool, str | None, str]:
    releases = load_releases(releases_path)
    previous = latest_published_stable(releases)
    if tag is not None:
        _, channel, _ = parse_tag(tag, version)
        if channel == "rc":
            return previous is not None, previous["tag_name"] if previous else None, "RC"
    if previous:
        return False, previous["tag_name"], "PROVE_UPGRADE"
    return True, None, "SKIP(no previous stable)"


def emit(key: str, value: str) -> None:
    print(f"{key}={value}")
    output = os.environ.get("GITHUB_OUTPUT")
    if output:
        with open(output, "a", encoding="utf-8") as handle:
            handle.write(f"{key}={value}\n")


def require_qualified(manifest: dict[str, Any], what: str) -> None:
    qualification = manifest["qualification"]
    missing = [name for name in sorted(QUALIFICATION_KEYS) if qualification[name] is not True]
    if missing:
        raise BlockedError(
            f"{what} lacks required qualification evidence: {', '.join(missing)}"
        )


def cmd_write(args: argparse.Namespace) -> int:
    tag = args.tag or None
    if tag is not None and args.dry_run:
        raise EvidenceError("--tag and --dry-run are mutually exclusive")
    version = parse_version(args.version)
    commit = parse_hex_commit(args.commit, "commit")
    if tag is not None:
        _, channel, _ = parse_tag(tag, version)
        event = "workflow_dispatch" if args.dispatch_run else "push"
        if args.dispatch_run and channel == "stable":
            raise EvidenceError(
                "a stable tag is never built by workflow_dispatch; use the promotion subcommand"
            )
    elif args.dry_run:
        tag = None
        channel = "dry-run"
        event = "workflow_dispatch"
    else:
        raise EvidenceError("write requires --tag or --dry-run")

    if event == "push":
        if args.head_branch and args.head_branch != tag:
            raise EvidenceError(
                f"--head-branch {args.head_branch!r} is not the pushed tag {tag!r}"
            )
    elif not args.head_branch:
        raise EvidenceError(
            "a workflow_dispatch build or dry run requires --head-branch"
        )

    run_id = require_positive_int(args.run_id, "run-id")
    run_attempt = require_positive_int(args.run_attempt, "run-attempt")
    generated_at = (
        parse_time(args.generated_at, "generated_at") if args.generated_at else now_utc()
    )
    assets = {name: sha256_file(Path(args.dist_dir) / name) for name in expected_assets(version)}
    validate_dist(Path(args.dist_dir), version, assets)

    manifest = {
        "schema": SCHEMA,
        "repository": args.repository,
        "workflow_path": args.workflow_path,
        "run_id": run_id,
        "run_attempt": run_attempt,
        "event": event,
        "tag": tag,
        "version": version,
        "channel": channel,
        "commit": commit,
        "generated_at": generated_at.strftime("%Y-%m-%dT%H:%M:%SZ"),
        "assets": assets,
        "qualification": {
            "long_tests": bool(args.long_tests),
            "native_checkpoint": bool(args.native_checkpoint),
            "worker_checkpoint": bool(args.worker_checkpoint),
        },
        "provenance": (
            PROVENANCE_TAG_PUSH
            if event == "push"
            else (PROVENANCE_DISPATCH if tag is not None else PROVENANCE_DRY_RUN)
        ),
        "head_branch": args.head_branch or tag,
    }
    encoded = (json.dumps(manifest, sort_keys=True, indent=2) + "\n").encode("utf-8")
    output = Path(args.output)
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_bytes(encoded)
    print(f"wrote {output}", file=sys.stderr)
    emit("evidence_sha256", sha256_bytes(encoded))
    emit("evidence", str(output))
    return 0


def cmd_verify(args: argparse.Namespace) -> int:
    repository = args.repository or os.environ.get("GITHUB_REPOSITORY")
    if not repository:
        raise EvidenceError("--repository or GITHUB_REPOSITORY is required")
    commit = parse_hex_commit(args.commit, "commit")
    now = parse_time(args.now, "now") if args.now else now_utc()
    tag = args.tag or None
    example_version = None
    if tag is not None:
        example_version = parse_tag(tag)[0]
        mode = "RELEASE"
    else:
        mode = "DRY_RUN"

    result = verify_bundle(
        run_json=Path(args.run_json),
        evidence=Path(args.evidence),
        digest=Path(args.digest),
        repository=repository,
        workflow_path=args.workflow_path,
        commit=commit,
        tag=tag,
        default_branch=args.default_branch,
        expected_branch=args.expected_branch,
        dist=Path(args.dist_dir) if args.dist_dir else None,
        now=now,
        max_age_days=args.max_age_days,
        decision=mode,
    )
    version = result["version"]
    if example_version is not None and version != example_version:
        raise EvidenceError(f"evidence version {version} is not the tag version {example_version}")
    if tag is not None and result["channel"] == "stable":
        raise EvidenceError("stable releases must use the promotion subcommand, not verify")

    if mode == "DRY_RUN":
        result["baseline"] = "not-applicable"
        result["decision"] = "DRY_RUN"
    else:
        # An RC is a real prerelease publication. When a complete release list
        # is supplied, require the tag to be exactly one published prerelease.
        if args.releases_json:
            releases = load_releases(Path(args.releases_json))
            published = [
                release
                for release in releases
                if release["tag_name"] == tag
                and not release["draft"]
                and release["prerelease"]
            ]
            if len(published) != 1:
                raise EvidenceError(
                    f"RC {tag} is not exactly one published prerelease "
                    f"(found {len(published)})"
                )
        result["baseline"] = "not-applicable"
        # A tagged workflow_dispatch run is a validation source only. It
        # verifies the same bundle bytes but never authorizes a publication.
        if result["channel"] == "dry-run":
            result["decision"] = "DRY_RUN"
            mode = "DRY_RUN"
        elif result["event"] == "workflow_dispatch":
            result["decision"] = "DISPATCH_VALIDATION"
            mode = "DRY_RUN"
        else:
            result["decision"] = "RC"

    result["release_eligible"] = "true" if mode == "RELEASE" else "false"
    # A stable publication needs a stable manifest whose baseline gate passed.
    # An RC remains publishable as a prerelease, never as the stable release.
    result["stable_eligible"] = (
        "true" if mode == "RELEASE" and result["channel"] == "stable" else "false"
    )
    for key in (
        "release_eligible",
        "stable_eligible",
        "channel",
        "tag",
        "version",
        "commit",
        "run_id",
        "run_attempt",
        "evidence_sha256",
        "baseline",
        "decision",
        "rc_tag",
    ):
        if key in result and result[key] != "":
            emit(key, result[key])
    return 0


def cmd_baseline(args: argparse.Namespace) -> int:
    version = parse_version(args.version)
    if args.tag is not None:
        parse_tag(args.tag, version)
    else:
        raise EvidenceError("baseline requires --tag")
    first_stable, previous, decision = baseline_decision(
        Path(args.releases_json), version, args.tag
    )
    emit("query", "complete")
    emit("first_stable", "true" if first_stable else "false")
    if previous:
        emit("previous_stable", previous)
    emit("decision", decision)
    return 0


def cmd_upgrade_write(args: argparse.Namespace) -> int:
    version = parse_version(args.version)
    commit = parse_hex_commit(args.commit, "commit")
    releases = load_releases(Path(args.releases_json))
    previous = latest_published_stable(releases)
    if previous is None:
        raise EvidenceError("no previous stable release exists; nothing to upgrade from")
    if args.previous_stable != previous["tag_name"]:
        raise EvidenceError(
            f"--previous-stable {args.previous_stable!r} is not the latest stable "
            f"{previous['tag_name']!r}"
        )
    now = parse_time(args.now, "now") if args.now else now_utc()
    evidence = {
        "schema": UPGRADE_SCHEMA,
        "previous_stable": previous["tag_name"],
        "candidate_version": version,
        "candidate_commit": commit,
        "native_resume": bool(args.native_resume),
        "worker_resume": bool(args.worker_resume),
        "i1": bool(args.i1),
        "i2": bool(args.i2),
        "i3": bool(args.i3),
        "i4": bool(args.i4),
        "runtime_i1": bool(args.runtime_i1),
        "runtime_i2": bool(args.runtime_i2),
        "runtime_i3": bool(args.runtime_i3),
        "runtime_i4": bool(args.runtime_i4),
        "generated_at": now.strftime("%Y-%m-%dT%H:%M:%SZ"),
        "source_run_id": require_positive_int(args.source_run_id, "source-run-id"),
        "source_run_attempt": require_positive_int(
            args.source_run_attempt, "source-run-attempt"
        ),
    }
    encoded = (json.dumps(evidence, sort_keys=True, indent=2) + "\n").encode("utf-8")
    output = Path(args.output)
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_bytes(encoded)
    digest = Path(str(output) + ".sha256")
    digest.write_text(f"{sha256_bytes(encoded)}  {output.name}\n", encoding="utf-8")
    print(f"wrote {output} and {digest}", file=sys.stderr)
    for key, value in evidence.items():
        if isinstance(value, bool):
            emit(f"upgrade_{key}", "true" if value else "false")
    return 0


def cmd_bundle(args: argparse.Namespace) -> int:
    """Verify a just-produced bundle without requiring a completed run.

    The build/publish jobs of one tag push verify their own artifacts. The run
    metadata (completed/success) and cross-run trust can only be checked after
    this run finishes, so ``promotion`` does that for a stable release.
    """
    version = parse_version(args.version)
    commit = parse_hex_commit(args.commit, "commit")
    tag = args.tag or None
    now = parse_time(args.now, "now") if args.now else now_utc()
    evidence = Path(args.evidence)
    try:
        evidence_bytes = evidence.read_bytes()
    except OSError as error:
        raise EvidenceError(f"cannot read release evidence {evidence}: {error}") from error
    evidence_sha = read_digest(Path(args.digest), evidence, evidence_bytes)
    manifest = validate_manifest_shape(read_json(evidence, "release evidence"))
    assets = validate_asset_map(manifest, version)
    if manifest["version"] != version:
        raise EvidenceError(
            f"release evidence version {manifest['version']} is not {version}"
        )
    if manifest["commit"] != commit:
        raise EvidenceError("release evidence is not for the expected commit")
    if tag is None:
        if args.mode != "dry-run":
            raise EvidenceError("a bundle check without a tag must be a dry run")
        if (
            manifest["event"] != "workflow_dispatch"
            or manifest["tag"] is not None
            or manifest["channel"] != "dry-run"
            or manifest["provenance"] != PROVENANCE_DRY_RUN
        ):
            raise EvidenceError("dry-run bundle carries real release identity")
    else:
        found_version, channel, _ = parse_tag(tag, version)
        if channel == "stable":
            raise EvidenceError(
                "stable releases must use the promotion subcommand, not bundle"
            )
        if manifest["tag"] != tag or manifest["channel"] != channel:
            raise EvidenceError(f"release evidence does not describe tag {tag}")
        if manifest["event"] not in ("push", "workflow_dispatch"):
            raise EvidenceError(
                f"release evidence event {manifest['event']!r} is not a release build"
            )
        expected_provenance = (
            PROVENANCE_TAG_PUSH
            if manifest["event"] == "push"
            else PROVENANCE_DISPATCH
        )
        if manifest["provenance"] != expected_provenance:
            raise EvidenceError(
                f"release evidence provenance {manifest['provenance']!r} is not "
                f"{expected_provenance!r}"
            )
        if manifest["event"] == "push" and manifest["head_branch"] != tag:
            raise EvidenceError("tag-push evidence branch is not the tag")
        if args.expected_branch is not None:
            if manifest["event"] == "push":
                raise EvidenceError("--expected-branch is only for dispatch validation")
            if manifest["head_branch"] != args.expected_branch:
                raise EvidenceError(
                    f"dispatch evidence branch {manifest['head_branch']!r} is not "
                    f"{args.expected_branch!r}"
                )
        if args.require_push and manifest["event"] != "push":
            raise EvidenceError(
                "publishing requires tag-push evidence, not workflow_dispatch validation"
            )
        # The same-run check is the last gate before an RC prerelease. It
        # cannot wait for the run's own completion, but it can require the
        # long-suite and both runtime smokes to have run.
        require_qualified(manifest, "release evidence")
    generated = parse_time(manifest["generated_at"], "generated_at")
    if generated > now + timedelta(minutes=5):
        raise EvidenceError("release evidence is timestamped in the future")
    if now - generated > timedelta(days=args.max_age_days):
        raise EvidenceError("release evidence is older than the retention window")
    if args.dist_dir:
        validate_dist(Path(args.dist_dir), version, assets)
    emit("bundle_verified", "true")
    emit("version", version)
    emit("commit", commit)
    emit("channel", manifest["channel"])
    emit("evidence_sha256", evidence_sha)
    return 0


def cmd_upgrade_gate(args: argparse.Namespace) -> int:
    version = parse_version(args.version)
    commit = parse_hex_commit(args.commit, "commit")
    now = parse_time(args.now, "now") if args.now else now_utc()
    result = upgrade_gate(
        Path(args.releases_json),
        version=version,
        commit=commit,
        evidence_path=Path(args.upgrade_evidence) if args.upgrade_evidence else None,
        now=now,
        max_age_days=args.max_age_days,
        expected_source_run_id=(
            require_positive_int(args.source_run_id, "--source-run-id")
            if args.source_run_id is not None
            else None
        ),
        expected_source_run_attempt=(
            require_positive_int(args.source_run_attempt, "--source-run-attempt")
            if args.source_run_attempt is not None
            else None
        ),
    )
    emit("query", "complete")
    for key in (
        "first_release",
        "previous_stable",
        "upgrade_decision",
        "upgrade_evidence_run_id",
    ):
        if result.get(key):
            emit(key, result[key])
    return 0


def cmd_resolve_rc(args: argparse.Namespace) -> int:
    repository = args.repository or os.environ.get("GITHUB_REPOSITORY")
    if not repository:
        raise EvidenceError("--repository or GITHUB_REPOSITORY is required")
    commit = parse_hex_commit(args.commit, "commit")
    version = parse_version(args.version)
    now = parse_time(args.now, "now") if args.now else now_utc()
    runs = load_workflow_runs(Path(args.runs_json))
    releases = load_releases(Path(args.releases_json))
    candidates: dict[int, dict[str, Any]] = {}
    expired: list[str] = []
    for run in runs:
        if run.get("path") != args.workflow_path:
            continue
        if run.get("event") != "push":
            continue
        if run.get("status") != "completed" or run.get("conclusion") != "success":
            continue
        head_sha = run.get("head_sha")
        if not isinstance(head_sha, str) or head_sha != commit:
            continue
        for field in ("repository", "head_repository"):
            source = run.get(field)
            name = source.get("full_name") if isinstance(source, dict) else None
            if not isinstance(name, str) or name.casefold() != repository.casefold():
                raise EvidenceError(
                    f"matching workflow run has an untrusted {field} {name!r}; "
                    f"expected {repository!r}"
                )
        branch = run.get("head_branch")
        if not isinstance(branch, str):
            continue
        try:
            found_version, channel, rc_number = parse_tag(branch, version)
        except EvidenceError:
            continue
        if channel != "rc" or rc_number is None or found_version != version:
            continue
        if not run_is_fresh(run, now, args.max_age_days, "RC run"):
            expired.append(branch)
            continue
        run_id = require_positive_int(run.get("id"), "RC run id")
        attempt = require_positive_int(run.get("run_attempt"), "RC run attempt")
        # A re-run of the same tag push keeps one run id and increments the
        # attempt. The manifest records the exact attempt that wrote it; the
        # promotion check requires the run metadata and manifest to agree.
        candidates[run_id] = {
            "tag": branch,
            "id": run_id,
            "attempt": attempt,
            "url": run.get("html_url") if isinstance(run.get("html_url"), str) else "",
        }
    if not candidates:
        if expired:
            raise BlockedError(
                "the only eligible RC run(s) are older than the "
                f"{args.max_age_days}-day Actions retention window: {sorted(set(expired))}"
            )
        raise BlockedError("no unique eligible RC tag-push run exists for this commit")
    if len(candidates) > 1:
        raise BlockedError(
            "ambiguous RC evidence: multiple successful RC runs match "
            + ", ".join(str(run_id) for run_id in sorted(candidates))
        )
    selected = next(iter(candidates.values()))
    ensure_published_prerelease(releases, selected["tag"], version)
    emit("rc_tag", selected["tag"])
    emit("rc_run_id", str(selected["id"]))
    emit("rc_run_attempt", str(selected["attempt"]))
    if selected["url"]:
        emit("rc_run_url", selected["url"])
    emit("rc_evidence_artifact", "release-evidence")
    emit("rc_bundle_artifact", "release-bundle")
    return 0


def verify_artifact_digests(args: argparse.Namespace) -> None:
    """Check downloaded artifact archives against the Actions API digests."""
    for label, artifact, digest, file_flag, digest_flag in (
        (
            "release bundle",
            args.bundle_file,
            args.bundle_digest,
            "--bundle-file",
            "--bundle-digest",
        ),
        (
            "release evidence",
            args.evidence_artifact_file,
            args.evidence_artifact_digest,
            "--evidence-artifact-file",
            "--evidence-artifact-digest",
        ),
    ):
        if not artifact and not digest:
            continue
        if not artifact or not digest:
            raise EvidenceError(
                f"{label} verification needs both {file_flag} and {digest_flag}"
            )
        expected = digest
        if expected.startswith("sha256:"):
            expected = expected[len("sha256:") :]
        if not HASH_RE.fullmatch(expected):
            raise EvidenceError(
                f"{digest_flag} must be the artifact API sha256 digest "
                "(sha256:<hex> or <hex>)"
            )
        actual = sha256_file(Path(artifact))
        if actual != expected:
            raise EvidenceError(
                f"downloaded {label} does not match the Actions artifact digest: "
                f"API {expected}, bytes {actual}"
            )


def cmd_validate_run(args: argparse.Namespace) -> int:
    """Read-only validation of an earlier no-tag dispatch run.

    This is the dispatch ``mode=promote`` path. It verifies the earlier run and
    bundle with the same repository/workflow/branch/freshness/artifact-digest/
    manifest/asset/release-history checks as stable promotion, but it never
    accepts a release tag and never authorizes publication.
    """
    repository = args.repository or os.environ.get("GITHUB_REPOSITORY")
    if not repository:
        raise EvidenceError("--repository or GITHUB_REPOSITORY is required")
    expected_commit = parse_hex_commit(args.expected_commit, "expected commit")
    if not args.expected_branch:
        raise EvidenceError("--expected-branch is required for a dispatch validation")
    now = parse_time(args.now, "now") if args.now else now_utc()
    verify_artifact_digests(args)
    result = verify_bundle(
        run_json=Path(args.run_json),
        evidence=Path(args.evidence),
        digest=Path(args.digest),
        repository=repository,
        workflow_path=args.workflow_path,
        commit=expected_commit,
        tag=None,
        default_branch=args.default_branch,
        expected_branch=args.expected_branch,
        dist=Path(args.dist_dir),
        now=now,
        max_age_days=args.max_age_days,
        decision="DRY_RUN",
    )
    if result["event"] != "workflow_dispatch":
        raise EvidenceError("a dispatch validation must come from workflow_dispatch")
    # Share the complete-history and upgrade checks with stable promotion.
    upgrade = upgrade_gate(
        Path(args.releases_json),
        version=result["version"],
        commit=expected_commit,
        evidence_path=Path(args.upgrade_evidence) if args.upgrade_evidence else None,
        now=now,
        max_age_days=args.max_age_days,
        expected_source_run_id=require_positive_int(
            int(result["run_id"]), "evidence run_id"
        ),
        expected_source_run_attempt=require_positive_int(
            int(result["run_attempt"]), "evidence run_attempt"
        ),
    )
    result.update(
        {
            "validation_only": "true",
            "release_eligible": "false",
            "stable_eligible": "false",
            "decision": "DRY_RUN_VALIDATION",
            "upgrade_decision": upgrade["upgrade_decision"],
            "first_release": upgrade["first_release"],
        }
    )
    if upgrade["previous_stable"]:
        result["previous_stable"] = upgrade["previous_stable"]
    if upgrade["upgrade_evidence_run_id"]:
        result["upgrade_evidence_run_id"] = upgrade["upgrade_evidence_run_id"]
    for key in (
        "validation_only",
        "release_eligible",
        "stable_eligible",
        "decision",
        "channel",
        "version",
        "commit",
        "run_id",
        "run_attempt",
        "evidence_sha256",
        "upgrade_decision",
        "previous_stable",
        "first_release",
        "upgrade_evidence_run_id",
    ):
        if key in result and result[key] != "":
            emit(key, result[key])
    return 0


def cmd_promotion(args: argparse.Namespace) -> int:
    repository = args.repository or os.environ.get("GITHUB_REPOSITORY")
    if not repository:
        raise EvidenceError("--repository or GITHUB_REPOSITORY is required")
    commit = parse_hex_commit(args.commit, "commit")
    now = parse_time(args.now, "now") if args.now else now_utc()
    rc_manifest = validate_manifest_shape(
        read_json(Path(args.evidence), "RC release evidence")
    )
    rc_tag = rc_manifest.get("tag")
    if not isinstance(rc_tag, str):
        raise EvidenceError("RC evidence does not name an RC tag")
    version, channel, rc_number = parse_tag(rc_tag)
    if channel != "rc" or rc_number is None:
        raise EvidenceError(f"RC evidence tag is not an RC: {rc_tag}")
    if rc_manifest.get("commit") != commit:
        raise EvidenceError("RC evidence is not for the expected commit")
    if rc_manifest.get("event") != "push":
        raise EvidenceError("RC evidence is not from a tag-push run")
    verify_artifact_digests(args)
    result = verify_bundle(
        run_json=Path(args.run_json),
        evidence=Path(args.evidence),
        digest=Path(args.digest),
        repository=repository,
        workflow_path=args.workflow_path,
        commit=commit,
        tag=rc_tag,
        default_branch=args.default_branch,
        expected_branch=None,
        dist=Path(args.dist_dir),
        now=now,
        max_age_days=args.max_age_days,
        decision="RELEASE",
    )
    if result["channel"] != "rc":
        raise EvidenceError("RC evidence is not an RC run")
    releases = load_releases(Path(args.releases_json))
    ensure_published_prerelease(releases, rc_tag, version)
    target = args.target_tag or None
    if target is not None:
        target_version, target_channel, target_rc = parse_tag(target)
        if target_channel != "stable" or target_rc is not None:
            raise EvidenceError(f"target tag is not a stable release tag: {target}")
        if target_version != version:
            raise EvidenceError(
                f"target stable tag {target} does not match RC version {version}"
            )
        if any(
            release["tag_name"] == target
            and not release["draft"]
            and not release["prerelease"]
            for release in releases
        ):
            raise EvidenceError(f"stable release {target} already exists")
    upgrade = upgrade_gate(
        Path(args.releases_json),
        version=version,
        commit=commit,
        evidence_path=Path(args.upgrade_evidence) if args.upgrade_evidence else None,
        now=now,
        max_age_days=args.max_age_days,
        expected_source_run_id=require_positive_int(
            rc_manifest["run_id"], "RC evidence run_id"
        ),
        expected_source_run_attempt=require_positive_int(
            rc_manifest["run_attempt"], "RC evidence run_attempt"
        ),
    )
    result.update(
        {
            "promotion_eligible": "true",
            "decision": "PROMOTE_RC",
            "rc_tag": rc_tag,
            "version": version,
            "commit": commit,
            "upgrade_decision": upgrade["upgrade_decision"],
            "first_release": upgrade["first_release"],
        }
    )
    if upgrade["previous_stable"]:
        result["previous_stable"] = upgrade["previous_stable"]
    if upgrade["upgrade_evidence_run_id"]:
        result["upgrade_evidence_run_id"] = upgrade["upgrade_evidence_run_id"]
    if target is not None:
        result["target_tag"] = target
    for key in (
        "promotion_eligible",
        "decision",
        "rc_tag",
        "target_tag",
        "version",
        "commit",
        "run_id",
        "run_attempt",
        "evidence_sha256",
        "upgrade_decision",
        "previous_stable",
        "first_release",
        "upgrade_evidence_run_id",
    ):
        if key in result and result[key] != "":
            emit(key, result[key])
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    writer = subparsers.add_parser("write", help="write a release evidence manifest")
    writer.add_argument("--repository", required=True)
    writer.add_argument("--workflow-path", default=DEFAULT_WORKFLOW_PATH)
    writer.add_argument("--run-id", required=True, type=int)
    writer.add_argument("--run-attempt", required=True, type=int, default=1)
    writer.add_argument("--version", required=True)
    writer.add_argument("--commit", required=True)
    writer.add_argument("--tag")
    writer.add_argument("--dry-run", action="store_true")
    writer.add_argument(
        "--dispatch-run",
        action="store_true",
        help="tag input on a workflow_dispatch run; trusted only through an explicit run id",
    )
    writer.add_argument(
        "--head-branch",
        help="exact branch that ran the workflow (required for dispatch validation)",
    )
    writer.add_argument("--long-tests", action="store_true")
    writer.add_argument("--native-checkpoint", action="store_true")
    writer.add_argument("--worker-checkpoint", action="store_true")
    writer.add_argument("--dist-dir", required=True)
    writer.add_argument("--output", required=True)
    writer.add_argument("--generated-at")
    writer.set_defaults(func=cmd_write)

    verifier = subparsers.add_parser("verify", help="verify release evidence")
    verifier.add_argument("--run-json", required=True)
    verifier.add_argument("--evidence", required=True)
    verifier.add_argument("--digest", required=True)
    verifier.add_argument("--dist-dir")
    verifier.add_argument("--repository")
    verifier.add_argument("--workflow-path", default=DEFAULT_WORKFLOW_PATH)
    verifier.add_argument("--tag")
    verifier.add_argument("--commit", required=True)
    verifier.add_argument("--default-branch", default="main")
    verifier.add_argument(
        "--expected-branch",
        help="exact branch a workflow_dispatch validation must come from",
    )
    verifier.add_argument("--releases-json")
    verifier.add_argument("--now")
    verifier.add_argument("--max-age-days", type=int, default=DEFAULT_MAX_AGE_DAYS)
    verifier.set_defaults(func=cmd_verify)

    baseline = subparsers.add_parser("baseline", help="check for a previous stable release")
    baseline.add_argument("--releases-json", required=True)
    baseline.add_argument("--version", required=True)
    baseline.add_argument("--tag", required=True)
    baseline.set_defaults(func=cmd_baseline)

    upgrade_writer = subparsers.add_parser(
        "upgrade-write", help="record real previous-release upgrade evidence"
    )
    upgrade_writer.add_argument("--releases-json", required=True)
    upgrade_writer.add_argument("--version", required=True)
    upgrade_writer.add_argument("--commit", required=True)
    upgrade_writer.add_argument("--previous-stable", required=True)
    upgrade_writer.add_argument("--source-run-id", required=True, type=int)
    upgrade_writer.add_argument("--source-run-attempt", type=int, default=1)
    for flag in (
        "native-resume",
        "worker-resume",
        "i1",
        "i2",
        "i3",
        "i4",
        "runtime-i1",
        "runtime-i2",
        "runtime-i3",
        "runtime-i4",
    ):
        upgrade_writer.add_argument(f"--{flag}", action="store_true")
    upgrade_writer.add_argument("--output", required=True)
    upgrade_writer.add_argument("--now")
    upgrade_writer.set_defaults(func=cmd_upgrade_write)

    bundle = subparsers.add_parser(
        "bundle", help="verify a just-produced RC/dry-run bundle in the same run"
    )
    bundle.add_argument("--evidence", required=True)
    bundle.add_argument("--digest", required=True)
    bundle.add_argument("--dist-dir")
    bundle.add_argument("--tag")
    bundle.add_argument("--version", required=True)
    bundle.add_argument("--commit", required=True)
    bundle.add_argument("--mode", choices=["release", "dry-run"], default="release")
    bundle.add_argument(
        "--require-push",
        action="store_true",
        help="reject tagged workflow_dispatch validation evidence",
    )
    bundle.add_argument(
        "--expected-branch",
        help="exact branch dispatch validation evidence must come from",
    )
    bundle.add_argument("--now")
    bundle.add_argument("--max-age-days", type=int, default=DEFAULT_MAX_AGE_DAYS)
    bundle.set_defaults(func=cmd_bundle)

    gate = subparsers.add_parser(
        "upgrade-gate", help="require proven upgrade evidence after a previous stable"
    )
    gate.add_argument("--releases-json", required=True)
    gate.add_argument("--version", required=True)
    gate.add_argument("--commit", required=True)
    gate.add_argument("--upgrade-evidence")
    gate.add_argument(
        "--source-run-id",
        type=int,
        help="require the evidence to come from this exact run (the candidate's own)",
    )
    gate.add_argument(
        "--source-run-attempt",
        type=int,
        help="require the evidence to come from this exact attempt",
    )
    gate.add_argument("--now")
    gate.add_argument("--max-age-days", type=int, default=DEFAULT_MAX_AGE_DAYS)
    gate.set_defaults(func=cmd_upgrade_gate)

    resolver = subparsers.add_parser(
        "resolve-rc", help="locate the unique successful RC tag-push run for a commit"
    )
    resolver.add_argument("--runs-json", required=True)
    resolver.add_argument("--releases-json", required=True)
    resolver.add_argument("--repository")
    resolver.add_argument("--workflow-path", default=DEFAULT_WORKFLOW_PATH)
    resolver.add_argument("--version", required=True)
    resolver.add_argument("--commit", required=True)
    resolver.add_argument("--now")
    resolver.add_argument("--max-age-days", type=int, default=DEFAULT_MAX_AGE_DAYS)
    resolver.set_defaults(func=cmd_resolve_rc)

    validator = subparsers.add_parser(
        "validate-run",
        help="read-only validation of an earlier no-tag dispatch run",
    )
    validator.add_argument("--run-json", required=True)
    validator.add_argument("--evidence", required=True)
    validator.add_argument("--digest", required=True)
    validator.add_argument("--dist-dir", required=True)
    validator.add_argument("--releases-json", required=True)
    validator.add_argument("--repository")
    validator.add_argument("--workflow-path", default=DEFAULT_WORKFLOW_PATH)
    validator.add_argument("--expected-commit", required=True)
    validator.add_argument("--expected-branch", required=True)
    validator.add_argument("--default-branch", default="main")
    validator.add_argument("--upgrade-evidence")
    validator.add_argument("--bundle-file")
    validator.add_argument("--bundle-digest")
    validator.add_argument("--evidence-artifact-file")
    validator.add_argument("--evidence-artifact-digest")
    validator.add_argument("--now")
    validator.add_argument("--max-age-days", type=int, default=DEFAULT_MAX_AGE_DAYS)
    validator.set_defaults(func=cmd_validate_run)

    promotion = subparsers.add_parser(
        "promotion", help="verify an RC bundle for reuse by a stable release without rebuilding"
    )
    promotion.add_argument("--run-json", required=True)
    promotion.add_argument("--evidence", required=True)
    promotion.add_argument("--digest", required=True)
    promotion.add_argument("--dist-dir", required=True)
    promotion.add_argument("--releases-json", required=True)
    promotion.add_argument("--repository")
    promotion.add_argument("--workflow-path", default=DEFAULT_WORKFLOW_PATH)
    promotion.add_argument("--commit", required=True)
    promotion.add_argument("--default-branch", default="main")
    promotion.add_argument("--target-tag")
    promotion.add_argument("--upgrade-evidence")
    promotion.add_argument("--bundle-file")
    promotion.add_argument("--bundle-digest")
    promotion.add_argument("--evidence-artifact-file")
    promotion.add_argument("--evidence-artifact-digest")
    promotion.add_argument("--now")
    promotion.add_argument("--max-age-days", type=int, default=DEFAULT_MAX_AGE_DAYS)
    promotion.set_defaults(func=cmd_promotion)
    return parser


def main() -> int:
    args = build_parser().parse_args()
    try:
        if getattr(args, "max_age_days", DEFAULT_MAX_AGE_DAYS) < 1:
            raise EvidenceError("--max-age-days must be at least 1")
        if args.command == "write" and args.run_attempt < 1:
            raise EvidenceError("--run-attempt must be at least 1")
        return args.func(args)
    except BlockedError as error:
        print(f"BLOCKED: {error}", file=sys.stderr)
        return 2
    except EvidenceError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
