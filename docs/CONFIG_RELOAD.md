# Config snapshot and reload

How a running node (`kwaainet run-node`, which `kwaainet start` launches) uses
`config.yaml`, and which keys change without a restart.

## The rule

The node reads `config.yaml` **once, at start-up**, applies its CLI flags in
memory (they are never written to the file), and keeps the result as one
shared snapshot (`ConfigHandle` in `core/crates/kwaai-cli/src/config_handle.rs`).
Everything the node runs takes its config from that snapshot: the gRPC service
and all of its operations (ShardRun, BlockCoverage, StorageDiscovery, Network,
Status, DhtRecords, the RAG ops), and the announce loop.

Nothing inside the node reads `config.yaml` behind the snapshot's back. A
corrupt file therefore cannot break a live ShardRun or RAG op: it is noticed
only by a reload (or the announce loop's narrow refresh, below), and then
rejected.

`core/crates/kwaai-cli/tests/daemon_config_reads.rs` enforces this from the
source. It walks the call graph from the node's entry points (`grpc_server`,
`node::run_node`, `node_native::run_native_node`, `supervisor`) and fails if
any reachable function names `config_file()` or is the handle's own file
reader, other than the three `ConfigHandle` methods below.

## Reloading

`ConfigHandle::reload()` re-reads `config.yaml`, parses it, validates it
(`KwaaiNetConfig::validate`), re-applies the node's CLI flags, and only then
swaps it in. If the file is missing, empty, unparsable or invalid, it returns
an error and the snapshot is left exactly as it was. The one flag it does not
re-apply is `--blocks`: the block range follows the file once the node
re-reads it, as the SIGHUP path always has, so a reload and the next tick
agree.

Validation cannot tell a file cut off at a line boundary from a short one:
every key has a default, so such a file parses. kwaainet's own writers
(`KwaaiNetConfig::save`, used by `config set`, `shard serve` and the node's
write-through) therefore replace the file atomically — temp file, then
rename — so a reader never sees a prefix of their output. An external writer
that truncates in place (an editor, a script) can still be caught mid-write;
reload after it has finished.

Each operation takes one snapshot when it starts and keeps it, so a reload
never changes a run already in flight; operations started afterwards see the
new values. The reload reports which changed keys it applied and which need a
restart (the table below).

There is no trigger for it yet: the gRPC reload request lands separately
(series task T4). **SIGHUP is not a reload trigger** — it keeps its existing
meaning, "re-announce" (see below).

> **GUI / #314 / KwaaiNetGUI#24.** These used to rely on ShardRun and the RAG
> ops re-reading `config.yaml` on every call, so an edit to the file took
> effect on the next run. That per-run read is gone: after changing
> `config.yaml`, a client must ask the node to reload (T4) for the change to
> apply. (`kwaainet config set` refuses to run while the node is up.)

The other two sanctioned readers:

- `ConfigHandle::persist_with` — the node's own config writer. `rag_init`
  creates a knowledge base by read-modify-writing `config.yaml` (so edits other
  writers made are kept) and applying the same change to the snapshot. Other
  pending file edits still wait for a reload. If the file does not validate,
  nothing is written; an edit that changes nothing does not rewrite the file.
  A KB created on disk by the CLI's `rag init` while the node runs is
  invisible to the node until a reload; a `rag_init` over gRPC for that same
  name is refused — before any tenant is created — rather than allowed to
  replace it.
- `ConfigHandle::refresh_announce_keys` — the announce loop's pre-existing
  contract, unchanged. On SIGHUP and on every re-announce tick it takes from
  the file exactly the keys it always re-read there: `start_block` / `blocks`
  (written by `shard serve`, which then sends SIGHUP), `contribute.auto_update`
  and `announce_online_without_shard`. Nothing else. A file that does not
  parse changes nothing. As before, the file's range wins over a `--blocks`
  flag. Announces between ticks (a reachability change, Ollama coming back)
  use the snapshot as of the last refresh.

## Per-key table

