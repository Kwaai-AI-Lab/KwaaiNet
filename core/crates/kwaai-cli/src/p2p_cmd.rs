//! `kwaainet p2p` — live diagnostics for the local node
//!
//! All commands talk only to the local node, through its `Network` service
//! (kwaai-p2p's `proto/network.proto`, over kwaai-rpc). `info` and `peers
//! list` return the node's in-memory view; `peers find` issues an active
//! Kademlia lookup through it; `peers send` and `probe` call a peer on one of
//! the protocols `PeerCall` allows.

use crate::config_ext::NodeConfigExt as _;
use anyhow::{Context, Result};
use kwaai_p2p::network::grpc::{pb, reason, reply_too_large, NetworkClient};
use kwaai_p2p::network::peer_call::PROBE_PROTO;
use kwaai_p2p::network::Reason;
use libp2p::{Multiaddr, PeerId};

use crate::cli::{P2pAction, P2pArgs, PeersAction, PeersArgs, ProbeArgs};
use crate::display::*;
use crate::peers_view::{classify_addr, ConnKind};

pub async fn run(args: P2pArgs) -> Result<()> {
    match args.action {
        P2pAction::Info => info().await,
        P2pAction::Peers(p) => peers(p).await,
        P2pAction::Probe(p) => probe(p).await,
    }
}

