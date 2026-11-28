//! The base's loops and the working tree's, compiled in one crate and timed in one process.

mod base {
    inflight_bench::loops!(inflight_base);
}

mod candidate {
    inflight_bench::loops!(inflight);
}

fn main() {
    inflight_bench::pair::pair(base::run, candidate::run);
}
