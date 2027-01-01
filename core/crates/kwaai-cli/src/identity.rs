//! Persistent node identity and `kwaainet identity` CLI commands
//!
//! Each KwaaiNet node has a persistent Ed25519 keypair stored at
//! `~/.kwaainet/identity.key` (raw protobuf-encoded bytes, compatible with
//! go-libp2p-daemon's `-id` flag). The keypair is the source of:
//!
//! - The node's libp2p `PeerId` (stable across restarts)
//! - The node's `did:peer:` DID (Layer 1 identity anchor)
//! - The verification key for VC proofs issued to/by this node
//!
//! ## Why persistence matters
//! Without a persistent keypair, each `kwaainet start` generates a fresh
//! `PeerId`. Any Verifiable Credentials issued to the previous PeerId become
//! orphaned — their subject DID no longer matches the node's current identity.

use anyhow::Result;
use std::path::{Path, PathBuf};

use crate::cli::{IdentityAction, IdentityArgs};
use crate::display::*;
use kwaai_trust::wallet::{self, Checked, CredentialList};
use kwaai_trust::{CredentialStore, TrustScore, VerifiableCredential};

// ---------------------------------------------------------------------------
// NodeIdentity — the persistent cryptographic identity, kept by kwaai-p2p
// ---------------------------------------------------------------------------

pub use kwaai_p2p::identity::NodeIdentity;

/// Path to the identity key file (`~/.kwaainet/identity.key`, or
/// `$KWAAINET_HOME/identity.key`).
pub fn key_file_path() -> PathBuf {
    crate::config::kwaainet_dir().join("identity.key")
}

/// This node's identity at the default path, creating the key if there is none.
pub fn load_or_create() -> Result<NodeIdentity> {
    NodeIdentity::load_or_create(&key_file_path())
}

/// The node's `did:peer:` DID, derived from its PeerId.
pub trait NodeDid {
    fn did(&self) -> String;
}

impl NodeDid for NodeIdentity {
    fn did(&self) -> String {
        kwaai_trust::peer_id_to_did(&self.peer_id)
    }
}

// ---------------------------------------------------------------------------
// sign-binding (F-015)
// ---------------------------------------------------------------------------

/// Sign a summit node-binding request with this node's identity key.
///
/// The summit server recovers the Ed25519 public key from the node DID the
/// operator entered, so the signature printed here is the proof that this
/// machine — not just anyone who knows the DID — controls the node.
///
/// The key is the node's libp2p identity, so this never signs bytes it was
/// handed: the request must parse as a challenge and an account DID, and the
/// signature covers `kwaai_trust::node_binding::DOMAIN` and both of them.
async fn sign_binding(request_b64: &str) -> Result<()> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

    // Never create a key here: run with the wrong KWAAINET_HOME, that would
    // bind a fresh identity instead of the node's.
    let path = key_file_path();
    if !path.exists() {
        anyhow::bail!(
            "No node identity at {} — is KWAAINET_HOME set to the node's directory?",
            path.display()
        );
    }
    let identity = NodeIdentity::load_from(&path)?;
    let (request, signature) = kwaai_trust::wallet::sign_binding(&identity.keypair, request_b64)?;

    print_box_header("Node Binding Signature");
    println!("  Node DID:   {}", identity.did());
    println!("  Account:    {}", request.account_did);
    println!();
    print_warning(
        "This binds the node to the account above. Paste the signature only if \
         it matches YOUR IDENTITY on the summit page you are signed in to.",
    );
    println!();
    print_info("Paste this signature into the summit web UI:");
    println!();
    println!("  {}", URL_SAFE_NO_PAD.encode(signature));
    println!();
    print_separator();

    Ok(())
}

// ---------------------------------------------------------------------------
// CLI command handler
// ---------------------------------------------------------------------------

pub async fn run_identity_command(args: IdentityArgs) -> Result<()> {
    match args.action {
        IdentityAction::Show => show_identity(args.json).await,
        IdentityAction::ImportVc { path } => import_vc(&path).await,
        IdentityAction::ListVcs => list_vcs().await,
        IdentityAction::VerifyVc { path } => verify_vc_cmd(&path).await,
        IdentityAction::SignBinding { request_b64 } => sign_binding(&request_b64).await,
    }
}

// ---------------------------------------------------------------------------
// show
// ---------------------------------------------------------------------------

