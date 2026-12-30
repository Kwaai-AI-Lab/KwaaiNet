//! `kwaainet shard run` (network mode), `shard chain`, `shard gap` and
//! `shard circuit create` as thin clients of the daemon's gRPC API (#316 T3).
//!
//! Distributed inference runs in the daemon — the same `ShardRun` handler
//! KwaaiNetGUI drives — so there is one implementation of discovery, routing,
//! retries and KV sessions, and it reads the daemon's config. This module only
//! sends the request and renders what comes back:
//!
//! * `shard run` sends one `ShardRun` with `events` on and rebuilds today's
//!   transcript (header, server list, pinned path, prefill spinner, streamed
//!   tokens, `--stats`) from the run's `InferenceEvent`s and tokens. Ctrl-C
//!   sends a `Cancel` for the op and exits 130, as the signal did before.
//! * `shard chain`, `shard gap` and `circuit create` ask for one
//!   `BlockCoverage` snapshot. `circuit create` still writes its local
//!   circuits file; the daemon reads the same file when a run names it.
//!
//! Nothing here touches the control socket. `--local` and `--inference-url`
//! stay in `shard_cmd` (out of scope, parked with the Ollama design).

use std::collections::HashSet;
use std::io::Write as _;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use kwaai_rpc::v1::{
    client_frame, error::Code, server_frame, shard_run_request::Route, BlockCoverageUpdate,
    BlockPeer, ChatToken, HopFailure, InferenceEvent, InferencePhase, ShardRunRequest,
};
use libp2p::PeerId;

use crate::cli::{CircuitCreateArgs, ShardChainArgs, ShardRunArgs};
use crate::config::KwaaiNetConfig;
use crate::display::*;
use crate::routing::{HopTiming, RouteMode};
use crate::rpc_client::{fail, RpcClient, RpcError};
use crate::shard_cmd::{
    circuit_id_from, load_circuits, now_epoch, pin_then_dial, prune_circuits, save_circuits,
    truncate_str, BlockServerEntry, Circuit, Dial, SerializableEntry,
};

/// How long Ctrl-C waits for the daemon to confirm the cancel before the
/// CLI exits anyway. The run stops either way: closing the session ends it.
const CANCEL_GRACE: Duration = Duration::from_secs(3);

/// Exit status of a run stopped by Ctrl-C — what the shell reported when
/// SIGINT killed the process, before the CLI handled it.
const EXIT_INTERRUPTED: i32 = 130;

// ── connecting ────────────────────────────────────────────────────────────────

/// What `shard run` and `shard chain` have always printed when there is no
/// node to talk to.
fn explain_not_running() -> anyhow::Error {
    print_error("Cannot connect to the KwaaiNet node — is it running?");
    print_info("Start it:     kwaainet start --daemon");
    print_info("Check status: kwaainet status");
    print_info("View logs:    kwaainet logs --follow");
    print_separator();
    anyhow::anyhow!("KwaaiNet node is not running")
}

/// Connect to this home's daemon, explaining a missing one the way these
/// commands always have. Other failures (a rejected token) say what they are.
pub(crate) async fn connect_or_explain() -> Result<RpcClient> {
    match RpcClient::connect().await {
        Ok(c) => Ok(c),
        Err(RpcError::NotRunning) => Err(explain_not_running()),
        Err(e) => Err(fail(e)),
    }
}

/// This node's peer id, from the daemon.
async fn our_peer_id(client: &mut RpcClient) -> Result<PeerId> {
    let status = client.status().await.map_err(fail)?;
    if status.peer_id.is_empty() {
        bail!("the node has no peer id yet — its p2p stack is still starting; retry shortly");
    }
    status
        .peer_id
        .parse()
        .with_context(|| format!("the node reported peer id {:?}", status.peer_id))
}

/// A `BlockCoverage` peer as the entry the routing helpers take. `None` for
/// a peer id that does not parse (never from a well-formed daemon).
pub(crate) fn entry_from_peer(p: &BlockPeer) -> Option<BlockServerEntry> {
    Some(BlockServerEntry {
        peer_id: p.peer_id.parse().ok()?,
        start_block: p.start_block as usize,
        end_block: p.end_block as usize,
        public_name: p.public_name.clone(),
        throughput: p.throughput,
        trust_score: (!p.trust_tier.is_empty()).then_some(p.trust_score),
        lease_v1: false,
        dial_addrs: p.dial_addrs.iter().filter_map(|a| a.parse().ok()).collect(),
    })
}

