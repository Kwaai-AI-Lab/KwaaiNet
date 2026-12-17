//! Configuration management for KwaaiNet
//!
//! Config file lives at `~/.kwaainet/config.yaml`.
//! On first run a default config is written and returned.

use crate::daemon::ShardManager;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tracing::{debug, info};

// ---------------------------------------------------------------------------
// Directory helpers
// ---------------------------------------------------------------------------

pub fn kwaainet_dir() -> PathBuf {
    if let Ok(home) = std::env::var("KWAAINET_HOME") {
        return PathBuf::from(home);
    }
    // Unit tests must never resolve to the developer's real ~/.kwaainet.
    //
    // `set_key` ends in `save()`, and several tests call it. With the real path
    // that serialises a `Default`-derived config straight over the live one,
    // silently deleting every key a default does not carry. On this machine
    // `cargo test` destroyed 23 registered knowledge bases, `inference_url`,
    // the storage block and the vpk settings — the KB data survived on disk,
    // but nothing referenced it any more.
    //
    // The sandbox is deliberately here rather than in the tests: a guard each
    // test has to remember is a guard that eventually gets forgotten, and the
    // failure is silent and off-target. `KWAAINET_HOME` still wins, so
    // integration tests that want a specific directory keep working.
    #[cfg(test)]
    {
        test_sandbox_dir()
    }
    #[cfg(not(test))]
    {
        dirs_home().join(".kwaainet")
    }
}

/// Per-process temp directory standing in for `~/.kwaainet` under `cargo test`.
#[cfg(test)]
fn test_sandbox_dir() -> PathBuf {
    use std::sync::OnceLock;
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("kwaainet-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir
    })
    .clone()
}

pub fn config_file() -> PathBuf {
    kwaainet_dir().join("config.yaml")
}

pub fn run_dir() -> PathBuf {
    kwaainet_dir().join("run")
}

pub fn log_dir() -> PathBuf {
    kwaainet_dir().join("logs")
}

pub fn log_file() -> PathBuf {
    log_dir().join("kwaainet.log")
}

fn dirs_home() -> PathBuf {
    dirs_sys::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

// ---------------------------------------------------------------------------
// Config structs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KwaaiNetConfig {
    #[serde(default = "default_model")]
    pub model: String,

    #[serde(default = "default_blocks")]
    pub blocks: u32,

    /// First transformer block this node serves (0-indexed). The node serves
    /// blocks `[start_block .. start_block + blocks)`.
    ///
    /// **Three states.** `Some(n)` pins the range — set by the operator or
    /// written back after an auto-assignment — and `None` means the node has
    /// never been given one, so `shard serve` may pick a gap to fill.
    ///
    /// It is an `Option` because `0` is a legitimate pinned value and was
    /// previously indistinguishable from "unset": the auto-assign condition
    /// consulted only the CLI flag, so a node with `start_block: 0` in its
    /// config was reassigned anyway and had its config overwritten. See #116.
    ///
    /// Read it through [`KwaaiNetConfig::start_block`], never directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_block: Option<u32>,

    /// Whether the `start_block` above was chosen by auto-assignment rather
    /// than by the operator.
    ///
    /// Both sources write the same field, so without this the two are
    /// indistinguishable — and they must not be treated alike. A recorded
    /// auto-assignment exists to keep the range stable across restarts (#124);
    /// an operator's pin is a statement that this node serves *that* range and
    /// the rebalancer must leave it alone. Collapsing the two would either
    /// disable rebalancing for every node that ever auto-assigned, or let the
    /// rebalancer move a node the operator placed deliberately.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub start_block_auto: bool,

    #[serde(default = "default_port")]
    pub port: u16,

    /// TCP port for the gRPC control surface. `None` means the default.
    /// `start --grpc-port` and `KWAAINET_GRPC_PORT` both outrank it per launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grpc_port: Option<u16>,

    #[serde(default = "default_true")]
    pub use_gpu: bool,

    #[serde(default = "default_log_level")]
    pub log_level: String,

    /// Inference API base URL used by RAG chat/query when no per-KB value is set.
    /// Point this at a remote kwaainet node (port 8080) or Ollama instance (port 11434)
    /// to offload LLM calls while keeping retrieval local.
    /// Example: kwaainet config set inference_url http://192.168.1.10:11434
    #[serde(
        default = "default_inference_url",
        skip_serializing_if = "is_default_inference_url"
    )]
    pub inference_url: String,

    #[serde(default)]
    pub public_name: Option<String>,

    #[serde(default)]
    pub public_ip: Option<String>,

    /// Public-side TCP port to advertise in the announce_addr derived from
    /// `public_ip`. When `None`, defaults to the listening `port`. Use this
    /// for port-forwarded deployments where the router maps an external port
    /// (e.g. 443 or 8443) to the node's internal listen port (e.g. 8080).
    /// Has no effect when `announce_addr` is set explicitly — that's a full
    /// multiaddr and carries its own port.
    #[serde(default)]
    pub public_port: Option<u16>,

    #[serde(default)]
    pub announce_addr: Option<String>,

    /// Override path to the persistent identity key file. When set, this
    /// libp2p-protobuf-encoded key is used instead of the default one at
    /// `~/.kwaainet/identity.key` (which is auto-generated as Ed25519).
    /// Used by bootstrap deployments to keep their existing RSA peer IDs.
    /// CLI: `--identity-key <path>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_key: Option<std::path::PathBuf>,

    #[serde(default)]
    pub no_relay: bool,

    #[serde(default = "default_peers")]
    pub initial_peers: Vec<String>,

    /// Multiaddrs of peers to pin as circuit relays.
    ///
    /// An **operator override**, empty by default. Relay candidates normally
    /// come from identify: any peer advertising
    /// `/libp2p/circuit/relay/0.2.0/hop` is one, which on the live network
    /// includes both bootstraps and every KwaaiNet node not run with
    /// `no_relay`. Set this to force traffic through specific known-good
    /// relays — a NAT-isolated test topology, or a deployment where one relay
    /// must be preferred. Pinned relays are tried before discovered ones.
    #[serde(default = "default_trusted_relays")]
    pub trusted_relays: Vec<String>,

    /// When true, pre-declare this node as private (`-forceReachabilityPrivate`)
    /// so AutoRelay activates immediately without waiting for AutoNAT probes.
    /// Side effect: AutoNAT can never *promote* the node to public, even if
    /// it actually is. Defaults to true so AutoRelay activates on start without
    /// waiting for AutoNAT probes (AutoNAT can falsely detect public reachability
    /// via NAT-PMP, preventing relay circuits from forming).
    #[serde(default = "default_force_private")]
    pub force_private: bool,

    /// Deprecated and ignored: the node always runs the
    /// in-process rust-libp2p stack. Kept only so an existing `config.yaml`
    /// carrying the key still parses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_p2p: Option<bool>,

    /// Ask the local gateway to map our listen port via UPnP/IGD
    /// (`-natPortMap`).
    ///
    /// On by default, which is the behaviour this replaces — the flag was
    /// previously passed unconditionally. Turning it off is how you get a
    /// genuinely NATed node without touching router settings, which makes the
    /// relay and hole-punch paths testable; it also lets an operator decline
    /// to have the node ask the router to open ports at all.
    ///
    /// Takes effect at startup, since the mapping is requested when the daemon
    /// launches. Changing it needs a restart.
    #[serde(default = "default_enable_upnp")]
    pub enable_upnp: bool,

    /// Find other nodes on the local network by mDNS and connect to them
    /// directly instead of through a relay. On by default; it opens no ports
    /// on the router. Applied at startup, so changing it needs a restart.
    #[serde(default = "default_true")]
    pub enable_mdns: bool,

    /// Listen on and dial QUIC as well as TCP. Off by default: some networks
    /// block or throttle UDP. Bound at startup, so changing it needs a
    /// restart.
    ///
    /// `None` until set explicitly, and never written while unset, so a
    /// change to the default reaches an existing `config.yaml`; read it
    /// through [`KwaaiNetConfig::quic`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_quic: Option<bool>,

    /// Whether to open IPv6 listeners: `auto`, `true` or `false`.
    ///
    /// `auto` binds `/ip6/::` when the host has an IPv6 loopback and runs
    /// IPv4-only when it does not or the bind is refused; `true` turns either
    /// into a startup error; `false` opens no v6 listener and drops v6
    /// addresses from the dial and announce sets. Bound at startup, so
    /// changing it needs a restart.
    #[serde(default)]
    pub ipv6: kwaai_p2p::Ipv6Mode,

    /// Reject IANA-reserved address space — RFC2544 `198.18/15`, the RFC5737
    /// documentation ranges, IPv6 unique-local `fc00::/7` and the v6
    /// documentation and benchmarking prefixes — the same way private ranges
    /// are rejected. On by default. Set `false` only on a network deliberately
    /// built on reserved space, where those addresses are the routable ones.
    /// Applied at startup, so changing it needs a restart.
    #[serde(default = "default_true")]
    pub only_global_ips: bool,
    /// Ceiling on simultaneously established connections, inbound and
    /// outbound, enforced by the swarm's connection-limits behaviour.
    ///
    /// Inbound is capped below this total so the node can always dial out;
    /// see `kwaai_p2p::behaviour` for the split. It bounds memory growth
    /// because idle connections are now held for ten minutes rather than
    /// thirty seconds, so nothing else does.
    ///
    /// The default suits a participating node. A bootstrap, which mostly
    /// receives connections rather than making them, wants several hundred to
    /// low thousands — sized against the memory the host can spare, roughly
    /// a megabyte per connection once buffers and per-peer state are counted.
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,

    /// Whether this node publishes DHT records *of its own* — its block range,
    /// `_petals.models`, `_kwaai.inference.nodes` and the VPK registry entry —
    /// and, symmetrically, the `state = -1` tombstone on shutdown.
    ///
    /// A bootstrap node should set this false: it stores and serves other
    /// peers' records without publishing any. Left true, it would appear on the
    /// map as an inference node offering zero blocks.
    ///
    /// This is about *publishing*, not *serving*. Serving — answering
    /// rpc_ping/rpc_store/rpc_find for other peers — is not configurable: every
    /// native node does it, and there is no record validation, so a served
    /// store accepts any key from any peer that can reach it. Validators are
    /// the control for that, not a config key.
    #[serde(default = "default_true")]
    pub announce_self: bool,

    /// Place and find DHT records on the **k peers nearest each record key**
    /// instead of fanning out to the configured bootstrap list.
    ///
    /// With this off (the default) the announce path stores every record on
    /// every entry in `initial_peers` and discovery reads them back from the
    /// same list — correct, but it makes those few addresses load-bearing: a
    /// node whose configured bootstraps are all gone cannot publish at all,
    /// however many other peers it is connected to.
    ///
    /// With it on, each record is placed on the [`Self::dht_replication`]
    /// peers whose hivemind DHTID (`SHA1(peer_id.to_bytes())`) is nearest the
    /// record's own DHTID by XOR — drawn from *every* peer we know a dialable
    /// address for, with the configured bootstraps demoted to ordinary
    /// candidates. Any reachable node then serves as a join point.
    ///
    /// Also gates the peer cache (`peer_cache.rs`), so an established node
    /// rejoins from remembered peers even when every configured peer is gone.
    ///
    #[serde(default)]
    pub decentralized_dht: bool,

    /// How many peers each record is placed on when
    /// [`Self::decentralized_dht`] is set.
    ///
    /// Placement attempts the nearest candidates in order and advances past
    /// failures until this many stores succeed, so it is a target rather than
    /// a quota — a smaller network simply stores everywhere. Ignored entirely
    /// when `decentralized_dht` is false.
    #[serde(default = "default_dht_replication")]
    pub dht_replication: usize,
    /// Announce `state=2` (ONLINE) even when no shard server is running.
    ///
    /// Off by default, and deliberately so. A node announces `state=1`
    /// (JOINING) until `shard serve` reports its model loaded, because
    /// `shard run` filters on `state==2`: a node claiming ONLINE without an
    /// `/kwaai/inference/1.0.0` handler gets dialled and fails the session
    /// with "protocols not supported".
    ///
    /// Turn it on only where that cannot happen — a topology test exercising
    /// NAT traversal, relays and hole punching, where no inference is served
    /// and no client will route to these nodes. It exists because such a
    /// topology otherwise shows every node as offline on the map, which
    /// obscures the connectivity it is there to test.
    #[serde(default)]
    pub announce_online_without_shard: bool,

    #[serde(default)]
    pub health_monitoring: HealthConfig,

    /// Canonical Hivemind DHT prefix for the selected model
    /// (e.g. "Llama-3-1-8B-Instruct-hf"), set from the network map.
    /// Used as the DHT key prefix when announcing blocks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_dht_prefix: Option<String>,

    /// HuggingFace repository URL for the selected model, set from the network map.
    /// Used in the _petals.models DHT registry entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_repository: Option<String>,

    // ── VPK (Virtual Private Knowledge) integration ──────────────────────────
    /// Whether this node hosts a local VPK service.
    /// When true, KwaaiNet polls the VPK health endpoint and advertises
    /// capability on the DHT. Defaults to false (opt-in).
    #[serde(default)]
    pub vpk_enabled: bool,

    /// VPK operating mode: "bob" (query-only), "eve" (storage), or "both".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vpk_mode: Option<String>,

    /// Local port for the VPK health-check and REST API (default: 7432).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vpk_local_port: Option<u16>,

    // ── Ollama supervision ────────────────────────────────────────────────────
    /// When true, kwaainet supervises Ollama: health-checks every 15 s and
    /// optionally spawns `ollama serve` on failure (if ollama is in PATH).
    /// Set via `kwaainet config set ollama_manage true`.
    #[serde(default)]
    pub ollama_manage: bool,

    /// Local port Ollama listens on (default: 11434).
    /// Used by the Ollama health watcher and ollama-proxy handler.
    #[serde(
        default = "default_ollama_port",
        skip_serializing_if = "is_default_ollama_port"
    )]
    pub ollama_port: u16,

    // ── Storage fabric (Eve role) ──────────────────────────────────────────────
    /// Local storage configuration for Eve role (multi-tenant vector DB).
    /// Set by `kwaainet storage init --pg-url <DSN>`. When present,
    /// `kwaainet start` also manages the storage API process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<StorageConfig>,

    /// Minimum number of independent IDENTIFY responses that must report the
    /// same address before it is accepted as confirmed (default: 2).
    #[serde(default = "default_identify_min_confirmations")]
    pub identify_min_confirmations: usize,

    /// How long to poll IDENTIFY for address confirmations, in seconds (default: 10).
    #[serde(default = "default_identify_timeout_secs")]
    pub identify_timeout_secs: u64,

    // ── Block rebalancing ─────────────────────────────────────────────────────
    /// Enable periodic block rebalancing (only active with `shard serve --auto`).
    /// When true, the shard server periodically checks DHT coverage and moves
    /// its blocks to fill gaps if its current range is well-covered by others.
    #[serde(default)]
    pub auto_rebalance: bool,

    /// How often to check coverage and potentially rebalance (seconds).
    #[serde(default = "default_rebalance_interval")]
    pub rebalance_interval_secs: u64,

    /// Minimum number of OTHER nodes that must cover our range before we will
    /// consider moving. Prevents moving when we are the sole coverage.
    #[serde(default = "default_rebalance_min_redundancy")]
    pub rebalance_min_redundancy: usize,

    // ── Peer reputation ──────────────────────────────────────────────────────
    /// Local peer reputation and trust scoring configuration.
    #[serde(default, skip_serializing_if = "reputation_config_is_default")]
    pub reputation: ReputationConfig,

    // ── Contribution policy ───────────────────────────────────────────────────
    /// Whether to auto-start storage and shard serving when the daemon starts.
    /// Defaults to true for both (opt-out model for insider builds).
    #[serde(default, skip_serializing_if = "contribute_config_is_default")]
    pub contribute: ContributeConfig,

    // ── Shard serving ─────────────────────────────────────────────────────────
    /// How the daemon's `shard serve` child serves blocks. A manual
    /// `shard serve --mlx` / `--force-blocks` overrides it for that run only.
    #[serde(default, skip_serializing_if = "shard_config_is_default")]
    pub shard: ShardConfig,

    /// Speech-to-text and text-to-speech served by the `media serve` child.
    #[serde(default, skip_serializing_if = "media_config_is_default")]
    pub media: MediaConfig,

    // ── RAG (Bob role) ────────────────────────────────────────────────────────
    /// Named RAG knowledge bases. Key = KB name (e.g. "default", "work", "research").
    /// Use `kwaainet rag init --kb <name>` to create additional KBs.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub rag_kbs: std::collections::HashMap<String, RagConfig>,

    /// Legacy single-KB config — kept for deserialization only; migrated to rag_kbs on first save.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rag: Option<RagConfig>,
}

