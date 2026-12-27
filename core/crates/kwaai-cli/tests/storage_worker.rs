//! End to end: `kwaainet storage serve` is a control-socket worker (#316 T7).
//!
//! The real binary is run against a node's control socket, and a second node
//! calls the store over libp2p — the path an Eve is reached by in production:
//!
//! ```text
//!   [kwaainet storage serve] ─socket─▶ [ControlServer] ─▶ [node A]  ◀──libp2p──  [node B]
//! ```
//!
//! What it pins:
//! * the worker registers `/kwaai/storage/1.0.0` on the node and serves it —
//!   Health and ListTenants answer from B;
//! * the store reports the **node's** PeerId (asked over the socket), and no
//!   `identity.key` of its own is minted in KWAAINET_HOME;
//! * the registration lives exactly as long as the worker: once it is killed,
//!   B's call is refused.
//!
//! In-process nodes, no daemon binary and no network beyond loopback, so this
//! runs in the default `cargo test` tier. The docker bed
//! (`tests/kwaai-storage/`) covers the same path across real machines.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kwaai_p2p::{Multiaddr, NetworkConfig, NetworkHandle, NetworkService, PeerId};
use kwaai_p2p_daemon::ControlServer;
use libp2p::identity::Keypair;
use serde::{Deserialize, Serialize};

const STORAGE_PROTO: &str = "/kwaai/storage/1.0.0";

// The wire types, mirrored from `storage_rpc.rs` rather than imported: the
// binary's internals are not a library, and a mirror is what a remote peer
// has too.

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
enum StorageOp {
    Health,
    CreateTenant,
    GetTenant,
    ListTenants,
}

#[derive(Serialize)]
struct StorageRequest {
    op: StorageOp,
    tenant_id: Option<String>,
    payload: Vec<u8>,
}

#[derive(Deserialize, Debug)]
struct StorageResponse {
    ok: bool,
    payload: Vec<u8>,
    error: Option<String>,
}

#[derive(Deserialize, Debug)]
#[allow(dead_code)]
struct HealthPayload {
    status: String,
    tenant_count: i64,
    total_vectors: i64,
    capacity_gb_total: f64,
    capacity_gb_available: f64,
    version: String,
    peer_id: String,
}

// ---------------------------------------------------------------------------
// harness
// ---------------------------------------------------------------------------

struct Node {
    handle: NetworkHandle,
    peer_id: PeerId,
    listen: Multiaddr,
    task: tokio::task::JoinHandle<()>,
}

