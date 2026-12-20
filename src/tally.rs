//! One count over a call: its own progress, or the summed progress of the scopes a caller picks.

use std::sync::Mutex;

use crate::count::{Gauge, Gauged, Reading};
use crate::observe::{lock, Closed, Convergence, Ended, Level, Listen, Opened, Progress, Reports};

/// What a [`Tally`] hands over: `(done, total)`, the total as its counting mode computes it, and
/// `None` while a call's own progress states none.
pub type Count = (u64, Option<u64>);

/// One count over a call, handed to a closure as `(done, total)` on the thread that reports, or,
/// without one, polled with [`poll`](Self::poll). It hands over only a count that moved: `done` only grows
/// while the scopes it sums do, and a count it repeats is skipped.
///
/// A reused tally hears each call alone; if calls overlap, only the latest is heard, so give
/// overlapping calls separate tallies.
pub struct Tally<S, F = Polled> {
    // Which scopes add up; `None` counts the call's own progress.
    counted: Option<fn(&S) -> bool>,
    // The total stated up front, else the scopes' own.
    total: Option<u64>,
    // Called under the lock, so the counts it is handed arrive in order.
    push: F,
    seen: Mutex<Seen>,
}

/// A [`Tally`] with no closure, which [`poll`](Tally::poll) reads instead.
///
/// The callback dispatch hook is private, even for generic callers.
///
/// ```compile_fail
/// fn invoke<T: inflight::Push>(t: T) {
///     if T::PUSHES {
///         t.push(42, None);
///     }
/// }
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct Polled;

trait Push: Sync {
    const PUSHES: bool;
    fn push(&self, done: u64, total: Option<u64>);
}

impl Push for Polled {
    const PUSHES: bool = false;
    fn push(&self, _: u64, _: Option<u64>) {}
}

impl<F: Fn(u64, Option<u64>) + Sync> Push for F {
    const PUSHES: bool = true;
    fn push(&self, done: u64, total: Option<u64>) {
        self(done, total);
    }
}

// The call being heard, under one lock, so a report and a call that opens never see each other half done.
#[derive(Default)]
struct Seen {
    generation: u64,
    // A slot per summed scope; the call's own progress is the one slot.
    slots: Vec<Progress>,
    // Set by each progress a scope reports; nothing is handed over before the first.
    moved: bool,
    // What was last handed over in this call, so a report that restates it hands nothing.
    reported: Option<Count>,
}

// A later call can reuse the same index while an older listener still holds it.
#[derive(Clone, Copy)]
struct Slot {
    generation: u64,
    index: usize,
}

impl Seen {
    fn begin_call(&mut self) -> u64 {
        self.generation += 1;
        self.slots.clear();
        self.moved = false;
        self.reported = None;
        self.generation
    }

    // A fresh slot, nothing done.
    fn push(&mut self) -> Slot {
        self.slots.push(Progress {
            done: 0,
            total: None,
        });
        Slot {
            generation: self.generation,
            index: self.slots.len() - 1,
        }
    }

    // The count to hand over, if a scope moved since the last one and it differs from it.
    fn take(&mut self, counted: bool, stated: Option<u64>) -> Option<Count> {
        if !std::mem::take(&mut self.moved) {
            return None;
        }
        let slots = &self.slots;
        let now = match (counted, stated) {
            (false, stated) => (slots[0].done, stated.or(slots[0].total)),
            (true, Some(stated)) => (slots.iter().map(|p| p.done).sum(), Some(stated)),
            (true, None) => slots.iter().fold((0, Some(0)), |(done, total), p| {
                (done + p.done, total.map(|t| t + p.total.unwrap_or(p.done)))
            }),
        };
        (self.reported.replace(now) != Some(now)).then_some(now)
    }
}

impl<S: Reports> Tally<S> {
    /// The call's count: its own progress once it reports one, else its parts' counts summed,
    /// a part being a scope at a finer [`Level`] than the one it sits in.
    #[must_use]
    pub fn new() -> Self {
        Self {
            counted: None,
            total: None,
            push: Polled,
            seen: Mutex::new(Seen::default()),
        }
    }

    /// The summed progress of every scope `counted` picks, below the root, at any depth.
    /// Unless [`with_total`](Self::with_total) sets a fixed total, each scope contributes its
    /// reported total or, while that is unknown, its current `done`. The sum can therefore
    /// reach the current total and then grow again as more work becomes known.
    #[must_use]
    pub fn summing(counted: fn(&S) -> bool) -> Self {
        Self {
            counted: Some(counted),
            ..Self::new()
        }
    }

    /// The count, if a scope reported since the last poll and it differs from the last count
    /// handed over: for a loop that shows progress on a thread of its own. A tally that pushes
    /// to a closure has no `poll`, so the two never take counts from each other:
    ///
    /// ```compile_fail
    /// # use inflight::Tally;
    /// # #[derive(PartialEq)] struct Part;
    /// # impl inflight::Reports for Part { type Event = (); fn name(&self) -> &'static str { "part" } }
    /// fn show(_: u64, _: Option<u64>) {}
    /// let tally = Tally::<Part>::new().on_progress(show as fn(u64, Option<u64>));
    /// let _ = tally.poll();
    /// ```
    pub fn poll(&self) -> Option<Count> {
        lock(&self.seen).take(self.counted.is_some(), self.total)
    }

    /// The same tally, handing each count that moved to `push` on the thread that reports it:
    /// possibly a worker thread. The tally holds its lock to preserve order. Keep the closure
    /// cheap and avoid reporting back into the same tally, which would deadlock.
    #[must_use]
    pub fn on_progress<F: Fn(u64, Option<u64>) + Sync>(self, push: F) -> Tally<S, F> {
        Tally {
            counted: self.counted,
            total: self.total,
            push,
            seen: self.seen,
        }
    }
}

