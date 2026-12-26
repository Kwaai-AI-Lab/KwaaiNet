//! End to end: every `kwaainet` command that writes config.yaml (#316 T4).
//!
//! * With no node running, each writer edits the file directly, writes only
//!   the keys it changes, and an invalid value leaves the file untouched.
//! * With a node running that predates the config ops, every writer refuses
//!   ("stop it first") and the file is untouched. The node is a stand-in
//!   answering the way an old daemon does.
//! * A `start` refused because a node is already running leaves config.yaml
//!   unchanged, even after it has read the network map and picked a new
//!   model — the behaviour PR #369's `a_refused_start_still_applies_the_map_model`
//!   pins the other way. Until #369 lands this is its replacement; once it
//!   lands, that test flips to assert the same.
//!
//! The daemon-side ops (`config_set` against the real service) are tested in
//! `grpc_server.rs`'s unit tests, where the service is in-process.
//!
//! Every run gets its own KWAAINET_HOME and an environment cleared of the
//! developer's, so nothing here touches a real node.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Dials nobody, announces nothing, ephemeral ports (the #369 sealed config).
const SEALED_CONFIG: &str = "\
announce_self: false
initial_peers: []
trusted_relays: []
enable_upnp: false
enable_mdns: false
port: 0
grpc_port: 0
vpk_enabled: false
ollama_manage: false
ollama_port: 1
no_relay: true
decentralized_dht: false
health_monitoring:
  enabled: false
  api_endpoint: http://127.0.0.1:1/
contribute:
  storage: false
  shards: false
  auto_update: false
";

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn fresh() -> Self {
        Self {
            dir: tempfile::tempdir().expect("tempdir"),
        }
    }

    fn with_config(yaml: &str) -> Self {
        let home = Self::fresh();
        std::fs::write(home.file("config.yaml"), yaml).expect("write config");
        home
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn file(&self, rel: &str) -> PathBuf {
        self.path().join(rel)
    }

    fn config_text(&self) -> String {
        std::fs::read_to_string(self.file("config.yaml")).expect("config.yaml exists")
    }

    fn config(&self) -> serde_yaml::Value {
        serde_yaml::from_str(&self.config_text()).expect("config.yaml parses")
    }

    #[cfg_attr(not(unix), allow(dead_code))] // only the unix-only run-node tests
    fn cmd(&self, args: &[&str]) -> Command {
        cmd_in(self.path(), args)
    }

    fn run(&self, args: &[&str]) -> Run {
        run_in(self.path(), args)
    }
}

/// `kwaainet <args>` for the home at `home`, with only the env a test chooses.
fn cmd_in(home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kwaainet"));
    cmd.env_clear();
    for key in [
        "PATH",
        "SYSTEMROOT",
        "SYSTEMDRIVE",
        "WINDIR",
        "LLVM_PROFILE_FILE",
    ] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    let tmp = home.join("tmp");
    let _ = std::fs::create_dir_all(&tmp);
    cmd.args(args)
        .env("TMPDIR", &tmp)
        .env("TEMP", &tmp)
        .env("TMP", &tmp)
        .env("KWAAINET_HOME", home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("KWAAINET_NO_AUTO_UPDATE", "1")
        .env("KWAAINET_GRPC_PORT", "0")
        .env("RUST_LOG", "off")
        .stdin(Stdio::null());
    #[cfg(unix)]
    cmd.env("KWAAINET_SOCKET", home.join("ctl.sock"));
    cmd
}

/// Run to completion, killing it after a minute: past that it is hung.
fn run_in(home: &Path, args: &[&str]) -> Run {
    let mut child = cmd_in(home, args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("kwaainet ran");
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().expect("try_wait").is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("`kwaainet {}` hung", args.join(" "));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Run {
        argv: args.join(" "),
        out: child.wait_with_output().expect("collect output"),
    }
}

struct Run {
    argv: String,
    out: Output,
}

impl Run {
    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.out.stdout).into_owned()
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.out.stderr).into_owned()
    }

    fn context(&self) -> String {
        format!(
            "`kwaainet {}` exited {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
            self.argv,
            self.out.status.code(),
            self.stdout(),
            self.stderr()
        )
    }

    fn ok(self) -> Self {
        assert!(self.out.status.success(), "{}", self.context());
        self
    }

    fn fails(self) -> Self {
        assert!(
            !self.out.status.success(),
            "expected failure: {}",
            self.context()
        );
        self
    }

    fn says(self, needle: &str) -> Self {
        let all = format!("{}{}", self.stdout(), self.stderr());
        assert!(
            all.contains(needle),
            "missing {needle:?}: {}",
            self.context()
        );
        self
    }
}

