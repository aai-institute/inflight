//! Blocks of columns for numerical kernels, whatever library holds them.
//!
//! [`MatrixMut`] is a block of columns in any layout: a slice (one column), rows of `[T; K]` (`K`
//! interleaved columns), [`ColumnMajor`] data, [`Columns`] of one slice each, and with the `faer`,
//! `ndarray` and `nalgebra` features those crates' dense matrices. A kernel takes a [`PackMut`],
//! its columns interleaved, as rows of `[T; K]` through [`with_width`] for the widths it is
//! compiled for.
//! [`by_packs`] hands any block to a kernel in packs, split as a [`Packing`] says: where it is when
//! it is one, copied in and out otherwise. It never mixes columns, so a kernel that keeps its
//! columns apart, in arithmetic that does not depend on the width, gives each the bits it would get
//! alone, whatever its layout and whichever pack it rides in. With the `rayon` feature,
//! `ParallelPacks` runs several at once. Behind the `pack` feature.

use std::fmt;
use std::marker::PhantomData;
use std::ops::Range;

use dyn_stack::{MemStack, StackReq};

use strided::{Layout, Separate, Strided};

#[cfg(feature = "faer")]
mod faer;
#[cfg(feature = "nalgebra")]
mod nalgebra;
#[cfg(feature = "ndarray")]
mod ndarray;
#[cfg(feature = "rayon")]
mod parallel_packs;
mod strided;

pub use crate::with_width;
#[cfg(feature = "rayon")]
pub use parallel_packs::ParallelPacks;

/// The widest pack a [`Packing`] makes unless told otherwise, and the widest [`with_width`]
/// dispatches without a list: 8 `f64` fill a 512-bit register.
pub const DEFAULT_MAX_WIDTH: usize = 8;

/// Runs `$body` with `const $K: usize` set to `$k`, a pack's width: one of the listed widths, or
/// `1..=DEFAULT_MAX_WIDTH` without a list. Each width compiles `$body` once; another panics.
///
/// ```
/// # use inflight::with_width;
/// let sum = |k: usize| with_width!(k, K in [1, 2, 4, 16] => K * 10);
/// assert_eq!(sum(16), 160);
/// assert_eq!(with_width!(3, K => K), 3);
/// ```
#[macro_export]
macro_rules! with_width {
    ($k:expr, $K:ident in [$($width:literal),+ $(,)?] => $body:expr) => {
        match $k {
            $(
                $width => {
                    const $K: usize = $width;
                    $body
                }
            )+
            k => panic!("width {k} is none of {:?}", [$($width),+]),
        }
    };
    ($k:expr, $K:ident => $body:expr) => {
        $crate::with_width!($k, $K in [1, 2, 3, 4, 5, 6, 7, 8] => $body)
    };
}

/// Columns interleaved in one slice, read only: entry `i` of column `c` at
/// `i * width + c`.
#[derive(Debug)]
pub struct Pack<'a, T> {
    data: &'a [T],
    width: usize,
}

// Derived, they would ask `T: Clone`.
impl<T> Clone for Pack<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Pack<'_, T> {}

/// Columns interleaved in one slice, written.
#[derive(Debug)]
pub struct PackMut<'a, T> {
    data: &'a mut [T],
    width: usize,
}

#[inline]
fn check(len: usize, width: usize) {
    assert!(
        width > 0 && len.is_multiple_of(width),
        "{len} entries are no rows of width {width}"
    );
}

impl<'a, T> Pack<'a, T> {
    /// The columns of `data`, `width` to a row.
    pub fn new(data: &'a [T], width: usize) -> Self {
        check(data.len(), width);
        Self { data, width }
    }
    /// Number of columns.
    pub fn width(&self) -> usize {
        self.width
    }
    /// Number of rows.
    pub fn rows(&self) -> usize {
        self.data.len() / self.width
    }
    /// The interleaved entries; one column's at width 1.
    pub fn as_flat(&self) -> &'a [T] {
        self.data
    }
    /// The rows; panics unless the width is `K`.
    pub fn as_rows<const K: usize>(&self) -> &'a [[T; K]] {
        assert_eq!(self.width, K, "rows of width {K}");
        self.data.as_chunks().0
    }
    /// What [`by_column`](Self::by_column) takes from its stack for `width` columns of `n_in` rows
    /// into `n_out`, `inner` being what one column's apply takes.
    pub fn by_column_scratch(width: usize, n_in: usize, n_out: usize, inner: StackReq) -> StackReq {
        match width {
            ..2 => inner,
            _ => StackReq::new::<T>(n_in)
                .and(StackReq::new::<T>(n_out))
                .and(inner),
        }
    }
    /// What [`by_packs`](Self::by_packs) takes from its stack for `width` columns of `n_in` rows
    /// into `n_out`, `kernel(width)` being what the kernel takes for a pack of `width`. Above
    /// `packing`'s widest pack it is enough for any fewer columns too.
    pub fn by_packs_scratch(
        width: usize,
        n_in: usize,
        n_out: usize,
        packing: Packing,
        kernel: impl Fn(usize) -> StackReq,
    ) -> StackReq {
        if width <= packing.max_width {
            return kernel(width);
        }
        // Not this plan's widest: split evenly, 17 columns are packs of up to 6, and 16 are of 8.
        let widest = packing.max_width;
        let side = |rows: usize| StackReq::new::<T>(rows.saturating_mul(widest));
        let kernels = (1..=widest).map(kernel).fold(StackReq::EMPTY, StackReq::or);
        side(n_in).and(side(n_out)).and(kernels)
    }
}

