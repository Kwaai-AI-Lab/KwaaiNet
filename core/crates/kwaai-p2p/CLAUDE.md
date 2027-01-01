# kwaai-p2p crate

This crate implements the P2P transport: libp2p Kademlia DHT (Hivemind-compatible), circuit relay
for NAT traversal, and Yamux stream multiplexing.

**Full project context:** `projects/kwaai-network/` — CLAUDE.md, requirements, design, roadmap, TODO.

## Key source files

| File | Description |
|------|-------------|
| `src/service.rs` | `NetworkService` — owns the swarm and its event loop |
| `src/behaviour.rs` | The composed libp2p `NetworkBehaviour` for a node |
| `src/handle.rs` | `NetworkHandle` — clonable facade over the swarm task |
| `src/dht_service.rs` | Serving the hivemind DHT natively: `rpc_ping` / `rpc_store` / `rpc_find` |
| `src/unary.rs` | Hivemind unary RPC as a `NetworkBehaviour` |
| `src/raw_stream.rs` | Raw libp2p streams as a `NetworkBehaviour` |
| `src/transport.rs` | Transport stack, relay, Yamux |
| `src/relay_manager.rs` | Circuit relay reservation and lifecycle |
| `src/addresses.rs` | Multiaddr construction and parsing |
| `src/reachability.rs` | NAT/reachability detection |
| `src/peer_rpc.rs` | `PeerRpc`: calling a peer, serving a handler, opening a raw stream; `NetworkHandle` implements it |
| `src/network/` | The `Network` service (peers, connect, hello, `PeerCall`, DHT lookup and records) and, with the `grpc` feature, its tonic adapter over `proto/network.proto` |
| `src/identity.rs` | The node key: `NodeIdentity` load/create |
| `src/peers_view.rs`, `src/placement.rs`, `src/peer_cache.rs`, `src/dht_records.rs` | Peer classification, block placement, the peer cache, DHT record listings (key names come from the domains) |

`kwaai_p2p::hivemind` re-exports the DHT wire crate; no other crate depends on
`kwaai-hivemind-dht` directly (`tests/dependencies.rs`). Without `grpc` there is
no tonic in this crate, and it never depends on `kwaai-rpc`.

Hivemind DHT wire format lives in the `kwaai-hivemind-dht` crate, not here.

## DHT compatibility

Hivemind responses: rt=1 FoundRegular, rt=2 FoundDictionary.
Unknown map keys in DHTServerInfo are silently ignored — safe to add new fields.

## Build

```bash
cargo build -p kwaai-p2p -p kwaai-p2p-daemon
cargo test -p kwaai-p2p
```
