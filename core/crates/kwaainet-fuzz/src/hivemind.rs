//! Target 1 — the hivemind unary envelope (B1: any remote peer).
//!
//! Every inbound unary call a peer sends starts as uvarint framing
//! (`read_framed` / `read_framed_futures` / `read_framed_deadline` /
//! `unframe`) around a `PersistentConnectionRequest` protobuf, then splits
//! into request (`decode_unary_request`) or response (`decode_unary_response`)
//! halves. This target runs arbitrary bytes through all of that, plus the
//! two round-trips that pin the codecs' contracts, plus the cross-checks
//! the framed readers promise: **the tokio and futures implementations must
//! agree on the same bytes** — they are a deliberate twin pair, and drift
//! between them is exactly the kind of bug table tests miss — and the
//! inbound worker's deadline reader (finding F-006) must agree with both for
//! any complete frame.

use crate::{campaign, Rng, DEFAULT_ITERS};
use kwaai_hivemind_dht::wire::{
    decode_unary_request, decode_unary_response, encode_unary_request, encode_unary_response,
    frame, read_framed, read_framed_deadline, read_framed_futures, unframe, WireError,
    MAX_FRAME_LEN,
};

/// A generated frame in either direction, built by the protocol's own
/// encoders — the shapes the inbound path actually parses.
fn gen_valid(rng: &mut Rng) -> Vec<u8> {
    let call_id = rng.next_bytes(32);
    let peer = rng.next_bytes(48);
    let proto = match rng.next_below(4) {
        0 => "DHTProtocol.rpc_store".to_string(),
        1 => "DHTProtocol.rpc_find".to_string(),
        2 => "DHTProtocol.ping".to_string(),
        _ => String::from_utf8_lossy(&rng.next_bytes(24)).into_owned(),
    };
    let data = rng.next_bytes(200);
    if rng.next_bool() {
        frame(&encode_unary_request(&call_id, &peer, &proto, &data))
    } else {
        frame(&encode_unary_response(&call_id, Ok(data)))
    }
}

/// The input classes, mixed by [`campaign`].
pub fn run(iters: u64, seed: u64) {
    campaign("hivemind_unary", iters, seed, gen_valid, check_input);
}

/// Default-seed campaign for the bin entry point.
pub fn run_default() {
    run(DEFAULT_ITERS, 0x6B77_6169_0002);
}

