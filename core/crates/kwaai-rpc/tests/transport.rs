//! The transport with a service of the test's own: `kwaai-rpc` serves
//! whatever `tonic` service it is given, and knows none in advance.
//!
//! `test.Echo` is written out by hand, the way tonic's generated servers are,
//! so the test needs no proto file: one method, `Say`, and `UNIMPLEMENTED`
//! for any other.

use std::convert::Infallible;
use std::future::{ready, Future, Ready};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};

use kwaai_rpc::tonic::{
    self,
    body::BoxBody,
    codec::ProstCodec,
    codegen::{http, Service},
    server::{NamedService, UnaryService},
    Code, Request, Response, Status,
};
use kwaai_rpc::{auth, Error, Server, ServerHandle};

#[derive(Clone, PartialEq, prost::Message)]
struct Echo {
    #[prost(string, tag = "1")]
    text: String,
}

#[derive(Clone)]
struct EchoService;

impl NamedService for EchoService {
    const NAME: &'static str = "test.Echo";
}

struct Say;

impl UnaryService<Echo> for Say {
    type Response = Echo;
    type Future = Ready<Result<Response<Echo>, Status>>;

    fn call(&mut self, request: Request<Echo>) -> Self::Future {
        ready(Ok(Response::new(request.into_inner())))
    }
}

impl Service<http::Request<BoxBody>> for EchoService {
    type Response = http::Response<BoxBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: http::Request<BoxBody>) -> Self::Future {
        match req.uri().path() {
            "/test.Echo/Say" => Box::pin(async move {
                let mut grpc = tonic::server::Grpc::new(ProstCodec::<Echo, Echo>::default());
                Ok(grpc.unary(Say, req).await)
            }),
            // What a generated server answers for a method it does not have.
            _ => Box::pin(async { Ok(Status::unimplemented("").into_http()) }),
        }
    }
}

/// Call `path` with `text` on any connection a generated client would take.
async fn call<T>(conn: T, path: &'static str, text: &str) -> Result<String, Status>
where
    T: tonic::client::GrpcService<BoxBody>,
    T::Error: Into<tonic::codegen::StdError>,
    T::ResponseBody: tonic::codegen::Body<Data = tonic::codegen::Bytes> + Send + 'static,
    <T::ResponseBody as tonic::codegen::Body>::Error: Into<tonic::codegen::StdError> + Send,
{
    let mut grpc = tonic::client::Grpc::new(conn);
    grpc.ready()
        .await
        .map_err(|e| Status::unknown(e.into().to_string()))?;
    let reply = grpc
        .unary(
            Request::new(Echo { text: text.into() }),
            http::uri::PathAndQuery::from_static(path),
            ProstCodec::<Echo, Echo>::default(),
        )
        .await?;
    Ok(reply.into_inner().text)
}

/// A server for `test.Echo` in a fresh run directory, on an ephemeral port.
async fn serve() -> (tempfile::TempDir, PathBuf, ServerHandle) {
    // The token must come from this run directory, not one the environment names.
    std::env::remove_var(auth::TOKEN_FILE_ENV);
    let tmp = tempfile::tempdir().expect("tempdir");
    let run = tmp.path().join("run");
    let handle = Server::new(&run)
        .tcp_port(0, true)
        .add_service(EchoService)
        .spawn()
        .expect("server starts");
    // The Unix listener binds on its own task.
    #[cfg(unix)]
    wait_for(|| kwaai_rpc::socket_path(&run).exists()).await;
    (tmp, run, handle)
}

#[cfg(unix)]
async fn wait_for(mut ready: impl FnMut() -> bool) {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < deadline, "the server never came up");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn port(run: &Path) -> u16 {
    std::fs::read_to_string(kwaai_rpc::port_file(run))
        .expect("port file written")
        .trim()
        .parse()
        .expect("port file holds a port")
}

/// A channel to the TCP listener with no token attached.
async fn bare_tcp(run: &Path) -> tonic::transport::Channel {
    tonic::transport::Endpoint::from_shared(format!("http://127.0.0.1:{}", port(run)))
        .unwrap()
        .connect()
        .await
        .expect("TCP listener answers")
}

/// A channel to the Unix socket with no token attached.
#[cfg(unix)]
async fn bare_unix(run: &Path) -> tonic::transport::Channel {
    let path = kwaai_rpc::socket_path(run);
    tonic::transport::Endpoint::from_static("http://[::]:50051")
        .connect_with_connector(tower::service_fn(move |_| {
            let path = path.clone();
            async move {
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(
                    tokio::net::UnixStream::connect(path).await?,
                ))
            }
        }))
        .await
        .expect("Unix socket answers")
}

/// Without a token, and with the wrong one, the call is refused before the
/// service sees it; `connect` presents the right one.
async fn assert_token_required(bare: tonic::transport::Channel, run: &Path) {
    let err = call(bare.clone(), "/test.Echo/Say", "hi")
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Unauthenticated, "no token: {err:?}");
    assert!(matches!(Error::from(err), Error::Auth(_)));

    let wrong = tonic::service::interceptor::InterceptedService::new(
        bare,
        auth::BearerAuth::new(&"0".repeat(64)).unwrap(),
    );
    let err = call(wrong, "/test.Echo/Say", "hi").await.unwrap_err();
    assert_eq!(err.code(), Code::Unauthenticated, "wrong token: {err:?}");

    let conn = kwaai_rpc::connect(run).await.expect("connect");
    assert_eq!(call(conn, "/test.Echo/Say", "hi").await.unwrap(), "hi");
}

