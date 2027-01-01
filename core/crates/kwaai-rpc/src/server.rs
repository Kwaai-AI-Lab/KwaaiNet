//! The daemon's side: serve the services start-up hands over, on a Unix
//! socket and loopback TCP, behind one token check.
//!
//! On POSIX both transports are bound:
//!   - a Unix socket at `<run>/kwaai.sock` (preferred by the GUI, no port
//!     collisions, mode 0600 on top of the token)
//!   - TCP loopback at `127.0.0.1:8093`, and `[::1]` beside it, so a Windows
//!     client or a container can still dial in
//!
//! On other platforms only TCP is bound. Whichever is up, its presence is what
//! a client looks for: the socket file, then the port file `<run>/kwaainet.grpc`.
//! Both, and the token file, are removed at shutdown.

use std::convert::Infallible;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tokio::sync::broadcast;
#[cfg(unix)]
use tokio::sync::oneshot;
use tonic::body::BoxBody;
use tonic::codegen::{http, Service};
use tonic::server::NamedService;
use tonic::service::Routes;
use tracing::{info, warn};

use crate::auth::{self, RequireBearer};
use crate::net::{self, Ipv6Mode, Scope};

/// The TCP port when nothing asks for another.
pub const DEFAULT_TCP_PORT: u16 = 8093;

/// Env var overriding the TCP port for one launch. The GUI allocates a port
/// per spawn and passes it here, so it sits above the configured one.
pub const PORT_ENV: &str = "KWAAINET_GRPC_PORT";

/// The Unix socket's file name under the run directory.
pub const SOCKET_FILE: &str = "kwaai.sock";

/// The file under the run directory that records the bound TCP port.
pub const PORT_FILE: &str = "kwaainet.grpc";

/// `<run_dir>/kwaai.sock`. The socket is POSIX-only; the path is not, so a
/// client can ask for it anywhere and find nothing there.
pub fn socket_path(run_dir: &Path) -> PathBuf {
    run_dir.join(SOCKET_FILE)
}

/// `<run_dir>/kwaainet.grpc`.
pub fn port_file(run_dir: &Path) -> PathBuf {
    run_dir.join(PORT_FILE)
}

/// Resolve the TCP port: explicit request, then [`PORT_ENV`], then the
/// configured port, then the default. The env var sits above the configured
/// one because it is a per-launch override. The flag says the port was *asked
/// for* rather than defaulted, which is what makes a bind failure fatal
/// instead of a warning.
pub fn resolve_tcp_port(requested: Option<u16>, configured: Option<u16>) -> (u16, bool) {
    if let Some(p) = requested {
        return (p, true);
    }
    let from_env = std::env::var(PORT_ENV)
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok());
    match from_env.or(configured) {
        Some(p) => (p, true),
        None => (DEFAULT_TCP_PORT, false),
    }
}

/// The services to serve, and where. Build it with [`Server::new`], hand it
/// every service with [`Server::add_service`], then [`Server::spawn`].
pub struct Server {
    run_dir: PathBuf,
    tcp_port: u16,
    explicit: bool,
    ipv6: Ipv6Mode,
    routes: Routes,
}

impl Server {
    /// Serve from `run_dir`: the socket, the port file and the token file
    /// live there. TCP defaults to [`DEFAULT_TCP_PORT`], not explicitly asked
    /// for, with an IPv6 twin when the host has one.
    pub fn new(run_dir: impl Into<PathBuf>) -> Self {
        Self {
            run_dir: run_dir.into(),
            tcp_port: DEFAULT_TCP_PORT,
            explicit: false,
            ipv6: Ipv6Mode::Auto,
            routes: Routes::default(),
        }
    }

    /// The TCP port to bind; `0` binds an ephemeral one, reported in the port
    /// file. `explicit` decides what a failed bind means. Defaulting to the
    /// well-known port and losing it is survivable: the node still runs, and
    /// the socket still answers. A port that was *asked for* and lost
    /// strands whoever asked, with a live pid and nothing listening, so that
    /// case fails [`Server::spawn`] instead.
    pub fn tcp_port(mut self, port: u16, explicit: bool) -> Self {
        self.tcp_port = port;
        self.explicit = explicit;
        self
    }

