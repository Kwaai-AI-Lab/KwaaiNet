//! Axum route handlers for WebAuthn registration, authentication, and VC operations.

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use webauthn_rs::prelude::*;

use crate::{db, state::SharedState, vc_issuer};
use kwaai_trust::node_binding;

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

pub struct AppError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        tracing::error!("{:#}", self.0);
        (StatusCode::INTERNAL_SERVER_ERROR, self.0.to_string()).into_response()
    }
}

type ApiResult<T> = Result<Json<T>, AppError>;

// ---------------------------------------------------------------------------
// DID derivation (finding F-014)
// ---------------------------------------------------------------------------

/// Derive the subject `did:key:` from the COSE key of the passkey that was
/// just verified — never from client-asserted bytes (finding F-014).
///
/// The old flow took the DID from `public_key_spki_b64`, which the same
/// client that performed the WebAuthn ceremony chose freely: the signed
/// claim "this human controls DID D" was unproven, and a DID public before
/// its owner registered here was takeable by a first-registration race.
/// The COSE key inside the verified passkey is the one thing the client
/// cannot choose.
fn cose_key_did(cose: &COSEKey) -> Result<String, anyhow::Error> {
    if cose.type_ != COSEAlgorithm::ES256 {
        return Err(anyhow::anyhow!(
            "passkey algorithm is {:?}, not ES256; cannot derive a did:key",
            cose.type_
        ));
    }
    let COSEKeyType::EC_EC2(ec2) = &cose.key else {
        return Err(anyhow::anyhow!(
            "passkey key is not an EC2 point; cannot derive a did:key"
        ));
    };
    if ec2.curve != ECDSACurve::SECP256R1 {
        return Err(anyhow::anyhow!(
            "passkey curve is {:?}, not SECP256R1; cannot derive a did:key",
            ec2.curve
        ));
    }
    let (x, y) = (ec2.x.as_slice(), ec2.y.as_slice());
    if x.len() != 32 || y.len() != 32 {
        return Err(anyhow::anyhow!(
            "P-256 coordinates must be 32 bytes each, got x={} y={}",
            x.len(),
            y.len()
        ));
    }
    let mut point = Vec::with_capacity(65);
    point.push(0x04);
    point.extend_from_slice(x);
    point.extend_from_slice(y);
    kwaai_trust::p256_point_to_did(&point)
}

// ---------------------------------------------------------------------------
// Registration — begin
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct RegisterBeginRequest {
    #[serde(default)]
    pub display_name: String,
}

#[derive(Serialize)]
pub struct RegisterBeginResponse {
    pub challenge_id: Uuid,
    pub options: CreationChallengeResponse,
}

pub async fn register_begin(
    State(state): State<SharedState>,
    Json(req): Json<RegisterBeginRequest>,
) -> ApiResult<RegisterBeginResponse> {
    let user_id = Uuid::new_v4();
    let display_name = if req.display_name.is_empty() {
        "Summit Attendee".to_string()
    } else {
        req.display_name.clone()
    };

    let (ccr, reg_state) = state
        .webauthn
        .start_passkey_registration(user_id, &display_name, &display_name, None)
        .map_err(|e| anyhow::anyhow!("WebAuthn registration start failed: {e}"))?;

    let challenge_id = Uuid::new_v4();
    let state_json = serde_json::to_string(&reg_state)?;

    db::insert_pending_registration(&state.db, challenge_id, user_id, &display_name, &state_json)
        .await?;

    Ok(Json(RegisterBeginResponse {
        challenge_id,
        options: ccr,
    }))
}

// ---------------------------------------------------------------------------
// Registration — complete
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct RegisterCompleteRequest {
    pub challenge_id: Uuid,
    pub credential: RegisterPublicKeyCredential,
    // F-014 removed `public_key_spki_b64` (a client-asserted SPKI the
    // server trusted to name the registrant's DID — unverified input). The
    // DID is now derived from the verified passkey's COSE key. Old clients
    // still sending the field are ignored (serde skips unknown fields).
}

