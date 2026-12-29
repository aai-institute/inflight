# #152: errors that can be interrupted, without hand-written code

Branch from main ed505d3 (0.9.3). Downstream: approx-chol main f2fb30bb, within's branch for within#761 at 729886a3, each with `approx-chol.patch` or `within.patch` applied and inflight taken from this branch.

## Which mistakes are caught, and when

| mistake | main | this branch |
|---|---|---|
| no conversion written at all | does not compile | the same |
| standard error, `From<Interruption>` written, nothing else | does not compile (E0277) | **compiles**; panics in a debug build as the first scope closes |
| `#[error(transparent)]` right on an `Interruption` | does not compile (no standard error) | **compiles**; panics as above |
| body returns `PyErr` | does not compile | **compiles**; panics as above |
| error reads the interruption wrong | compiles; panics in a debug build, only in a call that is interrupted | panics in any call |
| non-standard error without its own impl | does not compile | the same |
| any of these in a release build | the call reads failed, not interrupted | the same |

`compile/` holds the crates behind the compile rows, `tests/sources.rs` and `tests/python.rs` the rest.

The real errors broken on purpose, tests that fail (debug, 2 test threads):

| broken | main: `interruption()` returns `None` | this branch: `source()` left out |
|---|---|---|
| approx-chol `BuildError` | 13 of 2604 | 2382 of 2604 |
| schwarz-precond `SolveError` (within's workspace) | 4 of 649 | 336 of 649 |

## Lines

| crate | removed | added | net |
|---|---|---|---|
| within, schwarz-precond (thiserror) | 43 | 3 | −40 |
| approx-chol (errors by hand) | 11 | 9 | −2 |

## Tests

inflight: all pass, one with its expected panic message changed. within: 649 of 649 Rust tests, 31 of 31 Python tests of `test_control.py`, `test_error_handling.py` and `test_fork.py`. approx-chol: 2603 of 2604; `scratch_grows_with_the_budget` failed on a rayon pool of 2 threads, as it does on main, and passes on 4.

## Cost of a scope

`probe-152`, release, nothing listening, an error wrapped once, 50M scopes, medians of 7 interleaved runs [range], load 10–12 on 12 cores:

| scope ends | main, ns | branch, ns | main, instructions | branch, instructions |
|---|---|---|---|---|
| completed | 21.7 [21.6–21.9] | 22.4 [22.1–22.6] | 216 | 223 |
| failed | 21.7 [21.3–21.9] | 22.7 [22.5–22.8] | 218 | 353 |
| interrupted | 21.7 [21.5–21.8] | 33.4 [33.2–33.6] | 219 | 404 |

Peak memory is the same, about 1.2 MB.
