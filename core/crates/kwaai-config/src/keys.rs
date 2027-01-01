//! Every key `config.yaml` can hold, and whether a running node picks up a
//! change to it on reload or only on restart.
//!
//! | Key | On reload | Read by |
//! |-----|-----------|---------|
//! | `shard.max_tokens`, `shard.forward_chain.originate`, `shard.local_route` | applied | each `shard run` |
//! | `reputation.enabled` | applied | each run and peer listing |
//! | `rag_kbs`, `rag` | applied | each RAG operation |
//! | `announce_online_without_shard`, `contribute.auto_update` | applied | each announce tick |
//! | `contribute.storage`, `contribute.shards`, `storage` | applied | the supervisor, which starts, stops or restarts the worker |
//! | everything else | restart | read once at start-up: listeners and ports, identity, the swarm, the model and block range served, what a worker reads when it starts, log level |
//!
//! [`LIVE_KEYS`] and [`RESTART_KEYS`] are that table in code. A key is live
//! only when the node really reads it per operation: claiming a change took
//! effect when it did not is the failure this avoids. A test fails when a
//! config field is in neither group, and [`merge_live`] does not compile
//! until a new field is bound on one side.
//!
//! `blocks`, `start_block` and `start_block_auto` need a restart to change
//! what `shard serve` serves. A SIGHUP still re-announces the range the
//! file holds, as the rebalancer relies on; see `ConfigStore::follow_block_range`.

use serde::de::{self, DeserializeOwned, Visitor};
use serde_yaml::{Mapping, Value};

use crate::{
    AlertingConfig, ContributeConfig, ForwardChainConfig, HealthConfig, KwaaiNetConfig, RagConfig,
    ReconnectionConfig, ReputationConfig, ShardConfig, StorageConfig,
};

/// Keys, or whole sub-trees, the node reads per operation. A reload applies
/// them; see the module docs.
pub const LIVE_KEYS: &[&str] = &[
    "shard.max_tokens",
    "shard.forward_chain.originate",
    "shard.local_route",
    "reputation.enabled",
    "rag_kbs",
    "rag",
    "announce_online_without_shard",
    "contribute.auto_update",
    // Which workers run, and what the storage worker serves: a reload starts,
    // stops or restarts the worker (kwaai-daemon's supervisor).
    "contribute.storage",
    "contribute.shards",
    "storage",
];

/// Keys, or whole sub-trees, read once at start-up. A change waits for a
/// restart.
pub const RESTART_KEYS: &[&str] = &[
    // What the node serves.
    "model",
    "model_dht_prefix",
    "model_repository",
    "blocks",
    "start_block",
    "start_block_auto",
    "use_gpu",
    // Listeners, ports and identity.
    "port",
    "grpc_port",
    "public_name",
    "public_ip",
    "public_port",
    "announce_addr",
    "identity_key",
    // The swarm: transport, behaviour, peers and DHT mode.
    "no_relay",
    "initial_peers",
    "trusted_relays",
    "force_private",
    "native_p2p",
    "enable_upnp",
    "enable_mdns",
    "enable_quic",
    "ipv6",
    "only_global_ips",
    "max_connections",
    "announce_self",
    "decentralized_dht",
    "dht_replication",
    "identify_min_confirmations",
    "identify_timeout_secs",
    // Local inference, supervised workers and what the announce record holds.
    "inference_url",
    "ollama_manage",
    "ollama_port",
    "vpk_enabled",
    "vpk_mode",
    "vpk_local_port",
    "auto_rebalance",
    "rebalance_interval_secs",
    "rebalance_min_redundancy",
    // Read by the `shard serve` worker when it starts.
    "shard.backend",
    "shard.forward_chain.serve",
    "shard.kv_idle_secs",
    "shard.kv_max_sessions",
    "shard.synthetic",
    "reputation.max_observations_per_peer",
    // Process set-up.
    "health_monitoring",
    "log_level",
];

