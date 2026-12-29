use inflight::Interruption;
#[derive(Debug, thiserror::Error)]
pub enum E {
    #[error("interrupted by {0}")]
    Interrupted(#[from] Interruption),
}
pub fn needs<T: inflight::Interrupting>() {}
pub fn go() {
    needs::<E>()
}
impl inflight::Sourced for E {}
