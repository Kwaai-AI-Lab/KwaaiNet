//! Resolve and download HuggingFace model SafeTensors snapshots.
//!
//! Searches the Petals cache and HuggingFace Hub cache for a fully-downloaded
//! snapshot of the requested model, and can download models directly via the
//! HuggingFace Hub HTTP API (no Python or huggingface-cli required).
//!
//! Model IDs use the standard HuggingFace format: `owner/model-name`
//! e.g. `unsloth/Llama-3.1-8B-Instruct`

use crate::downloads::DownloadJob;
use anyhow::{anyhow, bail, Context, Result};
use futures::StreamExt;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

/// Resolve a HuggingFace model ID to a snapshot directory containing
/// `.safetensors` weight shards and `config.json`.
///
/// Searches ALL known cache locations and returns the most complete snapshot
/// (highest shard count). This handles cases where one cache copy has only
/// a partial download while another is fully downloaded.
///
/// Cache roots searched:
///   - `$HF_HOME/` (if set)
///   - `~/.cache/petals/`
///   - `~/.cache/huggingface/`
///   - `~/.cache/huggingface/huggingface/` (misconfigured HF_HOME fallback)
pub fn resolve_snapshot(model_id: &str) -> Result<PathBuf> {
    // HuggingFace converts `owner/model` → directory name `models--owner--model`
    let dir_name = format!("models--{}", model_id.replace('/', "--"));

    let roots = cache_roots()?;

    // Collect all valid snapshots across every cache root, tagged with shard count.
    let mut candidates: Vec<(PathBuf, usize)> = Vec::new();

    for root in &roots {
        let model_dir = root.join(&dir_name);
        if !model_dir.exists() {
            continue;
        }
        if let Some(snapshot) = find_best_snapshot(&model_dir)? {
            let shards = count_valid_shards(&snapshot);
            candidates.push((snapshot, shards));
        }
    }

    if candidates.is_empty() {
        let searched = roots
            .iter()
            .map(|p| format!("  • {}", p.display()))
            .collect::<Vec<_>>()
            .join("\n");
        return Err(anyhow!(
            "Model '{}' not found in local cache.\nSearched:\n{}\n\
             To download: kwaainet shard download {}",
            model_id,
            searched,
            model_id
        ));
    }

    // Pick the most complete snapshot (most valid shards).
    candidates.sort_by_key(|b| std::cmp::Reverse(b.1));
    Ok(candidates.into_iter().next().unwrap().0)
}

/// Find the snapshot directory that has `.safetensors` weight files.
/// Prefers the snapshot with the most shards (most complete download),
/// breaking ties by most recently modified.
fn find_best_snapshot(model_dir: &std::path::Path) -> Result<Option<PathBuf>> {
    let snapshots_dir = model_dir.join("snapshots");
    if !snapshots_dir.exists() {
        return Ok(None);
    }

    let mut candidates: Vec<PathBuf> = std::fs::read_dir(&snapshots_dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .filter(|p| has_safetensors_shards(p))
        .collect();

    // Most shards first (incomplete downloads are ranked lower),
    // then newest modification time as a tie-breaker.
    candidates.sort_by(|a, b| {
        let ca = count_valid_shards(a);
        let cb = count_valid_shards(b);
        cb.cmp(&ca).then_with(|| {
            let ta = a.metadata().and_then(|m| m.modified()).ok();
            let tb = b.metadata().and_then(|m| m.modified()).ok();
            tb.cmp(&ta)
        })
    });

    Ok(candidates.into_iter().next())
}

/// Count the number of readable `.safetensors` files in a directory.
fn count_valid_shards(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir)
        .ok()
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("safetensors"))
                .filter(|p| std::fs::metadata(p).is_ok())
                .count()
        })
        .unwrap_or(0)
}

