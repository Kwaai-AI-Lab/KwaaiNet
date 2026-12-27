//! Characterization tests for the commands moving from the control socket to
//! gRPC (#316, T2): `status`, `node-health`, `p2p info`, `p2p peers list`,
//! `p2p peers connect` and `vpk discover`.
//!
//! The goldens under `tests/golden/` were captured from the control-socket
//! code paths at base `dda1eb7c4467dc28095c02c6d748020777be74ff` (the T1
//! branch head, refactor/daemon-peer-rpc-in-process), for the fixed inputs
//! built below. Each command renders into a [`Report`], so a golden holds
//! exactly what the user sees — stderr lines marked `[stderr] `.
//!
//! The fixtures are given in the shape the data source of the day produces
//! and pass through that source's conversion before rendering, so the goldens
//! pin the conversion as well as the layout. At base that was control-socket
//! bytes (IDENTIFY, LIST_PEERS); since the migration it is the daemon's gRPC
//! replies (`StatusReply`, `NetworkUpdate`, `StorageUpdate`) describing the
//! same network — and the goldens did not change.
//!
//! Where the gRPC path cannot reproduce the base output exactly, the
//! difference is a test of its own here, not an edited golden.
//!
//! Regenerate a golden only for a deliberate output change:
//! `KWAAINET_UPDATE_GOLDENS=1 cargo test -p kwaainet golden`, then review the
//! diff. The positive control — a changed line fails the comparison — is
//! [`a_changed_golden_line_fails`].

use std::path::PathBuf;

use crate::display::Report;

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
        .join(format!("{name}.txt"))
}

/// The first line on which `expected` and `actual` differ, if any.
pub(crate) fn first_difference(expected: &str, actual: &str) -> Option<(usize, String, String)> {
    let mut e = expected.lines();
    let mut a = actual.lines();
    let mut n = 1;
    loop {
        match (e.next(), a.next()) {
            (None, None) => {
                // Same lines; only a trailing newline can still differ.
                return (expected != actual)
                    .then(|| (n, format!("{expected:?}"), format!("{actual:?}")));
            }
            (x, y) if x == y => n += 1,
            (x, y) => {
                return Some((
                    n,
                    x.unwrap_or("<end of golden>").to_string(),
                    y.unwrap_or("<end of output>").to_string(),
                ))
            }
        }
    }
}

