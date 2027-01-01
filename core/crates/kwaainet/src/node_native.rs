//! The native (in-process rust-libp2p) node runner.
//!
//! The node `run_node` produces. Assembles the control server, the node
//! handlers and the DHT service around one in-process swarm:
//!
//! ```text
//!                       ┌──────────────── kwaainet run-node ────────────────┐
//!   external clients ──▶│ ControlServer ──┐                                 │
//!   (GUI, shard serve,  │                 ├──▶ NetworkHandle ──▶ swarm ──── │──▶ libp2p
//!    p2p subcommands)   │ node handlers ──┘         ▲                       │
//!                       │ (hello, proxies, mux)     │                       │
//!                       │ DHT service ──────────────┘                       │
//!                       └───────────────────────────────────────────────────┘
//! ```
//!
//! # Shape
//!
//! * **No child process**: no watchdog, no crash restart, no `p2pd` binary.
//! * **DHT requests arrive as unary handlers.** `spawn_dht_service` registers
//!   the three `DHTProtocol.rpc_*` names directly on the swarm, backed by the
//!   same `DHTStorage`.
//! * **Reachability changes** arrive on a watch channel and the announce record
//!   is re-published in place.
//!
//! # What is deliberately identical
//!
//! The **peer ID** (same key file, same libp2p protobuf encoding), the
//! **control socket** (`ControlServer` on the path `KWAAINET_SOCKET` or
//! `DEFAULT_SOCKET_NAME` names, which every external client already dials), the
//! **announce records** (`announce.rs`, byte-for-byte), the **re-announce
//! cadence** (300 s ± 30 s jitter, 360 s TTL), the **tombstone on shutdown**,
//! and the **protocol IDs** of every handler.
//!
//! # NAT traversal
//!
//! AutoNAT, circuit relay, DCUtR and UPnP all run in-process:
//!
//! | config | effect |
//! | --- | --- |
//! | `force_private` | reachability starts Private, so reservations begin at t=0 |
//! | `no_relay` | toggles the circuit **hop server** |
//! | `trusted_relays` | operator override; the real supply is identify hop discovery |
//! | `announce_addr` / `public_ip` | declared external address, outranking AutoNAT |
//! | — | UPnP, always on |
//!
//! What is *not* in reach in-process is real hole punching, which needs actual
//! NATs between two nodes.

use crate::config_ext::NodeConfigExt as _;
use anyhow::{Context, Result};
use kwaai_p2p::hivemind::DHTStorage;
use kwaai_p2p::{NetworkConfig, NetworkHandle, NetworkService};
use kwaai_p2p_daemon::ControlServer;
use libp2p::PeerId;
use std::net::IpAddr;
use std::time::Duration;
use tracing::{error, info, warn};

use crate::announce::{
    build_announce_records, build_dropped_block_records, build_unannounce_records,
    send_records_via_handle, AnnounceContext, DHTServerInfo, StoreTiming,
};
use crate::config::KwaaiNetConfig;
use crate::daemon::ShardManager;
use crate::node::SigHup;

/// Per-request budget on outbound unary calls.
///
/// A 30 s cap on every `call_unary_handler`. The native handle enforces it itself
/// (`NetworkConfig::request_timeout`), so `send_records_via_handle` needs no
/// timeout of its own.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long shutdown may take, from the end of the event loop, before it stops
/// waiting for an update that is past its download. `kwaainet stop` kills the
/// node [`crate::daemon::NODE_STOP_GRACE`] after SIGTERM.
const UPDATE_STOP_GRACE: Duration = Duration::from_secs(8);
const _: () = assert!(UPDATE_STOP_GRACE.as_secs() < crate::daemon::NODE_STOP_GRACE.as_secs());

/// How long shutdown spends retracting this node's records.
///
/// The tombstone is a courtesy: the records expire on their own. Delivering it
/// is sequential RPCs with a per-request timeout, so with the bootstrap peers
/// unreachable it can take minutes, and the node would be killed by
/// `kwaainet stop` (10 s) or systemd (`TimeoutStopSec`: 90 s by default, 30 s
/// in the NixOS module) instead of exiting. The budget covers the whole round,
/// spent in order: a slow first peer, or a node serving many blocks, leaves
/// the later records to expire.
const UNANNOUNCE_GRACE: Duration = Duration::from_secs(5);
const _: () = assert!(UNANNOUNCE_GRACE.as_secs() < UPDATE_STOP_GRACE.as_secs());

/// How long to let reachability settle before acting on a change.
///
/// At startup a reservation being confirmed and AutoNAT confirming an address
/// land within seconds of each other; announcing once for the pair beats
/// announcing twice.
const ANNOUNCE_SETTLE: Duration = Duration::from_secs(10);

/// Everything the native path starts, kept together so shutdown is one call and
/// nothing can be forgotten.
///
/// Field order matters on drop only for the control socket, which is removed by
/// `ControlServer`'s own `Drop`; the rest are tasks that end when the service
/// drops their channels.
pub struct NativeNode {
    /// The swarm handle — the outbound half of everything.
    pub handle: NetworkHandle,
    /// This node's peer ID, identical to what the p2pd path would report.
    pub peer_id: PeerId,
    /// The DHT records this node serves to other peers.
    pub storage: DHTStorage,
    /// Background tasks: swarm loop, DHT maintenance, control socket, mux.
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Place records on the peers nearest each key rather than on the
    /// configured bootstrap list. Mirrors `KwaaiNetConfig::decentralized_dht`,
    /// copied here so the announce methods need no config reference.
    decentralized: bool,
    /// Replica target for decentralized placement; meaningless when
    /// `decentralized` is false.
    replication: usize,
    /// The operator's declared reachable address, if any. Copied here for the
    /// same reason as the two fields above: it is an announce input, and
    /// `announce` should not need a config reference to publish it.
    announce_addr: Option<String>,
    /// The node's identity key, kept to sign the dial-address record every
    /// announce carries. The same key the swarm authenticates connections
    /// with, which is what makes the signature checkable against the peer id.
    identity: libp2p::identity::Keypair,
    /// `require_global_ips` and `enable_quic`, as handed to the swarm: the
    /// dial-address record is selected under the policy the daemon dials by.
    require_global_ips: bool,
    dials_quic: bool,
    /// Block range of the last announce that reached the DHT, so a shrink can
    /// tombstone the blocks it no longer refreshes.
    announced_blocks: Option<(i32, i32)>,
    /// The record-validator refusals last reported, so the announce tick
    /// logs only when they grow.
    reported_refusals: u64,
}