/// Returns true if the directory contains at least one readable `.safetensors`
/// file AND a readable `config.json`. All safetensors symlinks must resolve to
/// existing files. Incomplete snapshots (missing config.json or broken symlinks)
/// return false.
fn has_safetensors_shards(dir: &std::path::Path) -> bool {
    // config.json must be present and readable (follows symlinks).
    if std::fs::metadata(dir.join("config.json")).is_err() {
        return false;
    }

    let shards: Vec<std::path::PathBuf> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("safetensors"))
            .collect(),
        Err(_) => return false,
    };

    if shards.is_empty() {
        return false;
    }

    // Every shard must be readable — follows symlinks via std::fs::metadata.
    shards.iter().all(|p| std::fs::metadata(p).is_ok())
}

/// Returns true if all SafeTensors files needed for `[start_block, end_block)`
/// are already present in `snapshot_dir`. Pure local check — no network calls.
pub fn blocks_are_cached(
    snapshot_dir: &std::path::Path,
    start_block: usize,
    end_block: usize,
    is_first: bool,
    is_last: bool,
) -> bool {
    let index_path = snapshot_dir.join("model.safetensors.index.json");
    let Ok(text) = std::fs::read_to_string(&index_path) else {
        // No index file — can't verify which shards are needed.
        // Return false so download_for_blocks fetches the index and checks.
        return false;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    let Some(weight_map) = json["weight_map"].as_object() else {
        // No weight_map — single-file model; just check that any shard exists.
        return has_safetensors_shards(snapshot_dir);
    };

    let needed: std::collections::HashSet<String> = weight_map
        .iter()
        .filter(|(tensor_name, _)| {
            is_tensor_needed(tensor_name, start_block, end_block, is_first, is_last)
        })
        .filter_map(|(_, file_val)| file_val.as_str().map(String::from))
        .collect();

    needed.iter().all(|f| snapshot_dir.join(f).exists())
}

/// Return the list of directories to search for HuggingFace model caches.
fn cache_roots() -> Result<Vec<PathBuf>> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("cannot determine home directory"))?;
    let mut roots: Vec<PathBuf> = Vec::new();

    // Explicit HF_HOME override (highest priority).
    if let Ok(hf_home) = std::env::var("HF_HOME") {
        let p = PathBuf::from(hf_home);
        if p.exists() {
            roots.push(p);
        }
    }

    // Petals cache (downloaded for distributed inference sessions).
    let petals = PathBuf::from(&home).join(".cache/petals");
    if petals.exists() {
        roots.push(petals);
    }

    // Standard HuggingFace Hub cache — hub/ is the canonical subdirectory.
    let hf_hub = PathBuf::from(&home).join(".cache/huggingface/hub");
    if hf_hub.exists() {
        roots.push(hf_hub);
    }

    // Legacy / misconfigured fallback (no hub/ subdir).
    let hf = PathBuf::from(&home).join(".cache/huggingface");
    if hf.exists() {
        roots.push(hf.clone());
        let nested = hf.join("huggingface");
        if nested.exists() {
            roots.push(nested);
        }
    }

    Ok(roots)
}

// ── Download ──────────────────────────────────────────────────────────────────

/// Download a HuggingFace model SafeTensors snapshot to the local cache.
///
/// Uses the HuggingFace Hub HTTP API — no Python or `huggingface-cli` required.
/// Files are written to `~/.cache/huggingface/hub/models--{owner}--{name}/snapshots/{sha}/`.
///
/// Only SafeTensors weights and tokenizer/config files are downloaded.
/// PyTorch `.bin` files, README, and other non-inference files are skipped.
///
/// Pass `hf_token` (or set `HF_TOKEN` env var) for private/gated models.
pub async fn download(model_id: &str, hf_token: Option<&str>) -> Result<PathBuf> {
    recording_failure(model_id, download_all(model_id, hf_token)).await
}

