# Full CI B sandbox fixture

This repository is one of the dedicated Full CI B end-to-end sandboxes. Do not
add other projects, real credentials, or production automation here.

- `.sandbox-e2e/config.json` binds the repository to one harness role.
- `.github/workflows/sandbox-verify*.yml` is the candidate verification path.
- `.sandbox-e2e/check.sh` is the credential-free check body. A committed
  `.sandbox-e2e/fail` or `.sandbox-e2e/sleep` controls one candidate. The
  workflow may also pass trusted `FAIL=1`/`SLEEP=N` variables; candidate
  content cannot set the environment.
- `.github/workflows/hosted-runner-smoke.yml` proves a hosted runner is
  available without any secret.

The harness may close its own pull requests and delete branches under
`full-ci-b/<run-id>/`. It never edits settings, rulesets, secrets or the
default branch during a run.
