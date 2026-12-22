//! Guides to using inflight. Their examples compile and run as doctests.
//!
//! - **To get one task done,** pick a page of [`how_to`]. A library's author starts with
//!   [instrumenting an algorithm](how_to::instrument_an_algorithm), its caller with
//!   [interrupting](how_to::interrupt_a_call) or [listening to](how_to::listen_to_a_call) a call.
//! - **To understand why inflight works as it does,** read [`explanation`].
//!
//! For what a single type or function does, see the [crate's own items](crate#modules).

/// Steps to one goal each, for a reader who knows what they want to do.
pub mod how_to {
    #[doc = include_str!("../guides/how-to/instrument-an-algorithm.md")]
    pub mod instrument_an_algorithm {}

    #[doc = include_str!("../guides/how-to/nest-an-algorithm.md")]
    pub mod nest_an_algorithm {}

    #[doc = include_str!("../guides/how-to/resume-a-call.md")]
    pub mod resume_a_call {}

    #[doc = include_str!("../guides/how-to/interrupt-a-call.md")]
    pub mod interrupt_a_call {}

    #[doc = include_str!("../guides/how-to/listen-to-a-call.md")]
    pub mod listen_to_a_call {}

    #[doc = include_str!("../guides/how-to/log-a-call.md")]
    pub mod log_a_call {}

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
    #[doc = include_str!("../guides/explanation/interruption.md")]
    pub mod interruption {}

    // Behind `testing` for the items it links to.
    #[cfg(feature = "testing")]
    #[doc = include_str!("../guides/explanation/determinism.md")]
    pub mod determinism {}
}
