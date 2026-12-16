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
//! alone, whatever its layout and whichever pack it rides in. Behind the `pack` feature.

use std::fmt;
use std::marker::PhantomData;

use dyn_stack::{MemStack, StackReq};

#[cfg(feature = "faer")]
mod faer;
#[cfg(feature = "nalgebra")]
mod nalgebra;
#[cfg(feature = "ndarray")]
mod ndarray;

pub use crate::with_width;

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
/// `column < columns()` and the slice has `rows()` entries. A layout that is a pack, or whose
/// columns are slices of their own, says so through [`layout_mut`](Self::layout_mut), and
/// [`by_packs`] reaches it where it is.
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
    /// What the layout lets [`by_packs`] reach where it is; [`Layout::Opaque`] unless stated.
    fn layout_mut(&mut self) -> Layout<'_, T> {
        Layout::Opaque
    }
    /// Column `column` as a slice of its own, for a block whose [`layout_mut`](Self::layout_mut)
    /// is [`Layout::Slices`]: then it serves every column. Panics for any other block.
    fn column_mut(&mut self, column: usize) -> &mut [T] {
        let _ = column;
        panic!("a block whose layout is not `Slices` has no column slices")
    }
}

/// A block's layout, as far as [`by_packs`] can reach it in place.
pub enum Layout<'a, T> {
    /// The block is one pack: a slice, or rows of interleaved columns.
    Pack(PackMut<'a, T>),
    /// Each column is a slice of its own, of the block's rows, through
    /// [`column_mut`](MatrixMut::column_mut).
    Slices,
    /// Neither: reached through `read_column` and `write_column` alone.
    Opaque,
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
        Layout::Pack(PackMut::new(self, 1))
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
            _ => Layout::Pack(PackMut::new(self.as_flattened_mut(), K)),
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
    fn column_mut(&mut self, column: usize) -> &mut [T] {
        self.as_mut_slice().column_mut(column)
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
        Layout::Pack(self.rb_mut())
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
        Layout::Slices
    }
    fn column_mut(&mut self, column: usize) -> &mut [T] {
        let column = self.column(column);
        &mut self.data[column]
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
        Layout::Slices
    }
    fn column_mut(&mut self, column: usize) -> &mut [T] {
        self.columns[column].as_mut()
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

/// How [`by_packs`] reaches a block: in place, or copied into packs.
enum Route {
    InPlace(usize),
    Copied(Via),
}

/// Where a copied block's columns come from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Via {
    /// Its column slices.
    Slices,
    /// The rows of a pack too wide to run as it is, in chunks.
    Rows,
    /// `read_column` and `write_column`, through a staging column.
    Staged,
}

/// How a block that is one pack of `width` columns is reached: in place up to `packing`'s
/// widest pack, else copied in row chunks. No columns, as `[[T; 0]]` has, is no pack: it is
/// copied, and copies nothing.
fn route_pack(width: usize, packing: Packing) -> Route {
    match width {
        0 => Route::Copied(Via::Staged),
        width if width <= packing.max_width => Route::InPlace(width),
        _ => Route::Copied(Via::Rows),
    }
}

fn route<T: Copy, M: MatrixMut<T> + ?Sized>(block: &mut M, packing: Packing) -> Route {
    match block.layout_mut() {
        Layout::Pack(pack) => route_pack(pack.width(), packing),
        Layout::Slices => Route::Copied(Via::Slices),
        Layout::Opaque => Route::Copied(Via::Staged),
    }
}

/// `count` cells of `T`; none, and no alignment, for zero.
fn cells<T>(count: usize) -> StackReq {
    match count {
        0 => StackReq::EMPTY,
        count => StackReq::new::<T>(count),
    }
}

/// What copying `rows` into packs up to `carved` columns wide takes, `kernels` being the kernel's,
/// with a staging column first when `staged`.
fn copied<T>(rows: usize, staged: bool, carved: usize, kernels: StackReq) -> StackReq {
    let staging = cells::<T>(if staged { rows } else { 0 });
    let carved = cells::<T>(rows.saturating_mul(carved));
    staging.and(carved.and(kernels))
}

/// What copying `columns` columns of `rows` takes, reached `via`.
fn copy_scratch<T>(
    rows: usize,
    columns: usize,
    via: Via,
    packing: Packing,
    kernel: impl Fn(usize) -> StackReq,
) -> StackReq {
    if columns == 0 {
        return StackReq::EMPTY;
    }
    let widths = widths(packing, columns);
    let kernels = kernel(widths[0]).or(kernel(widths[1]));
    copied::<T>(rows, via == Via::Staged, carved(via, widths), kernels)
}

/// What [`by_packs`] takes from its stack for `block` split as `packing`, `kernel(width)` being
/// what the kernel takes for a pack of `width`.
pub fn scratch_for<T: Copy, M: MatrixMut<T> + ?Sized>(
    block: &mut M,
    packing: Packing,
    kernel: impl Fn(usize) -> StackReq,
) -> StackReq {
    let (rows, columns) = (block.rows(), block.columns());
    if rows == 0 {
        return StackReq::EMPTY;
    }
    match route(block, packing) {
        Route::InPlace(width) => kernel(width),
        Route::Copied(via) => copy_scratch::<T>(rows, columns, via, packing, kernel),
    }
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
    if rows == 0 {
        return StackReq::EMPTY;
    }
    match route_pack(width, packing) {
        Route::InPlace(width) => kernel(width),
        Route::Copied(via) => copy_scratch::<T>(rows, width, via, packing, kernel),
    }
}

/// What [`by_packs`] takes from its stack for any block of `rows` and at most `columns` split as
/// `packing`, in any layout.
pub fn scratch_bound<T>(
    rows: usize,
    columns: usize,
    packing: Packing,
    kernel: impl Fn(usize) -> StackReq,
) -> StackReq {
    // No plan for fewer columns has a wider pack than this first one, padded or not.
    let first = packing.packs(columns.min(packing.max_width)).next();
    let Some((top, _)) = first.filter(|_| rows > 0) else {
        return StackReq::EMPTY;
    };
    let kernels = (1..=top).map(kernel).fold(StackReq::EMPTY, StackReq::or);
    // The staging column and the packs: a pack too wide to run as it is copies without the
    // staging column, and its last pack of one column takes the staging column's room.
    copied::<T>(rows, true, widest([top, 0]), kernels)
}

/// The widths of the first and the last pack for `columns`, the only two a plan has.
fn widths(packing: Packing, columns: usize) -> [usize; 2] {
    let mut plan = packing.packs(columns).map(|(width, _)| width);
    let first = plan.next().unwrap_or(0);
    [first, plan.next_back().unwrap_or(first)]
}

/// The widest of `widths` a pack is copied into, or 0 when each is a column alone.
fn widest(widths: [usize; 2]) -> usize {
    widths.into_iter().filter(|&w| w > 1).max().unwrap_or(0)
}

/// The columns of the widest pack carved from the stack for a copy `via`: a column alone runs in
/// its slice or the staging column, except where rows are copied in chunks.
fn carved(via: Via, widths: [usize; 2]) -> usize {
    match via {
        Via::Rows => widths[0].max(widths[1]),
        Via::Slices | Via::Staged => widest(widths),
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
/// `packing` allows, else packs split as `packing`, filled from its column slices or through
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
    let (rows, columns) = (block.rows(), block.columns());
    if rows == 0 {
        return Ok(());
    }
    let via = match route(block, packing) {
        Route::InPlace(_) => match block.layout_mut() {
            Layout::Pack(pack) => return kernel(pack, stack),
            _ => unreachable!("a pack stays one while borrowed"),
        },
        Route::Copied(_) if columns == 0 => return Ok(()),
        Route::Copied(via) => via,
    };
    let widths = widths(packing, columns);
    let (mut data, stack) = carve::<T>(stack, rows.saturating_mul(carved(via, widths)));
    let (mut column, stack) = carve::<T>(stack, if via == Via::Staged { rows } else { 0 });
    let mut source = match via {
        Via::Slices => Source::Slices(block),
        Via::Staged => Source::Staged(block, column.as_deref_mut().unwrap_or_default()),
        Via::Rows => match block.layout_mut() {
            Layout::Pack(pack) => Source::Rows(pack),
            _ => unreachable!("a pack stays one while borrowed"),
        },
    };
    let data = data.as_deref_mut().unwrap_or_default();
    let mut first = 0;
    for (width, filled) in packing.packs(columns) {
        if width == 1 && via != Via::Rows {
            source.one(first, |x| kernel(x.into(), stack))?;
        } else {
            let mut pack = PackMut::new(&mut data[..rows * width], width);
            source.fill(first, filled, &mut pack);
            // The first pack's spare columns come in as `make_with` made them; a later one's hold
            // what an earlier pack left.
            if filled < width && first > 0 {
                let rows = pack.data.chunks_exact_mut(width);
                rows.for_each(|row| row[filled..].fill(T::default()));
            }
            kernel(pack.rb_mut(), stack)?;
            source.drain(first, filled, &pack);
        }
        first += filled;
    }
    Ok(())
}

/// Where a copied block's columns come from.
enum Source<'b, T, M: ?Sized> {
    /// Its own slices: packs fill from them, a column alone runs where it is.
    Slices(&'b mut M),
    /// `read_column` and `write_column`, by way of a staging column.
    Staged(&'b mut M, &'b mut [T]),
    /// The block is itself a pack too wide to run: packs copy chunks of its rows.
    Rows(PackMut<'b, T>),
}

impl<T: Copy, M: MatrixMut<T> + ?Sized> Source<'_, T, M> {
    /// Copies columns `first..first + filled` into the first `filled` columns of `pack`.
    fn fill(&mut self, first: usize, filled: usize, pack: &mut PackMut<'_, T>) {
        if let Self::Rows(rows) = self {
            let from = rows.data.chunks_exact(rows.width);
            let to = pack.data.chunks_exact_mut(pack.width);
            from.zip(to)
                .for_each(|(from, to)| to[..filled].copy_from_slice(&from[first..first + filled]));
            return;
        }
        for j in 0..filled {
            match self {
                Self::Slices(slices) => pack.write_column(j, slices.column_mut(first + j)),
                Self::Staged(block, column) => {
                    block.read_column(first + j, column);
                    pack.write_column(j, column);
                }
                Self::Rows(_) => unreachable!("copied in row chunks above"),
            }
        }
    }
    /// Copies the first `filled` columns of `pack` back into columns `first..first + filled`.
    fn drain(&mut self, first: usize, filled: usize, pack: &PackMut<'_, T>) {
        if let Self::Rows(rows) = self {
            let to = rows.data.chunks_exact_mut(rows.width);
            let from = pack.data.chunks_exact(pack.width);
            to.zip(from)
                .for_each(|(to, from)| to[first..first + filled].copy_from_slice(&from[..filled]));
            return;
        }
        for j in 0..filled {
            match self {
                Self::Slices(slices) => pack.read_column(j, slices.column_mut(first + j)),
                Self::Staged(block, column) => {
                    pack.read_column(j, column);
                    block.write_column(first + j, column);
                }
                Self::Rows(_) => unreachable!("copied in row chunks above"),
            }
        }
    }
    /// Runs `f` on column `column` alone; a staged column is written back only on success. Not
    /// for [`Rows`](Self::Rows), whose columns ride in packs of every width.
    fn one<E>(
        &mut self,
        column: usize,
        f: impl FnOnce(&mut [T]) -> Result<(), E>,
    ) -> Result<(), E> {
        match self {
            Self::Slices(slices) => f(slices.column_mut(column)),
            Self::Staged(block, staging) => {
                block.read_column(column, staging);
                f(staging)?;
                block.write_column(column, staging);
                Ok(())
            }
            Self::Rows(_) => unreachable!("rows are copied in packs of any width"),
        }
    }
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