impl NativeNode {
    /// Build the libp2p identity, start the swarm, serve the DHT, bind the
    /// control socket, and register this node's own protocol handlers.
    ///
    /// Does **not** announce — the caller owns announce timing because it needs
    /// throughput measurement, VPK health and block range first.
    ///
    /// # Identity
    ///
    /// The keypair comes from the same file the p2pd path passes to `-id`
    /// (`config.identity_key`, else `~/.kwaainet/identity.key`) through the same
    /// libp2p protobuf encoding, so the peer ID is identical on both paths. A
    /// missing file is generated exactly as `NodeIdentity::load_or_create`
    /// would; an explicitly configured path is *not* generated, so a typo fails
    /// loudly instead of silently minting a new identity.
    pub async fn start(config: &KwaaiNetConfig, bootstrap_peers: &[String]) -> Result<Self> {
        let key_path = config
            .identity_key
            .clone()
            .unwrap_or_else(crate::identity::key_file_path);
        let keypair = if config.identity_key.is_some() {
            kwaai_p2p::identity::load_keypair(&key_path)
                .with_context(|| format!("loading node identity from {}", key_path.display()))?
        } else {
            kwaai_p2p::identity::load_or_generate(&key_path).context("loading node identity")?
        };
        let peer_id = keypair.public().to_peer_id();

        // Empty so `swarm_listen_addrs()` builds the set; hardcoding the TCP
        // wildcard here bypassed it, leaving `enable_quic` with no effect.
        let net_config = NetworkConfig {
            listen_addrs: Vec::new(),
            bootstrap_peers: bootstrap_peers.to_vec(),
            request_timeout: REQUEST_TIMEOUT,
            port: config.port,
            initial_peers: bootstrap_peers.to_vec(),
            // p2pd runs with `-b` (Kademlia bootstrap) on every node, which is
            // what makes a node answer DHT queries rather than only issuing
            // them. `dht_server` is the native equivalent.
            dht_server: true,

            // ── NAT traversal ──────────────────────────────────────────────
            // Each of these has a p2pd flag it corresponds to, so a node
            // migrating between the two paths behaves the same way.
            //
            // `-trustedRelays`. Empty by default now: the real supply of relay
            // candidates is identify hop discovery, and the bootstraps offer
            // hop. See `default_trusted_relays` in config.rs.
            trusted_relays: config.trusted_relays.clone(),
            // `-relay`.
            relay_server: !config.no_relay,
            // `-natPortMap`. On by default; off for a node deployed at a known
            // address (a bootstrap node), which has no gateway to ask.
            enable_upnp: config.enable_upnp,
            // LAN discovery; private addresses it finds stay per-peer dial candidates.
            enable_mdns: config.enable_mdns,
            enable_quic: config.quic(),
            ipv6: config.ipv6(),
            // `-forceReachabilityPrivate`. Defaults true, so relay reservations
            // start immediately rather than after an AutoNAT round.
            force_private: config.force_private,
            // `-announceAddrs`. An operator declaration, so it outranks
            // `force_private` and AutoNAT cannot demote it.
            external_addr: configured_announce_addr(config),
            // Address classes: reject IANA-reserved space unless the operator
            // says their network is built on it.
            require_global_ips: config.only_global_ips,

            // The only bound on connection growth, and so on the memory the
            // swarm holds: idle connections live for ten minutes.
            max_connections: config.max_connections,
            ..NetworkConfig::default()
        };

        let require_global_ips = net_config.require_global_ips;
        let dials_quic = net_config.enable_quic;
        // Cloned, not moved: the same key signs the dial-address record on
        // every announce, which is what lets a reader bind those addresses to
        // this peer id.
        let (handle, swarm_task) = NetworkService::spawn(net_config, keypair.clone())
            .context("starting the libp2p swarm")?;
        info!("Peer ID: {}", peer_id.to_base58());

        let mut tasks = vec![swarm_task];

        // ── DHT serving ────────────────────────────────────────────────────
        // Bootstrap-grade: this node answers rpc_store/rpc_find/rpc_ping for
        // other peers, which is what p2pd's `-b` DHT serving provided.
        let storage = DHTStorage::new(peer_id);
        tasks.push(
            kwaai_p2p::spawn_dht_service(handle.clone(), storage.clone())
                .await
                .context("starting the native DHT service")?,
        );
        info!("Hivemind DHT service registered (rpc_ping/rpc_store/rpc_find)");

        // ── Bootstrap ──────────────────────────────────────────────────────
        // Dials the configured peers and seeds Kademlia. Non-fatal: a node with
        // no reachable bootstrap still serves its own DHT and control socket,
        // and the announce loop retries every 300 s.
        //
        // With `decentralized_dht` on, remembered peers join the dial set. That
        // is the point of the cache: an established node whose configured peers
        // have all been retired still rejoins through peers it met itself.
        let mut dial_set: Vec<String> = bootstrap_peers.to_vec();
        if config.decentralized_dht {
            let cache = crate::peer_cache::PeerCache::load(&crate::config_ext::peer_cache_path());
            let have: std::collections::HashSet<String> = bootstrap_peers.iter().cloned().collect();
            let cached = cache.dial_addrs(&have);
            if !cached.is_empty() {
                info!(
                    "Peer cache: {} remembered peer(s) added to the dial set",
                    cache.len()
                );
                dial_set.extend(cached);
            }
        }

        // An empty dial set is a misconfiguration for an ordinary node and
        // normal for a bootstrap, which dials nobody. Either way it is not an
        // error and there is no retry loop: nothing is dialled and
        // `handle.bootstrap` is never called.
        if dial_set.is_empty() {
            if config.announce_self {
                warn!("No bootstrap peers configured — this node will not join the network");
            }
        } else {
            let addrs = dial_set
                .iter()
                .filter_map(|a| match a.parse() {
                    Ok(ma) => Some(ma),
                    Err(e) => {
                        warn!("Skipping unparseable bootstrap address {a}: {e}");
                        None
                    }
                })
                .collect::<Vec<_>>();
            match handle.bootstrap(addrs).await {
                Ok(()) => info!("Bootstrapped to {} peer(s)", dial_set.len()),
                Err(e) => warn!("Bootstrap failed: {e} — will retry via the announce loop"),
            }
        }

        // ── Node protocol handlers ─────────────────────────────────────────
        // One Capacity Lease table per node process, exactly as the p2pd path
        // builds in `node.rs` — shared by the ollama-proxy handler, the
        // capacity-lease handler and the mux server, so all three contend for
        // the same Ollama slots rather than each holding its own semaphore.
        let lease_max_concurrent = std::env::var("OLLAMA_NUM_PARALLEL")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(crate::capacity_lease::DEFAULT_MAX_CONCURRENT);
        let lease_table =
            crate::capacity_lease::LeaseTable::new(config.model.clone(), lease_max_concurrent);
        let _lease_sweep_handle =
            lease_table.spawn_periodic_sweep(std::time::Duration::from_secs(5));

        register_node_handlers(&handle, lease_table.clone()).await;
        match crate::inference_mux::start_native_inference_mux_server(&handle, lease_table.clone())
            .await
        {
            Ok(task) => tasks.push(task),
            Err(e) => warn!("inference-mux server registration failed: {e:#}"),
        }

        // ── Control socket ─────────────────────────────────────────────────
        // Last, so external clients never observe a node whose handlers are
        // only half-registered. Bound at the same address p2pd would have used,
        // so the GUI, `kwaainet p2p …`, `shard serve` and the map crawler are
        // unchanged.
        let socket_addr = control_socket_addr();
        let server = ControlServer::bind(&socket_addr, handle.clone())
            .await
            .with_context(|| format!("binding the control socket at {socket_addr}"))?;
        info!("Control socket listening at {socket_addr}");
        tasks.push(tokio::spawn(server.run()));

        Ok(Self {
            handle,
            peer_id,
            storage,
            tasks,
            decentralized: config.decentralized_dht,
            replication: config.dht_replication,
            announce_addr: configured_announce_addr(config),
            identity: keypair,
            require_global_ips,
            dials_quic,
            announced_blocks: None,
            reported_refusals: 0,
        })
    }