#[derive(Serialize)]
pub struct RegisterCompleteResponse {
    pub did: String,
    pub session_token: Uuid,
    pub vc: serde_json::Value,
    pub tier: String,
}

pub async fn register_complete(
    State(state): State<SharedState>,
    Json(req): Json<RegisterCompleteRequest>,
) -> ApiResult<RegisterCompleteResponse> {
    let (user_id, display_name, state_json) =
        db::take_pending_registration(&state.db, req.challenge_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Unknown or expired challenge_id"))?;

    let reg_state: PasskeyRegistration = serde_json::from_str(&state_json)?;

    let passkey = state
        .webauthn
        .finish_passkey_registration(&req.credential, &reg_state)
        .map_err(|e| anyhow::anyhow!("WebAuthn registration finish failed: {e}"))?;

    // F-014: derive did:key: from the COSE key of the passkey that was just
    // verified — the one thing in this ceremony the client cannot choose.
    let did = cose_key_did(passkey.get_public_key())?;

    // Persist the passkey credential
    let cred_id: Vec<u8> = passkey.cred_id().to_vec();
    let passkey_json = serde_json::to_string(&passkey)?;
    db::insert_passkey_credential(
        &state.db,
        user_id,
        &cred_id,
        &did,
        &display_name,
        &passkey_json,
    )
    .await?;

    // Issue and sign SummitAttendeeVC
    let vc = vc_issuer::issue_summit_attendee_vc(&state.signing_key, &state.issuer_did, &did)?;
    let vc_json_str = serde_json::to_string(&vc)?;
    db::insert_vc(&state.db, &did, "SummitAttendeeVC", &vc_json_str).await?;

    // Create session
    let session_token = Uuid::new_v4();
    db::insert_session(&state.db, session_token, user_id, &did).await?;

    Ok(Json(RegisterCompleteResponse {
        did,
        session_token,
        vc: serde_json::to_value(&vc)?,
        tier: "Known".to_string(),
    }))
}

// ---------------------------------------------------------------------------
// Authentication — begin
// The browser provides the user's DID (stored in localStorage after registration)
// so we can look up their passkeys without discoverable credentials.
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct AuthBeginRequest {
    pub did: String,
}

#[derive(Serialize)]
pub struct AuthBeginResponse {
    pub challenge_id: Uuid,
    pub options: RequestChallengeResponse,
}

pub async fn auth_begin(
    State(state): State<SharedState>,
    Json(req): Json<AuthBeginRequest>,
) -> ApiResult<AuthBeginResponse> {
    let rows = db::get_passkeys_for_did(&state.db, &req.did).await?;
    if rows.is_empty() {
        return Err(AppError(anyhow::anyhow!(
            "No passkeys found for this identity"
        )));
    }

    let passkeys: Vec<Passkey> = rows
        .iter()
        .filter_map(|(_, json)| serde_json::from_str(json).ok())
        .collect();

    let (rcr, auth_state) = state
        .webauthn
        .start_passkey_authentication(&passkeys)
        .map_err(|e| anyhow::anyhow!("WebAuthn auth start failed: {e}"))?;

    let challenge_id = Uuid::new_v4();
    let state_json = serde_json::to_string(&auth_state)?;
    db::insert_pending_authentication(&state.db, challenge_id, &state_json).await?;

    Ok(Json(AuthBeginResponse {
        challenge_id,
        options: rcr,
    }))
}

// ---------------------------------------------------------------------------
// Authentication — complete
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct AuthCompleteRequest {
    pub challenge_id: Uuid,
    pub did: String,
    pub credential: PublicKeyCredential,
}

#[derive(Serialize)]
pub struct AuthCompleteResponse {
    pub did: String,
    pub session_token: Uuid,
    pub vcs: Vec<serde_json::Value>,
    pub tier: String,
}

pub async fn auth_complete(
    State(state): State<SharedState>,
    Json(req): Json<AuthCompleteRequest>,
) -> ApiResult<AuthCompleteResponse> {
    let state_json = db::take_pending_authentication(&state.db, req.challenge_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Unknown or expired challenge_id"))?;

    let auth_state: PasskeyAuthentication = serde_json::from_str(&state_json)?;

    let rows = db::get_passkeys_for_did(&state.db, &req.did).await?;
    if rows.is_empty() {
        return Err(AppError(anyhow::anyhow!(
            "No passkeys found for this identity"
        )));
    }

    let (user_id, _) = rows[0];
    let _passkeys: Vec<Passkey> = rows
        .iter()
        .filter_map(|(_, json)| serde_json::from_str(json).ok())
        .collect();

    state
        .webauthn
        .finish_passkey_authentication(&req.credential, &auth_state)
        .map_err(|e| anyhow::anyhow!("WebAuthn auth finish failed: {e}"))?;

    let session_token = Uuid::new_v4();
    db::insert_session(&state.db, session_token, user_id, &req.did).await?;

    let vc_strings = db::get_vcs_for_subject(&state.db, &req.did).await?;
    let vcs: Vec<serde_json::Value> = vc_strings
        .iter()
        .filter_map(|s| serde_json::from_str(s).ok())
        .collect();

    Ok(Json(AuthCompleteResponse {
        did: req.did.clone(),
        session_token,
        vcs,
        tier: compute_tier(&vc_strings),
    }))
}

// ---------------------------------------------------------------------------
// Credentials — fetch for authenticated user
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct SessionQuery {
    pub token: Uuid,
}

#[derive(Serialize)]
pub struct CredentialsResponse {
    pub did: String,
    pub vcs: Vec<serde_json::Value>,
    pub tier: String,
}

pub async fn get_credentials(
    State(state): State<SharedState>,
    Query(q): Query<SessionQuery>,
) -> ApiResult<CredentialsResponse> {
    let (_user_id, passkey_did) = db::get_session(&state.db, q.token)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Invalid or expired session"))?;

    let vc_strings = db::get_vcs_for_subject(&state.db, &passkey_did).await?;
    let vcs: Vec<serde_json::Value> = vc_strings
        .iter()
        .filter_map(|s| serde_json::from_str(s).ok())
        .collect();

    Ok(Json(CredentialsResponse {
        tier: compute_tier(&vc_strings),
        did: passkey_did,
        vcs,
    }))
}

// ---------------------------------------------------------------------------
// Node binding
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct BindBeginRequest {
    pub session_token: Uuid,
    pub node_did: String,
}

#[derive(Serialize)]
pub struct BindBeginResponse {
    pub challenge_id: Uuid,
    /// URL-safe base64, no padding: the binding request (the challenge and
    /// the account's passkey DID), the exact string to hand to
    /// `kwaainet identity sign-binding` on the node.
    pub request_b64: String,
    /// The account the node is being bound to, for the page to show beside
    /// the command: `sign-binding` prints it too.
    pub account_did: String,
}

#[derive(Deserialize)]
pub struct BindCompleteRequest {
    pub session_token: Uuid,
    pub challenge_id: Uuid,
    /// URL-safe base64, no padding — the signature printed by
    /// `kwaainet identity sign-binding`.
    pub signature_b64: String,
}

#[derive(Serialize)]
pub struct BindCompleteResponse {
    pub node_did: String,
    pub binding_vc: serde_json::Value,
}

/// Phase 1 of node binding (F-015): issue a challenge the node's own
/// libp2p key must sign. No credential is minted here.
pub async fn bind_begin(
    State(state): State<SharedState>,
    Json(req): Json<BindBeginRequest>,
) -> ApiResult<BindBeginResponse> {
    let (_user_id, passkey_did) = db::get_session(&state.db, req.session_token)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Invalid or expired session"))?;

    // Validate the DID up front so the challenge is never issued for a
    // node nobody could ever prove control of.
    if kwaai_trust::did_to_peer_id(&req.node_did).is_none() {
        return Err(AppError(anyhow::anyhow!(
            "node_did must be a did:peer: identifier for a valid PeerId"
        )));
    }

    let mut challenge = [0u8; node_binding::CHALLENGE_LEN];
    use rand::RngCore as _;
    rand::thread_rng().fill_bytes(&mut challenge);
    // The node signs the account's DID along with the challenge, and shows
    // it to the operator before signing.
    let request = node_binding::BindingRequest::new(challenge, &passkey_did)
        .map_err(|e| AppError(anyhow::anyhow!("{e}")))?;

    let challenge_id = Uuid::new_v4();
    db::insert_node_binding_challenge(
        &state.db,
        challenge_id,
        &passkey_did,
        &req.node_did,
        &challenge,
    )
    .await?;

    Ok(Json(BindBeginResponse {
        challenge_id,
        request_b64: URL_SAFE_NO_PAD.encode(request.to_bytes()),
        account_did: request.account_did,
    }))
}

/// Phase 2 of node binding (F-015): the signed challenge is checked against
/// the node's key — recovered from the DID itself, never from the client —
/// and only then is the BindingVC minted.
pub async fn bind_complete(
    State(state): State<SharedState>,
    Json(req): Json<BindCompleteRequest>,
) -> ApiResult<BindCompleteResponse> {
    let (_user_id, passkey_did) = db::get_session(&state.db, req.session_token)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Invalid or expired session"))?;

    // Single use: the take deletes the row, so a replay hits "not found".
    let (challenge_passkey_did, node_did, challenge) =
        db::take_node_binding_challenge(&state.db, req.challenge_id)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("Binding challenge not found, expired, or already used")
            })?;

    // The challenge belongs to the session that started it.
    if challenge_passkey_did != passkey_did {
        return Err(AppError(anyhow::anyhow!(
            "Binding challenge belongs to a different session"
        )));
    }

    let challenge: [u8; node_binding::CHALLENGE_LEN] = challenge
        .try_into()
        .map_err(|_| anyhow::anyhow!("Stored binding challenge has the wrong length"))?;
    let request = node_binding::BindingRequest::new(challenge, &challenge_passkey_did)
        .map_err(|e| AppError(anyhow::anyhow!("{e}")))?;
    let signature = URL_SAFE_NO_PAD
        .decode(req.signature_b64.trim())
        .map_err(|e| anyhow::anyhow!("Invalid signature_b64: {e}"))?;
    node_binding::verify(&node_did, &request, &signature)
        .map_err(|e| AppError(anyhow::anyhow!("{e}")))?;

    let binding_vc = vc_issuer::issue_binding_vc(
        &state.signing_key,
        &state.issuer_did,
        &node_did,
        &passkey_did,
    )?;
    let vc_json_str = serde_json::to_string(&binding_vc)?;

    db::insert_node_binding(&state.db, &passkey_did, &node_did, &vc_json_str).await?;
    db::insert_vc(&state.db, &node_did, "BindingVC", &vc_json_str).await?;

    Ok(Json(BindCompleteResponse {
        node_did,
        binding_vc: serde_json::to_value(&binding_vc)?,
    }))
}

