//! Credential store at `~/.kwaainet/credentials/`
//!
//! Credentials are stored as individual JSON files — one per VC.
//! File names encode the credential type and issuance date so they sort
//! chronologically and are human-readable.
//!
//! The store is intentionally simple: no database, no index, just files.
//! VCs are small (< 2 KB each) and nodes rarely hold more than a dozen.

use crate::credential::VerifiableCredential;
use crate::verify::verify_trusted;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use tracing::{debug, warn};

/// Persistent store for Verifiable Credentials
pub struct CredentialStore {
    dir: PathBuf,
}

impl CredentialStore {
    /// Create a store rooted at `dir` (directory is created if absent)
    pub fn new(dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating credentials directory: {}", dir.display()))?;
        Ok(Self { dir })
    }

    /// Default store location: `~/.kwaainet/credentials/`
    pub fn default_dir() -> PathBuf {
        kwaainet_home().join("credentials")
    }

    /// Open the store at the default location
    pub fn open_default() -> Result<Self> {
        Self::new(Self::default_dir())
    }

    /// Save a VC to the store (overwrites if the same filename already exists)
    pub fn save(&self, vc: &VerifiableCredential) -> Result<()> {
        let filename = vc_filename(vc);
        let path = self.dir.join(&filename);
        let json = serde_json::to_string_pretty(vc)?;
        std::fs::write(&path, json)
            .with_context(|| format!("writing credential: {}", path.display()))?;
        debug!("Saved credential: {}", filename);
        Ok(())
    }

    /// Import a VC from a JSON file path, validate structure, and store it
    pub fn import_file(&self, path: &Path) -> Result<VerifiableCredential> {
        let json = std::fs::read_to_string(path)
            .with_context(|| format!("reading credential file: {}", path.display()))?;
        let vc: VerifiableCredential =
            serde_json::from_str(&json).context("parsing credential JSON")?;
        self.save(&vc)?;
        Ok(vc)
    }

    /// Load all VCs in the store (malformed files are skipped with a warning)
    pub fn load_all(&self) -> Vec<VerifiableCredential> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut vcs = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            match std::fs::read_to_string(&path) {
                Ok(json) => match serde_json::from_str::<VerifiableCredential>(&json) {
                    Ok(vc) => vcs.push(vc),
                    Err(e) => warn!("Skipping malformed credential {}: {}", path.display(), e),
                },
                Err(e) => warn!("Could not read {}: {}", path.display(), e),
            }
        }
        vcs
    }

    /// Load all VCs whose `credentialSubject.id` matches `subject_did`
    pub fn load_for_subject(&self, subject_did: &str) -> Vec<VerifiableCredential> {
        self.load_all()
            .into_iter()
            .filter(|vc| vc.subject_did() == subject_did)
            .collect()
    }

    /// Load non-expired VCs for a subject DID
    pub fn load_valid_for_subject(&self, subject_did: &str) -> Vec<VerifiableCredential> {
        self.load_for_subject(subject_did)
            .into_iter()
            .filter(|vc| !vc.is_expired())
            .collect()
    }

    /// Load credentials that may affect this node's trust score or be
    /// advertised to peers. Recheck on every read: files imported before
    /// issuer pinning, or with an untrusted-issuer override, can still be in
    /// the store, and the pin list may have changed since import.
    pub fn load_trusted_for_subject(
        &self,
        subject_did: &str,
        trusted_issuers: &[String],
    ) -> Vec<VerifiableCredential> {
        self.load_valid_for_subject(subject_did)
            .into_iter()
            .filter(|vc| verify_trusted(vc, trusted_issuers).is_fully_trusted())
            .collect()
    }

    /// Path to the credentials directory
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

/// Derive a deterministic filename for a VC.
///
/// Format: `<type>-<YYYYMMDD-HHMMSS>-<issuer-prefix>.json`
///
/// This gives files that sort by type+issuance and are identifiable at a glance.
fn vc_filename(vc: &VerifiableCredential) -> String {
    let vc_type = vc
        .kwaai_type()
        .map(|t| t.as_str().to_lowercase())
        .unwrap_or_else(|| "credential".to_string());

    let issued = vc.issuance_date.format("%Y%m%d-%H%M%S");

    // Short issuer prefix for disambiguation
    let issuer_prefix = vc
        .issuer_did()
        .strip_prefix("did:peer:")
        .map(|b| b.chars().take(8).collect::<String>())
        .unwrap_or_else(|| "unknown".to_string());

    format!("{}-{}-{}.json", vc_type, issued, issuer_prefix)
}

/// `~/.kwaainet/`
fn kwaainet_home() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".kwaainet")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential::{summit_attendee_vc, CredentialProof};
    use crate::did::ed25519_key_to_did_key;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use ed25519_dalek::{Signer as _, SigningKey};

    fn signed_vc(key: &SigningKey, subject: &str, seconds_offset: i64) -> VerifiableCredential {
        let did = ed25519_key_to_did_key(&key.verifying_key().to_bytes());
        let mut vc = summit_attendee_vc(&did, subject, "Summit", "2026-03-15");
        vc.issuance_date += chrono::Duration::seconds(seconds_offset);
        let signature = key.sign(&vc.to_signing_bytes().unwrap());
        vc.proof = Some(CredentialProof {
            proof_type: "Ed25519Signature2020".to_string(),
            created: chrono::Utc::now(),
            verification_method: format!("{did}#key-1"),
            proof_purpose: "assertionMethod".to_string(),
            proof_value: URL_SAFE_NO_PAD.encode(signature.to_bytes()),
        });
        vc
    }

    #[test]
    fn stored_untrusted_and_invalid_vcs_never_become_trust_attestations() {
        let dir = tempfile::tempdir().unwrap();
        let store = CredentialStore::new(dir.path().to_path_buf()).unwrap();
        let subject = "did:peer:node";
        let trusted_key = SigningKey::from_bytes(&[1; 32]);
        let other_key = SigningKey::from_bytes(&[2; 32]);
        let trusted_did = ed25519_key_to_did_key(&trusted_key.verifying_key().to_bytes());

        let trusted = signed_vc(&trusted_key, subject, 0);
        store.save(&trusted).unwrap();

        // This may be in the store from an old import or from the explicit
        // --allow-untrusted-issuer path. It must not be scored or announced.
        let untrusted = signed_vc(&other_key, subject, -60);
        assert_eq!(
            crate::verify::verify(&untrusted).signature_valid,
            Some(true)
        );
        store.save(&untrusted).unwrap();

        let mut unsigned = summit_attendee_vc(&trusted_did, subject, "Summit", "2026-03-15");
        unsigned.issuance_date -= chrono::Duration::seconds(120);
        store.save(&unsigned).unwrap();

        let pins = vec![trusted_did];
        let selected = store.load_trusted_for_subject(subject, &pins);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].issuer, trusted.issuer);
        assert!(store.load_trusted_for_subject(subject, &[]).is_empty());
        assert!(store
            .load_trusted_for_subject("did:peer:another-node", &pins)
            .is_empty());
    }
}
