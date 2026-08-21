---
status: accepted, supersedes the original ROADMAP P1
---

# External dependencies are permitted

SlabDB originally required zero external crates — `[dependencies]` empty, std
only, with in-tree `extern "C"` declarations for syscalls — and carried a
milestone (M0.5) to purge the four crates already in use. We have dropped that
rule. It was a proxy for the real goal, which is that the *architecture* is
written here; enforced literally it also bought a hand-rolled benchmarking
harness and a hand-rolled tmpdir helper, neither of which teaches anything
about database engines.

The replacement rule is in ROADMAP P1: delegate infrastructure, never the
thesis. Locks, error boilerplate, benchmark harnesses and test fixtures may be
crates. The buffer manager, storage layouts, operators, morsel scheduler, SQL
front end, query IR and machine-code backend are written here.

## Consequences

- M0.5 (dependency purge) is deleted from the roadmap; `libc`, `parking_lot`,
  `thiserror` and `tempfile` stay.
- `criterion` becomes available for P7's benchmarks.
- This does **not** readmit LLVM as the compilation path — see ADR-0002.
- The line is judgement, not a lint. A crate that would write a load-bearing
  part of the engine for us (a SQL parser, a work-stealing scheduler, a JIT) is
  refused on P1 grounds even though it is "just a dependency".
