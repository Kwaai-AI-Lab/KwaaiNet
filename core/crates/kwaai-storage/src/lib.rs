//! kwaai-storage — Multi-tenant vector storage fabric for KwaaiNet
//!
//! Each KwaaiNet node can act as an Eve (storage host), holding vectors for
//! multiple Bobs (data owners). The crate deliberately knows nothing about
//! encryption: vectors are opaque `Vec<f32>` of the tenant's declared dimension,
//! so a client that seals them before upload gets a host that cannot tell the
//! difference. This crate provides:
//!
//! - **Embedded HNSW storage** via hnsw_rs (pure Rust, no Docker/Postgres)
//! - **Persistent metadata** via SQLite in WAL mode (multi-process safe)
//! - **Tenant management** (create, list, delete, capacity enforcement)
//! - **REST API** for remote Bobs to upload/search vectors

pub mod api;
pub mod db;
pub mod tenant;
#[cfg(feature = "two-stage")]
pub mod two_stage;
pub mod vectors;

pub use api::{build_app, run_storage_api, run_storage_api_on};
pub use db::{StorageDb, TenantIndex};
pub use tenant::{TenantInfo, TenantManager, TenantStats};
pub use vectors::{SearchResult, VectorStore};