fn entries(update: &BlockCoverageUpdate) -> Vec<BlockServerEntry> {
    update.peers.iter().filter_map(entry_from_peer).collect()
}

/// One `BlockCoverage` snapshot of `prefix`, as routing entries.
async fn coverage_entries(
    client: &mut RpcClient,
    prefix: &str,
    total: usize,
) -> Result<Vec<BlockServerEntry>> {
    client
        .block_coverage(Some(prefix), Some(total as u32))
        .await
        .map(|u| entries(&u))
        .map_err(fail)
}

// ── shard chain ───────────────────────────────────────────────────────────────

pub async fn chain(args: ShardChainArgs) -> Result<()> {
    let cfg = KwaaiNetConfig::load_or_create()?;
    // Resolved here, as before, and sent explicitly: the header names the
    // prefix before the query, so the query must be for that prefix.
    let dht_prefix = args
        .dht_prefix
        .clone()
        .unwrap_or_else(|| cfg.effective_dht_prefix());
    let total_blocks = args.total_blocks;

    print_box_header("🗺  KwaaiNet Block Circuit");
    println!("  Model prefix: {}", dht_prefix);
    println!("  Querying {} blocks from DHT…", total_blocks);
    println!();

    let mut client = connect_or_explain().await?;
    let update = client
        .block_coverage(Some(&dht_prefix), Some(total_blocks as u32))
        .await
        .map_err(fail)?;
    render_chain(&update.peers, total_blocks).emit();
    Ok(())
}

/// Everything `shard chain` prints after its query.
pub(crate) fn render_chain(peers: &[BlockPeer], total_blocks: usize) -> Report {
    let mut r = Report::new();
    if peers.is_empty() {
        r.warning("No block servers found in DHT.");
        r.info("Start serving with: kwaainet shard serve");
        r.separator();
        return r;
    }

    let mut covered = vec![false; total_blocks];
    for p in peers {
        let start = (p.start_block as usize).min(total_blocks);
        let end = (p.end_block as usize).min(total_blocks);
        if start < end {
            covered[start..end].fill(true);
        }
    }
    let n_covered = covered.iter().filter(|&&c| c).count();

    r.line(format!(
        "  {:>3} server(s) — {}/{} blocks covered",
        peers.len(),
        n_covered,
        total_blocks
    ));
    r.blank();
    r.line(format!(
        "  {:<5}  {:<5}  {:<18} {:<10} NAME",
        "START", "END", "PEER ID (prefix)", "TRUST"
    ));
    r.line(format!("  {}", "─".repeat(65)));
    for p in peers {
        // Empty when the node's reputation system is off.
        let tier_label = if p.trust_tier.is_empty() {
            "—"
        } else {
            p.trust_tier.as_str()
        };
        r.line(format!(
            "  {:>5}  {:>5}  {:<18} {:<10} {}",
            p.start_block,
            p.end_block,
            truncate_str(&p.peer_id, 17),
            tier_label,
            truncate_str(&p.public_name, 24),
        ));
    }
    r.blank();

    let bar: String = covered.iter().map(|&c| if c { '█' } else { '░' }).collect();
    r.line(format!("  Blocks: [{bar}]"));
    r.blank();

    if n_covered < total_blocks {
        r.warning(&format!(
            "Gaps detected: {} block(s) not served",
            total_blocks - n_covered
        ));
    } else {
        r.success("Full model coverage — distributed inference ready");
    }
    r.separator();
    r
}

// ── shard gap ─────────────────────────────────────────────────────────────────

