#!/usr/bin/env node
// SPDX-License-Identifier: AGPL-3.0-only
// Run extracted release packages in real local workerd, not a source shim.
// Each case owns a fresh DO store; only its writer/reader share that store.
// Exit 0 and the final WORKER_PROOF lines mean every case ran. Exit 1 is a
// failed check; exit 2 is missing tooling/artifacts. Artifact provenance is
// the caller's responsibility, not inferred from the package's name.

import assert from "node:assert/strict";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { execFile, execFileSync } from "node:child_process";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { github, BASE, HEAD, CANDIDATE, TREE, SQUASH, OTHER, FRESH } from "./worker-smoke-github.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));
const fixture = path.join(here, "../../runtimes/cloudflare/tests/fixtures/upgrade/checkpoint-v1-merge.json");
const require = createRequire(import.meta.url);
const exec = promisify(execFile);
const keys = crypto.generateKeyPairSync("rsa", { modulusLength: 2048 });
const secret = crypto.randomBytes(32).toString("hex");
const SLICE_WAIT = 90_000;
const ALARM_WAIT = 110_000;

function blocked(message) {
  throw Object.assign(new Error(message), { exitCode: 2 });
}

function readArgs(args) {
  const options = {
    "package-dir": process.env.WORKER_PACKAGE_DIR,
    tarball: process.env.WORKER_TARBALL,
    "previous-package-dir": process.env.WORKER_PREVIOUS_PACKAGE_DIR,
    "previous-tarball": process.env.WORKER_PREVIOUS_TARBALL,
    "state-dir": process.env.WORKER_STATE_DIR,
    fixture: process.env.WORKER_MERGE_FIXTURE || fixture,
    keep: process.env.KEEP_TMP === "1",
  };
  while (args.length) {
    const arg = args.shift();
    if (arg === "--keep") options.keep = true;
    else if (arg.startsWith("--") && Object.hasOwn(options, arg.slice(2)) && args[0] && !args[0].startsWith("--")) {
      options[arg.slice(2)] = args.shift();
    } else throw new Error(`invalid argument: ${arg}`);
  }
  return options;
}

function packageConfig(options, prefix, temp) {
  let directory = options[`${prefix}package-dir`];
  const tarball = options[`${prefix}tarball`];
  assert(!(directory && tarball), `choose one ${prefix}package input`);
  if (tarball) {
    if (!fs.existsSync(tarball)) blocked(`release tarball not found: ${tarball}`);
    const entries = execFileSync("tar", ["-tzf", tarball], { encoding: "utf8" }).trimEnd().split("\n");
    assert(entries.every((name) => name && !name.startsWith("/") && !name.split("/").includes("..")), "invalid archive paths");
    const roots = new Set(entries.map((name) => name.split("/")[0]));
    assert.equal(roots.size, 1, "release tarball must have one top-level directory");
    const extracted = fs.mkdtempSync(path.join(temp, "package-"));
    execFileSync("tar", ["-xzf", tarball, "-C", extracted]);
    directory = path.join(extracted, [...roots][0]);
  }
  if (!directory) return null;
  if (!fs.existsSync(directory)) blocked(`release package not found: ${directory}`);
  directory = fs.realpathSync(directory);
  const build = path.join(directory, "build");
  for (const file of ["index.js", "index_bg.wasm", "worker/shim.mjs"]) {
    if (!fs.existsSync(path.join(build, file))) blocked(`missing build/${file} in ${directory}`);
  }
  const date = /^compatibility_date\s*=\s*"([^"]+)"/m.exec(fs.readFileSync(path.join(directory, "wrangler.toml"), "utf8"))?.[1];
  if (!date) blocked(`missing compatibility_date in ${directory}`);
  return { build, date };
}

async function sqlite(script, ...args) {
  return (await exec("python3", ["-c", script, ...args])).stdout;
}

