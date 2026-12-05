// SPDX-License-Identifier: AGPL-3.0-only
//
// Focused tests for the statistics, charts and diagnostics views. The shared
// i18n module is implemented independently; while it is absent these tests
// resolve the views' `../i18n.js` import to the same contract, so locale logic
// stays covered without editing a file owned by another change.

import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { registerHooks } from "node:module";
import test from "node:test";

const i18nUrl = new URL("../../web/js/i18n.js", import.meta.url);
const viewsUrl = new URL("../../web/js/views/", import.meta.url);
const hasSharedI18n = existsSync(i18nUrl);
let stubUrl = null;

if (!hasSharedI18n) {
  const stub = `
    let locale = "en";
    export function getLocale() { return locale; }
    export function setLocale(next) {
      locale = next === "zh-CN" ? "zh-CN" : "en";
    }
    export function createTranslator(messages) {
      return (key, vars = {}, fallback) => {
        const pair = messages[key];
        let text = pair
          ? pair[locale === "zh-CN" ? 1 : 0]
          : fallback === undefined
            ? key
            : fallback;
        for (const [name, value] of Object.entries(vars)) {
          text = String(text).replaceAll("{" + name + "}", String(value));
        }
        return text;
      };
    }
  `;
  stubUrl = `data:text/javascript;base64,${Buffer.from(stub).toString("base64")}`;
  registerHooks({
    resolve(specifier, context, nextResolve) {
      if (
        specifier === "../i18n.js" &&
        context.parentURL?.startsWith(viewsUrl.href)
      ) {
        return { url: stubUrl, shortCircuit: true };
      }
      return nextResolve(specifier, context);
    },
  });
}

const i18n = hasSharedI18n ? await import(i18nUrl.href) : await import(stubUrl);
const stats = await import(
  new URL("../../web/js/views/stats.js", import.meta.url).href
);
const charts = await import(
  new URL("../../web/js/views/charts.js", import.meta.url).href
);
const diagnostics = await import(
  new URL("../../web/js/views/diagnostics.js", import.meta.url).href
);
const home = await import(
  new URL("../../web/js/views/home.js", import.meta.url).href
);

const { setLocale } = i18n;

test.beforeEach(() => {
  setLocale("en");
});

test.after(() => {
  setLocale("en");
});

test("chart dates are localised to the active locale and invalid days stay raw", () => {
  assert.equal(charts.chartDayLabel("2026-11-29"), "29 Nov");
  assert.equal(charts.chartDayFullLabel("2026-11-29"), "29 Nov 2026");
  assert.equal(charts.formatChartCount(1234), "1,234");
  assert.equal(charts.chartDayLabel("not-a-day"), "not-a-day");

  setLocale("zh-CN");
  assert.equal(charts.chartDayLabel("2026-11-29"), "11月29日");
  assert.equal(charts.chartDayFullLabel("2026-11-29"), "2026年11月29日");
  assert.equal(charts.formatChartCount(1234), "1,234");
});

test("stable setup check ids and statuses translate while unknown values stay raw", () => {
  assert.equal(
    stats.checkLabel({ id: "app_permissions", label: "App permissions" }),
    "App permissions",
  );
  assert.equal(stats.checkStatusLabel("passed"), "Passed");
  assert.equal(stats.checkStatusLabel("mystery"), "mystery");
  assert.equal(
    stats.checkLabel({ id: "future_check", label: "Future check" }),
    "Future check",
  );

  setLocale("zh-CN");
  assert.equal(
    stats.checkLabel({ id: "app_permissions", label: "App permissions" }),
    "App 权限",
  );
  assert.equal(stats.checkStatusLabel("passed"), "已通过");
  assert.equal(stats.checkStatusLabel("mystery"), "mystery");
});

test("coverage notes translate, interpolate counts and only include present facts", () => {
  const coverage = {
    clipped_to_retention: true,
    lookback_truncated: true,
    unrecovered_prior_episodes: 2,
    open_episodes: 1,
  };
  const english = stats.coverageMessages(coverage);
  assert.equal(english.length, 4);
  assert.ok(english.some((note) => note.includes("2 prior episode(s)")));
  assert.ok(english.some((note) => note.includes("1 episode(s) are still open")));

  setLocale("zh-CN");
  const chinese = stats.coverageMessages(coverage);
  assert.equal(chinese.length, 4);
  assert.ok(chinese.some((note) => note.includes("2 个先前事件")));
  assert.ok(chinese.some((note) => note.includes("1 个事件仍未关闭")));
});

