//! The rag writers through the daemon, end to end (#316, T6).
//!
//! The daemon under test is this crate's real gRPC service with its real RAG
//! handlers, in this process, on an ephemeral loopback port under a fresh
//! `KWAAINET_HOME` (no config, identity key or `run/` state). The `kwaainet`
//! binary runs as a child process against it, exactly as an operator runs it,
//! so its stdout, stderr and exit status are what a person sees, and a signal
//! sent to its process group is a real one. Embedding goes to an in-process
//! stand-in for Ollama. No docker, no network beyond loopback.
//!
//! What a command prints is compared with goldens captured from the binary at
//! base `fccf6e17`, which wrote the KB itself (`tests/golden/rag/README.md`).
//! The `KWAAINET_HOME` path and tenant UUIDs are masked, as are any elapsed
//! times, percentages and rates. Each golden comparison has a positive
//! control: the same comparison against the golden with one line changed must
//! fail.
//!
//! Cases: (a) ingest progress output; (b) a CLI ingest is visible to the
//! next gRPC rag_query with no restart; (c) delete-doc reaches rag_query and
//! `rag docs`; (d) destroy evicts the daemon's cached store before it removes
//! a file, and a re-created KB of the same name is empty; (e) cancellation by
//! SIGINT to the CLI's process group, and by a client dropping its session;
//! (f) no daemon, and a daemon too old for the writer frames; (g) the new
//! fields and frames between old and new code, both ways; (h) an Eve KB's
//! ingest and query go through the daemon.

#[cfg(unix)]
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use kwaai_rpc::v1::{
    rag_note, rag_reembed_request, rag_sync_reply, Cancel, Error as WireError, RagDeleteRequest,
    RagDestroyRequest, RagIngestOptions, RagIngestReply, RagInitRequest, RagReembedRequest,
    RagSyncFile, RagSyncRequest,
};
#[cfg(unix)]
use tokio::io::AsyncBufReadExt as _;

use super::*;
use crate::rpc_client::{Locator, RpcClient, RpcError};

/// The binary under test, built by cargo for this test run.
fn kwaainet_bin() -> PathBuf {
    // Unit tests of a binary crate get no CARGO_BIN_EXE_*; the binary sits
    // beside the `deps/` directory this test executable runs from, and cargo
    // builds it for `cargo test -p kwaainet` (the package has integration
    // tests). Fail loudly rather than test nothing.
    let exe = std::env::current_exe().expect("test executable path");
    let bin = exe
        .parent()
        .and_then(Path::parent)
        .expect("target profile dir")
        .join(format!("kwaainet{}", std::env::consts::EXE_SUFFIX));
    assert!(
        bin.is_file(),
        "{} is missing: run these tests with `cargo test -p kwaainet`, which builds the binary",
        bin.display()
    );
    // `cargo test --bin kwaainet` rebuilds this test executable but not the
    // binary: a binary older than the crate's sources would test old code.
    fn newest(dir: &Path) -> std::time::SystemTime {
        std::fs::read_dir(dir)
            .expect("read src")
            .flatten()
            .map(|e| {
                let p = e.path();
                if p.is_dir() {
                    newest(&p)
                } else {
                    e.metadata().and_then(|m| m.modified()).expect("mtime")
                }
            })
            .max()
            .unwrap_or(std::time::UNIX_EPOCH)
    }
    let built = std::fs::metadata(&bin)
        .and_then(|m| m.modified())
        .expect("mtime");
    assert!(
        built >= newest(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src")),
        "{} is older than the kwaai-cli sources: run `cargo build -p kwaainet` (or \
         `cargo test -p kwaainet`, which builds it) first",
        bin.display()
    );
    bin
}

const GOLDEN_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/rag");
const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/rag/handbook.txt"
);
const KB: &str = "chartest";
/// A per-step cap, so a lost reply fails the test instead of hanging it.
const STEP: Duration = Duration::from_secs(60);

/// The fixture's bytes in a new file at `to`. Not `fs::copy`: that copies
/// the fixture's permission bits, and a checkout may hold it read-only,
/// which a test that later rewrites the file must not inherit.
fn place_fixture(to: &Path) {
    std::fs::write(to, std::fs::read(FIXTURE).expect("read the fixture"))
        .expect("place the fixture");
}