// ---------------------------------------------------------------------------
// Health
// ---------------------------------------------------------------------------

pub async fn health() -> &'static str {
    "ok"
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn compute_tier(vc_strings: &[String]) -> String {
    use kwaai_trust::{TrustScore, VerifiableCredential};
    let vcs: Vec<VerifiableCredential> = vc_strings
        .iter()
        .filter_map(|s| serde_json::from_str(s).ok())
        .collect();
    TrustScore::from_credentials(&vcs).tier_label().to_string()
}

// ---------------------------------------------------------------------------
// Tests — F-014: COSE-based DID derivation
// ---------------------------------------------------------------------------

#[cfg(test)]
mod f014_tests {
    use super::*;
    use base64urlsafedata::HumanBinaryData;
    use webauthn_rs::prelude::{
        COSEAlgorithm, COSEEC2Key, COSEKey, COSEKeyType, COSERSAKey, ECDSACurve,
    };

    /// One row of the COSE-derivation table.
    struct CoseCase {
        description: &'static str,
        /// Build the COSEKey.
        cose: COSEKey,
        /// Ok(()) — a DID is derived; Err(fragment) — refused with a reason
        /// containing the fragment.
        expect: Result<(), &'static str>,
    }

    fn ec2_key(x: Vec<u8>, y: Vec<u8>, curve: ECDSACurve) -> COSEKey {
        COSEKey {
            type_: COSEAlgorithm::ES256,
            key: COSEKeyType::EC_EC2(COSEEC2Key {
                curve,
                x: HumanBinaryData::from(x),
                y: HumanBinaryData::from(y),
            }),
        }
    }

