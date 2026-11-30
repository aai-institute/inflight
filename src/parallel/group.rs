//! Items grouped by key, stable: each key's items in input order, the keys in order, returned as
//! where each key's run starts and the order as a [`Permutation`], with any columns carried into
//! the grouped order. Grouping places each item's index once, and nothing outside this module
//! builds a `Permutation`, so it is one by construction.

use super::disjoint::mark_listed;
use super::{Blocks, ListedIndex, Pieces, Places, Split, Threads};

/// Items per chunk of a grouping's count, at least, and positions per task of a [`Permutation`]'s
/// gather or scatter under `All` (a count cuts those by its share). A count's chunks are also at
/// most one a task, so on within's 3-FE panel shuffled at 12 threads, a thread's share of the rows
/// above 2^14 rows a thread, the grain does not move them. On the panel's row order, 160M rows at
/// 4 threads, medians of 5 with the grains rotated, every grain from 2^10 to 2^18 lies within the
/// others' spread in each loop (gathers of `f64` 0.263–0.293 s, scatters 0.267–0.292, in one
/// session).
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
/// Columns carried through a grouping's two passes at most, in each item's entry; more are gathered
/// through the order after. within's 3-FE panel shuffled carries two: at 160M rows, 12 threads,
/// design 0.636 → 0.385 s against gathering them (prototype aai-institute/inflight#54).
const CARRIED: usize = 2;

