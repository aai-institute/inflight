//! Guides to using inflight, each example of theirs compiled and run as a doctest.
//!
//! - [`instrumenting`]: make an algorithm of yours interruptible and observable.
//! - [`observing`]: interrupt an instrumented call and hear what it reports.

#[doc = include_str!("../guides/instrumenting.md")]
pub mod instrumenting {}

#[doc = include_str!("../guides/observing.md")]
pub mod observing {}
