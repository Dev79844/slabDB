# Reading list

The papers behind SlabDB. Umbra is not one paper — it is the third system in a
line (HyPer → LeanStore → Umbra), and most of its design lives in the papers
that led to it. Grouped by the milestone that needs them, with a read-first
core at the top.

Every link below was checked and serves the PDF directly.

---

## Read first — the four that define the architecture

These four are enough to answer the open design questions. Read them in this
order; each assumes the one before it.

1. **Umbra: A Disk-Based System with In-Memory Performance** — Neumann &
   Freitag, CIDR 2020.
   <https://db.in.tum.de/~freitag/papers/p29-neumann-cidr20.pdf>
   The system paper. Variable-size pages and size classes, the buffer manager,
   German strings, and the argument for why a disk-based system can hit
   in-memory speed. 8 pages. **This one answers Q8** (whether data blocks are
   buffer-managed pages) — §3 is where to look.

2. **Efficiently Compiling Efficient Query Plans for Modern Hardware** —
   Neumann, VLDB 2011.
   <https://www.vldb.org/pvldb/vol4/p539-neumann.pdf>
   The origin of data-centric compilation: push-based operators, pipelines and
   pipeline breakers, tuples held in registers across an entire pipeline. The
   single most important paper for M5. Everything in ADR-0001 traces here.

3. **Morsel-Driven Parallelism** — Leis, Boncz, Kemper & Neumann, SIGMOD 2014.
   <https://db.in.tum.de/~leis/papers/morsels.pdf>
   Where "morsel" comes from. Work-stealing over small tuple ranges, NUMA-local
   scheduling, and elastic parallelism. M6, and the reason M5 must be written
   morsel-shaped from the start.

4. **Tidy Tuples and Flying Start: Fast Compilation and Fast Execution of
   Relational Queries in Umbra** — Kersten, Leis & Neumann, VLDB Journal 2021.
   <https://db.in.tum.de/~kersten/Tidy%20Tuples%20and%20Flying%20Start%20Fast%20Compilation%20and%20Fast%20Execution%20of%20Relational%20Queries%20in%20Umbra.pdf>
   Umbra's own IR and its direct machine-code backend, and why LLVM was
   demoted to an optional tier. The full compilation stack, end to end.
   **This one answers Q6** (what the M5 interpreter interprets) and is the
   basis of ADR-0002. Long — it is a journal paper, not a conference one.

---

## By milestone

### M1 — Type system, German strings

- **Umbra (CIDR 2020)**, §4 — the 16-byte string layout. There is no separate
  paper; the blog posts below cover it in far more depth than the paper does.
- *Why German Strings are Everywhere* — <https://cedardb.com/blog/german_strings/>
- *A Deep Dive into German Strings* — <https://cedardb.com/blog/strings_deep_dive/>

### M2 — B+-tree, optimistic latching, buffer manager rework

- **LeanStore: In-Memory Data Management Beyond Main Memory** — Leis et al.,
  ICDE 2018. <https://db.in.tum.de/~leis/papers/leanstore.pdf>
  Pointer swizzling, and where Umbra's buffer manager comes from.
- **The ART of Practical Synchronization** — Leis et al., DaMoN 2016.
  <https://db.in.tum.de/~leis/papers/artsync.pdf>
  Optimistic lock coupling, version counters, read-without-latching. This is
  the concurrency protocol M2 needs.
- **The Adaptive Radix Tree** — Leis, Kemper & Neumann, ICDE 2013.
  <https://db.in.tum.de/~leis/papers/ART.pdf>
  Not on the roadmap, but the standard companion to the paper above and worth
  knowing before choosing B+-tree node layouts.
- *Optimistic B-Trees* — <https://cedardb.com/blog/optimistic_btrees/>
  The same protocol explained by the people who ship it.
- **Virtual-Memory Assisted Buffer Management** — Leis et al., SIGMOD 2023.
  <https://www.cs.cit.tum.de/fileadmin/w00cfj/dis/papers/vmcache.pdf>
  Post-Umbra. `vmcache` uses `mmap`-backed virtual memory much as our M0
  already does; read it to see where the design went next, and to check our
  buffer manager against it.

### M3 — Columnar table storage

- **Data Blocks: Hybrid OLTP and OLAP on Compressed Storage using both
  Vectorization and Compilation** — Lang et al., SIGMOD 2016.
  <https://db.in.tum.de/downloads/publications/datablocks.pdf>
  The base-table format: per-block compression, SMAs, positional SMAs, and
  scan pruning. Note the title says "Vectorization *and* Compilation" — this
  paper is exactly the tuple-at-a-time / block-at-a-time boundary ADR-0001
  draws, so read it with that decision in mind.
- *Encoding vs Compression* — <https://cedardb.com/blog/encoding_vs_compression/>
- *Optimizing Data Layouts* — <https://cedardb.com/blog/optimizing_data_layouts/>
- *String Compression* — <https://cedardb.com/blog/string_compression/>

### M5 — Executor

- **Neumann VLDB 2011** (above) — the whole milestone.
- *Simple, Efficient, and Robust Hash Tables* —
  <https://cedardb.com/blog/simple_efficient_hash_tables/>
  The hash-join and hash-aggregate table design, concretely.
- *Reducing Branches* — <https://cedardb.com/blog/reducing_branches/>

### M6 — Parallelism

- **Morsel-Driven Parallelism** (above) — the whole milestone.

### M7 — Transactions

