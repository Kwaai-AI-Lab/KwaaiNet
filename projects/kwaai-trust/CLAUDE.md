# kwaai-trust — Claude Code Instructions

## Project scope

kwaai-trust owns all cryptographic identity and credential logic: Ed25519 keypairs, `did:peer:` DIDs,
W3C Verifiable Credentials (VC wallet), local trust scoring, and WASM packaging for browser nodes.
It does **not** handle P2P transport, inference, or storage.

## Crate ownership

| Crate | Path | Description |
|-------|------|-------------|
| `kwaai-trust` | `core/crates/kwaai-trust/` | Identity, VC wallet, trust scoring |
| `kwaai-wasm` | `core/crates/kwaai-wasm/` | WASM bindings for browser nodes |

`kwaai-trust` depends on no other KwaaiNet crate. The running node (`kwaainet run-node`)
keeps the one live reputation store and serves it as the `Trust` gRPC service
(`proto/trust.proto`: `ListReputation`, `ResetReputation`, each for one peer or all);
it is the only process that writes `reputation.json`, apart from `shard run` in the
CLI until R14. The node saves every 60 s, on every reset and when it stops, so a crash loses at most the last minute. While both write, the last writer wins: `shard run` can write back a peer the node just reset, and the node's next save drops `shard run`'s observations. With no node running, `reputation list` and `show` read the file and
`reset` says to start the node.

CLI entry points in `core/crates/kwaai-cli/src/` (argument parsing and output only):
- `identity.rs` — `kwaainet identity` subcommands (show, import-vc, list-vcs, verify-vc, sign-binding)
- `reputation_cmd.rs` — `kwaainet reputation` subcommands (list, show, reset), over the `Trust` service

## Build & test

```bash
# Build only trust crates
cargo build -p kwaai-trust -p kwaai-wasm

# Run tests
cargo test -p kwaai-trust

# WASM build (requires wasm-pack)
wasm-pack build core/crates/kwaai-wasm --target bundler
```

## Current state

**Shipped:**
- Ed25519 keypair at `~/.kwaainet/identity.key`, derived `PeerId` and `did:peer:` DID
- VC wallet at `~/.kwaainet/credentials/` with types: `FiduciaryPledgeVC`, `VerifiedNodeVC`,
  `UptimeVC`, `ThroughputVC`, `SummitAttendeeVC`, `PeerEndorsementVC`, `BindingVC`
- Local trust scoring with time decay and tiers: `Unknown → Known → Verified → Trusted`
- Active participation in Trust over IP (ToIP) Decentralized Trust Graph

**In progress / planned:**
- Testable Credential (TC) layer and PVP-1 protocol for contextual evaluation
- EigenTrust-style propagation across the network
- Sybil resistance hardening

## Key source files

| File | Description |
|------|-------------|
| `kwaai-trust/src/did.rs` | DID generation, serialization, `did:peer:` method |
| `kwaai-trust/src/credential.rs` | VC types, issuance, signing, wallet |
| `kwaai-trust/src/trust_score.rs` | Local score computation, time decay, tier enum |
| `kwaai-trust/src/verify.rs` | VC verification, signature checks |
| `kwaai-trust/src/storage.rs` | Credential wallet persistence (`~/.kwaainet/credentials/`) |
| `kwaai-trust/src/wallet.rs` | Credential import/list/verify and summit `sign_binding` (key passed in) |
| `kwaai-trust/src/reputation.rs` | Local reputation store and scoring (`reputation.json`) |
| `kwaai-trust/src/service.rs` | The `Trust` trait and `LocalTrust`, the node's live store |
| `kwaai-trust/src/grpc.rs` | `Trust` gRPC adapter (feature `grpc`) |
| `kwaai-trust/proto/trust.proto` | The `Trust` service |
| `kwaai-cli/src/identity.rs` | `kwaainet identity` handler — output only |
| `kwaai-cli/src/reputation_cmd.rs` | `kwaainet reputation` handler — output only |

## Do not

- Do not add P2P transport code here — that belongs in `kwaai-network`
- Do not hardcode credential types; they must be extensible for future VC schemas
- Do not store credentials unencrypted on disk
- Do not move credential wallet path away from `~/.kwaainet/credentials/` without a migration path

## Full project context

`projects/kwaai-trust/` — requirements, design docs, roadmap, TODO
