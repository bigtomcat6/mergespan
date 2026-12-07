// SPDX-License-Identifier: AGPL-3.0-only
// The packaged Worker has no GitHub network service in this harness. This is
// its only outbound service, with a single synthetic installation and repo.
import assert from "node:assert/strict";
import crypto from "node:crypto";

export const [BASE, HEAD, CANDIDATE, TREE, SQUASH, OTHER] = [..."abcdef"].map((hex) => hex.repeat(40));
const REPO = "/repos/acme/demo";
const BRANCH = "mergespan/queue/7";
export const FRESH = { pr: 8, branch: "mergespan/queue/8", head: "1".repeat(40), candidate: "2".repeat(40) };
const TOKEN = "synthetic-installation-token";
const WHEN = "2026-11-28T00:00:00Z";
const commit = (sha, tree, parents) => ({ sha, tree: { sha: tree }, parents: parents.map((sha) => ({ sha })) });
const json = (status, body = {}) => Response.json(body, { status });
const empty = () => new Response(null, { status: 204 });

export function github(publicKey) {
  const repository = { id: 123, name: "demo", full_name: "acme/demo", owner: { login: "acme" }, private: true, default_branch: "main" };
  const world = {
    repository, requests: [], puts: 0, creates: 0, applied: false, closed: false, timeoutMinutes: 1,
    // A candidate ref is only cleaned up if it really existed and was really
    // deleted; an empty SQLite cleanup field alone does not prove I3.
    refCreates: 0, refDeletes: 0,
    head: HEAD, branch: null, label: true, check: "pending", squash: "correct", createConflict: false,
    pull(number = 7) {
      if (number === FRESH.pr) {
        assert(world.fresh && world.applied, "PR #8 belongs to the post-upgrade case");
        return {
          ...world.pull(), number, state: world.fresh.closed ? "closed" : "open", merged: false, merge_commit_sha: null, merged_at: null,
          head: { sha: FRESH.head, ref: "topic-8", repo: repository },
          labels: world.fresh.label ? [{ name: "queue" }] : [],
        };
      }
      assert.equal(number, 7);
      return {
        number: 7, state: world.closed || world.applied ? "closed" : "open",
        draft: false, merged: world.applied, mergeable: world.squash !== "conflict",
        merge_commit_sha: world.applied ? SQUASH : null, merged_at: world.applied ? WHEN : null,
        title: "Synthetic queued pull request", head: { sha: world.head, ref: "topic", repo: repository },
        base: { sha: world.applied ? SQUASH : BASE, ref: "main", repo: repository },
        labels: world.label ? [{ name: "queue" }] : [], user: { login: "alice" }, updated_at: WHEN,
      };
    },
    assertClean() { if (unexpected) throw unexpected; },
    async fetch(request) {
      const url = new URL(request.url);
      try {
        const endpoint = decodeURIComponent(url.pathname).replace(/^\/repos\/acme\/demo(?=\/|$)/, "");
        const route = `${request.method} ${endpoint}`;
        world.requests.push(route);
        return await respond(request, url, route);
      } catch (error) {
        unexpected ??= new Error(`unexpected outbound ${request.method} ${url.origin}${url.pathname}: ${error.message}`);
        return json(502, { message: "unexpected test request" });
      }
    },
  };
  let unexpected;
  const checks = new Map();
  const comments = { 7: [], 8: [] };
  // Comment IDs are repository-wide on GitHub; status-comment edits address them by ID alone.
  let nextCommentId = 789;
  const app = { id: 42, slug: "mergespan-smoke" };
  const bot = { login: `${app.slug}[bot]`, id: 4242, type: "Bot" };
  const checkRun = {
    id: 3, name: "ci", head_sha: CANDIDATE, app: { id: 15368 }, check_suite: { id: 20 },
    status: "completed", started_at: new Date().toISOString(),
    details_url: "https://github.com/acme/demo/actions/runs/10/job/3",
  };
  const holdReply = new Promise(() => {});
  async function respond(request, url, route) {
    assert.equal(url.origin, "https://api.github.com");
    const auth = request.headers.get("authorization");
    const assertAppJwt = () => {
      const [header, payload, signature, extra] = auth?.match(/^Bearer (.+)$/i)?.[1].split(".") ?? [];
      assert(header && payload && signature && !extra, "expected a synthetic App JWT");
      assert.equal(String(JSON.parse(Buffer.from(payload, "base64url")).iss), String(app.id));
      assert(crypto.verify("RSA-SHA256", Buffer.from(`${header}.${payload}`), publicKey, Buffer.from(signature, "base64url")), "invalid synthetic App JWT");
    };
    if (route === "POST /app/installations/456/access_tokens") {
      assertAppJwt();
      assert.deepEqual(await request.json(), { repository_ids: [123] }, "token must be scoped to the fixture repository");
      return json(201, { token: TOKEN, expires_at: "2099-01-01T00:00:00Z" });
    }
    // The App's own identity: its slug names the squash co-author trailer.
    if (route === "GET /app") {
      assertAppJwt();
      return json(200, { ...app, name: "MergeSpan smoke" });
    }
    if (route === `GET /users/${bot.login}`) {
      assert.equal(auth, `Bearer ${TOKEN}`);
      return json(200, bot);
    }
    assert(url.pathname === REPO || url.pathname.startsWith(`${REPO}/`) || url.pathname === "/installation/repositories", "outside synthetic repository");
    assert.equal(auth, `Bearer ${TOKEN}`);
    const status = world.check;
    const fresh = world.fresh;
    switch (route) {
      case "GET ": return json(200, repository);
      case "GET /installation/repositories": return json(200, { total_count: 1, repositories: [repository] });
      case "GET /branches/main": return json(200, { name: "main", commit: { sha: world.applied ? SQUASH : BASE } });
      case "GET /contents/.github/mergespan.toml": {
        assert([BASE, SQUASH].includes(url.searchParams.get("ref")), "config must be pinned to the base");
        const config = `required_checks = ['ci']\ntimeout_minutes = ${world.timeoutMinutes}\nsame_repo_only = true\n`;
        return json(200, { type: "file", encoding: "base64", content: Buffer.from(config).toString("base64"), path: ".github/mergespan.toml", sha: TREE, size: config.length });
      }
      case "GET /rules/branches/main": return json(200, [{ type: "required_status_checks", parameters: { required_status_checks: [{ context: "ci", integration_id: 15368 }], strict_required_status_checks_policy: false } }]);
      case "GET /pulls":
        assert.equal(url.searchParams.get("base"), "main");
        assert.equal(url.searchParams.get("state"), "open");
        return json(200, [world.pull(), ...(fresh ? [world.pull(FRESH.pr)] : [])].filter((pr) => pr.state === "open"));
      case "GET /pulls/7": return json(200, world.pull());
      // Squash attribution lists the PR's commits; alice is the PR author, so only the bot trailer remains.
      case "GET /pulls/7/commits": return json(200, [{
        sha: world.head, parents: [{ sha: BASE }], author: { login: "alice", id: 1, type: "User" },
        commit: { message: "Synthetic change", author: { name: "Alice", email: "alice@example.com" } },
      }]);
      case `GET /pulls/${FRESH.pr}`: return json(200, world.pull(FRESH.pr));
      case `GET /compare/${SQUASH}...${FRESH.head}`:
      case `GET /compare/${BASE}...${HEAD}`: {
        if (world.workflowRefused && world.creates) {
          return new Response(new ReadableStream({
            start(controller) {
              world.stalledCompareAt = Date.now();
              // Flush headers and part of the JSON, but never finish the body.
              controller.enqueue(new TextEncoder().encode('{"status":'));
            },
          }), { headers: { "content-type": "application/json" } });
        }
        return json(200, {
          status: "diverged", ahead_by: 1, behind_by: 1, total_commits: 1,
          base_commit: { sha: route.includes(SQUASH) ? SQUASH : BASE }, merge_base_commit: { sha: OTHER },
        });
      }
      case `GET /branches/${BRANCH}`: return world.branch ? json(200, { name: BRANCH, commit: { sha: world.branch } }) : json(404);
      case `GET /branches/${FRESH.branch}`:
        return fresh.branch ? json(200, { name: FRESH.branch, commit: { sha: fresh.branch } }) : json(404);
      case "POST /git/refs": {
        const body = await request.json();
        if (body.ref === `refs/heads/${FRESH.branch}`) {
          assert.deepEqual(body, { ref: `refs/heads/${FRESH.branch}`, sha: SQUASH });
          assert.equal(fresh.branch, null);
          fresh.branch = SQUASH;
          fresh.refCreates++;
          return json(201, { ref: body.ref, object: { sha: SQUASH, type: "commit" } });
        }
        assert.deepEqual(body, { ref: `refs/heads/${BRANCH}`, sha: BASE });
        assert.equal(world.branch, null);
        world.branch = BASE;
        world.refCreates++;
        return json(201, { ref: `refs/heads/${BRANCH}`, object: { sha: BASE, type: "commit" } });
      }
      case "POST /merges": {
        const body = await request.json();
        if (body.base === FRESH.branch) {
          assert.equal(body.head, FRESH.head);
          assert.equal(fresh.branch, SQUASH);
          fresh.branch = FRESH.candidate;
          return json(201, { sha: FRESH.candidate });
        }
        assert.equal(body.base, BRANCH);
        assert.equal(body.head, HEAD);
        assert.equal(world.branch, BASE);
        world.creates++;
        if (world.createConflict) return json(409, { message: "Merge conflict creating candidate" });
        if (world.workflowRefused) return json(409, { message: "Repository rule violations found refusing to allow a GitHub App to create or update workflow .github/workflows/verify.yml without workflows permission" });
        world.branch = CANDIDATE;
        return json(201, { sha: CANDIDATE });
      }
      case `GET /git/commits/${CANDIDATE}`:
        assert.equal(world.branch, CANDIDATE);
        return json(200, commit(CANDIDATE, TREE, [BASE, HEAD]));
      case `GET /git/commits/${FRESH.candidate}`:
        assert.equal(fresh.branch, FRESH.candidate);
        return json(200, commit(FRESH.candidate, TREE, [SQUASH, FRESH.head]));
      case `GET /git/commits/${SQUASH}`:
        assert(world.applied);
        return json(200, commit(SQUASH, world.squash === "wrong-tree" ? OTHER : TREE, [world.squash === "wrong-parent" ? OTHER : BASE]));
      case `GET /git/trees/${BASE}`:
      case `GET /git/trees/${SQUASH}`: return json(200, { sha: endpointSha(route), truncated: false, tree: [] });
      case "GET /actions/runs": {
        const head = url.searchParams.get("head_sha");
        assert([CANDIDATE, BASE, HEAD, SQUASH, FRESH.head, FRESH.candidate].includes(head));
        const runs = head === CANDIDATE && status !== "pending" ? [{
          id: 10, workflow_id: 100, check_suite_id: 20, head_sha: CANDIDATE, head_branch: BRANCH,
          event: "push", status: "completed", conclusion: status, run_attempt: 1,
        }] : [];
        return json(200, { total_count: runs.length, workflow_runs: runs });
      }
      case "GET /actions/runs/10/attempts/1/jobs": return json(200, { total_count: 1, jobs: [{
        id: 101, name: "ci", run_id: 10, run_attempt: 1, head_sha: CANDIDATE,
        status: "completed", conclusion: status, check_run_url: `https://api.github.com${REPO}/check-runs/3`,
      }] });
      case `GET /commits/${CANDIDATE}/check-runs`:
      case `GET /commits/${FRESH.candidate}/check-runs`:
      case `GET /commits/${FRESH.head}/check-runs`:
      case `GET /commits/${BASE}/check-runs`:
      case `GET /commits/${HEAD}/check-runs`:
      case `GET /commits/${OTHER}/check-runs`:
      case `GET /commits/${SQUASH}/check-runs`: {
        const sha = route.split("/")[2];
        const records = [...checks.values()].filter((c) => c.head_sha === sha);
        if (sha === CANDIDATE && status !== "pending") records.push({ ...checkRun, conclusion: status });
        const name = url.searchParams.get("check_name");
        const selected = name ? records.filter((c) => c.name === name) : records;
        return json(200, { total_count: selected.length, check_runs: selected });
      }
      case "GET /check-runs/3": return json(200, { ...checkRun, conclusion: status });
      case "POST /check-runs": {
        const body = await request.json();
        assert.equal(body.name, "mergespan");
        assert([HEAD, OTHER, ...(fresh ? [FRESH.head] : [])].includes(body.head_sha));
        const record = { ...body, id: 555 + checks.size, app: { id: 42 } };
        checks.set(record.id, record);
        return json(201, record);
      }
      case "PUT /pulls/7/merge": {
        world.puts++;
        assert.equal(world.puts, 1, "repeated squash PUT");
        assert.equal(world.applied, false);
        // A release with squash attribution adds the GitHub-style title and
        // listing plus this App's co-author trailer; an older writer sends
        // the plain body. Either way the guarded fields are exact.
        const { commit_title: title, commit_message: message, ...guarded } = await request.json();
        assert.deepEqual(guarded, { sha: HEAD, merge_method: "squash" });
        assert.equal(title === undefined, message === undefined, "squash title and message must travel together");
        if (title !== undefined) {
          assert.equal(title, "Synthetic queued pull request (#7)");
          // One body-less commit by the PR author: no listing, only the bot trailer.
          assert.equal(message, `---------\n\nCo-authored-by: ${bot.login} <${bot.id}+${bot.login}@users.noreply.github.com>`);
          world.attributed = true;
        }
        if (world.squash === "conflict") return json(405, { message: "Pull Request is not mergeable" });
        world.applied = true;
        // Do not send any HTTP status, body, or error before the old runtime stops.
        return holdReply;
      }
      case `DELETE /git/refs/heads/${BRANCH}`:
        assert(world.branch, "candidate ref delete requires a real created ref");
        world.branch = null;
        world.refDeletes++;
        return empty();
      case `DELETE /git/refs/heads/${FRESH.branch}`:
        assert.equal(fresh.branch, FRESH.candidate);
        fresh.branch = null;
        fresh.refDeletes++;
        return empty();
      case "DELETE /issues/7/labels/queue": world.label = false; return empty();
      case "DELETE /issues/8/labels/queue": fresh.label = false; return empty();
      case "GET /issues/7/comments": return json(200, comments[7]);
      case "GET /issues/8/comments": return json(200, comments[8]);
      case "POST /issues/7/comments":
      case "POST /issues/8/comments": {
        const thread = comments[route.split("/")[2]];
        const { body } = await request.json();
        assert.equal(typeof body, "string");
        // App-authored, as GitHub reports it: only performed_via_github_app proves ownership.
        const comment = { id: nextCommentId++, body, user: bot, performed_via_github_app: app };
        thread.push(comment);
        return json(201, comment);
      }
      default: {
        // The single status comment is edited in place by its repository-wide ID.
        const commentId = Number(/^PATCH \/issues\/comments\/(\d+)$/.exec(route)?.[1]);
        if (commentId) {
          const comment = [...comments[7], ...comments[8]].find((c) => c.id === commentId);
          assert(comment, "edited comment was never created");
          const { body } = await request.json();
          assert.equal(typeof body, "string");
          comment.body = body;
          return json(200, comment);
        }
        const checkId = Number(/^PATCH \/check-runs\/(\d+)$/.exec(route)?.[1]);
        assert(checks.has(checkId), "route is not allowlisted");
        const record = { ...checks.get(checkId), ...(await request.json()) };
        checks.set(checkId, record);
        return json(200, record);
      }
    }
  }
  return world;
}

const endpointSha = (route) => route.split("/").at(-1);
