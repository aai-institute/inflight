//! Items grouped by key, stable: each key's items in input order, the keys in order, returned as
//! where each key's run starts and the order as a [`Permutation`]. Grouping places each item's index
//! once, and nothing outside this module builds a `Permutation`, so it is one by construction.

use super::disjoint::mark_listed;
use super::{Blocks, ListedIndex, Pieces, Threads};

/// Items per chunk of a grouping's count, at least, and positions per task of a [`Permutation`]'s
/// gather or scatter under `All` (a count cuts those by its share). A count's chunks are also at
/// most one a task, so on within's 3-FE panel shuffled at 12 threads, a thread's share of the rows
/// above 2^14 rows a thread, the grain does not move them. On the panel's row order, 160M rows at
/// 4 threads, medians of 5 with the grains rotated, every grain from 2^10 to 2^18 lies within the
/// others' spread in each loop (gathers of `f64` 0.220–0.255 s, of `u32` 0.210–0.240, scatters
/// 0.232–0.257, in one session).
pub(super) const GRAIN: usize = 1 << 14;
/// Keys up to which items are placed by key in one pass. On 40M rows at 12 threads, one pass beats
/// two up to 2^16 keys, uniform or with 90% of rows on 2^14 keys (at 2^16: 0.043 s against 0.063,
/// and 0.026 against 0.063); at 2^17 uniform keys two passes win, 0.046 s against 0.061.
const ONE_PASS_KEYS: usize = 1 << 16;
/// Keys per range of a grouping in two passes: the first places items by range, the second sorts
/// each range by key, its counts in cache. On within's 3-FE panel shuffled, 2^14 groups 160M rows
/// in 0.21 s, against 0.23–0.27 s from 2^12 to 2^16 and 0.39 s at 2^18; at 40M rows, 2^12 to 2^16
/// take 0.056–0.063 s.
const RANGE_BITS: u32 = 14;

/// A permutation of `0..n`: position `k` holds its image `image[k]`, and no two positions share
/// one. Only [`Threads::group_by_key`] builds it, placing each index once; debug builds check it.
#[derive(Clone, Debug)]
pub struct Permutation<I> {
    image: Box<[I]>,
}

impl<I: ListedIndex> Permutation<I> {
    /// `image`, whose indices the grouping placed once each.
    fn placed(image: Box<[I]>) -> Self {
        if cfg!(debug_assertions) {
            let n = image.len();
            let mut seen = vec![0; n.div_ceil(64)];
            let once = mark_listed(&mut seen, n, &image);
            assert!(once.is_ok(), "each index placed once: {once:?}");
        }
        Self { image }
    }

    /// Each position's image.
    #[must_use]
    pub fn image(&self) -> &[I] {
        &self.image
    }
}

impl Threads {
    /// The indices of `keys`' items grouped by key, stable, and where each key's run starts:
    /// key `k`'s items at `offsets[k]..offsets[k + 1]` of the order, in input order, and
    /// `offsets[n_keys]` the item count. Few keys are placed in one pass; many by ranges of keys,
    /// then by key within each range, each range under its task's share of the budget.
    ///
    /// # Panics
    /// If a key is not below `n_keys`, or an index does not fit `I`.
    pub fn group_by_key<I: ListedIndex>(
        self,
        keys: &[u32],
        n_keys: usize,
    ) -> (Vec<usize>, Permutation<I>) {
        let n = keys.len();
        let fits = I::fits(n.saturating_sub(1));
        assert!(fits, "every index fits the order's index type");
        let mut offsets = vec![0; n_keys + 1];
        offsets[n_keys] = n;
        let mut order = vec![I::from_usize(0); n];
        if n_keys <= ONE_PASS_KEYS {
            let by_key = |&k: &u32| k as usize;
            // A chunk of at least as many items as keys holds its row of counts in 8 B/obs at most.
            let grain = GRAIN.max(n_keys);
            let at = |i, _: &u32| I::from_usize(i);
            self.place_by_key(
                grain,
                keys,
                by_key,
                at,
                &mut order,
                &mut offsets[..n_keys],
                0,
            );
            return (offsets, Permutation::placed(order.into_boxed_slice()));
        }
        let n_ranges = n_keys.div_ceil(1 << RANGE_BITS);
        let mut range_starts = vec![n; n_ranges + 1];
        let mut pairs = vec![(0u32, I::from_usize(0)); n];
        let by_range = |&k: &u32| (k >> RANGE_BITS) as usize;
        let pair = |i, &k: &u32| (k, I::from_usize(i));
        let starts = &mut range_starts[..n_ranges];
        self.place_by_key(GRAIN, keys, by_range, pair, &mut pairs, starts, 0);
        let ranges = (
            Pieces::new(&pairs[..], &range_starts),
            Pieces::new(&mut order[..], &range_starts),
            Blocks::new(&mut offsets[..n_keys], 1 << RANGE_BITS),
        );
        // A range of more than a task's share of the items, as many keys hold, splits across the
        // threads its task leaves it, of the ranges running at once: all of them under `All`.
        let share = n.div_ceil(self.tasks());
        let within = self.within_task(self.tasks().min(n_ranges));
        self.for_each_item(ranges, |r, (pairs, order, (first, offsets))| {
            let by_key = |&(k, _): &(u32, I)| k as usize - first;
            let index = |_, &(_, i): &(u32, I)| i;
            within.place_by_key(share, pairs, by_key, index, order, offsets, range_starts[r]);
        });
        (offsets, Permutation::placed(order.into_boxed_slice()))
    }