test("known priorities translate and unknown priorities are preserved", () => {
  assert.equal(stats.priorityLabel("urgent"), "Urgent");
  assert.equal(stats.priorityLabel("normal"), "Normal");
  assert.equal(stats.priorityLabel("future"), "future");

  setLocale("zh-CN");
  assert.equal(stats.priorityLabel("urgent"), "紧急");
  assert.equal(stats.priorityLabel("future"), "future");
});

test("write budget rows expose actual rows and alarms per operation", () => {
  const rows = diagnostics.writeBudgetRows({
    hours: {
      3600000: {
        sql_rows: 2,
        alarms: 1,
        operations: { checkpoint: 1, prune: 1 },
      },
      7200000: {
        sql_rows: 5,
        alarms: 0,
        partial: true,
        operations: { inbound: 3, checkpoint: 2 },
      },
    },
    last_write_at_ms: 7300000,
  });
  assert.equal(rows.length, 2);
  assert.equal(rows[0].hour, 7200000);
  assert.equal(rows[0].sql_rows, 5);
  assert.equal(rows[0].partial, true);
  assert.deepEqual(rows[0].operations, [
    ["inbound", 3],
    ["checkpoint", 2],
  ]);
  assert.deepEqual(rows[1].operations, [
    ["checkpoint", 1],
    ["prune", 1],
  ]);
  assert.equal(rows[1].alarms, 1);
  assert.equal(diagnostics.writeBudgetRows(null).length, 0);
});

test("statistics numbers and percentages use the active locale", () => {
  assert.equal(stats.formatCount(1234), "1,234");
  assert.equal(stats.formatPercent(0.1234), "12.3%");
  assert.equal(stats.formatPercent(Number.NaN), "—");
});

test("outbox kinds and delivery results translate known values and keep unknown strings", () => {
  assert.equal(diagnostics.outboxKindLabel("publish_check"), "Publish check");
  assert.equal(diagnostics.outboxKindLabel("future_kind"), "future_kind");
  assert.equal(diagnostics.outboxKindLabel(""), "Outbox item");
  assert.equal(diagnostics.deliveryResultLabel("duplicate"), "Duplicate, ignored");
  assert.equal(diagnostics.deliveryResultLabel("mystery"), "mystery");

  setLocale("zh-CN");
  assert.equal(diagnostics.outboxKindLabel("publish_check"), "发布检查");
  assert.equal(diagnostics.outboxKindLabel(""), "发件箱项目");
  assert.equal(diagnostics.deliveryResultLabel("duplicate"), "重复，已忽略");
  assert.equal(diagnostics.deliveryResultLabel("mystery"), "mystery");

  const [icon, label] = diagnostics.deliveryResultStyle("ignored");
  assert.equal(icon, "eye");
  assert.equal(label, "无关，已忽略");
  assert.deepEqual(diagnostics.deliveryResultStyle("mystery"), [
    "eye",
    "mystery",
  ]);
});

test("dormant reasons translate known values and keep unknown strings", () => {
  assert.equal(
    diagnostics.dormantReasonLabel("not_installed"),
    "App not installed",
  );
  assert.equal(
    diagnostics.dormantReasonLabel("terminal_configuration"),
    "Terminal configuration error",
  );
  assert.equal(
    diagnostics.dormantReasonLabel("removed"),
    "Installation removed",
  );
  assert.equal(diagnostics.dormantReasonLabel("mystery"), "mystery");
  assert.equal(diagnostics.dormantReasonLabel(""), "Dormant reason");
  setLocale("zh-CN");
  assert.equal(
    diagnostics.dormantReasonLabel("not_installed"),
    "App 未安装",
  );
  assert.equal(diagnostics.dormantReasonLabel("mystery"), "mystery");
});

test("dormant reasons use the API top-level field and legacy dormant boolean", () => {
  assert.equal(
    diagnostics.dormantReasonOf({ dormant_reason: "removed" }),
    "removed",
  );
  assert.equal(diagnostics.dormantReasonOf({ dormant: true }), "unknown");
  assert.equal(
    diagnostics.dormantReasonOf({
      reconcile: { dormant_reason: "not_installed" },
    }),
    null,
  );
  assert.equal(diagnostics.dormantReasonOf(null), null);
  assert.equal(home.dormantNotice({ dormant_reason: "removed" }).label, "Installation removed");
  assert.equal(home.dormantNotice({ dormant: true }).label, "dormant");
  assert.equal(home.dormantNotice({ active: { pr: 1 } }), null);
});