async fn download_all(model_id: &str, hf_token: Option<&str>) -> Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("cannot determine home directory"))?;

    let cache_root = if let Ok(hf_home) = std::env::var("HF_HOME") {
        PathBuf::from(hf_home)
    } else {
        home.join(".cache/huggingface/hub")
    };

    let token = hf_token
        .map(String::from)
        .or_else(|| std::env::var("HF_TOKEN").ok())
        .or_else(|| std::env::var("HUGGING_FACE_HUB_TOKEN").ok());

    let client = build_hf_client(token.as_deref())?;

    // Fetch model metadata: commit sha + file list.
    let api_url = format!("https://huggingface.co/api/models/{}", model_id);
    let resp = client
        .get(&api_url)
        .send()
        .await
        .context("Failed to reach HuggingFace Hub — check your internet connection")?;

    match resp.status().as_u16() {
        200 => {}
        401 | 403 => bail!(
            "Model '{}' requires authentication. Pass --hf-token or set HF_TOKEN env var.",
            model_id
        ),
        404 => bail!(
            "Model '{}' not found on HuggingFace Hub. Check the model ID spelling.",
            model_id
        ),
        s => bail!("HuggingFace API returned HTTP {}", s),
    }

    let meta: serde_json::Value = resp
        .json()
        .await
        .context("Failed to parse HuggingFace API response")?;

    let sha = meta["sha"]
        .as_str()
        .ok_or_else(|| anyhow!("HF API response missing 'sha' field"))?
        .to_string();

    let siblings = meta["siblings"]
        .as_array()
        .ok_or_else(|| anyhow!("HF API response missing 'siblings' field"))?;

    let files: Vec<String> = siblings
        .iter()
        .filter_map(|s| s["rfilename"].as_str())
        .filter(|f| should_download(f))
        .map(String::from)
        .collect();

    if files.is_empty() {
        bail!(
            "No SafeTensors files found in '{}'. \
             This model may not be in SafeTensors format.",
            model_id
        );
    }

    // Create the snapshot directory.
    let dir_name = format!("models--{}", model_id.replace('/', "--"));
    let snapshot_dir = cache_root.join(&dir_name).join("snapshots").join(&sha);
    std::fs::create_dir_all(&snapshot_dir)
        .with_context(|| format!("Cannot create cache dir: {}", snapshot_dir.display()))?;

    println!("  Commit: {}", &sha[..sha.len().min(12)]);
    println!("  Files:  {}", files.len());
    println!("  Dest:   {}", snapshot_dir.display());
    println!();

    fetch_snapshot_files(&client, model_id, &sha, &snapshot_dir, &files, model_id).await?;

    Ok(snapshot_dir)
}

/// Download only the SafeTensors shard files that contain the transformer
/// layers needed for `[start_block, end_block)`.
///
/// Uses `model.safetensors.index.json` to build the minimal file set:
/// - Always included: `config.json`, `tokenizer.json`, and other small metadata files.
/// - When `is_first`: includes embedding weights (`model.embed_tokens.*`).
/// - When `is_last`: includes final norm and language-model head (`model.norm.*`, `lm_head.*`).
/// - Always included: the weight files for layers `start_block..end_block`.
///
/// For a 70B model split into 80 blocks, serving 8 blocks typically requires
/// ~3 of ~30 weight files instead of the full set — a 10× reduction.
///
/// Falls back to [`download`] (all files) when no index is found.
pub async fn download_for_blocks(
    model_id: &str,
    start_block: usize,
    end_block: usize,
    is_first: bool,
    is_last: bool,
    hf_token: Option<&str>,
) -> Result<PathBuf> {
    let label = format!("{model_id} blocks [{start_block}, {end_block})");
    let fetch = download_blocks(
        model_id,
        start_block,
        end_block,
        is_first,
        is_last,
        hf_token,
        &label,
    );
    recording_failure(&label, fetch).await
}

/// Lists a failed download so clients see why the model never arrived.
async fn recording_failure<T>(
    label: &str,
    fetch: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let r = fetch.await;
    if let Err(e) = &r {
        DownloadJob::start(label, 0).fail(e);
    }
    r
}

