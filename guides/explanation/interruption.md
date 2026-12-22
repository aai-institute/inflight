# How a call is interrupted

Killing a thread in the middle of a computation leaves whatever it was writing half-written. inflight never does that. A caller decides *whether* a call should end, the algorithm decides *where* it can, and the two meet at the algorithm's safe points. This page explains what each side promises.

## Imposed from outside

An [`Interruption`](crate::Interruption) names only what a caller imposed: a signal, a deadline, a cancel, a rule. An algorithm's own ending, such as a tolerance met or an iteration budget spent, is a result, and stays in the algorithm's own vocabulary. So a caller who sees an interruption knows that it came from their side.

## Two halves

A [`Control`](crate::Control) keeps what may interrupt a call apart from what listens to it. A caller can pass a deadline without a listener, or a progress bar without a deadline, and a listener cannot cut a call short by accident. A rule on what the call reports needs both, so it is passed as both.

## What the algorithm promises

An interruption takes effect only where the code calls `check()` and returns its `Err`:

- **Nothing half-built shows.** It checks only where an interruption leaves no state the caller would see half-built, including the residue it hands back.
- **Every `Err` goes up,** by `?` or inside the algorithm's own error, to the call's root. A body that drops it and returns `Ok` would pass off a result the interruption cut short as complete; debug builds panic there.
- **Every thread checks, and often.** The call returns only once all its threads have, so an interruption takes as long as the longest stretch between two checks on any of them. In Python, Ctrl-C waits that long too.

## What inflight promises

- **The first interruption holds for the whole call.** Once a check returns `Err`, on any thread, every later check in that call returns the same `Err`, even if the tokens would now let it go on. Threads that check at different moments then agree on why they ended.
- **Nothing that checks the call outlives it.** A scope borrows the call, so it cannot move into a detached thread.
- **An error of your own is not hidden.** A scope that fails while a parallel sibling is interrupted ends failed, with its own error.