impl<T: Copy> Pack<'_, T> {
    /// `apply` on each column alone into `y`'s, copied out and back on `stack` unless the width
    /// is 1. `apply` writes every entry of its output and reads none first: it comes in holding
    /// anything. An error stops at its column: those before it are written, its own only at width
    /// 1. `stack` holds at least [`by_column_scratch`](Self::by_column_scratch).
    pub fn by_column<E>(
        self,
        y: PackMut<'_, T>,
        stack: &mut MemStack,
        mut apply: impl FnMut(&[T], &mut [T], &mut MemStack) -> Result<(), E>,
    ) -> Result<(), E> {
        assert_eq!(self.width, y.width, "one width on both sides");
        let width = self.width;
        if width == 1 {
            return apply(self.data, y.data, stack);
        }
        let (mut x, stack) = stack.make_with(self.rows(), |i| self.data[i * width]);
        let (mut out, stack) = stack.make_with(y.rows(), |i| y.data[i * width]);
        for c in 0..width {
            if c > 0 {
                gather(self.data, width, c, &mut x);
            }
            apply(&x, &mut out, stack)?;
            scatter(&out, y.data, width, c);
        }
        Ok(())
    }
}

impl<T: Copy + Default> Pack<'_, T> {
    /// `kernel` on every column, from these into `y`'s, which may have other rows: on both packs as
    /// they are up to `packing`'s widest, else on packs split as `packing`, each copied out and
    /// back on `stack`. [`by_packs`] does so in place, but skips a block without rows; here `kernel`
    /// runs on one, as an output has entries to write even where the input has none.
    ///
    /// `kernel` writes every entry of its output and reads none first: it comes in holding
    /// anything. Spare columns of a padded pack come in zero and are dropped. An error stops at its
    /// pack: those before it are written, its own not, unless nothing was split and `kernel` wrote
    /// to it. `stack` holds at least [`by_packs_scratch`](Self::by_packs_scratch). Panics unless
    /// `y` is as wide.
    pub fn by_packs<E>(
        self,
        mut y: PackMut<'_, T>,
        packing: Packing,
        stack: &mut MemStack,
        mut kernel: impl FnMut(Pack<'_, T>, PackMut<'_, T>, &mut MemStack) -> Result<(), E>,
    ) -> Result<(), E> {
        assert_eq!(self.width, y.width, "one width on both sides");
        if self.width <= packing.max_width {
            return kernel(self, y, stack);
        }
        let widest = carved(Via::Entries, widths(packing.packs(self.width)));
        let (mut from, stack) = stack.make_with(self.rows() * widest, |_| T::default());
        let (mut to, stack) = stack.make_with(y.rows() * widest, |_| T::default());
        let mut column = 0;
        for (width, filled) in packing.packs(self.width) {
            let from = &mut from[..self.rows() * width];
            let to = &mut to[..y.rows() * width];
            copy_columns((self, column), (PackMut::new(from, width), 0), filled);
            if filled < width {
                let rows = from.chunks_exact_mut(width);
                rows.for_each(|row| row[filled..].fill(T::default()));
            }
            kernel(Pack::new(from, width), PackMut::new(to, width), stack)?;
            copy_columns((Pack::new(to, width), 0), (y.rb_mut(), column), filled);
            column += filled;
        }
        Ok(())
    }
}

impl<'a, T> PackMut<'a, T> {
    /// The columns of `data`, `width` to a row.
    pub fn new(data: &'a mut [T], width: usize) -> Self {
        check(data.len(), width);
        Self { data, width }
    }
    /// Number of columns.
    pub fn width(&self) -> usize {
        self.width
    }
    /// Number of rows.
    pub fn rows(&self) -> usize {
        self.data.len() / self.width
    }
    /// The same pack, borrowed for a shorter while.
    pub fn rb_mut(&mut self) -> PackMut<'_, T> {
        PackMut {
            data: self.data,
            width: self.width,
        }
    }
    /// The interleaved entries; one column's at width 1.
    pub fn into_flat(self) -> &'a mut [T] {
        self.data
    }
    /// The rows; panics unless the width is `K`.
    pub fn into_rows<const K: usize>(self) -> &'a mut [[T; K]] {
        assert_eq!(self.width, K, "rows of width {K}");
        self.data.as_chunks_mut().0
    }
}

