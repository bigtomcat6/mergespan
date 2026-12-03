#!/usr/bin/env node
// SPDX-License-Identifier: AGPL-3.0-only
//
// Local Worker release-package checkpoint smoke.
//
// This loads the extracted release tarball (not a source rebuild) into
// Miniflare/workerd, keeps the Durable Object SQLite storage in one directory,
// and drives it through a signed synthetic webhook. It proves:
//   * the packaged Worker starts and creates the REPOSITORY / RepositoryObject
//     SQLite Durable Object for repository ID 123;
//   * a signed delivery leaves a receipt + pending checkpoint that survives a
//     full Miniflare restart with the same state directory, class and ID;
//   * replaying the exact delivery deduplicates without a second receipt;
//   * a distinct delivery after restart is still processed;
//   * a pre-merge checkpoint (the original candidate/alarm) resumes read-first
//     after restart and does not issue a second merge PUT (merge-effect
//     deduplication);
//   * a wrong squash parent/tree pauses with PostMergeMismatch instead of
//     reporting success (I1 through the real Worker path).
//
// All outbound fetch request is intercepted locally. Only a synthetic
// installation-token response and the state-double responses needed by the
// seeded candidate are recognized; every other request fails with 502. No
// real GitHub request and no real token is used.
//
// I3 (convergence after inputs stop) and I4 (specific dequeue reasons) are
// printed as BLOCKED for the Worker path: the local harness does not implement
// a full check/merge state double. They remain covered by the engine's
// full_ci suite, not by this smoke.
//
// Usage:
//   node worker-checkpoint-smoke.mjs --package-dir /path/to/extracted-package
//   MINIFLARE_MODULE=/path/to/miniflare node worker-checkpoint-smoke.mjs \
//     --package-dir /path/to/extracted-package
//   # Cross-version continuation: the previous release seeds the checkpoint and
//   # the current package reads it after a real Miniflare restart.
//   node worker-checkpoint-smoke.mjs \
//     --previous-tarball previous/mergespan-worker-0.0.9.tar.gz \
//     --tarball dist/mergespan-worker-0.1.0.tar.gz
//
// With --package-dir/--tarball the current package is loaded; the optional
// --previous-* pair is only the seeding package. Both packages must have the
// same Deployment and the same RepositoryObject class/repository ID.
//
// A missing/unsupported Miniflare, tarball or fixture is reported as BLOCKED
// and exits 2. The script never calls /health as a substitute for this
// evidence, and I3/I4 are not claimed when they cannot be exercised.

import fs from "node:fs";
import path from "node:path";
import os from "node:os";
import crypto from "node:crypto";
import { execFileSync } from "node:child_process";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);

function usage() {
  console.error(
    "usage: worker-checkpoint-smoke.mjs (--package-dir DIR | --tarball FILE) " +
      "[--previous-package-dir DIR | --previous-tarball FILE] " +
      "[--state-dir DIR] [--fixture FILE] [--keep]",
  );
}

class SmokeFailure extends Error {
  constructor(message, exitCode) {
    super(message);
    this.exitCode = exitCode;
  }
}

function fail(message) {
  throw new SmokeFailure(message, 1);
}

function blocked(message) {
  throw new SmokeFailure(message, 2);
}