const INSPECT_DB = String.raw`
import json, pathlib, sqlite3, sys
found = []
for path in sorted(pathlib.Path(sys.argv[1]).rglob("*.sqlite")):
    if path.name == "metadata.sqlite":
        continue
    try:
        with sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=2) as db:
            db.execute("BEGIN")
            if not db.execute("SELECT 1 FROM sqlite_master WHERE name='repository_state'").fetchone():
                continue
            row = db.execute("SELECT generation, state_json FROM repository_state WHERE singleton=1").fetchone()
            if row:
                receipts = db.execute("SELECT delivery_id FROM delivery_receipts ORDER BY delivery_id")
                attempts = db.execute("SELECT delivery_id, result FROM delivery_attempts ORDER BY id")
                events = db.execute("SELECT kind, pr, generation, at_ms, detail_json FROM queue_events ORDER BY id")
                found.append(dict(database=str(path), revision=row[0], snapshot=json.loads(row[1]),
                    receipts=[r[0] for r in receipts], attempts=list(attempts),
                    events=[dict(kind=k, pr=p, generation=g, at=t, detail=json.loads(d)) for k,p,g,t,d in events]))
    except sqlite3.OperationalError as error:
        # Workerd may be opening or recycling the WAL sidecars during a sample.
        if getattr(error, "sqlite_errorcode", -1) & 255 not in (sqlite3.SQLITE_BUSY, sqlite3.SQLITE_CANTOPEN):
            raise
assert len(found) <= 1, "expected one repository checkpoint"
print(json.dumps(found[0] if found else None))
`;

function seedLegacy(database, filename) {
  return sqlite(String.raw`
import sqlite3, sys
with sqlite3.connect(sys.argv[1]) as db:
    changed = db.execute("UPDATE repository_state SET generation=1, state_json=?, updated_at_ms=1 WHERE singleton=1",
                         (open(sys.argv[2], encoding="utf-8").read(),))
    assert changed.rowcount == 1
`, database, filename);
}

const coordinator = (state) => state?.snapshot.coordinator;
const terminal = (state, pr = 7) => state?.events.filter((event) => event.pr === pr && ["merged", "dequeued"].includes(event.kind)) ?? [];

function onlyTerminal(state, kind, expected, pr = 7) {
  const events = terminal(state, pr);
  assert.equal(events.length, 1, "expected exactly one durable PR terminal event");
  const [event] = events;
  assert.equal(event.kind, kind);
  for (const [key, value] of Object.entries(expected)) assert.deepEqual(event.detail[key], value, key);
  return event;
}

function idle(state) {
  const c = coordinator(state);
  return c && !state.snapshot.dormant && !c.core.active && !c.core.paused && !c.blocked && !c.reconcile &&
    !c.reconcile_requested_at_ms && !c.active_poll &&
    !c.core.queue.length && !Object.keys(c.hints).length && !Object.keys(c.core.pending_cleanup).length &&
    !Object.keys(c.outbox).length && !state.snapshot.pending.length;
}

// Read the writer's actual durable ownership instead of assuming what a
// previous package persisted. The cleanup path deletes only a ref whose
// deterministic branch still maps to the selected alias; a checkpoint without
// that entry must fail closed and leave the ref alone.
function ownsCandidateRef(state) {
  const c = coordinator(state);
  const active = c?.core.active;
  const owned = c?.session?.recovery_branches?.[`mergespan/queue/${active?.pr}`];
  return Boolean(active) && owned === active.branch;
}

function matched(state) {
  onlyTerminal(state, "merged", { matched: true, merge_sha: SQUASH, parent_sha: BASE, tree_sha: TREE });
  assert.equal(coordinator(state).core.paused, null);
}

function assertHandoff(state) {
  const c = coordinator(state);
  const active = c?.core.active;
  assert.equal(active?.phase.phase, "merging", "writer must durably hand off before its PUT");
  assert.equal(active.pr, 7);
  assert.equal(active.candidate_sha, CANDIDATE);
  const intent = c.session.merges[active.phase.command_id];
  assert.equal(intent?.generation, active.generation);
  assert.equal(intent?.base_sha, BASE);
  assert.equal(intent?.head_sha, HEAD);
  assert.equal(intent?.candidate_tree_sha, TREE);
  assert.equal(intent?.accepted_sha, null, "writer must not have received the PUT reply");
  assert.equal(c.outbox[active.phase.command_id]?.command.action.action, "merge_pull_request");
  assert.equal(terminal(state).length, 0);
}