    /// Whether TCP also binds `[::1]` on the same port.
    pub fn ipv6(mut self, mode: Ipv6Mode) -> Self {
        self.ipv6 = mode;
        self
    }

    /// Serve `service` too. Every service gets the same token check, and a
    /// request for a service or method nobody added is answered
    /// `UNIMPLEMENTED`, which is what the client turns into "update and
    /// restart the node".
    pub fn add_service<S>(mut self, service: S) -> Self
    where
        S: Service<http::Request<BoxBody>, Response = http::Response<BoxBody>, Error = Infallible>
            + NamedService
            + Clone
            + Send
            + 'static,
        S::Future: Send + 'static,
    {
        self.routes = self.routes.add_service(service);
        self
    }

    /// Bind, write the token and port files, and serve in the background
    /// until the returned handle is dropped. Needs a tokio runtime.
    ///
    /// No other daemon shares this run directory (the caller holds the
    /// instance lock), so the files written here replace nothing but a dead
    /// daemon's.
    pub fn spawn(self) -> Result<ServerHandle> {
        let Self {
            run_dir,
            tcp_port,
            explicit,
            ipv6,
            routes,
        } = self;
        let token = auth::generate().context("generating gRPC token")?;
        let check = RequireBearer::new(&token);

        // Bind up front rather than inside the serve task: a clash has to be
        // visible here, and it is what resolves port 0 to a real number.
        let bound = match net::bind_dual_stack(Scope::Loopback, tcp_port, ipv6) {
            Ok(b) => Some(b),
            // `ipv6: true` is a promise; v4 was free, so keeping quiet here
            // would be a daemon that runs half of it.
            Err(e @ net::BindError::V6Required(_)) => {
                return Err(anyhow::anyhow!("binding gRPC TCP port {tcp_port}: {e}"));
            }
            Err(e) if explicit => {
                return Err(anyhow::anyhow!("binding gRPC TCP port {tcp_port}: {e}"));
            }
            Err(e) => {
                warn!("gRPC: could not bind TCP port {tcp_port} ({e}) — TCP disabled");
                None
            }
        };

        // Written before anything serves, so a client that sees the port file
        // or socket can always read it; the guard removes it if anything below
        // fails.
        let token_file = TokenFileGuard::write(&run_dir, &token)?;

        let (shutdown_tcp_tx, shutdown_tcp_rx) = broadcast::channel::<()>(1);
        let mut bound_port = None;
        let mut shutdown_tcp = None;
        if let Some(bound) = bound {
            let port = bound.port;
            // The v4 listener decides the reported port, and both are torn
            // down by the one shutdown signal.
            let listeners = bound.into_tokio().context("adopting gRPC TCP listeners")?;
            bound_port = Some(port);
            shutdown_tcp = Some(shutdown_tcp_tx);

            for listener in listeners {
                let addr = listener.local_addr().context("gRPC TCP local_addr")?;
                let routes = routes.clone();
                let check = check.clone();
                let mut shutdown = shutdown_tcp_rx.resubscribe();
                tokio::spawn(async move {
                    info!("gRPC: binding TCP at {addr}");
                    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
                    let serve = tonic::transport::Server::builder()
                        .layer(tonic::service::interceptor(check))
                        .add_routes(routes)
                        .serve_with_incoming_shutdown(incoming, async {
                            let _ = shutdown.recv().await;
                        });
                    if let Err(e) = serve.await {
                        warn!("gRPC TCP server exited with error: {e}");
                    }
                });
            }
        }

        // Written only once the listener exists, so the file's presence means
        // "connectable": the backlog holds dials until tonic starts accepting.
        let port_file = bound_port.and_then(|p| write_port_file(&run_dir, p).ok());

        #[cfg(unix)]
        let shutdown_unix = {
            let (tx, rx) = oneshot::channel::<()>();
            let path = socket_path(&run_dir);
            tokio::spawn(async move {
                if let Err(e) = serve_unix(path, routes, check, rx).await {
                    warn!("gRPC Unix server exited with error: {e}");
                }
            });
            Some(tx)
        };
        #[cfg(not(unix))]
        drop((routes, check));

        Ok(ServerHandle {
            #[cfg(unix)]
            socket: socket_path(&run_dir),
            shutdown_tcp,
            #[cfg(unix)]
            shutdown_unix,
            port: bound_port,
            port_file,
            token_file: token_file.keep(),
        })
    }
}

