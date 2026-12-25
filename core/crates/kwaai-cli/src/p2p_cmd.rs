//! `kwaainet p2p` — live diagnostics for the local node
//!
//! All commands talk only to the local node over its control socket. `info` and
//! `peers list` return the node's in-memory view; `peers find` issues an active
//! Kademlia lookup through it.

use anyhow::{Context, Result};
use kwaai_p2p_daemon::P2PClient;
use libp2p::{Multiaddr, PeerId};

use crate::cli::{P2pAction, P2pArgs, PeersAction, PeersArgs, ProbeArgs};
use crate::display::*;
use crate::peers_view::{
    bootstrap_peer_ids, classify_addr, group_index, trusted_relay_peer_ids, ConnKind,
};
use crate::shard_cmd::daemon_socket;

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

/// Connect to the local node's control socket, or print the standard "node not running" message
/// and return `Ok(None)` so the caller exits cleanly with status 0.
async fn connect_node() -> Result<Option<P2PClient>> {
    let addr = daemon_socket();
    match P2PClient::connect(&addr).await {
        Ok(c) => Ok(Some(c)),
        Err(_) => {
            print_error("Cannot connect to the KwaaiNet node — is it running?");
            print_info("Start it:     kwaainet start --daemon");
            print_info("Check status: kwaainet status");
            print_info("View logs:    kwaainet logs --follow");
            print_separator();
            Ok(None)
        }
    }
}

/// Decode raw protobuf-bytes multiaddr into the displayable text form.
/// Falls back to a hex preview so `peers list` never panics on a malformed
/// addr from p2pd.
fn fmt_addr(bytes: &[u8]) -> String {
    Multiaddr::try_from(bytes.to_vec())
        .map(|m| m.to_string())
        .unwrap_or_else(|_| format!("0x{} (unparseable)", hex::encode(bytes)))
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

/// Everything `p2p info` prints.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InfoView {
    /// Our peer id as printed: base58, or a hex fallback.
    pub peer_id: String,
    /// The swarm's listen addresses.
    pub addrs: Vec<Multiaddr>,
    /// The configured IPv6 mode, when config.yaml could be read.
    pub ipv6_mode: Option<String>,
}

pub(crate) fn render_info(v: &InfoView) -> Report {
    let mut r = Report::new();
    let addrs = &v.addrs;
    r.box_header("🛰  KwaaiNet P2P — Local Node Identity");
    r.line(format!("  Peer ID:  {}", v.peer_id));
    r.blank();

    if addrs.is_empty() {
        r.line("  Addresses: (none reported by p2pd)");
        r.warning(
            "p2pd hasn't reported any listen/observed addresses yet. \
             The node may have just started — try again in a few seconds.",
        );
    } else {
        r.line(format!("  Addresses ({}):", addrs.len()));
        for a in addrs {
            let kind = if is_relayed(a) { "relay" } else { "direct" };
            r.line(format!("    [{:>6}] {}", kind, a));
        }
    }

    // The configured mode, not the running state: this reads the on-disk
    // config, and a v6 bind the OS refused shows up in `network` instead.
    if let Some(mode) = &v.ipv6_mode {
        r.line(format!("  IPv6 mode: {}", mode));
    }

    r.blank();
    let direct_count = addrs.iter().filter(|a| !is_relayed(a)).count();
    let relay_count = addrs.len() - direct_count;
    if addrs.is_empty() {
        r.info("Reachability: unknown (no addresses yet)");
    } else if direct_count > 0 && relay_count == 0 {
        r.info("Reachability: direct addresses only — looks publicly reachable");
    } else if direct_count > 0 {
        r.info(&format!(
            "Reachability: mixed ({} direct, {} via relay) — partially reachable",
            direct_count, relay_count
        ));
    } else {
        r.info(&format!(
            "Reachability: relay-only ({} circuit addrs) — likely behind NAT",
            relay_count
        ));
    }
    r.separator();
    r
}

