//! End to end inside one process: this gRPC service with a real loopback
//! swarm attached ("A"), a second swarm ("B") serving handlers, and the CLI's
//! own clients — [`GrpcPeer`] and [`RpcClient`] — making the calls. What the
//! migrated commands do is exactly these calls:
//!
//! - `p2p peers send` / `p2p probe` → `peer_call` on hello / the probe protocol
//! - `vpk tenant *`, `vpk bench`, rag → Eve → `storage_rpc::rpc_*` over
//!   [`GrpcPeer`] → `peer_call` on `/kwaai/storage/1.0.0`
//! - `p2p://` inference URLs → `ollama_proxy::resolve_inference_urls` over
//!   [`GrpcPeer`] → `peer_call` on shard-proxy, capacity-lease, ollama-proxy
//! - `p2p peers find` → `dht_lookup` by peer id
//! - `reputation list/reset` → `reputation_list` / `reputation_reset`
//!
//! Both swarms listen on 127.0.0.1 with fresh keys, so nothing here reaches
//! or collides with a real node.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use kwaai_p2p::{NetworkConfig, NetworkService};
use libp2p::identity::Keypair;
use libp2p::PeerId;

use super::*;
use crate::peer_rpc::grpc::GrpcPeer;
use crate::peer_rpc::PeerRpc;
use crate::rpc_client::{Locator, RpcClient, RpcError};

/// A per-step cap so a lost reply fails the test instead of hanging it.
const STEP: Duration = Duration::from_secs(30);

