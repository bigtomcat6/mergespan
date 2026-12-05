// SPDX-License-Identifier: AGPL-3.0-only
// Smoke test for the home, activity and timeline i18n integration.
// It renders real view trees in a tiny DOM and checks both locales, while
// ensuring user titles, handles and raw external detail text stay unchanged.
import { strict as assert } from "node:assert";
import { test } from "node:test";
import { readFileSync } from "node:fs";
import { fileURLToPath, pathToFileURL } from "node:url";
import { dirname, join } from "node:path";

const __dirname = dirname(fileURLToPath(import.meta.url));
const root = join(__dirname, "..", "..");

class FakeNode {
  constructor() {
    this.childNodes = [];
    this.parentNode = null;
  }

  get textContent() {
    return this.childNodes.map((child) => child.textContent).join("");
  }

  set textContent(value) {
    this.childNodes = [];
    if (value !== "") this.appendChild(new FakeText(value));
  }

  appendChild(child) {
    const node = child instanceof FakeNode ? child : new FakeText(child);
    node.parentNode = this;
    this.childNodes.push(node);
    return node;
  }

  removeChild(child) {
    const index = this.childNodes.indexOf(child);
    if (index >= 0) this.childNodes.splice(index, 1);
    return child;
  }
}

class FakeText extends FakeNode {
  constructor(value) {
    super();
    this.value = String(value);
  }

  get textContent() {
    return this.value;
  }

  set textContent(value) {
    this.value = String(value);
  }
}

class FakeElement extends FakeNode {
  constructor(tagName) {
    super();
    this.tagName = String(tagName).toUpperCase();
    this.attributes = Object.create(null);
    this.dataset = {};
    this.style = { setProperty() {} };
    this._classes = new Set();
    this.classList = {
      add: (...names) => names.forEach((name) => this._classes.add(name)),
      remove: (...names) => names.forEach((name) => this._classes.delete(name)),
      toggle: (name, force) => {
        if (force === undefined) {
          this._classes.has(name)
            ? this._classes.delete(name)
            : this._classes.add(name);
        } else if (force) this._classes.add(name);
        else this._classes.delete(name);
        return this._classes.has(name);
      },
      contains: (name) => this._classes.has(name),
    };
  }

  setAttribute(name, value) {
    this.attributes[name] = String(value);
  }

  getAttribute(name) {
    return this.attributes[name] ?? null;
  }

  hasAttribute(name) {
    return Object.hasOwn(this.attributes, name);
  }

  addEventListener() {}
}

globalThis.Node = FakeNode;
globalThis.document = {
  createElement: (tagName) => new FakeElement(tagName),
  createElementNS: (_namespace, tagName) => new FakeElement(tagName),
  createTextNode: (value) => new FakeText(value),
  documentElement: new FakeElement("html"),
};

const memory = new Map();
globalThis.localStorage = {
  getItem(key) {
    return memory.has(key) ? memory.get(key) : null;
  },
  setItem(key, value) {
    memory.set(key, String(value));
  },
};
globalThis.window = {
  localStorage: globalThis.localStorage,
  location: { pathname: "/o/r", search: "?tab=queued" },
};
globalThis.history = { replaceState() {}, pushState() {} };

const { getLocale, setLocale, createTranslator } = await import(
  pathToFileURL(join(root, "web/js/i18n.js")).href
);

// --- Translator contract ----------------------------------------------------
const messages = {
  greeting: ["Hello {name}", "你好 {name}"],
  count: ["{n} items", "{n} 项"],
  plain: ["Plain text", "纯文本"],
};
const t = createTranslator(messages);

assert.equal(getLocale(), "en", "default locale is en");
assert.equal(t("greeting", { name: "Alice" }), "Hello Alice");
assert.equal(t("count", { n: 3 }), "3 items");
assert.equal(t("plain"), "Plain text");
assert.equal(t("missing_key"), "missing_key");
assert.equal(t("missing_key", {}, "fallback"), "fallback");

setLocale("zh");
assert.equal(getLocale(), "zh-CN");
assert.equal(t("greeting", { name: "Alice" }), "你好 Alice");
assert.equal(t("count", { n: 3 }), "3 项");
assert.equal(t("plain"), "纯文本");

