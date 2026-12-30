//! Dial backoff through the full service: a backed-off peer gets one routed
//! dial and one lookup per window, and the backoff refuses no other dial.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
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

/// A TCP port that accepts and drops every connection, counting them: each
/// dial to it is one accept, and fails at the handshake.
fn counting_dead_end() -> (Multiaddr, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("local addr").port();
    let count = Arc::new(AtomicUsize::new(0));
    let counter = count.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (format!("/ip4/127.0.0.1/tcp/{port}").parse().unwrap(), count)
}

/// The accept count once in-flight dials have landed.
async fn settled(count: &AtomicUsize) -> usize {
    tokio::time::sleep(Duration::from_millis(500)).await;
    count.load(Ordering::SeqCst)
}

/// The accept count once it has held still for a second: the opening burst
/// sets off dials of its own (kad's lookup) that land after it answers.
async fn quiescent(count: &AtomicUsize) -> usize {
    let deadline = tokio::time::Instant::now() + TEST_TIMEOUT;
    let mut last = count.load(Ordering::SeqCst);
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let now = count.load(Ordering::SeqCst);
        if now == last {
            return now;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "dials never settled"
        );
        last = now;
    }
}

#[tokio::test]
async fn routed_requests_in_a_backoff_window_do_not_dial_again() {
    let (a, _a_task, _) = spawn_isolated();
    let (b, _b_task, b_id) = spawn_isolated();
    let b_addr = first_listen_addr(&b).await;
    let (dead, accepts) = counting_dead_end();

    a.add_kad_address(b_id, dead.clone())
        .await
        .expect("seed the dead end");
    let bare = format!("/p2p/{b_id}");
    within(
        "the routed connect that opens the window",
        a.connect_peer(&bare),
    )
    .await
    .expect_err("the dead end drops every connection");
    let opened = quiescent(&accepts).await;
    assert!(opened >= 1, "the harness saw no dial at all");

    for n in 0..4 {
        let err = within("a routed request in the window", a.connect_peer(&bare))
            .await
            .expect_err("the window's dial is spent");
        assert!(err.to_string().contains("suppressed"), "request {n}: {err}");
    }
    // Re-supplying the address the window already tried is not new evidence.
    let err = within(
        "a connect re-supplying the tried address",
        a.connect_peer_with_addrs(b_id, vec![dead]),
    )
    .await
    .expect_err("no dial on an address this window tried");
    assert!(err.to_string().contains("suppressed"), "{err}");
    assert_eq!(
        settled(&accepts).await,
        opened,
        "a request in the backoff window dialed again"
    );

    // An address the window has not tried is new evidence and gets a dial.
    let reached = within(
        "the connect with a new address",
        a.connect_peer_with_addrs(b_id, vec![b_addr]),
    )
    .await
    .expect("an untried address must get its dial");
    assert_eq!(reached, b_id);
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
    let (dead, _accepts) = counting_dead_end();

    a.add_kad_address(b_id, dead)
        .await
        .expect("seed the dead end");
    let bare = format!("/p2p/{b_id}");
    within(
        "the routed connect that opens the window",
        a.connect_peer(&bare),
    )
    .await
    .expect_err("the dead end drops every connection");
    let suppressed = within("a request in the window", a.connect_peer(&bare))
        .await
        .expect_err("in backoff");
    assert!(
        suppressed.to_string().contains("suppressed"),
        "{suppressed}"
    );

    // B reaches A on its own, then leaves.
    within("B dials A", b.connect_peer(&format!("{a_addr}/p2p/{a_id}")))
        .await
        .expect("B reaches A");
    let deadline = tokio::time::Instant::now() + TEST_TIMEOUT;
    while !connected(&a, b_id).await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "A never saw B arrive"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    b.disconnect_peer(a_id).await.expect("disconnect");
    while connected(&a, b_id).await {
        assert!(tokio::time::Instant::now() < deadline, "close never landed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Forget every address A holds for B (the dead end, and the listen address
    // identify taught it), so no untried address can let a dial through: only
    // the cleared window decides what the next request does.
    a.drop_routing_entry(b_id)
        .await
        .expect("drop B's routing entry");
    let candidates = a.dial_candidates(b_id).await.expect("dial_candidates");
    assert!(candidates.is_empty(), "A still holds {candidates:?}");

    // Proven alive, so a routed request is no longer held back: with no
    // address it buys a fresh lookup, which an isolated A cannot complete.
    let err = within("the routed connect", a.connect_peer(&bare))
        .await
        .expect_err("A has no way to reach B");
    let text = err.to_string();
    assert!(!text.contains("suppressed"), "still in backoff: {text}");
    assert!(
        text.contains("not found in DHT"),
        "the request did not run its lookup: {text}"
    );
}

#[tokio::test]
async fn an_address_that_failed_without_blame_is_not_redialed_in_the_window() {
    let (a, _a_task, _) = spawn_isolated();
    let (_b, _b_task, b_id) = spawn_isolated();
    let (c, _c_task, _) = spawn_isolated();
    let c_addr = first_listen_addr(&c).await;
    let (dead, _accepts) = counting_dead_end();

    a.add_kad_address(b_id, dead)
        .await
        .expect("seed the dead end");
    within(
        "the routed connect that opens the window",
        a.connect_peer(&format!("/p2p/{b_id}")),
    )
    .await
    .expect_err("the dead end drops every connection");

    // C answers on its address as itself: WrongPeerId says nothing about B,
    // as a relay's resource-limit refusal does not.
    let first = within(
        "the connect on an untried address",
        a.connect_peer_with_addrs(b_id, vec![c_addr.clone()]),
    )
    .await
    .expect_err("C is not B");
    assert!(!first.to_string().contains("suppressed"), "{first}");
    for n in 0..3 {
        let again = within(
            "the same address again",
            a.connect_peer_with_addrs(b_id, vec![c_addr.clone()]),
        )
        .await
        .expect_err("C is still not B");
        assert!(
            again.to_string().contains("suppressed"),
            "request {n} re-dialed an address this window tried: {again}"
        );
    }
}
