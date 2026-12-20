//! The counting rule of [`Tally::new`](crate::Tally::new) and of every listener that shows a
//! scope's progress. A scope's count is its own once it reports one, else its parts' counts summed,
//! a part being a child at a finer [`Level`]; a convergence rises from a part, while that part is
//! open, through scopes that do not count, and a scope that converges shows it before its parts'
//! counts.

use std::sync::Mutex;

use crate::observe::{lock, Convergence, Ended, Level, Progress};

/// What a scope's progress reads, by the rule.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum Reading {
    /// Nothing counts or converges in it yet.
    #[default]
    Nothing,
    /// Its count: its own, or its parts' summed, each unknown total counted as its `done`.
    Count(Progress),
    /// The latest convergence reported in it or rising from its parts.
    Converging(Convergence),
}

#[derive(Default)]
struct State {
    own: Option<Progress>,
    // The parts' counts summed: done, and totals (an unknown total as its done); `None` until
    // a part counts.
    parts: Option<(u64, u64)>,
    // Its own convergence.
    convergence: Option<Convergence>,
    // The latest convergence rising from a part that is still open.
    risen: Option<Convergence>,
}

impl State {
    fn reading(&self) -> Reading {
        match (self.own, self.convergence.or(self.risen), self.parts) {
            (Some(own), _, _) => Reading::Count(own),
            (None, Some(convergence), _) => Reading::Converging(convergence),
            (None, None, Some((done, total))) => Reading::Count(Progress {
                done,
                total: Some(total),
            }),
            (None, None, None) => Reading::Nothing,
        }
    }
}

/// One scope's progress by the rule, as its listener node keeps it.
#[derive(Default)]
pub(crate) struct Gauge(Mutex<State>);

/// A listener node that keeps a [`Gauge`]: a change in its reading is shown, then handed to its
/// parent if it is the parent's part, under the node's lock, so a parent hears a part's changes
/// in order.
pub(crate) trait Gauged {
    fn gauge(&self) -> &Gauge;
    fn level(&self) -> Level;
    fn parent(&self) -> Option<&Self>;
    /// Its reading changed to `now`.
    fn show(&self, now: Reading);
    /// Whether its reading can reach anything shown: itself, or a parent it is a part of that
    /// counts. A node that does not keeps no reading, and its changes cost one branch.
    fn counts(&self) -> bool;

    /// Its own progress.
    fn own(&self, progress: Progress) {
        update(self, Change::Own(progress));
    }

    /// Its own convergence.
    fn converge(&self, convergence: Convergence) {
        update(self, Change::Converge(convergence));
    }

    /// It ended as `ended`: a part that completes counts as done, and one that converged
    /// converges no more; the root's reading stands as reported.
    fn ended(&self, ended: Ended) {
        if self.parent().is_some() {
            update(self, Change::Ended(ended));
        }
    }

    /// Whether a child at `level` counts: it is shown itself (`shown`), or it is this node's part
    /// and this node counts.
    fn counts_child(&self, level: Level, shown: bool) -> bool {
        shown || (level > self.level() && self.counts())
    }
}

enum Change {
    Own(Progress),
    Converge(Convergence),
    Ended(Ended),
    // A part's reading went from the first to the second.
    Part(Reading, Reading),
}

fn update<G: Gauged + ?Sized>(node: &G, change: Change) {
    if !node.counts() {
        return;
    }
    let mut state = lock(&node.gauge().0);
    let before = state.reading();
    match change {
        Change::Own(progress) => state.own = Some(progress),
        Change::Converge(convergence) => state.convergence = Some(convergence),
        Change::Ended(ended) => match before {
            Reading::Count(Progress {
                total: Some(total), ..
            }) if ended == Ended::Completed => {
                state.own = Some(Progress {
                    done: total,
                    total: Some(total),
                });
            }
            // Its own reading stands, as its bar shows it last; its parent reads its other
            // parts again.
            Reading::Converging(_) => {
                if let Some(parent) = part_of(node) {
                    update(parent, Change::Part(before, Reading::Nothing));
                }
                return;
            }
            _ => {}
        },
        Change::Part(was, now) => part_changed(&mut state, was, now),
    }
    let after = state.reading();
    if after == before {
        return;
    }
    node.show(after);
    if let Some(parent) = part_of(node) {
        update(parent, Change::Part(before, after));
    }
}

// The parent `node` is a part of.
fn part_of<G: Gauged + ?Sized>(node: &G) -> Option<&G> {
    node.parent().filter(|parent| node.level() > parent.level())
}

// A part's reading went from `before` to `after`.
fn part_changed(state: &mut State, before: Reading, after: Reading) {
    let counted = |reading| match reading {
        Reading::Count(p) => Some((p.done, p.total.unwrap_or(p.done))),
        _ => None,
    };
    if let Some((done, total)) = counted(after) {
        let (was_done, was_total) = counted(before).unwrap_or((0, 0));
        let (sum_done, sum_total) = state.parts.unwrap_or((0, 0));
        // The sums hold the part's earlier contribution, so neither goes below zero.
        state.parts = Some((sum_done - was_done + done, sum_total - was_total + total));
    } else if let Some((was_done, was_total)) = counted(before) {
        if let Some((sum_done, sum_total)) = state.parts.as_mut() {
            *sum_done -= was_done;
            *sum_total -= was_total;
        }
    }
    match (before, after) {
        (_, Reading::Converging(convergence)) => state.risen = Some(convergence),
        (Reading::Converging(_), _) => state.risen = None,
        _ => {}
    }
}

impl std::fmt::Debug for Gauge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Gauge")
            .field(&lock(&self.0).reading())
            .finish()
    }
}
