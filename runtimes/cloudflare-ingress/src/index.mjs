// SPDX-License-Identifier: AGPL-3.0-only
//
// MergeSpan ingress-only Worker, zero-npm ES module entry.
//
// Contract: `GET /health` and `POST /webhook` only. A verified GitHub webhook
// becomes the same versionless `HintEnvelope` the Rust ingress builds, and is
// forwarded to the existing repository Durable Object through the cross-script
// `REPOSITORY` binding. The Rust ingress in `runtimes/cloudflare` and its
// `ingress-only` feature remain unchanged.
//
// This module never logs headers, bodies, keys, signatures, or delivery IDs.
// It never forwards the raw payload or an arbitrary request header.

const HEALTH_PATH = "/health";
const WEBHOOK_PATH = "/webhook";
const MAX_WEBHOOK_BODY_BYTES = 1024 * 1024;
// The Rust Worker runs on wasm32, where usize is 32 bits. A larger
// Content-Length fails `parse::<usize>()` and is ignored there.
const MAX_WASM_USIZE = 0xffffffff;

const HEADER_EVENT = "x-github-event";
const HEADER_DELIVERY = "x-github-delivery";
const HEADER_SIGNATURE_256 = "x-hub-signature-256";
const HEADER_INTERNAL_TIMESTAMP = "x-mergespan-internal-timestamp";
const HEADER_INTERNAL_SIGNATURE = "x-mergespan-internal-signature";

const DO_NOTIFY_PATH = "/internal/notify";
const INTERNAL_DOMAIN = "mergespan/internal/v1";
const INTERNAL_KEY_LABEL = "mergespan/internal/key/v1\0";
const GITHUB_ACTIONS_APP_ID = 15368;
const DEFAULT_BASE = "main";
const MAX_SAFE_U64 = Number.MAX_SAFE_INTEGER;

const encoder = new TextEncoder();

const TOP_PULL_REQUEST_KEYS = new Set([
  "action",
  "repository",
  "installation",
  "sender",
  "pull_request",
]);
const TOP_PUSH_KEYS = new Set([
  "ref",
  "before",
  "after",
  "created",
  "deleted",
  "forced",
  "repository",
  "installation",
  "sender",
  "head_commit",
]);
const TOP_CHECK_RUN_KEYS = new Set([
  "action",
  "repository",
  "installation",
  "sender",
  "check_run",
]);
const TOP_CHECK_SUITE_KEYS = new Set([
  "action",
  "repository",
  "installation",
  "sender",
  "check_suite",
]);
const TOP_WORKFLOW_RUN_KEYS = new Set([
  "action",
  "repository",
  "installation",
  "sender",
  "workflow_run",
]);
const TOP_PING_KEYS = new Set([
  "zen",
  "hook_id",
  "repository",
  "installation",
  "sender",
]);

const REPOSITORY_KEYS = new Set([
  "id",
  "full_name",
  "name",
  "owner",
  "default_branch",
  "private",
]);
const OWNER_KEYS = new Set(["login"]);
const INSTALLATION_KEYS = new Set(["id"]);
const SENDER_KEYS = new Set(["login"]);
const USER_KEYS = new Set(["login"]);
const LABEL_KEYS = new Set(["name"]);
const REPO_BRIEF_KEYS = new Set(["id"]);
const PR_REF_KEYS = new Set(["sha", "ref", "repo"]);
const PR_KEYS = new Set([
  "number",
  "state",
  "draft",
  "merged",
  "head",
  "base",
  "labels",
  "user",
  "updated_at",
  "merged_at",
]);
const HEAD_COMMIT_KEYS = new Set(["id"]);
const APP_KEYS = new Set(["id", "slug"]);
const PR_NUMBER_KEYS = new Set(["number"]);
const CHECK_RUN_KEYS = new Set([
  "id",
  "name",
  "head_sha",
  "status",
  "conclusion",
  "external_id",
  "app",
  "check_suite",
  "started_at",
  "completed_at",
  "pull_requests",
  "details_url",
]);
const CHECK_SUITE_KEYS = new Set([
  "id",
  "head_sha",
  "head_branch",
  "status",
  "conclusion",
  "app",
  "pull_requests",
]);
const WORKFLOW_RUN_KEYS = new Set([
  "id",
  "name",
  "head_sha",
  "head_branch",
  "event",
  "status",
  "conclusion",
  "workflow_id",
  "run_attempt",
  "run_number",
  "path",
]);

const CHECK_STATUSES = new Set([
  "queued",
  "in_progress",
  "completed",
  "waiting",
  "requested",
  "pending",
]);
const CHECK_CONCLUSIONS = new Set([
  "success",
  "failure",
  "neutral",
  "cancelled",
  "skipped",
  "timed_out",
  "action_required",
  "stale",
  "startup_failure",
]);

class InvalidWebhook extends Error {}
class BodyTooLarge extends Error {}
class BodyReadError extends Error {}

export default {
  async fetch(request, env) {
    return handleRequest(request, env);
  },
};

export async function handleRequest(request, env, now = Date.now) {
  const url = new URL(request.url);
  if (request.method === "GET" && url.pathname === HEALTH_PATH) {
    return healthResponse();
  }
  if (request.method === "POST" && url.pathname === WEBHOOK_PATH) {
    return handleWebhook(request, env, now);
  }
  return notFoundResponse();
}