fn yaml(text: &str) -> serde_yaml::Value {
    serde_yaml::from_str(text).expect("test YAML parses")
}

fn at<'a>(v: &'a serde_yaml::Value, path: &str) -> Option<&'a serde_yaml::Value> {
    path.split('.').try_fold(v, |cur, k| cur.get(k))
}

// ---------------------------------------------------------------------------
// No node running: every writer edits the file
// ---------------------------------------------------------------------------

#[test]
fn on_a_fresh_home_config_set_writes_only_that_key() {
    let home = Home::fresh();
    home.run(&["config", "set", "blocks", "4"])
        .ok()
        .says("Set blocks = 4")
        .says("No node is running");
    assert_eq!(home.config(), yaml("blocks: 4\n"), "no defaults folded in");
}

#[test]
fn config_set_of_a_nested_key_does_not_fold_its_siblings() {
    let home = Home::with_config("blocks: 4\n");
    home.run(&["config", "set", "shard.max_tokens", "77"]).ok();
    assert_eq!(
        home.config(),
        yaml("blocks: 4\nshard:\n  max_tokens: 77\n"),
        "shard.backend and friends must stay absent"
    );
}

#[test]
fn an_invalid_value_is_refused_and_the_file_is_unchanged() {
    let original = "# operator's note\nblocks: 4\n";
    let home = Home::with_config(original);
    home.run(&["config", "set", "max_connections", "3"])
        .fails()
        .says("max_connections must be at least 8");
    home.run(&["config", "set", "no_such_key", "1"])
        .fails()
        .says("Unknown config key 'no_such_key'");
    assert_eq!(home.config_text(), original, "byte-for-byte unchanged");
}

#[test]
fn health_enable_and_disable_edit_the_file() {
    let home = Home::with_config("blocks: 4\n");
    home.run(&["health-disable"])
        .ok()
        .says("No node is running");
    assert_eq!(
        home.config(),
        yaml("blocks: 4\nhealth_monitoring:\n  enabled: false\n"),
        "only the flag, none of health_monitoring's defaults"
    );
    home.run(&["health-enable"]).ok();
    assert_eq!(
        at(&home.config(), "health_monitoring.enabled"),
        Some(&true.into())
    );
}

#[test]
fn vpk_enable_and_disable_edit_the_file() {
    let home = Home::with_config("blocks: 4\n");
    home.run(&["vpk", "enable", "--mode", "eve", "--port", "7555"])
        .ok()
        .says("No node is running");
    assert_eq!(
        home.config(),
        yaml("blocks: 4\nvpk_enabled: true\nvpk_mode: eve\nvpk_local_port: 7555\n")
    );
    home.run(&["vpk", "disable"]).ok();
    assert_eq!(home.config(), yaml("blocks: 4\nvpk_enabled: false\n"));
}

#[test]
fn storage_init_and_destroy_edit_the_file() {
    let home = Home::with_config("blocks: 4\n");
    home.run(&["storage", "init", "--capacity-gb", "2"]).ok();
    let cfg = home.config();
    assert_eq!(at(&cfg, "vpk_enabled"), Some(&true.into()));
    assert_eq!(at(&cfg, "vpk_mode"), Some(&"eve".into()));
    assert_eq!(at(&cfg, "storage.capacity_gb"), Some(&2.0.into()));
    assert_eq!(at(&cfg, "blocks"), Some(&4.into()), "other keys kept");

    home.run(&["storage", "destroy", "--yes"])
        .ok()
        .says("Storage configuration cleared");
    let cfg = home.config();
    assert_eq!(at(&cfg, "storage"), None, "storage section removed");
    assert_eq!(at(&cfg, "vpk_enabled"), Some(&false.into()));
    assert_eq!(at(&cfg, "vpk_mode"), None);
}

#[test]
fn rag_connect_eve_edits_only_that_kb() {
    let home = Home::with_config(
        "blocks: 4\nrag_kbs:\n  docs:\n    tenant_id: t1\n    storage_url: local\n  other:\n    tenant_id: t2\n",
    );
    let eve = "12D3KooWDpJ7As7BWAwRMfu1VU2WCqNjvq387JEYKDBj4kx6nXTN";
    home.run(&["rag", "connect-eve", eve, "--kb", "docs"]).ok();
    assert_eq!(
        home.config(),
        yaml(&format!(
            "blocks: 4\nrag_kbs:\n  docs:\n    tenant_id: t1\n    eve_peer_id: {eve}\n  other:\n    tenant_id: t2\n"
        ))
    );
}

