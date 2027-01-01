# Release signing (F-001): plan

**Status:** drafted 2026-12-20, not started. **Owner of the key:** Reza.
**Updater side:** offered to @randomizedcoder on #388, not yet accepted.

## Why

TLS to github.com is the only integrity check on what `kwaainet update` and the
auto-updater install. Whoever can present a certificate the updater trusts can
replace the binary every auto-updating node runs. The updater trusts the OS root
store (#234), so that set includes TLS-inspecting proxies and anything that installs a root.

#388 tried to fix this by narrowing the roots, and was closed in favour of this
plan. Narrowing the roots re-breaks updates behind antivirus HTTPS scanning (the
field reports #234 fixed), and it still leaves TLS as the integrity check.
Signing removes TLS from the integrity question altogether. An interceptor can
delay an update but cannot change one, so the OS roots can stay.

Related open PRs: #382 (in-process extraction; the verify step goes in front of
it), #333 (restart path).

## Decisions (2026-12-20)

- **Format:** minisign (Ed25519).
  - CI signs with the `minisign` CLI.
  - The updater verifies with the `minisign-verify` crate: pure Rust, no dependencies, so musl and Windows builds are unaffected.
  - Rejected: Sigstore/cosign and GitHub attestations. Verifying those in-binary is heavy and online-dependent, and our threat is interception, not a compromised build.
- **What is signed:** one `SHA256SUMS` per release, listing every asset and its SHA-256 in `sha256sum` format. Its first line is `# kwaainet version 0.7.8`: the bare version, with no `v`, compared as is. Because that line is part of the file, the version is covered by the signature. To check the file by hand: `grep -v '^#' SHA256SUMS | sha256sum -c`.
  - The signature is `SHA256SUMS.minisig`.
  - The file is signed **once per release and never re-signed**, so a node can never fetch a new manifest alongside an old signature.
  - The existing per-asset `.sha256` sidecars stay for humans but prove nothing.
- **Keys:** two, and both public keys are compiled into the binary.
  - **Primary:** generated offline and kept encrypted.
    - It and its password are two secrets of a GitHub Actions environment named `release`.
    - That environment requires Reza's approval for every run, and may deploy only from tags matching `v*`. Without the tag restriction, someone with write access could run a modified workflow from their own branch, and the approval prompt shows a job name, not the code.
    - Never on a developer machine. Never shared with contributors.
  - **Backup:** generated offline at the same ceremony.
    - Kept offline only, by Reza, in two separate places.
    - Used only to recover from losing or leaking the primary.
    - Without a second built-in key, a lost primary strands every auto-updating node until it is reinstalled by hand.
- **One key signs releases and release candidates.** It's safe because the updater refuses a prerelease version unless it is itself a prerelease build (see the updater side). Without that rule, a signed `v0.x.y-rc1` would be a validly signed "newer" build that an interceptor could hand to every release node.
- **No bypass switch.** A failed verification aborts the update. There is no env var or config setting to skip it.
- **OS roots stay** (#234 behaviour unchanged).

## How releases get signed

The release becomes public at `host` (`gh release create`), but assets keep arriving after it:
- `upload-cuda-to-release` needs `host`, runs with `continue-on-error`, and lands about 90 minutes later;
- `upload-packages-to-release` (`.deb`, non-blocking).

So a signature taken at `host` would not cover everything.

**A separate reusable workflow, `.github/workflows/sign-release.yml`.** It is not a job inside `release.yml`. `release.yml` already has a `workflow_dispatch` trigger, but its `plan` job ignores the `tag` input and uses `github.ref_name`. Dispatching `release.yml` would therefore re-run the whole release against a branch name.

`sign-release.yml` takes **`tag` and `run_id` as explicit inputs**, and has two triggers:
- **`workflow_call`** from the last job of `release.yml`. That job needs `host`, `upload-cuda-to-release` and `upload-packages-to-release`, with `if: always() && needs.host.result == 'success'`, so a CUDA or package failure doesn't block signing what did ship. It passes `needs.plan.outputs.tag` and `github.run_id`.
- **`workflow_dispatch`**, only to finish a signing that failed or wasn't approved in time. It has the same two inputs, and must run within the CUDA artifacts' 3-day retention (`retention-days: 3` on `cuda-archive-*`).

The job runs in `environment: release`, so Reza approves it once per release. Its steps:
1. Download the **workflow run's own artifacts** (`artifacts-*`, `cuda-archive-*`, `packages-*`, via `actions/download-artifact` with `run-id`). The manifest is built from these: what CI built, not whatever is on the release at signing time.
2. Download the release's assets with `gh release download "$TAG"`, and **fail if any of them is missing from the artifacts or differs from them.** This catches an asset swapped on the public release before signing. Without the check, Reza's approval would bless the swap.
3. Write `SHA256SUMS` with the header line, then sign it with `minisign -S`.
4. Upload it with `gh release upload SHA256SUMS SHA256SUMS.minisig`, **without `--clobber`**. The upload fails if a manifest already exists, so a release can't be re-signed by accident.

Until the job finishes, the release is public but unsigned. Normally that lasts about 90 minutes (the CUDA upload) plus however long approval takes; see the updater's Defer rule. **If Reza can't approve** for a while, the fleet waits: updates are deferred, not broken.

## Updater side (`core/crates/kwaai-cli/src/updater.rs`)

Built on #382's flow: download, then **verify**, then extract, `binary_starts`, install.

1. Download `SHA256SUMS` and `SHA256SUMS.minisig` from the **versioned** tag URL (`releases/download/v{version}/…`, never `latest/`).
2. Verify the signature against the built-in public keys, primary then backup.
3. Parse the header line. Its version must equal the version being installed (both without the `v`), and that version must be newer than `CURRENT_VERSION` (`is_newer`). This refuses a validly signed older release, so nodes can't be rolled back to a vulnerable version.
4. **If the version has a prerelease part** (`-rc1`, `-dev`), refuse it unless `CURRENT_VERSION` also has one.
5. Look up the archive's line **by the asset name the updater chose**, not by the download's response URL (GitHub redirects downloads to another host) and not by the local file name (Windows downloads into a fixed `kwaainet-update.zip`). The names are `kwaainet-{triple}.tar.xz`, `…-msvc.zip`, `…-msvc-cuda.zip`, `…-msvc-cuda-full.zip`, `…-gnu-cuda-lean.tar.xz` and `…-gnu-cuda.tar.xz`. Hash the downloaded file and require an exact match against that line. A missing line is a Refuse. **Never accept a match by hash alone**: then any signed asset could be served as any other.
6. Only then extract.

**`install_update` gains a typed outcome:** `Result<Outcome>`, where `Outcome` is `Installed` or `Deferred`. Today `node.rs → maybe_auto_update` arms `UpdateBackoff` (15 minutes, doubling to 6 hours) on *any* `Err` from `install_update`. If Defer were an error, every node would back off for hours during each release's unsigned window.

**Outcomes:**
- **Defer:** the release has no `SHA256SUMS` / `.minisig` yet (HTTP 404). Return `Deferred`. Don't arm the backoff, and leave the version-check cache alone; the next tick tries again.
  - Log at INFO while the release is less than 24 hours old (by the release's `published_at`).
  - After that, log at WARN. A release that stays unsigned for a day means either signing failed or someone is blocking the manifest, and either way it shouldn't be invisible.
- **Refuse:** bad signature, version mismatch, downgrade, an unwanted prerelease, a hash mismatch or a missing line. Return `Err`, log at WARN with the reason, and let `UpdateBackoff` work as it does today. Never install.

**Variant fallbacks:**
- **CUDA on Linux** tries lean, then full. Fall through only on a 404 (variant not published). A hash mismatch is a Refuse and does **not** fall through to full.
- **Windows** picks the CUDA zip with a `HEAD` request and falls back to the CPU zip if that fails. An interceptor can force that fallback. Both zips are signed, so the worst it can do is downgrade a GPU node to the CPU build, not compromise it. Accepted, and noted here so nobody mistakes it for a hole later.

Applies to every path that goes through `install_update`: CPU and CUDA Linux, macOS, Windows zip, manual `kwaainet update`, and auto-update. A packaged install (`.deb`/`.rpm`) doesn't self-update and is out of scope.

**Public keys** live in one `const` array with a comment naming which is primary and which is backup. Rotation is a release that changes the array, signed by a key the previous release trusts.

## Tests

**Unit, table-driven:**
- valid signature with the primary key;
- valid signature with the backup key;
- signature by an unknown key;
- tampered manifest byte;
- tampered archive (hash mismatch);
- archive missing from the manifest;
- a manifest line for a *different* asset whose hash matches (must Refuse: lookup is by name);
- header version ≠ the version being installed;
- header version ≤ current (downgrade);
- a prerelease header on a release build (Refuse), and on a prerelease build (allowed);
- malformed header;
- 404 on the manifest gives `Deferred`, not `Err`, and does not arm `UpdateBackoff`;
- CUDA lean with a hash mismatch Refuses, and doesn't fall through to full.

Fixtures are signed at test time with a throwaway minisign key. The test build swaps the public-key array through a `cfg(test)` seam. **No runtime override in release builds.**

**Negative check:** with verification removed, the tampered-archive, unknown-key and wrong-asset rows must fail.

**End-to-end, before the first enforcing release:**
1. Tag a release candidate (`v0.x.y-rc1`). The tag trigger `v[0-9]*.[0-9]*.[0-9]*` matches it, and `PRERELEASE_FLAG` marks it prerelease, so `releases/latest` skips it.
2. Approve `sign-release`, and confirm the artifact-versus-release comparison passed.
3. Run an `#[ignore]` integration test that downloads that tag's assets and checks their signature and hashes with the shipped verifier. The version policy is covered by the unit table, because a release build correctly refuses an rc. Run the test once on Linux, macOS and Windows.

## Rollout

1. **The key ceremony** (Reza):
   - generate the primary and backup keys offline;
   - put the encrypted primary key and its password into the `release` environment's secrets, with Reza as required reviewer and deployments restricted to `v*` tags;
   - store the backup offline;
   - commit the two **public** keys.
2. **Workflow PR:** add `sign-release.yml` and its call from `release.yml`. Merge it, and run it against an rc.
3. **Updater PR:** verify and enforce, with the keys built in. It needs #382 merged first. CLAUDE.md's pre-PR rules apply, including the fresh-environment test.
4. **The first enforcing release (N)** ships the verifier. N's own assets are signed, but the first *verified* update is N → N+1. Watch the first N+1 rollout on our three machines before calling it done.

## Out of scope

- First installs (`kwaainet-installer.sh`/`.ps1`, Homebrew formula, `.deb`) still trust TLS on first use. A separate decision.
- **RISC-V self-update.** It is already broken, independently of this plan:
  - `release-riscv.yml` names its asset `kwaainet-riscv64-unknown-linux-gnu-${VERSION}.tar.xz`, which #382's `cpu_archive_url` (`kwaainet-{triple}.tar.xz`) won't find;
  - its `TAG="${GITHUB_REF_NAME:-${{ inputs.tag }}}"` resolves to the branch name on a manual dispatch, because `GITHUB_REF_NAME` is always set.

  Fix those first. RISC-V then gets its own signed manifest (`SHA256SUMS-riscv64`) from the same workflow, so the main manifest is never re-signed.
- The GUI. Does it download or update `kwaainet` itself? If it does, it needs the same check. **Open question: confirm.**
- Reproducible builds / provenance. A compromised CI runner could still sign a bad build; the approval gate is the human check.

## Open questions

- Does @randomizedcoder take the updater PR (offered on #388)?
- The GUI question above.
