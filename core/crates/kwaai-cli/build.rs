//! `cfg(mlx)`: the `mlx` feature on Apple Silicon. `cfg(voice)`: the `voice`
//! feature anywhere but musl, which has no C++ runtime for whisper.cpp.
//! Elsewhere each feature is inert, so one feature list (the release's) can
//! serve every target.

fn main() {
    println!("cargo:rustc-check-cfg=cfg(mlx)");
    println!("cargo:rustc-check-cfg=cfg(voice)");
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if std::env::var_os("CARGO_FEATURE_VOICE").is_some() && env != "musl" {
        println!("cargo:rustc-cfg=voice");
    }
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    // Windows gives the main thread 1 MB, and a debug build overflows it at
    // start-up; Linux and macOS give 8 MB.
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os == "windows" && env == "msvc" {
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
    }
    if std::env::var_os("CARGO_FEATURE_MLX").is_some() && os == "macos" && arch == "aarch64" {
        println!("cargo:rustc-cfg=mlx");
        // MLX (built for macOS 14) imports symbols 11–13 lack; weak, so the binary still starts.
        println!("cargo:rustc-link-arg-bins=-Wl,-weak-lc++");
        println!("cargo:rustc-link-arg-bins=-Wl,-weak_framework,Accelerate");
    }
}
