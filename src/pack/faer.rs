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

/// Each type a block by way of the views it lends.
macro_rules! blocks {
    ($($block:ty: [$($view:ident).+], [$($view_mut:ident).+];)+) => {$(
        impl<T: Copy> MatrixMut<T> for $block {
            fn rows(&self) -> usize {
                self.nrows()
            }
            fn columns(&self) -> usize {
                self.ncols()
            }
            fn read_column(&self, column: usize, into: &mut [T]) {
                read(self$(.$view())+, column, into);
            }
            fn write_column(&mut self, column: usize, from: &[T]) {
                write(self$(.$view_mut())+, column, from);
            }
            fn layout_mut(&mut self) -> Layout<'_, T> {
                Layout::of_faer(self$(.$view_mut())+)
            }
        }
    )+};
}

blocks! {
    MatMut<'_, T>: [rb], [rb_mut];
    Mat<T>: [as_ref], [as_mut];
    ColMut<'_, T>: [rb.as_mat], [rb_mut.as_mat_mut];
    Col<T>: [as_mat], [as_mat_mut];
}
