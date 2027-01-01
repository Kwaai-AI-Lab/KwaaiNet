//! P2P relay protocol for the storage fabric.
//!
//! Protocol ID: `/kwaai/storage/1.0.0`
//!
//! Mirrors the HTTP API in kwaai-storage but routed over libp2p circuit relays,
//! so Eve nodes behind NAT can serve storage without port forwarding.
//!
//! Message flow:
//! ```text
//! Bob (client)                          Eve (server)
//!   │── StorageRequest (msgpack) ──────────────▶│
//!   │   { op, tenant_id, payload }               │
//!   │                                             │  dispatches to StorageDb
//!   │◀── StorageResponse (msgpack) ───────────────│
//!   │   { ok, payload, error }                    │
//! ```
//!
//! Each operation serialises its inputs/outputs as msgpack inside the
//! `payload` field, keeping the outer envelope stable regardless of op.

use crate::routing::forward_chain::serve::Unary;
use anyhow::{bail, Context, Result};
use kwaai_p2p_daemon::{self, P2PClient};
use kwaai_storage::{SearchResult, StorageDb, TenantInfo, TenantManager, VectorStore};
use libp2p::PeerId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const STORAGE_PROTO: &str = "/kwaai/storage/1.0.0";

// ── Outer envelope ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StorageOp {
    Health,
    CreateTenant,
    GetTenant,
    ListTenants,
    DeleteTenant,
    UploadVectors,
    SearchVectors,
    DeleteVectors,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StorageRequest {
    pub op: StorageOp,
    /// UUID string — required for tenant-scoped operations.
    pub tenant_id: Option<String>,
    /// msgpack-encoded op-specific input (see per-op types below).
    pub payload: Vec<u8>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StorageResponse {
    pub ok: bool,
    /// msgpack-encoded op-specific output on success.
    pub payload: Vec<u8>,
    pub error: Option<String>,
}

impl StorageResponse {
    fn ok(payload: Vec<u8>) -> Self {
        Self {
            ok: true,
            payload,
            error: None,
        }
    }
    fn err(msg: impl std::fmt::Display) -> Self {
        Self {
            ok: false,
            payload: vec![],
            error: Some(msg.to_string()),
        }
    }
}

// ── Per-op payload types ──────────────────────────────────────────────────────

#[derive(Serialize, Deserialize)]
pub struct HealthPayload {
    pub status: String,
    pub tenant_count: i64,
    pub total_vectors: i64,
    pub capacity_gb_total: f64,
    pub capacity_gb_available: f64,
    pub version: String,
    pub peer_id: String,
}

#[derive(Serialize, Deserialize)]
pub struct CreateTenantPayload {
    pub peer_id: String,
    #[serde(default = "default_capacity")]
    pub capacity_limit_mb: i64,
    pub display_name: Option<String>,
    #[serde(default = "default_dimension")]
    pub vector_dimension: usize,
}
fn default_capacity() -> i64 {
    1024
}
fn default_dimension() -> usize {
    384
}

#[derive(Serialize, Deserialize)]
pub struct VectorEntry {
    pub id: i64,
    pub embedding: Vec<f32>,
}

#[derive(Serialize, Deserialize)]
pub struct UploadPayload {
    pub vectors: Vec<VectorEntry>,
}

#[derive(Serialize, Deserialize)]
pub struct SearchPayload {
    pub query: Vec<f32>,
    #[serde(default = "default_top_k")]
    pub top_k: usize,
}
fn default_top_k() -> usize {
    5
}

#[derive(Serialize, Deserialize)]
pub struct DeleteVectorsPayload {
    pub ids: Vec<i64>,
}

// ── Tenant ownership (finding F-007) ─────────────────────────────────────

/// Whether the env var opts this node out of tenant-ownership checks.
/// Pure parse of the variable's value, so the table can test it directly.
pub fn ownership_required_from(var: Option<&str>) -> bool {
    !matches!(var, Some("0") | Some("false") | Some("no"))
}

/// Whether this node gates tenant mutations on ownership. The kill-switch
/// for a mixed-version fleet: `KWAAI_STORAGE_REQUIRE_TENANT_OWNERSHIP=0`
/// restores the old anyone-can-mutate behavior during an upgrade window.
///
/// Read once when the handler is built, so flipping it takes a restart.
/// While it is off, any caller can mutate any tenant, and a tenant created
/// then records the owner the request *claimed* rather than the transport
/// caller. That attribution survives turning the switch back on: such a
/// tenant belongs to the claimed peer, so tenants created in the window
/// should be recreated once enforcement returns.
pub fn ownership_required() -> bool {
    ownership_required_from(
        std::env::var("KWAAI_STORAGE_REQUIRE_TENANT_OWNERSHIP")
            .ok()
            .as_deref(),
    )
}

/// Does this caller own this tenant? The tenant's recorded `peer_id` is
/// the owner — recorded from the transport caller at create time (see
/// [`create_tenant_owner`]).
pub fn caller_owns(caller: Option<&PeerId>, tenant: &TenantInfo) -> bool {
    caller.map(|c| c.to_base58()).as_deref() == Some(tenant.peer_id.as_str())
}

/// Whose peer id a new tenant records (finding F-007): the transport caller
/// when enforcement is on — the client-asserted `peer_id` only under the
/// kill-switch, for mixed fleets during an upgrade window. A create with no
/// caller cannot be attributed and is refused.
pub fn create_tenant_owner(
    enforced: bool,
    caller: Option<&PeerId>,
    claimed: &str,
) -> Result<String, String> {
    if !enforced {
        return Ok(claimed.to_string());
    }
    match caller {
        Some(c) => Ok(c.to_base58()),
        None => Err("caller unknown — cannot attribute tenant ownership".into()),
    }
}

/// Which tenants a ListTenants caller may see (finding F-007): its own.
/// An unnamed caller enumerates nothing; under the kill-switch the full
/// list goes out as before.
pub fn visible_tenants(
    enforced: bool,
    all: Vec<TenantInfo>,
    caller: Option<&PeerId>,
) -> Result<Vec<TenantInfo>, String> {
    if !enforced {
        return Ok(all);
    }
    let caller = caller.ok_or_else(|| "caller unknown — cannot list tenants".to_string())?;
    Ok(all
        .into_iter()
        .filter(|t| caller_owns(Some(caller), t))
        .collect())
}

// ── Server-side handler factory ───────────────────────────────────────────────

/// What a storage unary handler returns for one request: the boxed
/// response future `P2PClient::add_unary_handler_with_caller` polls.
type HandlerFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = kwaai_p2p_daemon::Result<Vec<u8>>> + Send>>;

/// Build a unary handler that dispatches storage RPC requests to the local
/// `StorageDb`. Register it with
/// `P2PClient::add_unary_handler_with_caller` so the caller's peer id
/// reaches [`dispatch`]. Tenant-ownership enforcement follows
/// [`ownership_required`], read once here.
pub fn make_storage_rpc_handler(
    db: StorageDb,
    capacity_gb: f64,
    peer_id: String,
) -> impl Fn(Vec<u8>, Vec<u8>) -> HandlerFuture + Send + Sync + 'static {
    make_storage_rpc_handler_with(db, capacity_gb, peer_id, ownership_required())
}

