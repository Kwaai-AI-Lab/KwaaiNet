//! `kwaainet reputation` — display and manage the local peer trust store.
//!
//! The running node holds the store and is its only writer, so every
//! subcommand asks its `Trust` service. With no node running, `list` and
//! `show` read `reputation.json` directly; `reset` says to start the node.

use anyhow::{bail, Result};

use crate::cli::{ReputationAction, ReputationArgs};
use crate::display::*;
use crate::reputation::{
    reputation_file, PeerReputation, PeerSelector, ReputationStore, TrustTier,
};
use kwaai_trust::grpc::{pb, peers, TrustClient};

pub async fn run(args: ReputationArgs) -> Result<()> {
    match args.action {
        ReputationAction::List => list().await,
        ReputationAction::Show { peer_id } => show(&peer_id).await,
        ReputationAction::Reset { peer_id } => reset_peer(&peer_id).await,
    }
}

// ---------------------------------------------------------------------------
// Reaching the node
// ---------------------------------------------------------------------------

type Client = TrustClient<kwaai_rpc::Connection>;

/// The running node's `Trust` service, or `None` when no node is running.
/// Any other failure (a token the node refuses) is an error.
async fn connect() -> Result<Option<Client>> {
    match kwaai_rpc::connect(&kwaai_config::run_dir()).await {
        Ok(conn) => Ok(Some(TrustClient::new(conn))),
        Err(kwaai_rpc::Error::NotRunning) => Ok(None),
        Err(e) => Err(anyhow::anyhow!(e)),
    }
}

/// Every peer with its score, by score descending: from the running node,
/// or from the file it saves when none is running. A node too old to serve
/// `Trust` gives kwaai-rpc's "update and restart the node" error.
async fn all_peers() -> Result<Vec<PeerReputation>> {
    match connect().await? {
        Some(mut client) => list_from(&mut client).await,
        None => Ok(
            ReputationStore::load(&reputation_file(&kwaai_config::kwaainet_dir()))
                .list(&PeerSelector::All),
        ),
    }
}

async fn list_from(client: &mut Client) -> Result<Vec<PeerReputation>> {
    let reply = client
        .list_reputation(pb::ListReputationRequest {
            peers: peers(&PeerSelector::All),
        })
        .await
        .map_err(kwaai_rpc::Error::from)?
        .into_inner();
    Ok(reply.peers.into_iter().map(Into::into).collect())
}

/// The peer `peer_id` names: the exact id, else the first (highest-scored)
/// whose id starts with it.
fn find<'a>(rows: &'a [PeerReputation], peer_id: &str) -> Option<&'a PeerReputation> {
    rows.iter()
        .find(|r| r.peer_id == peer_id)
        .or_else(|| rows.iter().find(|r| r.peer_id.starts_with(peer_id)))
}

// ---------------------------------------------------------------------------
// list
// ---------------------------------------------------------------------------

// Column widths (chars):  NAME=18  TIER=10  SCORE=7  N=6  LATENCY=9  PEER_ID=13
// Row total: 2 + 18 + 2 + 10 + 2 + 7 + 2 + 6 + 2 + 9 + 2 + 13 = 75
const TABLE_SEP: &str =
    "  ───────────────────────────────────────────────────────────────────────────";

async fn list() -> Result<()> {
    let rows = all_peers().await?;

    print_box_header("Peer Reputation — Local Trust View");

    if rows.is_empty() {
        print_info("No peer observations recorded yet.");
        print_info("Run `kwaainet shard run` to start collecting data.");
        return Ok(());
    }

    println!(
        "  {:<18}  {:<10}  {:<7}  {:<6}  {:<9}  PEER ID",
        "PEER NAME", "TIER", "SCORE", "N", "LATENCY"
    );
    println!("{TABLE_SEP}");

    for row in &rows {
        println!(
            "  {:<18}  {:<10}  {:<7.3}  {:<6}  {:<9}  {}",
            truncate(&row.public_name, 18),
            tier_badge(row.tier),
            row.score,
            row.sample_count,
            format_latency(row.avg_latency_ms, row.sample_count),
            truncate(&row.peer_id, 13),
        );
    }

    println!("{TABLE_SEP}");
    println!("  {} peer(s) observed.", rows.len());
    Ok(())
}

// ---------------------------------------------------------------------------
// show
// ---------------------------------------------------------------------------