/// A permutation of `0..n`: position `k` holds its image `image[k]`, and no two positions share
/// one. Only the grouping builds it ([`Threads::group_by_key`] and
/// [`Threads::group_by_key_carrying`]), placing each index once; debug builds check it.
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
        let (offsets, order, _) = self.group_by_key_carrying::<I, u32>(keys, n_keys, &[]);
        (offsets, order)
    }

    /// [`group_by_key`](Self::group_by_key), with each of `columns` in the grouped order:
    /// `carried[c][k] = columns[c][image[k]]`. Past one pass the first two columns ride with the
    /// items through both passes, read in input order, instead of gathered after; in one pass, and
    /// past two columns, they are gathered through the order.
    ///
    /// # Panics
    /// If a key is not below `n_keys`, an index does not fit `I`, or a column is not as long as
    /// the keys.
    pub fn group_by_key_carrying<I: ListedIndex, T: Copy + Default + Send + Sync>(
        self,
        keys: &[u32],
        n_keys: usize,
        columns: &[&[T]],
    ) -> (Vec<usize>, Permutation<I>, Vec<Vec<T>>) {
        let (carried, rest) = columns.split_at(columns.len().min(CARRIED));
        let (offsets, order, mut out) = match *carried {
            [] => self.carry::<I, T, 0>(keys, n_keys, []),
            [a] => self.carry(keys, n_keys, [a]),
            [a, b] => self.carry(keys, n_keys, [a, b]),
            _ => unreachable!("at most {CARRIED} columns carried"),
        };
        out.extend(rest.iter().map(|column| order.gather(self, column)));
        (offsets, order, out)
    }

    /// The grouping, each of `columns` carried in the items' entries past one pass.
    fn carry<I: ListedIndex, T: Copy + Default + Send + Sync, const N: usize>(
        self,
        keys: &[u32],
        n_keys: usize,
        columns: [&[T]; N],
    ) -> (Vec<usize>, Permutation<I>, Vec<Vec<T>>) {
        let n = keys.len();
        let fits = I::fits(n.saturating_sub(1));
        assert!(fits, "every index fits the order's index type");
        assert!(
            columns.iter().all(|c| c.len() == n),
            "a column as long as the keys"
        );
        let mut offsets = vec![0; n_keys + 1];
        offsets[n_keys] = n;
        let mut order = vec![I::from_usize(0); n];
        if n_keys <= ONE_PASS_KEYS {
            let by_key = |&k: &u32| k as usize;
            // A chunk of at least as many items as keys holds its row of counts in 8 B/obs at most.
            let grain = GRAIN.max(n_keys);
            let places = self.tally(grain, keys, by_key, &mut offsets[..n_keys], 0);
            fill(&places, keys, by_key, |i, _| I::from_usize(i), &mut order);
            let order = Permutation::placed(order.into_boxed_slice());
            let carried = columns.map(|column| order.gather(self, column));
            return (offsets, order, carried.into());
        }
        let n_ranges = n_keys.div_ceil(1 << RANGE_BITS);
        let mut range_starts = vec![n; n_ranges + 1];
        let by_range = |&k: &u32| (k >> RANGE_BITS) as usize;
        let starts = &mut range_starts[..n_ranges];
        let places = self.tally(GRAIN, keys, by_range, starts, 0);
        // Each item's key, index and carried values, placed by range in one pass.
        let mut entries = vec![(0, I::from_usize(0), [T::default(); N]); n];
        let entry = |i, &k: &u32| (k, I::from_usize(i), columns.map(|column| column[i]));
        fill(&places, keys, by_range, entry, &mut entries);
        let mut carried = [(); N].map(|()| vec![T::default(); n]);
        let ranges = (
            Pieces::new(&entries[..], &range_starts),
            Pieces::new(&mut order[..], &range_starts),
            Pieces::new(Carried::new(&mut carried, n), &range_starts),
            Blocks::new(&mut offsets[..n_keys], 1 << RANGE_BITS),
        );
        // A range of more than a task's share of the items, as many keys hold, splits across the
        // threads its task leaves it, of the ranges running at once: all of them under `All`.
        let share = n.div_ceil(self.tasks());
        let within = self.within_task(self.tasks().min(n_ranges));
        self.for_each_item(ranges, |r, (entries, order, carried, (first, offsets))| {
            let by_key = |&(k, _, _): &(u32, I, [T; N])| k as usize - first;
            let places = within.tally(share, entries, by_key, offsets, range_starts[r]);
            if N == 0 {
                return fill(&places, entries, by_key, |_, &(_, i, _)| i, order);
            }
            // Each entry's index and values placed once, packed, then split into their outputs:
            // one read of the range's entries, whatever the columns.
            let mut packed = vec![(I::from_usize(0), [T::default(); N]); entries.len()];
            fill(
                &places,
                entries,
                by_key,
                |_, &(_, i, values)| (i, values),
                &mut packed,
            );
            let parts = (&packed[..], order, carried);
            within.for_each_chunk(parts, GRAIN, |_, (packed, order, mut carried)| {
                for (k, &(i, values)) in packed.iter().enumerate() {
                    order[k] = i;
                    (carried.outs.iter_mut())
                        .zip(values)
                        .for_each(|(out, v)| out[k] = v);
                }
            });
        });
        let order = Permutation::placed(order.into_boxed_slice());
        (offsets, order, carried.into())
    }

    /// Where each of `items`' entries goes, grouped by `key(item)` in input order: `offsets[k]`
    /// where key `k`'s entries start, after `base`, one offset a key; in chunks of at least
    /// `grain` items.
    fn tally<T: Sync>(
        self,
        grain: usize,
        items: &[T],
        key: impl Fn(&T) -> usize + Sync,
        offsets: &mut [usize],
        base: usize,
    ) -> Places {
        let places = self.places(items, grain, offsets.len(), |_, items, counts| {
            items.iter().for_each(|item| counts[key(item)] += 1);
        });
        for (o, p) in offsets.iter_mut().zip(places.offsets()) {
            *o = base + p;
        }
        places
    }
}

/// `out` holds `entry(i, item)` of each of `items`, where `places`, tallied by `key`, puts it.
fn fill<T: Sync, O: Send>(
    places: &Places,
    items: &[T],
    key: impl Fn(&T) -> usize + Sync,
    entry: impl Fn(usize, &T) -> O + Sync,
    out: &mut [O],
) {
    places.place(items, out, |start, items, slots| {
        for (i, item) in (start..).zip(items) {
            slots.push(key(item), entry(i, item));
        }
    });
}

