//! Session media ops, relayed to the `media serve` child.
//!
//! The daemon never runs the engines: each op opens a stream to the worker
//! over loopback and passes frames through, so a crash there ends the op
//! with an error instead of taking down the node.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use kwaai_rpc::tonic::{self, service::interceptor::InterceptedService, transport::Channel, Code};
use kwaai_rpc::v1::error::Code as ErrorCode;
use kwaai_rpc::v1::media_worker_client::MediaWorkerClient;
use kwaai_rpc::v1::{
    media_chunk, media_open, server_frame, worker_in, worker_out, MediaOpen, MediaStatus,
    MediaStatusRequest, ServerFrame, WorkerIn, WorkerOut,
};
use tokio::sync::{mpsc, oneshot, Mutex};
use tonic::Status;

use crate::grpc_server::{done_frame, error_frame};

/// Frames queued for the worker per op: ~6 s of 100 ms microphone chunks.
const INPUT_QUEUE: usize = 64;
/// Text is not live: a whole reply may arrive while the voice still loads.
const TEXT_QUEUE: usize = 4096;
/// Largest payload one `media_chunk` may carry: 2 s of 16 kHz mono s16.
/// With both queues full that bounds an op's buffered input near 8 MiB;
/// only an audio op, with the shorter queue, is given chunks.
const MAX_CHUNK_BYTES: usize = 64 * 1024;
/// Text one TTS op may be given in all, across its `media_text` frames.
const MAX_TTS_TEXT_BYTES: usize = 256 * 1024;
/// Media ops one Session may have open at once; each holds an engine thread.
const MAX_OPS_PER_SESSION: usize = 8;
/// How long the worker has to accept an op before it fails as unavailable.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// TTS sends a sentence per message; allow long ones through.
const MAX_WORKER_MESSAGE: usize = 16 * 1024 * 1024;

type OutTx = mpsc::Sender<Result<ServerFrame, Status>>;
type Cancels = Arc<Mutex<HashMap<u64, oneshot::Sender<()>>>>;

struct Op {
    input: mpsc::Sender<WorkerIn>,
    /// Ends the op with this error; the op's own task reports it.
    abort: Option<oneshot::Sender<(ErrorCode, String)>>,
    /// The client has sent its end marker: the op needs no more input and
    /// finishes on its own, even if the Session's inbound side closes.
    ended: bool,
    /// `media_text` bytes given to this op so far.
    text_bytes: usize,
}

impl Op {
    fn new(input: mpsc::Sender<WorkerIn>, abort: oneshot::Sender<(ErrorCode, String)>) -> Self {
        Self {
            input,
            abort: Some(abort),
            ended: false,
            text_bytes: 0,
        }
    }

    /// A TTS op: its queue holds text, which may arrive faster than real time.
    fn takes_text(&self) -> bool {
        self.input.max_capacity() == TEXT_QUEUE
    }

    fn abort(&mut self, code: ErrorCode, msg: String) {
        if let Some(abort) = self.abort.take() {
            let _ = abort.send((code, msg));
        }
    }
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
    // Token before port. A worker removes the port file before it writes a
    // new token, so a token from the current worker is never paired with a
    // stale port; a stale token sent to a stale port is already dead.
    let token = kwaai_rpc::auth::read_token_file(&mgr.token_file)
        .map_err(|e| unavailable(format!("token: {e}")))?;
    let port = mgr
        .read_port()
        .ok_or_else(|| unavailable("no port file".into()))?;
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
    let refused = {
        let mut map = ops.0.lock().await;
        // The cancel registry is shared with every other op type: a reused
        // id would replace that op's cancel sender and cancel it silently.
        if map.contains_key(&id) || cancels.lock().await.contains_key(&id) {
            Some((
                ErrorCode::InvalidArgument,
                format!("op id {id} is already in flight"),
            ))
        } else if map.len() >= MAX_OPS_PER_SESSION {
            Some((
                ErrorCode::Unavailable,
                format!("{MAX_OPS_PER_SESSION} media ops already open on this session; retry when one ends"),
            ))
        } else {
            let _ = input.try_send(WorkerIn {
                body: Some(worker_in::Body::Open(open)),
            });
            map.insert(id, Op::new(input, abort));
            None
        }
    };
    if let Some((code, msg)) = refused {
        let _ = out_tx.send(Ok(error_frame(id, code, &msg))).await;
        return;
    }
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    cancels.lock().await.insert(id, cancel_tx);

