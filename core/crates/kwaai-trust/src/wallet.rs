//! The node's credential operations, without their output: import, list and
//! verify a credential, and sign a summit binding request.
//!
//! The `kwaainet identity` command calls these and words the result. Signing
//! takes the node's key as an argument: the command loads it (through
//! `kwaai-p2p`), so this crate never opens the key file.

use std::path::Path;

use anyhow::{Context, Result};
use libp2p::identity::Keypair;

use crate::node_binding::BindingRequest;
use crate::{verify, CredentialStore, VerifiableCredential, VerificationResult};

/// A credential read from a file, and what checking it found.
#[derive(Debug)]
pub struct Checked {
    pub credential: VerifiableCredential,
    pub verification: VerificationResult,
}

/// Copy the credential at `path` into `store`, then verify it. A credential
/// that fails verification is still stored, as before; the result says so.
pub fn import_credential(store: &CredentialStore, path: &Path) -> Result<Checked> {
    let credential = store.import_file(path)?;
    let verification = verify(&credential);
    Ok(Checked {
        credential,
        verification,
    })
}

/// The stored credentials, split by whether `subject_did` is their subject.
#[derive(Debug, Default)]
pub struct CredentialList {
    /// Issued to `subject_did`: this node's own.
    pub mine: Vec<VerifiableCredential>,
    /// Issued to anyone else.
    pub others: Vec<VerifiableCredential>,
}

/// Every credential in `store`, split into this node's and the rest.
pub fn list_credentials(store: &CredentialStore, subject_did: &str) -> CredentialList {
    let (mine, others) = store
        .load_all()
        .into_iter()
        .partition(|vc| vc.subject_did() == subject_did);
    CredentialList { mine, others }
}

/// Read and verify the credential at `path`, storing nothing.
pub fn verify_credential_file(path: &Path) -> Result<Checked> {
    let json = std::fs::read_to_string(path)
        .with_context(|| format!("reading VC file: {}", path.display()))?;
    let credential: VerifiableCredential =
        serde_json::from_str(&json).context("parsing credential JSON")?;
    let verification = verify(&credential);
    Ok(Checked {
        credential,
        verification,
    })
}

/// Why a binding request was not signed.
#[derive(Debug, thiserror::Error)]
pub enum SignBindingError {
    /// Not URL-safe base64: not what the summit page displays.
    #[error("The binding request must be the exact string the summit web UI displays")]
    NotBase64,
    /// Base64, but not a binding request: never sign bytes we were handed.
    #[error("Not a summit binding request: {0}")]
    NotARequest(String),
    /// The node key cannot sign Ed25519.
    #[error("Node identity key is not Ed25519")]
    NotEd25519,
}

/// Parse a summit binding request (URL-safe base64, as the summit page shows
/// it) and sign its message with the node's `keypair`.
///
/// The key is the node's libp2p identity, so this never signs bytes it was
/// handed: the request must parse as a challenge and an account DID, and the
/// signature covers [`crate::node_binding::DOMAIN`] and both of them.
pub fn sign_binding(
    keypair: &Keypair,
    request_b64: &str,
) -> Result<(BindingRequest, Vec<u8>), SignBindingError> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

    let bytes = URL_SAFE_NO_PAD
        .decode(request_b64.trim())
        .map_err(|_| SignBindingError::NotBase64)?;
    let request = BindingRequest::from_bytes(&bytes).map_err(SignBindingError::NotARequest)?;
    let signature = keypair
        .clone()
        .try_into_ed25519()
        .map_err(|_| SignBindingError::NotEd25519)?
        .sign(&request.message());
    Ok((request, signature))
}

#[cfg(test)]
mod sign_binding_tests {
    use super::*;
    use crate::node_binding::{self, BindingRequest};
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

    const ACCOUNT: &str = "did:key:zDnaerDaTF5BXEavCrfRZEk316dpbLsfPDZ3WJ5hRTPFU2169";

    #[derive(Debug)]
    enum Refusal {
        NotBase64,
        NotARequest,
    }

    struct Case {
        description: &'static str,
        request_b64: String,
        /// Ok(()) — signed, and the server accepts it; Err — refused, and why.
        expected: Result<(), Refusal>,
    }

    #[test]
    fn binding_signature_table() {
        let node = Keypair::generate_ed25519();
        let node_did = crate::peer_id_to_did(&node.public().to_peer_id());
        let request = BindingRequest::new([7; node_binding::CHALLENGE_LEN], ACCOUNT).unwrap();
        let good = URL_SAFE_NO_PAD.encode(request.to_bytes());
        let mut noise = b"noise-libp2p-static-key:".to_vec();
        noise.extend_from_slice(&[0x5a; 32]);

        let cases = vec![
            Case {
                description: "a request the server issues",
                request_b64: good.clone(),
                expected: Ok(()),
            },
            Case {
                description: "the same, with the whitespace a paste brings",
                request_b64: format!("  {good}\n"),
                expected: Ok(()),
            },
            Case {
                description: "a libp2p-noise identity message (the reported attack)",
                request_b64: URL_SAFE_NO_PAD.encode(&noise),
                expected: Err(Refusal::NotARequest),
            },
            Case {
                description: "a bare 32-byte challenge",
                request_b64: URL_SAFE_NO_PAD.encode([7u8; 32]),
                expected: Err(Refusal::NotARequest),
            },
            Case {
                description: "not base64",
                request_b64: "not base64!".to_string(),
                expected: Err(Refusal::NotBase64),
            },
            Case {
                description: "empty",
                request_b64: String::new(),
                expected: Err(Refusal::NotARequest),
            },
        ];
        for case in cases {
            let label = case.description;
            let got = sign_binding(&node, &case.request_b64);
            match case.expected {
                Ok(()) => {
                    let (parsed, signature) =
                        got.unwrap_or_else(|e| panic!("{label}: refused: {e}"));
                    assert_eq!(parsed, request, "{label}");
                    node_binding::verify(&node_did, &request, &signature)
                        .unwrap_or_else(|e| panic!("{label}: the server would refuse it: {e}"));
                }
                Err(want) => {
                    let err = got.err().unwrap_or_else(|| panic!("{label}: was signed"));
                    let matches = matches!(
                        (&want, &err),
                        (Refusal::NotBase64, SignBindingError::NotBase64)
                            | (Refusal::NotARequest, SignBindingError::NotARequest(_))
                    );
                    assert!(matches, "{label}: got {err:?}, want {want:?}");
                }
            }
        }
    }
}