fn reputation_config_is_default(r: &ReputationConfig) -> bool {
    r.enabled && r.max_observations_per_peer == 100
}

// ---------------------------------------------------------------------------
// Shard config
// ---------------------------------------------------------------------------

/// Which engine `shard serve` uses for blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShardBackend {
    /// Platform default: candle blocks. On macOS, MLX blocks when the build has
    /// MLX and the weights are local, else the whole model through Ollama (#117).
    #[default]
    Auto,
    /// candle blocks everywhere, macOS included (`--force-blocks`).
    Candle,
    /// MLX blocks on Apple Silicon; needs a `--features mlx` build (`--mlx`).
    Mlx,
}

impl std::str::FromStr for ShardBackend {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "candle" | "blocks" => Ok(Self::Candle),
            "mlx" => Ok(Self::Mlx),
            other => anyhow::bail!("shard.backend must be auto, candle or mlx, got '{other}'"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardConfig {
    #[serde(default)]
    pub backend: ShardBackend,
    #[serde(default, skip_serializing_if = "forward_chain_is_default")]
    pub forward_chain: ForwardChainConfig,
    /// Most tokens a run generates unless it names a length. Read per run,
    /// so a change applies to the next one. Read it through [`Self::max_tokens`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Seconds a served session's KV outlives its last step, at least
    /// [`MIN_KV_IDLE_SECS`]. Read it through [`Self::kv_limits`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_idle_secs: Option<u64>,
    /// Most sessions a served shard holds; past it the least recently used goes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_max_sessions: Option<u32>,
    /// How a pinned path uses this node's own shard. Read it through
    /// [`Self::local_route`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_route: Option<LocalRoute>,
    /// Serve synthetic blocks instead of a model (bed routing tests).
    #[cfg(feature = "synthetic")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthetic: Option<crate::synthetic::SyntheticConfig>,
}

/// The least `shard.kv_idle_secs` takes. A hop sits idle while the rest of
/// its path computes the run's step, as long as a hop deadline (300 s), so a
/// shorter idle limit could collect a session in the middle of its run.
pub const MIN_KV_IDLE_SECS: u64 = kwaai_inference::kv::EVICTION_GRACE_SECS;

/// A run's length when neither the run nor `shard.max_tokens` names one.
pub const DEFAULT_MAX_TOKENS: usize = 200;

impl ShardConfig {
    /// `shard.local_route`, [`LocalRoute::Prefer`] when unset.
    pub fn local_route(&self) -> LocalRoute {
        self.local_route.unwrap_or_default()
    }

    /// `shard.max_tokens`, or [`DEFAULT_MAX_TOKENS`] when unset or 0.
    pub fn max_tokens(&self) -> usize {
        self.max_tokens
            .filter(|&n| n > 0)
            .map_or(DEFAULT_MAX_TOKENS, |n| n as usize)
    }

    /// `shard.kv_idle_secs` and `shard.kv_max_sessions`, defaults where unset
    /// or 0. An idle limit below [`MIN_KV_IDLE_SECS`], as a hand-edited file
    /// may hold, is raised to it.
    pub fn kv_limits(&self) -> kwaai_inference::kv::KvLimits {
        let d = kwaai_inference::kv::KvLimits::default();
        kwaai_inference::kv::KvLimits {
            idle_secs: self
                .kv_idle_secs
                .filter(|&n| n > 0)
                .map_or(d.idle_secs, |n| n.max(MIN_KV_IDLE_SECS)),
            max_sessions: self
                .kv_max_sessions
                .filter(|&n| n > 0)
                .map_or(d.max_sessions, |n| n as usize),
        }
    }
}

/// How a pinned path uses this node's own shard (`shard.local_route`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LocalRoute {
    /// Never route through our own shard.
    Never,
    /// Our shard competes like any other peer.
    Neutral,
    /// Our shard wherever a complete path through it exists.
    #[default]
    Prefer,
    /// Our shard alone; fails unless its blocks cover the whole model. A
    /// whole-model Ollama server advertises no block range, so it does not.
    Only,
}

impl std::str::FromStr for LocalRoute {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "never" => Ok(Self::Never),
            "neutral" => Ok(Self::Neutral),
            "prefer" => Ok(Self::Prefer),
            "only" => Ok(Self::Only),
            other => anyhow::bail!(
                "shard.local_route must be never, neutral, prefer or only, got '{other}'"
            ),
        }
    }
}

fn shard_config_is_default(s: &ShardConfig) -> bool {
    *s == ShardConfig::default()
}

/// `media:` — every key optional; read through the accessors for defaults.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MediaConfig {
    /// Run the `media serve` child (builds with the `voice` feature only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Seconds without use before loaded models are dropped from memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_unload_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "media_stt_is_default")]
    pub stt: MediaSttConfig,
    #[serde(default, skip_serializing_if = "media_tts_is_default")]
    pub tts: MediaTtsConfig,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MediaSttConfig {
    /// Whisper model name, e.g. `base.en`, `small`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Vocabulary hint for whisper, e.g. names it would otherwise mishear.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vad_silence_ms: Option<u32>,
    /// 0 turns partial transcripts off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_interval_ms: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MediaTtsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<f32>,
    /// Speak the opening words before the first sentence is complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quick_start: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<bool>,
}

fn media_config_is_default(m: &MediaConfig) -> bool {
    *m == MediaConfig::default()
}
fn media_stt_is_default(m: &MediaSttConfig) -> bool {
    *m == MediaSttConfig::default()
}
fn media_tts_is_default(m: &MediaTtsConfig) -> bool {
    *m == MediaTtsConfig::default()
}

// Only the `media serve` worker reads most of these.
#[cfg_attr(not(voice), allow(dead_code))]
impl MediaConfig {
    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
    pub fn idle_unload_secs(&self) -> u64 {
        self.idle_unload_secs.unwrap_or(600)
    }
    pub fn stt_model(&self) -> &str {
        self.stt
            .model
            .as_deref()
            .unwrap_or(kwaai_media::models::DEFAULT_STT_MODEL)
    }
    pub fn stt_prompt(&self) -> &str {
        self.stt.prompt.as_deref().unwrap_or("KwaaiNet, Kwaai.")
    }
    /// Off by default: base.en is real-time on CPU, and the GPU is the shard's.
    pub fn stt_gpu(&self) -> bool {
        self.stt.gpu.unwrap_or(false)
    }
    pub fn vad_silence_ms(&self) -> u32 {
        self.stt.vad_silence_ms.unwrap_or(500)
    }
    pub fn partial_interval_ms(&self) -> u32 {
        self.stt.partial_interval_ms.unwrap_or(700)
    }
    pub fn tts_voice(&self) -> &str {
        self.tts
            .voice
            .as_deref()
            .unwrap_or(kwaai_media::models::DEFAULT_TTS_VOICE)
    }
    pub fn tts_quick_start(&self) -> bool {
        self.tts.quick_start.unwrap_or(false)
    }
    pub fn tts_gpu(&self) -> bool {
        self.tts.gpu.unwrap_or(true)
    }
}

