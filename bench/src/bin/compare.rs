//! Times the loops of a base commit against the working tree:
//! `compare [base=HEAD] [rounds=10] [pair arguments…]`, the pair's arguments as `pair` documents.
//!
//! Both versions are linked into one binary, the `pair` crate, and their calls alternate. Each
//! round is its own process: a process places each version's code anew, which moves its time by a
//! few percent at one thread, so the rounds must count that variation. Each round compares the
//! versions by their fastest sample, which load can only slow; the rounds' ratios give a
//! Hodges-Lehmann estimate of candidate over base and its signed-rank interval at 99%, and a
//! configuration is flagged when the interval leaves out 1.
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

const BENCH: &str = env!("CARGO_MANIFEST_DIR");

/// One configuration over the rounds.
#[derive(Default)]
struct Rounds {
    /// The fastest sample per round, base and candidate.
    fastest: [Vec<u128>; 2],
    /// Rounds whose results differ between base and candidate.
    differ: usize,
}

fn main() {
    let (mut rev, mut rounds, mut pass) = ("HEAD".to_owned(), 10, Vec::new());
    for a in std::env::args().skip(1) {
        match a.split_once('=') {
            Some(("base", v)) => v.clone_into(&mut rev),
            Some(("rounds", v)) => rounds = v.parse().expect("rounds as a number"),
            _ => pass.push(a),
        }
    }
    assert!(rounds >= 8, "{rounds} rounds give no 99% interval; 8 do");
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
    let mut log = std::fs::File::create(target.join("compare.log")).unwrap();
    let (mut configs, run) = (BTreeMap::<String, Rounds>::new(), Instant::now());
    for r in 1..=rounds {
        let load = load();
        let out = Command::new(target.join("release/inflight-pair"))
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
            let (mut key, mut ns, mut differ) = (Vec::new(), [None, None], None);
            for field in line.strip_prefix("pair ").expect("a pair line").split(' ') {
                match field.split_once('=').expect("fields as key=value") {
                    ("loop" | "n" | "pool" | "budget", _) => key.push(field),
                    ("calls", _) => {}
                    ("results", "same") => differ = Some(false),
                    ("results", "differ") => differ = Some(true),
                    ("base_ns", v) => ns[0] = Some(min(v)),
                    ("candidate_ns", v) => ns[1] = Some(min(v)),
                    (k, _) => panic!("no field {k} in a pair line"),
                }
            }
            assert_eq!(key.len(), 4, "a configuration of loop, n, pool and budget");
            let config = configs.entry(key.join(" ")).or_default();
            for (fastest, ns) in config.fastest.iter_mut().zip(ns) {
                fastest.push(ns.expect("both versions' samples"));
            }
            config.differ += usize::from(differ.expect("the results compared"));
        }
        let elapsed = run.elapsed().as_secs_f64();
        eprintln!(
            "round {r}/{rounds}: {elapsed:.0} s elapsed, ~{:.0} s left, load {load}",
            elapsed / r as f64 * (rounds - r) as f64
        );
    }
    report(&configs);
    eprintln!("{:.0} s in all", started.elapsed().as_secs_f64());
}

/// The fastest of a comma-separated list of samples.
fn min(samples: &str) -> u128 {
    samples
        .split(',')
        .map(|x| x.parse().unwrap())
        .min()
        .unwrap()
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

/// The Hodges-Lehmann estimate of the median of `d` and its signed-rank interval at 99%, from the
/// Walsh averages.
///
/// # Panics
/// If `d` is too short for a 99% interval: fewer than 8 rounds.
fn hodges_lehmann(d: &[f64]) -> (f64, f64, f64) {
    let n = d.len();
    let mut w: Vec<f64> = (0..n)
        .flat_map(|i| (i..n).map(move |j| (i, j)))
        .map(|(i, j)| (d[i] + d[j]) / 2.0)
        .collect();
    w.sort_by(f64::total_cmp);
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
    // The largest k with P(T < k) <= 0.005: the interval is the k-th Walsh average from each end.
    let (mut k, mut below) = (0, 0.0);
    while k <= top && (below + ways[k]) / all <= 0.005 {
        below += ways[k];
        k += 1;
    }
    assert!(k > 0, "{n} rounds give no 99% interval; 8 do");
    (median(w.clone()), w[k - 1], w[w.len() - k])
}

fn report(configs: &BTreeMap<String, Rounds>) {
    println!(
        "{:52} {:>11} {:>7} {:>17} {:>6} results",
        "configuration", "base_min_us", "B/A", "99% interval", "flag"
    );
    let (mut flagged, mut differ) = (0, 0);
    for (
        key,
        Rounds {
            fastest: [a, b],
            differ: rounds_differ,
        },
    ) in configs
    {
        let d: Vec<f64> = (a.iter().zip(b))
            .map(|(&a, &b)| (b as f64 / a as f64).ln())
            .collect();
        let (est, lo, hi) = hodges_lehmann(&d);
        let base = median(a.iter().map(|&a| a as f64).collect());
        let flag = match (lo > 0.0, hi < 0.0) {
            (true, _) => "slower",
            (_, true) => "faster",
            _ => "",
        };
        flagged += usize::from(!flag.is_empty());
        differ += usize::from(*rounds_differ > 0);
        println!(
            "{key:52} {:>11.1} {:>7.3} {:>17} {flag:>6} {}",
            base / 1e3,
            est.exp(),
            format!("[{:.3}..{:.3}]", lo.exp(), hi.exp()),
            if *rounds_differ == 0 {
                "same"
            } else {
                "differ"
            },
        );
    }
    println!(
        "{flagged} of {} configurations flagged; results differ in {differ}",
        configs.len()
    );
}
