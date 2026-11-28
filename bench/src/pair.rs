//! Two versions of the library timed in one process, their calls alternating on the same pool and
//! data, so the machine's state falls on both alike.

use std::collections::HashMap;
use std::fmt;
use std::io::Write;
use std::str::FromStr;
use std::time::{Duration, Instant};

use crate::{keys, pools, Outputs, BUDGETS, LOOPS, SIZES};

/// One call of a loop on one version: loop, budget, keys, and the outputs it writes.
pub type Run = fn(&str, &str, &[u32], &mut Outputs);

/// Samples of each version per configuration, when `samples=` doesn't say.
const SAMPLES: usize = 20;
/// Warmup calls of each version per configuration, when `warmup=` doesn't say.
const WARMUP: usize = 3;
/// The least time a sample lasts, in microseconds, when `sample_us=` doesn't say.
const SAMPLE_US: usize = 1000;

/// What `pair` runs: its arguments, each list without repeats, the defaults filled in.
struct Plan {
    samples: usize,
    warmup: usize,
    sample_us: usize,
    sizes: Vec<usize>,
    pools: Vec<usize>,
    budgets: Vec<String>,
    loops: Vec<String>,
}

impl Plan {
    /// The plan, and whether `plan=1` asks for it alone.
    ///
    /// # Panics
    /// On an argument not of the form `key=value`, an unknown key, or a value that does not parse.
    fn from_args(args: impl Iterator<Item = String>) -> (Self, bool) {
        let args: HashMap<String, String> = args
            .map(|a| {
                let (k, v) = a.split_once('=').expect("arguments as key=value");
                (k.to_owned(), v.to_owned())
            })
            .collect();
        let known = [
            "samples",
            "warmup",
            "sample_us",
            "sizes",
            "pools",
            "budgets",
            "loops",
            "plan",
        ];
        if let Some(k) = args.keys().find(|k| !known.contains(&k.as_str())) {
            panic!("no argument {k}; the arguments are {known:?}");
        }
        let number = |k: &str, default: usize| args.get(k).map_or(default, |v| parse(k, v));
        let words = |all: &[&str]| all.iter().map(|s| (*s).to_owned()).collect();
        let plan = Self {
            samples: number("samples", SAMPLES).max(1),
            warmup: number("warmup", WARMUP).max(1),
            sample_us: number("sample_us", SAMPLE_US),
            sizes: list(&args, "sizes", SIZES.to_vec()),
            pools: list(&args, "pools", pools()),
            budgets: list(&args, "budgets", words(&BUDGETS)),
            loops: list(&args, "loops", words(&LOOPS)),
        };
        (plan, number("plan", 0) == 1)
    }

    /// The configurations it runs.
    fn len(&self) -> usize {
        self.sizes.len() * self.pools.len() * self.budgets.len() * self.loops.len()
    }
}

/// The value of argument `k`.
///
/// # Panics
/// If it does not parse.
fn parse<T: FromStr>(k: &str, v: &str) -> T
where
    T::Err: fmt::Display,
{
    v.parse().unwrap_or_else(|e| panic!("{k}={v}: {e}"))
}

/// The entries of the list argument `k`, or `all`, each kept once, at its first place, as parsed.
fn list<T: FromStr + PartialEq>(args: &HashMap<String, String>, k: &str, all: Vec<T>) -> Vec<T>
where
    T::Err: fmt::Display,
{
    let entries = args
        .get(k)
        .map_or(all, |v| v.split(',').map(|x| parse(k, x)).collect());
    let mut once = Vec::new();
    for x in entries {
        if !once.contains(&x) {
            once.push(x);
        }
    }
    once
}

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let join = |xs: &[String]| xs.join(",");
        let numbers = |xs: &[usize]| join(&xs.iter().map(usize::to_string).collect::<Vec<_>>());
        write!(
            f,
            "configs={} samples={} warmup={} sample_us={} sizes={} pools={} budgets={} loops={}",
            self.len(),
            self.samples,
            self.warmup,
            self.sample_us,
            numbers(&self.sizes),
            numbers(&self.pools),
            join(&self.budgets),
            join(&self.loops)
        )
    }
}

