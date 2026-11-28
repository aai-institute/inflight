//! Times the loops of a base commit against the working tree:
//! `compare [base=HEAD] [rounds=12] [pair arguments…]`, the pair's arguments as `pair` documents.
//!
//! Both versions are linked into one binary, the `pair` crate, and their calls alternate. Each
//! round is its own process: a process places each version's code anew, which moves its time by a
//! few percent at one thread, so the rounds must count that variation. Each round compares the
//! versions by the median of its paired samples' ratios; over the rounds, a Hodges-Lehmann
//! estimate of candidate over base and its signed-rank interval. A configuration is flagged when
//! its interval leaves out 1 and the estimate is at least [`EFFECT`] away from it; the intervals
//! hold [`LEVEL`] over the whole grid, and fewer rounds than that needs are refused.
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

const BENCH: &str = env!("CARGO_MANIFEST_DIR");
/// The chance that a run on identical source flags any configuration at all.
const LEVEL: f64 = 0.05;
/// The smallest change of time worth flagging, as a fraction.
const EFFECT: f64 = 0.01;

/// One configuration over the rounds.
#[derive(Default)]
struct Rounds {
    /// The base's fastest sample per round, in nanoseconds.
    base: Vec<f64>,
    /// Per round, the log of candidate over base: the median of the paired samples' ratios.
    paired: Vec<f64>,
    /// Per round, the log of candidate over base by their fastest samples.
    fastest: Vec<f64>,
    /// Rounds whose results differ between base and candidate.
    differ: usize,
}

