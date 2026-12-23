//! nalgebra's matrices and views, of any shape and strides, as blocks. nalgebra's
//! inherent `rows` and `columns` shadow the trait's: call `MatrixMut::rows(&m)`.

use super::{Layout, MatrixMut};

impl<T, R, C, S> MatrixMut<T> for nalgebra::Matrix<T, R, C, S>
where
    T: nalgebra::Scalar + Copy,
    R: nalgebra::Dim,
    C: nalgebra::Dim,
    S: nalgebra::RawStorageMut<T, R, C>,
{
    fn rows(&self) -> usize {
        self.nrows()
    }
    fn columns(&self) -> usize {
        self.ncols()
    }
    fn read_column(&self, column: usize, into: &mut [T]) {
        let shape = (nalgebra::Dyn(self.nrows()), nalgebra::Const::<1>);
        let rows = into.len();
        nalgebra::DVectorViewMut::from_slice(into, rows)
            .copy_from(&self.generic_view((0, column), shape));
    }
    fn write_column(&mut self, column: usize, from: &[T]) {
        self.column_mut(column).copy_from_slice(from);
    }
    fn layout_mut(&mut self) -> Layout<'_, T> {
        Layout::of_nalgebra(self)
    }
}