/// `$KWAAINET_HOME/models/media`: STT and TTS model files.
pub fn media_models_dir() -> PathBuf {
    kwaainet_dir().join("models").join("media")
}

/// Forward-chain routing: a token step travels server to server and only the
/// last returns to the originator, instead of every hop returning to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ForwardChainConfig {
    /// Forward onward when another node's run asks. Off refuses, and that
    /// run falls back to star.
    pub serve: bool,
    /// Start forward chains for this node's own runs (`shard run --route`
    /// overrides). Off until the fleet has proved them.
    pub originate: bool,
}

impl Default for ForwardChainConfig {
    fn default() -> Self {
        Self {
            serve: true,
            originate: false,
        }
    }
}

fn forward_chain_is_default(f: &ForwardChainConfig) -> bool {
    *f == ForwardChainConfig::default()
}

// ---------------------------------------------------------------------------
// Contribute config
// ---------------------------------------------------------------------------

/// Controls whether this node automatically contributes storage and shard
/// serving when the daemon starts. Opt-out via `--no-contribute` or config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContributeConfig {
    /// Automatically start storage serving on daemon start (when storage is initialised).
    #[serde(default = "default_true")]
    pub storage: bool,

    /// Automatically start **experimental** block-shard serving on daemon start.
    ///
    /// **Opt-in, and deliberately three-state.** `Some(true)` serves blocks,
    /// `Some(false)` is an explicit refusal, and `None` means the operator has
    /// never chosen — which now resolves to [`DEFAULT_CONTRIBUTE_SHARDS`],
    /// i.e. off.
    ///
    /// This used to default to on. Block sharding runs on CPU and CUDA, but not
    /// on Apple Silicon (#117), where a node serving blocks runs
    /// ~20x slower than the same machine serving whole models through Ollama —
    /// so the opt-out default enrolled every Mac into the one path that makes
    /// the network worse. Turning contribution *off* by default would be the
    /// wrong reading of this change: whole-model serving over
    /// `/kwaai/ollama-proxy/1.0.0` is registered by the node itself and is
    /// unaffected, so a node with `shards: None` still contributes inference.
    ///
    /// It is an `Option` because flipping a plain `bool` default cannot
    /// distinguish "never chosen" from "explicitly set",
    /// so it would silently override operators who deliberately asked for
    /// sharding. Read it through [`ContributeConfig::shards`], never directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shards: Option<bool>,

    /// Automatically install updates when a new version is available (pre-v1.0 default: true).
    #[serde(default = "default_true")]
    pub auto_update: bool,
}

/// Block-shard serving is opt-in: experimental, and actively harmful on Metal.
pub const DEFAULT_CONTRIBUTE_SHARDS: bool = false;

impl ContributeConfig {
    /// Whether to serve block shards — the explicit choice if there is one,
    /// otherwise [`DEFAULT_CONTRIBUTE_SHARDS`].
    pub fn shards(&self) -> bool {
        self.shards.unwrap_or(DEFAULT_CONTRIBUTE_SHARDS)
    }

    /// True when the operator has said nothing about shard serving, so the
    /// opt-in default applies. Used to explain the change once at startup
    /// rather than silently dropping a node's block contribution.
    pub fn shards_unset(&self) -> bool {
        self.shards.is_none()
    }
}

impl Default for ContributeConfig {
    fn default() -> Self {
        Self {
            storage: true,
            shards: None,
            auto_update: true,
        }
    }
}

fn contribute_config_is_default(c: &ContributeConfig) -> bool {
    c.storage && c.shards.is_none() && c.auto_update
}

/// Resolved contribution policy. `start` applies `--shard` / `--no-contribute`
/// to the in-memory config before resolving this, so the policy takes no flag
/// arguments of its own.
pub struct ContributePolicy {
    pub storage: bool,
    pub shards: bool,
    pub auto_update: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,

    #[serde(default = "default_api_endpoint")]
    pub api_endpoint: String,

    #[serde(default = "default_check_interval")]
    pub check_interval: u64,

    #[serde(default = "default_request_timeout")]
    pub request_timeout: u64,

    #[serde(default = "default_failure_threshold")]
    pub failure_threshold: u32,

    #[serde(default)]
    pub reconnection: ReconnectionConfig,

    #[serde(default)]
    pub alerting: AlertingConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReconnectionConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,

    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,

    #[serde(default = "default_backoff_strategy")]
    pub backoff_strategy: String,

    #[serde(default = "default_initial_delay")]
    pub initial_delay: u64,

    #[serde(default = "default_max_delay")]
    pub max_delay: u64,

    #[serde(default = "default_backoff_multiplier")]
    pub backoff_multiplier: f64,

    #[serde(default = "default_true")]
    pub jitter: bool,

    #[serde(default = "default_jitter_factor")]
    pub jitter_factor: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AlertingConfig {
    #[serde(default)]
    pub enabled: bool,

    #[serde(default = "default_true")]
    pub on_disconnect: bool,

    #[serde(default = "default_true")]
    pub on_reconnect: bool,

    #[serde(default = "default_true")]
    pub on_critical: bool,

    #[serde(default)]
    pub webhook_url: Option<String>,

    #[serde(default)]
    pub email: Option<String>,
}

// ---------------------------------------------------------------------------
// Reputation config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReputationConfig {
    /// Enable local peer reputation tracking.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Maximum number of observations stored per peer (ring buffer).
    #[serde(default = "default_max_observations")]
    pub max_observations_per_peer: usize,
}

fn default_max_observations() -> usize {
    100
}

impl Default for ReputationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_observations_per_peer: default_max_observations(),
        }
    }
}

// RAG config (Bob role)
// ---------------------------------------------------------------------------

/// Configuration for the local RAG knowledge base.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RagConfig {
    /// UUID of the Eve tenant that holds the vector index for this KB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,

    /// Peer ID of the Eve node this KB is stored on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eve_peer_id: Option<String>,

    /// Ollama embedding model.
    #[serde(default = "default_embed_model")]
    pub embed_model: String,

    /// Dimensionality of the embedding vectors (determined at `rag init` time).
    #[serde(default = "default_embed_dim")]
    pub embed_dim: usize,

    /// Base URL of the shard inference API.
    #[serde(default = "default_inference_url")]
    pub inference_url: String,

    /// Base URL for embedding requests. Accepts `http://...` or `p2p://PEER_ID`.
    /// Defaults to `inference_url` when absent (same host for both).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embed_url: Option<String>,

    /// Number of context chunks to inject per request.
    #[serde(default = "default_top_k")]
    pub top_k: usize,

    /// When Eve is the local node, store its HTTP base URL here (e.g. "http://localhost:7432")
    /// so commands bypass the P2P dial-to-self restriction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_url: Option<String>,

    /// Directory for chunk metadata (text, doc index, sync state).
    /// Defaults to ~/.kwaainet/rag/. Set to an external drive path for large corpora.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rag_data_dir: Option<String>,
}

fn default_embed_model() -> String {
    "nomic-embed-text".to_string()
}

fn default_embed_dim() -> usize {
    768
}

fn default_inference_url() -> String {
    "http://localhost:11434".to_string()
}

fn is_default_inference_url(s: &str) -> bool {
    s == default_inference_url()
}

fn default_top_k() -> usize {
    5
}

impl RagConfig {
    /// Resolve the chunk-metadata directory: explicit config or ~/.kwaainet/rag/<name>.
    /// For the "default" KB the path is ~/.kwaainet/rag/ (backward-compatible).
    pub fn data_dir(&self) -> std::path::PathBuf {
        match &self.rag_data_dir {
            Some(p) => std::path::PathBuf::from(p),
            None => kwaainet_dir().join("rag"),
        }
    }

    /// Return the data dir scoped to a KB name (used by rag init for non-default KBs).
    /// The name is joined as a path, so callers check it with [`validate_kb_name`].
    pub fn default_data_dir_for(name: &str) -> std::path::PathBuf {
        if name == "default" {
            kwaainet_dir().join("rag")
        } else {
            kwaainet_dir().join("rag").join(name)
        }
    }
}

/// Longest KB name [`validate_kb_name`] accepts.
const KB_NAME_MAX_LEN: usize = 64;

/// Refuse a KB name that is not a plain directory name.
///
/// A new KB's data dir is `~/.kwaainet/rag/<name>`, so `../x` would land
/// outside it and `/tmp/x` would replace it outright (`Path::join` discards
/// the base for an absolute path). `all` is refused because `rag query --kb
/// all` means every KB.
pub fn validate_kb_name(name: &str) -> Result<()> {
    let plain = !name.is_empty()
        && name.len() <= KB_NAME_MAX_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !plain {
        anyhow::bail!(
            "invalid KB name {name:?}: use 1-{KB_NAME_MAX_LEN} letters, digits, '_' or '-'"
        );
    }
    if name == "all" {
        anyhow::bail!("invalid KB name \"all\": it means every KB in `rag query --kb all`");
    }
    Ok(())
}

impl Default for RagConfig {
    fn default() -> Self {
        Self {
            tenant_id: None,
            eve_peer_id: None,
            embed_model: default_embed_model(),
            embed_dim: default_embed_dim(),
            inference_url: default_inference_url(),
            top_k: default_top_k(),
            embed_url: None,
            storage_url: None,
            rag_data_dir: None,
        }
    }
}

// Storage config (Eve role)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    /// Directory where the embedded store (redb + HNSW indices) lives.
    /// Defaults to ~/.kwaainet/storage/.
    #[serde(default = "default_storage_dir")]
    pub data_dir: String,

    /// Maximum storage capacity to offer (GB).
    #[serde(default = "default_capacity_gb")]
    pub capacity_gb: f64,

    // Legacy fields — ignored on read, never written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub _legacy_pg_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub _legacy_data_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub _legacy_pg_port: Option<u16>,
}

fn default_storage_dir() -> String {
    kwaainet_dir()
        .join("storage")
        .to_string_lossy()
        .into_owned()
}

fn default_capacity_gb() -> f64 {
    5.0
}

// ---------------------------------------------------------------------------
// Default value functions (required by serde)
// ---------------------------------------------------------------------------

