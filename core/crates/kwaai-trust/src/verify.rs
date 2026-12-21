//! Verifiable Credential signature verification
//!
//! Verifies `Ed25519Signature2020` proofs on KwaaiNet VCs. The proof
//! covers the canonical JSON of the VC with the `proof` field absent.
//!
//! ## Verification algorithm
//! 1. Remove `proof` from the VC and serialise to JSON bytes.
//! 2. Decode the `proofValue` (base64url → 64 bytes).
//! 3. Extract the issuer's Ed25519 public key from the `verificationMethod` DID.
//! 4. Verify the Ed25519 signature.
//!
//! ## Signing (for issuers — summit server, GliaNet Foundation, etc.)
//! See `sign_credential_bytes`. Node-to-node signing (peer endorsements)
//! will be wired up in Phase 4.

use crate::credential::VerifiableCredential;
use crate::did::ed25519_key_of_did;
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};

// ---------------------------------------------------------------------------
// Verification
// ---------------------------------------------------------------------------

/// Outcome of credential verification
#[derive(Debug)]
pub struct VerificationResult {
    /// `true` if all required fields are present and the credential is not expired
    pub structure_valid: bool,
    /// `Some(true)` if the signature verified, `Some(false)` if it failed,
    /// `None` if no proof was present or the proof type is unsupported
    pub signature_valid: Option<bool>,
    /// Whether the signing key (the proof's `verificationMethod` DID) is in
    /// the trusted-issuer list the caller pinned (finding F-016). A valid
    /// signature alone proves only that the VC's *self-named* key signed it.
    pub issuer_trusted: bool,
    /// Human-readable status message
    pub message: String,
}

impl VerificationResult {
    /// Returns `true` only if both structure and signature are valid
    pub fn is_valid(&self) -> bool {
        self.structure_valid && self.signature_valid == Some(true)
    }

    /// Returns `true` only for a structurally valid, correctly signed VC
    /// from a pinned issuer (finding F-016).
    pub fn is_fully_trusted(&self) -> bool {
        self.is_valid() && self.issuer_trusted
    }
}

/// Verify a Verifiable Credential
///
/// Checks structure (required fields, expiry) and, if a proof is present,
/// the Ed25519 signature using the key encoded in the issuer's `did:peer:` DID.
pub fn verify(vc: &VerifiableCredential) -> VerificationResult {
    // --- Structure checks ---

    if vc.credential_type.is_empty() {
        return invalid_structure("Missing credential type");
    }
    if vc.issuer.is_empty() {
        return invalid_structure("Missing issuer DID");
    }
    if vc.subject.id.is_empty() {
        return invalid_structure("Missing subject DID");
    }
    if vc.is_expired() {
        return invalid_structure("Credential has expired");
    }

    // --- Proof check ---

    let Some(proof) = &vc.proof else {
        return VerificationResult {
            structure_valid: true,
            signature_valid: None,
            issuer_trusted: false,
            message: "Credential has no proof (unverified)".to_string(),
        };
    };

    if proof.proof_type != "Ed25519Signature2020" {
        return VerificationResult {
            structure_valid: true,
            signature_valid: None,
            issuer_trusted: false,
            message: format!("Unsupported proof type: {}", proof.proof_type),
        };
    }

    match verify_ed25519_proof(vc) {
        Ok(true) => VerificationResult {
            structure_valid: true,
            signature_valid: Some(true),
            issuer_trusted: false,
            message: "Signature verified ✓".to_string(),
        },
        Ok(false) => VerificationResult {
            structure_valid: true,
            signature_valid: Some(false),
            issuer_trusted: false,
            message: "Signature verification failed".to_string(),
        },
        Err(e) => VerificationResult {
            structure_valid: true,
            signature_valid: Some(false),
            issuer_trusted: false,
            message: format!("Verification error: {}", e),
        },
    }
}