/// The outputs of carried columns, of one length, cut together; `len` holds it when there are none.
struct Carried<'c, T, const N: usize> {
    outs: [&'c mut [T]; N],
    len: usize,
}

impl<'c, T, const N: usize> Carried<'c, T, N> {
    fn new(outs: &'c mut [Vec<T>; N], len: usize) -> Self {
        Self {
            outs: outs.each_mut().map(|out| &mut out[..len]),
            len,
        }
    }
}

impl<'c, T: Send, const N: usize> Split for Carried<'c, T, N> {
    type Item = [&'c mut T; N];
    fn n_items(&self) -> usize {
        self.len
    }
    fn split_at(self, mid: usize) -> (Self, Self) {
        let mut left = self.outs;
        let right = std::array::from_fn(|c| {
            let (l, r) = std::mem::take(&mut left[c]).split_at_mut(mid);
            left[c] = l;
            r
        });
        let (left, right) = ((left, mid), (right, self.len - mid));
        let part = |(outs, len)| Self { outs, len };
        (part(left), part(right))
    }
    fn into_item(self) -> Self::Item {
        self.outs.map(|out| &mut out[0])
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

    /// Columns carried through the grouping are the gathered ones, the offsets and order as
    /// [`Threads::group_by_key`]'s, under every budget: in one pass and in two, keys spread or
    /// packed into one range, as many columns as are carried and one more, indices `u32` or
    /// `usize`.
    #[rstest::rstest]
    fn carried_columns_are_the_gathered_ones_under_every_budget(
        #[values(ONE_PASS_KEYS, ONE_PASS_KEYS + 1)] n_keys: usize,
        #[values(false, true)] packed: bool,
        #[values(1, CARRIED + 1)] n_columns: usize,
    ) {
        let n = 300_000;
        let keys: Vec<u32> = (0..n)
            .map(|i| match packed && i % 10 != 0 {
                true => (i * 7_919) % n_keys.min(1 << RANGE_BITS),
                false => (i * 7_919 + i / 3) % n_keys,
            } as u32)
            .collect();
        let columns: Vec<Vec<u32>> = (0..n_columns)
            .map(|c| (0..n).map(|i| ((i * (31 + c)) % 997) as u32).collect())
            .collect();
        let columns: Vec<&[u32]> = columns.iter().map(Vec::as_slice).collect();
        let (offsets, order) = Threads::ONE.group_by_key::<u32>(&keys, n_keys);
        let gathered: Vec<Vec<u32>> = (columns.iter())
            .map(|c| order.gather(Threads::ONE, c))
            .collect();
        let count = |n| Threads::Count(NonZeroUsize::new(n).unwrap());
        let budgets = [Threads::All, Threads::ONE, count(2), count(3), count(7)];
        let carried = assert_pool_independent(|| {
            budgets.map(|threads| {
                let (offsets, order, carried) =
                    threads.group_by_key_carrying::<u32, _>(&keys, n_keys, &columns);
                let (_, wide, wide_carried) =
                    threads.group_by_key_carrying::<usize, _>(&keys, n_keys, &columns);
                let wide: Vec<u32> = wide.image().iter().map(|&i| i as u32).collect();
                assert_eq!(
                    (wide, wide_carried),
                    (order.image().to_vec(), carried.clone())
                );
                (offsets, order.image().to_vec(), carried)
            })
        });
        for (threads, carried) in budgets.iter().zip(carried) {
            let want = (offsets.clone(), order.image().to_vec(), gathered.clone());
            assert_eq!(carried, want, "{threads:?}");
        }
    }

    #[test]
    #[should_panic(expected = "a column as long as the keys")]
    fn a_column_unlike_the_keys_panics() {
        let _ = Threads::ONE.group_by_key_carrying::<u32, u32>(&[0, 1], 2, &[&[0]]);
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