/// One configuration: a loop at a size, in a pool, under a budget.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Config {
    pub loop_name: String,
    pub n: usize,
    pub pool: usize,
    pub budget: String,
}

impl fmt::Display for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            loop_name,
            n,
            pool,
            budget,
        } = self;
        write!(f, "loop={loop_name} n={n} pool={pool} budget={budget}")
    }
}

/// What `pair` reports of one configuration, one line: `pair loop=… n=… pool=… budget=… calls=…
/// results=same|differ base_ns=… candidate_ns=…`.
pub struct Line {
    pub config: Config,
    /// Calls per sample.
    pub calls: u128,
    /// Whether both versions' results were the same, as [`Outputs::promised`] says.
    pub same: bool,
    /// Each version's time per call in each sample, in nanoseconds: base, then candidate.
    pub ns: [Vec<u128>; 2],
}

impl fmt::Display for Line {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let join = |v: &[u128]| v.iter().map(u128::to_string).collect::<Vec<_>>().join(",");
        write!(
            f,
            "pair {} calls={} results={} base_ns={} candidate_ns={}",
            self.config,
            self.calls,
            if self.same { "same" } else { "differ" },
            join(&self.ns[0]),
            join(&self.ns[1])
        )
    }
}

impl FromStr for Line {
    type Err = String;

    /// Every field in the order [`Line`]'s `Display` writes them, none missing and none more.
    fn from_str(line: &str) -> Result<Self, String> {
        let mut fields = line
            .strip_prefix("pair ")
            .ok_or("not a pair line")?
            .split(' ');
        let mut field = |k: &str| {
            let v = fields
                .next()
                .and_then(|f| f.strip_prefix(k)?.strip_prefix('='));
            v.ok_or(format!("no field {k}"))
        };
        fn number<T: FromStr<Err = std::num::ParseIntError>>(v: &str) -> Result<T, String> {
            v.parse().map_err(|e| format!("{v}: {e}"))
        }
        let samples = |v: &str| v.split(',').map(number).collect::<Result<Vec<u128>, _>>();
        let config = Config {
            loop_name: field("loop")?.to_owned(),
            n: number(field("n")?)?,
            pool: number(field("pool")?)?,
            budget: field("budget")?.to_owned(),
        };
        let calls = number(field("calls")?)?;
        let same = match field("results")? {
            "same" => true,
            "differ" => false,
            v => return Err(format!("results={v}")),
        };
        let ns = [
            samples(field("base_ns")?)?,
            samples(field("candidate_ns")?)?,
        ];
        if let Some(f) = fields.next() {
            return Err(format!("{f}: no such field"));
        }
        if ns[0].is_empty() || ns[0].len() != ns[1].len() {
            return Err("both versions' samples, paired".to_owned());
        }
        Ok(Self {
            config,
            calls,
            same,
            ns,
        })
    }
}