#[test]
fn rag_connect_eve_to_a_missing_kb_leaves_the_file_alone() {
    let original = "blocks: 4\n";
    let home = Home::with_config(original);
    home.run(&[
        "rag",
        "connect-eve",
        "12D3KooWDpJ7As7BWAwRMfu1VU2WCqNjvq387JEYKDBj4kx6nXTN",
        "--kb",
        "nope",
    ])
    .fails()
    .says("not initialised");
    assert_eq!(home.config_text(), original);
}

#[test]
fn calibrate_apply_edits_the_file() {
    let home = Home::with_config("port: 9000\n");
    let run = home.run(&["calibrate", "--apply", "min"]).ok();
    // The value depends on this machine; the command prints what it applied.
    let stdout = run.stdout();
    let applied: u64 = stdout
        .lines()
        .find_map(|l| l.split("blocks = ").nth(1))
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or_else(|| panic!("no 'blocks = N' line: {}", run.context()));
    assert_eq!(
        home.config(),
        yaml(&format!("port: 9000\nblocks: {applied}\n"))
    );
}

// ---------------------------------------------------------------------------
// A node running that predates the config ops: refuse, never write behind it
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod old_daemon {
    use super::*;
    use kwaai_rpc::auth::RequireBearer;
    use kwaai_rpc::v1::{
        error::Code, kwaai_net_server::KwaaiNet, kwaai_net_server::KwaaiNetServer, server_frame,
        ChatMessage, ChatToken, ClientFrame, PingReply, PingRequest, ServerFrame,
    };
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;
    use tonic::{Request, Response, Status, Streaming};

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// Answers every frame as a daemon without the config ops would.
    #[derive(Clone)]
    struct Old {
        code: Code,
        message: &'static str,
        seen: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[tonic::async_trait]
    impl KwaaiNet for Old {
        type SessionStream = ReceiverStream<Result<ServerFrame, Status>>;
        type ChatStream = ReceiverStream<Result<ChatToken, Status>>;

        async fn session(
            &self,
            request: Request<Streaming<ClientFrame>>,
        ) -> Result<Response<Self::SessionStream>, Status> {
            let mut inbound = request.into_inner();
            let (tx, rx) = mpsc::channel(4);
            let me = self.clone();
            tokio::spawn(async move {
                while let Ok(Some(f)) = inbound.message().await {
                    me.seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = tx
                        .send(Ok(ServerFrame {
                            id: f.id,
                            body: Some(server_frame::Body::Error(kwaai_rpc::v1::Error {
                                code: me.code as i32,
                                message: me.message.into(),
                            })),
                        }))
                        .await;
                }
            });
            Ok(Response::new(ReceiverStream::new(rx)))
        }

        async fn chat(
            &self,
            _request: Request<Streaming<ChatMessage>>,
        ) -> Result<Response<Self::ChatStream>, Status> {
            Err(Status::unimplemented("old"))
        }

        async fn ping(&self, _r: Request<PingRequest>) -> Result<Response<PingReply>, Status> {
            Ok(Response::new(PingReply::default()))
        }
    }

    /// Serve `old` on `home`'s socket and make the home look held: a token,
    /// and a PID file naming a live process (this test's). Nothing here ever
    /// runs `stop`, which would signal that PID.
    async fn serve(home: &Home, old: Old) -> tokio::sync::oneshot::Sender<()> {
        let run = home.file("run");
        std::fs::create_dir_all(&run).unwrap();
        kwaai_rpc::auth::write_token_file(&kwaai_rpc::auth::token_path(&run), TOKEN).unwrap();
        std::fs::write(run.join("kwaainet.pid"), std::process::id().to_string()).unwrap();
        let listener = tokio::net::UnixListener::bind(run.join("kwaai.sock")).unwrap();
        let incoming = tokio_stream::wrappers::UnixListenerStream::new(listener);
        let svc = KwaaiNetServer::with_interceptor(old, RequireBearer::new(TOKEN));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(svc)
                .serve_with_incoming_shutdown(incoming, async {
                    let _ = rx.await;
                }),
        );
        tx
    }

    async fn every_writer_refuses(code: Code, message: &'static str) {
        let original = "blocks: 4\nrag_kbs:\n  docs:\n    tenant_id: t1\n";
        let home = Home::with_config(original);
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _stop = serve(
            &home,
            Old {
                code,
                message,
                seen: seen.clone(),
            },
        )
        .await;

        let writers: &[&[&str]] = &[
            &["config", "set", "shard.max_tokens", "50"],
            &["health-disable"],
            &["vpk", "enable", "--mode", "eve"],
            &["vpk", "disable"],
            &["calibrate", "--apply", "min"],
            &[
                "rag",
                "connect-eve",
                "12D3KooWDpJ7As7BWAwRMfu1VU2WCqNjvq387JEYKDBj4kx6nXTN",
                "--kb",
                "docs",
            ],
        ];
        for argv in writers {
            // The stand-in runs on this runtime; the command blocks.
            let h = home.path().to_path_buf();
            let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
            let run = tokio::task::spawn_blocking(move || {
                let a: Vec<&str> = argv.iter().map(String::as_str).collect();
                run_in(&h, &a)
            })
            .await
            .unwrap();
            run.fails()
                .says("predates live config changes")
                .says("kwaainet stop");
            assert_eq!(
                home.config_text(),
                original,
                "a refused write changed the file"
            );
        }
        assert!(
            seen.load(std::sync::atomic::Ordering::SeqCst) >= writers.len(),
            "the writers never reached the node — the refusal proves nothing"
        );
    }

    /// What an old daemon really answers: prost dropped the unknown oneof arm.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_daemon_that_sees_a_missing_body_is_refused() {
        every_writer_refuses(Code::InvalidArgument, "ClientFrame missing body").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_daemon_that_says_unimplemented_is_refused() {
        every_writer_refuses(Code::Unimplemented, "not here").await;
    }
}

