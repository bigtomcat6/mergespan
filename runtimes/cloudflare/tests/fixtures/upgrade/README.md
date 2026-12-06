# Frozen Worker checkpoint fixtures

`checkpoint-v1-merge.json` is a frozen v1 `Snapshot` from the same storage
format as `crates/engine/tests/fixtures/upgrade/checkpoint-v1.json`. It was
produced by the real engine on the same commit and represents an already-issued
squash command whose handoff checkpoint was persisted:

- repository identity `123` / installation `456` / `acme/demo`;
- one active candidate for PR `#7`, phase `merging`;
- one outbox `merge_pull_request` command (ID 7) in `sending` with its persisted
  merge/branch intent;
- no pending webhook signals.

The Worker smoke seeds this snapshot into a real Miniflare/workerd Durable
Object SQLite database, then restarts the release package. The recovered
candidate must read the pull request back and must not issue a second merge
PUT. This is deliberately frozen: do not regenerate it to make a new format
pass. A schema change that cannot read it is a migration, not a routine
release.

The harness reports this as `legacy-v1` compatibility. Its I1 cases use
separate, unseeded stores: the running writer applies one squash with its
reply withheld, then the reader verifies the correct parent and tree or
records `post_merge_mismatch` after either one is changed.