/// The keys `config set` accepts: the arms of [`KwaaiNetConfig::set_key`].
/// A test holds the two in step.
pub const SETTABLE_KEYS: &[&str] = &[
    "model",
    "blocks",
    "start_block",
    "port",
    "grpc_port",
    "use_gpu",
    "log_level",
    "inference_url",
    "public_name",
    "public_ip",
    "public_port",
    "announce_addr",
    "no_relay",
    "announce_self",
    "enable_upnp",
    "enable_mdns",
    "enable_quic",
    "ipv6",
    "only_global_ips",
    "max_connections",
    "decentralized_dht",
    "dht_replication",
    "announce_online_without_shard",
    "auto_rebalance",
    "rebalance_interval_secs",
    "rebalance_min_redundancy",
    "identify_min_confirmations",
    "identify_timeout_secs",
    "contribute.storage",
    "contribute.shards",
    "contribute.auto_update",
    "shard.backend",
    "shard.local_route",
    "shard.forward_chain.serve",
    "shard.forward_chain.originate",
    "shard.max_tokens",
    "shard.kv_idle_secs",
    "shard.kv_max_sessions",
];

fn covers(group: &str, key: &str) -> bool {
    key == group
        || key
            .strip_prefix(group)
            .is_some_and(|rest| rest.starts_with('.'))
}

/// Does a change to the dotted `key` need a restart to reach a running node?
/// True for anything not listed as live.
pub fn restart_required(key: &str) -> bool {
    !LIVE_KEYS.iter().any(|g| covers(g, key))
}

/// Whether `key` is one `config.yaml` can hold: a field of the config, at
/// any depth, or a knowledge base's field under `rag_kbs.<name>`.
pub fn is_known(key: &str) -> bool {
    let parts: Vec<&str> = key.split('.').collect();
    if parts.first() == Some(&"rag_kbs") && parts.len() >= 2 {
        let rest = parts[2..].join(".");
        return rest.is_empty() || all_keys().iter().any(|k| k == &format!("rag.{rest}"));
    }
    all_keys()
        .iter()
        .any(|k| k == key || k.starts_with(&format!("{key}.")))
}

/// Every leaf key of the config, dotted, in field order. `rag_kbs.*.<field>`
/// stands for any knowledge base's fields.
pub fn all_keys() -> Vec<String> {
    let mut out = Vec::new();
    for f in fields_of::<KwaaiNetConfig>() {
        match *f {
            "health_monitoring" => {
                for h in fields_of::<HealthConfig>() {
                    match *h {
                        "reconnection" => nest(
                            &mut out,
                            "health_monitoring.reconnection",
                            fields_of::<ReconnectionConfig>(),
                        ),
                        "alerting" => nest(
                            &mut out,
                            "health_monitoring.alerting",
                            fields_of::<AlertingConfig>(),
                        ),
                        other => out.push(format!("health_monitoring.{other}")),
                    }
                }
            }
            "storage" => nest(&mut out, "storage", fields_of::<StorageConfig>()),
            "reputation" => nest(&mut out, "reputation", fields_of::<ReputationConfig>()),
            "contribute" => nest(&mut out, "contribute", fields_of::<ContributeConfig>()),
            "rag" => nest(&mut out, "rag", fields_of::<RagConfig>()),
            "rag_kbs" => nest(&mut out, "rag_kbs.*", fields_of::<RagConfig>()),
            "shard" => {
                for s in fields_of::<ShardConfig>() {
                    match *s {
                        "forward_chain" => nest(
                            &mut out,
                            "shard.forward_chain",
                            fields_of::<ForwardChainConfig>(),
                        ),
                        #[cfg(feature = "synthetic")]
                        "synthetic" => nest(
                            &mut out,
                            "shard.synthetic",
                            fields_of::<crate::SyntheticConfig>(),
                        ),
                        other => out.push(format!("shard.{other}")),
                    }
                }
            }
            other => out.push(other.to_string()),
        }
    }
    out
}

fn nest(out: &mut Vec<String>, prefix: &str, fields: &[&str]) {
    out.extend(fields.iter().map(|f| format!("{prefix}.{f}")));
}

/// The field names serde knows for a struct, read from its `Deserialize`
/// impl, so a new field is listed without anyone remembering to add it.
pub fn fields_of<T: DeserializeOwned>() -> &'static [&'static str] {
    let mut fields = None;
    let _ = T::deserialize(FieldProbe(&mut fields));
    fields.unwrap_or(&[])
}

struct FieldProbe<'a>(&'a mut Option<&'static [&'static str]>);

#[derive(Debug)]
struct Probed;

