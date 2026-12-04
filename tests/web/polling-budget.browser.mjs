// SPDX-License-Identifier: AGPL-3.0-only
// Opt-in: PLAYWRIGHT_MODULE=/path/to/playwright/index.mjs node --test tests/web/polling-budget.browser.mjs
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import { after, before, test } from "node:test";
import { pathToFileURL } from "node:url";

const { chromium } = await import(
  process.env.PLAYWRIGHT_MODULE
    ? pathToFileURL(process.env.PLAYWRIGHT_MODULE)
    : "playwright"
);
const server = createServer(async (req, res) => {
  try {
    const path = new URL(req.url, "http://localhost").pathname;
    const ext = path.match(/\.(\w+)$/)?.[1] || "html";
    const type = {
      html: "text/html",
      js: "text/javascript",
      css: "text/css",
      svg: "image/svg+xml",
      json: "application/json",
    };
    const file = new URL(
      "../../web" + (ext === "html" ? "/index.html" : path),
      import.meta.url,
    );
    res.setHeader("content-type", type[ext] || "application/octet-stream");
    res.end(await readFile(file));
  } catch {
    res.writeHead(404).end();
  }
});
let browser, origin;
before(async () => {
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  origin = `http://127.0.0.1:${server.address().port}`;
  browser = await chromium.launch({ channel: "chrome" });
});
after(async () => {
  await browser?.close();
  server.close();
});

const widgets = "/acme/widgets?mock=1";
const count = (page, key) =>
  page.evaluate((key) => calls.filter((call) => call === key).length, key);
const clear = (page) =>
  page.evaluate(() => {
    calls.length = 0;
    completed.length = 0;
  });
const settle = (page, keys) =>
  page.waitForFunction(
    (keys) => keys.every((key) => completed.includes(key)),
    keys,
  );
const advance = async (page, ms) => {
  await page.clock.runFor(ms);
  await page.evaluate(() => new Promise((resolve) => queueMicrotask(resolve)));
};
const homeLoaded = (page) =>
  Promise.all([
    page.locator(".candidate-card").waitFor(),
    settle(page, [
      "widgets:state",
      "widgets:events",
      "widgets:stats",
      "widgets:setup",
    ]),
  ]);
const eventsLoaded = (page) =>
  Promise.all([
    page.locator(".events-page").waitFor(),
    settle(page, ["widgets:state", "widgets:events"]),
  ]);
const statsLoaded = (page) =>
  Promise.all([
    page.locator(".stats-page").waitFor(),
    settle(page, ["widgets:state", "widgets:stats"]),
  ]);

function scenario(name, run) {
  test(name, async () => {
    const context = await browser.newContext({ locale: "en-US" });
    try {
      await context.route("**/*", (route) =>
        route
          .request()
          .url()
          .startsWith(origin + "/")
          ? route.continue()
          : route.abort(),
      );
      const page = await context.newPage();
      const errors = [];
      page.on("pageerror", (error) => errors.push(error.message));
      page.setDefaultTimeout(5000);
      await page.clock.install();
      await page.route("**/js/main.js", async (route) => {
        const response = await route.fetch();
        const body =
          `import {MockTransport} from './mock.js';
          window.calls = []; window.completed = []; window.mutators = {};
          window.responders ??= {}; window.failures = {};
          const request = MockTransport.prototype.request;
          MockTransport.prototype.request = async function(input) {
            const url = new URL(input.path, location.origin);
            const parts = url.pathname.split('/').filter(Boolean);
            const repo = parts[4];
            const endpoint = parts[5];
            const key = [repo, endpoint, url.searchParams.get('kinds'), url.searchParams.get('result')]
              .filter(Boolean).join(':');
            calls.push(key);
            let result;
            try {
              if (responders[key]) {
                result = await responders[key](input, () => request.call(this, input));
              } else if (failures[key] > 0) {
                failures[key] -= 1;
                throw new Error('Fixture failure');
              } else {
                result = await request.call(this, input);
              }
              const mutate = mutators[key];
              if (mutate) result = mutate(result) ?? result;
            } finally {
              completed.push(key);
            }
            return result;
          };\n` + (await response.text());
        await route.fulfill({ response, body });
      });
      await run(page);
      assert.deepEqual(errors, []);
    } finally {
      await context.close();
    }
  });
}

