// SPDX-License-Identifier: AGPL-3.0-only
//
// Zero-npm tests for the JavaScript ingress entry. They read the same vector
// file and GitHub fixtures as the Rust portable test in
// `runtimes/cloudflare/tests/ingress_vectors.rs`.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import test from "node:test";

import {
  handleRequest,
  ownerAllowed,
  parseWebhook,
  readBounded,
  signInternalRequest,
  signalFromHint,
  verifyWebhookSignature,
} from "../src/index.mjs";

const root = new URL("../../../", import.meta.url);
const vectors = JSON.parse(
  readFileSync(
    new URL("../test/vectors/webhook.json", import.meta.url),
    "utf8",
  ),
);

function bodyFor(testCase) {
  if (testCase.body_hex !== undefined) {
    return Uint8Array.from(Buffer.from(testCase.body_hex, "hex"));
  }
  if (testCase.body_fill !== undefined) {
    return new Uint8Array(testCase.body_fill).fill(0x78);
  }
  let text;
  if (testCase.fixture !== undefined) {
    text = readFileSync(
      new URL(
        `crates/github/tests/fixtures/${testCase.fixture}`,
        root,
      ),
      "utf8",
    );
  } else if (testCase.template !== undefined) {
    text = vectors.templates[testCase.template];
  } else {
    text = testCase.body;
  }
  for (const [from, to] of testCase.replace ?? []) {
    const index = text.indexOf(from);
    assert.notEqual(index, -1, `${testCase.name}: replacement source missing`);
    text = text.slice(0, index) + to + text.slice(index + from.length);
  }
  return new TextEncoder().encode(text);
}

function secretFor(testCase) {
  return testCase.secret ?? vectors.secret;
}

async function signatureFor(testCase, secret, body) {
  switch (testCase.signature) {
    case "valid":
      return signature256(secret, body);
    case "uppercase":
      return (await signature256(secret, body)).toUpperCase();
    case "bad":
      return signature256(`${secret}-wrong`, body);
    case "malformed":
      return "sha256=00";
    case "missing":
      return null;
    case "present_empty":
      return "";
    default:
      throw new Error(`${testCase.name}: unknown signature mode`);
  }
}