async fn show(peer_id: &str) -> Result<()> {
    let rows = all_peers().await?;

    // Accept prefix match.
    let Some(row) = find(&rows, peer_id) else {
        print_error(&format!("No reputation data for peer: {peer_id}"));
        print_info("Run `kwaainet reputation list` to see known peers.");
        return Ok(());
    };

    // Box inner width = 69 display cols; "Peer: " = 6 cols.
    // "..." (U+2026) counts as 2 display cols, so max pure-ASCII name before ellipsis = 61.
    print_box_header(&format!("Peer: {}", truncate(&row.public_name, 61)));
    println!("  ID:           {}", row.peer_id);
    println!("  Trust tier:   {}", tier_badge(row.tier));
    println!("  Score:        {:.4}", row.score);
    println!("  Samples:      {}", row.sample_count);
    println!("  Availability: {:.1}%", row.availability * 100.0);
    println!(
        "  Avg latency:  {}",
        format_latency(row.avg_latency_ms, row.sample_count)
    );
    if let Some(ratio) = row.throughput_ratio {
        println!("  Throughput:   {:.1}% of claimed", ratio * 100.0);
    } else {
        println!("  Throughput:   — (no TPS measurements)");
    }
    println!("  First seen:   {} ago", format_age(row.first_seen_secs));
    println!("  Last seen:    {} ago", format_age(row.last_seen_secs));

    println!();
    print_info("Tiers: Unknown (<5 samples) | Known (<0.40) | Verified (<0.70) | Trusted (>=0.70)");
    Ok(())
}

// ---------------------------------------------------------------------------
// reset
// ---------------------------------------------------------------------------

async fn reset_peer(peer_id: &str) -> Result<()> {
    // The node holds the store in memory and would write its copy back over
    // an edited file, so a reset is always the node's to make.
    let Some(mut client) = connect().await? else {
        bail!(
            "no node is running, and the running node is what holds the reputation \
             store. Start it (kwaainet start --daemon), then run \
             `kwaainet reputation reset {peer_id}` again"
        );
    };

    // Accept prefix match, against what the node holds now.
    let rows = list_from(&mut client).await?;
    let Some(full_id) = find(&rows, peer_id).map(|r| r.peer_id.clone()) else {
        print_warning(&format!("No reputation data for peer: {peer_id}"));
        return Ok(());
    };

    let removed = client
        .reset_reputation(pb::ResetReputationRequest {
            peers: peers(&PeerSelector::Peer(full_id.clone())),
        })
        .await
        .map_err(kwaai_rpc::Error::from)?
        .into_inner()
        .removed;
    if removed.is_empty() {
        // Forgotten by someone else between the list and the reset.
        print_warning(&format!("No reputation data for peer: {peer_id}"));
        return Ok(());
    }
    print_success(&format!("Cleared reputation data for: {full_id}"));
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn tier_badge(tier: TrustTier) -> &'static str {
    match tier {
        TrustTier::Unknown => "[UNKNOWN]",
        TrustTier::Known => "[KNOWN]",
        TrustTier::Verified => "[VERIFIED]",
        TrustTier::Trusted => "[TRUSTED]",
    }
}

/// Truncate a string to `max` Unicode scalar values, appending "..." if cut.
/// Uses char boundaries — never panics on multibyte input.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        // Reserve 1 char for the ellipsis.
        let cut: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

/// Format a latency value into a bounded string (max 9 chars).
///
/// - <1 s   → "999 ms"
/// - <60 s  → "9.9 s"
/// - <3600 s → "99 min"
/// - else   → "99+ hr"
///
/// Returns "—" when sample_count is 0.
fn format_latency(avg_ms: f64, sample_count: usize) -> String {
    if sample_count == 0 {
        return "—".to_string();
    }
    if avg_ms < 1_000.0 {
        format!("{:.0} ms", avg_ms)
    } else if avg_ms < 60_000.0 {
        format!("{:.1} s", avg_ms / 1_000.0)
    } else if avg_ms < 3_600_000.0 {
        format!("{:.0} min", avg_ms / 60_000.0)
    } else {
        format!("{:.0}+ hr", avg_ms / 3_600_000.0)
    }
}

fn format_age(ts_secs: u64) -> String {
    let now = crate::reputation::now_secs();
    let elapsed = now.saturating_sub(ts_secs);
    format_uptime(elapsed)
}
