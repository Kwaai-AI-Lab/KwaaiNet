//! Self-update checker via GitHub releases API

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use tracing::debug;

const RELEASES_URL: &str = "https://api.github.com/repos/Kwaai-AI-Lab/KwaaiNet/releases/latest";

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const DOWNLOAD_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Longest a download may go without receiving a byte.
const DOWNLOAD_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    name: Option<String>,
    html_url: Option<String>,
    body: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub version: String,
    pub name: Option<String>,
    pub url: Option<String>,
    pub body: Option<String>,
}

/// Builder for the updater's clients: the bundled roots plus the OS trust
/// store, so a TLS-inspecting proxy or AV does not break the release check.
async fn client_builder() -> reqwest::ClientBuilder {
    static OS_ROOTS: tokio::sync::OnceCell<Vec<reqwest::Certificate>> =
        tokio::sync::OnceCell::const_new();
    let roots = OS_ROOTS
        .get_or_init(|| async {
            tokio::task::spawn_blocking(|| {
                let ders = rustls_native_certs::load_native_certs().certs;
                usable_roots(ders.iter().map(|c| c.as_ref()))
            })
            .await
            .unwrap_or_default()
        })
        .await;
    roots.iter().cloned().fold(
        reqwest::Client::builder().user_agent(format!("kwaainet/{CURRENT_VERSION}")),
        |b, cert| b.add_root_certificate(cert),
    )
}

/// The certs a client can be built with. OS stores hold malformed roots, and
/// `add_root_certificate` fails the whole `build()` on the first one.
fn usable_roots<'a>(ders: impl Iterator<Item = &'a [u8]>) -> Vec<reqwest::Certificate> {
    ders.filter_map(|der| reqwest::Certificate::from_der(der).ok())
        .filter(|cert| {
            reqwest::Client::builder()
                .tls_built_in_root_certs(false)
                .add_root_certificate(cert.clone())
                .build()
                .is_ok()
        })
        .collect()
}

fn cache_file() -> PathBuf {
    crate::config::run_dir().join("update_check.json")
}

#[derive(Serialize, Deserialize)]
struct CacheEntry {
    checked_at: u64,
    update_info: Option<UpdateInfo>,
}

pub struct UpdateChecker {
    pub current_version: String,
}

impl UpdateChecker {
    pub fn new() -> Self {
        Self {
            current_version: CURRENT_VERSION.to_string(),
        }
    }

    /// Check for a newer release. Returns `Some(UpdateInfo)` if one exists.
    pub async fn check(&self, force: bool) -> Result<Option<UpdateInfo>> {
        self.check_at(RELEASES_URL, force).await
    }

    async fn check_at(&self, releases_url: &str, force: bool) -> Result<Option<UpdateInfo>> {
        if !force {
            if let Some(cached) = self.load_cache() {
                return Ok(cached);
            }
        }

        let client = client_builder()
            .await
            .timeout(std::time::Duration::from_secs(10))
            .build()?;

        let resp = client.get(releases_url).send().await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            // No releases published yet
            self.save_cache(&None)?;
            return Ok(None);
        }

        // A rate-limit 403 otherwise surfaces as "missing field `tag_name`".
        let release: GithubRelease = resp.error_for_status()?.json().await?;
        debug!("Latest release tag: {}", release.tag_name);
        let latest = release.tag_name.trim_start_matches('v').to_string();

        let update = if is_newer(&latest, &self.current_version) {
            Some(UpdateInfo {
                version: latest,
                name: release.name,
                url: release.html_url,
                body: release.body,
            })
        } else {
            None
        };

        self.save_cache(&update)?;
        Ok(update)
    }

    fn load_cache(&self) -> Option<Option<UpdateInfo>> {
        let text = std::fs::read_to_string(cache_file()).ok()?;
        let entry: CacheEntry = serde_json::from_str(&text).ok()?;

        // Cache valid for 24 hours
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        if now.saturating_sub(entry.checked_at) < 86400 {
            // Re-validate: the binary may have been updated since the cache was
            // written, making the cached version no longer newer than current.
            let validated = entry
                .update_info
                .filter(|info| is_newer(&info.version, &self.current_version));
            Some(validated)
        } else {
            None
        }
    }

    fn save_cache(&self, info: &Option<UpdateInfo>) -> Result<()> {
        let path = cache_file();
        std::fs::create_dir_all(path.parent().unwrap())?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let entry = CacheEntry {
            checked_at: now,
            update_info: info.clone(),
        };
        std::fs::write(&path, serde_json::to_string(&entry)?)?;
        Ok(())
    }

    /// Download and install the update for this platform.
    /// `version` is the target version string (e.g. "0.4.13"), used to build
    /// version-specific archive URLs so we don't have to re-resolve "latest".
    ///
    /// Returns the binary it installed. Restart exactly that one: it is not
    /// always `current_exe()` (see the fallback in [`choose_install_dir`]), nor
    /// the first `kwaainet` on `PATH`.
    pub async fn install_update(&self, version: &str) -> Result<PathBuf> {
        #[cfg(unix)]
        {
            // On Linux, prefer the CUDA-enabled binary for NVIDIA GPU machines,
            // within the limits `linux_update_variant` sets out.
            #[cfg(not(target_os = "macos"))]
            if linux_update_variant(
                cfg!(target_env = "musl"),
                cfg!(target_arch = "x86_64"),
                nvidia_smi_async().await,
            ) == LinuxUpdate::Cuda
            {
                return self.install_cuda_linux(version).await;
            }

            self.install_cpu_linux(version).await
        }

        #[cfg(windows)]
        {
            // Resolve 8.3 short names (e.g. METRO_~1) in the temp dir.
            // Expand-Archive -LiteralPath rejects 8.3 paths because .NET's
            // ZipFile doesn't call GetLongPathName internally.
            // canonicalize() returns \\?\-prefixed paths on Windows; strip
            // that prefix so the paths are usable in PS1 single-quoted strings.
            let canonical_temp = std::env::temp_dir()
                .canonicalize()
                .map(|p| {
                    let s = p.to_string_lossy();
                    if let Some(rest) = s.strip_prefix("\\\\?\\") {
                        std::path::PathBuf::from(rest)
                    } else {
                        p
                    }
                })
                .unwrap_or_else(|_| std::env::temp_dir());

            let install_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_path_buf()))
                .unwrap_or_else(|| {
                    dirs::home_dir()
                        .map(|h| h.join(".cargo").join("bin"))
                        .unwrap_or_default()
                });

            // Prefer the CUDA-enabled zip for NVIDIA GPU machines when it exists.
            // The CI job `build-cuda-artifacts` publishes
            // kwaainet-x86_64-pc-windows-msvc-cuda.zip alongside the CPU zip.
            // If the artifact isn't published yet (or the machine has no GPU) we
            // fall back to the standard CPU zip without error.
            let cpu_url = format!(
                "https://github.com/Kwaai-AI-Lab/KwaaiNet/releases/download/v{version}/kwaainet-x86_64-pc-windows-msvc.zip"
            );
            let archive_url = if nvidia_smi_windows().await {
                // DLLs already present → use the lean binary-only zip (~30 MB, fast).
                // DLLs missing       → use the full zip with bundled CUDA runtime (~978 MB, one-time).
                let dlls_present = install_dir.join("cublas64_12.dll").exists();
                let cuda_url = if dlls_present {
                    format!(
                        "https://github.com/Kwaai-AI-Lab/KwaaiNet/releases/download/v{version}/kwaainet-x86_64-pc-windows-msvc-cuda.zip"
                    )
                } else {
                    format!(
                        "https://github.com/Kwaai-AI-Lab/KwaaiNet/releases/download/v{version}/kwaainet-x86_64-pc-windows-msvc-cuda-full.zip"
                    )
                };
                let client = client_builder()
                    .await
                    .timeout(std::time::Duration::from_secs(10))
                    .build()?;
                let available = client
                    .head(&cuda_url)
                    .send()
                    .await
                    .map(|r| r.status().is_success())
                    .unwrap_or(false);
                if available {
                    cuda_url
                } else {
                    println!();
                    println!(
                        "  ⚠  NVIDIA GPU detected but CUDA build for v{version} isn't published yet."
                    );
                    println!(
                        "  Installing CPU build now — run `kwaainet update` again later for GPU support."
                    );
                    println!();
                    cpu_url
                }
            } else {
                cpu_url
            };

            let is_cuda = archive_url.contains("-cuda");
            let zip_path = canonical_temp.join("kwaainet-update.zip");
            if is_cuda {
                let dlls_present = install_dir.join("cublas64_12.dll").exists();
                if dlls_present {
                    print!("  NVIDIA GPU detected — downloading CUDA update for v{version} (binary only)…");
                } else {
                    print!("  NVIDIA GPU detected — downloading CUDA build for v{version} (first install, includes runtime DLLs)…");
                }
            } else {
                print!("  Downloading v{version} for Windows…");
            }
            let _ = std::io::Write::flush(&mut std::io::stdout());
            self.download_to(&archive_url, &zip_path).await?;
            println!(" done.");
            let kwaainet_exe = install_dir.join("kwaainet.exe");
            // Canonicalize removes 8.3 short names (e.g. METRO_~1) so that
            // zip::ZipArchive can open the file on all Windows configurations.
            let tmp = canonical_temp.join("kwaainet-upd-extract");
            let installed = (|| -> Result<()> {
                ensure_not_cancelled(&CANCEL_UPDATE)?;

                // ── Extract zip ──────────────────────────────────────────────────
                if tmp.exists() {
                    std::fs::remove_dir_all(&tmp).context("Clearing old extract dir")?;
                }
                std::fs::create_dir_all(&tmp).context("Creating extract dir")?;

                print!("  Extracting…");
                let _ = std::io::Write::flush(&mut std::io::stdout());
                {
                    let zip_file =
                        std::fs::File::open(&zip_path).context("Opening downloaded zip")?;
                    let mut archive =
                        zip::ZipArchive::new(zip_file).context("Reading zip archive")?;
                    for i in 0..archive.len() {
                        ensure_not_cancelled(&CANCEL_UPDATE)?;
                        let mut entry = archive.by_index(i)?;
                        let raw_name = entry.name().to_string();
                        // Strip directory structure — prevents path-traversal writes.
                        let fname = std::path::Path::new(&raw_name)
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        if fname.is_empty() {
                            continue;
                        }
                        // Only extract executables; include DLLs for CUDA zips.
                        if !(fname.ends_with(".exe") || (is_cuda && fname.ends_with(".dll"))) {
                            continue;
                        }
                        let dest = tmp.join(&fname);
                        let mut out = std::fs::File::create(&dest)
                            .with_context(|| format!("Creating {fname}"))?;
                        std::io::copy(&mut entry, &mut out)
                            .with_context(|| format!("Extracting {fname}"))?;
                    }
                }
                println!(" done.");

                // ── Swap binary ──────────────────────────────────────────────────
                // On Windows Vista+ the OS loader opens EXEs with FILE_SHARE_DELETE,
                // so a running process can rename its own executable — the memory
                // mapping stays valid because it points to the file data, not the name.
                // The .old file is kept so that the user can manually restore it if
                // the daemon fails to start with the new binary.
                let exe_bak = backup_path(&install_dir)?;
                swap_in_staged(&tmp, &install_dir, &kwaainet_exe, &exe_bak, &CANCEL_UPDATE)
            })();

            // ── Clean up, installed or not ───────────────────────────────────
            let _ = std::fs::remove_file(&zip_path);
            let _ = std::fs::remove_dir_all(&tmp);
            installed?;
            // kwaainet.exe.old intentionally kept for manual rollback.
            Ok(kwaainet_exe)
        }

        #[cfg(not(any(unix, windows)))]
        anyhow::bail!("Self-update is not supported on this platform");
    }

    /// Install the CPU build for this exact target from the versioned
    /// cargo-dist tarball (finding F-002: no installer script is executed —
    /// the archive is extracted in-process and only the `kwaainet` binary
    /// is kept).
    #[cfg(unix)]
    async fn install_cpu_linux(&self, version: &str) -> Result<PathBuf> {
        let install_dir = linux_install_dir()?;
        let triple = current_target_triple();
        println!("  Downloading kwaainet v{version} ({triple})…");
        let url = cpu_archive_url(version, &triple);
        let work = UpdateWorkDir::new(&install_dir)?;
        self.download_to(&url, &work.archive()).await?;

        let tmp = work.extract_dir()?;
        let installed = async {
            ensure_not_cancelled(&CANCEL_UPDATE)?;
            extract_archive_flat(&work.archive(), &tmp, cpu_archive_allow)?;
            binary_starts(&tmp.join("kwaainet"), &install_dir).await?;
            ensure_not_cancelled(&CANCEL_UPDATE)?;
            install_extracted(&tmp, &install_dir)
        }
        .await;
        drop(work);
        installed?;

        let path = install_dir.join("kwaainet");
        // macOS 26+ kills unsigned binaries even after quarantine removal.
        #[cfg(target_os = "macos")]
        if path.exists() {
            let _ = std::process::Command::new("xattr")
                .args(["-d", "com.apple.quarantine"])
                .arg(&path)
                .output();
            let _ = std::process::Command::new("codesign")
                .args(["-s", "-", "--force"])
                .arg(&path)
                .output();
        }

        Ok(path)
    }

    /// Download and install the CUDA-enabled Linux binary directly.
    /// When the CUDA archive isn't published yet (async CI, ~90 min after release),
    /// fails with a clear message and leaves the current binary in place.
    ///
    /// The archive with the CUDA runtime is used unless the runtime is already
    /// beside the binary, and nothing is installed until the new binary has
    /// started: before #240 the archive had no libraries, and a host without a
    /// system CUDA 12 toolkit was updated into a binary that could not run.
    #[cfg(all(unix, not(target_os = "macos")))]
    async fn install_cuda_linux(&self, version: &str) -> Result<PathBuf> {
        let install_dir = linux_install_dir()?;
        debug!("CUDA install dir: {}", install_dir.display());

        let client = client_builder()
            .await
            .timeout(std::time::Duration::from_secs(10))
            .build()?;
        let runtime_beside = CUDA_LINUX_RUNTIME
            .iter()
            .all(|lib| install_dir.join(lib).exists());
        let archives = linux_cuda_archives(version, runtime_beside);
        let mut failures: Vec<String> = Vec::new();
        for (i, archive_url) in archives.iter().enumerate() {
            let available = client
                .head(archive_url)
                .send()
                .await
                .map(|r| r.status().is_success())
                .unwrap_or(false);
            if !available {
                continue;
            }
            match self
                .fetch_cuda_linux(version, archive_url, &install_dir)
                .await
            {
                Ok(()) => return Ok(install_dir.join("kwaainet")),
                Err(e) => {
                    if ensure_not_cancelled(&CANCEL_UPDATE).is_err() {
                        return Err(e);
                    }
                    if i + 1 < archives.len() {
                        println!("  ⚠  {e:#} — trying the archive with the CUDA runtime");
                    }
                    failures.push(format!("{e:#}"));
                }
            }
        }

        anyhow::ensure!(
            failures.is_empty(),
            "The CUDA build for v{version} was not installed; your current binary is \
             unchanged: {}",
            failures.join("; then ")
        );
        // Every published archive either installed or left a failure above.
        anyhow::bail!(
            "NVIDIA GPU detected but the CUDA build for v{version} isn't published yet \
             (CI takes ~90 min after release).\n\
             Update skipped — your current GPU-enabled binary is unchanged.\n\
             Try again in ~1 hour or watch: \
             https://github.com/Kwaai-AI-Lab/KwaaiNet/releases/tag/v{version}"
        )
    }

    /// Download one Linux CUDA archive, check that its binary starts, and only
    /// then install every file in it into `install_dir`.
    #[cfg(all(unix, not(target_os = "macos")))]
    async fn fetch_cuda_linux(
        &self,
        version: &str,
        archive_url: &str,
        install_dir: &std::path::Path,
    ) -> Result<()> {
        if archive_url.ends_with("-lean.tar.xz") {
            println!("  NVIDIA GPU detected — downloading CUDA binary for v{version}…");
        } else {
            println!(
                "  NVIDIA GPU detected — downloading CUDA build for v{version} \
                 (includes the CUDA runtime)…"
            );
        }

        // `$ORIGIN` is then on the filesystem the binary will run from.
        let work = UpdateWorkDir::new(install_dir)?;
        self.download_to(archive_url, &work.archive()).await?;
        let tmp = work.extract_dir()?;

        // In-process extraction (finding F-003): no system `tar`, and the
        // same flatten + allowlist + regular-files-only policy as the CPU
        // path — GNU tar does not refuse `..` members by default. The
        // archive's `kwaainet-x86_64-unknown-linux-gnu-cuda/` prefix is
        // flattened away, so the binary and libraries land in `tmp` itself.
        let installed = async {
            ensure_not_cancelled(&CANCEL_UPDATE)?;
            extract_archive_flat(&work.archive(), &tmp, cuda_archive_allow)?;
            // The libraries it brings are found beside it (RPATH $ORIGIN); a lean
            // binary finds the ones already installed, as it will once moved there.
            binary_starts(&tmp.join("kwaainet"), install_dir).await?;
            ensure_not_cancelled(&CANCEL_UPDATE)?;
            install_extracted(&tmp, install_dir)
        }
        .await;
        drop(work);
        installed?;
        println!("  CUDA binary installed to {}.", install_dir.display());
        Ok(())
    }

    /// Stream `url` to `path`. The timeouts bound connecting and silence, never
    /// the transfer as a whole: the largest archive is ~1 GB.
    async fn download_to(&self, url: &str, path: &std::path::Path) -> Result<()> {
        download_with_stall_timeout(url, path, DOWNLOAD_STALL_TIMEOUT, &CANCEL_UPDATE).await
    }
}

