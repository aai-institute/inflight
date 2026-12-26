//! A block by its memory: entries at two strides from one pointer, split between columns. The only
//! place in `pack` that holds a pointer.
#![allow(
    unsafe_code,
    reason = "one mutable borrow cut between columns, its entries checked apart when it is made"
)]

use std::marker::PhantomData;
use std::ops::Range;

use super::PackMut;

/// Where a block's entries are, as far as [`by_packs`](super::by_packs) can reach them itself.
pub enum Layout<'a, T> {
    /// At two strides from one pointer.
    Strided(Strided<'a, T>),
    /// Each column in a slice of its own.
    Slices(&'a mut dyn Separate<T>),
    /// Unknown: reached through `read_column` and `write_column` alone.
    Opaque,
}

/// Columns in slices of their own.
pub trait Separate<T> {
    fn column(&mut self, column: usize) -> &mut [T];
    /// Every column's slice, in order.
    #[cfg(feature = "rayon")]
    fn all(&mut self) -> Vec<&mut [T]>;
}

/// A block of entries at a stride between rows and one between columns, no two at one place. It
/// splits between columns, so tasks can each write their own.
pub struct Strided<'a, T> {
    data: *mut T,
    /// The rows and the columns.
    pub(super) shape: [usize; 2],
    /// From row to row and from column to column.
    strides: [isize; 2],
    _data: PhantomData<&'a mut [T]>,
}

// SAFETY: it is a `&mut` to its entries, which no other view reaches, so it moves between threads
// when `T` does.
unsafe impl<T: Send> Send for Strided<'_, T> {}

/// Whether no two entries share a place: `k` steps of one stride come to as many whole steps of the
/// other only where a side of the block is too short for either.
#[cfg(any(test, feature = "faer", feature = "ndarray", feature = "nalgebra"))]
fn apart([rows, columns]: [usize; 2], strides: [isize; 2]) -> bool {
    let [row, column] = strides.map(isize::unsigned_abs);
    let (mut common, mut rest) = (row, column);
    while rest > 0 {
        (common, rest) = (rest, common % rest);
    }
    rows.saturating_mul(columns) <= 1
        || (common > 0 && (rows <= column / common || columns <= row / common))
}

impl<'a, T> Layout<'a, T> {
    /// `rows` by `columns` entries, column-major.
    pub(super) fn of_columns(data: &'a mut [T], rows: usize, columns: usize) -> Self {
        assert_eq!(rows.checked_mul(columns), Some(data.len()), "every entry");
        Self::Strided(Strided {
            data: data.as_mut_ptr(),
            shape: [rows, columns],
            strides: [1, rows as isize],
            _data: PhantomData,
        })
    }

    /// Entry `i` of column `c` at `i * strides[0] + c * strides[1]` from `data`; opaque unless the
    /// strides keep the entries apart.
    ///
    /// # Safety
    /// Every entry is valid for reads and writes for `'a`, through no other pointer.
    #[cfg(any(test, feature = "faer", feature = "ndarray", feature = "nalgebra"))]
    unsafe fn at_strides(data: *mut T, shape: [usize; 2], strides: [isize; 2]) -> Self {
        match apart(shape, strides) {
            true => Self::Strided(Strided {
                data,
                shape,
                strides,
                _data: PhantomData,
            }),
            false => Self::Opaque,
        }
    }

    #[cfg(feature = "faer")]
    pub(super) fn of_faer(block: faer::MatMut<'a, T>) -> Self {
        let shape = [block.nrows(), block.ncols()];
        let strides = [block.row_stride(), block.col_stride()];
        // SAFETY: a `MatMut` borrows its entries for `'a`, alone.
        unsafe { Self::at_strides(block.as_ptr_mut(), shape, strides) }
    }

    #[cfg(feature = "ndarray")]
    pub(super) fn of_ndarray(mut block: ndarray::ArrayViewMut2<'a, T>) -> Self {
        let shape = [block.nrows(), block.ncols()];
        let strides = [0, 1].map(|axis| block.stride_of(ndarray::Axis(axis)));
        // SAFETY: a mutable view borrows its entries for `'a`, alone.
        unsafe { Self::at_strides(block.as_mut_ptr(), shape, strides) }
    }