async fn within<T>(what: &str, f: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(STEP, f)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

// ---------------------------------------------------------------------------
// a gated stand-in embedder
// ---------------------------------------------------------------------------

/// An embedder that answers like [`spawn_fake_embedder`] but holds every
/// request carrying the fixture's text until `open` is set, counting those
/// it holds. The init probe never carries it, so init always completes.
struct Gate {
    url: String,
    open: Arc<tokio::sync::watch::Sender<bool>>,
    held: Arc<AtomicUsize>,
}

async fn spawn_gated_embedder() -> Gate {
    use axum::{extract::State, routing::post, Json, Router};

    #[derive(Clone)]
    struct St {
        open: tokio::sync::watch::Receiver<bool>,
        held: Arc<AtomicUsize>,
    }

    async fn embed(
        State(st): State<St>,
        Json(req): Json<serde_json::Value>,
    ) -> Json<serde_json::Value> {
        let texts: Vec<String> = req["input"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t.as_str().map(str::to_string))
            .collect();
        if texts
            .iter()
            .any(|t| t.contains("KwaaiNet is a distributed"))
        {
            st.held.fetch_add(1, AtomicOrdering::SeqCst);
            let mut open = st.open.clone();
            let _ = open.wait_for(|o| *o).await;
        }
        let embeddings: Vec<Vec<f32>> = texts
            .iter()
            .map(|t| {
                let mut v = vec![1.0f32; 8];
                for b in t.bytes() {
                    v[(b % 8) as usize] += 1.0;
                }
                v
            })
            .collect();
        Json(serde_json::json!({ "embeddings": embeddings }))
    }

    let (tx, rx) = tokio::sync::watch::channel(false);
    let held = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind gated embedder");
    let addr = listener.local_addr().expect("gated embedder addr");
    let app = Router::new()
        .route("/api/embed", post(embed))
        .with_state(St {
            open: rx,
            held: held.clone(),
        });
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Gate {
        url: format!("http://{addr}"),
        open: Arc::new(tx),
        held,
    }
}

// ---------------------------------------------------------------------------
// the bed: a daemon on a fresh home, and the binary pointed at it
// ---------------------------------------------------------------------------

struct Bed {
    tmp: tempfile::TempDir,
    port: u16,
    embed: String,
    grpc: GrpcServerHandle,
    /// The identity the bed's node runs with, attached as the node does at
    /// start. In memory only: the home holds no identity.key.
    peer: libp2p::PeerId,
    // Drop order: the server goes before the env guard, so its files under
    // the temporary home are cleaned up while that home is still current.
    _ollama: OllamaGuard,
    _env: EnvGuard,
    _serial: tokio::sync::MutexGuard<'static, ()>,
}

impl Bed {
    async fn new() -> Self {
        let serial = TEST_LOCK.lock().await;
        let embed = spawn_fake_embedder().await;
        Self::start(serial, embed).await
    }

    async fn with_embedder(url: &str) -> Self {
        let serial = TEST_LOCK.lock().await;
        Self::start(serial, url.to_string()).await
    }

    async fn start(serial: tokio::sync::MutexGuard<'static, ()>, embed: String) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let env = EnvGuard::set(tmp.path());
        let ollama = OllamaGuard::set(&embed);
        let port = ephemeral_port();
        let grpc = spawn_on_tcp_port(KwaaiNetConfig::default(), port);
        let peer = libp2p::identity::Keypair::generate_ed25519()
            .public()
            .to_peer_id();
        grpc.attach_identity(peer);
        let up = wait_for(Duration::from_secs(5), || tcp_accepting(port)).await;
        assert!(up, "the daemon never came up on 127.0.0.1:{port}");
        Self {
            tmp,
            port,
            embed,
            grpc,
            peer,
            _ollama: ollama,
            _env: env,
            _serial: serial,
        }
    }

    fn home(&self) -> &Path {
        self.tmp.path()
    }

    fn command(&self, args: &[&str]) -> tokio::process::Command {
        cli_command(self.home(), Some(self.port), &self.embed, args)
    }

    async fn cli(&self, args: &[&str]) -> Output {
        within(
            &format!("kwaainet {}", args.join(" ")),
            self.command(args).output(),
        )
        .await
        .expect("run kwaainet")
    }

    async fn rpc(&self) -> RpcClient {
        RpcClient::connect_with(&Locator {
            home: self.home().to_path_buf(),
            port_override: Some(self.port),
        })
        .await
        .expect("connect to the daemon under test")
    }

    /// Documents a gRPC rag_query returns for `text` — what a GUI query sees.
    async fn query_docs(&self, kb: &str, text: &str) -> Vec<String> {
        let replies = within(
            "rag_query",
            self.rpc()
                .await
                .call(client_frame::Body::RagQuery(RagQueryRequest {
                    kb: kb.into(),
                    text: text.into(),
                    ..Default::default()
                })),
        )
        .await
        .expect("rag_query");
        replies
            .into_iter()
            .find_map(|b| match b {
                server_frame::Body::RagQuery(q) => {
                    Some(q.chunks.into_iter().map(|c| c.doc).collect())
                }
                _ => None,
            })
            .expect("a RagQueryReply")
    }

    /// The KBs rag_status lists, with their documents.
    async fn status(&self) -> Vec<(String, Vec<(String, u32)>)> {
        let replies = within(
            "rag_status",
            self.rpc()
                .await
                .call(client_frame::Body::RagStatus(RagStatusRequest::default())),
        )
        .await
        .expect("rag_status");
        replies
            .into_iter()
            .find_map(|b| match b {
                server_frame::Body::RagStatus(s) => Some(
                    s.kbs
                        .into_iter()
                        .map(|k| {
                            (
                                k.name,
                                k.documents
                                    .into_iter()
                                    .map(|d| (d.name, d.chunks))
                                    .collect(),
                            )
                        })
                        .collect(),
                ),
                _ => None,
            })
            .expect("a RagStatusUpdate")
    }

    /// `rag init` then `rag ingest` of the fixture, through the binary.
    async fn init_and_ingest(&self) {
        let o = self.cli(&["rag", "init", "--kb", KB]).await;
        assert!(o.status.success(), "init: {}", text(&o));
        let o = self.cli(&["rag", "ingest", FIXTURE, "--kb", KB]).await;
        assert!(o.status.success(), "ingest: {}", text(&o));
    }

    /// Writes in flight, per KB, as the daemon counts them.
    fn writes_in_flight(&self) -> usize {
        self.grpc
            .rag
            .writers
            .lock()
            .unwrap()
            .values()
            .map(|w| w.active)
            .sum()
    }

    /// Wait for every write to end — the daemon has aborted or finished it.
    async fn writes_drain(&self) {
        let drained = wait_for(Duration::from_secs(15), || async {
            self.writes_in_flight() == 0
        })
        .await;
        assert!(
            drained,
            "the daemon still runs {} write(s)",
            self.writes_in_flight()
        );
    }
}

/// `kwaainet <args>` for `home`, with only the environment the goldens were
/// captured with.
fn cli_command(
    home: &Path,
    port: Option<u16>,
    embed: &str,
    args: &[&str],
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(kwaainet_bin());
    cmd.args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("KWAAINET_HOME", home)
        .env("OLLAMA_BASE_URL", embed)
        .env("RUST_LOG", "warn")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(tmp) = std::env::var_os("TMPDIR") {
        cmd.env("TMPDIR", tmp);
    }
    if let Some(port) = port {
        cmd.env(GRPC_PORT_ENV, port.to_string());
    }
    cmd
}

fn text(o: &Output) -> String {
    format!(
        "exit={:?}\n--- stdout\n{}--- stderr\n{}",
        o.status,
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

// ---------------------------------------------------------------------------
// goldens
// ---------------------------------------------------------------------------

/// One command's output, as a golden records it.
#[derive(Debug, Clone, PartialEq)]
struct Golden {
    stdout: String,
    stderr: String,
    exit: String,
}

fn golden(case: &str) -> Golden {
    let read = |ext: &str| {
        let path = format!("{GOLDEN_DIR}/{case}.{ext}");
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
    };
    Golden {
        stdout: read("stdout"),
        stderr: read("stderr"),
        exit: read("exit").trim().to_string(),
    }
}

fn exit_of(status: std::process::ExitStatus) -> String {
    if let Some(code) = status.code() {
        return code.to_string();
    }
    #[cfg(unix)]
    if let Some(sig) = status.signal() {
        return format!("signal {sig}");
    }
    "unknown".to_string()
}

fn observed(stdout: &[u8], stderr: &[u8], status: std::process::ExitStatus, home: &Path) -> Golden {
    Golden {
        stdout: mask(&String::from_utf8_lossy(stdout), home),
        stderr: mask(&String::from_utf8_lossy(stderr), home),
        exit: exit_of(status),
    }
}

/// Mask what differs between runs: the home path, tenant UUIDs, and any
/// elapsed time (`1.2s`), percentage (`45%`) or rate (`3.1 MB/s`).
fn mask(text: &str, home: &Path) -> String {
    let text = text.replace(&*home.to_string_lossy(), "<HOME>");
    let mut out = String::with_capacity(text.len());
    for word in text.split_inclusive(|c: char| c.is_whitespace() || c == '(' || c == ')') {
        let (core, tail) = match word.find(|c: char| c.is_whitespace() || c == '(' || c == ')') {
            Some(i) => word.split_at(i),
            None => (word, ""),
        };
        out.push_str(&mask_word(core));
        out.push_str(tail);
    }
    out
}

fn mask_word(w: &str) -> String {
    let is_uuid = w.len() == 36
        && w.char_indices().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        });
    if is_uuid {
        return "<TENANT>".into();
    }
    let number = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit() || c == '.');
    if let Some(n) = w.strip_suffix('s') {
        if number(n) && n.contains('.') {
            return "<ELAPSED>".into();
        }
    }
    if let Some(n) = w.strip_suffix('%') {
        if number(n) {
            return "<PCT>".into();
        }
    }
    if w.ends_with("/s") {
        return "<RATE>".into();
    }
    w.to_string()
}

/// Compare `got` with `want`, naming the first difference.
fn diff(want: &Golden, got: &Golden) -> Result<(), String> {
    for (stream, w, g) in [
        ("stdout", &want.stdout, &got.stdout),
        ("stderr", &want.stderr, &got.stderr),
        ("exit", &want.exit, &got.exit),
    ] {
        if w == g {
            continue;
        }
        let (wl, gl): (Vec<&str>, Vec<&str>) = (w.lines().collect(), g.lines().collect());
        let at = wl
            .iter()
            .zip(&gl)
            .position(|(a, b)| a != b)
            .unwrap_or(wl.len().min(gl.len()));
        return Err(format!(
            "{stream} differs at line {}:\n  want: {:?}\n  got:  {:?}\n--- want\n{w}--- got\n{g}",
            at + 1,
            wl.get(at),
            gl.get(at)
        ));
    }
    Ok(())
}

#[track_caller]
fn assert_golden(case: &str, o: &Output, home: &Path) {
    let got = observed(&o.stdout, &o.stderr, o.status, home);
    if let Err(e) = diff(&golden(case), &got) {
        panic!("{case}: {e}");
    }
}

/// The positive control: `case`'s golden with one stdout line changed must
/// not match what was observed.
#[track_caller]
fn assert_control_fails(case: &str, o: &Output, home: &Path) {
    let mut bad = golden(case);
    let lines: Vec<&str> = bad.stdout.lines().collect();
    let target = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .expect("a non-empty line");
    let mut changed: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    changed[target].push_str(" (changed)");
    bad.stdout = changed.join("\n") + "\n";
    assert_ne!(bad, golden(case), "the control did not change the golden");
    let got = observed(&o.stdout, &o.stderr, o.status, home);
    assert!(
        diff(&bad, &got).is_err(),
        "{case}: a golden with one line changed still matched — the comparison cannot fail"
    );
}

#[test]
fn the_mask_hides_volatile_fields_only() {
    let home = Path::new("/tmp/h");
    assert_eq!(
        mask(
            "at /tmp/h/rag (tenant 543ab0f5-702b-4f9c-835a-2db6c1de1de2) 1.5s 45% 3.1 MB/s 9 chunks\n",
            home
        ),
        "at <HOME>/rag (tenant <TENANT>) <ELAPSED> <PCT> 3.1 <RATE> 9 chunks\n"
    );
}

// ---------------------------------------------------------------------------
// (a)(b) init and ingest
// ---------------------------------------------------------------------------

/// `rag init` and `rag ingest` print what the base printed, and the document
/// the CLI ingested is in the next gRPC query — the daemon had already cached
/// the KB's index (an earlier query opened it), and no restart happened.
#[tokio::test(flavor = "multi_thread")]
async fn init_and_ingest_print_what_the_base_did_and_the_daemon_serves_the_document() {
    let bed = Bed::new().await;

    let o = bed.cli(&["rag", "init", "--kb", KB]).await;
    assert_golden("init", &o, bed.home());
    assert_control_fails("init", &o, bed.home());
    let o = bed.cli(&["rag", "init", "--kb", KB]).await;
    assert_golden("init_again", &o, bed.home());

    // Opens and caches the (empty) KB's store in the daemon.
    assert!(bed.query_docs(KB, "distributed inference").await.is_empty());
    let data_dir = bed.home().join("rag").join(KB);
    assert!(
        bed.grpc.rag.stores.lock().await.contains_key(&data_dir),
        "the query should have cached the store"
    );

    let o = bed.cli(&["rag", "ingest", FIXTURE, "--kb", KB]).await;
    assert_golden("ingest", &o, bed.home());
    assert_control_fails("ingest", &o, bed.home());

    let docs = bed.query_docs(KB, "distributed inference").await;
    assert!(docs.contains(&"handbook.txt".to_string()), "{docs:?}");
    let status = bed.status().await;
    assert_eq!(
        status,
        vec![(KB.to_string(), vec![("handbook.txt".to_string(), 9)])]
    );
}

// ---------------------------------------------------------------------------
// (c) delete-doc
// ---------------------------------------------------------------------------

