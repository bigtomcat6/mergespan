// SPDX-License-Identifier: AGPL-3.0-only
// Opt-in: PLAYWRIGHT_MODULE=/path/to/playwright/index.mjs node --test tests/web/remember-repo-tab.browser.mjs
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
const tab = (page, name) => page.locator(`[data-tab="${name}"]`);
const selected = (page, name) =>
  page
    .locator(`[data-tab="${name}"].is-active[aria-selected="true"]`)
    .waitFor();
const repoSelect = (page) => page.locator(".repo-select").first();
const activity = (page) =>
  page
    .locator(".sidebar a")
    .filter({ hasText: /^Activity$/ })
    .click();
const panel = (page) => page.getByRole("tabpanel");
const count = (page, key) =>
  page.evaluate((key) => calls.filter((call) => call === key).length, key);
const called = (page, key) =>
  page.waitForFunction((key) => calls.includes(key), key);
const finished = (page, key) =>
  page.waitForFunction((key) => completed.includes(key), key);
const repoPref = (page) =>
  page.evaluate(() => localStorage.getItem("mergespan.repo"));
const paint = (page) =>
  page.evaluate(
    () =>
      new Promise((resolve) =>
        requestAnimationFrame(() => requestAnimationFrame(resolve)),
      ),
  );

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
      page.setDefaultTimeout(3500);
      await page.clock.install();
      await page.route("**/js/main.js", async (route) => {
        const response = await route.fetch();
        const body =
          `import {MockTransport} from './mock.js';
          import {ApiError} from './errors.js';
          window.calls = []; window.completed = []; window.overrides = {};
          window.hold = (key, run = () => {}) => {
            overrides[key] = async () => {
              await new Promise(resolve => { window.release = resolve; });
              return run();
            };
          };
          window.merge = pr => ({status: 200, data: {events: [{
            id: String(pr), pr, title: 'Merge fixture ' + pr, kind: 'merged',
            at_ms: Date.now(), source: 'system', detail: {type: 'merged', matched: false},
          }], next_cursor: null}});
          window.fail = status => { throw new ApiError(status, null, 'Fixture failure'); };
          const request = MockTransport.prototype.request;
          MockTransport.prototype.request = async function(input) {
            const url = new URL(input.path, location.origin);
            const [, , , , repo, endpoint] = url.pathname.split('/').filter(Boolean);
            const key = [repo, endpoint, url.searchParams.get('kinds'), url.searchParams.get('result')].filter(Boolean).join(':');
            const override = overrides[key];
            calls.push(key);
            const result = (await override?.()) ?? await request.call(this, input);
            completed.push(key);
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
  "returning to Widgets starts fresh Merged history while its old request is held",
  async (page) => {
    await page.goto(origin + widgets);
    await selected(page, "queued");
    const key = "widgets:events:merged";
    await page.evaluate((key) => hold(key, () => merge(101)), key);
    await tab(page, "merged").click();
    await called(page, key);
    await repoSelect(page).selectOption("acme/platform");
    await page.waitForURL("**/acme/platform?**");
    await finished(page, "platform:events:merged");
    await page.evaluate((key) => {
      overrides[key] = () => merge(202);
    }, key);
    await repoSelect(page).selectOption("acme/widgets");
    await panel(page).getByText("Merge fixture 202", { exact: true }).waitFor();
    assert.equal(await count(page, key), 2);
    await page.evaluate(() => {
      completed.length = 0;
      release();
    });
    await finished(page, key);
    await paint(page);
    assert.equal(
      await panel(page).getByText("Merge fixture 101", { exact: true }).count(),
      0,
    );
    assert.equal(
      await panel(page).getByText("Merge fixture 202", { exact: true }).count(),
      1,
    );
  },
);

scenario(
  "Expiry 401 shows sign-in before its sibling request completes",
  async (page) => {
    await page.goto(origin + widgets + "&tab=dequeued");
    await selected(page, "dequeued");
    await finished(page, "widgets:events:dequeued");
    const held = "widgets:events:dequeued:expired";
    await page.evaluate((held) => {
      hold(held);
      overrides["widgets:events:dequeued:expiry"] = () => fail(401);
    }, held);
    await page.getByRole("button", { name: /^Expiry\b/ }).click();
    await called(page, held);
    const signIn = page.getByRole("link", { name: "Sign in with GitHub" });
    await signIn.waitFor();
    assert.equal(
      await page.evaluate((held) => completed.includes(held), held),
      false,
    );
    await page.evaluate(() => release());
    await finished(page, held);
    await paint(page);
    assert.ok(await signIn.isVisible());
    assert.equal(await panel(page).count(), 0);
  },
);

scenario(
  "Back twice selects Queued while Home loads and the last tab click wins",
  async (page) => {
    await page.goto(origin + widgets + "&tab=queued");
    await selected(page, "queued");
    await tab(page, "merged").click();
    await selected(page, "merged");
    await activity(page);
    await page.getByRole("button", { name: "Refresh", exact: true }).waitFor();
    await page.waitForURL("**/acme/widgets/events?**&event=*");
    await page.evaluate(() => {
      calls.length = 0;
      hold("widgets:state");
    });
    await page.goBack();
    await called(page, "widgets:state");
    await page.goBack();
    await page.waitForURL("**/acme/widgets?mock=1&tab=queued");
    await selected(page, "queued");
    assert.ok(
      await page
        .getByRole("tabpanel", { name: "Queued pull requests" })
        .isVisible(),
    );
    await tab(page, "merged").click();
    await selected(page, "merged");
    await tab(page, "dequeued").click();
    await selected(page, "dequeued");
    assert.match(page.url(), /tab=queued$/);
    assert.deepEqual(await page.evaluate(() => calls.slice()), [
      "widgets:state",
    ]);
    await page.evaluate(() => release());
    await page.waitForURL("**/acme/widgets?mock=1&tab=dequeued");
    await finished(page, "widgets:events:dequeued");
    await selected(page, "dequeued");
    assert.deepEqual(await page.evaluate(() => calls.slice().sort()), [
      "widgets:events",
      "widgets:events:dequeued",
      "widgets:setup",
      "widgets:state",
      "widgets:stats",
    ]);
    await page.goBack();
    await selected(page, "queued");
    assert.match(page.url(), /tab=queued$/);
  },
);

scenario(
  "successful Activity Refresh saves Platform after the initial list fails",
  async (page) => {
    await page.goto(origin + widgets);
    await selected(page, "queued");
    await activity(page);
    await page.waitForURL("**/acme/widgets/events?**&event=*");
    await page.evaluate(() => {
      overrides["platform:events"] = () => fail(500);
    });
    await repoSelect(page).selectOption("acme/platform");
    await page.getByText(/Fixture failure/).waitFor();
    assert.equal(await repoPref(page), "acme/widgets");
    await page.evaluate(() => {
      delete overrides["platform:events"];
    });
    await page.getByRole("button", { name: "Refresh", exact: true }).click();
    await finished(page, "platform:events");
    await paint(page);
    assert.equal(await repoPref(page), "acme/platform");
  },
);
