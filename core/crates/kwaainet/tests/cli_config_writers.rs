//! Every command that writes config.yaml besides `config set`, with no node running.
//! Each must change only its own keys; the CLI/daemon split routes them through the daemon.

mod support;

use std::collections::BTreeSet;

use serde_json::Value;
use support::Home;

fn effective(home: &Home) -> Value {
    home.run(&["config", "--json"]).ok().json()
}

/// Top-level keys whose effective value differs; an absent key reads as null.
fn changed(before: &Value, after: &Value) -> BTreeSet<String> {
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    keys(before)
        .into_iter()
        .chain(keys(after))
        .filter(|k| before[k] != after[k])
        .collect()
}

fn set(keys: &[&str]) -> BTreeSet<String> {
    keys.iter().map(|k| k.to_string()).collect()
}

#[test]
fn health_enable_and_disable_change_only_health_monitoring() {
    let home = Home::sealed();
    let before = effective(&home);
    home.run(&["health-enable"])
        .ok()
        .stdout_has("Health monitoring enabled");
    let enabled = effective(&home);
    assert_eq!(changed(&before, &enabled), set(&["health_monitoring"]));
    assert_eq!(enabled["health_monitoring"]["enabled"], true);
    assert_eq!(
        enabled["health_monitoring"]["api_endpoint"], before["health_monitoring"]["api_endpoint"],
        "the rest of the section survives"
    );

    home.run(&["health-disable"])
        .ok()
        .stdout_has("Health monitoring disabled");
    assert_eq!(effective(&home), before);
}

#[test]
fn vpk_enable_and_disable_change_only_the_vpk_keys() {
    let home = Home::sealed();
    let before = effective(&home);
    home.run(&["vpk", "enable", "--mode", "eve", "--port", "7500"])
        .ok()
        .stdout_has("VPK integration enabled");
    let enabled = effective(&home);
    assert_eq!(
        changed(&before, &enabled),
        set(&["vpk_enabled", "vpk_mode", "vpk_local_port"])
    );
    assert_eq!(enabled["vpk_mode"], "eve");
    assert_eq!(enabled["vpk_local_port"], 7500);

    home.run(&["vpk", "disable"])
        .ok()
        .stdout_has("VPK integration disabled");
    assert_eq!(effective(&home), before);
}

#[test]
fn vpk_enable_rejects_a_bad_mode_and_writes_nothing() {
    let home = Home::sealed();
    let before = home.read("config.yaml");
    home.run(&["vpk", "enable", "--mode", "mallory"])
        .code(1)
        .stderr_has("Invalid mode 'mallory'");
    assert_eq!(home.read("config.yaml"), before);
}

#[cfg(feature = "storage")]
#[test]
fn storage_init_and_destroy_change_only_storage_and_vpk_keys() {
    let home = Home::sealed();
    let store = home.file("store");
    let before = effective(&home);
    home.run(&[
        "storage",
        "init",
        "--data-dir",
        store.to_str().unwrap(),
        "--capacity-gb",
        "1",
        "--port",
        "7500",
    ])
    .ok()
    .stdout_has("Storage Fabric Initialized");
    let init = effective(&home);
    assert_eq!(
        changed(&before, &init),
        set(&["storage", "vpk_enabled", "vpk_mode", "vpk_local_port"])
    );
    assert_eq!(init["vpk_mode"], "eve");
    assert_eq!(init["storage"]["capacity_gb"], 1.0);
    assert!(store.exists());

    home.run(&["storage", "destroy", "--yes"])
        .ok()
        .stdout_has("Storage configuration cleared");
    assert!(!store.exists());
    // Pinned, not endorsed: unlike `vpk disable`, destroy leaves vpk_local_port set.
    let destroyed = effective(&home);
    assert_eq!(changed(&before, &destroyed), set(&["vpk_local_port"]));
    assert_eq!(destroyed["vpk_local_port"], 7500);
}

/// A writer adds only the keys it changes: every key it never touched stays
/// absent, so its default keeps applying. (Before kwaai-config a writer saved
/// the whole struct and folded every default into the file.)
#[test]
fn a_writer_writes_only_the_keys_it_changes() {
    for (argv, added) in [
        (&["health-enable"][..], &[][..]),
        (&["config", "set", "public_name", "x"], &["public_name"][..]),
        (&["config", "set", "shard.max_tokens=64"], &["shard"][..]),
    ] {
        let home = Home::sealed();
        let keys = |text: &str| -> BTreeSet<String> {
            let doc: serde_yaml::Value = serde_yaml::from_str(text).unwrap();
            doc.as_mapping()
                .unwrap()
                .keys()
                .filter_map(|k| k.as_str().map(String::from))
                .collect()
        };
        let before = keys(&home.read("config.yaml"));
        home.run(argv).ok();
        let after = keys(&home.read("config.yaml"));
        let mut expected = before.clone();
        expected.extend(added.iter().map(|k| k.to_string()));
        assert_eq!(after, expected, "{argv:?} wrote keys it was not asked to");
        home.assert_sealed();
    }
}

#[test]
fn calibrate_apply_changes_only_blocks() {
    // `min` never exceeds 8 for a 32-block model, so 99 guarantees a change.
    let home = Home::sealed();
    let cfg = home.read("config.yaml") + "blocks: 99\n";
    std::fs::write(home.file("config.yaml"), cfg).unwrap();
    let before = effective(&home);
    let out = home
        .run(&["calibrate", "--apply", "min"])
        .ok()
        .stdout_has("Applied min profile: blocks = ");
    let applied: u64 = out
        .stdout
        .split("blocks = ")
        .nth(1)
        .and_then(|t| t.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .expect("calibrate prints the applied block count");
    let after = effective(&home);
    assert_eq!(changed(&before, &after), set(&["blocks"]));
    assert_eq!(after["blocks"], applied);
}

/// Pinned, not endorsed: an unknown profile is reported but still exits 0.
#[test]
fn calibrate_with_an_unknown_profile_writes_nothing_and_succeeds() {
    let home = Home::sealed();
    let before = home.read("config.yaml");
    home.run(&["calibrate", "--apply", "huge"])
        .ok()
        .stderr_has("Unknown profile 'huge'");
    assert_eq!(home.read("config.yaml"), before);
}

/// `config set --json` answers in JSON even when the file does not parse, and
/// leaves that file as it was.
#[test]
fn config_set_json_reports_a_corrupt_file_as_json() {
    let home = Home::sealed();
    let corrupt = "port: [8080\n";
    std::fs::write(home.file("config.yaml"), corrupt).unwrap();
    let out = home.run(&["config", "set", "--json", "port=9000"]);
    assert_eq!(out.status.code(), Some(1), "{}", out.stderr);
    let v: Value = serde_json::from_str(&out.stdout).expect("stdout is JSON");
    assert_eq!(v["written"], false);
    assert_eq!(v["errors"][0]["kind"], "invalid_file");
    assert_eq!(home.read("config.yaml"), corrupt);
}
