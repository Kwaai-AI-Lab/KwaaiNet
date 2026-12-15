//! `kwaainet media …`: model management, offline STT/TTS, and a daemon client.

use anyhow::{bail, Context, Result};
use kwaai_media::models::{ModelFile, ModelSet};
use kwaai_media::STT_SAMPLE_RATE;
use kwaai_rpc::v1::{
    client_frame, server_frame, ClientFrame, MediaChunk, MediaEventKind, MediaFormat, MediaKind,
    MediaOpen, SttTask,
};

use crate::cli::{MediaAction, MediaArgs};
use crate::config::{media_models_dir, KwaaiNetConfig, MediaConfig};

pub async fn run(args: MediaArgs) -> Result<()> {
    let cfg = KwaaiNetConfig::load_or_create()?;
    match args.action {
        MediaAction::Models { fetch } => models(&cfg.media, fetch).await,
        MediaAction::Listen { wav } => listen(&wav).await,
        #[cfg(voice)]
        MediaAction::Transcribe { wav } => crate::media_worker::transcribe_file(&cfg.media, &wav),
        #[cfg(voice)]
        MediaAction::Say { text, out, voice } => {
            crate::media_worker::say_to_file(&cfg.media, &text, voice.as_deref(), &out)
        }
        #[cfg(voice)]
        MediaAction::Serve => crate::media_worker::serve(cfg.media).await,
        #[cfg(not(voice))]
        MediaAction::Transcribe { .. } | MediaAction::Say { .. } | MediaAction::Serve => {
            bail!("built without speech support; rebuild with: cargo build --features voice")
        }
    }
}

/// Every model file the configured STT model and TTS voice need.
pub fn wanted_files(models: &ModelSet, media: &MediaConfig) -> Result<Vec<ModelFile>> {
    let mut files = models.stt_files(media.stt_model())?;
    files.extend(models.tts_files(media.tts_voice())?);
    Ok(files)
}

/// Downloads whatever [`wanted_files`] is missing; `progress(file, done, total)`.
pub async fn fetch_missing(
    media: &MediaConfig,
    progress: &mut (dyn FnMut(&str, u64, Option<u64>) + Send),
) -> Result<()> {
    let models = ModelSet::new(media_models_dir());
    let missing = models.missing(wanted_files(&models, media)?);
    if missing.is_empty() {
        return Ok(());
    }
    let mut job = crate::downloads::DownloadJob::start("speech models", missing.len());
    for (i, f) in missing.iter().enumerate() {
        let name = f.dest.display().to_string();
        job.file(i + 1, &name);
        let dest = models.root().join(&f.dest);
        let Some(sha256) = f.sha256 else {
            let e = anyhow::anyhow!(
                "{}/{} has no pinned checksum in this build, so it is not fetched; place it at {} by hand",
                f.repo,
                f.file,
                dest.display()
            );
            job.fail(&e);
            return Err(e);
        };
        let r = crate::hf::fetch_file(f.repo, f.revision, &f.file, sha256, &dest, &mut |d, t| {
            job.progress(d, t);
            progress(&name, d, t)
        })
        .await;
        if let Err(e) = r {
            job.fail(&e);
            return Err(e);
        }
    }
    Ok(())
}

async fn models(media: &MediaConfig, fetch: bool) -> Result<()> {
    let models = ModelSet::new(media_models_dir());
    if fetch {
        let mut last = String::new();
        fetch_missing(media, &mut |file, done, total| {
            use std::io::Write as _;
            if file != last {
                if !last.is_empty() {
                    println!();
                }
                last = file.to_string();
            }
            let pct = total.and_then(|t| (done * 100).checked_div(t)).unwrap_or(0);
            print!("\r  {file}  {pct}%  ({} MB)", done / 1_048_576);
            let _ = std::io::stdout().flush();
        })
        .await?;
        println!();
    }
    println!("Media models in {}", models.root().display());
    let wanted = wanted_files(&models, media)?;
    let missing = models.missing(wanted.clone());
    for f in &wanted {
        let mark = if missing.contains(f) { "missing" } else { "ok" };
        println!("  {mark:7}  {}  ({})", f.dest.display(), f.repo);
    }
    if !missing.is_empty() {
        println!("\nDownload them with: kwaainet media models --fetch");
    }
    Ok(())
}