    fn valid_key() -> COSEKey {
        ec2_key(vec![0x11u8; 32], vec![0x36u8; 32], ECDSACurve::SECP256R1)
    }

    fn cose_cases() -> Vec<CoseCase> {
        vec![
            // Positive: the passkey shape a browser produces.
            CoseCase {
                description: "ES256 P-256 passkey key",
                cose: valid_key(),
                expect: Ok(()),
            },
            CoseCase {
                description: "a second key derives its own DID",
                cose: ec2_key(vec![0x22u8; 32], vec![0x37u8; 32], ECDSACurve::SECP256R1),
                expect: Ok(()),
            },
            // Negative: key types a passkey flow can produce but the DID
            // scheme cannot carry.
            CoseCase {
                description: "RS256 (RSA) key",
                cose: COSEKey {
                    type_: COSEAlgorithm::RS256,
                    key: COSEKeyType::RSA(COSERSAKey {
                        n: HumanBinaryData::from(vec![1u8; 256]),
                        e: [1, 0, 1],
                    }),
                },
                expect: Err("ES256"),
            },
            // Boundary: coordinate lengths.
            CoseCase {
                description: "x one byte short",
                cose: ec2_key(vec![0x11u8; 31], vec![0x36u8; 32], ECDSACurve::SECP256R1),
                expect: Err("32"),
            },
            CoseCase {
                description: "y one byte long",
                cose: ec2_key(vec![0x11u8; 32], vec![0x36u8; 33], ECDSACurve::SECP256R1),
                expect: Err("32"),
            },
            // Corner.
            CoseCase {
                description: "empty coordinates",
                cose: ec2_key(vec![], vec![], ECDSACurve::SECP256R1),
                expect: Err("32"),
            },
            CoseCase {
                description: "wrong curve (SECP384R1)",
                cose: ec2_key(vec![0x11u8; 32], vec![0x36u8; 32], ECDSACurve::SECP384R1),
                expect: Err("curve"),
            },
        ]
    }

