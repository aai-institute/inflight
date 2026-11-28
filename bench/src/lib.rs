//! Times inflight's loops, a base commit's against the working tree's, both in one process: the
//! loops are written once, in [`loops!`], and expanded once per version by the `pair` crate.

use std::num::NonZeroUsize;

pub mod pair;

/// The loops timed, by the library's names.
pub const LOOPS: [&str; 4] = ["for_each_chunk", "map_chunks", "fold_tree", "places"];
/// Items in each loop's input: not powers of two, so `fold_tree`'s splits are not all even.
pub(crate) const SIZES: [usize; 2] = [1_000_000, 16_000_000];
/// The budgets each loop runs under, as [`count`] reads them.
pub(crate) const BUDGETS: [&str; 2] = ["All", "Count(3)"];
/// The fewest items a task of the chunk loops takes.
pub const GRAIN: usize = 1 << 14;
/// Items in each leaf of `fold_tree`.
pub const BLOCK_LEN: usize = 1 << 14;
/// Buckets `places` sorts its keys into.
pub const N_BUCKETS: usize = 1 << 10;

/// The pool sizes timed: one thread, a third of the machine's cores (at least two), and all;
/// fewer on a small machine, as the plan runs a repeated entry once.
#[must_use]
pub(crate) fn pools() -> Vec<usize> {
    let all = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    vec![1, (all / 3).max(2).min(all), all]
}

/// The count a budget names, `None` for `All` and `n` for `Count(n)`.
///
/// # Panics
/// On any other name.
#[must_use]
pub fn count(budget: &str) -> Option<NonZeroUsize> {
    if budget == "All" {
        return None;
    }
    let count = budget
        .strip_prefix("Count(")
        .and_then(|n| n.strip_suffix(')'));
    Some(
        count
            .and_then(|n| n.parse().ok())
            .expect("a budget, All or Count(n)"),
    )
}

/// `n` pseudo-random keys from xorshift, every loop's input.
#[must_use]
pub(crate) fn keys(n: usize) -> Vec<u32> {
    let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..n)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s >> 32) as u32
        })
        .collect()
}

/// What a loop computed.
#[derive(PartialEq, Eq)]
pub struct Outputs {
    /// What `for_each_chunk` writes.
    pub written: Vec<u32>,
    /// `map_chunks`'s sum per chunk.
    pub sums: Vec<u64>,
    /// The bits of `fold_tree`'s float total, which follows the tree's shape.
    pub total: u64,
    /// What `places` places.
    pub placed: Vec<u32>,
}

impl Outputs {
    /// Outputs for the loop `name` on `n` keys: zeroed, and sized only where that loop writes. The
    /// buffer is allocated lazily, so its pages are first touched by the loop's own writers.
    #[must_use]
    pub(crate) fn new(name: &str, n: usize) -> Self {
        let sized = |writer: &str| {
            if name == writer {
                vec![0; n]
            } else {
                Vec::new()
            }
        };
        Self {
            written: sized("for_each_chunk"),
            sums: Vec::new(),
            total: 0,
            placed: sized("places"),
        }
    }

    /// What the library promises of these outputs under `budget`, to compare bit for bit: all of
    /// them, but under `All`, whose cut is adaptive, `map_chunks`'s sums by their total alone.
    #[must_use]
    pub(crate) fn promised(mut self, budget: &str) -> Self {
        if count(budget).is_none() {
            self.sums = vec![self.sums.iter().sum()];
        }
        self
    }
}

/// The loops on one version of the library, the crate `$krate`, as `run(loop, budget, keys,
/// outputs)`. Each version's expansion is its own copy of the code, so
/// both are compiled alike.
#[macro_export]
macro_rules! loops {
    ($krate:ident) => {
        use ::$krate::parallel::{Blocks, Threads};
        use $crate::{Outputs, BLOCK_LEN, GRAIN, N_BUCKETS};

        /// The sum of a chunk of keys, the work of `map_chunks`'s and `fold_tree`'s leaves; in
        /// the macro, so each version has its own copy.
        fn leaf_sum(c: &[u32]) -> u64 {
            c.iter().map(|&k| u64::from(k)).sum()
        }

        /// One call of `name` under `budget` on `keys`, its result in `out`.
        pub fn run(name: &str, budget: &str, keys: &[u32], out: &mut Outputs) {
            let t = $crate::count(budget).map_or(Threads::All, Threads::Count);
            match name {
                "for_each_chunk" => {
                    t.for_each_chunk(&mut out.written[..], GRAIN, |start, chunk: &mut [u32]| {
                        for (i, x) in (start..).zip(chunk) {
                            *x = i as u32 ^ 0x5bd1_e995;
                        }
                    });
                }
                "map_chunks" => {
                    out.sums = t.map_chunks(keys, GRAIN, |_, c: &[u32]| leaf_sum(c));
                }
                // Each node halves its left subtree's total before adding the right's, which
                // weighs each leaf by where it sits: any change of the tree's shape changes the
                // total.
                "fold_tree" => {
                    let leaf = |(_, c): (usize, &[u32])| leaf_sum(c) as f64;
                    let total = t.fold_tree(Blocks::new(keys, BLOCK_LEN), leaf, |a, b| a / 2.0 + b);
                    out.total = total.to_bits();
                }
                "places" => {
                    let mask = (N_BUCKETS - 1) as u32;
                    let p = t.places(keys, GRAIN, N_BUCKETS, |_, c: &[u32], counts| {
                        for &k in c {
                            counts[(k & mask) as usize] += 1;
                        }
                    });
                    p.place(keys, &mut out.placed[..], |start, c: &[u32], slots| {
                        for (i, &k) in (start..).zip(c) {
                            slots.push((k & mask) as usize, i as u32);
                        }
                    });
                }
                _ => panic!("no loop {name}; the loops are {:?}", $crate::LOOPS),
            }
        }
    };
}
