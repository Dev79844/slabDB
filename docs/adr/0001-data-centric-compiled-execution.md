---
status: accepted
---

# Data-centric compiled execution, not vectorised

Compiled and vectorised execution are the two poles of Kersten et al.,
*"Everything you always wanted to know about compiled and vectorized queries
but were afraid to ask"* (VLDB 2018), and they reach comparable performance by
opposite means. We take the compiled pole, because SlabDB exists to understand
Umbra and this is Umbra's model: pipelines are compiled into loops that keep a
tuple in registers across every operator, tuple-at-a-time, push-based.

## Considered options

- **Vectorised operator model** (DuckDB, Velox, Tectorwise): operators exchange
  columnar batches of ~1–2k values. Rejected: it reaches its speed *without*
  code generation, which would make the codegen milestone (M9) decorative
  rather than load-bearing, and it is not Umbra's design.
- **Hybrid by operator**: some operators vectorised, some compiled. Rejected as
  a way of avoiding the decision; the boundary below is the hybrid we want.

## Consequences

- The boundary is **at the scan**: tuple-at-a-time above it, block-at-a-time at
  and below it (data-block decode, decompression, SMA pruning). Batch-oriented
  work below the scan is not a partial adoption of the vectorised model, and
  `GLOSSARY.md` reserves the word "vectorised" for the model we rejected so the
  line stays visible.
- M5's interpreted executor must be written push-based and morsel-shaped, so
  that M6 (parallelism) and M9 (codegen) are additions rather than rewrites.
  This is ROADMAP P4 and it is downstream of this decision.
