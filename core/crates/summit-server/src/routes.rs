//! Axum route handlers for WebAuthn registration, authentication, and VC operations.

use axum::{
    extract::{ConnectInfo, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use webauthn_rs::prelude::*;

use crate::{db, state::SharedState, vc_issuer};
use kwaai_trust::{node_binding, p256_spki_to_did};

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
        // The anyhow chain (DB errors, internal paths) is for the log; the
        // client gets generic text (finding F-017).
        tracing::error!("{:#}", self.0);
        (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response()
    }
}

/// Handler error: either an internal failure (logged in full, answered
/// generically) or a deliberate, user-facing `ClientError`. `ClientError`
/// conversions are explicit at each call site (`.map_err(ApiError::Client)`)
/// so a user-visible message can never appear by accident.
pub enum ApiError {
    Internal(anyhow::Error),
    Client(ClientError),
}

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        Self::Internal(e.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            ApiError::Client(e) => e.into_response(),
            ApiError::Internal(e) => AppError(e).into_response(),
        }
    }
}

type ApiResult<T> = Result<Json<T>, ApiError>;

// ---------------------------------------------------------------------------
// Errors and auth extraction (finding F-017)
// ---------------------------------------------------------------------------

/// A deliberate, user-facing error: carries its own status and text to the
/// client (never an anyhow chain).
#[derive(Debug)]
pub struct ClientError(pub StatusCode, pub String);

impl IntoResponse for ClientError {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

/// Extract the session token from an `Authorization: Bearer <uuid>` header
/// (finding F-017 — the token used to travel as a query parameter, where
/// URLs log and history it).
///
/// The scheme is matched case-insensitively per RFC 7235; anything else is
/// refused with a 401 and a message that says what was expected.
pub fn bearer_token(headers: &axum::http::HeaderMap) -> Result<Uuid, ClientError> {
    let unauthorized = |what: &str| ClientError(StatusCode::UNAUTHORIZED, what.to_string());
    let value = headers
        .get(axum::http::header::AUTHORIZATION)
        .ok_or_else(|| unauthorized("Missing Authorization: Bearer <session token> header"))?;
    let value = value
        .to_str()
        .map_err(|_| unauthorized("Authorization header is not valid text"))?;
    let mut parts = value.split_whitespace();
    let scheme = parts
        .next()
        .ok_or_else(|| unauthorized("Authorization header must be `Bearer <session token>`"))?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(unauthorized(
            "Authorization scheme must be `Bearer <session token>`",
        ));
    }
    let token = parts
        .next()
        .ok_or_else(|| unauthorized("Authorization header must carry a Bearer session token"))?;
    Uuid::parse_str(token).map_err(|_| unauthorized("Bearer session token is not a valid UUID"))
}

