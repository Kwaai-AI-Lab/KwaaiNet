//! The config commands against real files: what lands on disk, what the JSON
//! says, and what concurrent writers and an invalid reload leave behind.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use kwaai_config::ops::{self, SetRequest};
use kwaai_config::store::{ConfigStore, ReloadError};
use kwaai_config::KwaaiNetConfig;
use serde_json::json;

fn golden(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn home_with(text: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, text).unwrap();
    (dir, path)
}

fn set_req(entries: &[(&str, &str)], unset: &[&str]) -> SetRequest {
    SetRequest {
        entries: entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        unset: unset.iter().map(|k| k.to_string()).collect(),
    }
}

// ---------------------------------------------------------------------------
// Golden file: comments and the operator's key order survive; only the
// requested lines change.
// ---------------------------------------------------------------------------

#[test]
fn a_set_changes_only_the_requested_lines_of_a_hand_edited_file() {
    let (_d, path) = home_with(&golden("hand_edited.yaml"));
    let report = ops::set(
        &path,
        &set_req(
            &[
                ("port", "9000"),
                ("shard.max_tokens", "2048"),
                ("public_ip", "203.0.113.7"),
            ],
            &["enable_mdns"],
        ),
    );
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(report.written);
    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        after,
        golden("hand_edited.expected.yaml"),
        "the edit touched more than the requested lines"
    );
}

#[test]
fn setting_a_key_to_its_current_value_leaves_the_file_byte_for_byte() {
    let original = golden("hand_edited.yaml");
    let (_d, path) = home_with(&original);
    let report = ops::set(&path, &set_req(&[("port", "8080")], &[]));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(report.changed.is_empty(), "{:?}", report.changed);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn a_set_never_writes_defaults_for_keys_it_was_not_asked_about() {
    let (_d, path) = home_with("port: 8080\n");
    let report = ops::set(&path, &set_req(&[("log_level", "debug")], &[]));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "port: 8080\nlog_level: debug\n"
    );
}

// ---------------------------------------------------------------------------
// get / set JSON for keys that are set, not set, and unknown.
// ---------------------------------------------------------------------------

#[test]
fn get_reports_set_unset_and_unknown_keys() {
    let (_d, path) = home_with("port: 9000\n");
    let keys = ["port", "public_ip", "shard.max_tokens", "no_such_key"].map(String::from);
    let report = ops::get(&path, &keys);
    let v = serde_json::to_value(&report).unwrap();
    assert_eq!(v["file"], json!(path.display().to_string()));
    assert_eq!(v["exists"], json!(true));
    assert_eq!(
        v["keys"]["port"],
        json!({"set": true, "value": 9000, "default": 8080, "restart_required": true})
    );
    assert_eq!(
        v["keys"]["public_ip"],
        json!({"set": false, "value": null, "default": null, "restart_required": true})
    );
    assert_eq!(v["keys"]["shard.max_tokens"]["set"], json!(false));
    assert_eq!(
        v["keys"]["shard.max_tokens"]["restart_required"],
        json!(false)
    );
    assert!(v["keys"].get("no_such_key").is_none());
    assert_eq!(v["errors"][0]["key"], json!("no_such_key"));
    assert_eq!(v["errors"][0]["kind"], json!("unknown_key"));
}

#[test]
fn get_on_a_missing_file_reports_defaults_and_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    let v = serde_json::to_value(ops::get(&path, &["port".into()])).unwrap();
    assert_eq!(v["exists"], json!(false));
    assert_eq!(v["keys"]["port"]["set"], json!(false));
    assert_eq!(v["keys"]["port"]["default"], json!(8080));
    assert!(!path.exists());
}

#[test]
fn set_reports_changed_and_restart_required_keys() {
    let (_d, path) = home_with("port: 8080\n");
    let report = ops::set(
        &path,
        &set_req(&[("port", "9000"), ("shard.max_tokens", "2048")], &[]),
    );
    let v = serde_json::to_value(&report).unwrap();
    assert_eq!(v["written"], json!(true));
    assert_eq!(v["changed"], json!(["port", "shard.max_tokens"]));
    assert_eq!(v["restart_required"], json!(["port"]));
    assert_eq!(v["errors"], json!([]));
    assert!(v.get("warnings").is_none(), "empty warnings are omitted");
}