async fn within<T>(what: &str, f: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(STEP, f)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

struct Swarm {
    handle: NetworkHandle,
    id: PeerId,
    _task: tokio::task::JoinHandle<()>,
}

fn swarm() -> Swarm {
    swarm_with(NetworkConfig::for_tests())
}

fn swarm_with(config: NetworkConfig) -> Swarm {
    let keypair = Keypair::generate_ed25519();
    let id = keypair.public().to_peer_id();
    let (handle, task) = NetworkService::spawn(config, keypair).expect("swarm starts");
    Swarm {
        handle,
        id,
        _task: task,
    }
}

/// `swarm`'s first listen address, without `/p2p/<id>`.
async fn listen_addr(s: &Swarm) -> libp2p::Multiaddr {
    within("a listen address", async {
        loop {
            if let Some(a) = s
                .handle
                .listen_addrs()
                .await
                .ok()
                .and_then(|a| a.into_iter().next())
            {
                return a;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
}

/// The daemon under test (A, with its gRPC service) and a peer B it is
/// connected to.
struct Bed {
    tmp: tempfile::TempDir,
    a: Swarm,
    b: Swarm,
    loc: Locator,
    _grpc: GrpcServerHandle,
    // Drop order: the env guard goes last, after the server has cleaned up
    // its files under the temporary home.
    _env: EnvGuard,
    _serial: tokio::sync::MutexGuard<'static, ()>,
}

impl Bed {
    async fn new() -> Self {
        let _serial = TEST_LOCK.lock().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let _env = EnvGuard::set(tmp.path());
        let port = ephemeral_port();
        let grpc = spawn_on_tcp_port(KwaaiNetConfig::default(), port);

        let a = swarm();
        let b = swarm();
        let b_addr = format!("{}/p2p/{}", listen_addr(&b).await, b.id);
        within("A dials B", a.handle.connect_peer(&b_addr))
            .await
            .expect("loopback dial");
        grpc.attach_network(a.handle.clone()).await;

        let loc = Locator {
            home: tmp.path().to_path_buf(),
            port_override: Some(port),
        };
        Self {
            tmp,
            a,
            b,
            loc,
            _grpc: grpc,
            _env,
            _serial,
        }
    }

    async fn peer(&self) -> GrpcPeer {
        GrpcPeer::connect_with(&self.loc)
            .await
            .expect("the CLI's GrpcPeer connects")
    }

    async fn rpc(&self) -> RpcClient {
        RpcClient::connect_with(&self.loc)
            .await
            .expect("the CLI's RpcClient connects")
    }

    /// Serve `proto` on B with `f`, counting calls.
    async fn serve_on_b<F, Fut>(&self, proto: &str, f: F) -> Arc<AtomicUsize>
    where
        F: Fn(Vec<u8>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<Vec<u8>, String>> + Send + 'static,
    {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        self.b
            .handle
            .add_unary_handler(proto, move |d| {
                c.fetch_add(1, Ordering::SeqCst);
                f(d)
            })
            .await
            .expect("B registers the handler");
        calls
    }
}

#[track_caller]
fn op_code(e: &RpcError) -> ErrorCode {
    match e {
        RpcError::Op { code, .. } => *code,
        other => panic!("expected an Error frame, got {other:?}"),
    }
}

fn op_message(e: &RpcError) -> &str {
    match e {
        RpcError::Op { message, .. } => message,
        other => panic!("expected an Error frame, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// peer_call: the policy, enforced by the running daemon
// ---------------------------------------------------------------------------

/// `p2p peers send`'s default: a hello reaches B and B's reply comes back
/// unchanged.
#[tokio::test(flavor = "multi_thread")]
async fn a_hello_reaches_the_peer_and_its_reply_comes_back() {
    let bed = Bed::new().await;
    let calls = bed
        .serve_on_b(kwaai_p2p_daemon::hello::HELLO_PROTO, |d| async move {
            let mut out = b"echo:".to_vec();
            out.extend_from_slice(&d);
            Ok(out)
        })
        .await;
    let reply = within(
        "the hello",
        bed.peer()
            .await
            .call(&bed.b.id, kwaai_p2p_daemon::hello::HELLO_PROTO, b"hi", None),
    )
    .await
    .expect("the call succeeds");
    assert_eq!(reply, b"echo:hi");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// The security property: an unlisted protocol is refused by the daemon and
/// nothing reaches the peer, even though the peer serves it.
#[tokio::test(flavor = "multi_thread")]
async fn an_unlisted_protocol_is_refused_and_never_sent() {
    let bed = Bed::new().await;
    let mut counters = Vec::new();
    for proto in [
        crate::block_rpc::INFERENCE_PROTO,
        crate::routing::forward_chain::wire::CHAIN_PROTO,
        "/kwaai/not-listed/1.0.0",
    ] {
        counters.push((
            proto,
            bed.serve_on_b(proto, |_| async { Ok(b"served".to_vec()) })
                .await,
        ));
    }
    let peer = bed.peer().await;
    for proto in [
        crate::block_rpc::INFERENCE_PROTO,
        crate::routing::forward_chain::wire::CHAIN_PROTO,
        "/kwaai/not-listed/1.0.0",
        "DHTProtocol.rpc_store",
        crate::inference_mux::MUX_PROTO,
    ] {
        let err = within("a refused call", peer.call(&bed.b.id, proto, b"x", None))
            .await
            .unwrap_err();
        assert_eq!(op_code(&err), ErrorCode::PermissionDenied, "{proto}: {err}");
        assert!(op_message(&err).contains(proto), "{err}");
    }
    for (proto, n) in counters {
        assert_eq!(n.load(Ordering::SeqCst), 0, "{proto} reached the peer");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_to_the_daemons_own_peer_id_is_refused() {
    let bed = Bed::new().await;
    let err = within(
        "a self call",
        bed.peer()
            .await
            .call(&bed.a.id, kwaai_p2p_daemon::hello::HELLO_PROTO, b"x", None),
    )
    .await
    .unwrap_err();
    assert_eq!(op_code(&err), ErrorCode::PermissionDenied);
    assert!(op_message(&err).contains("own peer id"), "{err}");
}

/// `p2p probe`'s measurement: the probe protocol is refused by the peer, and
/// that refusal comes back as FAILED_PRECONDITION with the transport's own
/// "does not support" text — what `probe`'s classifier reads as a round trip.
#[tokio::test(flavor = "multi_thread")]
async fn a_protocol_the_peer_does_not_serve_is_a_refusal_not_a_dial_failure() {
    let bed = Bed::new().await;
    let err = within(
        "the probe call",
        bed.peer()
            .await
            .call(&bed.b.id, crate::peer_call::PROBE_PROTO, b"kkkk", None),
    )
    .await
    .unwrap_err();
    assert_eq!(op_code(&err), ErrorCode::FailedPrecondition, "{err}");
    assert!(
        op_message(&err).to_lowercase().contains("not support"),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_handler_error_is_failed_precondition_with_its_text() {
    let bed = Bed::new().await;
    bed.serve_on_b(crate::capacity_lease::CAPACITY_LEASE_PROTO, |_| async {
        Err("boom from the handler".to_string())
    })
    .await;
    let err = within(
        "the failing call",
        bed.peer().await.call(
            &bed.b.id,
            crate::capacity_lease::CAPACITY_LEASE_PROTO,
            b"x",
            None,
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(op_code(&err), ErrorCode::FailedPrecondition);
    assert!(op_message(&err).contains("boom from the handler"), "{err}");
}

/// The client's budget is applied by the daemon: a handler that hangs ends
/// in DEADLINE_EXCEEDED close to the budget, not at the node's 60 s default.
#[tokio::test(flavor = "multi_thread")]
async fn the_clients_timeout_is_applied_by_the_daemon() {
    let bed = Bed::new().await;
    bed.serve_on_b(crate::ollama_proxy::SHARD_PROXY_PROTO, |_| async {
        tokio::time::sleep(Duration::from_secs(20)).await;
        Ok(Vec::new())
    })
    .await;
    let started = std::time::Instant::now();
    let err = within(
        "the slow call",
        bed.peer().await.call(
            &bed.b.id,
            crate::ollama_proxy::SHARD_PROXY_PROTO,
            b"x",
            Some(Duration::from_millis(300)),
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(op_code(&err), ErrorCode::DeadlineExceeded, "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_peer_ids_and_addrs_are_invalid_arguments() {
    let bed = Bed::new().await;
    let mut rpc = bed.rpc().await;
    let hello = kwaai_p2p_daemon::hello::HELLO_PROTO;
    let err = rpc
        .peer_call("not-a-peer-id", hello, b"x", &[], None)
        .await
        .unwrap_err();
    assert_eq!(op_code(&err), ErrorCode::InvalidArgument, "{err}");
    let err = rpc
        .peer_call(
            &bed.b.id.to_base58(),
            hello,
            b"x",
            &["not a multiaddr".into()],
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(op_code(&err), ErrorCode::InvalidArgument, "{err}");
}

/// `addrs` seeds the dial: a peer A has never met is reached through the
/// address the client hands over, the way p2p://auto seeds a signed address.
#[tokio::test(flavor = "multi_thread")]
async fn addrs_let_the_daemon_reach_a_peer_it_has_never_met() {
    let bed = Bed::new().await;
    let c = swarm();
    c.handle
        .add_unary_handler(kwaai_p2p_daemon::hello::HELLO_PROTO, |_| async {
            Ok(b"from c".to_vec())
        })
        .await
        .unwrap();
    let c_addr = listen_addr(&c).await.to_string();
    let reply = within(
        "a seeded call",
        bed.rpc().await.peer_call(
            &c.id.to_base58(),
            kwaai_p2p_daemon::hello::HELLO_PROTO,
            b"x",
            &[c_addr],
            None,
        ),
    )
    .await
    .expect("the seeded call succeeds");
    assert_eq!(reply, b"from c");
}

/// `ConnectRequest.addrs` — what `GrpcPeer::connect_peer_with_addrs` sends.
#[tokio::test(flavor = "multi_thread")]
async fn connect_with_addrs_reaches_a_peer_it_has_never_met() {
    let bed = Bed::new().await;
    let d = swarm();
    let d_addr = listen_addr(&d).await;
    let mut peer = bed.peer().await;
    within(
        "connect with addrs",
        peer.connect_peer_with_addrs(&d.id, std::slice::from_ref(&d_addr)),
    )
    .await
    .expect("connected through the hint");
    let listed = within("list peers", peer.list_peers()).await.unwrap();
    assert!(listed.iter().any(|p| p.peer_id == d.id), "{listed:?}");
}

/// The rest of `GrpcPeer`'s `PeerRpc` surface, as discovery uses it.
#[tokio::test(flavor = "multi_thread")]
async fn grpc_peer_reports_identity_and_peers_and_maps_errors() {
    let bed = Bed::new().await;
    let mut peer = bed.peer().await;
    assert_eq!(peer.identify().await.unwrap(), bed.a.id);
    assert_eq!(peer.local_peer_id().await.unwrap(), bed.a.id);
    let listed = peer.list_peers().await.unwrap();
    assert!(listed.iter().any(|p| p.peer_id == bed.b.id), "{listed:?}");

    // call_unary wraps the daemon's Error frame without losing it.
    let err = peer
        .call_unary(&bed.b.id, "DHTProtocol.rpc_store", b"x")
        .await
        .unwrap_err();
    let rpc = err
        .downcast_ref::<RpcError>()
        .unwrap_or_else(|| panic!("an RpcError inside: {err:#}"));
    assert_eq!(op_code(rpc), ErrorCode::PermissionDenied);

    // A bare /p2p/<id> is a dial by id; B is already connected, which is
    // success.
    peer.connect_peer(&format!("/p2p/{}", bed.b.id))
        .await
        .unwrap();
    assert!(peer.connect_peer("not an address").await.is_err());

    // Serving needs a swarm in-process; the gRPC route says so.
    let handler: crate::peer_rpc::CallerHandler =
        Arc::new(|_, _| Box::pin(async { Ok(Vec::new()) }));
    let err = peer
        .serve_unary_with_caller("/kwaai/x/1.0.0", handler)
        .await
        .err()
        .expect("serving is refused");
    assert!(format!("{err}").contains("cannot serve"), "{err}");
}

/// With no swarm attached the op answers UNIMPLEMENTED — but the policy is
/// still applied first.
#[tokio::test(flavor = "multi_thread")]
async fn without_a_swarm_peer_call_is_unimplemented_after_the_policy() {
    let _serial = TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set(tmp.path());
    let port = ephemeral_port();
    let _grpc = spawn_on_tcp_port(KwaaiNetConfig::default(), port);
    let mut rpc = RpcClient::connect_with(&Locator {
        home: tmp.path().to_path_buf(),
        port_override: Some(port),
    })
    .await
    .unwrap();
    let id = PeerId::random().to_base58();
    let err = rpc
        .peer_call(&id, "DHTProtocol.rpc_store", b"x", &[], None)
        .await
        .unwrap_err();
    assert_eq!(op_code(&err), ErrorCode::PermissionDenied);
    let err = rpc
        .peer_call(&id, kwaai_p2p_daemon::hello::HELLO_PROTO, b"x", &[], None)
        .await
        .unwrap_err();
    assert_eq!(op_code(&err), ErrorCode::Unimplemented);
}

// ---------------------------------------------------------------------------
// storage over peer_call: vpk tenant, vpk bench, rag → Eve
// ---------------------------------------------------------------------------

/// Every storage op the migrated commands use, against a real Eve handler on
/// B: `vpk tenant create/list/delete`, the health pings `vpk bench` times,
/// and the upload / search / delete-vectors calls rag makes to its Eve.
#[cfg(feature = "storage")]
#[tokio::test(flavor = "multi_thread")]
async fn storage_ops_reach_an_eve_through_the_daemon() {
    use crate::storage_rpc::*;

    let bed = Bed::new().await;
    let db = kwaai_storage::StorageDb::open(&bed.tmp.path().join("eve")).expect("eve db");
    let h = make_storage_rpc_handler(db, 1.0, bed.b.id.to_base58());
    bed.serve_on_b(STORAGE_PROTO, move |d| {
        let f = h(d);
        async move { f.await.map_err(|e| e.to_string()) }
    })
    .await;
    let peer = bed.peer().await;
    let eve = bed.b.id;

    let health = within("health", rpc_health(&peer, &eve)).await.unwrap();
    assert_eq!(health.peer_id, eve.to_base58());

    // vpk tenant create — the tenant belongs to the daemon's own peer id,
    // which is what `vpk::p2p_connect` now takes from the daemon.
    let me = peer.local_peer_id().await.unwrap();
    let tenant = within(
        "create tenant",
        rpc_create_tenant(
            &peer,
            &eve,
            CreateTenantPayload {
                peer_id: me.to_base58(),
                capacity_limit_mb: 16,
                display_name: Some("t1".into()),
                vector_dimension: 4,
            },
        ),
    )
    .await
    .unwrap();
    assert_eq!(tenant.peer_id, me.to_base58());
    assert_eq!(tenant.display_name.as_deref(), Some("t1"));

    // vpk tenant list
    let listed = within("list tenants", rpc_list_tenants(&peer, &eve))
        .await
        .unwrap();
    assert!(
        listed.iter().any(|t| t.tenant_id == tenant.tenant_id),
        "{listed:?}"
    );

    // rag ingest / query / delete-doc
    let n = within(
        "upload",
        rpc_upload_vectors(
            &peer,
            &eve,
            tenant.tenant_id,
            vec![(1, vec![1.0, 0.0, 0.0, 0.0]), (2, vec![0.0, 1.0, 0.0, 0.0])],
        ),
    )
    .await
    .unwrap();
    assert_eq!(n, 2);
    let hits = within(
        "search",
        rpc_search_vectors(&peer, &eve, tenant.tenant_id, vec![1.0, 0.0, 0.0, 0.0], 1),
    )
    .await
    .unwrap();
    assert_eq!(hits.first().map(|h| h.id), Some(1), "{hits:?}");
    let removed = within(
        "delete vectors",
        rpc_delete_vectors(&peer, &eve, tenant.tenant_id, vec![1, 2]),
    )
    .await
    .unwrap();
    assert_eq!(removed, 2);

    // vpk tenant delete
    within(
        "delete tenant",
        rpc_delete_tenant(&peer, &eve, tenant.tenant_id),
    )
    .await
    .unwrap();
    let listed = within("list again", rpc_list_tenants(&peer, &eve))
        .await
        .unwrap();
    assert!(!listed.iter().any(|t| t.tenant_id == tenant.tenant_id));
}

/// `vpk bench` uploads in batches (500 × 384 floats by default) — bigger
/// than tonic's 4 MiB default frame for a large batch. A 6 MiB payload must
/// cross both the client→daemon and daemon→peer legs.
#[tokio::test(flavor = "multi_thread")]
async fn a_payload_over_four_mib_crosses_the_daemon() {
    let bed = Bed::new().await;
    bed.serve_on_b(crate::peer_call::STORAGE_PROTO, |d| async move {
        Ok((d.len() as u64).to_le_bytes().to_vec())
    })
    .await;
    let payload = vec![7u8; 6 * 1024 * 1024];
    let reply = within(
        "a 6 MiB call",
        bed.peer()
            .await
            .call(&bed.b.id, crate::peer_call::STORAGE_PROTO, &payload, None),
    )
    .await
    .expect("the large call succeeds");
    assert_eq!(
        u64::from_le_bytes(reply.try_into().unwrap()),
        payload.len() as u64
    );
}

// ---------------------------------------------------------------------------
// p2p:// inference URLs
// ---------------------------------------------------------------------------

/// A stand-in for a peer's Ollama behind `/kwaai/ollama-proxy/1.0.0`: answers
/// every request with its own method, path and body, and records the lease
/// each one carried. (The real handler forwards to `localhost:11434`, which a
/// developer machine may really be serving.)
fn fake_ollama(
    leases: Arc<std::sync::Mutex<Vec<Option<crate::capacity_lease::LeaseId>>>>,
) -> impl Fn(Vec<u8>) -> futures::future::BoxFuture<'static, Result<Vec<u8>, String>>
       + Send
       + Sync
       + 'static {
    use crate::ollama_proxy::{ProxyRequest, ProxyResponse};
    move |d| {
        let leases = leases.clone();
        Box::pin(async move {
            let req: ProxyRequest = rmp_serde::from_slice(&d).map_err(|e| e.to_string())?;
            leases.lock().unwrap().push(req.lease_id);
            let body = format!(
                "{} {} {}",
                req.method,
                req.path,
                String::from_utf8_lossy(&req.body)
            );
            rmp_serde::to_vec_named(&ProxyResponse {
                status: 200,
                body: body.into_bytes(),
            })
            .map_err(|e| e.to_string())
        })
    }
}

/// The whole `p2p://` path over peer_call: the shard-proxy probe (B has no
/// shard API, so it falls back), the capacity-lease negotiation against B's
/// real lease handler, then an HTTP request through the local proxy that
/// arrives at B's ollama-proxy carrying the granted lease. Other URLs pass
/// through untouched.
#[tokio::test(flavor = "multi_thread")]
async fn a_p2p_url_proxies_http_to_the_peers_ollama_under_a_lease() {
    let bed = Bed::new().await;
    let table = crate::capacity_lease::LeaseTable::new("m".into(), 2);
    let lease_handler = crate::capacity_lease::make_capacity_lease_handler(table);
    let lease_calls = bed
        .serve_on_b(crate::capacity_lease::CAPACITY_LEASE_PROTO, move |d| {
            let f = lease_handler(d);
            async move { f.await.map_err(|e| e.to_string()) }
        })
        .await;
    let leases = Arc::new(std::sync::Mutex::new(Vec::new()));
    let ollama = fake_ollama(leases.clone());
    bed.serve_on_b(crate::ollama_proxy::OLLAMA_PROXY_PROTO, ollama)
        .await;

    let peer = Arc::new(bed.peer().await);
    let urls = vec![
        format!("p2p://{}", bed.b.id),
        "http://localhost:9/untouched".to_string(),
    ];
    let (resolved, _handles) = within(
        "resolve",
        crate::ollama_proxy::resolve_inference_urls(&urls, &peer),
    )
    .await
    .expect("resolves");
    assert!(resolved[0].starts_with("http://127.0.0.1:"), "{resolved:?}");
    assert_eq!(resolved[1], urls[1]);
    assert_eq!(
        lease_calls.load(Ordering::SeqCst),
        1,
        "one negotiation per URL"
    );

    let resp = within(
        "an HTTP request through the proxy",
        reqwest::Client::new()
            .post(format!("{}/api/chat", resolved[0]))
            .body("{\"q\":1}")
            .send(),
    )
    .await
    .expect("the proxy answers");
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.text().await.unwrap(), "POST /api/chat {\"q\":1}");
    let seen = leases.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].is_some(), "the request carried the granted lease");
}

/// A peer with a shard API is preferred: the probe through peer_call
/// succeeds and requests go to the shard proxy, with no lease.
#[tokio::test(flavor = "multi_thread")]
async fn a_p2p_url_prefers_the_peers_shard_api_when_it_answers() {
    let bed = Bed::new().await;
    let leases = Arc::new(std::sync::Mutex::new(Vec::new()));
    let shard = fake_ollama(leases.clone());
    bed.serve_on_b(crate::ollama_proxy::SHARD_PROXY_PROTO, shard)
        .await;
    let lease_calls = bed
        .serve_on_b(crate::capacity_lease::CAPACITY_LEASE_PROTO, |_| async {
            Err("not expected".to_string())
        })
        .await;

    let peer = Arc::new(bed.peer().await);
    let (resolved, _handles) = within(
        "resolve",
        crate::ollama_proxy::resolve_inference_urls(&[format!("p2p://{}", bed.b.id)], &peer),
    )
    .await
    .unwrap();
    let resp = within(
        "a request through the shard proxy",
        reqwest::Client::new()
            .get(format!("{}/v1/models", resolved[0]))
            .send(),
    )
    .await
    .unwrap();
    assert_eq!(resp.text().await.unwrap(), "GET /v1/models ");
    assert_eq!(
        lease_calls.load(Ordering::SeqCst),
        0,
        "the shard API takes no lease"
    );
    // The probe and the request: two calls, neither with a lease.
    assert_eq!(leases.lock().unwrap().as_slice(), &[None, None]);
}

// ---------------------------------------------------------------------------
// dht_lookup
// ---------------------------------------------------------------------------

/// `p2p peers find`: a peer the daemon knows is found with its addresses,
/// none of them ending in its own `/p2p/<id>` (the CLI appends that).
#[tokio::test(flavor = "multi_thread")]
async fn peer_lookup_finds_a_known_peer_and_strips_only_its_own_suffix() {
    let bed = Bed::new().await;
    let reply = within(
        "find B",
        bed.rpc().await.dht_find_peer(&bed.b.id.to_base58(), 5),
    )
    .await
    .unwrap();
    assert!(reply.peer_found, "{reply:?}");
    assert!(!reply.peer_addrs.is_empty());
    let suffix = format!("/p2p/{}", bed.b.id);
    for a in &reply.peer_addrs {
        assert!(!a.ends_with(&suffix), "{a}");
        a.parse::<libp2p::Multiaddr>().expect("multiaddr text");
    }
    // A key lookup was not asked for, so its fields stay empty.
    assert!(reply.key.is_empty() && reply.peers.is_empty() && reply.record.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn peer_lookup_of_an_unknown_peer_is_not_found_within_the_budget() {
    let bed = Bed::new().await;
    let started = std::time::Instant::now();
    let reply = within(
        "find a stranger",
        bed.rpc()
            .await
            .dht_find_peer(&PeerId::random().to_base58(), 2),
    )
    .await
    .unwrap();
    assert!(
        !reply.peer_found && reply.peer_addrs.is_empty(),
        "{reply:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lookup_names_exactly_one_target() {
    let bed = Bed::new().await;
    let mut rpc = bed.rpc().await;
    for req in [
        kwaai_rpc::v1::DhtLookupRequest::default(),
        kwaai_rpc::v1::DhtLookupRequest {
            key: "_kwaai.vpk.nodes".into(),
            peer_id: bed.b.id.to_base58(),
            ..Default::default()
        },
    ] {
        let err = rpc
            .call(client_frame::Body::DhtLookup(req))
            .await
            .unwrap_err();
        assert_eq!(op_code(&err), ErrorCode::InvalidArgument, "{err}");
    }
    let err = rpc.dht_find_peer("not-a-peer", 1).await.unwrap_err();
    assert_eq!(op_code(&err), ErrorCode::InvalidArgument);
}

/// The revived key mode: a named peer that serves the hivemind DHT and does
/// not hold the key answers NOT_FOUND — a real answer, distinct from ERROR.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_lookup_reports_each_peer_asked() {
    let bed = Bed::new().await;
    let replies = within(
        "a key lookup",
        bed.rpc().await.call(client_frame::Body::DhtLookup(
            kwaai_rpc::v1::DhtLookupRequest {
                key: "_kwaai.vpk.nodes".into(),
                peers: vec![bed.b.id.to_base58()],
                timeout_secs: 5,
                ..Default::default()
            },
        )),
    )
    .await
    .unwrap();
    let reply = replies
        .into_iter()
        .find_map(|b| match b {
            server_frame::Body::DhtLookup(r) => Some(r),
            _ => None,
        })
        .expect("a DhtLookupReply");
    assert_eq!(reply.key, "_kwaai.vpk.nodes");
    assert_eq!(
        reply.key_id,
        hex::encode(crate::announce::dht_id("_kwaai.vpk.nodes"))
    );
    assert_eq!(reply.peers.len(), 1);
    assert_eq!(reply.peers[0].peer_id, bed.b.id.to_base58());
    assert_ne!(
        reply.peers[0].outcome,
        DhtLookupOutcome::Unspecified as i32,
        "{reply:?}"
    );
    assert!(reply.record.is_none() || reply.peers[0].outcome == DhtLookupOutcome::Found as i32);
}

/// Hostile peers sending megabyte values cannot overrun the frame: past the
/// budget a record keeps its metadata and loses its values.
#[test]
fn records_past_the_value_budget_keep_metadata_and_lose_values() {
    let big = DhtRecord {
        key_name: "k".into(),
        value: Some(kwaai_rpc::v1::DhtValueView {
            rendered: "x".repeat(3 * 1024 * 1024),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut budget = DHT_LOOKUP_VALUE_BUDGET_BYTES;
    let mut kept = 0;
    for _ in 0..16 {
        let r = within_budget(big.clone(), &mut budget);
        if r.value.is_some() {
            kept += 1;
        } else {
            assert!(r.values_truncated);
            assert_eq!(r.key_name, "k", "metadata survives");
        }
    }
    assert_eq!(kept, 2, "8 MiB holds two 3 MiB values");
}

// ---------------------------------------------------------------------------
// reputation: the daemon is the only writer
// ---------------------------------------------------------------------------

fn observation(ok: bool) -> crate::reputation::PeerObservation {
    crate::reputation::PeerObservation {
        timestamp_secs: crate::reputation::now_secs(),
        latency_ms: if ok { 40.0 } else { 900.0 },
        success: ok,
        observed_tps: None,
        claimed_tps: None,
        lease_outcome: None,
    }
}

/// `reputation list` and `reset` go through the daemon's one store, and the
/// reset reaches reputation.json — written by the daemon, not the client.
#[tokio::test(flavor = "multi_thread")]
async fn reputation_list_and_reset_go_through_the_daemons_store() {
    let bed = Bed::new().await;
    let store = crate::reputation::ReputationStore::shared();
    {
        let mut s = store.lock().unwrap();
        *s = crate::reputation::ReputationStore::default();
        for _ in 0..6 {
            s.record("12D3KooWgood", "good", observation(true));
        }
        s.record("12D3KooWbad", "bad", observation(false));
    }
    let mut rpc = bed.rpc().await;

    let peers = rpc.reputation_list().await.unwrap();
    let ids: Vec<_> = peers.iter().map(|p| p.peer_id.as_str()).collect();
    assert_eq!(ids, ["12D3KooWgood", "12D3KooWbad"], "highest score first");
    assert_eq!(peers[0].public_name, "good");
    assert_eq!(peers[0].sample_count, 6);
    assert_eq!(peers[0].tier, "VERIFIED");
    assert_eq!(peers[1].tier, "UNKNOWN");

    // A prefix, as the CLI has always accepted.
    assert_eq!(
        rpc.reputation_reset("12D3KooWba").await.unwrap().as_deref(),
        Some("12D3KooWbad")
    );
    assert_eq!(rpc.reputation_reset("nosuch").await.unwrap(), None);
    let err = rpc.reputation_reset("").await.unwrap_err();
    assert_eq!(op_code(&err), ErrorCode::InvalidArgument);

    // The daemon's view, and the file under this home, agree.
    let ids: Vec<_> = rpc
        .reputation_list()
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.peer_id)
        .collect();
    assert_eq!(ids, ["12D3KooWgood"]);
    let on_disk = crate::reputation::ReputationStore::load();
    assert!(on_disk.peer_record("12D3KooWbad").is_none());
    assert!(on_disk.peer_record("12D3KooWgood").is_some());
    assert!(crate::reputation::reputation_file().starts_with(bed.tmp.path()));
}

/// The race this replaced: a reset arriving while the daemon keeps
/// recording. Every writer goes through the shared store, so the reset holds
/// and no observation is lost — in memory or on disk.
#[tokio::test(flavor = "multi_thread")]
async fn a_reset_during_concurrent_recording_is_not_lost() {
    let bed = Bed::new().await;
    let store = crate::reputation::ReputationStore::shared();
    {
        let mut s = store.lock().unwrap();
        *s = crate::reputation::ReputationStore::default();
        s.record("victim", "v", observation(true));
    }

    // Daemon-side writers (the announce loop, ShardRun) recording while a
    // client resets over gRPC.
    let writers: Vec<_> = (0..4)
        .map(|w| {
            let store = store.clone();
            std::thread::spawn(move || {
                for _ in 0..25 {
                    store
                        .lock()
                        .unwrap()
                        .record(&format!("writer-{w}"), "w", observation(true));
                }
            })
        })
        .collect();
    let cleared = bed.rpc().await.reputation_reset("victim").await.unwrap();
    for w in writers {
        w.join().unwrap();
    }
    assert_eq!(cleared.as_deref(), Some("victim"));

    let check = |s: &crate::reputation::ReputationStore, what: &str| {
        assert!(
            s.peer_record("victim").is_none(),
            "{what}: the reset was undone"
        );
        for w in 0..4 {
            let n = s
                .peer_record(&format!("writer-{w}"))
                .map(|r| r.observations.len());
            assert_eq!(n, Some(25), "{what}: writer-{w} lost observations");
        }
    };
    check(&store.lock().unwrap(), "memory");
    check(
        &crate::reputation::ReputationStore::load(),
        "reputation.json",
    );
}

// ---------------------------------------------------------------------------
// vpk bench across two NATs, through the bootstrap relay
// ---------------------------------------------------------------------------

/// The bed's `vpk bench` node-f → node-g case, in one process: both nodes are
/// private and hold reservations on one public relay that is also their DHT
/// bootstrap. The daemon (f) has never met the Eve (g) and is given no address
/// for it. Loopback listeners are never tabled, so the only route the
/// daemon's routed dial can find is g's circuit through the relay, which is
/// the relay fallback the bed exercises across real NATs.
///
/// The bench itself is `vpk bench`'s: its corpus and queries, its storage
/// RPCs through the CLI's `GrpcPeer`, its sharded search, and its recall
/// against a local store holding the same corpus.
///
/// What this cannot show is real NAT behaviour (port mapping, hole-punch
/// timing over the internet). DCUtR may upgrade the connection to direct on
/// loopback, as it would where hole punching works; the test checks that the
/// first connection went through the relay either way.
#[tokio::test(flavor = "multi_thread")]
async fn vpk_bench_between_two_natted_nodes_through_a_relay_has_full_recall() {
    use crate::storage_rpc::*;
    use crate::vpk_bench::{gen_corpus, gen_query_vecs, search_sharded, EveShard};
    use kwaai_storage::{StorageDb, TenantManager, VectorStore};

    let _serial = TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let _env = EnvGuard::set(tmp.path());

    // The bootstrap relay: public, at an address it declares, as a relay
    // operator configures one.
    let relay_listen = format!("/ip4/127.0.0.1/tcp/{}", ephemeral_port());
    let relay = swarm_with(NetworkConfig {
        listen_addrs: vec![relay_listen.clone()],
        relay_server: true,
        external_addr: Some(relay_listen.clone()),
        ..NetworkConfig::for_tests()
    });
    let relay_addr = format!("{relay_listen}/p2p/{}", relay.id);

    // node-g (the Eve) and node-f (the daemon): private from the start, with
    // the relay as their only way in.
    let natted = || NetworkConfig {
        force_private: true,
        trusted_relays: vec![relay_addr.clone()],
        ..NetworkConfig::for_tests()
    };
    let g = swarm_with(natted());
    let f = swarm_with(natted());
    for (name, node) in [("g", &g), ("f", &f)] {
        within(&format!("{name}'s reservation on the relay"), async {
            loop {
                let addrs = node.handle.listen_addrs().await.unwrap_or_default();
                if addrs.iter().any(kwaai_p2p::is_circuit) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        within(
            &format!("{name} joins the DHT at the relay"),
            node.handle.connect_peer(&relay_addr),
        )
        .await
        .expect("dial the bootstrap");
    }

    let db = StorageDb::open(&tmp.path().join("eve")).expect("eve db");
    // Room for the 2048 MB tenant `vpk bench` asks each Eve for.
    let h = make_storage_rpc_handler(db, 4.0, g.id.to_base58());
    g.handle
        .add_unary_handler(STORAGE_PROTO, move |d| {
            let fut = h(d);
            async move { fut.await.map_err(|e| e.to_string()) }
        })
        .await
        .expect("g serves storage");

    let port = ephemeral_port();
    let grpc = spawn_on_tcp_port(KwaaiNetConfig::default(), port);
    grpc.attach_network(f.handle.clone()).await;
    let loc = Locator {
        home: tmp.path().to_path_buf(),
        port_override: Some(port),
    };
    let daemon = GrpcPeer::connect_with(&loc).await.expect("GrpcPeer");
    let my_peer_id = daemon.local_peer_id().await.expect("daemon id");
    assert_eq!(my_peer_id, f.id);

    let f_to_g = || async {
        f.handle
            .network_snapshot()
            .await
            .expect("snapshot")
            .peers
            .into_iter()
            .filter(|p| p.peer_id == g.id)
            .collect::<Vec<_>>()
    };
    assert!(f_to_g().await.is_empty(), "f must not have met g yet");

    // vpk bench's parameters at its smallest scale.
    let (n, dim, top_k, n_queries, batch) = (1000usize, 32usize, 10usize, 20usize, 250usize);
    let corpus = gen_corpus(0xdead_beef_cafe_u64, n, dim);
    let queries = gen_query_vecs(0xcafe_f00d_dead_u64, n_queries, dim);

    // The local reference.
    let local_db = StorageDb::open(&tmp.path().join("local")).expect("local db");
    let local_vs = VectorStore::new(local_db.clone());
    let local_tid = TenantManager::new(local_db)
        .create(&my_peer_id.to_base58(), 8192, Some("bench-local"), dim)
        .await
        .expect("local tenant")
        .tenant_id;
    for chunk in corpus.chunks(batch) {
        local_vs
            .upload(local_tid, chunk)
            .await
            .expect("local upload");
    }

    // The shard on g, created through the daemon's routed dial.
    let info = within(
        "create tenant on g through the relay",
        rpc_create_tenant(
            &daemon,
            &g.id,
            CreateTenantPayload {
                peer_id: my_peer_id.to_base58(),
                capacity_limit_mb: 2048,
                display_name: Some("bench-s0-0".into()),
                vector_dimension: dim,
            },
        ),
    )
    .await
    .expect("create tenant");

    // The first connection f made to g went through the relay: either it is
    // still the circuit, or DCUtR upgraded it from one.
    let conns = f_to_g().await;
    assert!(
        conns
            .iter()
            .any(|p| kwaai_p2p::is_circuit(&p.addr) || p.dcutr),
        "f reached g without the relay: {:?}",
        conns.iter().map(|p| (&p.addr, p.dcutr)).collect::<Vec<_>>()
    );

    // Let the path settle before the bulk traffic. A DCUtR success retires
    // the circuit it replaced (kwaai-p2p's `Dcutr` event arm), and a request
    // still in flight on that circuit is abandoned — UNAVAILABLE, "request
    // abandoned before a reply". On loopback the punch usually lands within
    // the first upload, which made this test flaky. Wait for the upgrade to
    // finish; if it has not come within the window, the punch is not
    // happening and the circuit carries the bench, which is also a pass.
    let settle = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < settle {
        let conns = f_to_g().await;
        if !conns.is_empty() && conns.iter().all(|p| !kwaai_p2p::is_circuit(&p.addr)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let shards = vec![EveShard {
        peer_id: g.id,
        tenant_id: info.tenant_id,
        client: Arc::new(tokio::sync::Mutex::new(daemon.clone())),
    }];
    for chunk in corpus.chunks(batch) {
        let uploaded = within(
            "upload to g",
            rpc_upload_vectors(&daemon, &g.id, info.tenant_id, chunk.to_vec()),
        )
        .await
        .expect("upload");
        assert_eq!(uploaded, chunk.len());
    }

    let mut recall_sum = 0.0f64;
    for q in &queries {
        let local: std::collections::HashSet<i64> = local_vs
            .search(local_tid, q, top_k)
            .await
            .expect("local search")
            .iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(local.len(), top_k);
        let remote = within("sharded search", search_sharded(&shards, q, top_k))
            .await
            .expect("sharded search");
        let hits = remote.iter().filter(|r| local.contains(&r.id)).count();
        recall_sum += hits as f64 / top_k as f64;
    }
    let recall_pct = recall_sum / n_queries as f64 * 100.0;
    assert_eq!(recall_pct, 100.0, "recall@{top_k} over {n_queries} queries");

    drop(grpc);
    drop(relay);
}
