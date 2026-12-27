//! `kwaainet p2p` — live diagnostics for the local node
//!
//! Every subcommand asks the daemon over its gRPC API ([`crate::rpc_client`]):
//! `Network` for the node's in-memory view, `Connect` for a dial (by peer id,
//! or at a given address), `PeerHello` for the hello DM, `DhtLookup` for
//! `peers find`, and `PeerCall` for `peers send` and `probe` (#316). None of
//! them opens the control socket.
//!
//! `peers send` and `probe` reach only the protocols
//! [`crate::peer_call::ALLOWED_PROTOCOLS`] lists; the daemon refuses others.

use anyhow::{Context, Result};
use libp2p::{Multiaddr, PeerId};

use crate::cli::{P2pAction, P2pArgs, PeersAction, PeersArgs, ProbeArgs};
use crate::display::*;
use crate::peers_view::{classify_addr, group_index, ConnKind};
use crate::rpc_client::{fail, RpcClient, RpcError};
use kwaai_rpc::v1::error::Code as ErrorCode;
use kwaai_rpc::v1::NetworkUpdate;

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
    let mut client = RpcClient::connect().await.map_err(fail)?;
    let update = client.network().await.map_err(fail)?;
    render_info(&info_view_from_network(&update, configured_ipv6_mode())).emit();
    Ok(())
}