/// Dry-run gap detection: what block range this node would auto-assign,
/// without loading a model or registering a handler.
pub async fn gap() -> Result<()> {
    let cfg = KwaaiNetConfig::load_or_create()?;
    let mut client = RpcClient::connect().await.map_err(fail)?;
    let our_peer_id = our_peer_id(&mut client).await?;

    // What `shard serve --auto` on this node would ask for: its config.
    let total = cfg.model_total_blocks() as usize;
    let target_blocks = cfg.blocks as usize;
    let prefix = cfg.effective_dht_prefix();

    print_box_header("🔍 Gap Detection Dry-Run");
    println!("  Peer ID:      {}", our_peer_id.to_base58());
    println!("  DHT prefix:   {}", prefix);
    println!("  Total blocks: {}", total);
    println!("  Target blocks:{}", target_blocks);
    println!();

    print_info("Querying DHT…");
    let mut chain = coverage_entries(&mut client, &prefix, total).await?;
    if chain.is_empty() {
        print_info("DHT returned no peers — waiting 5 s and retrying…");
        tokio::time::sleep(Duration::from_secs(5)).await;
        chain = coverage_entries(&mut client, &prefix, total).await?;
    }

    render_gap(&chain, &our_peer_id, total, target_blocks).emit();
    Ok(())
}

/// Everything `shard gap` prints after its query.
pub(crate) fn render_gap(
    chain: &[BlockServerEntry],
    our_peer_id: &PeerId,
    total: usize,
    target_blocks: usize,
) -> Report {
    let mut r = Report::new();
    let others: Vec<_> = chain.iter().filter(|e| e.peer_id != *our_peer_id).collect();
    r.line(format!("  Other nodes visible: {}", others.len()));
    for e in &others {
        r.line(format!(
            "    {} → [{}, {})",
            e.peer_id.to_base58(),
            e.start_block,
            e.end_block
        ));
    }
    r.blank();

    let (start, end) =
        crate::rebalancer::pick_gap_from_chain(chain, our_peer_id, total, target_blocks);

    let is_gap = !others.is_empty() && {
        let mut cov = vec![0usize; total];
        for e in &others {
            for c in &mut cov[e.start_block.min(total)..e.end_block.min(total)] {
                *c += 1;
            }
        }
        cov.iter().copied().min().unwrap_or(0) == 0
    };

    if others.is_empty() {
        r.success(&format!(
            "Would serve [{start}, {end}) — first node on network"
        ));
    } else if is_gap {
        r.success(&format!(
            "Would serve [{start}, {end}) — fills a genuine gap"
        ));
    } else {
        r.success(&format!(
            "Would serve [{start}, {end}) — joins as redundant (network fully covered)"
        ));
    }
    r.separator();
    r
}

// ── shard circuit create ──────────────────────────────────────────────────────

pub async fn circuit_create(args: CircuitCreateArgs) -> Result<()> {
    let cfg = KwaaiNetConfig::load_or_create()?;
    let dht_prefix = cfg.effective_dht_prefix();
    let total_blocks = cfg.model_total_blocks() as usize;

    print_box_header("🔗 Create Inference Circuit");
    println!("  Model prefix: {}", dht_prefix);
    println!("  Total blocks: {}", total_blocks);
    println!();

    let mut client = RpcClient::connect().await.map_err(fail)?;
    let our_peer_id = our_peer_id(&mut client).await?;

    print_info("Discovering block circuit from DHT…");
    let update = client
        .block_coverage(Some(&dht_prefix), Some(total_blocks as u32))
        .await
        .map_err(fail)?;
    let chain = entries(&update);

    let chain = if let Some(ref f) = args.name_filter {
        let filtered: Vec<_> = chain
            .into_iter()
            .filter(|e| e.public_name.contains(f.as_str()))
            .collect();
        if filtered.is_empty() {
            bail!("No block servers matched name filter {:?}", f);
        }
        filtered
    } else {
        chain
    };

    println!("  Found {} node(s)", chain.len());

    // Pin by reachability, as `shard run` does — this path outlives the
    // session, so an undialable peer baked in here costs more.
    let pinned_path = pin_then_dial(
        &chain,
        total_blocks,
        &HashSet::new(),
        &mut HashSet::new(),
        (&our_peer_id, cfg.shard.local_route()),
        &mut DaemonDial(&mut client),
    )
    .await?;

    let seed = format!("{}{}", now_epoch(), our_peer_id.to_base58());
    let id = circuit_id_from(&seed);

    let circuit = Circuit {
        id: id.clone(),
        pinned_path: pinned_path
            .iter()
            .map(SerializableEntry::from_entry)
            .collect(),
        chain: chain.iter().map(SerializableEntry::from_entry).collect(),
        total_blocks,
        ttl_secs: args.ttl_minutes * 60,
        created_epoch: now_epoch(),
        last_used_epoch: now_epoch(),
    };

    let mut circuits = prune_circuits(load_circuits());
    circuits.push(circuit);
    save_circuits(&circuits)?;

    println!();
    print_success(&format!("Circuit {} established", id));
    println!();
    println!("  Pinned path:");
    for (i, entry) in pinned_path.iter().enumerate() {
        println!(
            "    [{:>2}] blocks {:>3}–{:>3}  {}",
            i + 1,
            entry.start_block,
            entry.end_block - 1,
            entry.public_name,
        );
    }
    println!();
    println!("  TTL: {} minutes", args.ttl_minutes);
    print_info(&format!(
        "Use: kwaainet shard run \"prompt\" --circuit {}",
        id
    ));
    print_separator();
    Ok(())
}

