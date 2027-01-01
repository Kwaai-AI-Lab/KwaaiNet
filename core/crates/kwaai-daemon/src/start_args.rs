//! The node flags `start` and `run-node` take: one-off overrides of
//! `config.yaml` for one run, recorded beside the PID file so a restart runs
//! the same instance, and never written to the config file.

use clap::Args;
use serde::{Deserialize, Serialize};

use kwaai_config::KwaaiNetConfig;

/// The node flags `start` accepts. They are ephemeral: applied to the config
/// in memory and never written to config.yaml. `start --daemon` forwards them
/// to `run-node` as argv and records them beside the PID file, so `restart`,
/// `reconnect`, `update` and the post-auto-update respawn relaunch the same
/// instance; `stop` discards the record. Making a flag permanent is
/// `kwaainet config set`.
#[derive(Args, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
// start-args.json outlives the binary that wrote it: a flag added later
// must read as unset, not fail the parse and drop every recorded flag.
#[serde(default)]
pub struct StartOverrides {
    /// Model to serve (e.g. unsloth/Llama-3.1-8B-Instruct)
    #[arg(long)]
    pub model: Option<String>,

    /// Number of transformer blocks to share
    #[arg(long)]
    pub blocks: Option<u32>,

    /// TCP port for P2P connections
    #[arg(long)]
    pub port: Option<u16>,

    /// TCP port for the gRPC control surface (0 = ephemeral). Outranks
    /// KWAAINET_GRPC_PORT and the `grpc_port` config key.
    #[arg(long)]
    pub grpc_port: Option<u16>,

    /// Disable GPU acceleration (use CPU only)
    #[arg(long)]
    pub no_gpu: bool,

    /// Public display name for this node
    #[arg(long)]
    pub public_name: Option<String>,

    /// Override public IP address (auto-detected by default)
    #[arg(long)]
    pub public_ip: Option<String>,

    /// Custom announce multiaddr for P2P networking
    #[arg(long)]
    pub announce_addr: Option<String>,

    /// Path to a libp2p-protobuf-encoded identity key file.
    /// Overrides the default `~/.kwaainet/identity.key`. Used by bootstrap
    /// deployments to keep their existing RSA peer IDs across restarts.
    #[arg(long)]
    pub identity_key: Option<std::path::PathBuf>,

    /// Disable automatic relay
    #[arg(long)]
    pub no_relay: bool,

    /// Also start the shard inference server in the background (auto-rebalancing).
    /// Outranks `contribute.shards` in config.yaml for this instance.
    #[arg(long)]
    pub shard: bool,

    /// Disable automatic storage and shard serving (opt out of contributing)
    /// for this instance; outranks both `contribute.*` keys and `--shard`.
    #[arg(long)]
    pub no_contribute: bool,
}

impl StartOverrides {
    /// Apply the flags to `cfg` in memory. `--no-contribute` goes last: it
    /// outranks `--shard` when both are typed.
    pub fn apply_to(&self, cfg: &mut KwaaiNetConfig) {
        if let Some(m) = &self.model {
            cfg.model = m.clone();
        }
        if let Some(b) = self.blocks {
            cfg.blocks = b;
        }
        if let Some(p) = self.port {
            cfg.port = p;
        }
        if let Some(p) = self.grpc_port {
            cfg.grpc_port = Some(p);
        }
        if self.no_gpu {
            cfg.use_gpu = false;
        }
        if let Some(n) = &self.public_name {
            cfg.public_name = Some(n.clone());
        }
        if let Some(ip) = &self.public_ip {
            cfg.public_ip = Some(ip.clone());
        }
        if let Some(a) = &self.announce_addr {
            cfg.announce_addr = Some(a.clone());
        }
        if let Some(p) = &self.identity_key {
            cfg.identity_key = Some(p.clone());
        }
        if self.no_relay {
            cfg.no_relay = true;
        }
        if self.shard {
            cfg.contribute.shards = Some(true);
        }
        if self.no_contribute {
            cfg.contribute.shards = Some(false);
            cfg.contribute.storage = false;
        }
    }