/// Compare `actual` with the golden called `name`.
pub(crate) fn assert_golden(name: &str, actual: &str) {
    let path = golden_path(name);
    if std::env::var_os("KWAAINET_UPDATE_GOLDENS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("golden {} unreadable: {e}", path.display()));
    if let Some((line, want, got)) = first_difference(&expected, actual) {
        panic!(
            "output differs from golden {} at line {line}\n  golden: {want}\n  output: {got}\n\
             full output:\n{actual}",
            path.display()
        );
    }
}

pub(crate) fn assert_report(name: &str, r: &Report) {
    assert_golden(name, &r.transcript());
}

/// Mask what changes from run to run — PIDs, uptime, CPU, memory, peer
/// counts and timestamps — so output from a live server compares with a
/// golden. Matching is by line label, so a masked value can never hide a
/// change anywhere else on the line.
pub(crate) fn mask(text: &str) -> String {
    const LABELS: &[&str] = &[
        "PID:",
        "Uptime:",
        "CPU:",
        "Memory:",
        "connected peers :",
        "peer ID         :",
    ];
    let mut out = String::new();
    for line in text.lines() {
        let mut masked = line.to_string();
        for label in LABELS {
            if let Some(i) = masked.find(label) {
                masked = format!("{}{} <masked>", &masked[..i], label);
            }
        }
        if masked.starts_with('{') {
            masked = mask_json(&masked);
        }
        out.push_str(&masked);
        out.push('\n');
    }
    out
}

fn mask_json(line: &str) -> String {
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(line) else {
        return line.to_string();
    };
    if let Some(obj) = v.as_object_mut() {
        for key in [
            "pid",
            "uptime_secs",
            "cpu_percent",
            "memory_mb",
            "shard_pid",
        ] {
            if let Some(x) = obj.get_mut(key) {
                if !x.is_null() {
                    *x = serde_json::Value::String("<masked>".into());
                }
            }
        }
    }
    v.to_string()
}

/// Fixed peer ids: deterministic keys, so the goldens never move.
pub(crate) fn peer(n: u8) -> libp2p::PeerId {
    let mut seed = [0u8; 32];
    seed[0] = n;
    libp2p::identity::Keypair::ed25519_from_bytes(seed)
        .expect("32-byte seed")
        .public()
        .to_peer_id()
}

#[test]
fn a_changed_golden_line_fails() {
    // Positive control for every golden below: take a real golden, change
    // one line, and the comparison must report exactly that line.
    let golden = std::fs::read_to_string(golden_path("status_running")).unwrap();
    let changed = golden.replacen("Running", "Runnin", 1);
    assert_ne!(golden, changed, "the control must actually change a line");
    let (line, _, got) = first_difference(&golden, &changed).expect("a difference");
    assert!(got.contains("Runnin"), "line {line}: {got}");

    // A dropped or added line is a difference too, as is a trailing newline.
    let dropped: String = golden.lines().skip(1).map(|l| format!("{l}\n")).collect();
    assert!(first_difference(&golden, &dropped).is_some());
    assert!(first_difference(&golden, &format!("{golden}x\n")).is_some());
    assert!(first_difference(&golden, golden.trim_end()).is_some());
    assert!(first_difference(&golden, &golden).is_none());

    let caught = std::panic::catch_unwind(|| assert_golden("status_running", &changed));
    assert!(
        std::env::var_os("KWAAINET_UPDATE_GOLDENS").is_some() || caught.is_err(),
        "assert_golden accepted a changed line"
    );
}

#[test]
fn masking_hides_only_the_changing_fields() {
    let text = "  🔢 PID:     4242\n  ⏱️  Uptime:  1h 2m 3s\n  🟢 Status:  Running\n";
    let m = mask(text);
    assert!(!m.contains("4242") && !m.contains("1h 2m"), "{m}");
    assert!(m.contains("🟢 Status:  Running"), "{m}");

    let json = r#"{"running":true,"pid":7,"uptime_secs":3,"cpu_percent":0.5,"memory_mb":9.0,"shard_running":false,"shard_pid":null}"#;
    let m = mask(json);
    assert!(
        m.contains(r#""running":true"#) && m.contains(r#""shard_pid":null"#),
        "{m}"
    );
    assert!(!m.contains(":7,") && !m.contains("9.0"), "{m}");
}

// ---------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------

mod status {
    use super::*;
    use crate::status_cmd::{
        render_status_json, render_status_text, status_view_from_reply, StatusView, StorageLine,
    };

    pub(crate) fn running() -> StatusView {
        StatusView {
            running: true,
            pid: Some(4242),
            uptime_secs: Some(90_061),
            cpu_percent: Some(12.345),
            memory_mb: Some(512.4),
            shard_running: true,
            shard_pid: Some(4343),
            storage: Some(StorageLine {
                running: true,
                pid: 4444,
                port: 7432,
            }),
        }
    }

    pub(crate) fn stopped() -> StatusView {
        StatusView::default()
    }

    #[test]
    fn running_text() {
        assert_report("status_running", &render_status_text(&running()));
    }

    #[test]
    fn running_without_resource_figures_text() {
        let v = StatusView {
            uptime_secs: None,
            cpu_percent: None,
            memory_mb: None,
            shard_running: false,
            shard_pid: None,
            storage: Some(StorageLine {
                running: false,
                pid: 0,
                port: 7432,
            }),
            ..running()
        };
        assert_report("status_running_partial", &render_status_text(&v));
    }

    #[test]
    fn stopped_text() {
        assert_report("status_stopped", &render_status_text(&stopped()));
    }

    /// The daemon's reply for the `running()` fixture.
    fn reply() -> kwaai_rpc::v1::StatusReply {
        kwaai_rpc::v1::StatusReply {
            uptime_secs: 90_061,
            pid: 4242,
            resources: Some(kwaai_rpc::v1::ProcessResources {
                cpu_percent: 12.345,
                memory_mb: 512.4,
            }),
            peer_id: peer(1).to_base58(),
            ..Default::default()
        }
    }

    /// The local half `status` still reads from PID files.
    fn with_children(mut v: StatusView) -> StatusView {
        let r = running();
        v.shard_running = r.shard_running;
        v.shard_pid = r.shard_pid;
        v.storage = r.storage;
        v
    }

    #[test]
    fn running_text_from_the_daemon() {
        let v = with_children(status_view_from_reply(Some(&reply())));
        assert_eq!(v, running());
        assert_report("status_running", &render_status_text(&v));
    }

    #[test]
    fn stopped_text_with_no_daemon() {
        let v = status_view_from_reply(None);
        assert_report("status_stopped", &render_status_text(&v));
    }

    #[test]
    fn an_old_daemon_reports_unknown_pid_and_resources() {
        // No pid and no resources on the wire: shown as the PID file's
        // absence always was (0) and "n/a", never as a measured zero.
        let old = kwaai_rpc::v1::StatusReply {
            uptime_secs: 90_061,
            ..Default::default()
        };
        let v = status_view_from_reply(Some(&old));
        assert_eq!(v.pid, None);
        assert_eq!(v.cpu_percent, None);
        assert_eq!(v.memory_mb, None);
        let text = render_status_text(&v).transcript();
        assert!(text.contains("PID:     0\n"), "{text}");
        assert!(text.contains("CPU:     n/a\n"), "{text}");
    }

    #[test]
    fn json() {
        let v = with_children(status_view_from_reply(Some(&reply())));
        let both = format!(
            "{}\n{}\n",
            render_status_json(&v),
            render_status_json(&status_view_from_reply(None))
        );
        assert_golden("status_json", &both);
    }
}

// ---------------------------------------------------------------------------
// node-health
// ---------------------------------------------------------------------------

mod node_health {
    use super::*;
    use crate::status_cmd::{node_health_p2p, render_node_health, NodeHealthView};

    #[test]
    fn healthy() {
        // Seven live connections and our own id, as the daemon reports them.
        let update = kwaai_rpc::v1::NetworkUpdate {
            self_status: Some(kwaai_rpc::v1::SelfStatus {
                peer_id: peer(1).to_base58(),
                ..Default::default()
            }),
            connected: vec![kwaai_rpc::v1::ConnectedPeer::default(); 7],
            ..Default::default()
        };
        let v = NodeHealthView {
            daemon_running: true,
            // The control socket's IDENTIFY gave the peer id as hex of its
            // bytes, and node-health has always printed it that way.
            p2p: Some(node_health_p2p(&update)),
            ollama_port: 11434,
            ollama_models: Some(3),
            ollama_manage: true,
        };
        assert_report("node_health_up", &render_node_health(&v));
    }

    #[test]
    fn down() {
        let v = NodeHealthView {
            daemon_running: false,
            p2p: None,
            ollama_port: 11434,
            ollama_models: None,
            ollama_manage: false,
        };
        assert_report("node_health_down", &render_node_health(&v));
    }
}

// ---------------------------------------------------------------------------
// p2p info / peers list / peers connect
// ---------------------------------------------------------------------------

mod p2p {
    use super::*;
    use crate::p2p_cmd::*;
    use libp2p::Multiaddr;

    pub(crate) fn listen_addrs() -> Vec<Multiaddr> {
        vec![
            "/ip4/203.0.113.7/tcp/8080".parse().unwrap(),
            format!("/ip4/198.51.100.2/tcp/4001/p2p/{}/p2p-circuit", peer(9))
                .parse()
                .unwrap(),
            "/ip6/2001:db8::7/udp/8080/quic-v1".parse().unwrap(),
        ]
    }

    /// A `NetworkUpdate` whose own status lists `listen`, with the observed
    /// and relay addresses `p2p info` never showed set too, so a mapping
    /// that picked them up would change the golden.
    fn update_listening(listen: &[Multiaddr]) -> kwaai_rpc::v1::NetworkUpdate {
        kwaai_rpc::v1::NetworkUpdate {
            self_status: Some(kwaai_rpc::v1::SelfStatus {
                peer_id: peer(1).to_base58(),
                listen_addrs: listen.iter().map(|a| a.to_string()).collect(),
                observed_addrs: vec!["/ip4/203.0.113.99/tcp/1".into()],
                relay_addrs: vec!["/ip4/203.0.113.98/tcp/1/p2p-circuit".into()],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn info_mixed() {
        let v = info_view_from_network(&update_listening(&listen_addrs()), Some("auto".into()));
        assert_report("p2p_info_mixed", &render_info(&v));
    }

    #[test]
    fn info_no_addresses() {
        let v = info_view_from_network(&update_listening(&[]), None);
        assert_report("p2p_info_empty", &render_info(&v));
    }

    /// The connections the peers-list goldens describe: (peer, addr).
    pub(crate) fn connections() -> Vec<(libp2p::PeerId, Multiaddr)> {
        vec![
            (peer(5), "/ip4/192.0.2.5/tcp/8080".parse().unwrap()),
            (
                peer(4),
                format!("/ip4/198.51.100.2/tcp/4001/p2p/{}/p2p-circuit", peer(9))
                    .parse()
                    .unwrap(),
            ),
            (peer(2), "/ip4/192.0.2.2/tcp/8080".parse().unwrap()),
            (peer(3), "/ip4/192.0.2.3/udp/8080/quic-v1".parse().unwrap()),
            // A second connection to the same peer, relayed.
            (
                peer(5),
                format!("/ip4/198.51.100.2/tcp/4001/p2p/{}/p2p-circuit", peer(9))
                    .parse()
                    .unwrap(),
            ),
        ]
    }

    pub(crate) fn bootstraps() -> std::collections::HashSet<libp2p::PeerId> {
        [peer(2)].into_iter().collect()
    }

    pub(crate) fn trusted_relays() -> std::collections::HashSet<libp2p::PeerId> {
        [peer(3)].into_iter().collect()
    }

    /// The connections as the daemon's Network op reports them, in its own
    /// (different) order: the renderer's sort must not depend on it.
    pub(crate) fn network() -> kwaai_rpc::v1::NetworkUpdate {
        let (b, t) = (bootstraps(), trusted_relays());
        let mut connected: Vec<kwaai_rpc::v1::ConnectedPeer> = connections()
            .into_iter()
            .map(|(p, a)| kwaai_rpc::v1::ConnectedPeer {
                peer_id: p.to_base58(),
                addr: a.to_string(),
                is_bootstrap: b.contains(&p),
                is_trusted_relay: t.contains(&p),
                direction: "outbound".into(),
                ..Default::default()
            })
            .collect();
        connected.reverse();
        kwaai_rpc::v1::NetworkUpdate {
            connected,
            ..Default::default()
        }
    }

    #[test]
    fn peers_list() {
        let rows = rows_from_network(&network());
        assert_report("p2p_peers_list", &render_peers_list(rows));
    }

    #[test]
    fn peers_list_from_an_empty_network() {
        let rows = rows_from_network(&kwaai_rpc::v1::NetworkUpdate::default());
        assert_report("p2p_peers_list_empty", &render_peers_list(rows));
    }

    #[test]
    fn a_peer_dial_reports_the_connection_it_made() {
        // `--peer` used to print the address its own DHT lookup picked; the
        // daemon now does the lookup, so the line shows the connection the
        // dial produced, `/p2p/<peer>`-terminated like the old one.
        let target = peer(2);
        assert_eq!(
            dialled_addr(Some(&network()), &target),
            format!("/ip4/192.0.2.2/tcp/8080/p2p/{target}")
        );
        // A relayed connection keeps its circuit and names the destination.
        assert_eq!(
            dialled_addr(Some(&network()), &peer(4)),
            format!(
                "/ip4/198.51.100.2/tcp/4001/p2p/{}/p2p-circuit/p2p/{}",
                peer(9),
                peer(4)
            )
        );
        // No connection to show: what the daemon was asked to dial.
        assert_eq!(dialled_addr(None, &target), format!("/p2p/{target}"));
        assert_eq!(
            dialled_addr(Some(&network()), &peer(8)),
            format!("/p2p/{}", peer(8))
        );
    }

    #[test]
    fn peers_list_empty() {
        assert_report("p2p_peers_list_empty", &render_peers_list(Vec::new()));
    }

    fn dialled() -> ConnectView {
        ConnectView {
            dest_peer: peer(2).to_string(),
            multiaddr: format!("/ip4/192.0.2.2/tcp/8080/p2p/{}", peer(2)),
            dial: Ok(()),
            hello: None,
        }
    }

    #[test]
    fn connect_without_message() {
        assert_report("p2p_connect_ok", &render_connect(&dialled()));
    }

    #[test]
    fn connect_with_message() {
        let mut v = dialled();
        v.hello = Some(Ok(b"hi back".to_vec()));
        let mut binary = dialled();
        binary.hello = Some(Ok((0u8..80).collect()));
        let mut failed = dialled();
        failed.hello = Some(Err("stream reset".into()));
        let text = format!(
            "{}{}{}",
            render_connect(&v).transcript(),
            render_connect(&binary).transcript(),
            render_connect(&failed).transcript()
        );
        assert_golden("p2p_connect_hello", &text);
    }

    #[test]
    fn connect_dial_failure() {
        let mut v = dialled();
        v.dial = Err("dial failed: no addresses".into());
        assert_report("p2p_connect_failed", &render_connect(&v));
    }

    #[test]
    fn connect_rejected_input() {
        let text = format!(
            "{}{}",
            render_connect_rejected("--addr rejected: parse --addr as multiaddr").transcript(),
            render_connect_rejected("--peer is not a valid base58 peer ID: bad").transcript(),
        );
        assert_golden("p2p_connect_rejected", &text);
    }
}

// ---------------------------------------------------------------------------
// vpk discover
// ---------------------------------------------------------------------------

mod vpk_discover {
    use super::*;
    use crate::vpk::*;

    fn entry(name: &str, peer_id: &str, tenants: u32) -> VpkNodeEntry {
        VpkNodeEntry {
            peer_id: peer_id.to_string(),
            mode: "eve".to_string(),
            capacity_gb: 250.0,
            tenant_count: tenants,
            vpk_version: "0.3.1".to_string(),
            public_name: name.to_string(),
        }
    }

    /// Sorted by name then peer id: the order the daemon's StorageDiscovery
    /// op reports in. The base CLI printed DHT order, which for these
    /// fixtures is the same order; on a live network the gRPC path is sorted
    /// where the control-socket path was not.
    pub(crate) fn found() -> Vec<(VpkNodeEntry, RelayStatus)> {
        vec![
            (
                entry("alpha", &peer(6).to_string(), 2),
                RelayStatus::Reachable {
                    tenant_count: 2,
                    gb_free: 120.25,
                },
            ),
            (
                entry("bravo", &peer(7).to_string(), 0),
                RelayStatus::Unreachable,
            ),
            (
                entry("charlie", "not-a-peer-id", 1),
                RelayStatus::InvalidPeerId,
            ),
            (
                VpkNodeEntry {
                    vpk_version: "unknown".into(),
                    ..entry("unknown", "unknown", 0)
                },
                RelayStatus::NoPeerId,
            ),
        ]
    }

    /// `found()` as the daemon's resolved StorageUpdate carries it.
    fn wire() -> Vec<kwaai_rpc::v1::StoragePeer> {
        use kwaai_rpc::v1::StorageReachability as R;
        found()
            .into_iter()
            .map(|(e, status)| {
                let (reachability, free) = match status {
                    RelayStatus::Reachable { gb_free, .. } => (R::Reachable, gb_free),
                    // The daemon probes an unparseable id too, and it fails.
                    _ => (R::Unreachable, 0.0),
                };
                kwaai_rpc::v1::StoragePeer {
                    peer_id: e.peer_id,
                    public_name: e.public_name,
                    mode: e.mode,
                    vpk_version: e.vpk_version,
                    capacity_gb: e.capacity_gb,
                    tenant_count: e.tenant_count,
                    reachability: reachability as i32,
                    capacity_gb_free: free,
                    ..Default::default()
                }
            })
            .collect()
    }

    #[test]
    fn text() {
        let probed: Vec<_> = wire().iter().map(probed_from_wire).collect();
        assert_eq!(probed, found());
        let mut r = render_discover_header();
        let body = render_discover(&probed);
        let text = format!("{}{}", r.transcript(), body.transcript());
        assert_golden("vpk_discover", &text);
        r = render_discover(&[]);
        assert_report("vpk_discover_empty", &r);
    }

    #[test]
    fn json() {
        let entries: Vec<VpkNodeEntry> = wire().iter().map(entry_from_wire).collect();
        let text = format!(
            "{}\n{}\n",
            render_discover_json(&entries),
            render_discover_json(&[])
        );
        assert_golden("vpk_discover_json", &text);
    }
}

// ---------------------------------------------------------------------------
// shard chain / shard gap (#316 T3)
// ---------------------------------------------------------------------------
//
// These two commands moved from the CLI's own DHT reads to the daemon's
// `BlockCoverage` op. Their output was compared byte for byte, old binary
// against new, on a three-node bed (full coverage, an oversized
// `--total-blocks`, an empty prefix, and `shard gap`); the goldens below were
// generated from the gRPC-side renderers after that comparison and pin the
// layout from here on. They are not captures from the control-socket code.

mod shard {
    use super::*;
    use crate::shard_client::{entry_from_peer, render_chain, render_gap};
    use kwaai_rpc::v1::BlockPeer;

    fn block_peer(n: u8, start: u32, end: u32, name: &str, tier: &str) -> BlockPeer {
        BlockPeer {
            peer_id: peer(n).to_base58(),
            start_block: start,
            end_block: end,
            public_name: name.into(),
            throughput: 12.5,
            trust_score: if tier.is_empty() { 0.0 } else { 0.9 },
            trust_tier: tier.into(),
            ..Default::default()
        }
    }

    /// Two servers covering 32 blocks between them; one has no trust tier
    /// (reputation off) and a name long enough to be truncated.
    fn covering() -> Vec<BlockPeer> {
        vec![
            block_peer(2, 0, 16, "alpha", "Verified"),
            block_peer(3, 16, 32, "bravo-with-a-very-long-public-name", ""),
        ]
    }

    #[test]
    fn chain_full_coverage() {
        assert_report("shard_chain_full", &render_chain(&covering(), 32));
    }

    #[test]
    fn chain_with_more_blocks_than_served_reports_the_gap() {
        assert_report("shard_chain_oversized", &render_chain(&covering(), 40));
    }

    #[test]
    fn chain_with_a_hole_in_the_middle() {
        let peers = vec![
            block_peer(2, 0, 10, "alpha", "Verified"),
            block_peer(3, 20, 32, "bravo", "Known"),
        ];
        assert_report("shard_chain_gap", &render_chain(&peers, 32));
    }

    #[test]
    fn chain_with_no_servers() {
        assert_report("shard_chain_empty", &render_chain(&[], 32));
    }

    /// Out-of-range blocks are clamped, not a panic.
    #[test]
    fn chain_clamps_a_range_past_the_total() {
        let peers = vec![block_peer(2, 8, 64, "alpha", "")];
        let text = render_chain(&peers, 16).transcript();
        assert!(text.contains("8/16 blocks covered"), "{text}");
    }

    fn chain_entries(peers: &[BlockPeer]) -> Vec<crate::shard_cmd::BlockServerEntry> {
        peers.iter().filter_map(entry_from_peer).collect()
    }

    #[test]
    fn gap_first_node_on_the_network() {
        // Only ourselves in the DHT: not counted as another node.
        let chain = chain_entries(&[block_peer(1, 0, 16, "me", "")]);
        assert_report("shard_gap_first", &render_gap(&chain, &peer(1), 32, 16));
    }

    #[test]
    fn gap_fills_a_genuine_gap() {
        let chain = chain_entries(&[block_peer(2, 0, 16, "alpha", "Verified")]);
        assert_report("shard_gap_genuine", &render_gap(&chain, &peer(1), 32, 16));
    }

    #[test]
    fn gap_joins_as_redundant_when_covered() {
        let chain = chain_entries(&covering());
        assert_report("shard_gap_redundant", &render_gap(&chain, &peer(1), 32, 16));
    }

    /// The wire form keeps what routing needs; a bad peer id is dropped.
    #[test]
    fn coverage_peers_become_routing_entries() {
        let mut p = block_peer(2, 4, 8, "alpha", "Verified");
        p.dial_addrs = vec!["/ip4/192.0.2.2/tcp/8080".into(), "not an addr".into()];
        let e = entry_from_peer(&p).expect("valid peer");
        assert_eq!(e.peer_id, peer(2));
        assert_eq!((e.start_block, e.end_block), (4, 8));
        assert_eq!(e.trust_score, Some(0.9));
        assert_eq!(e.dial_addrs.len(), 1);
        let untiered = entry_from_peer(&block_peer(3, 0, 1, "b", "")).unwrap();
        assert_eq!(untiered.trust_score, None);
        p.peer_id = "not-a-peer-id".into();
        assert!(entry_from_peer(&p).is_none());
    }
}