    tokio::spawn(async move {
        let work = async {
            let opening = async {
                let mut client = connect().await?;
                client
                    .open(tokio_stream::wrappers::ReceiverStream::new(rx))
                    .await
                    .map_err(|s| (code_of(&s), s.message().to_string()))
            };
            let mut replies = tokio::time::timeout(OPEN_TIMEOUT, opening)
                .await
                .map_err(|_| {
                    (
                        ErrorCode::Unavailable,
                        format!("media worker did not accept the op within {OPEN_TIMEOUT:?}"),
                    )
                })??
                .into_inner();
            loop {
                match replies.message().await {
                    Ok(Some(m)) => {
                        if let Some(f) = reply(id, m) {
                            if out_tx.send(Ok(f)).await.is_err() {
                                return Ok(());
                            }
                        }
                    }
                    Ok(None) => return Ok(()),
                    Err(s) => return Err((code_of(&s), s.message().to_string())),
                }
            }
        };
        // Cancel and abort apply from the start, while the op is still
        // opening too. A dropped sender disables its branch.
        let ended = tokio::select! {
            r = work => r,
            Ok(()) = &mut cancel_rx => Err((ErrorCode::Cancelled, "cancelled by client".into())),
            Ok(why) = &mut abort_rx => Err(why),
        };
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
/// So does input past the size limits.
pub async fn route(id: u64, body: worker_in::Body, ops: &MediaOps) {
    let mut map = ops.0.lock().await;
    // Input racing the op's end is expected; it has nowhere to go.
    let Some(op) = map.get_mut(&id) else {
        return;
    };
    let (end, too_big) = match &body {
        // A text op's queue is long enough that chunks in it would escape
        // the bound below; the worker refuses them on a TTS op anyway.
        worker_in::Body::Chunk(_) if op.takes_text() => {
            op.abort(
                ErrorCode::InvalidArgument,
                "text-to-speech takes media_text, not media_chunk".into(),
            );
            return;
        }
        worker_in::Body::Chunk(c) => {
            let bytes = match &c.payload {
                Some(media_chunk::Payload::Data(d)) => d.len(),
                None => 0,
            };
            let too_big = (bytes > MAX_CHUNK_BYTES).then(|| {
                format!("media_chunk of {bytes} bytes is over the {MAX_CHUNK_BYTES}-byte limit")
            });
            (c.end, too_big)
        }
        worker_in::Body::Text(t) => {
            op.text_bytes = op.text_bytes.saturating_add(t.text.len());
            let too_big = (op.text_bytes > MAX_TTS_TEXT_BYTES).then(|| {
                format!("text-to-speech text is over the {MAX_TTS_TEXT_BYTES}-byte limit per op")
            });
            (t.end, too_big)
        }
        worker_in::Body::Open(_) => (false, None),
    };
    if let Some(msg) = too_big {
        op.abort(ErrorCode::InvalidArgument, msg);
        return;
    }
    op.ended |= end;
    match op.input.try_send(WorkerIn { body: Some(body) }) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(_)) => op.abort(
            ErrorCode::InvalidArgument,
            format!(
                "media input overran the {}-message queue: the engine is slower than real time",
                op.input.max_capacity()
            ),
        ),
        // The op is ending; its task reports how.
        Err(mpsc::error::TrySendError::Closed(_)) => {}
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

/// The Session's inbound side closed: ops still waiting for input can never
/// get it. Ops that have their end marker finish and report as usual.
pub async fn end_session(ops: &MediaOps) {
    ops.0.lock().await.retain(|_, op| {
        if !op.ended {
            op.abort(ErrorCode::Cancelled, "session closed".into());
        }
        op.ended
    });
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
    async fn a_text_op_refuses_chunks_before_queueing_them() {
        let ops = MediaOps::default();
        let (input, mut queue) = mpsc::channel(TEXT_QUEUE);
        let (abort, mut abort_rx) = oneshot::channel();
        ops.0.lock().await.insert(9, Op::new(input, abort));

        route(9, worker_in::Body::Chunk(MediaChunk::default()), &ops).await;
        let (code, msg) = abort_rx.try_recv().expect("a chunk aborts a text op");
        assert_eq!(code, ErrorCode::InvalidArgument);
        assert!(msg.contains("media_text"), "{msg}");
        assert!(queue.try_recv().is_err(), "the chunk was not queued");
    }

    #[tokio::test]
    async fn input_past_the_queue_aborts_the_op() {
        let ops = MediaOps::default();
        let (input, _unread) = mpsc::channel(INPUT_QUEUE);
        let (abort, mut abort_rx) = oneshot::channel();
        ops.0.lock().await.insert(9, Op::new(input, abort));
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

    type Queue = mpsc::Receiver<WorkerIn>;
    type AbortRx = oneshot::Receiver<(ErrorCode, String)>;

    /// An op in `ops`; hold the queue to keep it open.
    fn op_in(ops: &mut HashMap<u64, Op>, id: u64) -> (Queue, AbortRx) {
        let (input, queue) = mpsc::channel(INPUT_QUEUE);
        let (abort, abort_rx) = oneshot::channel();
        ops.insert(id, Op::new(input, abort));
        (queue, abort_rx)
    }

    fn audio(bytes: usize, end: bool) -> worker_in::Body {
        worker_in::Body::Chunk(MediaChunk {
            end,
            payload: Some(media_chunk::Payload::Data(vec![0; bytes])),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn closing_the_session_spares_ops_that_have_their_end() {
        let ops = MediaOps::default();
        let ((_q1, mut finished), (_q2, mut waiting)) = {
            let mut map = ops.0.lock().await;
            (op_in(&mut map, 1), op_in(&mut map, 2))
        };
        route(1, audio(3200, true), &ops).await;
        route(2, audio(3200, false), &ops).await;

        end_session(&ops).await;
        assert!(
            finished.try_recv().is_err(),
            "an op with its end marker must finish, not be cancelled"
        );
        let (code, msg) = waiting
            .try_recv()
            .expect("an op still waiting is cancelled");
        assert_eq!(code, ErrorCode::Cancelled);
        assert_eq!(msg, "session closed");
        let left: Vec<u64> = ops.0.lock().await.keys().copied().collect();
        assert_eq!(left, [1], "the ended op stays until its task removes it");
    }

    #[tokio::test]
    async fn oversized_input_aborts_the_op() {
        let ops = MediaOps::default();
        let ((_q1, mut chunk_op), (_q2, mut text_op)) = {
            let mut map = ops.0.lock().await;
            (op_in(&mut map, 1), op_in(&mut map, 2))
        };
        route(1, audio(MAX_CHUNK_BYTES, false), &ops).await;
        assert!(chunk_op.try_recv().is_err(), "at the limit is allowed");
        route(1, audio(MAX_CHUNK_BYTES + 2, false), &ops).await;
        let (code, msg) = chunk_op.try_recv().expect("over the limit aborts");
        assert_eq!(code, ErrorCode::InvalidArgument);
        assert!(msg.contains("byte limit"), "{msg}");

        // The text limit is per op, across frames.
        let text = |n: usize| {
            worker_in::Body::Text(kwaai_rpc::v1::MediaText {
                text: "a".repeat(n),
                end: false,
            })
        };
        route(2, text(MAX_TTS_TEXT_BYTES / 2), &ops).await;
        route(2, text(MAX_TTS_TEXT_BYTES / 2), &ops).await;
        assert!(text_op.try_recv().is_err(), "at the limit is allowed");
        route(2, text(1), &ops).await;
        let (code, msg) = text_op.try_recv().expect("past the limit aborts");
        assert_eq!(code, ErrorCode::InvalidArgument);
        assert!(msg.contains("per op"), "{msg}");
    }

    fn stt() -> MediaOpen {
        MediaOpen {
            task: Some(kwaai_rpc::v1::media_open::Task::Stt(Default::default())),
        }
    }

    async fn refusal(rx: &mut mpsc::Receiver<Result<ServerFrame, Status>>) -> (u64, i32, String) {
        let f = rx.try_recv().expect("a reply").expect("ok frame");
        match f.body {
            Some(server_frame::Body::Error(e)) => (f.id, e.code, e.message),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn open_refuses_an_id_another_op_type_holds() {
        let ops = MediaOps::default();
        let cancels: Cancels = Default::default();
        let (chat_cancel, mut chat_rx) = oneshot::channel();
        cancels.lock().await.insert(5, chat_cancel);
        let (out_tx, mut out_rx) = mpsc::channel(8);

        open(5, stt(), ops.clone(), out_tx, cancels.clone()).await;
        let (id, code, msg) = refusal(&mut out_rx).await;
        assert_eq!((id, code), (5, ErrorCode::InvalidArgument as i32), "{msg}");
        assert!(ops.0.lock().await.is_empty());
        // The chat op's cancel sender is still the one registered.
        let tx = cancels.lock().await.remove(&5).expect("still registered");
        tx.send(()).unwrap();
        assert!(chat_rx.try_recv().is_ok());
    }

    #[tokio::test]
    async fn open_refuses_past_the_per_session_limit() {
        let ops = MediaOps::default();
        let _held: Vec<_> = {
            let mut map = ops.0.lock().await;
            (0..MAX_OPS_PER_SESSION as u64)
                .map(|id| op_in(&mut map, id))
                .collect()
        };
        let (out_tx, mut out_rx) = mpsc::channel(8);
        open(99, stt(), ops.clone(), out_tx, Default::default()).await;
        let (id, code, msg) = refusal(&mut out_rx).await;
        assert_eq!((id, code), (99, ErrorCode::Unavailable as i32), "{msg}");
        assert_eq!(ops.0.lock().await.len(), MAX_OPS_PER_SESSION);
    }
}