impl<T: Copy + Default> PackMut<'_, T> {
    /// `apply` on each column alone in place: [`by_packs`] in packs of one. An error stops at its
    /// column: those before it are written, its own only at width 1. `stack` holds at least
    /// [`by_column_scratch`](Self::by_column_scratch).
    pub fn by_column<E>(
        mut self,
        stack: &mut MemStack,
        mut apply: impl FnMut(&mut [T], &mut MemStack) -> Result<(), E>,
    ) -> Result<(), E> {
        by_packs(&mut self, ONE, stack, |x, stack| {
            apply(x.into_flat(), stack)
        })
    }
    /// What [`by_column`](Self::by_column) takes from its stack for `width` columns of `n` rows,
    /// `inner` being what one column's apply takes.
    pub fn by_column_scratch(width: usize, n: usize, inner: StackReq) -> StackReq {
        scratch_bound::<T>(n, width, ONE, |_| inner)
    }
}

/// Packs of one column.
const ONE: Packing = Packing::exact().up_to(1);

fn gather<T: Copy>(data: &[T], width: usize, c: usize, column: &mut [T]) {
    let rows = data.chunks_exact(width);
    column
        .iter_mut()
        .zip(rows)
        .for_each(|(to, row)| *to = row[c]);
}

/// Copies `count` columns between packs, each given with the first one copied.
fn copy_columns<T: Copy>(from: (Pack<'_, T>, usize), to: (PackMut<'_, T>, usize), count: usize) {
    let ((from, a), (to, b)) = (from, to);
    let rows = from.data.chunks_exact(from.width);
    for (to, from) in to.data.chunks_exact_mut(to.width).zip(rows) {
        let columns = to[b..b + count].iter_mut().zip(&from[a..a + count]);
        columns.for_each(|(to, &from)| *to = from);
    }
}

fn scatter<T: Copy>(column: &[T], data: &mut [T], width: usize, c: usize) {
    let rows = data.chunks_exact_mut(width);
    rows.zip(column).for_each(|(row, &from)| row[c] = from);
}

impl<'a, T> From<&'a [T]> for Pack<'a, T> {
    fn from(data: &'a [T]) -> Self {
        Self::new(data, 1)
    }
}

impl<'a, T> From<&'a Vec<T>> for Pack<'a, T> {
    fn from(data: &'a Vec<T>) -> Self {
        Self::new(data, 1)
    }
}

impl<'a, T, const K: usize> From<&'a [[T; K]]> for Pack<'a, T> {
    fn from(rows: &'a [[T; K]]) -> Self {
        Self::new(rows.as_flattened(), K)
    }
}

impl<'a, T> From<&'a mut [T]> for PackMut<'a, T> {
    fn from(data: &'a mut [T]) -> Self {
        Self::new(data, 1)
    }
}

impl<'a, T> From<&'a mut Vec<T>> for PackMut<'a, T> {
    fn from(data: &'a mut Vec<T>) -> Self {
        Self::new(data, 1)
    }
}

impl<'a, T, const K: usize> From<&'a mut [[T; K]]> for PackMut<'a, T> {
    fn from(rows: &'a mut [[T; K]]) -> Self {
        Self::new(rows.as_flattened_mut(), K)
    }
}

/// A block of columns, in any layout, written in place.
///
/// It keeps its shape while borrowed; `read_column` copies one column into `into`, `write_column`
/// copies `from` into one column and touches nothing else, and neither allocates. Each panics unless
/// `column < columns()` and the slice has `rows()` entries. [`by_packs`] reaches the entries of the
/// blocks listed [above](self) where they are, and those of a type of your own through these two.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a block of columns of `{T}`",
    label = "not a `MatrixMut<{T}>`",
    note = "a slice or `Vec` of `{T}` is one column, one of `[{T}; K]` holds `K`; pass an array as `&mut a[..]`; wrap column-major data in `ColumnMajor`, one slice per column in `Columns`",
    note = "faer 0.24's `Mat`, `MatMut`, `Col` and `ColMut`, ndarray 0.17's `ArrayRef1` and `ArrayRef2` and nalgebra 0.35's matrices are blocks behind inflight's `faer`, `ndarray` and `nalgebra` features"
)]
pub trait MatrixMut<T: Copy> {
    /// Rows.
    fn rows(&self) -> usize;
    /// Columns.
    fn columns(&self) -> usize;
    /// Copies column `column` into `into`.
    fn read_column(&self, column: usize, into: &mut [T]);
    /// Copies `from` into column `column`.
    fn write_column(&mut self, column: usize, from: &[T]);
    /// Where the entries are; its type has no public name, so only this crate's blocks say.
    #[doc(hidden)]
    fn layout_mut(&mut self) -> Layout<'_, T> {
        Layout::Opaque
    }
}