impl std::fmt::Display for Probed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("probed")
    }
}

impl std::error::Error for Probed {}

impl de::Error for Probed {
    fn custom<T: std::fmt::Display>(_: T) -> Self {
        Probed
    }
}

impl<'de> de::Deserializer<'de> for FieldProbe<'_> {
    type Error = Probed;

    fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Probed> {
        Err(Probed)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        _visitor: V,
    ) -> Result<V::Value, Probed> {
        *self.0 = Some(fields);
        Err(Probed)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map enum identifier ignored_any
    }
}

/// `running` with the [`LIVE_KEYS`] taken from `fresh`.
///
/// The patterns have no `..`, so a new config field is a compile error here
/// until it is copied (live) or bound to `_` (restart).
pub fn merge_live(running: &KwaaiNetConfig, fresh: &KwaaiNetConfig) -> KwaaiNetConfig {
    let KwaaiNetConfig {
        shard,
        reputation,
        contribute,
        rag_kbs,
        rag,
        announce_online_without_shard,
        storage,
        // Listeners, ports and identity.
        port: _,
        grpc_port: _,
        public_name: _,
        public_ip: _,
        public_port: _,
        announce_addr: _,
        identity_key: _,
        // The swarm: transport, behaviour, peers and DHT mode.
        no_relay: _,
        force_private: _,
        native_p2p: _,
        enable_upnp: _,
        enable_mdns: _,
        enable_quic: _,
        ipv6: _,
        only_global_ips: _,
        max_connections: _,
        identify_min_confirmations: _,
        identify_timeout_secs: _,
        initial_peers: _,
        trusted_relays: _,
        decentralized_dht: _,
        dht_replication: _,
        announce_self: _,
        // What the node serves.
        model: _,
        model_dht_prefix: _,
        model_repository: _,
        blocks: _,
        start_block: _,
        start_block_auto: _,
        // Local inference, supervised workers and the announce record.
        use_gpu: _,
        inference_url: _,
        ollama_manage: _,
        ollama_port: _,
        vpk_enabled: _,
        vpk_mode: _,
        vpk_local_port: _,
        auto_rebalance: _,
        rebalance_interval_secs: _,
        rebalance_min_redundancy: _,
        // Process set-up.
        health_monitoring: _,
        log_level: _,
    } = fresh;
    let ShardConfig {
        max_tokens,
        local_route,
        forward_chain: ForwardChainConfig {
            originate,
            serve: _,
        },
        // Read by the `shard serve` worker when it starts.
        backend: _,
        kv_idle_secs: _,
        kv_max_sessions: _,
        #[cfg(feature = "synthetic")]
            synthetic: _,
    } = shard;
    let ReputationConfig {
        enabled,
        max_observations_per_peer: _,
    } = reputation;
    let ContributeConfig {
        auto_update,
        // Which workers the supervisor starts.
        storage: contribute_storage,
        shards: contribute_shards,
    } = contribute;

    let mut next = running.clone();
    next.shard.max_tokens = *max_tokens;
    next.shard.local_route = *local_route;
    next.shard.forward_chain.originate = *originate;
    next.reputation.enabled = *enabled;
    next.contribute.auto_update = *auto_update;
    next.contribute.storage = *contribute_storage;
    next.contribute.shards = *contribute_shards;
    next.storage = storage.clone();
    next.rag_kbs = rag_kbs.clone();
    next.rag = rag.clone();
    next.announce_online_without_shard = *announce_online_without_shard;
    next
}

/// The config as a YAML value with every struct present: what the node
/// effectively runs with. Every comparison of two typed configs goes
/// through this, never plain `to_value`.
///
/// Plain serialization skips some structs while they equal their default
/// (`shard`, `shard.forward_chain`, `reputation`, `contribute`) and writes
/// all their fields the moment one differs. Diffing that shows the default
/// siblings as changed too — `shard.max_tokens` going from unset to 99 would
/// also report `shard.backend`. Expanding them on both sides makes a diff
/// list only what really changed. A struct given a new skip-when-default
/// attribute must be added here; a test catches one that is not.
pub fn effective_value(cfg: &KwaaiNetConfig) -> Value {
    let mut v = to(cfg);
    let mut shard = to(&cfg.shard);
    if let Some(m) = shard.as_mapping_mut() {
        m.insert(
            Value::String("forward_chain".into()),
            to(&cfg.shard.forward_chain),
        );
    }
    if let Some(map) = v.as_mapping_mut() {
        // Replace, not fill: a struct that is present may still have skipped
        // a default sub-struct (`shard.forward_chain`).
        map.insert(Value::String("shard".into()), shard);
        map.insert(Value::String("reputation".into()), to(&cfg.reputation));
        map.insert(Value::String("contribute".into()), to(&cfg.contribute));
    }
    v
}

