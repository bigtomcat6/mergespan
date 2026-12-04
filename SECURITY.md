# Security Policy

## Supported versions

MergeSpan is early software. Security fixes are made on `main` and shipped in a new release. Earlier releases are not patched, so if you self-host MergeSpan, upgrade to the latest release. [Versions and Upgrades](docs/versions-and-upgrades.md) explains how to upgrade and roll back.

| Version | Supported |
| --- | --- |
| Latest release | Yes |
| Older releases | No |

## Reporting a vulnerability

Do not report security problems in public issues, pull requests or discussions.

Report them privately through GitHub instead: open the repository's **Security** tab and choose **Report a vulnerability**, or go straight to <https://github.com/bigtomcat6/mergespan/security/advisories/new>.

Please include:

- the affected release tag or commit;
- the runtime: the Cloudflare Workers runtime, or the native binary or Docker image;
- the steps to reproduce, and what an attacker gains.

One person maintains MergeSpan. Reports usually get a reply within 7 days. Once a fix is released, a GitHub security advisory is published. It credits the reporter unless the reporter asks to stay anonymous.

## Scope

In scope is the code in this repository, including:

- webhook ingress and its signature checks;
- queue and merge decisions, for example a merge whose tested candidate did not pass the required checks, or a way around the queue;
- dashboard sign-in, sessions and CSRF protection;
- handling of the GitHub App private key, webhook secret and installation tokens;
- the release workflow and the published release assets.

Out of scope:

- vulnerabilities in GitHub, Cloudflare or third-party dependencies themselves. Report those upstream. Do tell us if they affect how MergeSpan uses that service or dependency;
- problems that exist only in a self-hosted deployment configured against the documentation;
- denial of service through traffic volume.