/// [`pin_then_dial`]'s dialer when the daemon is on the far side of gRPC.
struct DaemonDial<'a>(&'a mut RpcClient);

impl Dial for DaemonDial<'_> {
    async fn dial(&mut self, fresh: Vec<BlockServerEntry>) -> Vec<PeerId> {
        let mut failed = Vec::new();
        for entry in &fresh {
            if !dial(self.0, entry).await {
                failed.push(entry.peer_id);
            }
        }
        failed
    }
}

/// Have the daemon dial `entry`: at each address its record published, then
/// by peer id alone (the daemon resolves it). Whether a connection stands.
async fn dial(client: &mut RpcClient, entry: &BlockServerEntry) -> bool {
    let pid = entry.peer_id.to_base58();
    for addr in &entry.dial_addrs {
        let full = format!("{addr}/p2p/{pid}");
        if matches!(client.connect_peer(&pid, Some(&full)).await, Ok(r) if r.connected) {
            return true;
        }
    }
    matches!(client.connect_peer(&pid, None).await, Ok(r) if r.connected)
}

// ── shard run (network mode) ──────────────────────────────────────────────────

/// The `ShardRun` request for `args`: every flag the user typed, nothing the
/// daemon should decide (an unset flag stays unset).
fn run_request(args: &ShardRunArgs) -> Result<ShardRunRequest> {
    // The daemon resolves paths against its own working directory.
    let model_path = match &args.model_path {
        Some(p) => Some(
            std::path::absolute(p)
                .with_context(|| format!("--model-path {}", p.display()))?
                .display()
                .to_string(),
        ),
        None => None,
    };
    let as_u32 = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    Ok(ShardRunRequest {
        // An older daemon answers role/content alone.
        role: "user".to_string(),
        content: args.prompt.clone(),
        model: args.model.clone(),
        // The CLI renders its transcript from the run's telemetry.
        events: true,
        max_tokens: args.max_tokens.map(as_u32),
        total_blocks: args.total_blocks.map(as_u32),
        session_id: args.session_id,
        temperature: Some(args.temperature),
        top_p: Some(args.top_p),
        top_k: Some(as_u32(args.top_k)),
        route: match args.route {
            None => Route::Default,
            Some(RouteMode::Star) => Route::Star,
            Some(RouteMode::Chain) => Route::Chain,
        } as i32,
        circuit_id: args.circuit.clone(),
        name_filter: args.name_filter.clone(),
        model_path,
        ..Default::default()
    })
}

/// How a `shard run` ended, when it did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunEnd {
    /// The op finished (`Done`), or found nothing to run on.
    Finished,
    /// The interrupt fired: the op was cancelled and the caller should exit
    /// [`EXIT_INTERRUPTED`].
    Interrupted,
}

/// A future that resolves on SIGINT (Ctrl-C), with the handler installed
/// *now* rather than on first poll, so an interrupt during connect is not
/// lost to the default disposition.
fn interrupt() -> Result<impl std::future::Future<Output = ()>> {
    #[cfg(unix)]
    {
        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
            .context("installing the Ctrl-C handler")?;
        Ok(async move {
            sigint.recv().await;
        })
    }
    #[cfg(not(unix))]
    {
        Ok(async {
            let _ = tokio::signal::ctrl_c().await;
        })
    }
}