scenario(
  "home polls state and events at 15s, stats at 5m, and setup only on load/actions",
  async (page) => {
    await page.goto(origin + widgets);
    await homeLoaded(page);
    assert.equal(await count(page, "widgets:setup"), 1);

    await clear(page);
    await advance(page, 15000);
    await settle(page, ["widgets:state", "widgets:events"]);
    assert.equal(await count(page, "widgets:state"), 1);
    assert.equal(await count(page, "widgets:events"), 1);
    assert.equal(await count(page, "widgets:stats"), 0);
    assert.equal(await count(page, "widgets:setup"), 0);

    await clear(page);
    await advance(page, 15000);
    await settle(page, ["widgets:state", "widgets:events"]);
    assert.equal(await count(page, "widgets:state"), 1);
    assert.equal(await count(page, "widgets:events"), 1);
    assert.equal(await count(page, "widgets:stats"), 0);
    assert.equal(await count(page, "widgets:setup"), 0);

    await clear(page);
    await advance(page, 270000);
    await settle(page, ["widgets:state", "widgets:events", "widgets:stats"]);
    assert.ok((await count(page, "widgets:stats")) >= 1);
    assert.equal(await count(page, "widgets:setup"), 0);

    await clear(page);
    await page.getByRole("button", { name: "Reconcile", exact: true }).click();
    await settle(page, ["widgets:reconcile", "widgets:setup"]);
    await settle(page, ["widgets:state", "widgets:events"]);
    assert.ok((await count(page, "widgets:setup")) >= 1);
    assert.equal(await count(page, "widgets:stats"), 0);

    await clear(page);
    await advance(page, 15000);
    await settle(page, ["widgets:state", "widgets:events"]);
    assert.equal(await count(page, "widgets:setup"), 0);
  },
);

scenario(
  "statistics polls state at 15s and stats no faster than 5m without setup reads",
  async (page) => {
    await page.goto(origin + "/acme/widgets/statistics?mock=1");
    await statsLoaded(page);
    assert.equal(await count(page, "widgets:stats"), 1);

    await clear(page);
    await advance(page, 15000);
    await settle(page, ["widgets:state"]);
    assert.equal(await count(page, "widgets:state"), 1);
    assert.equal(await count(page, "widgets:stats"), 0);
    assert.equal(await count(page, "widgets:setup"), 0);

    await clear(page);
    await advance(page, 285000);
    await settle(page, ["widgets:state", "widgets:stats"]);
    assert.ok((await count(page, "widgets:stats")) >= 1);
    assert.equal(await count(page, "widgets:setup"), 0);
  },
);

scenario("events polls state and events at 15s and renders new events", async (page) => {
  await page.goto(origin + "/acme/widgets/events?mock=1");
  await eventsLoaded(page);
  await clear(page);
  await page.evaluate(() => {
    mutators["widgets:events"] = (result) => {
      result.data.events = [
        {
          id: "polled-event",
          at_ms: Date.now(),
          pr: 4242,
          title: "Polled activity",
          kind: "merged",
          source: "system",
          actor: "poll",
          detail: {
            type: "merged",
            matched: true,
            merge_sha: "1".repeat(40),
            parent_sha: "2".repeat(40),
            tree_sha: "3".repeat(40),
          },
        },
        ...result.data.events,
      ];
      return result;
    };
  });
  await advance(page, 15000);
  await settle(page, ["widgets:state", "widgets:events"]);
  assert.equal(await count(page, "widgets:state"), 1);
  assert.equal(await count(page, "widgets:events"), 1);
  assert.equal(await count(page, "widgets:setup"), 0);
  await page.locator('[data-event-id="polled-event"]').waitFor();
  await page.getByText("#4242", { exact: true }).waitFor();
});

scenario("home renders the polled state and recent events", async (page) => {
  await page.goto(origin + widgets);
  await homeLoaded(page);
  await clear(page);
  await page.evaluate(() => {
    mutators["widgets:state"] = (result) => {
      result.data.active.title = "Polled candidate title";
      return result;
    };
    mutators["widgets:events"] = (result) => {
      result.data.events = [
        {
          id: "polled-home-event",
          at_ms: Date.now(),
          pr: 999,
          title: "Polled home activity",
          kind: "merged",
          source: "system",
          actor: "poll",
          detail: { type: "merged", matched: false },
        },
        ...result.data.events,
      ];
      return result;
    };
  });
  await advance(page, 15000);
  await settle(page, ["widgets:state", "widgets:events"]);
  await page.getByText("Polled candidate title", { exact: true }).waitFor();
  await page.getByText("Polled home activity", { exact: true }).waitFor();
});

scenario("hidden pages pause polling and visible pages resume it", async (page) => {
  await page.goto(origin + widgets);
  await homeLoaded(page);
  await clear(page);
  await page.evaluate(() => {
    Object.defineProperty(document, "hidden", {
      configurable: true,
      get: () => true,
    });
    document.dispatchEvent(new Event("visibilitychange"));
  });
  await advance(page, 60000);
  assert.equal(await page.evaluate(() => calls.length), 0);

  await page.evaluate(() => {
    Object.defineProperty(document, "hidden", {
      configurable: true,
      get: () => false,
    });
    document.dispatchEvent(new Event("visibilitychange"));
  });
  await settle(page, ["widgets:state", "widgets:events"]);
  assert.ok((await count(page, "widgets:state")) >= 1);
  assert.ok((await count(page, "widgets:events")) >= 1);
  assert.equal(await count(page, "widgets:setup"), 0);
  assert.equal(await count(page, "widgets:stats"), 0);
});