    #[cfg(feature = "nalgebra")]
    pub(super) fn of_nalgebra<R, C, S>(block: &'a mut nalgebra::Matrix<T, R, C, S>) -> Self
    where
        R: nalgebra::Dim,
        C: nalgebra::Dim,
        S: nalgebra::RawStorageMut<T, R, C>,
    {
        let (row, column) = block.data.strides();
        let shape = [block.nrows(), block.ncols()];
        let strides = [
            nalgebra::Dim::value(&row) as isize,
            nalgebra::Dim::value(&column) as isize,
        ];
        // SAFETY: a storage borrowed mutably reaches its entries, at its strides, for `'a`;
        // strides that would reach one twice make it opaque.
        unsafe { Self::at_strides(block.data.ptr_mut(), shape, strides) }
    }
}

impl<'a, T> Strided<'a, T> {
    /// Whether each column's entries are contiguous.
    pub(super) fn has_columns(&self) -> bool {
        self.strides[0] == 1
    }

    /// Whether it is a pack: contiguous rows, one after another.
    pub(super) fn is_pack(&self) -> bool {
        let ([rows, columns], [row, column]) = (self.shape, self.strides);
        columns > 0 && (column == 1 || columns == 1) && (row == columns as isize || rows == 1)
    }

    /// Its entries as the pack they are.
    pub(super) fn into_pack(self) -> PackMut<'a, T> {
        assert!(self.is_pack(), "rows one after another");
        let [rows, width] = self.shape;
        // SAFETY: the rows are contiguous and follow one another, so these are the entries.
        let data = unsafe { std::slice::from_raw_parts_mut(self.data, rows * width) };
        PackMut::new(data, width)
    }

    /// Where entry `row` of `column` is.
    fn at(&self, row: usize, column: usize) -> *mut T {
        let [rows, columns] = self.shape;
        assert!(row < rows && column < columns, "inside the block");
        let row = (row as isize).wrapping_mul(self.strides[0]);
        // The entry is valid, so its offset wraps only where `T` has no size and any is none.
        (self.data)
            .wrapping_offset(row.wrapping_add((column as isize).wrapping_mul(self.strides[1])))
    }

    /// Column `column`, if its entries are contiguous.
    pub(super) fn column(&mut self, column: usize) -> Option<&mut [T]> {
        let first = self.has_columns().then(|| self.at(0, column))?;
        // SAFETY: the column's entries are contiguous from its first, reached through `self` alone.
        Some(unsafe { std::slice::from_raw_parts_mut(first, self.shape[0]) })
    }
}

/// Its columns.
#[cfg(feature = "rayon")]
impl<T: Send> crate::parallel::Split for Strided<'_, T> {
    type Item = Self;
    fn n_items(&self) -> usize {
        self.shape[1]
    }
    fn split_at(self, mid: usize) -> (Self, Self) {
        let [rows, columns] = self.shape;
        let rest = columns.checked_sub(mid).expect("a split inside the block");
        // Past the last column it points anywhere, with no entry left to reach.
        let start = self.strides[1].wrapping_mul(mid as isize);
        let rest = Self {
            data: self.data.wrapping_offset(start),
            shape: [rows, rest],
            ..self
        };
        let shape = [rows, mid];
        (Self { shape, ..self }, rest)
    }
    fn into_item(self) -> Self {
        self
    }
}

impl<T: Copy> Strided<'_, T> {
    /// Copies `rows` of `columns` to the same rows of `to`, whose column `first` is their first.
    pub(super) fn copy_to(
        &self,
        rows: Range<usize>,
        columns: Range<usize>,
        to: &mut Strided<'_, T>,
        first: usize,
    ) {
        let (Some(row), Some(column)) = (rows.end.checked_sub(1), columns.end.checked_sub(1))
        else {
            return;
        };
        let count = columns.len();
        // The corners are inside both blocks, so every entry between them is.
        self.at(row, column);
        to.at(row, first + count - 1);
        let (step, to_step) = (self.strides[0], to.strides[0]);
        if count > 1 && self.strides[1] == 1 && to.strides[1] == 1 {
            for row in rows {
                // SAFETY: both rows are contiguous, `to`'s reached through it alone.
                unsafe {
                    self.at(row, columns.start)
                        .copy_to_nonoverlapping(to.at(row, first), count)
                };
            }
            return;
        }
        for (j, column) in columns.enumerate() {
            let (mut from, mut into) = (self.at(rows.start, column), to.at(rows.start, first + j));
            for _ in rows.clone() {
                // SAFETY: both entries are inside their blocks, `to`'s reached through it alone.
                unsafe { *into = *from };
                (from, into) = (from.wrapping_offset(step), into.wrapping_offset(to_step));
            }
        }
    }
}

