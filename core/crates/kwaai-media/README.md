# kwaai-media

Speech-to-text and text-to-speech engines for KwaaiNet. The library itself does no networking. It runs inside the `kwaainet media serve` child, which the daemon supervises and relays Session media ops to.

| Feature | Engine |
|---|---|
| `stt` | whisper.cpp through `whisper-rs`. Uses whisper.cpp's built-in Silero VAD. |
| `tts` | Kokoro-82M through `any-tts` (candle). No onnxruntime, no espeak. |
| `metal` / `cuda` | GPU support for whichever engines are enabled. |

With no features enabled, the crate is just the model-free logic: VAD hysteresis, sentence splitting, model layout and PCM helpers. kwaai-cli always links it at that level. Its `voice` feature turns on `stt` and `tts`.

## Building with `voice`

CI builds, lints and tests with `voice`. Releases do not enable it yet: the cargo-dist feature list and the CUDA builds leave it out until these are verified:

- the Linux and Windows CUDA builds;
- x86_64 macOS;
- a launch on macOS 11–13 (whisper.cpp has no weak linking to fall back on, as MLX does);
- Windows MSVC beyond `cargo check`.

whisper.cpp is C++ and is built by cmake. Portable builds set one variable; the rest is automatic:

- **`GGML_NATIVE=OFF`.** ggml detects the build machine's CPU by default, which ties the binary to that CPU. In Docker on aarch64 the detection also fails to compile (`vfmaq_f16 … target specific option mismatch`). `whisper-rs-sys` forwards every `GGML_*` environment variable to cmake.
  - On aarch64, add `GGML_CPU_ARM_ARCH=armv8.2-a+fp16+dotprod` to choose a baseline. In a Linux VM this cut transcription time from 1.2 s to 0.8 s compared with the armv8.0 default. Pi 4-class CPUs (armv8.0) would then need their own build.
- **Static libstdc++ on Linux.** `whisper-rs-sys` emits `rustc-link-lib=dylib=stdc++`, which wins over `-static-libstdc++`. This crate's build script puts a directory holding only `libstdc++.a` on the search path, so the binary's dynamic links stay `libgcc_s`, `libm` and `libc`, as without `voice`. If the compiler has no static libstdc++ it warns and links dynamically.

On musl (no C++ runtime) the engines are left out: `stt` and `tts` are inert there, and `voice` builds a node without speech.

On macOS the only extra link is the system `libc++`, which every Mac ships.

### The Lindera dictionary

`any-tts`'s `kokoro` feature depends on `lindera` with `embed-ipadic` forced on, so the `lindera-ipadic` build script downloads a Japanese dictionary from `lindera.dev` (checked by MD5 only) and embeds it. Nothing on our side can switch it off. Set `LINDERA_DICTIONARIES_PATH` to a directory to build it there once and reuse it; CI caches that directory per `lindera-ipadic` version.

What it costs, measured on macOS arm64 (release profile, default features, without `mlx`): the binary is 40.7 MB without `voice` and 79.8 MB with it. 15.8 MB of that 39.1 MB increase is the IPADIC dictionary, embedded byte for byte, for an English-only default voice. Removing it needs an `any-tts` change that makes `embed-ipadic` optional; that belongs with the follow-up that enables `voice` in releases.

## Models

The crate never downloads anything. `models::ModelSet` names the files and where they go. kwaai-cli fetches them into `$KWAAINET_HOME/models/media`, using `kwaainet media models --fetch` or a Session `media_status` request with `fetch_models` set.

Each file is pinned to a commit of its Hugging Face repo and to a SHA-256. A download that hashes differently is deleted before it reaches its place. The pins cover every `ggml-*.bin` in `ggerganov/whisper.cpp` and every Kokoro voice at the pinned commits. A model or voice name outside them still works if its file is placed by hand, but is not fetched.

| Default | Size |
|---|---|
| whisper `base.en` | 148 MB |
| Silero VAD | 0.9 MB |
| Kokoro-82M weights | 327 MB |
| `af_heart` voice | 0.5 MB |

## Tests

`cargo test -p kwaai-media` runs the model-free tests.

The round-trip test, where TTS speaks and STT hears it back, needs the models:

```sh
KWAAI_MEDIA_MODELS=$KWAAINET_HOME/models/media \
  cargo test --release -p kwaai-media --features stt,tts,metal -- --ignored
```
