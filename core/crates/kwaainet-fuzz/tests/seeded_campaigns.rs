//! The three campaigns on a small, deterministic budget — the stable-CI slice
//! of P3. The long campaigns are `cargo run --release --bin <target>` (see
//! README.md); these keep every parser's invariants exercised by `cargo test`
//! forever, on toolchains where nothing fuzz-specific is installed.

#[test]
fn hivemind_unary_short_campaign() {
    kwaainet_fuzz::hivemind::run(2_000, 0x6B77_6169_0002);
}

#[test]
fn p2pd_control_short_campaign() {
    kwaainet_fuzz::p2pd::run(2_000, 0x6B77_6169_0003);
}

#[test]
fn identify_admission_short_campaign() {
    kwaainet_fuzz::identify::run(1_000, 0x6B77_6169_0001);
}
