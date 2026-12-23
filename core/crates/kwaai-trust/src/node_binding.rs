//! Summit node binding (finding F-015): the message a node signs to prove
//! control of its identity key to the summit server, and its verification.
//!
//! The summit server issues a [`BindingRequest`]: 32 random bytes and the
//! passkey DID of the account the node is being bound to. The operator pastes
//! it into `kwaainet identity sign-binding`, which shows the account and signs
//! [`BindingRequest::message`] with the node's libp2p identity key.
//!
//! That key also authenticates the node on the mesh (libp2p-noise signs
//! `"noise-libp2p-static-key:" || <static key>` with it), so the node never
//! signs bytes it was handed: the message starts with [`DOMAIN`], which no
//! other protocol's message does, and the request must parse before anything
//! is signed. Naming the account in the signed message means a signature
//! obtained for one account cannot complete a binding for another, and lets
//! the operator see whose account they are binding the node to.

use libp2p::{identity::PublicKey, multihash::Multihash, PeerId};

/// Prefix of every node-binding message. Versioned: a change to the message
/// layout takes a new prefix.
pub const DOMAIN: &[u8] = b"kwaai-summit-node-binding-v1:";

/// Length of the server's random challenge.
pub const CHALLENGE_LEN: usize = 32;

/// Prefix of a passkey account DID (`did:key:` over a P-256 key, base58btc).
const ACCOUNT_DID_PREFIX: &str = "did:key:z";

/// Longest account DID accepted. A P-256 `did:key` is about 57 characters.
const MAX_ACCOUNT_DID_LEN: usize = 128;

/// The identity multihash code: an Ed25519 PeerId carries its public key.
const IDENTITY_MULTIHASH: u64 = 0x00;

const BASE58_ALPHABET: &str = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// A binding request: the server's challenge and the account the node is
/// being bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingRequest {
    pub challenge: [u8; CHALLENGE_LEN],
    pub account_did: String,
}

impl BindingRequest {
    /// A request, once `account_did` is checked to be a passkey DID.
    pub fn new(challenge: [u8; CHALLENGE_LEN], account_did: &str) -> Result<Self, String> {
        check_account_did(account_did)?;
        Ok(Self {
            challenge,
            account_did: account_did.to_string(),
        })
    }

    /// The bytes handed to the operator: the challenge, then the account DID.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(CHALLENGE_LEN + self.account_did.len());
        out.extend_from_slice(&self.challenge);
        out.extend_from_slice(self.account_did.as_bytes());
        out
    }

    /// Parse what [`to_bytes`](Self::to_bytes) produced. Anything else is
    /// refused, so `sign-binding` cannot be made to sign arbitrary bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() <= CHALLENGE_LEN {
            return Err(format!(
                "a binding request is {CHALLENGE_LEN} bytes of challenge and an account DID; got {} bytes",
                bytes.len()
            ));
        }
        let (challenge, did) = bytes.split_at(CHALLENGE_LEN);
        let did = std::str::from_utf8(did)
            .map_err(|_| "the account DID in the binding request is not text".to_string())?;
        Self::new(challenge.try_into().expect("split at CHALLENGE_LEN"), did)
    }

    /// The message the node signs: [`DOMAIN`], the challenge, the account DID.
    /// The challenge is fixed-length, so the layout is unambiguous.
    pub fn message(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(DOMAIN.len() + CHALLENGE_LEN + self.account_did.len());
        out.extend_from_slice(DOMAIN);
        out.extend_from_slice(&self.challenge);
        out.extend_from_slice(self.account_did.as_bytes());
        out
    }
}

/// `did:key:z` and base58 characters only, and not too long: the DID is
/// printed to the operator's terminal, so nothing else gets through.
fn check_account_did(did: &str) -> Result<(), String> {
    let Some(rest) = did.strip_prefix(ACCOUNT_DID_PREFIX) else {
        return Err("the account in the binding request is not a did:key: DID".to_string());
    };
    if did.len() > MAX_ACCOUNT_DID_LEN {
        return Err(format!(
            "the account DID in the binding request is too long ({} bytes)",
            did.len()
        ));
    }
    if rest.is_empty() || !rest.chars().all(|c| BASE58_ALPHABET.contains(c)) {
        return Err("the account DID in the binding request is malformed".to_string());
    }
    Ok(())
}