/// `kwaainet shard run` without `--local` or `--inference-url`.
pub async fn run(args: ShardRunArgs) -> Result<()> {
    let interrupted = interrupt()?;
    let client = connect_or_explain().await?;
    match run_with(&args, client, interrupted).await? {
        RunEnd::Finished => Ok(()),
        RunEnd::Interrupted => {
            std::io::stdout().flush().ok();
            std::process::exit(EXIT_INTERRUPTED);
        }
    }
}

/// One `shard run` on `client`, rendering to stdout, until the op ends or
/// `interrupted` resolves — then a Cancel frame goes to the daemon and
/// [`RunEnd::Interrupted`] comes back. No process exit here, so a test can
/// drive it against a stand-in daemon (`RpcClient::connect_with`) and fire
/// the interrupt itself.
pub(crate) async fn run_with(
    args: &ShardRunArgs,
    mut client: RpcClient,
    interrupted: impl std::future::Future<Output = ()>,
) -> Result<RunEnd> {
    let req = run_request(args)?;
    let mut op = match client.open(client_frame::Body::ShardRun(req)).await {
        Ok(op) => op,
        Err(RpcError::NotRunning) => return Err(explain_not_running()),
        Err(e) => return Err(fail(e)),
    };
    let mut view = RunView::new(args);

    tokio::pin!(interrupted);
    loop {
        tokio::select! {
            reply = op.next() => match reply {
                Ok(Some(body)) => {
                    if let Err(e) = view.on_reply(body).await {
                        view.abandon();
                        op.cancel(CANCEL_GRACE).await;
                        return Err(e);
                    }
                }
                Ok(None) => return view.finish().map(|()| RunEnd::Finished),
                Err(e) => return view.failed(e).map(|()| RunEnd::Finished),
            },
            _ = &mut interrupted => {
                view.abandon();
                op.cancel(CANCEL_GRACE).await;
                println!();
                return Ok(RunEnd::Interrupted);
            }
        }
    }
}

/// The transcript of one `shard run`, rebuilt from the run's replies.
///
/// Layout and wording are the pre-#316 CLI's, line for line; what changed is
/// where the facts come from — the daemon's telemetry instead of the CLI's
/// own loop.
struct RunView {
    prompt: String,
    name_filter: Option<String>,
    session_pinned: bool,
    stats: bool,
    #[cfg(feature = "synthetic")]
    synthetic: bool,

    /// `RESOLVED` has been rendered.
    resolved: bool,
    max_tokens: Option<u32>,
    /// "Discovering block circuit from DHT…" is printed with no newline yet.
    discovering: bool,
    /// The server list has been printed (once per run, as before).
    servers_shown: bool,
    /// The first `CHAIN_PINNED` has been rendered.
    pinned: bool,
    pinned_hops: usize,
    session_replaced: bool,
    n_input: u32,

    spinner: Option<crate::progress::Spinner>,
    generation_start: Option<Instant>,
    token_start: Instant,
    generated: usize,
    /// The next token is the first after a rebuild re-prefilled the reply
    /// so far: kept out of the decode statistics.
    reprefilled: bool,
    gen_bar: crate::progress::GenBar,

    token_times_ms: Vec<f64>,
    reprefill_ms: Vec<f64>,
    hop_buf: Vec<HopTiming>,
    all_hop_timings: Vec<Vec<HopTiming>>,
    route: String,
    synthetic_counts: Option<(u32, u32)>,
}

impl RunView {
    fn new(args: &ShardRunArgs) -> Self {
        Self {
            prompt: args.prompt.clone(),
            name_filter: args.name_filter.clone(),
            session_pinned: args.session_id.is_some(),
            stats: args.stats,
            #[cfg(feature = "synthetic")]
            synthetic: args.synthetic,
            resolved: false,
            max_tokens: None,
            discovering: false,
            servers_shown: false,
            pinned: false,
            pinned_hops: 0,
            session_replaced: false,
            n_input: 0,
            spinner: None,
            generation_start: None,
            token_start: Instant::now(),
            generated: 0,
            reprefilled: false,
            gen_bar: crate::progress::GenBar::new(args.max_tokens.unwrap_or(0)),
            token_times_ms: Vec::new(),
            reprefill_ms: Vec::new(),
            hop_buf: Vec::new(),
            all_hop_timings: Vec::new(),
            route: String::new(),
            synthetic_counts: None,
        }
    }