/// [`make_storage_rpc_handler`] with the enforcement switch passed in, so
/// the handler can be exercised without reading the environment.
pub fn make_storage_rpc_handler_with(
    db: StorageDb,
    capacity_gb: f64,
    peer_id: String,
    enforced: bool,
) -> impl Fn(Vec<u8>, Vec<u8>) -> HandlerFuture + Send + Sync + 'static {
    move |caller_bytes: Vec<u8>, req_bytes: Vec<u8>| {
        let db = db.clone();
        let peer_id = peer_id.clone();
        Box::pin(async move {
            // The daemon sends the caller's peer id, empty if it did not say.
            let caller = PeerId::from_bytes(&caller_bytes).ok();
            let resp = dispatch(db, capacity_gb, peer_id, enforced, caller, req_bytes).await;
            Ok(rmp_serde::to_vec_named(&resp).unwrap_or_default())
        })
    }
}

async fn dispatch(
    db: StorageDb,
    capacity_gb: f64,
    peer_id: String,
    enforced: bool,
    caller: Option<PeerId>,
    req_bytes: Vec<u8>,
) -> StorageResponse {
    let req: StorageRequest = match rmp_serde::from_slice(&req_bytes) {
        Ok(r) => r,
        Err(e) => return StorageResponse::err(format!("deserialise request: {e}")),
    };

    let tenant_id = req
        .tenant_id
        .as_deref()
        .and_then(|s| s.parse::<Uuid>().ok());

    match req.op {
        StorageOp::Health => {
            let tm = TenantManager::new(db);
            let tenant_count = tm.count().await.unwrap_or(0);
            let total_vectors = tm.total_vectors().await.unwrap_or(0);
            let used_gb = (total_vectors as f64 * 1.5) / 1_048_576.0;
            let available = (capacity_gb - used_gb).max(0.0);
            let body = HealthPayload {
                status: "ok".into(),
                tenant_count,
                total_vectors,
                capacity_gb_total: capacity_gb,
                capacity_gb_available: available,
                version: env!("CARGO_PKG_VERSION").into(),
                peer_id,
            };
            encode_ok(&body)
        }

        StorageOp::CreateTenant => {
            let input: CreateTenantPayload = match rmp_serde::from_slice(&req.payload) {
                Ok(v) => v,
                Err(e) => return StorageResponse::err(format!("payload: {e}")),
            };
            let tm = TenantManager::new(db);
            // Reject if Eve doesn't have enough headroom for the requested quota.
            let used_bytes = tm.total_storage_bytes().await.unwrap_or(0);
            let eve_capacity_bytes = (capacity_gb * 1_073_741_824.0) as i64;
            let requested_bytes = input.capacity_limit_mb * 1024 * 1024;
            if eve_capacity_bytes > 0 && used_bytes + requested_bytes > eve_capacity_bytes {
                let available_mb = (eve_capacity_bytes - used_bytes).max(0) / (1024 * 1024);
                return StorageResponse::err(format!(
                    "Eve storage full: only {} MB available, {} MB requested",
                    available_mb, input.capacity_limit_mb,
                ));
            }
            // Whose peer id the tenant records: the transport caller when
            // enforcement is on (finding F-007) — the client-asserted
            // `peer_id` only under the kill-switch.
            let owner = match create_tenant_owner(enforced, caller.as_ref(), &input.peer_id) {
                Ok(owner) => owner,
                Err(e) => return StorageResponse::err(e),
            };
            match tm
                .create(
                    &owner,
                    input.capacity_limit_mb,
                    input.display_name.as_deref(),
                    input.vector_dimension,
                )
                .await
            {
                Ok(info) => encode_ok(&info),
                Err(e) => StorageResponse::err(e),
            }
        }

        StorageOp::GetTenant => {
            // Reads stay open to any peer (finding F-007 scopes to
            // mutations): the storage fabric is a shared mesh store.
            let Some(tid) = tenant_id else {
                return StorageResponse::err("missing tenant_id");
            };
            let tm = TenantManager::new(db);
            match tm.get(tid).await {
                Ok(Some(info)) => encode_ok(&info),
                Ok(None) => StorageResponse::err("tenant not found"),
                Err(e) => StorageResponse::err(e),
            }
        }

        StorageOp::ListTenants => {
            let tm = TenantManager::new(db);
            match tm.list().await {
                Ok(all) => match visible_tenants(enforced, all, caller.as_ref()) {
                    Ok(list) => encode_ok(&list),
                    Err(e) => StorageResponse::err(e),
                },
                Err(e) => StorageResponse::err(e),
            }
        }

        StorageOp::DeleteTenant => {
            let Some(tid) = tenant_id else {
                return StorageResponse::err("missing tenant_id");
            };
            let tm = TenantManager::new(db);
            let info = match tm.get(tid).await {
                Ok(Some(i)) => i,
                Ok(None) => return StorageResponse::err("tenant not found"),
                Err(e) => return StorageResponse::err(e),
            };
            if enforced && !caller_owns(caller.as_ref(), &info) {
                return StorageResponse::err("not this tenant's owner");
            }
            match tm.delete(tid).await {
                Ok(()) => StorageResponse::ok(vec![]),
                Err(e) => StorageResponse::err(e),
            }
        }

        StorageOp::UploadVectors => {
            let Some(tid) = tenant_id else {
                return StorageResponse::err("missing tenant_id");
            };
            let input: UploadPayload = match rmp_serde::from_slice(&req.payload) {
                Ok(v) => v,
                Err(e) => return StorageResponse::err(format!("payload: {e}")),
            };

            // Per-tenant quota + Eve capacity checks before any writes.
            let tm = TenantManager::new(db.clone());
            let dim = input
                .vectors
                .first()
                .map(|v| v.embedding.len())
                .unwrap_or(384) as i64;
            let bytes_per_vec = 4 * dim + 24;
            let incoming_bytes = input.vectors.len() as i64 * bytes_per_vec;

            // 1. Per-tenant quota.
            let tenant_info = match tm.get(tid).await {
                Ok(Some(i)) => i,
                Ok(None) => return StorageResponse::err("tenant not found"),
                Err(e) => return StorageResponse::err(format!("tenant lookup: {e}")),
            };
            if enforced && !caller_owns(caller.as_ref(), &tenant_info) {
                return StorageResponse::err("not this tenant's owner");
            }
            if tenant_info.capacity_limit_mb > 0 {
                let stats = match tm.stats(tid).await {
                    Ok(s) => s,
                    Err(e) => return StorageResponse::err(format!("stats: {e}")),
                };
                let limit_bytes = tenant_info.capacity_limit_mb * 1024 * 1024;
                if stats.storage_bytes + incoming_bytes > limit_bytes {
                    return StorageResponse::err(format!(
                        "tenant quota exceeded: {}/{} MB used",
                        (stats.storage_bytes + incoming_bytes) / (1024 * 1024),
                        tenant_info.capacity_limit_mb,
                    ));
                }
            }

            // 2. Eve total capacity.
            let eve_capacity_bytes = (capacity_gb * 1_073_741_824.0) as i64;
            if eve_capacity_bytes > 0 {
                let total_bytes = tm.total_storage_bytes().await.unwrap_or(0);
                if total_bytes + incoming_bytes > eve_capacity_bytes {
                    let used_gb = total_bytes as f64 / 1_073_741_824.0;
                    return StorageResponse::err(format!(
                        "Eve storage full: {:.2}/{:.2} GB used",
                        used_gb, capacity_gb,
                    ));
                }
            }

            let vectors: Vec<(i64, Vec<f32>)> = input
                .vectors
                .into_iter()
                .map(|v| (v.id, v.embedding))
                .collect();
            let vs = VectorStore::new(db);
            match vs.upload(tid, &vectors).await {
                Ok(n) => encode_ok(&n),
                Err(e) => StorageResponse::err(e),
            }
        }

        StorageOp::SearchVectors => {
            // Reads stay open to any peer (finding F-007 scopes to
            // mutations): the storage fabric is a shared mesh store.
            let Some(tid) = tenant_id else {
                return StorageResponse::err("missing tenant_id");
            };
            let input: SearchPayload = match rmp_serde::from_slice(&req.payload) {
                Ok(v) => v,
                Err(e) => return StorageResponse::err(format!("payload: {e}")),
            };
            let vs = VectorStore::new(db);
            match vs.search(tid, &input.query, input.top_k).await {
                Ok(results) => encode_ok(&results),
                Err(e) => StorageResponse::err(e),
            }
        }

        StorageOp::DeleteVectors => {
            let Some(tid) = tenant_id else {
                return StorageResponse::err("missing tenant_id");
            };
            let input: DeleteVectorsPayload = match rmp_serde::from_slice(&req.payload) {
                Ok(v) => v,
                Err(e) => return StorageResponse::err(format!("payload: {e}")),
            };
            let tm = TenantManager::new(db.clone());
            let info = match tm.get(tid).await {
                Ok(Some(i)) => i,
                Ok(None) => return StorageResponse::err("tenant not found"),
                Err(e) => return StorageResponse::err(e),
            };
            if enforced && !caller_owns(caller.as_ref(), &info) {
                return StorageResponse::err("not this tenant's owner");
            }
            let vs = VectorStore::new(db);
            match vs.delete(tid, &input.ids).await {
                Ok(n) => encode_ok(&n),
                Err(e) => StorageResponse::err(e),
            }
        }
    }
}