- **Fast Serializable Multi-Version Concurrency Control for Main-Memory
  Database Systems** — Neumann, Mühlbauer & Kemper, SIGMOD 2015.
  <https://db.in.tum.de/~muehlbau/papers/mvcc.pdf>
  HyPer's MVCC: undo-buffer version chains, serializability validation.
- **Memory-Optimized Multi-Version Concurrency Control for Disk-Based Database
  Systems** — Freitag, Kemper & Neumann, VLDB 2022.
  <https://db.in.tum.de/~freitag/papers/p2797-freitag.pdf>
  The Umbra version — the same design once versions no longer fit in RAM.
  Read after the 2015 paper; it is the delta.

### M8 — Optimizer

- **Unnesting Arbitrary Queries** — Neumann & Kemper, BTW 2015.
  <https://btw-2015.informatik.uni-hamburg.de/res/proceedings/Hauptband/Wiss/Neumann-Unnesting_Arbitrary_Querie.pdf>
  The dependent-join removal algorithm. Short and unusually mechanical.
- *Unnesting SQL Queries* — <https://cedardb.com/blog/unnest_sql/> and
  *Why Databases Struggle with Subqueries* — <https://cedardb.com/blog/unnest_dbs/>
  Read these before the paper, not after.
- **Dynamic Programming Strikes Back** — Moerkotte & Neumann, SIGMOD 2008.
  <https://15721.courses.cs.cmu.edu/spring2020/papers/20-optimizer2/p539-moerkotte.pdf>
  DPhyp — the join-ordering algorithm named in M8.
- **Adaptive Optimization of Very Large Join Queries** — Neumann & Radke,
  SIGMOD 2018. <https://db.in.tum.de/~radke/papers/hugejoins.pdf>
  The greedy fallback for when DPhyp is too expensive.
- **How Good Are Query Optimizers, Really?** — Leis et al., VLDB 2015.
  <https://www.vldb.org/pvldb/vol9/p204-leis.pdf>
  Why cardinality estimation dominates everything else. Read before building
  a cost model, so you build a cheap one.
- **Query Optimization Through the Looking Glass** — Leis et al., VLDBJ 2018.
  <https://db.in.tum.de/~leis/papers/lookingglass.pdf>
  The extended version of the above.
- **Cardinality Estimation Done Right: Index-Based Join Sampling** — Leis et
  al., CIDR 2017. <http://cidrdb.org/cidr2017/papers/p9-leis-cidr17.pdf>
  The sampling-based estimation M8 calls for.
- **Every Row Counts: Combining Sketches and Sampling for Accurate Group-By
  Result Estimates** — Freitag & Neumann, CIDR 2019.
  <https://db.in.tum.de/~freitag/papers/p23-freitag-cidr19.pdf>
  Distinct-value estimation, which the above does not cover.

### M9 — Codegen

- **Tidy Tuples and Flying Start** (above) — the whole milestone.
- **Adaptive Execution of Compiled Queries** — Kohn, Leis & Neumann, ICDE 2018.
  <https://db.in.tum.de/~leis/papers/adaptiveexecution.pdf>
  Switching execution tiers *mid-query* at morsel boundaries. Short, and it
  constrains M5's design — read it alongside Q6, not at M9.
- **Everything You Always Wanted to Know About Compiled and Vectorized Queries
  But Were Afraid to Ask** — Kersten et al., VLDB 2018.
  <http://www.vldb.org/pvldb/vol11/p2209-kersten.pdf>
  Typer vs Tectorwise: the two models built by the same people on the same
  hardware. The paper ADR-0001 rests on.
- *How Query Compilation Works* — <https://cedardb.com/blog/compilation/>
- *Down With Template Metaprogramming* — <https://cedardb.com/blog/down_with_template/>

---

## Beyond the roadmap

Not needed to build SlabDB, but they are where the design's edges are.

- **Adopting Worst-Case Optimal Joins in Relational Database Systems** —
  Freitag et al., VLDB 2020.
  <https://db.in.tum.de/~freitag/papers/p1891-freitag.pdf>
- **Managing Non-Volatile Memory in Database Systems** — van Renen et al.,
  SIGMOD 2018. <https://db.in.tum.de/~leis/papers/nvm.pdf>
- *What Every Programmer Should Know About SSDs* —
  <https://cedardb.com/blog/ssd_latency/> — the I/O cost model M0 implies.
- *Research vs Production* — <https://cedardb.com/blog/research_vs_production/>
  — what the papers leave out.

## A note on the blog

<https://cedardb.com/blog/> is written by the Umbra team; CedarDB is Umbra
commercialised. It is the only place where this design is explained by its
authors at implementation depth rather than paper depth. When a paper's §3 is
impenetrable, there is usually a post covering the same ground.

---

## Which reading unblocks which open question

| Question | Read | Status |
|---|---|---|
| **Q5** — hand-written SQL front end? | None — this is a taste decision, not a fact. | Yes (ROADMAP P1). |
| **Q6** — what does the M5 interpreter interpret? | Tidy Tuples §4–5; Adaptive Execution (all of it). | The bound plan (`src/plan.rs`). An IR comes with M9. |
| **Q7** — which ISA first? | Tidy Tuples §6 — how much of Umbra's backend is ISA-specific. | Open. |
| **Q8** — is a data block a buffer-managed page? | Umbra CIDR 2020 §3; Data Blocks §3. | Yes: one page of the smallest size class that fits. |