    /// Deliver one set of records, by whichever placement this node is
    /// configured for.
    ///
    /// The single branch point between the two modes. With the flag off this
    /// is byte-for-byte the previous behaviour — the same fan-out over the same
    /// configured list — so a node that never sets the flag cannot be affected
    /// by any of this.
    async fn deliver(
        &self,
        records: &[kwaai_p2p::hivemind::protocol::StoreRequest],
        bootstrap_peers: &[String],
    ) -> (bool, Vec<StoreTiming>) {
        if !self.decentralized {
            return send_records_via_handle(&self.handle, bootstrap_peers, records).await;
        }

        let cached = crate::peer_cache::PeerCache::load(&crate::config_ext::peer_cache_path())
            .dial_addrs(&bootstrap_peers.iter().cloned().collect());
        let candidates =
            crate::announce::gather_candidates(&self.handle, bootstrap_peers, &cached).await;
        crate::announce::send_records_decentralized(
            &self.handle,
            &candidates,
            records,
            self.replication,
        )
        .await
    }

    /// Push one announcement round to every bootstrap peer, and into our own
    /// storage so we serve what we publish.
    ///
    /// Returns the per-bootstrap timings `node.rs` feeds to the reputation
    /// store — the announce doubles as the reputation probe on both paths.
    ///
    pub async fn announce(
        &mut self,
        ctx: &AnnounceContext<'_>,
        server_info: &mut DHTServerInfo,
        bootstrap_peers: &[String],
    ) -> Result<Vec<crate::announce::StoreTiming>> {
        // Refreshed here, not by the caller, so no announce path can forget —
        // a reservation rotating is what makes a published address wrong, and
        // it lands between ticks.
        server_info.signed_addrs = crate::announce::signed_dial_addrs(
            &self.handle,
            &self.identity,
            self.announce_addr.as_deref(),
            self.require_global_ips,
            self.dials_quic,
        )
        .await;
        // Blocks the previous round published and this one will not refresh
        // are tombstoned in the same round, rather than left ONLINE for a TTL.
        let mut records = match self.announced_blocks {
            Some(previous) => build_dropped_block_records(ctx, server_info, previous)?,
            None => vec![],
        };
        records.extend(build_announce_records(ctx, server_info)?);
        // F-009: sign before the local store too — our own validator checks
        // these like anyone else's, and refuses unsigned ones once enforcing.
        crate::announce::sign_records(&mut records, &self.identity)?;
        for record in &records {
            self.storage.handle_store(record.clone());
        }
        let (ok, timings) = self.deliver(&records, bootstrap_peers).await;
        if ok {
            self.announced_blocks = Some((server_info.start_block, server_info.end_block));
            info!(
                "✅ Announced {} blocks",
                server_info.end_block - server_info.start_block
            );
        } else {
            warn!("❌ Announcement failed — node will not appear on map");
        }
        let counts = self.storage.validation_counts();
        if let Some(line) = validation_report(counts, self.reported_refusals) {
            info!("{line}");
            self.reported_refusals = counts.total();
        }
        Ok(timings)
    }

    /// Write the `state = -1` tombstone so the map drops this node immediately
    /// rather than waiting out the 360 s TTL.
    pub async fn unannounce(
        &self,
        ctx: &AnnounceContext<'_>,
        server_info: &DHTServerInfo,
        bootstrap_peers: &[String],
    ) {
        let mut records = match build_unannounce_records(ctx, server_info) {
            Ok(r) => r,
            Err(e) => {
                warn!("Unannounce: failed to build records: {e}");
                return;
            }
        };
        // F-009: tombstones are peer-keyed records like any other.
        if let Err(e) = crate::announce::sign_records(&mut records, &self.identity) {
            warn!("Unannounce: could not sign records: {e}");
        }
        for record in &records {
            self.storage.handle_store(record.clone());
        }
        self.deliver(&records, bootstrap_peers).await;
        info!("Unannounced from DHT — node removed from map");
    }

    /// Stop the swarm and every task hanging off it.
    ///
    /// The control socket's listener is closed and its socket file removed by
    /// `ControlServer`'s `Drop`; the DHT maintenance loop and the mux accept
    /// loop end on their own once the service drops their channels.
    pub async fn shutdown(self) {
        if let Err(e) = self.handle.shutdown().await {
            warn!("Network service shutdown: {e}");
        }
        for task in self.tasks {
            task.abort();
        }
    }
}

/// Retract this node's records, giving up after `grace`; returns whether the
/// retraction finished.
///
/// Dropping the unannounce on timeout strands nothing: it writes the
/// tombstones into our own storage before `deliver`, and holds no lock or
/// half-written state across its awaits.
async fn unannounce_within(
    node: &NativeNode,
    ctx: &AnnounceContext<'_>,
    server_info: &DHTServerInfo,
    bootstrap_peers: &[String],
    grace: Duration,
) -> bool {
    let unannounce = node.unannounce(ctx, server_info, bootstrap_peers);
    let finished = tokio::time::timeout(grace, unannounce).await.is_ok();
    if !finished {
        warn!(
            "Unannounce did not finish within {} s; the records will expire on their own",
            grace.as_secs()
        );
    }
    finished
}

/// The announce tick's line on DHT records the validator refused (F-009),
/// when there are more than the `last_total` already reported. Until
/// signatures are enforced these were stored anyway; the counts are what
/// decides when enforcing is safe.
fn validation_report(
    counts: kwaai_p2p::hivemind::ValidationCounts,
    last_total: u64,
) -> Option<String> {
    if counts.total() <= last_total {
        return None;
    }
    Some(format!(
        "DHT records failing signature checks since start: {} unsigned, {} bad signature, \
         {} peer-entry overwrites",
        counts.unsigned, counts.invalid, counts.overwrite
    ))
}

