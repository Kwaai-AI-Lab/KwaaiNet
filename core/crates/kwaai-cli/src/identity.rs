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

use anyhow::{Context, Result};
use libp2p::{identity::Keypair, PeerId};
use std::path::{Path, PathBuf};
use tracing::info;

use crate::cli::{IdentityAction, IdentityArgs};
use crate::display::*;
use kwaai_trust::{verify, CredentialStore, TrustScore, VerifiableCredential};

// ---------------------------------------------------------------------------
// NodeIdentity — the persistent cryptographic identity
// ---------------------------------------------------------------------------

/// The node's persistent Ed25519 identity
pub struct NodeIdentity {
    /// The full keypair — retained for Phase 4 peer endorsement signing
    #[allow(dead_code)]
    pub keypair: Keypair,
    pub peer_id: PeerId,
}

impl NodeIdentity {
    /// Load the node identity from `~/.kwaainet/identity.key`.
    /// Generates and saves a new keypair if the file does not exist.
    pub fn load_or_create() -> Result<Self> {
        let path = Self::key_file_path();
        if path.exists() {
            Self::load_from(&path)
        } else {
            Self::generate_and_save()
        }
    }

    /// Load an identity from an explicit libp2p-protobuf-encoded key file.
    /// Unlike `load_or_create`, this does not fall back to generating a new
    /// key — used for bootstrap deployments that mount a pre-existing key
    /// (e.g. an RSA `bootstrap_keyN.bin`).
    pub fn load_from(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("reading identity key: {}", path.display()))?;
        let keypair = Keypair::from_protobuf_encoding(&bytes).context(
            "decoding identity key — file may be corrupted or use an unsupported key type",
        )?;
        let peer_id = keypair.public().to_peer_id();
        info!(
            "Loaded identity from {}: {}",
            path.display(),
            peer_id.to_base58()
        );
        Ok(Self { keypair, peer_id })
    }

    /// Generate a fresh Ed25519 keypair, save it, and return the identity
    pub fn generate_and_save() -> Result<Self> {
        let path = Self::key_file_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating identity directory: {}", parent.display()))?;
        }
        let keypair = Keypair::generate_ed25519();
        let peer_id = keypair.public().to_peer_id();
        let bytes = keypair
            .to_protobuf_encoding()
            .context("encoding identity key")?;
        std::fs::write(&path, &bytes)
            .with_context(|| format!("writing identity key: {}", path.display()))?;
        info!(
            "Generated new persistent identity: {} ({})",
            peer_id.to_base58(),
            path.display()
        );
        Ok(Self { keypair, peer_id })
    }

    /// The node's `did:peer:` DID derived from its PeerId
    pub fn did(&self) -> String {
        kwaai_trust::peer_id_to_did(&self.peer_id)
    }

    /// Path to the identity key file (`~/.kwaainet/identity.key`, or `$KWAAINET_HOME/identity.key`)
    pub fn key_file_path() -> PathBuf {
        crate::config::kwaainet_dir().join("identity.key")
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
    let path = NodeIdentity::key_file_path();
    if !path.exists() {
        anyhow::bail!(
            "No node identity at {} — is KWAAINET_HOME set to the node's directory?",
            path.display()
        );
    }
    let identity = NodeIdentity::load_from(&path)?;
    let (request, signature) = binding_signature(&identity.keypair, request_b64)?;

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

/// Parse a binding request (URL-safe base64, as the summit page shows it) and
/// sign its message with `keypair`.
fn binding_signature(
    keypair: &Keypair,
    request_b64: &str,
) -> Result<(kwaai_trust::node_binding::BindingRequest, Vec<u8>)> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

    let bytes = URL_SAFE_NO_PAD
        .decode(request_b64.trim())
        .context("The binding request must be the exact string the summit web UI displays")?;
    let request = kwaai_trust::node_binding::BindingRequest::from_bytes(&bytes)
        .map_err(|e| anyhow::anyhow!("Not a summit binding request: {e}"))?;
    let signature = keypair
        .clone()
        .try_into_ed25519()
        .context("Node identity key is not Ed25519")?
        .sign(&request.message());
    Ok((request, signature))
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

/// The key file the node uses: `identity_key` from config.yaml, with the
/// running node's own `--identity-key` (its `start-args.json`) on top, else
/// the default `identity.key`. Read-only: creates no file or directory.
///
/// This is the answer for a node that is *not* answering: once one is up,
/// what it reports wins (see [`running_node_peer_id`]), because a foreground
/// `start --identity-key` records no start-args.json, and a daemon that died
/// without `stop` leaves a stale one.
fn node_key_file() -> Result<(PathBuf, bool)> {
    let mut cfg = crate::config::KwaaiNetConfig::load_existing()?.unwrap_or_default();
    // A flag is an override for that run only, so it counts while that node
    // is up; with no PID file or no start-args.json this changes nothing.
    if crate::daemon::DaemonManager::peek().is_running() {
        crate::daemon::DaemonManager::read_start_args().apply_to(&mut cfg);
    }
    Ok(match cfg.identity_key {
        Some(path) => (path, true),
        None => (NodeIdentity::key_file_path(), false),
    })
}

/// Every key file the node could have been started with, most specific
/// first: a recorded `--identity-key`, config's `identity_key`, the default.
/// Only a match against the running node's PeerId picks one of them.
fn candidate_key_files() -> Result<Vec<PathBuf>> {
    let cfg = crate::config::KwaaiNetConfig::load_existing()?.unwrap_or_default();
    let mut out = Vec::new();
    out.extend(crate::daemon::DaemonManager::read_start_args().identity_key);
    out.extend(cfg.identity_key);
    out.push(NodeIdentity::key_file_path());
    Ok(out)
}

/// The PeerId the node running for this home reports over gRPC, or `None`
/// when none answers (not running, still starting, or too old to say).
async fn running_node_peer_id() -> Option<PeerId> {
    let reply = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut client = crate::rpc_client::RpcClient::connect().await.ok()?;
        client.status().await.ok()
    })
    .await
    .ok()??;
    reply.peer_id.parse().ok()
}