/// One input through every entry point the inbound unary path has.
///
/// Panics here are findings: a parser panic (remote peer, pre-auth), a
/// codec that does not round-trip, or the twin readers disagreeing.
pub fn check_input(data: &[u8]) {
    // Framing: unframe never panics, and what it returns is exactly the
    // bytes at the length prefix — trailing bytes after the declared payload
    // stay unread, which is the reader's contract, not a mismatch.
    if let Ok((inner, consumed)) = unframe(data) {
        assert_eq!(
            &data[consumed - inner.len()..consumed],
            inner,
            "unframe({}) returned a payload that is not at the varint prefix",
            hex(data)
        );
    }

    // Envelope decodes never panic, and every accepted request round-trips:
    // `data` is the unframed view (what read_framed hands the dispatcher),
    // and the re-encoded output is framed, so it is unframed before the
    // re-decode — the same two-step the inbound path performs.
    if let Ok((call_id, peer, proto, payload)) = decode_unary_request(data) {
        let framed = encode_unary_request(&call_id, &peer, &proto, &payload);
        let (re, _) =
            unframe(&framed).unwrap_or_else(|e| panic!("re-encoded request does not unframe: {e}"));
        let decoded = decode_unary_request(re)
            .unwrap_or_else(|e| panic!("re-decode of an accepted request failed: {e}"));
        assert_eq!(
            decoded,
            (call_id, peer, proto, payload),
            "request codec not idempotent for {}",
            hex(data)
        );
    }
    if let Ok((call_id, result)) = decode_unary_response(data) {
        let framed = encode_unary_response(&call_id, result.clone());
        let (re, _) = unframe(&framed)
            .unwrap_or_else(|e| panic!("re-encoded response does not unframe: {e}"));
        let (call_id2, result2) = decode_unary_response(re)
            .unwrap_or_else(|e| panic!("re-decode of an accepted response failed: {e}"));
        assert_eq!(
            (call_id2, result2),
            (call_id, result),
            "response codec not idempotent for {}",
            hex(data)
        );
    }

    // The twin framed readers. Both run on the same bytes; a payload that
    // decodes under one reader and not the other is a protocol fork.
    let futures_result = {
        let mut cursor = data;
        futures::executor::block_on(read_framed_futures(&mut cursor))
    };
    let tokio_result = TOKIO_RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread runtime for the fuzz harness")
        })
        .block_on(async {
            let mut cursor = data;
            read_framed(&mut cursor).await
        });

    assert_eq!(
        futures_result.is_ok(),
        tokio_result.is_ok(),
        "twin readers disagree on {} — futures: {futures_result:?}, tokio: {tokio_result:?}",
        hex(data)
    );
    if let (Ok(a), Ok(b)) = (&futures_result, &tokio_result) {
        assert_eq!(
            a,
            b,
            "twin readers read different payloads for {}",
            hex(data)
        );
        // And the payload is what unframe says it is — framing, the varint
        // decode and the payload read must be one consistent parser.
        if let Ok((inner, _)) = unframe(data) {
            assert_eq!(a, inner, "framed read ≠ unframe for {}", hex(data));
        }
    }

    // The third reader: the one the inbound unary worker uses (finding
    // F-006), the same frame through `read_framed_deadline`. A complete
    // in-memory frame resolves at once, so with a generous budget it must
    // agree with the twins exactly; a `ReadDeadline` here would be the
    // deadline manufacturing a rejection the parser never made.
    let deadline_result = TOKIO_RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread runtime for the fuzz harness")
        })
        .block_on(async {
            let mut cursor = data;
            read_framed_deadline(&mut cursor, std::time::Duration::from_secs(5)).await
        });
    match (&tokio_result, &deadline_result) {
        (Ok(a), Ok(b)) => assert_eq!(
            a, b,
            "deadline reader read a different payload for {}",
            hex(data)
        ),
        (Err(e), Err(d)) => assert!(
            !matches!(d, WireError::ReadDeadline { .. }),
            "a complete frame hit the read deadline for {} — read_framed refused it as {e}",
            hex(data)
        ),
        _ => panic!(
            "deadline reader disagrees with read_framed on {} — read_framed: {tokio_result:?}, deadline: {deadline_result:?}",
            hex(data)
        ),
    }

    // The cap: a length declaration above MAX_FRAME_LEN is refused without
    // allocating — a regression here is a 10 MiB-per-frame remote memory
    // lever. Probed on short inputs only: the at-cap arm allocates the full
    // 10 MiB before failing on the short payload, so probing every input
    // would make the campaign about allocation.
    if data.len() < 16 {
        let over =
            (MAX_FRAME_LEN as u64 + 1 + u64::from(data.first().copied().unwrap_or(0)) % 4) as usize;
        let mut varint_buf = [0u8; 10];
        let prefix = unsigned_varint::encode::usize(over, &mut varint_buf);
        let mut framed = prefix.to_vec();
        framed.extend_from_slice(data);
        let mut cursor = framed.as_slice();
        let res = futures::executor::block_on(read_framed_futures(&mut cursor));
        assert!(
            res.is_err(),
            "a {over}-byte declaration must be refused without allocating"
        );
    }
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
    /// The mutation classes find the length-confusion shapes the generators
    /// know about, on a small budget — the long campaigns are the bins.
    #[test]
    fn a_short_campaign_holds() {
        super::run(2_000, 0xAA11);
    }

    #[test]
    fn empty_input_is_rejected_not_panicked_on() {
        super::check_input(b"");
        super::check_input(&[0x80]);
        super::check_input(&[0xff; 10]);
    }
}
