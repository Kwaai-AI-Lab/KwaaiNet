//! DID utilities for KwaaiNet
//!
//! KwaaiNet uses `did:peer` for node identities. A node's DID is derived
//! directly from its libp2p PeerId, which is itself derived from an Ed25519
//! keypair. This makes it a **self-certifying identifier** — no external
//! registry is needed to bind a DID to a cryptographic key.
//!
//! ## Format
//! ```text
//! did:peer:<base58-encoded-peer-id>
//! ```
//!
//! ## Key insight
//! The libp2p PeerId is functionally equivalent to a `did:key`. It is already
//! used as the Layer 1 identity anchor throughout the KwaaiNet DHT. This module
//! provides the glue between the libp2p world and the W3C DID world.

use libp2p::PeerId;

/// Multicodec varint prefix for P-256 (secp256r1) public keys: 0x1200
/// Encoded as a two-byte varint: 0x80 0x24
const P256_MULTICODEC: &[u8] = &[0x80, 0x24];

/// Convert a libp2p `PeerId` to a `did:peer:` DID string
///
/// # Example
/// ```ignore
/// // did:peer:QmYyQSo1c1Ym7orWxLYvCuxRjeczyuq4GNGbMaFfkMhp4
/// let did = peer_id_to_did(&peer_id);
/// ```
pub fn peer_id_to_did(peer_id: &PeerId) -> String {
    format!("did:peer:{}", peer_id.to_base58())
}

/// Extract a `PeerId` from a `did:peer:` DID string
///
/// Returns `None` if the DID is not in `did:peer:` format or the base58 is invalid.
pub fn did_to_peer_id(did: &str) -> Option<PeerId> {
    did.strip_prefix("did:peer:")
        .and_then(|base58| base58.parse().ok())
}

/// Returns `true` if the given DID string corresponds to the given `PeerId`
pub fn did_matches_peer(did: &str, peer_id: &PeerId) -> bool {
    did_to_peer_id(did).map(|p| p == *peer_id).unwrap_or(false)
}

/// Construct the W3C verification method URI for a node's primary key
///
/// Format: `did:peer:<base58>#key-1`
///
/// This is used in the `verificationMethod` field of a `CredentialProof`.
pub fn verification_method(peer_id: &PeerId) -> String {
    format!("{}#key-1", peer_id_to_did(peer_id))
}

/// Extract the raw 32-byte Ed25519 public key from a libp2p PeerId
///
/// A libp2p PeerId for an Ed25519 key is a multihash of the protobuf-encoded
/// public key:
/// ```text
/// identity_multihash( protobuf{ key_type=Ed25519, data=<32 bytes> } )
/// ```
///
/// The protobuf pattern is: `\x08\x01\x12\x20` + 32 key bytes.
/// The multihash wrapper prepends `\x00` (identity code) + varint(length).
///
/// Returns `None` for PeerIds that do not encode an Ed25519 public key
/// (e.g., SHA256-hashed RSA keys that predate the identity-multihash scheme).
pub fn extract_ed25519_bytes(peer_id: &PeerId) -> Option<[u8; 32]> {
    // Decoded, not searched for: a byte scan for `08 01 12 20` also matches
    // inside a key of another type. Twin of
    // `kwaai_hivemind_dht::validator::extract_ed25519_bytes`.
    const IDENTITY_MULTIHASH: u64 = 0x00;
    let mh: &libp2p::multihash::Multihash<64> = peer_id.as_ref();
    if mh.code() != IDENTITY_MULTIHASH {
        return None;
    }
    let key = libp2p::identity::PublicKey::try_decode_protobuf(mh.digest())
        .ok()?
        .try_into_ed25519()
        .ok()?;
    Some(key.to_bytes())
}