scenario(
  "polling keeps a cached setup panel and queue mutations do not reread setup",
  async (page) => {
    await page.goto(origin + widgets);
    await homeLoaded(page);
    const banner = page.locator(".setup-banner");
    await banner.waitFor();

    await clear(page);
    await advance(page, 15000);
    await settle(page, ["widgets:state", "widgets:events"]);
    assert.equal(await count(page, "widgets:setup"), 0);
    await banner.waitFor();

    await clear(page);
    await page.getByRole("button", { name: "Jump", exact: true }).first().click();
    await page.getByRole("button", { name: "Jump queue", exact: true }).click();
    await settle(page, ["widgets:prs"]);
    await settle(page, ["widgets:state", "widgets:events"]);
    assert.equal(await count(page, "widgets:setup"), 0);
    await banner.waitFor();

    await clear(page);
    await page.getByRole("button", { name: "Reconcile", exact: true }).click();
    await settle(page, ["widgets:reconcile", "widgets:setup"]);
    assert.ok((await count(page, "widgets:setup")) >= 1);
  },
);

scenario(
  "a statistics filter change survives a concurrent state poll",
  async (page) => {
    await page.goto(origin + "/acme/widgets/statistics?mock=1");
    await statsLoaded(page);
    await page.evaluate(() => {
      window.holdStats = true;
      responders["widgets:stats"] = async (input, original) => {
        const result = await original();
        if (!window.holdStats) return result;
        window.holdStats = false;
        result.data.totals.enqueues = 987654;
        window.statsHeld = true;
        await new Promise((resolve) => {
          window.releaseStats = resolve;
        });
        return result;
      };
    });
    await page.locator(".range-select").selectOption("30d");
    await page.waitForFunction(() => window.statsHeld);
    await clear(page);
    await advance(page, 15000);
    await settle(page, ["widgets:state"]);
    await page.evaluate(() => releaseStats());
    await settle(page, ["widgets:stats"]);
    await page.getByText("987,654", { exact: true }).first().waitFor();
    assert.ok(
      await page
        .getByRole("button", { name: "Refresh", exact: true })
        .isEnabled(),
    );
  },
);

scenario(
  "activity polling merges new events without dropping loaded pages or the cursor",
  async (page) => {
    await page.goto(origin + "/acme/widgets/events?mock=1");
    await page.evaluate(() => {
      window.eventPhase = "initial";
      const event = (n) => ({
        id: "page-" + n,
        at_ms: Date.now() - 1000,
        pr: 7000 + n,
        title: "Page event " + n,
        kind: "merged",
        source: "system",
        actor: "system",
        detail: { type: "merged", matched: true },
      });
      responders["widgets:events"] = async (input) => {
        const cursor = new URL(input.path, location.origin).searchParams.get(
          "cursor",
        );
        if (window.eventPhase === "background") {
          if (cursor === null)
            return {
              status: 200,
              data: { events: [event(7), event(6), event(5)], next_cursor: "c5" },
            };
          return { status: 200, data: { events: [], next_cursor: null } };
        }
        if (cursor === null)
          return {
            status: 200,
            data: { events: [event(5), event(4)], next_cursor: "c4" },
          };
        if (cursor === "c4")
          return {
            status: 200,
            data: { events: [event(3), event(2)], next_cursor: "c2" },
          };
        if (cursor === "c2")
          return {
            status: 200,
            data: { events: [event(1)], next_cursor: null },
          };
        return { status: 200, data: { events: [], next_cursor: null } };
      };
    });
    await page.locator('[data-event-id="page-5"]').waitFor();
    await page.locator(".events-list > .load-more").click();
    await settle(page, ["widgets:events"]);
    await page.locator('[data-event-id="page-2"]').waitFor();
    assert.ok(await page.locator(".events-list > .load-more").isVisible());

    await page.evaluate(() => {
      window.eventPhase = "background";
    });
    await clear(page);
    await advance(page, 15000);
    await settle(page, ["widgets:state", "widgets:events"]);
    assert.equal(await count(page, "widgets:events"), 1);
    await page.locator('[data-event-id="page-7"]').waitFor();
    await page.locator('[data-event-id="page-2"]').waitFor();
    assert.ok(await page.locator(".events-list > .load-more").isVisible());

    await page.evaluate(() => {
      window.eventPhase = "initial";
    });
    await clear(page);
    await page.locator(".events-list > .load-more").click();
    await settle(page, ["widgets:events"]);
    await page.locator('[data-event-id="page-1"]').waitFor();
  },
);

