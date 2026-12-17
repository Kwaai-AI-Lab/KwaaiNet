//! `kwaainet media serve`: the child that runs the speech engines.
//!
//! The daemon relays Session media ops here over loopback gRPC, so a crash
//! in whisper.cpp or candle takes down this process, not the node.
// Errors here are tonic `Status`es bound for the wire; boxing them buys nothing.
#![allow(clippy::result_large_err)]

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use kwaai_media::models::ModelSet;
use kwaai_media::stt::{SttConfig, SttEngine, SttEvent};
use kwaai_media::text::Speakable;
use kwaai_media::tts::{TtsConfig, TtsEngine};
use kwaai_media::{MediaError, STT_SAMPLE_RATE};
use kwaai_rpc::tonic::{self, Request, Response, Status, Streaming};
use kwaai_rpc::v1::media_worker_server::{MediaWorker, MediaWorkerServer};
use kwaai_rpc::v1::{
    media_chunk, media_open, worker_in, worker_out, MediaChunk, MediaEvent, MediaEventKind,
    MediaFormat, MediaKind, MediaStatus, MediaStatusRequest, SttTask, TtsTask, WorkerIn, WorkerOut,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{info, warn};

use crate::config::{media_models_dir, MediaConfig};

/// Input queued between the gRPC stream and an engine thread (~6 s of 100 ms chunks).
const INPUT_QUEUE: usize = 64;
const OUTPUT_QUEUE: usize = 64;

type Out = mpsc::Sender<Result<WorkerOut, Status>>;

/// A panicking engine thread must not wedge every later op.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Worker {
    media: MediaConfig,
    models: ModelSet,
    /// Held only to read or swap; loading happens under `loading`.
    stt: Mutex<Option<Arc<SttEngine>>>,
    tts: Mutex<Option<Arc<TtsEngine>>>,
    loading: Mutex<()>,
    last_used: Mutex<Instant>,
    fetching: tokio::sync::Mutex<()>,
}

/// The loaded engine, or loads it under `loading` so `status` never waits on a load.
fn loaded<T>(
    slot: &Mutex<Option<Arc<T>>>,
    loading: &Mutex<()>,
    load: impl FnOnce() -> Result<T, Status>,
) -> Result<Arc<T>, Status> {
    if let Some(e) = &*lock(slot) {
        return Ok(e.clone());
    }
    let _one = lock(loading);
    if let Some(e) = &*lock(slot) {
        return Ok(e.clone());
    }
    let e = Arc::new(load()?);
    *lock(slot) = Some(e.clone());
    Ok(e)
}

impl Worker {
    fn touch(&self) {
        *lock(&self.last_used) = Instant::now();
    }

    /// Loads on first use; blocking, so call it from an engine thread.
    fn stt(&self) -> Result<Arc<SttEngine>, Status> {
        self.touch();
        loaded(&self.stt, &self.loading, || self.load_stt())
    }

    fn tts(&self) -> Result<Arc<TtsEngine>, Status> {
        self.touch();
        loaded(&self.tts, &self.loading, || self.load_tts())
    }

    fn load_stt(&self) -> Result<SttEngine, Status> {
        let t = Instant::now();
        let e = SttEngine::load(stt_config(&self.media, &self.models)?).map_err(status)?;
        info!(
            "STT model {} loaded in {:?}",
            self.media.stt_model(),
            t.elapsed()
        );
        Ok(e)
    }

    fn load_tts(&self) -> Result<TtsEngine, Status> {
        let t = Instant::now();
        let e = TtsEngine::load(tts_config(&self.media, &self.models)).map_err(status)?;
        info!(
            "TTS voice {} loaded in {:?}",
            self.media.tts_voice(),
            t.elapsed()
        );
        Ok(e)
    }

    /// Drops engines no op holds once they have been idle long enough.
    fn unload_idle(&self) {
        let idle = Duration::from_secs(self.media.idle_unload_secs());
        if lock(&self.last_used).elapsed() < idle {
            return;
        }
        for (name, freed) in [
            ("STT", take_if_unused(&self.stt)),
            ("TTS", take_if_unused(&self.tts)),
        ] {
            if freed {
                info!("{name} model unloaded after {idle:?} idle");
            }
        }
    }

