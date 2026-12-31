//! Runs the real `kwaainet` binary in a throwaway home, socket and gRPC port.
//! Start nodes only from [`Home::sealed`]: a default config dials the production bootstraps.

#![allow(dead_code)] // each test file uses its own subset

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// A command that takes longer than this is hung, not slow.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// Dials nobody, announces nothing, ephemeral ports. `announce_self: false` keeps an
/// empty `initial_peers` from falling back to the production bootstraps.
pub const SEALED_CONFIG: &str = "\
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

pub struct Home {
    dir: tempfile::TempDir,
}

pub struct Output {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
    argv: String,
}

impl Output {
    fn context(&self) -> String {
        format!(
            "`kwaainet {}` exited {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
            self.argv,
            self.status.code(),
            self.stdout,
            self.stderr
        )
    }

    pub fn ok(self) -> Self {
        assert!(
            self.status.success(),
            "expected success: {}",
            self.context()
        );
        self
    }

    pub fn fails(self) -> Self {
        assert!(
            !self.status.success(),
            "expected failure: {}",
            self.context()
        );
        self
    }

    pub fn code(self, code: i32) -> Self {
        assert_eq!(self.status.code(), Some(code), "{}", self.context());
        self
    }

    pub fn stdout_has(self, needle: &str) -> Self {
        assert!(
            self.stdout.contains(needle),
            "stdout lacks {needle:?}: {}",
            self.context()
        );
        self
    }

    pub fn stderr_has(self, needle: &str) -> Self {
        assert!(
            self.stderr.contains(needle),
            "stderr lacks {needle:?}: {}",
            self.context()
        );
        self
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {}", self.context()))
    }
}

impl Home {
    /// Nothing on disk: the binary creates what it needs.
    pub fn fresh() -> Self {
        Self {
            dir: tempfile::Builder::new()
                .prefix("kn")
                .tempdir()
                .expect("tempdir"),
        }
    }

