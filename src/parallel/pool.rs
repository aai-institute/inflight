//! The current pool, and whether its threads exist in this process.

use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

/// The current pool's threads that can take work: one where they are [`left_behind`].
pub(super) fn threads() -> usize {
    if left_behind() {
        1
    } else {
        rayon::current_num_threads()
    }
}

/// The current pool's threads as it was started, for a new pool as large.
pub(super) fn size() -> usize {
    // Asking rayon starts its global pool, so a child forked later must know of it.
    left_behind();
    rayon::current_num_threads()
}

/// Whether the caller would enter a global pool that another process started: a fork copies the
/// pool as started and only the thread that forked, and rayon cannot build it again.
///
/// To be asked before every use of the global pool, as the first to ask is taken to start it.
pub(super) fn left_behind() -> bool {
    /// The process that first asked; 0, which no process has, before.
    static STARTED_IN: AtomicU32 = AtomicU32::new(0);

    // On a worker the pool is this process's, whoever built it.
    if !cfg!(unix) || rayon::current_thread_index().is_some() {
        return false;
    }
    let here = std::process::id();
    matches!(STARTED_IN.compare_exchange(0, here, Relaxed, Relaxed), Err(first) if first != here)
}