async fn spawn_node() -> Node {
    let kp = Keypair::generate_ed25519();
    let peer_id = kp.public().to_peer_id();
    let (handle, task) =
        NetworkService::spawn(NetworkConfig::for_tests(), kp).expect("service starts");
    let deadline = Instant::now() + Duration::from_secs(20);
    let listen = loop {
        if let Some(a) = handle
            .listen_addrs()
            .await
            .ok()
            .and_then(|a| a.into_iter().next())
        {
            break a;
        }
        assert!(Instant::now() < deadline, "no listen address");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    Node {
        handle,
        peer_id,
        listen,
        task,
    }
}

fn cmd(home: &Path, socket_env: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kwaainet"));
    cmd.env_clear();
    for key in [
        "PATH",
        "SYSTEMROOT",
        "SYSTEMDRIVE",
        "WINDIR",
        "LLVM_PROFILE_FILE",
    ] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    cmd.args(args)
        .env("KWAAINET_HOME", home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("KWAAINET_NO_AUTO_UPDATE", "1")
        .env("KWAAINET_GRPC_PORT", "0")
        .env("KWAAINET_SOCKET", socket_env)
        .env("RUST_LOG", "off")
        .stdin(Stdio::null());
    cmd
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct KillOnDrop(Option<Child>);

impl KillOnDrop {
    fn kill(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        self.kill();
    }
}

async fn call(from: &Node, to: &Node, op: StorageOp) -> anyhow::Result<StorageResponse> {
    let req = rmp_serde::to_vec_named(&StorageRequest {
        op,
        tenant_id: None,
        payload: vec![],
    })?;
    let _ = from
        .handle
        .add_kad_address(to.peer_id, to.listen.clone())
        .await;
    let resp = tokio::time::timeout(
        Duration::from_secs(10),
        from.handle
            .call_unary_handler(to.peer_id, STORAGE_PROTO, &req),
    )
    .await??;
    Ok(rmp_serde::from_slice(&resp)?)
}

// ---------------------------------------------------------------------------
// the test
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn storage_serve_registers_on_the_node_and_serves_remote_peers() {
    let a = spawn_node().await;
    let b = spawn_node().await;

    let sock_dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    let bind = format!("/unix/{}", sock_dir.path().join("ctl.sock").display());
    #[cfg(not(unix))]
    let bind = "/ip4/127.0.0.1/tcp/0".to_string();
    let server = ControlServer::bind(&bind, a.handle.clone())
        .await
        .expect("control socket binds");
    // What KWAAINET_SOCKET holds: a path on Unix (daemon_socket() prefixes
    // `/unix/`), the multiaddr itself elsewhere.
    #[cfg(unix)]
    let socket_env = sock_dir.path().join("ctl.sock").display().to_string();
    #[cfg(not(unix))]
    let socket_env = server.local_addr().expect("bound address");
    let server_task = tokio::spawn(server.run());

    // Before any worker: nothing serves the protocol.
    assert!(
        call(&b, &a, StorageOp::Health).await.is_err(),
        "the storage protocol answered before storage serve ran"
    );

    let home = tempfile::tempdir().unwrap();
    let port = free_port().to_string();
    let data_dir = home.path().join("storage").display().to_string();
    let init = cmd(
        home.path(),
        &socket_env,
        &[
            "storage",
            "init",
            "--capacity-gb",
            "1",
            "--port",
            &port,
            "--data-dir",
            &data_dir,
        ],
    )
    .output()
    .expect("storage init ran");
    assert!(
        init.status.success(),
        "storage init failed:\n{}{}",
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );

    let log_path = home.path().join("storage-serve.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut worker = KillOnDrop(Some(
        cmd(home.path(), &socket_env, &["storage", "serve"])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .expect("storage serve spawns"),
    ));

    // Registration is asynchronous to us: poll until B is served.
    let deadline = Instant::now() + Duration::from_secs(60);
    let health = loop {
        match call(&b, &a, StorageOp::Health).await {
            Ok(r) => break r,
            Err(e) => {
                if let Some(Some(status)) = worker.0.as_mut().map(|c| c.try_wait().unwrap()) {
                    panic!(
                        "storage serve exited ({status}) before registering:\n{}",
                        std::fs::read_to_string(&log_path).unwrap_or_default()
                    );
                }
                assert!(
                    Instant::now() < deadline,
                    "never served over libp2p: {e}\nlog:\n{}",
                    std::fs::read_to_string(&log_path).unwrap_or_default()
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };
    assert!(health.ok, "Health failed: {:?}", health.error);
    let payload: HealthPayload = rmp_serde::from_slice(&health.payload).expect("HealthPayload");
    assert_eq!(payload.status, "ok", "{payload:?}");
    assert_eq!(
        payload.peer_id,
        a.peer_id.to_base58(),
        "the store must report the node's PeerId"
    );
    assert!(
        !home.path().join("identity.key").exists(),
        "storage serve minted an identity of its own"
    );

    let list = call(&b, &a, StorageOp::ListTenants)
        .await
        .expect("ListTenants is served");
    assert!(list.ok, "ListTenants failed: {:?}", list.error);

    // The registration dies with the worker's connection.
    worker.kill();
    let deadline = Instant::now() + Duration::from_secs(20);
    while call(&b, &a, StorageOp::Health).await.is_ok() {
        assert!(
            Instant::now() < deadline,
            "the handler outlived storage serve"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    server_task.abort();
    let _ = a.handle.shutdown().await;
    let _ = b.handle.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), a.task).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), b.task).await;
}
