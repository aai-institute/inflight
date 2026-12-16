//! nalgebra's matrices and views, of any shape and strides, as blocks reached through
//! `read_column` and `write_column`. A contiguous owned matrix skips the copy as
//! `ColumnMajor::new(m.as_mut_slice(), m.nrows())`, a vector as `m.as_mut_slice()`. nalgebra's
//! inherent `rows` and `columns` shadow the trait's: call `MatrixMut::rows(&m)`.

use super::MatrixMut;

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
}