/// The view from the daemon's `NetworkUpdate`: our peer id and the swarm's
/// listen addresses — the same `listeners()` set the control socket's
/// IDENTIFY reported.
pub(crate) fn info_view_from_network(
    update: &NetworkUpdate,
    ipv6_mode: Option<String>,
) -> InfoView {
    let (peer_id, listen) = match &update.self_status {
        Some(s) => (s.peer_id.clone(), s.listen_addrs.as_slice()),
        None => (String::new(), &[][..]),
    };
    InfoView {
        peer_id,
        addrs: listen.iter().filter_map(|a| a.parse().ok()).collect(),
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

/// Rows from the daemon's `NetworkUpdate`: one per live connection, as the
/// control socket's LIST_PEERS reported them. Bootstrap and trusted-relay
/// marks are the daemon's, from the config it runs with.
pub(crate) fn rows_from_network(update: &NetworkUpdate) -> Vec<PeerRow> {
    update
        .connected
        .iter()
        .map(|c| {
            let kind = c
                .addr
                .parse::<Multiaddr>()
                .map(|m| classify_addr(&m))
                .unwrap_or(ConnKind::Direct);
            PeerRow {
                id_str: c.peer_id.clone(),
                kind,
                is_bootstrap: c.is_bootstrap,
                is_trusted_relay: c.is_trusted_relay,
                preview: if c.addr.is_empty() {
                    "(no addrs)".to_string()
                } else {
                    c.addr.clone()
                },
                extra_count: 0,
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
    let mut client = RpcClient::connect().await.map_err(fail)?;
    let update = client.network().await.map_err(fail)?;
    render_peers_list(rows_from_network(&update)).emit();
    Ok(())
}

async fn peers_find(peer_id_str: String, timeout: i64) -> Result<()> {
    let target: PeerId = peer_id_str
        .parse()
        .context("invalid peer ID (expected base58, e.g. 12D3KooW…)")?;

    let mut client = RpcClient::connect().await.map_err(fail)?;

    print_box_header("🛰  KwaaiNet P2P — DHT Peer Lookup");
    println!("  Looking up: {}", target.to_base58());
    println!("  Timeout:    {}s", timeout);
    println!();

    // The daemon bounds the walk by this budget (0 takes its default).
    let budget = timeout.clamp(0, u32::MAX as i64) as u32;
    let found = match client.dht_find_peer(&target.to_base58(), budget).await {
        Ok(reply) if reply.peer_found => Some(reply.peer_addrs),
        Ok(_) => None,
        // Any failure of the lookup itself reads as "not found", as it did
        // over the control socket; failing to reach the daemon does not.
        Err(RpcError::Op { .. }) => None,
        Err(e @ RpcError::TooOld) => return Err(fail(e)),
        Err(e) => return Err(fail(e)),
    };
    match found {
        Some(addrs) if addrs.is_empty() => {
            println!("  Found in DHT, but no addresses advertised.");
        }
        Some(addrs) => {
            println!("  Addresses advertised in DHT ({}):", addrs.len());
            // Append `/p2p/<peer-id>` to each address so the printed form is
            // directly usable as `peers connect --addr …`. The daemon returns
            // them without it: the DHT entry is keyed on the peer ID anyway,
            // but the CLI consumer needs the full form.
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
        None => {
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

/// The address `peers connect --peer` reports for a dial the daemon resolved:
/// the live connection to `target` if there is one, else the bare
/// `/p2p/<target>` the daemon was asked to dial. Ends in `/p2p/<target>`
/// either way, like the address the DHT lookup used to produce.
pub(crate) fn dialled_addr(update: Option<&NetworkUpdate>, target: &PeerId) -> String {
    let bare = format!("/p2p/{target}");
    let Some(conn) =
        update.and_then(|u| u.connected.iter().find(|c| c.peer_id == target.to_base58()))
    else {
        return bare;
    };
    match conn.addr.parse::<Multiaddr>() {
        Ok(m) if matches!(m.iter().last(), Some(libp2p::multiaddr::Protocol::P2p(_))) => {
            m.to_string()
        }
        Ok(m) => m
            .with(libp2p::multiaddr::Protocol::P2p(*target))
            .to_string(),
        Err(_) => bare,
    }
}

async fn peers_connect(
    addr: Option<String>,
    peer: Option<String>,
    message: Option<String>,
) -> Result<()> {
    let mut client = RpcClient::connect().await.map_err(fail)?;

    // Resolve the input form (--addr | --peer). clap's
    // `required_unless_present` enforces that exactly one of the two is set.
    enum Target {
        /// An explicit multiaddr, dialled as given.
        Addr(String, PeerId),
        /// A peer id the daemon resolves through the DHT.
        Peer(PeerId),
    }
    let target = match (addr, peer) {
        (Some(a), None) => match resolve_addr(&a) {
            Ok((multiaddr, dest)) => Target::Addr(multiaddr, dest),
            Err(e) => {
                render_connect_rejected(&format!("--addr rejected: {}", e)).emit();
                return Ok(());
            }
        },
        (None, Some(p)) => match p.parse() {
            Ok(p) => Target::Peer(p),
            Err(e) => {
                render_connect_rejected(&format!("--peer is not a valid base58 peer ID: {}", e))
                    .emit();
                return Ok(());
            }
        },
        // clap should make these unreachable, but be explicit.
        (Some(_), Some(_)) | (None, None) => {
            render_connect_rejected("specify exactly one of --addr or --peer").emit();
            return Ok(());
        }
    };

    // A daemon that stops answering, or rejects us, ends the command; any
    // other failure is the step's own result line.
    let step = |r: Result<(), RpcError>| -> Result<std::result::Result<(), String>> {
        match r {
            Ok(()) => Ok(Ok(())),
            Err(e @ (RpcError::NotRunning | RpcError::Auth(_))) => Err(fail(e)),
            Err(e) => Ok(Err(e.to_string())),
        }
    };
    let dialled = |reply: kwaai_rpc::v1::ConnectReply| {
        if reply.connected {
            Ok(())
        } else {
            Err(reply.error)
        }
    };

    let (multiaddr, dest_peer, dial) = match target {
        Target::Peer(dest) => {
            // The daemon looks the peer up and dials it.
            let dial = match client.connect_peer(&dest.to_base58(), None).await {
                Ok(reply) => dialled(reply),
                Err(e) => step(Err(e))?,
            };
            let update = match dial {
                Ok(()) => client.network().await.ok(),
                Err(_) => None,
            };
            (dialled_addr(update.as_ref(), &dest), dest, dial)
        }
        Target::Addr(multiaddr, dest) => {
            // Dialled as given. The peer id rides along so a daemon predating
            // `ConnectRequest.addr` still reaches the right peer.
            let dial = match client
                .connect_peer(&dest.to_base58(), Some(&multiaddr))
                .await
            {
                Ok(reply) => dialled(reply),
                Err(e) => step(Err(e))?,
            };
            (multiaddr, dest, dial)
        }
    };

    let hello = match (&dial, message) {
        (Ok(()), Some(msg)) => Some(
            match client
                .peer_hello(&dest_peer.to_base58(), msg.as_bytes())
                .await
            {
                Ok(resp) => Ok(resp),
                Err(e @ (RpcError::NotRunning | RpcError::Auth(_))) => return Err(fail(e)),
                // The daemon's own failure text, as the control socket gave it.
                Err(RpcError::Op { message, .. }) => Err(message),
                Err(e) => Err(e.to_string()),
            },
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

    let mut client = RpcClient::connect().await.map_err(fail)?;

    print_box_header("🛰  KwaaiNet P2P — Unary RPC");
    println!("  To:      {}", dest_peer);
    println!("  Proto:   {}", proto);
    println!("  Payload: {} bytes", payload.len());
    println!("  Timeout: {}s", timeout_secs);
    println!();

    let budget = std::time::Duration::from_secs(timeout_secs);
    match client
        .peer_call(&dest_peer.to_base58(), &proto, &payload, &[], Some(budget))
        .await
    {
        Ok(resp) => {
            print_success("Sent.");
            print_response(&resp);
        }
        Err(RpcError::Op {
            code: ErrorCode::DeadlineExceeded,
            ..
        }) => {
            print_error(&format!(
                "no response within {}s — recipient may not handle this protocol, \
                 or the handler hung on the payload. Try a longer --timeout.",
                timeout_secs
            ));
        }
        // The daemon will not send on this protocol; its message lists what
        // it will.
        Err(RpcError::Op {
            code: ErrorCode::PermissionDenied,
            message,
        }) => print_error(&message),
        Err(RpcError::Op { message, .. }) => {
            print_error(&format!("call_unary_handler failed: {}", message))
        }
        Err(e) => return Err(fail(e)),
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

// The probe's default: a protocol this project undertakes never to implement,
// so the refusal is the measurement. See `crate::peer_call::PROBE_PROTO`.
use crate::peer_call::PROBE_PROTO;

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
///
/// The call is the daemon's `peer_call`, so the clock also covers one local
/// gRPC round trip — the same order of overhead the control socket added.
/// The daemon is given `timeout`; the local timer, slightly longer, only
/// catches a daemon that stops answering.
///
/// `Err` is a failure to use the daemon at all — not running, refused
/// credentials, too old for `PeerCall` — which says nothing about the peer
/// and ends the probe. The control socket surfaced those at connect time;
/// gRPC surfaces them on the first call.
async fn timed_call(
    client: &RpcClient,
    peer: &str,
    proto: &str,
    payload: &[u8],
    timeout: std::time::Duration,
) -> Result<(Sample, f64), RpcError> {
    let mut client = client.clone();
    let t = std::time::Instant::now();
    let outcome = match tokio::time::timeout(
        timeout + std::time::Duration::from_secs(2),
        client.peer_call(peer, proto, payload, &[], Some(timeout)),
    )
    .await
    {
        Ok(Ok(resp)) => Ok(resp),
        Ok(Err(RpcError::Op {
            code: ErrorCode::DeadlineExceeded,
            ..
        }))
        | Err(_) => Err("timed out".to_string()),
        // The transport's own text, which is what `classify` reads a refusal
        // from.
        Ok(Err(RpcError::Op { message, .. })) => Err(message),
        Ok(Err(e)) => return Err(e),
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

    let client = RpcClient::connect().await.map_err(fail)?;

    let proto = args
        .proto
        .clone()
        .unwrap_or_else(|| PROBE_PROTO.to_string());
    let payload = vec![b'k'; args.payload_bytes];
    let dest = dest_peer.to_base58();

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
    let (warm, _) = timed_call(&client, &dest, &proto, &payload, timeout)
        .await
        .map_err(fail)?;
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
        match timed_call(&client, &dest, &proto, &payload, timeout)
            .await
            .map_err(fail)?
        {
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
            let calls = (0..n).map(|_| timed_call(&client, &dest, &proto, &payload, timeout));
            let results = futures::future::join_all(calls).await;
            let wall = t.elapsed().as_secs_f64() * 1000.0;
            let ok = results
                .iter()
                .filter(|r| matches!(r, Ok((s, _)) if s.round_tripped()))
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