export async function handleWebhook(request, env, now = Date.now) {
  const signature = request.headers.get(HEADER_SIGNATURE_256);
  if (signature === null) {
    return errorResponse("missing signature", 401);
  }
  const event = request.headers.get(HEADER_EVENT);
  if (event === null) {
    return errorResponse("missing event", 400);
  }
  const delivery = request.headers.get(HEADER_DELIVERY);
  if (delivery === null) {
    return errorResponse("missing delivery id", 400);
  }
  const secret = env?.GITHUB_WEBHOOK_SECRET;
  if (typeof secret !== "string" || secret.length === 0) {
    return errorResponse("server error", 500);
  }

  let body;
  try {
    body = await readBounded(request, MAX_WEBHOOK_BODY_BYTES);
  } catch (error) {
    if (error instanceof BodyTooLarge) {
      return errorResponse("payload too large", 413);
    }
    return errorResponse("invalid request", 400);
  }

  if (!(await verifyWebhookSignature(secret, body, signature))) {
    return errorResponse("invalid signature", 401);
  }

  let parsed;
  try {
    parsed = parseWebhook(event, delivery, body);
  } catch (error) {
    if (error instanceof InvalidWebhook) {
      return errorResponse("invalid webhook", 400);
    }
    // A programming failure is not a malformed delivery; let the runtime
    // produce its generic 500 rather than reporting it as a client error.
    throw error;
  }
  if (parsed.kind === "ping") {
    return new Response("pong", {
      status: 200,
      headers: { "content-type": "text/plain; charset=utf-8" },
    });
  }
  if (parsed.kind === "ignore") {
    return new Response(null, { status: 202 });
  }
  if (signalFromHint(parsed.hint) === null) {
    return new Response(null, { status: 202 });
  }

  try {
    const accepted = await notifyQueue(env, parsed.hint, secret, now());
    if (accepted) {
      return new Response(null, { status: 202 });
    }
  } catch {
    // The response stays fixed and value-free, like the Rust handler.
  }
  return errorResponse("queue notification failed", 502);
}

export async function readBounded(request, limit = MAX_WEBHOOK_BODY_BYTES) {
  const declaredHeader = request.headers.get("content-length");
  if (declaredHeader !== null) {
    const declared = parseWasmUsize(declaredHeader);
    if (declared !== null && declared > limit) {
      throw new BodyTooLarge();
    }
  }
  if (request.body === null || request.body === undefined) {
    return new Uint8Array(0);
  }

  const reader = request.body.getReader();
  const chunks = [];
  let total = 0;
  for (;;) {
    let chunk;
    try {
      chunk = await reader.read();
    } catch {
      throw new BodyReadError();
    }
    if (chunk.done) {
      break;
    }
    total += chunk.value.byteLength;
    if (total > limit) {
      try {
        await reader.cancel();
      } catch {
        // The size error wins; cancellation failure is not observable.
      }
      throw new BodyTooLarge();
    }
    chunks.push(chunk.value);
  }

  const body = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    body.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return body;
}

function parseWasmUsize(value) {
  const trimmed = rustTrim(value);
  if (!/^\+?[0-9]+$/.test(trimmed)) {
    return null;
  }
  const parsed = Number(trimmed);
  if (!Number.isSafeInteger(parsed) || parsed > MAX_WASM_USIZE) {
    return null;
  }
  return parsed;
}

export async function verifyWebhookSignature(secret, body, signatureHeader) {
  const header = rustTrim(signatureHeader);
  if (header.length === 0) {
    return false;
  }
  const separator = header.indexOf("=");
  if (separator < 0) {
    return false;
  }
  if (!asciiEqualIgnoreCase(header.slice(0, separator), "sha256")) {
    return false;
  }
  const hex = header.slice(separator + 1);
  if (!/^[0-9a-fA-F]{64}$/.test(hex)) {
    return false;
  }
  try {
    const key = await crypto.subtle.importKey(
      "raw",
      encoder.encode(secret),
      { name: "HMAC", hash: "SHA-256" },
      false,
      ["verify"],
    );
    return await crypto.subtle.verify("HMAC", key, hexToBytes(hex), body);
  } catch {
    return false;
  }
}

/**
 * Parse a verified delivery and build the same versionless hint the Rust
 * `HintEnvelope::from_webhook` builds, then apply the same best-effort
 * top-level `label.name` enrichment as `HintEnvelope::with_verified_label`.
 */
export function parseWebhook(event, delivery, bodyBytes) {
  validateDeliveryId(delivery);
  if (!validEventHeader(event)) {
    return { kind: "ignore" };
  }
  if (!isKnownEvent(event)) {
    return { kind: "ignore" };
  }

  const text = decodeUtf8(bodyBytes);
  try {
    JSON.parse(text);
  } catch {
    throw new InvalidWebhook();
  }
  const root = scanJson(text);

  switch (event) {
    case "ping":
      parsePing(root);
      return { kind: "ping" };
    case "pull_request":
      return { kind: "hint", hint: parsePullRequest(delivery, root) };
    case "push":
      return { kind: "hint", hint: parsePush(delivery, root) };
    case "check_run":
      return { kind: "hint", hint: parseCheckRun(delivery, root) };
    case "check_suite":
      return { kind: "hint", hint: parseCheckSuite(delivery, root) };
    case "workflow_run":
      return { kind: "hint", hint: parseWorkflowRun(delivery, root) };
    default:
      return { kind: "ignore" };
  }
}

export function signalFromHint(hint) {
  const data = hint.data;
  switch (data.kind) {
    case "pull_request":
    case "pull_request_label":
      return data.number !== 0 ? { type: "pull", number: data.number } : null;
    case "push":
      if (
        data.ref_name.startsWith("refs/heads/") &&
        data.ref_name.slice("refs/heads/".length) === DEFAULT_BASE
      ) {
        return { type: "reconcile" };
      }
      return null;
    case "check_run":
    case "check_suite":
      return data.app_id === GITHUB_ACTIONS_APP_ID
        ? { type: "checks", headSha: data.head_sha }
        : null;
    case "workflow_run":
      return { type: "checks", headSha: data.head_sha };
    default:
      return null;
  }
}

