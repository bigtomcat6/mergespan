# SPDX-License-Identifier: AGPL-3.0-only
import json
import sys


def check_rows(before, after, delivery=None):
    if after["all_receipts"] != before["all_receipts"]:
        raise SystemExit("receipt rows changed")
    prior = before["all_attempts"]
    current = after["all_attempts"]
    if current == prior:
        return
    # Exact ordered prefix, plus at most one duplicate diagnostic for a
    # replayed delivery already present in the legacy receipt table.
    if (delivery is not None and len(current) == len(prior) + 1 and current[:-1] == prior
            and current[-1][1] == delivery and current[-1][-1] == "duplicate"
            and any(row[0] == delivery for row in before["all_receipts"])):
        return
    raise SystemExit("attempt rows changed outside the allowed legacy replay diagnostic")


if __name__ == "__main__":
    phase, before, after, *delivery = sys.argv[1:]
    try:
        check_rows(json.loads(before), json.loads(after), *delivery)
    except SystemExit as error:
        raise SystemExit(f"{phase}: {error}") from None