async function signature256(secret, body) {
  const key = await crypto.subtle.importKey(
    "raw",
    new TextEncoder().encode(secret),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const bytes = new Uint8Array(
    await crypto.subtle.sign("HMAC", key, body),
  );
  let hex = "";
  for (const byte of bytes) {
    hex += byte.toString(16).padStart(2, "0");
  }
  return `sha256=${hex}`;
}

const INTERNAL_KEY_LABEL_BYTES = new TextEncoder().encode(
  "mergespan/internal/key/v1\0",
);

function beginsWith(bytes, prefix) {
  if (bytes.length < prefix.length) {
    return false;
  }
  for (let index = 0; index < prefix.length; index += 1) {
    if (bytes[index] !== prefix[index]) {
      return false;
    }
  }
  return true;
}

function internalDerivations(probe) {
  return probe.digests.filter(({ bytes }) =>
    beginsWith(bytes, INTERNAL_KEY_LABEL_BYTES),
  ).length;
}

function signingImports(probe) {
  return probe.importKeys.filter(({ usages }) => usages.includes("sign")).length;
}

async function withSubtleProbe(run) {
  const subtle = crypto.subtle;
  const realImportKey = subtle.importKey;
  const realDigest = subtle.digest;
  const probe = { importKeys: [], digests: [] };
  subtle.importKey = function (
    format,
    keyData,
    algorithm,
    extractable,
    usages,
  ) {
    probe.importKeys.push({
      algorithm: algorithm?.name,
      hash: algorithm?.hash,
      extractable,
      usages: [...usages],
    });
    return realImportKey.call(
      subtle,
      format,
      keyData,
      algorithm,
      extractable,
      usages,
    );
  };
  subtle.digest = function (algorithm, data) {
    probe.digests.push({ algorithm, bytes: new Uint8Array(data) });
    return realDigest.call(subtle, algorithm, data);
  };
  try {
    return await run(probe);
  } finally {
    subtle.importKey = realImportKey;
    subtle.digest = realDigest;
  }
}

class FakeRepository {
  constructor(failure) {
    this.failure = failure;
    this.calls = [];
  }

  idFromName(name) {
    return { name };
  }

  get(id) {
    return {
      fetch: async (url, init) => {
        this.calls.push({ id, url, init });
        if (this.failure?.throw) {
          throw new Error("simulated Durable Object failure");
        }
        return new Response(null, { status: this.failure?.status ?? 204 });
      },
    };
  }
}

function expectedFor(testCase) {
  return { ...testCase.expected, ...(testCase.js ?? {}) };
}

function makeRequest(testCase, body) {
  const headers = {};
  if (testCase.event !== undefined && testCase.event !== null) {
    headers["x-github-event"] = testCase.event;
  }
  if (testCase.delivery !== undefined && testCase.delivery !== null) {
    headers["x-github-delivery"] = testCase.delivery;
  }
  if (testCase.signature !== "missing") {
    headers["x-hub-signature-256"] = testCase.signatureHeader;
  }
  if (testCase.content_length !== undefined) {
    headers["content-length"] = testCase.content_length;
  }
  return new Request("https://ingress.test/webhook?ignored=1", {
    method: "POST",
    headers,
    body,
  });
}

async function runCase(testCase) {
  const body = bodyFor(testCase);
  const secret = secretFor(testCase);
  const signature = await signatureFor(testCase, secret, body);
  testCase.signatureHeader = signature ?? "";
  const repository = new FakeRepository(testCase.do);
  const env = { GITHUB_WEBHOOK_SECRET: secret, REPOSITORY: repository };
  const response = await handleRequest(
    makeRequest(testCase, body),
    env,
    () => vectors.timestamp_ms,
  );
  const expected = expectedFor(testCase);

  assert.equal(response.status, expected.status, `${testCase.name}: status`);
  assert.equal(await response.text(), expected.body, `${testCase.name}: body`);

  if (expected.hint_json !== null) {
    const parsed = parseWebhook(testCase.event, testCase.delivery, body);
    assert.equal(parsed.kind, "hint", `${testCase.name}: hint kind`);
    const hintJson = JSON.stringify(parsed.hint);
    assert.equal(hintJson, expected.hint_json, `${testCase.name}: hint wire`);
    assert.equal(
      signalFromHint(parsed.hint) !== null,
      expected.forward,
      `${testCase.name}: signal`,
    );
  }

  if (expected.forward) {
    assert.equal(repository.calls.length, 1, `${testCase.name}: one DO call`);
    const call = repository.calls[0];
    assert.equal(call.url, "https://internal/internal/notify");
    assert.equal(call.init.method, "POST");
    assert.equal(call.id.name, expected.object_name);
    assert.equal(call.init.body, expected.hint_json);
    assert.equal(
      call.init.headers.get("x-mergespan-internal-timestamp"),
      String(vectors.timestamp_ms),
    );
    assert.equal(
      call.init.headers.get("x-mergespan-internal-signature"),
      expected.internal_signature,
    );
    assert.equal(
      call.init.headers.get("content-type"),
      "application/json",
    );
    assert.equal(
      await signInternalRequest(
        secret,
        vectors.timestamp_ms,
        call.init.body,
      ),
      expected.internal_signature,
    );
  } else {
    assert.equal(
      repository.calls.length,
      0,
      `${testCase.name}: no DO call`,
    );
  }
}

test("installation deletion fans out once per explicit repository", async () => {
  const body = new TextEncoder().encode(
    JSON.stringify({
      action: "deleted",
      installation: { id: 456 },
      sender: { login: "alice" },
      repositories: [
        { id: 123, full_name: "acme/demo", name: "demo", owner: { login: "acme" } },
        { id: 124, full_name: "acme/other", name: "other", owner: { login: "acme" } },
      ],
    }),
  );
  const secret = vectors.secret;
  const signature = await signature256(secret, body);
  const repository = new FakeRepository();
  const env = { GITHUB_WEBHOOK_SECRET: secret, REPOSITORY: repository };
  const response = await handleRequest(
    new Request("https://ingress.test/webhook", {
      method: "POST",
      headers: {
        "x-github-event": "installation",
        "x-github-delivery": "delivery-fanout",
        "x-hub-signature-256": signature,
      },
      body,
    }),
    env,
    () => vectors.timestamp_ms,
  );
  assert.equal(response.status, 202);
  assert.equal(repository.calls.length, 2, "one frozen call per repository");
  const bodies = repository.calls.map((call) => JSON.parse(call.init.body));
  assert.deepEqual(
    bodies.map((hint) => hint.repository_id),
    [123, 124],
  );
  for (const hint of bodies) {
    assert.equal(hint.event, "installation");
    assert.equal(hint.action, "deleted");
    assert.equal(hint.installation_id, 456);
    assert.deepEqual(hint.data, { kind: "removal" });
    assert.equal(signalFromHint(hint)?.type, "removal");
  }
  assert.equal(repository.calls[0].id.name, "123");
  assert.equal(repository.calls[1].id.name, "124");
});

test("installation fanout truncates to the first 100 repositories", async () => {
  const repositories = Array.from({ length: 101 }, (_, index) => ({
    id: 1000 + index,
    full_name: `acme/repo-${index}`,
    name: `repo-${index}`,
    owner: { login: "acme" },
  }));
  const body = new TextEncoder().encode(
    JSON.stringify({
      action: "deleted",
      installation: { id: 456 },
      sender: { login: "alice" },
      repositories,
    }),
  );
  const secret = vectors.secret;
  const signature = await signature256(secret, body);
  const repository = new FakeRepository();
  const env = { GITHUB_WEBHOOK_SECRET: secret, REPOSITORY: repository };
  const response = await handleRequest(
    new Request("https://ingress.test/webhook", {
      method: "POST",
      headers: {
        "x-github-event": "installation",
        "x-github-delivery": "delivery-truncate",
        "x-hub-signature-256": signature,
      },
      body,
    }),
    env,
    () => vectors.timestamp_ms,
  );
  assert.equal(response.status, 202);
  assert.equal(repository.calls.length, 100, "bounded fan-out");
  assert.equal(JSON.parse(repository.calls.at(-1).init.body).repository_id, 1099);
});

test("shared vector contract matches the JS entry", () => {
  assert.equal(vectors.contract, "mergespan-cloudflare-ingress-webhook-v1");
  assert.equal(vectors.internal_path, "/internal/notify");
  assert.ok(Number.isSafeInteger(vectors.timestamp_ms));
});

for (const testCase of vectors.cases) {
  test(`vector: ${testCase.name}`, async () => {
    await runCase(testCase);
  });
}

test("health response keeps the Rust body and headers", async () => {
  const response = await handleRequest(
    new Request("https://ingress.test/health?probe=1"),
    {},
  );
  assert.equal(response.status, 200);
  assert.equal(await response.text(), '{"service":"mergespan","status":"ok"}');
  assert.equal(response.headers.get("content-type"), "application/json");
  assert.equal(response.headers.get("cache-control"), "no-store");
  assert.equal(response.headers.get("x-content-type-options"), "nosniff");
});

test("only GET /health and POST /webhook are public", async () => {
  for (const [method, path, status] of [
    ["POST", "/health", 404],
    ["GET", "/webhook", 404],
    ["GET", "/", 404],
    ["GET", "/internal/health", 404],
    ["POST", "/internal/notify", 404],
    ["GET", "/api/v1/me", 404],
  ]) {
    const response = await handleRequest(
      new Request(`https://ingress.test${path}`, { method }),
      {},
    );
    assert.equal(response.status, status, `${method} ${path}`);
    assert.equal(await response.text(), '{"error":"not_found"}');
    assert.equal(response.headers.get("cache-control"), "no-store");
    assert.equal(response.headers.get("x-content-type-options"), "nosniff");
  }
});

test("the SHA-256 header prefix is case-insensitive and raw bytes are signed", async () => {
  const body = new TextEncoder().encode('{"ref":"refs/heads/main"}');
  const secret = vectors.secret;
  const valid = await signature256(secret, body);
  assert.equal(await verifyWebhookSignature(secret, body, valid), true);
  assert.equal(
    await verifyWebhookSignature(secret, body, valid.toUpperCase()),
    true,
  );
  assert.equal(
    await verifyWebhookSignature(secret, body, valid.replace("sha256=", "SHA256=")),
    true,
  );

  const changed = new Uint8Array([...body, 0x0a]);
  assert.equal(await verifyWebhookSignature(secret, changed, valid), false);
  const tampered = `${valid.slice(0, -1)}${valid.endsWith("0") ? "1" : "0"}`;
  assert.equal(await verifyWebhookSignature(secret, body, tampered), false);
  assert.equal(await verifyWebhookSignature(secret, body, "sha256=zz"), false);
  assert.equal(await verifyWebhookSignature(secret, body, "sha1=abcd"), false);
  assert.equal(await verifyWebhookSignature(secret, body, ""), false);
});

test("signature header trims exactly the Rust Unicode whitespace set", async () => {
  const body = new TextEncoder().encode('{"ref":"refs/heads/main"}');
  const secret = vectors.secret;
  const valid = await signature256(secret, body);

  // Exhaustive `char::is_whitespace` (Unicode White_Space) set used by Rust
  // `str::trim`; all members are BMP.
  const whitespace = [
    0x0009, 0x000a, 0x000b, 0x000c, 0x000d, 0x0020, 0x0085, 0x00a0,
    0x1680, 0x2000, 0x2001, 0x2002, 0x2003, 0x2004, 0x2005, 0x2006,
    0x2007, 0x2008, 0x2009, 0x200a, 0x2028, 0x2029, 0x202f, 0x205f,
    0x3000,
  ].map((codePoint) => String.fromCodePoint(codePoint));
  assert.equal(whitespace.length, 25);

  for (const edge of whitespace) {
    const label = `U+${edge.codePointAt(0).toString(16).toUpperCase()}`;
    assert.equal(
      await verifyWebhookSignature(secret, body, `${edge}${valid}`),
      true,
      `${label} prefix`,
    );
    assert.equal(
      await verifyWebhookSignature(secret, body, `${valid}${edge}`),
      true,
      `${label} suffix`,
    );
    assert.equal(
      await verifyWebhookSignature(secret, body, `${edge}${valid}${edge}`),
      true,
      `${label} both edges`,
    );
  }
  const all = whitespace.join("");
  assert.equal(
    await verifyWebhookSignature(secret, body, `${all}${valid}${all}`),
    true,
  );
  assert.equal(await verifyWebhookSignature(secret, body, all), false);

  // Unicode characters that JS `trim`/`\s` or older Unicode versions may
  // treat as whitespace but Rust `char::is_whitespace` does not.
  const excluded = [
    0x001c, 0x001d, 0x001e, 0x001f, 0x00ad, 0x180e, 0x200b, 0x200c,
    0x200d, 0x2060, 0xfeff,
  ].map((codePoint) => String.fromCodePoint(codePoint));
  for (const edge of excluded) {
    const label = `U+${edge.codePointAt(0).toString(16).toUpperCase()}`;
    assert.equal(
      await verifyWebhookSignature(secret, body, `${edge}${valid}`),
      false,
      `${label} prefix is not trimmed`,
    );
    assert.equal(
      await verifyWebhookSignature(secret, body, `${valid}${edge}`),
      false,
      `${label} suffix is not trimmed`,
    );
  }
});

test("a long irrelevant signature header is rejected in bounded time", () => {
  const entry = new URL("../src/index.mjs", import.meta.url).href;
  const script = `
    import { verifyWebhookSignature } from ${JSON.stringify(entry)};
    const header = "x" + " ".repeat(512 * 1024) + "x";
    const accepted = await verifyWebhookSignature(
      "secret",
      new Uint8Array([0x78]),
      header,
    );
    if (accepted !== false) {
      throw new Error("long irrelevant signature was accepted");
    }
  `;
  // The timeout is a hard liveness bound, not a timing assertion: the linear
  // scan takes milliseconds while the previous edge regex took minutes on
  // this input.
  const child = spawnSync(
    process.execPath,
    ["--input-type=module", "-e", script],
    { encoding: "utf8", timeout: 15000 },
  );
  assert.ifError(child.error);
  assert.equal(child.signal, null, `trim timed out: ${child.stderr}`);
  assert.equal(child.status, 0, child.stderr || "trim subprocess failed");
});

test("internal signing uses the Rust key domain and canonical bytes", async () => {
  const body = '{"data":{"kind":"push"},"delivery_id":"d"}';
  const signature = await signInternalRequest(
    vectors.secret,
    vectors.timestamp_ms,
    body,
  );
  assert.match(signature, /^[0-9a-f]{64}$/);
  assert.notEqual(
    signature,
    await signInternalRequest(
      `${vectors.secret}-other`,
      vectors.timestamp_ms,
      body,
    ),
  );
  assert.notEqual(
    signature,
    await signInternalRequest(
      vectors.secret,
      vectors.timestamp_ms + 1,
      body,
    ),
  );
  assert.notEqual(
    signature,
    await signInternalRequest(vectors.secret, vectors.timestamp_ms, `${body} `),
  );
});

test("webhook key import is reused, coalesced, and replaced on secret rotation", async () => {
  const body = new TextEncoder().encode('{"ref":"refs/heads/main"}');
  const first = "synthetic-verify-secret-one";
  const second = "synthetic-verify-secret-two";
  const firstSignature = await signature256(first, body);
  const secondSignature = await signature256(second, body);

  await withSubtleProbe(async (probe) => {
    assert.equal(
      await verifyWebhookSignature(first, body, firstSignature),
      true,
    );
    assert.equal(probe.importKeys.length, 1);
    assert.deepEqual(probe.importKeys[0], {
      algorithm: "HMAC",
      hash: "SHA-256",
      extractable: false,
      usages: ["verify"],
    });

    // A warm delivery with the same secret reuses the imported key.
    assert.equal(
      await verifyWebhookSignature(first, body, firstSignature),
      true,
    );
    assert.equal(probe.importKeys.length, 1);

    // Simultaneous cold deliveries share one in-flight import.
    assert.deepEqual(
      await Promise.all([
        verifyWebhookSignature(second, body, secondSignature),
        verifyWebhookSignature(second, body, secondSignature),
        verifyWebhookSignature(second, body, secondSignature),
      ]),
      [true, true, true],
    );
    assert.equal(probe.importKeys.length, 2);

    // Only the current secret is retained, so rotating back imports again.
    assert.equal(
      await verifyWebhookSignature(first, body, firstSignature),
      true,
    );
    assert.equal(probe.importKeys.length, 3);
  });
});

test("internal key derivation is reused, coalesced, and replaced on secret rotation", async () => {
  const body = '{"data":{"kind":"push"},"delivery_id":"d"}';
  const first = "synthetic-internal-secret-one";
  const second = "synthetic-internal-secret-two";

  await withSubtleProbe(async (probe) => {
    await signInternalRequest(first, vectors.timestamp_ms, body);
    assert.equal(internalDerivations(probe), 1);
    assert.equal(signingImports(probe), 1);

    // A warm delivery with the same secret reuses the derived key.
    await signInternalRequest(first, vectors.timestamp_ms, body);
    assert.equal(internalDerivations(probe), 1);
    assert.equal(signingImports(probe), 1);

    // Simultaneous cold deliveries share one in-flight derivation.
    const concurrent = await Promise.all([
      signInternalRequest(second, vectors.timestamp_ms, body),
      signInternalRequest(second, vectors.timestamp_ms, body),
      signInternalRequest(second, vectors.timestamp_ms, body),
    ]);
    assert.equal(new Set(concurrent).size, 1);
    assert.match(concurrent[0], /^[0-9a-f]{64}$/);
    assert.equal(internalDerivations(probe), 2);
    assert.equal(signingImports(probe), 2);

    // Only the current secret is retained, so rotating back derives again.
    await signInternalRequest(first, vectors.timestamp_ms, body);
    assert.equal(internalDerivations(probe), 3);
    assert.equal(signingImports(probe), 3);
  });
});

test("transient WebCrypto key failures are evicted rather than memoized", async () => {
  const body = new TextEncoder().encode('{"ref":"refs/heads/main"}');
  const verifySecret = "synthetic-verify-retry";
  const verifySignature = await signature256(verifySecret, body);
  const signSecret = "synthetic-internal-retry";
  const signBody = '{"data":{"kind":"push"}}';

  const subtle = crypto.subtle;
  const realImportKey = subtle.importKey;
  let verifyFailures = 0;
  let signFailures = 0;
  subtle.importKey = function (
    format,
    keyData,
    algorithm,
    extractable,
    usages,
  ) {
    if (usages.includes("verify") && verifyFailures === 0) {
      verifyFailures += 1;
      return Promise.reject(new Error("transient verify import"));
    }
    if (usages.includes("sign") && signFailures === 0) {
      signFailures += 1;
      return Promise.reject(new Error("transient sign import"));
    }
    return realImportKey.call(
      subtle,
      format,
      keyData,
      algorithm,
      extractable,
      usages,
    );
  };
  try {
    assert.equal(
      await verifyWebhookSignature(verifySecret, body, verifySignature),
      false,
    );
    assert.equal(
      await verifyWebhookSignature(verifySecret, body, verifySignature),
      true,
    );

    await assert.rejects(() =>
      signInternalRequest(signSecret, vectors.timestamp_ms, signBody),
    );
    assert.match(
      await signInternalRequest(signSecret, vectors.timestamp_ms, signBody),
      /^[0-9a-f]{64}$/,
    );
  } finally {
    subtle.importKey = realImportKey;
  }
});

test("invalid and unrouted deliveries never derive the internal key", async () => {
  const secret = "synthetic-routing-secret";
  const invalidBody = new TextEncoder().encode("{}");
  const invalidSignature = await signature256(`${secret}-wrong`, invalidBody);
  const ignoredBody = new TextEncoder().encode("{}");
  const ignoredSignature = await signature256(secret, ignoredBody);
  const pingBody = new TextEncoder().encode('{"zen":"ok"}');
  const pingSignature = await signature256(secret, pingBody);

  await withSubtleProbe(async (probe) => {
    const invalid = await handleRequest(
      new Request("https://ingress.test/webhook", {
        method: "POST",
        headers: {
          "x-github-event": "push",
          "x-github-delivery": "delivery-synthetic-invalid",
          "x-hub-signature-256": invalidSignature,
        },
        body: invalidBody,
      }),
      { GITHUB_WEBHOOK_SECRET: secret, REPOSITORY: new FakeRepository() },
      () => vectors.timestamp_ms,
    );
    assert.equal(invalid.status, 401);

    const ignored = await handleRequest(
      new Request("https://ingress.test/webhook", {
        method: "POST",
        headers: {
          "x-github-event": "deployment",
          "x-github-delivery": "delivery-synthetic-ignored",
          "x-hub-signature-256": ignoredSignature,
        },
        body: ignoredBody,
      }),
      { GITHUB_WEBHOOK_SECRET: secret, REPOSITORY: new FakeRepository() },
      () => vectors.timestamp_ms,
    );
    assert.equal(ignored.status, 202);

    const ping = await handleRequest(
      new Request("https://ingress.test/webhook", {
        method: "POST",
        headers: {
          "x-github-event": "ping",
          "x-github-delivery": "delivery-synthetic-ping",
          "x-hub-signature-256": pingSignature,
        },
        body: pingBody,
      }),
      { GITHUB_WEBHOOK_SECRET: secret, REPOSITORY: new FakeRepository() },
      () => vectors.timestamp_ms,
    );
    assert.equal(ping.status, 200);
    assert.equal(await ping.text(), "pong");

    assert.equal(internalDerivations(probe), 0);
    await signInternalRequest(secret, vectors.timestamp_ms, '{"data":{}}');
    assert.equal(internalDerivations(probe), 1);
  });
});

test("body read errors become 400 without an unbounded buffer", async () => {
  const stream = new ReadableStream({
    pull(controller) {
      controller.error(new Error("transport failure"));
    },
  });
  const request = new Request("https://ingress.test/webhook", {
    method: "POST",
    body: stream,
    duplex: "half",
  });
  await assert.rejects(() => readBounded(request), {
    name: "Error",
  });
});

test("DO unavailability and a read-error stream return fixed 502/400 responses", async () => {
  const body = bodyFor(
    vectors.cases.find((item) => item.name === "pull_request_labeled_forward"),
  );
  const secret = vectors.secret;
  const signature = await signature256(secret, body);
  const headers = {
    "x-github-event": "pull_request",
    "x-github-delivery": "delivery-pr-1",
    "x-hub-signature-256": signature,
  };

  const withoutBinding = await handleRequest(
    new Request("https://ingress.test/webhook", {
      method: "POST",
      headers,
      body,
    }),
    { GITHUB_WEBHOOK_SECRET: secret },
  );
  assert.equal(withoutBinding.status, 502);
  assert.equal(await withoutBinding.text(), "queue notification failed");

  for (const [status, message] of [
    [403, "identity mismatch"],
    [503, "queue temporarily unavailable; redeliver the webhook"],
  ]) {
    const response = await handleRequest(
      new Request("https://ingress.test/webhook", { method: "POST", headers, body }),
      { GITHUB_WEBHOOK_SECRET: secret, REPOSITORY: new FakeRepository({ status }) },
    );
    assert.equal(response.status, status);
    assert.equal(await response.text(), message);
  }

  const erroringStream = new ReadableStream({
    pull(controller) {
      controller.error(new Error("transport failure"));
    },
  });
  const errorResponse = await handleRequest(
    new Request("https://ingress.test/webhook", {
      method: "POST",
      headers,
      body: erroringStream,
      duplex: "half",
    }),
    { GITHUB_WEBHOOK_SECRET: secret },
  );
  assert.equal(errorResponse.status, 400);
  assert.equal(await errorResponse.text(), "invalid request");
});

test("one JSON.parse resolves duplicate keys with the last value", () => {
  const template = vectors.templates.minimal_pull_request;
  const duplicated = template
    .replace('"action":"labeled",', '"action":"labeled","action":"opened",')
    .replace('"state":"open"', '"state":"open","st\\u0061te":"closed"');
  const parsed = parseWebhook(
    "pull_request",
    "delivery-duplicate-js",
    new TextEncoder().encode(duplicated),
  );
  assert.equal(parsed.kind, "hint");
  assert.equal(parsed.hint.action, "opened");
  assert.equal(parsed.hint.data.kind, "pull_request");
  assert.equal(parsed.hint.data.state, "closed");

  const labeled = template.replace(
    '"action":"labeled",',
    '"action":"labeled","label":{"name":"urgent"},"label":{"name":"docs"},',
  );
  const enriched = parseWebhook(
    "pull_request",
    "delivery-duplicate-label-js",
    new TextEncoder().encode(labeled),
  );
  assert.equal(enriched.kind, "hint");
  assert.equal(enriched.hint.data.kind, "pull_request_label");
  assert.equal(enriched.hint.data.changed_label, "docs");
});

test("BOM and ignored Unicode follow JSON.parse; modeled strings need UTF-16", () => {
  const json = new TextEncoder().encode('{"zen":"ok"}');
  const withBom = Uint8Array.from([0xef, 0xbb, 0xbf, ...json]);
  assert.equal(
    parseWebhook("ping", "delivery-bom-js", withBom).kind,
    "ping",
  );

  // Unknown fields are never traversed, so `JSON.parse` acceptance stands.
  const ignoredSurrogate = new TextEncoder().encode('{"extra":"\\ud800"}');
  assert.equal(
    parseWebhook("ping", "delivery-surrogate-ignored-js", ignoredSurrogate)
      .kind,
    "ping",
  );

  // A modeled Rust `String` cannot carry an unpaired surrogate.
  const modeledSurrogate = new TextEncoder().encode('{"zen":"\\ud800"}');
  assert.throws(() =>
    parseWebhook("ping", "delivery-surrogate-modeled-js", modeledSurrogate),
  );

  const invalid = Uint8Array.from([
    0x7b, 0x22, 0x7a, 0x65, 0x6e, 0x22, 0x3a, 0x22, 0xff, 0x22, 0x7d,
  ]);
  assert.throws(() => parseWebhook("ping", "delivery-invalid-js", invalid));
});

test("equivalent safe-integer spellings reach the same u64", () => {
  const template = vectors.templates.minimal_pull_request;
  for (const [spelling, expected] of [
    ["1.0", 1],
    ["1e3", 1000],
    ["1000.0", 1000],
  ]) {
    const body = new TextEncoder().encode(
      template.replace('"repository":{"id":1', `"repository":{"id":${spelling}`),
    );
    const parsed = parseWebhook("pull_request", "delivery-number-js", body);
    assert.equal(parsed.kind, "hint");
    assert.equal(parsed.hint.repository_id, expected, spelling);
  }

  for (const spelling of ["1.5", "-1", "1e400"]) {
    const body = new TextEncoder().encode(
      template.replace('"repository":{"id":1', `"repository":{"id":${spelling}`),
    );
    assert.throws(
      () => parseWebhook("pull_request", "delivery-number-bad-js", body),
      spelling,
    );
  }
});

test("deep ignored nesting is bounded by the JS runtime, not serde_json", () => {
  const body = `{"extra":${"[".repeat(200)}${"]".repeat(200)}}`;
  assert.equal(
    parseWebhook("ping", "delivery-nesting", new TextEncoder().encode(body))
      .kind,
    "ping",
  );
});

test("safe integers are required before any routing value is used", async () => {
  const template = vectors.templates.minimal_pull_request;
  const body = new TextEncoder().encode(
    template.replace('"repository":{"id":1', '"repository":{"id":9007199254740993'),
  );
  assert.throws(
    () => parseWebhook("pull_request", "delivery-unsafe", body),
  );
});

test("allowed owner vectors", () => {
  assert.ok(vectors.allowed_owners.length > 0);
  for (const { name, value, owner, allowed } of vectors.allowed_owners) {
    assert.equal(ownerAllowed(value ?? undefined, owner), allowed, name);
  }
  // A binding that is not text, such as a TOML array, serves nobody.
  assert.equal(ownerAllowed(["acme"], "acme"), false);
});

test("an unlisted owner gets no queue but its removal still passes", async () => {
  const pullRequest = vectors.templates.minimal_pull_request;
  const [owner] = JSON.parse(pullRequest).repository.full_name.split("/");
  const removal = JSON.stringify({
    action: "deleted",
    installation: { id: 456 },
    sender: { login: "alice" },
    repositories: [
      { id: 123, full_name: `${owner}/demo`, name: "demo", owner: { login: owner } },
    ],
  });
  for (const [event, text, allowedOwners, calls] of [
    ["pull_request", pullRequest, undefined, 1],
    ["pull_request", pullRequest, owner.toUpperCase(), 1],
    ["pull_request", pullRequest, "somebody-else", 0],
    ["installation", removal, "somebody-else", 1],
  ]) {
    const body = new TextEncoder().encode(text);
    const repository = new FakeRepository();
    const response = await handleRequest(
      new Request("https://ingress.test/webhook", {
        method: "POST",
        headers: {
          "x-github-event": event,
          "x-github-delivery": "delivery-owner",
          "x-hub-signature-256": await signature256(vectors.secret, body),
        },
        body,
      }),
      {
        GITHUB_WEBHOOK_SECRET: vectors.secret,
        REPOSITORY: repository,
        ALLOWED_OWNERS: allowedOwners,
      },
      () => vectors.timestamp_ms,
    );
    assert.equal(response.status, 202, `${event} ${allowedOwners}`);
    assert.equal(repository.calls.length, calls, `${event} ${allowedOwners}`);
  }
});