impl<T: Copy> MatrixMut<T> for [T] {
    fn rows(&self) -> usize {
        self.len()
    }
    fn columns(&self) -> usize {
        1
    }
    fn read_column(&self, column: usize, into: &mut [T]) {
        assert_eq!(column, 0, "a slice is one column");
        into.copy_from_slice(self);
    }
    fn write_column(&mut self, column: usize, from: &[T]) {
        assert_eq!(column, 0, "a slice is one column");
        self.copy_from_slice(from);
    }
    fn layout_mut(&mut self) -> Layout<'_, T> {
        Layout::Strided(PackMut::new(self, 1).into())
    }
}

/// Rows of `K` columns: one pack, unless `K` is 0.
impl<T: Copy, const K: usize> MatrixMut<T> for [[T; K]] {
    fn rows(&self) -> usize {
        self.len()
    }
    fn columns(&self) -> usize {
        K
    }
    fn read_column(&self, column: usize, into: &mut [T]) {
        assert!(column < K, "column {column} of {K}");
        assert_eq!(into.len(), self.len(), "one entry per row");
        gather(self.as_flattened(), K, column, into);
    }
    fn write_column(&mut self, column: usize, from: &[T]) {
        assert!(column < K, "column {column} of {K}");
        assert_eq!(from.len(), self.len(), "one entry per row");
        scatter(from, self.as_flattened_mut(), K, column);
    }
    fn layout_mut(&mut self) -> Layout<'_, T> {
        match K {
            0 => Layout::Opaque,
            _ => Layout::Strided(PackMut::new(self.as_flattened_mut(), K).into()),
        }
    }
}

impl<T: Copy, E> MatrixMut<T> for Vec<E>
where
    [E]: MatrixMut<T>,
{
    fn rows(&self) -> usize {
        self.as_slice().rows()
    }
    fn columns(&self) -> usize {
        self.as_slice().columns()
    }
    fn read_column(&self, column: usize, into: &mut [T]) {
        self.as_slice().read_column(column, into);
    }
    fn write_column(&mut self, column: usize, from: &[T]) {
        self.as_mut_slice().write_column(column, from);
    }
    fn layout_mut(&mut self) -> Layout<'_, T> {
        self.as_mut_slice().layout_mut()
    }
}

impl<T: Copy> MatrixMut<T> for PackMut<'_, T> {
    fn rows(&self) -> usize {
        PackMut::rows(self)
    }
    fn columns(&self) -> usize {
        self.width
    }
    fn read_column(&self, column: usize, into: &mut [T]) {
        assert!(column < self.width, "column {column} of {}", self.width);
        assert_eq!(into.len(), PackMut::rows(self), "one entry per row");
        gather(self.data, self.width, column, into);
    }
    fn write_column(&mut self, column: usize, from: &[T]) {
        assert!(column < self.width, "column {column} of {}", self.width);
        assert_eq!(from.len(), PackMut::rows(self), "one entry per row");
        scatter(from, self.data, self.width, column);
    }
    fn layout_mut(&mut self) -> Layout<'_, T> {
        Layout::Strided(self.rb_mut().into())
    }
}

/// Errors forming a [`ColumnMajor`] or [`Columns`] block.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutError {
    /// Column-major data that is no whole number of columns.
    Length {
        /// The rows of a column.
        rows: usize,
        /// The data's entries.
        found: usize,
    },
    /// A column of other rows than the first.
    Column {
        /// Its index.
        column: usize,
        /// The first column's rows.
        expected: usize,
        /// Its entries.
        found: usize,
    },
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Length { rows, found } => {
                write!(
                    f,
                    "{found} entries are no whole number of columns of {rows} rows"
                )
            }
            Self::Column {
                column,
                expected,
                found,
            } => write!(
                f,
                "column {column} has {found} entries, expected {expected}"
            ),
        }
    }
}

impl std::error::Error for LayoutError {}

/// Columns of `rows` entries one after another in `data`.
#[derive(Debug)]
pub struct ColumnMajor<'a, T> {
    data: &'a mut [T],
    rows: usize,
}

impl<'a, T> ColumnMajor<'a, T> {
    /// `data` read column-major, `rows` to a column; [`LayoutError::Length`] unless that makes a
    /// whole number of columns, none without data.
    pub fn new(data: &'a mut [T], rows: usize) -> Result<Self, LayoutError> {
        let whole = match rows {
            0 => data.is_empty(),
            rows => data.len().is_multiple_of(rows),
        };
        match whole {
            true => Ok(Self { data, rows }),
            false => Err(LayoutError::Length {
                rows,
                found: data.len(),
            }),
        }
    }

    fn count(&self) -> usize {
        self.data.len().checked_div(self.rows).unwrap_or(0)
    }

    fn column(&self, column: usize) -> std::ops::Range<usize> {
        let columns = self.count();
        assert!(column < columns, "column {column} of {columns}");
        column * self.rows..(column + 1) * self.rows
    }
}

