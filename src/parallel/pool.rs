//! The threads of the current pool that exist in this process.

/// The current pool's threads, or one where a fork left rayon's global pool without them.
///
/// Outside every pool rayon builds its global pool, which cannot be built again.
pub(super) fn threads() -> usize {
    if left_behind() {
        1
    } else {
        rayon::current_num_threads()
    }
}

/// Whether the caller would enter a global pool that another process started: a fork copies the
/// pool as started and only the thread that forked.
#[cfg(unix)]
fn left_behind() -> bool {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

    /// The process that first asked for the global pool here; 0, which no process has, before.
    static STARTED_IN: AtomicU32 = AtomicU32::new(0);

    // On a worker the pool is this process's, whoever built it.
    if rayon::current_thread_index().is_some() {
        return false;
    }
    let here = std::process::id();
    let started = match STARTED_IN.load(Relaxed) {
        0 => STARTED_IN
            .compare_exchange(0, here, Relaxed, Relaxed)
            .map_or_else(|first| first, |_| here),
        first => first,
    };
    started != here
}

#[cfg(not(unix))]
const fn left_behind() -> bool {
    false
}