// --- View fixtures ----------------------------------------------------------
const { timeline } = await import(
  pathToFileURL(join(root, "web/js/timeline.js")).href
);
const { renderHome } = await import(
  pathToFileURL(join(root, "web/js/views/home.js")).href
);
const { renderEvents } = await import(
  pathToFileURL(join(root, "web/js/views/events.js")).href
);
const { renderSetup } = await import(
  pathToFileURL(join(root, "web/js/views/stats.js")).href
);

const now = Date.UTC(2026, 11, 2, 12, 0, 0);
const eventId = "evt-42";
const timelineEvents = [
  {
    id: eventId,
    kind: "merged",
    pr: 42,
    at_ms: now,
    title: "外部标题 stays unchanged",
    author: "alice",
    generation: 2,
    detail: { merge_sha: "abcdef123456" },
  },
  {
    id: "evt-40",
    kind: "checks_passed",
    pr: 42,
    at_ms: now - 60000,
    title: "外部标题 stays unchanged",
    author: "alice",
  },
  {
    id: "evt-39",
    kind: "candidate_created",
    pr: 42,
    at_ms: now - 90000,
    title: "外部标题 stays unchanged",
    author: "alice",
  },
  {
    id: "evt-41",
    kind: "enqueued",
    pr: 42,
    at_ms: now - 120000,
    title: "外部标题 stays unchanged",
    author: "alice",
  },
];

const homeState = {
  status: "idle",
  queue: [
    {
      pr: 7,
      position: 1,
      title: "外部队列标题 stays unchanged",
      author: "bob",
      enqueued_at_ms: now - 60000,
    },
  ],
  active: null,
  blocked: [],
};

const activityEvents = [
  {
    id: "evt-9",
    kind: "dequeued",
    pr: 9,
    at_ms: now,
    title: "外部活动标题 stays unchanged",
    author: "carol",
    actor: "carol",
    source: "label",
    result: "check_failed",
    detail: {
      reason: "check_failed",
      message: "external failure detail stays unchanged",
      failing_check: "ci / test",
    },
  },
];

const panelEvent = {
  id: "evt-panel",
  kind: "resumed",
  pr: 42,
  at_ms: now - 30000,
  source: "panel",
  actor: "dana",
  request_id: "req-panel",
  shas: {},
  result: "accepted_deferred",
  detail: {
    type: "panel",
    action: "resume",
    actor: "dana",
    permission: "admin",
    result: "accepted_deferred",
  },
};

const unknownPanelEvent = {
  id: "evt-panel-unknown",
  kind: "resumed",
  pr: 43,
  at_ms: now - 20000,
  source: "panel",
  actor: "dana",
  request_id: "req-panel-unknown",
  shas: {},
  result: "future_result_v2",
  detail: {
    type: "panel",
    action: "future_action",
    actor: "dana",
    permission: "future_role",
    result: "future_result_v2",
  },
};

const noop = () => {};

function renderHomeAt(locale, options = {}) {
  setLocale(locale);
  return renderHome({
    state: homeState,
    base: "main",
    permission: "write",
    events: [],
    nextCursor: null,
    loading: false,
    actions: {
      urgent: noop,
      dequeue: noop,
      resume: noop,
      reconcile: noop,
      addPull: noop,
      hold: noop,
      unhold: noop,
    },
    owner: "owner",
    repo: "repo",
    statusKey: "idle",
    stats: null,
    setup: null,
    onSetupRecheck: null,
    tab: "queued",
    dequeuedFilter: "all",
    merged: { events: [], nextCursor: null, loading: false },
    dequeued: { events: [], nextCursor: null, loading: false },
    prEvidence: [],
    onDequeuedFilter: noop,
    onLoadMoreMerged: noop,
    onLoadMoreDequeued: noop,
    activityOpen: true,
    onToggleActivity: noop,
    ...options,
  });
}

function renderEventsAt(locale, events = activityEvents, selected = "evt-9") {
  setLocale(locale);
  return renderEvents({
    events,
    nextCursor: null,
    loading: false,
    filter: "all",
    range: "7d",
    query: "",
    selected,
    owner: "owner",
    repo: "repo",
    base: "main",
    source: null,
    result: null,
    actor: null,
    timezone: "local",
    sinceMs: null,
    untilMs: null,
    onSource: noop,
    onResult: noop,
    onActor: noop,
    onSince: noop,
    onUntil: noop,
    onTimezone: noop,
    onRefresh: noop,
    onFilter: noop,
    onRange: noop,
    onQuery: noop,
    onSelect: noop,
    onLoadMore: noop,
    timelineEvents,
    timelineLoading: false,
    timelineError: null,
    detailEvent: null,
    onRetryTimeline: noop,
  });
}