fn configured_ipv6_mode() -> Option<String> {
    crate::config::KwaaiNetConfig::load_or_create()
        .ok()
        .map(|cfg| cfg.ipv6().to_string())
}

async fn info() -> Result<()> {
    let Some(mut client) = connect_node().await? else {
        return Ok(());
    };

    let (peer_id_hex, addrs_bytes) = client
        .identify_full()
        .await
        .context("IDENTIFY request to p2pd failed")?;

    render_info(&info_view_from_p2pd(
        &peer_id_hex,
        &addrs_bytes,
        configured_ipv6_mode(),
    ))
    .emit();
    Ok(())
}

/// The view from the control socket's IDENTIFY reply.
pub(crate) fn info_view_from_p2pd(
    peer_id_hex: &str,
    addrs_bytes: &[Vec<u8>],
    ipv6_mode: Option<String>,
) -> InfoView {
    let peer_id = hex::decode(peer_id_hex)
        .ok()
        .and_then(|b| PeerId::from_bytes(&b).ok())
        .map(|p| p.to_base58())
        .unwrap_or_else(|| format!("0x{} (unparseable)", peer_id_hex));

    let addrs: Vec<Multiaddr> = addrs_bytes
        .iter()
        .filter_map(|a| Multiaddr::try_from(a.clone()).ok())
        .collect();

    InfoView {
        peer_id,
        addrs,
        ipv6_mode,
    }
}

// ---------------------------------------------------------------------------
// peers list / info / find
// ---------------------------------------------------------------------------

/// One live connection as `peers list` prints it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PeerRow {
    pub id_str: String,
    pub kind: ConnKind,
    pub is_bootstrap: bool,
    pub is_trusted_relay: bool,
    /// The connection's address as printed.
    pub preview: String,
    /// Further addresses on the same entry, shown as `(+N more)`.
    pub extra_count: usize,
}

/// Rows from the control socket's LIST_PEERS reply.
pub(crate) fn rows_from_p2pd(
    peers: &[kwaai_p2p_daemon::p2pd::PeerInfo],
    bootstraps: &std::collections::HashSet<PeerId>,
    trusted_relays: &std::collections::HashSet<PeerId>,
) -> Vec<PeerRow> {
    peers
        .iter()
        .map(|p| {
            let parsed_id = PeerId::from_bytes(&p.id).ok();
            let id_str = parsed_id
                .map(|p| p.to_base58())
                .unwrap_or_else(|| format!("0x{}", hex::encode(&p.id)));
            let is_bootstrap = parsed_id.is_some_and(|pid| bootstraps.contains(&pid));
            let is_trusted_relay = parsed_id.is_some_and(|pid| trusted_relays.contains(&pid));

            // Classify by the primary (first) addr. p2pd returns one PeerInfo
            // per connection; multiple PeerInfos for the same peer ID indicate
            // multiple simultaneous connections (e.g. relay path + direct path
            // during a hole-punch upgrade).
            let kind = p
                .addrs
                .first()
                .and_then(|a| Multiaddr::try_from(a.clone()).ok())
                .map(|m| classify_addr(&m))
                .unwrap_or(ConnKind::Direct);

            let preview = p
                .addrs
                .first()
                .map(|a| fmt_addr(a))
                .unwrap_or_else(|| "(no addrs)".to_string());
            let extra_count = p.addrs.len().saturating_sub(1);

            PeerRow {
                id_str,
                kind,
                is_bootstrap,
                is_trusted_relay,
                preview,
                extra_count,
            }
        })
        .collect()
}