function parseArgs(argv) {
  const options = {
    packageDir: process.env.WORKER_PACKAGE_DIR || "",
    tarball: process.env.WORKER_TARBALL || "",
    previousPackageDir: process.env.WORKER_PREVIOUS_PACKAGE_DIR || "",
    previousTarball: process.env.WORKER_PREVIOUS_TARBALL || "",
    stateDir: process.env.WORKER_STATE_DIR || "",
    fixture:
      process.env.WORKER_MERGE_FIXTURE ||
      path.join(__dirname, "..", "..", "runtimes", "cloudflare", "tests", "fixtures", "upgrade", "checkpoint-v1-merge.json"),
    keep: process.env.KEEP_TMP === "1",
  };
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    if (arg === "--package-dir") options.packageDir = argv[++index] || "";
    else if (arg === "--tarball") options.tarball = argv[++index] || "";
    else if (arg === "--previous-package-dir") options.previousPackageDir = argv[++index] || "";
    else if (arg === "--previous-tarball") options.previousTarball = argv[++index] || "";
    else if (arg === "--state-dir") options.stateDir = argv[++index] || "";
    else if (arg === "--fixture") options.fixture = argv[++index] || "";
    else if (arg === "--keep") options.keep = true;
    else if (arg === "-h" || arg === "--help") {
      usage();
      process.exit(0);
    } else fail(`unknown argument: ${arg}`);
  }
  return options;
}

/// Extract a `mergespan-worker-X.Y.Z.tar.gz` release tarball and return the
/// package root. The tarball has exactly one top-level directory.
function extractTarball(tarball, destination) {
  if (!fs.existsSync(tarball)) blocked(`release tarball not found: ${tarball}`);
  fs.mkdirSync(destination, { recursive: true });
  const listing = execFileSync("tar", ["-tzf", tarball], { encoding: "utf8" })
    .split("\n")
    .filter((name) => name && !name.startsWith("./"));
  const roots = new Set(listing.map((name) => name.split("/")[0]));
  if (roots.size !== 1) fail(`release tarball must have one top-level directory, found ${roots.size}`);
  execFileSync("tar", ["-xzf", tarball, "-C", destination]);
  return path.join(destination, [...roots][0]);
}

function resolveMiniflare() {
  const candidates = [];
  if (process.env.MINIFLARE_MODULE) candidates.push(process.env.MINIFLARE_MODULE);
  const requireHere = createRequire(__filename);
  try {
    candidates.push(requireHere.resolve("miniflare"));
  } catch {}
  const npmRoot = process.env.NPM_GLOBAL_ROOT;
  if (npmRoot) candidates.push(path.join(npmRoot, "miniflare"));
  const bunRoot = path.join(os.homedir(), ".bun", "install", "global", "node_modules");
  candidates.push(path.join(bunRoot, "miniflare"));
  for (const candidate of candidates) {
    try {
      const miniflare = requireHere(candidate);
      // v5 exposes convertV4MiniflareOptions; v3/v4 use the older
      // durableObjectsPersist option shape. Both are accepted; miniflareOptions
      // picks the matching branch below.
      if (typeof miniflare.Miniflare === "function") {
        return miniflare;
      }
    } catch {}
  }
  return null;
}

function packageConfig(packageDir) {
  const packageRoot = path.resolve(packageDir);
  const build = path.join(packageRoot, "build");
  for (const required of ["index.js", "index_bg.wasm", "worker/shim.mjs"]) {
    if (!fs.existsSync(path.join(build, required))) {
      blocked(`release package is missing build/${required}: ${packageRoot}`);
    }
  }
  const wrangler = fs.readFileSync(path.join(packageRoot, "wrangler.toml"), "utf8");
  const date = /^compatibility_date\s*=\s*"([^"]+)"/m.exec(wrangler)?.[1];
  if (!date) blocked("release package wrangler.toml has no compatibility_date");
  return { packageRoot, build, compatibilityDate: date };
}

function mysqlite(script, args) {
  try {
    return execFileSync("python3", ["-c", script, ...args], {
      encoding: "utf8",
      maxBuffer: 16 * 1024 * 1024,
    });
  } catch (error) {
    throw new Error(`SQLite helper failed: ${error.stderr || error.message}`);
  }
}

