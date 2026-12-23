//! A block by its memory: entries at two strides from one pointer. The only place in `pack`
//! that holds a pointer.
#![allow(
    unsafe_code,
    reason = "one mutable borrow, its entries checked apart when it is made"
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
}

/// A block of entries at a stride between rows and one between columns, no two at one place.
pub struct Strided<'a, T> {
    data: *mut T,
    /// The rows and the columns.
    pub(super) shape: [usize; 2],
    /// From row to row and from column to column.
    strides: [isize; 2],
    _data: PhantomData<&'a mut [T]>,
}

/// Whether no two entries share a place: each row ends before the next begins, or each column does.
fn apart([rows, columns]: [usize; 2], strides: [isize; 2]) -> bool {
    let [row, column] = strides.map(isize::unsigned_abs);
    let ends = |count: usize, stride: usize, next: usize| {
        (count == 1 || stride > 0) && (count as u128 - 1) * (stride as u128) < next as u128
    };
    rows.saturating_mul(columns) <= 1 || ends(rows, row, column) || ends(columns, column, row)
}

impl<'a, T> Layout<'a, T> {
    /// `rows` by `columns` entries, column-major.
    pub(super) fn of_columns(data: &'a mut [T], rows: usize, columns: usize) -> Self {
        assert_eq!(rows.checked_mul(columns), Some(data.len()), "every entry");
        // SAFETY: the entries are `data`, borrowed for `'a`.
        unsafe { Self::at_strides(data.as_mut_ptr(), [rows, columns], [1, rows as isize]) }
    }

    /// Entry `i` of column `c` at `i * strides[0] + c * strides[1]` from `data`; opaque unless the
    /// strides keep the entries apart.
    ///
    /// # Safety
    /// Every entry is valid for reads and writes for `'a`, through no other pointer.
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
    #[case::rows([4, 3], [3, 1], true)]
    #[case::columns([4, 3], [1, 4], true)]
    #[case::rows_with_gaps([2, 3], [5, 2], true)]
    #[case::columns_with_gaps([3, 2], [2, 6], true)]
    #[case::rows_backwards([4, 3], [-3, 1], true)]
    #[case::columns_backwards([4, 3], [1, -4], true)]
    #[case::one_row([1, 12], [0, 1], true)]
    #[case::one_column([12, 1], [1, 0], true)]
    #[case::no_rows([0, 9], [0, 0], true)]
    #[case::one_stride_for_both([4, 3], [1, 1], false)]
    #[case::rows_overlap([4, 3], [2, 1], false)]
    #[case::columns_overlap([4, 3], [1, 3], false)]
    #[case::rows_overlap_backwards([4, 3], [-2, 1], false)]
    #[case::columns_in_one_place([2, 2], [1, 0], false)]
    #[case::one_row_in_one_place([1, 2], [1, 0], false)]
    #[case::past_the_address_space([usize::MAX, 2], [1, isize::MAX], false)]
    fn entries_that_share_a_place_are_refused(
        #[case] shape: [usize; 2],
        #[case] strides: [isize; 2],
        #[case] entries_apart: bool,
    ) {
        assert_eq!(apart(shape, strides), entries_apart);
    }
}