impl<S: Reports> Default for Tally<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: Reports, F> Tally<S, F> {
    /// The same tally, handing `total` over as the total in every count, whatever the scopes
    /// state: for a caller that knows the work in all before its stages start, so the total does
    /// not grow as later stages start. The caller states at least the work the counted scopes
    /// will report; `done` is handed over as they report it.
    #[must_use]
    pub fn with_total(self, total: u64) -> Self {
        Self {
            total: Some(total),
            ..self
        }
    }

    // A slot's progress, from what it holds; a slot a later call cleared is gone.
    fn set(&self, slot: Slot, progress: impl FnOnce(Progress) -> Option<Progress>)
    where
        F: Push,
    {
        let mut seen = lock(&self.seen);
        if slot.generation != seen.generation {
            return;
        }
        if let Some(progress) = progress(seen.slots[slot.index]) {
            seen.slots[slot.index] = progress;
            seen.moved = true;
            if F::PUSHES {
                if let Some((done, total)) = seen.take(self.counted.is_some(), self.total) {
                    self.push.push(done, total);
                }
            }
        }
    }

    // A scope below the call's root: counted if picked, else only looked through.
    fn open_below(&self, generation: u64, scope: &S) -> Opened<'_, S>
    where
        F: Push,
    {
        match self.counted {
            Some(counted) if counted(scope) => {
                let mut seen = lock(&self.seen);
                if generation != seen.generation {
                    return Opened::Skip;
                }
                let slot = seen.push();
                Opened::With(Box::new(Counted { owner: self, slot }))
            }
            Some(_) => Opened::With(Box::new(Below {
                owner: self,
                generation,
            })),
            None => Opened::Skip,
        }
    }
}

impl<S, F> std::fmt::Debug for Tally<S, F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tally")
            .field("summing", &self.counted.is_some())
            .field("total", &self.total)
            .finish_non_exhaustive()
    }
}

// Asked only for a call's root, as it never answers `Same`: the scopes inside open through the child
// it returns. A root is never summed, and every call it hears reports its own progress into the one
// slot a count reads.
impl<S: Reports, F: Push> Listen<S> for Tally<S, F> {
    fn open(&self, root: &S) -> Opened<'_, S> {
        // A new call: nothing of the last one is handed over, and what it reports is handed over
        // even if the last call ended on the same numbers.
        let mut seen = lock(&self.seen);
        let generation = seen.begin_call();
        match self.counted {
            None => Opened::With(Box::new(Part {
                owner: self,
                slot: seen.push(),
                level: root.level(),
                gauge: Gauge::default(),
                parent: None,
            })),
            Some(_) => Opened::With(Box::new(Below {
                owner: self,
                generation,
            })),
        }
    }
}

// A scope between the call and the counted ones: it only looks further down.
struct Below<'p, S, F> {
    owner: &'p Tally<S, F>,
    generation: u64,
}

impl<S: Reports, F: Push> Listen<S> for Below<'_, S, F> {
    fn hears(&self, _level: Level) -> bool {
        false
    }
    fn open(&self, scope: &S) -> Opened<'_, S> {
        self.owner.open_below(self.generation, scope)
    }
}

// A counted scope's progress, in its slot; a scope that completes counts as done.
struct Counted<'p, S, F> {
    owner: &'p Tally<S, F>,
    slot: Slot,
}

impl<S: Reports, F: Push> Listen<S> for Counted<'_, S, F> {
    fn hears(&self, _level: Level) -> bool {
        false
    }
    fn open(&self, scope: &S) -> Opened<'_, S> {
        self.owner.open_below(self.slot.generation, scope)
    }
    fn progress(&self, progress: Progress) {
        self.owner.set(self.slot, |_| Some(progress));
    }
    // A summed scope that completes counts as done.
    fn closed(&self, closed: Closed) {
        if closed.ended == Ended::Completed {
            self.owner.set(self.slot, |seen| {
                seen.total.map(|total| Progress {
                    done: total,
                    total: Some(total),
                })
            });
        }
    }
}

// A scope of a call counted by the rule: the root hands its reading over, each scope below feeds it.
struct Part<'p, S, F> {
    owner: &'p Tally<S, F>,
    slot: Slot,
    level: Level,
    gauge: Gauge,
    parent: Option<&'p Part<'p, S, F>>,
}

impl<S: Reports, F: Push> Gauged for Part<'_, S, F> {
    fn gauge(&self) -> &Gauge {
        &self.gauge
    }
    fn level(&self) -> Level {
        self.level
    }
    fn parent(&self) -> Option<&Self> {
        self.parent
    }
    fn show(&self, now: Reading) {
        if let (None, Reading::Count(progress)) = (self.parent, now) {
            self.owner.set(self.slot, |_| Some(progress));
        }
    }
    // Only parts open, each feeding the root through its parents.
    fn counts(&self) -> bool {
        true
    }
}

impl<S: Reports, F: Push> Listen<S> for Part<'_, S, F> {
    // A scope that is not this one's part feeds nothing the tally reads, nor does anything in it.
    fn open(&self, scope: &S) -> Opened<'_, S> {
        let level = scope.level();
        if !self.counts_child(level, false) {
            return Opened::Skip;
        }
        Opened::With(Box::new(Part {
            owner: self.owner,
            slot: self.slot,
            level,
            gauge: Gauge::default(),
            parent: Some(self),
        }))
    }
    fn progress(&self, progress: Progress) {
        Gauged::own(self, progress);
    }
    fn converge(&self, convergence: Convergence) {
        Gauged::converge(self, convergence);
    }
    fn hears(&self, _level: Level) -> bool {
        false
    }
    fn closed(&self, closed: Closed) {
        Gauged::ended(self, closed.ended);
    }
}