const FIND_DB = String.raw`
import pathlib, sqlite3, sys
root = pathlib.Path(sys.argv[1])
for candidate in sorted(root.rglob("*.sqlite")):
    try:
        connection = sqlite3.connect(f"file:{candidate}?mode=ro", uri=True, timeout=2)
        row = connection.execute(
            "SELECT name FROM sqlite_master WHERE type='table' AND name='repository_state'"
        ).fetchone()
        if row:
            print(candidate)
            sys.exit(0)
    except sqlite3.Error:
        pass
sys.exit(3)
`;

const INSPECT_DB = String.raw`
import json, sqlite3, sys
path = sys.argv[1]
connection = sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=2)
try:
    row = connection.execute(
        "SELECT generation, state_json FROM repository_state WHERE singleton = 1"
    ).fetchone()
    receipts = connection.execute("SELECT COUNT(*) FROM delivery_receipts").fetchone()[0]
    attempts = [
        {"delivery": delivery, "result": result}
        for delivery, result in connection.execute(
            "SELECT delivery_id, result FROM delivery_attempts ORDER BY id"
        )
    ]
finally:
    connection.close()
print(json.dumps({
    "generation": row[0] if row else None,
    "snapshot": json.loads(row[1]) if row else None,
    "receipts": receipts,
    "attempts": attempts,
}))
`;

const SEED_DB = String.raw`
import sqlite3, sys
path, fixture = sys.argv[1], sys.argv[2]
raw = open(fixture, encoding="utf-8").read()
connection = sqlite3.connect(path)
try:
    connection.execute(
        "UPDATE repository_state SET generation = 1, state_json = ?, updated_at_ms = 1 "
        "WHERE singleton = 1",
        (raw,),
    )
    connection.commit()
finally:
    connection.close()
`;

function findDatabase(stateDir) {
  try {
    return mysqlite(FIND_DB, [stateDir]).trim();
  } catch {
    return null;
  }
}

function inspect(stateDir) {
  const database = findDatabase(stateDir);
  if (!database) return null;
  return { database, ...JSON.parse(mysqlite(INSPECT_DB, [database])) };
}

function makeBody(delivery) {
  return JSON.stringify({
    action: "labeled",
    pull_request: {
      number: 7,
      state: "open",
      draft: false,
      merged: false,
      head: { sha: "b".repeat(40), ref: "topic", repo: { id: 123 } },
      base: { sha: "a".repeat(40), ref: "main", repo: { id: 123 } },
      labels: [{ name: "queue" }],
      user: { login: "alice" },
      updated_at: "2026-11-28T00:00:00Z",
    },
    repository: {
      id: 123,
      full_name: "acme/demo",
      name: "demo",
      owner: { login: "acme" },
      default_branch: "main",
      private: true,
    },
    installation: { id: 456 },
    sender: { login: "alice" },
    delivery_id: delivery,
  });
}

const HEAD = "b".repeat(40);
const BASE = "a".repeat(40);
const TREE = "d".repeat(40);
const MERGE = "e".repeat(40);

function pullRequest(merged) {
  return {
    number: 7,
    state: merged ? "closed" : "open",
    draft: false,
    merged,
    merge_commit_sha: merged ? MERGE : null,
    title: "Synthetic queued pull request",
    head: { sha: HEAD, ref: "topic", repo: { id: 123, full_name: "acme/demo", name: "demo", owner: { login: "acme" }, private: true } },
    base: { sha: BASE, ref: "main", repo: { id: 123, full_name: "acme/demo", name: "demo", owner: { login: "acme" }, private: true } },
    labels: [{ name: "queue" }],
    user: { login: "alice" },
    updated_at: "2026-11-28T00:00:00Z",
    merged_at: merged ? "2026-11-28T00:01:00Z" : null,
  };
}

function commit(sha, tree, parents) {
  return {
    sha,
    tree: { sha: tree },
    parents: parents.map((parent) => ({ sha: parent })),
    commit: { message: "synthetic", author: { name: "test", date: "2026-11-28T00:00:00Z" } },
  };
}

function json(status, value) {
  return new Response(JSON.stringify(value), {
    status,
    headers: { "content-type": "application/json" },
  });
}

