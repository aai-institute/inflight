//! ndarray's arrays and views as blocks, passed as `&mut *a`: `ArrayRef2` at any strides, a pack
//! in standard order, its columns slices of their own at row stride 1; `ArrayRef1` as one column.
//! An `ArrayD` converts with `into_dimensionality::<Ix2>()`. ndarray's inherent `rows`, `columns`
//! and `column_mut` shadow the trait's: call `MatrixMut::rows(&*a)`.

use ndarray::{ArrayRef1, ArrayRef2, Axis, Zip};

use super::{Layout, MatrixMut, PackMut};

impl<T: Copy> MatrixMut<T> for ArrayRef2<T> {
    fn rows(&self) -> usize {
        self.nrows()
    }
    fn columns(&self) -> usize {
        self.ncols()
    }
    fn read_column(&self, column: usize, into: &mut [T]) {
        Zip::from(into)
            .and(self.column(column))
            .for_each(|to, &from| *to = from);
    }
    fn write_column(&mut self, column: usize, from: &[T]) {
        Zip::from(self.column_mut(column))
            .and(from)
            .for_each(|to, &from| *to = from);
    }
    fn layout_mut(&mut self) -> Layout<'_, T> {
        let width = self.ncols();
        if width > 0 && self.is_standard_layout() {
            return Layout::Pack(PackMut::new(self.as_slice_mut().expect("standard"), width));
        }
        match self.stride_of(Axis(0)) {
            1 => Layout::Slices,
            _ => Layout::Opaque,
        }
    }
    fn column_mut(&mut self, column: usize) -> &mut [T] {
        let column = ArrayRef2::column_mut(self, column);
        column.into_slice().expect("columns of row stride 1")
    }
}

impl<T: Copy> MatrixMut<T> for ArrayRef1<T> {
    fn rows(&self) -> usize {
        self.len()
    }
    fn columns(&self) -> usize {
        1
    }
    fn read_column(&self, column: usize, into: &mut [T]) {
        assert_eq!(column, 0, "an array of one axis is one column");
        Zip::from(into).and(self).for_each(|to, &from| *to = from);
    }
    fn write_column(&mut self, column: usize, from: &[T]) {
        assert_eq!(column, 0, "an array of one axis is one column");
        Zip::from(self).and(from).for_each(|to, &from| *to = from);
    }
    fn layout_mut(&mut self) -> Layout<'_, T> {
        match self.as_slice_mut() {
            Some(column) => Layout::Pack(PackMut::new(column, 1)),
            None => Layout::Opaque,
        }
    }
}
