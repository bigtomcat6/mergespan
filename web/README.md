<!-- SPDX-License-Identifier: AGPL-3.0-only -->
# MergeSpan dashboard assets

Static assets for the MergeSpan console. There is no build step and no third-party runtime dependency. Every path below is served from the site root; `index.html` must be returned for the three page routes so history routing works.

| Route | Page |
| --- | --- |
| `/` | Redirects to the first visible repository |
| `/{owner}/{repo}` | Queue console |
| `/{owner}/{repo}/events` | Event explorer |
| `/{owner}/{repo}/diagnostics` | Diagnostics |

Assets: `/app.css`, `/favicon.svg`, `/js/main.js` (ES modules under `/js/`), and `/mock/*.json`.

`?mock=1` switches the data layer to `web/mock/`; it makes no backend API or GitHub calls. The mock bar can switch the three states, the three permissions and the 401/403/409 errors. `repos_pages=2` and `repos_empty=1` exercise repository-page discovery in mock. `state=` and `permission=` also work as URL parameters; `xss=1` injects hostile strings for a manual XSS check. The fixtures use the §3 contract shapes: each JSON file carries an ignored `$spdx` metadata entry because JSON has no comments.

The live client reads `GET /api/v1/me`, `repos` (following same-origin `Link: </api/v1/repos?…>; rel="next"` pages with a loop guard and owner/repo deduplication), `state`, `events`, `prs/{n}/events`, `diagnostics` and posts urgent, dequeue, reconcile and resume with `X-MergeSpan-CSRF` and a fresh `X-MergeSpan-Request-Id`. A 401 renders the login page; 404 renders the shared not-found page; 403/409 stay in the dialog or toast that caused them. All API strings are inserted as text, and only absolute http(s) URLs become links.

Event `detail` follows the engine's tagged contract: `merged` has `merge_sha`, `parent_sha`, `tree_sha`, `matched`; `dequeued` has `reason`, `message`, optional `failing_check`/`details_url`; `paused` has `expected`/`actual`; panel events are `{type:"panel",action,actor,permission,result}`; `candidate_rebuilt` has `base_sha`, `head_sha`, `retired_generation`; `checks_passed` has `checks[]`. Filters use the contract's `kinds` list; the "panel actions" filter is applied to the loaded pages because the contract has no source filter.

The page polls state and recent events every 15 seconds, stops while hidden, refreshes after a successful panel action, and keeps a candidate's validation clock in the browser.

The shipped CSS/JS is whitespace- and syntax-minified to stay within the 150 KB uncompressed budget. Keep the SPDX headers and the no-inline-script/no-inline-handler/no-CDN rules when editing.
