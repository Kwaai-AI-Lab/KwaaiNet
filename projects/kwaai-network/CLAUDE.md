# kwaai-network — Claude Code Instructions

## Project scope

kwaai-network owns the P2P transport fabric: libp2p with Kademlia DHT (Hivemind-compatible),
circuit relay for NAT traversal, Yamux stream multiplexing, the node's worker control socket, RPC protocol,
and intent-based routing for inference and knowledge requests. It does **not** own inference
logic, storage, or identity — it uses them.

## Crate ownership

| Crate | Path | Description |
|-------|------|-------------|
| `kwaai-p2p` | `core/crates/kwaai-p2p/` | libp2p stack, DHT, relay, transport |
| `kwaai-p2p-daemon` | `core/crates/kwaai-p2p-daemon/` | Control-socket protocol (p2pd wire format): the node's `ControlServer` and the `P2PClient` its workers use |
| `kwaai-hivemind-dht` | `core/crates/kwaai-hivemind-dht/` | Hivemind DHT compatibility layer |
| `kwaai-rpc` | `core/crates/kwaai-rpc/` | RPC protocol definitions |

CLI entry points in `core/crates/kwaai-cli/src/`:
- `p2p_cmd.rs` — `kwaainet p2p` subcommands
- `node.rs` — `DHTServerInfo`, DHT announcement, `run_node()`, `VpkInfo`

## Infrastructure

The node runs libp2p in-process (`node_native.rs`); there is no separate p2p daemon.
The CLI and GUI reach the node over gRPC (`kwaai-rpc`, `grpc_server.rs`).

The control socket (`ControlServer`, p2pd wire format) is a **private worker
protocol** for the two supervised children, `shard serve` and `storage serve`, and
nothing else (#316):
- Address: `kwaai_p2p_daemon::daemon_socket()` — `KWAAINET_SOCKET` if set, on every
  platform, else `/tmp/kwaai-p2pd.sock` on Unix (constant `DEFAULT_SOCKET_NAME`) and
  `/ip4/127.0.0.1/tcp/5005` on Windows. On Unix the variable is a socket path; on
  Windows it is the multiaddr itself. The node binds it and the workers dial it
  through that one function.
- Served: IDENTIFY, CONNECT, LIST_PEERS and the persistent unary sub-protocol (what
  the workers use), plus STREAM_OPEN / STREAM_HANDLER for the parked `mux://` design.
  DISCONNECT, DHT, PUBSUB and CONNMANAGER answer `not supported`.
- The node serves ollama-proxy, shard-proxy, capacity-lease and the inference mux
  itself; `shard serve` registers only the block protocols.
- Do not add CLI commands that dial it: add a gRPC op. `kwaai-cli/tests/no_control_socket.rs`
  and `peer_rpc/guard.rs` enforce this.
- VPK discovery sends `DHTProtocol.rpc_find` for `_kwaai.vpk.nodes`
- Circuit relay enables residential NAT traversal without port forwarding

**Metro machines** (used for inference routing):
- `metro-linux` — A5000 GPU (24GB; swapped from A6000 2026-08), Ubuntu — **DNS broken**: resolves to 192.168.1.1 (router)
- `metro-win` — A5000 GPU, Windows — **DNS broken**: resolves to 192.168.1.1 (router)
- Fix needed: p2p relay routing for inference requests (user intent: "use p2p relay")
- Ollama on both machines bound to `127.0.0.1:11434` — needs `OLLAMA_HOST=0.0.0.0` to accept remote connections

## Build & test

```bash
# Build network crates
cargo build -p kwaai-p2p -p kwaai-p2p-daemon -p kwaai-hivemind-dht -p kwaai-rpc

# Run the node
kwaainet start --daemon

# P2P identity and connected peers
kwaainet p2p info

# Tests
cargo test -p kwaai-p2p
cargo test -p kwaai-p2p-daemon       # control-socket conformance (tests/control_server.rs)
```

## Current state

**Shipped:**
- libp2p Kademlia DHT with Hivemind wire compatibility
- Circuit relay for NAT traversal
- Yamux stream multiplexing
- `DHTServerInfo` Ext(64) wire format with `start_block`, `end_block`, `peer_id`, `vpk` fields
- VPK discovery via `_kwaai.vpk.nodes` DHT record
- `shard chain` discovery via block DHT keys

**In progress / planned:**
- P2P relay routing for inference (route through p2p network instead of direct TCP)
- Intent-casting schemas (JSON/Protobuf intents and replies)
- `kwaainet_version` field in `DHTServerInfo` for peer version visibility

## Key source files

| File | Description |
|------|-------------|
| `kwaai-p2p/src/service.rs` | `NetworkService` — owns the swarm and its event loop |
| `kwaai-p2p/src/behaviour.rs` | The composed libp2p `NetworkBehaviour` |
| `kwaai-p2p/src/handle.rs` | `NetworkHandle` — clonable facade over the swarm task |
| `kwaai-p2p/src/dht_service.rs` | Native hivemind DHT serving: `rpc_ping` / `rpc_store` / `rpc_find` |
| `kwaai-p2p/src/unary.rs` | Hivemind unary RPC as a `NetworkBehaviour` |
| `kwaai-p2p/src/transport.rs` | Transport stack, relay, Yamux |
| `kwaai-hivemind-dht/src/protocol.rs` | Hivemind wire format (Ext64 msgpack) and RPC definitions |
| `kwaai-cli/src/node.rs` | DHT announcement, `DHTServerInfo::to_msgpack()` |
| `kwaai-cli/src/p2p_cmd.rs` | `kwaainet p2p` command handlers |

## DHT wire format

`DHTServerInfo`: `Ext(64, msgpack([state_i32, throughput_f64, {start_block, end_block, peer_id, public_name, vpk, ...}]))`

Unknown map keys are silently ignored by legacy Hivemind clients — safe to extend.

`_kwaai.vpk.nodes`: subkey=msgpack(peer_id_base58), value=msgpack({mode, capacity_gb, tenant_count, vpk_version, public_name}), TTL=360s

## Do not

- Do not hardcode bootstrap peer addresses — they live in config
- Do not send inference requests directly over TCP to metro machines; use p2p relay
- Do not break Hivemind DHT wire format compatibility (rt=1 FoundRegular, rt=2 FoundDictionary)

## Full project context

`projects/kwaai-network/` — requirements, design docs, roadmap, TODO
