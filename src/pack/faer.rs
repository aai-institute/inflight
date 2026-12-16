//! faer's dense matrices as blocks: `MatMut`, `Mat`, `Col` and `ColMut`, at any strides. Columns
//! of row stride 1 are slices of their own, a contiguous column is a pack, and others are reached
//! through `read_column` and `write_column`; a typed faer view converts with
//! `as_dyn_mut().as_dyn_stride_mut()`.

use faer::reborrow::{Reborrow, ReborrowMut};
use faer::{Col, ColMut, Mat, MatMut, MatRef};

use super::{Layout, MatrixMut, PackMut};

fn read<T: Copy>(block: MatRef<'_, T>, column: usize, into: &mut [T]) {
    assert_eq!(into.len(), block.nrows(), "one entry per row");
    (into.iter_mut().zip(block.col(column).iter())).for_each(|(to, &from)| *to = from);
}

fn write<T: Copy>(block: MatMut<'_, T>, column: usize, from: &[T]) {
    assert_eq!(from.len(), block.nrows(), "one entry per row");
    (block.col_mut(column).iter_mut().zip(from)).for_each(|(to, &from)| *to = from);
}

/// A column as a pack of one, if its entries are contiguous.
fn pack<T>(column: ColMut<'_, T>) -> Layout<'_, T> {
    match column.try_as_col_major_mut() {
        Some(column) => Layout::Pack(PackMut::new(column.as_slice_mut(), 1)),
        None => Layout::Opaque,
    }
}

impl<T: Copy> MatrixMut<T> for MatMut<'_, T> {
    fn rows(&self) -> usize {
        self.nrows()
    }
    fn columns(&self) -> usize {
        self.ncols()
    }
    fn read_column(&self, column: usize, into: &mut [T]) {
        read(self.rb(), column, into);
    }
    fn write_column(&mut self, column: usize, from: &[T]) {
        write(self.rb_mut(), column, from);
    }
    fn layout_mut(&mut self) -> Layout<'_, T> {
        match self.row_stride() {
            1 => Layout::Slices,
            _ => Layout::Opaque,
        }
    }
    fn column_mut(&mut self, column: usize) -> &mut [T] {
        let columns = self.rb_mut().try_as_col_major_mut();
        columns
            .expect("row stride 1")
            .col_mut(column)
            .as_slice_mut()
    }
}

impl<T: Copy> MatrixMut<T> for Mat<T> {
    fn rows(&self) -> usize {
        self.nrows()
    }
    fn columns(&self) -> usize {
        self.ncols()
    }
    fn read_column(&self, column: usize, into: &mut [T]) {
        read(self.as_ref(), column, into);
    }
    fn write_column(&mut self, column: usize, from: &[T]) {
        write(self.as_mut(), column, from);
    }
    fn layout_mut(&mut self) -> Layout<'_, T> {
        Layout::Slices
    }
    fn column_mut(&mut self, column: usize) -> &mut [T] {
        self.col_as_slice_mut(column)
    }
}

impl<T: Copy> MatrixMut<T> for ColMut<'_, T> {
    fn rows(&self) -> usize {
        self.nrows()
    }
    fn columns(&self) -> usize {
        1
    }
    fn read_column(&self, column: usize, into: &mut [T]) {
        read(self.rb().as_mat(), column, into);
    }
    fn write_column(&mut self, column: usize, from: &[T]) {
        write(self.rb_mut().as_mat_mut(), column, from);
    }
    fn layout_mut(&mut self) -> Layout<'_, T> {
        pack(self.rb_mut())
    }
}

impl<T: Copy> MatrixMut<T> for Col<T> {
    fn rows(&self) -> usize {
        self.nrows()
    }
    fn columns(&self) -> usize {
        1
    }
    fn read_column(&self, column: usize, into: &mut [T]) {
        read(self.as_mat(), column, into);
    }
    fn write_column(&mut self, column: usize, from: &[T]) {
        write(self.as_mat_mut(), column, from);
    }
    fn layout_mut(&mut self) -> Layout<'_, T> {
        pack(self.as_mut())
    }
}