/// `rag delete-doc` prints what the base printed, and the next gRPC query and
/// `rag docs` no longer see the document.
#[tokio::test(flavor = "multi_thread")]
async fn delete_doc_is_reflected_in_the_next_query_and_docs() {
    let bed = Bed::new().await;
    bed.init_and_ingest().await;
    assert!(bed
        .query_docs(KB, "distributed inference")
        .await
        .contains(&"handbook.txt".to_string()));

    let o = bed
        .cli(&["rag", "delete-doc", "handbook.txt", "--yes", "--kb", KB])
        .await;
    assert_golden("delete_doc", &o, bed.home());
    assert_control_fails("delete_doc", &o, bed.home());

    assert!(
        bed.query_docs(KB, "distributed inference").await.is_empty(),
        "the deleted document is still served"
    );
    let o = bed.cli(&["rag", "docs", "--kb", KB]).await;
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("No documents ingested yet"),
        "{}",
        text(&o)
    );

    let o = bed
        .cli(&["rag", "delete-doc", "handbook.txt", "--yes", "--kb", KB])
        .await;
    assert_golden("delete_doc_missing", &o, bed.home());
}

// ---------------------------------------------------------------------------
// (d) destroy
// ---------------------------------------------------------------------------

/// `rag destroy` of a KB the daemon has open: the daemon closes its cached
/// store before it removes a file, rag_status stops listing the KB, and a KB
/// re-created under the same name holds nothing of the old one.
#[tokio::test(flavor = "multi_thread")]
async fn destroy_evicts_the_cached_store_first_and_leaves_nothing_of_the_old_kb() {
    let bed = Bed::new().await;
    bed.init_and_ingest().await;
    assert!(!bed.query_docs(KB, "distributed inference").await.is_empty());
    let data_dir = bed.home().join("rag").join(KB);
    assert!(bed.grpc.rag.stores.lock().await.contains_key(&data_dir));
    assert!(data_dir.is_dir());

    let o = bed.cli(&["rag", "destroy", "--yes", "--kb", KB]).await;
    assert_golden("destroy", &o, bed.home());
    assert_control_fails("destroy", &o, bed.home());

    assert_eq!(
        bed.grpc.rag.events.lock().unwrap().clone(),
        vec![
            format!("evict {}", data_dir.display()),
            format!("remove {}", data_dir.display()),
        ],
        "the cached store must be closed before any file is removed"
    );
    assert!(!bed.grpc.rag.stores.lock().await.contains_key(&data_dir));
    assert!(!data_dir.exists(), "{} survived", data_dir.display());
    assert!(
        bed.status().await.iter().all(|(name, _)| name != KB),
        "rag_status still lists the destroyed KB"
    );

    let o = bed.cli(&["rag", "destroy", "--yes", "--kb", KB]).await;
    assert_golden("destroy_missing", &o, bed.home());
    let o = bed.cli(&["rag", "ingest", FIXTURE, "--kb", KB]).await;
    assert_golden("ingest_uninit", &o, bed.home());

    // The same name again: a new, empty KB.
    let o = bed.cli(&["rag", "init", "--kb", KB]).await;
    assert!(o.status.success(), "{}", text(&o));
    assert!(
        bed.query_docs(KB, "distributed inference").await.is_empty(),
        "the re-created KB serves the old index"
    );
    let o = bed.cli(&["rag", "docs", "--kb", KB]).await;
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("No documents ingested yet"),
        "{}",
        text(&o)
    );
    assert_eq!(bed.status().await, vec![(KB.to_string(), vec![])]);
}