/// Verify a VC against a pinned list of trusted issuer DIDs (finding
/// F-016).
///
/// A valid Ed25519 signature on a VC proves only that the key the VC *names
/// for itself* in `verificationMethod` signed it — anyone with a throwaway
/// keypair can mint one. Trust comes from the pin list: the signing key
/// must be the same key one of the pinned DIDs resolves to. Matching is by
/// underlying key, so a pin may be spelled in either DID form (`did:key:z…`
/// or `did:peer:…`) and entries may carry their `#key-1` fragment.
///
/// The `issuer` field must also resolve to the same key as the signing
/// key — a VC whose issuer and signer disagree is malformed, not trusted.
pub fn verify_trusted(vc: &VerifiableCredential, trusted_issuers: &[String]) -> VerificationResult {
    let mut result = verify(vc);
    if !result.is_valid() {
        return result;
    }

    let vm_did = vc
        .proof
        .as_ref()
        .and_then(|p| p.verification_method.split('#').next().map(str::to_string));
    let Some(signing_key) = vm_did.as_deref().and_then(ed25519_key_of_did) else {
        return result;
    };

    let pinned = trusted_issuers.iter().any(|entry| {
        ed25519_key_of_did(entry.split('#').next().unwrap_or(entry)) == Some(signing_key)
    });

    let issuer_agrees = vc.issuer_did() == vm_did.as_deref().unwrap_or_default()
        || ed25519_key_of_did(vc.issuer_did()) == Some(signing_key);

    if !pinned {
        result.message = format!(
            "{} — issuer is not in the trusted issuer list",
            result.message
        );
    } else if !issuer_agrees {
        result.message = format!(
            "{} — issuer field disagrees with the signing key",
            result.message
        );
    } else {
        result.issuer_trusted = true;
    }
    result
}

fn invalid_structure(msg: &str) -> VerificationResult {
    VerificationResult {
        structure_valid: false,
        signature_valid: None,
        issuer_trusted: false,
        message: msg.to_string(),
    }
}

fn verify_ed25519_proof(vc: &VerifiableCredential) -> Result<bool> {
    let proof = vc.proof.as_ref().context("no proof")?;

    // Decode base64url signature → 64 bytes
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(&proof.proof_value)
        .context("decoding proofValue base64url")?;
    if sig_bytes.len() != 64 {
        bail!(
            "Expected 64-byte Ed25519 signature, got {}",
            sig_bytes.len()
        );
    }
    let sig_array: [u8; 64] = sig_bytes.try_into().unwrap();
    let signature = Signature::from_bytes(&sig_array);

    // Extract verifying key from the verificationMethod DID. Both forms
    // resolve (finding F-016 interop fix): "did:peer:<base58>#key-1"
    // (node-issued, a PeerId embedding the key) and "did:key:z<base58>#key-1"
    // (issuer-issued, the summit server's shape). Before this, only
    // did:peer resolved, so genuine summit VCs failed verification while
    // self-minted did:peer ones passed.
    let vm = &proof.verification_method;
    let did = vm.split('#').next().context("invalid verificationMethod")?;
    let key_bytes: [u8; 32] = ed25519_key_of_did(did)
        .with_context(|| format!("could not extract an Ed25519 key from DID: {did}"))?;

    let verifying_key =
        VerifyingKey::from_bytes(&key_bytes).context("invalid Ed25519 public key")?;

    // Verify over the canonical VC bytes (without proof field)
    let payload = vc.to_signing_bytes()?;

    Ok(verifying_key.verify(&payload, &signature).is_ok())
}

// ---------------------------------------------------------------------------
// Signing (for issuers — not used by nodes in Phase 1)
// ---------------------------------------------------------------------------

