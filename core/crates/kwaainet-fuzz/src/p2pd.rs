//! Target 2 — the p2pd control protocol (B5: local, loopback-only since the
//! F-011 remediation, but still a parser chain with caps to keep honest).
//!
//! The control socket's inbound path is `read_frame` (gogo-protobuf's
//! `DelimitedReader` framing, the 10 MiB cap), the stream-handler unwrap
//! (`unwrap_stream_handler_request`), and the `p2pd.pb` protobufs
//! (`PersistentConnectionRequest`, `StreamInfo`) whose fields — peer ids,
//! protocol names, addresses — are daemon-composed from remote data. This
//! target runs arbitrary bytes through all of it, plus round-trips of the
//! wire types, plus the cap check that keeps a hostile client from
//! pre-allocating unbounded memory.

use crate::{campaign, Rng, DEFAULT_ITERS};
use kwaai_p2p_daemon::protocol::p2pd::{
    persistent_connection_request, CallUnaryRequest, PersistentConnectionRequest,
};
use kwaai_p2p_daemon::server::read_frame;
use kwaai_p2p_daemon::stream::unwrap_stream_handler_request;
use prost::Message;

/// The cap `read_frame` enforces — imported here so the harness fails to
/// compile if the daemon ever renames or drops it.
const MAX_MESSAGE_SIZE: usize = kwaai_p2p_daemon::persistent::MAX_FRAME_SIZE;

fn gen_valid(rng: &mut Rng) -> Vec<u8> {
    let call_id = rng.next_bytes(16);
    let peer = rng.next_bytes(42);
    let proto = match rng.next_below(3) {
        0 => "DHTProtocol.rpc_store".to_string(),
        _ => String::from_utf8_lossy(&rng.next_bytes(16)).into_owned(),
    };
    let data = rng.next_bytes(160);

    let payload = PersistentConnectionRequest {
        call_id: call_id.clone(),
        message: Some(persistent_connection_request::Message::CallUnary(
            CallUnaryRequest {
                peer,
                proto,
                data: data.clone(),
            },
        )),
    }
    .encode_to_vec();

    // Frame it exactly as the wire does.
    let mut varint_buf = [0u8; 10];
    let prefix = unsigned_varint::encode::usize(payload.len(), &mut varint_buf);
    let mut framed = prefix.to_vec();
    framed.extend_from_slice(&payload);
    framed
}

pub fn run(iters: u64, seed: u64) {
    campaign("p2pd_control", iters, seed, gen_valid, check_input);
}

pub fn run_default() {
    run(DEFAULT_ITERS, 0x6B77_6169_0003);
}

/// One input through the control-protocol parsers.
pub fn check_input(data: &[u8]) {
    // The stream-handler unwrap: arbitrary bytes in, `(call_id, dht_payload)`
    // or an error, never a panic. When it accepts, the very same message
    // re-encoded must unwrap to the same pair.
    if let Ok((call_id, dht_payload)) = unwrap_stream_handler_request(data) {
        let re = PersistentConnectionRequest {
            call_id: call_id.clone(),
            message: Some(persistent_connection_request::Message::CallUnary(
                CallUnaryRequest {
                    peer: Vec::new(),
                    proto: String::new(),
                    data: dht_payload.clone(),
                },
            )),
        }
        .encode_to_vec();
        let (call_id2, dht_payload2) = unwrap_stream_handler_request(&re)
            .unwrap_or_else(|e| panic!("re-unwrap of an accepted request failed: {e}"));
        assert_eq!(
            (call_id2, dht_payload2),
            (call_id, dht_payload),
            "stream-handler unwrap not idempotent for {}",
            hex(data)
        );
    }

    // The control frame reader: cap enforced, payload exact, no panic. A
    // runtime is shared across iterations — building one per input would
    // dominate the campaign's time.
    let rt = TOKIO_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime for the fuzz harness")
    });
    let read = rt.block_on(async {
        let mut cursor = data;
        read_frame(&mut cursor).await
    });
    if let Ok(payload) = &read {
        // Whatever the varint said, the payload is exactly the bytes at the
        // prefix — trailing bytes past the declared payload stay unread.
        let varint_len = varint_prefix_len(data).expect("a read frame has a varint prefix");
        assert_eq!(
            &data[varint_len..varint_len + payload.len()],
            payload.as_slice(),
            "read_frame payload is not at the varint prefix for {}",
            hex(data)
        );
    }

    // The cap: declaring more than MAX_MESSAGE_SIZE is refused. Compose the
    // input's own bytes as the payload so the declaration is the only thing
    // that varies.
    let declared = MAX_MESSAGE_SIZE as u64 + 1 + (data.first().copied().unwrap_or(0) as u64) % 3;
    let mut varint_buf = [0u8; 10];
    let prefix = unsigned_varint::encode::u64(declared, &mut varint_buf);
    let mut oversized = prefix.to_vec();
    oversized.extend_from_slice(data);
    let refused = rt.block_on(async {
        let mut cursor = oversized.as_slice();
        read_frame(&mut cursor).await
    });
    assert!(
        refused.is_err(),
        "a {declared}-byte control frame declaration must be refused"
    );
}

/// Length in bytes of the uvarint prefix, by re-reading it the way the
/// parsers do (continuation bit, at most ten bytes).
fn varint_prefix_len(data: &[u8]) -> Option<usize> {
    for (i, b) in data.iter().take(10).enumerate() {
        if b & 0x80 == 0 {
            return Some(i + 1);
        }
    }
    None
}

fn hex(data: &[u8]) -> String {
    let mut out = String::new();
    for b in data.iter().take(64) {
        out.push_str(&format!("{b:02x}"));
    }
    if data.len() > 64 {
        out.push('…');
    }
    out
}

static TOKIO_RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();

#[cfg(test)]
mod tests {
    #[test]
    fn a_short_campaign_holds() {
        super::run(2_000, 0xBB22);
    }

    #[test]
    fn empty_and_barely_varint_inputs_do_not_panic() {
        super::check_input(b"");
        super::check_input(&[0x80]);
        super::check_input(&[0xff; 10]);
        super::check_input(&[0xff; 11]);
    }
}
