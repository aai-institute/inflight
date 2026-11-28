//! Two versions of the library timed in one process, their calls alternating on the same pool and
//! data, so the machine's state falls on both alike.

use std::collections::HashMap;
use std::io::Write;
use std::time::{Duration, Instant};

use crate::{keys, pools, Outputs, BUDGETS, LOOPS, SIZES};

/// One call of a loop on one version: loop, budget, keys, and the outputs it writes.
pub type Run = fn(&str, &str, &[u32], &mut Outputs);

/// For each configuration, `samples` samples of each version (at least one), alternating with the
/// order flipped every pair, after `warmup` calls of each (at least one): `pair [samples=20]
/// [warmup=3] [sample_us=1000] [sizes=…] [pools=…] [budgets=…] [loops=…]`. A sample times as
/// many calls in a row as last `sample_us` by the warmup's fastest call, and reports the time per
/// call. Both versions are timed writing one set of outputs per configuration, kept by
/// `black_box`; after the samples, one untimed call of each into zeroed outputs of its own gives
/// the results, compared bit for bit as [`Outputs::promised`] says. One line per configuration:
/// `pair loop=… n=… pool=… budget=… calls=… results=same|differ base_ns=… candidate_ns=…`. With
/// `count=1`, prints the number of configurations alone.
///
/// # Panics
/// On an argument not of the form `key=value`, or a number that does not parse.
pub fn pair(base: Run, candidate: Run) {
    let args: HashMap<String, String> = std::env::args()
        .skip(1)
        .map(|a| {
            let (k, v) = a.split_once('=').expect("arguments as key=value");
            (k.to_owned(), v.to_owned())
        })
        .collect();
    let number = |k: &str, default: usize| args.get(k).map_or(default, |v| v.parse().unwrap());
    let (samples, warmup) = (number("samples", 20).max(1), number("warmup", 3).max(1));
    let sample = Duration::from_micros(number("sample_us", 1000) as u64);
    let list = |k: &str, all: Vec<String>| -> Vec<String> {
        args.get(k)
            .map_or(all, |v| v.split(',').map(str::to_owned).collect())
    };
    let words = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect();
    let numbers = |xs: &[usize]| xs.iter().map(usize::to_string).collect();
    let (sizes, pools) = (
        list("sizes", numbers(&SIZES)),
        list("pools", numbers(&pools())),
    );
    let (budgets, loops) = (
        list("budgets", words(&BUDGETS)),
        list("loops", words(&LOOPS)),
    );
    if args.contains_key("count") {
        println!(
            "{}",
            sizes.len() * pools.len() * budgets.len() * loops.len()
        );
        return;
    }
    let mut out = std::io::stdout().lock();
    let versions = [base, candidate];
    for n in &sizes {
        let keys = keys(n.parse().unwrap());
        for p in &pools {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(p.parse().unwrap())
                .build()
                .unwrap();
            for b in &budgets {
                for lp in &loops {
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
                        for _ in 0..warmup {
                            for v in 0..2 {
                                let t0 = Instant::now();
                                call(v);
                                fastest = fastest.min(t0.elapsed());
                            }
                        }
                        let calls = sample.as_nanos().div_ceil(fastest.as_nanos().max(1)).max(1);
                        for k in 0..samples {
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
                    let join = |v: &[u128]| {
                        let s: Vec<String> = v.iter().map(u128::to_string).collect();
                        s.join(",")
                    };
                    writeln!(
                        out,
                        "pair loop={lp} n={n} pool={p} budget={b} calls={calls} \
                         results={} base_ns={} candidate_ns={}",
                        if same { "same" } else { "differ" },
                        join(&ns[0]),
                        join(&ns[1])
                    )
                    .unwrap();
                }
            }
        }
    }
}