scenario(
  "hiding during a state poll prevents the follow-up events request",
  async (page) => {
    await page.goto(origin + widgets);
    await homeLoaded(page);
    await page.evaluate(() => {
      window.holdNextState = true;
      responders["widgets:state"] = async (input, original) => {
        const result = await original();
        if (!window.holdNextState) return result;
        window.holdNextState = false;
        window.stateHeld = true;
        await new Promise((resolve) => {
          window.releaseState = resolve;
        });
        return result;
      };
    });
    await clear(page);
    await advance(page, 15000);
    await page.waitForFunction(() => window.stateHeld);
    await page.evaluate(() => {
      Object.defineProperty(document, "hidden", {
        configurable: true,
        get: () => true,
      });
      document.dispatchEvent(new Event("visibilitychange"));
      releaseState();
    });
    await settle(page, ["widgets:state"]);
    await advance(page, 0);
    assert.equal(await count(page, "widgets:events"), 0);
    assert.equal(await count(page, "widgets:stats"), 0);
    assert.equal(await count(page, "widgets:setup"), 0);
  },
);

scenario(
  "a background stats failure keeps old data and waits five minutes before retrying",
  async (page) => {
    await page.goto(origin + widgets);
    await homeLoaded(page);
    const mergedCount = page.locator('[data-tab="merged"] .tab-count');
    const before = await mergedCount.textContent();
    await page.evaluate(() => {
      window.statsFails = true;
      responders["widgets:stats"] = async (input, original) => {
        if (window.statsFails) throw new Error("Fixture stats failure");
        const result = await original();
        result.data.totals.merges = 4321;
        return result;
      };
    });
    await clear(page);
    await advance(page, 300000);
    await settle(page, ["widgets:stats"]);
    assert.equal(await count(page, "widgets:stats"), 1);
    assert.equal(await mergedCount.textContent(), before);

    await clear(page);
    await advance(page, 15000);
    await settle(page, ["widgets:state", "widgets:events"]);
    assert.equal(await count(page, "widgets:stats"), 0);

    await clear(page);
    await page.evaluate(() => {
      window.statsFails = false;
    });
    await advance(page, 285000);
    await settle(page, ["widgets:state", "widgets:events", "widgets:stats"]);
    assert.equal(await count(page, "widgets:stats"), 1);
    await page
      .locator('[data-tab="merged"] .tab-count')
      .filter({ hasText: "4321" })
      .waitFor();
  },
);

scenario(
  "stats keep refreshing every five minutes on a non-stats view after their initial load",
  async (page) => {
    await page.goto(origin + widgets);
    await homeLoaded(page);
    await page
      .locator(".sidebar a")
      .filter({ hasText: /^Activity$/ })
      .click();
    await page.locator(".events-page").waitFor();
    await settle(page, ["widgets:state", "widgets:events"]);
    await clear(page);
    await advance(page, 300000);
    await settle(page, ["widgets:state", "widgets:events", "widgets:stats"]);
    assert.ok((await count(page, "widgets:stats")) >= 1);
    assert.equal(await count(page, "widgets:setup"), 0);
  },
);

const sidebarLink = (page, name) =>
  page.locator(".sidebar").getByRole("link", { name, exact: true });

const setHidden = (hidden) => {
  Object.defineProperty(document, "hidden", {
    configurable: true,
    get: () => hidden,
  });
  document.dispatchEvent(new Event("visibilitychange"));
};

const holdNext = (page, key) =>
  page.evaluate((key) => {
    responders[key] = async (input, original) => {
      delete responders[key];
      const result = await original();
      await new Promise((resolve) => {
        (window.releaseReads ??= {})[key] = resolve;
      });
      return result;
    };
  }, key);
const held = (page, key) =>
  page.waitForFunction((key) => !!window.releaseReads?.[key], key);
const release = (page, key) => page.evaluate((key) => releaseReads[key](), key);

scenario("Home renders fresh state after hide/show during the events read", async (page) => {
  await page.goto(origin + widgets);
  await homeLoaded(page);
  await page.evaluate(() => {
    mutators["widgets:state"] = (result) => {
      result.data.active.title = "Candidate after hide/show";
      return result;
    };
  });
  await holdNext(page, "widgets:events");
  await clear(page);
  await advance(page, 15000);
  await held(page, "widgets:events");
  const updated = page.getByText("Candidate after hide/show", { exact: true });
  assert.equal(await updated.count(), 0);
  await page.evaluate(setHidden, true);
  await page.evaluate(setHidden, false);
  await release(page, "widgets:events");
  await updated.waitFor();
  assert.equal(await count(page, "widgets:events"), 2);
});

