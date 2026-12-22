//! Parallel work on a rayon pool whose results do not depend on the thread count.
//!
//! A thread budget, sums in a tree fixed by the input length, loops over items that each own their
//! part of a buffer, output counted per chunk and then placed, items grouped by key into a
//! permutation, and room on a stack for tasks that run at once. Behind the `rayon` feature.
//!
//! A child forked after its process used rayon's global pool has none of the pool's threads, and a
//! split would wait for them forever: there everything here runs on the calling thread, as on a pool
//! of one, and only [`isolated`] starts threads. This knows of the pool from its first use through
//! this module. A child still hangs if only rayon itself was used before the fork, if it calls rayon
//! itself, or if it was forked on a rayon worker.

mod budget;
#[cfg(test)]
mod count;
mod disjoint;
mod group;
mod isolated;
mod places;
mod pool;
mod split;
mod stack;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use budget::{Schedule, Threads};
pub use disjoint::{
    Claim, Disjoint, ListedIndex, Members, Partition, PartitionError, Scattered, Set,
};
pub use group::Permutation;
pub use isolated::isolated;
pub use places::{Places, Slots};
pub use split::{fold_leaves, par_split, Accumulators, Blocks, Chunks, Pieces, Split};
pub use stack::{Regions, Workspaces};