/// A config type as a YAML value. The config types are plain data, so
/// serializing them cannot fail.
fn to<T: serde::Serialize>(v: &T) -> Value {
    serde_yaml::to_value(v).unwrap_or(Value::Null)
}

/// Dotted leaf paths whose values differ between two documents. Mappings
/// are compared key by key — a mapping on one side and nothing on the other
/// counts as an empty mapping, so the paths are always leaves (`shard` going
/// from absent to `{max_tokens: 5}` is `shard.max_tokens`, not `shard`).
/// `null` and absent are the same.
pub fn diff_paths(a: &Value, b: &Value) -> Vec<String> {
    diff_segments(a, b).iter().map(|p| p.join(".")).collect()
}

/// [`diff_paths`] as path segments, for edits: a mapping key may itself hold
/// a `.` (a knowledge base named `docs.v2`), which the dotted text cannot
/// tell from nesting.
pub fn diff_segments(a: &Value, b: &Value) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    diff_into(Some(a), Some(b), &mut Vec::new(), &mut out);
    out
}

fn diff_into(
    a: Option<&Value>,
    b: Option<&Value>,
    prefix: &mut Vec<String>,
    out: &mut Vec<Vec<String>>,
) {
    let a = a.filter(|v| !v.is_null());
    let b = b.filter(|v| !v.is_null());
    let empty = Mapping::new();
    let either_map = matches!(a, Some(Value::Mapping(_))) || matches!(b, Some(Value::Mapping(_)));
    let as_map = |v: Option<&Value>| match v {
        Some(Value::Mapping(m)) => Some(m.clone()),
        None => Some(empty.clone()),
        _ => None,
    };
    if either_map {
        if let (Some(ma), Some(mb)) = (as_map(a), as_map(b)) {
            let mut keys: Vec<&Value> = ma.keys().collect();
            for k in mb.keys() {
                if !ma.contains_key(k) {
                    keys.push(k);
                }
            }
            for k in keys {
                prefix.push(key_text(k));
                diff_into(ma.get(k), mb.get(k), prefix, out);
                prefix.pop();
            }
            return;
        }
    }
    if a != b && !prefix.is_empty() {
        out.push(prefix.clone());
    }
}