async fn download_blocks(
    model_id: &str,
    start_block: usize,
    end_block: usize,
    is_first: bool,
    is_last: bool,
    hf_token: Option<&str>,
    label: &str,
) -> Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("cannot determine home directory"))?;

    let cache_root = if let Ok(hf_home) = std::env::var("HF_HOME") {
        PathBuf::from(hf_home)
    } else {
        home.join(".cache/huggingface/hub")
    };

    let token = hf_token
        .map(String::from)
        .or_else(|| std::env::var("HF_TOKEN").ok())
        .or_else(|| std::env::var("HUGGING_FACE_HUB_TOKEN").ok());

    let client = build_hf_client(token.as_deref())?;

    // Fetch model metadata: commit sha + file list.
    let api_url = format!("https://huggingface.co/api/models/{}", model_id);
    let resp = client
        .get(&api_url)
        .send()
        .await
        .context("Failed to reach HuggingFace Hub — check your internet connection")?;

    match resp.status().as_u16() {
        200 => {}
        401 | 403 => bail!(
            "Model '{}' requires authentication. Pass --hf-token or set HF_TOKEN env var.",
            model_id
        ),
        404 => bail!(
            "Model '{}' not found on HuggingFace Hub. Check the model ID spelling.",
            model_id
        ),
        s => bail!("HuggingFace API returned HTTP {}", s),
    }

    let meta: serde_json::Value = resp
        .json()
        .await
        .context("Failed to parse HuggingFace API response")?;

    let sha = meta["sha"]
        .as_str()
        .ok_or_else(|| anyhow!("HF API response missing 'sha' field"))?
        .to_string();

    // Create snapshot directory early so we can download the index file.
    let dir_name = format!("models--{}", model_id.replace('/', "--"));
    let snapshot_dir = cache_root.join(&dir_name).join("snapshots").join(&sha);
    std::fs::create_dir_all(&snapshot_dir)
        .with_context(|| format!("Cannot create cache dir: {}", snapshot_dir.display()))?;

    // Try to get the selective file list from model.safetensors.index.json.
    let index_url = format!(
        "https://huggingface.co/{}/resolve/{}/model.safetensors.index.json",
        model_id, sha
    );
    let index_dest = snapshot_dir.join("model.safetensors.index.json");

    // Download the index if not already cached.
    if !index_dest.exists() {
        let idx_resp = client.get(&index_url).send().await;
        if let Ok(r) = idx_resp {
            if r.status().is_success() {
                let bytes = r.bytes().await.unwrap_or_default();
                let _ = std::fs::write(&index_dest, &bytes);
            }
        }
    }

    // Determine which weight files to download.
    let weight_files: std::collections::HashSet<String> = if let Ok(index_text) =
        std::fs::read_to_string(&index_dest)
    {
        if let Ok(index_json) = serde_json::from_str::<serde_json::Value>(&index_text) {
            if let Some(weight_map) = index_json["weight_map"].as_object() {
                let mut files = std::collections::HashSet::new();
                for (tensor_name, file_val) in weight_map {
                    let Some(fname) = file_val.as_str() else {
                        continue;
                    };
                    let needed =
                        is_tensor_needed(tensor_name, start_block, end_block, is_first, is_last);
                    if needed {
                        files.insert(fname.to_string());
                    }
                }
                files
            } else {
                // No weight_map — single-file model, download as normal.
                std::collections::HashSet::new()
            }
        } else {
            std::collections::HashSet::new()
        }
    } else {
        // No index file — fall back to full download.
        std::collections::HashSet::new()
    };

    // Build final file list: metadata + selected weight files.
    let siblings = meta["siblings"]
        .as_array()
        .ok_or_else(|| anyhow!("HF API response missing 'siblings' field"))?;

    let files: Vec<String> = siblings
        .iter()
        .filter_map(|s| s["rfilename"].as_str())
        .filter(|f| {
            let lower = f.to_ascii_lowercase();
            // Always include small metadata files.
            let is_metadata = matches!(
                lower.as_str(),
                "config.json"
                    | "generation_config.json"
                    | "tokenizer.json"
                    | "tokenizer_config.json"
                    | "special_tokens_map.json"
                    | "tokenizer.model"
                    | "model.safetensors.index.json"
            );
            if is_metadata {
                return true;
            }
            // If we have a weight_map, only include selected files.
            if !weight_files.is_empty() {
                return weight_files.contains(*f);
            }
            // Fallback: download all SafeTensors files.
            lower.ends_with(".safetensors")
        })
        .map(String::from)
        .collect();

    if files.is_empty() {
        bail!(
            "No files selected for model '{}' blocks [{}, {}). \
             This model may not be in SafeTensors format.",
            model_id,
            start_block,
            end_block
        );
    }

    println!("  Commit: {}", &sha[..sha.len().min(12)]);
    println!(
        "  Files:  {} (selective for blocks [{}, {}))",
        files.len(),
        start_block,
        end_block
    );
    println!("  Dest:   {}", snapshot_dir.display());
    println!();

    fetch_snapshot_files(&client, model_id, &sha, &snapshot_dir, &files, label).await?;

    Ok(snapshot_dir)
}