fn encode_ok<T: Serialize>(val: &T) -> StorageResponse {
    match rmp_serde::to_vec_named(val) {
        Ok(bytes) => StorageResponse::ok(bytes),
        Err(e) => StorageResponse::err(format!("serialise response: {e}")),
    }
}

// ── Client-side helpers ───────────────────────────────────────────────────────
// Public API for Bob nodes — Phase 2/3 vpk tenant commands will call these.

/// Generic one-shot RPC call to an Eve node.
async fn call_storage<U: Unary + ?Sized>(
    client: &U,
    peer_id: &PeerId,
    req: StorageRequest,
) -> Result<StorageResponse> {
    let req_bytes = rmp_serde::to_vec_named(&req).context("serialise StorageRequest")?;
    let resp_bytes = client
        .call(&peer_id.to_bytes(), STORAGE_PROTO, req_bytes)
        .await
        .context("call_unary_handler storage")?;
    let resp: StorageResponse =
        rmp_serde::from_slice(&resp_bytes).context("deserialise StorageResponse")?;
    if !resp.ok {
        bail!("{}", resp.error.unwrap_or_else(|| "unknown error".into()));
    }
    Ok(resp)
}

/// Any [`Unary`]: the node's own handle in the daemon, the socket elsewhere.
pub async fn rpc_health<U: Unary + ?Sized>(client: &U, peer_id: &PeerId) -> Result<HealthPayload> {
    let resp = call_storage(
        client,
        peer_id,
        StorageRequest {
            op: StorageOp::Health,
            tenant_id: None,
            payload: vec![],
        },
    )
    .await?;
    rmp_serde::from_slice(&resp.payload).context("decode HealthPayload")
}

