# SPDX-License-Identifier: AGPL-3.0-only
import runpy
import unittest
from pathlib import Path

check_rows = runpy.run_path(str(Path(__file__).with_name("checkpoint-smoke-rows.py")))["check_rows"]

DELIVERY = "original"
RECEIPT = [DELIVERY, 100]
PROCESSED = [1, DELIVERY, 100, "pull_request", "labeled", "processed"]
DUPLICATE = [2, DELIVERY, 101, "pull_request", "labeled", "duplicate"]


def snapshot(receipts=(), attempts=()):
    return {"all_receipts": list(receipts), "all_attempts": list(attempts)}


class CheckRows(unittest.TestCase):
    def test_replay_allows_one_legacy_duplicate(self):
        before = snapshot([RECEIPT], [PROCESSED])
        check_rows(before, before, DELIVERY)
        check_rows(before, snapshot([RECEIPT], [PROCESSED, DUPLICATE]), DELIVERY)

    def test_replay_rejects_multiple_legacy_duplicates(self):
        before = snapshot([RECEIPT], [PROCESSED])
        second = [3, *DUPLICATE[1:]]
        with self.assertRaises(SystemExit):
            check_rows(before, snapshot([RECEIPT], [PROCESSED, DUPLICATE, second]), DELIVERY)

    def test_replay_rejects_duplicate_without_legacy_receipt(self):
        with self.assertRaises(SystemExit):
            check_rows(snapshot(), snapshot(attempts=[DUPLICATE]), DELIVERY)

    def test_distinct_input_cannot_add_even_a_duplicate_under_the_old_key(self):
        before = snapshot([RECEIPT], [PROCESSED])
        for extra in (DUPLICATE, [2, "state:123", 101, None, None, "processed"]):
            with self.subTest(extra=extra), self.assertRaises(SystemExit):
                check_rows(before, snapshot([RECEIPT], [PROCESSED, extra]))

    def test_distinct_input_cannot_remove_attempts(self):
        with self.assertRaises(SystemExit):
            check_rows(snapshot([RECEIPT], [PROCESSED]), snapshot([RECEIPT]))


if __name__ == "__main__":
    unittest.main()
