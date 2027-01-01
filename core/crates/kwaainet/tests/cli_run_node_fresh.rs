//! `run-node` on a home with no config.yaml reads the defaults and creates no file.
//!
//! A config-less node would dial the compiled-in bootstraps, so this test never
//! lets one reach the network: it names an identity key that does not exist.
//! `run-node` loads the config, installs the daemon's config store, writes its
//! PID and binds gRPC (port 0, loopback) before reading that key, and stops at
//! the key, before any p2p start-up.

mod support;

use support::Home;

#[test]
fn run_node_on_a_fresh_home_creates_no_config_file() {
    let home = Home::fresh();
    let missing_key = home.file("no-such-identity.key");
    let key = missing_key.to_str().expect("utf-8 temp path");
    let args = ["run-node", "--no-contribute", "--identity-key", key];

    let out = home.run(&args);

    assert!(
        !out.status.success(),
        "run-node with a missing identity key must stop\n{}\n{}",
        out.stdout,
        out.stderr
    );
    let said = format!("{}{}", out.stdout, out.stderr);
    // It got as far as the identity step, so the config load and store install ran.
    assert!(
        said.contains("identity"),
        "run-node stopped somewhere other than the identity key:\n{said}"
    );
    assert!(
        said.contains("KwaaiNet node starting"),
        "run-node never got past start-up:\n{said}"
    );
    assert!(
        !missing_key.exists(),
        "run-node created the identity key it was given"
    );
    assert!(
        !home.file("config.yaml").exists(),
        "run-node created config.yaml on a fresh home:\n{}",
        home.read("config.yaml")
    );
}

/// The negative of the above, so the check cannot pass for an unrelated reason:
/// `config show` on the same kind of home does create the file.
#[test]
fn config_show_on_a_fresh_home_does_create_it() {
    let home = Home::fresh();
    home.run(&["config", "show"]).ok();
    assert!(home.file("config.yaml").exists());
}

/// `config get` only reads: on a fresh home it reports defaults and writes nothing.
#[test]
fn config_get_on_a_fresh_home_creates_no_config_file() {
    let home = Home::fresh();
    let out = home.run(&["config", "get", "port", "model"]).ok();
    let v: serde_json::Value = serde_json::from_str(&out.stdout).expect("config get prints JSON");
    assert_eq!(v["exists"], false);
    assert_eq!(v["keys"]["port"]["set"], false);
    assert!(!home.file("config.yaml").exists());
}