export async function notifyQueue(env, hint, secret, timestampMs) {
  const body = JSON.stringify(hint);
  const objectName = String(hint.repository_id);
  if (
    env === null ||
    typeof env !== "object" ||
    env.REPOSITORY === null ||
    typeof env.REPOSITORY !== "object" ||
    typeof env.REPOSITORY.idFromName !== "function" ||
    typeof env.REPOSITORY.get !== "function"
  ) {
    throw new Error("repository binding unavailable");
  }
  if (!Number.isSafeInteger(timestampMs) || timestampMs < 0) {
    throw new Error("clock unavailable");
  }

  const objectId = env.REPOSITORY.idFromName(objectName);
  const stub = env.REPOSITORY.get(objectId);
  const signature = await signInternalRequest(secret, timestampMs, body);
  const headers = new Headers();
  headers.set("content-type", "application/json");
  headers.set(HEADER_INTERNAL_TIMESTAMP, String(timestampMs));
  headers.set(HEADER_INTERNAL_SIGNATURE, signature);

  const response = await stub.fetch(`https://internal${DO_NOTIFY_PATH}`, {
    method: "POST",
    headers,
    body,
  });
  return response.status >= 200 && response.status < 300;
}

export async function signInternalRequest(secret, timestampMs, body) {
  if (!Number.isSafeInteger(timestampMs) || timestampMs < 0) {
    throw new Error("clock unavailable");
  }
  const bodyBytes = encoder.encode(body);
  const bodyHash = hexLower(await crypto.subtle.digest("SHA-256", bodyBytes));
  const canonical = `${INTERNAL_DOMAIN}\n${timestampMs}\nPOST\n${DO_NOTIFY_PATH}\n${bodyHash}`;
  const key = await internalKey(secret);
  const signature = await crypto.subtle.sign(
    "HMAC",
    key,
    encoder.encode(canonical),
  );
  return hexLower(signature);
}

