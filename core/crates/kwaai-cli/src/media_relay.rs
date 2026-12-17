//! Session media ops, relayed to the `media serve` child.
//!
//! The daemon never runs the engines: each op opens a stream to the worker
//! over loopback and passes frames through, so a crash there ends the op
//! with an error instead of taking down the node.

use std::collections::HashMap;
use std::sync::Arc;

use kwaai_rpc::tonic::{self, service::interceptor::InterceptedService, transport::Channel, Code};
use kwaai_rpc::v1::error::Code as ErrorCode;
use kwaai_rpc::v1::media_worker_client::MediaWorkerClient;
use kwaai_rpc::v1::{
    media_open, server_frame, worker_in, worker_out, MediaOpen, MediaStatus, MediaStatusRequest,
    ServerFrame, WorkerIn, WorkerOut,
};
use tokio::sync::{mpsc, oneshot, Mutex};
use tonic::Status;

use crate::grpc_server::{done_frame, error_frame};

/// Frames queued for the worker per op: ~6 s of 100 ms microphone chunks.
const INPUT_QUEUE: usize = 64;
/// Text is not live: a whole reply may arrive while the voice still loads.
const TEXT_QUEUE: usize = 4096;
/// TTS sends a sentence per message; allow long ones through.
const MAX_WORKER_MESSAGE: usize = 16 * 1024 * 1024;

type OutTx = mpsc::Sender<Result<ServerFrame, Status>>;
type Cancels = Arc<Mutex<HashMap<u64, oneshot::Sender<()>>>>;

struct Op {
    input: mpsc::Sender<WorkerIn>,
    /// Ends the op with this error; the op's own task reports it.
    abort: Option<oneshot::Sender<(ErrorCode, String)>>,
}

/// Open media ops on one Session, by op id.
#[derive(Clone, Default)]
pub struct MediaOps(Arc<Mutex<HashMap<u64, Op>>>);

type Client = MediaWorkerClient<InterceptedService<Channel, kwaai_rpc::auth::BearerAuth>>;

async fn connect() -> Result<Client, (ErrorCode, String)> {
    let unavailable = |why: String| {
        let hint = if cfg!(voice) {
            "is media.enabled off, or is the worker still starting?"
        } else {
            "this daemon was built without the 'voice' feature"
        };
        (
            ErrorCode::Unavailable,
            format!("media worker not reachable: {why} ({hint})"),
        )
    };
    let mgr = crate::daemon::MediaManager::new();
    let port = mgr
        .read_port()
        .ok_or_else(|| unavailable("no port file".into()))?;
    let token = kwaai_rpc::auth::read_token_file(&mgr.token_file)
        .map_err(|e| unavailable(format!("token: {e}")))?;
    let channel = tonic::transport::Endpoint::from_shared(format!("http://127.0.0.1:{port}"))
        .map_err(|e| unavailable(e.to_string()))?
        .connect()
        .await
        .map_err(|e| unavailable(e.to_string()))?;
    let auth = kwaai_rpc::auth::BearerAuth::new(&token).map_err(|e| unavailable(e.to_string()))?;
    Ok(MediaWorkerClient::with_interceptor(channel, auth)
        .max_decoding_message_size(MAX_WORKER_MESSAGE))
}

fn code_of(s: &Status) -> ErrorCode {
    match s.code() {
        Code::NotFound => ErrorCode::NotFound,
        Code::InvalidArgument => ErrorCode::InvalidArgument,
        Code::Unavailable => ErrorCode::Unavailable,
        Code::Cancelled => ErrorCode::Cancelled,
        _ => ErrorCode::Internal,
    }
}

fn reply(id: u64, out: WorkerOut) -> Option<ServerFrame> {
    let body = match out.body? {
        worker_out::Body::Event(e) => server_frame::Body::MediaEvent(e),
        worker_out::Body::Chunk(c) => server_frame::Body::MediaChunk(c),
        worker_out::Body::Status(s) => server_frame::Body::MediaStatus(s),
    };
    Some(ServerFrame {
        id,
        body: Some(body),
    })
}

fn queue_len(open: &MediaOpen) -> usize {
    match open.task {
        Some(media_open::Task::Tts(_)) => TEXT_QUEUE,
        _ => INPUT_QUEUE,
    }
}