fn default_model() -> String {
    std::env::var("KWAAINET_MODEL").unwrap_or_else(|_| "unsloth/Llama-3.1-8B-Instruct".to_string())
}
fn default_blocks() -> u32 {
    std::env::var("KWAAINET_BLOCKS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8)
}
fn default_port() -> u16 {
    std::env::var("KWAAINET_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8080)
}
fn default_true() -> bool {
    true
}

/// Every read of config.yaml parses through here. It drops a leading UTF-8
/// BOM: PowerShell 5.1 and Notepad write one, and serde_yaml reports it as
/// "more than one document".
fn from_yaml<T: serde::de::DeserializeOwned>(text: &str) -> serde_yaml::Result<T> {
    serde_yaml::from_str(text.strip_prefix('\u{feff}').unwrap_or(text))
}

/// Returns true when the running binary is a pre-v1.0 build (major version == 0).
pub fn is_pre_release() -> bool {
    crate::updater::CURRENT_VERSION
        .split('.')
        .next()
        .and_then(|major| major.parse::<u32>().ok())
        .map(|major| major == 0)
        .unwrap_or(true)
}
fn default_log_level() -> String {
    std::env::var("KWAAINET_LOG_LEVEL").unwrap_or_else(|_| "info".to_string())
}
fn default_peers() -> Vec<String> {
    vec![
        "/dnsaddr/bootstrap.kwaai.ai/p2p/QmQhRuheeCLEsVD3RsnknM75gPDDqxAb8DhnWgro7KhaJc"
            .to_string(),
        "/dnsaddr/bootstrap.kwaai.ai/p2p/Qmd3A8N5aQBATe2SYvNikaeCS9CAKN4E86jdCPacZ6RZJY"
            .to_string(),
    ]
}

/// Bootstrap lists shipped by earlier releases, superseded by [`default_peers`].
const LEGACY_DEFAULT_PEERS: &[&[&str]] = &[&[
    "/dns/bootstrap-1.kwaai.ai/tcp/8000/p2p/QmQhRuheeCLEsVD3RsnknM75gPDDqxAb8DhnWgro7KhaJc",
    "/dns/bootstrap-2.kwaai.ai/tcp/8000/p2p/Qmd3A8N5aQBATe2SYvNikaeCS9CAKN4E86jdCPacZ6RZJY",
]];

/// Rewrite an untouched shipped bootstrap list to the current default.
///
/// `initial_peers` is written to every config.yaml, so a new `default_peers`
/// alone would never reach an existing install. Only an exact match is
/// rewritten: an operator's own peers — a sealed test bed's `198.18.0.x` among
/// them — must survive verbatim.
fn migrate_default_peers(peers: &mut Vec<String>) -> bool {
    let is_shipped_default = LEGACY_DEFAULT_PEERS.iter().any(|legacy| {
        legacy.len() == peers.len() && legacy.iter().all(|a| peers.iter().any(|p| p == a))
    });
    if !is_shipped_default {
        return false;
    }
    *peers = default_peers();
    true
}
/// No trusted relays by default — candidates come from identify hop discovery;
/// see the `trusted_relays` field.
fn default_trusted_relays() -> Vec<String> {
    Vec::new()
}
fn default_force_private() -> bool {
    true
}
/// Matches `kwaai_p2p::NetworkConfig::default()`, so making the knob
/// settable changes no node that does not set it.
fn default_max_connections() -> usize {
    100
}

fn default_enable_upnp() -> bool {
    true
}
fn default_api_endpoint() -> String {
    "https://map.kwaai.ai/api/v1/state".to_string()
}
fn default_ollama_port() -> u16 {
    11434
}
fn is_default_ollama_port(p: &u16) -> bool {
    *p == 11434
}
fn default_check_interval() -> u64 {
    60
}
fn default_request_timeout() -> u64 {
    10
}
fn default_failure_threshold() -> u32 {
    3
}
fn default_max_attempts() -> u32 {
    10
}
fn default_backoff_strategy() -> String {
    "exponential".to_string()
}
fn default_initial_delay() -> u64 {
    30
}
fn default_max_delay() -> u64 {
    1800
}
fn default_backoff_multiplier() -> f64 {
    2.0
}
fn default_jitter_factor() -> f64 {
    0.5
}
fn default_identify_min_confirmations() -> usize {
    2
}
fn default_identify_timeout_secs() -> u64 {
    45
}
fn default_rebalance_interval() -> u64 {
    300
}
fn default_rebalance_min_redundancy() -> usize {
    1
}

/// Replication factor for decentralized DHT placement.
///
/// Three is hivemind's own default `num_replicas` and the smallest count that
/// survives one peer leaving without the record depending on a single host.
fn default_dht_replication() -> usize {
    3
}

impl Default for KwaaiNetConfig {
    fn default() -> Self {
        Self {
            model: default_model(),
            blocks: default_blocks(),
            start_block: None,
            start_block_auto: false,
            port: default_port(),
            grpc_port: None,
            use_gpu: true,
            log_level: default_log_level(),
            inference_url: default_inference_url(),
            public_name: Some(format!(
                "{}-{}-{}",
                std::env::var("USER").unwrap_or_else(|_| "anonymous".to_string()),
                std::env::consts::OS,
                std::env::consts::ARCH,
            )),
            public_ip: None,
            public_port: None,
            announce_addr: None,
            identity_key: None,
            no_relay: false,
            initial_peers: default_peers(),
            trusted_relays: default_trusted_relays(),
            force_private: default_force_private(),
            native_p2p: None,
            enable_upnp: default_enable_upnp(),
            enable_mdns: true,
            enable_quic: None,
            ipv6: kwaai_p2p::Ipv6Mode::Auto,
            only_global_ips: true,
            max_connections: default_max_connections(),
            announce_self: true,
            decentralized_dht: false,
            dht_replication: default_dht_replication(),
            announce_online_without_shard: false,
            health_monitoring: HealthConfig::default(),
            model_dht_prefix: None,
            model_repository: None,
            ollama_manage: false,
            ollama_port: default_ollama_port(),
            vpk_enabled: false,
            vpk_mode: None,
            vpk_local_port: None,
            storage: None,
            identify_min_confirmations: default_identify_min_confirmations(),
            identify_timeout_secs: default_identify_timeout_secs(),
            auto_rebalance: false,
            rebalance_interval_secs: default_rebalance_interval(),
            rebalance_min_redundancy: default_rebalance_min_redundancy(),
            reputation: ReputationConfig::default(),
            contribute: ContributeConfig::default(),
            shard: ShardConfig::default(),
            media: MediaConfig::default(),
            rag_kbs: std::collections::HashMap::new(),
            rag: None,
        }
    }
}

impl Default for HealthConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            api_endpoint: default_api_endpoint(),
            check_interval: default_check_interval(),
            request_timeout: default_request_timeout(),
            failure_threshold: default_failure_threshold(),
            reconnection: ReconnectionConfig::default(),
            alerting: AlertingConfig::default(),
        }
    }
}

impl Default for ReconnectionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_attempts: default_max_attempts(),
            backoff_strategy: default_backoff_strategy(),
            initial_delay: default_initial_delay(),
            max_delay: default_max_delay(),
            backoff_multiplier: default_backoff_multiplier(),
            jitter: true,
            jitter_factor: default_jitter_factor(),
        }
    }
}

// ---------------------------------------------------------------------------
// Load / save
// ---------------------------------------------------------------------------

impl KwaaiNetConfig {
    /// The block this node starts serving at — the pinned value if there is
    /// one, otherwise 0.
    pub fn start_block(&self) -> u32 {
        self.start_block.unwrap_or(0)
    }

    /// True when a range has been pinned, by the operator or by a previous
    /// auto-assignment. `shard serve` must not reassign a pinned node: doing so
    /// was #116, which silently overwrote an operator's configured range.
    pub fn start_block_pinned(&self) -> bool {
        self.start_block.is_some()
    }

    /// True only when the *operator* pinned the range — not when it was
    /// recorded by auto-assignment.
    ///
    /// This is the rebalancer's gate. [`Self::start_block_pinned`] answers a
    /// different question ("is there a range to reuse at startup?") and
    /// deliberately treats both sources alike; using it here would stop
    /// rebalancing any node that had ever auto-assigned, since #124 records
    /// every assignment.
    pub fn start_block_user_pinned(&self) -> bool {
        self.start_block.is_some() && !self.start_block_auto
    }

    /// The IPv6 mode this build can honour.
    ///
    /// Always read it through here — a binary compiled without the `ipv6`
    /// feature reports `false` however the config key is written.
    pub fn ipv6(&self) -> kwaai_p2p::Ipv6Mode {
        self.ipv6.effective()
    }

    /// The `state` field for a DHT announcement: `2` ONLINE, `1` JOINING.
    ///
    /// Not-serving is `1`, not `0`: petals' enum is `OFFLINE = 0, JOINING = 1,
    /// ONLINE = 2`, and a node reaching this code is up and announcing, so `0`
    /// (which the map rendered as "offline", indistinguishable from the `-1`
    /// departure tombstone) was a lie about a healthy node.
    ///
    /// Every consumer that survives the native migration filters on `== 2`. The
    /// one that read this as a threshold — a python petals server's
    /// `block_selection`, counting everything `>= JOINING` — would weigh a node
    /// that may never load a shard; it matters again only if a
    /// `petals.cli.run_server` ever rejoins the swarm.
    ///
    /// ONLINE means "this node will serve inference", not merely "this node is
    /// up" — `shard run` filters on `state == 2`, so a node that claims it
    /// without anything to serve gets dialled and fails the session with
    /// "protocols not supported".
    ///
    /// There are **two** ways to have something to serve, and gating on the
    /// block shard alone hid the second one: an Apple-silicon node serves whole
    /// models over `/kwaai/ollama-proxy/1.0.0` and deliberately loads no block
    /// shard (Metal decode is unviable — see the stopgap in `shard_cmd`). Those
    /// nodes announced JOINING for as long as they ran, which put them off the
    /// map and, worse, out of `shard run`'s candidate set while they were
    /// serving perfectly well.
    ///
    /// `announce_online_without_shard` overrides the gate entirely for topology
    /// tests, which serve no inference and would otherwise show every node as
    /// offline on the map — hiding the connectivity they exist to exercise.
    ///
    /// Lives beside the flag it reads, so every announce path agrees on what
    /// ONLINE means.
    pub fn announce_state() -> i32 {
        if ShardManager::shard_is_ready() || ShardManager::whole_model_is_ready() {
            return 2;
        }
        match Self::load_or_create() {
            Ok(cfg) if cfg.announce_online_without_shard => 2,
            _ => 1,
        }
    }

    /// Whether a block shard is mid-load: `shard serve` is alive but has not
    /// written its ready sentinel. Both this and "up, serving nothing" announce
    /// JOINING, and only the node can tell them apart — so it says which, and
    /// the map stops implying progress that may never come. A Mac's shard
    /// process serves a whole model and never writes the block sentinel.
    pub fn announce_shard_loading() -> bool {
        !ShardManager::shard_is_ready()
            && !ShardManager::whole_model_is_ready()
            && ShardManager::new().is_running()
    }

    /// Re-read config.yaml before a save so writes by other processes are kept;
    /// falls back to `self` if the file cannot be read.
    pub fn reloaded(&self) -> Self {
        Self::load_or_create().unwrap_or_else(|_| self.clone())
    }

    /// Effective `enable_quic`: the explicit setting, else the swarm default.
    pub fn quic(&self) -> bool {
        self.enable_quic
            .unwrap_or(kwaai_p2p::config::DEFAULT_ENABLE_QUIC)
    }

    /// `log_level` from the config file, without creating the file or
    /// parsing the rest of it. Read before logging is initialised, so it
    /// must not fail, create or log anything.
    pub fn peek_log_level() -> Option<String> {
        #[derive(Deserialize)]
        struct LogLevelOnly {
            log_level: Option<String>,
        }
        let text = std::fs::read_to_string(config_file()).ok()?;
        from_yaml::<LogLevelOnly>(&text).ok()?.log_level
    }

    /// Load config from `~/.kwaainet/config.yaml`, creating it with defaults if absent.
    pub fn load_or_create() -> Result<Self> {
        let cfg_file = config_file();
        std::fs::create_dir_all(cfg_file.parent().unwrap())?;

        if cfg_file.exists() {
            let text = std::fs::read_to_string(&cfg_file)
                .with_context(|| format!("reading {}", cfg_file.display()))?;
            let mut cfg: KwaaiNetConfig =
                from_yaml(&text).with_context(|| format!("parsing {}", cfg_file.display()))?;
            // Map-derived fields are only valid for the model that was active when
            // the map was consulted. If the configured model is an explicit HF path,
            // clear them so node.rs derives the correct values from the model name.
            if cfg.model.contains('/') {
                cfg.model_dht_prefix = None;
                cfg.model_repository = None;
            }
            if migrate_default_peers(&mut cfg.initial_peers) {
                info!("initial_peers migrated to the /dnsaddr bootstrap list");
                let _ = cfg.save();
            }
            debug!("Loaded config from {}", cfg_file.display());
            Ok(cfg)
        } else {
            let cfg = KwaaiNetConfig::default();
            cfg.save()?;
            info!("Created default config at {}", cfg_file.display());
            Ok(cfg)
        }
    }

