//! Guides to using inflight. Their examples compile and run as doctests.
//!
//! - **To make an algorithm of yours interruptible and observable,** read [`instrumenting`].
//! - **To interrupt an instrumented call or hear what it reports,** read [`observing`].
//! - **To get one task done,** pick a page of [`how_to`].
//! - **To understand why inflight works as it does,** read [`explanation`].
//!
//! For what a single type or function does, see the [crate's own items](crate#modules).

#[doc = include_str!("../guides/instrumenting.md")]
pub mod instrumenting {}

#[doc = include_str!("../guides/observing.md")]
pub mod observing {}

/// Steps to one goal each, for a reader who knows what they want to do.
pub mod how_to {
    // Behind `testing`, which brings `rayon` and `pack`: each page ends in a test of its loop.
    #[cfg(feature = "testing")]
    #[doc = include_str!("../guides/how-to/parallelise-a-loop.md")]
    pub mod parallelise_a_loop {}

    #[cfg(feature = "testing")]
    #[doc = include_str!("../guides/how-to/process-columns-in-packs.md")]
    pub mod process_columns_in_packs {}
}

/// Why inflight works as it does, to read away from the keyboard.
pub mod explanation {
    // Behind `testing` for the items it links to.
    #[cfg(feature = "testing")]
    #[doc = include_str!("../guides/explanation/determinism.md")]
    pub mod determinism {}
}