scenario("Reconcile finishing hidden keeps its setup refresh behind the poll", async (page) => {
  await page.goto(origin + widgets);
  await homeLoaded(page);
  const banner = page.locator(".setup-banner");
  await banner.waitFor();
  await holdNext(page, "widgets:state");
  await holdNext(page, "widgets:reconcile");
  await clear(page);
  await advance(page, 15000);
  await held(page, "widgets:state");
  await page.getByRole("button", { name: "Reconcile", exact: true }).click();
  await held(page, "widgets:reconcile");
  await page.evaluate(() => {
    mutators["widgets:setup"] = (result) => {
      result.data.summary = "passed";
      return result;
    };
  });
  await page.evaluate(setHidden, true);
  await release(page, "widgets:reconcile");
  await page.getByText("Reconciliation requested.", { exact: true }).waitFor();
  assert.equal(await count(page, "widgets:setup"), 0);
  await page.evaluate(setHidden, false);
  await release(page, "widgets:state");
  await banner.waitFor({ state: "detached" });
  assert.equal(await count(page, "widgets:setup"), 1);
});

scenario("Home validation clock and progress advance with unchanged poll payloads", async (page) => {
  await page.addInitScript(() => {
    let started;
    window.responders = {
      "widgets:state": async (input, original) => {
        const result = await original();
        started ??= Date.now() - 50000;
        Object.assign(result.data.active, {
          validation_started_at_ms: started,
          timeout_minutes: 10,
        });
        return result;
      },
    };
  });
  await page.goto(origin + widgets);
  await homeLoaded(page);
  const clock = page.locator(".candidate-clock strong");
  const progress = page.locator(".candidate-progress > span");
  const percent = () => progress.evaluate((bar) => parseFloat(bar.style.width));
  const before = await percent();
  await clear(page);
  await advance(page, 15000);
  await settle(page, ["widgets:state", "widgets:events"]);
  assert.equal(await clock.textContent(), "1m / 10m");
  assert.ok(await percent() > before);
});

scenario("a held Activity poll cannot redraw Statistics or close its drawer", async (page) => {
  await page.goto(origin + "/acme/widgets/events?mock=1");
  await eventsLoaded(page);
  await page.evaluate(() => {
    mutators["widgets:state"] = (result) => {
      result.data.last_reconcile_at_ms += 1;
      return result;
    };
  });
  await holdNext(page, "widgets:events");
  await clear(page);
  await advance(page, 15000);
  await held(page, "widgets:events");
  await clear(page);
  await sidebarLink(page, "Statistics").click();
  await statsLoaded(page);
  await page.setViewportSize({ width: 390, height: 844 });
  const menu = page.locator(".mobile-menu");
  await menu.click();
  assert.equal(await menu.getAttribute("aria-expanded"), "true");
  await page.evaluate(() => {
    window.statsPageBefore = document.querySelector(".stats-page");
  });
  await release(page, "widgets:events");
  await settle(page, ["widgets:events"]);
  assert.ok(await page.evaluate(
    () => window.statsPageBefore === document.querySelector(".stats-page"),
  ));
  assert.equal(await menu.getAttribute("aria-expanded"), "true");
});

scenario("a silent Dequeued refresh restores focus to the filter chip", async (page) => {
  await page.goto(origin + widgets + "&tab=dequeued");
  await settle(page, ["widgets:events:dequeued"]);
  const chip = page.locator(".filter-chips button").nth(2);
  await chip.focus();
  await page.evaluate(() => {
    mutators["widgets:events:dequeued"] = (result) => {
      result.data.events.unshift({
        id: "polled-dequeue",
        at_ms: Date.now(),
        pr: 4242,
        title: "Polled removal",
        kind: "dequeued",
        source: "system",
        detail: { reason: "timeout" },
      });
      return result;
    };
  });
  await advance(page, 15000);
  await page.getByText("Polled removal", { exact: true }).waitFor();
  assert.ok(await chip.evaluate((el) => el === document.activeElement));
});

scenario("leaving a pending statistics filter does not block Activity", async (page) => {
  await page.goto(origin + "/acme/widgets/statistics?mock=1");
  await statsLoaded(page);
  await page.evaluate(() => {
    responders["widgets:stats"] = (input, original) => {
      delete responders["widgets:stats"];
      return new Promise((resolve) => {
        window.releaseStats = () => resolve(original());
      });
    };
    responders["widgets:events"] = async (input, original) => {
      const result = await original();
      const cursor = new URL(input.path, location.origin).searchParams.get("cursor");
      if (cursor === null) result.data.next_cursor = "12";
      else {
        result.data.events = [{
          id: "activity-tail",
          at_ms: Date.now() - 1000,
          kind: "enqueued",
          source: "system",
          pr: 4242,
        }];
        result.data.next_cursor = null;
      }
      return result;
    };
  });
  await page.locator(".range-select").selectOption("30d");
  await page.waitForFunction(() => !!window.releaseStats);
  await sidebarLink(page, "Activity").click();
  await eventsLoaded(page);
  const loadMore = page.locator(".events-list > .load-more");
  await loadMore.waitFor();
  const canLoadMore = await loadMore.isEnabled();
  await clear(page);
  await advance(page, 300000);
  assert.deepEqual(
    { canLoadMore, statsReads: await count(page, "widgets:stats") },
    { canLoadMore: true, statsReads: 1 },
  );
  await loadMore.click();
  await page.locator('[data-event-id="activity-tail"]').waitFor();
  await page.evaluate(() => releaseStats());
});

