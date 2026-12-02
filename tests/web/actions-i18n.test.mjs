// SPDX-License-Identifier: AGPL-3.0-only
import { test } from "node:test";
import assert from "node:assert/strict";
import { copyFile, mkdtemp, mkdir, rm, writeFile } from "node:fs/promises";
import { existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = fileURLToPath(new URL("../../", import.meta.url));
const sourceDir = join(root, "web", "js");

async function loadModules() {
  const directory = await mkdtemp(join(tmpdir(), "mergespan-actions-i18n-"));
  await mkdir(directory, { recursive: true });
  for (const file of ["errors.js", "api.js", "mock.js"]) {
    await copyFile(join(sourceDir, file), join(directory, file));
  }
  // The shared i18n module lands independently. Keep this test focused on the
  // error contract by supplying the agreed interface when it is not present.
  if (!existsSync(join(sourceDir, "i18n.js"))) {
    await writeFile(
      join(directory, "i18n.js"),
      `let locale = "en";
export function getLocale() { return locale; }
export function setLocale(next) { locale = next === "zh-CN" ? "zh-CN" : "en"; }
export function createTranslator(messages) {
  return (key, vars = {}, fallback) => {
    const pair = messages[key];
    if (!pair) return fallback ?? key;
    return (locale === "zh-CN" ? pair[1] : pair[0]).replace(/\\{(\\w+)\\}/g, (_, name) =>
      Object.hasOwn(vars, name) ? String(vars[name]) : "{" + name + "}",
    );
  };
}
`,
    );
  } else {
    await copyFile(join(sourceDir, "i18n.js"), join(directory, "i18n.js"));
  }
  const errors = await import(pathToFileURL(join(directory, "errors.js")));
  const api = await import(pathToFileURL(join(directory, "api.js")));
  const mock = await import(pathToFileURL(join(directory, "mock.js")));
  const i18n = await import(pathToFileURL(join(directory, "i18n.js")));
  return { errors, api, mock, i18n, directory };
}

const loaded = await loadModules();
const { ApiError, NetworkError, errorMessage } = loaded.errors;
const { LiveTransport } = loaded.api;
const { MockTransport } = loaded.mock;
const i18n = loaded.i18n;

function locale(value) {
  i18n.setLocale(value);
}

test("known stable codes use localized dialog copy", () => {
  locale("en");
  assert.equal(
    errorMessage(new ApiError(403, "forbidden")),
    "You do not have permission to perform this action.",
  );
  assert.equal(
    errorMessage(new ApiError(404, "not_found")),
    "The requested resource was not found.",
  );
  locale("zh-CN");
  assert.equal(errorMessage(new ApiError(403, "forbidden")), "你没有执行此操作的权限。");
  assert.equal(errorMessage(new ApiError(404, "not_found")), "找不到请求的资源。");
  assert.equal(
    errorMessage(new ApiError(401, "unauthenticated")),
    "会话已过期，请重新登录。",
  );
  locale("en");
});

test("documented stable codes precede generic HTTP status labels", () => {
  locale("en");
  const csrf = new ApiError(
    403,
    "csrf_invalid",
    "the CSRF token is missing or does not match",
    null,
    "the CSRF token is missing or does not match",
  );
  assert.equal(errorMessage(csrf), "The CSRF token is missing or does not match.");
  assert.equal(
    errorMessage(new ApiError(403, "origin_invalid")),
    "The request origin is not permitted.",
  );
  assert.equal(
    errorMessage(new ApiError(400, "invalid_state")),
    "The login state is invalid. Sign in again.",
  );
  assert.equal(
    errorMessage(new ApiError(404, "snapshot_not_found")),
    "No state snapshot exists.",
  );
  assert.equal(
    errorMessage(new ApiError(502, "upstream_error")),
    "GitHub could not be reached. Try again shortly.",
  );
  assert.equal(
    errorMessage(new ApiError(503, "entropy_unavailable")),
    "A secure session cannot be created right now. Try again shortly.",
  );
  assert.equal(
    errorMessage(new ApiError(414, "uri_too_long")),
    "The request path is too long.",
  );
  locale("zh-CN");
  assert.equal(errorMessage(csrf), "CSRF 令牌缺失或不匹配。");
  assert.equal(errorMessage(new ApiError(403, "origin_invalid")), "不允许该请求来源。");
  assert.equal(
    errorMessage(new ApiError(400, "invalid_state")),
    "登录状态无效，请重新登录。",
  );
  assert.equal(errorMessage(new ApiError(404, "snapshot_not_found")), "尚无状态快照。");
  assert.equal(
    errorMessage(new ApiError(502, "upstream_error")),
    "无法连接 GitHub，请稍后重试。",
  );
  assert.equal(
    errorMessage(new ApiError(503, "entropy_unavailable")),
    "暂时无法创建安全会话，请稍后重试。",
  );
  assert.equal(errorMessage(new ApiError(414, "uri_too_long")), "请求路径过长。");
  assert.doesNotMatch(errorMessage(csrf), /权限/);
  locale("en");
});

test("unknown codes keep the original message instead of a status label", () => {
  locale("en");
  const future = new ApiError(
    403,
    "csrf_rotated",
    "The CSRF token rotated.",
    null,
    "The CSRF token rotated.",
  );
  assert.equal(
    errorMessage(future),
    "Request failed (csrf_rotated). (Detail: The CSRF token rotated.)",
  );
  locale("zh-CN");
  assert.equal(
    errorMessage(future),
    "请求失败（csrf_rotated）。（详情：The CSRF token rotated.）",
  );
  locale("en");
});

test("broad known codes keep the server's specific message", () => {
  locale("en");
  const forbidden = new ApiError(
    403,
    "forbidden",
    "the session user does not have the required permission",
    null,
    "the session user does not have the required permission",
  );
  assert.equal(
    errorMessage(forbidden),
    "You do not have permission to perform this action. (Detail: the session user does not have the required permission)",
  );
  const upstream = new ApiError(
    502,
    "upstream_error",
    "GitHub returned an invalid grant",
    null,
    "GitHub returned an invalid grant",
  );
  assert.equal(
    errorMessage(upstream),
    "GitHub could not be reached. Try again shortly. (Detail: GitHub returned an invalid grant)",
  );
  locale("zh-CN");
  assert.equal(
    errorMessage(forbidden),
    "你没有执行此操作的权限。（详情：the session user does not have the required permission）",
  );
  locale("en");
});

test("status is a stable fallback when the error code is absent", () => {
  locale("zh-CN");
  assert.equal(errorMessage(new ApiError(503, null)), "仓库后端暂不可用，请稍后重试。");
  assert.equal(errorMessage(new ApiError(429, null)), "请求失败（状态码 429）。");
  locale("en");
  assert.equal(
    errorMessage(new ApiError(429, null)),
    "Request failed with status 429.",
  );
});

test("structured admission conflicts translate without matching prose", () => {
  locale("zh-CN");
  const draft = new ApiError(
    409,
    "conflict",
    "the pull request is a draft and cannot be queued",
    null,
    "the pull request is a draft and cannot be queued",
    "draft_pull_request",
  );
  assert.equal(errorMessage(draft), "拉取请求是草稿，无法加入合并队列。");
  const uninitialized = new ApiError(
    409,
    "conflict",
    "MergeSpan has not received any events for this repository yet. Try Reconcile first.",
    null,
    null,
    "not_initialized",
  );
  assert.equal(
    errorMessage(uninitialized),
    "MergeSpan 尚未收到此仓库的任何事件。请先尝试重新协调。",
  );
  const reasons = [
    ["draft_pull_request", "拉取请求是草稿，无法加入合并队列。"],
    ["pull_request_closed", "拉取请求已关闭或已合并，无法加入合并队列。"],
    ["base_mismatch", "拉取请求的目标分支不同。"],
    ["fork_not_supported", "不支持来自复刻仓库的拉取请求。"],
    ["not_initialized", "MergeSpan 尚未收到此仓库的任何事件。请先尝试重新协调。"],
  ];
  for (const [reasonCode, expected] of reasons) {
    assert.equal(
      errorMessage(new ApiError(409, "conflict", null, null, null, reasonCode)),
      expected,
    );
  }
  locale("en");
  assert.equal(
    errorMessage(draft),
    "The pull request is a draft and cannot be queued.",
  );
});

test("unknown backend evidence and untyped conflict detail are preserved", () => {
  locale("zh-CN");
  const unknown = new ApiError(502, "upstream_failed", "GitHub returned 502", "req-9", "GitHub returned 502");
  assert.equal(
    errorMessage(unknown),
    "请求失败（upstream_failed）。（详情：GitHub returned 502）",
  );
  const conflict = new ApiError(
    409,
    "conflict",
    "The queue is not paused, so it cannot be resumed.",
    null,
    "The queue is not paused, so it cannot be resumed.",
  );
  assert.equal(
    errorMessage(conflict),
    "当前状态不允许此操作。（详情：The queue is not paused, so it cannot be resumed.）",
  );
  const noCode = new ApiError(500, null, "The coordinator stopped.");
  assert.equal(
    errorMessage(noCode),
    "请求失败（状态码 500）。（详情：The coordinator stopped.）",
  );
  const statusOnlyConflict = new ApiError(
    409,
    null,
    "The queue is not paused, so it cannot be resumed.",
    null,
    "The queue is not paused, so it cannot be resumed.",
  );
  assert.equal(
    errorMessage(statusOnlyConflict),
    "当前状态不允许此操作。（详情：The queue is not paused, so it cannot be resumed.）",
  );
  const invalid = new ApiError(
    400,
    "invalid_request",
    "X-MergeSpan-Request-Id is required",
    null,
    "X-MergeSpan-Request-Id is required",
  );
  assert.equal(
    errorMessage(invalid),
    "请求无效。（详情：X-MergeSpan-Request-Id is required）",
  );
  locale("en");
  assert.equal(
    errorMessage(unknown),
    "Request failed (upstream_failed). (Detail: GitHub returned 502)",
  );
});

test("network and unexpected failures are localized too", () => {
  locale("zh-CN");
  assert.equal(
    errorMessage(new NetworkError()),
    "无法连接 MergeSpan API，请检查服务器后重试。",
  );
  assert.equal(errorMessage(new Error("boom")), "发生意外错误。");
  locale("en");
  assert.equal(
    errorMessage(new NetworkError()),
    "Cannot reach the MergeSpan API. Check the server and try again.",
  );
});

test("the live transport surfaces CSRF rejection detail without a permission mask", async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async () =>
    new Response(
      JSON.stringify({
        error: {
          code: "csrf_invalid",
          message: "the CSRF token is missing or does not match",
        },
      }),
      { status: 403, headers: { "Content-Type": "application/json" } },
    );
  try {
    const transport = new LiveTransport();
    const caught = await transport
      .request({ method: "POST", path: "/api/v1/repos/acme/demo/reconcile" })
      .catch((error) => error);
    assert.equal(caught.status, 403);
    assert.equal(caught.code, "csrf_invalid");
    assert.equal(caught.detail, "the CSRF token is missing or does not match");
    locale("en");
    assert.equal(errorMessage(caught), "The CSRF token is missing or does not match.");
    locale("zh-CN");
    assert.equal(errorMessage(caught), "CSRF 令牌缺失或不匹配。");
    assert.doesNotMatch(errorMessage(caught), /权限/);
    locale("en");
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("the mock transport carries the same optional reason-code evidence", async () => {
  const transport = new MockTransport();
  transport.loaded = true;
  transport.loggedOut = true;
  transport.fixtures = {
    errors: {
      401: {
        status: 401,
        body: {
          error: {
            code: "unauthenticated",
            message: "Your session has expired. Sign in again.",
            reason_code: "not_initialized",
          },
        },
      },
    },
  };
  const caught = await transport
    .request({ method: "GET", path: "/api/v1/me" })
    .catch((error) => error);
  assert.equal(caught.status, 401);
  assert.equal(caught.code, "unauthenticated");
  assert.equal(caught.reasonCode, "not_initialized");
  assert.equal(caught.detail, "Your session has expired. Sign in again.");
});

test("the live transport carries optional reason codes as structured evidence", async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async () =>
    new Response(
      JSON.stringify({
        error: {
          code: "conflict",
          message: "the pull request is a draft and cannot be queued",
          reason_code: "draft_pull_request",
        },
      }),
      { status: 409, headers: { "Content-Type": "application/json" } },
    );
  try {
    const transport = new LiveTransport();
    const caught = await transport
      .request({ method: "POST", path: "/api/v1/repos/acme/demo/prs/7/add" })
      .catch((error) => error);
    assert.equal(caught.status, 409);
    assert.equal(caught.code, "conflict");
    assert.equal(caught.reasonCode, "draft_pull_request");
    assert.equal(caught.detail, "the pull request is a draft and cannot be queued");
    locale("zh-CN");
    assert.equal(errorMessage(caught), "拉取请求是草稿，无法加入合并队列。");
    locale("en");
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test.after(async () => {
  locale("en");
  await rm(loaded.directory, { recursive: true, force: true });
});
