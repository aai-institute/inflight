use inflight::*;
use std::fmt;
#[derive(Debug)]
pub enum E<'a> {
    Own(&'a str),
    Interrupted(Interruption),
}
impl fmt::Display for E<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for E<'_> {}
impl From<Interruption> for E<'_> {
    fn from(r: Interruption) -> Self {
        Self::Interrupted(r)
    }
}
impl Interrupting for E<'_> {
    fn interruption(&self) -> Option<Interruption> {
        match self {
            Self::Interrupted(r) => Some(*r),
            _ => None,
        }
    }
}
