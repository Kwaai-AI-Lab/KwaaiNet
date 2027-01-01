//! Which workers this node runs, and why not the others: the list the
//! daemon's supervisor runs ([`NodeWorkers`]), and the decisions about shard
//! and storage serving behind it. They read the model caches and the
//! machine's memory, which the daemon crate must not depend on, so they stay
//! with the commands and start-up. A new worker is one more entry in
//! [`NodeWorkers::workers`].

use crate::cli::StartOverrides;
use crate::config::KwaaiNetConfig;
use crate::daemon::{ShardManager, StorageApiManager};
use crate::supervisor::{Decision, Worker, Workers};

/// What `start` tells the operator the daemon will do with each worker.
#[derive(Debug, Clone)]
pub struct ChildPlan {
    pub shard: Decision,
    pub storage: Decision,
}

const SHARD_MIN_RAM_BYTES: u64 = 10 * 1024 * 1024 * 1024;

pub fn model_is_locally_available(model: &str) -> bool {
    crate::hf::resolve_snapshot(model).is_ok() || crate::ollama::resolve_model_blob(model).is_ok()
}

fn system_total_ram_bytes() -> u64 {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    sys.total_memory()
}

/// `overrides` must already be applied to `cfg`.
pub fn plan(cfg: &KwaaiNetConfig, overrides: &StartOverrides) -> ChildPlan {
    plan_with(
        cfg,
        overrides,
        model_is_locally_available(&cfg.model),
        system_total_ram_bytes(),
    )
}

/// The decisions given the probes' answers.
fn plan_with(
    cfg: &KwaaiNetConfig,
    overrides: &StartOverrides,
    model_available: bool,
    total_ram: u64,
) -> ChildPlan {
    ChildPlan {
        shard: shard_decision(cfg, overrides, model_available, total_ram),
        storage: storage_decision(cfg),
    }
}

/// Whether `shard serve` runs. `--shard` waives the model-present and RAM
/// gates: the operator asked, so the node tries. A synthetic shard has no
/// weights, so it waives them too. `overrides` must already be applied to
/// `cfg`; they are passed again only to word the reason.
fn shard_decision(
    cfg: &KwaaiNetConfig,
    overrides: &StartOverrides,
    model_available: bool,
    total_ram: u64,
) -> Decision {
    let policy = cfg.contribute_policy();
    #[cfg(feature = "synthetic")]
    let explicit = overrides.shard || cfg.shard.synthetic.is_some();
    #[cfg(not(feature = "synthetic"))]
    let explicit = overrides.shard;
    let available = explicit || model_available;
    let enough_ram = explicit || total_ram >= SHARD_MIN_RAM_BYTES;

    if policy.shards && available && enough_ram {
        Decision::Start
    } else if policy.shards && available {
        Decision::Skip(
            "Low memory (< 10 GB) — skipping shard serving to prevent OOM. \
             Override: kwaainet start --daemon --shard"
                .into(),
        )
    } else if policy.shards {
        Decision::Skip(format!(
            "No local model found for '{}' — skipping shard serving. \
             Download: kwaainet shard download",
            cfg.model
        ))
    } else if !overrides.no_contribute && cfg.contribute.shards_unset() && available {
        // Has a model and would have sharded under the old opt-out default:
        // say so rather than let its block contribution vanish on upgrade.
        Decision::Skip(
            "Block-shard serving is opt-in (experimental) — not starting it. \
             This node still serves whole-model inference via Ollama. \
             Serve blocks anyway: kwaainet config set contribute.shards true"
                .into(),
        )
    } else if overrides.no_contribute {
        Decision::Skip("Contribution disabled for this instance (--no-contribute).".into())
    } else {
        Decision::Skip("Shard serving is off (contribute.shards).".into())
    }
}

/// Whether `storage serve` runs: on once `storage init` has run, unless
/// `contribute.storage` or `--no-contribute` turns it off.
fn storage_decision(cfg: &KwaaiNetConfig) -> Decision {
    let policy = cfg.contribute_policy();
    if !cfg!(feature = "storage") {
        Decision::Skip("Built without the storage feature.".into())
    } else if policy.storage && cfg.storage.is_some() {
        Decision::Start
    } else if policy.storage {
        Decision::Skip("Storage not initialised — skipping. Run: kwaainet storage init".into())
    } else {
        Decision::Skip("Storage serving is off (contribute.storage / --no-contribute).".into())
    }
}

/// The workers a node runs, for the daemon's supervisor: `shard serve` and
/// `storage serve`, decided as [`plan`] decides them, with this run's flags.
pub struct NodeWorkers {
    overrides: StartOverrides,
}

impl NodeWorkers {
    pub fn new(overrides: StartOverrides) -> Self {
        Self { overrides }
    }
}