/// The Ed25519 key an identity-multihash PeerId carries, decoded rather than
/// searched for.
fn ed25519_key_of(peer_id: &PeerId) -> Option<ed25519_dalek::VerifyingKey> {
    let mh: &Multihash<64> = peer_id.as_ref();
    if mh.code() != IDENTITY_MULTIHASH {
        return None;
    }
    let key = PublicKey::try_decode_protobuf(mh.digest())
        .ok()?
        .try_into_ed25519()
        .ok()?;
    ed25519_dalek::VerifyingKey::from_bytes(&key.to_bytes()).ok()
}

/// Check that `signature` is the key in `node_did` signing `request`.
///
/// `verify_strict`: also refuses small-order keys and non-canonical
/// signatures, which plain `verify` lets through.
pub fn verify(node_did: &str, request: &BindingRequest, signature: &[u8]) -> Result<(), String> {
    if !node_did.starts_with("did:peer:") {
        return Err("node_did must be a did:peer: identifier".to_string());
    }
    let peer_id = crate::did::did_to_peer_id(node_did)
        .ok_or_else(|| format!("node_did is not a valid PeerId: {node_did}"))?;
    let verifying_key = ed25519_key_of(&peer_id)
        .ok_or_else(|| "node_did does not encode an Ed25519 key".to_string())?;
    let signature = ed25519_dalek::Signature::from_slice(signature)
        .map_err(|_| "signature is malformed".to_string())?;
    verifying_key
        .verify_strict(&request.message(), &signature)
        .map_err(|_| {
            "signature does not verify — the requester does not control this node".to_string()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::did::peer_id_to_did;
    use libp2p::identity::Keypair;

    const ACCOUNT: &str = "did:key:zDnaerDaTF5BXEavCrfRZEk316dpbLsfPDZ3WJ5hRTPFU2169";
    const OTHER_ACCOUNT: &str = "did:key:zDnaeTiq1PdzvZXUaMdezchcMJQpBdH2VN4pgrrEhMCCbmwSb";

    fn did_of(keypair: &Keypair) -> String {
        peer_id_to_did(&keypair.public().to_peer_id())
    }

    fn sign(keypair: &Keypair, message: &[u8]) -> Vec<u8> {
        keypair.clone().try_into_ed25519().unwrap().sign(message)
    }

    fn challenge() -> [u8; CHALLENGE_LEN] {
        core::array::from_fn(|i| i as u8)
    }

    fn request(account: &str) -> BindingRequest {
        BindingRequest::new(challenge(), account).unwrap()
    }

    /// A did:peer whose identity-multihash PeerId carries `key` as an Ed25519
    /// public key, whatever point it is.
    fn did_with_raw_key(key: [u8; 32]) -> String {
        let mut protobuf = vec![0x08, 0x01, 0x12, 0x20];
        protobuf.extend_from_slice(&key);
        let mut bytes = vec![0x00, protobuf.len() as u8];
        bytes.extend_from_slice(&protobuf);
        peer_id_to_did(&PeerId::from_bytes(&bytes).expect("identity multihash PeerId"))
    }

    // --- BindingRequest::from_bytes: what `sign-binding` will sign -----------

    struct ParseCase {
        description: &'static str,
        bytes: Vec<u8>,
        /// Ok(account DID) — parsed; Err(fragment) — refused, reason containing it.
        expected: Result<&'static str, &'static str>,
    }

    fn with_challenge(tail: &[u8]) -> Vec<u8> {
        let mut out = challenge().to_vec();
        out.extend_from_slice(tail);
        out
    }

    #[test]
    fn from_bytes_table() {
        let mut noise = b"noise-libp2p-static-key:".to_vec();
        noise.extend_from_slice(&[0x5a; 32]);
        let long = format!("{ACCOUNT_DID_PREFIX}{}", "1".repeat(MAX_ACCOUNT_DID_LEN));
        let at_limit = format!(
            "{ACCOUNT_DID_PREFIX}{}",
            "1".repeat(MAX_ACCOUNT_DID_LEN - ACCOUNT_DID_PREFIX.len())
        );
        let at_limit: &'static str = Box::leak(at_limit.into_boxed_str());

        let cases = vec![
            ParseCase {
                description: "a request the server issues",
                bytes: request(ACCOUNT).to_bytes(),
                expected: Ok(ACCOUNT),
            },
            ParseCase {
                description: "account DID at the length limit",
                bytes: with_challenge(at_limit.as_bytes()),
                expected: Ok(at_limit),
            },
            ParseCase {
                description: "a bare 32-byte challenge, no account",
                bytes: challenge().to_vec(),
                expected: Err("got 32 bytes"),
            },
            ParseCase {
                description: "empty",
                bytes: vec![],
                expected: Err("got 0 bytes"),
            },
            ParseCase {
                description: "a libp2p-noise identity message (the reported attack)",
                bytes: noise,
                expected: Err("not a did:key"),
            },
            ParseCase {
                description: "account is a did:peer, not a passkey DID",
                bytes: with_challenge(b"did:peer:12D3KooWabc"),
                expected: Err("not a did:key"),
            },
            ParseCase {
                description: "account DID with a terminal escape",
                bytes: with_challenge(b"did:key:z\x1b[2J"),
                expected: Err("malformed"),
            },
            ParseCase {
                description: "account DID with a newline",
                bytes: with_challenge(format!("{ACCOUNT}\nok").as_bytes()),
                expected: Err("malformed"),
            },
            ParseCase {
                description: "account DID with a non-base58 character (0)",
                bytes: with_challenge(b"did:key:z0abc"),
                expected: Err("malformed"),
            },
            ParseCase {
                description: "account DID that is only the prefix",
                bytes: with_challenge(ACCOUNT_DID_PREFIX.as_bytes()),
                expected: Err("malformed"),
            },
            ParseCase {
                description: "account DID one past the length limit",
                bytes: with_challenge(long.as_bytes()),
                expected: Err("too long"),
            },
            ParseCase {
                description: "account DID that is not UTF-8",
                bytes: with_challenge(&[0xff, 0xfe]),
                expected: Err("not text"),
            },
        ];
        for case in cases {
            let got = BindingRequest::from_bytes(&case.bytes);
            let label = case.description;
            match case.expected {
                Ok(account) => {
                    let req = got.unwrap_or_else(|e| panic!("{label}: refused: {e}"));
                    assert_eq!(req.account_did, account, "{label}");
                    assert_eq!(req.challenge, challenge(), "{label}");
                }
                Err(fragment) => {
                    let err = got.err().unwrap_or_else(|| panic!("{label}: was parsed"));
                    assert!(
                        err.contains(fragment),
                        "{label}: {err:?} lacks {fragment:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn message_is_domain_challenge_account() {
        let req = request(ACCOUNT);
        let mut expected = DOMAIN.to_vec();
        expected.extend_from_slice(&challenge());
        expected.extend_from_slice(ACCOUNT.as_bytes());
        assert_eq!(req.message(), expected);
        assert_eq!(BindingRequest::from_bytes(&req.to_bytes()).unwrap(), req);
    }

    // --- verify: what the summit server accepts ------------------------------

    struct VerifyCase {
        description: &'static str,
        node_did: String,
        request: BindingRequest,
        signature: Vec<u8>,
        /// Ok(()) — accepted; Err(fragment) — refused, reason containing it.
        expected: Result<(), &'static str>,
    }

    #[test]
    fn verify_table() {
        let node = Keypair::generate_ed25519();
        let node_did = did_of(&node);
        let req = request(ACCOUNT);
        let node2 = Keypair::generate_ed25519();

        // The identity point: a small-order key. With R = identity and s = 0
        // the signature satisfies plain `verify` for any message.
        let mut identity_point = [0u8; 32];
        identity_point[0] = 1;
        let mut trivial_sig = identity_point.to_vec();
        trivial_sig.extend_from_slice(&[0u8; 32]);

        // A valid PeerId with no key in it (SHA-256 multihash).
        let mut hashed = vec![0x12u8, 0x20];
        hashed.extend_from_slice(&[0x33u8; 32]);
        let hashed_did = peer_id_to_did(&PeerId::from_bytes(&hashed).unwrap());

        let cases = vec![
            // Positive.
            VerifyCase {
                description: "the node's key over the binding message",
                node_did: node_did.clone(),
                request: req.clone(),
                signature: sign(&node, &req.message()),
                expected: Ok(()),
            },
            VerifyCase {
                description: "a second node over the same request",
                node_did: did_of(&node2),
                request: req.clone(),
                signature: sign(&node2, &req.message()),
                expected: Ok(()),
            },
            // Negative: the domain separation and the account binding.
            VerifyCase {
                description: "the node's key over the bare challenge (no prefix)",
                node_did: node_did.clone(),
                request: req.clone(),
                signature: sign(&node, &challenge()),
                expected: Err("does not verify"),
            },
            VerifyCase {
                description: "the node's key over the request bytes (no prefix)",
                node_did: node_did.clone(),
                request: req.clone(),
                signature: sign(&node, &req.to_bytes()),
                expected: Err("does not verify"),
            },
            VerifyCase {
                description: "signed for another account, presented for this one",
                node_did: node_did.clone(),
                request: req.clone(),
                signature: sign(&node, &request(OTHER_ACCOUNT).message()),
                expected: Err("does not verify"),
            },
            VerifyCase {
                description: "signed under another challenge",
                node_did: node_did.clone(),
                request: req.clone(),
                signature: sign(
                    &node,
                    &BindingRequest::new([9; CHALLENGE_LEN], ACCOUNT)
                        .unwrap()
                        .message(),
                ),
                expected: Err("does not verify"),
            },
            VerifyCase {
                description: "a different key's signature",
                node_did: node_did.clone(),
                request: req.clone(),
                signature: sign(&Keypair::generate_ed25519(), &req.message()),
                expected: Err("does not verify"),
            },
            // verify_strict.
            VerifyCase {
                description: "small-order node key with a trivial signature",
                node_did: did_with_raw_key(identity_point),
                request: req.clone(),
                signature: trivial_sig,
                expected: Err("does not verify"),
            },
            VerifyCase {
                description: "all-zero signature",
                node_did: node_did.clone(),
                request: req.clone(),
                signature: vec![0u8; 64],
                expected: Err("does not verify"),
            },
            // Malformed inputs.
            VerifyCase {
                description: "63-byte signature",
                node_did: node_did.clone(),
                request: req.clone(),
                signature: vec![0u8; 63],
                expected: Err("malformed"),
            },
            VerifyCase {
                description: "65-byte signature",
                node_did: node_did.clone(),
                request: req.clone(),
                signature: vec![0u8; 65],
                expected: Err("malformed"),
            },
            VerifyCase {
                description: "not a did:peer identifier",
                node_did: ACCOUNT.to_string(),
                request: req.clone(),
                signature: vec![0u8; 64],
                expected: Err("did:peer"),
            },
            VerifyCase {
                description: "did:peer with invalid base58",
                node_did: "did:peer:0OIl".to_string(),
                request: req.clone(),
                signature: vec![0u8; 64],
                expected: Err("valid PeerId"),
            },
            VerifyCase {
                description: "PeerId that encodes no Ed25519 key",
                node_did: hashed_did,
                request: req.clone(),
                signature: vec![0u8; 64],
                expected: Err("Ed25519"),
            },
        ];
        for case in cases {
            let got = verify(&case.node_did, &case.request, &case.signature);
            let label = case.description;
            match case.expected {
                Ok(()) => assert!(got.is_ok(), "{label}: was refused: {got:?}"),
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
}
