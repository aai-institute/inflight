use inflight::*;
use std::fmt;
#[derive(Debug)]
pub enum E {
    Own,
    Interrupted(Interruption),
}
impl fmt::Display for E {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl From<Interruption> for E {
    fn from(r: Interruption) -> Self {
        Self::Interrupted(r)
    }
}
impl std::error::Error for E {}
impl Interrupting for E {
    fn interruption(&self) -> Option<Interruption> {
        match self {
            Self::Interrupted(r) => Some(*r),
            _ => None,
        }
    }
}
pub fn needs<T: Interrupting>() {}
pub fn go() {
    needs::<E>()
}