async function internalKey(secret) {
  const secretBytes = encoder.encode(secret);
  const label = encoder.encode(INTERNAL_KEY_LABEL);
  const input = new Uint8Array(label.length + secretBytes.length);
  input.set(label, 0);
  input.set(secretBytes, label.length);
  const digest = await crypto.subtle.digest("SHA-256", input);
  return crypto.subtle.importKey(
    "raw",
    digest,
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
}

function healthResponse() {
  return new Response('{"service":"mergespan","status":"ok"}', {
    status: 200,
    headers: {
      "cache-control": "no-store",
      "content-type": "application/json",
      "x-content-type-options": "nosniff",
    },
  });
}

function notFoundResponse() {
  return new Response('{"error":"not_found"}', {
    status: 404,
    headers: {
      "cache-control": "no-store",
      "content-type": "application/json",
      "x-content-type-options": "nosniff",
    },
  });
}

function errorResponse(message, status) {
  const response = new Response(message, { status });
  // `worker::Response::error` writes the fixed message without a Content-Type.
  response.headers.delete("content-type");
  return response;
}

function decodeUtf8(bytes) {
  let text;
  try {
    text = new TextDecoder("utf-8", {
      fatal: true,
      ignoreBOM: true,
    }).decode(bytes);
  } catch {
    throw new InvalidWebhook();
  }
  if (text.length > 0 && text.charCodeAt(0) === 0xfeff) {
    throw new InvalidWebhook();
  }
  return text;
}

function validateDeliveryId(value) {
  if (value.length < 1 || value.length > 128) {
    throw new InvalidWebhook();
  }
  for (let index = 0; index < value.length; index += 1) {
    const code = value.charCodeAt(index);
    if (code < 0x21 || code > 0x7e || code === 0x2c || code === 0x22) {
      throw new InvalidWebhook();
    }
  }
}

function validEventHeader(value) {
  if (utf8Length(value) > 64) {
    return false;
  }
  for (let index = 0; index < value.length; index += 1) {
    const code = value.charCodeAt(index);
    const lower = code >= 0x61 && code <= 0x7a;
    const digit = code >= 0x30 && code <= 0x39;
    if (!lower && !digit && code !== 0x5f) {
      return false;
    }
  }
  return true;
}

function isKnownEvent(value) {
  return (
    value === "ping" ||
    value === "pull_request" ||
    value === "push" ||
    value === "check_run" ||
    value === "check_suite" ||
    value === "workflow_run"
  );
}

// ---- JSON syntax tree with raw number lexemes and duplicate keys ----------

function scanJson(text) {
  let index = 0;
  const length = text.length;

  function fail() {
    throw new InvalidWebhook();
  }

  function skipWhitespace() {
    while (index < length) {
      const code = text.charCodeAt(index);
      if (code === 0x20 || code === 0x09 || code === 0x0a || code === 0x0d) {
        index += 1;
      } else {
        break;
      }
    }
  }

  function expectToken(token) {
    if (text.slice(index, index + token.length) !== token) {
      fail();
    }
    index += token.length;
  }

  function parseString() {
    if (text.charCodeAt(index) !== 0x22) {
      fail();
    }
    index += 1;
    let output = "";
    while (index < length) {
      const code = text.charCodeAt(index);
      index += 1;
      if (code === 0x22) {
        return output;
      }
      if (code === 0x5c) {
        if (index >= length) {
          fail();
        }
        const escape = text.charCodeAt(index);
        index += 1;
        switch (escape) {
          case 0x22:
            output += '"';
            break;
          case 0x5c:
            output += "\\";
            break;
          case 0x2f:
            output += "/";
            break;
          case 0x62:
            output += "\b";
            break;
          case 0x66:
            output += "\f";
            break;
          case 0x6e:
            output += "\n";
            break;
          case 0x72:
            output += "\r";
            break;
          case 0x74:
            output += "\t";
            break;
          case 0x75: {
            const high = parseHex4();
            if (high >= 0xd800 && high <= 0xdbff) {
              if (
                text.charCodeAt(index) !== 0x5c ||
                text.charCodeAt(index + 1) !== 0x75
              ) {
                fail();
              }
              index += 2;
              const low = parseHex4();
              if (low < 0xdc00 || low > 0xdfff) {
                fail();
              }
              output += String.fromCodePoint(
                0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00),
              );
            } else if (high >= 0xdc00 && high <= 0xdfff) {
              fail();
            } else {
              output += String.fromCharCode(high);
            }
            break;
          }
          default:
            fail();
        }
        continue;
      }
      if (code < 0x20) {
        fail();
      }
      output += text.charAt(index - 1);
    }
    fail();
  }

  function parseHex4() {
    if (index + 4 > length) {
      fail();
    }
    const hex = text.slice(index, index + 4);
    if (!/^[0-9a-fA-F]{4}$/.test(hex)) {
      fail();
    }
    index += 4;
    return Number.parseInt(hex, 16);
  }

  function parseNumber() {
    const start = index;
    if (text.charCodeAt(index) === 0x2d) {
      index += 1;
    }
    if (text.charCodeAt(index) === 0x30) {
      index += 1;
    } else {
      const first = text.charCodeAt(index);
      if (first < 0x31 || first > 0x39) {
        fail();
      }
      index += 1;
      while (index < length) {
        const code = text.charCodeAt(index);
        if (code >= 0x30 && code <= 0x39) {
          index += 1;
        } else {
          break;
        }
      }
    }
    if (text.charCodeAt(index) === 0x2e) {
      index += 1;
      const digits = index;
      while (index < length) {
        const code = text.charCodeAt(index);
        if (code >= 0x30 && code <= 0x39) {
          index += 1;
        } else {
          break;
        }
      }
      if (index === digits) {
        fail();
      }
    }
    const exponent = text.charCodeAt(index);
    if (exponent === 0x65 || exponent === 0x45) {
      index += 1;
      const sign = text.charCodeAt(index);
      if (sign === 0x2b || sign === 0x2d) {
        index += 1;
      }
      const digits = index;
      while (index < length) {
        const code = text.charCodeAt(index);
        if (code >= 0x30 && code <= 0x39) {
          index += 1;
        } else {
          break;
        }
      }
      if (index === digits) {
        fail();
      }
    }
    return { type: "number", raw: text.slice(start, index) };
  }

  function parseArray(depth) {
    index += 1;
    skipWhitespace();
    const items = [];
    if (text.charCodeAt(index) === 0x5d) {
      index += 1;
      return { type: "array", items };
    }
    for (;;) {
      items.push(parseValue(depth + 1));
      skipWhitespace();
      const code = text.charCodeAt(index);
      index += 1;
      if (code === 0x5d) {
        return { type: "array", items };
      }
      if (code !== 0x2c) {
        fail();
      }
    }
  }

  function parseObject(depth) {
    index += 1;
    skipWhitespace();
    const entries = [];
    if (text.charCodeAt(index) === 0x7d) {
      index += 1;
      return { type: "object", entries };
    }
    for (;;) {
      skipWhitespace();
      if (text.charCodeAt(index) !== 0x22) {
        fail();
      }
      const key = parseString();
      skipWhitespace();
      if (text.charCodeAt(index) !== 0x3a) {
        fail();
      }
      index += 1;
      entries.push([key, parseValue(depth + 1)]);
      skipWhitespace();
      const code = text.charCodeAt(index);
      index += 1;
      if (code === 0x7d) {
        return { type: "object", entries };
      }
      if (code !== 0x2c) {
        fail();
      }
    }
  }

  function parseValue(depth) {
    // serde_json's default recursion limit is 128. Keeping the raw scan
    // shallower than that both mirrors its 400 for pathological nesting and
    // bounds this recursive scanner's own stack.
    if (depth > 128) {
      fail();
    }
    skipWhitespace();
    const code = text.charCodeAt(index);
    switch (code) {
      case 0x7b:
        return parseObject(depth);
      case 0x5b:
        return parseArray(depth);
      case 0x22:
        return { type: "string", value: parseString() };
      case 0x74:
        expectToken("true");
        return { type: "boolean", value: true };
      case 0x66:
        expectToken("false");
        return { type: "boolean", value: false };
      case 0x6e:
        expectToken("null");
        return { type: "null" };
      default:
        if (code === 0x2d || (code >= 0x30 && code <= 0x39)) {
          return parseNumber();
        }
        fail();
    }
  }

  const root = parseValue(0);
  skipWhitespace();
  if (index !== length) {
    fail();
  }
  return root;
}

// ---- schema checks mirroring the serde models ----------------------------

function objectFields(node, modeled, required) {
  if (node === undefined || node === null || node.type === "null") {
    if (required) {
      throw new InvalidWebhook();
    }
    return null;
  }
  if (node.type !== "object") {
    throw new InvalidWebhook();
  }
  const fields = new Map();
  for (const [key, value] of node.entries) {
    if (modeled.has(key)) {
      if (fields.has(key)) {
        throw new InvalidWebhook();
      }
      fields.set(key, value);
    }
  }
  return fields;
}