/// Open a session, start an ingest of the fixture into `kb` that asks for
/// notes, and return once the daemon reports that embedding has started.
/// The session stays open for as long as the returned parts are held.
async fn ingest_until_embedding(
    bed: &Bed,
    kb: &str,
) -> (
    tokio::sync::mpsc::Sender<ClientFrame>,
    tonic::Streaming<ServerFrame>,
) {
    let doc = std::fs::read(FIXTURE).expect("fixture");
    let mut client = authed_client(bed.port).await;
    let (tx, rx) = tokio::sync::mpsc::channel::<ClientFrame>(8);
    tx.send(ClientFrame {
        id: 1,
        body: Some(client_frame::Body::RagIngest(RagIngestRequest {
            kb: kb.into(),
            doc_name: "handbook.txt".into(),
            size: doc.len() as u64,
            notes: true,
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    tx.send(ClientFrame {
        id: 1,
        body: Some(piece(&doc)),
    })
    .await
    .unwrap();
    let mut stream = client
        .session(ReceiverStream::new(rx))
        .await
        .expect("open Session")
        .into_inner();
    within("embedding to start", async {
        loop {
            let frame = stream.next().await.expect("session open").expect("frame");
            match frame.body {
                Some(server_frame::Body::RagProgress(p))
                    if p.phase == RagPhase::Embedding as i32 =>
                {
                    break
                }
                Some(server_frame::Body::Error(e)) => panic!("ingest failed: {e:?}"),
                _ => {}
            }
        }
    })
    .await;
    (tx, stream)
}

/// Destroy refuses — it does not wait — while an ingest into the KB is in
/// flight, and goes ahead once the ingest has ended. Its request may leave
/// every field at its default (KB "default").
#[tokio::test(flavor = "multi_thread")]
async fn destroy_refuses_while_an_ingest_into_the_kb_is_in_flight() {
    let gate = spawn_gated_embedder().await;
    let bed = Bed::with_embedder(&gate.url).await;
    let o = bed.cli(&["rag", "init"]).await;
    assert!(o.status.success(), "{}", text(&o));

    let (tx, mut stream) = ingest_until_embedding(&bed, "").await;
    let refused = within(
        "destroy during ingest",
        bed.rpc()
            .await
            .call(client_frame::Body::RagDestroy(RagDestroyRequest::default())),
    )
    .await
    .expect_err("destroy must refuse while the ingest runs");
    match &refused {
        RpcError::Op { code, message } => {
            assert_eq!(*code, ErrorCode::Unavailable, "{message}");
            assert!(message.contains("write(s) in flight"), "{message}");
        }
        other => panic!("expected UNAVAILABLE, got {other:?}"),
    }
    // The CLI says the same, and its KB is untouched.
    let o = bed.cli(&["rag", "destroy", "--yes"]).await;
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("write(s) in flight"),
        "{}",
        text(&o)
    );
    // The "default" KB lives in `rag/` itself.
    assert!(bed.home().join("rag").is_dir());
    assert!(bed.status().await.iter().any(|(n, _)| n == "default"));

    tx.send(ClientFrame {
        id: 2,
        body: Some(client_frame::Body::Cancel(Cancel { target_id: 1 })),
    })
    .await
    .unwrap();
    within("the ingest to end", async {
        while let Some(Ok(f)) = stream.next().await {
            if f.id == 1 && matches!(f.body, Some(server_frame::Body::Error(_))) {
                break;
            }
        }
    })
    .await;
    // No waiting: once the client is told the ingest is over, the KB is free.
    assert_eq!(
        bed.writes_in_flight(),
        0,
        "the KB is still claimed after the reply"
    );

    within(
        "destroy after the ingest",
        bed.rpc()
            .await
            .call(client_frame::Body::RagDestroy(RagDestroyRequest::default())),
    )
    .await
    .expect("destroy once nothing writes");
    assert!(bed.status().await.is_empty());
    let _ = gate.open.send(true);
}

// ---------------------------------------------------------------------------
// (e) cancellation
// ---------------------------------------------------------------------------

/// SIGINT to the CLI's process group mid-ingest: the CLI prints what the base
/// printed and dies of SIGINT as the base did, the daemon aborts the ingest,
/// and no part of the document is visible afterwards.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn sigint_to_the_cli_process_group_cancels_the_ingest_as_the_base_did() {
    let gate = spawn_gated_embedder().await;
    let bed = Bed::with_embedder(&gate.url).await;
    let o = bed.cli(&["rag", "init", "--kb", KB]).await;
    assert!(o.status.success(), "{}", text(&o));

    let mut cmd = bed.command(&["rag", "ingest", FIXTURE, "--kb", KB]);
    cmd.process_group(0);
    let mut child = cmd.spawn().expect("spawn kwaainet");
    let pgid = nix::unistd::Pid::from_raw(child.id().expect("child pid") as i32);
    let mut stdout = tokio::io::BufReader::new(child.stdout.take().unwrap());
    let mut stderr = child.stderr.take().unwrap();

    // Interrupt once the CLI has shown that embedding started and the daemon
    // is holding the first batch — the point the base golden was captured at.
    let mut seen = Vec::new();
    within("the CLI to start embedding", async {
        loop {
            let mut line = String::new();
            let n = stdout.read_line(&mut line).await.expect("read stdout");
            assert!(
                n > 0,
                "the CLI ended early: {}",
                String::from_utf8_lossy(&seen)
            );
            seen.extend_from_slice(line.as_bytes());
            if line.trim() == "Ingesting……" {
                break;
            }
        }
    })
    .await;
    let held = wait_for(Duration::from_secs(10), || async {
        gate.held.load(AtomicOrdering::SeqCst) > 0
    })
    .await;
    assert!(held, "the daemon never reached the embedder");
    nix::sys::signal::killpg(pgid, nix::sys::signal::Signal::SIGINT).expect("SIGINT the group");
    let signalled = Instant::now();

    let mut rest = Vec::new();
    let mut err = Vec::new();
    within("the CLI to exit", async {
        use tokio::io::AsyncReadExt as _;
        stdout.read_to_end(&mut rest).await.unwrap();
        stderr.read_to_end(&mut err).await.unwrap();
    })
    .await;
    let status = within("the CLI to exit", child.wait()).await.unwrap();
    // Well inside the CLI's 5 s grace: the daemon answered its Cancel. A CLI
    // that sent none would wait the grace out (and still die of SIGINT).
    assert!(
        signalled.elapsed() < Duration::from_secs(3),
        "the CLI took {:?} to exit: its Cancel was not answered",
        signalled.elapsed()
    );
    seen.extend(rest);
    let o = Output {
        status,
        stdout: seen,
        stderr: err,
    };
    assert_golden("ingest_sigint", &o, bed.home());
    assert_control_fails("ingest_sigint", &o, bed.home());

    // The daemon aborted rather than finishing once the embedder answered.
    bed.writes_drain().await;
    let _ = gate.open.send(true);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(bed.status().await, vec![(KB.to_string(), vec![])]);
    assert!(bed.query_docs(KB, "distributed inference").await.is_empty());
    let o = bed.cli(&["rag", "docs", "--kb", KB]).await;
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("No documents ingested yet"),
        "{}",
        text(&o)
    );
}

/// A client that drops its session mid-ingest — past the upload, while the
/// daemon embeds — ends the ingest: nothing of the document is visible. The
/// control: the same ingest, not dropped, is visible to the same probes.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_dropping_its_session_mid_ingest_aborts_it() {
    let gate = spawn_gated_embedder().await;
    let bed = Bed::with_embedder(&gate.url).await;
    let o = bed.cli(&["rag", "init", "--kb", KB]).await;
    assert!(o.status.success(), "{}", text(&o));

    let (tx, stream) = ingest_until_embedding(&bed, KB).await;
    assert_eq!(bed.writes_in_flight(), 1);
    drop(stream);
    drop(tx);
    bed.writes_drain().await;
    let _ = gate.open.send(true);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(bed.status().await, vec![(KB.to_string(), vec![])]);
    assert!(bed.query_docs(KB, "distributed inference").await.is_empty());

    // Control: kept open, the same ingest completes and is seen.
    let reply: RagIngestReply = ingest_doc(
        bed.port,
        KB,
        "handbook.txt",
        &std::fs::read(FIXTURE).unwrap(),
    )
    .await;
    assert_eq!(reply.chunks_ingested, 9);
    assert_eq!(
        bed.status().await,
        vec![(KB.to_string(), vec![("handbook.txt".to_string(), 9)])]
    );
    assert!(!bed.query_docs(KB, "distributed inference").await.is_empty());
}

// ---------------------------------------------------------------------------
// (f) no daemon, and a daemon too old
// ---------------------------------------------------------------------------

/// Every writer, as the binary runs it, for KB "default" with `folder` to
/// sync from.
fn writer_commands(folder: &str) -> Vec<Vec<String>> {
    let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    vec![
        v(&["rag", "init"]),
        v(&["rag", "ingest", FIXTURE]),
        v(&["rag", "delete-doc", "handbook.txt", "--yes"]),
        v(&["rag", "destroy", "--yes"]),
        v(&["rag", "sync", folder]),
        v(&["rag", "reembed-vectors"]),
        v(&["rag", "graph", "chunk-tag"]),
    ]
}

/// With no node running, every writer fails with "node not running" and
/// writes nothing: the KB's directory is never created.
#[tokio::test(flavor = "multi_thread")]
async fn with_no_daemon_every_writer_fails_clearly_and_writes_nothing() {
    let _serial = TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let folder = tempfile::tempdir().expect("sync folder");
    place_fixture(&folder.path().join("a.txt"));
    {
        // A KB in config, so the commands that read it first get past that.
        let _env = EnvGuard::set(tmp.path());
        save_local_kb(tmp.path(), None);
    }
    let data_dir = tmp.path().join("ragdata");

    for args in writer_commands(&folder.path().to_string_lossy()) {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let o = within(
            "kwaainet with no daemon",
            cli_command(tmp.path(), None, "http://127.0.0.1:9", &args).output(),
        )
        .await
        .unwrap();
        assert_eq!(o.status.code(), Some(1), "{args:?}: {}", text(&o));
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(
            err.contains(crate::rpc_client::NOT_RUNNING),
            "{args:?}: {}",
            text(&o)
        );
        assert!(!data_dir.exists(), "{args:?} wrote {}", data_dir.display());
    }
}

/// A daemon that predates the writer frames, on the wire: it decodes each
/// ClientFrame with the base's message definitions (below), so a frame it
/// does not know arrives with no body and is answered INVALID_ARGUMENT
/// "ClientFrame missing body", exactly as `session` does. Its rag_status
/// carries no rag_api_version. Every frame it decodes is recorded.
#[derive(Clone)]
struct OldDaemon {
    seen: Arc<std::sync::Mutex<Vec<String>>>,
    /// What its rag_status reports; 0 is a real old daemon. The control
    /// variant reports 1 and must then receive the write.
    version: u32,
}

#[tonic::async_trait]
impl KwaaiNet for OldDaemon {
    type ChatStream = tokio_stream::wrappers::ReceiverStream<Result<ChatToken, Status>>;
    type SessionStream = tokio_stream::wrappers::ReceiverStream<Result<ServerFrame, Status>>;

    async fn session(
        &self,
        request: Request<Streaming<ClientFrame>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        let mut inbound = request.into_inner();
        let (tx, rx) = mpsc::channel(16);
        let me = self.clone();
        tokio::spawn(async move {
            while let Ok(Some(frame)) = inbound.message().await {
                // Through the bytes, as an old binary would read them.
                let old = <old::ClientFrame as ::prost::Message>::decode(
                    kwaai_rpc::prost::Message::encode_to_vec(&frame).as_slice(),
                )
                .expect("an old daemon decodes every new frame");
                let reply = match old.body {
                    Some(old::Body::RagStatus(_)) => {
                        me.seen.lock().unwrap().push("rag_status".into());
                        let update = old::RagStatusUpdate { kbs: vec![] };
                        let mut status = <RagStatusUpdate as kwaai_rpc::prost::Message>::decode(
                            ::prost::Message::encode_to_vec(&update).as_slice(),
                        )
                        .expect("a new client decodes an old status");
                        status.rag_api_version = me.version;
                        vec![
                            server_frame::Body::RagStatus(status),
                            server_frame::Body::Done(Done {}),
                        ]
                    }
                    Some(other) => {
                        me.seen.lock().unwrap().push(format!("{other:?}"));
                        vec![server_frame::Body::Error(WireError {
                            code: ErrorCode::Internal as i32,
                            message: "the stub does not serve this op".into(),
                        })]
                    }
                    None => {
                        me.seen.lock().unwrap().push("missing body".into());
                        vec![server_frame::Body::Error(WireError {
                            code: ErrorCode::InvalidArgument as i32,
                            message: "ClientFrame missing body".into(),
                        })]
                    }
                };
                for body in reply {
                    let _ = tx
                        .send(Ok(ServerFrame {
                            id: old.id,
                            body: Some(body),
                        }))
                        .await;
                }
            }
        });
        Ok(Response::new(tokio_stream::wrappers::ReceiverStream::new(
            rx,
        )))
    }

    async fn chat(
        &self,
        _request: Request<Streaming<ChatMessage>>,
    ) -> Result<Response<Self::ChatStream>, Status> {
        Err(Status::unimplemented("stub"))
    }

    async fn ping(&self, _request: Request<PingRequest>) -> Result<Response<PingReply>, Status> {
        Ok(Response::new(PingReply::default()))
    }
}

/// Serve `daemon` on a loopback port for `home`, with a token file there.
async fn serve_old_daemon(daemon: OldDaemon, home: &Path) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    std::fs::create_dir_all(home.join("run")).unwrap();
    std::fs::write(home.join("run").join("kwaainet.token"), "0".repeat(64)).unwrap();
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(KwaaiNetServer::new(daemon))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await;
    });
    port
}

