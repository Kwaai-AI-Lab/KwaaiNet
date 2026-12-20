//! Record validators for inbound stores (finding F-009).
//!
//! Hivemind gates DHT writes behind a `RecordValidator`; this port shipped
//! without one, so any peer able to open a connection could write any key —
//! in particular, overwrite another node's announcement records (per-block
//! coverage, the inference-nodes and VPK registries) and redirect a victim's
//! fetches to attacker peers. [`NATIVE_P2P_SECURITY.md` §2.1] tracks this as
//! the highest-priority gap.
//!
//! # The binding
//!
//! Every kwaai announce record is stored under a subkey of
//! `msgpack(peer_id_base58)` — the subkey *names the announcing node*. An
//! Ed25519 PeerId is an identity multihash of the protobuf-encoded public
//! key, so the verifying key is recoverable from the subkey alone and cannot
//! be swapped by the writer. A record whose subkey names a peer must carry
//! that peer's signature over the complete store element: key, subkey,
//! value, expiration, and storage tier.
//!
//! # What is deliberately not covered
//!
//! Subkeys that do not name a PeerId (`_petals.models` subkeys are model
//! prefixes) name no identity to bind to, and their value formats are a
//! published wire format that must not change (`announce.rs` module docs) —
//! those elements pass through unvalidated, as before. The address list has
//! its own signed envelope (`DHTServerInfo::signed_addrs`), whose docs this
//! module is the answer to. A whole-dictionary STORE has no per-entry
//! signatures, so one containing peer subkeys is rejected. A plain value
//! cannot replace an existing dictionary containing peer subkeys.
//!
//! # Rollout
//!
//! Validation is on by default; `KWAAI_DHT_REQUIRE_SIGNED_RECORDS=0` opts a
//! mixed-version fleet out during the upgrade window (unsigned records then
//! store, as before). Old peers' unsigned stores are rejected by upgraded
//! nodes — the records are 360 s TTL, so the map self-heals as the fleet
//! converges.
//!
//! [`NATIVE_P2P_SECURITY.md` §2.1`]: ../..docs/NATIVE_P2P_SECURITY.md

/// Whether the env var opts this node out of record validation.
/// Pure parse of the variable's value, so the table can test it directly.
pub fn validation_required_from(var: Option<&str>) -> bool {
    !matches!(var, Some("0") | Some("false") | Some("no"))
}

/// Whether this node requires signed records. The kill-switch for a
/// mixed-version fleet: `KWAAI_DHT_REQUIRE_SIGNED_RECORDS=0` restores the
/// old accept-anything behavior during an upgrade window.
pub fn validation_required() -> bool {
    validation_required_from(
        std::env::var("KWAAI_DHT_REQUIRE_SIGNED_RECORDS")
            .ok()
            .as_deref(),
    )
}

/// Validate one store element (finding F-009).
///
/// * A subkey that msgpack-decodes to a base58 [`PeerId`] names the
///   announcing node: `signature` must be that node's Ed25519 signature over
///   the complete element.
/// * Any other subkey names no identity to bind to and passes unvalidated
///   (see the module docs — the catalog keys' value formats are a published
///   wire format).
///
pub fn validate_element(
    key: &[u8],
    subkey: &[u8],
    value: &[u8],
    expiration: f64,
    in_cache: bool,
    signature: Option<&[u8]>,
) -> Result<(), String> {
    // Only a msgpack *string* can name a peer; announce subkeys are
    // `msgpack(peer_id_base58)`. Anything else is a catalog or opaque
    // subkey — no identity to bind to.
    let Ok(subkey_str) = rmp_serde::from_slice::<String>(subkey) else {
        return Ok(());
    };
    let Ok(peer_id) = subkey_str.parse::<libp2p::PeerId>() else {
        return Ok(());
    };
    // The subkey names a peer: the record must be signed by that peer.
    let node_key = extract_ed25519_bytes(&peer_id).ok_or_else(|| {
        "record rejected: subkey names a peer whose Ed25519 key cannot be recovered".to_string()
    })?;
    let verifying_key = ed25519_dalek::VerifyingKey::from_bytes(&node_key)
        .map_err(|_| "record rejected: subkey names an unusable Ed25519 key".to_string())?;
    let signature = match signature.filter(|s| !s.is_empty()) {
        Some(sig) => sig,
        None => return Err("record rejected: unsigned (peer subkey)".to_string()),
    };
    let signature = ed25519_dalek::Signature::from_slice(signature)
        .map_err(|_| "record rejected: signature is malformed".to_string())?;
    use ed25519_dalek::Verifier as _;
    verifying_key
        .verify(
            &signed_record_payload(key, subkey, value, expiration, in_cache),
            &signature,
        )
        .map_err(|_| "record rejected: signature does not verify".to_string())
}

