//! One slice written by many tasks at once, each slot by one task: through a claim on a set of
//! items no other set holds, the sets checked once, when built, and each handed out once; through
//! a [`Permutation`]'s images, which only the grouping builds, each index placed once; or through
//! a chunk's runs of [`Places`](super::Places)' output, each run inside its tally. A gather fills
//! a new vector's spare capacity, every slot written before the vector takes its length.
#![allow(
    unsafe_code,
    reason = "claims of one slice, each set's items to one claim; a permutation's images and a \
              chunk's runs, each slot written by one task; a gather's spare capacity, every slot \
              written before its length is set"
)]

use std::marker::PhantomData;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::group::GRAIN;
use super::{Permutation, Threads};

/// Sets of indices below `n`, no index in two: each a run of consecutive indices storing none, or
/// listed.
#[derive(Clone, Debug)]
pub struct Partition<I> {
    n: usize,
    listed: Box<[I]>,
    /// Each set, a listed one by where its indices start in `listed`.
    sets: Box<[Stored]>,
}

/// A set as [`Partition::new`] takes it: a listed one takes the next `len` listed indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Set {
    /// Indices `start..start + len`.
    Run {
        /// Its first index.
        start: usize,
        /// Its indices.
        len: usize,
    },
    /// The next `len` listed indices.
    Listed {
        /// Its indices.
        len: usize,
    },
}

/// A set's indices.
#[derive(Clone, Copy, Debug)]
pub enum Members<'p, I> {
    /// Indices `start..start + len`.
    Run {
        /// Its first index.
        start: usize,
        /// Its indices.
        len: usize,
    },
    /// The indices listed.
    Listed(&'p [I]),
}

#[derive(Clone, Copy, Debug)]
enum Stored {
    Run { start: usize, len: usize },
    Listed { start: usize, len: usize },
}

impl<I: ListedIndex> Partition<I> {
    /// `sets` of indices below `n`, the listed ones taking `listed` in turn. Allocates `n` bits
    /// once the runs are known to be below `n`.
    ///
    /// # Errors
    /// Unless the listed sets take all of `listed`, every index is below `n` and none is in two
    /// sets.
    pub fn new(
        n: usize,
        listed: Box<[I]>,
        sets: impl IntoIterator<Item = Set>,
    ) -> Result<Self, PartitionError> {
        let mut end = 0usize;
        let sets = (sets.into_iter())
            .map(|set| match set {
                Set::Run { start, len } => match start.checked_add(len) {
                    Some(run_end) if run_end <= n => Ok(Stored::Run { start, len }),
                    _ => Err(PartitionError::OutOfBounds),
                },
                Set::Listed { len } => {
                    let start = end;
                    end = end.checked_add(len).ok_or(PartitionError::ListedCount)?;
                    Ok(Stored::Listed { start, len })
                }
            })
            .collect::<Result<Box<[Stored]>, _>>()?;
        if end != listed.len() {
            return Err(PartitionError::ListedCount);
        }
        let partition = Self { n, listed, sets };
        let mut seen = vec![0u64; n.div_ceil(64)];
        for k in 0..partition.len() {
            match partition.members(k) {
                Members::Run { start, len } => mark(&mut seen, start..start + len)?,
                Members::Listed(listed) => mark_listed(&mut seen, n, listed)?,
            }
        }
        Ok(partition)
    }
}

/// Marks each of `listed` in `seen`, each below `n`.
pub(super) fn mark_listed<I: ListedIndex>(
    seen: &mut [u64],
    n: usize,
    listed: &[I],
) -> Result<(), PartitionError> {
    listed
        .iter()
        .try_for_each(|&i| match i.to_u64() < n as u64 {
            true => mark(seen, index(i)..index(i) + 1),
            false => Err(PartitionError::OutOfBounds),
        })
}

/// Marks `run` in `seen`, one bit per index, a word at a time; an index marked already is in two
/// sets.
fn mark(seen: &mut [u64], run: std::ops::Range<usize>) -> Result<(), PartitionError> {
    let mut i = run.start;
    while i < run.end {
        let (word, low) = (i / 64, i % 64);
        let high = (run.end - word * 64).min(64);
        let bits = (u64::MAX >> (64 - (high - low))) << low;
        let clash = seen[word] & bits;
        if clash != 0 {
            let first = word * 64 + clash.trailing_zeros() as usize;
            return Err(PartitionError::Overlap(first));
        }
        seen[word] |= bits;
        i = word * 64 + high;
    }
    Ok(())
}