function requiredNode(fields, key) {
  const node = fields.get(key);
  if (node === undefined || node.type === "null") {
    throw new InvalidWebhook();
  }
  return node;
}

function optionalNode(fields, key) {
  const node = fields.get(key);
  if (node === undefined || node.type === "null") {
    return undefined;
  }
  return node;
}

function requireString(fields, key) {
  const node = fields.get(key);
  if (node === undefined || node.type !== "string") {
    throw new InvalidWebhook();
  }
  return node.value;
}

function optionalString(fields, key) {
  const node = optionalNode(fields, key);
  if (node === undefined) {
    return undefined;
  }
  if (node.type !== "string") {
    throw new InvalidWebhook();
  }
  return node.value;
}

function defaultBool(fields, key) {
  const node = fields.get(key);
  if (node === undefined) {
    return false;
  }
  if (node.type !== "boolean") {
    throw new InvalidWebhook();
  }
  return node.value;
}

function requireU64(fields, key) {
  const node = fields.get(key);
  if (node === undefined || node.type !== "number") {
    throw new InvalidWebhook();
  }
  return checkedU64(node);
}

function optionalU64(fields, key) {
  const node = optionalNode(fields, key);
  if (node === undefined) {
    return undefined;
  }
  if (node.type !== "number") {
    throw new InvalidWebhook();
  }
  return checkedU64(node);
}

function checkedU64(node) {
  // Rust accepts the whole u64 range. The JS entry deliberately refuses any
  // integer it cannot represent exactly: `Number.isSafeInteger` is required
  // before a value can reach routing or the hint wire.
  if (!/^(0|[1-9][0-9]*)$/.test(node.raw) || node.raw.length > 16) {
    throw new InvalidWebhook();
  }
  const value = Number(node.raw);
  if (!Number.isSafeInteger(value) || value < 0 || value > MAX_SAFE_U64) {
    throw new InvalidWebhook();
  }
  return value;
}

function positiveU64(fields, key) {
  const value = requireU64(fields, key);
  if (value === 0) {
    throw new InvalidWebhook();
  }
  return value;
}

function optionalObjectArray(fields, key, modeled) {
  const node = fields.get(key);
  if (node === undefined) {
    return [];
  }
  if (node.type !== "array") {
    throw new InvalidWebhook();
  }
  return node.items.map((item) => objectFields(item, modeled, true));
}

function parseRepository(node) {
  const fields = objectFields(node, REPOSITORY_KEYS, false);
  if (fields === null) {
    return null;
  }
  const id = positiveU64(fields, "id");
  const fullName = requireString(fields, "full_name");
  validateRepoFullName(fullName);
  const separator = fullName.indexOf("/");
  const fullOwner = fullName.slice(0, separator);
  const fullNamePart = fullName.slice(separator + 1);

  let owner = fullOwner;
  const ownerNode = optionalNode(fields, "owner");
  if (ownerNode !== undefined) {
    const ownerFields = objectFields(ownerNode, OWNER_KEYS, true);
    const login = requireString(ownerFields, "login");
    if (!asciiEqualIgnoreCase(login, fullOwner)) {
      throw new InvalidWebhook();
    }
    owner = login;
  }

  let name = fullNamePart;
  const nameValue = optionalString(fields, "name");
  if (nameValue !== undefined) {
    if (!asciiEqualIgnoreCase(nameValue, fullNamePart)) {
      throw new InvalidWebhook();
    }
    name = nameValue;
  }

  const defaultBranch = optionalString(fields, "default_branch");
  if (defaultBranch !== undefined) {
    validateRefPath(defaultBranch);
  }
  defaultBool(fields, "private");

  return { id, owner, name };
}

function parseInstallation(node) {
  const fields = objectFields(node, INSTALLATION_KEYS, false);
  if (fields === null) {
    return null;
  }
  return positiveU64(fields, "id");
}

function parseSender(node) {
  const fields = objectFields(node, SENDER_KEYS, false);
  if (fields === null) {
    return null;
  }
  const login = requireString(fields, "login");
  if (rustTrim(login).length === 0 || utf8Length(login) > 100) {
    throw new InvalidWebhook();
  }
  return login;
}

function parseRequiredRepository(node) {
  const repository = parseRepository(node);
  if (repository === null) {
    throw new InvalidWebhook();
  }
  return repository;
}

function parseRequiredInstallation(node) {
  const installation = parseInstallation(node);
  if (installation === null) {
    throw new InvalidWebhook();
  }
  return installation;
}

function requireAction(fields) {
  const action = optionalString(fields, "action");
  if (action === undefined) {
    throw new InvalidWebhook();
  }
  validateAction(action);
  return action;
}

function parseRepoBriefId(node) {
  const fields = objectFields(node, REPO_BRIEF_KEYS, false);
  if (fields === null) {
    return undefined;
  }
  return positiveU64(fields, "id");
}

function parseApp(node) {
  const fields = objectFields(node, APP_KEYS, false);
  if (fields === null) {
    return null;
  }
  const id = positiveU64(fields, "id");
  optionalString(fields, "slug");
  return { id };
}

function parsePrNumberList(fields) {
  const numbers = [];
  for (const pull of optionalObjectArray(fields, "pull_requests", PR_NUMBER_KEYS)) {
    const number = positiveU64(pull, "number");
    numbers.push(number);
  }
  return numbers;
}