#[test]
fn set_with_any_error_writes_nothing() {
    let original = "port: 8080\n";
    let (_d, path) = home_with(original);
    let report = ops::set(
        &path,
        &set_req(
            &[
                ("port", "9000"),
                ("no_such_key", "1"),
                ("max_connections", "x"),
            ],
            &[],
        ),
    );
    let v = serde_json::to_value(&report).unwrap();
    assert_eq!(v["written"], json!(false));
    let kinds: Vec<_> = report
        .errors
        .iter()
        .map(|e| (e.key.as_str(), serde_json::to_value(e.kind).unwrap()))
        .collect();
    assert!(
        kinds.contains(&("no_such_key", json!("unknown_key"))),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&("max_connections", json!("invalid_value"))),
        "{kinds:?}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn unset_removes_the_key_so_its_default_applies() {
    let (_d, path) = home_with("# mine\nport: 9000\nlog_level: debug\n");
    let report = ops::set(&path, &set_req(&[], &["port"]));
    assert_eq!(report.changed, vec!["port".to_string()]);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# mine\nlog_level: debug\n"
    );
    let v = serde_json::to_value(ops::get(&path, &["port".into()])).unwrap();
    assert_eq!(v["keys"]["port"]["set"], json!(false));
}

#[test]
fn replace_checks_first_and_keeps_the_old_file_when_the_new_one_is_invalid() {
    let original = "port: 8080\n";
    let (_d, path) = home_with(original);
    let bad = ops::replace(&path, "port: [not, a, port]\n");
    assert!(!bad.written);
    assert!(!bad.errors.is_empty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

    let good = ops::replace(&path, "# new\nport: 9000\n");
    assert!(good.written, "{:?}", good.errors);
    assert_eq!(good.changed, vec!["port".to_string()]);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# new\nport: 9000\n"
    );
}

// ---------------------------------------------------------------------------
// Concurrent writers: every write lands, no reader sees a partial file.
// ---------------------------------------------------------------------------

#[test]
fn concurrent_writers_all_land_and_readers_never_see_a_partial_file() {
    let (_d, path) = home_with("# keep me\nport: 8080\n");
    let done = Arc::new(AtomicBool::new(false));

    let reader = {
        let (path, done) = (path.clone(), done.clone());
        std::thread::spawn(move || {
            let mut reads = 0u32;
            while !done.load(Ordering::Relaxed) {
                let text = std::fs::read_to_string(&path).expect("file always exists");
                assert!(
                    text.starts_with("# keep me\n"),
                    "partial or rewritten file: {text:?}"
                );
                KwaaiNetConfig::from_text(&text).expect("file always parses");
                reads += 1;
            }
            reads
        })
    };

    // Each writer owns one key and writes it repeatedly; a lost update would
    // leave some key at an earlier value or missing.
    let writers: Vec<_> = [
        ("max_connections", 10u32),
        ("dht_replication", 1),
        ("blocks", 1),
        ("shard.max_tokens", 100),
    ]
    .into_iter()
    .map(|(key, base)| {
        let path = path.clone();
        std::thread::spawn(move || {
            for i in 0..20 {
                let r = ops::set(&path, &set_req(&[(key, &(base + i).to_string())], &[]));
                assert!(r.errors.is_empty(), "{key}: {:?}", r.errors);
            }
            (key, base + 19)
        })
    })
    .collect();

    let finals: Vec<_> = writers.into_iter().map(|w| w.join().unwrap()).collect();
    done.store(true, Ordering::Relaxed);
    assert!(reader.join().unwrap() > 0);

    let keys: Vec<String> = finals.iter().map(|(k, _)| k.to_string()).collect();
    let v = serde_json::to_value(ops::get(&path, &keys)).unwrap();
    for (key, last) in finals {
        assert_eq!(v["keys"][key]["value"], json!(last), "{key} lost an update");
    }
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("# keep me\nport: 8080\n"), "{text}");
}