    /// Persist the current config to disk, migrating legacy `rag:` to `rag_kbs` first.
    pub fn save(&self) -> Result<()> {
        let cfg_file = config_file();
        std::fs::create_dir_all(cfg_file.parent().unwrap())?;
        // Migrate legacy single-KB entry to rag_kbs before serializing.
        let mut out = self.clone();
        if let Some(legacy) = out.rag.take() {
            out.rag_kbs.entry("default".to_string()).or_insert(legacy);
        }
        let text = serde_yaml::to_string(&out).context("serializing config")?;
        std::fs::write(&cfg_file, text)
            .with_context(|| format!("writing {}", cfg_file.display()))?;
        debug!("Saved config to {}", cfg_file.display());
        Ok(())
    }

    /// Get the RAG config for the given KB name, falling back to the legacy `rag` field.
    pub fn get_rag_kb(&self, name: &str) -> Option<&RagConfig> {
        if let Some(kb) = self.rag_kbs.get(name) {
            return Some(kb);
        }
        // Legacy compat: single-KB config before named KBs were introduced.
        if name == "default" {
            return self.rag.as_ref();
        }
        None
    }

    /// Set (insert or replace) the RAG config for a named KB.
    pub fn set_rag_kb(&mut self, name: &str, cfg: RagConfig) {
        // Ensure legacy field is cleared — everything lives in rag_kbs now.
        if name == "default" {
            self.rag = None;
        }
        self.rag_kbs.insert(name.to_string(), cfg);
    }

    /// Remove a KB by name. Returns the removed config if it existed.
    pub fn remove_rag_kb(&mut self, name: &str) -> Option<RagConfig> {
        let from_map = self.rag_kbs.remove(name);
        if name == "default" && from_map.is_none() {
            return self.rag.take();
        }
        from_map
    }

    /// List all KB names, including the legacy "default" entry if present.
    pub fn rag_kb_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.rag_kbs.keys().cloned().collect();
        if self.rag.is_some() && !names.contains(&"default".to_string()) {
            names.insert(0, "default".to_string());
        }
        names.sort();
        names
    }

    /// Return the effective DHT prefix for this node's model.
    ///
    /// Uses the canonical prefix set by the map API when available.
    /// Falls back to deriving it from the model name using Petals conventions:
    /// `"org/Model-Name.1B"` → `"Model-Name-1B"` (basename only, dots to dashes).
    ///
    /// This is the single source of truth — both `node.rs` and `shard_cmd.rs`
    /// call this so they always agree on the DHT key.
    pub fn effective_dht_prefix(&self) -> String {
        if let Some(ref p) = self.model_dht_prefix {
            return p.clone();
        }
        let base = self.model.split('/').next_back().unwrap_or(&self.model);
        base.replace('.', "-")
    }

    /// Total transformer blocks in the full model.
    ///
    /// Reads `num_hidden_layers` from the model's `config.json` when the
    /// snapshot is available locally. Falls back to a name-based heuristic
    /// (32 / 40 / 80) when the model has not been downloaded yet.
    ///
    /// Read through [`kwaai_inference::hf_flat_config`]: a Gemma-4 nests
    /// `num_hidden_layers` under `text_config`, so a top-level read saw
    /// nothing and fell through to the heuristic — reporting **32** for a
    /// 35-layer model. The node then advertised a block range three short of
    /// the weights, and no amount of peer coverage could ever close it: blocks
    /// 32-34 had no owner. Every nested-config model reported its layer count
    /// wrong to the network.
    pub fn model_total_blocks(&self) -> i32 {
        // The same shape `serve_config` serves, block or no block.
        #[cfg(feature = "synthetic")]
        if crate::synthetic::is_synthetic_model(&self.model) {
            return self
                .shard
                .synthetic
                .clone()
                .unwrap_or_default()
                .total_blocks as i32;
        }
        if let Ok(model_dir) = crate::hf::resolve_snapshot(&self.model) {
            let config_path = model_dir.join("config.json");
            if let Ok(s) = std::fs::read_to_string(&config_path) {
                if let Ok(v) = kwaai_inference::hf_flat_config(&s) {
                    if let Some(n) = v["num_hidden_layers"].as_i64() {
                        return n as i32;
                    }
                }
            }
        }
        // Fallback: name heuristic when model is not yet downloaded.
        let m = self.model.to_lowercase();
        if m.contains("70b") {
            80
        } else if m.contains("13b") {
            40
        } else {
            32
        }
    }

    /// Effective last block (exclusive) this node serves, clamped to the
    /// total number of transformer blocks in the model.
    ///
    /// Prevents `end_block = start_block + blocks` from exceeding the model
    /// size when the operator sets a large `blocks` value.
    pub fn effective_end_block(&self) -> u32 {
        let total = self.model_total_blocks() as u32;
        (self.start_block() + self.blocks).min(total)
    }

    /// Resolve the effective contribution policy from the config alone.
    pub fn contribute_policy(&self) -> ContributePolicy {
        ContributePolicy {
            storage: self.contribute.storage,
            shards: self.contribute.shards(),
            auto_update: self.contribute.auto_update && is_pre_release(),
        }
    }

    /// Set a top-level key by name (string value coerced to the right type).
    ///
    /// **Mutates only — the caller persists.** This used to end in `save()`,
    /// which made a setter perform disk I/O: every caller wrote the whole
    /// config to `~/.kwaainet/config.yaml` as a side effect of assigning one
    /// field. Unit tests calling `set_key` on a `KwaaiNetConfig::default()`
    /// therefore serialised an empty config over the developer's real one,
    /// destroying every key a default does not carry — on one machine, 23
    /// registered knowledge bases, `inference_url`, the storage block and the
    /// vpk settings.
    ///
    /// Separating the two also lets a caller validate several keys before
    /// committing any of them, which the implicit save made impossible.
    pub fn set_key(&mut self, key: &str, value: &str) -> Result<()> {
        match key {
            "model" => self.model = value.to_string(),
            "blocks" => self.blocks = value.parse().context("blocks must be a number")?,
            "port" => self.port = value.parse().context("port must be a number")?,
            "grpc_port" => {
                self.grpc_port = Some(value.parse().context("grpc_port must be a port number")?)
            }
            "shard.backend" => self.shard.backend = value.parse()?,
            "shard.local_route" => self.shard.local_route = Some(value.parse()?),
            "shard.forward_chain.serve" => self.shard.forward_chain.serve = parse_bool(value)?,
            "shard.forward_chain.originate" => {
                self.shard.forward_chain.originate = parse_bool(value)?
            }
            "shard.max_tokens" => {
                let n: u32 = value
                    .parse()
                    .ok()
                    .filter(|&n| n > 0)
                    .context("shard.max_tokens must be a whole number of at least 1")?;
                self.shard.max_tokens = Some(n)
            }
            "shard.kv_idle_secs" => {
                let n: u64 = value
                    .parse()
                    .ok()
                    .filter(|&n| n >= MIN_KV_IDLE_SECS)
                    .with_context(|| {
                        format!(
                            "shard.kv_idle_secs must be a whole number of at least {MIN_KV_IDLE_SECS} \
                             (a hop deadline: a session is idle while the rest of its path computes)"
                        )
                    })?;
                self.shard.kv_idle_secs = Some(n)
            }
            "shard.kv_max_sessions" => {
                let n: u32 = value
                    .parse()
                    .ok()
                    .filter(|&n| n > 0)
                    .context("shard.kv_max_sessions must be a whole number of at least 1")?;
                self.shard.kv_max_sessions = Some(n)
            }
            "media.enabled" => self.media.enabled = Some(parse_bool(value)?),
            "media.idle_unload_secs" => {
                self.media.idle_unload_secs = Some(
                    value
                        .parse()
                        .context("media.idle_unload_secs must be a number")?,
                )
            }
            "media.stt.model" => {
                // Validates the name the same way the worker will use it.
                kwaai_media::models::ModelSet::new("").whisper_path(value)?;
                self.media.stt.model = Some(value.to_string())
            }
            "media.stt.language" => self.media.stt.language = Some(value.to_string()),
            "media.stt.prompt" => self.media.stt.prompt = Some(value.to_string()),
            "media.stt.gpu" => self.media.stt.gpu = Some(parse_bool(value)?),
            "media.stt.vad_silence_ms" => {
                let n: u32 = value
                    .parse()
                    .ok()
                    .filter(|n| (100..=5000).contains(n))
                    .context("media.stt.vad_silence_ms must be 100 to 5000")?;
                self.media.stt.vad_silence_ms = Some(n)
            }
            "media.stt.partial_interval_ms" => {
                self.media.stt.partial_interval_ms = Some(
                    value
                        .parse()
                        .context("media.stt.partial_interval_ms must be a number (0 = off)")?,
                )
            }
            "media.tts.voice" => {
                kwaai_media::models::ModelSet::new("").tts_files(value)?;
                self.media.tts.voice = Some(value.to_string())
            }
            "media.tts.speed" => {
                let x: f32 = value
                    .parse()
                    .ok()
                    .filter(|x| (0.5..=2.0).contains(x))
                    .context("media.tts.speed must be 0.5 to 2.0")?;
                self.media.tts.speed = Some(x)
            }
            "media.tts.quick_start" => self.media.tts.quick_start = Some(parse_bool(value)?),
            "media.tts.gpu" => self.media.tts.gpu = Some(parse_bool(value)?),
            "use_gpu" => self.use_gpu = parse_bool(value)?,
            "log_level" => {
                self.log_level = parse_log_level(value)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "log_level must be one of {}, got '{}'",
                            LOG_LEVELS.join(", "),
                            value
                        )
                    })?
                    .to_string()
            }
            "public_name" => self.public_name = Some(value.to_string()),
            "public_ip" => self.public_ip = Some(value.to_string()),
            "public_port" => {
                self.public_port = Some(value.parse().map_err(|_| {
                    anyhow::anyhow!("public_port must be a positive integer between 1 and 65535")
                })?)
            }
            "announce_addr" => self.announce_addr = Some(value.to_string()),
            "no_relay" => self.no_relay = parse_bool(value)?,
            "native_p2p" => {
                anyhow::bail!("native_p2p is no longer configurable — the node always runs the in-process p2p stack")
            }
            "announce_self" => self.announce_self = parse_bool(value)?,
            "enable_upnp" => self.enable_upnp = parse_bool(value)?,
            "enable_mdns" => self.enable_mdns = parse_bool(value)?,
            "enable_quic" => self.enable_quic = Some(parse_bool(value)?),
            "ipv6" => self.ipv6 = value.parse().map_err(|e| anyhow::anyhow!("ipv6: {e}"))?,
            "only_global_ips" => self.only_global_ips = parse_bool(value)?,
            "max_connections" => {
                let n: usize = value
                    .parse()
                    .map_err(|_| anyhow::anyhow!("max_connections must be a positive integer"))?;
                // Below the bootstraps plus a relay reservation the node cannot
                // hold the connections it needs to stay reachable.
                if n < 8 {
                    anyhow::bail!("max_connections must be at least 8");
                }
                self.max_connections = n;
            }
            "decentralized_dht" => self.decentralized_dht = parse_bool(value)?,
            "dht_replication" => {
                let k: usize = value
                    .parse()
                    .map_err(|_| anyhow::anyhow!("dht_replication must be a positive integer"))?;
                if k == 0 {
                    anyhow::bail!("dht_replication must be at least 1");
                }
                self.dht_replication = k;
            }
            "announce_online_without_shard" => {
                self.announce_online_without_shard = parse_bool(value)?
            }
            "start_block" => {
                self.start_block =
                    Some(value.parse().map_err(|_| {
                        anyhow::anyhow!("start_block must be a non-negative integer")
                    })?);
                // Set by hand, so the rebalancer must not move this node.
                self.start_block_auto = false;
            }
            "auto_rebalance" => self.auto_rebalance = parse_bool(value)?,
            "rebalance_interval_secs" => {
                self.rebalance_interval_secs = value.parse().map_err(|_| {
                    anyhow::anyhow!("rebalance_interval_secs must be a positive integer")
                })?
            }
            "rebalance_min_redundancy" => {
                self.rebalance_min_redundancy = value.parse().map_err(|_| {
                    anyhow::anyhow!("rebalance_min_redundancy must be a positive integer")
                })?
            }
            "inference_url" => self.inference_url = value.to_string(),
            "contribute.storage" => self.contribute.storage = parse_bool(value)?,
            "contribute.shards" => self.contribute.shards = Some(parse_bool(value)?),
            "contribute.auto_update" => self.contribute.auto_update = parse_bool(value)?,
            "identify_min_confirmations" => {
                self.identify_min_confirmations = value.parse().map_err(|_| {
                    anyhow::anyhow!("identify_min_confirmations must be a positive integer")
                })?
            }
            "identify_timeout_secs" => {
                self.identify_timeout_secs = value.parse().map_err(|_| {
                    anyhow::anyhow!("identify_timeout_secs must be a positive integer")
                })?
            }
            _ => anyhow::bail!(
                "Unknown config key '{}'. Run `kwaainet config set --help` to see valid keys.",
                key
            ),
        }
        Ok(())
    }
}