/// Against a daemon without the writer frames, every writer fails with the
/// "too old" message — not a hang, not a raw gRPC status — having sent it
/// nothing but the capability probe. Each new frame sent to it directly is
/// RpcError::TooOld. The control: the same stub claiming version 1 is sent
/// the write.
#[tokio::test(flavor = "multi_thread")]
async fn against_a_daemon_without_the_writer_frames_every_writer_says_too_old() {
    let _serial = TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let folder = tempfile::tempdir().expect("sync folder");
    place_fixture(&folder.path().join("a.txt"));
    {
        let _env = EnvGuard::set(tmp.path());
        save_local_kb(tmp.path(), None);
    }
    let stub = OldDaemon {
        seen: Arc::default(),
        version: 0,
    };
    let port = serve_old_daemon(stub.clone(), tmp.path()).await;

    for args in writer_commands(&folder.path().to_string_lossy()) {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        stub.seen.lock().unwrap().clear();
        let o = within(
            "kwaainet against an old daemon",
            cli_command(tmp.path(), Some(port), "http://127.0.0.1:9", &args).output(),
        )
        .await
        .unwrap();
        assert_eq!(o.status.code(), Some(1), "{args:?}: {}", text(&o));
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(
            err.contains("predates this command") && err.contains("kwaainet restart"),
            "{args:?}: {}",
            text(&o)
        );
        assert_eq!(
            stub.seen.lock().unwrap().clone(),
            vec!["rag_status".to_string()],
            "{args:?} sent a write to a daemon too old for it"
        );
    }

    let loc = Locator {
        home: tmp.path().to_path_buf(),
        port_override: Some(port),
    };
    let mut rpc = RpcClient::connect_with(&loc).await.unwrap();
    for body in [
        client_frame::Body::RagDestroy(RagDestroyRequest::default()),
        client_frame::Body::RagSync(RagSyncRequest::default()),
        client_frame::Body::RagReembed(RagReembedRequest::default()),
    ] {
        let e = within("a new frame to an old daemon", rpc.call(body))
            .await
            .expect_err("an old daemon cannot serve it");
        assert!(matches!(e, RpcError::TooOld), "{e:?}");
        assert!(e.to_string().contains("predates this command"), "{e}");
    }

    // Control: told version 1, the CLI sends the write.
    let control = OldDaemon {
        seen: Arc::default(),
        version: 1,
    };
    let port = serve_old_daemon(control.clone(), tmp.path()).await;
    let o = within(
        "kwaainet against the control stub",
        cli_command(
            tmp.path(),
            Some(port),
            "http://127.0.0.1:9",
            &["rag", "destroy", "--yes"],
        )
        .output(),
    )
    .await
    .unwrap();
    assert_eq!(
        control.seen.lock().unwrap().clone(),
        vec!["rag_status".to_string(), "missing body".to_string()],
        "{}",
        text(&o)
    );
}

// ---------------------------------------------------------------------------
// (g) the wire, old ↔ new
// ---------------------------------------------------------------------------

/// The base's (`fccf6e17`) definitions of the RAG messages this change
/// extends, field for field, so bytes can cross between old and new code.
/// The variant names mirror the generated ones.
#[allow(clippy::enum_variant_names)]
mod old {
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct ClientFrame {
        #[prost(uint64, tag = "1")]
        pub id: u64,
        #[prost(oneof = "Body", tags = "20, 21, 22, 24, 25")]
        pub body: Option<Body>,
    }
    #[derive(Clone, PartialEq, ::prost::Oneof)]
    pub enum Body {
        #[prost(message, tag = "20")]
        RagStatus(RagStatusRequest),
        #[prost(message, tag = "21")]
        RagInit(RagInitRequest),
        #[prost(message, tag = "22")]
        RagIngest(RagIngestRequest),
        #[prost(message, tag = "24")]
        RagIngestData(RagIngestData),
        #[prost(message, tag = "25")]
        RagDelete(RagDeleteRequest),
    }
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct ServerFrame {
        #[prost(uint64, tag = "1")]
        pub id: u64,
        #[prost(oneof = "ServerBody", tags = "20, 21, 22, 24")]
        pub body: Option<ServerBody>,
    }
    #[derive(Clone, PartialEq, ::prost::Oneof)]
    pub enum ServerBody {
        #[prost(message, tag = "20")]
        RagStatus(RagStatusUpdate),
        #[prost(message, tag = "21")]
        RagInit(RagInitReply),
        #[prost(message, tag = "22")]
        RagProgress(RagProgress),
        #[prost(message, tag = "24")]
        RagIngest(RagIngestReply),
    }
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct RagStatusRequest {}
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct RagKb {
        #[prost(string, tag = "1")]
        pub name: String,
        #[prost(string, tag = "2")]
        pub embed_model: String,
        #[prost(bool, tag = "3")]
        pub remote: bool,
    }
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct RagStatusUpdate {
        #[prost(message, repeated, tag = "1")]
        pub kbs: Vec<RagKb>,
    }
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct RagInitRequest {
        #[prost(string, tag = "1")]
        pub kb: String,
        #[prost(string, tag = "2")]
        pub embed_model: String,
    }
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct RagInitReply {
        #[prost(message, optional, tag = "1")]
        pub kb: Option<RagKb>,
    }
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct RagIngestRequest {
        #[prost(string, tag = "1")]
        pub kb: String,
        #[prost(string, tag = "2")]
        pub doc_name: String,
        #[prost(uint64, tag = "3")]
        pub size: u64,
    }
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct RagIngestData {
        #[prost(bytes = "vec", tag = "1")]
        pub data: Vec<u8>,
    }
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct RagProgress {
        #[prost(int32, tag = "1")]
        pub phase: i32,
        #[prost(uint32, tag = "2")]
        pub done: u32,
        #[prost(uint32, tag = "3")]
        pub total: u32,
        #[prost(string, tag = "4")]
        pub detail: String,
    }
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct RagIngestReply {
        #[prost(uint32, tag = "1")]
        pub chunks_ingested: u32,
        #[prost(uint32, tag = "2")]
        pub vectors_uploaded: u32,
    }
    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct RagDeleteRequest {
        #[prost(string, tag = "1")]
        pub kb: String,
        #[prost(string, tag = "2")]
        pub doc_name: String,
    }
}

/// The old definitions derive with this crate's own `prost` (0.12), the new
/// ones come from kwaai-rpc's (0.13): only the bytes cross, as on the wire.
trait Wire: Sized {
    fn bytes(&self) -> Vec<u8>;
    fn parse(b: &[u8]) -> Self;
}

macro_rules! wire {
    (old: $($o:ty),*; new: $($n:ty),*) => {
        $(impl Wire for $o {
            fn bytes(&self) -> Vec<u8> { ::prost::Message::encode_to_vec(self) }
            fn parse(b: &[u8]) -> Self { ::prost::Message::decode(b).expect("decodes") }
        })*
        $(impl Wire for $n {
            fn bytes(&self) -> Vec<u8> { kwaai_rpc::prost::Message::encode_to_vec(self) }
            fn parse(b: &[u8]) -> Self { kwaai_rpc::prost::Message::decode(b).expect("decodes") }
        })*
    };
}

wire!(
    old: old::ClientFrame, old::ServerFrame, old::RagStatusRequest, old::RagStatusUpdate,
        old::RagInitRequest, old::RagInitReply, old::RagIngestRequest, old::RagProgress,
        old::RagIngestReply;
    new: ClientFrame, ServerFrame, RagStatusRequest, RagStatusUpdate, RagInitRequest,
        RagInitReply, RagIngestRequest, RagProgress, RagIngestReply, RagIngestOptions
);

fn recode<A: Wire, B: Wire>(a: &A) -> B {
    B::parse(&a.bytes())
}

/// New → old: every field an old daemon or GUI knows arrives intact, the
/// new ones are skipped, and a frame it does not know arrives with its id
/// and no body (the "ClientFrame missing body" path).
#[test]
fn new_fields_and_frames_reach_old_code_intact() {
    let init: old::RagInitRequest = recode(&RagInitRequest {
        kb: "k".into(),
        embed_model: "m".into(),
        rag_dir: "/abs/dir".into(),
        notes: true,
    });
    assert_eq!(
        init,
        old::RagInitRequest {
            kb: "k".into(),
            embed_model: "m".into()
        }
    );

    let ingest: old::RagIngestRequest = recode(&RagIngestRequest {
        kb: "k".into(),
        doc_name: "d.txt".into(),
        size: 42,
        options: Some(RagIngestOptions {
            chunk_size: Some(500),
            chunk_overlap: Some(0),
            min_chunk_len: Some(5),
            chunk_strategy: "paragraph".into(),
            surr_mode: "full".into(),
            doc_meta: [("a".to_string(), "b".to_string())].into(),
            doc_schema_yaml: "type: Book\n".into(),
            extract_entities: true,
            inference_url: "http://x".into(),
            extraction_model: "m".into(),
            sync: Some(RagSyncFile {
                doc_name: "d.txt".into(),
                file_path: "/f/d.txt".into(),
                mtime_secs: 1,
                file_size: 42,
            }),
        }),
        notes: true,
    });
    assert_eq!(
        ingest,
        old::RagIngestRequest {
            kb: "k".into(),
            doc_name: "d.txt".into(),
            size: 42
        }
    );

    let reply: old::RagIngestReply = recode(&RagIngestReply {
        chunks_ingested: 9,
        vectors_uploaded: 8,
        notes: vec![RagNote {
            text: "t".into(),
            level: rag_note::Level::Warning as i32,
        }],
    });
    assert_eq!(
        reply,
        old::RagIngestReply {
            chunks_ingested: 9,
            vectors_uploaded: 8
        }
    );

    let progress: old::RagProgress = recode(&RagProgress {
        phase: RagPhase::Embedding as i32,
        done: 3,
        total: 9,
        detail: "kb".into(),
        vectors_uploaded: 3,
    });
    assert_eq!((progress.phase, progress.done, progress.total), (3, 3, 9));

    let status: old::RagStatusUpdate = recode(&RagStatusUpdate {
        kbs: vec![RagKb {
            name: "k".into(),
            ..Default::default()
        }],
        rag_api_version: 1,
    });
    assert_eq!(status.kbs[0].name, "k");

    let init_reply: old::RagInitReply = recode(&RagInitReply {
        kb: Some(RagKb {
            name: "k".into(),
            embed_model: "m".into(),
            ..Default::default()
        }),
        embed_dim: 8,
        data_dir: "/d".into(),
        tenant_id: "t".into(),
        already_initialised: true,
    });
    assert_eq!(init_reply.kb.unwrap().embed_model, "m");

    // New request frames, even with every field at its default.
    for body in [
        client_frame::Body::RagDestroy(RagDestroyRequest::default()),
        client_frame::Body::RagSync(RagSyncRequest::default()),
        client_frame::Body::RagReembed(RagReembedRequest::default()),
    ] {
        let frame = ClientFrame {
            id: 7,
            body: Some(body.clone()),
        };
        let seen_old: old::ClientFrame = recode(&frame);
        assert_eq!(seen_old.id, 7);
        assert_eq!(seen_old.body, None, "{body:?}");
        // And new code still sees the (empty) body: the tag is on the wire.
        let seen_new: ClientFrame = recode(&frame);
        assert_eq!(seen_new.body, Some(body));
    }
    // A new reply body reaches an old client as no body; only a request that
    // set `notes` (new clients) is ever sent rag_note.
    for body in [
        server_frame::Body::RagNote(RagNote::default()),
        server_frame::Body::RagDestroy(Default::default()),
        server_frame::Body::RagSync(Default::default()),
        server_frame::Body::RagReembed(Default::default()),
    ] {
        let seen_old: old::ServerFrame = recode(&ServerFrame {
            id: 7,
            body: Some(body),
        });
        assert_eq!((seen_old.id, seen_old.body), (7, None));
    }
}

