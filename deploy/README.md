# SPDX-License-Identifier: 0BSD

# Native deployment files

These files are copyable templates and are licensed `0BSD` (see the
`LICENSING.md` exception table). They are intentionally deployment-only; the
runtime itself is `AGPL-3.0-only`.

| File | Purpose |
| --- | --- |
| `mergespan.service` | systemd unit: DynamicUser, ProtectSystem=strict, LoadCredential, Restart=on-failure. |
| `mergespan.toml` | Native configuration example: App ID, data dir, loopback HTTP listen address. |
| `Dockerfile` | Distroless/static nonroot image that copies the prebuilt static binary. |
| `perf-smoke.sh` | Cooperative Linux smoke/perf probe: idle RSS, `/health` and signed-webhook latency, SIGTERM drain. Publishes nothing. |

## Systemd (recommended)

1. Install the static binary:
   `install -m 0755 target/x86_64-unknown-linux-musl/release/mergespan /usr/local/bin/mergespan`
2. Install the config:
   `install -D -m 0644 deploy/mergespan.toml /etc/mergespan/mergespan.toml` and
   edit `app_id`.
3. Install the two credential files **outside the repository**:
   `/etc/mergespan/github-app-private-key.pem` and
   `/etc/mergespan/github-webhook-secret`. They are read by systemd's
   `LoadCredential=` and exposed only through `$CREDENTIALS_DIRECTORY`.
4. Install and start:
   `install -m 0644 deploy/mergespan.service /etc/systemd/system/mergespan.service`
   `systemctl daemon-reload && systemctl enable --now mergespan`
5. Put a TLS proxy or Cloudflare Tunnel in front of `127.0.0.1:8080`. The
   service never terminates TLS itself.

`journalctl -u mergespan -o cat` shows one-line JSON diagnostics. No
credential value is logged.

## Docker (distroless/static, nonroot)

CI builds the binary once per architecture and passes the **same prebuilt
binary** to the Dockerfile; the image has no compiler or package manager.

On a Linux host with default Docker UID mapping, prepare the private bind
mounts before the first run. The state directory must be writable by UID
65532. Install copies of the credential files outside the repository, readable
only by that UID and mounted read-only; do not make credentials world-readable.
With rootless Docker or user namespace remapping, use the host UID/GID mapped
to container `65532:65532` for ownership instead.

```sh
sudo install -d -m 0700 -o 65532 -g 65532 /var/lib/mergespan-docker /etc/mergespan-docker
sudo install -m 0400 -o 65532 -g 65532 /path/to/github-app-private-key.pem /etc/mergespan-docker/
sudo install -m 0400 -o 65532 -g 65532 /path/to/github-webhook-secret /etc/mergespan-docker/
```

```sh
docker build -f deploy/Dockerfile \
  --build-arg BINARY=mergespan-linux-amd64 \
  -t mergespan-native:local dist

docker run -d --name mergespan \
  --read-only --user 65532:65532 \
  -p 127.0.0.1:8080:8080 \
  --mount type=bind,src=/var/lib/mergespan-docker,dst=/var/lib/mergespan \
  --mount type=bind,src=/etc/mergespan-docker,dst=/etc/mergespan,readonly \
  mergespan-native:local \
  --app-id 123456 --data-dir /var/lib/mergespan \
  --listen 0.0.0.0:8080 \
  --app-private-key-file /etc/mergespan/github-app-private-key.pem \
  --webhook-secret-file /etc/mergespan/github-webhook-secret
```

Inside a container, bind `0.0.0.0:8080`; the host-side publish above keeps the
port on host loopback only (`-p 127.0.0.1:8080:8080`). Never publish it on
`0.0.0.0`. The image runs as `nonroot` and is HTTP only; put a TLS proxy or
Cloudflare Tunnel in front.

State layout: one WAL database per repository under
`<data-dir>/repos/repo-<positive decimal id>.sqlite3` (no leading zeroes).
Startup refuses unexpected files or orphaned SQLite sidecars in `repos/`.
An unexpected legacy
`<data-dir>/mergespan.sqlite3` (or any other database-looking file outside
`repos/`) makes the process refuse to start; it never adopts, overwrites or
migrates it.

## Operational notes

* One process owns one data directory. A second process fails the advisory
  `flock` and exits with status 3 instead of touching the database.
* `SIGTERM` stops accepting new webhooks, drains in-flight work for a bounded
  time, and leaves a recoverable checkpoint. systemd `Restart=on-failure`
  handles crashes; the next process re-arms persisted outbox work.
* SQLite runs in WAL mode with `synchronous=FULL`; keep the data directory on
  local disk, not a network filesystem.
* `/health` is liveness only. It does not prove GitHub credentials or network
  reachability.
* `GET /health` and `POST /webhook` are the only public routes. Everything
  else is a 404, matching the Cloudflare Worker.

## Release artifacts

`v*` tag pushes publish six assets through `.github/workflows/release.yml`:
`mergespan-linux-amd64`, `mergespan-linux-arm64`,
`mergespan-worker-<version>.tar.gz`, and one `.sha256` file for each. The two
native binaries are the static ELF64 builds used by the systemd/Docker
instructions above. Download a binary and its `.sha256`, then verify it before
installing:

```sh
sha256sum -c mergespan-linux-amd64.sha256
```

The Worker tarball is a deployment artifact, not a source tree: it contains
the built `index.js`, `index_bg.wasm`, `package.json`, `worker/shim.mjs`, the `web/` dashboard
assets, a README and a generated `wrangler.toml` without a build command.
Extract it and run `wrangler deploy` there; do not run Cargo or `worker-build`
inside it. See the root [release and rollback section](../README.md#9-releases-tagged-deployment-and-rollback)
for tagging, production target selection, Worker Version tags and rollback
limits.