function parsePullRequest(delivery, root) {
  const top = objectFields(root, TOP_PULL_REQUEST_KEYS, true);
  const action = requireAction(top);
  const repository = parseRequiredRepository(optionalNode(top, "repository"));
  const installationId = parseRequiredInstallation(
    optionalNode(top, "installation"),
  );
  const senderLogin = parseSender(optionalNode(top, "sender"));

  const pull = objectFields(requiredNode(top, "pull_request"), PR_KEYS, true);
  const number = positiveU64(pull, "number");
  const state = requireString(pull, "state");
  if (rustTrim(state).length === 0) {
    throw new InvalidWebhook();
  }
  const draft = defaultBool(pull, "draft");
  const merged = defaultBool(pull, "merged");

  const head = parsePrRef(requiredNode(pull, "head"));
  const base = parsePrRef(requiredNode(pull, "base"));

  const labels = [];
  for (const label of optionalObjectArray(pull, "labels", LABEL_KEYS)) {
    const name = requireString(label, "name");
    if (rustTrim(name).length !== 0) {
      labels.push(name);
    }
  }
  const userNode = optionalNode(pull, "user");
  if (userNode !== undefined) {
    const user = objectFields(userNode, USER_KEYS, true);
    requireString(user, "login");
  }
  optionalString(pull, "updated_at");
  optionalString(pull, "merged_at");

  const attributedSender =
    action === "labeled" || action === "unlabeled" ? senderLogin : null;

  const hint = {
    delivery_id: delivery,
    event: "pull_request",
    action,
    repository_id: repository.id,
    repository_owner: repository.owner,
    repository_name: repository.name,
    installation_id: installationId,
    data: {
      kind: "pull_request",
      number,
      state,
      draft,
      merged,
      head_sha: head.sha,
      head_ref: head.ref,
      base_sha: base.sha,
      base_ref: base.ref,
      ...(head.repoId !== undefined ? { head_repo_id: head.repoId } : {}),
      ...(base.repoId !== undefined ? { base_repo_id: base.repoId } : {}),
      ...(labels.length > 0 ? { labels } : {}),
      ...(attributedSender !== null ? { sender_login: attributedSender } : {}),
    },
  };

  if (action === "labeled" || action === "unlabeled") {
    const changedLabel = verifiedLabelName(root);
    // `with_verified_label` is best effort: a missing, null, duplicated, or
    // wrong-shaped top-level label keeps the ordinary PullRequest hint. It
    // tests emptiness with Rust `str::trim` but stores the exact field.
    if (changedLabel !== undefined && rustTrim(changedLabel).length !== 0) {
      hint.data = {
        kind: "pull_request_label",
        number,
        head_sha: head.sha,
        changed_label: changedLabel,
        ...(attributedSender !== null
          ? { sender_login: attributedSender }
          : {}),
      };
    }
  }
  return hint;
}

/**
 * Best-effort top-level `label.name` extraction matching the private
 * `{ label: { name: String } }` struct in `with_verified_label`: duplicate
 * fields or a wrong type make serde fail and leave the hint unchanged.
 * Serde's derived struct also accepts the one-field sequence form
 * (`"label": ["queue"]`), but only with exactly one string element; an empty,
 * extra, or non-string element fails. Unknown fields and duplicate unknown
 * keys are ignored.
 */
function verifiedLabelName(root) {
  const labelEntries = root.entries.filter(([key]) => key === "label");
  if (labelEntries.length !== 1) {
    return undefined;
  }
  const label = labelEntries[0][1];
  if (label.type === "array") {
    if (label.items.length !== 1 || label.items[0].type !== "string") {
      return undefined;
    }
    return label.items[0].value;
  }
  if (label.type !== "object") {
    return undefined;
  }
  const nameEntries = label.entries.filter(([key]) => key === "name");
  if (nameEntries.length !== 1 || nameEntries[0][1].type !== "string") {
    return undefined;
  }
  return nameEntries[0][1].value;
}

function parsePrRef(node) {
  const fields = objectFields(node, PR_REF_KEYS, true);
  const sha = requireString(fields, "sha");
  validateGitSha(sha);
  const ref = requireString(fields, "ref");
  validateRefPath(ref);
  const repoId = parseRepoBriefId(optionalNode(fields, "repo"));
  return { sha, ref, repoId };
}

function parsePush(delivery, root) {
  const top = objectFields(root, TOP_PUSH_KEYS, true);
  const repository = parseRequiredRepository(optionalNode(top, "repository"));
  const installationId = parseRequiredInstallation(
    optionalNode(top, "installation"),
  );
  parseSender(optionalNode(top, "sender"));

  const refName = requireString(top, "ref");
  validateFullRef(refName);
  const before = requireString(top, "before");
  validateGitSha(before);
  const after = requireString(top, "after");
  validateGitSha(after);
  const created = defaultBool(top, "created");
  const deleted = defaultBool(top, "deleted");
  const forced = defaultBool(top, "forced");

  let headCommitId;
  const headCommitNode = optionalNode(top, "head_commit");
  if (headCommitNode !== undefined) {
    const headCommit = objectFields(headCommitNode, HEAD_COMMIT_KEYS, true);
    headCommitId = requireString(headCommit, "id");
    validateGitSha(headCommitId);
  }

  return {
    delivery_id: delivery,
    event: "push",
    repository_id: repository.id,
    repository_owner: repository.owner,
    repository_name: repository.name,
    installation_id: installationId,
    data: {
      kind: "push",
      ref_name: refName,
      before,
      after,
      created,
      deleted,
      forced,
      ...(headCommitId !== undefined ? { head_commit_id: headCommitId } : {}),
    },
  };
}

