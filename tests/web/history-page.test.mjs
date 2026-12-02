// SPDX-License-Identifier: AGPL-3.0-only
import assert from "node:assert/strict";
import { test } from "node:test";
import { refreshHistoryPage } from "../../web/js/history-page.js";

test("history refresh bridges a new page to the cached prefix without replacing the tail cursor", async () => {
  const cursors = [];
  const pages = new Map([
    [null, { events: [{ id: "9" }, { id: "8" }], next_cursor: "8" }],
    ["8", { events: [{ id: "7" }, { id: "6" }], next_cursor: "6" }],
  ]);
  const load = async (cursor) => {
    cursors.push(cursor);
    return pages.get(cursor);
  };
  const known = new Set(["6", "5", "4", "3"]);
  const events = [{ id: "9" }, { id: "8" }, { id: "7" }, { id: "6" }];
  for (const tail of ["3", null]) {
    cursors.length = 0;
    assert.deepEqual(await refreshHistoryPage(load, known, tail), {
      events,
      next_cursor: tail,
    });
    assert.deepEqual(cursors, [null, "8"]);
  }
});

test("history refresh uses the first cursor with no cache and stops at exhaustion without overlap", async () => {
  const head = { events: [{ id: "9" }], next_cursor: "9" };
  const next = { events: [{ id: "8" }], next_cursor: null };
  const load = async (cursor) => (cursor === null ? head : next);
  assert.deepEqual(await refreshHistoryPage(load, new Set(), null), head);
  assert.deepEqual(await refreshHistoryPage(load, new Set(["7"]), "7"), {
    events: [{ id: "9" }, { id: "8" }],
    next_cursor: null,
  });
});