/// The peer id of the key the node uses ([`node_key_file`]), when that key
/// exists. Read-only: never creates a key or a config file.
pub fn node_peer_id() -> Option<PeerId> {
    let (path, _) = node_key_file().ok()?;
    if !path.exists() {
        return None;
    }
    NodeIdentity::load_from(&path).ok().map(|id| id.peer_id)
}

/// What `identity show` reports: whose PeerId, and the key file behind it
/// when this command can see it.
async fn shown_identity() -> Result<(PeerId, Option<PathBuf>)> {
    if let Some(node) = running_node_peer_id().await {
        let key = candidate_key_files()?.into_iter().find(|path| {
            path.exists()
                && NodeIdentity::load_from(path)
                    .map(|id| id.peer_id == node)
                    .unwrap_or(false)
        });
        return Ok((node, key));
    }
    // No node answering. Never creates a key: the node mints one on its
    // first start, and an explicitly configured path that is missing is an
    // error there too.
    let (key_file, configured) = node_key_file()?;
    if !key_file.exists() {
        if configured {
            anyhow::bail!(
                "identity_key is set to {}, which does not exist — the node will not start \
                 with it either",
                key_file.display()
            );
        }
        anyhow::bail!(
            "this node has no identity yet ({} does not exist) — `kwaainet start` creates one",
            key_file.display()
        );
    }
    let identity = NodeIdentity::load_from(&key_file)?;
    Ok((identity.peer_id, Some(key_file)))
}

async fn show_identity(json: bool) -> Result<()> {
    let (peer_id, key_file) = shown_identity().await?;
    let did = kwaai_trust::peer_id_to_did(&peer_id);
    // Opening the store creates its directory, so only read one that exists.
    let vcs = if CredentialStore::default_dir().exists() {
        CredentialStore::open_default()?.load_valid_for_subject(&did)
    } else {
        Vec::new()
    };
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
        let out = IdentityJson {
            did: did.as_str(),
            peer_id: peer_id.to_base58(),
            trust_tier: score.tier_label().to_string(),
            score: score.score,
            credential_count: vcs.len(),
        };
        println!("{}", serde_json::to_string(&out).unwrap_or_default());
        return Ok(());
    }

    print_box_header("KwaaiNet Node Identity");
    println!("  DID:        {did}");
    println!("  Peer ID:    {}", peer_id.to_base58());
    match &key_file {
        Some(path) => println!("  Key file:   {}", path.display()),
        // e.g. a foreground `start --identity-key`, which records no flags.
        None => println!("  Key file:   unknown — not one this command can see (identity_key, start-args.json, identity.key)"),
    }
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
    let vc = store.import_file(path)?;

    let result = verify(&vc);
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
    // The identity the node uses, as `identity show` finds it — never a
    // freshly minted key nobody runs with.
    let (peer_id, _) = shown_identity().await?;
    let did = kwaai_trust::peer_id_to_did(&peer_id);
    let store = CredentialStore::open_default()?;
    let all_vcs = store.load_all();

    let (mine, others): (Vec<_>, Vec<_>) =
        all_vcs.into_iter().partition(|vc| vc.subject_did() == did);

    print_box_header("Verifiable Credentials");
    println!("  Node DID:   {did}");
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
    let json = std::fs::read_to_string(path)
        .with_context(|| format!("reading VC file: {}", path.display()))?;
    let vc: VerifiableCredential =
        serde_json::from_str(&json).context("parsing credential JSON")?;

    let result = verify(&vc);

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

#[cfg(test)]
mod sign_binding_tests {
    use super::*;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use kwaai_trust::node_binding::{self, BindingRequest};

    const ACCOUNT: &str = "did:key:zDnaerDaTF5BXEavCrfRZEk316dpbLsfPDZ3WJ5hRTPFU2169";

    struct Case {
        description: &'static str,
        request_b64: String,
        /// Ok(()) — signed, and the server accepts it; Err(fragment) — refused.
        expected: Result<(), &'static str>,
    }

    #[test]
    fn binding_signature_table() {
        let node = Keypair::generate_ed25519();
        let node_did = kwaai_trust::peer_id_to_did(&node.public().to_peer_id());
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
                expected: Err("Not a summit binding request"),
            },
            Case {
                description: "a bare 32-byte challenge",
                request_b64: URL_SAFE_NO_PAD.encode([7u8; 32]),
                expected: Err("Not a summit binding request"),
            },
            Case {
                description: "not base64",
                request_b64: "not base64!".to_string(),
                expected: Err("exact string"),
            },
            Case {
                description: "empty",
                request_b64: String::new(),
                expected: Err("Not a summit binding request"),
            },
        ];
        for case in cases {
            let label = case.description;
            let got = binding_signature(&node, &case.request_b64);
            match case.expected {
                Ok(()) => {
                    let (parsed, signature) =
                        got.unwrap_or_else(|e| panic!("{label}: refused: {e:#}"));
                    assert_eq!(parsed, request, "{label}");
                    node_binding::verify(&node_did, &request, &signature)
                        .unwrap_or_else(|e| panic!("{label}: the server would refuse it: {e}"));
                }
                Err(fragment) => {
                    let err = format!(
                        "{:#}",
                        got.err().unwrap_or_else(|| panic!("{label}: was signed"))
                    );
                    assert!(
                        err.contains(fragment),
                        "{label}: {err:?} lacks {fragment:?}"
                    );
                }
            }
        }
    }
}
