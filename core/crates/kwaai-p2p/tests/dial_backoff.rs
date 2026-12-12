//! Dial backoff through the full service: a backed-off peer gets one routed
//! dial and one lookup per window, and the backoff refuses no other dial.

use std::time::Duration;

use kwaai_p2p::{Multiaddr, NetworkConfig, NetworkHandle, NetworkService, PeerId};
use libp2p::identity::Keypair;

const TEST_TIMEOUT: Duration = Duration::from_secs(20);

/// A loopback service whose only bootstrap is a port nothing listens on.
fn spawn_isolated() -> (NetworkHandle, tokio::task::JoinHandle<()>, PeerId) {
    let keypair = Keypair::generate_ed25519();
    let peer_id = keypair.public().to_peer_id();
    let mut config = NetworkConfig::for_tests();
    config.initial_peers = vec![
        "/ip4/127.0.0.1/tcp/1/p2p/12D3KooWDpJ7As7BWAwRMfu1VU2WCqNjvq387JEYKDBj4kx6nXTN".to_string(),
    ];
    let (handle, task) = NetworkService::spawn(config, keypair).expect("service should start");
    (handle, task, peer_id)
}

async fn first_listen_addr(handle: &NetworkHandle) -> Multiaddr {
    let deadline = tokio::time::Instant::now() + TEST_TIMEOUT;
    loop {
        if let Some(addr) = handle
            .listen_addrs()
            .await
            .ok()
            .and_then(|a| a.into_iter().next())
        {
            return addr;
        }
        assert!(tokio::time::Instant::now() < deadline, "no listen address");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn within<T>(what: &str, f: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(TEST_TIMEOUT, f)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for: {what}"))
}

#[tokio::test]
async fn a_peer_the_dht_could_not_find_is_not_looked_up_again() {
    let (a, _task, _) = spawn_isolated();
    let ghost = PeerId::random();
    let bare = format!("/p2p/{ghost}");

    let first = within("the first lookup", a.connect_peer(&bare))
        .await
        .expect_err("nothing can reach a random peer");
    assert!(
        !first.to_string().contains("suppressed"),
        "the first request must run the lookup: {first}"
    );

    let second = within("the backed-off request", a.connect_peer(&bare))
        .await
        .expect_err("still unreachable");
    assert!(
        second.to_string().contains("suppressed"),
        "a peer in backoff must not buy another lookup: {second}"
    );
}

async fn connected(handle: &NetworkHandle, peer: PeerId) -> bool {
    handle
        .list_peers()
        .await
        .expect("list_peers")
        .iter()
        .any(|p| p.peer_id == peer)
}

/// Whether `handle` holds a connection *it* dialed to `peer`.
async fn dialed_out(handle: &NetworkHandle, peer: PeerId) -> bool {
    handle
        .list_peers()
        .await
        .expect("list_peers")
        .iter()
        .any(|p| p.peer_id == peer && p.direction == kwaai_p2p::Direction::Outbound)
}

/// Put `peer` in A's routed backoff with its window's dial and lookup spent:
/// a routed connect whose only address is a port nothing listens on, then
/// file its real address in A's routing table.
async fn back_off_then_table(a: &NetworkHandle, peer: PeerId, real: Multiaddr) {
    a.add_kad_address(peer, "/ip4/127.0.0.1/tcp/1".parse().unwrap())
        .await
        .expect("seed the dead address");
    within(
        "the failing routed connect",
        a.connect_peer(&format!("/p2p/{peer}")),
    )
    .await
    .expect_err("nothing listens on port 1");
    a.add_kad_address(peer, real)
        .await
        .expect("seed the real address");
}

#[tokio::test]
async fn routed_requests_in_a_backoff_window_do_not_dial_again() {
    let (a, _a_task, _) = spawn_isolated();
    let (b, _b_task, b_id) = spawn_isolated();
    let b_addr = first_listen_addr(&b).await;
    back_off_then_table(&a, b_id, b_addr.clone()).await;

    // B's real address is in the table now, so any dial would connect.
    let bare = format!("/p2p/{b_id}");
    for n in 0..4 {
        let err = within("a routed request in the window", a.connect_peer(&bare))
            .await
            .expect_err("the window's dial is spent");
        assert!(err.to_string().contains("suppressed"), "request {n}: {err}");
    }
    assert!(
        !connected(&a, b_id).await,
        "a request in the backoff window dialed B"
    );

    // Positive control: addresses the caller supplies are new evidence and get a dial.
    let connected_to = within(
        "the connect with supplied addresses",
        a.connect_peer_with_addrs(b_id, vec![b_addr]),
    )
    .await
    .expect("supplied addresses must get their dial");
    assert_eq!(connected_to, b_id);
}

#[tokio::test]
async fn a_routed_backoff_refuses_no_other_dial() {
    let (a, _a_task, _) = spawn_isolated();
    let (b, _b_task, b_id) = spawn_isolated();
    let b_addr = first_listen_addr(&b).await;
    back_off_then_table(&a, b_id, b_addr.clone()).await;

    // kad's walk dials B from the routing table; the routed backoff is no gate on it.
    a.bootstrap(vec![]).await.expect("bootstrap starts");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !dialed_out(&a, b_id).await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "a walk dial was held back by the routed backoff"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn an_inbound_connection_clears_the_backoff() {
    let (a, _a_task, a_id) = spawn_isolated();
    let (b, _b_task, b_id) = spawn_isolated();
    let a_addr = first_listen_addr(&a).await;
    let b_addr = first_listen_addr(&b).await;
    back_off_then_table(&a, b_id, b_addr).await;

    // B reaches A on its own, then leaves.
    within("B dials A", b.connect_peer(&format!("{a_addr}/p2p/{a_id}")))
        .await
        .expect("B reaches A");
    b.disconnect_peer(a_id).await.expect("disconnect");
    let deadline = tokio::time::Instant::now() + TEST_TIMEOUT;
    while connected(&a, b_id).await {
        assert!(tokio::time::Instant::now() < deadline, "close never landed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Proven alive, so a routed request dials B again.
    let reached = within(
        "the routed connect",
        a.connect_peer(&format!("/p2p/{b_id}")),
    )
    .await
    .expect("the backoff ended when B connected in");
    assert_eq!(reached, b_id);
}