// ---------------------------------------------------------------------------
// Reload: an invalid file is refused and the running copy stays.
// ---------------------------------------------------------------------------

#[test]
fn reload_with_an_invalid_file_keeps_the_running_copy_and_says_why() {
    let (_d, path) = home_with("max_connections: 64\nshard:\n  max_tokens: 300\n");
    let cfg = KwaaiNetConfig::read_from(&path).unwrap().unwrap();
    let store = ConfigStore::new(cfg.clone(), cfg, path.clone());

    // Parses, but fails the checks.
    std::fs::write(&path, "max_connections: 2\nshard:\n  max_tokens: 900\n").unwrap();
    match store.reload() {
        Err(ReloadError::Invalid { problems, .. }) => {
            assert!(
                problems.iter().any(|p| p.key == "max_connections"),
                "{problems:?}"
            )
        }
        other => panic!("expected Invalid, got {other:?}"),
    }
    assert_eq!(store.snapshot().max_connections, 64);
    assert_eq!(store.snapshot().shard.max_tokens, Some(300));

    // Does not parse at all.
    std::fs::write(&path, "max_connections: [\n").unwrap();
    let err = store
        .reload()
        .expect_err("unparseable file must be refused");
    assert!(!err.to_string().is_empty());
    assert_eq!(store.snapshot().max_connections, 64);

    // A valid file afterwards is taken.
    std::fs::write(&path, "max_connections: 64\nshard:\n  max_tokens: 900\n").unwrap();
    let change = store.reload().expect("valid file reloads");
    assert_eq!(change.changed, vec!["shard.max_tokens".to_string()]);
    assert_eq!(store.snapshot().shard.max_tokens, Some(900));
}

// ---------------------------------------------------------------------------
// Serde compatibility with files written by older and newer versions.
// ---------------------------------------------------------------------------

#[test]
fn an_empty_or_comment_only_file_reads_as_defaults() {
    // `default()` also fills in the host name; a file that does not set it leaves it unset.
    let d = KwaaiNetConfig {
        public_name: None,
        ..KwaaiNetConfig::default()
    };
    let defaults = serde_json::to_value(d).unwrap();
    for text in ["", "\n", "# nothing here\n", "---\n", "{}\n", "\u{feff}"] {
        let cfg = KwaaiNetConfig::from_text(text).unwrap_or_else(|e| panic!("{text:?}: {e}"));
        assert_eq!(serde_json::to_value(cfg).unwrap(), defaults, "{text:?}");
    }
}

#[test]
fn absent_keys_take_their_defaults_and_explicit_defaults_read_the_same() {
    let absent = KwaaiNetConfig::from_text("model: m/x\n").unwrap();
    let explicit = KwaaiNetConfig::from_text(&format!(
        "model: m/x\nport: {}\nmax_connections: {}\n",
        absent.port, absent.max_connections
    ))
    .unwrap();
    assert_eq!(
        serde_json::to_value(&absent).unwrap(),
        serde_json::to_value(&explicit).unwrap()
    );
    assert_eq!(absent.port, KwaaiNetConfig::default().port);
}

#[test]
fn empty_sections_read_as_their_defaults() {
    let cfg = KwaaiNetConfig::from_text("shard: {}\nreputation: {}\ncontribute: {}\n").unwrap();
    let d = KwaaiNetConfig::default();
    assert_eq!(
        serde_json::to_value(&cfg.shard).unwrap(),
        serde_json::to_value(&d.shard).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&cfg.contribute).unwrap(),
        serde_json::to_value(&d.contribute).unwrap()
    );
}