#[cfg(unix)]
#[tokio::test]
async fn a_test_service_answers_over_the_unix_socket_and_needs_the_token() {
    let (_tmp, run, _server) = serve().await;
    // With the port file gone, only the socket can have answered.
    std::fs::remove_file(kwaai_rpc::port_file(&run)).unwrap();
    assert_token_required(bare_unix(&run).await, &run).await;
}

#[tokio::test]
async fn a_test_service_answers_over_tcp_and_needs_the_token() {
    let (_tmp, run, _server) = serve().await;
    // With the socket file gone, `connect` falls back to the port file. The
    // listener itself still runs, so a TCP answer proves the fallback.
    #[cfg(unix)]
    std::fs::remove_file(kwaai_rpc::socket_path(&run)).unwrap();
    assert_token_required(bare_tcp(&run).await, &run).await;
}

/// A node older than its caller lacks a whole service, or one method of a
/// service it has. Both are the one error that says to update and restart.
#[tokio::test]
async fn an_unknown_service_or_method_means_update_and_restart_the_node() {
    let (_tmp, run, _server) = serve().await;
    for path in ["/test.Missing/Say", "/test.Echo/Shout"] {
        let conn = kwaai_rpc::connect(&run).await.expect("connect");
        let status = call(conn, path, "hi").await.unwrap_err();
        assert_eq!(status.code(), Code::Unimplemented, "{path}: {status:?}");
        let err = Error::from(status);
        assert!(matches!(err, Error::NodeTooOld), "{path}: {err:?}");
        let msg = err.to_string();
        assert!(
            msg.contains("Update") && msg.contains("restart"),
            "{path}: {msg}"
        );
    }
    // The positive control: the same connection reaches the method it has.
    let conn = kwaai_rpc::connect(&run).await.unwrap();
    assert_eq!(call(conn, "/test.Echo/Say", "ok").await.unwrap(), "ok");

    // The token check runs before routing, so without a token even a service
    // nobody added is refused, rather than described.
    let status = call(bare_tcp(&run).await, "/test.Missing/Say", "hi")
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::Unauthenticated, "{status:?}");
}

#[tokio::test]
async fn with_no_server_every_way_of_looking_is_node_not_running() {
    std::env::remove_var(auth::TOKEN_FILE_ENV);
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    let not_running = |r: Result<kwaai_rpc::Connection, Error>| match r {
        Err(Error::NotRunning) => {}
        Err(e) => panic!("expected NotRunning, got {e:?}"),
        Ok(_) => panic!("expected NotRunning, got a connection"),
    };

    // Nothing there at all.
    not_running(kwaai_rpc::connect(&run).await);

    // What a killed node leaves: a socket file and a port file naming a port
    // nothing listens on, and its token.
    std::fs::create_dir_all(&run).unwrap();
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    std::fs::write(kwaai_rpc::port_file(&run), format!("{closed}\n")).unwrap();
    auth::write_token_file(&auth::token_path(&run), "stale").unwrap();
    #[cfg(unix)]
    std::fs::write(kwaai_rpc::socket_path(&run), "").unwrap();
    not_running(kwaai_rpc::connect(&run).await);

    let msg = Error::NotRunning.to_string();
    assert!(msg.contains("not running"), "{msg}");

    // The positive control: a node in the same directory is found.
    std::fs::remove_dir_all(&run).unwrap();
    let _server = Server::new(&run)
        .tcp_port(0, true)
        .add_service(EchoService)
        .spawn()
        .unwrap();
    #[cfg(unix)]
    wait_for(|| kwaai_rpc::socket_path(&run).exists()).await;
    let conn = kwaai_rpc::connect(&run)
        .await
        .expect("a live node is found");
    assert_eq!(call(conn, "/test.Echo/Say", "up").await.unwrap(), "up");
}

/// A node that lost its token as it stopped, while its listener drained, is
/// not running either, rather than a credentials problem.
#[tokio::test]
async fn a_live_listener_without_its_token_is_node_not_running() {
    let (_tmp, run, _server) = serve().await;
    std::fs::remove_file(auth::token_path(&run)).unwrap();
    match kwaai_rpc::connect(&run).await {
        Err(Error::NotRunning) => {}
        other => panic!("expected NotRunning, got {:?}", other.map(|_| ())),
    }
}

/// Shutting down removes what told clients the node was there.
#[tokio::test]
async fn dropping_the_handle_removes_the_files_clients_look_for() {
    let (_tmp, run, server) = serve().await;
    assert!(kwaai_rpc::port_file(&run).exists());
    assert!(auth::token_path(&run).exists());
    drop(server);
    assert!(!kwaai_rpc::port_file(&run).exists());
    assert!(!auth::token_path(&run).exists());
    #[cfg(unix)]
    assert!(!kwaai_rpc::socket_path(&run).exists());
}