    async fn on_reply(&mut self, body: server_frame::Body) -> Result<()> {
        match body {
            server_frame::Body::InferenceEvent(ev) => self.on_event(ev).await,
            server_frame::Body::Token(t) => {
                self.on_token(t).await;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    async fn on_event(&mut self, ev: InferenceEvent) -> Result<()> {
        let phase = InferencePhase::try_from(ev.phase).unwrap_or(InferencePhase::Unspecified);
        match phase {
            InferencePhase::Resolved => self.on_resolved(&ev)?,
            InferencePhase::DiscoveryStart if ev.attempt.unwrap_or(1) == 1 => {
                if !self.servers_shown {
                    print!("  Discovering block circuit from DHT…");
                    std::io::stdout().flush().ok();
                    self.discovering = true;
                }
            }
            InferencePhase::CircuitLoaded if !self.servers_shown => {
                println!("  Circuit:      {}", ev.circuit_id);
                println!(
                    "  Nodes:        {} (from circuit)",
                    ev.peer_count.unwrap_or(0)
                );
            }
            InferencePhase::Servers if !self.servers_shown => self.on_servers(&ev),
            InferencePhase::ChainPinned => self.on_pinned(&ev),
            InferencePhase::HopOk if self.stats => {
                if let (Some(start), Some(end), Some(ms)) =
                    (ev.block_start, ev.block_end, ev.duration_ms)
                {
                    self.hop_buf
                        .push((ev.peer_name, start as usize, end as usize, ms));
                }
            }
            InferencePhase::HopFailed => print_warning(&hop_failure_line(&ev)),
            InferencePhase::PathRebuild => {
                // Off the token line before the warning.
                if self.generated > 0 {
                    println!();
                }
                print_warning(&ev.message);
                // Only the path that produced a token counts in --stats.
                self.hop_buf.clear();
                self.reprefilled = self.generated > 0;
            }
            InferencePhase::Complete => {
                self.route = ev.route;
                if let (Some(steps), Some(resets)) = (ev.synthetic_steps, ev.synthetic_kv_resets) {
                    self.synthetic_counts = Some((steps, resets));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn on_resolved(&mut self, ev: &InferenceEvent) -> Result<()> {
        #[cfg(feature = "synthetic")]
        if self.synthetic != crate::synthetic::is_synthetic_model(&ev.model) {
            bail!(
                "--synthetic and a model starting with {} go together (model: {})",
                crate::synthetic::MODEL_PREFIX,
                ev.model
            );
        }
        self.resolved = true;
        self.max_tokens = ev.max_tokens;
        print_box_header("🔗 KwaaiNet Distributed Inference");
        println!("  Model:        {}", ev.model);
        println!("  DHT prefix:   {}", ev.dht_prefix);
        println!("  Total blocks: {}", ev.total_blocks.unwrap_or(0));
        println!("  Prompt:       {:?}", self.prompt);
        println!();
        if ev.max_tokens.is_none() {
            print_warning(
                "The running node predates `shard run` options over gRPC and ignores \
                 them (--max-tokens, --route, sampling, --circuit, --name-filter, \
                 --session-id, --total-blocks, --model-path) — restart it on this binary",
            );
        }
        Ok(())
    }

    fn on_servers(&mut self, ev: &InferenceEvent) {
        self.servers_shown = true;
        self.discovering = false;
        println!("{} node(s)", ev.servers.len());
        let total = ev.total_blocks.unwrap_or(0);
        if ev.covered_blocks.unwrap_or(0) < total {
            print_warning("Block circuit has gaps — inference may be incomplete.");
        }
        println!();
        for (i, s) in ev.servers.iter().enumerate() {
            let tier_label = if s.trust_tier.is_empty() {
                String::new()
            } else {
                format!("  {}", s.trust_tier)
            };
            println!(
                "  [{:>2}] blocks {:>3}–{:>3}  {}  ({}){}",
                i + 1,
                s.block_start,
                s.block_end.saturating_sub(1),
                truncate_str(&s.peer_id, 17),
                truncate_str(&s.peer_name, 30),
                tier_label,
            );
        }
        println!();
    }

    fn on_pinned(&mut self, ev: &InferenceEvent) {
        self.pinned_hops = ev.hops.len();
        if self.pinned {
            // A rebuilt path: a fresh session, re-prefilling what we had.
            if self.session_pinned && !self.session_replaced {
                print_warning(&format!("--session-id replaced by {}", ev.session_id));
                self.session_replaced = true;
            } else {
                print_info(&format!("Session ID:   {}", ev.session_id));
            }
            // Re-indent so the resumed token stream starts cleanly.
            if self.generated > 0 {
                print!("  ");
                std::io::stdout().flush().ok();
            }
            return;
        }
        self.pinned = true;
        // A daemon predating SERVERS never closed the "Discovering…" line.
        if self.discovering {
            println!();
            self.discovering = false;
        }
        self.n_input = ev.input_tokens.unwrap_or(0);
        println!("  Input tokens: {}", self.n_input);
        println!("  Session ID:   {}", ev.session_id);
        match self.max_tokens {
            Some(n) => println!("  Max tokens:   {}", n),
            None => println!("  Max tokens:   (node default)"),
        }
        print_separator();

        println!("  Pinned path:");
        for (i, h) in ev.hops.iter().enumerate() {
            println!(
                "    [{:>2}] blocks {:>3}–{:>3}  {}",
                i + 1,
                h.block_start,
                h.block_end.saturating_sub(1),
                h.peer_name,
            );
        }
        println!();
        self.start_generation();
    }

    fn start_generation(&mut self) {
        if self.generation_start.is_some() {
            return;
        }
        let now = Instant::now();
        self.generation_start = Some(now);
        self.token_start = now;
        self.spinner = Some(crate::progress::Spinner::start(format!(
            "Prefilling {} input token(s)",
            self.n_input
        )));
    }

    async fn on_token(&mut self, t: ChatToken) {
        // The closing done=true token carries no text; Done follows it.
        if t.done {
            return;
        }
        self.start_generation();
        if self.stats && !self.reprefilled {
            let hops = std::mem::take(&mut self.hop_buf);
            if !hops.is_empty() {
                self.all_hop_timings.push(hops);
            }
        } else {
            self.hop_buf.clear();
        }

        if self.generated == 0 {
            let prefill_ms = self.token_start.elapsed().as_secs_f64() * 1000.0;
            if let Some(sp) = self.spinner.take() {
                sp.finish(format!(
                    "✓ Prefill  {prefill_ms:.0} ms  ({} input token(s))",
                    self.n_input
                ))
                .await;
            }
            println!();
            println!("  Assistant:");
            print!("  ");
            std::io::stdout().flush().ok();
        }

        print!("{}", t.text);
        std::io::stdout().flush().ok();

        let token_ms = self.token_start.elapsed().as_secs_f64() * 1000.0;
        if self.reprefilled {
            self.reprefill_ms.push(token_ms);
        } else {
            self.token_times_ms.push(token_ms);
        }
        self.generated += 1;
        if self.generated > 1 {
            self.gen_bar.tick(self.generated, token_ms);
        }
        self.token_start = Instant::now();
        self.reprefilled = false;
    }

    /// Stop drawing: the run is being abandoned.
    fn abandon(&mut self) {
        // Dropping the spinner clears its line.
        self.spinner.take();
    }

    /// The op ended in an error.
    fn failed(&mut self, e: RpcError) -> Result<()> {
        self.abandon();
        if let RpcError::Op {
            code: Code::NoPeersForModel,
            message,
        } = &e
        {
            // As before: nothing to run on is a finding, not a failure. The
            // answer completes the "Discovering…" line when it is open.
            match &self.name_filter {
                Some(f) if message.contains("with name containing") => {
                    println!("no nodes matched filter {:?}", f);
                    print_warning(&format!(
                        "No block servers with name containing {:?} found.",
                        f
                    ));
                }
                _ => {
                    println!("no nodes found");
                    println!();
                    print_warning("No block servers found in DHT for this model.");
                    print_info("Start serving with: kwaainet shard serve --model <path>");
                }
            }
            print_separator();
            return Ok(());
        }
        if self.discovering || self.generated > 0 {
            println!();
        }
        if matches!(e, RpcError::NotRunning) {
            return Err(explain_not_running());
        }
        Err(fail(e))
    }

    /// The op ended with `Done`: the summary, and `--stats`.
    fn finish(&mut self) -> Result<()> {
        self.abandon();
        let total_secs = self
            .generation_start
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        let n = self.generated;
        let tps = self.gen_bar.tps();

        println!();
        println!();
        print_success(&format!(
            "Generated {} tok  •  {:.1} tok/s  •  {:.1}s",
            n, tps, total_secs
        ));

        if self.stats && !self.token_times_ms.is_empty() {
            self.print_stats(total_secs);
        }

        print_separator();
        Ok(())
    }

    fn print_stats(&self, total_secs: f64) {
        let n = self.generated;
        let prefill_ms = self.token_times_ms[0];
        let decode_times: &[f64] = if self.token_times_ms.len() > 1 {
            &self.token_times_ms[1..]
        } else {
            &[]
        };
        let decode_avg_ms = if decode_times.is_empty() {
            0.0
        } else {
            decode_times.iter().sum::<f64>() / decode_times.len() as f64
        };
        let decode_min = decode_times.iter().copied().fold(f64::INFINITY, f64::min);
        let decode_max = decode_times
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let tps = if total_secs > 0.0 {
            n as f64 / total_secs
        } else {
            0.0
        };

        println!();
        println!("  ── Timing ────────────────────────────────────────────────");
        println!(
            "  Prefill:       {:>8.0}ms  ({} input tokens)",
            prefill_ms, self.n_input
        );
        if !decode_times.is_empty() {
            println!(
                "  Decode avg:    {:>8.0}ms/tok  (min {:.0}, max {:.0})",
                decode_avg_ms, decode_min, decode_max
            );
        }
        if !self.reprefill_ms.is_empty() {
            println!(
                "  Re-prefills:   {:>8}  ({:.0}ms, not in decode avg)",
                self.reprefill_ms.len(),
                self.reprefill_ms.iter().sum::<f64>()
            );
        }
        println!("  Total:         {:>8.1}s", total_secs);
        println!("  Throughput:    {:>8.1} tok/s", tps);
        println!("  Hops:          {:>8}", self.pinned_hops);
        println!("  Route:         {}", self.route);
        if let Some((steps, resets)) = self.synthetic_counts {
            println!(
                "  Synthetic:     {:>8} steps verified, {} KV reset(s)",
                steps, resets
            );
        }

        // Per-hop breakdown: average across decode tokens (skip prefill).
        let decode_hops: Vec<&Vec<HopTiming>> = self.all_hop_timings.iter().skip(1).collect();
        if decode_hops.is_empty() {
            return;
        }
        println!();
        println!("  ── Per-hop (decode avg) ──────────────────────────────────");
        // The first token's hops are the slot template: the path is pinned.
        let n_hops = decode_hops[0].len();
        for slot in 0..n_hops {
            let times: Vec<f64> = decode_hops
                .iter()
                .filter_map(|tok| tok.get(slot).map(|h| h.3))
                .collect();
            if times.is_empty() {
                continue;
            }
            let avg = times.iter().sum::<f64>() / times.len() as f64;
            let min = times.iter().copied().fold(f64::INFINITY, f64::min);
            let max = times.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let (name, start, end, _) = &decode_hops[0][slot];
            let blocks = end - start;
            println!(
                "  [{slot}] {name:<35} blocks {start:>3}–{end:>3} ({blocks:>2} blks)  \
                 avg {avg:>6.0}ms  min {min:.0}  max {max:.0}",
            );
        }
    }
}

/// The warning a failed hop has always printed in the run's output.
fn hop_failure_line(ev: &InferenceEvent) -> String {
    let short: String = ev.peer_id.chars().take(12).collect();
    match HopFailure::try_from(ev.failure).unwrap_or(HopFailure::Unspecified) {
        HopFailure::NoHandler => format!(
            "Peer {short} ({}) has no inference handler — skipping for this session",
            ev.peer_name
        ),
        HopFailure::Transient => format!(
            "Peer {short} ({}) transient error (not blacklisted): {}",
            ev.peer_name, ev.message
        ),
        _ => format!("Peer {short} ({}) failed: {}", ev.peer_name, ev.message),
    }
}