/// Accepted `log_level` values, least to most verbose.
pub const LOG_LEVELS: [&str; 6] = ["off", "error", "warn", "info", "debug", "trace"];

/// The canonical name for a `log_level` value, or None if it is not one.
pub fn parse_log_level(s: &str) -> Option<&'static str> {
    let s = s.trim();
    LOG_LEVELS
        .iter()
        .copied()
        .find(|l| l.eq_ignore_ascii_case(s))
}

fn parse_bool(s: &str) -> Result<bool> {
    match s.to_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => anyhow::bail!("Expected true/false, got {}", s),
    }
}

mod dirs_sys {
    use std::path::PathBuf;
    pub fn home_dir() -> Option<PathBuf> {
        dirs::home_dir()
    }
}

#[cfg(test)]
mod start_block_pinning {
    use super::*;

    // #116: a node with a configured range was reassigned anyway, and its
    // config overwritten, because the auto-assign condition consulted only the
    // CLI flag. `0` is a legitimate pinned value, so the field has to be
    // three-state for "configured 0" to differ from "never set".

    #[test]
    fn a_fresh_config_pins_nothing() {
        let cfg = KwaaiNetConfig::default();
        assert_eq!(cfg.start_block, None);
        assert!(!cfg.start_block_pinned(), "a fresh node may auto-assign");
        assert_eq!(cfg.start_block(), 0, "but still reads as 0");
    }

    #[test]
    fn zero_is_a_real_pin_not_an_absence() {
        // The heart of #116. Serving from block 0 is the most common explicit
        // choice — a full-model node — and it must not read as "unset".
        let cfg = KwaaiNetConfig {
            start_block: Some(0),
            ..Default::default()
        };
        assert!(
            cfg.start_block_pinned(),
            "start_block: 0 is a choice, not a default"
        );
        assert_eq!(cfg.start_block(), 0);
    }

    #[test]
    fn set_records_a_pin() {
        let mut cfg = KwaaiNetConfig::default();
        cfg.set_key("start_block", "0").expect("set");
        assert_eq!(
            cfg.start_block,
            Some(0),
            "`config set start_block 0` must pin"
        );
        cfg.set_key("start_block", "8").expect("set");
        assert_eq!(cfg.start_block, Some(8));
    }

    #[test]
    fn an_unpinned_node_is_not_serialised() {
        // Otherwise merely starting once would pin a range nobody chose.
        let cfg = KwaaiNetConfig::default();
        let y = serde_yaml::to_string(&cfg).expect("serialise");
        assert!(
            !y.contains("start_block"),
            "an unmade choice must not be written:\n{y}"
        );
    }

    #[test]
    fn a_pin_round_trips_through_yaml() {
        let cfg = KwaaiNetConfig {
            start_block: Some(0),
            blocks: 32,
            ..Default::default()
        };
        let y = serde_yaml::to_string(&cfg).expect("serialise");
        assert!(y.contains("start_block: 0"), "a pin must persist:\n{y}");
        let back: KwaaiNetConfig = serde_yaml::from_str(&y).expect("round trip");
        assert_eq!(back.start_block, Some(0));
        assert!(back.start_block_pinned());
    }

    #[test]
    fn end_block_is_computed_from_the_effective_start() {
        let cfg = KwaaiNetConfig {
            start_block: Some(8),
            blocks: 8,
            ..Default::default()
        };
        assert_eq!(cfg.effective_end_block(), 16);
        let unpinned = KwaaiNetConfig {
            start_block: None,
            blocks: 8,
            ..Default::default()
        };
        assert_eq!(unpinned.effective_end_block(), 8, "unset starts at 0");
    }
}

#[cfg(test)]
mod enable_quic_default {
    use super::*;

    /// A v0.6.8 install wrote the key with the old default; an explicit
    /// value stays explicit rather than being second-guessed.
    #[test]
    fn a_config_that_pinned_quic_off_stays_off() {
        let cfg: KwaaiNetConfig =
            serde_yaml::from_str("port: 8080\nenable_quic: false\n").expect("0.6.8 config parses");
        assert_eq!(cfg.enable_quic, Some(false));
        assert!(!cfg.quic());
    }

    /// A config that never set the key follows the current default.
    #[test]
    fn a_config_without_the_key_takes_the_swarm_default() {
        let cfg: KwaaiNetConfig = serde_yaml::from_str("port: 8080\n").expect("config parses");
        assert_eq!(cfg.enable_quic, None);
        assert_eq!(cfg.quic(), kwaai_p2p::config::DEFAULT_ENABLE_QUIC);
        assert_eq!(cfg.quic(), kwaai_p2p::NetworkConfig::default().enable_quic);
    }

    /// `save()` must not pin the default, or the next flip is a no-op again.
    #[test]
    fn the_default_config_does_not_write_the_key() {
        let y = serde_yaml::to_string(&KwaaiNetConfig::default()).expect("serialise");
        assert!(
            !y.contains("enable_quic"),
            "unset key must not be written:\n{y}"
        );
    }

    /// `config set` pins it, and the pinned value survives a round trip.
    #[test]
    fn set_key_pins_it_and_it_round_trips() {
        let mut c = KwaaiNetConfig::default();
        c.set_key("enable_quic", "false").expect("valid key");
        let y = serde_yaml::to_string(&c).expect("serialise");
        assert!(y.contains("enable_quic: false"), "{y}");
        let back: KwaaiNetConfig = serde_yaml::from_str(&y).expect("reload");
        assert!(!back.quic());
    }
}

#[cfg(test)]
mod native_p2p_tombstone {
    use super::*;

    #[test]
    fn a_config_carrying_the_dead_key_still_parses() {
        let cfg: KwaaiNetConfig =
            serde_yaml::from_str("port: 8080\nnative_p2p: false\n").expect("legacy config parses");
        assert_eq!(cfg.native_p2p, Some(false));
    }

    #[test]
    fn the_default_config_does_not_write_the_key() {
        let y = serde_yaml::to_string(&KwaaiNetConfig::default()).expect("serialise");
        assert!(
            !y.contains("native_p2p"),
            "dead key must not be written:\n{y}"
        );
    }
}