async function upgradeCleanup(run, recovered) {
  const g = run.github;
  const oldRef = [g.branch, g.refCreates, g.creates, g.refDeletes];
  const oldTerminal = terminal(recovered)[0];
  const fresh = g.fresh = { branch: null, label: true, closed: false, refCreates: 0, refDeletes: 0 };
  const lastInput = await run.send("fresh-pr", "labeled", FRESH.pr);
  const validating = await run.wait((s) => {
    const c = coordinator(s);
    return c?.core.active?.pr === FRESH.pr && c.core.active.phase.phase === "validating" &&
      !c.reconcile && c.next_reconcile_at_ms > Date.now() &&
      !Object.keys(c.hints).length && !Object.keys(c.outbox).length;
  }, "fresh PR validating before the next reconciliation alarm");
  const c = coordinator(validating);
  const { generation } = c.core.active;
  assert.equal(validating.database, recovered.database);
  assert(validating.revision > recovered.revision && generation > oldTerminal.generation);
  assert.equal(c.core.active.branch, FRESH.branch);
  assert.equal(c.core.active.candidate_sha, FRESH.candidate);
  assert.equal(c.session.recovery_branches[FRESH.branch], FRESH.branch, "fresh ref ownership must be durable");
  assert.equal(fresh.branch, FRESH.candidate);
  assert.equal(fresh.refCreates, 1);
  assert.equal(fresh.refDeletes, 0);
  assert.equal(terminal(validating, FRESH.pr).length, 0);
  const offset = g.requests.length;
  const closedAt = Date.now();
  // Close only in GitHub, withholding the webhook. Workerd must discover
  // the close, settle, and delete the owned ref on its own alarms.
  fresh.closed = true;
  const settled = await run.wait((s) => {
    const event = terminal(s, FRESH.pr)[0];
    return event && idle(s) && !Object.keys(coordinator(s).pending_comments ?? {}).length &&
      coordinator(s).last_reconcile_result === "ok" && coordinator(s).last_reconcile_ms > lastInput &&
      coordinator(s).last_reconcile_ms >= event.at;
  }, "post-upgrade alarm cleanup and successful post-input reconciliation", ALARM_WAIT);
  assert.equal(settled.database, recovered.database);
  const event = onlyTerminal(settled, "dequeued", { reason: "closed" }, FRESH.pr);
  assert.equal(event.generation, generation);
  assert(event.at >= closedAt);
  const readsAndWrites = g.requests.slice(offset);
  const observation = readsAndWrites.indexOf(`GET /pulls/${FRESH.pr}`);
  const deletion = `DELETE /git/refs/heads/${FRESH.branch}`;
  assert(observation >= 0 && readsAndWrites.lastIndexOf(deletion) > observation, "alarm must observe the close before deleting its ref");
  assert.equal(fresh.refDeletes, 1);
  assert.equal(fresh.branch, null);
  assert.deepEqual([g.branch, g.refCreates, g.creates, g.refDeletes], oldRef, "old ref must remain untouched");
  assert.deepEqual(terminal(settled), [oldTerminal]);
  assert.equal(g.puts, 1, "the original handoff must still be the only squash PUT");
  console.log(`ok: upgrade I3 PR #${FRESH.pr} generation=${generation} alarm observed close, ${deletion}, reconciled; original PR #7 ref stayed settled`);
  return event;
}

