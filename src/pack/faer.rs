//! faer's dense matrices as blocks: `MatMut`, `Mat`, `Col` and `ColMut`, at any strides; a
//! typed faer view converts with `as_dyn_mut().as_dyn_stride_mut()`.

use faer::reborrow::{Reborrow, ReborrowMut};
use faer::{Col, ColMut, Mat, MatMut, MatRef};

use super::{Layout, MatrixMut};

fn read<T: Copy>(block: MatRef<'_, T>, column: usize, into: &mut [T]) {
    assert_eq!(into.len(), block.nrows(), "one entry per row");
    (into.iter_mut().zip(block.col(column).iter())).for_each(|(to, &from)| *to = from);
}

fn write<T: Copy>(block: MatMut<'_, T>, column: usize, from: &[T]) {
    assert_eq!(from.len(), block.nrows(), "one entry per row");
    (block.col_mut(column).iter_mut().zip(from)).for_each(|(to, &from)| *to = from);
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
        Layout::of_faer(self.rb_mut())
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
        Layout::of_faer(self.as_mut())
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
        Layout::of_faer(self.rb_mut().as_mat_mut())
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
        Layout::of_faer(self.as_mat_mut())
    }
}