/// Rate-limit glue shared by the two begin endpoints: spend one slot from
/// this IP's budget or refuse with 429 and the endpoint's own message. The
/// lock is held only for the window arithmetic, never across an await.
fn begin_check(
    limiter: &std::sync::Mutex<crate::state::BeginRateLimiter>,
    ip: std::net::IpAddr,
    refused: &'static str,
) -> Result<(), ClientError> {
    let mut guard = limiter
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.check(ip, std::time::Instant::now()) {
        Ok(())
    } else {
        Err(ClientError(
            StatusCode::TOO_MANY_REQUESTS,
            refused.to_string(),
        ))
    }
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
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Json(req): Json<RegisterBeginRequest>,
) -> ApiResult<RegisterBeginResponse> {
    begin_check(
        &state.register_limiter,
        addr.ip(),
        "Too many registration attempts from this address; wait a minute and try again",
    )
    .map_err(ApiError::Client)?;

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
    /// DER/SPKI-encoded P-256 public key from `credential.response.getPublicKey()`,
    /// base64url-encoded by the browser.
    pub public_key_spki_b64: String,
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

    // Derive did:key: from the P-256 SPKI bytes sent by the browser
    let spki_bytes = URL_SAFE_NO_PAD
        .decode(&req.public_key_spki_b64)
        .map_err(|e| anyhow::anyhow!("Invalid public_key_spki_b64: {e}"))?;
    let did = p256_spki_to_did(&spki_bytes)?;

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
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Json(req): Json<AuthBeginRequest>,
) -> ApiResult<AuthBeginResponse> {
    begin_check(
        &state.auth_limiter,
        addr.ip(),
        "Too many sign-in attempts from this address; wait a minute and try again",
    )
    .map_err(ApiError::Client)?;

    let rows = db::get_passkeys_for_did(&state.db, &req.did).await?;
    if rows.is_empty() {
        return Err(anyhow::anyhow!("No passkeys found for this identity").into());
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
        return Err(anyhow::anyhow!("No passkeys found for this identity").into());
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

#[derive(Serialize)]
pub struct CredentialsResponse {
    pub did: String,
    pub vcs: Vec<serde_json::Value>,
    pub tier: String,
}

/// The session token arrives in the `Authorization: Bearer` header (finding
/// F-017 — it used to be a query parameter, which URLs log and history).
pub async fn get_credentials(
    State(state): State<SharedState>,
    headers: axum::http::HeaderMap,
) -> ApiResult<CredentialsResponse> {
    let token = bearer_token(&headers).map_err(ApiError::Client)?;
    let (_user_id, passkey_did) = db::get_session(&state.db, token)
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
        return Err(ApiError::Client(ClientError(
            StatusCode::BAD_REQUEST,
            "node_did must be a did:peer: identifier for a valid PeerId".to_string(),
        )));
    }

    let mut challenge = [0u8; node_binding::CHALLENGE_LEN];
    use rand::RngCore as _;
    rand::thread_rng().fill_bytes(&mut challenge);
    // The node signs the account's DID along with the challenge, and shows
    // it to the operator before signing.
    let request = node_binding::BindingRequest::new(challenge, &passkey_did)
        .map_err(|e| ApiError::Internal(anyhow::anyhow!("{e}")))?;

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
        return Err(ApiError::Client(ClientError(
            StatusCode::BAD_REQUEST,
            "Binding challenge belongs to a different session".to_string(),
        )));
    }

    let challenge: [u8; node_binding::CHALLENGE_LEN] = challenge
        .try_into()
        .map_err(|_| anyhow::anyhow!("Stored binding challenge has the wrong length"))?;
    let request = node_binding::BindingRequest::new(challenge, &challenge_passkey_did)
        .map_err(|e| ApiError::Internal(anyhow::anyhow!("{e}")))?;
    // Everything below is the client's own input, so a failure here is
    // the client's to see (finding F-017: a deliberate message is a
    // `ClientError`, never an accidental leak through an internal error).
    let bad_request = |what: String| ApiError::Client(ClientError(StatusCode::BAD_REQUEST, what));
    let signature = URL_SAFE_NO_PAD
        .decode(req.signature_b64.trim())
        .map_err(|e| bad_request(format!("Invalid signature_b64: {e}")))?;
    node_binding::verify(&node_did, &request, &signature)
        .map_err(|e| bad_request(format!("{e:#}")))?;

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
// Tests — F-017: error bodies and bearer extraction
// ---------------------------------------------------------------------------

#[cfg(test)]
mod f017_tests {
    use super::*;

    /// `AppError`'s body must be generic — the anyhow chain (including DB
    /// error text) is for the log, not the client.
    #[tokio::test]
    async fn app_error_bodies_do_not_leak_internal_chains() {
        let err = AppError(
            anyhow::anyhow!("db: password authentication failed")
                .context("inserting the pending registration"),
        );
        let response = err.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            !text.contains("password"),
            "the body must not leak the chain: {text:?}"
        );
        assert!(
            !text.contains("inserting"),
            "the body must not leak the chain: {text:?}"
        );
    }

    /// `ClientError` carries exactly its deliberate text and status.
    #[tokio::test]
    async fn client_errors_carry_their_text() {
        let response = ClientError(
            StatusCode::UNAUTHORIZED,
            "Invalid or expired session".into(),
        )
        .into_response();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("Invalid or expired session"), "{text:?}");
    }

    /// The begin-endpoint glue: within budget it allows, over budget it
    /// refuses with 429 and the endpoint's own message.
    #[test]
    fn begin_check_refuses_with_429_once_the_window_is_spent() {
        let limiter = std::sync::Mutex::new(crate::state::BeginRateLimiter::new(
            std::time::Duration::from_secs(60),
            2,
        ));
        let ip: std::net::IpAddr = "192.0.2.10".parse().unwrap();
        let refused = "Too many attempts from this address";

        // Positive: within budget.
        for _ in 0..2 {
            begin_check(&limiter, ip, refused).expect("within budget");
        }
        // Negative: over budget — 429 with exactly the deliberate message.
        let err = begin_check(&limiter, ip, refused).expect_err("over budget");
        assert_eq!(err.0, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(err.1, refused);
    }

    /// One row of the bearer-token table.
    struct BearerCase {
        description: &'static str,
        header: Option<(&'static str, String)>,
        expect: Result<(), &'static str>,
    }

    fn bearer_cases() -> Vec<BearerCase> {
        let valid = "5f0d3d1c-7b2c-4a3d-9e0f-1a2b3c4d5e6f";
        vec![
            // Positive.
            BearerCase {
                description: "a valid bearer token",
                header: Some(("authorization", format!("Bearer {valid}"))),
                expect: Ok(()),
            },
            // Negative.
            BearerCase {
                description: "missing header",
                header: None,
                expect: Err("Authorization"),
            },
            BearerCase {
                description: "wrong scheme",
                header: Some(("authorization", format!("Basic {valid}"))),
                expect: Err("Bearer"),
            },
            BearerCase {
                description: "not a UUID",
                header: Some(("authorization", "Bearer not-a-uuid".to_string())),
                expect: Err("token"),
            },
            // Boundary: the scheme is case-insensitive per RFC 7235.
            BearerCase {
                description: "lowercase scheme",
                header: Some(("authorization", format!("bearer {valid}"))),
                expect: Ok(()),
            },
            // Corner.
            BearerCase {
                description: "scheme with no token",
                header: Some(("authorization", "Bearer".to_string())),
                expect: Err("token"),
            },
            BearerCase {
                description: "empty header value",
                header: Some(("authorization", "".to_string())),
                expect: Err("Bearer"),
            },
        ]
    }

    #[tokio::test]
    async fn bearer_token_table() {
        for case in bearer_cases() {
            let mut headers = axum::http::HeaderMap::new();
            if let Some((name, value)) = case.header {
                headers.insert(
                    axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    value.parse().unwrap(),
                );
            }
            let got = bearer_token(&headers);
            let label = case.description;
            match case.expect {
                Ok(()) => {
                    assert!(got.is_ok(), "{label}: was refused: {got:?}");
                }
                Err(fragment) => {
                    let err = got.err().unwrap_or_else(|| panic!("{label}: was allowed"));
                    assert!(
                        err.1.contains(fragment),
                        "{label}: {:?} lacks {fragment:?}",
                        err.1
                    );
                }
            }
        }
    }
}