/// Returns true when `tensor_name` is needed for the given block range / role.
///
/// Tensor naming conventions (Llama / Mistral style):
/// - `model.layers.{n}.*`   — transformer block `n`
/// - `model.embed_tokens.*` — embedding table (first node only)
/// - `model.norm.*`          — final RMS norm (last node only)
/// - `lm_head.*`             — language-model projection (last node only)
fn is_tensor_needed(
    tensor_name: &str,
    start_block: usize,
    end_block: usize,
    is_first: bool,
    is_last: bool,
) -> bool {
    if let Some(rest) = tensor_name.strip_prefix("model.layers.") {
        // Extract the layer index: everything up to the next '.'.
        if let Some(dot) = rest.find('.') {
            if let Ok(n) = rest[..dot].parse::<usize>() {
                return n >= start_block && n < end_block;
            }
        }
        return false;
    }
    if tensor_name.starts_with("model.embed_tokens.") {
        return is_first;
    }
    if tensor_name.starts_with("model.norm.") || tensor_name.starts_with("lm_head.") {
        return is_last;
    }
    // Other tensors (e.g. rotary embeddings, rope_freqs) — include when is_first or is_last.
    is_first || is_last
}

/// Returns true for files needed by SafeTensors distributed inference.
fn should_download(fname: &str) -> bool {
    let lower = fname.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "config.json"
            | "generation_config.json"
            | "tokenizer.json"
            | "tokenizer_config.json"
            | "special_tokens_map.json"
            | "tokenizer.model"
            | "model.safetensors.index.json"
    ) || lower.ends_with(".safetensors")
}

fn build_hf_client(token: Option<&str>) -> Result<reqwest::Client> {
    use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION};
    let mut headers = HeaderMap::new();
    if let Some(t) = token {
        let val =
            HeaderValue::from_str(&format!("Bearer {}", t)).context("Invalid HF token value")?;
        headers.insert(AUTHORIZATION, val);
    }
    Ok(reqwest::Client::builder()
        .user_agent("kwaainet/0.2 (huggingface_hub compatible)")
        .default_headers(headers)
        .build()?)
}

/// Fetches the snapshot files not already on disk, reporting through a
/// [`DownloadJob`] that exists only while something is downloading.
/// Failures are recorded by [`recording_failure`].
async fn fetch_snapshot_files(
    client: &reqwest::Client,
    model_id: &str,
    sha: &str,
    snapshot_dir: &Path,
    files: &[String],
    label: &str,
) -> Result<()> {
    let n = files.len();
    let mut job: Option<DownloadJob> = None;
    for (i, fname) in files.iter().enumerate() {
        let dest = snapshot_dir.join(fname);

        if dest.exists() {
            let size = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
            println!(
                "  [{:2}/{n}] {fname}  — already cached ({})",
                i + 1,
                fmt_bytes(size)
            );
            continue;
        }

        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let url = format!("https://huggingface.co/{model_id}/resolve/{sha}/{fname}");
        let job = job.get_or_insert_with(|| DownloadJob::start(label, n));
        job.file(i + 1, fname);
        download_file(client, &url, &dest, i + 1, n, fname, job)
            .await
            .with_context(|| format!("Failed to download '{fname}'"))?;
    }
    Ok(())
}