async fn show_identity(json: bool) -> Result<()> {
    let identity = load_or_create()?;
    let store = CredentialStore::open_default()?;
    let vcs = store.load_valid_for_subject(&identity.did());
    let score = TrustScore::from_credentials(&vcs);

    if json {
        #[derive(serde::Serialize)]
        struct IdentityJson<'a> {
            did: &'a str,
            peer_id: String,
            trust_tier: String,
            score: f64,
            credential_count: usize,
        }
        let did = identity.did();
        let out = IdentityJson {
            did: did.as_str(),
            peer_id: identity.peer_id.to_base58(),
            trust_tier: score.tier_label().to_string(),
            score: score.score,
            credential_count: vcs.len(),
        };
        println!("{}", serde_json::to_string(&out).unwrap_or_default());
        return Ok(());
    }

    print_box_header("KwaaiNet Node Identity");
    println!("  DID:        {}", identity.did());
    println!("  Peer ID:    {}", identity.peer_id.to_base58());
    println!("  Key file:   {}", key_file_path().display());
    println!("  Cred store: {}", CredentialStore::default_dir().display());
    println!();
    println!(
        "  Trust tier: {}  (score: {:.0}%)",
        score.tier_label(),
        score.score * 100.0
    );
    println!("  Valid credentials: {}", vcs.len());

    if !vcs.is_empty() {
        println!();
        for vc in &vcs {
            let vc_type = vc.kwaai_type().map(|t| t.as_str()).unwrap_or("Unknown");
            let expiry = vc
                .expiration_date
                .map(|e| e.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| "no expiry".to_string());
            let issuer_short = abbreviate_did(vc.issuer_did(), 20);
            println!("    [{vc_type:<22}]  expires: {expiry}  issuer: {issuer_short}");
        }
    } else {
        println!();
        print_info("No credentials yet. Attend a Kwaai summit to receive your first VC.");
        print_info("Import a VC with: kwaainet identity import-vc <file.json>");
    }

    print_separator();
    Ok(())
}

// ---------------------------------------------------------------------------
// import-vc
// ---------------------------------------------------------------------------

async fn import_vc(path: &Path) -> Result<()> {
    let store = CredentialStore::open_default()?;
    let Checked {
        credential: vc,
        verification: result,
    } = wallet::import_credential(&store, path)?;
    let vc_type = vc.kwaai_type().map(|t| t.as_str()).unwrap_or("Unknown");

    print_box_header("Import Verifiable Credential");
    println!("  Type:    {}", vc_type);
    println!("  Subject: {}", vc.subject_did());
    println!("  Issuer:  {}", vc.issuer_did());
    println!(
        "  Issued:  {}",
        vc.issuance_date.format("%Y-%m-%d %H:%M UTC")
    );
    if let Some(exp) = vc.expiration_date {
        println!("  Expires: {}", exp.format("%Y-%m-%d"));
    }
    println!();

    match (result.structure_valid, result.signature_valid) {
        (true, Some(true)) => print_success(&format!("Signature verified: {}", result.message)),
        (true, None) => print_warning(&format!("No proof to verify: {}", result.message)),
        (true, Some(false)) => print_warning(&format!("Signature check: {}", result.message)),
        (false, _) => print_error(&format!("Invalid credential: {}", result.message)),
    }

    print_success(&format!(
        "Saved to: {}",
        CredentialStore::default_dir().display()
    ));
    print_separator();
    Ok(())
}

// ---------------------------------------------------------------------------
// list-vcs
// ---------------------------------------------------------------------------

async fn list_vcs() -> Result<()> {
    let identity = load_or_create()?;
    let store = CredentialStore::open_default()?;
    let CredentialList { mine, others } = wallet::list_credentials(&store, &identity.did());

    print_box_header("Verifiable Credentials");
    println!("  Node DID:   {}", identity.did());
    println!("  Store:      {}", store.dir().display());
    println!();

    if mine.is_empty() && others.is_empty() {
        println!("  No credentials stored.");
        print_info("Import a credential with: kwaainet identity import-vc <file.json>");
    } else {
        if !mine.is_empty() {
            println!("  This node ({} credential(s)):", mine.len());
            print_vc_table(&mine);
        }
        if !others.is_empty() {
            println!();
            println!("  Other subjects ({} credential(s)):", others.len());
            print_vc_table(&others);
        }
    }

    print_separator();
    Ok(())
}

fn print_vc_table(vcs: &[VerifiableCredential]) {
    println!(
        "    {:<24} {:<12} {:<10}  Issuer",
        "Type", "Issued", "Status"
    );
    println!("    {}", "-".repeat(72));
    for vc in vcs {
        let vc_type = vc.kwaai_type().map(|t| t.as_str()).unwrap_or("Unknown");
        let issued = vc.issuance_date.format("%Y-%m-%d").to_string();
        let status = if vc.is_expired() { "Expired" } else { "Valid" };
        let issuer = abbreviate_did(vc.issuer_did(), 22);
        println!("    {vc_type:<24} {issued:<12} {status:<10}  {issuer}");
    }
}

// ---------------------------------------------------------------------------
// verify-vc
// ---------------------------------------------------------------------------

async fn verify_vc_cmd(path: &Path) -> Result<()> {
    let Checked {
        credential: vc,
        verification: result,
    } = wallet::verify_credential_file(path)?;

    print_box_header("Verify Verifiable Credential");
    println!("  File:    {}", path.display());
    println!(
        "  Type:    {}",
        vc.kwaai_type().map(|t| t.as_str()).unwrap_or("Unknown")
    );
    println!("  Subject: {}", vc.subject_did());
    println!("  Issuer:  {}", vc.issuer_did());
    println!();
    println!(
        "  Structure: {}",
        if result.structure_valid {
            "valid"
        } else {
            "INVALID"
        }
    );
    match result.signature_valid {
        Some(true) => println!("  Signature: verified"),
        Some(false) => println!("  Signature: FAILED"),
        None => println!("  Signature: not checked"),
    }
    println!("  Detail:  {}", result.message);
    print_separator();
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Shorten a DID or raw string to at most `max_len` chars, appending `…`
fn abbreviate_did(did: &str, max_len: usize) -> String {
    if did.len() <= max_len {
        did.to_string()
    } else {
        format!("{}…", &did[..max_len])
    }
}