    fn status(&self, media: &MediaConfig) -> MediaStatus {
        let present = |files: kwaai_media::Result<Vec<_>>| {
            files.is_ok_and(|f| self.models.missing(f).is_empty())
        };
        MediaStatus {
            available: true,
            worker_running: true,
            stt_models_present: present(self.models.stt_files(media.stt_model())),
            tts_models_present: present(self.models.tts_files(media.tts_voice())),
            stt_loaded: lock(&self.stt).is_some(),
            tts_loaded: lock(&self.tts).is_some(),
            stt_model: media.stt_model().into(),
            tts_voice: media.tts_voice().into(),
        }
    }
}

/// `media` with a client's per-request voice in place of the configured one.
fn with_voice(media: &MediaConfig, voice: Option<String>) -> MediaConfig {
    let mut m = media.clone();
    if let Some(v) = voice.filter(|v| !v.is_empty()) {
        m.tts.voice = Some(v);
    }
    m
}

fn take_if_unused<T>(slot: &Mutex<Option<Arc<T>>>) -> bool {
    let mut s = lock(slot);
    if s.as_ref().is_some_and(|e| Arc::strong_count(e) == 1) {
        *s = None;
        return true;
    }
    false
}

fn stt_config(media: &MediaConfig, models: &ModelSet) -> Result<SttConfig, Status> {
    let mut c = SttConfig::new(
        models.whisper_path(media.stt_model()).map_err(status)?,
        models.vad_path(),
    );
    c.language = media.stt.language.clone();
    c.initial_prompt = Some(media.stt_prompt().to_string());
    c.vad.hang_ms = u64::from(media.vad_silence_ms());
    c.partial_interval_ms = u64::from(media.partial_interval_ms());
    c.use_gpu = media.stt_gpu();
    Ok(c)
}

fn tts_config(media: &MediaConfig, models: &ModelSet) -> TtsConfig {
    let mut c = TtsConfig::new(models.kokoro_dir(), media.tts_voice());
    c.speed = media.tts.speed;
    c.use_gpu = media.tts_gpu();
    c
}

fn status(e: MediaError) -> Status {
    match e {
        MediaError::ModelMissing(path) => Status::not_found(format!(
            "speech models are not downloaded ({path} missing) — run `kwaainet media models --fetch`"
        )),
        MediaError::Input(m) => Status::invalid_argument(m),
        MediaError::Load(m) | MediaError::Inference(m) => Status::internal(m),
    }
}

struct Svc(Arc<Worker>);

#[tonic::async_trait]
impl MediaWorker for Svc {
    type OpenStream = ReceiverStream<Result<WorkerOut, Status>>;
    type StatusStream = ReceiverStream<Result<WorkerOut, Status>>;