async fn download_file(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    idx: usize,
    total: usize,
    fname: &str,
    job: &mut DownloadJob,
) -> Result<()> {
    use std::io::Write as _;

    let size = stream_to_file(
        client,
        url,
        dest,
        None,
        &mut |downloaded, content_length| {
            job.progress(downloaded, content_length);
            if let Some(total_bytes) = content_length {
                if let Some(pct) = (downloaded * 100).checked_div(total_bytes) {
                    print!(
                        "\r  [{idx:2}/{total}] {fname}  {pct}%  ({}/{})",
                        fmt_bytes(downloaded),
                        fmt_bytes(total_bytes)
                    );
                    let _ = std::io::stdout().flush();
                }
            }
        },
    )
    .await
    .with_context(|| format!("downloading {fname}"))?;
    // \r moves to column 0; \x1b[K clears to end-of-line (works on all modern
    // terminals incl. Windows Terminal / PowerShell; harmless on others).
    print!(
        "\r\x1b[K  [{idx:2}/{total}] {fname}  ✓  {}\n",
        fmt_bytes(size)
    );
    let _ = std::io::stdout().flush();
    Ok(())
}

/// Fetches `file` from commit `revision` of public repo `repo` to `dest`,
/// reporting `(bytes so far, content length)` as it goes. The download must
/// hash to `sha256` (hex) or it is deleted and never reaches `dest`.
pub async fn fetch_file(
    repo: &str,
    revision: &str,
    file: &str,
    sha256: &str,
    dest: &Path,
    on_progress: &mut (dyn FnMut(u64, Option<u64>) + Send),
) -> Result<u64> {
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let token = std::env::var("HF_TOKEN").ok();
    let client = build_hf_client(token.as_deref())?;
    let url = format!("https://huggingface.co/{repo}/resolve/{revision}/{file}");
    stream_to_file(&client, &url, dest, Some(sha256), on_progress)
        .await
        .with_context(|| format!("downloading {repo}/{file}@{revision}"))
}

/// Streams `url` into `<dest>.download`, then renames it into place, so a
/// partial file never sits at `dest`. With `sha256` (hex), a download that
/// hashes differently is deleted instead. Returns the size written.
async fn stream_to_file(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    sha256: Option<&str>,
    on_progress: &mut (dyn FnMut(u64, Option<u64>) + Send),
) -> Result<u64> {
    use sha2::Digest as _;
    let tmp = dest.with_file_name(format!(
        "{}.download",
        dest.file_name().unwrap_or_default().to_string_lossy()
    ));
    if tmp.exists() {
        let _ = std::fs::remove_file(&tmp);
    }

    let resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        bail!("HTTP {}", resp.status());
    }

    let content_length = resp.content_length();
    let mut downloaded: u64 = 0;
    let mut stream = resp.bytes_stream();
    let mut file = tokio::fs::File::create(&tmp).await?;
    let mut hasher = sha2::Sha256::new();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        file.write_all(chunk.as_ref()).await?;
        hasher.update(chunk.as_ref());
        downloaded += chunk.len() as u64;
        on_progress(downloaded, content_length);
    }
    file.flush().await?;
    drop(file);

    if let Some(want) = sha256 {
        let got = hex::encode(hasher.finalize());
        if !got.eq_ignore_ascii_case(want) {
            let _ = std::fs::remove_file(&tmp);
            bail!("SHA-256 mismatch: expected {want}, got {got}; the download was discarded");
        }
    }

    let size = std::fs::metadata(&tmp)
        .map(|m| m.len())
        .unwrap_or(downloaded);
    std::fs::rename(&tmp, dest)
        .with_context(|| format!("Failed to rename {} -> {}", tmp.display(), dest.display()))?;
    Ok(size)
}