/// Serialises the tests that drive `KWAAINET_HOME`, crate-wide.
///
/// The var is process-global. These tests each point it at their own tempdir
/// and some remove it when done, so run concurrently one test reads another's
/// directory — or none at all — and sees the wrong config back. One lock for
/// the whole crate, not one per module: the racing tests live in different
/// files (`config`, `daemon`), and per-module mutexes never serialise those.
#[cfg(test)]
pub(crate) static HOME_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(start: u32, blocks: u32, total_hint: &str) -> KwaaiNetConfig {
        KwaaiNetConfig {
            model: total_hint.to_string(), // name heuristic drives model_total_blocks()
            start_block: Some(start),
            blocks,
            ..KwaaiNetConfig::default()
        }
    }

    #[cfg(feature = "synthetic")]
    #[test]
    fn a_synthetic_model_counts_blocks_like_its_server() {
        use crate::synthetic::{serve_config, MODEL_PREFIX};
        // No `shard.synthetic` block: `--synthetic` serves the defaults, so the
        // name heuristic (70b → 80) must not apply.
        let mut c = cfg(0, 8, &format!("{MODEL_PREFIX}llama-70b"));
        let served = serve_config(true, &c).unwrap().unwrap();
        assert_eq!(c.model_total_blocks(), served.total_blocks as i32);
        c.shard.synthetic = Some(crate::synthetic::SyntheticConfig {
            total_blocks: 12,
            ..Default::default()
        });
        assert_eq!(c.model_total_blocks(), 12);
    }

    /// PowerShell 5.1 `Set-Content -Encoding utf8` writes a BOM; unstripped, any
    /// multi-line config fails as "more than one document".
    #[test]
    fn config_with_utf8_bom_parses() {
        let text = "\u{feff}port: 8080\r\nblocks: 4\r\n";
        assert!(serde_yaml::from_str::<KwaaiNetConfig>(text).is_err());
        let cfg: KwaaiNetConfig = from_yaml(text).expect("the loader strips the BOM");
        assert_eq!((cfg.port, cfg.blocks), (8080, 4));
    }

    #[test]
    fn announce_online_without_shard_defaults_off() {
        // The default has to stay false. Announcing ONLINE without a loaded
        // shard is what `shard run` filters on, so a node that does it gets
        // dialled and fails the session with "protocols not supported" — the
        // exact bug the state gate was introduced to fix.
        assert!(!KwaaiNetConfig::default().announce_online_without_shard);
    }

    #[test]
    fn announce_online_without_shard_round_trips() {
        let _env_lock = HOME_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // `set_key` persists to $KWAAINET_HOME. Without our own tempdir this
        // writes into whichever directory another test has pointed the var
        // at — and fails with ENOENT when that test's TempDir drops mid-run.
        // Harmless on this branch alone; a ~1-in-6 flake once `combined` puts
        // it alongside the bootstrap-serve tests that drive the same var.
        let home = tempfile::tempdir().expect("tmpdir");
        std::env::set_var("KWAAINET_HOME", home.path());

        let mut c = KwaaiNetConfig::default();
        c.set_key("announce_online_without_shard", "true").unwrap();
        assert!(c.announce_online_without_shard);
        c.set_key("announce_online_without_shard", "false").unwrap();
        assert!(!c.announce_online_without_shard);
    }

    #[test]
    fn effective_end_block_no_clamp() {
        // 0 + 8 = 8 < 32 — no clamping needed
        let c = cfg(0, 8, "unsloth/Llama-3-8B");
        assert_eq!(c.effective_end_block(), 8);
    }

    #[test]
    fn effective_end_block_clamps_to_model_total() {
        // 8 + 32 = 40, but model has 32 blocks → clamped to 32
        let c = cfg(8, 32, "unsloth/Llama-3-8B");
        assert_eq!(c.effective_end_block(), 32);
    }

    #[test]
    fn effective_end_block_exact_fit() {
        // 0 + 32 = 32 == total — no clamping
        let c = cfg(0, 32, "unsloth/Llama-3-8B");
        assert_eq!(c.effective_end_block(), 32);
    }

    #[test]
    fn effective_end_block_70b_model() {
        // 70B has 80 blocks; 72 + 32 = 104 → clamped to 80
        let c = cfg(72, 32, "meta/Llama-2-70B");
        assert_eq!(c.effective_end_block(), 80);
    }

    // ── The bootstrap-node config keys ─────────────────────────────────────

    /// Both new keys default to ordinary-node behaviour, so an existing
    /// `config.yaml` written before they existed deserialises into a node that
    /// behaves exactly as it did.
    #[test]
    fn the_new_keys_default_to_ordinary_node_behaviour() {
        let c = KwaaiNetConfig::default();
        assert!(
            c.announce_self,
            "an ordinary node publishes its own records"
        );
        assert!(
            c.enable_upnp,
            "an ordinary node asks its gateway for a mapping"
        );
    }

    /// A config file predating these keys still loads, and the missing fields
    /// take the ordinary-node defaults rather than `bool::default()` — which
    /// for `announce_self` would be `false` and silently mute every existing
    /// node on the network, and for `enable_upnp` would drop the port mapping
    /// a NATed node depends on.
    #[test]
    fn a_config_without_the_new_keys_deserialises_to_node_defaults() {
        let c: KwaaiNetConfig =
            serde_yaml::from_str("model: unsloth/Llama-3-8B\nblocks: 8\n").expect("legacy config");
        assert!(
            c.announce_self,
            "a config written before announce_self existed must keep announcing"
        );
        assert!(c.enable_upnp, "likewise for enable_upnp");
        assert!(c.enable_mdns, "and for enable_mdns");
        assert!(
            c.only_global_ips,
            "and a node on the internet must not start announcing reserved space"
        );
        assert_eq!(
            c.max_connections, 100,
            "and max_connections must match the swarm default it mirrors"
        );
    }

    /// `config set` round-trips each key through YAML, which is how an operator
    /// configures a bootstrap node; see `docs/BOOTSTRAP.md`.
    #[test]
    fn the_new_keys_round_trip_through_set_key_and_yaml() {
        // In memory, not via `save()`/`load_or_create()`: see `test_isolation`
        // for why a disk round-trip cannot be made reliable in this suite.
        let mut c = KwaaiNetConfig::default();
        c.set_key("announce_self", "false")
            .expect("announce_self is a valid key");
        c.set_key("enable_upnp", "false")
            .expect("enable_upnp is a valid key");
        c.set_key("enable_mdns", "false")
            .expect("enable_mdns is a valid key");
        c.set_key("ipv6", "false").expect("ipv6 is a valid key");
        c.set_key("only_global_ips", "false")
            .expect("only_global_ips is a valid key");

        let yaml = serde_yaml::to_string(&c).expect("serialise");
        let reloaded: KwaaiNetConfig = serde_yaml::from_str(&yaml).expect("reload");
        assert!(!reloaded.announce_self);
        assert!(!reloaded.enable_upnp);
        assert!(!reloaded.enable_mdns);
        assert_eq!(reloaded.ipv6, kwaai_p2p::Ipv6Mode::Off);
        assert!(!reloaded.only_global_ips);

        // And back again, so neither direction is a one-way door.
        let mut c = reloaded;
        c.set_key("announce_self", "true").expect("set back");
        let yaml = serde_yaml::to_string(&c).expect("serialise");
        let reloaded: KwaaiNetConfig = serde_yaml::from_str(&yaml).expect("reload");
        assert!(reloaded.announce_self);
    }

    /// An operator raising the ceiling on a bootstrap must survive the YAML
    /// round-trip, and a value too small to hold the bootstraps plus a relay
    /// reservation must be refused rather than silently stranding the node.
    #[test]
    fn max_connections_round_trips_and_rejects_a_crippling_value() {
        let mut c = KwaaiNetConfig::default();
        c.set_key("max_connections", "1024")
            .expect("max_connections is a valid key");

        let yaml = serde_yaml::to_string(&c).expect("serialise");
        let reloaded: KwaaiNetConfig = serde_yaml::from_str(&yaml).expect("reload");
        assert_eq!(reloaded.max_connections, 1024);

        let mut c = reloaded;
        assert!(c.set_key("max_connections", "0").is_err());
        assert!(c.set_key("max_connections", "lots").is_err());
        assert_eq!(
            c.max_connections, 1024,
            "a rejected set must not have changed the field"
        );
    }

    /// A non-boolean value is rejected rather than coerced, so a typo'd
    /// `config set announce_self flase` fails instead of muting the node.
    #[test]
    fn a_non_boolean_value_is_rejected() {
        let mut c = KwaaiNetConfig::default();
        assert!(c.set_key("announce_self", "flase").is_err());
        assert!(
            c.announce_self,
            "a rejected set must not have changed the field"
        );
    }

    /// The `ipv6` cargo feature has to be able to turn IPv6 *off*: a kwaainet
    /// built without it must not get it back through a dependency's default
    /// features. CI runs this with `--no-default-features`.
    #[test]
    fn the_ipv6_feature_reaches_kwaai_p2p() {
        use kwaai_p2p::Ipv6Mode;
        assert_eq!(kwaai_p2p::IPV6_BUILD, cfg!(feature = "ipv6"));
        let want = if cfg!(feature = "ipv6") {
            Ipv6Mode::Auto
        } else {
            Ipv6Mode::Off
        };
        assert_eq!(KwaaiNetConfig::default().ipv6(), want);
    }

    /// The key is three-valued and written the way an operator writes it, so
    /// both the string and the boolean forms have to survive `config set` and
    /// a YAML round-trip.
    #[test]
    fn ipv6_accepts_auto_and_the_booleans() {
        use kwaai_p2p::Ipv6Mode;

        assert_eq!(
            KwaaiNetConfig::default().ipv6,
            Ipv6Mode::Auto,
            "a config that never mentions ipv6 means auto"
        );

        for (value, want) in [
            ("auto", Ipv6Mode::Auto),
            ("true", Ipv6Mode::On),
            ("false", Ipv6Mode::Off),
        ] {
            let mut c = KwaaiNetConfig::default();
            c.set_key("ipv6", value).expect("ipv6 is a valid key");
            assert_eq!(c.ipv6, want, "{value}");
            let yaml = serde_yaml::to_string(&c).expect("serialise");
            let reloaded: KwaaiNetConfig = serde_yaml::from_str(&yaml).expect("reload");
            assert_eq!(
                reloaded.ipv6, want,
                "{value} did not survive the round trip"
            );
        }
    }

    /// A typo must fail rather than silently mean something.
    #[test]
    fn a_bogus_ipv6_value_is_rejected() {
        let mut c = KwaaiNetConfig::default();
        c.set_key("ipv6", "true").expect("set");
        assert!(c.set_key("ipv6", "maybe").is_err());
        assert_eq!(
            c.ipv6,
            kwaai_p2p::Ipv6Mode::On,
            "a rejected set must not have changed the field"
        );
    }
}

/// Provenance of `start_block`: an auto-assigned range must not read as an
/// operator pin. Regression for the rebalance gate — see `should_rebalance`.
#[cfg(test)]
mod start_block_provenance {
    use super::*;

    #[test]
    fn auto_assigned_range_is_not_an_operator_pin() {
        let cfg = KwaaiNetConfig {
            start_block: Some(8),
            start_block_auto: true,
            ..Default::default()
        };
        assert!(
            cfg.start_block_pinned(),
            "a recorded range is still reused at startup (#124)"
        );
        assert!(
            !cfg.start_block_user_pinned(),
            "but the rebalancer may still move an auto-assigned node"
        );
    }

    #[test]
    fn operator_pin_blocks_the_rebalancer() {
        let cfg = KwaaiNetConfig {
            start_block: Some(8),
            start_block_auto: false,
            ..Default::default()
        };
        assert!(
            cfg.start_block_user_pinned(),
            "set by hand — do not move it"
        );
    }

    #[test]
    fn setting_start_block_by_hand_clears_the_auto_flag() {
        let mut cfg = KwaaiNetConfig {
            start_block: Some(8),
            start_block_auto: true,
            ..Default::default()
        };
        cfg.set_key("start_block", "16").expect("set");
        assert!(
            !cfg.start_block_auto,
            "`config set start_block` is an operator decision and outranks a \
             previously recorded auto-assignment"
        );
        assert!(cfg.start_block_user_pinned());
    }

    #[test]
    fn unset_start_block_is_neither() {
        let cfg = KwaaiNetConfig::default();
        assert!(!cfg.start_block_pinned());
        assert!(!cfg.start_block_user_pinned());
    }

    #[test]
    fn auto_flag_is_omitted_from_yaml_when_false() {
        let cfg = KwaaiNetConfig::default();
        let yaml = serde_yaml::to_string(&cfg).expect("serialize");
        assert!(
            !yaml.contains("start_block_auto"),
            "an internal provenance marker should not clutter a hand-edited \
             config until it is actually true"
        );
    }

    #[test]
    fn auto_flag_survives_a_round_trip() {
        let cfg = KwaaiNetConfig {
            start_block: Some(8),
            start_block_auto: true,
            ..Default::default()
        };
        let yaml = serde_yaml::to_string(&cfg).expect("serialize");
        let back: KwaaiNetConfig = serde_yaml::from_str(&yaml).expect("deserialize");
        assert!(
            back.start_block_auto,
            "provenance must persist, or every restart re-pins the node"
        );
    }

    #[test]
    fn a_config_written_before_this_field_existed_reads_as_an_operator_pin() {
        // Upgrade path: 0.6.1/0.6.2 wrote `start_block` with no provenance.
        // Defaulting to "operator pin" is the safe reading — it declines to
        // move a node rather than moving one that was placed deliberately.
        let cfg: KwaaiNetConfig =
            serde_yaml::from_str("start_block: 8\nblocks: 8\n").expect("deserialize");
        assert!(!cfg.start_block_auto);
        assert!(cfg.start_block_user_pinned());
    }
}

/// A `log_level` the filter cannot parse must be refused at the boundary.
/// `set_key` used to take any string: an unparseable level then silently
/// disabled every log line including ERROR, because the bare word parsed as
/// a target and left the filter with no directive for us at all.
#[cfg(test)]
mod log_level_values {
    use super::*;

    #[test]
    fn set_key_rejects_a_level_the_filter_would_not_understand() {
        let mut cfg = KwaaiNetConfig::default();
        for typo in ["warning", "verbose", ""] {
            assert!(cfg.set_key("log_level", typo).is_err(), "{typo:?}");
        }
        cfg.set_key("log_level", " Debug ").expect("set");
        assert_eq!(cfg.log_level, "debug");
        assert_eq!(parse_log_level("OFF"), Some("off"));
    }
}

/// `cargo test` must not be able to touch the developer's real config.
#[cfg(test)]
mod test_isolation {
    use super::*;

    #[test]
    fn config_path_is_sandboxed_under_test() {
        // No KWAAINET_HOME is set in this process, so this is the path a test
        // that calls save() would write to.
        if std::env::var("KWAAINET_HOME").is_ok() {
            return; // explicitly directed elsewhere; nothing to prove
        }
        let real = dirs_home().join(".kwaainet");
        assert_ne!(
            kwaainet_dir(),
            real,
            "a test that calls save() would overwrite the real config"
        );
    }

    #[test]
    fn set_key_does_not_touch_the_disk() {
        // The hazard at its source: a setter must not perform I/O.
        if std::env::var("KWAAINET_HOME").is_ok() {
            return;
        }
        let path = config_file();
        let before = std::fs::read(&path).ok();
        let mut cfg = KwaaiNetConfig::default();
        cfg.set_key("start_block", "16").expect("set");
        assert_eq!(
            std::fs::read(&path).ok(),
            before,
            "set_key wrote to disk; it must only mutate the struct"
        );
        assert_eq!(cfg.start_block, Some(16), "but it must still mutate");
    }

    // There is deliberately no test here that calls `save()` and then asserts
    // the file landed in the sandbox. `grpc_server`'s tests set `KWAAINET_HOME`
    // process-wide (guarded by a mutex private to that module, so it does not
    // serialise against this one), which means a concurrent `save()` can be
    // redirected into their temp dir between the write and the assertion. Such
    // a test passes alone and fails in the suite.
    //
    // `config_path_is_sandboxed_under_test` covers the guard without touching
    // the filesystem, and `set_key_does_not_touch_the_disk` above covers the
    // behaviour this module actually protects.
}

/// Block-shard serving is opt-in. Regression for the default flip.
#[cfg(test)]
mod contribute_shards_is_opt_in {
    use super::*;

