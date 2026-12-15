# kwaai-media

Speech-to-text and text-to-speech engines for KwaaiNet. The library itself does no networking. It runs inside the `kwaainet media serve` child, which the daemon supervises and relays Session media ops to.

| Feature | Engine |
|---|---|
| `stt` | whisper.cpp through `whisper-rs`. Uses whisper.cpp's built-in Silero VAD. |
| `tts` | Kokoro-82M through `any-tts` (candle). No onnxruntime, no espeak. |
| `metal` / `cuda` | GPU support for whichever engines are enabled. |

With no features enabled, the crate is just the model-free logic: VAD hysteresis, sentence splitting, model layout and PCM helpers. kwaai-cli always links it at that level. Its `voice` feature turns on `stt` and `tts`.

## Release builds with `voice`

whisper.cpp is C++ and is built by cmake. Release builds need two settings:

- **`GGML_NATIVE=OFF`.** ggml detects the build machine's CPU by default, which ties the binary to that CPU. In Docker on aarch64 the detection also fails to compile (`vfmaq_f16 … target specific option mismatch`). `whisper-rs-sys` forwards every `GGML_*` environment variable to cmake.
  - On aarch64, add `GGML_CPU_ARM_ARCH=armv8.2-a+fp16+dotprod` to choose a baseline. In a Linux VM this cut transcription time from 1.2 s to 0.8 s compared with the armv8.0 default. Pi 4-class CPUs (armv8.0) would then need their own build.
- **Static libstdc++ on Linux.** `whisper-rs-sys` emits `rustc-link-lib=dylib=stdc++`, which wins over `-static-libstdc++`. To keep the binary's dynamic links to `libgcc_s`, `libm` and `libc`, as without `voice`, put a directory holding only `libstdc++.a` first on the search path:

  ```sh
  mkdir -p /tmp/static-cxx
  ln -sf "$(g++ -print-file-name=libstdc++.a)" /tmp/static-cxx/
  RUSTFLAGS="-L native=/tmp/static-cxx" cargo build --release -p kwaainet --features voice
  ```

On macOS the only extra link is the system `libc++`, which every Mac ships.

## Models

The crate never downloads anything. `models::ModelSet` names the files and where they go. kwaai-cli fetches them into `$KWAAINET_HOME/models/media`, using `kwaainet media models --fetch` or a Session `media_status` request with `fetch_models` set.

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
