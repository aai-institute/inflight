//! Repeated work in a scope, from [`Scope::each`]: the scope counts its items, each starts after
//! a safe point, and a named item runs as a part of its own. Items of unequal size run under a
//! count the caller states and advances, from [`Work::each`].
//!
//! ```
//! # use inflight::{Control, Interruption, Reports};
//! # #[derive(Clone, Copy)] enum Step { Solve, Column(usize) }
//! # impl Reports for Step { type Event = (); fn name(&self) -> &'static str { "step" } }
//! let columns = [[1.0, 2.0], [3.0, 4.0]];
//! let sums = Control::new().run(Step::Solve, |solve| {
//!     solve
//!         .each("columns", &columns)
//!         .named(|index, _| Step::Column(index))
//!         .try_map(|column, _scope| Ok::<f64, Interruption>(column.iter().sum()))
//! });
//! assert_eq!(sums.unwrap().completed(), Some(vec![3.0, 7.0]));
//! ```

use crate::{Interrupting, Reports, Scope, Work};

/// A scope's items, each one unit of its count, or, from [`Work::each`], counted by the caller.
/// Unnamed, an item runs in the scope itself; [`named`](Self::named), in a part of its own.
/// Serial until [`in_parallel`](Self::in_parallel).
#[must_use = "items run once they are mapped"]
pub struct Each<'e, S: Reports, T, N = Unnamed, P = Serial> {
    scope: &'e Scope<'e, S>,
    // The unit its items are one of each; `None` under a count the caller advances.
    unit: Option<&'static str>,
    items: Vec<T>,
    names: N,
    policy: P,
}

/// Items that run in the scope that counts them.
#[derive(Clone, Copy, Debug)]
pub struct Unnamed;

/// Items that each run in the part a closure names, from the item's position and the item.
#[derive(Clone, Copy, Debug)]
pub struct Named<F>(F);

/// Items that run one after the other on the calling thread.
#[derive(Clone, Copy, Debug)]
pub struct Serial;

/// How an [`Each`] names the part an item runs in.
pub trait Names<T, S> {
    /// The part item `index` runs in, or `None` for the scope that counts it.
    fn name(&self, index: usize, item: &T) -> Option<S>;
}

impl<T, S> Names<T, S> for Unnamed {
    fn name(&self, _: usize, _: &T) -> Option<S> {
        None
    }
}

impl<T, S, F: Fn(usize, &T) -> S> Names<T, S> for Named<F> {
    fn name(&self, index: usize, item: &T) -> Option<S> {
        Some((self.0)(index, item))
    }
}

impl<S: Reports> Scope<'_, S> {
    /// This scope's work as `items`, each one `unit` of its count.
    pub fn each<T>(
        &self,
        unit: &'static str,
        items: impl IntoIterator<Item = T>,
    ) -> Each<'_, S, T> {
        Each {
            scope: self,
            unit: Some(unit),
            items: items.into_iter().collect(),
            names: Unnamed,
            policy: Serial,
        }
    }
}

impl<'w, S: Reports> Work<'w, S> {
    /// This count's work as `items` of unequal size: they run as [`Scope::each`]'s do, in the
    /// scope that counts, and the caller advances the count as each gets done.
    pub fn each<T>(&self, items: impl IntoIterator<Item = T>) -> Each<'w, S, T> {
        Each {
            scope: self.scope(),
            unit: None,
            items: items.into_iter().collect(),
            names: Unnamed,
            policy: Serial,
        }
    }
}

impl<'e, S: Reports, T, N, P> Each<'e, S, T, N, P> {
    // The count its items are one unit each of, stated as the items start.
    fn counting(&self) -> Option<Work<'e, S>> {
        self.unit
            .map(|unit| self.scope.count(self.items.len(), unit))
    }
}

// `body` in `part`, one unit of `count` once it returns `Ok`.
fn part<S: Reports, R, E: Interrupting>(
    scope: &Scope<'_, S>,
    count: Option<Work<'_, S>>,
    part: S,
    body: impl FnOnce(&Scope<'_, S>) -> Result<R, E>,
) -> Result<R, E> {
    match count {
        Some(count) => count.within(part, body),
        None => scope.within(part, body),
    }
}

impl<'e, S: Reports, T, P> Each<'e, S, T, Unnamed, P> {
    /// Each item in the part `name` makes of its position and the item.
    pub fn named<F: Fn(usize, &T) -> S>(self, name: F) -> Each<'e, S, T, Named<F>, P> {
        Each {
            scope: self.scope,
            unit: self.unit,
            items: self.items,
            names: Named(name),
            policy: self.policy,
        }
    }
}