impl<T: Copy> MatrixMut<T> for ColumnMajor<'_, T> {
    fn rows(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.count()
    }
    fn read_column(&self, column: usize, into: &mut [T]) {
        into.copy_from_slice(&self.data[self.column(column)]);
    }
    fn write_column(&mut self, column: usize, from: &[T]) {
        let column = self.column(column);
        self.data[column].copy_from_slice(from);
    }
    fn layout_mut(&mut self) -> Layout<'_, T> {
        Layout::of_columns(self.data, self.rows, self.count())
    }
}

/// One slice per column, all of the first's rows: `&mut [T]`, `Vec<T>`, `[T; N]` or any other
/// `AsMut<[T]>`.
#[derive(Debug)]
pub struct Columns<'s, T, C> {
    columns: &'s mut [C],
    element: PhantomData<fn() -> T>,
}

impl<'s, T, C: AsRef<[T]>> Columns<'s, T, C> {
    /// `columns` as a block of `T`; [`LayoutError::Column`] at the first not of the first's rows.
    pub fn new(columns: &'s mut [C]) -> Result<Self, LayoutError> {
        let rows = first_rows(columns);
        let other = (columns.iter()).position(|column| column.as_ref().len() != rows);
        match other {
            None => Ok(Self {
                columns,
                element: PhantomData,
            }),
            Some(column) => Err(LayoutError::Column {
                column,
                expected: rows,
                found: columns[column].as_ref().len(),
            }),
        }
    }
}

fn first_rows<T, C: AsRef<[T]>>(columns: &[C]) -> usize {
    columns.first().map_or(0, |column| column.as_ref().len())
}

impl<T, C: AsMut<[T]>> Separate<T> for Columns<'_, T, C> {
    fn column(&mut self, column: usize) -> &mut [T] {
        self.columns[column].as_mut()
    }
    #[cfg(feature = "rayon")]
    fn all(&mut self) -> Vec<&mut [T]> {
        self.columns.iter_mut().map(AsMut::as_mut).collect()
    }
}

impl<T: Copy, C: AsRef<[T]> + AsMut<[T]>> MatrixMut<T> for Columns<'_, T, C> {
    fn rows(&self) -> usize {
        first_rows(self.columns)
    }
    fn columns(&self) -> usize {
        self.columns.len()
    }
    fn read_column(&self, column: usize, into: &mut [T]) {
        into.copy_from_slice(self.columns[column].as_ref());
    }
    fn write_column(&mut self, column: usize, from: &[T]) {
        self.columns[column].as_mut().copy_from_slice(from);
    }
    fn layout_mut(&mut self) -> Layout<'_, T> {
        Layout::Slices(self)
    }
}

/// How [`by_packs`] splits a block's columns into packs, in order, none wider than
/// [`max_width`](Self::max_width): [`DEFAULT_MAX_WIDTH`] unless [`up_to`](Self::up_to) says
/// otherwise. A kernel compiled for widths `1..=max` takes every pack. The default is
/// [`exact`](Self::exact).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packing {
    split: Split,
    max_width: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Split {
    Exact,
    Padded,
    Even,
}

impl Default for Packing {
    fn default() -> Self {
        Self::exact()
    }
}

impl Packing {
    /// Full packs, then one of the rest's width: no column is computed that the block does not hold.
    pub const fn exact() -> Self {
        Self::of(Split::Exact)
    }
    /// As [`exact`](Self::exact), but a copied rest one short of a full pack rides in one with a
    /// spare column of `T::default()`, for kernels faster at the full width that take such a
    /// column as they would any other. A block that is a pack runs as it is, unpadded.
    pub const fn padded() -> Self {
        Self::of(Split::Padded)
    }
    /// The fewest packs, as even as the count allows: nine columns are packs of five and four.
    pub const fn even() -> Self {
        Self::of(Split::Even)
    }
    const fn of(split: Split) -> Self {
        Self {
            split,
            max_width: DEFAULT_MAX_WIDTH,
        }
    }
    /// The same split into packs of at most `max_width` columns; panics at 0.
    ///
    /// The kernel must dispatch every width up to it: [`with_width`] without a list covers
    /// `1..=DEFAULT_MAX_WIDTH`, and a width it does not list panics at run time. A test pins the
    /// two together:
    ///
    /// ```
    /// # use inflight::{pack::Packing, with_width};
    /// let packing = Packing::even().up_to(4);
    /// for width in 1..=packing.max_width() {
    ///     with_width!(width, K in [1, 2, 3, 4] => ());
    /// }
    /// ```
    pub const fn up_to(self, max_width: usize) -> Self {
        assert!(max_width > 0, "a pack holds a column");
        Self { max_width, ..self }
    }
    /// The widest pack it makes.
    pub const fn max_width(self) -> usize {
        self.max_width
    }
    /// The packs for `columns`: each one's width and how many of its columns hold the block's,
    /// the first that many. They come in at most two widths, the first pack's and the last's.
    pub fn packs(
        self,
        columns: usize,
    ) -> impl DoubleEndedIterator<Item = (usize, usize)> + ExactSizeIterator + Clone {
        let max = self.max_width;
        let count = columns.div_ceil(max);
        (0..count).map(move |p| {
            let filled = (columns - p * max).min(max);
            match self.split {
                Split::Even => {
                    let width = columns / count + usize::from(p < columns % count);
                    (width, width)
                }
                Split::Padded if filled == max - 1 => (max, filled),
                _ => (filled, filled),
            }
        })
    }
}

