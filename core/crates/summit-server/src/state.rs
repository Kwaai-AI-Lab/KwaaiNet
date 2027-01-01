//! Shared application state

use anyhow::{Context, Result};
use deadpool_postgres::Pool;
use ed25519_dalek::SigningKey;
use std::sync::Arc;
use webauthn_rs::prelude::*;

use crate::config::Config;

pub struct AppState {
    pub webauthn: Arc<Webauthn>,
    pub db: Pool,
    pub signing_key: SigningKey,
    /// DID of the summit server's own issuer identity
    pub issuer_did: String,
    /// Per-IP budget for `POST /api/register/begin` (finding F-017: each
    /// begin inserts a Postgres row, so an anonymous flood grows the table
    /// one row per request).
    pub register_limiter: std::sync::Mutex<BeginRateLimiter>,
    /// Per-IP budget for `POST /api/auth/begin` (same finding).
    pub auth_limiter: std::sync::Mutex<BeginRateLimiter>,
}

impl AppState {
    pub fn new(
        webauthn: Arc<Webauthn>,
        db: Pool,
        signing_key: SigningKey,
        begin_window: std::time::Duration,
        begin_max: u32,
    ) -> Self {
        // The issuer DID is a did:web pointing to the RP origin, or a fixed identifier.
        // For simplicity we encode the public key as a did:key.
        let verifying_key = signing_key.verifying_key();
        let pubkey_bytes = verifying_key.to_bytes();

        // Ed25519 multicodec prefix: 0xed 0x01
        let mut multikey = vec![0xed_u8, 0x01_u8];
        multikey.extend_from_slice(&pubkey_bytes);
        let issuer_did = format!("did:key:z{}", bs58::encode(&multikey).into_string());

        Self {
            webauthn,
            db,
            signing_key,
            issuer_did,
            register_limiter: std::sync::Mutex::new(BeginRateLimiter::new(begin_window, begin_max)),
            auth_limiter: std::sync::Mutex::new(BeginRateLimiter::new(begin_window, begin_max)),
        }
    }
}

// ---------------------------------------------------------------------------
// Rate limiting (finding F-017)
// ---------------------------------------------------------------------------

/// Fixed-window per-IP rate limiter for the unauthenticated begin
/// endpoints (`register_begin` / `auth_begin`), each of which inserts a
/// Postgres row on every call — anonymous row-flooding otherwise costs an
/// attacker one request per row.
///
/// The window and maximum are deliberately fixed and conservative: begins
/// are rare per human, and a browser needs at most a handful.
pub struct BeginRateLimiter {
    window: std::time::Duration,
    max: u32,
    hits: std::collections::HashMap<std::net::IpAddr, (std::time::Instant, u32)>,
}

/// Bounded: once the map holds more IPs than this, windows that have
/// already rolled are dropped, so a rotating source of addresses cannot
/// grow the map without limit.
const PRUNE_THRESHOLD: usize = 1024;

impl BeginRateLimiter {
    /// A limiter allowing `max` begins per IP per `window`.
    pub fn new(window: std::time::Duration, max: u32) -> Self {
        Self {
            window,
            max,
            hits: std::collections::HashMap::new(),
        }
    }

    /// Would a begin from `ip` at `now` be allowed? Counts it either way —
    /// a refused request frees no slot, but spends none either.
    ///
    /// Fixed window: the first request from an IP opens a window, at most
    /// `max` requests fit inside it, and the window closes `window` after
    /// it opened (a request at exactly the edge opens the next one).
    pub fn check(&mut self, ip: std::net::IpAddr, now: std::time::Instant) -> bool {
        if self.hits.len() > PRUNE_THRESHOLD {
            self.hits
                .retain(|_, (start, _)| now.duration_since(*start) < self.window);
        }
        match self.hits.get_mut(&ip) {
            Some((start, count)) if now.duration_since(*start) < self.window => {
                *count += 1;
                *count <= self.max
            }
            _ => {
                self.hits.insert(ip, (now, 1));
                true
            }
        }
    }
}

pub type SharedState = Arc<AppState>;

