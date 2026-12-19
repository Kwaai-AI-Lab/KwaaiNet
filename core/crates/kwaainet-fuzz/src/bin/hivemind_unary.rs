//! Run the hivemind-unary campaign. `--iters N` and `--seed S` are optional.

fn main() {
    let (iters, seed) = kwaainet_fuzz::args(kwaainet_fuzz::DEFAULT_ITERS, 0x6B77_6169_0002);
    kwaainet_fuzz::hivemind::run(iters, seed);
}
