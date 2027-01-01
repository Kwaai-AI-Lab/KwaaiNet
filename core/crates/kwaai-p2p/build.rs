//! With the `grpc` feature, compile proto/network.proto into server and
//! client stubs. Without it, nothing: this crate then carries no tonic.
//!
//! A developer without a system protoc still gets a working build: if protoc
//! isn't on PATH, a pinned release is downloaded into OUT_DIR/protoc (the same
//! arrangement as kwaai-rpc's build script).

#[cfg(feature = "grpc")]
use std::env;
#[cfg(feature = "grpc")]
use std::path::{Path, PathBuf};
#[cfg(feature = "grpc")]
use std::process::Command;

#[cfg(feature = "grpc")]
fn ensure_protoc(out_dir: &Path) {
    if Command::new("protoc").arg("--version").output().is_ok() {
        return;
    }

    let (platform, archive_ext) = if cfg!(target_os = "windows") {
        ("win64", "zip")
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            ("osx-aarch_64", "zip")
        } else {
            ("osx-x86_64", "zip")
        }
    } else if cfg!(target_os = "linux") {
        if cfg!(target_arch = "aarch64") {
            ("linux-aarch_64", "zip")
        } else {
            ("linux-x86_64", "zip")
        }
    } else {
        panic!(
            "kwaai-p2p build: unsupported platform for automatic protoc download. \
             Install protoc manually and re-run cargo build."
        );
    };

    let protoc_dir = out_dir.join("protoc");
    let protoc_bin = if cfg!(windows) {
        protoc_dir.join("bin").join("protoc.exe")
    } else {
        protoc_dir.join("bin").join("protoc")
    };

    if !protoc_bin.exists() {
        // Start clean: without protoc, whatever is here is a failed extraction,
        // and Windows' ZipFile extraction refuses to overwrite it.
        let _ = std::fs::remove_dir_all(&protoc_dir);
        std::fs::create_dir_all(&protoc_dir).expect("create protoc dir");

        let version = "28.3";
        let url = format!(
            "https://github.com/protocolbuffers/protobuf/releases/download/v{}/protoc-{}-{}.{}",
            version, version, platform, archive_ext
        );
        let archive_path = protoc_dir.join(format!("protoc.{}", archive_ext));

        let download_ok = if cfg!(windows) {
            let cmd = format!(
                "Invoke-WebRequest -Uri '{}' -OutFile '{}'",
                url,
                archive_path.display()
            );
            Command::new("powershell")
                .args(["-Command", &cmd])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        } else {
            Command::new("curl")
                .args(["-L", "-o"])
                .arg(&archive_path)
                .arg(&url)
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        };
        if !download_ok {
            panic!("kwaai-p2p build: failed to download protoc from {}", url);
        }

        let extract_ok = if cfg!(windows) {
            // Workaround: not Expand-Archive. Under a pwsh 7.6.10 parent, 5.1 loads
            // PS7's Archive 1.2.7, which throws yet exits 0. ZipFile loads no module.
            let cmd = format!(
                "Add-Type -AssemblyName System.IO.Compression.FileSystem; \
                 [System.IO.Compression.ZipFile]::ExtractToDirectory('{}', '{}')",
                archive_path.display(),
                protoc_dir.display()
            );
            Command::new("powershell")
                .args(["-Command", &cmd])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        } else {
            Command::new("unzip")
                .args(["-o", "-q"])
                .arg(&archive_path)
                .arg("-d")
                .arg(&protoc_dir)
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        };
        // An extractor can exit 0 without writing anything, so check the result.
        if !extract_ok || !protoc_bin.exists() {
            panic!(
                "kwaai-p2p build: failed to extract protoc archive (expected {})",
                protoc_bin.display()
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(&protoc_bin) {
                let mut perms = meta.permissions();
                perms.set_mode(0o755);
                let _ = std::fs::set_permissions(&protoc_bin, perms);
            }
        }
    }

    env::set_var("PROTOC", &protoc_bin);
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "grpc")]
    {
        println!("cargo:rerun-if-changed=proto/network.proto");
        let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
        ensure_protoc(&out_dir);

        let manifest_dir =
            PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
        let proto_dir = manifest_dir.join("proto");
        tonic_build::configure()
            .build_server(true)
            .build_client(true)
            // No `NetworkClient::connect(endpoint)`: it would clash with the
            // `Connect` rpc, and a client gets its channel (socket and token)
            // from kwaai-rpc, never by dialling an endpoint itself.
            .build_transport(false)
            .compile_protos(&[proto_dir.join("network.proto")], &[proto_dir])
            .expect("compile network.proto");
    }
}
