# SlabDB — Principles & Roadmap

SlabDB is a relational database built from scratch in Rust, following the
architecture of [Umbra](https://db.in.tum.de/~freitag/papers/p29-neumann-cidr20.pdf)
(Neumann & Freitag, CIDR 2020) and its lineage (HyPer, LeanStore).
The papers behind each milestone are listed in [RESOURCES.md](./RESOURCES.md);
the glossary is [GLOSSARY.md](./GLOSSARY.md) and the decisions are in `docs/adr/`.

---

## Principles

### P1. Dependencies serve the architecture; the architecture is ours.

External crates are allowed. The rule is about *what* is delegated, not how
much: **delegate infrastructure, never the thesis.** The buffer manager, the
storage layouts, the operators, the morsel scheduler, the query IR and its
machine-code backend are the reasons this repository exists, and they are
written here. Locks, error boilerplate, benchmark harnesses and test fixtures
are not, and a crate that does them well is a crate we use.

Permitted today: `libc` (syscalls), `parking_lot` (locks), `thiserror` (error
types), `tempfile` (test fixtures), `criterion` (benchmarks, per P7).

Deliberately still hand-written, because writing them *is* the project: the
SQL lexer, parser and binder (M4); the morsel scheduler (M6); the query IR and
its backend (M9); every page and block layout.

*This supersedes the original P1, which required zero external crates and
std-only code with a C/FFI escape hatch. See `docs/adr/0003-external-dependencies-permitted.md`.*

### P2. Umbra-faithful by default.

Where the textbook design and Umbra's design differ, take Umbra's, and cite
the paper in the module doc. Deliberate deviations are written down as
deviations, with the reason.

### P3. Each layer is proven before the next is built.

Every milestone ships with tests. Every concurrent structure ships with a
stress test that runs under a real thread count. A layer is not "done"
because it compiles.

### P4. Push-based and morsel-shaped from day one.

Even the interpreted executor pushes tuples through pipelines over tuple
ranges. Parallelism (M6) and compilation (M9) are then *additions* rather
than rewrites. This single decision determines whether those milestones take
weeks or months.

### P5. The code reads as literature.

This is a teaching artifact as much as an engine. Module-level docs explain
the *idea and its source*, not the mechanics. The header of
`src/buffer/mod.rs` is the standard to hold.

### P6. Unsafe is quarantined and justified.

Raw pointers live behind the buffer manager and the page layouts. Every
`unsafe` block carries a `// SAFETY:` comment naming the invariant it relies
on.

### P7. Nothing lands without a benchmark, once M5 exists.

An Umbra clone that is slow has missed the point. The numbers must exist
*before* the codegen tier, so that its value is measured rather than assumed.

---

## Roadmap

| #    | Milestone           | Deliverable | Done when |
|------|---------------------|-------------|-----------|
| M0   | Buffer manager      | Size classes, per-class `mmap` regions, global resident-byte budget, `madvise` eviction | ✅ shipped |
| M1   | Type system         | Scalar types, NULL handling, **German strings** (16 bytes: length, 4-byte prefix, pointer-or-inline, storage class), comparison and hashing | ✅ shipped. Every type round-trips and compares; the string prefix fast path is proven by test |
| M2   | B+-tree             | Optimistic lock coupling — which forces the buffer-manager rework: **pointer swizzling** and **versioned latches** replacing the global mutex | Multi-threaded insert/lookup/scan stress test passes; no global mutex on the read path |
| M3   | Table storage       | Chunked columnar data blocks, per-block lightweight compression, small materialized aggregates (SMAs) for scan pruning, TIDs | 🔶 MVP shipped, without compression and TIDs. A 10M-row table builds and scans with predicate pruning |
| M4   | SQL front end       | Hand-written lexer, recursive-descent parser (Pratt for expressions), catalog, binder producing relational algebra | ✅ MVP subset shipped. Parses and binds all 22 TPC-H queries |
| M5   | Executor v1         | Push-based interpreted pipelines: scan, filter, project, hash join, hash aggregate, sort, limit | ✅ shipped. **First end-to-end `SELECT`.** The "it's a database" moment |
| M6   | Parallelism         | Morsel-driven task scheduler, work-stealing worker pool, parallel scan/join/aggregate | 🔶 MVP shipped: shared morsel counter, serial merge; scaling not measured. Near-linear scaling on a multi-core aggregation |
| M7   | Transactions        | HyPer-style MVCC (undo-buffer version chains), WAL, group commit, recovery | Crash-injection test recovers to a consistent state |
| M8   | Optimizer           | Arbitrary subquery unnesting (🔶 the binder already unnests what TPC-H needs), sampling-based cardinality estimation, DPhyp join ordering with greedy fallback | TPC-H plans are sane; measurable speedup over M5 plans |
| M9   | Codegen             | Own IR and machine-code backend, adaptive tier switching against the M5 interpreter | The compiled tier beats the interpreter past a measured crossover point |

### Sequencing rationale

- **MVP first, M2 after it.** The MVP is a thin slice through M1, M3, M4, M5
  and M6 that runs SQL from end to end. M2 was planned before M3, to rework
  the buffer manager while the code is small. We changed the order because a
  scan fixes one page per 65,536 rows, so the global mutex is not on its hot
  path. The cost: point lookups scan the table, and cold reads are serial,
  because the mutex is held during I/O.
- **M2 before M7.** Transactions need point access to tuples.
- **M7 after M6.** MVCC's design depends on knowing how workers touch tuples.
- **M9 last, always.** A compiler with nothing to compile is a toy.

### Storage decisions locked in

- **Columnar data blocks for base tables**, not row-major pages. Retrofitting
  a row store into a column store is a rewrite. The existing slotted page
  (`src/storage/page.rs`) is the *B+-tree node* format, not the table format.
- **Push-based operators**, per P4, including in the interpreted tier.