fn main() {
    let (mut rev, mut rounds, mut pass) = ("HEAD".to_owned(), 12, Vec::new());
    for a in std::env::args().skip(1) {
        match a.split_once('=') {
            Some(("base", v)) => v.clone_into(&mut rev),
            Some(("rounds", v)) => rounds = v.parse().expect("rounds as a number"),
            _ => pass.push(a),
        }
    }
    let (bench, started) = (Path::new(BENCH), Instant::now());
    let target = bench.join("target");
    let sha = git(&["rev-parse", "--verify", &format!("{rev}^{{commit}}")]);
    unpack_base(&sha, &target.join("base"));
    let ok = Command::new("cargo")
        .args(["build", "--release", "--quiet", "--manifest-path"])
        .arg(bench.join("pair/Cargo.toml"))
        .arg("--target-dir")
        .arg(&target)
        .status()
        .unwrap();
    assert!(ok.success(), "building the pair");
    eprintln!("base {rev} = {sha}, load {}", load());
    let pair = target.join("release/inflight-pair");
    let count = Command::new(&pair)
        .args(&pass)
        .arg("count=1")
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    assert!(count.status.success(), "the pair's arguments");
    let configs: usize = String::from_utf8(count.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let alpha = LEVEL / configs as f64;
    let fewest = (1..).find(|&n| rank(n, alpha) > 0).unwrap();
    assert!(
        rounds >= fewest,
        "{rounds} rounds give no interval at {LEVEL} over {configs} configurations; {fewest} do"
    );
    let mut log = std::fs::File::create(target.join("compare.log")).unwrap();
    let (mut seen, run) = (BTreeMap::<String, Rounds>::new(), Instant::now());
    for r in 1..=rounds {
        let load = load();
        let out = Command::new(&pair)
            .args(&pass)
            .stderr(Stdio::inherit())
            .output()
            .unwrap();
        assert!(out.status.success(), "the pair failed");
        let text = String::from_utf8(out.stdout).unwrap();
        writeln!(log, "# round {r}/{rounds} load={load}").unwrap();
        log.write_all(text.as_bytes()).unwrap();
        for line in text.lines() {
            // The fields as `pair` writes them, every one expected.
            let (mut key, mut ns, mut differ) = (Vec::new(), [vec![], vec![]], None);
            for field in line.strip_prefix("pair ").expect("a pair line").split(' ') {
                match field.split_once('=').expect("fields as key=value") {
                    ("loop" | "n" | "pool" | "budget", _) => key.push(field),
                    ("calls", _) => {}
                    ("results", "same") => differ = Some(false),
                    ("results", "differ") => differ = Some(true),
                    ("base_ns", v) => ns[0] = numbers(v),
                    ("candidate_ns", v) => ns[1] = numbers(v),
                    (k, _) => panic!("no field {k} in a pair line"),
                }
            }
            assert_eq!(key.len(), 4, "a configuration of loop, n, pool and budget");
            let [a, b] = ns;
            assert!(
                !a.is_empty() && a.len() == b.len(),
                "both versions' samples, paired"
            );
            let config = seen.entry(key.join(" ")).or_default();
            let fastest = |x: &[f64]| x.iter().copied().fold(f64::INFINITY, f64::min);
            config.base.push(fastest(&a));
            config.fastest.push((fastest(&b) / fastest(&a)).ln());
            config.paired.push(median(
                a.iter().zip(&b).map(|(a, b)| (b / a).ln()).collect(),
            ));
            config.differ += usize::from(differ.expect("the results compared"));
        }
        let elapsed = run.elapsed().as_secs_f64();
        eprintln!(
            "round {r}/{rounds}: {elapsed:.0} s elapsed, ~{:.0} s left, load {load}",
            elapsed / r as f64 * (rounds - r) as f64
        );
    }
    report(&seen, alpha);
    eprintln!("{:.0} s in all", started.elapsed().as_secs_f64());
}

/// A comma-separated list of samples.
fn numbers(samples: &str) -> Vec<f64> {
    samples.split(',').map(|x| x.parse().unwrap()).collect()
}

/// The library at commit `sha` in `tree`, its package renamed `inflight-base` so the pair links
/// it beside the working tree's; unpacked again only when the commit changes, its files dated now
/// so that cargo rebuilds it.
fn unpack_base(sha: &str, tree: &Path) {
    let stamp = tree.join(".compare-commit");
    if std::fs::read_to_string(&stamp).is_ok_and(|s| s == sha) {
        return;
    }
    if tree.exists() {
        std::fs::remove_dir_all(tree).unwrap();
    }
    std::fs::create_dir_all(tree).unwrap();
    let mut archive = Command::new("git")
        .current_dir(Path::new(BENCH).parent().unwrap())
        .args(["archive", sha])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let ok = Command::new("tar")
        .args(["-x", "-m", "-C"])
        .arg(tree)
        .stdin(archive.stdout.take().unwrap())
        .status()
        .unwrap();
    assert!(
        ok.success() && archive.wait().unwrap().success(),
        "unpacking {sha}"
    );
    // The pair's build fails unless it then finds a package named `inflight-base` there.
    let manifest = tree.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    let renamed = text.replacen("name = \"inflight\"", "name = \"inflight-base\"", 1);
    std::fs::write(&manifest, renamed).unwrap();
    std::fs::write(stamp, sha).unwrap();
}

fn git(args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(BENCH)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// The machine's load over the last minute, from `uptime`.
fn load() -> String {
    let out = Command::new("uptime").output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let load = text.rsplit(':').next().unwrap_or("").trim();
    load.split([' ', ',']).next().unwrap_or("").to_owned()
}

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(f64::total_cmp);
    let n = xs.len();
    (xs[(n - 1) / 2] + xs[n / 2]) / 2.0
}

/// The signed-rank interval's rank over `n` rounds at two-sided level `alpha`: the largest `k`
/// with P(T < k) <= alpha / 2, 0 when no interval is that sure.
fn rank(n: usize, alpha: f64) -> usize {
    // ways[t]: subsets of 1..=n with rank sum t, the signed-rank statistic's null distribution.
    let top = n * (n + 1) / 2;
    let mut ways = vec![0f64; top + 1];
    ways[0] = 1.0;
    for r in 1..=n {
        for t in (r..=top).rev() {
            ways[t] += ways[t - r];
        }
    }
    let all = 2f64.powi(n as i32);
    let (mut k, mut below) = (0, 0.0);
    while k <= top && (below + ways[k]) / all <= alpha / 2.0 {
        below += ways[k];
        k += 1;
    }
    k
}

/// The Hodges-Lehmann estimate of the median of `d`, and the interval between its `k`-th Walsh
/// averages from each end.
fn hodges_lehmann(d: &[f64], k: usize) -> (f64, f64, f64) {
    let n = d.len();
    let mut w: Vec<f64> = (0..n)
        .flat_map(|i| (i..n).map(move |j| (i, j)))
        .map(|(i, j)| (d[i] + d[j]) / 2.0)
        .collect();
    w.sort_by(f64::total_cmp);
    let m = w.len();
    ((w[(m - 1) / 2] + w[m / 2]) / 2.0, w[k - 1], w[m - k])
}

fn report(seen: &BTreeMap<String, Rounds>, alpha: f64) {
    println!(
        "{:52} {:>9} {:>7} {:>17} {:>7} {:>6} results",
        "configuration", "base_us", "B/A", "interval", "fastest", "flag"
    );
    let (mut flagged, mut differ) = (0, 0);
    for (key, c) in seen {
        let k = rank(c.paired.len(), alpha);
        let (est, lo, hi) = hodges_lehmann(&c.paired, k);
        let big = est.abs() >= EFFECT.ln_1p();
        let flag = match (lo > 0.0, hi < 0.0) {
            (true, _) if big => "slower",
            (_, true) if big => "faster",
            _ => "",
        };
        flagged += usize::from(!flag.is_empty());
        differ += usize::from(c.differ > 0);
        println!(
            "{key:52} {:>9.1} {:>7.3} {:>17} {:>7.3} {flag:>6} {}",
            median(c.base.clone()) / 1e3,
            est.exp(),
            format!("[{:.3}..{:.3}]", lo.exp(), hi.exp()),
            hodges_lehmann(&c.fastest, k).0.exp(),
            if c.differ == 0 { "same" } else { "differ" },
        );
    }
    println!(
        "{flagged} of {} configurations flagged, at {LEVEL} over all and effects of at least \
         {EFFECT} (each interval at {alpha:.5}); results differ in {differ}",
        seen.len()
    );
}