pub async fn rpc_create_tenant(
    client: &P2PClient,
    peer_id: &PeerId,
    input: CreateTenantPayload,
) -> Result<TenantInfo> {
    let payload = rmp_serde::to_vec_named(&input)?;
    let resp = call_storage(
        client,
        peer_id,
        StorageRequest {
            op: StorageOp::CreateTenant,
            tenant_id: None,
            payload,
        },
    )
    .await?;
    rmp_serde::from_slice(&resp.payload).context("decode TenantInfo")
}

#[allow(dead_code)]
pub async fn rpc_upload_vectors(
    client: &P2PClient,
    peer_id: &PeerId,
    tenant_id: Uuid,
    vectors: Vec<(i64, Vec<f32>)>,
) -> Result<usize> {
    let entries: Vec<VectorEntry> = vectors
        .into_iter()
        .map(|(id, embedding)| VectorEntry { id, embedding })
        .collect();
    let payload = rmp_serde::to_vec_named(&UploadPayload { vectors: entries })?;
    let resp = call_storage(
        client,
        peer_id,
        StorageRequest {
            op: StorageOp::UploadVectors,
            tenant_id: Some(tenant_id.to_string()),
            payload,
        },
    )
    .await?;
    rmp_serde::from_slice::<usize>(&resp.payload).context("decode upload count")
}

#[allow(dead_code)]
pub async fn rpc_search_vectors(
    client: &P2PClient,
    peer_id: &PeerId,
    tenant_id: Uuid,
    query: Vec<f32>,
    top_k: usize,
) -> Result<Vec<SearchResult>> {
    let payload = rmp_serde::to_vec_named(&SearchPayload { query, top_k })?;
    let resp = call_storage(
        client,
        peer_id,
        StorageRequest {
            op: StorageOp::SearchVectors,
            tenant_id: Some(tenant_id.to_string()),
            payload,
        },
    )
    .await?;
    rmp_serde::from_slice(&resp.payload).context("decode SearchResults")
}

#[allow(dead_code)]
pub async fn rpc_delete_vectors(
    client: &P2PClient,
    peer_id: &PeerId,
    tenant_id: Uuid,
    ids: Vec<i64>,
) -> Result<usize> {
    let payload = rmp_serde::to_vec_named(&DeleteVectorsPayload { ids })?;
    let resp = call_storage(
        client,
        peer_id,
        StorageRequest {
            op: StorageOp::DeleteVectors,
            tenant_id: Some(tenant_id.to_string()),
            payload,
        },
    )
    .await?;
    rmp_serde::from_slice::<usize>(&resp.payload).context("decode delete count")
}

pub async fn rpc_delete_tenant(
    client: &P2PClient,
    peer_id: &PeerId,
    tenant_id: Uuid,
) -> Result<()> {
    call_storage(
        client,
        peer_id,
        StorageRequest {
            op: StorageOp::DeleteTenant,
            tenant_id: Some(tenant_id.to_string()),
            payload: vec![],
        },
    )
    .await
    .map(|_| ())
}

pub async fn rpc_list_tenants(client: &P2PClient, peer_id: &PeerId) -> Result<Vec<TenantInfo>> {
    let resp = call_storage(
        client,
        peer_id,
        StorageRequest {
            op: StorageOp::ListTenants,
            tenant_id: None,
            payload: vec![],
        },
    )
    .await?;
    rmp_serde::from_slice(&resp.payload).context("decode TenantInfo list")
}

// ── HTTP-based client (for local Eve — bypasses P2P dial-to-self) ─────────────

#[allow(dead_code)]
#[derive(serde::Serialize)]
struct HttpCreateTenantReq<'a> {
    peer_id: &'a str,
    capacity_limit_mb: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<&'a str>,
    vector_dimension: usize,
}

#[derive(serde::Serialize)]
struct HttpVectorEntry {
    id: i64,
    embedding: Vec<f32>,
}

#[derive(serde::Serialize)]
struct HttpUploadReq {
    vectors: Vec<HttpVectorEntry>,
}

#[derive(serde::Deserialize)]
struct HttpUploadResp {
    uploaded: usize,
}

#[derive(serde::Serialize)]
struct HttpSearchReq {
    query: Vec<f32>,
    top_k: usize,
}

#[derive(serde::Deserialize)]
struct HttpSearchResp {
    results: Vec<SearchResult>,
}

#[derive(serde::Serialize)]
struct HttpDeleteReq {
    ids: Vec<i64>,
}

#[derive(serde::Deserialize)]
struct HttpDeleteResp {
    deleted: usize,
}

