# kwaai-p2p-daemon

The node's control-socket protocol, in both directions: the server the node
hosts and the client its supervised workers, `shard serve` and `storage serve`,
use to serve network traffic under the node's peer identity.

This is a **private worker protocol**. The CLI, the GUI and every other process
talk to the node over gRPC (`kwaai-rpc`); none of them dial this socket (#316).

The wire format is the go-libp2p-daemon protobuf control protocol. The Go daemon
is gone; the format stays so the client is unchanged.

## Prerequisites

Rust only. `build.rs` compiles the vendored `proto/p2pd.proto` with
`prost-build`, downloading `protoc` into `OUT_DIR` when it is not on PATH.

## Halves

- **Client** (`client.rs`, `persistent.rs`, `stream.rs`) — identify, connect,
  list_peers and the persistent-connection unary sub-protocol; stream open and
  stream handlers for the parked `mux://` design.
- **Server** (`server.rs`) — the node's own implementation, translating the same
  bytes into `kwaai_p2p::NetworkHandle` calls.

## Usage

```rust,no_run
use kwaai_p2p_daemon::{daemon_socket, P2PClient};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Attach to the socket a running node serves.
    let mut client = P2PClient::connect(&daemon_socket()).await?;

    let peer_id = client.identify().await?;
    println!("Our peer ID: {}", peer_id);
    Ok(())
}
```

## Operations

- **Served for the workers**: IDENTIFY, CONNECT, LIST_PEERS, and the persistent
  unary sub-protocol (add/remove/call unary handlers, cancel).
- **Served for the parked `mux://` design**: STREAM_OPEN, STREAM_HANDLER,
  REMOVE_STREAM_HANDLER.
- **Refused** with the Go daemon's `not supported`: DISCONNECT, DHT, PUBSUB,
  CONNMANAGER.

## Socket address

`daemon_socket()` is the one resolver, used by the node to bind and by the
workers to dial: `KWAAINET_SOCKET` if set, on every platform, else

- **Linux/macOS**: Unix domain socket `/unix/tmp/kwaai-p2pd.sock`
  (`KWAAINET_SOCKET` names the socket path)
- **Windows**: TCP on loopback `/ip4/127.0.0.1/tcp/5005`
  (`KWAAINET_SOCKET` is the multiaddr itself)

## Testing

```bash
cargo test -p kwaai-p2p-daemon
```

`tests/control_server.rs` drives the real `P2PClient` against a `ControlServer`
backed by a real `NetworkService`.

## License

MIT