async function recovery(run, writer, next, outcome) {
  const g = run.github;
  // Give the normal one-minute reconcile room to observe the withheld close
  // before validation times out. Keep the independent timeout case at 1m.
  if (writer !== next && outcome === "correct") g.timeoutMinutes = 2;
  g.check = "success";
  g.squash = outcome;
  await run.start(writer);
  await run.send("queue");
  await run.wait(() => g.applied, "writer's withheld squash reply");
  const before = await run.inspect();
  assertHandoff(before);
  assert.equal(g.puts, 1);
  await run.stop();
  const checkpoint = await run.inspect();
  assert.equal(checkpoint.database, before.database);
  assertHandoff(checkpoint);

  const requestOffset = g.requests.length;
  await run.start(next);
  // A restarted local runtime does not dispatch the persisted alarm on a
  // cold namespace. Reopen the DO with the squash's signed close delivery;
  // everything after this last input must advance on actual workerd alarms.
  const lastInput = await run.send("squash-closed", "closed");
  const state = await run.wait((s) => outcome === "correct" ? terminal(s).length :
    coordinator(s)?.core.paused, "reader's durable post-squash decision", ALARM_WAIT);
  assert.equal(state.database, before.database, "reader must reopen the writer's DO SQLite");
  assert.equal(g.puts, 1, "reader repeated the squash PUT");
  const reads = g.requests.slice(requestOffset);
  const prRead = reads.indexOf("GET /pulls/7");
  assert(prRead >= 0 && reads.indexOf(`GET /git/commits/${SQUASH}`) > prRead, "reader must read PR then squash commit");
  if (outcome === "correct") {
    matched(state);
    const settled = await run.wait((s) => idle(s) && coordinator(s).last_reconcile_result === "ok" &&
      coordinator(s).last_reconcile_ms > lastInput && coordinator(s).last_reconcile_ms >= terminal(s)[0]?.at,
    "alarm-driven terminal, cleanup and successful post-input reconciliation", ALARM_WAIT);
    matched(settled);
    assert.equal(g.puts, 1);
    // The ref must have really existed; an empty SQLite cleanup field is not proof.
    assert(g.refCreates > 0, "I3: candidate ref was never created");
    assert.equal(g.refDeletes > 0, g.branch === null, "I3: delete count disagrees with ref state");
    if (writer === next) {
      assert(g.refDeletes > 0, "I3: candidate-owned ref must be really deleted");
      assert.equal(g.branch, null, "I3: candidate-owned ref still exists after convergence");
    } else {
      // The previous release may already persist recovery_branches ownership.
      // Mirror the reader's exact decision from the writer's checkpoint: an
      // owned alias is deleted, an unowned ref fails closed. Then exercise I3
      // with a fresh candidate-owned ref on this same reopened DO.
      if (ownsCandidateRef(checkpoint)) {
        assert(g.refDeletes > 0, "I3: cross-version owned ref was not deleted");
        assert.equal(g.branch, null, "I3: cross-version owned ref still exists after convergence");
      } else {
        assert.equal(g.branch, CANDIDATE, "cross-version ref should remain under fail-closed ownership");
        assert.equal(g.refDeletes, 0, "cross-version reader must not delete an unowned ref");
      }
      return upgradeCleanup(run, settled);
    }
  } else {
    const pause = coordinator(state).core.paused;
    assert.equal(pause.reason, "post_merge_mismatch");
    assert.deepEqual(pause.expected, { parent: BASE, tree: TREE });
    assert.deepEqual(pause.actual, { parent: outcome === "wrong-parent" ? OTHER : BASE, tree: outcome === "wrong-tree" ? OTHER : TREE });
    onlyTerminal(state, "merged", { matched: false, merge_sha: SQUASH, parent_sha: pause.actual.parent, tree_sha: pause.actual.tree });
  }
}

