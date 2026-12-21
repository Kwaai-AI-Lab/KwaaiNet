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
- **What is signed:** one `SHA256SUMS` per release, listing every asset and its SHA-256. Its first line names the version (`# kwaainet v0.7.8`), so the version is covered by the signature. The signature is `SHA256SUMS.minisig`. The existing per-asset `.sha256` sidecars stay for humans but prove nothing.
- **Keys:** two, and both public keys are compiled into the binary.
  - **Primary:** generated offline. Stored as secrets of a GitHub Actions environment named `release`, which requires Reza's approval for every run. Never on a developer machine. Never shared with contributors.
  - **Backup:** generated offline at the same ceremony. Kept offline only, by Reza, in two separate places. Used only to recover from losing or leaking the primary. Without a second built-in key, a lost primary strands every auto-updating node until it is reinstalled by hand.
- **No bypass switch.** A failed verification aborts the update. There is no env var or config setting to skip it.
- **OS roots stay** (#234 behaviour unchanged).

## How releases get signed

The release becomes public at `host`, but assets keep arriving after it:
- `upload-cuda-to-release` (needs `host`, `continue-on-error`);
- `upload-packages-to-release` (`.deb`, non-blocking);
- `release-riscv.yml`, run by hand later.

So one signature at `host` would not cover everything.

**New job `sign-release`** in `release.yml`:
- `needs: [plan, host, upload-cuda-to-release, upload-packages-to-release]`, with `if: always() && needs.host.result == 'success'` so a CUDA or package failure doesn't block signing what did ship.
- `environment: release`, which is where Reza's approval gate sits: one approval per release.
- Steps:
  1. `gh release download "$TAG"` every asset except `SHA256SUMS*`.
  2. `sha256sum` them all into `SHA256SUMS`, with the version header line.
  3. `minisign -S` with the key and password from the environment's secrets.
  4. `gh release upload --clobber SHA256SUMS SHA256SUMS.minisig`.
- It also runs on `workflow_dispatch` with a tag input, so it can re-sign after `release-riscv.yml` adds assets. Re-signing replaces both files; the old manifest is not kept.

Until `sign-release` finishes, the release is public but unsigned (see the updater's "defer" rule below).

**If Reza can't approve** for a while, the fleet waits. Updates are deferred, not broken.

## Updater side (`core/crates/kwaai-cli/src/updater.rs`)

Built on #382's flow: download, then **verify**, then extract, `binary_starts`, install.

1. Download `SHA256SUMS` and `SHA256SUMS.minisig` from the **versioned** tag URL (`releases/download/v{version}/…`, never `latest/`).
2. Verify the signature against the built-in public keys (primary, then backup).
3. Parse the header line. Its version must equal the version being installed, and that version must be newer than `CURRENT_VERSION`. This refuses a validly signed older release, so nodes can't be rolled back to a vulnerable version.
4. Hash the downloaded archive and require an exact match against its line in `SHA256SUMS`. A missing line is a failure.
5. Only then extract.

**Outcomes:**
- **Defer:** the release has no `SHA256SUMS` / `.minisig` yet (HTTP 404). Log at INFO, leave the version-check cache alone, and retry on the next tick. This is the normal state for the first minutes of every release.
- **Refuse:** bad signature, version mismatch or downgrade, hash mismatch or missing line. Log at WARN with the reason. Back off like any other failed update (the 900 s rule from #234). Never install.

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
- header version ≠ the version being installed;
- header version ≤ current (downgrade);
- malformed header;
- 404 on the manifest gives Defer, not Refuse.

Fixtures are signed at test time with a throwaway minisign key. The test build swaps the public-key array through a `cfg(test)` seam. **No runtime override in release builds.**

**Negative check:** with verification removed, the tampered-archive and unknown-key rows must fail.

**End-to-end, before the first enforcing release:**
1. Tag a release candidate (`v0.x.y-rc1`; cargo-dist marks it prerelease, so `releases/latest` and the fleet ignore it).
2. Approve `sign-release`.
3. Run an `#[ignore]` integration test that downloads that tag's assets and verifies them with the shipped verifier. Run it once on Linux, macOS and Windows.

## Rollout

1. **The key ceremony** (Reza):
   - generate primary and backup keys offline;
   - put the primary key and its password into the `release` environment's secrets, with Reza as required reviewer;
   - store the backup offline;
   - commit the two **public** keys.
2. **Workflow PR:** add `sign-release`, the dispatch trigger and the docs. Merge it and run it against an rc.
3. **Updater PR:** verify and enforce, with the keys built in. It needs #382 merged first. CLAUDE.md's pre-PR rules apply, including the fresh-environment test.
4. **The first enforcing release (N)** ships the verifier. N's own assets are signed, but the first *verified* update is N → N+1. Watch the first N+1 rollout on our three machines before calling it done.
5. **`release-riscv.yml`:** after its upload step, dispatch `sign-release` so the manifest covers the new assets.

## Out of scope

- First installs (`kwaainet-installer.sh`/`.ps1`, Homebrew formula, `.deb`) still trust TLS on first use. A separate decision.
- The GUI. Does it download or update `kwaainet` itself? If it does, it needs the same check. **Open question: confirm.**
- Reproducible builds / provenance (a compromised CI runner could still sign a bad build; the approval gate is the human check).

## Open questions

- Does @randomizedcoder take the updater PR (offered on #388)?
- The GUI question above.
- `minisign` key passwords: keep the primary encrypted, with the password as a second secret? (Recommended, so a leaked key file alone is useless.)