/// Old → new: an old GUI's requests decode with every new field absent,
/// which the daemon treats as the behaviour that GUI always had; an old
/// daemon's replies decode with the new fields at their defaults (version 0,
/// which the CLI refuses as too old).
#[test]
fn old_messages_decode_with_new_fields_absent() {
    let init: RagInitRequest = recode(&old::RagInitRequest {
        kb: "k".into(),
        embed_model: String::new(),
    });
    assert_eq!((init.rag_dir.as_str(), init.notes), ("", false));

    let ingest: RagIngestRequest = recode(&old::RagIngestRequest {
        kb: "k".into(),
        doc_name: "d.txt".into(),
        size: 3,
    });
    assert_eq!((ingest.options, ingest.notes), (None, false));

    let status: RagStatusRequest = recode(&old::RagStatusRequest {});
    assert!(!status.capabilities_only);
    let update: RagStatusUpdate = recode(&old::RagStatusUpdate { kbs: vec![] });
    assert_eq!(update.rag_api_version, 0);

    let reply: RagIngestReply = recode(&old::RagIngestReply {
        chunks_ingested: 2,
        vectors_uploaded: 2,
    });
    assert!(reply.notes.is_empty());
    let progress: RagProgress = recode(&old::RagProgress {
        phase: 1,
        done: 1,
        total: 2,
        detail: String::new(),
    });
    assert_eq!(progress.vectors_uploaded, 0);
    let init_reply: RagInitReply = recode(&old::RagInitReply { kb: None });
    assert_eq!(
        (
            init_reply.embed_dim,
            init_reply.tenant_id.as_str(),
            init_reply.already_initialised
        ),
        (0, "", false)
    );

    let frame: ClientFrame = recode(&old::ClientFrame {
        id: 3,
        body: Some(old::Body::RagDelete(old::RagDeleteRequest {
            kb: String::new(),
            doc_name: "d".into(),
        })),
    });
    assert!(matches!(frame.body, Some(client_frame::Body::RagDelete(_))));
}

/// Absent, empty and present-but-zero ingest options: absent and empty are
/// the daemon's defaults (what every client before them got); an overlap of
/// 0 is a real choice and survives the wire; a chunk size of 0 is refused.
#[test]
fn ingest_options_absent_empty_and_zero() {
    let defaults = kwaai_rag::chunker::ChunkConfig::default();
    let empty = ingest_options(&RagIngestOptions::default()).unwrap();
    assert_eq!(
        (
            empty.chunk_cfg.chunk_size,
            empty.chunk_cfg.chunk_overlap,
            empty.chunk_cfg.min_chunk_len
        ),
        (
            defaults.chunk_size,
            defaults.chunk_overlap,
            defaults.min_chunk_len
        )
    );
    assert!(empty.doc_meta.is_empty());

    let zero_overlap: RagIngestOptions = recode(&RagIngestOptions {
        chunk_overlap: Some(0),
        ..Default::default()
    });
    assert_eq!(zero_overlap.chunk_overlap, Some(0));
    assert_eq!(
        ingest_options(&zero_overlap)
            .unwrap()
            .chunk_cfg
            .chunk_overlap,
        0
    );
    let absent: RagIngestOptions = recode(&RagIngestOptions::default());
    assert_eq!(absent.chunk_overlap, None);

    let e = ingest_options(&RagIngestOptions {
        chunk_size: Some(0),
        ..Default::default()
    })
    .err()
    .expect("a zero chunk size is refused");
    assert_eq!(
        classify_rag_error(&e.to_string()),
        ErrorCode::InvalidArgument
    );
}

/// The new ops served with every field at its default, as an old-style or
/// minimal client would send them: KB "default", sync plan of nothing,
/// reembed of everything with no notes, destroy of "default".
#[tokio::test(flavor = "multi_thread")]
async fn the_new_ops_serve_requests_with_default_fields() {
    let bed = Bed::new().await;
    let o = bed.cli(&["rag", "init"]).await;
    assert!(o.status.success(), "{}", text(&o));
    let doc = std::fs::read(FIXTURE).unwrap();
    assert_eq!(
        ingest_doc(bed.port, "", "handbook.txt", &doc)
            .await
            .chunks_ingested,
        9
    );

    let sync = |apply_deletes| RagSyncRequest {
        apply_deletes,
        ..Default::default()
    };
    for apply in [false, true] {
        let replies = bed
            .rpc()
            .await
            .call(client_frame::Body::RagSync(sync(apply)))
            .await
            .expect("rag_sync");
        assert_eq!(
            replies,
            vec![server_frame::Body::RagSync(RagSyncReply::default())],
            "nothing was synced, so nothing is planned or deleted"
        );
    }

    let replies = bed
        .rpc()
        .await
        .call(client_frame::Body::RagReembed(RagReembedRequest::default()))
        .await
        .expect("rag_reembed");
    assert!(
        !replies
            .iter()
            .any(|b| matches!(b, server_frame::Body::RagNote(_))),
        "notes were not asked for: {replies:?}"
    );
    let done = replies
        .iter()
        .find_map(|b| match b {
            server_frame::Body::RagReembed(r) => Some(*r),
            _ => None,
        })
        .expect("a RagReembedReply");
    assert_eq!((done.chunks_total, done.vectors_uploaded), (9, 9));
    // Re-embedded in place: the document is still served.
    assert!(!bed.query_docs("", "distributed inference").await.is_empty());

    bed.rpc()
        .await
        .call(client_frame::Body::RagDestroy(RagDestroyRequest::default()))
        .await
        .expect("rag_destroy");
    assert!(bed.status().await.is_empty());
}

/// `rag sync` through the daemon: a pass ingests the folder, an unchanged
/// pass skips it, and a pass after one file changed and one went away
/// replaces the first and (with --delete) removes the second — the next
/// gRPC query sees exactly that. The lines are the base's
/// (`/tmp`-independent ones compared exactly).
#[tokio::test(flavor = "multi_thread")]
async fn sync_goes_through_the_daemon_and_the_query_sees_each_pass() {
    let bed = Bed::new().await;
    let o = bed.cli(&["rag", "init", "--kb", KB]).await;
    assert!(o.status.success(), "{}", text(&o));
    let folder = tempfile::tempdir().unwrap();
    let dir = folder.path().to_string_lossy().into_owned();
    place_fixture(&folder.path().join("a.txt"));
    place_fixture(&folder.path().join("b.txt"));

    let o = bed.cli(&["rag", "sync", &dir, "--kb", KB]).await;
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(o.status.success(), "{}", text(&o));
    assert!(out.contains("  + ingested 'a.txt' (9 chunks)"), "{out}");
    assert!(out.contains("  + ingested 'b.txt' (9 chunks)"), "{out}");
    assert!(
        out.contains("✅ ingested=2  updated=0  deleted=0  skipped=0"),
        "{out}"
    );
    let mut docs: Vec<(String, u32)> = bed.status().await.remove(0).1;
    docs.sort();
    assert_eq!(
        docs,
        vec![("a.txt".to_string(), 9), ("b.txt".to_string(), 9)]
    );

    let o = bed.cli(&["rag", "sync", &dir, "--kb", KB]).await;
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("💡 No changes (skipped=2)"),
        "{}",
        text(&o)
    );

    std::fs::write(
        folder.path().join("a.txt"),
        "Zebra stripes are a pattern of black and white. ".repeat(30),
    )
    .unwrap();
    std::fs::remove_file(folder.path().join("b.txt")).unwrap();
    let o = bed
        .cli(&["rag", "sync", &dir, "--delete", "--kb", KB])
        .await;
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(o.status.success(), "{}", text(&o));
    assert!(out.contains("  ↺ updated  'a.txt' ("), "{out}");
    assert!(
        out.contains(&format!(
            "  - deleted  'b.txt' (source: {})",
            folder.path().join("b.txt").display()
        )),
        "{out}"
    );
    assert!(
        out.contains("✅ ingested=0  updated=1  deleted=1  skipped=0"),
        "{out}"
    );
    let docs = bed.status().await.remove(0).1;
    assert_eq!(docs.len(), 1, "{docs:?}");
    assert_eq!(docs[0].0, "a.txt");
    let hits = bed.query_docs(KB, "zebra stripes black and white").await;
    assert!(hits.iter().all(|d| d == "a.txt"), "{hits:?}");

    // Emptied, the file's old copy goes, and the next pass has nothing to do.
    std::fs::write(folder.path().join("a.txt"), "").unwrap();
    let o = bed.cli(&["rag", "sync", &dir, "--kb", KB]).await;
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(o.status.success(), "{}", text(&o));
    assert!(out.contains("updated=1"), "{out}");
    assert_eq!(bed.status().await, vec![(KB.to_string(), vec![])]);
    assert!(bed.query_docs(KB, "zebra stripes").await.is_empty());
    let o = bed.cli(&["rag", "sync", &dir, "--kb", KB]).await;
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("💡 No changes (skipped=1)"),
        "{}",
        text(&o)
    );
}