    #[test]
    fn cose_key_did_table() {
        for case in cose_cases() {
            let got = cose_key_did(&case.cose);
            let label = case.description;
            match case.expect {
                Ok(()) => {
                    let did = got.unwrap_or_else(|e| panic!("{label}: {e:#}"));
                    assert!(did.starts_with("did:key:z"), "{label}: {did}");
                }
                Err(fragment) => {
                    let err = got.err().unwrap_or_else(|| panic!("{label}: was allowed"));
                    let msg = format!("{err:#}");
                    assert!(
                        msg.contains(fragment),
                        "{label}: {msg:?} lacks {fragment:?}"
                    );
                }
            }
        }
    }

    /// The derived DID must be exactly the one the point path produces —
    /// this is what makes the client-asserted SPKI replaceable.
    #[test]
    fn cose_derivation_matches_the_point_path() {
        let cose = valid_key();
        let did = cose_key_did(&cose).expect("derives");
        let point = {
            let COSEKeyType::EC_EC2(ec2) = &cose.key else {
                unreachable!()
            };
            let mut p = vec![0x04];
            p.extend_from_slice(ec2.x.as_slice());
            p.extend_from_slice(ec2.y.as_slice());
            p
        };
        assert_eq!(
            did,
            kwaai_trust::p256_point_to_did(&point).expect("point path")
        );
    }
}