    /// The flags as argv, for forwarding to `run-node` or a relaunched `start`.
    pub fn to_argv(&self) -> Vec<String> {
        let mut v = Vec::new();
        let mut opt = |flag: &str, val: Option<String>| {
            if let Some(val) = val {
                v.push(format!("--{flag}"));
                v.push(val);
            }
        };
        opt("model", self.model.clone());
        opt("blocks", self.blocks.map(|b| b.to_string()));
        opt("port", self.port.map(|p| p.to_string()));
        opt("grpc-port", self.grpc_port.map(|p| p.to_string()));
        opt("public-name", self.public_name.clone());
        opt("public-ip", self.public_ip.clone());
        opt("announce-addr", self.announce_addr.clone());
        opt(
            "identity-key",
            self.identity_key.as_ref().map(|p| p.display().to_string()),
        );
        for (flag, on) in [
            ("no-gpu", self.no_gpu),
            ("no-relay", self.no_relay),
            ("shard", self.shard),
            ("no-contribute", self.no_contribute),
        ] {
            if on {
                v.push(format!("--{flag}"));
            }
        }
        v
    }
}

/// `start` flags are ephemeral and travel by argv, never via config.yaml.
#[cfg(test)]
mod start_flags_are_ephemeral {
    use super::*;
    use clap::Parser;

    fn typed() -> StartOverrides {
        StartOverrides {
            model: Some("org/model".into()),
            blocks: Some(4),
            port: Some(9000),
            grpc_port: Some(0),
            no_gpu: true,
            public_name: Some("alice".into()),
            public_ip: None,
            announce_addr: None,
            identity_key: Some("/keys/id.key".into()),
            no_relay: true,
            shard: true,
            no_contribute: false,
        }
    }

    #[test]
    fn argv_round_trips_through_the_flattened_flags() {
        // Parsed through a minimal wrapper: the full `Cli` enum overflows a
        // test thread's stack in a debug build.
        #[derive(Parser)]
        struct P {
            #[command(flatten)]
            o: StartOverrides,
        }
        let o = typed();
        let mut argv = vec!["p".to_string()];
        argv.extend(o.to_argv());
        let p = P::try_parse_from(&argv).expect("run-node accepts what start emits");
        assert_eq!(p.o, o);
    }

    #[test]
    fn no_flags_is_an_empty_argv() {
        assert!(StartOverrides::default().to_argv().is_empty());
    }

    #[test]
    fn record_round_trips_as_json() {
        let o = typed();
        let back: StartOverrides =
            serde_json::from_str(&serde_json::to_string(&o).unwrap()).unwrap();
        assert_eq!(back, o);
    }

    #[test]
    fn a_record_from_an_older_binary_keeps_its_flags() {
        // No `no_gpu`, `no_relay` or `no_contribute`: written before they existed.
        let back: StartOverrides = serde_json::from_str(r#"{"shard": true}"#).unwrap();
        let want = StartOverrides {
            shard: true,
            ..Default::default()
        };
        assert_eq!(back, want);
    }

    #[test]
    fn shard_flag_serves_over_an_unset_or_opted_out_config() {
        for shards in [None, Some(false)] {
            let mut cfg = KwaaiNetConfig::default();
            cfg.contribute.shards = shards;
            StartOverrides {
                shard: true,
                ..Default::default()
            }
            .apply_to(&mut cfg);
            assert!(cfg.contribute_policy().shards, "a flag typed now wins");
        }
    }

    #[test]
    fn no_contribute_outranks_the_shard_flag_and_stops_storage() {
        let mut cfg = KwaaiNetConfig::default();
        StartOverrides {
            shard: true,
            no_contribute: true,
            ..Default::default()
        }
        .apply_to(&mut cfg);
        let p = cfg.contribute_policy();
        assert!(!p.shards, "--no-contribute is the bigger hammer");
        assert!(!p.storage);
    }

    #[test]
    fn overrides_apply_in_memory() {
        let mut cfg = KwaaiNetConfig::default();
        typed().apply_to(&mut cfg);
        assert_eq!(cfg.grpc_port, Some(0));
        assert_eq!(cfg.port, 9000);
        assert!(!cfg.use_gpu);
        assert_eq!(cfg.public_name.as_deref(), Some("alice"));
    }
}
