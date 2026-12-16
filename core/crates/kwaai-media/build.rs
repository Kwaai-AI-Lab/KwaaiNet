//! `cfg(stt_engine)` / `cfg(tts_engine)`: the feature, on a target that has the
//! engine (not musl). On Linux glibc, libstdc++ for whisper.cpp links statically.

fn main() {
    println!("cargo:rustc-check-cfg=cfg(stt_engine, tts_engine)");
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if env == "musl" {
        return;
    }
    if std::env::var_os("CARGO_FEATURE_TTS").is_some() {
        println!("cargo:rustc-cfg=tts_engine");
    }
    if std::env::var_os("CARGO_FEATURE_STT").is_none() {
        return;
    }
    println!("cargo:rustc-cfg=stt_engine");
    if os == "linux" && env == "gnu" {
        static_libstdcxx();
    }
}

/// whisper-rs-sys asks for `dylib=stdc++`. A search directory holding only
/// `libstdc++.a` makes the linker take the archive, so the binary keeps
/// linking only libc, libm and libgcc_s.
#[cfg(unix)]
fn static_libstdcxx() {
    let cxx = std::env::var("CXX").unwrap_or_else(|_| "g++".into());
    let Ok(out) = std::process::Command::new(&cxx)
        .arg("-print-file-name=libstdc++.a")
        .output()
    else {
        println!("cargo:warning=no {cxx}: libstdc++ links dynamically");
        return;
    };
    let archive = std::path::PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    // A bare name back means the compiler has no static libstdc++.
    if !archive.is_absolute() || !archive.exists() {
        println!("cargo:warning=no static libstdc++ found: it links dynamically");
        return;
    }
    let dir = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("static-cxx");
    let _ = std::fs::create_dir_all(&dir);
    let link = dir.join("libstdc++.a");
    let _ = std::fs::remove_file(&link);
    if std::os::unix::fs::symlink(&archive, &link).is_ok() {
        println!("cargo:rustc-link-search=native={}", dir.display());
    }
}

#[cfg(not(unix))]
fn static_libstdcxx() {}