/// Why [`Partition::new`] rejects its sets.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartitionError {
    /// An index is not below `n`, or a run's end overflows.
    OutOfBounds,
    /// The listed sets take fewer or more indices than are listed.
    ListedCount,
    /// The index is in two sets.
    Overlap(usize),
}

impl std::fmt::Display for PartitionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OutOfBounds => f.write_str("an index is not below the bound"),
            Self::ListedCount => f.write_str("the listed sets do not take every listed index"),
            Self::Overlap(i) => write!(f, "index {i} is in two sets"),
        }
    }
}

impl std::error::Error for PartitionError {}

impl<I> Partition<I> {
    /// The bound every index is below.
    #[must_use]
    pub const fn n(&self) -> usize {
        self.n
    }

    /// Its sets.
    #[must_use]
    pub fn len(&self) -> usize {
        self.sets.len()
    }

    /// Whether it has no set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sets.is_empty()
    }

    /// Set `k`'s indices.
    #[must_use]
    pub fn members(&self, k: usize) -> Members<'_, I> {
        match self.sets[k] {
            Stored::Run { start, len } => Members::Run { start, len },
            Stored::Listed { start, len } => Members::Listed(&self.listed[start..start + len]),
        }
    }

    /// The bytes it holds on the heap: its listed indices and its sets.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        size_of_val(&*self.listed) + size_of_val(&*self.sets)
    }

    /// The listed sets' indices, in turn.
    #[must_use]
    pub fn listed(&self) -> &[I] {
        &self.listed
    }
}

impl<I: ListedIndex> Partition<I> {
    /// Set `k`'s items of `x`, which no one else holds while the claim lives.
    ///
    /// # Panics
    /// If `x` is shorter than [`n`](Self::n) or `k` is not a set.
    pub fn claim<'a, V>(&'a self, x: &'a mut [V], k: usize) -> Claim<'a, I, V> {
        assert!(self.n <= x.len(), "every set's items inside the slice");
        // SAFETY: every member is below `n`, and `x` is borrowed for the claim alone.
        unsafe { claim(x.as_mut_ptr(), self.members(k)) }
    }
}