pub(crate) fn render_peers_list(mut rows: Vec<PeerRow>) -> Report {
    let mut r = Report::new();
    r.box_header("🛰  KwaaiNet P2P — Active Connections");

    if rows.is_empty() {
        r.line("  (no active connections)");
        r.separator();
        return r;
    }

    // Group ordering for the sort: bootstrap first (regardless of conn kind),
    // then trusted relay, then plain direct, then via-relay. Within each
    // group, sort by peer ID so output is stable across polls — useful when
    // watching the list change as peers come and go. Shared with the gRPC
    // Network op so both surfaces order the same network identically.
    rows.sort_by(|a, b| {
        group_index(a.is_bootstrap, a.is_trusted_relay, a.kind)
            .cmp(&group_index(b.is_bootstrap, b.is_trusted_relay, b.kind))
            .then_with(|| a.id_str.cmp(&b.id_str))
    });

    let mut direct = 0usize;
    let mut relayed = 0usize;
    let mut bootstrap_hits = 0usize;
    let mut trusted_relay_hits = 0usize;
    for row in &rows {
        match row.kind {
            ConnKind::Direct => direct += 1,
            ConnKind::Relay => relayed += 1,
        }
        if row.is_bootstrap {
            bootstrap_hits += 1;
        }
        if row.is_trusted_relay {
            trusted_relay_hits += 1;
        }

        let extra = if row.extra_count > 0 {
            format!(" (+{} more)", row.extra_count)
        } else {
            String::new()
        };
        // Cyan for bootstrap, gold (256-color 220) for trusted relay — both
        // surface configuration that the user explicitly chose. Inline ANSI
        // avoids a colour-crate dep for two strings; if colour use spreads,
        // revisit.
        let label = if row.is_bootstrap {
            "  \x1b[36m(bootstrap)\x1b[0m"
        } else if row.is_trusted_relay {
            "  \x1b[38;5;220m(trusted relay)\x1b[0m"
        } else {
            ""
        };
        r.line(format!("  {} {}{}", fmt_kind(row.kind), row.id_str, label));
        r.line(format!("           {}{}", row.preview, extra));
    }

    r.blank();
    r.info(&format!(
        "Total {} connection(s): {} direct, {} via relay; \
         {} to bootstrap peer(s), {} to trusted relay(s)",
        rows.len(),
        direct,
        relayed,
        bootstrap_hits,
        trusted_relay_hits
    ));
    r.info(
        "Each row is one live connection — a peer with both a direct and a \
         relay path (e.g. during a hole-punch upgrade) appears twice.",
    );
    r.separator();
    r
}

async fn peers_list() -> Result<()> {
    let Some(mut client) = connect_node().await? else {
        return Ok(());
    };

    let peers = client
        .list_peers()
        .await
        .context("LIST_PEERS request to p2pd failed")?;

    let rows = if peers.is_empty() {
        Vec::new()
    } else {
        rows_from_p2pd(&peers, &bootstrap_peer_ids(), &trusted_relay_peer_ids())
    };
    render_peers_list(rows).emit();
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

    match client.dht_find_peer(target.to_bytes(), Some(timeout)).await {
        Ok(info) => {
            if info.addrs.is_empty() {
                println!("  Found in DHT, but no addresses advertised.");
            } else {
                println!("  Addresses advertised in DHT ({}):", info.addrs.len());
                // Append `/p2p/<peer-id>` to each address so the printed
                // form is directly usable as `peers connect --addr …`.
                // p2pd / Kademlia returns addresses without the trailing
                // `/p2p/<self>` because the DHT entry is keyed on the peer
                // ID anyway, but the CLI consumer needs the full form.
                for a in &info.addrs {
                    match Multiaddr::try_from(a.clone()) {
                        Ok(m) => {
                            let kind = if is_relayed(&m) { "relay" } else { "direct" };
                            let with_dest = m.with(libp2p::multiaddr::Protocol::P2p(target));
                            println!("    [{:>6}] {}", kind, with_dest);
                        }
                        Err(_) => {
                            println!("    [   ?   ] 0x{} (unparseable)", hex::encode(a))
                        }
                    }
                }
            }
        }
        Err(_) => {
            print_warning(&format!("not found in DHT (timeout: {}s)", timeout));
            print_info(
                "Either the peer hasn't published its addresses, or the \
                 lookup didn't finish in time. Try a longer --timeout.",
            );
        }
    }
    print_separator();
    Ok(())
}

