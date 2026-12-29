use std::error::Error;
use std::fmt;
#[derive(Clone, Copy, Debug)]
pub struct Interruption;
impl fmt::Display for Interruption {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        Ok(())
    }
}
impl Error for Interruption {}
pub trait Sourced: Error + From<Interruption> + 'static {}
impl Sourced for Interruption {}
pub trait Interrupting: From<Interruption> {
    fn interruption(&self) -> Option<Interruption>;
}
impl<E: Sourced> Interrupting for E {
    fn interruption(&self) -> Option<Interruption> {
        None
    }
}
pub struct Halt<E>(E);
impl<E> From<Interruption> for Halt<E> {
    fn from(_: Interruption) -> Self {
        panic!()
    }
}
impl<E> Interrupting for Halt<E> {
    fn interruption(&self) -> Option<Interruption> {
        None
    }
}
