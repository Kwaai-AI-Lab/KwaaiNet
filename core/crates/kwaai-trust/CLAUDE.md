# kwaai-trust crate

Decides how far to trust a peer: signed credentials and observed reputation.
It is a leaf crate — no KwaaiNet dependencies (`tests/dependencies.rs` checks). The node key
and home directory are passed in by callers.

**Full project context:** `projects/kwaai-trust/` — CLAUDE.md, requirements, design, roadmap, TODO.

## Key source files

| File | Description |
|------|-------------|
| `src/did.rs` | DID generation, `did:peer:` method |
| `src/credential.rs` | VC types, issuance, signing, wallet |
| `src/trust_score.rs` | Local score computation, time decay, tier enum |
| `src/verify.rs` | VC verification, Ed25519 signature checks |
| `src/storage.rs` | Credential wallet persistence |
| `src/wallet.rs` | Credential import/list/verify and `sign_binding`, without output |
| `src/reputation.rs` | Peer reputation store and scoring (`reputation.json`) |
| `src/service.rs` | `Trust` trait and `LocalTrust`, the running node's one live store |
| `src/grpc.rs` | `Trust` gRPC adapter (feature `grpc`), `proto/trust.proto` |

## Build

```bash
cargo build -p kwaai-trust
cargo test -p kwaai-trust
cargo test -p kwaai-trust --features grpc
```