scenario("a slow Statistics entry response cannot overwrite a newer filter", async (page) => {
  await page.goto(origin + widgets);
  await homeLoaded(page);
  await page.evaluate(() => {
    responders["widgets:stats"] = async (input, original) => {
      const priority = new URL(input.path, location.origin).searchParams.get("priority");
      const result = await original();
      result.data.totals.enqueues = priority === "urgent" ? 987654 : 123456;
      if (priority !== "urgent") await new Promise((resolve) => {
        window.releaseEntryStats = resolve;
      });
      return result;
    };
  });
  await sidebarLink(page, "Statistics").click();
  await page.waitForFunction(() => !!window.releaseEntryStats);
  await page.getByLabel("Priority filter").selectOption("urgent");
  const filtered = page.getByText("987,654", { exact: true }).first();
  await filtered.waitFor();
  await clear(page);
  await page.evaluate(() => releaseEntryStats());
  await settle(page, ["widgets:stats"]);
  assert.ok(await filtered.isVisible(), "the selected filter result must survive entry settling");
  assert.equal(await page.getByText("123,456", { exact: true }).count(), 0);
});

for (const resume of [false, true]) {
  scenario(`hiding during Activity's first poll page discards it${resume ? " even after a quick return" : ""}`, async (page) => {
    await page.goto(origin + "/acme/widgets/events?mock=1");
    await eventsLoaded(page);
    const visibleRows = page.locator("[data-event-id]");
    await visibleRows.first().waitFor();
    const ids = () => visibleRows.evaluateAll((rows) => rows.map((row) => row.dataset.eventId));
    const before = await ids();
    await page.evaluate(() => {
      window.activityReads = 0;
      responders["widgets:events"] = async (input, original) => {
        const result = await original();
        const cursor = new URL(input.path, location.origin).searchParams.get("cursor");
        window.activityReads += 1;
        const held = cursor === null && window.activityReads === 1;
        if (held) await new Promise((resolve) => {
          window.releaseActivity = resolve;
        });
        result.data.events = result.data.events.slice(0, 1).map((event) => ({
          ...event,
          id: held ? "uncommitted-activity" : "refreshed-activity",
        }));
        result.data.next_cursor = cursor === null ? "12" : null;
        return result;
      };
    });
    await clear(page);
    await advance(page, 15000);
    await page.waitForFunction(() => !!window.releaseActivity);
    await page.evaluate(setHidden, true);
    if (resume) await page.evaluate(setHidden, false);
    await page.evaluate(() => releaseActivity());
    await settle(page, ["widgets:events"]);
    if (resume) {
      await page.locator('[data-event-id="refreshed-activity"]').waitFor();
      assert.deepEqual(
        { eventReads: await count(page, "widgets:events"), rows: await ids() },
        { eventReads: 2, rows: ["refreshed-activity"] },
      );
      assert.equal(
        await page.locator('[data-event-id="uncommitted-activity"]').count(),
        0,
      );
    } else {
      assert.deepEqual(
        { eventReads: await count(page, "widgets:events"), rows: await ids() },
        { eventReads: 1, rows: before },
      );
    }
  });
}

scenario("a Home events failure does not reset the stats retry clock", async (page) => {
  await page.goto(origin + widgets);
  await homeLoaded(page);
  const mergedCount = page.locator('[data-tab="merged"] .tab-count');
  const before = await mergedCount.textContent();
  await page.evaluate(() => {
    responders["widgets:stats"] = async (input, original) => {
      const result = await original();
      result.data.totals.merges = 4321;
      await new Promise((resolve) => { window.releaseStats = resolve; });
      return result;
    };
  });
  await advance(page, 285000);
  await page.evaluate(() => { failures["widgets:events"] = 1; });
  await clear(page);
  await advance(page, 15000);
  await settle(page, ["widgets:events"]);
  await page.waitForFunction(() => !!window.releaseStats);
  assert.equal(await mergedCount.textContent(), before);
  await advance(page, 15000);
  assert.equal(await count(page, "widgets:events"), 2);
  assert.equal(await count(page, "widgets:stats"), 1);
  await page.evaluate(() => releaseStats());
  await mergedCount.filter({ hasText: "4321" }).waitFor();
});

for (const [route, view] of [
  ["events", ".events-page"],
  ["diagnostics", ".diag-page"],
]) {
  scenario(`a direct ${route} load starts one optional statistics read`, async (page) => {
    await page.addInitScript(() => {
      window.responders = {
        "widgets:stats": () => new Promise((resolve, reject) => {
          window.rejectStats = () => reject(new Error("Fixture stats failure"));
        }),
      };
    });
    await page.goto(origin + `/acme/widgets/${route}?mock=1`);
    await page.locator(view).waitFor();
    assert.equal(await count(page, "widgets:stats"), 1);
    await page.evaluate(() => rejectStats());
    await settle(page, ["widgets:stats"]);
    assert.ok(await page.locator(view).isVisible());
  });
}