impl Workers for NodeWorkers {
    fn workers(&self) -> Vec<Worker> {
        // Both register their protocols over the control socket.
        let control = crate::shard_cmd::daemon_socket();
        let overrides = self.overrides.clone();
        let shard = Worker {
            name: "shard serve",
            args: vec!["shard".into(), "serve".into(), "--auto-rebalance".into()],
            log: "shard.log",
            decide: Box::new(move |cfg| {
                shard_decision(
                    cfg,
                    &overrides,
                    model_is_locally_available(&cfg.model),
                    system_total_ram_bytes(),
                )
            }),
            // A loaded block shard, or, on a Mac, the whole model through
            // Ollama: `shard serve` picks the mode, and either is serving.
            ready: Box::new(|| {
                ShardManager::shard_is_ready() || ShardManager::whole_model_is_ready()
            }),
            wait_for: Some(control.clone()),
            settings: Vec::new(),
            stop_orphan: Some(|| {
                let m = ShardManager::new();
                m.is_running() && {
                    m.stop_process();
                    true
                }
            }),
        };
        let storage = Worker {
            name: "storage serve",
            args: vec!["storage".into(), "serve".into()],
            log: "storage_serve.log",
            decide: Box::new(storage_decision),
            ready: Box::new(storage_api_answers),
            wait_for: Some(control),
            // What it serves from: a new `storage init` restarts it.
            settings: vec!["storage"],
            stop_orphan: Some(|| {
                let m = StorageApiManager::new();
                m.is_running() && {
                    m.stop_process();
                    true
                }
            }),
        };
        vec![shard, storage]
    }
}

/// Whether the storage API answers on its local port. The port is the one
/// `storage serve` read when it started: the file's, as the node last checked
/// it, which may differ from the running copy until a restart.
fn storage_api_answers() -> bool {
    let file = match crate::config::store::installed() {
        Some(store) => Some(store.file()),
        None => KwaaiNetConfig::load().ok(),
    };
    let port = file.and_then(|c| c.vpk_local_port).unwrap_or(7432);
    let probe = std::time::Duration::from_millis(300);
    [
        std::net::IpAddr::from([127, 0, 0, 1]),
        std::net::IpAddr::from(std::net::Ipv6Addr::LOCALHOST),
    ]
    .into_iter()
    .any(|ip| std::net::TcpStream::connect_timeout(&(ip, port).into(), probe).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with(shards: Option<bool>, storage: bool, has_store: bool) -> KwaaiNetConfig {
        let mut cfg = KwaaiNetConfig::default();
        cfg.contribute.shards = shards;
        cfg.contribute.storage = storage;
        if has_store {
            cfg.storage = serde_yaml::from_str("data_dir: /tmp/x\ncapacity_gb: 1.0\n").ok();
        }
        cfg
    }

    const PLENTY: u64 = 64 << 30;

    #[test]
    fn shard_flag_starts_the_shard_regardless_of_model_and_ram() {
        let mut cfg = cfg_with(None, true, false);
        let o = StartOverrides {
            shard: true,
            ..Default::default()
        };
        o.apply_to(&mut cfg);
        assert_eq!(plan_with(&cfg, &o, false, 0).shard, Decision::Start);
    }

    #[test]
    fn config_opt_in_still_needs_a_model_and_ram() {
        let cfg = cfg_with(Some(true), true, false);
        let o = StartOverrides::default();
        assert_eq!(plan_with(&cfg, &o, true, PLENTY).shard, Decision::Start);
        assert!(matches!(
            plan_with(&cfg, &o, false, PLENTY).shard,
            Decision::Skip(_)
        ));
        assert!(matches!(
            plan_with(&cfg, &o, true, 0).shard,
            Decision::Skip(_)
        ));
    }

    #[cfg(feature = "synthetic")]
    #[test]
    fn a_synthetic_shard_needs_no_model_or_ram_but_still_honours_opt_in() {
        let mut cfg = cfg_with(Some(true), true, false);
        cfg.shard.synthetic = Some(Default::default());
        let o = StartOverrides::default();
        assert_eq!(plan_with(&cfg, &o, false, 0).shard, Decision::Start);
        cfg.contribute.shards = Some(false);
        assert!(matches!(
            plan_with(&cfg, &o, false, 0).shard,
            Decision::Skip(_)
        ));
    }

    #[test]
    fn opted_out_shard_is_skipped_with_a_reason() {
        let cfg = cfg_with(Some(false), true, false);
        match plan_with(&cfg, &StartOverrides::default(), true, PLENTY).shard {
            Decision::Skip(why) => assert!(why.contains("contribute.shards"), "{why}"),
            Decision::Start => panic!("must not start"),
        }
    }

    #[test]
    fn no_contribute_skips_both() {
        let mut cfg = cfg_with(Some(true), true, true);
        let o = StartOverrides {
            no_contribute: true,
            ..Default::default()
        };
        o.apply_to(&mut cfg);
        let p = plan_with(&cfg, &o, true, PLENTY);
        assert!(matches!(p.shard, Decision::Skip(_)));
        assert!(matches!(p.storage, Decision::Skip(_)));
    }

    #[cfg(feature = "storage")]
    #[test]
    fn storage_needs_an_initialised_store() {
        let o = StartOverrides::default();
        assert!(matches!(
            plan_with(&cfg_with(None, true, false), &o, true, PLENTY).storage,
            Decision::Skip(_)
        ));
        assert_eq!(
            plan_with(&cfg_with(None, true, true), &o, true, PLENTY).storage,
            Decision::Start
        );
    }
}
