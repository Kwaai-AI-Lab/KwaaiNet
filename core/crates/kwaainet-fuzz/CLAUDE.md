# kwaainet-fuzz

Fuzz harnesses for the wire protocols. They target parsers in
kwaai-hivemind-dht, kwaai-p2p, and kwaai-p2p-daemon.

- **Do not** add external dependencies — the harness deliberately has none
  beyond the target crates and the workspace's own libp2p/prost/tokio.
- **Do not** call entropy sources (`PeerId::random`,
  `Keypair::generate_*`) inside `check_input` — inputs must stay
  deterministic per bytes (see the lib.rs docs for the key-pool pattern).
- Invariants asserted here are the *documented* contracts of the parsers,
  not restatements of the code. If an assert fires, that is the finding —
  either a parser bug or a doc drift, and both are real.
- Gates: `cargo test -p kwaainet-fuzz` (short campaigns; run in CI by
  `cargo test --all`) and `cargo clippy -p kwaainet-fuzz --all-targets -- -D
  warnings` (also a CI step — the workspace-wide clippy step only covers
  `default-members`, which is `kwaai-cli`, so this crate has its own).

Long campaigns: `cargo run -p kwaainet-fuzz --release --bin <target>`, see
README.md. Moving under libFuzzer (P4) is a ten-line wrapper per target.
