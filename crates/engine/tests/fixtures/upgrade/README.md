# Frozen v1 checkpoint

`checkpoint-v1.json` is a frozen durable checkpoint from the `v0.1` storage
format (schema 1). It represents one repository identity, a coordinator with no
candidate yet, and one pending pull-request signal for PR `#7`.

It is intentionally not regenerated when production code changes. Tests read it
as an older deployment's state; that is the whole point. If the coordinator can
no longer read this file, the upgrade is a schema migration, not a routine
release, and must be documented and tested explicitly.

The same JSON is accepted by both runtimes: the native `SqlStore` stores it in
`repository_state.state_json`, and the Worker Durable Object SQLite storage
stores the same `Snapshot` shape.
