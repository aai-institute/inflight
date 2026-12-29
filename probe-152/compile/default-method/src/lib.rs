use std::error::Error;
#[derive(Clone, Copy, Debug)]
pub struct Interruption;
pub trait Interrupting: From<Interruption> {
    fn interruption(&self) -> Option<Interruption>
    where
        Self: Error + 'static,
    {
        None
    }
}
pub struct Halt;
impl From<Interruption> for Halt {
    fn from(_: Interruption) -> Self {
        Halt
    }
}
impl Interrupting for Halt {}
pub fn close<E: Interrupting>(e: &E) -> Option<Interruption> {
    e.interruption()
}