/// Derive a `did:key:` DID from a P-256 public key in DER/SPKI format.
///
/// The browser's `credential.response.getPublicKey()` returns the public key
/// in SubjectPublicKeyInfo (SPKI / DER) format. This function:
///
/// 1. Extracts the 65-byte uncompressed P-256 point (prefix `0x04` + x + y)
///    from the end of the SPKI envelope
/// 2. Compresses it to 33 bytes (prefix `0x02`/`0x03` + x)
/// 3. Prepends the P-256 multicodec varint (`0x80 0x24`)
/// 4. Base58btc-encodes the result with a leading `z` (multibase prefix)
///
/// # Errors
/// Returns an error if the bytes are too short or the uncompressed-point
/// prefix (`0x04`) is missing.
pub fn p256_spki_to_did(spki_bytes: &[u8]) -> Result<String, anyhow::Error> {
    // The last 65 bytes of a P-256 SPKI are the uncompressed public key:
    //   0x04 || x (32 bytes) || y (32 bytes)
    if spki_bytes.len() < 65 {
        return Err(anyhow::anyhow!(
            "SPKI too short: expected ≥65 bytes, got {}",
            spki_bytes.len()
        ));
    }
    let uncompressed = &spki_bytes[spki_bytes.len() - 65..];
    if uncompressed[0] != 0x04 {
        return Err(anyhow::anyhow!(
            "Expected uncompressed point prefix 0x04, got 0x{:02x}",
            uncompressed[0]
        ));
    }
    Ok(did_from_p256_tail(&uncompressed[1..]))
}

/// Derive a `did:key:` DID from a raw 65-byte uncompressed P-256 point
/// (`0x04 || x || y`) (finding F-014).
///
/// This is the COSE-path twin of [`p256_spki_to_did`]: the summit server
/// must derive a registrant's DID from the *verified* passkey COSE key
/// rather than from client-asserted SPKI bytes, and the COSE form of a
/// P-256 key is exactly this point. Both paths produce identical DIDs
/// for the same key (pinned by tests).
pub fn p256_point_to_did(point: &[u8]) -> Result<String, anyhow::Error> {
    if point.len() != 65 {
        return Err(anyhow::anyhow!(
            "P-256 point must be 65 bytes (0x04 || x || y), got {}",
            point.len()
        ));
    }
    if point[0] != 0x04 {
        return Err(anyhow::anyhow!(
            "P-256 point must be uncompressed (0x04 prefix), got 0x{:02x}",
            point[0]
        ));
    }
    Ok(did_from_p256_tail(&point[1..]))
}

/// Shared tail of both derivation paths: compress the point and encode it.
fn did_from_p256_tail(x_y: &[u8]) -> String {
    let x = &x_y[..32];
    let y_lsb = x_y[63]; // x (32) || y (32); the LSB of y is the last byte

    // Compress: 0x02 if y is even, 0x03 if y is odd
    let prefix = if y_lsb & 1 == 0 { 0x02u8 } else { 0x03u8 };
    let mut compressed = Vec::with_capacity(33);
    compressed.push(prefix);
    compressed.extend_from_slice(x);

    // Prepend multicodec varint for P-256
    let mut multikey = Vec::with_capacity(2 + 33);
    multikey.extend_from_slice(P256_MULTICODEC);
    multikey.extend_from_slice(&compressed);

    // Base58btc encode and prepend multibase 'z' prefix
    format!("did:key:z{}", bs58::encode(&multikey).into_string())
}

#[cfg(test)]
mod tests {

    // ── F-014: point-based DID derivation ─────────────────────────────────

    /// A P-256 point whose x is even/odd to cover both compression bits.
    fn test_point(y_odd: bool) -> Vec<u8> {
        let mut point = vec![0x04];
        point.extend_from_slice(&[0x11u8; 32]); // x
        let y = if y_odd { [0x37u8; 32] } else { [0x36u8; 32] };
        point.extend_from_slice(&y);
        point
    }

    /// One row of the point-derivation table.
    struct PointCase {
        description: &'static str,
        point: Vec<u8>,
        expect_ok: bool,
    }

