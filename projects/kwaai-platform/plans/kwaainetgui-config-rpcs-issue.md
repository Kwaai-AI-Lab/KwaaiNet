# Draft issue for Kwaai-AI-Lab/KwaaiNetGUI — not filed

> For the owner to file once the KwaaiNet side (#316 T4, `config_get` /
> `config_set` / `config_reload`) has merged and shipped in a release.
> Written against KwaaiNetGUI `main` at `714ddbd17f8d6c7ba817c5128f583e29238597b6`.

---

**Title:** Change config through the daemon (`config_set` / `config_reload`), not by writing config.yaml

## Problem

`ConfigFile.save` / `saveChat` (`lib/src/daemon/config_file.dart`, `ConfigFile._edit`)
write `~/.kwaainet/config.yaml` directly with `YamlEditor`, then show a
"restart needed" flag for every change.

A running KwaaiNet daemon reads config.yaml once at start-up (and on an
explicit reload), so a direct write:

- does nothing to the running node until something tells it — the flag is the
  only hint, and it is shown even for keys that would apply live;
- is not validated: a bad value is written, and the node only fails on its next
  start;
- races the daemon's own writers (the shard child's rebalance, `kwaainet config
  set`, RAG init) with no lock between them.

## What KwaaiNet now offers

Three new `Session` operations on the existing authenticated gRPC surface
(`kwaai.v1`, tags 40–42 — see `core/crates/kwaai-rpc/proto/kwaai.proto`):

| ClientFrame | ServerFrame reply | What it does |
| --- | --- | --- |
| `config_get` (40) | `config_get` (40): `file_yaml`, `effective_yaml`, `restart_pending`, per-key `file_value` / `effective_value` | Reads the file as written (set keys only), the daemon's running snapshot, and which saved changes are waiting for a restart |
| `config_set` (41) | `config_change` (41): `changed`, `restart_required`, `restart_pending` | Validates, writes config.yaml atomically, swaps the daemon's snapshot |
| `config_reload` (42) | `config_change` (41) | Re-reads config.yaml after an external edit, validates, swaps |

`ConfigSetRequest.document` is a partial YAML mapping merged into the file:
mappings merge key by key, any other value replaces, and **`null` removes the
key** so its default applies. That is exactly `_setOrRemove`'s contract, so
`apply(editor, updated)` maps onto it one-to-one: build a mapping of the same
key paths, with `null` where `_setOrRemove` would remove.

An invalid edit ends in `Error { code: INVALID_ARGUMENT }` with a readable
message, and the file is left unchanged.

## Proposal

1. **Daemon running:** `ConfigFile.save` / `saveChat` send `config_set` with a
   `document` built from the same key list `apply` / `applyChat` use. Show
   `ConfigChange.restart_required` as the per-change restart notice, and drive
   the persistent "restart needed" badge from `restart_pending` (from the reply,
   or from `config_get` on connect) instead of setting it on every save.
   Show an `INVALID_ARGUMENT` message next to the field; nothing was written.
2. **Daemon not running:** keep the direct `YamlEditor` write — there is no
   daemon to tell, and the next start reads the file.
3. **Older daemon** (pre-T4): it answers `INVALID_ARGUMENT` "ClientFrame missing
   body" (it does not know the frame), or `UNIMPLEMENTED`. Treat both as "this
   node cannot change config live": tell the user to stop the node, change the
   setting, and start it again. Do not silently fall back to writing the file
   while that daemon is running — that is the behind-its-back write this
   replaces. (If keeping the old behaviour for old daemons is preferred, write
   the file and keep today's unconditional restart flag for that case only.)
4. **Edits the GUI cannot route through `config_set`** (if any remain): write
   the file, then send `config_reload` so the daemon validates and adopts it.
5. Optionally, read settings with `config_get` while the daemon runs, so the
   Features page shows what the node is actually running with
   (`effective_value`) beside what is saved (`file_value`).

## Which keys apply without a restart

Today the daemon applies these live (from the next operation, e.g. the next
chat/shard run): `shard.max_tokens`, `shard.forward_chain.originate`,
`shard.local_route`, `reputation.enabled`, `announce_online_without_shard`,
`contribute.auto_update` and the RAG KB entries (`rag_kbs.*`). Everything else is
reported in `restart_required`. Don't hard-code this list in the GUI — use
the reply, so it stays right as the daemon learns to apply more keys live.

## Acceptance

- With the daemon running, changing a Chat-tab setting (`max_tokens`,
  forward-chain originate) shows no restart notice and takes effect on the
  next chat.
- Changing a restart-only setting (e.g. port, model) shows the restart notice
  naming that setting; the badge clears after a restart.
- An invalid value (e.g. `max_connections: 3`) is refused with the daemon's
  message and config.yaml is unchanged.
- With the daemon stopped, saving still edits config.yaml directly.
- Against an older daemon, saving tells the user to stop the node first and
  does not write config.yaml.
