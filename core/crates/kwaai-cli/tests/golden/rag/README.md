# RAG writer goldens (captured from the pre-change binary)

Captured from the `kwaainet` binary built at `fccf6e17` (T5, the base of the
"rag writes go through the daemon" change), before any rag writer moved into
the daemon. No daemon was running: that binary wrote the knowledge base itself.

Inputs:

- a fresh `KWAAINET_HOME` (and `HOME`) with no config file, identity key or
  `run/` state;
- `OLLAMA_BASE_URL` pointing at a stand-in embedder serving `/api/embed`, where
  each text embeds to its byte histogram over 8 buckets (the same function as
  `spawn_fake_embedder` in `grpc_server.rs`'s tests), so the KB has 8
  dimensions;
- `RUST_LOG=warn`, so stderr carries what an operator sees (warnings and
  errors), not INFO tracing diagnostics, which move to the daemon's log with
  the work that emits them;
- stdin from `/dev/null` and stdout/stderr redirected, so the spinner prints
  its plain, non-TTY form;
- the document `tests/fixtures/rag/handbook.txt`, ingested into KB `chartest`.

Each case is three files: `<case>.stdout`, `<case>.stderr` and `<case>.exit`
(the exit code, or `signal N` for a process killed by a signal). The
`KWAAINET_HOME` path is masked as `<HOME>` and tenant UUIDs as `<TENANT>`.

| case | command |
|------|---------|
| `init` | `rag init --kb chartest` on the fresh home |
| `init_again` | the same, a second time |
| `ingest` | `rag ingest handbook.txt --kb chartest` |
| `ingest_sigint` | the same, with SIGINT sent to the CLI's process group while the embedder holds the first batch |
| `delete_doc` | `rag delete-doc handbook.txt --yes --kb chartest` |
| `delete_doc_missing` | the same, again |
| `destroy` | `rag destroy --yes --kb chartest` |
| `destroy_missing` | the same, again |
| `ingest_uninit` | `rag ingest` into the destroyed KB |

After `ingest_sigint`, `rag docs --kb chartest` listed no documents: the
interrupted ingest left nothing visible.

The tests that read these are in `src/grpc_server/tests/rag_writes_e2e.rs`.