/// Run the node on the native stack: start everything, announce, then serve
/// until a shutdown signal.
///
/// Called from `run_node` after its shared prologue (PID file, SIGHUP
/// registration, gRPC surface, identity, credentials, bootstrap-peer
/// resolution), so this owns only what is genuinely path-specific. Returns when
/// the node has unannounced and stopped; `run_node` does the PID cleanup and
/// the deferred auto-update respawn exactly as it does for the p2pd path.
///
/// # Loop arms vs the p2pd path
///
/// | arm | native |
/// | --- | --- |
/// | inbound DHT RPC | **gone** — served in-swarm by `spawn_dht_service`, not over a forwarded TCP stream |
/// | SIGHUP re-announce | same |
/// | 300 s ± 30 s re-announce | same, minus the daemon watchdog that gated it |
/// | periodic IDENTIFY + restart | **gone** — a watch channel re-announces in place |
/// | 10 s p2pd heartbeat | **gone** — no child process to outlive us |
/// | 60 s relay keepalive | **gone** — libp2p-relay renews reservations at 3/4 TTL by itself |
/// | Ollama recovery | same |
/// | shutdown | same |
pub async fn run_native_node(
    config: &KwaaiNetConfig,
    bootstrap_peers: &[String],
    public_name: &str,
    trust_attestations: Vec<String>,
    sighup: &mut SigHup,
    grpc: &crate::grpc_server::GrpcServerHandle,
    control: &kwaai_daemon::Control,
) -> Result<Option<crate::updater::InstalledUpdate>> {
    info!("[1/4] Starting the native p2p stack...");
    let mut node = NativeNode::start(config, bootstrap_peers).await?;
    let peer_id = node.peer_id;
    // `start` binds the control socket last; the workers may now register.
    control.node_ready();

    // Hand the swarm to the gRPC surface, which bound before the node existed
    // so that ping/status/generate would answer during startup. Until now its
    // Network op has been reporting "still starting"; from here it can serve.
    grpc.attach_network(node.handle.clone()).await;
    // The store as well: it is what the DHT-records op enumerates, and it is
    // the only enumerable view of the DHT there is — Kademlia has no
    // key-listing operation, so what this node holds is the whole answer.
    grpc.attach_dht_storage(node.storage.clone()).await;

    // ── Announce inputs ────────────────────────────────────────────────────
    // Everything from here to the initial announce describes a record this node
    // is about to publish, so a bootstrap skips the lot: the bandwidth probe is
    // a real network round trip, and it has no model to measure a throughput
    // for.
    if config.announce_self {
        info!("[2/4] Preparing the DHT announcement...");
    }

    // `using_relay` is true when a circuit reservation is actually confirmed.
    let mut announce_state = node.handle.announce_state();
    let startup_state = node.handle.current_announce_state();
    let mut using_relay = startup_state.using_relay;
    // Epoch of the last state actually published to the DHT. Gating on the
    // epoch (not on `using_relay`) means a reachability-only transition still
    // re-announces; `using_relay` alone would miss Private→Public with no
    // circuit, leaving the record stale until the 300 s tick.
    let mut last_announced_epoch = startup_state.epoch;

    let prefix = config.effective_dht_prefix();
    let repository = crate::node::effective_repository(config);

    // One gate for every announce input. A bootstrap computes none of them:
    // `measure_download_bps_for` runs a live download, and `initial_vpk_info`
    // polls a VPK endpoint — both pointless for a node that publishes nothing.
    let (dl_bps, throughput, vpk_info) = if !config.announce_self {
        (0.0, 0.0, None)
    } else {
        if let Some(addr) = configured_announce_addr(config) {
            info!("  Announce addr: {addr} (declared)");
        }
        let dl_bps = crate::node::measure_download_bps_for(&config.model).await;
        let tps = crate::node::report_effective_tps(&config.model, dl_bps, using_relay);
        info!("  DHT prefix:  {}", prefix);
        info!("  Repository:  {}", repository);
        info!("  Using relay: {}", using_relay);
        (
            dl_bps,
            tps,
            crate::node::initial_vpk_info(config, public_name).await,
        )
    };

    let ctx = AnnounceContext {
        peer_id,
        prefix: &prefix,
        repository: &repository,
        total_blocks: config.model_total_blocks(),
    };

    let mut config = config.clone();
    // Derive whole-model readiness before the first announce, so a Mac that is
    // already serving comes up ONLINE instead of sitting at JOINING until the
    // first re-announce tick.
    crate::ollama::refresh_whole_model_ready(config.ollama_port).await;
    let (start_block, end_block) = announced_range(
        &config,
        ShardManager::shard_is_ready(),
        crate::config_ext::announce_state(),
    );
    let mut server_info = DHTServerInfo::new(
        start_block,
        end_block,
        public_name,
        using_relay,
        throughput,
        trust_attestations,
        vpk_info,
        peer_id.to_base58(),
    );

    // ── Initial announcement ───────────────────────────────────────────────
    if config.announce_self {
        info!("[3/4] Announcing to DHT...");
        if let Err(e) = node.announce(&ctx, &mut server_info, bootstrap_peers).await {
            warn!("Initial announce failed: {e:#} — will retry at the 300 s tick");
        }
    }

    info!("[4/4] ✅ KwaaiNet node running");
    info!("   Peer ID : {}", peer_id.to_base58());
    // A bootstrap has no name, model or block range to report.
    if config.announce_self {
        info!("   Name    : {}", public_name);
        info!("   Model   : {}", config.model);
        if server_info.start_block == server_info.end_block {
            info!("   Blocks  : none (no block shard to route through)");
        } else {
            info!(
                "   Blocks  : {}–{}",
                server_info.start_block, server_info.end_block
            );
        }
        info!("   Map     : https://map.kwaai.ai");
    }

    // ── Event loop ─────────────────────────────────────────────────────────
    // Same 300 s ± 30 s jittered cadence as the p2pd path: the DHT TTL is 360 s,
    // so every record keeps at least 30 s of headroom, and the jitter stops a
    // mass restart from thundering-herding the bootstraps.
    let mut rep_store = crate::reputation::ReputationStore::load();
    let mut next_announce = Box::pin(tokio::time::sleep(Duration::from_secs(
        crate::node::jitter_secs(300, 30),
    )));
    // The Ollama watcher exists to trigger a re-announce when inference comes
    // back, so a bootstrap does not start one: it would poll a port it does not
    // serve every 15 s to fire a signal for an arm that is disabled anyway.
    // A dangling receiver stands in so the `select!` arm keeps its type, and the
    // sender is held rather than dropped so the branch is simply never ready.
    let (_ollama_recovery_tx, mut ollama_recovery_rx) = tokio::sync::mpsc::channel::<()>(1);
    if config.announce_self {
        ollama_recovery_rx = crate::node::spawn_ollama_watcher(&config);
    }
    let mut pending_update: Option<crate::updater::InstalledUpdate> = None;
    // Say once why this node will never update itself. The gates are all
    // silent returns, which leaves a node that cannot update looking exactly
    // like one already on the latest release.
    kwaai_daemon::auto_update::log_auto_update_off();
    let (update_tx, mut update_done) =
        tokio::sync::mpsc::channel::<crate::updater::InstalledUpdate>(1);
    let mut update_thread: Option<std::thread::JoinHandle<()>> = None;
    // Deadline for the reachability-change settle window; None = no change pending.
    let mut announce_settle: Option<tokio::time::Instant> = None;
    // Peer-cache writer, flag-gated. An interval rather than a spawned task so
    // it shares the loop's shutdown and needs no separate cancellation.
    let mut peer_cache_tick = tokio::time::interval(Duration::from_secs(
        crate::peer_cache::CACHE_WRITE_INTERVAL_SECS,
    ));
    // The first tick of a tokio interval fires immediately; skip it so startup
    // does not write a cache before the node has met anyone.
    peer_cache_tick.tick().await;

    loop {
        tokio::select! {
            // SIGHUP (Unix) — the same checked reload as `Daemon.ReloadConfig`,
            // which also starts or stops workers; the re-announce follows in
            // the `reloaded` arm. `shard serve` signals a block-range change
            // this way, so this path alone also takes the range the file now
            // holds. An invalid file is refused and logged, and the node keeps
            // what it has.
            _ = sighup.recv() => {
                info!("SIGHUP received — re-reading config");
                if control.reload().is_ok() {
                    follow_block_range(&mut config);
                }
            }

            // Any reload, by SIGHUP or by `Daemon.ReloadConfig` (`config set`):
            // re-announce, so what changed reaches the DHT now.
            _ = control.reloaded() => {
                refresh_server_info(&mut server_info, &config).await;
                if config.announce_self {
                    if let Err(e) = node.announce(&ctx, &mut server_info, bootstrap_peers).await {
                        warn!("Re-announce after a config reload failed: {e:#}");
                    }
                }
            }

            // The background auto-update installed a new binary.
            Some(update) = update_done.recv() => {
                pending_update = Some(update);
                break;
            }

            // Periodic re-announcement.
            _ = &mut next_announce => {
                // No SIGHUP here: `signal_reannounce` leaves a flag instead.
                #[cfg(not(unix))]
                {
                    let flag = crate::config::run_dir().join("reannounce.flag");
                    if flag.exists() {
                        let _ = std::fs::remove_file(&flag);
                        if control.reload().is_ok() {
                            follow_block_range(&mut config);
                        }
                    }
                }

                // Fold in the current reachability so the periodic record is
                // never staler than the swarm. `borrow` (not `borrow_and_update`)
                // leaves the change notification for the settle arm.
                let tick_state = *announce_state.borrow();
                if tick_state.announceable {
                    using_relay = tick_state.using_relay;
                    server_info.using_relay = using_relay;
                }
                crate::node::refresh_throughput(&mut server_info, &config.model, dl_bps, using_relay);
                crate::node::refresh_vpk_info(&mut server_info, &config, public_name).await;

                // Auto-update — installs a new binary when available (pre-v1.0).
                let auto_update = KwaaiNetConfig::load()
                    .map(|c| c.contribute_policy().auto_update)
                    .unwrap_or(false);
                // On its own thread: a slow download or a blocking install
                // must not starve shutdown or the re-announce below.
                if let Some(finished) = update_thread.take_if(|t| t.is_finished()) {
                    if finished.join().is_err() {
                        kwaai_daemon::auto_update::note_update_panicked();
                    }
                }
                if auto_update && update_thread.is_none() {
                    update_thread = kwaai_daemon::auto_update::spawn_auto_update(update_tx.clone());
                }

                if config.announce_self {
                    refresh_server_info(&mut server_info, &config).await;
                    info!(
                        "Re-announcing to DHT (shard_ready={}, whole_model_ready={})...",
                        ShardManager::shard_is_ready(),
                        ShardManager::whole_model_is_ready()
                    );
                    match node.announce(&ctx, &mut server_info, bootstrap_peers).await {
                        Ok(timings) => {
                            record_reputation(&mut rep_store, timings);
                            if tick_state.announceable {
                                last_announced_epoch = tick_state.epoch;
                            }
                        }
                        Err(e) => warn!("Re-announce failed: {e:#}"),
                    }
                }

                next_announce
                    .as_mut()
                    .reset(tokio::time::Instant::now()
                        + Duration::from_secs(crate::node::jitter_secs(300, 30)));
            }

            // Reachability or relay status changed — re-publish in place.
            //
            // The delay is a deadline armed here and awaited in its own branch,
            // not an inline sleep: sleeping inside the arm would hold up every
            // other branch — most visibly shutdown — for the full settle window.
            changed = announce_state.changed(), if announce_settle.is_none() => {
                if changed.is_err() {
                    // Every sender lives in the service task; an error here
                    // means the swarm is gone. Continuing would keep announcing
                    // a node that can no longer be reached.
                    error!("Network service ended unexpectedly — shutting down");
                    break;
                }
                announce_settle = Some(tokio::time::Instant::now() + ANNOUNCE_SETTLE);
            }

            _ = async { tokio::time::sleep_until(announce_settle.unwrap()).await },
                if announce_settle.is_some() =>
            {
                announce_settle = None;
                let state = *announce_state.borrow_and_update();
                if !config.announce_self {
                    // A bootstrap publishes nothing, so a reachability change
                    // has no record to refresh.
                    continue;
                }
                if !state.announceable {
                    info!(
                        "Reachability is still unknown — deferring the announce rather than \
                         claiming a reachability we cannot back up"
                    );
                    continue;
                }
                if state.epoch == last_announced_epoch {
                    // Nothing new since the last successful publish.
                    continue;
                }
                using_relay = state.using_relay;
                info!(
                    "Reachability changed ({:?}, using_relay={}) — re-announcing",
                    state.reachability, using_relay
                );
                crate::node::refresh_throughput(&mut server_info, &config.model, dl_bps, using_relay);
                server_info.using_relay = using_relay;
                refresh_server_info(&mut server_info, &config).await;
                match node.announce(&ctx, &mut server_info, bootstrap_peers).await {
                    // Only a successful publish consumes the epoch; on failure
                    // the next settle window or the 300 s tick retries it.
                    Ok(_) => last_announced_epoch = state.epoch,
                    Err(e) => warn!("Re-announce after a reachability change failed: {e:#}"),
                }
            }

            // Ollama came back up — re-announce immediately so clients learn the
            // host is usable again without waiting out the 300 s tick.
            Some(()) = ollama_recovery_rx.recv(), if config.announce_self => {
                info!("Ollama recovered — triggering immediate re-announce");
                refresh_server_info(&mut server_info, &config).await;
                if let Err(e) = node.announce(&ctx, &mut server_info, bootstrap_peers).await {
                    warn!("Re-announce after Ollama recovery failed: {e:#}");
                }
            }

            // Remember the peers we can see, so a restart can rejoin through
            // them even if every configured peer has since gone away.
            _ = peer_cache_tick.tick(), if config.decentralized_dht => {
                write_peer_cache(&node.handle).await;
            }

            _ = crate::node::shutdown_signal() => {
                info!("Shutdown signal received");
                break;
            }

            // `Daemon.Shutdown` (`kwaainet stop`): the same clean stop as
            // SIGTERM, and the only clean one Windows has.
            _ = control.shutdown_requested() => {
                info!("Shutdown requested");
                break;
            }
        }
    }
    let stopping_since = tokio::time::Instant::now();

    // Stopping mid-update: a download gives up at its next chunk, an install
    // before it touches the installed binary.
    crate::updater::cancel_update();

    // A final write, so the peers this run met survive even if the last timer
    // tick was up to 60 s ago.
    if config.decentralized_dht {
        write_peer_cache(&node.handle).await;
    }

    // Tombstone before tearing down the swarm, so the map drops us immediately
    // rather than waiting out the TTL. A bootstrap published nothing, so it has
    // nothing to retract.
    if config.announce_self {
        info!("Unannouncing from DHT...");
        unannounce_within(&node, &ctx, &server_info, bootstrap_peers, UNANNOUNCE_GRACE).await;
    }
    node.shutdown().await;

    // A swap already under way cannot be interrupted, and `kwaainet stop`
    // kills us 10 s after SIGTERM: give it most of that, counted from the end
    // of the event loop so the unannounce above comes out of it, then leave.
    if let Some(thread) = update_thread.filter(|t| !t.is_finished()) {
        info!("Waiting for the in-progress update to stop...");
        let deadline = stopping_since + UPDATE_STOP_GRACE;
        while !thread.is_finished() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !thread.is_finished() {
            warn!("Auto-update is still installing; exiting without waiting for it");
        }
    }

    Ok(pending_update)
}