    async fn open(
        &self,
        request: Request<Streaming<WorkerIn>>,
    ) -> Result<Response<Self::OpenStream>, Status> {
        let mut inbound = request.into_inner();
        let first = inbound
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("stream closed before open"))?;
        let Some(worker_in::Body::Open(open)) = first.body else {
            return Err(Status::invalid_argument("first message must be open"));
        };
        let (out, rx) = mpsc::channel(OUTPUT_QUEUE);
        let worker = self.0.clone();
        match open.task {
            Some(media_open::Task::Stt(task)) => run_stt(worker, task, inbound, out),
            Some(media_open::Task::Tts(task)) => run_tts(worker, task, inbound, out),
            None => return Err(Status::invalid_argument("open names no task")),
        }
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn status(
        &self,
        request: Request<MediaStatusRequest>,
    ) -> Result<Response<Self::StatusStream>, Status> {
        let (out, rx) = mpsc::channel(OUTPUT_QUEUE);
        let worker = self.0.clone();
        let req = request.into_inner();
        let fetch = req.fetch_models;
        let media = with_voice(&worker.media, req.tts_voice);
        tokio::spawn(async move {
            if fetch {
                let _one_at_a_time = worker.fetching.lock().await;
                let progress_out = out.clone();
                let mut last_pct = u64::MAX;
                let r = crate::media_cmd::fetch_missing(&media, &mut |file, done, total| {
                    let pct = total.and_then(|t| (done * 100).checked_div(t)).unwrap_or(0);
                    if pct != last_pct {
                        last_pct = pct;
                        // Lossy on purpose: a slow reader skips progress, not the download.
                        let _ = progress_out.try_send(Ok(event(
                            MediaEventKind::ModelProgress,
                            file,
                            0,
                            done,
                            total.unwrap_or(0),
                        )));
                    }
                })
                .await;
                if let Err(e) = r {
                    let _ = out
                        .send(Err(Status::unavailable(format!(
                            "model download failed: {e:#}"
                        ))))
                        .await;
                    return;
                }
            }
            let _ = out
                .send(Ok(WorkerOut {
                    body: Some(worker_out::Body::Status(worker.status(&media))),
                }))
                .await;
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

fn event(kind: MediaEventKind, text: &str, t_ms: u64, done: u64, total: u64) -> WorkerOut {
    WorkerOut {
        body: Some(worker_out::Body::Event(MediaEvent {
            kind: kind as i32,
            text: text.to_string(),
            t_ms,
            done,
            total,
            ..Default::default()
        })),
    }
}

fn stt_event(e: SttEvent) -> WorkerOut {
    match e {
        SttEvent::SpeechStart { t_ms } => event(MediaEventKind::SpeechStart, "", t_ms, 0, 0),
        SttEvent::Partial { text, t_ms } => event(MediaEventKind::Partial, &text, t_ms, 0, 0),
        SttEvent::SpeechEnd { t_ms } => event(MediaEventKind::SpeechEnd, "", t_ms, 0, 0),
        SttEvent::Final { text, t_ms } => event(MediaEventKind::Final, &text, t_ms, 0, 0),
    }
}

/// Checks a chunk is 16 kHz mono s16 audio and decodes it.
fn stt_pcm(c: &MediaChunk) -> Result<Vec<i16>, Status> {
    let ok = c.kind == MediaKind::Audio as i32
        && c.format == MediaFormat::PcmS16le as i32
        && c.sample_rate == STT_SAMPLE_RATE
        && c.channels == 1;
    if !ok {
        return Err(Status::invalid_argument(
            "speech-to-text takes AUDIO chunks of PCM_S16LE, 16000 Hz, 1 channel",
        ));
    }
    match &c.payload {
        Some(media_chunk::Payload::Data(d)) => kwaai_media::pcm::s16le_to_i16(d).map_err(status),
        None => Ok(Vec::new()),
    }
}

/// Moves inbound messages onto a queue an engine thread can block on. The
/// queue closing without an end marker means the op was cancelled.
fn forward<T: Send + 'static>(
    mut inbound: Streaming<WorkerIn>,
    out: Out,
    mut decode: impl FnMut(worker_in::Body) -> Result<(T, bool), Status> + Send + 'static,
) -> mpsc::Receiver<T> {
    let (tx, rx) = mpsc::channel(INPUT_QUEUE);
    tokio::spawn(async move {
        while let Ok(Some(msg)) = inbound.message().await {
            let Some(body) = msg.body else { continue };
            match decode(body) {
                Ok((item, end)) => {
                    if tx.send(item).await.is_err() || end {
                        return;
                    }
                }
                Err(e) => {
                    let _ = out.send(Err(e)).await;
                    return;
                }
            }
        }
    });
    rx
}

/// Runs an op's engine work, reporting an error or a panic on `out`; a
/// panic would otherwise drop `out` and read as a clean Done.
fn engine_thread(
    worker: Arc<Worker>,
    out: Out,
    work: impl FnOnce() -> Result<(), Status> + Send + 'static,
) {
    tokio::task::spawn_blocking(move || {
        let result = std::panic::catch_unwind(AssertUnwindSafe(work))
            .unwrap_or_else(|_| Err(Status::internal("the speech engine crashed")));
        worker.touch();
        if let Err(e) = result {
            let _ = out.blocking_send(Err(e));
        }
    });
}

fn run_stt(worker: Arc<Worker>, task: SttTask, inbound: Streaming<WorkerIn>, out: Out) {
    let mut input = forward(inbound, out.clone(), |body| match body {
        worker_in::Body::Chunk(c) => Ok((stt_pcm(&c).map(|p| (p, c.end))?, c.end)),
        _ => Err(Status::invalid_argument(
            "speech-to-text takes media_chunk input",
        )),
    });
    let w = worker.clone();
    engine_thread(worker, out.clone(), move || {
        let worker = w;
        {
            let engine = worker.stt()?;
            let mut session = engine
                .session_with(|c| {
                    if task.language.is_some() {
                        c.language.clone_from(&task.language);
                    }
                    if let Some(ms) = task.vad_silence_ms {
                        c.vad.hang_ms = u64::from(ms.clamp(100, 5000));
                    }
                    if !task.partials {
                        c.partial_interval_ms = 0;
                    }
                })
                .map_err(status)?;
            while let Some((mut pcm, mut end)) = input.blocking_recv() {
                // Catch up in one push if the engine fell behind real time.
                while !end {
                    let Ok((more, e)) = input.try_recv() else {
                        break;
                    };
                    pcm.extend(more);
                    end = e;
                }
                let mut events = session.push(&pcm).map_err(status)?;
                if end {
                    events.extend(session.finish().map_err(status)?);
                }
                for e in events {
                    if out.blocking_send(Ok(stt_event(e))).is_err() {
                        return Ok(());
                    }
                }
                if end {
                    break;
                }
            }
            Ok(())
        }
    });
}

fn run_tts(worker: Arc<Worker>, task: TtsTask, inbound: Streaming<WorkerIn>, out: Out) {
    let mut input = forward(inbound, out.clone(), |body| match body {
        worker_in::Body::Text(t) => Ok(((t.text, t.end), t.end)),
        _ => Err(Status::invalid_argument(
            "text-to-speech takes media_text input",
        )),
    });
    let w = worker.clone();
    engine_thread(worker, out.clone(), move || {
        let worker = w;
        {
            let engine = worker.tts()?;
            let voice = task.voice.as_deref().unwrap_or(worker.media.tts_voice());
            if !engine.voice_available(voice) {
                return Err(Status::not_found(format!(
                    "voice {voice:?} is not downloaded — set media.tts.voice and run `kwaainet media models --fetch`"
                )));
            }
            let speed = task.speed.or(worker.media.tts.speed);
            let rate = engine.sample_rate();
            let mut spoken: u64 = 0;
            let quick = task
                .quick_start
                .unwrap_or_else(|| worker.media.tts_quick_start());
            let mut text = if quick {
                Speakable::quick_start()
            } else {
                Speakable::new()
            };
            while let Some((piece, end)) = input.blocking_recv() {
                let mut sentences = text.push(&piece);
                if end {
                    sentences.extend(text.finish());
                }
                for s in sentences {
                    let t_ms = spoken * 1000 / u64::from(rate);
                    if out
                        .blocking_send(Ok(event(MediaEventKind::SegmentStart, &s, t_ms, 0, 0)))
                        .is_err()
                    {
                        return Ok(());
                    }
                    let mut gone = false;
                    engine
                        .synthesize_as(&s, voice, speed, &mut |pcm| {
                            let chunk = audio_out(&pcm, rate, spoken);
                            spoken += pcm.len() as u64;
                            gone |= out.blocking_send(Ok(chunk)).is_err();
                        })
                        .map_err(status)?;
                    if gone {
                        return Ok(());
                    }
                }
                if end {
                    break;
                }
            }
            Ok(())
        }
    });
}

fn audio_out(pcm: &[i16], rate: u32, samples_before: u64) -> WorkerOut {
    WorkerOut {
        body: Some(worker_out::Body::Chunk(MediaChunk {
            kind: MediaKind::Audio as i32,
            format: MediaFormat::PcmS16le as i32,
            capture_ts_us: samples_before * 1_000_000 / u64::from(rate),
            sample_rate: rate,
            channels: 1,
            payload: Some(media_chunk::Payload::Data(kwaai_media::pcm::i16_to_s16le(
                pcm,
            ))),
            ..Default::default()
        })),
    }
}

pub async fn serve(media: MediaConfig) -> Result<()> {
    let mgr = crate::daemon::MediaManager::new();
    // A port file a crashed predecessor left names a freed port anyone on
    // this machine may now hold; no relay may dial it again.
    mgr.remove_port();
    crate::supervisor::watch_parent_from_start();
    mgr.write_pid(std::process::id());

    let worker = Arc::new(Worker {
        models: ModelSet::new(media_models_dir()),
        media,
        stt: Mutex::new(None),
        tts: Mutex::new(None),
        loading: Mutex::new(()),
        last_used: Mutex::new(Instant::now()),
        fetching: tokio::sync::Mutex::new(()),
    });
    let idle = worker.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        loop {
            tick.tick().await;
            idle.unload_idle();
        }
    });

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .context("binding the media worker port")?;
    let port = listener.local_addr()?.port();
    let token = kwaai_rpc::auth::generate().context("generating media worker token")?;
    kwaai_rpc::auth::write_token_file(&mgr.token_file, &token)
        .context("writing media worker token")?;
    // Port last, and only after the old one was removed above: a relay reads
    // the token first, so a token from this run is never paired with an old port.
    mgr.write_port(port).context("writing media worker port")?;
    info!("media worker listening on 127.0.0.1:{port}");

    let svc = MediaWorkerServer::with_interceptor(
        Svc(worker),
        kwaai_rpc::auth::RequireBearer::new(&token),
    );
    let served = tonic::transport::Server::builder()
        .add_service(svc)
        .serve_with_incoming_shutdown(
            tokio_stream::wrappers::TcpListenerStream::new(listener),
            crate::supervisor::stop_requested(),
        )
        .await;
    mgr.clear();
    if let Err(e) = &served {
        warn!("media worker stopped with an error: {e}");
    }
    info!("media worker stopped");
    Ok(served?)
}

/// `kwaainet media transcribe`: the whole file through one streaming session.
pub fn transcribe_file(media: &MediaConfig, wav: &std::path::Path) -> Result<()> {
    let models = ModelSet::new(media_models_dir());
    let mut cfg = stt_config(media, &models).map_err(|s| anyhow::anyhow!("{}", s.message()))?;
    cfg.partial_interval_ms = 0;
    let engine = SttEngine::load(cfg)?;
    let pcm = crate::media_cmd::read_wav_16k(wav)?;
    let mut session = engine.session()?;
    let mut events = Vec::new();
    for c in pcm.chunks(STT_SAMPLE_RATE as usize / 10) {
        events.extend(session.push(c)?);
    }
    events.extend(session.finish()?);
    for e in events {
        if let SttEvent::Final { text, t_ms } = e {
            println!("[{t_ms:>6} ms] {text}");
        }
    }
    Ok(())
}

/// `kwaainet media say`: speaks `text` a sentence at a time into a WAV.
pub fn say_to_file(
    media: &MediaConfig,
    text: &str,
    voice: Option<&str>,
    out: &std::path::Path,
) -> Result<()> {
    let models = ModelSet::new(media_models_dir());
    let engine = TtsEngine::load(tts_config(media, &models))?;
    let voice = voice.unwrap_or(media.tts_voice());
    anyhow::ensure!(
        engine.voice_available(voice),
        "voice {voice:?} is not downloaded"
    );
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: engine.sample_rate(),
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(out, spec)?;
    let mut sp = Speakable::new();
    let mut sentences = sp.push(text);
    sentences.extend(sp.finish());
    for s in sentences {
        let mut pcm = Vec::new();
        engine.synthesize_as(&s, voice, media.tts.speed, &mut |c| pcm.extend(c))?;
        for x in pcm {
            w.write_sample(x)?;
        }
    }
    w.finalize()?;
    println!("wrote {}", out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker(models: &std::path::Path, media: MediaConfig) -> Worker {
        Worker {
            media,
            models: ModelSet::new(models.to_path_buf()),
            stt: Mutex::new(None),
            tts: Mutex::new(None),
            loading: Mutex::new(()),
            last_used: Mutex::new(Instant::now()),
            fetching: tokio::sync::Mutex::new(()),
        }
    }

    #[test]
    fn a_requested_voice_replaces_the_configured_one() {
        let media = MediaConfig::default();
        assert_eq!(
            with_voice(&media, Some("bm_george".into())).tts_voice(),
            "bm_george"
        );
        assert_eq!(with_voice(&media, Some(String::new())), media);
        assert_eq!(with_voice(&media, None), media);
    }

    #[test]
    fn status_describes_the_requested_voice() {
        let dir = tempfile::tempdir().unwrap();
        let w = worker(dir.path(), MediaConfig::default());
        for f in w.models.tts_files(w.media.tts_voice()).unwrap() {
            let p = dir.path().join(&f.dest);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"").unwrap();
        }

        assert!(w.status(&w.media).tts_models_present);
        let other = w.status(&with_voice(&w.media, Some("bm_george".into())));
        assert!(!other.tts_models_present);
        assert_eq!(other.tts_voice, "bm_george");
        // A name that is not a single path component is never "present".
        let bad = w.status(&with_voice(&w.media, Some("../x".into())));
        assert!(!bad.tts_models_present);
    }
}