    /// A config a node can be started from without touching any network.
    pub fn sealed() -> Self {
        let home = Self::fresh();
        std::fs::write(home.path().join("config.yaml"), SEALED_CONFIG).expect("write config");
        home
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn file(&self, rel: &str) -> PathBuf {
        self.path().join(rel)
    }

    pub fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.file(rel)).unwrap_or_default()
    }

    pub fn pid_file(&self) -> PathBuf {
        self.file("run/kwaainet.pid")
    }

    pub fn recorded_pid(&self) -> Option<u32> {
        self.read("run/kwaainet.pid").trim().parse().ok()
    }

    /// Panics unless the config on disk still keeps a node off every network.
    pub fn assert_sealed(&self) {
        let cfg: serde_yaml::Value =
            serde_yaml::from_str(&self.read("config.yaml")).expect("config.yaml parses");
        let get = |k: &str| cfg.get(k).cloned().unwrap_or(serde_yaml::Value::Null);
        assert_eq!(
            get("announce_self"),
            serde_yaml::Value::Bool(false),
            "unsealed: announce_self"
        );
        assert_eq!(
            get("initial_peers").as_sequence().map(|s| s.len()),
            Some(0),
            "unsealed: initial_peers"
        );
        assert_eq!(
            get("enable_mdns"),
            serde_yaml::Value::Bool(false),
            "unsealed: enable_mdns"
        );
        assert_eq!(
            get("enable_upnp"),
            serde_yaml::Value::Bool(false),
            "unsealed: enable_upnp"
        );
        // `start` reads the map unless given `--model`; both must stay on this machine.
        let map = cfg["health_monitoring"]["api_endpoint"]
            .as_str()
            .unwrap_or("");
        let url = reqwest::Url::parse(map).expect("map endpoint is a URL");
        assert!(
            url.host_str() == Some("127.0.0.1")
                && url.username().is_empty()
                && url.password().is_none(),
            "unsealed: map endpoint {map:?}"
        );
        assert_eq!(get("port"), serde_yaml::Value::from(0), "unsealed: port");
        assert_eq!(
            get("no_relay"),
            serde_yaml::Value::Bool(true),
            "unsealed: no_relay"
        );
        assert_eq!(
            get("trusted_relays").as_sequence().map(|s| s.len()),
            Some(0),
            "unsealed: trusted_relays"
        );
        // Gates the read of the peer cache, which would dial its peers.
        assert_eq!(
            get("decentralized_dht"),
            serde_yaml::Value::Bool(false),
            "unsealed: decentralized_dht"
        );
        let ollama = get("ollama_port").as_u64();
        assert!(
            ollama.is_some_and(|p| p != 11434),
            "unsealed: ollama_port {ollama:?} would reach the developer's Ollama"
        );
    }

    /// Point Ollama and the map at `http`, keeping the rest of the sealed config.
    pub fn sealed_with(http: &FakeHttp, extra: &str) -> Self {
        let swap = |cfg: String, from: &str, to: &str| {
            assert!(cfg.contains(from), "SEALED_CONFIG lost {from:?}");
            cfg.replace(from, to)
        };
        let cfg = swap(
            SEALED_CONFIG.into(),
            "ollama_port: 1\n",
            &format!("ollama_port: {}\n", http.port),
        );
        let cfg = swap(cfg, "http://127.0.0.1:1/", &http.url("/api/v1/state"));
        let home = Self::fresh();
        std::fs::write(home.file("config.yaml"), cfg + extra).expect("write config");
        home.assert_sealed();
        home
    }

    pub fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kwaainet"));
        // Nothing from the developer's environment beyond what a process needs to run.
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
        let tmp = self.path().join("tmp");
        let _ = std::fs::create_dir_all(&tmp);
        cmd.args(args)
            .env("TMPDIR", &tmp)
            .env("TEMP", &tmp)
            .env("TMP", &tmp)
            .env("KWAAINET_HOME", self.path())
            .env("HOME", self.path())
            .env("USERPROFILE", self.path())
            .env("KWAAINET_NO_AUTO_UPDATE", "1")
            .env("KWAAINET_GRPC_PORT", "0")
            .stdin(Stdio::null());
        #[cfg(unix)]
        cmd.env("KWAAINET_SOCKET", self.path().join("ctl.sock"));
        #[cfg(not(unix))]
        cmd.env("KWAAINET_SOCKET", "/ip4/127.0.0.1/tcp/0");
        cmd
    }

    /// Run to completion, killing it after [`COMMAND_TIMEOUT`].
    pub fn run(&self, args: &[&str]) -> Output {
        self.run_cmd(self.cmd(args), args)
    }

    /// [`Home::run`] for a command from [`Home::cmd`] whose environment the test adjusted.
    pub fn run_cmd(&self, mut cmd: Command, args: &[&str]) -> Output {
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn kwaainet");
        let drain = |r: Option<Box<dyn std::io::Read + Send>>| {
            std::thread::spawn(move || {
                let mut s = String::new();
                if let Some(mut r) = r {
                    let _ = r.read_to_string(&mut s);
                }
                s
            })
        };
        let out = drain(child.stdout.take().map(|s| Box::new(s) as _));
        let err = drain(child.stderr.take().map(|s| Box::new(s) as _));
        let deadline = Instant::now() + COMMAND_TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait().expect("wait") {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!(
                    "`kwaainet {}` hung past {COMMAND_TIMEOUT:?}",
                    args.join(" ")
                );
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        Output {
            status,
            stdout: out.join().unwrap(),
            stderr: err.join().unwrap(),
            argv: args.join(" "),
        }
    }
}

/// Poll `cond` until it holds or `timeout` passes.
pub fn wait_for(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    cond()
}

/// A loopback HTTP server answering fixed JSON per path, recording every path asked for.
pub struct FakeHttp {
    pub port: u16,
    hits: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl FakeHttp {
    pub fn serve(routes: Vec<(&'static str, String)>) -> Self {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(&stream);
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    line.clear();
                }
                let path = first.split_whitespace().nth(1).unwrap_or("").to_string();
                // Recorded before replying: the client may exit the moment it has the bytes.
                log.lock().unwrap().push(path.clone());
                let body = routes.iter().find(|(p, _)| *p == path).map(|(_, b)| b);
                let reply = match body {
                    Some(b) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                        b.len()
                    ),
                    None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
                };
                let _ = (&stream).write_all(reply.as_bytes());
            }
        });
        Self { port, hits }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    pub fn hit(&self, path: &str) -> bool {
        self.hits.lock().unwrap().iter().any(|p| p == path)
    }
}

/// Compare `actual` with `tests/golden/<name>`, ignoring CRLF. After an intended
/// change: `KWAAINET_BLESS=1 cargo test -p kwaainet --test <file>`.
pub fn assert_golden(name: &str, actual: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    let actual = actual.replace("\r\n", "\n");
    if std::env::var_os("KWAAINET_BLESS").is_some_and(|v| !v.is_empty()) {
        std::fs::write(&path, &actual).expect("bless golden file");
        return;
    }
    let want = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("golden file {} unreadable: {e}", path.display()))
        .replace("\r\n", "\n");
    assert!(
        actual == want,
        "output differs from {}\n--- want ---\n{want}\n--- got ---\n{actual}\n\
         If intended: KWAAINET_BLESS=1 cargo test -p kwaainet",
        path.display()
    );
}