/// Sign a VC using raw Ed25519 secret key bytes (32 bytes)
///
/// Attaches an `Ed25519Signature2020` proof to the VC in place.
/// Used by VC issuers (summit server, GliaNet Foundation, bootstrap servers).
/// Node-to-node signing for peer endorsements is wired up in Phase 4.
pub fn sign_credential_bytes(
    vc: &mut VerifiableCredential,
    secret_key_bytes: &[u8; 32],
    issuer_peer_id: &libp2p::PeerId,
) -> Result<()> {
    use ed25519_dalek::{Signer, SigningKey};

    let signing_key = SigningKey::from_bytes(secret_key_bytes);
    let payload = vc.to_signing_bytes()?;
    let signature = signing_key.sign(&payload);
    let proof_value = URL_SAFE_NO_PAD.encode(signature.to_bytes());

    vc.proof = Some(crate::credential::CredentialProof {
        proof_type: "Ed25519Signature2020".to_string(),
        created: chrono::Utc::now(),
        verification_method: crate::did::verification_method(issuer_peer_id),
        proof_purpose: "assertionMethod".to_string(),
        proof_value,
    });

    Ok(())
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod trusted_tests {
    use super::*;
    use crate::credential::{summit_attendee_vc, CredentialProof};
    use crate::did::{ed25519_key_to_did_key, peer_id_to_did};
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use ed25519_dalek::{Signer, SigningKey};

    /// How a test VC is built.
    enum Setup {
        /// Signed with a `did:key` verification method — the summit shape.
        DidKey,
        /// Signed with a `did:peer` verification method — the node shape.
        DidPeer,
        /// `verificationMethod` names the pinned issuer's DID, but a
        /// *different* key signed (forgery attempt).
        WrongKeyClaimingPinnedDid,
        /// No proof at all.
        Unsigned,
        /// Signed and valid, but the expiration date is in the past.
        Expired,
        /// The `issuer` field deliberately disagrees with the signing key's
        /// DID while the signing key itself is pinned.
        IssuerDisagreesWithVm,
    }

    /// What the pin list holds.
    enum PinList {
        /// The signing key's DID.
        Pinned,
        /// Nothing (default-deny).
        Empty,
        /// The signing key's DID including its `#key-1` fragment.
        PinnedWithFragment,
        /// A different issuer's DID entirely.
        PinnedOtherDid,
    }

    struct TrustCase {
        description: &'static str,
        setup: Setup,
        pin: PinList,
        expected_signature: Option<bool>,
        expected_trusted: bool,
    }

    fn trust_cases() -> Vec<TrustCase> {
        vec![
            // Positive: both DID forms of a pinned issuer verify and are
            // trusted. Row 1 is the summit shape — red today because a
            // did:key verification method cannot be resolved at all.
            TrustCase {
                description: "did:key issuer (the summit shape), pinned",
                setup: Setup::DidKey,
                pin: PinList::Pinned,
                expected_signature: Some(true),
                expected_trusted: true,
            },
            TrustCase {
                description: "did:peer issuer (the node shape), pinned",
                setup: Setup::DidPeer,
                pin: PinList::Pinned,
                expected_signature: Some(true),
                expected_trusted: true,
            },
            // Negative: a correctly signed VC from an unpinned key is NOT
            // trusted — the F-016 core. Red today: anything signed is
            // de-facto trusted.
            TrustCase {
                description: "correctly signed, issuer not pinned (did:key)",
                setup: Setup::DidKey,
                pin: PinList::Empty,
                expected_signature: Some(true),
                expected_trusted: false,
            },
            TrustCase {
                description: "correctly signed, issuer not pinned (did:peer)",
                setup: Setup::DidPeer,
                pin: PinList::Empty,
                expected_signature: Some(true),
                expected_trusted: false,
            },
            TrustCase {
                description: "pin list names a different issuer entirely",
                setup: Setup::DidPeer,
                pin: PinList::PinnedOtherDid,
                expected_signature: Some(true),
                expected_trusted: false,
            },
            // Negative: claiming a pinned DID does not help without the key.
            TrustCase {
                description: "pinned DID claimed, different key signed",
                setup: Setup::WrongKeyClaimingPinnedDid,
                pin: PinList::Pinned,
                expected_signature: Some(false),
                expected_trusted: false,
            },
            TrustCase {
                description: "no proof, issuer pinned",
                setup: Setup::Unsigned,
                pin: PinList::Pinned,
                expected_signature: None,
                expected_trusted: false,
            },
            TrustCase {
                description: "expired, issuer pinned",
                setup: Setup::Expired,
                pin: PinList::Pinned,
                // Expiry fails the structure check before the signature is
                // ever examined — hence None, not Some(false).
                expected_signature: None,
                expected_trusted: false,
            },
            // Corner: pin entries may carry the #key-1 fragment.
            TrustCase {
                description: "pin list entry includes the #key-1 fragment",
                setup: Setup::DidKey,
                pin: PinList::PinnedWithFragment,
                expected_signature: Some(true),
                expected_trusted: true,
            },
            // Corner: the issuer field must agree with the signing key.
            TrustCase {
                description: "issuer field disagrees with the signing key",
                setup: Setup::IssuerDisagreesWithVm,
                pin: PinList::Pinned,
                expected_signature: Some(true),
                expected_trusted: false,
            },
        ]
    }

    /// Sign `vc` with `key`, naming `vm_did` as the verification method.
    fn sign_as(vm_did: &str, key: &SigningKey, vc: &mut VerifiableCredential) {
        let payload = vc.to_signing_bytes().unwrap();
        let sig = key.sign(&payload);
        vc.proof = Some(CredentialProof {
            proof_type: "Ed25519Signature2020".to_string(),
            created: chrono::Utc::now(),
            verification_method: format!("{}#key-1", vm_did),
            proof_purpose: "assertionMethod".to_string(),
            proof_value: URL_SAFE_NO_PAD.encode(sig.to_bytes()),
        });
    }

    fn build_case(setup: &Setup) -> (SigningKey, VerifiableCredential) {
        let issuer = SigningKey::from_bytes(&core::array::from_fn(|i| (i + 1) as u8));
        let issuer_did = ed25519_key_to_did_key(&issuer.verifying_key().to_bytes());
        let mut vc = summit_attendee_vc(&issuer_did, "did:peer:someone", "Summit", "2026-03-15");
        match setup {
            Setup::DidKey => sign_as(&issuer_did, &issuer, &mut vc),
            Setup::DidPeer => {
                // The vm must name the issuer's own PeerId — build it from
                // the issuer's secret so extract_ed25519_bytes recovers the
                // signing key.
                let mut expanded = issuer.to_keypair_bytes(); // seed || public
                let kp = libp2p::identity::ed25519::Keypair::try_from_bytes(&mut expanded)
                    .expect("issuer secret is a valid ed25519 keypair");
                let peer_id = libp2p::identity::Keypair::from(kp).public().to_peer_id();
                sign_as(&peer_id_to_did(&peer_id), &issuer, &mut vc);
            }
            Setup::WrongKeyClaimingPinnedDid => {
                let other = SigningKey::from_bytes(&[9u8; 32]);
                sign_as(&issuer_did, &other, &mut vc);
            }
            Setup::Unsigned => {}
            Setup::Expired => {
                sign_as(&issuer_did, &issuer, &mut vc);
                vc.expiration_date = Some(chrono::Utc::now() - chrono::Duration::days(1));
            }
            Setup::IssuerDisagreesWithVm => {
                // A different but *resolvable* issuer DID, set BEFORE
                // signing so the signature stays valid — the point is a
                // well-signed VC whose issuer field names someone else.
                let other = SigningKey::from_bytes(&[3u8; 32]);
                vc.issuer = ed25519_key_to_did_key(&other.verifying_key().to_bytes());
                sign_as(&issuer_did, &issuer, &mut vc);
            }
        }
        (issuer, vc)
    }

    #[test]
    fn verify_trusted_table() {
        for case in trust_cases() {
            let (issuer, vc) = build_case(&case.setup);
            let issuer_did = ed25519_key_to_did_key(&issuer.verifying_key().to_bytes());
            let other_did = ed25519_key_to_did_key(&[3u8; 32]);
            let pin = match case.pin {
                PinList::Pinned => vec![issuer_did.clone()],
                PinList::Empty => vec![],
                PinList::PinnedWithFragment => vec![format!("{issuer_did}#key-1")],
                PinList::PinnedOtherDid => vec![other_did],
            };
            let result = verify_trusted(&vc, &pin);
            let label = case.description;
            assert_eq!(
                result.signature_valid, case.expected_signature,
                "{label}: signature {:?}",
                result.message
            );
            assert_eq!(
                result.issuer_trusted, case.expected_trusted,
                "{label}: message {:?}",
                result.message
            );
        }
    }
}