// ---------------------------------------------------------------------------
// peers connect — manual dial + optional hello DM
// ---------------------------------------------------------------------------

/// An input `peers connect` refuses before dialling: an error line, then the
/// separator, and a clean exit.
pub(crate) fn render_connect_rejected(msg: &str) -> Report {
    let mut r = Report::new();
    r.error(msg);
    r.separator();
    r
}

/// What a `peers connect` attempt did, as printed.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ConnectView {
    pub dest_peer: String,
    pub multiaddr: String,
    /// The dial: `Err` carries the failure detail.
    pub dial: std::result::Result<(), String>,
    /// The hello DM, when `--message` was given and the dial succeeded.
    pub hello: Option<std::result::Result<Vec<u8>, String>>,
}

pub(crate) fn render_connect(v: &ConnectView) -> Report {
    let mut r = Report::new();
    r.box_header("🛰  KwaaiNet P2P — Manual Dial");
    r.line(format!("  Target peer: {}", v.dest_peer));
    r.line(format!("  Multiaddr:   {}", v.multiaddr));
    r.blank();

    if let Err(e) = &v.dial {
        r.error(&format!("connect_peer failed: {}", e));
        r.separator();
        return r;
    }
    r.success("Connected.");

    match &v.hello {
        Some(Ok(resp)) => {
            r.success(&format!("Sent hello to {} — see their logs.", v.dest_peer));
            response_lines(&mut r, resp);
        }
        Some(Err(e)) => r.error(&format!("hello send failed: {}", e)),
        None => r.info("Pass --message <text> to send a hello DM that the peer logs."),
    }
    r.separator();
    r
}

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
                render_connect_rejected(&format!("--addr rejected: {}", e)).emit();
                return Ok(());
            }
        },
        (None, Some(p)) => {
            let target: PeerId = match p.parse() {
                Ok(p) => p,
                Err(e) => {
                    render_connect_rejected(&format!(
                        "--peer is not a valid base58 peer ID: {}",
                        e
                    ))
                    .emit();
                    return Ok(());
                }
            };
            match resolve_peer(&mut client, target).await {
                Ok(pair) => pair,
                Err(e) => {
                    render_connect_rejected(&format!("--peer DHT lookup failed: {}", e)).emit();
                    return Ok(());
                }
            }
        }
        // clap should make these unreachable, but be explicit.
        (Some(_), Some(_)) | (None, None) => {
            render_connect_rejected("specify exactly one of --addr or --peer").emit();
            return Ok(());
        }
    };

    let dial = client
        .connect_peer(&multiaddr)
        .await
        .map_err(|e| e.to_string());

    let hello = match (&dial, message) {
        (Ok(()), Some(msg)) => Some(
            client
                .call_unary_handler(
                    &dest_peer.to_bytes(),
                    kwaai_p2p_daemon::hello::HELLO_PROTO,
                    msg.as_bytes(),
                )
                .await
                .map_err(|e| e.to_string()),
        ),
        _ => None,
    };

    render_connect(&ConnectView {
        dest_peer: dest_peer.to_string(),
        multiaddr,
        dial,
        hello,
    })
    .emit();
    Ok(())
}