scenario(
  "an action refresh waits for an in-flight poll and keeps setup and fresh data",
  async (page) => {
    await page.goto(origin + widgets);
    await homeLoaded(page);
    await page.evaluate(() => {
      window.stateReads = 0;
      responders["widgets:state"] = async (input, original) => {
        const result = await original();
        window.stateReads += 1;
        if (window.stateReads === 1) {
          window.stateHeld = true;
          await new Promise((resolve) => {
            window.releaseState = resolve;
          });
          return result;
        }
        if (result.data.active) result.data.active.title = "Fresh after action";
        return result;
      };
    });
    await clear(page);
    await advance(page, 15000);
    await page.waitForFunction(() => window.stateHeld);
    await page.getByRole("button", { name: "Reconcile", exact: true }).click();
    await settle(page, ["widgets:reconcile"]);
    await page.evaluate(() => releaseState());
    await settle(page, ["widgets:state"]);
    await settle(page, ["widgets:setup", "widgets:events"]);
    assert.equal(await count(page, "widgets:setup"), 1);
    assert.ok((await count(page, "widgets:state")) >= 2);
    await page.getByText("Fresh after action", { exact: true }).waitFor();
  },
);

scenario(
  "diagnostics visibility refresh reads diagnostics once and never on the poll loop",
  async (page) => {
    await page.goto(origin + "/acme/widgets/diagnostics?mock=1");
    await page.locator(".diag-page").waitFor();
    await settle(page, [
      "widgets:state",
      "widgets:diagnostics",
      "widgets:setup",
      "widgets:stats",
    ]);
    assert.equal(await count(page, "widgets:diagnostics"), 1);
    await clear(page);
    await page.evaluate(setHidden, true);
    await page.evaluate(setHidden, false);
    await settle(page, ["widgets:state", "widgets:diagnostics"]);
    assert.equal(await count(page, "widgets:diagnostics"), 1);
    assert.equal(await count(page, "widgets:setup"), 0);

    await page.evaluate(() => {
      window.diagStateReads = 0;
      responders["widgets:state"] = async (input, original) => {
        const result = await original();
        window.diagStateReads += 1;
        if (window.diagStateReads === 1) {
          window.diagStateHeld = true;
          await new Promise((resolve) => {
            window.releaseDiagState = resolve;
          });
        }
        return result;
      };
    });
    await clear(page);
    await advance(page, 15000);
    await page.waitForFunction(() => window.diagStateHeld);
    await page.evaluate(setHidden, true);
    await page.evaluate(setHidden, false);
    await page.evaluate(() => releaseDiagState());
    await settle(page, ["widgets:state", "widgets:diagnostics"]);
    assert.equal(await count(page, "widgets:diagnostics"), 1);
    assert.equal(await count(page, "widgets:setup"), 0);

    await clear(page);
    await advance(page, 15000);
    await settle(page, ["widgets:state"]);
    assert.equal(await count(page, "widgets:diagnostics"), 0);
    assert.equal(await count(page, "widgets:setup"), 0);
    await clear(page);
    await advance(page, 15000);
    await settle(page, ["widgets:state"]);
    assert.equal(await count(page, "widgets:diagnostics"), 0);
  },
);

scenario(
  "a quick hide and show queues a fresh poll behind the discarded in-flight one",
  async (page) => {
    await page.goto(origin + widgets);
    await homeLoaded(page);
    await page.evaluate(() => {
      window.stateReads = 0;
      responders["widgets:state"] = async (input, original) => {
        const result = await original();
        window.stateReads += 1;
        if (window.stateReads === 1) {
          if (result.data.active) {
            result.data.active.title = "Stale hidden response";
          }
          window.stateHeld = true;
          await new Promise((resolve) => {
            window.releaseState = resolve;
          });
          return result;
        }
        if (result.data.active) {
          result.data.active.title = "Fresh visible response";
        }
        return result;
      };
    });
    await clear(page);
    await advance(page, 15000);
    await page.waitForFunction(() => window.stateHeld);
    await page.evaluate(setHidden, true);
    await page.evaluate(setHidden, false);
    await page.evaluate(() => releaseState());
    await settle(page, ["widgets:state"]);
    await settle(page, ["widgets:events"]);
    assert.equal(await count(page, "widgets:state"), 2);
    assert.equal(await count(page, "widgets:events"), 1);
    assert.equal(await count(page, "widgets:setup"), 0);
    await page.getByText("Fresh visible response", { exact: true }).waitFor();
    assert.equal(
      await page.getByText("Stale hidden response", { exact: true }).count(),
      0,
    );
  },
);