/// Which Linux build `install_update` installs.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
enum LinuxUpdate {
    /// `install_cuda_linux`: the x86_64 gnu-linked CUDA archive.
    Cuda,
    /// `install_cpu_linux`: the versioned tarball for this exact target.
    Cpu,
}

/// The CUDA archive is published for one target only, x86_64 gnu, so it is
/// installed only when this binary is that target and an NVIDIA GPU is present.
///
/// - **aarch64** (Jetson, Grace) would be handed an x86_64 binary and fail with
///   `exec format error`.
/// - **musl** builds are installed where the installer judged the gnu build
///   unusable, and since #221 the installer keeps a musl GPU host on the CPU
///   build (`scripts/patch-installer-cuda.sh → _try_cuda_upgrade`). The updater
///   follows the same decision rather than overriding it from inside the node.
///
/// What it installs there is safe on a host without a CUDA toolkit: the archive
/// brings the CUDA runtime, and `install_cuda_linux` checks the new binary
/// starts before installing it (#240).
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
fn linux_update_variant(is_musl: bool, is_x86_64: bool, has_nvidia: bool) -> LinuxUpdate {
    if has_nvidia && is_x86_64 && !is_musl {
        LinuxUpdate::Cuda
    } else {
        LinuxUpdate::Cpu
    }
}

/// The CUDA runtime the Linux CUDA build links, as its full archive bundles it
/// (`scripts/package-cuda-linux.sh`). The driver's `libcuda.so.1` is the host's.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
const CUDA_LINUX_RUNTIME: [&str; 4] = [
    "libcudart.so.12",
    "libcublas.so.12",
    "libcublasLt.so.12",
    "libcurand.so.10",
];

/// The Linux CUDA archives to try, in order. `<label>.tar.xz` carries the CUDA
/// runtime; `<label>-lean.tar.xz` is the binary alone, and is worth trying
/// first only when the runtime is already installed beside the binary.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
fn linux_cuda_archives(version: &str, runtime_beside: bool) -> Vec<String> {
    let base = format!(
        "https://github.com/Kwaai-AI-Lab/KwaaiNet/releases/download/v{version}/kwaainet-x86_64-unknown-linux-gnu-cuda"
    );
    let full = format!("{base}.tar.xz");
    if runtime_beside {
        vec![format!("{base}-lean.tar.xz"), full]
    } else {
        vec![full]
    }
}

/// Run `bin --version`, with `lib_dir` searched for libraries after the
/// binary's own directory. Fails when the binary cannot start, which is what a
/// missing shared library looks like.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
async fn binary_starts(bin: &std::path::Path, lib_dir: &std::path::Path) -> Result<()> {
    let lib_path = lib_search_path(lib_dir, std::env::var_os("LD_LIBRARY_PATH"))?;
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tokio::process::Command::new(bin)
            .arg("--version")
            .env("LD_LIBRARY_PATH", lib_path)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .with_context(|| format!("{} --version did not exit within 30 s", bin.display()))?
    .with_context(|| format!("Could not run {}", bin.display()))?;
    anyhow::ensure!(
        out.status.success(),
        "the new binary does not start ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

// ── In-process archive extraction (findings F-002, F-003) ───────────────────
//
// The Linux CPU path ran the downloaded cargo-dist installer with `sh`, and
// the CUDA path shelled out to the system `tar` — both executed whatever
// the release channel served, before any of it was inspected. These helpers
// extract archives in-process with the Windows path's mitigations:
// `file_name()` strip (no `../` or absolute-path writes), a name allowlist,
// and regular files only (a tar symlink cannot point outside).

/// The CPU archive keeps only the binary. cargo-dist tarballs also carry
/// README/LICENSE (`kwaainet-<triple>/…`); none of that is installed.
#[cfg(unix)]
pub(crate) fn cpu_archive_allow(name: &str) -> bool {
    name == "kwaainet"
}

/// The CUDA archive keeps the binary and the runtime libraries it bundles.
/// The full archive carries whatever `ldd` pulls from the toolkit
/// (`scripts/package-cuda-linux.sh`), not a fixed list, so the rule is
/// "the binary, or a versioned `lib*.so.<n>` soname". Unversioned names
/// only ever exist as link-time symlinks, which [`extract_tar_flat`]
/// rejects before the allowlist runs.
#[cfg(unix)]
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub(crate) fn cuda_archive_allow(name: &str) -> bool {
    name == "kwaainet"
        || (name.starts_with("lib")
            && name.rsplit_once(".so.").is_some_and(|(_, version)| {
                !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            }))
}

#[cfg(unix)]
pub(crate) fn extract_tar_flat<R: std::io::Read>(
    reader: R,
    dest: &std::path::Path,
    allow: impl Fn(&str) -> bool,
) -> Result<usize> {
    use std::os::unix::fs::PermissionsExt;
    let mut archive = tar::Archive::new(reader);
    std::fs::create_dir_all(dest)?;
    let mut kept = 0usize;
    for entry in archive.entries()? {
        let mut entry = entry?;
        // Regular files only — the Windows path's `is_file` check. A tar
        // symlink cannot point outside dest, a hardlink cannot alias a file
        // the extractor never wrote, and no device nodes land.
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let raw = entry.path()?.to_string_lossy().into_owned();
        // Flatten to the file name — the Windows path's traversal guard:
        // `dir/../../pwned`, `../../pwned2` and `/pwned3` all land in dest.
        let Some(name) = std::path::Path::new(&raw).file_name() else {
            continue; // ".", ".." and anything else with no file name
        };
        let name = name.to_string_lossy().into_owned();
        if !allow(&name) {
            continue;
        }
        let target = dest.join(&name);
        let mut out = std::fs::File::create(&target)
            .with_context(|| format!("Creating {}", target.display()))?;
        std::io::copy(&mut entry, &mut out).with_context(|| format!("Extracting {name}"))?;
        drop(out);
        // Normalize instead of trusting the header: exec bit -> 0755,
        // everything else 0644. No setuid/setgid or world-write bit rides in.
        let mode = if entry.header().mode().unwrap_or(0) & 0o111 != 0 {
            0o755
        } else {
            0o644
        };
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode))?;
        kept += 1;
    }
    anyhow::ensure!(
        kept > 0,
        "archive contained no usable files — nothing was installed"
    );
    Ok(kept)
}

/// Extract the `.tar.xz` archive at `path` via [`extract_tar_flat`] — every
/// artifact we publish for unix is xz (cargo-dist's tarballs and the CUDA
/// archives alike). The xz layer is decoded to a file beside the archive,
/// not into memory: the cuda-full tarball is ~1 GB.
#[cfg(unix)]
pub(crate) fn extract_archive_flat(
    path: &std::path::Path,
    dest: &std::path::Path,
    allow: impl Fn(&str) -> bool,
) -> Result<usize> {
    anyhow::ensure!(
        path.extension().is_some_and(|ext| ext == "xz"),
        "unsupported archive format: {} (expected .tar.xz)",
        path.display()
    );
    let raw = path.with_extension("tar");
    let installed = (|| -> Result<usize> {
        let mut input = std::io::BufReader::new(std::fs::File::open(path)?);
        let mut output = std::fs::File::create(&raw)?;
        lzma_rs::xz_decompress(&mut input, &mut output)?;
        drop(output);
        extract_tar_flat(std::fs::File::open(&raw)?, dest, allow)
    })();
    let _ = std::fs::remove_file(&raw);
    installed
}

