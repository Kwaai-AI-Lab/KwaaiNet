//! Run the p2pd-control campaign. `--iters N` and `--seed S` are optional.

fn main() {
    let (iters, seed) = kwaainet_fuzz::args(kwaainet_fuzz::DEFAULT_ITERS, 0x6B77_6169_0003);
    kwaainet_fuzz::p2pd::run(iters, seed);
}