/// Reads a WAV as 16 kHz mono s16, taking the first channel and resampling.
pub fn read_wav_16k(path: &std::path::Path) -> Result<Vec<i16>> {
    let mut r =
        hound::WavReader::open(path).with_context(|| format!("opening {}", path.display()))?;
    let spec = r.spec();
    if spec.sample_format != hound::SampleFormat::Int || spec.bits_per_sample != 16 {
        bail!("{} is not 16-bit PCM", path.display());
    }
    if spec.sample_rate == 0 {
        bail!("{} has a sample rate of 0 Hz", path.display());
    }
    let all: Vec<i16> = r.samples::<i16>().collect::<Result<_, _>>()?;
    let mono: Vec<i16> = all
        .iter()
        .step_by(spec.channels.max(1) as usize)
        .copied()
        .collect();
    Ok(kwaai_media::pcm::resample_linear(
        &mono,
        spec.sample_rate,
        STT_SAMPLE_RATE,
    ))
}

/// Streams a WAV through the daemon's Session in real time, printing events.
async fn listen(wav: &std::path::Path) -> Result<()> {
    use kwaai_rpc::tonic;
    let pcm = read_wav_16k(wav)?;
    let port: u16 = std::fs::read_to_string(crate::grpc_server::grpc_port_file())
        .context("daemon gRPC port file — is the daemon running?")?
        .trim()
        .parse()?;
    let token = kwaai_rpc::auth::client_token(&crate::config::run_dir())?;
    let channel = tonic::transport::Endpoint::from_shared(format!("http://127.0.0.1:{port}"))?
        .connect()
        .await
        .context("connecting to the daemon")?;
    let mut client = kwaai_rpc::v1::kwaai_net_client::KwaaiNetClient::with_interceptor(
        channel,
        kwaai_rpc::auth::BearerAuth::new(&token)?,
    );

    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let mut inbound = client
        .session(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await?
        .into_inner();
    const OP: u64 = 1;
    tx.send(ClientFrame {
        id: OP,
        body: Some(client_frame::Body::MediaOpen(MediaOpen {
            task: Some(kwaai_rpc::v1::media_open::Task::Stt(SttTask {
                partials: true,
                ..Default::default()
            })),
        })),
    })
    .await?;

    // The mic's pace: one 100 ms chunk per 100 ms.
    let sender = tokio::spawn(async move {
        let mut chunks: Vec<&[i16]> = pcm.chunks(STT_SAMPLE_RATE as usize / 10).collect();
        // An empty file still sends the end marker, or the op never finishes.
        if chunks.is_empty() {
            chunks.push(&[]);
        }
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(100));
        let n = chunks.len();
        for (i, c) in chunks.into_iter().enumerate() {
            tick.tick().await;
            let frame = ClientFrame {
                id: OP,
                body: Some(client_frame::Body::MediaChunk(audio_chunk(c, i + 1 == n))),
            };
            if tx.send(frame).await.is_err() {
                break;
            }
        }
        // Keep the session open until the reply stream ends.
        tx
    });

    while let Some(frame) = inbound.message().await? {
        if frame.id != OP {
            continue;
        }
        match frame.body {
            Some(server_frame::Body::MediaEvent(e)) => {
                let kind = MediaEventKind::try_from(e.kind)
                    .unwrap_or(MediaEventKind::MediaEventUnspecified);
                println!("[{:>6} ms] {:<14} {}", e.t_ms, kind.as_str_name(), e.text);
            }
            Some(server_frame::Body::Done(_)) => break,
            Some(server_frame::Body::Error(e)) => bail!("daemon: {}", e.message),
            _ => {}
        }
    }
    drop(sender);
    Ok(())
}

fn audio_chunk(samples: &[i16], end: bool) -> MediaChunk {
    MediaChunk {
        kind: MediaKind::Audio as i32,
        format: MediaFormat::PcmS16le as i32,
        sample_rate: STT_SAMPLE_RATE,
        channels: 1,
        end,
        payload: Some(kwaai_rpc::v1::media_chunk::Payload::Data(
            kwaai_media::pcm::i16_to_s16le(samples),
        )),
        ..Default::default()
    }
}
