# Changelog

## Status of this file

**This file stopped being maintained after v0.3.7 (2026-03-04).** The project has shipped
188 tagged releases since, up to v0.6.8, none of them recorded here. Anyone reading down
from the top would take a March 2026 release as current.

Until per-release notes resume, the accurate sources are:

- **[Releases](https://github.com/Kwaai-AI-Lab/KwaaiNet/releases)** — every tag, with
  install instructions and assets.
- **`git log --oneline v0.3.7..HEAD`** — the actual change history. Commit subjects follow
  `type(scope): summary` and reference their PR.
- **[projects/*/plans/](../projects)** — design and outcome documents for the larger pieces
  of work.

The entries below are retained as the historical record up to v0.3.7. They are accurate for
their releases and have not been edited.

---

## [Unreleased]

### Removed

- The Go `p2pd` daemon. Every node runs the in-process rust-libp2p stack, which has
  been the default since v0.6.0; the child process, its build hook and its release
  plumbing are gone.
- Go is no longer a build dependency of KwaaiNet.
- Release archives and the generated installers no longer ship a `p2pd` binary beside
  `kwaainet`. An upgraded install keeps the old file; delete it by hand. `kwaainet
  uninstall` no longer removes a `p2pd` it finds beside `kwaainet`, which could be
  someone else's.
- `kwaainet setup --get-deps`, a hidden no-op since the Go daemon went.
- `kwaainet monitor stats` and `kwaainet monitor alert`: nothing wrote the statistics
  they printed, and nothing read the alert settings they saved.
- `kwaainet vpk shard`, `kwaainet vpk resolve`, `kwaainet storage start` and `kwaainet
  storage stop`, which only printed text. `kwaainet start` / `stop` run the storage API.
- The control socket's DISCONNECT, DHT, PUBSUB and CONNMANAGER verbs, which now answer
  `not supported`. The socket is a private protocol for the node's `shard serve` and
  `storage serve` workers; everything else talks to the node over gRPC.

### Changed

- `native_p2p` in `config.yaml` is ignored; setting it to `false` logs a warning and the
  node starts natively anyway. `kwaainet config set native_p2p` is rejected.
- `kwaainet health-status` reports the running node's health from its gRPC `Status` —
  uptime, shard readiness, peers, bootstrap reachability, CPU and memory — and whether
  health monitoring is enabled. It used to read a status file nothing wrote, so it always
  said the data was not available. With no node running it fails with a non-zero exit.
- `kwaainet identity show` and `kwaainet identity list-vcs` report the identity the node
  uses. While a node is running, that is the PeerId the node itself reports, so a
  foreground `start --identity-key` counts too. Otherwise it is `identity_key` from config
  or the default key. Neither command creates a key, config file, `run/` or `logs/`
  directory, or credentials directory any more.
- `KWAAINET_SOCKET` is honoured on every platform. On Windows the workers dialled
  `127.0.0.1:5005` whatever it said, so a second node could reach the wrong socket.

The historical record up to v0.3.7 follows.

---

## [Unreleased]

### Added
- **IPv6 support**, behind a new `ipv6: auto | true | false` config key (default `auto`). `auto` binds `/ip6/::` when the host has an IPv6 loopback and runs IPv4-only otherwise; `true` makes a missing v6 stack or a refused bind a startup error, so a dual-stack deployment cannot silently come up serving half the network; `false` opens no v6 listener and drops v6 addresses from the dial and announce sets. Also a cargo feature, on by default in `kwaai-p2p` and `kwaainet` — compiled out, the key still parses and reads as `false`.
- `is_routable_v6` / `is_globally_routable_v6` mirror the IPv4 classifiers. The transition ranges (Teredo, 6to4, ORCHID) are never announceable; unique-local `fc00::/7` and the documentation and benchmarking prefixes follow `only_global_ips`, as RFC2544 and RFC5737 do on the IPv4 side. IPv4-mapped addresses are classified as the IPv4 address they carry.
- A `only_global_ips` config key (default `true`), wired through to the daemon's address policy and to AutoNAT's `only_global_ips`. Set `false` only on a network deliberately built on IANA-reserved space.
- `SelfStatus.ipv6` on the gRPC network snapshot (`"off"`, `"active"` or `"unavailable"`), so a v6 bind the host refused is visible rather than merely absent. `kwaainet p2p info` prints the configured mode.

### Changed
- **IANA-reserved address space is rejected by default.** RFC2544 `198.18/15`, the RFC5737 documentation ranges and IPv6 unique-local were previously announceable on every node because the internal `only_global_ips` switch defaulted off and was not reachable from config. A deployment that relies on such addresses must now set `only_global_ips: false`.
- The node's own local servers — the gRPC control port, the OpenAI-compatible HTTP APIs and the storage health endpoint — now bind IPv6 alongside IPv4 on the same port. A client whose `localhost` resolves to `::1` first, which is the default on Windows and most modern Linux distributions, previously got connection refused from a daemon that was running.
- A v6 `public_ip` is announced as `/ip6/…` instead of being formatted into an `/ip4/` multiaddr that does not parse, which left a correctly configured node announcing nothing.
- `port_in_use` probes both address families, so the "already running" message is not defeated by a squatter holding only the v6 half.
- `kwaai-p2p`: `is_announceable` now applies the strict (`only_global_ips: true`) tier, with no signature change — a caller outside this repo that relied on it admitting reserved space should switch to `is_announceable_with(addr, false)`.

### Fixed
- **The Windows installer installs the CUDA build on an NVIDIA machine.** `scripts/patch-installer-cuda-ps1.sh` was written but never called by the release workflow — only its shell counterpart was — so every published `kwaainet-installer.ps1` since the script was added has had no GPU detection at all, and every Windows GPU machine installed the CPU build. The workflow now patches both installers, and a missing installer fails the release instead of warning.
- The Windows installer takes the `-cuda-full` archive when the machine has no CUDA runtime. The lean `-cuda` archive is the binary alone; installed on a machine without `cublas64_12.dll` the GPU binary died at startup with `0xC0000135` before printing anything. The choice now mirrors `install_update()` in `updater.rs`: lean when a runtime is already resolvable, full otherwise.
- Both installer patch scripts fail the release when an injection does not land. `sed -i` exits 0 when it matches nothing, so a marker that stopped matching after a cargo-dist upgrade would have shipped a CPU-only installer in silence — the failure mode that hid the first bug above.
- **Auto-update no longer fails silently.** A release check that could not reach GitHub logged nothing at any level and cached nothing, so the node looked exactly like one with auto-update off. It now logs a warning with the full error, and check or install failures back off (15 min, doubling, capped at 6 h) instead of retrying every announce tick.
- The update download streams to disk under a stall timeout. It used a 120 s whole-request deadline with the body held in RAM, which the 970 MB Windows `cuda-full` archive cannot meet below ~68 Mbit/s: an NVIDIA Windows node re-downloaded it every ~5 min and never upgraded. The download also runs off the node's event loop.
- The release check and download trust the OS certificate store as well as the bundled roots, so TLS inspection no longer breaks them.
- A GitHub rate-limit response is reported as HTTP 403 instead of `missing field tag_name`.
- **A node that is not going to update itself says so at startup.** The gates — a packaged install, `KWAAINET_NO_AUTO_UPDATE` in the environment, `contribute.auto_update: false`, a config that will not parse, a 1.0+ build — all returned silently, so a disabled node was indistinguishable from an up-to-date one. Each now logs which gate stopped it, as a warning when nobody chose it (an unreadable config).
- `config.yaml` saved with a UTF-8 BOM (PowerShell 5.1 `Set-Content -Encoding utf8`, Notepad) parses; it used to stop the node starting with "more than one document".

## [v0.3.7] - 2026-03-04

### Fixed
- **Gap filling never errors on full coverage** — `shard serve --auto` previously crashed with "all blocks already served" when joining a healthy network. It now joins the least-covered block window as a redundant node instead.
- **Self-exclusion in gap detection** — stale DHT entries for our old block range (TTL up to 360 s) no longer falsely mark blocks as covered after a rebalance restart.
- **Thundering herd prevention** — rebalance timer now starts with a 0–60 s jitter derived from the node's peer ID, spreading simultaneous check-and-move storms across the fleet.
- **Deterministic test peers** — `fake_peer(n)` in unit tests now produces a stable, distinct `PeerId` for each `n` via a seeded Ed25519 keypair.

### Internal
- New pure function `rebalancer::pick_gap_from_chain()` extracts all gap-selection logic so it is unit-testable without a live daemon. 9 rebalancer unit tests total (was 5).

## [v0.3.6] - 2026-03-04

### Fixed
- Throughput cache lookup falls back to single-entry when the model key in the cache doesn't match exactly.
- `discover_chain` now counts legacy nodes that omit the `peer_id` field in their DHT announcement.
- CI: fixed crates.io publish order and workspace dependency versioning.
- CI: fixed already-published skip pattern for crates.io v2 error message.
- CI: fixed `kwaai-cli` → `kwaainet` package name in publish list.

## [v0.3.5] - 2026-03-04

### Fixed
- Throughput is refreshed from the benchmark cache on every DHT re-announce (was stale after restarts).
- `kwaainet update` now always does a live version check, bypassing the 24-hour cache.

## [v0.3.4] - 2026-03-03

### Changed
- `shard serve` is now map-first: the node registers its RPC handler and appears on the map immediately while the model loads in the background. Requests during warmup receive a structured "warming up" error.
- Lazy weight loading — only the safetensors shards needed for the assigned block range are loaded.

### Fixed
- All nodes were picking block 0 due to an incorrect DHT prefix fallback.
- `shard status` now always shows the effective DHT prefix.

## [v0.3.3] - 2026-03-03

### Added
- Update hint shown after each command when a newer version is available.

### Fixed
- CI: `publish-crates` is non-blocking (`continue-on-error`).

## [v0.3.2] - 2026-03-03

### Added
- Dynamic block rebalancing (`shard serve --auto-rebalance`): nodes periodically check DHT coverage and move to fill gaps when their current range has sufficient redundancy.

### Fixed
- FP16/fullFP16 SIMD enabled for `aarch64-linux-gnu` builds.
- Local in-process inference, chat template handling, and KV-cache TTL.
- Vendor OpenSSL for musl targets to fix cross-compilation.
- Use MUSL targets + rustls to fix glibc/libssl install failures.
- Extended regular expressions (PCRE not supported on macOS).
- Go Linux aarch64 daemon build.

## [v0.3.1] - 2026-03-02

### Added
- `kwaainet update` installs the new release automatically (not just checks).

### Changed
- Summit server: polished help text, error messages, and exit codes.

### Fixed
- `shard --help` now renders the long description correctly.
- All clippy warnings resolved across the workspace.

## [v0.3.0] - 2026-03-01

### Added
- Distributed block sharding (`kwaainet shard serve/run/chain`) — Petals-style transformer block serving over libp2p.
- OpenAI-compatible shard API (`kwaainet shard api`) — streaming SSE + non-streaming HTTP endpoints.
- Sampling parameters: `--temperature`, `--top-p`, `--top-k`.
- `kwaainet shard download` — downloads HuggingFace SafeTensors snapshots directly (no `huggingface-cli` required).
- cargo-dist release pipeline: shell/PowerShell/Homebrew installers for macOS, Linux, and Windows.
- p2pd bundled inside platform archives and patched into installer scripts.
- `kwaainet setup --get-deps` as a fallback to fetch p2pd post-install.