async function dequeue(run, next, name, reason, writer) {
  const g = run.github;
  // Only cleanup evidence captured from the writer can decide whether the
  // candidate ref is owned. A same-version run always owns what it created.
  let writerOwned = true;
  if (name === "check-failed") g.check = "failure";
  if (name === "create-conflict") g.createConflict = true;
  if (name === "workflow-evidence-timeout") g.workflowRefused = true;
  if (name === "squash-conflict") {
    g.check = "success";
    g.squash = "conflict";
  }
  await run.start(writer ?? next);
  await run.send("queue");
  let deadline;
  if (["external-push", "closed", "timed-out"].includes(name)) {
    const validating = await run.wait((s) => {
      const c = coordinator(s);
      // Measure replay between normal alarms, not during the writer's first rescan.
      const quiet = name !== "external-push" || (c?.last_reconcile_result === "ok" &&
        Math.min(c.next_reconcile_at_ms, c.active_poll?.next_at_ms ?? 0) > Date.now() + 5_000);
      return c?.core.active?.phase.phase === "validating" && c.active_checks && !c.reconcile &&
        !Object.keys(c.hints).length && !Object.keys(c.outbox).length && quiet;
    }, "candidate validating a pending check");
    if (name === "external-push") {
      await run.stop();
      const before = await run.inspect();
      writerOwned = writer === next || ownsCandidateRef(before);
      assert(before.snapshot.pending.length || coordinator(before).core.active, "writer persisted live queue work");
      // Only a previous-release writer may still use legacy receipt rows. The
      // candidate same-version writer must keep legacy tables empty and persist
      // the bounded in-snapshot spent_evidence/delivery_log evidence for dedup.
      const legacyReceipts = (writer ?? next) !== next && before.receipts.length > 0;
      if (legacyReceipts) {
        assert.deepEqual(before.receipts, ["external-push-queue"], "writer's legacy receipt set");
        assert.deepEqual(before.attempts, [["external-push-queue", "processed"]], "writer's legacy attempt set");
      } else {
        assert.deepEqual(before.receipts, [], "snapshot-format writer must not keep legacy receipts");
        assert.deepEqual(before.attempts, [], "snapshot-format writer must not keep legacy attempts");
        assert.equal(before.snapshot.delivery_log?.filter((entry) => entry.delivery_id === "external-push-queue").length, 1,
          "writer must persist exactly one snapshot delivery record");
        assert(before.snapshot.spent_evidence?.includes("label:external-push-queue"),
          "writer must persist spent label evidence for the exact delivery");
      }
      await run.start(next);
      const offset = g.requests.length;
      await run.send("queue");
      // The legacy receipt path still logs diagnostic attempts. The snapshot
      // path must stay byte-identical. Neither may change queue effects.
      const expectedReplay = legacyReceipts
        ? { ...before, attempts: [...before.attempts, ["external-push-queue", "duplicate"]] }
        : before;
      const replay = await run.inspect();
      assert.deepEqual(replay, expectedReplay, "exact replay changed durable work or added a receipt");
      await delay(1500); // Allow a prompt alarm; normal alarm/legacy repair reads are not effects.
      const mutations = g.requests.slice(offset).filter((request) => !request.startsWith("GET ") &&
        request !== "POST /app/installations/456/access_tokens");
      assert.deepEqual(mutations, [], "exact replay caused outbound mutations");
      g.head = OTHER;
      await run.send("external-input", "synchronize");
      const after = await run.wait((s) => s?.snapshot.delivery_log?.some((entry) => entry.delivery_id === "external-push-external-input"), "new actionable input recorded by candidate");
      assert.equal(after.database, before.database);
      assert(after.revision > before.revision);
      assert.deepEqual(after.receipts, before.receipts, "candidate wrote a legacy receipt for new input");
      assert.deepEqual(after.attempts, replay.attempts, "candidate wrote legacy attempt rows for new input");
      const log = after.snapshot.delivery_log ?? [];
      if (legacyReceipts) {
        assert.equal(log.filter((entry) => entry.delivery_id === "external-push-queue").length, 0,
          "legacy writer's original delivery must stay in receipt rows");
        assert.deepEqual(after.snapshot.spent_evidence, before.snapshot.spent_evidence,
          "legacy replay must not touch snapshot-format evidence");
      } else {
        assert.equal(log.filter((entry) => entry.delivery_id === "external-push-queue").length, 1,
          "exact replay added a snapshot delivery record");
        assert(after.snapshot.spent_evidence?.includes("label:external-push-queue"), "distinct input lost spent evidence");
      }
      assert.equal(log.filter((entry) => entry.delivery_id === "external-push-external-input").length, 1,
        "distinct input did not add exactly one snapshot delivery record");
    } else if (name === "closed") {
      g.closed = true;
      await run.send("closed", "closed");
    } else {
      const c = coordinator(validating);
      deadline = c.core.active.validation_started_at_ms + 60_000;
      assert.equal(c.config.timeout_minutes, 1);
      assert(deadline > Date.now(), "validation deadline was not live");
    }
  }
  if (g.workflowRefused) await run.wait(() => g.stalledCompareAt, "advisory compare headers");
  const state = await run.wait((s) => terminal(s).length && idle(s), `durable ${reason} and cleanup`,
    g.workflowRefused ? 15_000 : deadline ? ALARM_WAIT : SLICE_WAIT);
  const event = onlyTerminal(state, "dequeued", { reason });
  if (g.workflowRefused) {
    assert.match(event.detail.message, /Workflow permission refusal:/);
    assert.match(event.detail.message, /could not determine whether/);
    assert.equal(g.label, false);
    assert(g.requests.includes("POST /issues/7/comments"));
  }
  // I3/I4 cleanup: a candidate ref must really have existed and, when the
  // writer durably owned it, be really deleted by the adapter. A ref without
  // that ownership evidence must instead fail closed.
  const ownsRef = writerOwned;
  assert(g.refCreates > 0, `candidate ref was never created in ${name}`);
  if (ownsRef) {
    assert(g.refDeletes > 0, `candidate-owned ref was not actually deleted in ${name}`);
    assert.equal(g.branch, null, `candidate-owned ref still exists after ${name}`);
  } else {
    assert.equal(g.refDeletes, 0, `cross-version reader deleted an unowned ref in ${name}`);
    assert.equal(g.branch, CANDIDATE, `cross-version ref should remain under fail-closed ownership in ${name}`);
  }
  if (deadline) assert(event.at >= deadline, "timeout was recorded before the real validation deadline");
  assert.equal(g.applied, false);
  assert.equal(g.puts, name === "squash-conflict" ? 1 : 0, "unexpected squash mutation attempt");
  assert.equal(g.creates, 1, "case did not exercise candidate creation");
}

