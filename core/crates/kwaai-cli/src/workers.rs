//! Which workers this node runs, and why not the others: the decisions about
//! shard and storage serving that the daemon's supervisor acts on. They read
//! the model caches and the machine's memory, which the daemon crate must
//! not depend on, so they stay with the commands and start-up.

use crate::cli::StartOverrides;
use crate::config::KwaaiNetConfig;
use crate::supervisor::{ChildPlan, Decision};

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

/// The decision given the probes' answers. `--shard` waives the model-present
/// and RAM gates: the operator asked, so the node tries. A synthetic shard
/// has no weights, so it waives them too.
fn plan_with(
    cfg: &KwaaiNetConfig,
    overrides: &StartOverrides,
    model_available: bool,
    total_ram: u64,
) -> ChildPlan {
    let policy = cfg.contribute_policy();
    #[cfg(feature = "synthetic")]
    let explicit = overrides.shard || cfg.shard.synthetic.is_some();
    #[cfg(not(feature = "synthetic"))]
    let explicit = overrides.shard;
    let available = explicit || model_available;
    let enough_ram = explicit || total_ram >= SHARD_MIN_RAM_BYTES;

    let shard = if policy.shards && available && enough_ram {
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
    };

    let storage = if !cfg!(feature = "storage") {
        Decision::Skip("Built without the storage feature.".into())
    } else if policy.storage && cfg.storage.is_some() {
        Decision::Start
    } else if policy.storage {
        Decision::Skip("Storage not initialised — skipping. Run: kwaainet storage init".into())
    } else {
        Decision::Skip("Storage serving is off (contribute.storage / --no-contribute).".into())
    };

    ChildPlan { shard, storage }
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
