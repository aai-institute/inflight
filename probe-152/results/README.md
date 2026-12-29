# #152: errors that can be interrupted, without hand-written code

Branch from main ed505d3 (0.9.3). Downstream: approx-chol main f2fb30bb and within's branch for within#761 at 729886a3, on this branch's inflight, each unmodified and with `approx-chol.patch` or `within.patch` applied.

Two versions were built. **Opt-in** (this branch): `impl Sourced for MyError {}` turns the walk over the sources on for one error. **Automatic** (6889ae3): the walk for every standard error with a `From<Interruption>`.

## Which mistakes are caught, and when

"Debug run": panics in a debug build as the first scope closes, in any call.

| mistake | main | automatic | opt-in |
|---|---|---|---|
| `From<Interruption>` written, nothing else | does not compile | **debug run** | does not compile |
| body returns `PyErr` | does not compile | **debug run** | does not compile |
| `#[error(transparent)]` right on an `Interruption` | does not compile | debug run | debug run, once opted in |
| interruption is not the error's `source()` | – | debug run | debug run, once opted in |
| own impl reads the interruption wrong | debug build, only in a call that is interrupted | debug run | debug run |
| non-standard error without its own impl | does not compile | the same | the same |

In a release build a wrong conversion reads failed, not interrupted, in every version.

| what must keep working | automatic | opt-in |
|---|---|---|
| a standard error with its own impl | **does not compile** | compiles |
| a standard error that borrows, with its own impl | **does not compile** | compiles |

`compile/` holds the crates behind the compile rows (on this branch, `-base` against 0.9.3), `tests/sources.rs` the rest.

The real errors broken on purpose, tests that fail (debug; measured on the automatic version, whose walk and check are the same):

| broken | main: `interruption()` returns `None` | `source()` left out |
|---|---|---|
| approx-chol `BuildError` | 13 of 2604 | 2382 of 2604 |
| schwarz-precond `SolveError` (within's workspace) | 4 of 649 | 336 of 649 |

## Lines, opt-in

| crate | removed | added | net |
|---|---|---|---|
| within, schwarz-precond (thiserror) | 40 | 6 | −34 |
| approx-chol (errors by hand) | 11 | 11 | 0 |

## Tests, opt-in

| | unmodified | ported |
|---|---|---|
| approx-chol, Rust | 2604 of 2604 | 2604 of 2604 |
| within, Rust | 649 of 649 | 648 of 649 |
| within, Python (control, errors, fork) | – | 31 of 31 |

The one failure is unexplained. within's `a_stop_ends_a_setup_or_a_solve_with_its_reason` met an error that is no interruption, once, on the ported version. It did not come back: 60 runs alone and 44 of its file per version, alternating, 0 failures. Both versions read `None` for exactly the same error values, so the port is an unlikely cause, but the error itself was not seen.

## Cost of a scope, opt-in

`probe-152`, release, nothing listening, an error wrapped once, 50M scopes, medians of 7 interleaved runs [range], load 14–18 on 12 cores:

| scope ends | main, ns | branch, ns | main, instructions | branch, instructions |
|---|---|---|---|---|
| completed | 21.7 [21.4–23.9] | 22.7 [22.6–24.1] | 216 | 223 |
| failed | 21.8 [21.4–22.6] | 23.1 [22.7–23.8] | 218 | 353 |
| interrupted | 22.2 [21.7–23.6] | 33.5 [33.3–35.7] | 219 | 405 |
