# kwaai-platform — Claude Code Instructions

## Project scope

kwaai-platform owns the CLI binary (`kwaainet`), summit-server, release distribution
(cargo-dist), and auto-update infrastructure. It is the integration layer that dispatches all
subcommands — it does not implement domain logic, only wires crates together.

## Crate ownership

| Crate | Path | Description |
|-------|------|-------------|
| `kwaainet` | `core/crates/kwaainet/` | Binary: starts the right program, and creates and connects the domains |
| `kwaai-cli` | `core/crates/kwaai-cli/` | Library: turns a typed command into calls and prints the result |
| `kwaai-config` | `core/crates/kwaai-config/` | Reads, checks and edits config.yaml; depends on no other KwaaiNet crate |
| `kwaai-daemon` | `core/crates/kwaai-daemon/` | Runs the node as a background process: start, stop, reload, update, and its worker processes; depends on no KwaaiNet crate but kwaai-config |
| `summit-server` | `core/crates/summit-server/` | Summit coordination server |

Start-up in `core/crates/kwaainet/src/`:
- `main.rs` — runtime, logging, and which program runs: `run-node` runs the node here, every other command goes to `kwaai_cli::commands::run`
- `node.rs`, `node_native.rs` — the node itself (`run_node()`): creates the `kwaai_daemon::Control`, serves its `Daemon` service beside `Session`, and runs the event loop where SIGHUP, `Daemon.ReloadConfig` and `Daemon.Shutdown` land

Primary CLI files in `core/crates/kwaai-cli/src/`:
- `lib.rs` — `mod` declarations
- `commands.rs` — the body of each command; `start` in the foreground calls the `RunNode` start-up passes in
- `cli.rs` — clap `Command` enum + `Args` structs for all subcommands
- `config_ext.rs` — config helpers that need other crates (IPv6 mode for kwaai-p2p, block counts, KB entries, map announce state)
- `crate::config` is a re-export of the `kwaai-config` crate: `KwaaiNetConfig` (YAML at `~/.kwaainet/config.yaml`), comment-preserving edits (`edit`, `ops`), `migrate`, restart/live key groups (`keys`) and the daemon's config store (`store`)
- `display.rs` — `print_box_header`, `print_success`, `print_error`, `print_info`, `print_warning`, `print_separator`
- `workers.rs` — the worker list the supervisor runs (`NodeWorkers`: `shard serve`, `storage serve`) and the decisions behind it; a new worker is one more entry
- `node_control.rs` — the commands' side of the `Daemon` service: `stop`, `status` and reload-after-edit
- `daemon`, `service`, `supervisor`, `updater` — re-exports of `kwaai-daemon`'s modules, under their old paths

`kwaai-daemon` in `core/crates/kwaai-daemon/src/`:
- `daemon.rs` — PID file, instance lock, start flags record, stopping the node
- `start_args.rs` — `StartOverrides`, the one-off `start` / `run-node` flags
- `supervisor.rs` — runs the worker list: retries, per-worker state, start/stop on reload
- `control.rs` — `DaemonApi` (plain types) and `Control`, its implementation; the one reload SIGHUP and `ReloadConfig` share
- `grpc.rs`, `proto/daemon.proto` — the `Daemon` service adapter (`Ping`, `Status`, `Shutdown`, `ReloadConfig`)
- `service.rs` — auto-start service management (launchd / systemd / Windows service)
- `updater.rs`, `auto_update.rs` — self-update: release lookup, download, binary swap; the node's background updates and respawn

## Build & release

```bash
# Build the CLI binary
cd core && cargo build -p kwaainet --release

# Install + codesign (macOS 26+)
cp core/target/release/kwaainet ~/.cargo/bin/kwaainet
codesign -s - --force ~/.cargo/bin/kwaainet

# Full workspace test
cd core && cargo test

# Release (cargo-dist) — run in CI, not manually
cargo dist build
```

## Release distribution (cargo-dist 0.31.0)

- Config: `core/Cargo.toml` `[workspace.metadata.dist]`
- Targets: aarch64/x86_64 apple-darwin, x86_64/aarch64 linux-gnu, x86_64-pc-windows-msvc
- Installers: shell + PowerShell + Homebrew tap (Kwaai-AI-Lab/homebrew-tap)
- `HOMEBREW_TAP_TOKEN` secret required on repo
- Shell installer patched for NVIDIA detection in `build-global-artifacts`

**Tag trigger pattern**: `v[0-9]*.[0-9]*.[0-9]*` — supports two-digit patch (v0.1.10+)

**Critical**: multi-line `python3 -c "..."` with zero-indented lines inside YAML block scalar causes
silent tag-event failures. Always write python3 patches as one-liners in release.yml.

## Adding a new subcommand

1. Add `XArgs` + `XAction` to `cli.rs`
2. Create handler module `x_cmd.rs` with `pub async fn run(args: XArgs) -> Result<()>`
3. Add `pub mod x_cmd;` to `kwaai-cli/src/lib.rs`
4. Add dispatch arm in the `match` in `commands.rs` → `run`
5. Follow the `identity.rs` pattern for module structure

## Key source files

| File | Description |
|------|-------------|
| `kwaainet/src/main.rs` | Start-up: runtime, logging, which program runs |
| `kwaai-cli/src/commands.rs` | Each command's body |
| `kwaai-cli/src/cli.rs` | All clap Args/Command structs |
| `kwaai-config/src/lib.rs` | `KwaaiNetConfig`, load / save |
| `kwaai-config/src/ops.rs` | `config get/set/check/replace` and their JSON |
| `kwaai-config/src/store.rs` | The running node's one checked copy; SIGHUP / `ReloadConfig` reload |
| `kwaai-cli/src/display.rs` | All terminal output helpers |
| `kwaai-daemon/src/supervisor.rs` | The node's workers |
| `kwaai-daemon/src/control.rs` | The `Daemon` service's interface and implementation |
| `kwaai-daemon/src/service.rs` | Daemon / service management |
| `kwaai-daemon/src/updater.rs` | Self-update |
| `.github/workflows/release.yml` | cargo-dist release pipeline |

## Config fields pattern

```rust
#[serde(default)]
pub field: Option<T>,
// + skip_serializing_if = "Option::is_none"
```

## Do not

- Do not add business logic to `main.rs` — it dispatches only
- Do not skip `codesign` after build on macOS 26+ — Gatekeeper will kill the binary
- Do not use `--no-verify` to skip git hooks
- Do not force-push to main

## Full project context

`projects/kwaai-platform/` — requirements, design docs, roadmap, TODO