#[allow(dead_code)]
pub async fn http_create_tenant(
    http: &reqwest::Client,
    base_url: &str,
    payload: CreateTenantPayload,
) -> Result<TenantInfo> {
    let resp = http
        .post(format!("{base_url}/api/tenants"))
        .json(&HttpCreateTenantReq {
            peer_id: &payload.peer_id,
            capacity_limit_mb: payload.capacity_limit_mb,
            display_name: payload.display_name.as_deref(),
            vector_dimension: payload.vector_dimension,
        })
        .send()
        .await
        .context("http_create_tenant")?;
    if !resp.status().is_success() {
        bail!(
            "storage HTTP {}: {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
    resp.json().await.context("decode TenantInfo")
}

pub async fn http_upload_vectors(
    http: &reqwest::Client,
    base_url: &str,
    tenant_id: Uuid,
    vectors: Vec<(i64, Vec<f32>)>,
) -> Result<usize> {
    let req = HttpUploadReq {
        vectors: vectors
            .into_iter()
            .map(|(id, embedding)| HttpVectorEntry { id, embedding })
            .collect(),
    };
    let resp = http
        .post(format!("{base_url}/api/tenants/{tenant_id}/vectors"))
        .json(&req)
        .send()
        .await
        .context("http_upload_vectors")?;
    if !resp.status().is_success() {
        bail!(
            "storage HTTP {}: {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
    Ok(resp.json::<HttpUploadResp>().await?.uploaded)
}

pub async fn http_search_vectors(
    http: &reqwest::Client,
    base_url: &str,
    tenant_id: Uuid,
    query: Vec<f32>,
    top_k: usize,
) -> Result<Vec<SearchResult>> {
    let resp = http
        .post(format!("{base_url}/api/tenants/{tenant_id}/search"))
        .json(&HttpSearchReq { query, top_k })
        .send()
        .await
        .context("http_search_vectors")?;
    if !resp.status().is_success() {
        bail!(
            "storage HTTP {}: {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
    Ok(resp.json::<HttpSearchResp>().await?.results)
}

pub async fn http_delete_vectors(
    http: &reqwest::Client,
    base_url: &str,
    tenant_id: Uuid,
    ids: Vec<i64>,
) -> Result<usize> {
    let resp = http
        .delete(format!("{base_url}/api/tenants/{tenant_id}/vectors"))
        .json(&HttpDeleteReq { ids })
        .send()
        .await
        .context("http_delete_vectors")?;
    if !resp.status().is_success() {
        bail!(
            "storage HTTP {}: {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
    Ok(resp.json::<HttpDeleteResp>().await?.deleted)
}

// ---------------------------------------------------------------------------
// Tests — F-007: tenant ownership on the P2P storage surface
// ---------------------------------------------------------------------------

#[cfg(test)]
mod f007_tests {
    use super::*;

    /// A fresh embedded store; the TempDir keeps its files alive.
    fn test_db() -> (tempfile::TempDir, StorageDb) {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = StorageDb::open(tmp.path()).unwrap();
        (tmp, db)
    }

    async fn call(
        db: &StorageDb,
        caller: Option<PeerId>,
        op: StorageOp,
        tenant_id: Option<Uuid>,
        payload: &impl Serialize,
    ) -> StorageResponse {
        call_with_enforcement(db, true, caller, op, tenant_id, payload).await
    }

    /// `dispatch` takes the switch as a parameter, so no test reads the
    /// environment: the suite behaves the same with
    /// `KWAAI_STORAGE_REQUIRE_TENANT_OWNERSHIP=0` set in the shell.
    async fn call_with_enforcement(
        db: &StorageDb,
        enforced: bool,
        caller: Option<PeerId>,
        op: StorageOp,
        tenant_id: Option<Uuid>,
        payload: &impl Serialize,
    ) -> StorageResponse {
        dispatch(
            db.clone(),
            100.0,
            "eve-server".into(),
            enforced,
            caller,
            rmp_serde::to_vec_named(&StorageRequest {
                op,
                tenant_id: tenant_id.map(|t| t.to_string()),
                payload: rmp_serde::to_vec_named(payload).unwrap(),
            })
            .unwrap(),
        )
        .await
    }

    /// Create a tenant via dispatch as `caller`, claiming `claimed_peer`.
    async fn create_tenant(
        db: &StorageDb,
        caller: Option<PeerId>,
        claimed_peer: &str,
    ) -> TenantInfo {
        let resp = call(
            db,
            caller,
            StorageOp::CreateTenant,
            None,
            &CreateTenantPayload {
                peer_id: claimed_peer.to_string(),
                capacity_limit_mb: 1024,
                display_name: None,
                vector_dimension: 4,
            },
        )
        .await;
        assert!(resp.ok, "create tenant: {:?}", resp.error);
        rmp_serde::from_slice(&resp.payload).unwrap()
    }

    async fn tenant_exists(db: &StorageDb, tid: Uuid) -> bool {
        TenantManager::new(db.clone())
            .get(tid)
            .await
            .unwrap()
            .is_some()
    }

    async fn vector_count(db: &StorageDb, tid: Uuid) -> i64 {
        TenantManager::new(db.clone())
            .stats(tid)
            .await
            .unwrap()
            .vector_count
    }

    fn seed_upload() -> UploadPayload {
        UploadPayload {
            vectors: vec![VectorEntry {
                id: 7,
                embedding: vec![1.0, 0.0, 0.0, 0.0],
            }],
        }
    }

    /// One row of the mutation-gate table. The tenant is always created by
    /// `peers[0]` (the transport caller); only the mutation's caller varies.
    struct GateCase {
        description: &'static str,
        op: StorageOp,
        /// Index into the peers cast; None = the daemon did not say.
        caller: Option<usize>,
        /// Upload one vector as the owner before the mutation (for
        /// DeleteVectors rows).
        seed: bool,
        /// What the tenant's payload claims its owner is (the corner rows:
        /// sometimes the attacker).
        claim_attacker: bool,
        expect_allowed: bool,
    }

    fn gate_cases() -> Vec<GateCase> {
        vec![
            // Positive: the owner may mutate its own tenant.
            GateCase {
                description: "owner deletes own tenant",
                op: StorageOp::DeleteTenant,
                caller: Some(0),
                seed: false,
                claim_attacker: false,
                expect_allowed: true,
            },
            GateCase {
                description: "owner uploads vectors",
                op: StorageOp::UploadVectors,
                caller: Some(0),
                seed: false,
                claim_attacker: false,
                expect_allowed: true,
            },
            GateCase {
                description: "owner deletes its vectors",
                op: StorageOp::DeleteVectors,
                caller: Some(0),
                seed: true,
                claim_attacker: false,
                expect_allowed: true,
            },
            // Negative: another peer may not.
            GateCase {
                description: "another peer's tenant delete is refused",
                op: StorageOp::DeleteTenant,
                caller: Some(1),
                seed: false,
                claim_attacker: false,
                expect_allowed: false,
            },
            GateCase {
                description: "another peer's upload is refused",
                op: StorageOp::UploadVectors,
                caller: Some(1),
                seed: false,
                claim_attacker: false,
                expect_allowed: false,
            },
            GateCase {
                description: "another peer's vector delete is refused",
                op: StorageOp::DeleteVectors,
                caller: Some(1),
                seed: true,
                claim_attacker: false,
                expect_allowed: false,
            },
            // Boundary: a caller the daemon did not name (empty bytes) is
            // nobody — no unattributable mutation may pass.
            GateCase {
                description: "unnamed caller's tenant delete is refused",
                op: StorageOp::DeleteTenant,
                caller: None,
                seed: false,
                claim_attacker: false,
                expect_allowed: false,
            },
            GateCase {
                description: "unnamed caller's upload is refused",
                op: StorageOp::UploadVectors,
                caller: None,
                seed: false,
                claim_attacker: false,
                expect_allowed: false,
            },
            // Corner: the attacker pre-claims ownership through the payload
            // (tenant created by peers[0] claiming peers[1]). The transport
            // caller, not the claim, decides.
            GateCase {
                description: "a payload-claimed owner is not the owner",
                op: StorageOp::DeleteTenant,
                caller: Some(1),
                seed: false,
                claim_attacker: true,
                expect_allowed: false,
            },
        ]
    }

    #[tokio::test]
    async fn ownership_gate_table() {
        let (tmp, db) = test_db();
        let peers: Vec<PeerId> = (0..2).map(|_| PeerId::random()).collect();
        let owner = peers[0];

        for case in gate_cases() {
            let claim = if case.claim_attacker {
                peers[1].to_base58()
            } else {
                "claimed-irrelevant".to_string()
            };
            let tenant = create_tenant(&db, Some(owner), &claim).await;
            let tid = tenant.tenant_id;
            let caller = case.caller.map(|i| peers[i]);

            if case.seed {
                let up = call(
                    &db,
                    Some(owner),
                    StorageOp::UploadVectors,
                    Some(tid),
                    &seed_upload(),
                )
                .await;
                assert!(up.ok, "{}: seed upload: {:?}", case.description, up.error);
            }

            let resp = match case.op {
                StorageOp::DeleteTenant => {
                    call(
                        &db,
                        caller,
                        StorageOp::DeleteTenant,
                        Some(tid),
                        &DeleteVectorsPayload { ids: vec![] },
                    )
                    .await
                }
                StorageOp::UploadVectors => {
                    call(
                        &db,
                        caller,
                        StorageOp::UploadVectors,
                        Some(tid),
                        &seed_upload(),
                    )
                    .await
                }
                StorageOp::DeleteVectors => {
                    call(
                        &db,
                        caller,
                        StorageOp::DeleteVectors,
                        Some(tid),
                        &DeleteVectorsPayload { ids: vec![7] },
                    )
                    .await
                }
                op => panic!("gate table: unexpected op {op:?}"),
            };

            let label = case.description;
            if case.expect_allowed {
                assert!(resp.ok, "{label}: refused: {:?}", resp.error);
            } else {
                assert!(!resp.ok, "{label}: was allowed");
                let err = resp.error.unwrap_or_default();
                assert!(err.contains("owner"), "{label}: {err:?} lacks 'owner'");
            }

            // The side effect matches: allowed mutations land, refused ones
            // change nothing.
            match case.op {
                StorageOp::DeleteTenant => {
                    let exists = tenant_exists(&db, tid).await;
                    assert_eq!(
                        exists, !case.expect_allowed,
                        "{label}: tenant existence {exists}"
                    );
                }
                StorageOp::UploadVectors => {
                    let n = vector_count(&db, tid).await;
                    let expect = if case.expect_allowed { 1 } else { 0 };
                    assert_eq!(n, expect, "{label}: vector count {n}");
                }
                StorageOp::DeleteVectors => {
                    let n = vector_count(&db, tid).await;
                    let expect = if case.expect_allowed { 0 } else { 1 };
                    assert_eq!(n, expect, "{label}: vector count {n}");
                }
                _ => unreachable!(),
            }
        }
        drop(tmp);
    }

    /// CreateTenant records the transport caller, never the client-asserted
    /// payload peer id (finding F-007).
    #[tokio::test]
    async fn create_tenant_records_the_transport_caller() {
        let (tmp, db) = test_db();
        let caller = PeerId::random();
        let attacker = PeerId::random();

        let info = create_tenant(&db, Some(caller), &attacker.to_base58()).await;
        assert_eq!(
            info.peer_id,
            caller.to_base58(),
            "the recorded owner must be the transport caller"
        );
        drop(tmp);
    }

    /// One row of the ListTenants visibility table.
    struct ListCase {
        description: &'static str,
        caller: Option<usize>,
        /// Which tenants the caller must see: indices into the creators cast.
        expect_seen: Vec<usize>,
        expect_ok: bool,
    }

    #[tokio::test]
    async fn list_tenants_visibility_table() {
        let (tmp, db) = test_db();
        let creators: Vec<PeerId> = (0..2).map(|_| PeerId::random()).collect();
        let mut tids = vec![];
        for c in &creators {
            let info = create_tenant(&db, Some(*c), "claimed-irrelevant").await;
            tids.push(info.tenant_id);
        }

        let cases = vec![
            // Positive: each peer sees its own tenant and not the other's.
            ListCase {
                description: "caller sees only its own tenants",
                caller: Some(0),
                expect_seen: vec![0],
                expect_ok: true,
            },
            ListCase {
                description: "the other caller sees only its own",
                caller: Some(1),
                expect_seen: vec![1],
                expect_ok: true,
            },
            // Boundary: an unnamed caller enumerates nothing — today
            // ListTenants hands the full roster to whoever asks.
            ListCase {
                description: "unnamed caller is refused",
                caller: None,
                expect_seen: vec![],
                expect_ok: false,
            },
        ];

        for case in cases {
            let resp = call(
                &db,
                case.caller.map(|i| creators[i]),
                StorageOp::ListTenants,
                None,
                &DeleteVectorsPayload { ids: vec![] },
            )
            .await;
            if case.expect_ok {
                assert!(resp.ok, "{}: {:?}", case.description, resp.error);
                let list: Vec<TenantInfo> = rmp_serde::from_slice(&resp.payload).unwrap();
                let seen: Vec<Uuid> = list.iter().map(|t| t.tenant_id).collect();
                let expect: Vec<Uuid> = case.expect_seen.iter().map(|i| tids[*i]).collect();
                assert_eq!(seen, expect, "{}", case.description);
            } else {
                assert!(!resp.ok, "{}: was allowed", case.description);
                let err = resp.error.unwrap_or_default();
                assert!(
                    err.contains("caller"),
                    "{}: {err:?} lacks 'caller'",
                    case.description
                );
            }
        }
        drop(tmp);
    }

    /// Reads stay open to any peer — the mesh-read model F-007 deliberately
    /// keeps. Guards against the gate ever reaching the read ops.
    #[tokio::test]
    async fn reads_stay_open_for_any_peer() {
        let (tmp, db) = test_db();
        let owner = PeerId::random();
        let other = PeerId::random();

        let tenant = create_tenant(&db, Some(owner), "claimed-irrelevant").await;
        let up = call(
            &db,
            Some(owner),
            StorageOp::UploadVectors,
            Some(tenant.tenant_id),
            &seed_upload(),
        )
        .await;
        assert!(up.ok, "seed upload: {:?}", up.error);

        let got = call(
            &db,
            Some(other),
            StorageOp::GetTenant,
            Some(tenant.tenant_id),
            &DeleteVectorsPayload { ids: vec![] },
        )
        .await;
        assert!(got.ok, "non-owner GetTenant: {:?}", got.error);

        let found = call(
            &db,
            Some(other),
            StorageOp::SearchVectors,
            Some(tenant.tenant_id),
            &SearchPayload {
                query: vec![1.0, 0.0, 0.0, 0.0],
                top_k: 1,
            },
        )
        .await;
        assert!(found.ok, "non-owner SearchVectors: {:?}", found.error);
        drop(tmp);
    }

    /// Pure-policy tables: the env parse, the owner comparison, and the two
    /// policy functions the gate consults.
    #[test]
    fn ownership_required_from_table() {
        let cases: Vec<(Option<&str>, bool)> = vec![
            (None, true),
            (Some("0"), false),
            (Some("false"), false),
            (Some("no"), false),
            (Some("1"), true),
            (Some(""), true),
            (Some("00"), true),
        ];
        for (var, expect) in cases {
            assert_eq!(
                ownership_required_from(var),
                expect,
                "ownership_required_from({var:?})"
            );
        }
    }

    #[tokio::test]
    async fn caller_owns_table() {
        let (tmp, db) = test_db();
        let owner = PeerId::random();
        let other = PeerId::random();
        let tenant = create_tenant(&db, Some(owner), "claimed-irrelevant").await;
        drop(tmp);

        let cases: Vec<(Option<PeerId>, bool)> = vec![
            (Some(owner), true),  // positive
            (Some(other), false), // negative
            (None, false),        // boundary: nobody owns by absence
        ];
        for (caller, expect) in cases {
            assert_eq!(
                caller_owns(caller.as_ref(), &tenant),
                expect,
                "caller_owns({caller:?})"
            );
        }
    }

    /// One row of the create-owner policy table.
    struct OwnerCase {
        description: &'static str,
        enforced: bool,
        caller: Option<PeerId>,
        /// `Ok(owner)` — the peer id recorded; `Err(())` — refused.
        expected: Result<String, ()>,
    }

    #[test]
    fn create_tenant_owner_policy_table() {
        let caller = PeerId::random();
        let cases = vec![
            // Positive: enforced, transport caller is recorded.
            OwnerCase {
                description: "enforced: the transport caller is recorded",
                enforced: true,
                caller: Some(caller),
                expected: Ok(caller.to_base58()),
            },
            // Negative: enforced, no caller to attribute.
            OwnerCase {
                description: "enforced, unnamed caller: refused",
                enforced: true,
                caller: None,
                expected: Err(()),
            },
            // Kill-switch: enforcement off, the claim is recorded as before.
            OwnerCase {
                description: "kill-switch: the claim is recorded",
                enforced: false,
                caller: Some(caller),
                expected: Ok("claimed".into()),
            },
            OwnerCase {
                description: "kill-switch, unnamed caller: the claim is recorded",
                enforced: false,
                caller: None,
                expected: Ok("claimed".into()),
            },
        ];
        for case in cases {
            let got = create_tenant_owner(case.enforced, case.caller.as_ref(), "claimed");
            match case.expected {
                Ok(owner) => assert_eq!(got.unwrap(), owner, "{}", case.description),
                Err(()) => assert!(got.is_err(), "{}: was allowed", case.description),
            }
        }
    }

    /// One row of the list-visibility policy table.
    struct VisibleCase {
        description: &'static str,
        enforced: bool,
        caller: Option<PeerId>,
        /// `Ok(ids)` — the tenants listed; `Err(())` — refused.
        expected: Result<Vec<Uuid>, ()>,
    }

    #[tokio::test]
    async fn visible_tenants_policy_table() {
        let (tmp, db) = test_db();
        let a = PeerId::random();
        let b = PeerId::random();
        let ta = create_tenant(&db, Some(a), "claimed-irrelevant").await;
        let tb = create_tenant(&db, Some(b), "claimed-irrelevant").await;
        let all = TenantManager::new(db.clone()).list().await.unwrap();
        assert_eq!(all.len(), 2);
        drop(tmp);

        let cases = vec![
            // Positive: each peer sees its own.
            VisibleCase {
                description: "enforced: the caller sees its own tenant",
                enforced: true,
                caller: Some(a),
                expected: Ok(vec![ta.tenant_id]),
            },
            VisibleCase {
                description: "enforced: the other peer sees its own tenant",
                enforced: true,
                caller: Some(b),
                expected: Ok(vec![tb.tenant_id]),
            },
            // Negative: an unnamed caller enumerates nothing.
            VisibleCase {
                description: "enforced, unnamed caller: refused",
                enforced: true,
                caller: None,
                expected: Err(()),
            },
            // Kill-switch: the full list goes out as before.
            VisibleCase {
                description: "kill-switch: the full list",
                enforced: false,
                caller: Some(a),
                expected: Ok(vec![ta.tenant_id, tb.tenant_id]),
            },
            VisibleCase {
                description: "kill-switch, unnamed caller: the full list",
                enforced: false,
                caller: None,
                expected: Ok(vec![ta.tenant_id, tb.tenant_id]),
            },
        ];
        for case in cases {
            let got = visible_tenants(case.enforced, all.clone(), case.caller.as_ref());
            match case.expected {
                Ok(expected) => {
                    let seen: Vec<Uuid> = got.unwrap().iter().map(|t| t.tenant_id).collect();
                    assert_eq!(seen, expected, "{}", case.description);
                }
                Err(()) => assert!(got.is_err(), "{}: was allowed", case.description),
            }
        }
    }

    /// The handler production registers decodes the caller the way the
    /// daemon sends it: `PeerId::to_bytes()` (pinned from the other side by
    /// `kwaai-p2p-daemon/tests/control_server.rs →
    /// a_socket_client_handler_is_told_the_caller`), empty when the caller
    /// was not named. Everything else in this module hands `dispatch` a
    /// ready-made `Option<PeerId>`; this row is the one that would catch the
    /// encoding drifting — a base58 string here, say, and every create is
    /// refused as "caller unknown" while the rest of the table stays green.
    /// Driven through `_with` so the row does not read the environment.
    #[tokio::test]
    async fn handler_decodes_the_caller_as_the_daemon_sends_it() {
        let (_tmp, db) = test_db();
        let handler = make_storage_rpc_handler_with(db.clone(), 100.0, "eve-server".into(), true);
        let create = |peer_id: &str| {
            rmp_serde::to_vec_named(&StorageRequest {
                op: StorageOp::CreateTenant,
                tenant_id: None,
                payload: rmp_serde::to_vec_named(&CreateTenantPayload {
                    peer_id: peer_id.to_string(),
                    capacity_limit_mb: 1024,
                    display_name: None,
                    vector_dimension: 4,
                })
                .unwrap(),
            })
            .unwrap()
        };
        let owner = PeerId::random();
        let outsider = PeerId::random();

        // Positive: the owner's bytes name the owner, and the tenant is theirs.
        let resp: StorageResponse = rmp_serde::from_slice(
            &handler(owner.to_bytes(), create("claimed-but-ignored"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(resp.ok, "{:?}", resp.error);
        let tenant: TenantInfo = rmp_serde::from_slice(&resp.payload).unwrap();
        assert_eq!(tenant.peer_id, owner.to_base58());

        // Negative: a base58 string is not the wire form; nobody is named.
        for (label, bytes) in [
            ("empty", Vec::new()),
            ("base58 text", owner.to_base58().into_bytes()),
            ("garbage", b"not a peer id".to_vec()),
        ] {
            let resp: StorageResponse =
                rmp_serde::from_slice(&handler(bytes, create("x")).await.unwrap()).unwrap();
            assert!(
                !resp.ok,
                "{label}: an unnamed caller must not create a tenant"
            );
            assert!(
                resp.error
                    .as_deref()
                    .unwrap_or("")
                    .contains("caller unknown"),
                "{label}: {:?}",
                resp.error
            );
        }

        // And the named owner is enforced on a mutation through the same path.
        let del = |tid: Uuid| {
            rmp_serde::to_vec_named(&StorageRequest {
                op: StorageOp::DeleteTenant,
                tenant_id: Some(tid.to_string()),
                payload: rmp_serde::to_vec_named(&DeleteVectorsPayload { ids: vec![] }).unwrap(),
            })
            .unwrap()
        };
        let refused: StorageResponse = rmp_serde::from_slice(
            &handler(outsider.to_bytes(), del(tenant.tenant_id))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!refused.ok, "the outsider's delete must be refused");
        let allowed: StorageResponse = rmp_serde::from_slice(
            &handler(owner.to_bytes(), del(tenant.tenant_id))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(allowed.ok, "the owner's delete: {:?}", allowed.error);
    }

    /// What the kill-switch does, so its doc comment is a tested claim:
    /// with enforcement off anyone can mutate, a tenant then created records
    /// the *claimed* owner, and that attribution outlasts turning the
    /// switch back on.
    #[tokio::test]
    async fn kill_switch_table() {
        let (_tmp, db) = test_db();
        let owner = PeerId::random();
        let other = PeerId::random();

        // Off: the claim is recorded, not the caller.
        let claimed = other.to_base58();
        let created = call_with_enforcement(
            &db,
            false,
            Some(owner),
            StorageOp::CreateTenant,
            None,
            &CreateTenantPayload {
                peer_id: claimed.clone(),
                capacity_limit_mb: 1024,
                display_name: None,
                vector_dimension: 4,
            },
        )
        .await;
        assert!(created.ok, "{:?}", created.error);
        let tenant: TenantInfo = rmp_serde::from_slice(&created.payload).unwrap();
        assert_eq!(tenant.peer_id, claimed);

        // Back on: that attribution outlasts the switch. The tenant is the
        // claimed peer's, not its creator's.
        let del = DeleteVectorsPayload { ids: vec![] };
        let creator = call(
            &db,
            Some(owner),
            StorageOp::DeleteTenant,
            Some(tenant.tenant_id),
            &del,
        )
        .await;
        assert!(
            !creator.ok,
            "after the switch returns, the creator no longer owns it"
        );
        let claimant = call(
            &db,
            Some(other),
            StorageOp::DeleteTenant,
            Some(tenant.tenant_id),
            &del,
        )
        .await;
        assert!(
            claimant.ok,
            "after the switch returns, the claimed peer does: {:?}",
            claimant.error
        );

        // Off: any caller may delete (the old behaviour).
        let second = call_with_enforcement(
            &db,
            false,
            Some(owner),
            StorageOp::CreateTenant,
            None,
            &CreateTenantPayload {
                peer_id: owner.to_base58(),
                capacity_limit_mb: 1024,
                display_name: None,
                vector_dimension: 4,
            },
        )
        .await;
        let second: TenantInfo = rmp_serde::from_slice(&second.payload).unwrap();
        let anyone = call_with_enforcement(
            &db,
            false,
            Some(PeerId::random()),
            StorageOp::DeleteTenant,
            Some(second.tenant_id),
            &del,
        )
        .await;
        assert!(
            anyone.ok,
            "kill-switch off, third party: {:?}",
            anyone.error
        );
    }
}