// ---------------------------------------------------------------------------
// A refused `start` leaves config.yaml unchanged
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod refused_start {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::sync::{Arc, Mutex};

    const MAP_REPO: &str = "https://huggingface.co/unsloth/Llama-3.1-8B-Instruct";

    /// Ollama and the network map on one loopback port: Ollama has
    /// `llama3.1:8b`, the map has the matching entry. Records the paths hit.
    struct FakeHttp {
        port: u16,
        hits: Arc<Mutex<Vec<String>>>,
    }

    impl FakeHttp {
        fn serve() -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let hits = Arc::new(Mutex::new(Vec::new()));
            let seen = hits.clone();
            let map = serde_json::json!({"model_reports": [{
                "short_name": "Llama-3.1-8B-Instruct",
                "dht_prefix": "Llama-3-1-8B-Instruct-hf",
                "repository": MAP_REPO,
                "num_blocks": 32,
                "server_rows": [{}, {}],
            }]})
            .to_string();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let mut line = String::new();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    if reader.read_line(&mut line).is_err() {
                        continue;
                    }
                    // Drain the headers.
                    let mut h = String::new();
                    while reader.read_line(&mut h).is_ok() && h != "\r\n" && !h.is_empty() {
                        h.clear();
                    }
                    let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                    let path = path.split('?').next().unwrap_or("").to_string();
                    seen.lock().unwrap().push(path.clone());
                    let (status, body) = match path.as_str() {
                        "/api/tags" => (
                            "200 OK",
                            r#"{"models":[{"name":"llama3.1:8b"}]}"#.to_string(),
                        ),
                        "/api/v1/state" => ("200 OK", map.clone()),
                        _ => ("404 Not Found", String::new()),
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
            Self { port, hits }
        }

        fn hit(&self, path: &str) -> bool {
            self.hits.lock().unwrap().iter().any(|p| p == path)
        }
    }

    /// The sealed config pointed at `http`, with an Ollama model the map
    /// would replace.
    fn home_for(http: &FakeHttp) -> Home {
        let cfg = SEALED_CONFIG
            .replace("ollama_port: 1\n", &format!("ollama_port: {}\n", http.port))
            .replace(
                "http://127.0.0.1:1/",
                &format!("http://127.0.0.1:{}/api/v1/state", http.port),
            );
        assert!(
            cfg.contains(&http.port.to_string()),
            "the sealed config lost its HTTP keys"
        );
        Home::with_config(&(cfg + "model: qwen2.5:7b\n"))
    }

    fn alive(pid: u32) -> bool {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn wait_for(budget: Duration, mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        done()
    }

    fn recorded_pid(home: &Home) -> Option<u32> {
        std::fs::read_to_string(home.file("run/kwaainet.pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    /// Kills whatever node a test left running, whatever happened.
    struct Reaper<'a> {
        home: &'a Home,
        child: Option<std::process::Child>,
    }

    impl Drop for Reaper<'_> {
        fn drop(&mut self) {
            if let Some(pid) = recorded_pid(self.home).filter(|p| *p != std::process::id()) {
                let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
            }
            if let Some(mut c) = self.child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    fn spawn_run_node(home: &Home) -> std::process::Child {
        std::fs::create_dir_all(home.file("logs")).unwrap();
        let log = std::fs::File::create(home.file("logs/test-run-node.log")).unwrap();
        use std::os::unix::process::CommandExt;
        home.cmd(&["run-node", "--no-contribute"])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            // Its own process group, so no signal to it reaches the harness.
            .process_group(0)
            .spawn()
            .expect("spawn run-node")
    }

    fn wait_until_running(home: &Home, pid: u32) {
        let up = wait_for(Duration::from_secs(60), || {
            recorded_pid(home) == Some(pid) && home.file("run/kwaai.sock").exists()
        });
        assert!(
            up,
            "run-node never came up; log:\n{}",
            std::fs::read_to_string(home.file("logs/test-run-node.log")).unwrap_or_default()
        );
    }

    /// The flipped form of #369's `a_refused_start_still_applies_the_map_model`:
    /// start reads the map and picks a new model, is refused because a node
    /// is running, and config.yaml is byte-for-byte what it was.
    #[test]
    fn a_refused_start_leaves_config_yaml_unchanged() {
        let http = FakeHttp::serve();
        let home = home_for(&http);
        let mut reaper = Reaper {
            home: &home,
            child: Some(spawn_run_node(&home)),
        };
        let pid = reaper.child.as_ref().unwrap().id();
        wait_until_running(&home, pid);
        let before = home.config_text();

        home.run(&["start", "--daemon", "--no-contribute"])
            .fails()
            .says("Switching model  qwen2.5:7b  →  llama3.1:8b")
            .says("already running");
        // Positive control: the map was really consulted, so the old code
        // would have written the new model here.
        assert!(http.hit("/api/tags") && http.hit("/api/v1/state"));
        assert_eq!(
            home.config_text(),
            before,
            "a refused start changed config.yaml"
        );
        assert_eq!(
            recorded_pid(&home),
            Some(pid),
            "the running node was disturbed"
        );

        home.run(&["stop"]).ok();
        let mut child = reaper.child.take().unwrap();
        assert!(wait_for(Duration::from_secs(30), || child
            .try_wait()
            .ok()
            .flatten()
            .is_some()));
    }

    /// The other side of the same change: a start that goes ahead still
    /// persists the map's model — only the three model keys, never a flag.
    #[test]
    fn a_start_that_goes_ahead_persists_only_the_model_keys() {
        let http = FakeHttp::serve();
        let home = home_for(&http);
        let reaper = Reaper {
            home: &home,
            child: None,
        };
        let before = home.config();

        home.run(&["start", "--daemon", "--no-contribute"])
            .ok()
            .says("Switching model  qwen2.5:7b  →  llama3.1:8b")
            .says("KwaaiNet daemon started");
        let after = home.config();
        assert_eq!(at(&after, "model"), Some(&"llama3.1:8b".into()));
        assert_eq!(
            at(&after, "model_dht_prefix"),
            Some(&"Llama-3-1-8B-Instruct-hf".into())
        );
        assert_eq!(at(&after, "model_repository"), Some(&MAP_REPO.into()));
        let strip = |v: &serde_yaml::Value| {
            let mut m = v.as_mapping().unwrap().clone();
            for k in ["model", "model_dht_prefix", "model_repository"] {
                m.remove(k);
            }
            m
        };
        assert_eq!(strip(&after), strip(&before), "only the model keys changed");

        let pid = wait_for(Duration::from_secs(30), || recorded_pid(&home).is_some())
            .then(|| recorded_pid(&home))
            .flatten();
        home.run(&["stop"]).ok();
        if let Some(pid) = pid {
            assert!(
                wait_for(Duration::from_secs(30), || !alive(pid)),
                "the daemon outlived stop"
            );
        }
        drop(reaper);
    }
}