/// A mapping key as dotted-path text.
pub fn key_text(k: &Value) -> String {
    match k {
        Value::String(s) => s.clone(),
        other => serde_yaml::to_string(other)
            .unwrap_or_default()
            .trim_end()
            .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group_of(key: &str) -> Vec<&'static str> {
        let probe = key.replace("rag_kbs.*", "rag_kbs.x");
        let mut hits = Vec::new();
        if LIVE_KEYS.iter().any(|g| covers(g, &probe)) {
            hits.push("live");
        }
        if RESTART_KEYS.iter().any(|g| covers(g, &probe)) {
            hits.push("restart");
        }
        hits
    }

    /// The guard: a new config key must be put in exactly one group.
    #[test]
    fn every_key_is_live_or_restart_and_not_both() {
        let keys = all_keys();
        assert!(
            keys.len() > 60,
            "the field probe found too few keys: {keys:?}"
        );
        for key in &keys {
            let groups = group_of(key);
            assert_eq!(
                groups.len(),
                1,
                "`{key}` is in {groups:?}: add it to LIVE_KEYS if a running node reads it per \
                 operation, else to RESTART_KEYS (and bind it in merge_live)"
            );
        }
    }

    /// The probe can see every field, so the test above cannot pass by
    /// looking at nothing: these are known to be there.
    #[test]
    fn the_field_probe_finds_nested_and_optional_fields() {
        let keys = all_keys();
        for want in [
            "model",
            "start_block",
            "grpc_port",
            "shard.max_tokens",
            "shard.forward_chain.originate",
            "health_monitoring.reconnection.max_attempts",
            "health_monitoring.alerting.webhook_url",
            "storage.capacity_gb",
            "rag_kbs.*.top_k",
            "contribute.auto_update",
            "reputation.enabled",
        ] {
            assert!(keys.iter().any(|k| k == want), "missing {want}");
        }
    }

    /// No group entry may name a key that does not exist: a typo would make
    /// a group silently cover nothing.
    #[test]
    fn every_group_entry_names_a_real_key() {
        let keys = all_keys();
        for g in LIVE_KEYS.iter().chain(RESTART_KEYS) {
            let hit = keys.iter().any(|k| {
                covers(g, k)
                    || (g.starts_with("shard.synthetic") && cfg!(not(feature = "synthetic")))
            });
            assert!(hit, "`{g}` matches no config key");
        }
    }

    /// A top-level field whose default value is a mapping must be expanded
    /// into its leaves above, or its children would go unclassified.
    #[test]
    fn every_struct_valued_field_is_expanded() {
        let v = effective_value(&KwaaiNetConfig::default());
        let keys = all_keys();
        for (k, val) in v.as_mapping().unwrap() {
            let k = key_text(k);
            if matches!(val, Value::Mapping(_)) {
                assert!(
                    keys.iter().any(|x| x.starts_with(&format!("{k}."))),
                    "`{k}` holds a struct; expand it in all_keys()"
                );
            }
        }
    }

    /// `SETTABLE_KEYS` is exactly what `set_key` takes: every listed key is
    /// accepted with some value, and every other key is refused as unknown.
    #[test]
    fn settable_keys_match_set_key() {
        let samples = [
            "true", "8", "9000", "auto", "info", "mlx", "prefer", "300", "x",
        ];
        let accepts = |key: &str| {
            samples
                .iter()
                .any(|v| KwaaiNetConfig::default().set_key(key, v).is_ok())
        };
        for key in SETTABLE_KEYS {
            assert!(is_known(key), "{key} is not a config key");
            assert!(accepts(key), "set_key refuses every sample value for {key}");
        }
        for key in all_keys() {
            if SETTABLE_KEYS.contains(&key.as_str()) {
                continue;
            }
            let err = KwaaiNetConfig::default()
                .set_key(&key, "1")
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("Unknown config key") || key == "native_p2p",
                "set_key takes {key}; add it to SETTABLE_KEYS: {err}"
            );
        }
    }

    #[test]
    fn restart_required_follows_the_groups() {
        assert!(!restart_required("shard.max_tokens"));
        assert!(!restart_required("rag_kbs.default.top_k"));
        assert!(restart_required("port"));
        assert!(restart_required("shard.backend"));
        assert!(restart_required("something.new"));
    }

    #[test]
    fn known_keys() {
        for k in [
            "port",
            "shard",
            "shard.max_tokens",
            "rag_kbs.mine.top_k",
            "rag_kbs.mine",
            "health_monitoring.enabled",
        ] {
            assert!(is_known(k), "{k}");
        }
        for k in ["nope", "shard.nope", "rag_kbs.mine.nope", "portx"] {
            assert!(!is_known(k), "{k}");
        }
    }

    #[test]
    fn a_diff_lists_only_the_leaf_that_changed() {
        let a = KwaaiNetConfig::default();
        let mut b = a.clone();
        b.shard.max_tokens = Some(99);
        assert_eq!(
            diff_paths(&effective_value(&a), &effective_value(&b)),
            vec!["shard.max_tokens"]
        );
        b.contribute.storage = false;
        assert_eq!(
            diff_paths(&effective_value(&a), &effective_value(&b)),
            vec!["shard.max_tokens", "contribute.storage"]
        );
    }

    #[test]
    fn merge_live_takes_only_live_keys() {
        let running = KwaaiNetConfig::default();
        let mut fresh = running.clone();
        fresh.port = 1;
        fresh.shard.max_tokens = Some(7);
        fresh.contribute.auto_update = false;
        fresh.model = "other/model".into();
        let next = merge_live(&running, &fresh);
        assert_eq!(next.port, running.port);
        assert_eq!(next.model, running.model);
        assert_eq!(next.shard.max_tokens, Some(7));
        assert!(!next.contribute.auto_update);
    }
}