**reload** — a reload applies it to operations started afterwards.
**re-announce** — picked up from the file on SIGHUP and each re-announce tick
(and by a reload). **restart** — bound at start-up (listeners, ports, identity,
the swarm, the children the supervisor spawned); a reload records the new value
in the snapshot but the node keeps the old behaviour until it is restarted.

Nested keys follow their parent unless listed.

| Key | Applied | Notes |
| --- | --- | --- |
| `model` | **reload** | New ShardRun and BlockCoverage use it. The model this node announces and serves — which Status reports — and the local `generate` engine once loaded, need a restart. |
| `model_dht_prefix` | **reload** | As `model`. |
| `model_repository` | **reload** | As `model`. |
| `shard.max_tokens` | **reload** | Default generation length of new ShardRuns. |
| `shard.forward_chain.originate` | **reload** | Route mode of new ShardRuns. |
| `reputation` | **reload** | Trust scores in new ShardRun / BlockCoverage / StorageDiscovery. The announce loop's reputation store is opened at start-up. |
| `rag_kbs` | **reload** | KBs visible to new RAG ops. `rag_init` over gRPC writes through without a reload. |
| `rag` | **reload** | Legacy single-KB entry; as `rag_kbs`. |
| `start_block` | **re-announce** | Written by `shard serve`, which then sends SIGHUP. |
| `blocks` | **re-announce** | As `start_block`. Follows the file even over `--blocks`, on reload too. |
| `contribute.auto_update` | **re-announce** | Decides each re-announce tick's update check. The start-up "auto-update is off" log line is not repeated. |
| `announce_online_without_shard` | **re-announce** | The announced state. |
| `start_block_auto` | **restart** | Consulted when the shard child is planned. |
| `port` | **restart** | P2P listener. |
| `grpc_port` | **restart** | gRPC listener. |
| `use_gpu` | **restart** | |
| `log_level` | **restart** | Logging is initialised before anything else. |
| `public_name` | **restart** | Part of the announce record built at start-up. |
| `public_ip` | **restart** | |
| `public_port` | **restart** | |
| `announce_addr` | **restart** | |
| `identity_key` | **restart** | The node's identity. |
| `no_relay` | **restart** | |
| `initial_peers` | **restart** | The swarm's bootstraps. ShardRun / BlockCoverage discovery and the Status / Network bootstrap labels follow the snapshot. |
| `trusted_relays` | **restart** | As `initial_peers`. |
| `force_private` | **restart** | |
| `enable_upnp` | **restart** | |
| `enable_quic` | **restart** | |
| `ipv6` | **restart** | Listeners, and the gRPC bind. |
| `only_global_ips` | **restart** | |
| `max_connections` | **restart** | |
| `announce_self` | **restart** | |
| `dht_replication` | **restart** | |
| `decentralized_dht` | **restart** | Swarm mode and the peer-cache writer. ShardRun / BlockCoverage discovery follow the snapshot. |
| `health_monitoring` | **restart** | |
| `vpk_enabled` | **restart** | |
| `vpk_mode` | **restart** | |
| `vpk_local_port` | **restart** | |
| `ollama_manage` | **restart** | |
| `ollama_port` | **restart** | |
| `storage` | **restart** | The storage child is spawned at start-up. |
| `identify_min_confirmations` | **restart** | |
| `identify_timeout_secs` | **restart** | |
| `auto_rebalance` | **restart** | Runs in the shard child. |
| `rebalance_interval_secs` | **restart** | |
| `rebalance_min_redundancy` | **restart** | |
| `contribute` | **restart** | `storage`, `shards`: which children are spawned. |
| `shard` | **restart** | `backend`, `forward_chain.serve`, `synthetic`: the shard child. |
| `native_p2p` | **restart** | Ignored; kept only so old files parse. |
| `inference_url` | **restart** | Not read by the running node; CLI commands read it per run. |

`KEY_APPLY` in `config_handle.rs` is the code's copy of this table. Tests check
that every `KwaaiNetConfig` field is classified there and that each row here
agrees with it.