    fn point_cases() -> Vec<PointCase> {
        vec![
            // Positive: both parities of y (the compression bit is derived
            // from y's least-significant bit).
            PointCase {
                description: "uncompressed point, y even",
                point: test_point(false),
                expect_ok: true,
            },
            PointCase {
                description: "uncompressed point, y odd",
                point: test_point(true),
                expect_ok: true,
            },
            // Negative: compressed or wrong-prefix forms.
            PointCase {
                description: "compressed form (0x02 prefix)",
                point: {
                    let mut p = test_point(false);
                    p[0] = 0x02;
                    p
                },
                expect_ok: false,
            },
            PointCase {
                description: "odd-compressed form (0x03 prefix)",
                point: {
                    let mut p = test_point(true);
                    p[0] = 0x03;
                    p
                },
                expect_ok: false,
            },
            // Boundary: length.
            PointCase {
                description: "one byte short",
                point: test_point(false)[..64].to_vec(),
                expect_ok: false,
            },
            PointCase {
                description: "one byte long",
                point: {
                    let mut p = test_point(false);
                    p.push(0);
                    p
                },
                expect_ok: false,
            },
            // Corner.
            PointCase {
                description: "empty",
                point: vec![],
                expect_ok: false,
            },
            PointCase {
                description: "prefix only",
                point: vec![0x04],
                expect_ok: false,
            },
        ]
    }

    #[test]
    fn p256_point_did_table() {
        for case in point_cases() {
            let got = p256_point_to_did(&case.point);
            assert_eq!(
                got.is_ok(),
                case.expect_ok,
                "{}: {:?}",
                case.description,
                got.err()
            );
        }
    }

    /// The SPKI path and the point path must derive the SAME DID for the
    /// same key — the summit server switches between them.
    #[test]
    fn point_and_spki_paths_agree() {
        let point = test_point(false);
        let mut spki = vec![0u8; 26]; // envelope; the SPKI path reads the tail
        spki.extend_from_slice(&point);

        let via_point = p256_point_to_did(&point).expect("point path");
        let via_spki = p256_spki_to_did(&spki).expect("spki path");
        assert_eq!(via_point, via_spki);
    }

    use super::*;

    #[test]
    fn roundtrip_peer_id_did() {
        // Generate a fresh keypair and PeerId
        let keypair = libp2p::identity::Keypair::generate_ed25519();
        let peer_id = keypair.public().to_peer_id();

        let did = peer_id_to_did(&peer_id);
        assert!(did.starts_with("did:peer:"));

        let recovered = did_to_peer_id(&did).expect("should round-trip");
        assert_eq!(recovered, peer_id);
    }

    #[test]
    fn did_matches_peer_positive() {
        let keypair = libp2p::identity::Keypair::generate_ed25519();
        let peer_id = keypair.public().to_peer_id();
        let did = peer_id_to_did(&peer_id);
        assert!(did_matches_peer(&did, &peer_id));
    }

    /// Only an Ed25519 PeerId yields a key; the same table as the DHT
    /// crate's twin.
    #[test]
    fn extract_ed25519_bytes_table() {
        let node = libp2p::identity::Keypair::generate_ed25519();
        let node_key = node.public().try_into_ed25519().unwrap().to_bytes();
        // secp256k1 (key type 2) whose data starts with the Ed25519 header.
        let mut lookalike_pb = vec![0x08, 0x02, 0x12, 38, 0x08, 0x01, 0x12, 0x20];
        lookalike_pb.extend_from_slice(&[0x44; 34]);
        let mut lookalike = vec![0x00, lookalike_pb.len() as u8];
        lookalike.extend_from_slice(&lookalike_pb);
        let mut sha256 = vec![0x12u8, 0x20];
        sha256.extend_from_slice(&[0x33u8; 32]);

        struct Case {
            description: &'static str,
            peer: PeerId,
            expected: Option<[u8; 32]>,
        }
        let cases = [
            Case {
                description: "Ed25519 PeerId: its own key",
                peer: node.public().to_peer_id(),
                expected: Some(node_key),
            },
            Case {
                description: "SHA-256 multihash: no key in it",
                peer: PeerId::from_bytes(&sha256).unwrap(),
                expected: None,
            },
            Case {
                description: "another key type containing the Ed25519 header",
                peer: PeerId::from_bytes(&lookalike).unwrap(),
                expected: None,
            },
        ];
        for case in cases {
            assert_eq!(
                extract_ed25519_bytes(&case.peer),
                case.expected,
                "{}",
                case.description
            );
        }
    }

    #[test]
    fn extract_ed25519_roundtrip() {
        let keypair = libp2p::identity::Keypair::generate_ed25519();
        let peer_id = keypair.public().to_peer_id();
        let key_bytes = extract_ed25519_bytes(&peer_id).expect("should extract Ed25519 bytes");
        assert_eq!(key_bytes.len(), 32);
    }
}