#[test]
fn keys_from_a_newer_version_load_and_are_kept_by_a_set() {
    let text = "port: 8080\nfuture_feature:\n  enabled: true\nshard:\n  future_knob: 3\n";
    let (_d, path) = home_with(text);
    assert!(KwaaiNetConfig::from_text(text).is_ok());

    let (check, _) = ops::check_text("config.yaml", text);
    assert!(check.ok, "{:?}", check.errors);
    let warned: Vec<_> = check.warnings.iter().map(|w| w.key.as_str()).collect();
    assert!(warned.contains(&"future_feature.enabled"), "{warned:?}");
    assert!(warned.contains(&"shard.future_knob"), "{warned:?}");

    let report = ops::set(&path, &set_req(&[("port", "9000")], &[]));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(
        after.contains("future_feature:\n  enabled: true\n"),
        "{after}"
    );
    assert!(after.contains("future_knob: 3"), "{after}");
}

#[test]
fn a_file_written_by_this_version_reads_back_identically() {
    let mut cfg = KwaaiNetConfig {
        port: 9100,
        ..KwaaiNetConfig::default()
    };
    cfg.shard.max_tokens = Some(77);
    let text = serde_yaml::to_string(&cfg).unwrap();
    let back = KwaaiNetConfig::from_text(&text).unwrap();
    assert_eq!(
        serde_json::to_value(&cfg).unwrap(),
        serde_json::to_value(&back).unwrap()
    );
}

// ---------------------------------------------------------------------------
// The crate stands alone.
// ---------------------------------------------------------------------------

#[test]
fn kwaai_config_depends_on_no_other_kwaainet_crate() {
    let manifest =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")).unwrap();
    let mut section = String::new();
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            section = line.to_string();
            continue;
        }
        if section.contains("dependencies") {
            let name = line.split(['=', ' ', '.']).next().unwrap_or("");
            assert!(
                !(name.starts_with("kwaai") || name.starts_with("summit")),
                "kwaai-config depends on {name} in {section}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// A problem the file already had does not block other edits or reloads.
// ---------------------------------------------------------------------------

#[test]
fn a_problem_the_file_already_had_does_not_block_an_edit_of_another_key() {
    let (_d, path) = home_with("# mine\nlog_level: verbose\nport: 8080\n");
    let report = ops::set(&path, &set_req(&[("port", "9000")], &[]));
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert!(report.written);
    assert_eq!(report.warnings[0].key, "log_level");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# mine\nlog_level: verbose\nport: 9000\n"
    );
    // Editing the bad key itself to another bad value is still refused.
    let report = ops::set(&path, &set_req(&[("max_connections", "2")], &[]));
    assert!(!report.written);
    assert_eq!(report.errors[0].key, "max_connections");
}

#[test]
fn a_reload_goes_ahead_past_a_problem_the_running_node_started_with() {
    let (_d, path) = home_with("log_level: verbose\nblocks: 4\n");
    let cfg = KwaaiNetConfig::read_from(&path).unwrap().unwrap();
    let store = ConfigStore::new(cfg.clone(), cfg, path.clone());
    std::fs::write(&path, "log_level: verbose\nblocks: 6\n").unwrap();
    let change = store.reload().expect("the bad log_level was already there");
    assert_eq!(change.changed, vec!["blocks".to_string()]);
    let (_, blocks, _) = store.follow_block_range();
    assert_eq!(blocks, 6);
}

#[test]
fn a_knowledge_base_with_a_dot_in_its_name_can_be_edited() {
    let text = "rag_kbs:\n  docs.v2:\n    top_k: 3\n";
    let (_d, path) = home_with(text);
    let before = KwaaiNetConfig::read_from(&path).unwrap().unwrap();
    let mut after = before.clone();
    let kbs = serde_json::to_value(&after.rag_kbs).unwrap();
    assert!(kbs.get("docs.v2").is_some(), "{kbs}");
    let mut kbs = kbs;
    kbs["docs.v2"]["top_k"] = json!(5);
    after.rag_kbs = serde_json::from_value(kbs).unwrap();
    ops::write_diff(&path, &before, &after).unwrap();
    let written = std::fs::read_to_string(&path).unwrap();
    assert_eq!(written, "rag_kbs:\n  docs.v2:\n    top_k: 5\n");
}