/// How a copied block's columns are reached.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Via {
    /// Each is a slice, where one alone runs.
    Slices,
    /// Entry by entry, or in chunks of rows.
    Entries,
    /// `read_column` and `write_column`, through a staging column.
    Staged,
}

/// `block`'s rows, columns and layout.
fn laid_out<T: Copy, M: MatrixMut<T> + ?Sized>(block: &mut M) -> (usize, usize, Layout<'_, T>) {
    (block.rows(), block.columns(), block.layout_mut())
}

/// How a block that is one pack of `width` columns is copied: `None`, in place, up to `packing`'s
/// widest pack.
fn route_pack(width: usize, packing: Packing) -> Option<Via> {
    (width > packing.max_width).then_some(Via::Entries)
}

/// How a block is copied into packs, or `None` for one that is a pack and runs in place.
fn route<T>(layout: &Layout<'_, T>, packing: Packing) -> Option<Via> {
    match layout {
        Layout::Strided(block) if block.is_pack() && block.shape[1] <= packing.max_width => None,
        Layout::Strided(block) if !block.has_columns() => Some(Via::Entries),
        Layout::Strided(_) | Layout::Slices(_) => Some(Via::Slices),
        Layout::Opaque => Some(Via::Staged),
    }
}

/// `count` cells of `T`; none, and no alignment, for zero.
fn cells<T>(count: usize) -> StackReq {
    match count {
        0 => StackReq::EMPTY,
        count => StackReq::new::<T>(count),
    }
}

/// What copying `rows` into packs of `widths` takes, `kernels` being the kernel's.
fn copied<T>(rows: usize, via: Via, widths: [usize; 2], kernels: StackReq) -> StackReq {
    cells::<T>(rows.saturating_mul(carved(via, widths))).and(kernels)
}

/// What [`by_packs`] takes for `columns` columns of `rows`, copied `via` or in place.
fn routed<T>(
    rows: usize,
    columns: usize,
    via: Option<Via>,
    packing: Packing,
    kernel: impl Fn(usize) -> StackReq,
) -> StackReq {
    if rows == 0 || columns == 0 {
        return StackReq::EMPTY;
    }
    let Some(via) = via else {
        return kernel(columns);
    };
    let widths = widths(packing.packs(columns));
    let kernels = kernel(widths[0]).or(kernel(widths[1]));
    copied::<T>(rows, via, widths, kernels)
}

/// What [`by_packs`] takes from its stack for `block` split as `packing`, `kernel(width)` being
/// what the kernel takes for a pack of `width`.
pub fn scratch_for<T: Copy, M: MatrixMut<T> + ?Sized>(
    block: &mut M,
    packing: Packing,
    kernel: impl Fn(usize) -> StackReq,
) -> StackReq {
    let (rows, columns, layout) = laid_out(block);
    routed::<T>(rows, columns, route(&layout, packing), packing, kernel)
}

/// What [`by_packs`] takes from its stack for a block that is one pack of `rows` and `width`
/// columns, as [`scratch_for`] would say of it, without the block: `kernel(width)` when it runs in
/// place, which is when `width` is at most [`Packing::max_width`], else what copying it into
/// packs takes. It is built on the rule that routes the block itself.
pub fn pack_scratch<T>(
    rows: usize,
    width: usize,
    packing: Packing,
    kernel: impl Fn(usize) -> StackReq,
) -> StackReq {
    routed::<T>(rows, width, route_pack(width, packing), packing, kernel)
}

/// What [`by_packs`] takes from its stack for any block of `rows` and at most `columns` split as
/// `packing`, in any layout.
pub fn scratch_bound<T>(
    rows: usize,
    columns: usize,
    packing: Packing,
    kernel: impl Fn(usize) -> StackReq,
) -> StackReq {
    bound::<T>(rows, columns, packing, Via::Staged, kernel)
}

/// [`scratch_bound`] of blocks copied `via`, or by a way that takes less.
fn bound<T>(
    rows: usize,
    columns: usize,
    packing: Packing,
    via: Via,
    kernel: impl Fn(usize) -> StackReq,
) -> StackReq {
    // No plan for fewer columns has a wider pack than this first one, padded or not.
    let first = packing.packs(columns.min(packing.max_width)).next();
    let Some((top, _)) = first.filter(|_| rows > 0) else {
        return StackReq::EMPTY;
    };
    let kernels = (1..=top).map(kernel).fold(StackReq::EMPTY, StackReq::or);
    copied::<T>(rows, via, [top, top], kernels)
}