/// Ctrl-C while `rag sync --watch` waits between passes — no daemon write in
/// flight — ends the CLI at once, dying of SIGINT as it always did. (Before
/// the process-wide watcher, tokio kept the signal after the first ingest
/// and the CLI ignored it.)
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn sigint_between_sync_watch_passes_ends_the_cli() {
    let bed = Bed::new().await;
    let o = bed.cli(&["rag", "init", "--kb", KB]).await;
    assert!(o.status.success(), "{}", text(&o));
    let folder = tempfile::tempdir().unwrap();
    place_fixture(&folder.path().join("a.txt"));
    let dir = folder.path().to_string_lossy().into_owned();

    let mut cmd = bed.command(&[
        "rag",
        "sync",
        &dir,
        "--watch",
        "--interval",
        "600",
        "--kb",
        KB,
    ]);
    cmd.process_group(0);
    let mut child = cmd.spawn().expect("spawn kwaainet");
    let pgid = nix::unistd::Pid::from_raw(child.id().expect("child pid") as i32);
    let mut stdout = tokio::io::BufReader::new(child.stdout.take().unwrap());
    let mut seen = String::new();
    within("the first pass", async {
        while !seen.contains("ingested=1") {
            let n = stdout.read_line(&mut seen).await.expect("read stdout");
            assert!(n > 0, "the CLI ended early: {seen}");
        }
    })
    .await;
    // Past the pass: the ingest has been answered and the CLI is asleep.
    bed.writes_drain().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    nix::sys::signal::killpg(pgid, nix::sys::signal::Signal::SIGINT).expect("SIGINT the group");
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("the CLI ignored SIGINT between passes")
        .unwrap();
    assert_eq!(exit_of(status), "signal 2", "{seen}");
}

/// `rag reembed-vectors` through the daemon prints the base's lines (and its
/// per-batch progress on stderr).
#[tokio::test(flavor = "multi_thread")]
async fn reembed_vectors_goes_through_the_daemon() {
    let bed = Bed::new().await;
    bed.init_and_ingest().await;
    let o = bed.cli(&["rag", "reembed-vectors", "--kb", KB]).await;
    assert!(o.status.success(), "{}", text(&o));
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("  Chunks to re-embed: 9\n"), "{out}");
    assert!(out.contains("✅ Re-embedded 9 chunk vectors."), "{out}");
    assert_eq!(
        String::from_utf8_lossy(&o.stderr),
        "\r  [   9/9]  uploaded=9    \n",
        "the base's progress line"
    );
    assert!(!bed.query_docs(KB, "distributed inference").await.is_empty());
}

// ---------------------------------------------------------------------------
// (h) an Eve KB
// ---------------------------------------------------------------------------

/// A KB outsourced to an Eve over P2P: `rag ingest` uploads the vectors from
/// the daemon's own swarm (T5's peer_call routing, no CLI-side dial), `rag
/// query` finds the document through the daemon's peer_call, and `rag
/// delete-doc` removes the vectors from the Eve.
#[tokio::test(flavor = "multi_thread")]
async fn an_eve_kbs_ingest_query_and_delete_go_through_the_daemon() {
    use crate::storage_rpc::*;
    use kwaai_p2p::{NetworkConfig, NetworkService};

    let bed = Bed::new().await;
    let swarm = || {
        let keypair = libp2p::identity::Keypair::generate_ed25519();
        let id = keypair.public().to_peer_id();
        let (handle, task) =
            NetworkService::spawn(NetworkConfig::for_tests(), keypair).expect("swarm starts");
        (handle, id, task)
    };
    let (a, _a_id, _a_task) = swarm();
    let (b, b_id, _b_task) = swarm();
    let b_addr = within("B listens", async {
        loop {
            if let Some(addr) = b
                .listen_addrs()
                .await
                .ok()
                .and_then(|v| v.into_iter().next())
            {
                break addr;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    within("A dials B", a.connect_peer(&format!("{b_addr}/p2p/{b_id}")))
        .await
        .expect("loopback dial");
    bed.grpc.attach_network(a.clone()).await;

    // B is the Eve: the storage handler `vpk serve` runs, on its own store.
    let db = kwaai_storage::StorageDb::open(&bed.home().join("eve")).expect("eve db");
    let h = make_storage_rpc_handler(db, 1.0, b_id.to_base58());
    b.add_unary_handler(STORAGE_PROTO, move |d| {
        let f = h(d);
        async move { f.await.map_err(|e| e.to_string()) }
    })
    .await
    .expect("B serves storage");
    let tenant = within(
        "create tenant",
        rpc_create_tenant(
            &a,
            &b_id,
            CreateTenantPayload {
                peer_id: a.local_peer_id(),
                capacity_limit_mb: 16,
                display_name: Some("evekb".into()),
                vector_dimension: 8,
            },
        ),
    )
    .await
    .expect("tenant on the Eve");

    let mut cfg = KwaaiNetConfig::load_or_create().unwrap();
    cfg.set_rag_kb(
        "evekb",
        crate::config::RagConfig {
            tenant_id: Some(tenant.tenant_id.to_string()),
            eve_peer_id: Some(b_id.to_base58()),
            storage_url: None,
            embed_dim: 8,
            rag_data_dir: Some(bed.home().join("evekb").to_string_lossy().into_owned()),
            ..crate::config::RagConfig::default()
        },
    );
    cfg.save().unwrap();
    // Written behind the daemon, which takes it only when told to.
    bed.rpc().await.config_reload().await.expect("reload");

    let eve_vectors = || async {
        let probe = vec![1.0f32; 8];
        rpc_search_vectors(&a, &b_id, tenant.tenant_id, probe, 50)
            .await
            .expect("search the Eve")
            .len()
    };
    assert_eq!(eve_vectors().await, 0);

    let o = bed.cli(&["rag", "ingest", FIXTURE, "--kb", "evekb"]).await;
    assert!(o.status.success(), "{}", text(&o));
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("✓ Ingested 9 chunks  •  9 vectors uploaded"),
        "{}",
        text(&o)
    );
    assert_eq!(eve_vectors().await, 9, "the vectors are on the Eve");
    assert!(
        !bed.grpc
            .rag
            .stores
            .lock()
            .await
            .contains_key(&bed.home().join("evekb")),
        "an Eve KB must not get a local vector store"
    );

    let o = bed
        .cli(&[
            "rag",
            "query",
            "distributed inference",
            "--kb",
            "evekb",
            "--mode",
            "vector",
            "--json",
        ])
        .await;
    assert!(o.status.success(), "{}", text(&o));
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("handbook.txt"),
        "{}",
        text(&o)
    );

    let o = bed
        .cli(&[
            "rag",
            "delete-doc",
            "handbook.txt",
            "--yes",
            "--kb",
            "evekb",
        ])
        .await;
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(eve_vectors().await, 0, "the Eve still holds the vectors");
}

/// The "default" KB's directory is `rag/`, the parent of every KB placed by
/// name: destroying it would take their files too, under their cached
/// stores. It is refused, and nothing is touched.
#[tokio::test(flavor = "multi_thread")]
async fn destroy_of_a_kb_whose_directory_holds_other_kbs_is_refused() {
    let bed = Bed::new().await;
    for args in [&["rag", "init"][..], &["rag", "init", "--kb", KB][..]] {
        let o = bed.cli(args).await;
        assert!(o.status.success(), "{}", text(&o));
    }
    let o = bed.cli(&["rag", "destroy", "--yes"]).await;
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("holds KB(s) chartest"), "{}", text(&o));
    assert!(bed.home().join("rag").join(KB).is_dir());
    let mut names: Vec<String> = bed.status().await.into_iter().map(|(n, _)| n).collect();
    names.sort();
    assert_eq!(names, vec![KB.to_string(), "default".to_string()]);
    assert!(
        bed.grpc.rag.events.lock().unwrap().is_empty(),
        "something was evicted"
    );
}

/// A config.yaml that does not parse cannot have the KB removed from it, so
/// destroy must fail before it deletes anything.
#[tokio::test(flavor = "multi_thread")]
async fn destroy_with_an_unreadable_config_deletes_nothing() {
    let bed = Bed::new().await;
    bed.init_and_ingest().await;
    let config = bed.home().join("config.yaml");
    let good = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, "rag_kbs: [half-writ").unwrap();

    let o = bed.cli(&["rag", "destroy", "--yes", "--kb", KB]).await;
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(bed.grpc.rag.events.lock().unwrap().is_empty());
    assert!(!bed.query_docs(KB, "distributed inference").await.is_empty());

    std::fs::write(&config, good).unwrap();
    let o = bed.cli(&["rag", "destroy", "--yes", "--kb", KB]).await;
    assert!(o.status.success(), "{}", text(&o));
}