fn fmt_bytes(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.1} GB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.0} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1_024 {
        format!("{:.0} KB", bytes as f64 / 1_024.0)
    } else {
        format!("{} B", bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::is_tensor_needed;

    // Serving blocks [8, 16), middle of the model — no embed, no norm/head.
    #[test]
    fn middle_node_selects_only_its_layers() {
        assert!(is_tensor_needed(
            "model.layers.8.self_attn.q_proj.weight",
            8,
            16,
            false,
            false
        ));
        assert!(is_tensor_needed(
            "model.layers.15.mlp.gate_proj.weight",
            8,
            16,
            false,
            false
        ));
        assert!(!is_tensor_needed(
            "model.layers.7.self_attn.q_proj.weight",
            8,
            16,
            false,
            false
        ));
        assert!(!is_tensor_needed(
            "model.layers.16.self_attn.q_proj.weight",
            8,
            16,
            false,
            false
        ));
        assert!(!is_tensor_needed(
            "model.embed_tokens.weight",
            8,
            16,
            false,
            false
        ));
        assert!(!is_tensor_needed("model.norm.weight", 8, 16, false, false));
        assert!(!is_tensor_needed("lm_head.weight", 8, 16, false, false));
    }

    // First node — needs embed_tokens.
    #[test]
    fn first_node_includes_embed_tokens() {
        assert!(is_tensor_needed(
            "model.embed_tokens.weight",
            0,
            8,
            true,
            false
        ));
        assert!(!is_tensor_needed("model.norm.weight", 0, 8, true, false));
        assert!(!is_tensor_needed("lm_head.weight", 0, 8, true, false));
    }

    // Last node — needs norm and lm_head.
    #[test]
    fn last_node_includes_norm_and_head() {
        assert!(is_tensor_needed("model.norm.weight", 24, 32, false, true));
        assert!(is_tensor_needed("lm_head.weight", 24, 32, false, true));
        assert!(!is_tensor_needed(
            "model.embed_tokens.weight",
            24,
            32,
            false,
            true
        ));
    }

    // Single-node (first + last) — needs everything.
    #[test]
    fn single_node_includes_all_special_tensors() {
        assert!(is_tensor_needed(
            "model.embed_tokens.weight",
            0,
            32,
            true,
            true
        ));
        assert!(is_tensor_needed("model.norm.weight", 0, 32, true, true));
        assert!(is_tensor_needed("lm_head.weight", 0, 32, true, true));
        assert!(is_tensor_needed(
            "model.layers.0.self_attn.q_proj.weight",
            0,
            32,
            true,
            true
        ));
        assert!(is_tensor_needed(
            "model.layers.31.mlp.up_proj.weight",
            0,
            32,
            true,
            true
        ));
    }

    // Layer index parsing edge cases.
    #[test]
    fn layer_index_parsing() {
        // Double-digit layer numbers
        assert!(is_tensor_needed(
            "model.layers.10.self_attn.k_proj.weight",
            10,
            20,
            false,
            false
        ));
        assert!(!is_tensor_needed(
            "model.layers.10.self_attn.k_proj.weight",
            11,
            20,
            false,
            false
        ));
        // Malformed — not selected
        assert!(!is_tensor_needed(
            "model.layers.weight",
            0,
            32,
            false,
            false
        ));
        assert!(!is_tensor_needed("model.layers.", 0, 32, false, false));
    }

    /// Serves `body` once over plain HTTP on loopback; returns its URL.
    async fn serve_once(body: &'static [u8]) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 1024];
            let _ = sock.read(&mut req).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(body).await.unwrap();
        });
        format!("http://127.0.0.1:{port}/f")
    }

    #[tokio::test]
    async fn download_lands_only_when_its_hash_matches() {
        const BODY: &[u8] = b"model bytes";
        let good = {
            use sha2::Digest as _;
            hex::encode(sha2::Sha256::digest(BODY))
        };
        let dir = tempfile::tempdir().unwrap();
        let client = reqwest::Client::new();
        let mut quiet = |_, _| {};

        let dest = dir.path().join("bad.bin");
        let wrong = "0".repeat(64);
        let url = serve_once(BODY).await;
        let err = super::stream_to_file(&client, &url, &dest, Some(&wrong), &mut quiet)
            .await
            .expect_err("a mismatched download must fail");
        assert!(format!("{err:#}").contains("SHA-256 mismatch"), "{err:#}");
        assert!(!dest.exists(), "mismatched file reached dest");
        assert!(
            !dir.path().join("bad.bin.download").exists(),
            "mismatched partial left behind"
        );

        let dest = dir.path().join("good.bin");
        let url = serve_once(BODY).await;
        let n = super::stream_to_file(&client, &url, &dest, Some(&good), &mut quiet)
            .await
            .expect("a matching download lands");
        assert_eq!(n, BODY.len() as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), BODY);
    }
}