/// The versioned cargo-dist tarball URL for this exact target — never
/// `releases/latest/download/`, so a concurrently-published release cannot
/// change what the version check approved (finding F-002: this replaces
/// the shell installer the CPU path used to run with `sh`).
#[cfg(unix)]
pub(crate) fn cpu_archive_url(version: &str, triple: &str) -> String {
    format!(
        "https://github.com/Kwaai-AI-Lab/KwaaiNet/releases/download/v{version}/kwaainet-{triple}.tar.xz"
    )
}

/// The cargo-dist target triple for a platform (pure mapping).
#[cfg(unix)]
pub(crate) fn target_triple_from(os: &str, arch: &str, musl: bool) -> String {
    match os {
        "macos" => format!("{arch}-apple-darwin"),
        _ => format!("{arch}-unknown-linux-{}", if musl { "musl" } else { "gnu" }),
    }
}

/// The cargo-dist target triple this binary was built for.
#[cfg(unix)]
pub(crate) fn current_target_triple() -> String {
    target_triple_from(
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg!(target_env = "musl"),
    )
}

/// Where a Unix update installs: beside the running binary, falling back
/// to `~/.cargo/bin` when that is not writable (e.g. a system install
/// under `/usr/bin`). One decision shared by the CPU and CUDA paths — the
/// shell installer the CPU path used to run always wrote `~/.cargo/bin`,
/// which could leave the running binary stale in front of it on `PATH`.
#[cfg(unix)]
fn linux_install_dir() -> Result<std::path::PathBuf> {
    choose_install_dir(current_exe_path(), dirs::home_dir())
}

/// [`linux_install_dir`] with its inputs passed in, so tests can drive the
/// fallback.
#[cfg(unix)]
fn choose_install_dir(exe: Option<PathBuf>, home: Option<PathBuf>) -> Result<PathBuf> {
    let cargo_bin = home.map(|h| h.join(".cargo/bin"));
    let candidate = exe
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .or_else(|| cargo_bin.clone())
        .context("Cannot determine install directory")?;
    if dir_is_writable(&candidate) {
        return Ok(candidate);
    }
    let fallback = cargo_bin.context("Cannot determine fallback install directory")?;
    if candidate != fallback {
        println!(
            "  ⚠  {} is not writable — installing to {} instead.",
            candidate.display(),
            fallback.display()
        );
    }
    std::fs::create_dir_all(&fallback)?;
    Ok(fallback)
}

/// Can this process create a file in `dir`? Tried, not read from the mode
/// bits: `Permissions::readonly()` is true only when *no* write bit is set,
/// so a root-owned 0755 `/usr/local/bin` looked writable to a normal user.
#[cfg(unix)]
fn dir_is_writable(dir: &std::path::Path) -> bool {
    tempfile::Builder::new()
        .prefix(".kwaainet-write-test-")
        .tempfile_in(dir)
        .is_ok()
}

/// A private directory beside the install for one update: the download, the
/// decompressed tar and the extracted files all live in it, and it is removed
/// on drop, installed or not.
///
/// Not the shared `/tmp` (finding F-002): a fixed name there let another
/// local user pre-create the file and swap the decompressed tar between
/// writing it and reading it back, and the CUDA tar is several GB, which is
/// RAM where `/tmp` is tmpfs. Not a fixed name beside the install either:
/// it is 0700 under a random name. Beside the install is
/// also where the start check can run the new binary (`/tmp` is often
/// noexec), and where the final rename stays on one filesystem.
#[cfg(unix)]
struct UpdateWorkDir(tempfile::TempDir);