/// The token file between writing it and handing it to the server handle:
/// dropped on an early return, it removes the file it wrote.
struct TokenFileGuard(Option<(PathBuf, String)>);

impl TokenFileGuard {
    /// No token, no daemon: a server nobody can authenticate to is just a
    /// held port.
    fn write(run_dir: &Path, token: &str) -> Result<Self> {
        let path = auth::token_path(run_dir);
        auth::write_token_file(&path, token)
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(Self(Some((path, token.to_owned()))))
    }

    fn keep(mut self) -> Option<(PathBuf, String)> {
        self.0.take()
    }
}

impl Drop for TokenFileGuard {
    fn drop(&mut self) {
        if let Some((path, token)) = self.0.take() {
            remove_token_file(&path, &token);
        }
    }
}

/// Remove the token file only while it still holds `token`: a successor (an
/// update respawn) may already have replaced it, and its clients need it.
fn remove_token_file(path: &Path, token: &str) {
    if auth::read_token_file(path).is_ok_and(|t| t == token) {
        let _ = std::fs::remove_file(path);
    }
}

/// Record the bound port under the run directory, returning the path so
/// shutdown can clear it. Best-effort: a daemon that cannot write here still
/// serves.
fn write_port_file(run_dir: &Path, port: u16) -> Result<PathBuf> {
    let path = port_file(run_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(&path, format!("{port}\n"))
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

#[cfg(unix)]
async fn serve_unix(
    path: PathBuf,
    routes: Routes,
    check: RequireBearer,
    shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    use tokio::net::UnixListener;
    use tokio_stream::wrappers::UnixListenerStream;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    // Stale socket from a previous run blocks bind() with EADDRINUSE.
    if path.exists() {
        let _ = std::fs::remove_file(&path);
    }

    let listener =
        UnixListener::bind(&path).with_context(|| format!("binding {}", path.display()))?;
    info!("gRPC: binding Unix socket at {}", path.display());

    // 0600: only the user that started the daemon can dial in.
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }

    let incoming = UnixListenerStream::new(listener);
    tonic::transport::Server::builder()
        .layer(tonic::service::interceptor(check))
        .add_routes(routes)
        .serve_with_incoming_shutdown(incoming, async {
            let _ = shutdown.await;
        })
        .await
        .context("Unix gRPC serve")?;

    // Clean up the socket file so a future bind doesn't trip on a stale entry.
    let _ = std::fs::remove_file(&path);
    Ok(())
}

/// The running server. Dropping it, or [`ServerHandle::shutdown`], stops both
/// transports and removes the files that advertise them.
pub struct ServerHandle {
    #[cfg(unix)]
    socket: PathBuf,
    shutdown_tcp: Option<broadcast::Sender<()>>,
    #[cfg(unix)]
    shutdown_unix: Option<oneshot::Sender<()>>,
    port: Option<u16>,
    /// The port file, when we managed to write it.
    port_file: Option<PathBuf>,
    /// The token file and the token we wrote to it. Removed on shutdown if
    /// still ours, so a stale token never outlives the daemon it belonged to.
    token_file: Option<(PathBuf, String)>,
}

impl ServerHandle {
    /// The bound TCP port, or `None` when TCP could not be bound.
    pub fn tcp_port(&self) -> Option<u16> {
        self.port
    }

    /// Stop both transports. Safe to call more than once.
    pub fn shutdown(&mut self) {
        // Both files mean "the listener is up", so both have to go. The serve
        // tasks clean up after themselves too, but a SIGTERM'd process exits
        // before they observe the signal, and a stale socket file makes a
        // client's exists() check say yes to a daemon that has gone.
        if let Some(path) = self.port_file.take() {
            let _ = std::fs::remove_file(path);
        }
        if let Some((path, token)) = self.token_file.take() {
            remove_token_file(&path, &token);
        }
        #[cfg(unix)]
        if let Some(tx) = self.shutdown_unix.take() {
            let _ = std::fs::remove_file(&self.socket);
            let _ = tx.send(());
        }
        if let Some(tx) = self.shutdown_tcp.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}