/// Members' items of the slice at `ptr`.
///
/// # Safety
/// The slice holds every member, and no other access touches them while the claim lives.
const unsafe fn claim<I, V>(ptr: *mut V, members: Members<'_, I>) -> Claim<'_, I, V> {
    match members {
        Members::Run { start, len } => {
            // SAFETY: the run starts inside the slice.
            let first = unsafe { ptr.add(start) };
            // SAFETY: the run's items are inside the slice, and no other access touches them.
            Claim::Run(unsafe { std::slice::from_raw_parts_mut(first, len) })
        }
        Members::Listed(members) => Claim::Scattered(Scattered {
            ptr,
            members,
            _x: PhantomData,
        }),
    }
}

/// An unsigned integer indices are stored in: a [`Partition`]'s listed sets, a
/// [`Permutation`](super::Permutation)'s images. Sealed: a [`Disjoint`] trusts that an index
/// converts alike every time.
pub trait ListedIndex: sealed::Sealed + Copy + Send + Sync {
    /// The index as a `u64`.
    fn to_u64(self) -> u64;
}

mod sealed {
    /// Only `parallel` can name it, so no other crate calls these methods through the bound; the
    /// grouping checks that every index fits before it converts one.
    pub struct Token;

    pub trait Sealed {
        /// Whether `i` fits the index.
        fn fits(i: usize, _: Token) -> bool;
        /// `i` as the index, which [`fits`](Self::fits).
        fn from_usize(i: usize, _: Token) -> Self;
    }
}

pub(super) use sealed::Token;

macro_rules! index {
    ($($t:ty),*) => {$(
        impl sealed::Sealed for $t {
            fn fits(i: usize, _: sealed::Token) -> bool {
                <$t>::try_from(i).is_ok()
            }
            #[inline(always)]
            fn from_usize(i: usize, _: sealed::Token) -> Self {
                i as $t
            }
        }
        impl ListedIndex for $t {
            #[inline(always)]
            fn to_u64(self) -> u64 {
                self as u64
            }
        }
    )*};
}

index!(u8, u16, u32, u64, usize);

/// An index already checked below `n`, which is a `usize`.
#[inline]
fn index<I: ListedIndex>(i: I) -> usize {
    i.to_u64() as usize
}

impl<I: ListedIndex> Permutation<I> {
    /// `out[k] = column[image[k]]` for each position `k`, under `threads`.
    ///
    /// # Panics
    /// If `column` is not as long as the permutation.
    #[must_use]
    pub fn gather<T: Copy + Send + Sync>(&self, threads: Threads, column: &[T]) -> Vec<T> {
        let image = self.image();
        let n = image.len();
        assert_eq!(column.len(), n, "a value for each image");
        // Written in chunks into the output's spare capacity, not into default slots: on 160M `f64`
        // at 4 threads, 0.14 s against 0.15 s.
        let mut out = Vec::with_capacity(n);
        threads.for_each_chunk(
            (image, &mut out.spare_capacity_mut()[..n]),
            GRAIN,
            |_, (image, slots)| {
                for (slot, &i) in slots.iter_mut().zip(image) {
                    slot.write(column[index(i)]);
                }
            },
        );
        // SAFETY: `for_each_chunk` runs the loop once on each chunk, and the chunks together are
        // the first `n` slots, cut at the same points as `image`, which is `n` long; so the loop
        // writes every slot before the length is set. A panic in a chunk leaves the length at zero.
        unsafe { out.set_len(n) };
        out
    }

    /// `out[image[k]] = values[k]` for each position `k`, under `threads`: the inverse of
    /// [`gather`](Self::gather).
    ///
    /// # Panics
    /// If `values` or `out` is not as long as the permutation.
    pub fn scatter<T: Copy + Send + Sync>(&self, threads: Threads, values: &[T], out: &mut [T]) {
        let image = self.image();
        assert_eq!(values.len(), image.len(), "a value for each position");
        assert_eq!(out.len(), image.len(), "a slot for each image");
        let out = OneWriter::new(out);
        threads.for_each_chunk((image, values), GRAIN, |_, (image, values)| {
            for (&i, &v) in image.iter().zip(values) {
                // SAFETY: each image is below the length of `out`, and no two positions share one
                // (only the grouping builds a permutation, placing each index once), so each slot
                // is written once, by the one task holding its position.
                unsafe { out.write(index(i), v) };
            }
        });
    }
}

/// A slice that tasks write at once, each slot by one writer, as each [`write`](Self::write)'s
/// caller promises.
pub(crate) struct OneWriter<'o, T> {
    ptr: *mut T,
    _out: PhantomData<&'o mut [T]>,
}

// SAFETY: tasks reach the slots only through `write`, whose callers promise each slot one writer.
unsafe impl<T: Send> Sync for OneWriter<'_, T> {}

impl<'o, T> OneWriter<'o, T> {
    pub(crate) fn new(out: &'o mut [T]) -> Self {
        Self {
            ptr: out.as_mut_ptr(),
            _out: PhantomData,
        }
    }

    /// `value` into slot `i`, dropping the value it held.
    ///
    /// # Safety
    /// `i` is below the slice's length, and no other task touches slot `i` meanwhile.
    #[inline(always)]
    pub(crate) unsafe fn write(&self, i: usize, value: T) {
        // SAFETY: as the caller promises; the slot holds a value, which the write drops.
        unsafe { *self.ptr.add(i) = value };
    }
}

/// A slice that tasks write at once, each through the [`Claim`]s of sets [`claims`](Self::claims)
/// hands it.
pub struct Disjoint<'x, I, V> {
    ptr: *mut V,
    partition: &'x Partition<I>,
    next: AtomicUsize,
    _x: PhantomData<&'x mut [V]>,
}

// SAFETY: a `&mut [V]` moves between threads when `V` does, a `&[I]` when `I` is `Sync`, and each
// set's items go to one claim.
unsafe impl<I: Sync, V: Send> Sync for Disjoint<'_, I, V> {}

impl<'x, I: ListedIndex, V> Disjoint<'x, I, V> {
    /// `x`, shared by `partition`'s sets until this drops.
    ///
    /// # Panics
    /// If `x` is shorter than the partition's [`n`](Partition::n).
    pub fn new(x: &'x mut [V], partition: &'x Partition<I>) -> Self {
        assert!(
            partition.n() <= x.len(),
            "every set's items inside the slice"
        );
        Self {
            ptr: x.as_mut_ptr(),
            partition,
            next: AtomicUsize::new(0),
            _x: PhantomData,
        }
    }

