#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Validate the Worker qualification log before its result becomes evidence.

The Worker harness runs extracted release packages in local workerd and prints
one exact line per proven level:

    WORKER_PROOF upgrade resume PASS
    WORKER_PROOF upgrade I1 PASS
    ...
    WORKER_PROOF upgrade legacy-v1 PASS

A same-version run uses the ``same-version`` mode instead. The marker is the
claim; this checker requires exactly one expected marker of every level in the
run it belongs to. Missing, duplicated, malformed or wrong-mode markers are
BLOCKED, so a green command exit cannot be turned into a partial or borrowed
claim.

The caller still owns the exit status of the smoke command. In the release
workflow the command is captured with ``set -o pipefail`` and ``tee`` so a
failed harness aborts before this checker runs.

Only Python 3.11+ standard-library modules are used. This script never talks
to the network.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

PROOF_MODES = ("upgrade", "same-version")
PROOF_LEVELS = ("resume", "I1", "I2", "I3", "I4", "legacy-v1")
PROOF_RE = re.compile(
    r"WORKER_PROOF (upgrade|same-version) "
    r"(resume|I1|I2|I3|I4|legacy-v1) PASS"
)


class ProofError(Exception):
    """A worker proof log that cannot support the requested evidence."""


def read_log(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8", errors="replace")
    except OSError as error:
        raise ProofError(f"cannot read Worker proof log {path}: {error}") from error


def validate(log: str, expected_mode: str) -> dict[str, int]:
    seen: dict[str, int] = {}
    problems: list[str] = []
    for number, line in enumerate(log.splitlines(), 1):
        if "WORKER_PROOF" not in line:
            continue
        match = PROOF_RE.fullmatch(line)
        if match is None:
            problems.append(
                f"line {number} is a malformed WORKER_PROOF marker: {line!r}"
            )
            continue
        mode, level = match.groups()
        if mode != expected_mode:
            problems.append(
                f"line {number} proves mode {mode!r}, not {expected_mode!r}"
            )
            continue
        if level in seen:
            problems.append(
                f"line {number} repeats level {level!r} already proven on line "
                f"{seen[level]}"
            )
            continue
        seen[level] = number

    missing = [level for level in PROOF_LEVELS if level not in seen]
    if missing:
        problems.append("missing expected level(s): " + ", ".join(missing))
    if problems:
        raise ProofError(
            f"Worker {expected_mode} qualification log is not complete: "
            + "; ".join(problems)
        )
    return seen


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--log", required=True, help="captured Worker smoke output")
    parser.add_argument("--mode", required=True, choices=PROOF_MODES)
    args = parser.parse_args()

    try:
        seen = validate(read_log(Path(args.log)), args.mode)
    except ProofError as error:
        print(f"BLOCKED: {error}", file=sys.stderr)
        return 2

    print(f"WORKER_PROOF_VERIFIED={args.mode}")
    for level in PROOF_LEVELS:
        print(f"WORKER_PROOF_LEVEL_{level}=line {seen[level]}")
    return 0


if __name__ == "__main__":
    sys.exit(main())