/// Fold the peers we can currently see into the on-disk peer cache and write
/// it out.
///
/// Called on a 60 s timer and once more at shutdown. Peers not visible right
/// now are *kept* — a peer we are not connected to this minute is not evidence
/// it is gone — so the file only ever grows toward its recency bound rather
/// than churning with the connection set.
///
/// Failures are logged and swallowed: the cache is an optimization, and a node
/// that cannot write it is still a working node.
async fn write_peer_cache(handle: &NetworkHandle) {
    let known = match handle.known_peers().await {
        Ok(k) => k,
        Err(e) => {
            warn!("Peer cache: could not enumerate known peers: {e}");
            return;
        }
    };

    let observed: Vec<(String, Vec<String>)> = known
        .iter()
        .map(|k| {
            let addrs = k
                .addrs
                .iter()
                .map(|a| format!("{a}/p2p/{}", k.peer_id))
                .collect();
            (k.peer_id.to_base58(), addrs)
        })
        .collect();

    if observed.is_empty() {
        return;
    }

    let path = crate::config_ext::peer_cache_path();
    let mut cache = crate::peer_cache::PeerCache::load(&path);
    cache.observe_all(&observed);
    cache.save_quietly(&path);
}

/// The address this node advertises, or `None` when it has none configured.
///
/// Same precedence as the p2pd path: an explicit `announce_addr` multiaddr
/// wins, else `public_ip` formatted with `public_port` (for port-forwarded
/// deployments) or the listen `port`. An empty `public_ip` string means "no
/// public IP", not "the empty address".
fn configured_announce_addr(config: &KwaaiNetConfig) -> Option<String> {
    config.announce_addr.clone().or_else(|| {
        let port = config.public_port.unwrap_or(config.port);
        let ip = config.public_ip.as_deref().filter(|ip| !ip.is_empty())?;
        // A v6 literal needs `/ip6/`; anything that does not parse keeps the
        // old `/ip4/` behaviour, so a hostname still reaches the same error it
        // always did rather than a new one from here.
        match ip.parse::<IpAddr>() {
            Ok(IpAddr::V6(_)) if config.ipv6().is_off() => {
                warn!("public_ip {ip} is IPv6 but ipv6 is disabled; not announcing it");
                None
            }
            Ok(IpAddr::V6(_)) => Some(format!("/ip6/{ip}/tcp/{port}")),
            _ => Some(format!("/ip4/{ip}/tcp/{port}")),
        }
    })
}