function checkout(miniflare, name, mode, root) {
  const state = path.join(root, name);
  const g = github(keys.publicKey);
  let instance;
  async function inspect() {
    return JSON.parse(await sqlite(INSPECT_DB, state));
  }
  return {
    github: g,
    inspect,
    async wait(predicate, label, timeout = SLICE_WAIT) {
      const until = Date.now() + timeout;
      let latest;
      while (Date.now() < until) {
        g.assertClean();
        latest = await inspect();
        if (latest && predicate(latest)) return latest;
        await delay(350);
      }
      throw new Error(`timed out waiting for ${label}; active=${JSON.stringify(coordinator(latest)?.core.active)}, blocked=${JSON.stringify(coordinator(latest)?.blocked ?? latest?.snapshot.dormant_reason)}, requests=${g.requests.slice(-16).join(", ")}`);
    },
    async start(pkg) {
      assert(!instance);
      const v4 = {
        name: "mergespan-qualification",
        unsafeRegisterWorker: false,
        modules: [
          { type: "ESModule", path: path.join(pkg.build, "worker/shim.mjs") },
          { type: "ESModule", path: path.join(pkg.build, "index.js") },
          { type: "CompiledWasm", path: path.join(pkg.build, "index_bg.wasm") },
        ],
        modulesRoot: pkg.build,
        compatibilityDate: pkg.date,
        bindings: {
          GITHUB_APP_ID: "42",
          GITHUB_WEBHOOK_SECRET: secret,
          GITHUB_APP_PRIVATE_KEY: keys.privateKey.export({ type: "pkcs8", format: "pem" }),
        },
        durableObjects: { REPOSITORY: { className: "RepositoryObject", useSQLite: true } },
        outboundService: g.fetch,
      };
      const options = miniflare.convertV4MiniflareOptions
        ? miniflare.convertV4MiniflareOptions({ ...v4, resourcePersistencePath: state })
        : { ...v4, durableObjectsPersist: state };
      instance = new miniflare.Miniflare(options);
      await instance.ready;
    },
    async stop() {
      const current = instance;
      instance = null;
      if (current) await current.dispose();
      g.assertClean();
    },
    async send(id, action = "labeled", number = 7) {
      const body = JSON.stringify({
        action, number, label: { name: "queue" }, pull_request: g.pull(number),
        repository: g.repository, installation: { id: 456 }, sender: { login: "alice" },
      });
      const sentAt = Date.now();
      const response = await instance.dispatchFetch("http://localhost/webhook", {
        method: "POST",
        headers: {
          "content-type": "application/json", "x-github-event": "pull_request", "x-github-delivery": `${name}-${id}`,
          "x-hub-signature-256": `sha256=${crypto.createHmac("sha256", secret).update(body).digest("hex")}`,
        },
        body,
      });
      assert.equal(response.status, 202, `signed delivery ${id}: ${await response.text()}`);
      return sentAt;
    },
    pass() { console.log(`ok: ${mode} ${name}`); },
  };
}