    /// Each set no one holds yet, by its index with its claim, taken `batch` sets at a time (at
    /// least one) as the last batch runs out; across every call, no set is handed out twice. Run
    /// the iterator to its end: dropped before, it leaves the rest of its batch to no one.
    pub fn claims(&self, batch: usize) -> impl Iterator<Item = (usize, Claim<'_, I, V>)> + '_ {
        self.claims_by(move |_| batch)
    }

    /// [`claims`](Self::claims) in batches of a length the caller chooses, such as by the sets'
    /// work: `batch(k)` sets from set `k` on, at least one and at most those left. `batch` should
    /// be cheap and without side effects, as it runs again where another call takes set `k` first.
    ///
    /// ```
    /// use inflight::parallel::{Disjoint, Partition, Set};
    ///
    /// // Two large sets before six small ones, and the items up to each set's end.
    /// let ends = [40, 80, 81, 82, 83, 84, 85, 86];
    /// let start = |k: usize| if k == 0 { 0 } else { ends[k - 1] };
    /// let runs = (0..8).map(|k| Set::Run { start: start(k), len: ends[k] - start(k) });
    /// let partition = Partition::<u32>::new(86, Box::new([]), runs)?;
    /// let mut x = [0; 86];
    /// let x = Disjoint::new(&mut x, &partition);
    ///
    /// // Batches of at most 10 items or one set: each large set alone, the small ones together.
    /// let batch = |k| ends[k..].partition_point(|&end| end <= start(k) + 10);
    /// assert_eq!([0, 1, 2].map(batch), [0, 0, 6]);
    /// assert_eq!(x.claims_by(batch).count(), 8);
    /// # Ok::<(), inflight::parallel::PartitionError>(())
    /// ```
    pub fn claims_by(
        &self,
        batch: impl Fn(usize) -> usize,
    ) -> impl Iterator<Item = (usize, Claim<'_, I, V>)> {
        let mut held = 0..0;
        std::iter::from_fn(move || {
            if held.is_empty() {
                held = self.next_batch(&batch)?;
            }
            let k = held.next()?;
            Some((k, self.claim(k)))
        })
    }

    /// The next sets no one holds yet, `batch` of the first of them, at least that one; `None` once
    /// every set is held.
    fn next_batch(&self, batch: impl Fn(usize) -> usize) -> Option<std::ops::Range<usize>> {
        let len = self.partition.len();
        let take = |start: usize| (start < len).then(|| start + batch(start).clamp(1, len - start));
        let mut start = self.next.load(Ordering::Relaxed);
        loop {
            let end = take(start)?;
            // Not the weak one, which would run `batch` again for nothing.
            match (self.next).compare_exchange(start, end, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return Some(start..end),
                Err(now) => start = now,
            }
        }
    }

    /// Set `k`'s claim; handed out once, as no other set holds its items.
    fn claim(&self, k: usize) -> Claim<'_, I, V> {
        // SAFETY: every member is below `n`, inside the slice, and set `k` goes to one claim.
        unsafe { claim(self.ptr, self.partition.members(k)) }
    }
}

/// One set's items of a [`Disjoint`] slice.
pub enum Claim<'s, I, V> {
    /// A run's items, in place.
    Run(&'s mut [V]),
    /// A listed set's items.
    Scattered(Scattered<'s, I, V>),
}

/// A listed set's items, by their place in the set.
pub struct Scattered<'s, I, V> {
    ptr: *mut V,
    members: &'s [I],
    _x: PhantomData<&'s mut V>,
}