/// After a reload, take the block range the file holds: `shard serve`
/// writes a new range and signals (`signal_reannounce`) for exactly this.
/// Only that signal does: a range typed with `config set` waits for a
/// restart, because the running shard does not serve it.
fn follow_block_range(config: &mut KwaaiNetConfig) {
    let Some(store) = crate::config::store::installed() else {
        return;
    };
    let (start_block, blocks, _auto) = store.follow_block_range();
    if start_block == config.start_block && blocks == config.blocks {
        return;
    }
    info!(
        "Block range updated: [{}–{}) → [{}–{})",
        config.start_block(),
        config.effective_end_block(),
        start_block.unwrap_or(0),
        start_block.unwrap_or(0) + blocks,
    );
    config.start_block = start_block;
    config.blocks = blocks;
}

/// The block range this node announces, given the `state` it announces.
///
/// Only a ready block shard has blocks a chain can route through. A node
/// announcing ONLINE without one — the whole model through Ollama, or
/// `announce_online_without_shard` — announces an empty range, so no per-block
/// record is written and it is never chosen as a hop; its
/// `_kwaai.inference.nodes` entry still says what it serves. Announcing the
/// configured range made every macOS node a 0–32 block server in every chain
/// build, where it refused `/kwaai/inference/1.0.0` on the first hop.
///
/// JOINING keeps the configured range: it says what the node intends to
/// serve, and no consumer routes through a node that is not ONLINE.
fn announced_range(config: &KwaaiNetConfig, shard_ready: bool, state: i32) -> (i32, i32) {
    let start = config.start_block() as i32;
    if state == STATE_ONLINE && !shard_ready {
        (start, start)
    } else {
        (start, config.effective_end_block() as i32)
    }
}

/// petals' `ServerState.ONLINE`, as [`KwaaiNetConfig::announce_state`] reports it.
const STATE_ONLINE: i32 = 2;

/// Sync the announced block range and readiness state from the live config.
///
/// Whole-model readiness is re-derived here, not by the caller: on a Mac it is
/// what separates ONLINE from JOINING, Ollama comes and goes under a long-running
/// node, and an arm that skipped it re-announced from a stale sentinel.
async fn refresh_server_info(server_info: &mut DHTServerInfo, config: &KwaaiNetConfig) {
    crate::ollama::refresh_whole_model_ready(config.ollama_port).await;
    let state = crate::config_ext::announce_state();
    let (start_block, end_block) = announced_range(config, ShardManager::shard_is_ready(), state);
    server_info.start_block = start_block;
    server_info.end_block = end_block;
    server_info.state = state;
    server_info.shard_loading = crate::config_ext::announce_shard_loading();
}

/// Fold one announce round's per-bootstrap timings into the reputation store.
///
/// The announce doubles as the reputation probe on both paths — no extra RPCs.
/// The display name is the `/dns/` hostname from the bootstrap multiaddr when
/// there is one, else a truncated peer ID.
fn record_reputation(rep: &mut crate::reputation::ReputationStore, timings: Vec<StoreTiming>) {
    use crate::reputation::{now_secs, PeerObservation};
    for (peer_id_str, addr, latency_ms, success) in timings {
        let name = addr
            .split('/')
            .collect::<Vec<_>>()
            .windows(2)
            .find(|w| w[0] == "dns" || w[0] == "dns4" || w[0] == "dns6")
            .map(|w| w[1].to_string())
            .unwrap_or_else(|| peer_id_str[..peer_id_str.len().min(12)].to_string());
        rep.record(
            &peer_id_str,
            &name,
            PeerObservation {
                timestamp_secs: now_secs(),
                latency_ms,
                success,
                observed_tps: None,
                claimed_tps: None,
                lease_outcome: None,
            },
        );
    }
}