/// Parse an `--addr` multiaddr and identify the destination peer ID.
///
/// For a relay'd address (`…/p2p/<RELAY>/p2p-circuit/p2p/<DEST>`) the
/// destination is the LAST `/p2p/` component. We refuse multiaddrs where
/// `/p2p-circuit` is present but no `/p2p/<peer>` follows it — those addresses
/// (as returned by p2pd's DHT layer) name only the relay, not the destination,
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
/// (p2pd / Kademlia returns addresses without the trailing `/p2p/<self>` since
/// the DHT entry is keyed on the peer ID anyway).
async fn resolve_peer(
    client: &mut kwaai_p2p_daemon::P2PClient,
    target: PeerId,
) -> Result<(String, PeerId)> {
    let info = client
        .dht_find_peer(target.to_bytes(), Some(10))
        .await
        .context("dht_find_peer")?;
    if info.addrs.is_empty() {
        anyhow::bail!("peer found in DHT but no addresses advertised");
    }

    let parsed: Vec<Multiaddr> = info
        .addrs
        .iter()
        .filter_map(|a| Multiaddr::try_from(a.clone()).ok())
        .collect();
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

    let Some(client) = connect_node().await? else {
        return Ok(());
    };

    print_box_header("🛰  KwaaiNet P2P — Unary RPC");
    println!("  To:      {}", dest_peer);
    println!("  Proto:   {}", proto);
    println!("  Payload: {} bytes", payload.len());
    println!("  Timeout: {}s", timeout_secs);
    println!();

    let dest_bytes = dest_peer.to_bytes();
    let call = client.call_unary_handler(&dest_bytes, &proto, &payload);
    match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), call).await {
        Ok(Ok(resp)) => {
            print_success("Sent.");
            print_response(&resp);
        }
        Ok(Err(e)) => print_error(&format!("call_unary_handler failed: {}", e)),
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
    let mut r = Report::new();
    response_lines(&mut r, resp);
    r.emit();
}