impl<S: Reports, T, N: Names<T, S>, P> Each<'_, S, T, N, P> {
    // One item after a safe point, in its part if it is named, counted once it is done.
    fn one<R, E: Interrupting>(
        scope: &Scope<'_, S>,
        count: Option<Work<'_, S>>,
        names: &N,
        index: usize,
        item: T,
        f: impl FnOnce(T, &Scope<'_, S>) -> Result<R, E>,
    ) -> Result<R, E> {
        scope.check()?;
        match names.name(index, &item) {
            Some(name) => part(scope, count, name, |part| f(item, part)),
            None => {
                let done = f(item, scope)?;
                if let Some(count) = count {
                    count.advance(1);
                }
                Ok(done)
            }
        }
    }
}

impl<S: Reports, T, N: Names<T, S>> Each<'_, S, T, N, Serial> {
    /// `f` of each item and the scope it runs in, in item order, stopping at the first that fails.
    ///
    /// # Errors
    /// The call's interruption, or the first failing item's error.
    pub fn try_map<R, E: Interrupting>(
        self,
        mut f: impl FnMut(T, &Scope<'_, S>) -> Result<R, E>,
    ) -> Result<Vec<R>, E> {
        let count = self.counting();
        (self.items.into_iter().enumerate())
            .map(|(index, item)| Self::one(self.scope, count, &self.names, index, item, &mut f))
            .collect()
    }

    /// As [`try_map`](Self::try_map), for an `f` that returns nothing.
    ///
    /// # Errors
    /// The call's interruption, or the first failing item's error.
    pub fn try_for_each<E: Interrupting>(
        self,
        f: impl FnMut(T, &Scope<'_, S>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.try_map(f).map(drop)
    }
}

#[cfg(feature = "rayon")]
pub use parallel::{Ordered, Prepared};

#[cfg(feature = "rayon")]
mod parallel {
    use std::cmp::Reverse;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{Each, Named, Names, Serial};
    use crate::parallel::Threads;
    use crate::{Interrupting, Reports, Scope};

    impl<'e, S: Reports, T, N> Each<'e, S, T, N, Serial> {
        /// The items under `threads`, the pool deciding which run at once.
        pub fn in_parallel(self, threads: Threads) -> Each<'e, S, T, N, Threads> {
            Each {
                scope: self.scope,
                unit: self.unit,
                items: self.items,
                names: self.names,
                policy: threads,
            }
        }
    }

    impl<S: Reports, T: Send, N: Names<T, S> + Sync> Each<'_, S, T, N, Threads> {
        /// `f` of each item and the scope it runs in, the results in item order. Once an item
        /// fails, the items after it stop starting, as
        /// [`try_for_each_item`](Threads::try_for_each_item) says.
        ///
        /// # Errors
        /// The first failing item's error, the call's interruption among them.
        pub fn try_map<R: Send, E: Interrupting + Send>(
            self,
            f: impl Fn(T, &Scope<'_, S>) -> Result<R, E> + Sync,
        ) -> Result<Vec<R>, E> {
            let count = self.counting();
            let mut slots: Vec<(Option<T>, Option<R>)> = self
                .items
                .into_iter()
                .map(|item| (Some(item), None))
                .collect();
            self.policy.try_for_each_item(
                &mut slots[..],
                |index, (item, done): &mut (Option<T>, Option<R>)| {
                    let item = item.take().expect("an item runs once");
                    *done = Some(Self::one(self.scope, count, &self.names, index, item, &f)?);
                    Ok::<(), E>(())
                },
            )?;
            Ok((slots.into_iter())
                .map(|(_, done)| done.expect("every item ran"))
                .collect())
        }

        /// As [`try_map`](Self::try_map), for an `f` that returns nothing.
        ///
        /// # Errors
        /// The first failing item's error, the call's interruption among them.
        pub fn try_for_each<E: Interrupting + Send>(
            self,
            f: impl Fn(T, &Scope<'_, S>) -> Result<(), E> + Sync,
        ) -> Result<(), E> {
            self.try_map(f).map(drop)
        }
    }

    /// Items whose work is two steps: one prepared at a time, in an order, and each finished in
    /// its own part once prepared, beside the preparing of the next. For work whose first step's
    /// transients should be held one item at a time while its second step runs in parallel.
    #[must_use = "items run once they are mapped"]
    pub struct Prepared<'e, S: Reports, T, F, X, B = Serial> {
        each: Each<'e, S, T, Named<F>, Serial>,
        order: Vec<usize>,
        prepare: X,
        policy: B,
    }

    /// Named items in the order they will be prepared in.
    #[must_use = "items run once they are prepared and mapped"]
    pub struct Ordered<'e, S: Reports, T, F> {
        each: Each<'e, S, T, Named<F>, Serial>,
        order: Vec<usize>,
    }

    impl<'e, S: Reports, T, F> Each<'e, S, T, Named<F>, Serial> {
        /// The items prepared largest `key` first, so the longest second step starts first.
        pub fn largest_first<K: Ord>(self, key: impl Fn(&T) -> K) -> Ordered<'e, S, T, F> {
            let mut order: Vec<usize> = (0..self.items.len()).collect();
            order.sort_by_key(|&index| Reverse(key(&self.items[index])));
            Ordered { each: self, order }
        }

        /// `prepare` of each item, one at a time in item order, in the scope that counts them.
        pub fn prepare_serially<P, E, X>(self, prepare: X) -> Prepared<'e, S, T, F, X>
        where
            X: FnMut(T, &Scope<'_, S>) -> Result<P, E>,
        {
            let order = (0..self.items.len()).collect();
            Ordered { each: self, order }.prepare_serially(prepare)
        }
    }

    impl<'e, S: Reports, T, F> Ordered<'e, S, T, F> {
        /// `prepare` of each item, one at a time in this order, in the scope that counts them.
        pub fn prepare_serially<P, E, X>(self, prepare: X) -> Prepared<'e, S, T, F, X>
        where
            X: FnMut(T, &Scope<'_, S>) -> Result<P, E>,
        {
            Prepared {
                each: self.each,
                order: self.order,
                prepare,
                policy: Serial,
            }
        }
    }

    impl<'e, S: Reports, T, F, X> Prepared<'e, S, T, F, X, Serial> {
        /// The second step under `threads`: every thread of the pool takes prepared items as
        /// they come; a count runs at most that many at once, the preparing thread among them.
        /// Under [`Threads::All`] prepared items queue without bound where preparing outpaces
        /// finishing: give a count where a prepared item is large.
        pub fn in_parallel(self, threads: Threads) -> Prepared<'e, S, T, F, X, Threads> {
            Prepared {
                each: self.each,
                order: self.order,
                prepare: self.prepare,
                policy: threads,
            }
        }
    }

    impl<S: Reports + Send, T: Send, F: Fn(usize, &T) -> S + Sync, X>
        Prepared<'_, S, T, F, X, Threads>
    {
        /// `finish` of what `prepare` made of each item, in the item's part, the results in item
        /// order. Preparing stops at a safe point that interrupts or at the first `prepare` that
        /// fails; the items prepared before it still finish.
        ///
        /// # Errors
        /// The call's interruption or the failing `prepare`'s error; else the error of the first
        /// item, in item order, whose `finish` failed.
        pub fn try_map<P: Send, R: Send, E: Interrupting + Send>(
            self,
            finish: impl Fn(P, &Scope<'_, S>) -> Result<R, E> + Sync,
        ) -> Result<Vec<R>, E>
        where
            X: FnMut(T, &Scope<'_, S>) -> Result<P, E> + Send,
        {
            let Prepared {
                each,
                order,
                mut prepare,
                policy,
            } = self;
            let (scope, names) = (each.scope, &each.names);
            let count = each.counting();
            // Finishing beside the preparing thread at once: unbounded under the whole pool,
            // whose size bounds what runs.
            let beside = match policy {
                Threads::All => usize::MAX,
                Threads::Count(_) => policy.tasks() - 1,
            };
            let running = AtomicUsize::new(0);
            let mut results: Vec<Option<Result<R, E>>> =
                (each.items.iter().map(|_| None)).collect();
            // Each item beside where its result goes, taken once, in the order asked for.
            let mut slots: Vec<_> = (each.items.into_iter().zip(&mut results).map(Some)).collect();
            let queue = (order.into_iter()).map(|index| {
                (
                    index,
                    slots[index].take().expect("an item is prepared once"),
                )
            });
            let (finish, running) = (&finish, &running);
            // Each item prepared as it is asked for, and what finishes it.
            let mut steps = queue.map(|(index, (item, result))| {
                scope.check()?;
                let part = (names.0)(index, &item);
                let prepared = prepare(item, scope)?;
                Ok::<_, E>(move || {
                    *result = Some(super::part(scope, count, part, |part| {
                        finish(prepared, part)
                    }));
                })
            });
            if beside == 0 {
                // One thread stays on the calling thread and asks no pool.
                steps.try_for_each(|step| step.map(|finish| finish()))?;
            } else {
                rayon::scope(|pool| {
                    steps.try_for_each(|step| {
                        let finish = step?;
                        if running.load(Ordering::Relaxed) < beside {
                            running.fetch_add(1, Ordering::Relaxed);
                            pool.spawn(move |_| {
                                finish();
                                running.fetch_sub(1, Ordering::Relaxed);
                            });
                        } else {
                            finish();
                        }
                        Ok::<(), E>(())
                    })
                })?;
            }
            (results.into_iter())
                .map(|result| result.expect("every prepared item finished"))
                .collect()
        }
    }
}