/// Domain-separated, unambiguous bytes signed for one peer-keyed STORE
/// element. All fields that determine where and how long the value is stored
/// are covered; otherwise a peer could replay a genuine value under another
/// key or with a far-future expiration.
pub fn signed_record_payload(
    key: &[u8],
    subkey: &[u8],
    value: &[u8],
    expiration: f64,
    in_cache: bool,
) -> Vec<u8> {
    let mut payload = Vec::with_capacity(key.len() + subkey.len() + value.len() + 42);
    payload.extend_from_slice(b"kwaainet-dht-store-v1\0");
    for bytes in [key, subkey, value] {
        payload.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
        payload.extend_from_slice(bytes);
    }
    payload.extend_from_slice(&expiration.to_bits().to_be_bytes());
    payload.push(u8::from(in_cache));
    payload
}

/// Whether this raw msgpack subkey names a PeerId. Whole-dictionary STOREs
/// have no per-entry signature field, so a dictionary containing one of these
/// subkeys must be refused rather than merged around the validator.
pub fn peer_subkey(subkey: &[u8]) -> bool {
    rmp_serde::from_slice::<String>(subkey)
        .ok()
        .and_then(|s| s.parse::<libp2p::PeerId>().ok())
        .is_some()
}

/// Extract the raw 32-byte Ed25519 public key from a libp2p PeerId.
///
/// Twin of `kwaai_trust::extract_ed25519_bytes` — kept local so the DHT
/// crate does not pull kwaai-trust's dependency tree; the two must not
/// drift (both are covered by their crates' tables).
pub fn extract_ed25519_bytes(peer_id: &libp2p::PeerId) -> Option<[u8; 32]> {
    let bytes = peer_id.to_bytes();
    // An Ed25519 PeerId is an identity multihash of
    // protobuf{ key_type=Ed25519(0x08 0x01), data(0x12) len 32(0x20) }.
    for i in 0..bytes.len().saturating_sub(35) {
        if bytes[i] == 0x08 && bytes[i + 1] == 0x01 && bytes[i + 2] == 0x12 && bytes[i + 3] == 0x20
        {
            return bytes[i + 4..i + 36].try_into().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── the kill-switch parse ────────────────────────────────────────────

    /// One row of the kill-switch table.
    struct SwitchCase {
        description: &'static str,
        var: Option<&'static str>,
        expect: bool,
    }

    #[test]
    fn validation_required_from_table() {
        let cases = vec![
            // Positive: validation is the default in every unset/garbage case.
            SwitchCase {
                description: "unset",
                var: None,
                expect: true,
            },
            SwitchCase {
                description: "explicit 1",
                var: Some("1"),
                expect: true,
            },
            SwitchCase {
                description: "garbage value",
                var: Some("yes please"),
                expect: true,
            },
            SwitchCase {
                description: "empty string",
                var: Some(""),
                expect: true,
            },
            // Negative: the documented opt-outs.
            SwitchCase {
                description: "0",
                var: Some("0"),
                expect: false,
            },
            SwitchCase {
                description: "false",
                var: Some("false"),
                expect: false,
            },
            SwitchCase {
                description: "no",
                var: Some("no"),
                expect: false,
            },
        ];
        for case in cases {
            assert_eq!(
                validation_required_from(case.var),
                case.expect,
                "{}",
                case.description
            );
        }
    }

    // ── record validation ───────────────────────────────────────────────

    /// One row of the validator table.
    struct ValidCase {
        description: &'static str,
        subkey: Vec<u8>,
        value: Vec<u8>,
        signature: Option<Vec<u8>>,
        expect: Result<(), &'static str>,
    }

    fn peer_subkey(peer_id: &libp2p::PeerId) -> Vec<u8> {
        rmp_serde::to_vec(&peer_id.to_base58()).unwrap()
    }

    fn str_subkey(s: &str) -> Vec<u8> {
        rmp_serde::to_vec(&s).unwrap()
    }

    const TEST_KEY: &[u8] = b"test-key";
    const TEST_EXP: f64 = 4_102_444_800.0;

    fn sign_with(keypair: &libp2p::identity::Keypair, subkey: &[u8], value: &[u8]) -> Vec<u8> {
        keypair
            .clone()
            .try_into_ed25519()
            .unwrap()
            .sign(&signed_record_payload(
                TEST_KEY, subkey, value, TEST_EXP, false,
            ))
    }

    fn valid_cases() -> Vec<ValidCase> {
        let node = libp2p::identity::Keypair::generate_ed25519();
        let node_peer = node.public().to_peer_id();
        let value = b"server-info-ext-bytes".to_vec();

        let other = libp2p::identity::Keypair::generate_ed25519();
        let other_peer = other.public().to_peer_id();
        let other_value = b"other-node".to_vec();

        // A PeerId with no recoverable Ed25519 key: SHA-256 multihash style,
        // as pre-Ed25519 RSA PeerIds are.
        let mut hashed = vec![0x12u8, 0x20];
        hashed.extend_from_slice(&[0x33u8; 32]);
        let hashed_peer = libp2p::PeerId::from_bytes(&hashed).unwrap();

        vec![
            // Positive: the announce kinds, signed by the subkey's node.
            ValidCase {
                description: "peer subkey, signed by that peer",
                subkey: peer_subkey(&node_peer),
                value: value.clone(),
                signature: Some(sign_with(&node, &peer_subkey(&node_peer), &value)),
                expect: Ok(()),
            },
            ValidCase {
                description: "a second node, its own subkey",
                subkey: peer_subkey(&other_peer),
                value: other_value.clone(),
                signature: Some(sign_with(&other, &peer_subkey(&other_peer), &other_value)),
                expect: Ok(()),
            },
            // Positive: non-peer subkeys pass (the catalog).
            ValidCase {
                description: "catalog subkey (model prefix), unsigned",
                subkey: str_subkey("Qwen/Qwen3-8B-hf"),
                value: value.clone(),
                signature: None,
                expect: Ok(()),
            },
            // Negative: the spoof is exactly what these rows deny.
            ValidCase {
                description: "peer subkey, unsigned (the spoof)",
                subkey: peer_subkey(&node_peer),
                value: value.clone(),
                signature: None,
                expect: Err("unsigned"),
            },
            ValidCase {
                description: "peer subkey, signature by a different key",
                subkey: peer_subkey(&node_peer),
                value: value.clone(),
                signature: Some(sign_with(
                    &libp2p::identity::Keypair::generate_ed25519(),
                    &peer_subkey(&node_peer),
                    &value,
                )),
                expect: Err("verify"),
            },
            ValidCase {
                description: "peer subkey, signature over different bytes",
                subkey: peer_subkey(&node_peer),
                value: value.clone(),
                signature: Some(sign_with(
                    &node,
                    &peer_subkey(&node_peer),
                    b"something else",
                )),
                expect: Err("verify"),
            },
            // Boundary: empty means unsigned.
            ValidCase {
                description: "peer subkey, empty signature",
                subkey: peer_subkey(&node_peer),
                value: value.clone(),
                signature: Some(vec![]),
                expect: Err("unsigned"),
            },
            // Corner.
            ValidCase {
                description: "peer subkey whose key cannot be recovered",
                subkey: peer_subkey(&hashed_peer),
                value: value.clone(),
                signature: Some(sign_with(&node, &peer_subkey(&hashed_peer), &value)),
                expect: Err("recover"),
            },
            ValidCase {
                description: "63-byte signature",
                subkey: peer_subkey(&node_peer),
                value: value.clone(),
                signature: Some(vec![0u8; 63]),
                expect: Err("malformed"),
            },
            ValidCase {
                description: "all-zero 64-byte signature",
                subkey: peer_subkey(&node_peer),
                value: value.clone(),
                signature: Some(vec![0u8; 64]),
                expect: Err("verify"),
            },
        ]
    }

    #[test]
    fn validate_element_table() {
        for case in valid_cases() {
            let got = validate_element(
                TEST_KEY,
                &case.subkey,
                &case.value,
                TEST_EXP,
                false,
                case.signature.as_deref(),
            );
            let label = case.description;
            match case.expect {
                Ok(()) => {
                    assert!(got.is_ok(), "{label}: was refused: {got:?}");
                }
                Err(fragment) => {
                    let err = got.err().unwrap_or_else(|| panic!("{label}: was allowed"));
                    assert!(
                        err.contains(fragment),
                        "{label}: {err:?} lacks {fragment:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn signature_covers_placement_expiration_and_tier() {
        let node = libp2p::identity::Keypair::generate_ed25519();
        let subkey = peer_subkey(&node.public().to_peer_id());
        let value = b"server-info";
        let signature = sign_with(&node, &subkey, value);

        for (key, tag, exp, in_cache) in [
            (&b"other-key"[..], &subkey[..], TEST_EXP, false),
            (TEST_KEY, &subkey[..], TEST_EXP + 1.0, false),
            (TEST_KEY, &subkey[..], TEST_EXP, true),
        ] {
            assert!(
                validate_element(key, tag, value, exp, in_cache, Some(&signature)).is_err(),
                "mutated store metadata accepted"
            );
        }
        assert!(
            validate_element(TEST_KEY, &subkey, value, TEST_EXP, false, Some(&signature),).is_ok()
        );
    }
}