impl<I: ListedIndex, V: Copy> Scattered<'_, I, V> {
    /// Its items.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.members.len()
    }

    /// Whether it has no item.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    /// Its `k`th item.
    #[must_use]
    pub fn get(&self, k: usize) -> V {
        // SAFETY: a member is below `n`, inside the slice.
        let item = unsafe { self.ptr.add(index(self.members[k])) };
        // SAFETY: no other claim writes it.
        unsafe { item.read() }
    }

    /// Sets its `k`th item.
    pub fn set(&mut self, k: usize, value: V) {
        // SAFETY: a member is below `n`, inside the slice.
        let item = unsafe { self.ptr.add(index(self.members[k])) };
        // SAFETY: no other claim reads or writes it.
        unsafe { item.write(value) }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    /// Runs `0..3` and `7..9` with listed `{3, 6}`, `{5}` and `{4}`, on 9 items.
    fn partition() -> Partition<u32> {
        let sets = [
            Set::Run { start: 0, len: 3 },
            Set::Listed { len: 2 },
            Set::Run { start: 7, len: 2 },
            Set::Listed { len: 1 },
            Set::Listed { len: 1 },
        ];
        Partition::new(9, Box::new([3, 6, 5, 4]), sets).expect("a partition")
    }

    #[test]
    fn sets_come_back_as_built() {
        let partition = partition();
        assert!(matches!(partition.members(1), Members::Listed([3, 6])));
        assert!(matches!(
            partition.members(2),
            Members::Run { start: 7, len: 2 }
        ));
        let mut x = [0usize; 9];
        if let Claim::Scattered(mut set) = partition.claim(&mut x, 1) {
            set.set(1, 7);
        }
        assert_eq!(x[6], 7);
    }

    #[rstest]
    #[case::runs_overlap(vec![Set::Run { start: 0, len: 4 }, Set::Run { start: 3, len: 1 }], vec![], PartitionError::Overlap(3))]
    #[case::listed_in_a_run(vec![Set::Run { start: 0, len: 4 }, Set::Listed { len: 1 }], vec![2], PartitionError::Overlap(2))]
    #[case::listed_twice(vec![Set::Listed { len: 1 }, Set::Listed { len: 1 }], vec![5, 5], PartitionError::Overlap(5))]
    #[case::listed_past_n(vec![Set::Listed { len: 1 }], vec![9], PartitionError::OutOfBounds)]
    #[case::run_past_n(vec![Set::Run { start: 8, len: 2 }], vec![], PartitionError::OutOfBounds)]
    #[case::run_end_overflows(vec![Set::Run { start: usize::MAX, len: 2 }], vec![], PartitionError::OutOfBounds)]
    #[case::listed_left_over(vec![Set::Listed { len: 1 }], vec![1, 2], PartitionError::ListedCount)]
    #[case::listed_past_the_list(vec![Set::Listed { len: 3 }], vec![1, 2], PartitionError::ListedCount)]
    fn overlap_or_bounds_fail(
        #[case] sets: Vec<Set>,
        #[case] listed: Vec<u32>,
        #[case] error: PartitionError,
    ) {
        let partition = Partition::new(9, listed.into_boxed_slice(), sets);
        assert_eq!(partition.err(), Some(error));
    }

    #[test]
    fn runs_across_words_overlap_at_their_first_shared_index() {
        let run = |start, len| Set::Run { start, len };
        let tiled =
            Partition::<u32>::new(200, Box::new([]), [run(0, 63), run(63, 130), run(193, 7)]);
        assert_eq!(tiled.map(|p| p.len()), Ok(3));
        let sets = [run(0, 100), run(150, 50), run(64, 200 - 64)];
        let overlap = Partition::<u32>::new(200, Box::new([]), sets);
        assert_eq!(overlap.err(), Some(PartitionError::Overlap(64)));
    }

    #[test]
    fn each_set_is_claimed_once_and_written() {
        let partition = partition();
        let mut x = vec![0usize; 10];
        let shared = Disjoint::new(&mut x, &partition);
        rayon::scope(|s| {
            for _ in 0..4 {
                s.spawn(|_| {
                    for (k, claim) in shared.claims(2) {
                        match claim {
                            Claim::Run(run) => run.iter_mut().for_each(|x| *x += k + 1),
                            Claim::Scattered(mut set) => {
                                (0..set.len()).for_each(|i| set.set(i, set.get(i) + k + 1));
                            }
                        }
                    }
                });
            }
        });
        assert_eq!(x, [1, 1, 1, 2, 5, 4, 2, 3, 3, 0]);
        assert_eq!(Disjoint::new(&mut x, &partition).claims(0).count(), 5);
    }

    /// Whatever `batch` answers, none or more than are left, a batch holds a set and stays inside
    /// the partition.
    #[rstest]
    #[case::none(|_| 0, &[0, 1, 2, 3, 4])]
    #[case::by_start(|k: usize| 3 - k.min(1), &[0, 3])]
    #[case::more_than_left(|_| 4, &[0, 4])]
    #[case::most(|_| usize::MAX, &[0])]
    fn batches_hold_what_the_caller_asks(
        #[case] batch: fn(usize) -> usize,
        #[case] starts: &[usize],
    ) {
        let partition = partition();
        let mut x = [0usize; 9];
        let shared = Disjoint::new(&mut x, &partition);
        let asked = std::cell::RefCell::new(vec![]);
        let claims = shared.claims_by(|k| {
            asked.borrow_mut().push(k);
            batch(k)
        });
        assert!(claims.map(|(k, _)| k).eq(0..5));
        assert_eq!(asked.into_inner(), starts);
    }

    /// Batches of one to seven sets, by where they start, on more threads than cores.
    #[test]
    fn sets_claimed_by_uneven_batches_are_each_claimed_once() {
        const N: usize = 10_000;
        let runs = (0..N).map(|start| Set::Run { start, len: 1 });
        let partition = Partition::<u32>::new(N, Box::new([]), runs).expect("a partition");
        crate::parallel::testing::assert_pool_independent(|| {
            // Counted apart from the slice, whose writes a set claimed twice could lose.
            let claimed: Vec<AtomicUsize> = (0..N).map(|_| AtomicUsize::new(0)).collect();
            let mut x = vec![0u8; N];
            let shared = Disjoint::new(&mut x, &partition);
            rayon::scope(|s| {
                for _ in 0..rayon::current_num_threads() {
                    s.spawn(|_| {
                        for (k, _) in shared.claims_by(|k| 1 + k / 7 % 7) {
                            claimed[k].fetch_add(1, Ordering::Relaxed);
                        }
                    });
                }
            });
            assert!(claimed.into_iter().all(|times| times.into_inner() == 1));
        });
    }

    /// Another call takes the first batch while this one's length is chosen: it starts after it.
    #[test]
    fn a_batch_lost_to_another_call_starts_past_it() {
        let partition = partition();
        let mut x = [0usize; 9];
        let shared = Disjoint::new(&mut x, &partition);
        let other = std::cell::RefCell::new(vec![]);
        let claims = shared.claims_by(|k| {
            if k == 0 {
                (other.borrow_mut()).extend(shared.claims(2).take(2).map(|(k, _)| k));
            }
            3
        });
        assert!(claims.map(|(k, _)| k).eq(2..5));
        assert_eq!(other.into_inner(), [0, 1]);
    }

    /// The gather is the serial loop and a scatter inverts it, under every budget and on pools of
    /// each size, for orders grouped in one pass and in two.
    #[rstest]
    fn a_scatter_inverts_the_gather_under_every_budget(#[values(1_009, 70_001)] n_keys: u32) {
        let n = 100_003u32;
        let keys: Vec<u32> = (0..n).map(|k| (k * 7_919) % n_keys).collect();
        let (_, permutation) = Threads::All.group_by_key::<u32>(&keys, n_keys as usize);
        let column: Vec<u64> = (0..u64::from(n)).map(|k| k * 3 + 1).collect();
        let image = permutation.image();
        let serial: Vec<u64> = image.iter().map(|&i| column[i as usize]).collect();
        let count = |n| Threads::Count(std::num::NonZeroUsize::new(n).unwrap());
        let budgets = [Threads::All, Threads::ONE, count(2), count(3), count(7)];
        let round_trips = crate::parallel::testing::assert_pool_independent(|| {
            budgets.map(|threads| {
                let gathered = permutation.gather(threads, &column);
                let mut back = vec![0; column.len()];
                permutation.scatter(threads, &gathered, &mut back);
                (gathered, back)
            })
        });
        for (threads, (gathered, back)) in budgets.iter().zip(round_trips) {
            assert_eq!(gathered, serial, "{threads:?}");
            assert_eq!(back, column, "{threads:?}");
        }
    }

    #[rstest]
    #[should_panic(expected = "a value for each image")]
    #[case(3, 3)]
    #[should_panic(expected = "a value for each position")]
    #[case(2, 3)]
    #[should_panic(expected = "a slot for each image")]
    #[case(3, 2)]
    fn a_length_unlike_the_permutations_panics(#[case] values: usize, #[case] out: usize) {
        let (_, permutation) = Threads::ONE.group_by_key::<u32>(&[1, 0, 1], 2);
        if values == out {
            let _ = permutation.gather(Threads::ONE, &[0.0; 2]);
        }
        permutation.scatter(Threads::ONE, &vec![0.0; values], &mut vec![0.0; out]);
    }

    #[test]
    #[should_panic(expected = "every set's items inside the slice")]
    fn a_slice_shorter_than_n_panics() {
        let mut x = [0.0; 8];
        Disjoint::new(&mut x, &partition());
    }
}
