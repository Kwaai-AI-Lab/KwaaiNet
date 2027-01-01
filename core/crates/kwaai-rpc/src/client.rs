//! A local program's side: find the running node, present its token, and hand
//! back a connection any generated `tonic` client accepts.
//!
//! ```ignore
//! let conn = kwaai_rpc::connect(&run_dir).await?;
//! let mut client = SomeServiceClient::new(conn);
//! let reply = client.some_method(req).await.map_err(kwaai_rpc::Error::from)?;
//! ```
//!
//! Every failure is one [`Error`]. No node gives [`Error::NotRunning`], the
//! same for every caller. A node that lacks the service or method, because it
//! is older than the program calling it, answers gRPC's `UNIMPLEMENTED`, which
//! becomes [`Error::NodeTooOld`]. Both are decided from what happened (no
//! endpoint, a refused connection, a status code), never from message text.

use std::fmt;
use std::io;
use std::path::Path;
use std::time::Duration;

use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Channel, Endpoint};

use crate::auth::{self, BearerAuth};
use crate::server;

/// What [`connect`] returns: a `tonic` channel that carries the node's token
/// on every request. Generated clients take it as is, `FooClient::new(conn)`.
pub type Connection = InterceptedService<Channel, BearerAuth>;

/// How long to wait for the node to accept a connection. It is local, so a
/// healthy node answers in milliseconds; this only bounds a wedged one.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a call to the node did not produce a result.
#[derive(Debug)]
pub enum Error {
    /// No node is listening for this run directory: no socket and no port
    /// file, or the one they name refuses the connection.
    NotRunning,
    /// The node does not know the service or method asked for: it answered
    /// `UNIMPLEMENTED`. It is older than the program calling it.
    NodeTooOld,
    /// The node did not accept our token, or there is no token to present
    /// while the node is up.
    Auth(String),
    /// The call reached the node and failed for any other reason.
    Status(tonic::Status),
}

impl Error {
    /// The gRPC status behind an [`Error::Status`], for callers that read its
    /// code or `ErrorInfo` details.
    pub fn status(&self) -> Option<&tonic::Status> {
        match self {
            Self::Status(s) => Some(s),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => f.write_str("node not running. Start it: kwaainet start --daemon"),
            Self::NodeTooOld => f.write_str(
                "the running node is older than this command and does not know it. \
                 Update and restart the node: kwaainet update, then kwaainet restart",
            ),
            Self::Auth(detail) => write!(
                f,
                "the running node did not accept this program's token ({detail}). Check \
                 that KWAAINET_HOME, or KWAAINET_GRPC_TOKEN_FILE, points at the node's own \
                 run/{}",
                auth::TOKEN_FILE
            ),
            Self::Status(s) => write!(f, "the node answered {:?}: {}", s.code(), s.message()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Status(s) => Some(s),
            _ => None,
        }
    }
}

/// Sort a status from the node into the error a command reports. Use it on
/// every call's result: `client.method(req).await.map_err(Error::from)`.
impl From<tonic::Status> for Error {
    fn from(status: tonic::Status) -> Self {
        match status.code() {
            // The routes answer this for an unknown service, the generated
            // servers for an unknown method, and our services for nothing else.
            tonic::Code::Unimplemented => Self::NodeTooOld,
            tonic::Code::Unauthenticated => Self::Auth("the token was refused".into()),
            _ => Self::Status(status),
        }
    }
}

/// Connect to the node serving `run_dir`: its Unix socket if there is one,
/// else the TCP port it recorded. Never a guess at the default port: another
/// home's node may hold it, and answering for it would be worse than saying
/// nothing is running here.
pub async fn connect(run_dir: &Path) -> Result<Connection, Error> {
    let channel = open_channel(run_dir).await?;
    let token = match auth::client_token(run_dir) {
        Ok(t) => t,
        // The node removes its token as it stops, so a missing one with no
        // override set is a node that has just gone.
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                && std::env::var_os(auth::TOKEN_FILE_ENV).is_none_or(|v| v.is_empty()) =>
        {
            return Err(Error::NotRunning)
        }
        Err(e) => return Err(Error::Auth(format!("reading the token: {e}"))),
    };
    let bearer = BearerAuth::new(&token).map_err(|e| Error::Auth(e.to_string()))?;
    Ok(InterceptedService::new(channel, bearer))
}

async fn open_channel(run_dir: &Path) -> Result<Channel, Error> {
    #[cfg(unix)]
    {
        let sock = server::socket_path(run_dir);
        if sock.exists() {
            if let Ok(ch) = unix_channel(sock).await {
                return Ok(ch);
            }
            // A socket file nobody answers on: a node killed before it could
            // remove it. The port file may still name a live listener.
        }
    }
    let port = read_port_file(&server::port_file(run_dir)).ok_or(Error::NotRunning)?;
    Endpoint::from_shared(format!("http://127.0.0.1:{port}"))
        .map_err(|_| Error::NotRunning)?
        .connect_timeout(CONNECT_TIMEOUT)
        .connect()
        .await
        .map_err(|_| Error::NotRunning)
}

#[cfg(unix)]
async fn unix_channel(path: std::path::PathBuf) -> Result<Channel, tonic::transport::Error> {
    use hyper_util::rt::TokioIo;
    // The URI is required and ignored: the connector dials the socket.
    Endpoint::from_static("http://[::]:50051")
        .connect_timeout(CONNECT_TIMEOUT)
        .connect_with_connector(tower::service_fn(move |_| {
            let path = path.clone();
            async move {
                Ok::<_, io::Error>(TokioIo::new(
                    tokio::net::UnixStream::connect(path).await?,
                ))
            }
        }))
        .await
}

/// The port a node recorded, or `None` when there is no file or it holds no
/// port a client can dial.
fn read_port_file(path: &Path) -> Option<u16> {
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|p| *p != 0)
}