/// The widths of the first and the last pack of a plan, the only two it has.
fn widths(plan: impl DoubleEndedIterator<Item = (usize, usize)>) -> [usize; 2] {
    let mut plan = plan.map(|(width, _)| width);
    let first = plan.next().unwrap_or(0);
    [first, plan.next_back().unwrap_or(first)]
}

/// The columns carved from the stack for a copy `via`: the widest pack's, and a staging column
/// after them. A column alone runs in its slice when it has one, and needs no staging.
fn carved(via: Via, [first, last]: [usize; 2]) -> usize {
    match (via, first.max(last)) {
        (Via::Slices, 1) => 0,
        (Via::Staged, widest) if widest > 1 => widest.saturating_add(1),
        (_, widest) => widest,
    }
}

/// `count` cells of `T` off `stack`, none, and no alignment asked of it, for zero.
fn carve<T: Default>(
    stack: &mut MemStack,
    count: usize,
) -> (Option<dyn_stack::DynArray<'_, T>>, &mut MemStack) {
    match count {
        0 => (None, stack),
        count => {
            let (cells, stack) = stack.make_with(count, |_| T::default());
            (Some(cells), stack)
        }
    }
}

/// Runs `kernel` on every column of `block`: the block itself when it is one pack no wider than
/// `packing` allows, else packs split as `packing`, filled from its entries or through
/// `read_column`, and written back. A column alone runs in its slice when it has one. `stack`
/// holds at least [`scratch_for`] the block.
///
/// An error stops at its pack: the packs before it are written back, the failing pack's columns
/// may be partly changed when the kernel ran in place, and the later ones are left as they were.
pub fn by_packs<T: Copy + Default, M: MatrixMut<T> + ?Sized, E>(
    block: &mut M,
    packing: Packing,
    stack: &mut MemStack,
    mut kernel: impl FnMut(PackMut<'_, T>, &mut MemStack) -> Result<(), E>,
) -> Result<(), E> {
    let (rows, columns, layout) = laid_out(block);
    if rows == 0 || columns == 0 {
        return Ok(());
    }
    let via = route(&layout, packing);
    let left = match layout {
        Layout::Strided(block) if via.is_none() => {
            return handed(&mut kernel, block.into_pack(), stack);
        }
        Layout::Strided(block) => Held::Strided(block),
        Layout::Slices(columns) => Held::Slices(columns),
        Layout::Opaque => Held::Staged(block),
    };
    let via = via.expect("only a strided block is a pack");
    in_turn(left, via, rows, packing.packs(columns), stack, kernel)
}

/// Runs `kernel` on `pack`, whose width says so at compile time if it is 1.
#[inline]
fn handed<T, E>(
    kernel: &mut impl FnMut(PackMut<'_, T>, &mut MemStack) -> Result<(), E>,
    pack: PackMut<'_, T>,
    stack: &mut MemStack,
) -> Result<(), E> {
    match pack.width {
        1 => kernel(PackMut::new(pack.data, 1), stack),
        _ => kernel(pack, stack),
    }
}

/// Runs `kernel` on the packs of `plan`, `block`'s columns in order, one after another: each copied
/// in and, unless the kernel fails, back. A column alone runs in its slice when it has one.
fn in_turn<T: Copy + Default, M: MatrixMut<T> + ?Sized, E>(
    mut block: Held<'_, T, M>,
    via: Via,
    rows: usize,
    plan: impl DoubleEndedIterator<Item = (usize, usize)> + Clone,
    stack: &mut MemStack,
    mut kernel: impl FnMut(PackMut<'_, T>, &mut MemStack) -> Result<(), E>,
) -> Result<(), E> {
    let carved = carved(via, widths(plan.clone()));
    let (mut data, stack) = carve::<T>(stack, rows.saturating_mul(carved));
    let data = data.as_deref_mut().unwrap_or_default();
    let mut first = 0;
    for (width, filled) in plan {
        let columns = first..first + filled;
        first = columns.end;
        if width == 1 {
            if let Some(alone) = block.column(columns.start) {
                kernel(PackMut::new(alone, 1), stack)?;
                continue;
            }
        }
        let (data, staging) = data.split_at_mut(rows * width);
        let mut pack = PackMut::new(data, width);
        // The first pack's spare columns come in as `carve` made them.
        if filled < width && columns.start > 0 {
            let rows = pack.data.chunks_exact_mut(width);
            rows.for_each(|row| row[filled..].fill(T::default()));
        }
        block.copy(Way::In, columns.clone(), &mut pack, staging);
        handed(&mut kernel, pack.rb_mut(), stack)?;
        block.copy(Way::Out, columns, &mut pack, staging);
    }
    Ok(())
}

/// A copied block's columns.
enum Held<'b, T, M: ?Sized> {
    Strided(Strided<'b, T>),
    Slices(&'b mut dyn Separate<T>),
    /// Through `read_column` and `write_column`, by way of a staging column.
    Staged(&'b mut M),
}

/// Whether a pack is copied in from its block, or out to it.
#[derive(Clone, Copy)]
enum Way {
    In,
    Out,
}

impl<T: Copy, M: MatrixMut<T> + ?Sized> Held<'_, T, M> {
    /// Column `column`, if it is a slice.
    fn column(&mut self, column: usize) -> Option<&mut [T]> {
        match self {
            Self::Strided(block) => block.column(column),
            Self::Slices(slices) => Some(slices.column(column)),
            Self::Staged(_) => None,
        }
    }

    /// Copies `columns` in to `pack`'s first, or back out.
    fn copy(
        &mut self,
        way: Way,
        columns: Range<usize>,
        pack: &mut PackMut<'_, T>,
        staging: &mut [T],
    ) {
        if let (Self::Staged(block), 1) = (&mut *self, pack.width) {
            return match way {
                Way::In => block.read_column(columns.start, pack.data),
                Way::Out => block.write_column(columns.start, pack.data),
            };
        }
        let (rows, width) = (pack.rows(), pack.width);
        match self {
            Self::Strided(block) => {
                let mut pack = Strided::from(pack.rb_mut());
                passes(rows).for_each(|rows| match way {
                    Way::In => block.copy_to(rows, columns.clone(), &mut pack, 0),
                    Way::Out => pack.copy_to(rows, 0..columns.len(), block, columns.start),
                });
            }
            Self::Slices(slices) => passes(rows).for_each(|rows| {
                let data = &mut pack.data[rows.start * width..rows.end * width];
                for (j, c) in columns.clone().enumerate() {
                    let column = &mut slices.column(c)[rows.clone()];
                    match way {
                        Way::In => scatter(column, data, width, j),
                        Way::Out => gather(data, width, j, column),
                    }
                }
            }),
            Self::Staged(block) => {
                let staging = &mut staging[..rows];
                for (j, c) in columns.enumerate() {
                    match way {
                        Way::In => {
                            block.read_column(c, staging);
                            scatter(staging, pack.data, width, j);
                        }
                        Way::Out => {
                            gather(pack.data, width, j, staging);
                            block.write_column(c, staging);
                        }
                    }
                }
            }
        }
    }
}

/// Rows of a long pack that every column passes over before the next: 256 of 8 `f64` fit in 16 kB
/// of cache, where a pass per column over the whole pack loads it from memory each time.
const PASS: usize = 256;

/// Rows up to which a pack is copied in one pass: 1,000 took 9% longer in passes, by a kernel of
/// one sweep, while 2,000 and more took less.
const ONE_PASS: usize = 4 * PASS;

/// The rows of a pack of `rows` in runs that each fit in cache.
#[inline]
fn passes(rows: usize) -> impl Iterator<Item = Range<usize>> {
    let pass = if rows > ONE_PASS { PASS } else { rows.max(1) };
    (0..rows)
        .step_by(pass)
        .map(move |first| first..rows.min(first + pass))
}

/// Test aid: panics unless `apply` from `n_in` rows to `n_out` on `k` columns gives each column the
/// bits its own apply of width 1 gives, writing every entry. `scratch(width)` is what an apply of
/// `width` takes. The columns span 2⁻⁶⁰…2⁶⁰ in magnitude, and column 1, from `k = 2` on, is zero.
/// Behind the `testing` feature.
#[cfg(any(test, feature = "testing"))]
pub fn assert_columns_alone<E: fmt::Debug>(
    k: usize,
    n_in: usize,
    n_out: usize,
    scratch: impl Fn(usize) -> StackReq,
    apply: impl Fn(Pack<'_, f64>, PackMut<'_, f64>, &mut MemStack) -> Result<(), E>,
) {
    let value = |c: usize, i: usize| match c {
        1 => 0.0,
        _ => {
            let mut z = ((c * 1_000_003 + i) as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            let unit = ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64;
            unit * 2f64.powi(((c as i32 * 37) % 121) - 60)
        }
    };
    let mut buffer = dyn_stack::MemBuffer::new(scratch(k).or(scratch(1)));
    let stack = MemStack::new(&mut buffer);
    let x: Vec<f64> = (0..n_in * k).map(|at| value(at % k, at / k)).collect();
    let mut block = vec![f64::NAN; n_out * k];
    apply(Pack::new(&x, k), PackMut::new(&mut block, k), stack).expect("block apply");
    for c in 0..k {
        let column: Vec<f64> = (0..n_in).map(|i| value(c, i)).collect();
        let mut alone = vec![-f64::NAN; n_out];
        apply(Pack::new(&column, 1), PackMut::new(&mut alone, 1), stack).expect("apply alone");
        for (i, a) in alone.iter().enumerate() {
            let b = block[i * k + c];
            assert!(
                a.to_bits() == b.to_bits(),
                "k = {k}, column {c}, entry {i}: block {b:e} vs alone {a:e}"
            );
        }
    }
}

#[cfg(test)]
mod tests;