fn response_lines(r: &mut Report, resp: &[u8]) {
    if resp.is_empty() {
        r.info("Response: (empty)");
        return;
    }
    match std::str::from_utf8(resp) {
        Ok(s) if s.chars().all(|c| !c.is_control() || c == '\n' || c == '\t') => {
            r.info(&format!("Response ({} bytes): {}", resp.len(), s));
        }
        _ => {
            let preview: String = resp
                .iter()
                .take(64)
                .map(|b| format!("{:02x}", b))
                .collect::<Vec<_>>()
                .join(" ");
            let suffix = if resp.len() > 64 { " …" } else { "" };
            r.info(&format!(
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

/// A protocol this project undertakes never to implement.
///
/// The probe's default, and the reason it needs nothing from the peer: any
/// libp2p node refuses an unknown protocol during multistream-select, and that
/// refusal still crosses the network and comes back. Implementing this protocol
/// anywhere would silently turn every probe into a measurement of the handler
/// instead of the path.
const PROBE_PROTO: &str = "/kwaai/probe-unrouted/1.0.0";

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
/// The two transports word the refusal differently, and matching only one of
/// them makes the probe report "could not reach the peer" against a peer it
/// reached perfectly well:
///
/// ```text
/// p2pd:   failed to negotiate protocol: protocols not supported: [/kwaai/…]
/// native: remote does not support protocol /kwaai/…
/// ```
///
/// Matching on `not support` covers both, and any similar phrasing a future
/// transport picks — the alternative is a list that silently rots the next time
/// one of them rewords an error string.
fn classify(result: Result<Vec<u8>, String>) -> Sample {
    match result {
        Ok(_) => Sample::Served,
        Err(e) => {
            if e.to_lowercase().contains("not support") {
                Sample::Refused(e)
            } else {
                Sample::NoRoundTrip(e)
            }
        }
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
async fn timed_call(
    client: &P2PClient,
    peer: &[u8],
    proto: &str,
    payload: &[u8],
    timeout: std::time::Duration,
) -> (Sample, f64) {
    let t = std::time::Instant::now();
    let outcome = match tokio::time::timeout(
        timeout,
        client.call_unary_handler(peer, proto, payload),
    )
    .await
    {
        Ok(Ok(resp)) => Ok(resp),
        Ok(Err(e)) => Err(format!("{e}")),
        Err(_) => Err("timed out".to_string()),
    };
    (classify(outcome), t.elapsed().as_secs_f64() * 1000.0)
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
    let dest_bytes = dest_peer.to_bytes();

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

    let timeout = std::time::Duration::from_secs(args.timeout);

    // Warm-up, discarded: a first call to a peer that is connected but idle can
    // include work the steady state does not repeat.
    let (warm, _) = timed_call(&client, &dest_bytes, &proto, &payload, timeout).await;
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
        match timed_call(&client, &dest_bytes, &proto, &payload, timeout).await {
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
            let calls = (0..n).map(|_| timed_call(&client, &dest_bytes, &proto, &payload, timeout));
            let results = futures::future::join_all(calls).await;
            let wall = t.elapsed().as_secs_f64() * 1000.0;
            let ok = results.iter().filter(|(s, _)| s.round_tripped()).count();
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
    use super::*;

    #[test]
    fn a_refused_protocol_is_a_valid_round_trip_on_p2pd() {
        // The whole probe rests on this: the default protocol is refused, and
        // that refusal is the measurement, not an error.
        let err = "Protocol error: Daemon error: failed to negotiate protocol: \
                   protocols not supported: [/kwaai/probe-unrouted/1.0.0]";
        let s = classify(Err(err.to_string()));
        assert!(matches!(s, Sample::Refused(_)));
        assert!(s.round_tripped(), "a refusal is still a latency sample");
    }

    #[test]
    fn a_refused_protocol_is_a_valid_round_trip_on_native() {
        // Regression: the native stack words this differently, and matching only
        // p2pd's phrasing made the probe report "could not reach the peer"
        // against a peer it had just round-tripped to. Caught by running the
        // probe under `native_p2p: true`, not by any test that existed then.
        let err = "Protocol error: Daemon error: Protocol error: remote does not \
                   support protocol /kwaai/probe-unrouted/1.0.0";
        let s = classify(Err(err.to_string()));
        assert!(matches!(s, Sample::Refused(_)));
        assert!(s.round_tripped(), "a refusal is still a latency sample");
    }

    #[test]
    fn a_successful_reply_is_a_round_trip() {
        assert_eq!(classify(Ok(b"ok".to_vec())), Sample::Served);
        assert!(classify(Ok(b"ok".to_vec())).round_tripped());
    }

    #[test]
    fn a_refusal_is_distinguishable_from_a_reply() {
        // #145: both are round trips and both belong in the latency figures,
        // but collapsing them into one variant is exactly what let the probe
        // print a bare ✅ against a peer serving nothing at the named protocol.
        // Keep them separable, or the report cannot tell the operator apart
        // from "reached and served" and "reached and refused".
        let served = classify(Ok(b"ok".to_vec()));
        let refused = classify(Err(
            "Protocol error: remote does not support protocol /kwaai/nope/9.9.9".to_string(),
        ));

        assert!(served.round_tripped() && refused.round_tripped());
        assert_ne!(served, refused);
        assert!(matches!(refused, Sample::Refused(_)));
    }

    #[test]
    fn a_refusal_carries_the_reason_it_was_refused() {
        // The operator needs the protocol name in the report, not just a count.
        // It was previously discarded — `RoundTrip` was a unit variant — which
        // is why the only trace of a refusal was an incidental WARN from the
        // logger, invisible under RUST_LOG=error.
        let err = "Protocol error: remote does not support protocol /kwaai/storage/1.0.0";
        match classify(Err(err.to_string())) {
            Sample::Refused(e) => assert!(e.contains("/kwaai/storage/1.0.0")),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_dial_failure_is_not_a_latency_sample() {
        // Timing a failure that never left the machine would silently report a
        // fast "round trip" to a peer that was never reached.
        let s = classify(Err("no addresses for peer".to_string()));
        assert!(matches!(s, Sample::NoRoundTrip(_)));
    }

    #[test]
    fn a_timeout_is_not_a_latency_sample() {
        assert!(matches!(
            classify(Err("timed out".to_string())),
            Sample::NoRoundTrip(_)
        ));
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
