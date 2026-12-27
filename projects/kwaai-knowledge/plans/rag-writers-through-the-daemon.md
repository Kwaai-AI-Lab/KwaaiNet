# RAG writers through the daemon (#316, T6)

After this change, the running daemon is the only process that writes a
knowledge base. The `rag` commands that change a KB send a request over the
daemon's gRPC `Session`. Commands that only read a KB still open it locally.
This file holds the writer audit and the decisions that go into the PR
description.

## Audit: every `rag` subcommand that writes

| Subcommand | What it writes | Where | Frame (ClientFrame / ServerFrame tag) |
|---|---|---|---|
| `init` | config (`rag_kbs`), StorageDb tenant, MetaStore schema | **daemon** | `rag_init` 21 / 21 |
| `ingest` | vectors (StorageDb + HNSW), chunks (MetaStore), BM25, graph doc title/metadata, entities with `--extract-entities` | **daemon** | `rag_ingest` 22 + `rag_ingest_data` 24 / progress 22, reply 24, notes 37 |
| `delete-doc` | chunks, vectors (local or Eve), BM25 | **daemon** | `rag_delete` 25 / `done` |
| `destroy` | the KB's whole data dir, its config entry | **daemon** | `rag_destroy` **34** / **34** |
| `sync` | chunks, vectors, BM25, `sync_meta` (plan, then one ingest per file, then deletes) | **daemon** | `rag_sync` **35** / **35**, plus `rag_ingest` with `options.sync` |
| `reembed-vectors` | every chunk vector (plus a missing tenant record) | **daemon** | `rag_reembed` **36** (`RAG_REEMBED_ALL`) / **36** |
| `graph chunk-tag` | chunk vectors (entity-tagged or restored) | **daemon** | `rag_reembed` 36 (`ENTITY_TAGGED` / `ENTITY_RESTORE`) |
| `rebuild` | made of `destroy` + `init` + `ingest` (daemon) and graph steps (local) | composed | — |
| `graph build` / `coref` / `extract-relations` / `enrich-entities` / `alias-scan` / `reembed` / `seed` / dedup steps | graph store only (entities, relations, entity embeddings) | local | — |
| `dream run` | graph store | local | — |
| `summarize` | MetaStore `summary_nodes` | local | — |
| `connect-eve` | config only | local | — |
| `rag serve` | a separate HTTP process that keeps its own store and writes on POST/DELETE | **not moved** (follow-up) | — |

Readers stay local: `list`, `docs`, `query`, `chat`, `cache`, `eval`, and the
graph read commands.

**Why the graph, dream and summary writers stay local.** The daemon neither
caches nor reads those tables. Its query path never touches graph or summary
nodes, so a local write cannot leave a daemon reader stale. `chunk-tag` is
the exception: it rewrites chunk vectors, which the daemon does cache in its
HNSW, so it moved.

## Tags

ClientFrame already used 15, 16, 20–27 and 30–33, and 28 is reserved.
ServerFrame used 29–33. The new frames start at 34 and pair a request with its
reply: `rag_destroy` 34/34, `rag_sync` 35/35, `rag_reembed` 36/36.
ServerFrame 37 is `rag_note`, and ClientFrame 37 is left unused so the pairing
holds. `rag_destroy` is its own frame and does not overload `rag_delete`.

## Decisions

- **Destroy refuses while the KB is being written. It does not wait.** If an
  ingest, sync or reembed into the KB is in flight, `rag_destroy` returns
  `UNAVAILABLE`: "KB 'x' has N write(s) in flight …". A write that starts
  while a destroy is running gets "KB 'x' is being destroyed …". A destroy
  that waited would block the caller for as long as an ingest runs, which can
  be minutes, with no progress to show. A refusal is immediate and the user
  can retry. The registry is `RagShared::begin_write` / `begin_destroy` in
  `grpc_server.rs`.
- **Destroy closes the store before it removes files.** Under the RAG lock,
  the daemon takes the KB's `VectorStore` out of its cache and drops it on the
  blocking pool. If another holder still has a reference, the store goes back
  into the cache and the destroy fails. Only after that does it remove the
  data dir, and then it drops the config entry.
- **Destroy refuses when the KB's directory holds other KBs.** The
  "default" KB lives in `rag/`, the parent of every KB placed by name.
  Removing that directory would delete their files out from under their
  cached stores. Base deleted them anyway. The daemon now refuses with
  `FAILED_PRECONDITION` and names the KBs to destroy first.
- **The KB is free before the reply goes out.** After an ingest or reembed
  ends, by success, error or cancel, the daemon discards residue and releases
  its claim on the KB before it sends the terminal frame. A client told "done"
  or "cancelled" can destroy the KB at once.
- **Capability probe.** `RagStatusRequest.capabilities_only` returns
  `RagStatusUpdate.rag_api_version` (1 = the daemon writes the KB). A writer
  checks it first. A daemon that predates this change reports 0, and the CLI
  then fails with "daemon too old … `kwaainet restart`". It never sends that
  daemon a write. A frame such a daemon cannot decode
  ("ClientFrame missing body") maps to the same error.
- **Cancellation.** One process-wide watcher owns SIGINT, because tokio
  never gives the signal back once it has installed a handler. While a daemon
  write is in flight, SIGINT sends `Cancel`, waits up to 5 s for the reply,
  then dies of SIGINT, so the exit status matches the base binary. At any
  other moment (between `sync --watch` passes, during a plan, during a graph
  step) it ends the process at once, as before.
- **Session end.** When a client's request stream ends, an ingest still short
  of its declared bytes is cancelled, as base did. Any other write keeps
  running while the client still reads replies (a half-close) and is
  cancelled as soon as it stops reading (the client went away). Metadata is
  committed once, after embedding finishes, so a cancelled ingest leaves no
  visible document.
- **Eve KBs.** The daemon uploads and deletes the vectors of a KB outsourced
  to an Eve through its own swarm: `NetworkHandle` for P2P, HTTP for a
  `storage_url`. The CLI never dials an Eve.

## Behaviour changes

- `init` refuses to switch the embedding model of a KB that holds documents,
  to move a KB to another directory, or to turn an Eve KB back into a local one.
- A `sync` update replaces the old copy of a document only after the new copy
  has extracted. A synced file that became empty still replaces its old copy
  with nothing, as before.
- Destroying a KB whose directory holds other KBs is refused (see above).
- Embedding uses the daemon's environment (`OLLAMA_BASE_URL`), not the CLI's.
- `connect-eve` still writes config locally. The daemon reads config on each
  operation, so it picks the change up.

## The node's identity

A KB's local tenant records an owner peer id: at `init`, and again when
`reembed-vectors` restores a tenant record the store lost. The daemon uses
the identity the node itself loaded at start (`--identity-key`, or the
default key), which `node.rs` attaches to the gRPC service right after
loading it (`GrpcServerHandle::attach_identity`). Failing that, it uses the
swarm's peer id. The daemon never loads or creates a key. Before the
identity is attached (a moment during start-up, with no swarm yet), such a
write is refused with `UNAVAILABLE`. So a fresh or relocated
`KWAAINET_HOME`, or a node running on a bootstrap key from elsewhere, never
grows a stray `identity.key` or records the wrong owner. `rag_cmd::init_kb`
now takes the peer id as a parameter.

## Seams left for T0

The daemon's RAG handlers read config through `rag_cmd::load_rag_config_for`,
`kb_location` and `forget_kb`. All three call
`KwaaiNetConfig::load_or_create()`. This is the existing pattern of the daemon
RAG path on this base. T0 (#370) has not landed, and when it does its guard
will flag these calls for conversion to the daemon's config handle.