    /// `out` holds `entry(i, item)` of each item, grouped by `key(item)` in input order, and
    /// `offsets[k]` is where key `k`'s entries start, after `base`, one offset a key; in chunks of
    /// at least `grain` items.
    #[allow(
        clippy::too_many_arguments,
        reason = "one pass of the grouping, named at its call"
    )]
    fn place_by_key<T: Sync, O: Send>(
        self,
        grain: usize,
        items: &[T],
        key: impl Fn(&T) -> usize + Sync,
        entry: impl Fn(usize, &T) -> O + Sync,
        out: &mut [O],
        offsets: &mut [usize],
        base: usize,
    ) {
        let places = self.places(items, grain, offsets.len(), |_, items, counts| {
            items.iter().for_each(|item| counts[key(item)] += 1);
        });
        for (o, p) in offsets.iter_mut().zip(places.offsets()) {
            *o = base + p;
        }
        places.place(items, out, |start, items, slots| {
            for (i, item) in (start..).zip(items) {
                slots.push(key(item), entry(i, item));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use super::*;
    use crate::parallel::testing::assert_pool_independent;

    /// A stable sort by key under every budget and on pools of each size: placed by key at once up
    /// to [`ONE_PASS_KEYS`] and past it by range then key, keys spread or packed into one range,
    /// indices `u32` or `usize`.
    #[rstest::rstest]
    fn items_grouped_by_key_are_a_stable_sort_under_every_budget(
        #[values(ONE_PASS_KEYS, ONE_PASS_KEYS + 1)] n_keys: usize,
        #[values(false, true)] packed: bool,
    ) {
        let n = 300_000;
        let keys: Vec<u32> = (0..n)
            .map(|i| match packed && i % 10 != 0 {
                true => (i * 7_919) % n_keys.min(1 << RANGE_BITS),
                false => (i * 7_919 + i / 3) % n_keys,
            } as u32)
            .collect();
        let mut sorted: Vec<usize> = (0..n).collect();
        sorted.sort_by_key(|&i| keys[i]);
        let mut counted = vec![0; n_keys + 1];
        keys.iter().for_each(|&k| counted[k as usize + 1] += 1);
        (1..=n_keys).for_each(|k| counted[k] += counted[k - 1]);
        let count = |n| Threads::Count(NonZeroUsize::new(n).unwrap());
        let budgets = [Threads::All, Threads::ONE, count(2), count(3), count(7)];
        let grouped = assert_pool_independent(|| {
            budgets.map(|threads| {
                let (offsets, wide) = threads.group_by_key::<usize>(&keys, n_keys);
                let (narrow_offsets, narrow) = threads.group_by_key::<u32>(&keys, n_keys);
                assert_eq!(narrow_offsets, offsets);
                let narrow: Vec<usize> = narrow.image().iter().map(|&i| i as usize).collect();
                assert_eq!(narrow, *wide.image());
                (offsets, narrow)
            })
        });
        for (threads, (offsets, order)) in budgets.iter().zip(grouped) {
            assert_eq!(order, sorted, "{threads:?}");
            assert_eq!(offsets, counted, "{threads:?}");
        }
    }

    #[test]
    #[should_panic(expected = "every index fits the order's index type")]
    fn an_index_past_the_type_panics() {
        Threads::ONE.group_by_key::<u8>(&[0; 257], 1);
    }

    #[test]
    fn indices_up_to_the_types_largest_fit() {
        let (offsets, order) = Threads::ONE.group_by_key::<u8>(&[0; 256], 1);
        assert_eq!((offsets, order.image()[255]), (vec![0, 256], 255));
    }

    #[rstest::rstest]
    #[should_panic(expected = "out of bounds")]
    fn a_key_not_below_the_key_count_panics(#[values(2, ONE_PASS_KEYS + 1)] n_keys: usize) {
        Threads::ONE.group_by_key::<u32>(&[0, n_keys as u32], n_keys);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "each index placed once")]
    fn an_index_placed_twice_panics_in_debug() {
        Permutation::placed(Box::new([0u32, 2, 0]));
    }
}
