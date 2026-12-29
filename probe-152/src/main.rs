//! `probe-152 <case> <scopes>`: opens that many scopes, each ending as the case says, and prints
//! the wall time and how many ended interrupted, as a caller's `interruption()` reads them.
//! `own-impl` writes `Interrupting` by hand, as main needs.
use inflight::{try_run, Control, Interrupting, Interruption, Reports};
#[cfg(not(feature = "own-impl"))]
use std::error::Error;
use std::{fmt, hint::black_box, time::Instant};

#[derive(Debug)]
enum Inner {
    Bad,
    Interrupted(Interruption),
}
#[derive(Debug)]
enum Outer {
    Inner(Inner),
}
impl fmt::Display for Inner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl fmt::Display for Outer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl From<Interruption> for Inner {
    fn from(reason: Interruption) -> Self {
        Self::Interrupted(reason)
    }
}
impl From<Interruption> for Outer {
    fn from(reason: Interruption) -> Self {
        Self::Inner(reason.into())
    }
}
#[cfg(not(feature = "own-impl"))]
impl Error for Inner {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Bad => None,
            Self::Interrupted(reason) => Some(reason),
        }
    }
}
#[cfg(not(feature = "own-impl"))]
impl Error for Outer {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        let Self::Inner(error) = self;
        Some(error)
    }
}
#[cfg(not(feature = "own-impl"))]
impl inflight::Sourced for Inner {}
#[cfg(not(feature = "own-impl"))]
impl inflight::Sourced for Outer {}
#[cfg(feature = "own-impl")]
impl Interrupting for Inner {
    fn interruption(&self) -> Option<Interruption> {
        match self {
            Self::Bad => None,
            Self::Interrupted(reason) => Some(*reason),
        }
    }
}
#[cfg(feature = "own-impl")]
impl Interrupting for Outer {
    fn interruption(&self) -> Option<Interruption> {
        let Self::Inner(error) = self;
        error.interruption()
    }
}

struct Call;
impl Reports for Call {
    type Event = std::convert::Infallible;
    fn name(&self) -> &'static str {
        "call"
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let scopes: u64 = args[2].parse().unwrap();
    let error: fn() -> Result<(), Outer> = match args[1].as_str() {
        "ok" => || Ok(()),
        "failed" => || Err(Outer::Inner(Inner::Bad)),
        "interrupted" => || Err(Interruption::Requested.into()),
        case => panic!("no case {case}"),
    };
    let error = black_box(error);
    let start = Instant::now();
    let mut interrupted = 0u64;
    let _: Result<(), Outer> = try_run(Control::default(), Call, |call| {
        for _ in 0..scopes {
            let ended = call.within(Call, |_| error());
            interrupted += u64::from(ended.err().and_then(|e| e.interruption()).is_some());
        }
        Ok(())
    });
    println!(
        "{} {:.2} ns/scope, {interrupted} interrupted",
        args[1],
        start.elapsed().as_nanos() as f64 / scopes as f64
    );
}