function parseCheckRun(delivery, root) {
  const top = objectFields(root, TOP_CHECK_RUN_KEYS, true);
  const action = requireAction(top);
  const repository = parseRequiredRepository(optionalNode(top, "repository"));
  const installationId = parseRequiredInstallation(
    optionalNode(top, "installation"),
  );
  parseSender(optionalNode(top, "sender"));

  const check = objectFields(requiredNode(top, "check_run"), CHECK_RUN_KEYS, true);
  const id = positiveU64(check, "id");
  const name = requireString(check, "name");
  if (rustTrim(name).length === 0) {
    throw new InvalidWebhook();
  }
  const headSha = requireString(check, "head_sha");
  validateGitSha(headSha);
  const status = checkStatus(requireString(check, "status"));

  let conclusion;
  const conclusionValue = optionalString(check, "conclusion");
  if (conclusionValue !== undefined) {
    conclusion = checkConclusion(conclusionValue);
  }
  const externalId = optionalString(check, "external_id");
  const app = parseApp(optionalNode(check, "app"));
  const checkSuiteId = parseRepoBriefId(optionalNode(check, "check_suite"));
  optionalString(check, "started_at");
  optionalString(check, "completed_at");
  optionalString(check, "details_url");
  const pullRequestNumbers = parsePrNumberList(check);

  return {
    delivery_id: delivery,
    event: "check_run",
    action,
    repository_id: repository.id,
    repository_owner: repository.owner,
    repository_name: repository.name,
    installation_id: installationId,
    data: {
      kind: "check_run",
      id,
      name,
      head_sha: headSha,
      status,
      ...(conclusion !== undefined ? { conclusion } : {}),
      ...(externalId !== undefined ? { external_id: externalId } : {}),
      ...(app !== null ? { app_id: app.id } : {}),
      ...(checkSuiteId !== undefined ? { check_suite_id: checkSuiteId } : {}),
      ...(pullRequestNumbers.length > 0
        ? { pull_request_numbers: pullRequestNumbers }
        : {}),
    },
  };
}

function parseCheckSuite(delivery, root) {
  const top = objectFields(root, TOP_CHECK_SUITE_KEYS, true);
  const action = requireAction(top);
  const repository = parseRequiredRepository(optionalNode(top, "repository"));
  const installationId = parseRequiredInstallation(
    optionalNode(top, "installation"),
  );
  parseSender(optionalNode(top, "sender"));

  const suite = objectFields(
    requiredNode(top, "check_suite"),
    CHECK_SUITE_KEYS,
    true,
  );
  const id = positiveU64(suite, "id");
  const headSha = requireString(suite, "head_sha");
  validateGitSha(headSha);
  const headBranch = optionalString(suite, "head_branch");
  if (headBranch !== undefined) {
    validateRefPath(headBranch);
  }
  const status = checkStatus(requireString(suite, "status"));

  let conclusion;
  const conclusionValue = optionalString(suite, "conclusion");
  if (conclusionValue !== undefined) {
    conclusion = checkConclusion(conclusionValue);
  }
  const app = parseApp(optionalNode(suite, "app"));
  const pullRequestNumbers = parsePrNumberList(suite);

  return {
    delivery_id: delivery,
    event: "check_suite",
    action,
    repository_id: repository.id,
    repository_owner: repository.owner,
    repository_name: repository.name,
    installation_id: installationId,
    data: {
      kind: "check_suite",
      id,
      head_sha: headSha,
      ...(headBranch !== undefined ? { head_branch: headBranch } : {}),
      status,
      ...(conclusion !== undefined ? { conclusion } : {}),
      ...(app !== null ? { app_id: app.id } : {}),
      ...(pullRequestNumbers.length > 0
        ? { pull_request_numbers: pullRequestNumbers }
        : {}),
    },
  };
}

function parseWorkflowRun(delivery, root) {
  const top = objectFields(root, TOP_WORKFLOW_RUN_KEYS, true);
  const action = requireAction(top);
  const repository = parseRequiredRepository(optionalNode(top, "repository"));
  const installationId = parseRequiredInstallation(
    optionalNode(top, "installation"),
  );
  parseSender(optionalNode(top, "sender"));

  const run = objectFields(
    requiredNode(top, "workflow_run"),
    WORKFLOW_RUN_KEYS,
    true,
  );
  const id = positiveU64(run, "id");
  const name = requireString(run, "name");
  if (rustTrim(name).length === 0) {
    throw new InvalidWebhook();
  }
  const headSha = requireString(run, "head_sha");
  validateGitSha(headSha);
  const headBranch = optionalString(run, "head_branch");
  if (headBranch !== undefined) {
    validateRefPath(headBranch);
  }
  const event = requireString(run, "event");
  if (rustTrim(event).length === 0) {
    throw new InvalidWebhook();
  }
  let status;
  const statusValue = optionalString(run, "status");
  if (statusValue !== undefined) {
    status = checkStatus(statusValue);
  }
  let conclusion;
  const conclusionValue = optionalString(run, "conclusion");
  if (conclusionValue !== undefined) {
    conclusion = checkConclusion(conclusionValue);
  }
  const workflowId = positiveU64(run, "workflow_id");
  const runAttempt = optionalU64(run, "run_attempt");
  const runNumber = optionalU64(run, "run_number");
  optionalString(run, "path");

  return {
    delivery_id: delivery,
    event: "workflow_run",
    action,
    repository_id: repository.id,
    repository_owner: repository.owner,
    repository_name: repository.name,
    installation_id: installationId,
    data: {
      kind: "workflow_run",
      id,
      name,
      head_sha: headSha,
      ...(headBranch !== undefined ? { head_branch: headBranch } : {}),
      event,
      ...(status !== undefined ? { status } : {}),
      ...(conclusion !== undefined ? { conclusion } : {}),
      workflow_id: workflowId,
      ...(runAttempt !== undefined ? { run_attempt: runAttempt } : {}),
      ...(runNumber !== undefined ? { run_number: runNumber } : {}),
    },
  };
}