scenario(
  "activity polling reads one head page and resets when the head does not overlap",
  async (page) => {
    await page.goto(origin + "/acme/widgets/events?mock=1");
    await page.evaluate(() => {
      const event = (id, pr) => ({
        id,
        at_ms: Date.now() - 1000,
        pr,
        title: "Activity " + id,
        kind: "merged",
        source: "system",
        actor: "system",
        detail: { type: "merged", matched: true },
      });
      window.activityPhase = "initial";
      responders["widgets:events"] = async (input) => {
        const cursor = new URL(input.path, location.origin).searchParams.get(
          "cursor",
        );
        if (window.activityPhase === "initial" && cursor === null) {
          return {
            status: 200,
            data: { events: [event("poll-old", 7001)], next_cursor: "old-tail" },
          };
        }
        if (window.activityPhase === "initial") {
          return {
            status: 200,
            data: {
              events: [event("poll-traversed", 7002)],
              next_cursor: null,
            },
          };
        }
        if (cursor === null) {
          return {
            status: 200,
            data: {
              events: [event("poll-fresh", 7003)],
              next_cursor: "fresh-tail",
            },
          };
        }
        return {
          status: 200,
          data: { events: [event("poll-traversed", 7002)], next_cursor: null },
        };
      };
    });
    await page.locator('[data-event-id="poll-old"]').waitFor();
    await page.evaluate(() => {
      window.activityPhase = "background";
    });
    await clear(page);
    await advance(page, 15000);
    await settle(page, ["widgets:state", "widgets:events"]);
    assert.equal(await count(page, "widgets:events"), 1);
    await page.locator('[data-event-id="poll-fresh"]').waitFor();
    await page
      .locator('[data-event-id="poll-old"]')
      .waitFor({ state: "detached" });
    assert.equal(
      await page.locator('[data-event-id="poll-traversed"]').count(),
      0,
    );
    assert.ok(await page.locator(".events-list > .load-more").isVisible());
  },
);

scenario(
  "activity polling prunes rows outside the current range on overlap",
  async (page) => {
    await page.goto(origin + "/acme/widgets/events?mock=1");
    await page.evaluate(() => {
      const day = 864e5;
      const event = (id, pr, age) => ({
        id,
        at_ms: Date.now() - age,
        pr,
        title: "Activity " + id,
        kind: "merged",
        source: "system",
        actor: "system",
        detail: { type: "merged", matched: true },
      });
      window.activityPhase = "initial";
      responders["widgets:events"] = async () => {
        if (window.activityPhase === "initial") {
          return {
            status: 200,
            data: {
              events: [
                event("recent-row", 7001, 1000),
                event("aged-row", 7002, 8 * day),
              ],
              next_cursor: "tail",
            },
          };
        }
        return {
          status: 200,
          data: {
            events: [
              event("recent-row", 7001, 1000),
              event("new-row", 7003, 500),
            ],
            next_cursor: "tail",
          },
        };
      };
    });
    await page.locator('[data-event-id="recent-row"]').waitFor();
    await page.locator('[data-event-id="aged-row"]').waitFor();
    await page.evaluate(() => {
      window.activityPhase = "overlap";
    });
    await clear(page);
    await advance(page, 15000);
    await settle(page, ["widgets:state", "widgets:events"]);
    assert.equal(await count(page, "widgets:events"), 1);
    await page.locator('[data-event-id="new-row"]').waitFor();
    await page
      .locator('[data-event-id="aged-row"]')
      .waitFor({ state: "detached" });
  },
);

scenario(
  "statistics background polls skip unchanged redraws and preserve focus",
  async (page) => {
    await page.goto(origin + "/acme/widgets/statistics?mock=1");
    await statsLoaded(page);
    const priority = page.getByLabel("Priority filter");
    await priority.focus();
    await page.evaluate(() => {
      window.statsPageBefore = document.querySelector(".stats-page");
    });
    await clear(page);
    await advance(page, 15000);
    await settle(page, ["widgets:state"]);
    assert.equal(
      await page.evaluate(() => document.activeElement?.getAttribute("aria-label")),
      "Priority filter",
    );
    assert.ok(
      await page.evaluate(
        () => window.statsPageBefore === document.querySelector(".stats-page"),
      ),
    );

    await page.evaluate(() => {
      window.changeStateOnce = true;
      responders["widgets:state"] = async (input, original) => {
        const result = await original();
        if (window.changeStateOnce) {
          window.changeStateOnce = false;
          result.data.last_reconcile_at_ms += 1;
        }
        return result;
      };
    });
    await clear(page);
    await advance(page, 15000);
    await settle(page, ["widgets:state"]);
    assert.equal(
      await page.evaluate(() => document.activeElement?.getAttribute("aria-label")),
      "Priority filter",
    );
    assert.ok(
      await page.evaluate(
        () => window.statsPageBefore !== document.querySelector(".stats-page"),
      ),
    );
  },
);