pub fn build_webauthn(config: &Config) -> Result<Webauthn> {
    let origin = url::Url::parse(&config.rp_origin).context("Invalid RP_ORIGIN URL")?;
    WebauthnBuilder::new(&config.rp_id, &origin)
        .context("Failed to create WebauthnBuilder")?
        .rp_name("Kwaai Summit 2026")
        .build()
        .context("Failed to build Webauthn")
}

pub fn build_signing_key(hex: &str) -> Result<SigningKey> {
    let bytes = hex::decode(hex).context("SUMMIT_SIGNING_KEY_HEX is not valid hex")?;
    let arr: [u8; 32] = bytes.try_into().map_err(|_| {
        anyhow::anyhow!("SUMMIT_SIGNING_KEY_HEX must be exactly 32 bytes (64 hex chars)")
    })?;
    Ok(SigningKey::from_bytes(&arr))
}

// ---------------------------------------------------------------------------
// Tests — F-017: the begin rate limiter
// ---------------------------------------------------------------------------

#[cfg(test)]
mod f017_tests {
    use super::*;

    /// One row of the limiter table: a sequence of checks from (ip, offset)
    /// pairs, and what each must return.
    struct LimiterCase {
        description: &'static str,
        /// (ip, offset-from-t0) per check.
        checks: Vec<(&'static str, std::time::Duration)>,
        /// Expected result per check.
        expect: Vec<bool>,
    }

    fn limiter_cases() -> Vec<LimiterCase> {
        let a = "192.0.2.10";
        let b = "198.51.100.7";
        let w = std::time::Duration::from_secs(60);
        vec![
            // Positive: a lone begin and a different IP after this one
            // saturates are both fine.
            LimiterCase {
                description: "first request allowed",
                checks: vec![(a, std::time::Duration::ZERO)],
                expect: vec![true],
            },
            LimiterCase {
                description: "a different IP is not affected",
                checks: std::iter::repeat_n((a, std::time::Duration::ZERO), 11)
                    .chain(std::iter::once((b, std::time::Duration::ZERO)))
                    .collect(),
                expect: {
                    let mut v = vec![true; 11];
                    v[10] = false; // a is over its budget
                    v.push(true); // b is fresh
                    v
                },
            },
            // Negative: the flood is what the limiter exists to refuse.
            LimiterCase {
                description: "max+1 refused in the same window",
                checks: std::iter::repeat_n((a, std::time::Duration::ZERO), 11).collect(),
                expect: {
                    let mut v = vec![true; 11];
                    v[10] = false;
                    v
                },
            },
            // Boundary: exactly max is allowed; the window rolls at its
            // edge and a new window admits again.
            LimiterCase {
                description: "exactly max allowed, next window resets",
                checks: std::iter::repeat_n((a, std::time::Duration::ZERO), 10)
                    .chain([(a, w), (a, w + std::time::Duration::from_secs(1))])
                    .collect(),
                expect: {
                    let mut v = vec![true; 10];
                    v.push(true); // new window, 1st
                    v.push(true); // 2nd in the new window
                    v
                },
            },
            // Corner: a refused request does not spend another slot — the
            // map counts attempts within the window, not successes.
            LimiterCase {
                description: "refusals keep coming until the window rolls",
                checks: std::iter::repeat_n((a, std::time::Duration::ZERO), 13).collect(),
                expect: {
                    let mut v = vec![true; 10];
                    v.extend(vec![false; 3]);
                    v
                },
            },
        ]
    }

    #[test]
    fn begin_rate_limiter_table() {
        for case in limiter_cases() {
            let mut limiter = BeginRateLimiter::new(std::time::Duration::from_secs(60), 10);
            let t0 = std::time::Instant::now();
            for (i, ((ip, offset), expect)) in
                case.checks.iter().zip(case.expect.iter()).enumerate()
            {
                let ip: std::net::IpAddr = ip.parse().expect("a valid IP");
                let got = limiter.check(ip, t0 + *offset);
                assert_eq!(
                    got, *expect,
                    "{}: check {i} (ip {ip}, +{:?})",
                    case.description, offset
                );
            }
        }
    }
}
