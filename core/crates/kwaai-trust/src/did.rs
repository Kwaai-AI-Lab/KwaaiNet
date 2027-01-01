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

/// Construct a `did:key:` DID from a raw 32-byte Ed25519 public key
/// (finding F-016).
///
/// This is the issuer-DID shape the summit server uses (`state.rs →
/// AppState::new` builds exactly this): the multicodec prefix for
/// `ed25519-pub` (`0xed 0x01`) followed by the key, base58btc-encoded with
/// the multibase `z` prefix.
pub fn ed25519_key_to_did_key(key: &[u8; 32]) -> String {
    let mut multikey = vec![0xed_u8, 0x01_u8];
    multikey.extend_from_slice(key);
    format!("did:key:z{}", bs58::encode(&multikey).into_string())
}

/// Extract the raw 32-byte Ed25519 public key from a `did:key:z…` DID whose
/// multicodec is `ed25519-pub` (finding F-016).
///
/// This is the issuer shape the summit server uses; without it, genuine
/// summit VCs cannot be verified while self-minted `did:peer` ones can —
/// the exact inversion of the trust the VC system is meant to carry.
///
/// Returns `None` for any other multicodec (e.g. X25519's `0xec 0x01`),
/// non-base58btc input, or a payload that is not exactly
/// `0xed 0x01` + 32 bytes.
pub fn did_key_ed25519_bytes(did: &str) -> Option<[u8; 32]> {
    let encoded = did.strip_prefix("did:key:z")?;
    let decoded = bs58::decode(encoded).into_vec().ok()?;
    if decoded.len() != 2 + 32 || decoded[0] != 0xed || decoded[1] != 0x01 {
        return None;
    }
    decoded[2..34].try_into().ok()
}

/// Resolve a DID of either supported form to its raw Ed25519 public key
/// (finding F-016).
///
/// Both spellings of the *same* key — `did:key:z…` (issuer-issued, the
/// summit shape) and `did:peer:…` (node-issued, a PeerId embedding the key)
/// — resolve to the same 32 bytes. Signature verification, issuer pinning
/// and issuer-field agreement all compare keys, so a DID's spelling cannot
/// change what it is trusted for.
pub fn ed25519_key_of_did(did: &str) -> Option<[u8; 32]> {
    if let Some(key) = did_key_ed25519_bytes(did) {
        return Some(key);
    }
    let peer_id = did_to_peer_id(did)?;
    extract_ed25519_bytes(&peer_id)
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
    let x = &uncompressed[1..33];
    let y_lsb = uncompressed[64];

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
    Ok(format!(
        "did:key:z{}",
        bs58::encode(&multikey).into_string()
    ))
}

#[cfg(test)]
mod tests {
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

    // ── F-016: did:key parsing ─────────────────────────────────────────────

    fn did_key_case_table() -> Vec<(&'static str, String, Option<[u8; 32]>)> {
        let key: [u8; 32] = core::array::from_fn(|i| i as u8);
        vec![
            // Positive: the construction round-trips.
            (
                "round-trips a constructed did:key",
                ed25519_key_to_did_key(&key),
                Some(key),
            ),
            (
                "an arbitrary second key round-trips",
                ed25519_key_to_did_key(&[7u8; 32]),
                Some([7u8; 32]),
            ),
            // Negative: wrong multicodec (X25519 is 0xec 0x01, not 0xed 0x01).
            (
                "wrong multicodec (X25519)",
                format!(
                    "did:key:z{}",
                    bs58::encode(
                        [0xec_u8, 0x01]
                            .iter()
                            .chain(key.iter())
                            .copied()
                            .collect::<Vec<u8>>()
                    )
                    .into_string()
                ),
                None,
            ),
            // Negative: not base58btc.
            ("bad base58 alphabet", "did:key:z0OIl".to_string(), None),
            // Corner forms.
            ("no z multibase prefix", "did:key:ed01".to_string(), None),
            (
                "payload shorter than a key",
                format!(
                    "did:key:z{}",
                    bs58::encode([0xed_u8, 0x01, 0x02]).into_string()
                ),
                None,
            ),
            (
                "did:peer form is not a did:key",
                format!(
                    "did:peer:{}",
                    bs58::encode(
                        [0xed_u8, 0x01]
                            .iter()
                            .chain(key.iter())
                            .copied()
                            .collect::<Vec<u8>>()
                    )
                    .into_string()
                ),
                None,
            ),
            ("empty string", String::new(), None),
            ("bare did:key: prefix", "did:key:z".to_string(), None),
        ]
    }

    #[test]
    fn did_key_ed25519_table() {
        for (description, did, expected) in did_key_case_table() {
            assert_eq!(
                did_key_ed25519_bytes(&did),
                expected,
                "{description} ({did})"
            );
        }
    }

    /// The construction must byte-for-byte match what the summit server
    /// builds, or summit-issued VCs will not resolve.
    #[test]
    fn did_key_construction_matches_the_summit_server() {
        let key: [u8; 32] = core::array::from_fn(|i| (i * 7) as u8);
        let mut multikey = vec![0xed_u8, 0x01_u8];
        multikey.extend_from_slice(&key);
        let summit_style = format!("did:key:z{}", bs58::encode(&multikey).into_string());
        assert_eq!(ed25519_key_to_did_key(&key), summit_style);
    }
}