async fn peers(args: PeersArgs) -> Result<()> {
    match args.action {
        PeersAction::List => peers_list().await,
        PeersAction::Find { peer_id, timeout } => peers_find(peer_id, timeout).await,
        PeersAction::Connect {
            addr,
            peer,
            message,
        } => peers_connect(addr, peer, message).await,
        PeersAction::Send {
            peer,
            proto,
            message,
            payload_hex,
            payload_bin,
            stdin,
            timeout,
        } => {
            peers_send(
                peer,
                proto,
                message,
                payload_hex,
                payload_bin,
                stdin,
                timeout,
            )
            .await
        }
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// The local node's `Network` service.
pub(crate) type Client = NetworkClient<kwaai_rpc::Connection>;

/// Connect to the local node's `Network` service, or print the standard "node
/// not running" message and return `Ok(None)` so the caller exits cleanly with
/// status 0. Any other failure (a token the node refuses) is an error.
pub(crate) async fn connect_node() -> Result<Option<Client>> {
    match kwaai_rpc::connect(&kwaai_config::run_dir()).await {
        Ok(conn) => Ok(Some(NetworkClient::new(conn))),
        Err(kwaai_rpc::Error::NotRunning) => {
            print_error("Cannot connect to the KwaaiNet node — is it running?");
            print_info("Start it:     kwaainet start --daemon");
            print_info("Check status: kwaainet status");
            print_info("View logs:    kwaainet logs --follow");
            print_separator();
            Ok(None)
        }
        Err(e) => Err(anyhow::anyhow!(e)),
    }
}

/// Whether a failed `DhtLookup` is a lookup that ran and did not find the
/// peer, rather than one the node could not do.
fn lookup_missed(reason: Option<Reason>) -> bool {
    matches!(reason, Some(Reason::NotFound | Reason::Timeout))
}

/// What to print for a failed call: the node's own message, or kwaai-rpc's
/// wording when the node is too old to know the service or refused the token.
fn failure(status: kwaai_rpc::tonic::Status) -> String {
    match kwaai_rpc::Error::from(status) {
        kwaai_rpc::Error::Status(s) => s.message().to_string(),
        other => other.to_string(),
    }
}

/// What `node-health` prints for the p2p node when `Network.Peers` failed.
/// Only a node that is not there (`NotRunning`, or a transport failure with
/// no `ErrorInfo`) is "unreachable". An older node that does not serve
/// `Network`, or a refused token, gets kwaai-rpc's own words ("update and
/// restart the node"), and a typed refusal gets the node's message: the node
/// is running in all three.
pub(crate) fn p2p_unavailable(e: &kwaai_rpc::Error) -> String {
    match e {
        kwaai_rpc::Error::NotRunning => "❌ unreachable".to_string(),
        kwaai_rpc::Error::Status(s) if reason(s).is_none() => "❌ unreachable".to_string(),
        kwaai_rpc::Error::Status(s) => format!("❌ {}", s.message()),
        other => format!("⚠️  {other}"),
    }
}

/// Whether `PeerCall` itself turned the call down — a protocol off its list,
/// an oversized payload, this node's own peer id — so nothing was sent. An
/// oversized *reply* is `TOO_LARGE` too, but the call went out and came back:
/// that is a failed call, not a refusal.
fn refused_by_policy(status: &kwaai_rpc::tonic::Status) -> bool {
    match reason(status) {
        Some(Reason::ProtocolRefused | Reason::OwnPeer) => true,
        Some(Reason::TooLarge) => !reply_too_large(status),
        _ => false,
    }
}

/// A multiaddr string from the node, or a marker when it does not parse.
fn fmt_addr(addr: &str) -> String {
    match addr.parse::<Multiaddr>() {
        Ok(m) => m.to_string(),
        Err(_) => format!("{addr} (unparseable)"),
    }
}

/// Backwards-compat shim retained so `info` keeps working unchanged.
fn is_relayed(m: &Multiaddr) -> bool {
    classify_addr(m) == ConnKind::Relay
}

/// Inline ANSI label for a `ConnKind`. Green for direct, yellow for relay.
/// Keeping ANSI inline avoids pulling in a colour crate for two strings.
fn fmt_kind(k: ConnKind) -> &'static str {
    match k {
        ConnKind::Direct => "\x1b[32m[direct]\x1b[0m",
        ConnKind::Relay => "\x1b[33m[ relay]\x1b[0m",
    }
}

// ---------------------------------------------------------------------------
// info
// ---------------------------------------------------------------------------

async fn info() -> Result<()> {
    let Some(mut client) = connect_node().await? else {
        return Ok(());
    };

    let reply = client
        .peers(pb::PeersRequest {})
        .await
        .map_err(|s| anyhow::anyhow!("Network.Peers failed: {}", failure(s)))?
        .into_inner();
    let me = reply.self_status.unwrap_or_default();
    let peer_id = me.peer_id;

    let addrs: Vec<Multiaddr> = me
        .listen_addrs
        .iter()
        .filter_map(|a| a.parse().ok())
        .collect();

    print_box_header("🛰  KwaaiNet P2P — Local Node Identity");
    println!("  Peer ID:  {}", peer_id);
    println!();

    if addrs.is_empty() {
        println!("  Addresses: (none reported by the node)");
        print_warning(
            "The node hasn't reported any listen addresses yet. \
             It may have just started — try again in a few seconds.",
        );
    } else {
        println!("  Addresses ({}):", addrs.len());
        for a in &addrs {
            let kind = if is_relayed(a) { "relay" } else { "direct" };
            println!("    [{:>6}] {}", kind, a);
        }
    }

    // The configured mode, not the running state: this reads the on-disk
    // config, and a v6 bind the OS refused shows up in `network` instead.
    if let Ok(cfg) = crate::config::KwaaiNetConfig::load_or_create() {
        println!("  IPv6 mode: {}", cfg.ipv6());
    }

    println!();
    let direct_count = addrs.iter().filter(|a| !is_relayed(a)).count();
    let relay_count = addrs.len() - direct_count;
    if addrs.is_empty() {
        print_info("Reachability: unknown (no addresses yet)");
    } else if direct_count > 0 && relay_count == 0 {
        print_info("Reachability: direct addresses only — looks publicly reachable");
    } else if direct_count > 0 {
        print_info(&format!(
            "Reachability: mixed ({} direct, {} via relay) — partially reachable",
            direct_count, relay_count
        ));
    } else {
        print_info(&format!(
            "Reachability: relay-only ({} circuit addrs) — likely behind NAT",
            relay_count
        ));
    }
    print_separator();
    Ok(())
}

// ---------------------------------------------------------------------------
// peers list / info / find
// ---------------------------------------------------------------------------

async fn peers_list() -> Result<()> {
    let Some(mut client) = connect_node().await? else {
        return Ok(());
    };

    let reply = client
        .peers(pb::PeersRequest {})
        .await
        .map_err(|s| anyhow::anyhow!("Network.Peers failed: {}", failure(s)))?
        .into_inner();
    let peers = reply.connected;

    print_box_header("🛰  KwaaiNet P2P — Active Connections");

    if peers.is_empty() {
        println!("  (no active connections)");
        print_separator();
        return Ok(());
    }

    // The node has already labelled and ordered the rows: bootstrap first
    // (regardless of conn kind), then trusted relay, then plain direct, then
    // via-relay, and by peer ID within each group, so output is stable across
    // polls. The same order every other surface of the network view uses.
    let mut direct = 0usize;
    let mut relayed = 0usize;
    let mut bootstrap_hits = 0usize;
    let mut trusted_relay_hits = 0usize;
    for p in &peers {
        let kind = if p.kind == pb::ConnKind::Relay as i32 {
            ConnKind::Relay
        } else {
            ConnKind::Direct
        };
        match kind {
            ConnKind::Direct => direct += 1,
            ConnKind::Relay => relayed += 1,
        }
        if p.is_bootstrap {
            bootstrap_hits += 1;
        }
        if p.is_trusted_relay {
            trusted_relay_hits += 1;
        }

        // Cyan for bootstrap, gold (256-color 220) for trusted relay — both
        // surface configuration that the user explicitly chose. Inline ANSI
        // avoids a colour-crate dep for two strings; if colour use spreads,
        // revisit.
        let label = if p.is_bootstrap {
            "  \x1b[36m(bootstrap)\x1b[0m"
        } else if p.is_trusted_relay {
            "  \x1b[38;5;220m(trusted relay)\x1b[0m"
        } else {
            ""
        };
        let preview = if p.addr.is_empty() {
            "(no addrs)".to_string()
        } else {
            fmt_addr(&p.addr)
        };
        println!("  {} {}{}", fmt_kind(kind), p.peer_id, label);
        println!("           {}", preview);
    }

    println!();
    print_info(&format!(
        "Total {} connection(s): {} direct, {} via relay; \
         {} to bootstrap peer(s), {} to trusted relay(s)",
        peers.len(),
        direct,
        relayed,
        bootstrap_hits,
        trusted_relay_hits
    ));
    print_info(
        "Each row is one live connection — a peer with both a direct and a \
         relay path (e.g. during a hole-punch upgrade) appears twice.",
    );
    print_separator();
    Ok(())
}

async fn peers_find(peer_id_str: String, timeout: i64) -> Result<()> {
    let target: PeerId = peer_id_str
        .parse()
        .context("invalid peer ID (expected base58, e.g. 12D3KooW…)")?;

    let Some(mut client) = connect_node().await? else {
        return Ok(());
    };

    print_box_header("🛰  KwaaiNet P2P — DHT Peer Lookup");
    println!("  Looking up: {}", target.to_base58());
    println!("  Timeout:    {}s", timeout);
    println!();

    let lookup = pb::DhtLookupRequest {
        peer_id: target.to_base58(),
        // `--timeout` is at least 1 (clap), so 0, the node's default, is
        // never sent.
        timeout_secs: timeout.clamp(1, u32::MAX as i64) as u32,
    };
    match client.dht_lookup(lookup).await {
        Ok(reply) => {
            let addrs = reply.into_inner().addrs;
            if addrs.is_empty() {
                println!("  Found in DHT, but no addresses advertised.");
            } else {
                println!("  Addresses advertised in DHT ({}):", addrs.len());
                // Append `/p2p/<peer-id>` to each address so the printed
                // form is directly usable as `peers connect --addr …`.
                // Kademlia returns addresses without the trailing
                // `/p2p/<self>` because the DHT entry is keyed on the peer
                // ID anyway, but the CLI consumer needs the full form.
                for a in &addrs {
                    match a.parse::<Multiaddr>() {
                        Ok(m) => {
                            let kind = if is_relayed(&m) { "relay" } else { "direct" };
                            let with_dest = m.with(libp2p::multiaddr::Protocol::P2p(target));
                            println!("    [{:>6}] {}", kind, with_dest);
                        }
                        Err(_) => println!("    [   ?   ] {a} (unparseable)"),
                    }
                }
            }
        }
        Err(status) => {
            if lookup_missed(reason(&status)) {
                print_warning(&format!("not found in DHT (timeout: {}s)", timeout));
                print_info(
                    "Either the peer hasn't published its addresses, or the \
                     lookup didn't finish in time. Try a longer --timeout.",
                );
            } else {
                // The node could not do the lookup (not ready, too old, a
                // refused argument, no route): not a lookup result, so say
                // what it was.
                print_error(&format!("DHT lookup failed: {}", failure(status)));
            }
        }
    }
    print_separator();
    Ok(())
}

// ---------------------------------------------------------------------------
// peers connect — manual dial + optional hello DM
// ---------------------------------------------------------------------------

async fn peers_connect(
    addr: Option<String>,
    peer: Option<String>,
    message: Option<String>,
) -> Result<()> {
    let Some(mut client) = connect_node().await? else {
        return Ok(());
    };

    // Resolve the input form (--addr | --peer) to a (multiaddr_to_dial,
    // dest_peer_id) pair. clap's `required_unless_present` enforces that
    // exactly one of the two is set.
    let (multiaddr, dest_peer) = match (addr, peer) {
        (Some(a), None) => match resolve_addr(&a) {
            Ok(pair) => pair,
            Err(e) => {
                print_error(&format!("--addr rejected: {}", e));
                print_separator();
                return Ok(());
            }
        },
        (None, Some(p)) => {
            let target: PeerId = match p.parse() {
                Ok(p) => p,
                Err(e) => {
                    print_error(&format!("--peer is not a valid base58 peer ID: {}", e));
                    print_separator();
                    return Ok(());
                }
            };
            match resolve_peer(&mut client, target).await {
                Ok(pair) => pair,
                Err(e) => {
                    print_error(&format!("--peer DHT lookup failed: {}", e));
                    print_separator();
                    return Ok(());
                }
            }
        }
        // clap should make these unreachable, but be explicit.
        (Some(_), Some(_)) | (None, None) => {
            print_error("specify exactly one of --addr or --peer");
            print_separator();
            return Ok(());
        }
    };

    print_box_header("🛰  KwaaiNet P2P — Manual Dial");
    println!("  Target peer: {}", dest_peer);
    println!("  Multiaddr:   {}", multiaddr);
    println!();

    let dial = pb::ConnectRequest {
        addr: multiaddr,
        ..Default::default()
    };
    if let Err(status) = client.connect(dial).await {
        print_error(&format!("connect_peer failed: {}", failure(status)));
        print_separator();
        return Ok(());
    }
    print_success("Connected.");

    if let Some(msg) = message {
        let hello = pb::PeerHelloRequest {
            peer_id: dest_peer.to_base58(),
            message: msg.into_bytes(),
        };
        match client.peer_hello(hello).await {
            Ok(reply) => {
                print_success(&format!("Sent hello to {} — see their logs.", dest_peer));
                print_response(&reply.into_inner().response);
            }
            Err(status) => print_error(&format!("hello send failed: {}", failure(status))),
        }
    } else {
        print_info("Pass --message <text> to send a hello DM that the peer logs.");
    }
    print_separator();
    Ok(())
}

/// Parse an `--addr` multiaddr and identify the destination peer ID.
///
/// For a relay'd address (`…/p2p/<RELAY>/p2p-circuit/p2p/<DEST>`) the
/// destination is the LAST `/p2p/` component. We refuse multiaddrs where
/// `/p2p-circuit` is present but no `/p2p/<peer>` follows it — those addresses
/// (as returned by the DHT) name only the relay, not the destination,
/// and dialing them is almost certainly a copy-paste mistake. The user wanted
/// to reach the peer, not the relay.
fn resolve_addr(addr: &str) -> Result<(String, PeerId)> {
    let maddr: Multiaddr = addr.parse().context("parse --addr as multiaddr")?;

    let mut last_p2p_was_after_circuit = !is_relayed(&maddr);
    let mut saw_circuit = false;
    let mut last_p2p = None;
    for proto in maddr.iter() {
        match proto {
            libp2p::multiaddr::Protocol::P2pCircuit => {
                saw_circuit = true;
                // Reset: only `/p2p/` components AFTER the circuit hop name
                // the destination. A `/p2p/` before the circuit names the
                // relay.
                last_p2p = None;
            }
            libp2p::multiaddr::Protocol::P2p(hash) => {
                last_p2p = Some(hash);
                if saw_circuit {
                    last_p2p_was_after_circuit = true;
                }
            }
            _ => {}
        }
    }

    let dest_hash = last_p2p.context(
        "multiaddr has no /p2p/<peer-id> component — pass a complete address \
         like /ip4/<IP>/tcp/<PORT>/p2p/<PEER-ID> or use --peer to look it up \
         in the DHT",
    )?;

    if saw_circuit && !last_p2p_was_after_circuit {
        anyhow::bail!(
            "multiaddr ends with /p2p-circuit but has no /p2p/<destination> \
             after it — this names only the relay, not the peer you want to \
             reach. Append /p2p/<destination-peer-id> to the multiaddr, or \
             use --peer <peer-id> to let the CLI do the DHT lookup for you."
        );
    }

    let dest_peer = PeerId::from_multihash(dest_hash.into())
        .map_err(|e| anyhow::anyhow!("invalid peer multihash in /p2p/: {:?}", e))?;
    Ok((maddr.to_string(), dest_peer))
}

/// Look up `target` in the DHT and pick a multiaddr to dial. Prefers a direct
/// address; falls back to the first relay'd address. Always appends
/// `/p2p/<target>` so the returned multiaddr names the destination
/// (Kademlia returns addresses without the trailing `/p2p/<self>` since the
/// DHT entry is keyed on the peer ID anyway).
async fn resolve_peer(client: &mut Client, target: PeerId) -> Result<(String, PeerId)> {
    let lookup = pb::DhtLookupRequest {
        peer_id: target.to_base58(),
        // The node's default (60 s). The control socket ignored the 10 s this
        // once asked for, so enforcing it would fail slow walks that passed.
        timeout_secs: 0,
    };
    let addrs = client
        .dht_lookup(lookup)
        .await
        .map_err(|s| anyhow::anyhow!("dht_find_peer: {}", failure(s)))?
        .into_inner()
        .addrs;
    if addrs.is_empty() {
        anyhow::bail!("peer found in DHT but no addresses advertised");
    }

    let parsed: Vec<Multiaddr> = addrs.iter().filter_map(|a| a.parse().ok()).collect();
    if parsed.is_empty() {
        anyhow::bail!("DHT returned addresses but none parsed as a multiaddr");
    }

    // Prefer direct over relay'd. If both kinds are present a direct dial is
    // always faster and gives hole-punching nothing to work on.
    let pick = parsed
        .iter()
        .find(|m| !is_relayed(m))
        .or_else(|| parsed.first())
        .expect("parsed is non-empty");

    let with_dest = pick.clone().with(libp2p::multiaddr::Protocol::P2p(target));
    Ok((with_dest.to_string(), target))
}

// ---------------------------------------------------------------------------
// peers send — invoke a unary RPC on a connected peer
// ---------------------------------------------------------------------------

async fn peers_send(
    peer: String,
    proto: String,
    message: Option<String>,
    payload_hex: Option<String>,
    payload_bin: Option<std::path::PathBuf>,
    stdin: bool,
    timeout_secs: u64,
) -> Result<()> {
    let payload = match resolve_payload(message, payload_hex, payload_bin, stdin) {
        Ok(bytes) => bytes,
        Err(e) => {
            print_error(&format!("payload: {}", e));
            print_separator();
            return Ok(());
        }
    };

    let dest_peer: PeerId = match peer.parse() {
        Ok(p) => p,
        Err(e) => {
            print_error(&format!("invalid recipient peer ID: {}", e));
            print_separator();
            return Ok(());
        }
    };

    let Some(mut client) = connect_node().await? else {
        return Ok(());
    };

    print_box_header("🛰  KwaaiNet P2P — Unary RPC");
    println!("  To:      {}", dest_peer);
    println!("  Proto:   {}", proto);
    println!("  Payload: {} bytes", payload.len());
    println!("  Timeout: {}s", timeout_secs);
    println!();

    let call = pb::PeerCallRequest {
        peer_id: dest_peer.to_base58(),
        protocol: proto,
        payload,
        timeout_ms: timeout_ms(timeout_secs),
    };
    match client.peer_call(call).await {
        Ok(reply) => {
            print_success("Sent.");
            print_response(&reply.into_inner().response);
        }
        Err(status) if reason(&status) != Some(Reason::Timeout) => {
            print_error(&format!("call_unary_handler failed: {}", failure(status)))
        }
        Err(_) => {
            print_error(&format!(
                "no response within {}s — recipient may not handle this protocol, \
                 or the handler hung on the payload. Try a longer --timeout.",
                timeout_secs
            ));
        }
    }
    print_separator();
    Ok(())
}

/// A `--timeout` in seconds as `PeerCall`'s budget. The node caps it, and
/// zero would mean "the node's default", so the smallest budget sent is 1 ms.
fn timeout_ms(secs: u64) -> u32 {
    secs.saturating_mul(1000).clamp(1, u32::MAX as u64) as u32
}

/// Resolve the user's payload-source flags to the concrete bytes that go on
/// the wire. Exactly one source must be set; clap groups them but doesn't
/// enforce one-and-only-one across the whole set, so we validate here.
fn resolve_payload(
    message: Option<String>,
    payload_hex: Option<String>,
    payload_bin: Option<std::path::PathBuf>,
    stdin: bool,
) -> Result<Vec<u8>> {
    let sources: Vec<&str> = [
        message.as_ref().map(|_| "--message"),
        payload_hex.as_ref().map(|_| "--payload-hex"),
        payload_bin.as_ref().map(|_| "--payload-bin"),
        stdin.then_some("--stdin"),
    ]
    .into_iter()
    .flatten()
    .collect();
    match sources.len() {
        0 => anyhow::bail!(
            "no payload — pass exactly one of --message, --payload-hex, \
             --payload-bin, or --stdin"
        ),
        1 => {}
        _ => anyhow::bail!(
            "multiple payload sources given ({}); pass exactly one",
            sources.join(", ")
        ),
    }

    if let Some(text) = message {
        return Ok(text.into_bytes());
    }
    if let Some(hex_str) = payload_hex {
        let stripped: String = hex_str.chars().filter(|c| !c.is_whitespace()).collect();
        return hex::decode(&stripped).context("decode --payload-hex");
    }
    if let Some(path) = payload_bin {
        return std::fs::read(&path)
            .with_context(|| format!("read --payload-bin {}", path.display()));
    }
    if stdin {
        use std::io::Read;
        let mut buf = Vec::new();
        std::io::stdin()
            .read_to_end(&mut buf)
            .context("read --stdin")?;
        return Ok(buf);
    }
    unreachable!("payload source validation above ensures one is set")
}

/// Display response bytes uniformly: short summary, then either UTF-8 text
/// (if the bytes are printable) or hex. Mirrors what curl-style tools do
/// and avoids guessing the wire format the protocol owns.
fn print_response(resp: &[u8]) {
    if resp.is_empty() {
        print_info("Response: (empty)");
        return;
    }
    match std::str::from_utf8(resp) {
        Ok(s) if s.chars().all(|c| !c.is_control() || c == '\n' || c == '\t') => {
            print_info(&format!("Response ({} bytes): {}", resp.len(), s));
        }
        _ => {
            let preview: String = resp
                .iter()
                .take(64)
                .map(|b| format!("{:02x}", b))
                .collect::<Vec<_>>()
                .join(" ");
            let suffix = if resp.len() > 64 { " …" } else { "" };
            print_info(&format!(
                "Response ({} bytes): {}{}",
                resp.len(),
                preview,
                suffix
            ));
        }
    }
}

// ---------------------------------------------------------------------------
// probe
// ---------------------------------------------------------------------------

/// What a single call tells us about the path, as distinct from whether it
/// "succeeded" — a refusal is the expected result and a perfectly good sample.
#[derive(Debug, PartialEq, Eq)]
enum Sample {
    /// A handler replied. Full round trip, and the protocol is served.
    Served,
    /// The peer refused the protocol. Still a full round trip — it crossed the
    /// network and came back — so it remains a valid latency sample and stays
    /// in the statistics.
    ///
    /// It is a separate variant from `Served` only so the *report* can say so.
    /// Folding the two together is what let the probe print a bare `✅ 23.9 ms`
    /// against a peer that serves nothing at the named protocol (#145): correct
    /// as latency, and read by every human as a reachability claim.
    Refused(String),
    /// Never reached the peer, so the elapsed time measures a local failure
    /// (no route, dial failed, timeout) and must not enter the statistics.
    NoRoundTrip(String),
}

impl Sample {
    /// Whether this call crossed the network and came back — the question the
    /// latency statistics care about. A refusal did.
    fn round_tripped(&self) -> bool {
        matches!(self, Sample::Served | Sample::Refused(_))
    }
}

/// Classify a call outcome. Refusal is success for our purposes; anything that
/// failed before reaching the peer is not a latency sample at all.
///
/// Decided from the `ErrorInfo` reason the node attaches, never from the
/// message: `PEER_REFUSED` is the peer turning the protocol down during
/// negotiation (the default probe protocol's whole point), and `PEER_ERROR`
/// is its handler running and answering with an error — a reply, so served.
/// The probe protocol is `PROBE_PROTO`, which this project undertakes never to
/// implement: any node refuses it, and the refusal still crosses the network.
fn classify(result: Result<Vec<u8>, kwaai_rpc::tonic::Status>) -> Sample {
    match result {
        Ok(_) => Sample::Served,
        Err(status) => match reason(&status) {
            Some(Reason::PeerRefused) => Sample::Refused(status.message().to_string()),
            Some(Reason::PeerError) => Sample::Served,
            _ => Sample::NoRoundTrip(failure(status)),
        },
    }
}

/// min / median / max / mean over the samples, in milliseconds.
///
/// Median rather than mean is the headline elsewhere in the output because a
/// single scheduling hiccup skews a small sample's mean noticeably.
fn summarize(samples: &[f64]) -> Option<(f64, f64, f64, f64)> {
    if samples.is_empty() {
        return None;
    }
    let mut s = samples.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).expect("no NaN in elapsed times"));
    let median = if s.len().is_multiple_of(2) {
        (s[s.len() / 2 - 1] + s[s.len() / 2]) / 2.0
    } else {
        s[s.len() / 2]
    };
    let mean = s.iter().sum::<f64>() / s.len() as f64;
    Some((s[0], median, s[s.len() - 1], mean))
}