impl<'a, T> From<PackMut<'a, T>> for Strided<'a, T> {
    fn from(pack: PackMut<'a, T>) -> Self {
        Self {
            shape: [pack.rows(), pack.width],
            strides: [pack.width as isize, 1],
            data: pack.data.as_mut_ptr(),
            _data: PhantomData,
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::one_row([1, 12], [0, 1], true)]
    #[case::one_column([12, 1], [1, 0], true)]
    #[case::no_rows([0, 9], [0, 0], true)]
    #[case::columns_between_rows([5, 2], [4, 10], true)]
    #[case::past_the_address_space([usize::MAX, 2], [1, isize::MAX], false)]
    fn entries_that_share_a_place_are_refused(
        #[case] shape: [usize; 2],
        #[case] strides: [isize; 2],
        #[case] entries_apart: bool,
    ) {
        assert_eq!(apart(shape, strides), entries_apart);
    }

    #[test]
    fn every_small_block_is_told_by_its_places() {
        let sides = 0..=5usize;
        let steps = -7..=7isize;
        for (rows, columns) in sides
            .clone()
            .flat_map(|r| sides.clone().map(move |c| (r, c)))
        {
            for (row, column) in steps
                .clone()
                .flat_map(|r| steps.clone().map(move |c| (r, c)))
            {
                let places: std::collections::HashSet<_> = (0..rows as isize)
                    .flat_map(|i| (0..columns as isize).map(move |c| i * row + c * column))
                    .collect();
                assert_eq!(
                    apart([rows, columns], [row, column]),
                    places.len() == rows * columns,
                    "{rows} by {columns} at {row} and {column}"
                );
            }
        }
    }

    #[test]
    fn a_block_that_reaches_an_entry_twice_is_opaque() {
        let mut data = [0.0; 6];
        // SAFETY: the furthest entry, 3 rows and 2 columns on, is inside the 6.
        let block = unsafe { Layout::at_strides(data.as_mut_ptr(), [4, 3], [1, 1]) };
        assert!(matches!(block, Layout::Opaque));
    }

    #[cfg(feature = "rayon")]
    #[rstest]
    #[case::rows(0, [3, 1])]
    #[case::columns(0, [1, 4])]
    #[case::rows_with_gaps(0, [4, 1])]
    #[case::columns_with_gaps(0, [2, 9])]
    #[case::rows_between_columns(0, [3, 4])]
    #[case::columns_backwards(2, [3, -1])]
    fn a_split_leaves_each_side_its_own_columns(#[case] start: usize, #[case] strides: [isize; 2]) {
        use crate::parallel::Split;
        let mut data = vec![0; 36];
        let first = data[start..].as_mut_ptr();
        // SAFETY: the furthest entries, 3 rows and 2 columns on, are inside the 36.
        let block = unsafe { Layout::at_strides(first, [4, 3], strides) };
        let Layout::Strided(block) = block else {
            panic!("the entries are apart")
        };
        let (first, mut last) = block.split_at(2);
        let (mut first, none) = first.split_at(2);
        assert_eq!([first.shape[1], none.shape[1], last.shape[1]], [2, 0, 1]);
        assert!(!none.is_pack());
        let fill = |side: &mut Strided<'_, usize>, mut rows: Vec<usize>| {
            let width = side.shape[1];
            let pack = Strided::from(PackMut::new(&mut rows, width));
            pack.copy_to(0..4, 0..width, side, 0);
        };
        fill(&mut last, vec![3; 4]);
        fill(&mut first, [1, 2].repeat(4));
        let past = std::panic::catch_unwind(|| first.at(0, 2));
        assert!(past.is_err(), "the split's other side is out of reach");
        let [row, column] = strides;
        let at = |i: usize, c: usize| {
            data[start.wrapping_add_signed(i as isize * row + c as isize * column)]
        };
        assert!((0..12).all(|e| at(e % 4, e / 4) == e / 4 + 1));
    }
}