function renderTimelineAt(locale) {
  setLocale(locale);
  return timeline(timelineEvents, {
    now,
    showContext: true,
    base: "main",
    owner: "owner",
    repo: "repo",
  });
}

// --- Timeline ---------------------------------------------------------------
const timelineEn = renderTimelineAt("en").textContent;
assert.match(timelineEn, /Branch/);
assert.match(timelineEn, /Time in queue/);
assert.match(timelineEn, /Duration/);
assert.match(timelineEn, /Generation/);
assert.match(timelineEn, /外部标题 stays unchanged/);
assert.match(timelineEn, /alice/);

const timelineZh = renderTimelineAt("zh-CN").textContent;
assert.match(timelineZh, /分支/);
assert.match(timelineZh, /队列用时/);
assert.match(timelineZh, /持续时间/);
assert.match(timelineZh, /代次/);
assert.match(timelineZh, /外部标题 stays unchanged/);
assert.match(timelineZh, /alice/);
assert.doesNotMatch(timelineZh, /No activity yet\./);

// --- Home -------------------------------------------------------------------
const homeEn = renderHomeAt("en").textContent;
assert.match(homeEn, /Merge queue/);
assert.match(homeEn, /Jump/);
assert.match(homeEn, /Dequeue/);
assert.match(homeEn, /7 days/);
assert.match(homeEn, /外部队列标题 stays unchanged/);
assert.match(homeEn, /bob/);
assert.match(homeEn, /#7/);

const homeZh = renderHomeAt("zh-CN").textContent;
assert.match(homeZh, /合并队列/);
assert.match(homeZh, /插队/);
assert.match(homeZh, /出队/);
assert.match(homeZh, /7 天/);
assert.match(homeZh, /添加拉取请求/);
assert.match(homeZh, /外部队列标题 stays unchanged/);
assert.match(homeZh, /bob/);
assert.match(homeZh, /#7/);
assert.doesNotMatch(homeZh, /Jump/);

// --- Home: default-branch drift hold ---------------------------------------
const driftState = {
  status: "paused",
  paused: {
    reason: "default_branch_drift",
    message:
      "the repository default branch is `trunk` but this queue is bound to `main`; MergeSpan never rebinds automatically. Restore the default branch or move this repository to a deployment/queue bound to `trunk`.",
  },
  queue: [],
  active: null,
  blocked: [],
};
const driftEn = renderHomeAt("en", {
  state: driftState,
  statusKey: "paused",
}).textContent;
assert.match(driftEn, /Queue paused/);
assert.match(driftEn, /bound to `main`/);
assert.match(driftEn, /`trunk`/);
assert.match(driftEn, /Restore the default branch/);
assert.match(driftEn, /never rebinds/);
assert.doesNotMatch(driftEn, /Starting the next candidate/);
assert.doesNotMatch(driftEn, /Queue is clear/);

const driftZh = renderHomeAt("zh-CN", {
  state: driftState,
  statusKey: "paused",
}).textContent;
assert.match(driftZh, /队列已暂停/);
assert.match(driftZh, /bound to `main`/);

// --- Activity ---------------------------------------------------------------
const eventsEn = renderEventsAt("en").textContent;
assert.match(eventsEn, /Activity/);
assert.match(eventsEn, /History/);
assert.match(eventsEn, /All events/);
assert.match(eventsEn, /Removed from the queue/);
assert.match(eventsEn, /All results/);
assert.match(eventsEn, /Check failed/);
assert.match(eventsEn, /Pull request timeline/);
assert.match(eventsEn, /external failure detail stays unchanged/);
assert.match(eventsEn, /Label·check failed/);
assert.match(eventsEn, /外部活动标题 stays unchanged/);
assert.match(eventsEn, /carol/);

const eventsZh = renderEventsAt("zh-CN").textContent;
assert.match(eventsZh, /活动/);
assert.match(eventsZh, /历史/);
assert.match(eventsZh, /全部事件/);
assert.match(eventsZh, /已从队列移除/);
assert.match(eventsZh, /全部结果/);
assert.match(eventsZh, /检查失败/);
assert.match(eventsZh, /拉取请求时间线/);
assert.match(eventsZh, /external failure detail stays unchanged/);
assert.match(eventsZh, /标签·检查失败/);
assert.match(eventsZh, /外部活动标题 stays unchanged/);
assert.match(eventsZh, /carol/);
assert.doesNotMatch(eventsZh, /All events/);

// --- Event detail enums -----------------------------------------------------
const panelEn = renderEventsAt("en", [panelEvent], panelEvent.id).textContent;
assert.equal(panelEn.match(/accepted deferred/g)?.length, 2);
assert.doesNotMatch(panelEn, /accepted_deferred/);
assert.match(panelEn, /admin/);
assert.match(panelEn, /Dashboard·accepted deferred/);

const panelZh = renderEventsAt(
  "zh-CN",
  [panelEvent],
  panelEvent.id,
).textContent;
assert.equal(panelZh.match(/已接受（延迟生效）/g)?.length, 2);
assert.match(panelZh, /管理员/);
assert.match(panelZh, /仪表板·已接受（延迟生效）/);
assert.doesNotMatch(panelZh, /accepted[_ ]deferred/);

const unknownEn = renderEventsAt(
  "en",
  [unknownPanelEvent],
  unknownPanelEvent.id,
).textContent;
assert.equal(unknownEn.match(/future_result_v2/g)?.length, 2);
assert.match(unknownEn, /future_result_v2/);
assert.match(unknownEn, /future_role/);
assert.doesNotMatch(unknownEn, /future result v2/);

const unknownZh = renderEventsAt(
  "zh-CN",
  [unknownPanelEvent],
  unknownPanelEvent.id,
).textContent;
assert.equal(unknownZh.match(/future_result_v2/g)?.length, 2);
assert.match(unknownZh, /future_result_v2/);
assert.match(unknownZh, /future_role/);
assert.doesNotMatch(unknownZh, /future result v2/);

// --- Static export / source shape checks ------------------------------------
for (const rel of [
  "web/js/timeline.js",
  "web/js/views/home.js",
  "web/js/views/events.js",
]) {
  const src = readFileSync(join(root, rel), "utf8");
  assert.ok(
    src.includes('from"./i18n.js"') || src.includes('from"../i18n.js"'),
    `${rel} must import from i18n.js`,
  );
  assert.ok(
    src.includes("createTranslator"),
    `${rel} must use createTranslator`,
  );
}

test("empty history tabs show loading only in the list until the first response", () => {
  for (const [tab, empty] of [
    ["merged", /No merges/],
    ["dequeued", /No removals/],
  ]) {
    const render = (loading) =>
      renderHomeAt("en", {
        tab,
        [tab]: { events: [], nextCursor: null, loading, loaded: !loading },
      });
    const panel = (home) => {
      const find = (node) =>
        node.getAttribute?.("role") === "tabpanel"
          ? node
          : node.childNodes.map(find).find(Boolean);
      return find(home);
    };
    const loading = render(true);
    assert.match(panel(loading).textContent, /Loading…/);
    assert.doesNotMatch(panel(loading).textContent, empty);
    assert.doesNotMatch(loading.textContent, /Refreshing/);
    assert.match(panel(render(false)).textContent, empty);
  }
});

test("queue tab links are explicit and preserve the rest of the URL for modified clicks", () => {
  const previous = window.location;
  window.location = new URL(
    "https://example.com/o/r?mock=1&dfilter=expiry&tab=merged#keep",
  );
  try {
    const links = {};
    function visit(node) {
      const tab = node.getAttribute?.("data-tab");
      if (tab) links[tab] = node.getAttribute("href");
      node.childNodes.forEach(visit);
    }
    visit(renderHomeAt("en", { tab: "merged" }));
    assert.deepEqual(links, {
      queued: "?mock=1&dfilter=expiry&tab=queued#keep",
      merged: "?mock=1&dfilter=expiry&tab=merged#keep",
      dequeued: "?mock=1&dfilter=expiry&tab=dequeued#keep",
    });
  } finally {
    window.location = previous;
  }
});

test("passed setup keeps only the repository configuration evidence visible", () => {
  setLocale("en");
  const detail =
    "Configuration inferred from active ruleset main protection: required checks verify / fast, verify / integration.";
  const passedNode = renderSetup({
    setup: {
      summary: "passed",
      cached: false,
      checks: [
        {
          id: "app_permissions",
          label: "App permissions",
          status: "passed",
          detail: "unrelated app evidence",
          remediation: "",
        },
        {
          id: "repository_config",
          label: "Base configuration",
          status: "passed",
          detail,
          remediation: "",
        },
        {
          id: "config_loaded",
          label: "Configuration loaded by the queue",
          status: "passed",
          detail: "unrelated loaded evidence",
          remediation: "",
        },
      ],
    },
    onRecheck: noop,
  });
  const passed = passedNode.textContent;
  assert.match(passed, /All setup checks passed\./);
  assert.match(passed, /Configuration inferred from active ruleset/);
  assert.match(passed, /verify \/ fast/);
  assert.doesNotMatch(passed, /unrelated app evidence|unrelated loaded evidence/);
  assert.doesNotMatch(passed, /App permissions|Configuration loaded by the queue/);
  const rowIds = [];
  const visit = (node) => {
    const id = node.getAttribute?.("data-check");
    if (id) rowIds.push(id);
    node.childNodes.forEach(visit);
  };
  visit(passedNode);
  assert.deepEqual(rowIds, ["repository_config"]);

  const legacyNode = renderSetup({
    setup: {
      summary: "passed",
      checks: [
        {
          id: "app_permissions",
          label: "App permissions",
          status: "passed",
          detail: "legacy evidence",
          remediation: "",
        },
      ],
    },
    onRecheck: noop,
  });
  const legacy = legacyNode.textContent;
  assert.match(legacy, /All setup checks passed\./);
  assert.doesNotMatch(legacy, /legacy evidence|App permissions/);
  const legacyRowIds = [];
  const visitLegacy = (node) => {
    const id = node.getAttribute?.("data-check");
    if (id) legacyRowIds.push(id);
    node.childNodes.forEach(visitLegacy);
  };
  visitLegacy(legacyNode);
  assert.deepEqual(legacyRowIds, []);
  setLocale("en");
});

test("setup renders ignored configuration settings and suggestions as text", () => {
  setLocale("en");
  const detail =
    "Mock base `main` configuration is valid. Ignored unknown setting(s): " +
    "`requird_checks` (Did you mean `required_checks`?), " +
    "`<img src=x onerror=\"window.__xss=1\">`. They do not change queue policy.";
  const node = renderSetup({
    setup: {
      summary: "passed",
      checks: [
        {
          id: "repository_config",
          label: "Base configuration",
          status: "passed",
          detail,
          remediation: "No action needed.",
        },
      ],
    },
    onRecheck: noop,
  });
  assert.match(node.textContent, /Ignored unknown setting\(s\)/);
  assert.match(node.textContent, /requird_checks/);
  assert.match(node.textContent, /Did you mean `required_checks`\?/);
  assert.match(node.textContent, /<img src=x onerror="window\.__xss=1">/);
  const findTag = (current, tag) =>
    String(current?.tagName || "").toLowerCase() === tag ||
    [...(current?.childNodes || [])].some((child) => findTag(child, tag));
  assert.equal(findTag(node, "img"), false);
  setLocale("en");
});

test("not-enabled guidance points at base rules instead of a required config file", () => {
  setLocale("en");
  const setup = {
    summary: "not_enabled",
    checks: [
      {
        id: "repository_config",
        label: "Base configuration",
        status: "not_enabled",
        detail: ".github/mergespan.toml was not found on the base branch.",
        remediation:
          "Add .github/mergespan.toml to the base branch following the MergeSpan Quick Start, then recheck setup.",
      },
    ],
  };
  try {
    const english = renderSetup({ setup, onRecheck: noop }).textContent;
    assert.match(english, /Check the base branch rules and required checks/);
    assert.match(english, /Quick Start/);
    assert.doesNotMatch(english, /\.github\/mergespan\.toml/);

    setLocale("zh-CN");
    const chinese = renderSetup({ setup, onRecheck: noop }).textContent;
    assert.match(chinese, /基础分支规则/);
    assert.match(chinese, /快速入门/);
    assert.doesNotMatch(chinese, /\.github\/mergespan\.toml/);
  } finally {
    setLocale("en");
  }
});

console.log("PASS: queue-activity i18n smoke test");