/// One call, timed, with the outcome classified. The clock covers exactly the
/// call, so a timeout contributes its own duration and nothing else.
///
/// The node enforces the timeout; a policy refusal (`PeerCall` turned the
/// call down, nothing sent) comes back as the `Err`, since no sample can
/// follow it.
async fn timed_call(
    client: &Client,
    call: &pb::PeerCallRequest,
) -> Result<(Sample, f64), kwaai_rpc::tonic::Status> {
    let mut client = client.clone();
    let t = std::time::Instant::now();
    let outcome = match client.peer_call(call.clone()).await {
        Ok(reply) => Ok(reply.into_inner().response),
        Err(status) if refused_by_policy(&status) => return Err(status),
        Err(status) => Err(status),
    };
    Ok((classify(outcome), t.elapsed().as_secs_f64() * 1000.0))
}

async fn probe(args: ProbeArgs) -> Result<()> {
    let dest_peer: PeerId = match args.peer.parse() {
        Ok(p) => p,
        Err(e) => {
            print_error(&format!("invalid peer ID: {}", e));
            print_separator();
            return Ok(());
        }
    };

    if args.count == 0 {
        print_error("--count must be at least 1");
        print_separator();
        return Ok(());
    }

    let Some(client) = connect_node().await? else {
        return Ok(());
    };

    let proto = args
        .proto
        .clone()
        .unwrap_or_else(|| PROBE_PROTO.to_string());
    let payload = vec![b'k'; args.payload_bytes];

    print_box_header("🛰  KwaaiNet P2P — Latency Probe");
    println!("  Peer:    {}", dest_peer);
    println!(
        "  Proto:   {}{}",
        proto,
        if args.proto.is_none() {
            "  (unimplemented by design — a refusal is a full round trip)"
        } else {
            ""
        }
    );
    println!("  Payload: {} bytes", payload.len());
    println!("  Calls:   {} (plus 1 warm-up, excluded)", args.count);
    println!();

    let call = pb::PeerCallRequest {
        peer_id: dest_peer.to_base58(),
        protocol: proto.clone(),
        payload,
        timeout_ms: timeout_ms(args.timeout),
    };

    // Warm-up, discarded: a first call to a peer that is connected but idle can
    // include work the steady state does not repeat.
    let warm = match timed_call(&client, &call).await {
        Ok((sample, _)) => sample,
        Err(status) => {
            print_error(&format!("probe refused: {}", failure(status)));
            print_separator();
            return Ok(());
        }
    };
    if let Sample::NoRoundTrip(e) = warm {
        print_error(&format!("could not reach the peer: {e}"));
        print_info("The peer must already be connected — check: kwaainet p2p peers list");
        print_info("To establish a connection first: kwaainet p2p peers connect --peer <ID>");
        print_separator();
        return Ok(());
    }

    let mut samples = Vec::with_capacity(args.count);
    let mut failures = Vec::new();
    let mut refusals = Vec::new();
    for _ in 0..args.count {
        // The warm-up would have had a policy refusal; should one appear
        // anyway, it is counted as a failed call, never silently dropped.
        let result = match timed_call(&client, &call).await {
            Ok(r) => r,
            Err(status) => {
                failures.push(failure(status));
                continue;
            }
        };
        match result {
            (Sample::Served, ms) => samples.push(ms),
            // A refusal is still a latency sample; it is also the answer to
            // "does this peer serve this protocol", so it is counted twice over.
            (Sample::Refused(e), ms) => {
                samples.push(ms);
                refusals.push(e);
            }
            (Sample::NoRoundTrip(e), _) => failures.push(e),
        }
    }

    // Refusal is the *expected* outcome for the default protocol, which is
    // deliberately unimplemented — saying so there would be noise. It is only
    // notable when the caller named a protocol and expected it to be served.
    let proto_was_named = args.proto.is_some();
    let all_refused = !refusals.is_empty() && refusals.len() == samples.len();

    match summarize(&samples) {
        Some((min, median, max, mean)) => {
            // When every call was refused and the caller named the protocol,
            // the headline is that the protocol is not there. The latency is
            // still true and still printed — it just is not the finding, and a
            // ✅ against it is what made this probe misreport (#145).
            let headline = format!("Round-trip time: {median:.1} ms (median)");
            if all_refused && proto_was_named {
                print_warning(&headline);
            } else {
                print_success(&headline);
            }
            println!(
                "  min {min:.1} ms   median {median:.1} ms   max {max:.1} ms   mean {mean:.1} ms   \
                 n={}",
                samples.len()
            );
        }
        None => {
            print_error("No call completed a round trip.");
            for e in failures.iter().take(3) {
                print_info(e);
            }
            print_separator();
            return Ok(());
        }
    }

    if !failures.is_empty() {
        print_warning(&format!(
            "{} of {} calls never reached the peer and were excluded",
            failures.len(),
            args.count
        ));
    }

    // The refusal itself. Without this the output is a bare latency figure that
    // reads as "the peer serves this", which is how the probe nearly produced a
    // false PASS while validating #137.
    if !refusals.is_empty() {
        if proto_was_named {
            print_warning(&format!(
                "{} of {} calls were REFUSED — the peer does not serve {proto}",
                refusals.len(),
                samples.len()
            ));
            if let Some(e) = refusals.first() {
                print_info(e);
            }
            if all_refused {
                print_info(
                    "The time above measures the round trip to the refusal, not this protocol.",
                );
            }
        } else {
            // Default protocol: the refusal is the measurement working as
            // intended, and is positive evidence the peer answered.
            print_info(&format!(
                "{} of {} calls were refused, as expected for the probe protocol \
                 — the peer answered every one",
                refusals.len(),
                samples.len()
            ));
        }
    }

    if let Some(n) = args.concurrency {
        if n >= 2 {
            println!();
            let t = std::time::Instant::now();
            let calls = (0..n).map(|_| timed_call(&client, &call));
            let results = futures::future::join_all(calls).await;
            let wall = t.elapsed().as_secs_f64() * 1000.0;
            let ok = results
                .iter()
                .filter(|r| r.as_ref().is_ok_and(|(s, _)| s.round_tripped()))
                .count();
            let serial_estimate = summarize(&samples).map(|(_, m, _, _)| m * n as f64);
            print_info(&format!(
                "{n} concurrent calls completed in {wall:.1} ms ({ok}/{n} round-tripped)"
            ));
            if let Some(est) = serial_estimate {
                print_info(&format!(
                    "Run one at a time that would be ~{est:.0} ms — {:.1}x overlap",
                    est / wall
                ));
            }
        } else {
            print_warning("--concurrency below 2 measures nothing; skipped");
        }
    }

    print_separator();
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Only a lookup that ran and missed is worded as "not found"; every
    /// other reason, and a status with none, shows the node's own message.
    #[test]
    fn only_a_miss_or_a_timeout_reads_as_not_found() {
        for r in Reason::ALL {
            let want = matches!(r, Reason::NotFound | Reason::Timeout);
            assert_eq!(lookup_missed(Some(r)), want, "{r:?}");
        }
        assert!(!lookup_missed(None));
    }

    use super::*;

    use kwaai_p2p::network::grpc::status;
    use kwaai_p2p::network::NetworkError;

    /// The shape `classify` takes, so a test reads as the call it stands for.
    #[allow(clippy::result_large_err)]
    fn failed(e: NetworkError) -> Result<Vec<u8>, kwaai_rpc::tonic::Status> {
        Err(status(&e))
    }

    #[test]
    fn a_refused_protocol_is_a_valid_round_trip() {
        // The whole probe rests on this: the default protocol is refused, and
        // that refusal is the measurement, not an error.
        let s = classify(failed(NetworkError::Unsupported(PROBE_PROTO.into())));
        assert!(matches!(s, Sample::Refused(_)));
        assert!(s.round_tripped(), "a refusal is still a latency sample");
    }

    /// The reason decides, not the wording: a refusal whose text says nothing
    /// about support is still a refusal, and text that does is not one.
    #[test]
    fn the_reason_decides_not_the_message() {
        let mut refused = status(&NetworkError::Unsupported("x".into()));
        refused = kwaai_rpc::tonic::Status::with_details(
            refused.code(),
            "entirely different words",
            refused.details().to_vec().into(),
        );
        assert!(matches!(classify(Err(refused)), Sample::Refused(_)));
        let dial = NetworkError::Peer(kwaai_p2p::P2PError::DialFailed(
            "remote does not support protocol".into(),
        ));
        assert!(matches!(classify(failed(dial)), Sample::NoRoundTrip(_)));
    }

    #[test]
    fn a_successful_reply_is_a_round_trip() {
        assert_eq!(classify(Ok(b"ok".to_vec())), Sample::Served);
        assert!(classify(Ok(b"ok".to_vec())).round_tripped());
    }

    /// The handler ran and answered with its error arm: the protocol is
    /// served, and the call was a full round trip.
    #[test]
    fn a_handler_error_is_a_served_round_trip() {
        let s = classify(failed(NetworkError::Remote("bad payload".into())));
        assert_eq!(s, Sample::Served);
    }

    #[test]
    fn a_refusal_is_distinguishable_from_a_reply() {
        // #145: both are round trips and both belong in the latency figures,
        // but collapsing them into one variant is exactly what let the probe
        // print a bare ✅ against a peer serving nothing at the named protocol.
        let served = classify(Ok(b"ok".to_vec()));
        let refused = classify(failed(NetworkError::Unsupported(
            "/kwaai/nope/9.9.9".into(),
        )));

        assert!(served.round_tripped() && refused.round_tripped());
        assert_ne!(served, refused);
        assert!(matches!(refused, Sample::Refused(_)));
    }

    #[test]
    fn a_refusal_carries_the_reason_it_was_refused() {
        // The operator needs the protocol name in the report, not just a count.
        match classify(failed(NetworkError::Unsupported(PROBE_PROTO.into()))) {
            Sample::Refused(e) => assert!(e.contains(PROBE_PROTO), "{e}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_dial_failure_is_not_a_latency_sample() {
        // Timing a failure that never left the machine would silently report a
        // fast "round trip" to a peer that was never reached.
        let dial = NetworkError::Peer(kwaai_p2p::P2PError::DialFailed("no addresses".into()));
        assert!(matches!(classify(failed(dial)), Sample::NoRoundTrip(_)));
    }

    #[test]
    fn a_timeout_is_not_a_latency_sample() {
        let timeout = NetworkError::Timeout(std::time::Duration::from_secs(1));
        assert!(matches!(classify(failed(timeout)), Sample::NoRoundTrip(_)));
    }

    /// A node too old to serve `Network` answers UNIMPLEMENTED with no
    /// reason: not a round trip, and worded as kwaai-rpc words it.
    #[test]
    fn an_old_node_is_not_a_latency_sample() {
        match classify(Err(kwaai_rpc::tonic::Status::unimplemented(
            "unknown service",
        ))) {
            Sample::NoRoundTrip(e) => assert!(e.contains("older than this command"), "{e}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn policy_refusals_are_told_apart_from_peer_answers() {
        for e in [
            NetworkError::ProtocolRefused("/kwaai/storage/1.0.0".into()),
            NetworkError::TooLarge { len: 2, max: 1 },
            NetworkError::OwnPeer,
        ] {
            assert!(refused_by_policy(&status(&e)), "{e}");
        }
        assert!(!refused_by_policy(&status(&NetworkError::Unsupported(
            "x".into()
        ))));
    }

    /// `node-health` against a node that does not serve `Network` (it
    /// answers UNIMPLEMENTED) says to update and restart it, not that it is
    /// unreachable; only a node that is not there is unreachable.
    #[test]
    fn node_health_tells_an_old_node_from_an_absent_one() {
        use kwaai_rpc::tonic::Status;
        let old = p2p_unavailable(&kwaai_rpc::Error::from(Status::unimplemented("")));
        assert!(old.contains("older than this command"), "{old}");
        assert!(!old.contains("unreachable"), "{old}");
        let token = p2p_unavailable(&kwaai_rpc::Error::from(Status::unauthenticated("")));
        assert!(!token.contains("unreachable"), "{token}");
        assert_eq!(
            p2p_unavailable(&kwaai_rpc::Error::NotRunning),
            "❌ unreachable"
        );
        let transport = kwaai_rpc::Error::from(Status::unavailable("connection reset"));
        assert_eq!(p2p_unavailable(&transport), "❌ unreachable");
        let starting = kwaai_rpc::Error::from(status(&NetworkError::NotReady));
        let starting = p2p_unavailable(&starting);
        assert!(starting.contains("still starting"), "{starting}");
    }

    /// An oversized reply crossed the network: it is not a policy refusal,
    /// and the probe counts it as a failed call rather than dropping it.
    #[test]
    fn an_oversized_reply_is_a_failed_call_not_a_refusal() {
        let s = status(&NetworkError::ReplyTooLarge { len: 2, max: 1 });
        assert!(!refused_by_policy(&s));
        match classify(Err(s)) {
            Sample::NoRoundTrip(e) => assert!(e.contains("reply"), "{e}"),
            other => panic!("{other:?}"),
        }
    }

    /// The protocol IDs the node sends to peers are the ones the control
    /// socket's stack used: moving a command onto `Network` changes the path
    /// to the node, never what reaches the peer.
    #[test]
    fn protocol_ids_on_the_wire_are_unchanged() {
        use kwaai_p2p::network::{peer_call::ALLOWED_PROTOCOLS, HELLO_PROTO};
        assert_eq!(HELLO_PROTO, kwaai_p2p_daemon::hello::HELLO_PROTO);
        assert_eq!(HELLO_PROTO, "/kwaai/p2p/hello/1.0.0");
        assert_eq!(PROBE_PROTO, "/kwaai/probe-unrouted/1.0.0");
        assert_eq!(
            ALLOWED_PROTOCOLS,
            [
                "/kwaai/p2p/hello/1.0.0",
                "/kwaai/probe-unrouted/1.0.0",
                "DHTProtocol.rpc_ping",
                "DHTProtocol.rpc_find",
            ]
        );
    }

    /// None of the workers' protocols, as their own modules name them, can
    /// be reached through `PeerCall`, and neither can a DHT write.
    #[test]
    fn no_worker_protocol_is_on_the_peer_call_list() {
        use kwaai_p2p::network::peer_call::is_allowed;
        let mut workers = vec![
            crate::capacity_lease::CAPACITY_LEASE_PROTO.to_string(),
            crate::block_rpc::INFERENCE_PROTO.to_string(),
            crate::inference_mux::MUX_PROTO.to_string(),
            crate::ollama_proxy::OLLAMA_PROXY_PROTO.to_string(),
            crate::ollama_proxy::SHARD_PROXY_PROTO.to_string(),
            crate::routing::forward_chain::wire::CHAIN_PROTO.to_string(),
            format!(
                "{}0",
                crate::routing::forward_chain::wire::RESULT_PROTO_PREFIX
            ),
            kwaai_p2p::hivemind::PROTOCOL_STORE.to_string(),
        ];
        #[cfg(feature = "storage")]
        workers.push(crate::storage_rpc::STORAGE_PROTO.to_string());
        for p in &workers {
            assert!(!is_allowed(p), "{p} must not be callable through PeerCall");
        }
        // Positive control: the check accepts what is listed.
        assert!(is_allowed(PROBE_PROTO));
    }

    #[test]
    fn timeouts_become_a_budget_in_ms() {
        assert_eq!(timeout_ms(10), 10_000);
        assert_eq!(timeout_ms(0), 1, "zero would mean the node's default");
        assert_eq!(timeout_ms(u64::MAX), u32::MAX);
    }

    #[test]
    fn summarize_is_none_for_no_samples() {
        assert!(summarize(&[]).is_none());
    }

    #[test]
    fn summarize_reports_order_statistics() {
        let (min, median, max, mean) = summarize(&[30.0, 10.0, 20.0]).expect("three samples");
        assert_eq!(min, 10.0);
        assert_eq!(median, 20.0);
        assert_eq!(max, 30.0);
        assert_eq!(mean, 20.0);
    }

    #[test]
    fn summarize_averages_the_middle_pair_when_even() {
        let (_, median, _, _) = summarize(&[10.0, 20.0, 30.0, 40.0]).expect("four samples");
        assert_eq!(median, 25.0);
    }

    #[test]
    fn summarize_handles_a_single_sample() {
        let (min, median, max, mean) = summarize(&[42.0]).expect("one sample");
        assert_eq!((min, median, max, mean), (42.0, 42.0, 42.0, 42.0));
    }
}