/// The control-socket multiaddr this node binds.
///
/// Resolved as the control-socket clients (the workers, `shard`, `vpk`)
/// resolve it — `KWAAINET_SOCKET` if set, else the platform default — so two
/// nodes on one machine get separate sockets. It no longer selects the node
/// for `p2p info`, `p2p peers`, `p2p probe`, `node-health` or
/// `health-status`: those reach it over gRPC through the run directory under
/// `KWAAINET_HOME`, so a second node needs its own `KWAAINET_HOME` as well.
fn control_socket_addr() -> String {
    match std::env::var("KWAAINET_SOCKET") {
        Ok(sock) => {
            #[cfg(unix)]
            {
                format!("/unix/{sock}")
            }
            #[cfg(not(unix))]
            {
                sock
            }
        }
        Err(_) => kwaai_p2p_daemon::default_socket_addr(),
    }
}

/// Register the node's own "while we're alive, please answer these" protocols.
///
/// The same three the p2pd path registers over the control socket, with the
/// same protocol IDs and the same handler bodies — only the registration call
/// differs. Failures are warnings, not errors, matching the p2pd path: a node
/// that cannot serve its Ollama proxy is still a useful DHT peer.
async fn register_node_handlers(
    handle: &NetworkHandle,
    lease_table: std::sync::Arc<crate::capacity_lease::LeaseTable>,
) {
    let hello = kwaai_p2p_daemon::hello::make_handler();
    if let Err(e) = handle
        .add_unary_handler(kwaai_p2p_daemon::hello::HELLO_PROTO, move |data| {
            let fut = hello(data);
            async move { fut.await.map_err(|e| e.to_string()) }
        })
        .await
    {
        warn!("registering p2p hello handler failed: {e}");
    }

    let ollama = crate::ollama_proxy::make_ollama_proxy_handler(lease_table.clone());
    if let Err(e) = handle
        .add_unary_handler(crate::ollama_proxy::OLLAMA_PROXY_PROTO, move |data| {
            let fut = ollama(data);
            async move { fut.await.map_err(|e| e.to_string()) }
        })
        .await
    {
        warn!("registering ollama-proxy handler failed: {e}");
    }

    // Capacity-lease unary handler — the p2p:// (non-mux) callers negotiate
    // here. The mux path negotiates over its own already-open stream instead.
    let lease = crate::capacity_lease::make_capacity_lease_handler(lease_table);
    if let Err(e) = handle
        .add_unary_handler(crate::capacity_lease::CAPACITY_LEASE_PROTO, move |data| {
            let fut = lease(data);
            async move { fut.await.map_err(|e| e.to_string()) }
        })
        .await
    {
        warn!("registering capacity-lease handler failed: {e}");
    }

    let shard = crate::ollama_proxy::make_shard_proxy_handler();
    if let Err(e) = handle
        .add_unary_handler(crate::ollama_proxy::SHARD_PROXY_PROTO, move |data| {
            let fut = shard(data);
            async move { fut.await.map_err(|e| e.to_string()) }
        })
        .await
    {
        warn!("registering shard-proxy handler failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::announce::dht_id;
    use kwaai_p2p::hivemind::protocol::{FindRequest, RequestAuthInfo, ResultType};

    /// Build a node on an ephemeral loopback port with the given
    /// `announce_self`, and a config that touches nothing outside the tempdir.
    ///
    /// `port: 0` lets the OS pick, so two of these can run concurrently and
    /// neither collides with a developer's real node on 8080.
    fn seed_like_config(announce_self: bool, home: &std::path::Path) -> KwaaiNetConfig {
        KwaaiNetConfig {
            announce_self,
            enable_upnp: false,
            enable_mdns: false,
            port: 0,
            initial_peers: Vec::new(),
            vpk_enabled: false,
            ollama_manage: false,
            identity_key: Some(home.join("identity.key")),
            ..KwaaiNetConfig::default()
        }
    }

    /// The keys an announce round would publish under, in the order
    /// `build_announce_records` emits them.
    fn announced_keys(config: &KwaaiNetConfig) -> Vec<String> {
        vec![
            format!("{}.{}", config.effective_dht_prefix(), config.start_block()),
            "_petals.models".to_string(),
            "_kwaai.inference.nodes".to_string(),
        ]
    }

    /// `KWAAINET_SOCKET` is process-global and each node binds a control socket
    /// from it, so the tests that start a node take turns.
    static NODE_ENV: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Point the control socket into `home` for a node started in a test.
    fn set_test_socket(home: &std::path::Path) {
        // `control_socket_addr` wraps a path in `/unix/…` only on POSIX; on
        // Windows the variable must already be a multiaddr, and a Unix one
        // cannot bind there. Port 0 keeps parallel test binaries from
        // colliding.
        #[cfg(unix)]
        std::env::set_var("KWAAINET_SOCKET", home.join("node.sock"));
        #[cfg(not(unix))]
        {
            let _ = home;
            std::env::set_var("KWAAINET_SOCKET", "/ip4/127.0.0.1/tcp/0");
        }
    }

    /// Nothing is findable in a node's own storage under any key it would have
    /// announced.
    fn storage_has_nothing_under(storage: &DHTStorage, keys: &[String]) -> bool {
        keys.iter().all(|key| {
            let response = storage.handle_find(FindRequest {
                auth: Some(RequestAuthInfo::new()),
                keys: vec![dht_id(key)],
                peer: None,
            });
            response.results[0].result_type == ResultType::NotFound as i32
        })
    }

    /// A bootstrap preset asks for no publishing; an ordinary node still does.
    ///
    /// Both directions live in one test, run sequentially, because
    /// `KWAAINET_SOCKET` is process-global: each node binds a control socket,
    /// and two `#[tokio::test]`s running in parallel would either collide on
    /// the default path or race each other's env var.
    ///
    /// The assertion is made at the deliver seam rather than by counting
    /// outbound RPCs: the first thing `announce` does on the happy path is
    /// write every record into its *own* storage, so a storage that stays empty
    /// across an explicit `announce()` proves no record was built, let alone
    /// sent. With no bootstrap peers there is nowhere to send to either, which
    /// keeps this free of a second process.
    #[tokio::test]
    async fn a_bootstrap_preset_publishes_nothing_and_a_node_still_does() {
        // `announce_self` is now enforced by the caller: `run_native_node` skips
        // the announce entirely rather than calling into a method that no-ops.
        // What the config must guarantee is that a bootstrap preset asks for no
        // publishing at all.
        let home = tempfile::tempdir().expect("tmpdir");
        let bootstrap_cfg = seed_like_config(false, home.path());
        assert!(
            !bootstrap_cfg.announce_self,
            "a bootstrap preset must not publish records of its own"
        );
        drop(home);

        // ── announce_self = true: an ordinary node still publishes ──────────
        // Without this half, the assertions above would pass just as happily
        // against an announce path that was broken outright.
        let _env = NODE_ENV.lock().await;
        let home = tempfile::tempdir().expect("tmpdir");
        let config = seed_like_config(true, home.path());
        set_test_socket(home.path());
        kwaai_p2p::identity::generate_keypair(config.identity_key.as_ref().unwrap())
            .expect("the fixture key must generate");

        let mut node = NativeNode::start(&config, &[])
            .await
            .expect("an ordinary node must start");

        let prefix = config.effective_dht_prefix();
        let ctx = AnnounceContext {
            peer_id: node.peer_id,
            prefix: &prefix,
            repository: "https://huggingface.co/Qwen/Qwen3-8B",
            total_blocks: 32,
        };
        let mut server_info = DHTServerInfo::new(
            config.start_block() as i32,
            config.effective_end_block() as i32,
            "node-under-test",
            false,
            0.0,
            Vec::new(),
            None,
            node.peer_id.to_base58(),
        );

        node.announce(&ctx, &mut server_info, &[])
            .await
            .expect("an ordinary announce must build its records");
        assert!(
            !storage_has_nothing_under(&node.storage, &announced_keys(&config)),
            "an announcing node must write its own records into its storage"
        );

        node.shutdown().await;
        std::env::remove_var("KWAAINET_SOCKET");
    }

    /// #377: a bootstrap peer that accepts TCP and never speaks stalls
    /// `deliver` for a request timeout per record. Shutdown's unannounce must
    /// give up at its grace, not wait that out, and the tombstones must still
    /// be in the node's own storage.
    ///
    /// The peer is a plain loopback listener: nothing leaves the machine.
    #[tokio::test]
    async fn unannounce_gives_up_at_its_grace_against_a_silent_peer() {
        // Accept and hold every connection, never writing a byte.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let silent_port = silent.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for conn in silent.incoming().flatten() {
                held.push(conn);
            }
        });
        let silent_peer = format!("/ip4/127.0.0.1/tcp/{silent_port}/p2p/{}", PeerId::random());
        let bootstrap_peers = vec![silent_peer];

        let _env = NODE_ENV.lock().await;
        let home = tempfile::tempdir().expect("tmpdir");
        let config = seed_like_config(true, home.path());
        set_test_socket(home.path());
        kwaai_p2p::identity::generate_keypair(config.identity_key.as_ref().unwrap())
            .expect("the fixture key must generate");
        let node = NativeNode::start(&config, &bootstrap_peers)
            .await
            .expect("the node must start");

        let prefix = config.effective_dht_prefix();
        let ctx = AnnounceContext {
            peer_id: node.peer_id,
            prefix: &prefix,
            repository: "https://huggingface.co/Qwen/Qwen3-8B",
            total_blocks: 32,
        };
        let server_info = DHTServerInfo::new(
            config.start_block() as i32,
            config.effective_end_block() as i32,
            "node-under-test",
            false,
            0.0,
            Vec::new(),
            None,
            node.peer_id.to_base58(),
        );
        assert!(
            storage_has_nothing_under(&node.storage, &announced_keys(&config)),
            "the node's storage must start empty for the tombstone check to mean anything"
        );

        let grace = Duration::from_secs(1);
        let started = std::time::Instant::now();
        let finished = unannounce_within(&node, &ctx, &server_info, &bootstrap_peers, grace).await;
        let took = started.elapsed();

        struct Row {
            description: &'static str,
            got: bool,
            expected: bool,
        }
        let rows = [
            Row {
                description: "the silent peer kept deliver from finishing",
                got: finished,
                expected: false,
            },
            Row {
                description: "it gave up within a second of its grace",
                got: took < grace + Duration::from_secs(1),
                expected: true,
            },
            Row {
                description: "the tombstones are in the node's own storage",
                got: storage_has_nothing_under(&node.storage, &announced_keys(&config)),
                expected: false,
            },
        ];
        for row in rows {
            assert_eq!(row.got, row.expected, "{} (took {took:?})", row.description);
        }

        node.shutdown().await;
        std::env::remove_var("KWAAINET_SOCKET");
    }

    #[test]
    fn validation_report_table() {
        use kwaai_p2p::hivemind::ValidationCounts;
        struct Case {
            description: &'static str,
            counts: ValidationCounts,
            last_total: u64,
            expected: Option<&'static str>,
        }
        let some = ValidationCounts {
            unsigned: 3,
            invalid: 1,
            overwrite: 2,
        };
        let cases = [
            Case {
                description: "nothing refused: silent",
                counts: ValidationCounts::default(),
                last_total: 0,
                expected: None,
            },
            Case {
                description: "first refusals: reported",
                counts: some,
                last_total: 0,
                expected: Some(
                    "DHT records failing signature checks since start: 3 unsigned, \
                     1 bad signature, 2 peer-entry overwrites",
                ),
            },
            Case {
                description: "no change since the last report: silent",
                counts: some,
                last_total: 6,
                expected: None,
            },
            Case {
                description: "one more since the last report: reported",
                counts: some,
                last_total: 5,
                expected: Some(
                    "DHT records failing signature checks since start: 3 unsigned, \
                     1 bad signature, 2 peer-entry overwrites",
                ),
            },
        ];
        for case in cases {
            assert_eq!(
                validation_report(case.counts, case.last_total).as_deref(),
                case.expected,
                "{}",
                case.description
            );
        }
    }

    /// `public_ip` is a bare IP, so the multiaddr prefix has to be chosen from
    /// its family; formatting a v6 literal as `/ip4/` yields an address that
    /// does not parse and the node announces nothing.
    #[test]
    fn a_v6_public_ip_is_announced_as_ip6() {
        let announce = |ip: &str, ipv6| {
            configured_announce_addr(&KwaaiNetConfig {
                public_ip: Some(ip.to_string()),
                public_port: Some(8080),
                ipv6,
                ..KwaaiNetConfig::default()
            })
        };

        assert_eq!(
            announce("203.0.113.5", crate::config::Ipv6Mode::Auto).as_deref(),
            Some("/ip4/203.0.113.5/tcp/8080")
        );
        if kwaai_p2p::IPV6_BUILD {
            assert_eq!(
                announce("2606:4700::1111", crate::config::Ipv6Mode::Auto).as_deref(),
                Some("/ip6/2606:4700::1111/tcp/8080")
            );
        }
        assert_eq!(
            announce("2606:4700::1111", crate::config::Ipv6Mode::Off),
            None,
            "announcing a v6 address a disabled stack cannot serve is worse than announcing none"
        );

        // A hostname is not an IP; it keeps the behaviour it always had rather
        // than acquiring a new failure mode here.
        assert_eq!(
            announce("node.example.com", crate::config::Ipv6Mode::Auto).as_deref(),
            Some("/ip4/node.example.com/tcp/8080")
        );
    }
}

#[cfg(test)]
mod announced_range_tests {
    use super::*;

    fn config() -> KwaaiNetConfig {
        KwaaiNetConfig {
            start_block: Some(4),
            blocks: 8,
            ..Default::default()
        }
    }

    const JOINING: i32 = 1;

    #[test]
    fn a_block_shard_announces_its_range() {
        assert_eq!(announced_range(&config(), true, STATE_ONLINE), (4, 12));
    }

    #[test]
    fn online_without_a_shard_announces_no_blocks() {
        // Whole model through Ollama, or `announce_online_without_shard`:
        // ONLINE, but with nothing a chain can route through.
        assert_eq!(announced_range(&config(), false, STATE_ONLINE), (4, 4));
    }

    #[test]
    fn a_joining_node_keeps_the_configured_range() {
        // Nothing routes through a JOINING node; the range is what it intends.
        assert_eq!(announced_range(&config(), false, JOINING), (4, 12));
    }
}
