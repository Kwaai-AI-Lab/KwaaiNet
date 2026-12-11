//! Cross-turn KV reuse: what a client expects a session to hold, and what a
//! server reports it holds. Both ride the inference wire as optional fields.

use serde::{Deserialize, Serialize};

/// The state a client last saw a session in; a server refuses a step that
/// carries one its session does not match (or cannot rewind to).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvExpect {
    pub len: u32,
    pub digest: [u8; 32],
}

/// A session's state after a step: positions held, the running digest of
/// everything it consumed, and the idle time left before it is evicted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvState {
    pub len: u32,
    pub digest: [u8; 32],
    pub expires_in_s: u32,
}

/// Refusal: the server holds no session with this id.
pub const KV_MISS: &str = "KV_MISS: no such session on this server";
/// Refusal: the session does not hold the expected length and digest.
pub const KV_MISMATCH: &str = "KV_MISMATCH: session does not hold the expected state";