    #[test]
    fn a_fresh_node_does_not_serve_blocks() {
        let cfg = KwaaiNetConfig::default();
        assert!(cfg.contribute.shards_unset(), "nothing chosen");
        assert!(
            !cfg.contribute.shards(),
            "sharding is experimental — a node must opt in"
        );
    }

    #[test]
    fn an_explicit_opt_in_is_honoured() {
        let mut cfg = KwaaiNetConfig::default();
        cfg.set_key("contribute.shards", "true").expect("set");
        assert_eq!(cfg.contribute.shards, Some(true));
        assert!(cfg.contribute.shards());
        assert!(!cfg.contribute.shards_unset(), "the operator chose");
    }

    #[test]
    fn an_explicit_opt_out_is_distinguishable_from_unset() {
        let mut cfg = KwaaiNetConfig::default();
        cfg.set_key("contribute.shards", "false").expect("set");
        assert_eq!(
            cfg.contribute.shards,
            Some(false),
            "an explicit no must not read as 'never chosen'"
        );
        assert!(!cfg.contribute.shards_unset());
    }

    #[test]
    fn a_config_written_before_the_flip_still_opts_in() {
        // Upgrade path: `contribute.shards: true` was written by an older
        // version. That is an explicit value and must keep serving blocks.
        let cfg: KwaaiNetConfig =
            serde_yaml::from_str("contribute:\n  shards: true\n").expect("deserialize");
        assert!(
            cfg.contribute.shards(),
            "an operator who asked for sharding keeps it across the flip"
        );
    }

    #[test]
    fn a_config_with_no_contribute_block_reads_as_opt_in_off() {
        let cfg: KwaaiNetConfig = serde_yaml::from_str("model: foo/bar\n").expect("deserialize");
        assert!(!cfg.contribute.shards());
        assert!(cfg.contribute.shards_unset());
    }

    #[test]
    fn storage_contribution_is_untouched_by_the_flip() {
        let cfg = KwaaiNetConfig::default();
        assert!(
            cfg.contribute.storage,
            "only shard serving became opt-in; storage stays opt-out"
        );
    }

    #[test]
    fn unset_shards_is_omitted_from_yaml() {
        // `storage: false` forces the `contribute:` block to serialize at all —
        // a wholly default config is skipped by `contribute_config_is_default`,
        // so without this the assertion would hold even if the
        // `skip_serializing_if` on `shards` were missing, and prove nothing.
        let mut cfg = KwaaiNetConfig::default();
        cfg.contribute.storage = false;
        let yaml = serde_yaml::to_string(&cfg).expect("serialize");
        assert!(
            yaml.contains("contribute:"),
            "precondition: the contribute block must actually be serialized"
        );
        assert!(
            !yaml.contains("shards:"),
            "an unchosen value should not be written as though it were a decision"
        );
    }
}

#[cfg(test)]
mod shard_backend_and_grpc_port_keys {
    use super::*;

    #[test]
    fn defaults_stay_out_of_the_yaml() {
        let y = serde_yaml::to_string(&KwaaiNetConfig::default()).expect("serialise");
        assert!(!y.contains("grpc_port"), "{y}");
        // Line-anchored: `announce_online_without_shard:` also ends in `shard:`.
        assert!(!y.lines().any(|l| l.starts_with("shard:")), "{y}");
    }

    #[test]
    fn both_round_trip() {
        let mut cfg = KwaaiNetConfig::default();
        cfg.set_key("grpc_port", "0")
            .expect("ephemeral is a valid choice");
        cfg.set_key("shard.backend", "mlx").expect("mlx parses");
        let y = serde_yaml::to_string(&cfg).expect("serialise");
        let back: KwaaiNetConfig = serde_yaml::from_str(&y).expect("reload");
        assert_eq!(back.grpc_port, Some(0));
        assert_eq!(back.shard.backend, ShardBackend::Mlx);
    }

    #[test]
    fn shard_local_route_defaults_sets_and_round_trips() {
        let mut cfg = KwaaiNetConfig::default();
        assert_eq!(cfg.shard.local_route(), LocalRoute::Prefer);
        let y = serde_yaml::to_string(&cfg).expect("serialise");
        assert!(!y.contains("local_route"), "unset stays out of the file");

        for (text, mode) in [
            ("never", LocalRoute::Never),
            ("neutral", LocalRoute::Neutral),
            ("Prefer", LocalRoute::Prefer),
            ("only", LocalRoute::Only),
        ] {
            cfg.set_key("shard.local_route", text).expect("valid mode");
            let y = serde_yaml::to_string(&cfg).expect("serialise");
            let back: KwaaiNetConfig = serde_yaml::from_str(&y).expect("reload");
            assert_eq!(back.shard.local_route, Some(mode), "{y}");
        }
        assert!(cfg.set_key("shard.local_route", "always").is_err());
    }

    #[test]
    fn shard_max_tokens_defaults_sets_and_round_trips() {
        let mut cfg = KwaaiNetConfig::default();
        assert_eq!(cfg.shard.max_tokens(), DEFAULT_MAX_TOKENS);
        let y = serde_yaml::to_string(&cfg).expect("serialise");
        assert!(!y.contains("max_tokens"), "unset stays out of the file");

        cfg.set_key("shard.max_tokens", "512")
            .expect("512 is valid");
        let y = serde_yaml::to_string(&cfg).expect("serialise");
        let back: KwaaiNetConfig = serde_yaml::from_str(&y).expect("reload");
        assert_eq!(back.shard.max_tokens(), 512);

        for bad in ["0", "-1", "x"] {
            assert!(cfg.set_key("shard.max_tokens", bad).is_err(), "{bad}");
        }
        // A hand-written 0 reads as the default rather than an empty answer.
        let zero: KwaaiNetConfig = serde_yaml::from_str("shard:\n  max_tokens: 0\n").unwrap();
        assert_eq!(zero.shard.max_tokens(), DEFAULT_MAX_TOKENS);
    }

    #[test]
    fn shard_kv_limits_default_set_and_round_trip() {
        use kwaai_inference::kv::KvLimits;
        let mut cfg = KwaaiNetConfig::default();
        assert_eq!(cfg.shard.kv_limits(), KvLimits::default());
        assert_eq!(
            (
                KvLimits::default().idle_secs,
                KvLimits::default().max_sessions
            ),
            (600, 64)
        );
        let y = serde_yaml::to_string(&cfg).expect("serialise");
        assert!(!y.contains("kv_"), "unset stays out of the file");

        cfg.set_key("shard.kv_idle_secs", "900").unwrap();
        cfg.set_key("shard.kv_max_sessions", "8").unwrap();
        let y = serde_yaml::to_string(&cfg).expect("serialise");
        let back: KwaaiNetConfig = serde_yaml::from_str(&y).expect("reload");
        assert_eq!(
            back.shard.kv_limits(),
            KvLimits {
                idle_secs: 900,
                max_sessions: 8
            }
        );
        // Below a hop deadline, a session could be collected mid-run.
        assert!(cfg.set_key("shard.kv_idle_secs", "30").is_err());
        let low: KwaaiNetConfig =
            serde_yaml::from_str("shard:\n  kv_idle_secs: 30\n").expect("parse");
        assert_eq!(low.shard.kv_limits().idle_secs, MIN_KV_IDLE_SECS);
        for key in ["shard.kv_idle_secs", "shard.kv_max_sessions"] {
            for bad in ["0", "-1", "x"] {
                assert!(cfg.set_key(key, bad).is_err(), "{key}={bad}");
            }
        }
    }

    #[test]
    fn backend_accepts_only_the_three_names() {
        assert_eq!(
            "candle".parse::<ShardBackend>().unwrap(),
            ShardBackend::Candle
        );
        assert_eq!("Auto".parse::<ShardBackend>().unwrap(), ShardBackend::Auto);
        assert!("metal".parse::<ShardBackend>().is_err());
        let cfg: Result<KwaaiNetConfig> =
            serde_yaml::from_str("shard:\n  backend: metal\n").map_err(Into::into);
        assert!(cfg.is_err(), "a misspelt backend must not load as auto");
    }
}

#[cfg(test)]
mod dnsaddr_bootstrap {
    use super::*;

    fn v(addrs: &[&str]) -> Vec<String> {
        addrs.iter().map(|s| s.to_string()).collect()
    }

    /// Every default is `/dnsaddr/<host>/p2p/<id>` and nothing between the two:
    /// a `/tcp/8000` here would filter out any TXT record that later moves port
    /// or transport, which is the whole point of publishing them in DNS.
    #[test]
    fn the_defaults_pin_identity_and_nothing_else() {
        for addr in default_peers() {
            let rest = addr
                .strip_prefix("/dnsaddr/bootstrap.kwaai.ai")
                .unwrap_or_else(|| panic!("not a bootstrap dnsaddr: {addr}"));
            assert!(rest.starts_with("/p2p/"), "extra components in {addr}");
            assert_eq!(rest.matches('/').count(), 2, "extra components in {addr}");
        }
    }

    #[test]
    fn a_shipped_dns_list_is_rewritten() {
        let mut peers = v(LEGACY_DEFAULT_PEERS[0]);
        assert!(migrate_default_peers(&mut peers));
        assert_eq!(peers, default_peers());
    }

    /// Order is not part of the match — a config someone reordered by hand is
    /// still the shipped list.
    #[test]
    fn order_does_not_defeat_the_match() {
        let mut peers = v(LEGACY_DEFAULT_PEERS[0]);
        peers.reverse();
        assert!(migrate_default_peers(&mut peers));
        assert_eq!(peers, default_peers());
    }

    #[test]
    fn the_current_default_is_left_alone() {
        let mut peers = default_peers();
        assert!(!migrate_default_peers(&mut peers));
        assert_eq!(peers, default_peers());
    }

    /// The one that matters: rewriting a test bed's peers would point sealed
    /// nodes at production.
    #[test]
    fn a_test_bed_list_survives_verbatim() {
        let sealed = v(&[
            "/ip4/198.18.0.10/tcp/8000/p2p/QmQhRuheeCLEsVD3RsnknM75gPDDqxAb8DhnWgro7KhaJc",
            "/ip4/198.18.0.11/tcp/8000/p2p/Qmd3A8N5aQBATe2SYvNikaeCS9CAKN4E86jdCPacZ6RZJY",
        ]);
        let mut peers = sealed.clone();
        assert!(!migrate_default_peers(&mut peers));
        assert_eq!(peers, sealed);
    }

    /// A partly-edited list is the operator's, not ours.
    #[test]
    fn one_changed_entry_blocks_the_rewrite() {
        let mut peers = v(LEGACY_DEFAULT_PEERS[0]);
        peers[1] = "/dns/bootstrap-9.example.com/tcp/8000/p2p/QmSomethingElse".to_string();
        let before = peers.clone();
        assert!(!migrate_default_peers(&mut peers));
        assert_eq!(peers, before);
    }

    #[test]
    fn an_empty_list_is_never_treated_as_the_default() {
        let mut peers: Vec<String> = Vec::new();
        assert!(!migrate_default_peers(&mut peers));
        assert!(peers.is_empty());
    }
}

#[cfg(test)]
mod kb_name_tests {
    use super::validate_kb_name;

    #[test]
    fn plain_names_are_accepted() {
        for name in ["default", "D6", "Manhattan_v3_df1R2", "my-kb", "a"] {
            assert!(validate_kb_name(name).is_ok(), "{name}");
        }
    }

    /// Each of these would put the KB's data dir somewhere other than
    /// `~/.kwaainet/rag/<name>`, or collide with `--kb all`.
    #[test]
    fn names_that_are_not_a_plain_directory_are_refused() {
        let long = "x".repeat(65);
        for name in [
            "", "..", "../x", "../../x", "/tmp/x", "a/b", r"a\b", "C:x", "a.b", " a", "kb\0",
            "all", &long,
        ] {
            assert!(validate_kb_name(name).is_err(), "{name:?}");
        }
    }
}
