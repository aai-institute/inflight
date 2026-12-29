// The solver the guides instrument, whole: each guide's examples include it, and `tests/guides.rs`
// tests it.

use std::fmt;

use inflight::{run, try_run, Control, Interruption, Level, Nests, Outcome, Reports, Sourced};

#[derive(Clone, Debug, PartialEq)]
pub enum SolveScope {
    Solve,
    Sweep { block: usize },
    Smoothing(SmoothScope),
}

#[derive(Clone, Debug, PartialEq)]
pub enum SolveEvent {
    Step { residual: f64 },
    Smoothing(SmoothEvent),
}

impl Reports for SolveScope {
    type Event = SolveEvent;
    fn name(&self) -> &'static str {
        match self {
            Self::Solve => "solve",
            Self::Sweep { .. } => "sweep",
            Self::Smoothing(inner) => inner.name(),
        }
    }
    fn level(&self) -> Level {
        match self {
            Self::Solve => Level::Info,
            Self::Sweep { .. } => Level::Debug,
            Self::Smoothing(_) => Level::Trace,
        }
    }
}

impl fmt::Display for SolveScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sweep { block } => write!(f, "sweep {block}"),
            _ => f.write_str(self.name()),
        }
    }
}

impl fmt::Display for SolveEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Step { residual } => write!(f, "residual {residual:.1e}"),
            Self::Smoothing(SmoothEvent::Swept) => f.write_str("smoothed"),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum SolveError {
    Singular { block: usize },
    Interrupted(Interruption),
}

impl From<Interruption> for SolveError {
    fn from(reason: Interruption) -> Self {
        Self::Interrupted(reason)
    }
}

impl std::error::Error for SolveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Interrupted(reason) => Some(reason),
            Self::Singular { .. } => None,
        }
    }
}

impl Sourced for SolveError {}

impl fmt::Display for SolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Singular { block } => write!(f, "block {block} is singular"),
            Self::Interrupted(_) => f.write_str("the solve was interrupted"),
        }
    }
}

// A third-party inner algorithm, and how it reads in the solver's vocabulary.

#[derive(Clone, Debug, PartialEq)]
pub enum SmoothScope {
    Pass,
}
#[derive(Clone, Debug, PartialEq)]
pub enum SmoothEvent {
    Swept,
}
impl Reports for SmoothScope {
    type Event = SmoothEvent;
    fn name(&self) -> &'static str {
        "smoothing pass"
    }
}

pub fn smooth(x: &mut [f64], control: Control<'_, SmoothScope>) -> Outcome<()> {
    run(control, SmoothScope::Pass, |pass| {
        for v in x.iter_mut() {
            *v *= 0.5;
        }
        pass.event(Level::Info, || SmoothEvent::Swept);
        pass.check()
    })
}

impl Nests<SmoothScope> for SolveScope {
    fn scope(inner: &SmoothScope) -> Self {
        Self::Smoothing(inner.clone())
    }
    fn event(inner: &SmoothEvent) -> SolveEvent {
        SolveEvent::Smoothing(inner.clone())
    }
    fn event_level(_inner: Level) -> Level {
        Level::Trace
    }
}

pub fn solve(blocks: &mut [Vec<f64>], control: Control<'_, SolveScope>) -> Result<f64, SolveError> {
    try_run(control, SolveScope::Solve, |call| {
        let sweeps = call.count(blocks.len(), "blocks");
        let mut worst = 0.0_f64;
        for (block, x) in blocks.iter_mut().enumerate() {
            if x.is_empty() {
                return Err(SolveError::Singular { block });
            }
            let residual = sweeps.within(SolveScope::Sweep { block }, |sweep| {
                let steps = sweep.count(10, "steps");
                let mut residual = 1.0;
                for _ in 0..10 {
                    residual /= 2.0;
                    steps.advance(1);
                    sweep.trace(|| SolveEvent::Step { residual });
                    sweep.check()?;
                }
                Ok::<_, SolveError>(residual)
            })?;
            call.nest(|control| smooth(x, control).into_result())?;
            worst = worst.max(residual);
        }
        Ok(worst)
    })
}