async function main() {
  if (process.argv.includes("--help") || process.argv.includes("-h")) {
    console.log("usage: worker-checkpoint-smoke.mjs (--package-dir DIR | --tarball FILE) [--previous-package-dir DIR | --previous-tarball FILE] [--state-dir DIR] [--fixture FILE] [--keep]");
    return;
  }
  const options = readArgs(process.argv.slice(2));
  if (!options["package-dir"] && !options.tarball) blocked("--package-dir or --tarball is required");
  if (!fs.existsSync(options.fixture)) blocked(`missing legacy fixture: ${options.fixture}`);
  let miniflare;
  try { miniflare = require(process.env.MINIFLARE_MODULE || "miniflare"); }
  catch (error) { blocked(`cannot load Miniflare: ${error.message}`); }
  const parent = path.resolve(options["state-dir"] || os.tmpdir());
  fs.mkdirSync(parent, { recursive: true });
  const root = fs.mkdtempSync(path.join(parent, "mergespan-worker-smoke-"));
  // Covers runtime initialization, stalled outbound IO and teardown as well as case waits.
  const watchdog = setTimeout(() => { console.error(`FAIL: qualification exceeded 5 minutes (${root})`); process.exit(1); }, 300_000);
  try {
    const next = packageConfig(options, "", root);
    const previous = packageConfig(options, "previous-", root);
    if (previous) assert.notEqual(previous.build, next.build, "upgrade requires distinct packages");
    const writer = previous || next;
    const mode = previous ? "upgrade" : "same-version";
    let upgradeI3;
    const cases = [
      ["handoff-correct", async (run) => { upgradeI3 = await recovery(run, writer, next, "correct"); }],
      ...["wrong-parent", "wrong-tree"].map((outcome) => [`handoff-${outcome}`, (run) => recovery(run, writer, next, outcome)]),
      ["external-push", (run) => dequeue(run, next, "external-push", "external_push", writer)],
      ...[["check-failed", "check_failed"], ["create-conflict", "merge_conflict"], ["squash-conflict", "merge_conflict"],
        ["closed", "closed"], ["timed-out", "timed_out"], ["workflow-evidence-timeout", "workflow_permission"]]
        .map(([name, reason]) => [name, (run) => dequeue(run, next, name, reason)]),
      ["legacy-v1", async (run) => {
        await run.start(next);
        await run.send("initialize");
        await run.stop();
        const before = await run.inspect();
        assert.equal(before?.snapshot.identity.id, 123);
        await seedLegacy(before.database, options.fixture);
        run.github.applied = true;
        run.github.branch = CANDIDATE;
        await run.start(next);
        await run.send("resume");
        const state = await run.wait((s) => terminal(s).length && idle(s), "frozen v1 read-back and cleanup");
        assert.equal(state.database, before.database);
        matched(state);
        assert.equal(run.github.puts, 0);
        // The frozen v1 checkpoint has no recovery_branches entry. The reader
        // must observe the existing ref and then refuse to delete it.
        assert(run.github.requests.includes("GET /branches/mergespan/queue/7"),
          "frozen v1 cleanup must observe the candidate ref");
        assert.equal(run.github.branch, CANDIDATE, "frozen v1 ref has no durable ownership and must not be deleted");
        assert.equal(run.github.refDeletes, 0, "frozen v1 reader deleted an unowned ref");
      }],
    ];
    // Separate stores and outbound adapters; exercise the real 60s alarms in parallel.
    const results = await Promise.allSettled(cases.map(async ([name, test]) => {
      const run = checkout(miniflare, name, mode, root);
      try { await test(run); }
      catch (error) { throw new Error(`${name}: ${error.message}`, { cause: error }); }
      finally { await run.stop(); }
      run.pass();
    }));
    const errors = results.filter((r) => r.status === "rejected").map((r) => r.reason.message);
    if (errors.length) throw new Error(errors.join("\n"));
    if (previous) assert(upgradeI3, "upgrade I3 did not observe cleanup of a fresh candidate-owned ref on the reopened DO");
    for (const level of ["resume", "I1", "I2", "I3", "I4", "legacy-v1"]) {
      console.log(`WORKER_PROOF ${mode} ${level} PASS`);
    }
  } finally {
    clearTimeout(watchdog);
    if (options.keep || options["state-dir"]) console.error(`kept: ${root}`);
    else fs.rmSync(root, { recursive: true, force: true });
  }
}

main().catch((error) => {
  console.error(`${error.exitCode === 2 ? "BLOCKED" : "FAIL"}: ${error.message}`);
  process.exitCode = error.exitCode || 1;
});