async function main() {
  const options = parseArgs(process.argv.slice(2));
  let packageDir = options.packageDir;
  let previousDir = options.previousPackageDir;
  const extractedDirs = [];
  if (!packageDir && options.tarball) {
    const extracted = fs.mkdtempSync(path.join(os.tmpdir(), "mergespan-worker-package-"));
    extractedDirs.push(extracted);
    packageDir = extractTarball(options.tarball, extracted);
  }
  if (!previousDir && options.previousTarball) {
    const extracted = fs.mkdtempSync(path.join(os.tmpdir(), "mergespan-worker-previous-"));
    extractedDirs.push(extracted);
    previousDir = extractTarball(options.previousTarball, extracted);
  }
  if (!packageDir) {
    usage();
    blocked("--package-dir or --tarball is required");
  }
  // Cross-version restart: the previous release seeds the checkpoint, the
  // current release reads it. Same-package runs set both to the same path.
  if (!previousDir) previousDir = packageDir;
  const miniflare = resolveMiniflare();
  if (!miniflare) {
    blocked(
      "Miniflare is not installed. Install it (for example `npm install -g miniflare`) " +
        "or set MINIFLARE_MODULE to a Miniflare package directory.",
    );
  }
  const primary = packageConfig(previousDir);
  const next = packageConfig(packageDir);
  const stateDir = options.stateDir
    ? path.resolve(options.stateDir)
    : fs.mkdtempSync(path.join(os.tmpdir(), "mergespan-worker-smoke-"));
  fs.mkdirSync(stateDir, { recursive: true });
  if (!fs.existsSync(options.fixture)) {
    blocked(`Worker merge checkpoint fixture is missing: ${options.fixture}`);
  }

  const secret = crypto.randomBytes(32).toString("hex");
  const { privateKey } = crypto.generateKeyPairSync("rsa", {
    modulusLength: 2048,
    privateKeyEncoding: { type: "pkcs8", format: "pem" },
    publicKeyEncoding: { type: "spki", format: "pem" },
  });

  let outbound = [];
  let scenario = "reject-unrecognized";

  function miniflareOptions(pkg) {
    const base = {
      rootPath: pkg.build,
      modules: [
        { type: "ESModule", path: "worker/shim.mjs" },
        { type: "ESModule", path: "index.js" },
        { type: "CompiledWasm", path: "index_bg.wasm" },
      ],
      modulesRoot: pkg.build,
      compatibilityDate: pkg.compatibilityDate,
      bindings: {
        GITHUB_APP_ID: "42",
        GITHUB_WEBHOOK_SECRET: secret,
        GITHUB_APP_PRIVATE_KEY: privateKey,
      },
      durableObjects: {
        REPOSITORY: { className: "RepositoryObject", useSQLite: true },
      },
      outboundService: async (request) => {
        const url = new URL(request.url);
        const entry = { method: request.method, host: url.host, path: url.pathname, scenario };
        outbound.push(entry);
        if (url.host !== "api.github.com") {
          return new Response("unrecognized host", { status: 502 });
        }
        if (request.method === "POST" && url.pathname === "/app/installations/456/access_tokens") {
          return json(201, { token: "synthetic-installation-token", expires_at: "2099-01-01T00:00:00Z" });
        }
        if ((scenario === "merged" || scenario === "mismatch" || scenario === "wrong-parent") && request.method === "GET" && url.pathname === "/repos/acme/demo/pulls/7") {
          return json(200, pullRequest(true));
        }
        if (scenario === "merged" && request.method === "GET" && url.pathname === `/repos/acme/demo/git/commits/${MERGE}`) {
          return json(200, commit(MERGE, TREE, [BASE]));
        }
        if (scenario === "mismatch" && request.method === "GET" && url.pathname === `/repos/acme/demo/git/commits/${MERGE}`) {
          return json(200, commit(MERGE, "f".repeat(40), [BASE]));
        }
        if (scenario === "wrong-parent" && request.method === "GET" && url.pathname === `/repos/acme/demo/git/commits/${MERGE}`) {
          return json(200, commit(MERGE, TREE, ["f".repeat(40)]));
        }
        // Check-run doubles. They are local state used only so the recovery
        // path can revoke the merge gate; no approval is real.
        if (request.method === "GET" && /^\/repos\/acme\/demo\/commits\/[0-9a-f]{40}\/check-runs$/.test(url.pathname)) {
          return json(200, { total_count: 0, check_runs: [] });
        }
        if (request.method === "POST" && url.pathname === "/repos/acme/demo/check-runs") {
          const body = await request.json();
          return json(201, {
            id: 555,
            name: body.name,
            head_sha: body.head_sha,
            external_id: body.external_id,
            status: "in_progress",
            conclusion: null,
            app: { id: 42 },
          });
        }
        if (request.method === "PATCH" && url.pathname === "/repos/acme/demo/check-runs/555") {
          const body = await request.json();
          return json(200, {
            id: 555,
            name: "mergespan",
            head_sha: HEAD,
            external_id: `mergespan:7:${HEAD}`,
            status: body.status || "completed",
            conclusion: body.conclusion || null,
            app: { id: 42 },
          });
        }
        return json(404, { message: "not found" });
      },
    };
    if (typeof miniflare.convertV4MiniflareOptions === "function") {
      // Miniflare 5's compatibility adapter: one shared persistence root.
      return miniflare.convertV4MiniflareOptions({
        ...base,
        resourcePersistencePath: stateDir,
      });
    }
    // Miniflare 3/4: the same option names with the Durable Object storage
    // root; the compatibility adapter is not available.
    return { ...base, durableObjectsPersist: stateDir };
  }

  function signedRequest(delivery) {
    const body = makeBody(delivery);
    const signature =
      "sha256=" + crypto.createHmac("sha256", secret).update(body).digest("hex");
    return {
      url: "http://localhost/webhook",
      init: {
        method: "POST",
        headers: {
          "content-type": "application/json",
          "x-github-event": "pull_request",
          "x-github-delivery": delivery,
          "x-hub-signature-256": signature,
        },
        body,
      },
    };
  }

  async function start(pkg = next) {
    return new miniflare.Miniflare(miniflareOptions(pkg));
  }

  async function stop(instance) {
    await instance.dispose();
  }

  async function waitFor(check, label, timeoutMs = 8000) {
    const started = Date.now();
    while (Date.now() - started < timeoutMs) {
      if (await check()) return;
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
    fail(`timed out waiting for ${label}`);
  }

  function pausedState() {
    return inspect(stateDir)?.snapshot?.coordinator?.core?.paused || null;
  }

  const cleanup = () => {
    if (!options.keep && !process.env.WORKER_STATE_DIR) {
      fs.rmSync(stateDir, { recursive: true, force: true });
    } else {
      console.error(`kept: ${stateDir}`);
    }
    for (const dir of extractedDirs) fs.rmSync(dir, { recursive: true, force: true });
  };

  try {
    // ---------------------------------------------------------------------
    // Fresh delivery, restart and exact-delivery deduplication.
    // ---------------------------------------------------------------------
    let instance = await start(primary);
    let response = await instance.dispatchFetch(signedRequest("smoke-fresh-1").url, signedRequest("smoke-fresh-1").init);
    if (response.status !== 202) fail(`fresh delivery returned HTTP ${response.status}, expected 202`);
    await stop(instance);

    let state = inspect(stateDir);
    if (!state) fail("fresh delivery did not create the SQLite Durable Object state");
    if (state.receipts !== 1) fail(`expected one receipt after fresh delivery, got ${state.receipts}`);
    if (!state.snapshot || state.snapshot.identity.id !== 123) fail("DO state has the wrong repository identity");
    if (!(state.snapshot.pending || []).length && !state.snapshot.coordinator) {
      fail("fresh delivery did not persist pending work");
    }
    const pendingGeneration = state.generation;
    console.log("ok: release package created the RepositoryObject SQLite checkpoint for repo 123");

    instance = await start();
    response = await instance.dispatchFetch(signedRequest("smoke-fresh-1").url, signedRequest("smoke-fresh-1").init);
    if (response.status !== 202) fail(`duplicate delivery returned HTTP ${response.status}, expected 202`);
    await stop(instance);
    state = inspect(stateDir);
    if (state.receipts !== 1) fail(`duplicate delivery created a second receipt: ${state.receipts}`);
    if (state.generation !== pendingGeneration) fail("duplicate delivery advanced the checkpoint generation");
    if (!state.attempts.some((entry) => entry.result === "duplicate")) {
      fail("duplicate delivery was not recorded as a duplicate attempt");
    }
    console.log("ok: same state directory/class/repo ID survived restart and deduplicated the exact delivery");

    instance = await start();
    response = await instance.dispatchFetch(signedRequest("smoke-fresh-2").url, signedRequest("smoke-fresh-2").init);
    if (response.status !== 202) fail(`post-restart delivery returned HTTP ${response.status}, expected 202`);
    await stop(instance);
    state = inspect(stateDir);
    if (state.receipts !== 2) fail(`post-restart delivery expected two receipts, got ${state.receipts}`);
    if (state.generation === null || state.generation <= pendingGeneration) {
      fail("post-restart delivery did not advance the checkpoint");
    }
    console.log("ok: restarted Worker processed a distinct verified delivery");

    // ---------------------------------------------------------------------
    // Original candidate/alarm resume and merge-effect deduplication.
    // ---------------------------------------------------------------------
    outbound = [];
    scenario = "merged";
    mysqlite(SEED_DB, [state.database, options.fixture]);
    instance = await start();
    // Wake the persisted alarm with a fresh signed delivery. The alarm then
    // resumes the seeded candidate; the merge double reports the already
    // applied squash so recovery may only read back, never PUT again.
    response = await instance.dispatchFetch(signedRequest("smoke-resume").url, signedRequest("smoke-resume").init);
    if (response.status !== 202) fail(`resume delivery returned HTTP ${response.status}, expected 202`);
    await waitFor(
      () => outbound.some((entry) => entry.method === "GET" && entry.path === "/repos/acme/demo/pulls/7"),
      "the resumed candidate's read-back",
    );
    await stop(instance);

    const mergePuts = outbound.filter(
      (entry) => entry.method === "PUT" && entry.path === "/repos/acme/demo/pulls/7/merge",
    );
    if (mergePuts.length !== 0) {
      fail(`restart repeated the ambiguous squash PUT (${mergePuts.length} times)`);
    }
    const mergeReads = outbound.filter(
      (entry) => entry.method === "GET" && entry.path === "/repos/acme/demo/pulls/7",
    );
    if (mergeReads.length === 0) fail("resumed candidate never read the pull request back");
    console.log("ok: original candidate/alarm resumed read-first with no second merge PUT");

    state = inspect(stateDir);
    if (!state || !state.snapshot) fail("resumed checkpoint is unreadable");
    if (state.snapshot.identity.id !== 123) fail("resumed checkpoint has the wrong identity");
    console.log("ok: seeded v1 checkpoint remained readable after Worker restart");

    // Replay the same delivery after the resumed alarm. It must dedupe and
    // must not create another merge effect.
    outbound = [];
    instance = await start();
    response = await instance.dispatchFetch(signedRequest("smoke-resume").url, signedRequest("smoke-resume").init);
    if (response.status !== 202) fail(`resume replay returned HTTP ${response.status}, expected 202`);
    await stop(instance);
    if (outbound.some((entry) => entry.method === "PUT" && entry.path === "/repos/acme/demo/pulls/7/merge")) {
      fail("delivery replay repeated the merge PUT");
    }
    console.log("ok: resumed delivery replay did not repeat the merge effect");

    // ---------------------------------------------------------------------
    // I1 through the real Worker recovery path: wrong parent/tree must pause.
    // ---------------------------------------------------------------------
    // Re-seed the same candidate; the merge double now reports a merge commit
    // with the wrong tree. Recovery must pause with PostMergeMismatch, not
    // report success.
    outbound = [];
    scenario = "mismatch";
    state = inspect(stateDir);
    mysqlite(SEED_DB, [state.database, options.fixture]);
    instance = await start();
    response = await instance.dispatchFetch(signedRequest("smoke-mismatch").url, signedRequest("smoke-mismatch").init);
    if (response.status !== 202) fail(`I1 mismatch delivery returned HTTP ${response.status}, expected 202`);
    await waitFor(
      () => outbound.some((entry) => entry.method === "GET" && entry.path === `/repos/acme/demo/git/commits/${MERGE}`),
      "the mismatch read-back",
    );
    await waitFor(
      () => pausedState()?.reason === "post_merge_mismatch",
      "post_merge_mismatch after the wrong tree",
    );
    await stop(instance);
    if (outbound.some((entry) => entry.method === "PUT" && entry.path === "/repos/acme/demo/pulls/7/merge")) {
      fail("I1 mismatch path issued a merge PUT");
    }
    const pause = pausedState();
    if (pause?.actual?.tree !== "f".repeat(40) || pause?.expected?.tree !== TREE) {
      fail("I1 mismatch pause does not carry the expected/actual parent and tree");
    }
    console.log("ok: I1 wrong squash tree pauses with post_merge_mismatch in the Worker");

    outbound = [];
    scenario = "wrong-parent";
    state = inspect(stateDir);
    mysqlite(SEED_DB, [state.database, options.fixture]);
    instance = await start();
    response = await instance.dispatchFetch(signedRequest("smoke-wrong-parent").url, signedRequest("smoke-wrong-parent").init);
    if (response.status !== 202) fail(`I1 wrong-parent delivery returned HTTP ${response.status}, expected 202`);
    await waitFor(
      () => outbound.some((entry) => entry.method === "GET" && entry.path === `/repos/acme/demo/git/commits/${MERGE}`),
      "the wrong-parent read-back",
    );
    await waitFor(
      () => pausedState()?.reason === "post_merge_mismatch",
      "post_merge_mismatch after the wrong parent",
    );
    await stop(instance);
    if (outbound.some((entry) => entry.method === "PUT" && entry.path === "/repos/acme/demo/pulls/7/merge")) {
      fail("I1 wrong-parent path issued a merge PUT");
    }
    const parentPause = pausedState();
    if (parentPause?.actual?.parent !== "f".repeat(40) || parentPause?.expected?.parent !== BASE) {
      fail("I1 wrong-parent pause does not carry the expected/actual parent");
    }
    console.log("ok: I1 wrong squash parent also pauses with post_merge_mismatch in the Worker");

    console.log("I2: replaying the exact delivery added no second receipt/checkpoint (pass)");
    console.log("I3: BLOCKED for this Worker smoke; it does not drive checks to idle");
    console.log("I4: BLOCKED for this Worker smoke; it does not drive a dequeue-reason flow");
    console.log("worker checkpoint smoke passed");
  } finally {
    cleanup();
  }
}

main().catch((error) => {
  if (error instanceof SmokeFailure) {
    console.error(`${error.exitCode === 2 ? "BLOCKED" : "FAIL"}: ${error.message}`);
    process.exit(error.exitCode);
  }
  console.error(`FAIL: ${error && error.stack ? error.stack : String(error)}`);
  process.exit(1);
});
