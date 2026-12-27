//! `kwaainet reputation` — display and manage the local peer trust store.
//!
//! The daemon is the only writer of `reputation.json` while it runs (#316,
//! T5): it records observations into one in-memory store and saves from it, so
//! a CLI writing the file at the same time lost one side's changes. `list` and
//! `show` therefore ask the daemon (`ReputationList`), and `reset` has the
//! daemon do it (`ReputationReset`). With no daemon running, `list` and `show`
//! read the file instead — nothing else is writing it — but `reset` does not
//! write it: the daemon owns that file.

use anyhow::Result;
use kwaai_rpc::v1::ReputationPeer;

use crate::cli::{ReputationAction, ReputationArgs};
use crate::display::*;
use crate::reputation::ReputationStore;
use crate::rpc_client::{fail, RpcClient, RpcError};

pub async fn run(args: ReputationArgs) -> Result<()> {
    match args.action {
        ReputationAction::List => list(&peers().await?),
        ReputationAction::Show { peer_id } => show(&peers().await?, &peer_id),
        ReputationAction::Reset { peer_id } => reset_peer(&peer_id).await,
    }
}

/// Every scored peer, highest first: the running daemon's view, or the file's
/// when no daemon is running.
async fn peers() -> Result<Vec<ReputationPeer>> {
    let daemon = match RpcClient::connect().await {
        Ok(mut client) => client.reputation_list().await,
        Err(e) => Err(e),
    };
    match daemon {
        Ok(peers) => Ok(peers),
        // No daemon, or one too old to answer: reading the file is safe
        // either way, since reading cannot lose anyone's write.
        Err(RpcError::NotRunning | RpcError::TooOld) => Ok(crate::grpc_server::reputation_peers(
            &ReputationStore::load(),
        )),
        Err(e) => Err(fail(e)),
    }
}

// ---------------------------------------------------------------------------
// list
// ---------------------------------------------------------------------------

// Column widths (chars):  NAME=18  TIER=10  SCORE=7  N=6  LATENCY=9  PEER_ID=13
// Row total: 2 + 18 + 2 + 10 + 2 + 7 + 2 + 6 + 2 + 9 + 2 + 13 = 75
const TABLE_SEP: &str =
    "  ───────────────────────────────────────────────────────────────────────────";

fn list(scored: &[ReputationPeer]) -> Result<()> {
    print_box_header("Peer Reputation — Local Trust View");

    if scored.is_empty() {
        print_info("No peer observations recorded yet.");
        print_info("Run `kwaainet shard run` to start collecting data.");
        return Ok(());
    }

    println!(
        "  {:<18}  {:<10}  {:<7}  {:<6}  {:<9}  PEER ID",
        "PEER NAME", "TIER", "SCORE", "N", "LATENCY"
    );
    println!("{TABLE_SEP}");

    for p in scored {
        println!(
            "  {:<18}  {:<10}  {:<7.3}  {:<6}  {:<9}  {}",
            truncate(&p.public_name, 18),
            tier_badge(&p.tier),
            p.score,
            p.sample_count,
            format_latency(p.avg_latency_ms, p.sample_count as usize),
            truncate(&p.peer_id, 13),
        );
    }

    println!("{TABLE_SEP}");
    println!("  {} peer(s) observed.", scored.len());
    Ok(())
}

// ---------------------------------------------------------------------------
// show
// ---------------------------------------------------------------------------

fn show(scored: &[ReputationPeer], peer_id: &str) -> Result<()> {
    // Accept prefix match.
    let matched = scored
        .iter()
        .find(|p| p.peer_id == peer_id || p.peer_id.starts_with(peer_id));

    let Some(p) = matched else {
        print_error(&format!("No reputation data for peer: {peer_id}"));
        print_info("Run `kwaainet reputation list` to see known peers.");
        return Ok(());
    };

    // Box inner width = 69 display cols; "Peer: " = 6 cols.
    // "..." (U+2026) counts as 2 display cols, so max pure-ASCII name before ellipsis = 61.
    print_box_header(&format!("Peer: {}", truncate(&p.public_name, 61)));
    println!("  ID:           {}", p.peer_id);
    println!("  Trust tier:   {}", tier_badge(&p.tier));
    println!("  Score:        {:.4}", p.score);
    println!("  Samples:      {}", p.sample_count);
    println!("  Availability: {:.1}%", p.availability * 100.0);
    println!(
        "  Avg latency:  {}",
        format_latency(p.avg_latency_ms, p.sample_count as usize)
    );
    if let Some(ratio) = p.throughput_ratio {
        println!("  Throughput:   {:.1}% of claimed", ratio * 100.0);
    } else {
        println!("  Throughput:   — (no TPS measurements)");
    }
    println!("  First seen:   {} ago", format_age(p.first_seen_secs));
    println!("  Last seen:    {} ago", format_age(p.last_seen_secs));

    println!();
    print_info("Tiers: Unknown (<5 samples) | Known (<0.40) | Verified (<0.70) | Trusted (>=0.70)");
    Ok(())
}

// ---------------------------------------------------------------------------
// reset
// ---------------------------------------------------------------------------

/// Have the daemon forget one peer (prefix match, as always).
///
/// Needs a running node: the daemon is the file's only writer, and a reset
/// written behind its back is exactly the lost update this replaced.
async fn reset_peer(peer_id: &str) -> Result<()> {
    let mut client = RpcClient::connect().await.map_err(fail)?;
    match client.reputation_reset(peer_id).await.map_err(fail)? {
        Some(full_id) => print_success(&format!("Cleared reputation data for: {full_id}")),
        None => print_warning(&format!("No reputation data for peer: {peer_id}")),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// `TrustTier::as_str` in brackets — the tier arrives as that string from the
/// daemon, and from [`crate::grpc_server::reputation_peers`] offline.
fn tier_badge(tier: &str) -> String {
    format!("[{tier}]")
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