/// A client that sends its whole document and then half-closes its request
/// stream — still reading replies — gets its ingest finished, as base did.
/// Only a client that stops reading has its writes cancelled.
#[tokio::test(flavor = "multi_thread")]
async fn a_half_closed_session_still_gets_its_uploaded_ingest() {
    let bed = Bed::new().await;
    let o = bed.cli(&["rag", "init", "--kb", KB]).await;
    assert!(o.status.success(), "{}", text(&o));
    let doc = std::fs::read(FIXTURE).unwrap();
    let frames = vec![
        ClientFrame {
            id: 1,
            body: Some(client_frame::Body::RagIngest(RagIngestRequest {
                kb: KB.into(),
                doc_name: "handbook.txt".into(),
                size: doc.len() as u64,
                ..Default::default()
            })),
        },
        ClientFrame {
            id: 1,
            body: Some(piece(&doc)),
        },
    ];
    let mut client = authed_client(bed.port).await;
    // The request stream ends after these two frames: a half-close.
    let mut stream = client
        .session(tokio_stream::iter(frames))
        .await
        .expect("open Session")
        .into_inner();
    let reply = within("the ingest reply", async {
        loop {
            match stream.next().await.expect("open").expect("frame").body {
                Some(server_frame::Body::RagIngest(r)) => break r,
                Some(server_frame::Body::Error(e)) => panic!("ingest ended: {e:?}"),
                _ => {}
            }
        }
    })
    .await;
    assert_eq!(reply.chunks_ingested, 9);
    assert_eq!(
        bed.status().await,
        vec![(KB.to_string(), vec![("handbook.txt".to_string(), 9)])]
    );
}

// ---------------------------------------------------------------------------
// the node's identity
// ---------------------------------------------------------------------------

/// The owner a KB's local tenant records, read straight from its store.
async fn tenant_owner(data_dir: &Path, tenant: uuid::Uuid) -> Option<String> {
    let db = kwaai_storage::StorageDb::open(data_dir).expect("open the KB's store");
    kwaai_storage::TenantManager::new(db)
        .get(tenant)
        .await
        .expect("read the tenant")
        .map(|t| t.peer_id)
}

/// On a home with no identity.key, the daemon's RAG writes record the
/// identity the node runs with — attached at start, never loaded from disk —
/// as the owner of a KB's tenant: at init, and when reembed-vectors restores
/// a tenant record the store lost. No key is ever created.
#[tokio::test(flavor = "multi_thread")]
async fn rag_writes_record_the_nodes_identity_and_never_create_a_key() {
    let bed = Bed::new().await;
    let key = bed.home().join("identity.key");
    // The probe looks where a created key would land.
    assert_eq!(crate::identity::NodeIdentity::key_file_path(), key);
    assert!(!key.exists(), "the bed's home already holds a key");

    bed.init_and_ingest().await;
    let data_dir = bed.home().join("rag").join(KB);
    let (_, tenant) = crate::rag_cmd::load_rag_config_for(KB).expect("the KB's config");
    assert_eq!(
        tenant_owner(&data_dir, tenant).await,
        Some(bed.peer.to_base58()),
        "init recorded another owner"
    );
    assert!(!key.exists(), "init created an identity key");

    // Lose the tenant record; reembed-vectors restores it.
    let db = kwaai_storage::StorageDb::open(&data_dir).unwrap();
    kwaai_storage::TenantManager::new(db)
        .delete(tenant)
        .await
        .expect("delete the tenant record");
    assert_eq!(tenant_owner(&data_dir, tenant).await, None);
    let o = bed.cli(&["rag", "reembed-vectors", "--kb", KB]).await;
    assert!(o.status.success(), "{}", text(&o));
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("Tenant record missing"),
        "the restore path did not run: {}",
        text(&o)
    );
    assert_eq!(
        tenant_owner(&data_dir, tenant).await,
        Some(bed.peer.to_base58()),
        "the restored tenant records another owner"
    );
    assert!(!key.exists(), "the tenant restore created an identity key");
}

/// Before the node has attached its identity (and with no swarm), a write
/// that must record an owner is refused as UNAVAILABLE — the daemon does not
/// fall back to loading, or creating, a key of its own.
#[tokio::test(flavor = "multi_thread")]
async fn with_no_identity_attached_rag_init_is_refused_and_creates_no_key() {
    let _serial = TEST_LOCK.lock().await;
    let embed = spawn_fake_embedder().await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let _env = EnvGuard::set(tmp.path());
    let _ollama = OllamaGuard::set(&embed);
    let key = tmp.path().join("identity.key");
    assert_eq!(crate::identity::NodeIdentity::key_file_path(), key);
    let port = ephemeral_port();
    let _grpc = spawn_on_tcp_port(KwaaiNetConfig::default(), port);
    assert!(wait_for(Duration::from_secs(5), || tcp_accepting(port)).await);

    let mut rpc = RpcClient::connect_with(&Locator {
        home: tmp.path().to_path_buf(),
        port_override: Some(port),
    })
    .await
    .expect("connect");
    let e = within(
        "rag_init with no identity",
        rpc.call(client_frame::Body::RagInit(RagInitRequest {
            kb: KB.into(),
            ..Default::default()
        })),
    )
    .await
    .expect_err("init must wait for the node's identity");
    match &e {
        RpcError::Op { code, message } => {
            assert_eq!(*code, ErrorCode::Unavailable, "{message}");
            assert!(message.contains("identity is not loaded yet"), "{message}");
        }
        other => panic!("expected UNAVAILABLE, got {other:?}"),
    }
    assert!(!key.exists(), "the daemon created an identity key");
    assert!(
        !tmp.path().join("rag").join(KB).exists(),
        "the refused init wrote the KB"
    );
}

// ---------------------------------------------------------------------------
// unit: the per-KB write registry
// ---------------------------------------------------------------------------

#[test]
fn a_destroy_and_a_write_into_one_kb_exclude_each_other() {
    let svc = KwaaiNetService::new(Arc::new(KwaaiNetConfig::default().into()));
    let rag = &svc.rag;
    let w = rag.begin_write("a").expect("a write");
    let e = rag.begin_destroy("a").err().expect("refused");
    assert_eq!(classify_rag_error(&e.to_string()), ErrorCode::Unavailable);
    // Another KB is unaffected.
    let d = rag.begin_destroy("b").expect("destroy b");
    let e = rag.begin_write("b").err().expect("b is being destroyed");
    assert_eq!(classify_rag_error(&e.to_string()), ErrorCode::Unavailable);
    drop(d);
    drop(rag.begin_write("b").expect("b is free again"));
    drop(w);
    drop(rag.begin_destroy("a").expect("a is free again"));
    assert!(
        rag.writers.lock().unwrap().is_empty(),
        "registry left entries"
    );
}

/// Opening a KB creates its directory, so a status that ran while a destroy
/// was deleting one would bring the directory back.
#[tokio::test]
async fn status_waits_for_a_destroy_in_progress() {
    let svc = KwaaiNetService::new(Arc::new(KwaaiNetConfig::default().into()));
    let destroying = svc.rag.removing.write().await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    spawn_session_rag_status(1, RagStatusRequest::default(), tx, svc.rag.clone());
    let early = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await;
    assert!(early.is_err(), "status answered mid-destroy: {early:?}");
    drop(destroying);
    let reply = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await;
    assert!(matches!(reply, Ok(Some(Ok(_)))), "{reply:?}");
}

#[test]
fn every_writer_command_is_a_daemon_request() {
    // A note per command, so the dispatch table and the audit stay in step:
    // each writer the audit moved has a request kind on the wire.
    let _ = (
        client_frame::Body::RagInit(RagInitRequest::default()),
        client_frame::Body::RagIngest(RagIngestRequest::default()),
        client_frame::Body::RagDelete(RagDeleteRequest::default()),
        client_frame::Body::RagDestroy(RagDestroyRequest::default()),
        client_frame::Body::RagSync(RagSyncRequest::default()),
        client_frame::Body::RagReembed(RagReembedRequest {
            target: rag_reembed_request::Target::RagReembedEntityTagged as i32,
            ..Default::default()
        }),
    );
    assert_eq!(
        rag_sync_reply::Action::try_from(0).ok(),
        Some(rag_sync_reply::Action::RagSyncSkip)
    );
}
