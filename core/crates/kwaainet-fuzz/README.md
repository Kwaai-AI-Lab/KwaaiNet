# kwaainet-fuzz — wire-protocol fuzz harnesses (P3)

One harness per remote-facing parser chain, from the threat model
(`docs/THREAT_MODEL.md`, plan phase P3):

| Target | Chain | Boundary |
|---|---|---|
| `hivemind_unary` | uvarint framing (`read_framed`/`read_framed_futures`/`unframe`) + `PersistentConnectionRequest` envelope codecs (`decode_unary_request`/`_response`) | B1 — any remote peer, pre-auth |
| `p2pd_control` | control-socket `DelimitedReader` frames (`read_frame` + its 10 MiB cap), `unwrap_stream_handler_request`, the `p2pd.pb` wire types | B5 — local (loopback-only since F-011) |
| `identify_admission` | signed `PeerRecord` envelopes from the DHT (`verified_addrs` + its filter), the address-class predicates, and the `LearnedAddrs` store the records feed | B1 — any remote peer |

Each campaign drives one `check_input(&[u8])` with three input classes:
**valid** (built by the protocol's own encoders, so the parsers are exercised
past their early returns), **mutated** (a valid input with one edit — the
class that finds length confusions), and **random** bytes (the class that
finds panics in early validation). Everything is deterministic: an explicit
seed, a local xorshift RNG, and assertion messages that carry the input.

## Running

Long campaigns (release build, ~100k iterations each):

```bash
cd core && cargo run -p kwaainet-fuzz --release --bin hivemind_unary
cargo run -p kwaainet-fuzz --release --bin p2pd_control
cargo run -p kwaainet-fuzz --release --bin identify_admission
```

Short, bounded slices of all three run as ordinary tests:

```bash
cargo test -p kwaainet-fuzz
```

which is what keeps the invariants exercised in CI on stable toolchains —
the harness has **no fuzzing infrastructure of its own**: no nightly, no
libFuzzer, no new external dependencies.

## Moving under libFuzzer later (P4)

Every `check_input` is `fn(&[u8])`, pure and environment-free, so a
coverage-guided setup is a wrapper away:

```rust,ignore
libfuzzer_sys::fuzz_target!(|data: &[u8]| kwaainet_fuzz::hivemind::check_input(data));
```

P4 of the plan wires exactly that into the nix flake as a check, together
with `cargo audit`. The seeded campaigns stay useful then: they are the
reproducible, no-toolchain version of the same exercise.

## What counts as a finding

A panic. Either a parser panics on hostile bytes (the classic fuzz bug), or
an invariant assert fires — those assert the *documented* contracts of the
parsers, not restatements of the code, so a refactor that silently changes
what a function means fails here even when every unit test still passes:

- the tokio and futures framed readers are a deliberate twin pair and must
  agree on the same bytes;
- the frame length caps (10 MiB) are refused without allocating;
- every codec round-trips: `decode(encode(decode(x))) == decode(x)`;
- a signed record never yields an address that was not signed, never
  yields more than `MAX_RECORD_ADDRS`, never survives a wrong claim;
- the address-class predicates stay monotone (strict ⊆ lenient,
  quic-on ⊇ quic-off) and never classify a non-routable IP as strict-tier
  announceable;
- `LearnedAddrs` holds at most `MAX_ADDRS_PER_PEER` per peer and
  `MAX_PEERS` overall, never stores the local peer id, and re-announcing
  identical addresses changes nothing.

When a campaign panics, the message names the input; rerun the same bin with
the failing bytes pasted into a `check_input` call to reproduce.