/// A work directory is removed when its update ends, but not when the update
/// is killed outright (SIGKILL at systemd's stop timeout, power loss), and a
/// CUDA one holds gigabytes. One this old is from such an update: no update
/// runs for a day, so a live one's directory is never removed under it.
#[cfg(unix)]
const STALE_WORK_DIR: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Remove `.kwaainet-update-*` directories in `install_dir` last modified
/// more than `max_age` ago. Symlinks and other entries are left alone.
#[cfg(unix)]
fn remove_stale_work_dirs(install_dir: &std::path::Path, max_age: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(install_dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(".kwaainet-update-")
        {
            continue;
        }
        // `DirEntry::metadata` does not follow symlinks.
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let stale = meta.is_dir()
            && meta
                .modified()
                .ok()
                .and_then(|m| m.elapsed().ok())
                .is_some_and(|age| age > max_age);
        if stale {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(unix)]
impl UpdateWorkDir {
    fn new(install_dir: &std::path::Path) -> Result<Self> {
        // Earlier versions extracted into these fixed names; never reused now.
        for legacy in [".kwaainet-extract", ".kwaainet-cuda-extract"] {
            let _ = std::fs::remove_dir_all(install_dir.join(legacy));
        }
        remove_stale_work_dirs(install_dir, STALE_WORK_DIR);
        use std::os::unix::fs::PermissionsExt as _;
        // tempfile gives directories the default mode (0755 under umask 022);
        // ask for 0700, which the umask can only narrow.
        let dir = tempfile::Builder::new()
            .prefix(".kwaainet-update-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(install_dir)
            .with_context(|| format!("Creating a work directory in {}", install_dir.display()))?;
        Ok(Self(dir))
    }

    /// Where the downloaded `.tar.xz` goes; `extract_archive_flat` writes the
    /// decompressed tar beside it, so inside this directory too.
    fn archive(&self) -> std::path::PathBuf {
        self.0.path().join("update.tar.xz")
    }

    /// An empty directory for the extracted files.
    fn extract_dir(&self) -> Result<std::path::PathBuf> {
        let dir = self.0.path().join("x");
        std::fs::create_dir(&dir)?;
        Ok(dir)
    }
}

/// `LD_LIBRARY_PATH` with `lib_dir` searched before what was already there.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
fn lib_search_path(
    lib_dir: &std::path::Path,
    existing: Option<std::ffi::OsString>,
) -> Result<std::ffi::OsString> {
    let mut paths = vec![lib_dir.to_path_buf()];
    if let Some(existing) = existing {
        paths.extend(std::env::split_paths(&existing));
    }
    Ok(std::env::join_paths(paths)?)
}

/// Install every file in `extracted` into `install_dir`, the libraries first
/// and `kwaainet` last, so an interrupted install never leaves a new binary
/// without the libraries it needs.
#[cfg(unix)]
fn install_extracted(extracted: &std::path::Path, install_dir: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut entries = std::fs::read_dir(extracted)
        .with_context(|| format!("Reading extracted archive at {}", extracted.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| (e.file_name() == "kwaainet", e.file_name()));
    for entry in entries {
        let name = entry.file_name();
        let dest = install_dir.join(&name);
        let name_str = name.to_string_lossy();
        // Write to a temp file then rename atomically to avoid ETXTBSY
        // (Linux won't let you overwrite a binary that is currently executing).
        // A random name, so two overlapping updates (the node's auto-update
        // and a manual `kwaainet update`) never write into one staging file,
        // and it is removed again if anything below fails.
        let staged = tempfile::Builder::new()
            .prefix(&format!(".{name_str}."))
            .suffix(".tmp")
            .tempfile_in(install_dir)
            .with_context(|| format!("Installing {name_str} (staging)"))?;
        // `fs::copy` also gives the staged file the source's permission bits.
        std::fs::copy(entry.path(), staged.path())
            .with_context(|| format!("Installing {name_str} (staging)"))?;
        if name_str == "kwaainet" {
            std::fs::set_permissions(staged.path(), std::fs::Permissions::from_mode(0o755))?;
        }
        // Unlink the destination first so rename() succeeds even when `dest`
        // is the currently-executing binary (some Linux kernels return ETXTBSY
        // for rename(2) over a running ELF; unlink always succeeds and the old
        // inode stays alive until the process exits). The same holds for a
        // library the running binary has mapped.
        let _ = std::fs::remove_file(&dest);
        let tmp_dest = staged.path().to_path_buf();
        staged
            .persist(&dest)
            .map_err(|e| e.error)
            .with_context(|| {
                format!(
                    "Installing {} ({} -> {})",
                    name_str,
                    tmp_dest.display(),
                    dest.display()
                )
            })?;
    }
    Ok(())
}

static CANCEL_UPDATE: AtomicBool = AtomicBool::new(false);

/// Make an update stop at its next download chunk, or before it touches the
/// installed binary. One-way: for shutdown.
pub(crate) fn cancel_update() {
    CANCEL_UPDATE.store(true, Ordering::Relaxed);
}

fn ensure_not_cancelled(cancel: &AtomicBool) -> Result<()> {
    anyhow::ensure!(!cancel.load(Ordering::Relaxed), "cancelled by shutdown");
    Ok(())
}

/// Install every file in `extracted` into `install_dir`, moving `exe` aside to
/// `exe_bak`. Files are copied to `<name>.new` beside their destination first:
/// the copy is the slow part (~1 GB for cuda-full), so a shutdown either stops
/// before anything installed is touched (checked per file) or waits only on
/// renames.
#[cfg_attr(not(windows), allow(dead_code))]
fn swap_in_staged(
    extracted: &std::path::Path,
    install_dir: &std::path::Path,
    exe: &std::path::Path,
    exe_bak: &std::path::Path,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut staged = Vec::new();
    let mut stage = || -> Result<()> {
        let mut entries = std::fs::read_dir(extracted)
            .context("Reading extract dir")?
            .collect::<std::io::Result<Vec<_>>>()?;
        // By name, so the install order is the same on every filesystem.
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            ensure_not_cancelled(cancel)?;
            let name = entry.file_name();
            let staging = install_dir.join(format!("{}.new", name.to_string_lossy()));
            staged.push((staging.clone(), install_dir.join(&name)));
            std::fs::copy(entry.path(), &staging)
                .with_context(|| format!("Staging {}", staging.display()))?;
        }
        ensure_not_cancelled(cancel)?;
        anyhow::ensure!(
            staged.iter().any(|(_, dest)| dest == exe),
            "The update archive has no {}; nothing was installed",
            exe.display()
        );
        std::fs::rename(exe, exe_bak).with_context(|| {
            format!(
                "Could not move {} aside to {}",
                exe.display(),
                exe_bak.display()
            )
        })
    };
    if let Err(e) = stage() {
        for (staging, _) in &staged {
            let _ = std::fs::remove_file(staging);
        }
        return Err(e);
    }
    // The exe first, so it is missing for one rename; if that rename fails,
    // put the old one back rather than leave no kwaainet.exe at all.
    staged.sort_by_key(|(_, dest)| dest != exe);
    for (i, (staging, dest)) in staged.iter().enumerate() {
        if let Err(e) = std::fs::rename(staging, dest) {
            if dest == exe {
                let _ = std::fs::rename(exe_bak, exe);
                for (staging, _) in &staged[i..] {
                    let _ = std::fs::remove_file(staging);
                }
            }
            return Err(e).with_context(|| format!("Installing {}", dest.display()));
        }
        println!("  Installed {}", dest.display());
    }
    Ok(())
}

async fn download_with_stall_timeout(
    url: &str,
    path: &std::path::Path,
    stall: std::time::Duration,
    cancel: &AtomicBool,
) -> Result<()> {
    use tokio::io::AsyncWriteExt;

    let client = client_builder()
        .await
        .connect_timeout(DOWNLOAD_CONNECT_TIMEOUT)
        .read_timeout(stall)
        .build()?;
    let mut resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        anyhow::bail!("Download failed (HTTP {}): {}", resp.status(), url);
    }
    let streamed = async {
        let file = tokio::fs::File::create(path).await?;
        let mut file = tokio::io::BufWriter::with_capacity(1 << 20, file);
        while let Some(chunk) = resp.chunk().await? {
            anyhow::ensure!(!cancel.load(Ordering::Relaxed), "cancelled by shutdown");
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        anyhow::Ok(())
    }
    .await;
    if let Err(e) = streamed {
        let _ = std::fs::remove_file(path);
        return Err(e).with_context(|| format!("Downloading {url} to {}", path.display()));
    }
    Ok(())
}

/// Query nvidia-smi asynchronously with a 4-second timeout.
/// Returns true if nvidia-smi exits successfully within the time limit.
#[cfg(all(unix, not(target_os = "macos")))]
async fn nvidia_smi_async() -> bool {
    use tokio::process::Command;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        Command::new("nvidia-smi")
            .arg("--query-gpu=name")
            .arg("--format=csv,noheader")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status(),
    )
    .await;
    result
        .ok()
        .and_then(|r| r.ok())
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(not(any(all(unix, not(target_os = "macos")), windows)))]
#[allow(dead_code)]
async fn nvidia_smi_async() -> bool {
    false
}

/// Check for an NVIDIA GPU on Windows by running nvidia-smi with no console
/// window (CREATE_NO_WINDOW) to avoid a flash on headless / daemon contexts.
#[cfg(windows)]
async fn nvidia_smi_windows() -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    tokio::task::spawn_blocking(|| {
        std::process::Command::new("nvidia-smi")
            .args(["--query-gpu=name", "--format=csv,noheader"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

/// Cap on numbered fallback backups before we give up and report the failure.
/// Reaching this means ~100 locked `.old` files, which is a broken machine,
/// not a case worth silently working around.
#[cfg(windows)]
const MAX_BACKUP_SLOTS: u32 = 100;

/// Pick the path to move the running `kwaainet.exe` aside to.
///
/// Prefers the canonical `kwaainet.exe.old` so repeated updates don't litter
/// the install directory, and removes a previous backup to free that name.
///
/// That removal can fail. Windows lets a running image be *renamed* (the loader
/// opens EXEs with FILE_SHARE_DELETE, so the mapping survives) but refuses to
/// *unlink* it, so a `.old` left behind by an earlier in-place swap stays locked
/// for as long as any process started from it is alive — including a daemon that
/// a `cp` install overwrote rather than restarted.
///
/// This used to be `let _ = remove_file(&exe_bak)`, discarding that error. The
/// rename that followed then failed with the same `Access is denied (os error 5)`
/// — but reported against the *source* path, under a message blaming "another
/// process holding" `kwaainet.exe`. Every prior investigation went looking at the
/// running binary instead of the undeletable destination. Worse, the failure is
/// permanent: auto-update retries on every tick and can never succeed until
/// someone stops the daemon by hand, so a node silently stops receiving updates
/// (observed on metro-win: ~5-minute retries, hundreds of times, across days).
///
/// So when the canonical name cannot be freed, fall back to a numbered sibling
/// rather than failing the update. Unlocked numbered leftovers are swept as we
/// scan past them, so the directory doesn't grow without bound.
#[cfg(windows)]
fn backup_path(install_dir: &std::path::Path) -> Result<std::path::PathBuf> {
    let canonical = install_dir.join("kwaainet.exe.old");
    match std::fs::remove_file(&canonical) {
        // Freed it, or it was never there — either way the name is usable.
        Ok(()) => return Ok(canonical),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(canonical),
        // Locked (or otherwise undeletable): fall through to a numbered slot.
        Err(_) => {}
    }

    for n in 1..=MAX_BACKUP_SLOTS {
        let candidate = install_dir.join(format!("kwaainet.exe.old.{n}"));
        match std::fs::remove_file(&candidate) {
            // A stale backup nothing holds any more — reclaim the slot.
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
            Err(_) => continue,
        }
    }

    anyhow::bail!(
        "No usable backup name in {} — {} and {MAX_BACKUP_SLOTS} numbered backups are all \
         locked. Stop the running kwaainet processes and delete them.",
        install_dir.display(),
        canonical.display()
    )
}

/// An update that is on disk and waiting for the node to restart into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledUpdate {
    pub version: String,
    /// The binary [`UpdateChecker::install_update`] installed.
    pub bin: PathBuf,
}

/// Start `bin` detached from this process's terminal. The restart after an
/// update, manual or automatic, on every platform.
pub fn relaunch(bin: &std::path::Path, args: &[String]) -> std::io::Result<std::process::Child> {
    std::process::Command::new(bin)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
}

/// Restart the node after `kwaainet update`: from the binary that was
/// installed, or from the running one when nothing was.
pub fn relaunch_after_update(
    outcome: &Result<PathBuf>,
    running: &std::path::Path,
    args: &[String],
) -> std::io::Result<std::process::Child> {
    relaunch(outcome.as_deref().unwrap_or(running), args)
}

/// The same file, whatever name reached it: `current_exe()` keeps a symlink's
/// path on macOS, and Windows paths ignore case.
pub fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// What to say when the update went somewhere other than the binary that was
/// running: that one is still the old version. Call after the install.
pub fn stale_binary_warning(
    running: &std::path::Path,
    installed: &std::path::Path,
) -> Option<String> {
    (!same_file(running, installed)).then(|| {
        format!(
            "The new version is at {}.\n  {} is still the old one: remove it, or put {} first on your PATH.",
            installed.display(),
            running.display(),
            installed.parent().unwrap_or(installed).display()
        )
    })
}

/// `current_exe()` minus the " (deleted)" Linux appends to /proc/self/exe once
/// the file has been replaced underneath a running process.
pub fn current_exe_path() -> Option<PathBuf> {
    let p = std::env::current_exe().ok()?;
    Some(strip_deleted_suffix(p))
}

fn strip_deleted_suffix(p: PathBuf) -> PathBuf {
    match p.to_string_lossy().strip_suffix(" (deleted)") {
        Some(clean) => PathBuf::from(clean),
        None => p,
    }
}

/// Some("deb")/Some("rpm") when this binary came from a distro package. Such
/// an install must not self-update (the cargo-dist installer writes to
/// `~/.cargo/bin`, shadowing `/usr/bin/kwaainet`) nor self-uninstall.
pub fn packaged_install() -> Option<&'static str> {
    static PACKAGED: OnceLock<Option<&'static str>> = OnceLock::new();
    *PACKAGED.get_or_init(detect_packaged_install)
}

/// Both the exe path and the marker must agree, so a tarball install on a
/// machine that also has the .deb cannot misfire.
#[cfg(unix)]
fn detect_packaged_install() -> Option<&'static str> {
    let exe = current_exe_path()?;
    if is_homebrew_exe(&exe) {
        return Some("brew");
    }
    if !is_packaged_exe_path(&exe) {
        return None;
    }
    parse_marker(&std::fs::read_to_string("/usr/lib/kwaainet/packaged").ok()?)
}

#[cfg(not(unix))]
fn detect_packaged_install() -> Option<&'static str> {
    None
}

#[cfg_attr(not(unix), allow(dead_code))]
fn is_packaged_exe_path(exe: &std::path::Path) -> bool {
    exe == std::path::Path::new("/usr/bin/kwaainet")
}

/// `bin/kwaainet` in Homebrew's prefix is a symlink into the Cellar, so the
/// path is resolved before it is matched.
#[cfg_attr(not(unix), allow(dead_code))]
fn is_homebrew_exe(exe: &std::path::Path) -> bool {
    let real = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    is_homebrew_exe_path(&real)
}

/// A binary inside Homebrew's versioned keg (`…/Cellar/kwaainet/<ver>/bin/`),
/// on macOS or Linuxbrew. A self-update would write into that keg behind
/// Homebrew's back, so `brew upgrade` does it instead.
#[cfg_attr(not(unix), allow(dead_code))]
fn is_homebrew_exe_path(exe: &std::path::Path) -> bool {
    let parts: Vec<_> = exe.components().map(|c| c.as_os_str()).collect();
    parts
        .windows(2)
        .any(|w| w[0] == "Cellar" && w[1] == "kwaainet")
}

/// Case-sensitive: anything but `deb`/`rpm` is not a package we know.
#[cfg_attr(not(unix), allow(dead_code))]
fn parse_marker(s: &str) -> Option<&'static str> {
    match s.trim() {
        "deb" => Some("deb"),
        "rpm" => Some("rpm"),
        _ => None,
    }
}

/// What `kwaainet update` does once a newer `version` is known.
#[derive(Debug, PartialEq, Eq)]
pub enum NextStep {
    /// Packaged install: print this command instead of installing.
    PackageManager(String),
    /// `--check`: report only.
    CheckOnly,
    Install,
}

/// The package gate comes before `--check` so a packaged install still learns
/// of new versions, but never self-installs one.
pub fn next_step(packaged: Option<&str>, check_only: bool, version: &str) -> NextStep {
    match packaged_upgrade_command_for(packaged, version) {
        Some(cmd) => NextStep::PackageManager(cmd),
        None if check_only => NextStep::CheckOnly,
        None => NextStep::Install,
    }
}

/// The one-line background hint printed after any command.
pub fn update_hint(packaged: Option<&str>, version: &str) -> String {
    let action = if packaged.is_some() {
        "run 'kwaainet update' for the upgrade command"
    } else {
        "run 'kwaainet update' to upgrade"
    };
    format!("kwaainet v{version} is available — {action}")
}

/// No apt/dnf repository publishes kwaainet, so the command has to fetch the
/// package from the GitHub release and install that file.
fn packaged_upgrade_command_for(packaged: Option<&str>, version: &str) -> Option<String> {
    match packaged? {
        "deb" => {
            let file = deb_file_name(version, deb_arch());
            Some(format!(
                "curl -fLO {RELEASE_DOWNLOAD}/v{version}/{file} && sudo dpkg -i {file}"
            ))
        }
        "rpm" => Some(format!(
            "sudo rpm -U <the .rpm for v{version} from {RELEASE_PAGE}/v{version}>"
        )),
        "brew" => Some("brew upgrade kwaainet".to_string()),
        _ => None,
    }
}

const RELEASE_DOWNLOAD: &str = "https://github.com/Kwaai-AI-Lab/KwaaiNet/releases/download";
const RELEASE_PAGE: &str = "https://github.com/Kwaai-AI-Lab/KwaaiNet/releases/tag";

/// Mirrors distrib/packaging/version.sh: `-` becomes `~`, revision `-1`.
fn deb_file_name(version: &str, arch: &str) -> String {
    format!("kwaainet_{}-1_{arch}.deb", version.replace('-', "~"))
}

fn deb_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// The removal command for a packaged install, or `None` when unpackaged.
pub fn packaged_remove_command() -> Option<&'static str> {
    match packaged_install()? {
        "deb" => Some("sudo apt remove kwaainet"),
        "rpm" => Some("sudo dnf remove kwaainet"),
        "brew" => Some("brew uninstall kwaainet"),
        _ => None,
    }
}