/// `media_open`: starts the op; replies flow until Done or Error.
pub async fn open(id: u64, open: MediaOpen, ops: MediaOps, out_tx: OutTx, cancels: Cancels) {
    let (input, rx) = mpsc::channel(queue_len(&open));
    let (abort, mut abort_rx) = oneshot::channel();
    {
        let mut map = ops.0.lock().await;
        if map.contains_key(&id) {
            let _ = out_tx
                .send(Ok(error_frame(
                    id,
                    ErrorCode::InvalidArgument,
                    "op id already open",
                )))
                .await;
            return;
        }
        let _ = input.try_send(WorkerIn {
            body: Some(worker_in::Body::Open(open)),
        });
        map.insert(
            id,
            Op {
                input,
                abort: Some(abort),
            },
        );
    }
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    cancels.lock().await.insert(id, cancel_tx);

    tokio::spawn(async move {
        let ended = async {
            let mut client = connect().await?;
            let mut replies = client
                .open(tokio_stream::wrappers::ReceiverStream::new(rx))
                .await
                .map_err(|s| (code_of(&s), s.message().to_string()))?
                .into_inner();
            // A oneshot must not be polled again once it has resolved.
            let (mut cancel_live, mut abort_live) = (true, true);
            loop {
                tokio::select! {
                    msg = replies.message() => match msg {
                        Ok(Some(m)) => {
                            if let Some(f) = reply(id, m) {
                                if out_tx.send(Ok(f)).await.is_err() {
                                    return Ok(());
                                }
                            }
                        }
                        Ok(None) => return Ok(()),
                        Err(s) => return Err((code_of(&s), s.message().to_string())),
                    },
                    r = &mut cancel_rx, if cancel_live => {
                        cancel_live = false;
                        if r.is_ok() {
                            return Err((ErrorCode::Cancelled, "cancelled by client".into()));
                        }
                    }
                    why = &mut abort_rx, if abort_live => {
                        abort_live = false;
                        if let Ok(why) = why {
                            return Err(why);
                        }
                    }
                }
            }
        }
        .await;
        // Dropping the input sender here ends the worker's stream, which
        // is how a cancel or abort reaches it.
        cancels.lock().await.remove(&id);
        ops.0.lock().await.remove(&id);
        let frame = match ended {
            Ok(()) => done_frame(id),
            Err((code, msg)) => error_frame(id, code, &msg),
        };
        let _ = out_tx.send(Ok(frame)).await;
    });
}

/// `media_chunk` / `media_text`: input for an open op. Never waits: a full
/// queue means the engine has fallen behind real time, which ends the op.
pub async fn route(id: u64, body: worker_in::Body, ops: &MediaOps) {
    let mut map = ops.0.lock().await;
    // Input racing the op's end is expected; it has nowhere to go.
    let Some(op) = map.get_mut(&id) else {
        return;
    };
    let full = match op.input.try_send(WorkerIn { body: Some(body) }) {
        Ok(()) => false,
        Err(mpsc::error::TrySendError::Full(_)) => true,
        // The op is ending; its task reports how.
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    };
    if full {
        if let Some(abort) = op.abort.take() {
            let _ = abort.send((
                ErrorCode::InvalidArgument,
                format!(
                    "media input overran the {}-message queue: the engine is slower than real time",
                    op.input.max_capacity()
                ),
            ));
        }
    }
}

/// `media_status`: answered here when the worker cannot be, so a client can
/// always tell "not built" and "not running" from "running".
pub async fn status(id: u64, req: MediaStatusRequest, out_tx: OutTx) {
    tokio::spawn(async move {
        let fallback = MediaStatus {
            available: cfg!(voice),
            ..Default::default()
        };
        let ended: Result<(), (ErrorCode, String)> = async {
            let client = connect().await;
            if req.fetch_models {
                // Nothing here can download; saying "missing" would loop the client.
                client.as_ref().map_err(Clone::clone)?;
            }
            let Ok(mut client) = client else {
                let frame = ServerFrame {
                    id,
                    body: Some(server_frame::Body::MediaStatus(fallback)),
                };
                let _ = out_tx.send(Ok(frame)).await;
                return Ok(());
            };
            let mut replies = client
                .status(req)
                .await
                .map_err(|s| (code_of(&s), s.message().to_string()))?
                .into_inner();
            while let Some(m) = replies
                .message()
                .await
                .map_err(|s| (code_of(&s), s.message().to_string()))?
            {
                if let Some(f) = reply(id, m) {
                    let _ = out_tx.send(Ok(f)).await;
                }
            }
            Ok(())
        }
        .await;
        let frame = match ended {
            Ok(()) => done_frame(id),
            Err((code, msg)) => error_frame(id, code, &msg),
        };
        let _ = out_tx.send(Ok(frame)).await;
    });
}

/// The Session ended: ops still open can never receive more input.
pub async fn end_session(ops: &MediaOps) {
    for (_, mut op) in ops.0.lock().await.drain() {
        if let Some(abort) = op.abort.take() {
            let _ = abort.send((ErrorCode::Cancelled, "session closed".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kwaai_rpc::v1::{MediaChunk, SttTask, TtsTask};

    #[test]
    fn only_live_audio_is_held_to_real_time() {
        let open = |task| MediaOpen { task: Some(task) };
        let stt = open(media_open::Task::Stt(SttTask::default()));
        let tts = open(media_open::Task::Tts(TtsTask::default()));
        assert_eq!(queue_len(&stt), INPUT_QUEUE);
        assert_eq!(queue_len(&tts), TEXT_QUEUE);
    }

    #[tokio::test]
    async fn input_past_the_queue_aborts_the_op() {
        let ops = MediaOps::default();
        let (input, _unread) = mpsc::channel(INPUT_QUEUE);
        let (abort, mut abort_rx) = oneshot::channel();
        ops.0.lock().await.insert(
            9,
            Op {
                input,
                abort: Some(abort),
            },
        );
        let chunk = || worker_in::Body::Chunk(MediaChunk::default());

        for _ in 0..INPUT_QUEUE {
            route(9, chunk(), &ops).await;
        }
        assert!(
            abort_rx.try_recv().is_err(),
            "a full queue is not an overrun yet"
        );
        route(9, chunk(), &ops).await;
        let (code, msg) = abort_rx.try_recv().expect("the next chunk aborts the op");
        assert_eq!(code, ErrorCode::InvalidArgument);
        assert!(msg.contains("overran"), "{msg}");
    }
}
