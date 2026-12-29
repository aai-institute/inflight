use inflight::Interrupting;
pub fn needs<T: Interrupting>() {}
pub fn go() {
    needs::<pyo3::PyErr>()
}