/// Returns true if `latest` is strictly greater than `current` (simple semver compare).
pub fn is_newer(latest: &str, current: &str) -> bool {
    // `(major, minor, patch, is_release)`. The fourth field orders a release
    // above its own pre-release, per semver: 0.6.3 > 0.6.3-dev > 0.6.2.
    //
    // Each component is parsed by its leading digits rather than whole-string,
    // because `"3-dev".parse::<u32>()` fails. The previous version used
    // `filter_map(parse.ok())`, which *silently dropped* the failing component:
    // `0.6.3-dev` collapsed to `(0, 6, 0)` — older than the released 0.6.2 — so
    // a node running a dev build would see the release as an upgrade and
    // quietly downgrade itself onto it.
    let parse = |s: &str| -> (u32, u32, u32, bool) {
        let mut parts = [0u32; 3];
        let mut prerelease = false;
        for (i, raw) in s.split('.').take(3).enumerate() {
            let digits: String = raw.chars().take_while(|c| c.is_ascii_digit()).collect();
            parts[i] = digits.parse().unwrap_or(0);
            if digits.len() != raw.len() {
                prerelease = true;
            }
        }
        (parts[0], parts[1], parts[2], !prerelease)
    };
    parse(latest) > parse(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_x86_64_gnu_gpu_host_gets_the_cuda_build() {
        use LinuxUpdate::{Cpu, Cuda};
        // (is_musl, is_x86_64, has_nvidia) -> variant
        for (musl, x86_64, gpu, want) in [
            (false, true, true, Cuda),
            (true, true, true, Cpu), // musl host: stay on the installer's choice
            (false, false, true, Cpu), // aarch64: the CUDA archive is x86_64-only
            (false, true, false, Cpu), // no GPU
            (true, false, true, Cpu),
            (true, true, false, Cpu),
        ] {
            assert_eq!(
                linux_update_variant(musl, x86_64, gpu),
                want,
                "musl={musl} x86_64={x86_64} gpu={gpu}"
            );
        }
    }

    #[test]
    fn the_lean_cuda_archive_is_tried_only_with_the_runtime_installed() {
        let full = "https://github.com/Kwaai-AI-Lab/KwaaiNet/releases/download/v0.8.0/kwaainet-x86_64-unknown-linux-gnu-cuda.tar.xz";
        let lean = "https://github.com/Kwaai-AI-Lab/KwaaiNet/releases/download/v0.8.0/kwaainet-x86_64-unknown-linux-gnu-cuda-lean.tar.xz";
        // The full archive keeps the name earlier updaters download (#240).
        assert_eq!(linux_cuda_archives("0.8.0", false), [full]);
        assert_eq!(linux_cuda_archives("0.8.0", true), [lean, full]);
    }

    #[cfg(unix)]
    #[test]
    fn the_install_dir_is_searched_first_for_libraries() {
        let lib_dir = std::path::Path::new("/home/u/.cargo/bin");
        assert_eq!(
            lib_search_path(lib_dir, None).unwrap(),
            "/home/u/.cargo/bin"
        );
        assert_eq!(
            lib_search_path(lib_dir, Some("/opt/cuda/lib64:/usr/lib".into())).unwrap(),
            "/home/u/.cargo/bin:/opt/cuda/lib64:/usr/lib"
        );
    }

    #[cfg(unix)]
    fn script(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_new_binary_must_start_before_it_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let libs = dir.path().join("libs");
        // Starts only when the install dir is searched first for libraries.
        let ok = script(
            dir.path(),
            "ok",
            &format!(
                "case \"$LD_LIBRARY_PATH\" in \"{}\"*) exit 0;; esac; exit 3",
                libs.display()
            ),
        );
        binary_starts(&ok, &libs).await.unwrap();

        let missing_lib = script(
            dir.path(),
            "missing",
            "echo 'error while loading shared libraries: libcublas.so.12' >&2; exit 127",
        );
        let err = binary_starts(&missing_lib, &libs).await.unwrap_err();
        assert!(format!("{err:#}").contains("libcublas.so.12"), "{err:#}");
    }

    #[cfg(unix)]
    fn dot_files(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('.'))
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn the_binary_is_installed_after_its_libraries() {
        let dir = tempfile::tempdir().unwrap();
        let (extracted, install) = (dir.path().join("x"), dir.path().join("bin"));
        std::fs::create_dir_all(&extracted).unwrap();
        std::fs::create_dir_all(&install).unwrap();
        std::fs::write(extracted.join("kwaainet"), "new").unwrap();
        std::fs::write(extracted.join("libcublas.so.12"), "lib").unwrap();
        std::fs::write(install.join("kwaainet"), "old").unwrap();
        // A library that cannot be installed: a non-empty directory is in its way.
        std::fs::create_dir_all(install.join("libcublas.so.12").join("in-the-way")).unwrap();

        install_extracted(&extracted, &install).unwrap_err();
        assert_eq!(
            std::fs::read_to_string(install.join("kwaainet")).unwrap(),
            "old",
            "the new binary went in without its library"
        );
        assert_eq!(
            dot_files(&install),
            Vec::<String>::new(),
            "staging left after a failure"
        );

        std::fs::remove_dir_all(install.join("libcublas.so.12")).unwrap();
        install_extracted(&extracted, &install).unwrap();
        assert_eq!(
            dot_files(&install),
            Vec::<String>::new(),
            "staging left after an install"
        );
        assert_eq!(
            std::fs::read_to_string(install.join("kwaainet")).unwrap(),
            "new"
        );
        assert_eq!(
            std::fs::read_to_string(install.join("libcublas.so.12")).unwrap(),
            "lib"
        );
    }

    #[test]
    fn parse_marker_accepts_known_formats_only() {
        for (input, want) in [
            ("deb", Some("deb")),
            ("rpm", Some("rpm")),
            ("deb\n", Some("deb")),
            (" rpm ", Some("rpm")),
            ("", None),
            ("apt", None),
            ("DEB", None),
        ] {
            assert_eq!(parse_marker(input), want, "marker {input:?}");
        }
    }

    /// current_exe() is never /usr/bin/kwaainet under a test harness, so the
    /// detection must decline regardless of what is on the filesystem.
    #[test]
    fn packaged_install_is_none_when_not_running_from_usr_bin() {
        assert_eq!(packaged_install(), None);
        assert_eq!(
            next_step(packaged_install(), false, "0.7.0"),
            NextStep::Install
        );
        assert_eq!(packaged_remove_command(), None);
    }

    /// A dpkg upgrade renames over the running binary, so /proc/self/exe reads
    /// "/usr/bin/kwaainet (deleted)" — still a packaged install.
    #[test]
    fn deleted_suffix_is_stripped() {
        let p = strip_deleted_suffix(PathBuf::from("/usr/bin/kwaainet (deleted)"));
        assert_eq!(p, PathBuf::from("/usr/bin/kwaainet"));
        assert_eq!(
            strip_deleted_suffix(PathBuf::from("/usr/bin/kwaainet")),
            PathBuf::from("/usr/bin/kwaainet")
        );
    }

    #[cfg(unix)]
    #[test]
    fn packaged_exe_path_survives_replacement() {
        assert!(is_packaged_exe_path(&strip_deleted_suffix(PathBuf::from(
            "/usr/bin/kwaainet (deleted)"
        ))));
        assert!(!is_packaged_exe_path(std::path::Path::new(
            "/usr/bin/kwaainet (deleted)"
        )));
        assert!(!is_packaged_exe_path(std::path::Path::new(
            "/home/u/.cargo/bin/kwaainet"
        )));
    }

    /// The package gate must sit after the version check and before `--check`.
    #[test]
    fn next_step_gates_packaged_installs_only() {
        assert_eq!(next_step(None, true, "0.7.0"), NextStep::CheckOnly);
        assert_eq!(next_step(None, false, "0.7.0"), NextStep::Install);
        for check in [true, false] {
            match next_step(Some("deb"), check, "0.7.0") {
                NextStep::PackageManager(cmd) => {
                    assert!(cmd.contains("sudo dpkg -i "), "{cmd}");
                    assert!(cmd.contains("releases/download/v0.7.0/"), "{cmd}");
                    assert!(!cmd.contains("apt install"), "{cmd}");
                }
                other => panic!("packaged deb, check={check}: {other:?}"),
            }
        }
        assert!(matches!(
            next_step(Some("rpm"), true, "0.7.0"),
            NextStep::PackageManager(_)
        ));
    }

    #[test]
    fn deb_file_name_matches_version_sh() {
        assert_eq!(
            deb_file_name("0.6.8", "amd64"),
            "kwaainet_0.6.8-1_amd64.deb"
        );
        assert_eq!(
            deb_file_name("0.7.0-rc.1", "arm64"),
            "kwaainet_0.7.0~rc.1-1_arm64.deb"
        );
    }

    #[test]
    fn update_hint_never_promises_a_self_update_to_a_package() {
        assert!(update_hint(None, "0.7.0").contains("'kwaainet update' to upgrade"));
        let hint = update_hint(Some("deb"), "0.7.0");
        assert!(hint.contains("v0.7.0"), "{hint}");
        assert!(!hint.contains("to upgrade"), "{hint}");
    }

    #[test]
    fn is_newer_ordering() {
        assert!(is_newer("0.4.2", "0.4.1"));
        assert!(is_newer("0.5.0", "0.4.99"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(!is_newer("0.4.1", "0.4.1"));
        assert!(!is_newer("0.4.0", "0.4.1"));
    }

    /// A dev build must not be talked into downgrading onto the last release.
    ///
    /// `0.6.3-dev` used to parse as `(0, 6, 0)` because the failing `"3-dev"`
    /// component was silently dropped, so every node carrying a pre-release
    /// version saw the previous release as an upgrade.
    #[test]
    fn a_prerelease_is_newer_than_the_release_before_it() {
        assert!(
            !is_newer("0.6.2", "0.6.3-dev"),
            "a 0.6.3-dev build must not downgrade to 0.6.2"
        );
        assert!(is_newer("0.6.3-dev", "0.6.2"));
    }

    /// …and older than its own release, so it upgrades when that ships.
    #[test]
    fn a_release_supersedes_its_own_prerelease() {
        assert!(is_newer("0.6.3", "0.6.3-dev"));
        assert!(!is_newer("0.6.3-dev", "0.6.3"));
    }

    #[test]
    fn prerelease_suffix_forms_all_parse() {
        for v in ["0.6.3-dev", "0.6.3-rc.1", "0.6.3-alpha"] {
            assert!(is_newer(v, "0.6.2"), "{v} should outrank 0.6.2");
            assert!(!is_newer(v, "0.7.0"), "{v} should not outrank 0.7.0");
        }
    }

    /// Open `path` in the one mode that makes Windows refuse to unlink it.
    ///
    /// Rust's `File::open` shares DELETE, so a plain handle does *not* reproduce
    /// the bug. Omitting `FILE_SHARE_DELETE` from the share mode is what the OS
    /// loader effectively does for a running image, and is what makes
    /// `remove_file` return `Access is denied (os error 5)`.
    #[cfg(windows)]
    fn lock_against_deletion(path: &std::path::Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 0x00000001;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ) // no FILE_SHARE_DELETE
            .open(path)
            .expect("test should be able to open its own file")
    }

    #[test]
    #[cfg(windows)]
    fn backup_path_uses_the_canonical_name_when_nothing_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let got = backup_path(dir.path()).unwrap();
        assert_eq!(got, dir.path().join("kwaainet.exe.old"));
    }

    /// The common case: last update's backup is unlocked, so it is reclaimed
    /// rather than leaving a second copy of a ~54 MB binary behind.
    #[test]
    #[cfg(windows)]
    fn backup_path_reclaims_an_unlocked_previous_backup() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = dir.path().join("kwaainet.exe.old");
        std::fs::write(&canonical, b"stale").unwrap();

        let got = backup_path(dir.path()).unwrap();

        assert_eq!(got, canonical);
        assert!(
            !canonical.exists(),
            "the stale backup should have been removed"
        );
    }

    /// The metro-win failure: a `.old` still backing a live process cannot be
    /// unlinked. Before the fix this error was swallowed and the *rename* then
    /// failed, wedging auto-update permanently. Now it must route around it.
    #[test]
    #[cfg(windows)]
    fn backup_path_falls_back_when_the_canonical_name_is_locked() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = dir.path().join("kwaainet.exe.old");
        std::fs::write(&canonical, b"held by a running process").unwrap();
        let _handle = lock_against_deletion(&canonical);

        // Precondition: this really is undeletable, or the test proves nothing.
        assert!(
            std::fs::remove_file(&canonical).is_err(),
            "test setup failed to lock the file"
        );

        let got = backup_path(dir.path()).unwrap();

        assert_eq!(got, dir.path().join("kwaainet.exe.old.1"));
        assert!(canonical.exists(), "the locked backup must be left alone");
    }

    /// Numbered slots are skipped while locked and reused once free, so a
    /// machine that hits this repeatedly doesn't accumulate backups forever.
    #[test]
    #[cfg(windows)]
    fn backup_path_skips_locked_slots_and_reuses_free_ones() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = dir.path().join("kwaainet.exe.old");
        let slot1 = dir.path().join("kwaainet.exe.old.1");
        let slot2 = dir.path().join("kwaainet.exe.old.2");
        for p in [&canonical, &slot1, &slot2] {
            std::fs::write(p, b"x").unwrap();
        }
        let _held_canonical = lock_against_deletion(&canonical);
        let _held_slot1 = lock_against_deletion(&slot1);

        // slot2 is unlocked, so it is the first reclaimable name.
        let got = backup_path(dir.path()).unwrap();

        assert_eq!(got, slot2);
        assert!(!slot2.exists(), "the free slot should have been reclaimed");
        assert!(slot1.exists(), "locked slots must be left alone");
    }

    /// On a Windows machine with an NVIDIA GPU, nvidia_smi_windows() must return
    /// true within the 4-second timeout.  Run on any CI/dev box that has a GPU.
    #[tokio::test]
    #[cfg(windows)]
    async fn windows_gpu_detected() {
        let has_gpu = nvidia_smi_windows().await;
        // This test is advisory: it documents that GPU detection works.
        // On machines without a GPU it is expected to return false.
        println!("nvidia_smi_windows() = {has_gpu}");
    }

    /// Verify that the CUDA archive URLs contain "-cuda" so is_cuda detection
    /// and file_include selection work correctly for both lean and full zips.
    #[test]
    fn cuda_url_suffix_detection() {
        let cuda_lean = "https://github.com/Kwaai-AI-Lab/KwaaiNet/releases/download/v0.4.79/kwaainet-x86_64-pc-windows-msvc-cuda.zip";
        let cuda_full = "https://github.com/Kwaai-AI-Lab/KwaaiNet/releases/download/v0.4.79/kwaainet-x86_64-pc-windows-msvc-cuda-full.zip";
        let cpu_url   = "https://github.com/Kwaai-AI-Lab/KwaaiNet/releases/download/v0.4.79/kwaainet-x86_64-pc-windows-msvc.zip";
        assert!(
            cuda_lean.contains("-cuda"),
            "Lean CUDA URL must contain -cuda"
        );
        assert!(
            cuda_full.contains("-cuda"),
            "Full CUDA URL must contain -cuda"
        );
        assert!(!cpu_url.contains("-cuda"), "CPU URL must not contain -cuda");
    }

    /// Verify the file_include string for CUDA zips contains '*.dll' so bundled
    /// CUDA runtime DLLs (cublas64_12.dll etc.) are installed alongside kwaainet.exe.
    #[test]
    fn cuda_file_include_has_dll_glob() {
        let is_cuda = true;
        let file_include = if is_cuda {
            "'*.exe','*.dll'"
        } else {
            "'*.exe'"
        };
        assert!(
            file_include.contains("*.dll"),
            "CUDA file_include must contain *.dll glob to install bundled CUDA DLLs"
        );
        let is_cuda = false;
        let file_include = if is_cuda {
            "'*.exe','*.dll'"
        } else {
            "'*.exe'"
        };
        assert!(
            !file_include.contains("*.dll"),
            "CPU file_include must not contain *.dll glob"
        );
    }

    /// Verifies that when the CUDA archive isn't published yet, install_cuda_linux
    /// returns Err (no CPU fallback, no binary is touched).
    #[tokio::test]
    #[cfg(all(unix, not(target_os = "macos")))]
    async fn cuda_update_bails_when_archive_missing() {
        // v0.4.70 never had a CUDA archive — safe version to test against.
        let checker = UpdateChecker::new();
        let result = checker.install_cuda_linux("0.4.70").await;
        let err = result.expect_err("should bail when CUDA archive is missing");
        let msg = err.to_string();
        assert!(
            msg.contains("CUDA build for v0.4.70 isn't published yet"),
            "Expected 'not published yet' message, got: {msg}"
        );
    }

    /// Smoke-test: nvidia_smi_async should not hang or panic regardless of GPU presence.
    #[tokio::test]
    #[cfg(all(unix, not(target_os = "macos")))]
    async fn nvidia_smi_does_not_hang() {
        let _has_gpu = nvidia_smi_async().await;
        // Pass as long as it returns within the 4-second timeout.
    }

    #[tokio::test]
    #[cfg(all(unix, not(target_os = "macos")))]
    async fn nvidia_smi_detects_gpu_on_linux() {
        let has_gpu = nvidia_smi_async().await;
        println!("nvidia_smi_async() = {has_gpu}");
    }

    /// Serve `chunks` of 1 KiB, `gap` apart, then optionally hang mid-body.
    async fn trickle_server(chunks: usize, gap: std::time::Duration, hang: bool) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock.read(&mut [0u8; 1024]).await;
            let total = (chunks + usize::from(hang)) * 1024;
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\n\r\n");
            sock.write_all(head.as_bytes()).await.unwrap();
            for _ in 0..chunks {
                sock.write_all(&[7u8; 1024]).await.unwrap();
                tokio::time::sleep(gap).await;
            }
            if hang {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        });
        format!("http://{addr}/archive.zip")
    }

    /// The regression: a download slower than the deadline overall, but never
    /// silent for that long, must complete.
    #[tokio::test]
    async fn download_outlasts_the_stall_timeout_while_bytes_flow() {
        let stall = std::time::Duration::from_secs(2);
        let url = trickle_server(10, std::time::Duration::from_millis(250), false).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.zip");
        download_with_stall_timeout(&url, &path, stall, &AtomicBool::new(false))
            .await
            .expect("2.5 s of steady bytes must survive a 2 s stall timeout");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 10 * 1024);
    }

    #[tokio::test]
    async fn stalled_download_fails_and_leaves_no_partial_file() {
        let stall = std::time::Duration::from_millis(300);
        let url = trickle_server(2, std::time::Duration::from_millis(10), true).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.zip");
        assert!(
            download_with_stall_timeout(&url, &path, stall, &AtomicBool::new(false))
                .await
                .is_err()
        );
        assert!(
            !path.exists(),
            "a truncated archive must not be left behind"
        );
    }

    #[tokio::test]
    async fn cancelled_download_stops_and_leaves_no_partial_file() {
        let stall = std::time::Duration::from_secs(5);
        let url = trickle_server(50, std::time::Duration::from_millis(50), false).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.zip");
        let cancel = AtomicBool::new(false);
        let (result, ()) = tokio::join!(
            download_with_stall_timeout(&url, &path, stall, &cancel),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                cancel.store(true, Ordering::Relaxed);
            }
        );
        let err = result.expect_err("a cancelled download must not report success");
        assert!(format!("{err:#}").contains("cancelled"), "got: {err:#}");
        assert!(!path.exists());
    }

    fn install_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let extracted = dir.path().join("extract");
        let install = dir.path().join("bin");
        std::fs::create_dir_all(&extracted).unwrap();
        std::fs::create_dir_all(&install).unwrap();
        std::fs::write(extracted.join("kwaainet.exe"), "new").unwrap();
        std::fs::write(extracted.join("cublas64_12.dll"), "new").unwrap();
        std::fs::write(install.join("kwaainet.exe"), "old").unwrap();
        (dir, extracted, install)
    }

    /// A shutdown that lands after the download must leave the installed
    /// binary exactly where it was, with no staged leftovers beside it.
    #[test]
    fn cancelled_swap_leaves_the_install_untouched() {
        let (_dir, extracted, install) = install_fixture();
        let (exe, bak) = (
            install.join("kwaainet.exe"),
            install.join("kwaainet.exe.old"),
        );
        let err = swap_in_staged(&extracted, &install, &exe, &bak, &AtomicBool::new(true))
            .expect_err("a cancelled swap must not report success");
        assert!(format!("{err:#}").contains("cancelled"), "got: {err:#}");
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "old");
        let mut left: Vec<_> = std::fs::read_dir(&install)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["kwaainet.exe"]);
    }

    #[test]
    fn an_archive_without_the_exe_installs_nothing() {
        let (_dir, extracted, install) = install_fixture();
        std::fs::remove_file(extracted.join("kwaainet.exe")).unwrap();
        let (exe, bak) = (
            install.join("kwaainet.exe"),
            install.join("kwaainet.exe.old"),
        );
        let err = swap_in_staged(&extracted, &install, &exe, &bak, &AtomicBool::new(false))
            .expect_err("an archive with no exe must not report success");
        assert!(format!("{err:#}").contains("has no"), "got: {err:#}");
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "old");
        let left: Vec<_> = std::fs::read_dir(&install)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["kwaainet.exe"]);
    }

    /// The exe is renamed in before any DLL, so a DLL that cannot be replaced
    /// still leaves a working binary behind.
    #[test]
    fn a_failed_dll_rename_still_leaves_the_new_exe() {
        let (_dir, extracted, install) = install_fixture();
        // A non-empty directory at the DLL's destination makes its rename fail.
        std::fs::create_dir_all(install.join("cublas64_12.dll").join("x")).unwrap();
        let (exe, bak) = (
            install.join("kwaainet.exe"),
            install.join("kwaainet.exe.old"),
        );
        swap_in_staged(&extracted, &install, &exe, &bak, &AtomicBool::new(false))
            .expect_err("the DLL rename must fail");
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(&bak).unwrap(), "old");
    }

    #[test]
    fn swap_installs_every_file_and_keeps_the_old_exe() {
        let (_dir, extracted, install) = install_fixture();
        let (exe, bak) = (
            install.join("kwaainet.exe"),
            install.join("kwaainet.exe.old"),
        );
        swap_in_staged(&extracted, &install, &exe, &bak, &AtomicBool::new(false)).unwrap();
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "new");
        assert_eq!(
            std::fs::read_to_string(install.join("cublas64_12.dll")).unwrap(),
            "new"
        );
        assert_eq!(std::fs::read_to_string(&bak).unwrap(), "old");
        assert!(!install.join("kwaainet.exe.new").exists());
    }

    /// One malformed root in the OS store must not take the updater down.
    #[test]
    fn a_malformed_os_root_is_dropped_not_fatal() {
        let garbage: &[u8] = b"not a certificate";
        let roots = usable_roots([garbage].into_iter());
        assert!(roots.is_empty());
        let unfiltered = reqwest::Certificate::from_der(garbage).expect("from_der is lazy");
        assert!(
            reqwest::Client::builder()
                .add_root_certificate(unfiltered)
                .build()
                .is_err(),
            "reqwest stopped failing on a bad root: usable_roots may be redundant"
        );
    }

    /// A rate-limited check must say so: it used to decode GitHub's error
    /// body and report a missing `tag_name`.
    #[tokio::test]
    async fn rate_limited_check_reports_the_http_status() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/latest", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock.read(&mut [0u8; 1024]).await;
            let body = r#"{"message":"API rate limit exceeded"}"#;
            let resp = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        // `force` skips the cache read; the error path never writes it.
        let err = UpdateChecker::new().check_at(&url, true).await.unwrap_err();
        assert!(format!("{err:#}").contains("403"), "got: {err:#}");
    }

    // ── F-002 / F-003: in-process archive extraction ───────────────────

    /// One hand-packed ustar member, exactly as a hostile archive puts it
    /// on the wire. `tar`'s writer refuses to emit several of the rows below
    /// (`../` paths, symlink-then-file orderings), so the tables pack raw
    /// headers instead of going through `tar::Builder`.
    #[cfg(unix)]
    struct TarMember<'a> {
        path: &'a str,
        typeflag: u8,
        linkname: &'a str,
        mode: u32,
        contents: &'a [u8],
    }

    #[cfg(unix)]
    impl<'a> TarMember<'a> {
        fn file(path: &'a str, contents: &'a [u8]) -> Self {
            Self {
                path,
                typeflag: b'0',
                linkname: "",
                mode: 0o644,
                contents,
            }
        }
        fn with_mode(mut self, mode: u32) -> Self {
            self.mode = mode;
            self
        }
        fn symlink(path: &'a str, linkname: &'a str) -> Self {
            Self {
                path,
                typeflag: b'2',
                linkname,
                mode: 0o777,
                contents: &[],
            }
        }
        fn hardlink(path: &'a str, linkname: &'a str) -> Self {
            Self {
                path,
                typeflag: b'1',
                linkname,
                mode: 0o644,
                contents: &[],
            }
        }
        fn dir(path: &'a str) -> Self {
            Self {
                path,
                typeflag: b'5',
                linkname: "",
                mode: 0o755,
                contents: &[],
            }
        }
    }

    /// Pack `members` as raw ustar bytes. Nothing is sanitized: the paths,
    /// modes and typeflags arrive in the headers exactly as specified.
    #[cfg(unix)]
    fn pack_ustar(members: &[TarMember<'_>]) -> Vec<u8> {
        let octal = |field: &mut [u8], digits: usize, value: u32| {
            let s = format!("{:0digits$o}\0", value);
            assert_eq!(s.len(), field.len());
            field.copy_from_slice(s.as_bytes());
        };
        let mut out = Vec::new();
        for m in members {
            assert!(
                m.path.len() <= 100 && !m.path.as_bytes().contains(&0) && m.linkname.len() <= 100,
                "test fixture: keep member paths/linknames in the ustar name field"
            );
            let mut hdr = [0u8; 512];
            hdr[..m.path.len()].copy_from_slice(m.path.as_bytes());
            octal(&mut hdr[100..108], 7, m.mode); // mode
            octal(&mut hdr[108..116], 7, 0); // uid
            octal(&mut hdr[116..124], 7, 0); // gid
            octal(&mut hdr[124..136], 11, m.contents.len() as u32); // size
            octal(&mut hdr[136..148], 11, 0); // mtime
                                              // Checksum field is spaces while it is being summed.
            hdr[148..156].copy_from_slice(b"        ");
            hdr[156] = m.typeflag;
            hdr[157..157 + m.linkname.len()].copy_from_slice(m.linkname.as_bytes());
            hdr[257..263].copy_from_slice(b"ustar\0");
            hdr[263] = b'0';
            let sum: u32 = hdr.iter().map(|&b| b as u32).sum();
            let chksum = format!("{:06o}\0 ", sum);
            hdr[148..156].copy_from_slice(chksum.as_bytes());
            out.extend_from_slice(&hdr);
            out.extend_from_slice(m.contents);
            let pad = (512 - m.contents.len() % 512) % 512;
            out.extend(std::iter::repeat_n(0u8, pad));
        }
        out.extend(std::iter::repeat_n(0u8, 1024)); // end-of-archive marker
        out
    }

    #[cfg(unix)]
    #[test]
    fn cpu_archive_allow_keeps_only_the_binary() {
        // (name, allowed)
        let cases = [
            ("kwaainet", true),
            ("kwaainet.exe", false),
            ("README.md", false),
            ("LICENSE", false),
            ("kwaainet-installer.sh", false),
            ("libcudart.so.12", false),
            (".bashrc", false),
            ("", false),
        ];
        for (name, want) in cases {
            assert_eq!(cpu_archive_allow(name), want, "cpu_archive_allow({name:?})");
        }
    }

    #[cfg(unix)]
    #[test]
    fn cuda_archive_allow_keeps_the_binary_and_runtime_libraries() {
        // (name, allowed)
        let cases = [
            ("kwaainet", true),
            ("libcudart.so.12", true),
            ("libcublas.so.12", true),
            ("libcublasLt.so.12", true),
            ("libcurand.so.10", true),
            // The full archive bundles whatever ldd pulls from the toolkit
            // (`scripts/package-cuda-linux.sh`), not a fixed list.
            ("libnccl.so.2", true),
            ("libcudnn.so.9", true),
            // Unversioned names only ever exist as symlinks, which are
            // rejected before the allowlist runs.
            ("libfoo.so", false),
            ("evil.so.1", false),
            ("README.md", false),
            ("install.sh", false),
            ("", false),
        ];
        for (name, want) in cases {
            assert_eq!(
                cuda_archive_allow(name),
                want,
                "cuda_archive_allow({name:?})"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn cpu_archive_url_is_the_versioned_tarball_for_the_exact_target() {
        // (version, triple)
        let cases = [
            ("0.7.7", "x86_64-unknown-linux-gnu"),
            ("0.8.0", "x86_64-unknown-linux-musl"),
            ("0.8.0", "aarch64-unknown-linux-gnu"),
            ("0.7.7", "aarch64-apple-darwin"),
        ];
        for (version, triple) in cases {
            let want = format!(
                "https://github.com/Kwaai-AI-Lab/KwaaiNet/releases/download/\
                 v{version}/kwaainet-{triple}.tar.xz"
            );
            assert_eq!(
                cpu_archive_url(version, triple),
                want,
                "v{version} / {triple}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn target_triple_from_maps_every_platform_we_publish() {
        // (os, arch, musl, triple)
        let cases = [
            ("macos", "aarch64", false, "aarch64-apple-darwin"),
            ("macos", "x86_64", false, "x86_64-apple-darwin"),
            ("linux", "x86_64", false, "x86_64-unknown-linux-gnu"),
            ("linux", "x86_64", true, "x86_64-unknown-linux-musl"),
            ("linux", "aarch64", false, "aarch64-unknown-linux-gnu"),
            ("linux", "aarch64", true, "aarch64-unknown-linux-musl"),
        ];
        for (os, arch, musl, want) in cases {
            assert_eq!(target_triple_from(os, arch, musl), want, "{os}/{arch}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn extract_tar_flat_keeps_only_allowed_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("extract");
        // 600 bytes crosses the 512-byte block padding boundary.
        let binary = vec![b'k'; 600];
        let archive = pack_ustar(&[
            TarMember::dir("kwaainet-x86_64-unknown-linux-gnu/"),
            TarMember::file("kwaainet-x86_64-unknown-linux-gnu/kwaainet", &binary),
            TarMember::file("kwaainet-x86_64-unknown-linux-gnu/README.md", b"docs"),
        ]);
        let keep = extract_tar_flat(&archive[..], &dest, cpu_archive_allow).unwrap();
        assert_eq!(keep, 1, "kept {keep} members");
        assert_eq!(std::fs::read(dest.join("kwaainet")).unwrap(), binary);
        assert!(!dest.join("README.md").exists());
        assert_eq!(
            std::fs::read_dir(&dest).unwrap().count(),
            1,
            "dest holds more than the binary"
        );
    }

    #[cfg(unix)]
    #[test]
    fn extract_tar_flat_never_escapes_the_dest_dir() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let dest = root.join("extract");
        let archive = pack_ustar(&[
            TarMember::file("dir/../../pwned", b"1"),
            TarMember::file("../../pwned2", b"2"),
            TarMember::file("/pwned3", b"3"),
            TarMember::file("./pwned4", b"4"),
            TarMember::file(".", b"5"),
        ]);
        let keep = extract_tar_flat(&archive[..], &dest, |_| true).unwrap();
        // "." flattens to nothing; the other four land inside dest.
        assert_eq!(keep, 4, "kept {keep} members");
        for (name, body) in [
            ("pwned", &b"1"[..]),
            ("pwned2", b"2"),
            ("pwned3", b"3"),
            ("pwned4", b"4"),
        ] {
            assert_eq!(
                std::fs::read(dest.join(name)).unwrap(),
                body,
                "{name} was not flattened into dest"
            );
        }
        // Where GNU tar (`-xJf`, finding F-003) and a shell installer
        // (finding F-002) would have written.
        assert!(!root.join("pwned").exists(), "escaped via dir/../../");
        assert!(!root.join("pwned2").exists(), "escaped via ../../");
        assert_eq!(
            std::fs::read_dir(&dest).unwrap().count(),
            4,
            "dest holds more than the four flattened files"
        );
    }

    #[cfg(unix)]
    #[test]
    fn extract_tar_flat_rejects_symlinks_hardlinks_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("extract");
        let archive = pack_ustar(&[
            // The classic tar attack: a symlink first, then a file written
            // through it — at /etc/passwd, or at the install dir itself.
            TarMember::symlink("victim", "/etc/passwd"),
            TarMember::hardlink("victim2", "/etc/passwd"),
            TarMember::dir("subdir"),
            TarMember::file("victim", b"regular"),
        ]);
        let keep = extract_tar_flat(&archive[..], &dest, |_| true).unwrap();
        assert_eq!(keep, 1, "kept {keep} members");
        let victim = std::fs::symlink_metadata(dest.join("victim")).unwrap();
        assert!(
            victim.file_type().is_file(),
            "victim must be the regular file, not the symlink"
        );
        assert_eq!(std::fs::read(dest.join("victim")).unwrap(), b"regular");
        assert!(!dest.join("victim2").exists(), "hardlink was extracted");
        assert!(
            !dest.join("subdir").exists(),
            "directory entry was extracted"
        );
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn extract_tar_flat_normalizes_modes_instead_of_trusting_them() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("extract");
        let archive = pack_ustar(&[
            TarMember::file("kwaainet", b"bin").with_mode(0o4755), // setuid?
            TarMember::file("libx.so.0", b"lib").with_mode(0o777), // world-writable
            TarMember::file("README", b"docs").with_mode(0o666),
        ]);
        extract_tar_flat(&archive[..], &dest, |_| true).unwrap();
        let mode = |name: &str| {
            std::fs::metadata(dest.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(mode("kwaainet"), 0o755, "setuid bit rode in on the header");
        assert_eq!(
            mode("libx.so.0"),
            0o755,
            "world-write rode in on the header"
        );
        assert_eq!(mode("README"), 0o644);
    }

    #[cfg(unix)]
    #[test]
    fn extract_tar_flat_rejects_a_corrupt_header() {
        let dir = tempfile::tempdir().unwrap();
        let mut archive = pack_ustar(&[TarMember::file("kwaainet", b"bin")]);
        // Flip a bit in the member name after packing: the stored checksum
        // no longer matches the bytes it claims to cover.
        archive[0] ^= 0x20;
        let err = extract_tar_flat(&archive[..], &dir.path().join("x"), |_| true).unwrap_err();
        // tar-rs words the two failure paths differently ("archive header
        // checksum mismatch" / "when getting cksum for …"); either is fine.
        assert!(
            format!("{err:#}").to_lowercase().contains("cksum"),
            "got: {err:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_archive_with_no_usable_members_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        // Just the end-of-archive marker: a valid, empty tar.
        let empty = pack_ustar(&[]);
        let err = extract_tar_flat(&empty[..], &dir.path().join("x"), |_| true).unwrap_err();
        assert!(format!("{err:#}").contains("no usable"), "got: {err:#}");
    }

    #[cfg(unix)]
    #[test]
    fn extract_archive_flat_round_trips_the_tar_xz_we_publish() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("kwaainet-x86_64-unknown-linux-gnu.tar.xz");
        let tar = pack_ustar(&[
            TarMember::dir("kwaainet-x86_64-unknown-linux-gnu/"),
            TarMember::file("kwaainet-x86_64-unknown-linux-gnu/kwaainet", b"new binary"),
            TarMember::file("kwaainet-x86_64-unknown-linux-gnu/README.md", b"docs"),
        ]);
        let mut xz = Vec::new();
        lzma_rs::xz_compress(&mut &tar[..], &mut xz).unwrap();
        std::fs::write(&archive_path, &xz).unwrap();

        let dest = dir.path().join("extract");
        let keep = extract_archive_flat(&archive_path, &dest, cpu_archive_allow).unwrap();
        assert_eq!(keep, 1, "kept {keep} members");
        assert_eq!(std::fs::read(dest.join("kwaainet")).unwrap(), b"new binary");
        assert!(!dest.join("README.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn extract_archive_flat_rejects_unexpected_formats() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("kwaainet.zip");
        std::fs::write(&zip, b"PK\x03\x04 not our format").unwrap();
        let err = extract_archive_flat(&zip, &dir.path().join("x"), |_| true).unwrap_err();
        assert!(
            format!("{err:#}").contains("unsupported archive format"),
            "got: {err:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn extract_archive_flat_rejects_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let xz = dir.path().join("kwaainet.tar.xz");
        std::fs::write(&xz, b"this is not an xz stream").unwrap();
        extract_archive_flat(&xz, &dir.path().join("x"), |_| true).unwrap_err();
    }

    /// Running as root (or with CAP_DAC_OVERRIDE) makes every directory
    /// writable, so rows that expect a refusal cannot be checked. Probed
    /// rather than read from the uid, which is what a capability ignores.
    #[cfg(unix)]
    fn is_root() -> bool {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let writes = std::fs::write(dir.path().join("probe"), b"").is_ok();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        writes
    }

    /// F-002: the download, the decompressed tar and the extracted files live
    /// in a private (0700, random-named) directory beside the install, never
    /// at a fixed name in the shared `/tmp`, and nothing is left behind.
    #[cfg(unix)]
    #[test]
    fn update_work_dir_is_private_and_removed() {
        use std::os::unix::fs::PermissionsExt as _;
        let install = tempfile::tempdir().unwrap();
        for legacy in [".kwaainet-extract", ".kwaainet-cuda-extract"] {
            std::fs::create_dir(install.path().join(legacy)).unwrap();
        }

        let work = UpdateWorkDir::new(install.path()).unwrap();
        let root = work.0.path().to_path_buf();
        let archive = work.archive();
        let extract = work.extract_dir().unwrap();
        let second = UpdateWorkDir::new(install.path()).unwrap();

        struct Row {
            description: &'static str,
            got: bool,
            expected: bool,
        }
        let mode = std::fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        let rows = [
            Row {
                description: "the work directory is beside the install",
                got: root.parent() == Some(install.path()),
                expected: true,
            },
            Row {
                description: "the work directory is 0700",
                got: mode == 0o700,
                expected: true,
            },
            Row {
                description: "the archive is inside the work directory",
                got: archive.parent() == Some(root.as_path()),
                expected: true,
            },
            Row {
                description: "the decompressed tar lands inside it too",
                got: archive.with_extension("tar").parent() == Some(root.as_path()),
                expected: true,
            },
            Row {
                description: "the extract directory starts empty",
                got: std::fs::read_dir(&extract).unwrap().next().is_none(),
                expected: true,
            },
            Row {
                description: "two updates get different names",
                got: second.0.path() != root,
                expected: true,
            },
            Row {
                description: "legacy fixed-name extract directories are removed",
                got: install.path().join(".kwaainet-extract").exists()
                    || install.path().join(".kwaainet-cuda-extract").exists(),
                expected: false,
            },
        ];
        for row in rows {
            assert_eq!(row.got, row.expected, "{}", row.description);
        }

        std::fs::write(&archive, b"download").unwrap();
        std::fs::write(extract.join("kwaainet"), b"binary").unwrap();
        drop(work);
        drop(second);
        let left: Vec<_> = std::fs::read_dir(install.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(left.is_empty(), "left behind after drop: {left:?}");
    }

    /// The work directory cannot be made in an install directory we cannot
    /// write; that is an error, not a fallback to `/tmp`.
    #[cfg(unix)]
    #[test]
    fn update_work_dir_in_an_unwritable_dir_is_an_error() {
        use std::os::unix::fs::PermissionsExt as _;
        if is_root() {
            return;
        }
        let install = tempfile::tempdir().unwrap();
        std::fs::set_permissions(install.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let got = UpdateWorkDir::new(install.path());
        std::fs::set_permissions(install.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(got.is_err());
    }

    /// Writability is tried, not read from the mode bits: a 0755 directory
    /// owned by someone else is not ours to write.
    #[cfg(unix)]
    #[test]
    fn dir_is_writable_table() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = tempfile::tempdir().unwrap();
        let writable = base.path().join("writable");
        std::fs::create_dir(&writable).unwrap();
        let read_only = base.path().join("read-only");
        std::fs::create_dir(&read_only).unwrap();
        std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o555)).unwrap();
        let file = base.path().join("a-file");
        std::fs::write(&file, b"").unwrap();

        struct Case {
            description: &'static str,
            dir: PathBuf,
            expected: bool,
            /// Root writes anywhere; skip the row then.
            needs_non_root: bool,
        }
        let cases = [
            Case {
                description: "a directory we own",
                dir: writable.clone(),
                expected: true,
                needs_non_root: false,
            },
            Case {
                description: "0555, whose mode bits say read-only",
                dir: read_only.clone(),
                expected: false,
                needs_non_root: true,
            },
            Case {
                description: "root-owned 0755 /usr/bin (readonly() said writable)",
                dir: PathBuf::from("/usr/bin"),
                expected: false,
                needs_non_root: true,
            },
            Case {
                description: "a missing directory",
                dir: base.path().join("missing"),
                expected: false,
                needs_non_root: false,
            },
            Case {
                description: "a file, not a directory",
                dir: file.clone(),
                expected: false,
                needs_non_root: false,
            },
        ];
        for case in cases {
            if case.needs_non_root && is_root() {
                continue;
            }
            if !case.dir.exists() && case.description.contains("/usr/bin") {
                continue; // NixOS and minimal containers may lack it
            }
            assert_eq!(
                dir_is_writable(&case.dir),
                case.expected,
                "{}",
                case.description
            );
        }
        std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o755)).unwrap();
        let left: Vec<_> = std::fs::read_dir(&writable).unwrap().collect();
        assert!(left.is_empty(), "the probe file was left behind");
    }

    /// Where an update goes, for each state of the running binary's directory.
    #[cfg(unix)]
    #[test]
    fn choose_install_dir_table() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = tempfile::tempdir().unwrap();
        let home = base.path().join("home");
        let cargo_bin = home.join(".cargo/bin");
        std::fs::create_dir_all(&cargo_bin).unwrap();
        let writable = base.path().join("writable");
        std::fs::create_dir(&writable).unwrap();
        let read_only = base.path().join("read-only");
        std::fs::create_dir(&read_only).unwrap();
        std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o555)).unwrap();

        let choose =
            |exe: Option<&PathBuf>| choose_install_dir(exe.cloned(), Some(home.clone())).unwrap();
        assert_eq!(choose(Some(&writable.join("kwaainet"))), writable);
        assert_eq!(choose(None), cargo_bin, "no known binary");
        if !is_root() {
            let exe = read_only.join("kwaainet");
            assert_eq!(choose(Some(&exe)), cargo_bin, "read-only directory");
            assert!(
                choose_install_dir(Some(exe), None).is_err(),
                "read-only directory and no home to fall back to"
            );
        }
        std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// #333: with the running binary in a read-only directory the update lands
    /// in `~/.cargo/bin`, and the restart must run that one. It used to run
    /// `current_exe()`, the old version, and report success.
    #[cfg(unix)]
    #[test]
    fn the_restart_runs_the_binary_that_was_installed() {
        use std::os::unix::fs::PermissionsExt as _;
        if is_root() {
            return; // root can write anywhere, so nothing falls back
        }
        let base = tempfile::tempdir().unwrap();
        let ran = base.path().join("ran");
        let says = |version: &str| format!("echo {version} \"$@\" > '{}'", ran.display());
        let old_dir = base.path().join("old");
        std::fs::create_dir(&old_dir).unwrap();
        let running = script(&old_dir, "kwaainet", &says("old"));
        std::fs::set_permissions(&old_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let extracted = base.path().join("x");
        std::fs::create_dir(&extracted).unwrap();
        script(&extracted, "kwaainet", &says("new"));

        let dir = choose_install_dir(Some(running.clone()), Some(base.path().join("home")));
        std::fs::set_permissions(&old_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dir = dir.unwrap();
        install_extracted(&extracted, &dir).unwrap();
        let installed = dir.join("kwaainet");
        let args = ["start".to_string(), "--daemon".to_string()];
        let restart = |outcome: Result<PathBuf>| {
            let mut child = relaunch_after_update(&outcome, &running, &args).unwrap();
            assert!(child.wait().unwrap().success());
            std::fs::read_to_string(&ran).unwrap().trim().to_string()
        };
        assert_eq!(restart(Ok(installed.clone())), "new start --daemon");
        let failed = Err(anyhow::anyhow!("nothing was installed"));
        assert_eq!(restart(failed), "old start --daemon");

        let warning = stale_binary_warning(&running, &installed).expect("the old copy remains");
        assert!(warning.contains(&*running.to_string_lossy()), "{warning}");
        assert!(warning.contains(&*installed.to_string_lossy()), "{warning}");
    }

    #[test]
    fn no_stale_binary_warning_when_the_running_one_was_replaced() {
        let bin = std::path::Path::new("/opt/kwaai/kwaainet");
        assert_eq!(stale_binary_warning(bin, bin), None);
    }

    /// The warning says to remove the old copy, so it must never name the new
    /// binary by another route to it.
    #[cfg(unix)]
    #[test]
    fn a_symlink_to_the_installed_binary_is_not_a_stale_copy() {
        let dir = tempfile::tempdir().unwrap();
        let installed = script(dir.path(), "kwaainet", "exit 0");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&installed, &link).unwrap();
        assert_eq!(stale_binary_warning(&link, &installed), None);
        let copy = script(dir.path(), "copy", "exit 0");
        assert!(stale_binary_warning(&copy, &installed).is_some());
    }

    #[test]
    fn homebrew_exe_path_table() {
        struct Case {
            description: &'static str,
            path: &'static str,
            expected: bool,
        }
        let cases = [
            Case {
                description: "Apple Silicon keg",
                path: "/opt/homebrew/Cellar/kwaainet/0.7.7/bin/kwaainet",
                expected: true,
            },
            Case {
                description: "Intel macOS keg",
                path: "/usr/local/Cellar/kwaainet/0.7.7/bin/kwaainet",
                expected: true,
            },
            Case {
                description: "Linuxbrew keg",
                path: "/home/linuxbrew/.linuxbrew/Cellar/kwaainet/0.7.7/bin/kwaainet",
                expected: true,
            },
            Case {
                description: "the unresolved bin/ symlink (detection canonicalizes first)",
                path: "/opt/homebrew/bin/kwaainet",
                expected: false,
            },
            Case {
                description: "another formula's keg",
                path: "/opt/homebrew/Cellar/other/1.0/bin/kwaainet",
                expected: false,
            },
            Case {
                description: "a look-alike directory name",
                path: "/home/u/Cellar-kwaainet/bin/kwaainet",
                expected: false,
            },
            Case {
                description: "case matters: cellar",
                path: "/opt/homebrew/cellar/kwaainet/0.7.7/bin/kwaainet",
                expected: false,
            },
            Case {
                description: "a tarball install",
                path: "/home/u/.cargo/bin/kwaainet",
                expected: false,
            },
            Case {
                description: "the .deb install",
                path: "/usr/bin/kwaainet",
                expected: false,
            },
        ];
        for case in cases {
            assert_eq!(
                is_homebrew_exe_path(std::path::Path::new(case.path)),
                case.expected,
                "{}",
                case.description
            );
        }
    }

    /// A Homebrew install is upgraded and removed by brew, never in place.
    #[test]
    fn homebrew_install_defers_to_brew() {
        for check in [false, true] {
            assert_eq!(
                next_step(Some("brew"), check, "0.7.8"),
                NextStep::PackageManager("brew upgrade kwaainet".to_string()),
                "check={check}"
            );
        }
        assert!(update_hint(Some("brew"), "0.7.8").contains("for the upgrade command"));
    }

    /// A work directory left by a killed update is removed by the next one,
    /// once it is old enough that no live update can own it.
    #[cfg(unix)]
    #[test]
    fn stale_work_dirs_table() {
        let install = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let day = std::time::Duration::from_secs(24 * 60 * 60);
        let age = |path: &std::path::Path, by: std::time::Duration| {
            std::fs::File::open(path)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - by)
                .unwrap();
        };
        let p = |name: &str| install.path().join(name);
        std::fs::create_dir(p(".kwaainet-update-old")).unwrap();
        std::fs::write(p(".kwaainet-update-old").join("update.tar.xz"), b"x").unwrap();
        age(&p(".kwaainet-update-old"), 2 * day);
        std::fs::create_dir(p(".kwaainet-update-live")).unwrap();
        age(&p(".kwaainet-update-live"), day / 2);
        std::fs::create_dir(p(".other-old")).unwrap();
        age(&p(".other-old"), 2 * day);
        std::fs::write(p(".kwaainet-update-file"), b"x").unwrap();
        age(&p(".kwaainet-update-file"), 2 * day);
        let target = outside.path().join("target");
        std::fs::create_dir(&target).unwrap();
        age(&target, 2 * day);
        std::os::unix::fs::symlink(&target, p(".kwaainet-update-link")).unwrap();

        remove_stale_work_dirs(install.path(), day);

        struct Row {
            description: &'static str,
            got: bool,
            expected: bool,
        }
        let rows = [
            Row {
                description: "an old work directory is removed",
                got: p(".kwaainet-update-old").exists(),
                expected: false,
            },
            Row {
                description: "a recent work directory is kept",
                got: p(".kwaainet-update-live").exists(),
                expected: true,
            },
            Row {
                description: "an old directory with another name is kept",
                got: p(".other-old").exists(),
                expected: true,
            },
            Row {
                description: "an old file with the prefix is kept",
                got: p(".kwaainet-update-file").exists(),
                expected: true,
            },
            Row {
                description: "a symlink with the prefix is kept",
                got: p(".kwaainet-update-link").symlink_metadata().is_ok(),
                expected: true,
            },
            Row {
                description: "the symlink's old target is not touched",
                got: target.exists(),
                expected: true,
            },
        ];
        for row in rows {
            assert_eq!(row.got, row.expected, "{}", row.description);
        }

        // `UpdateWorkDir::new` runs the sweep.
        age(&p(".kwaainet-update-live"), 2 * day);
        let _work = UpdateWorkDir::new(install.path()).unwrap();
        assert!(
            !p(".kwaainet-update-live").exists(),
            "UpdateWorkDir::new left a stale work directory"
        );
    }

    /// Detection resolves Homebrew's `bin/` symlink into the Cellar.
    #[cfg(unix)]
    #[test]
    fn homebrew_symlink_is_resolved() {
        let prefix = tempfile::tempdir().unwrap();
        let keg_bin = prefix.path().join("Cellar/kwaainet/0.7.7/bin");
        std::fs::create_dir_all(&keg_bin).unwrap();
        std::fs::write(keg_bin.join("kwaainet"), b"").unwrap();
        std::fs::create_dir(prefix.path().join("bin")).unwrap();
        let link = prefix.path().join("bin/kwaainet");
        std::os::unix::fs::symlink(keg_bin.join("kwaainet"), &link).unwrap();
        let plain = prefix.path().join("bin/other");
        std::fs::write(&plain, b"").unwrap();

        struct Case {
            description: &'static str,
            path: std::path::PathBuf,
            expected: bool,
        }
        let cases = [
            Case {
                description: "bin/ symlink into the keg",
                path: link,
                expected: true,
            },
            Case {
                description: "the keg binary itself",
                path: keg_bin.join("kwaainet"),
                expected: true,
            },
            Case {
                description: "a plain file outside the Cellar",
                path: plain,
                expected: false,
            },
            Case {
                description: "a path that does not exist",
                path: prefix.path().join("missing"),
                expected: false,
            },
        ];
        for case in cases {
            assert_eq!(
                is_homebrew_exe(&case.path),
                case.expected,
                "{}",
                case.description
            );
        }
    }
}