function parsePing(root) {
  const fields = objectFields(root, TOP_PING_KEYS, true);
  optionalString(fields, "zen");
  optionalU64(fields, "hook_id");
  parseRepository(optionalNode(fields, "repository"));
  parseInstallation(optionalNode(fields, "installation"));
  parseSender(optionalNode(fields, "sender"));
}

function checkStatus(value) {
  return CHECK_STATUSES.has(value) ? value : "unknown";
}

function checkConclusion(value) {
  return CHECK_CONCLUSIONS.has(value) ? value : "unknown";
}

// ---- small validators shared with the Rust webhook parser ----------------

function validateAction(value) {
  const length = utf8Length(value);
  if (length < 1 || length > 64) {
    throw new InvalidWebhook();
  }
  for (let index = 0; index < value.length; index += 1) {
    const code = value.charCodeAt(index);
    const lower = code >= 0x61 && code <= 0x7a;
    const digit = code >= 0x30 && code <= 0x39;
    if (!lower && !digit && code !== 0x5f) {
      throw new InvalidWebhook();
    }
  }
}

function validateGitSha(value) {
  if (
    (value.length !== 40 && value.length !== 64) ||
    !/^[0-9a-fA-F]+$/.test(value)
  ) {
    throw new InvalidWebhook();
  }
}

function validateRepoFullName(value) {
  const separator = value.indexOf("/");
  if (separator < 0 || value.indexOf("/", separator + 1) >= 0) {
    throw new InvalidWebhook();
  }
  validateRepoComponent(value.slice(0, separator));
  validateRepoComponent(value.slice(separator + 1));
}

function validateRepoComponent(value) {
  const length = utf8Length(value);
  if (length < 1 || length > 100) {
    throw new InvalidWebhook();
  }
  if (value === "." || value === "..") {
    throw new InvalidWebhook();
  }
  for (const character of value) {
    if (
      /[\p{Cc}\p{White_Space}]/u.test(character) ||
      character === "/"
    ) {
      throw new InvalidWebhook();
    }
  }
}

function validateRefPath(value) {
  const length = utf8Length(value);
  if (length < 1 || length > 255) {
    throw new InvalidWebhook();
  }
  if (value.startsWith("/") || value.endsWith("/") || value.includes("//")) {
    throw new InvalidWebhook();
  }
  if (value.includes("..") || value.includes("@{") || value === "@") {
    throw new InvalidWebhook();
  }
  for (const character of value) {
    if (/[\p{Cc}\p{White_Space}]/u.test(character)) {
      throw new InvalidWebhook();
    }
    if ("~^:?*[\\".includes(character)) {
      throw new InvalidWebhook();
    }
  }
  for (const component of value.split("/")) {
    if (
      component.length === 0 ||
      component.startsWith(".") ||
      component.endsWith(".") ||
      component.endsWith(".lock")
    ) {
      throw new InvalidWebhook();
    }
  }
}

function validateFullRef(value) {
  if (!value.startsWith("refs/")) {
    throw new InvalidWebhook();
  }
  const rest = value.slice("refs/".length);
  if (!rest.includes("/")) {
    throw new InvalidWebhook();
  }
  validateRefPath(rest);
}

// ---- byte/string helpers -------------------------------------------------

function utf8Length(value) {
  if (/^[\x00-\x7f]*$/.test(value)) {
    return value.length;
  }
  return encoder.encode(value).length;
}

// Rust `str::trim` removes `char::is_whitespace` characters, which is exactly
// the Unicode `White_Space` property. All 25 members are BMP, so comparing
// UTF-16 code units is exact. Scan both edges linearly: a Unicode regex like
// `/^[\p{White_Space}]+|[\p{White_Space}]+$/gu` backtracks quadratically on an
// attacker-controlled header with a long internal whitespace run.
const RUST_WHITESPACE_CODE_UNITS = new Set([
  0x0009, 0x000a, 0x000b, 0x000c, 0x000d, 0x0020, 0x0085, 0x00a0, 0x1680,
  0x2000, 0x2001, 0x2002, 0x2003, 0x2004, 0x2005, 0x2006, 0x2007, 0x2008,
  0x2009, 0x200a, 0x2028, 0x2029, 0x202f, 0x205f, 0x3000,
]);

function rustTrim(value) {
  let start = 0;
  let end = value.length;
  while (
    start < end &&
    RUST_WHITESPACE_CODE_UNITS.has(value.charCodeAt(start))
  ) {
    start += 1;
  }
  while (
    end > start &&
    RUST_WHITESPACE_CODE_UNITS.has(value.charCodeAt(end - 1))
  ) {
    end -= 1;
  }
  return value.slice(start, end);
}

function asciiEqualIgnoreCase(left, right) {
  if (left.length !== right.length) {
    return false;
  }
  for (let index = 0; index < left.length; index += 1) {
    let a = left.charCodeAt(index);
    let b = right.charCodeAt(index);
    if (a >= 0x41 && a <= 0x5a) {
      a += 0x20;
    }
    if (b >= 0x41 && b <= 0x5a) {
      b += 0x20;
    }
    if (a !== b) {
      return false;
    }
  }
  return true;
}

function hexLower(bytes) {
  let output = "";
  for (const byte of new Uint8Array(bytes)) {
    output += byte.toString(16).padStart(2, "0");
  }
  return output;
}

function hexToBytes(hex) {
  const bytes = new Uint8Array(hex.length / 2);
  for (let index = 0; index < bytes.length; index += 1) {
    bytes[index] = Number.parseInt(hex.slice(index * 2, index * 2 + 2), 16);
  }
  return bytes;
}