/// For each configuration, `samples` samples of each version (at least one), alternating with the
/// order flipped every pair, after `warmup` calls of each (at least one): `pair [samples=…]
/// [warmup=…] [sample_us=…] [sizes=…] [pools=…] [budgets=…] [loops=…]`, the defaults [`SAMPLES`],
/// [`WARMUP`] and [`SAMPLE_US`] and the whole grid, a repeated entry run once. A sample times as
/// many calls in a row as last `sample_us` by the warmup's fastest call, and reports the time per
/// call. Both versions are timed writing one set of outputs per configuration, kept by
/// `black_box`; after the samples, one untimed call of each into zeroed outputs of its own gives
/// the results, compared bit for bit as [`Outputs::promised`] says. One [`Line`] per
/// configuration. With `plan=1`, prints the plan alone: the number of configurations and every
/// argument as it takes effect.
///
/// # Panics
/// On an argument not of the form `key=value`, or a number that does not parse.
pub fn pair(base: Run, candidate: Run) {
    let (plan, dry) = Plan::from_args(std::env::args().skip(1));
    if dry {
        println!("{plan}");
        return;
    }
    let sample = Duration::from_micros(plan.sample_us as u64);
    let mut out = std::io::stdout().lock();
    let versions = [base, candidate];
    for &n in &plan.sizes {
        let keys = keys(n);
        for &p in &plan.pools {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(p)
                .build()
                .unwrap();
            for b in &plan.budgets {
                for lp in &plan.loops {
                    let mut ns = [vec![], vec![]];
                    let result = |v: usize| {
                        let mut out = Outputs::new(lp, keys.len());
                        versions[v](lp, b, &keys, &mut out);
                        out.promised(b)
                    };
                    let (calls, same) = pool.install(|| {
                        let mut timed = Outputs::new(lp, keys.len());
                        let mut call = |v: usize| {
                            versions[v](lp, b, &keys, &mut timed);
                            std::hint::black_box(&mut timed);
                        };
                        let mut fastest = Duration::MAX;
                        for _ in 0..plan.warmup {
                            for v in 0..2 {
                                let t0 = Instant::now();
                                call(v);
                                fastest = fastest.min(t0.elapsed());
                            }
                        }
                        let calls = sample.as_nanos().div_ceil(fastest.as_nanos().max(1)).max(1);
                        for k in 0..plan.samples {
                            for v in [k % 2, 1 - k % 2] {
                                let t0 = Instant::now();
                                for _ in 0..calls {
                                    call(v);
                                }
                                ns[v].push(t0.elapsed().as_nanos() / calls);
                            }
                        }
                        // Freed first: the results then hold two buffers of the loop's, not three.
                        drop(timed);
                        (calls, result(0) == result(1))
                    });
                    let config = Config {
                        loop_name: lp.clone(),
                        n,
                        pool: p,
                        budget: b.clone(),
                    };
                    writeln!(
                        out,
                        "{}",
                        Line {
                            config,
                            calls,
                            same,
                            ns
                        }
                    )
                    .unwrap();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(args: &[&str]) -> Plan {
        Plan::from_args(args.iter().map(|s| (*s).to_owned())).0
    }

    #[test]
    fn a_repeated_entry_runs_once_and_counts_once() {
        let p = plan(&[
            "loops=fold_tree,places,fold_tree",
            "sizes=10,010,+10",
            "pools=1",
            "budgets=All",
        ]);
        assert_eq!(p.loops, ["fold_tree", "places"]);
        assert_eq!(p.sizes, [10]);
        assert_eq!(p.len(), 2);
    }

    #[test]
    #[should_panic(expected = "no argument count")]
    fn an_unknown_argument_is_refused() {
        plan(&["count=1"]);
    }

    #[test]
    fn a_size_that_does_not_fit_is_refused() {
        let text = "pair loop=places n=18446744073709551617 pool=4 budget=All calls=1 \
                    results=same base_ns=1 candidate_ns=2";
        assert!(text.parse::<Line>().is_err());
    }

    #[test]
    fn a_line_reads_back_as_written() {
        let line = Line {
            config: Config {
                loop_name: "places".into(),
                n: 10,
                pool: 4,
                budget: "Count(3)".into(),
            },
            calls: 7,
            same: false,
            ns: [vec![1, 2], vec![3, 4]],
        };
        let back: Line = line.to_string().parse().unwrap();
        assert_eq!(back.to_string(), line.to_string());
    }

    #[test]
    fn a_line_missing_a_field_is_refused() {
        let text = "pair loop=places n=10 pool=4 budget=All results=same base_ns=1 candidate_ns=2";
        assert_eq!(text.parse::<Line>().err().unwrap(), "no field calls");
    }
}
